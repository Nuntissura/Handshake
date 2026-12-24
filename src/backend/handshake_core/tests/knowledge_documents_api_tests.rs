//! WP-KERNEL-009 RichDocumentCore route-level integration tests against the
//! real isolated embedded Handshake store — adversarial-v2 hardening proofs.
//!
//! Drives the actual Axum routes (`api::knowledge_documents::routes`) over a
//! loopback listener (quiet: no foreground window, no focus steal).
//!
//! Covered hardenings:
//!   * MT-158: the permission boundary FAILS CLOSED — a missing
//!     `x-hsk-actor-kind` is least-privileged (read-only, never `system`), a
//!     `cloud_model` cannot write, and a bogus kind is a 400.
//!   * MT-151: import -> load -> save -> export round-trips for HTML and
//!     markdown-table imports (the `importedRaw` node is a loadable kind).
//!   * MT-149: committed saves remain successful under independent receipt,
//!     backlink, and embed post-commit failures.
//!   * MT-152: content_json embed blocks are validated + persisted on the save
//!     path with the same EmbedTarget law as the side table.
//!   * MT-156: history is paginated and version bodies are omitted from the
//!     list response (single-version lazy body load).
//!   * MT-157: a move with an empty body does NOT clear project/folder
//!     membership (absent != explicit null).

#[path = "knowledge_ingestion_support/mod.rs"]
mod embedded_knowledge_support;

// WP-KERNEL-012 MT-109 / LM-RLS-002: every protected document/Loom route runs as an authenticated
// record user (persisted account session + live native-MCP channel binding).
#[path = "account_session_support/mod.rs"]
mod account_session_support;

use std::sync::Arc;
use std::time::Duration;

use account_session_support::{AccountFixture, OwnerSession};
use async_trait::async_trait;
use embedded_knowledge_support::{open_embedded_store, EmbeddedKnowledgeStore};
use handshake_core::api::knowledge_documents as docs_api;
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::diagnostics::{DiagFilter, Diagnostic, DiagnosticsStore, ProblemGroup};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::llm::{
    CompletionRequest, CompletionResponse, LlmClient, LlmError, ModelProfile, TokenUsage,
};
use handshake_core::storage::knowledge::KnowledgeStore;
use handshake_core::storage::surreal::{
    RowFilter, ScalarValue, TestFieldMutation, TestMutationValue,
};
use handshake_core::storage::{
    Database, LoomBlockContentType, LoomBlockDerived, LoomEdgeCreatedBy, LoomEdgeType,
    NewLoomBlock, NewLoomEdge, WriteContext,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use serde_json::{json, Value};

#[cfg(feature = "surreal-test-support")]
mod mt170_resolver_observation_capture {
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};

    use tracing::field::{Field, Visit};
    use tracing::Subscriber;
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::registry::LookupSpan;

    static EVENTS: OnceLock<Mutex<Vec<HashMap<String, String>>>> = OnceLock::new();

    fn events() -> &'static Mutex<Vec<HashMap<String, String>>> {
        EVENTS.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn value<'a>(fields: &'a HashMap<String, String>, name: &str) -> &'a str {
        fields
            .get(name)
            .map(String::as_str)
            .unwrap_or("unavailable")
    }

    fn sanitized_line(fields: &HashMap<String, String>) -> Option<String> {
        Some(match value(fields, "capture_kind") {
            "resolver" => format!(
                "MT170_RESOLVER_DIAGNOSTIC module={} candidates={} ids={} returned={} same_workspace={} foreign_workspace={} same_workspace_readable={} same_workspace_unreadable={} profile_read_mode={} same_workspace_standalone={} same_workspace_standalone_grant_readable={} outcome={} error_class={} elapsed_us={}",
                value(fields, "producer_module_path"),
                value(fields, "candidate_input_count"),
                value(fields, "candidate_id_count"),
                value(fields, "returned_row_count"),
                value(fields, "same_workspace_count"),
                value(fields, "foreign_workspace_count"),
                value(fields, "same_workspace_readable_count"),
                value(fields, "same_workspace_unreadable_count"),
                value(fields, "profile_read_mode"),
                value(fields, "same_workspace_standalone_count"),
                value(fields, "same_workspace_standalone_grant_readable_count"),
                value(fields, "query_outcome"),
                value(fields, "error_class"),
                value(fields, "elapsed_micros"),
            ),
            "phase" => format!(
                "MT170_CAPTURE_PHASE phase={} event={} count={} elapsed_ms={}",
                value(fields, "phase"),
                value(fields, "event"),
                value(fields, "count"),
                value(fields, "elapsed_ms"),
            ),
            "statement" => format!(
                "MT170_CAPTURE_STATEMENT index={} count={} timing_available={} execution_time_us={}",
                value(fields, "statement_index"),
                value(fields, "statement_count"),
                value(fields, "timing_available"),
                value(fields, "execution_time_us"),
            ),
            "receipt" => format!(
                "MT170_CAPTURE_RECEIPT branch={} clock={} timing_valid={} lookup_performed={} lookup_elapsed_us={} operation_elapsed_us={}",
                value(fields, "branch"),
                value(fields, "clock"),
                value(fields, "timing_valid"),
                value(fields, "lookup_performed"),
                value(fields, "lookup_elapsed_us"),
                value(fields, "operation_elapsed_us"),
            ),
            "skip" => format!(
                "MT170_PROJECTION_SKIP reason={}",
                value(fields, "reason"),
            ),
            _ => return None,
        })
    }

    struct Fields {
        allowed: &'static [&'static str],
        values: HashMap<String, String>,
    }

    impl Fields {
        fn record(&mut self, field: &Field, value: &str) {
            let name = field.name();
            if !self.allowed.contains(&name) {
                return;
            }
            let safe = match name {
                "owning_module" => {
                    (value == "handshake_document_surreal").then_some(value.to_owned())
                }
                "case_label" => {
                    (value == "mt170_record_user_candidate_read").then_some(value.to_owned())
                }
                "query_outcome" => matches!(value, "ok" | "error").then_some(value.to_owned()),
                "error_class" => matches!(
                    value,
                    "none"
                        | "not_found"
                        | "conflict"
                        | "conflict_details"
                        | "validation"
                        | "guard"
                        | "not_implemented"
                        | "serialization"
                        | "database"
                        | "migration"
                )
                .then_some(value.to_owned()),
                "event" => matches!(value, "begin" | "end" | "error" | "dropped")
                    .then_some(value.to_owned()),
                "reason" => matches!(
                    value,
                    "foreign_workspace"
                        | "missing_document"
                        | "deleted_title"
                        | "no_readable_loom_target"
                )
                .then_some(value.to_owned()),
                "phase" => (!value.is_empty()
                    && value.len() <= 64
                    && value.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    }))
                .then_some(value.to_owned()),
                "branch" => matches!(value, "create" | "replay").then_some(value.to_owned()),
                "clock" => (value == "surreal_wall").then_some(value.to_owned()),
                "timing_available" | "timing_valid" | "lookup_performed" => {
                    matches!(value, "true" | "false").then_some(value.to_owned())
                }
                "profile_read_mode" => {
                    matches!(value, "some_true" | "some_false" | "none").then_some(value.to_owned())
                }
                "candidate_input_count"
                | "candidate_id_count"
                | "returned_row_count"
                | "same_workspace_count"
                | "foreign_workspace_count"
                | "same_workspace_readable_count"
                | "same_workspace_unreadable_count"
                | "same_workspace_standalone_count"
                | "same_workspace_standalone_grant_readable_count"
                | "elapsed_micros"
                | "count"
                | "elapsed_ms"
                | "statement_index"
                | "statement_count"
                | "execution_time_us" => value.parse::<u64>().ok().map(|number| number.to_string()),
                "lookup_elapsed_us" | "operation_elapsed_us" => {
                    value.parse::<i64>().ok().map(|number| number.to_string())
                }
                _ => None,
            };
            if let Some(value) = safe {
                self.values.insert(name.to_owned(), value);
            }
        }
    }

    impl Visit for Fields {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.record(field, value);
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.record(field, &format!("{value:?}").trim_matches('"'));
        }
    }

    struct Capture;

    impl<S> Layer<S> for Capture
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            let (capture_kind, allowed) = match event.metadata().target() {
                "handshake_document::mt170_resolver_diagnostic" => (
                    "resolver",
                    &[
                        "owning_module",
                        "case_label",
                        "candidate_input_count",
                        "candidate_id_count",
                        "returned_row_count",
                        "same_workspace_count",
                        "foreign_workspace_count",
                        "same_workspace_readable_count",
                        "same_workspace_unreadable_count",
                        "profile_read_mode",
                        "same_workspace_standalone_count",
                        "same_workspace_standalone_grant_readable_count",
                        "query_outcome",
                        "error_class",
                        "elapsed_micros",
                    ][..],
                ),
                "handshake_core::knowledge_documents_api" => {
                    // This target carries three allowlisted diagnostic shapes. Classify
                    // only from their typed fields; IDs and the tracing message are discarded.
                    let names = event.fields().map(|field| field.name()).collect::<Vec<_>>();
                    if names.contains(&"phase") && names.contains(&"event") {
                        ("phase", &["phase", "event", "count", "elapsed_ms"][..])
                    } else if names.contains(&"statement_index") {
                        (
                            "statement",
                            &[
                                "statement_index",
                                "statement_count",
                                "timing_available",
                                "execution_time_us",
                            ][..],
                        )
                    } else if names.contains(&"branch") {
                        (
                            "receipt",
                            &[
                                "branch",
                                "clock",
                                "timing_valid",
                                "lookup_performed",
                                "lookup_elapsed_us",
                                "operation_elapsed_us",
                            ][..],
                        )
                    } else {
                        return;
                    }
                }
                "handshake_document::backlinks" => ("skip", &["reason"][..]),
                _ => return,
            };
            let mut fields = Fields {
                allowed,
                values: HashMap::new(),
            };
            event.record(&mut fields);
            fields
                .values
                .insert("capture_kind".to_owned(), capture_kind.to_owned());
            if capture_kind == "resolver" {
                let module_path = event.metadata().module_path().unwrap_or("unknown");
                fields.values.insert(
                    "producer_module_path".to_owned(),
                    if module_path == "handshake_document_surreal" {
                        module_path.to_owned()
                    } else {
                        "unbound".to_owned()
                    },
                );
            }
            let line = sanitized_line(&fields.values);
            {
                let mut captured = events().lock().unwrap();
                captured.push(fields.values);
            }
            if let Some(line) = line {
                println!("{line}");
                let _ = std::io::stdout().flush();
            }
        }
    }

    pub fn install_and_clear() -> bool {
        static INSTALLED: OnceLock<bool> = OnceLock::new();
        let installed = *INSTALLED.get_or_init(|| {
            let subscriber = tracing_subscriber::registry().with(Capture);
            tracing::subscriber::set_global_default(subscriber).is_ok()
        });
        events().lock().unwrap().clear();
        installed
    }

    pub fn snapshot() -> Vec<HashMap<String, String>> {
        events().lock().unwrap().clone()
    }
}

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
        _id: uuid::Uuid,
    ) -> Result<Diagnostic, handshake_core::storage::StorageError> {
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

/// Boot the real document routes over loopback against the isolated store.
struct DocServerGuard(Option<tokio::task::JoinHandle<()>>);

impl DocServerGuard {
    async fn shutdown(mut self) {
        let handle = self.0.take().expect("server handle owned");
        handle.abort();
        let error = handle
            .await
            .expect_err("aborted server must not complete normally");
        assert!(error.is_cancelled(), "server shutdown must be cancellation");
    }
}

impl Drop for DocServerGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            if !std::thread::panicking() {
                let runtime = tokio::runtime::Handle::current();
                tokio::task::block_in_place(|| {
                    let result = runtime.block_on(handle);
                    assert!(
                        result.is_err_and(|error| error.is_cancelled()),
                        "dropped server must abort and join"
                    );
                });
            }
        }
    }
}

async fn test_state(store: &EmbeddedKnowledgeStore) -> AppState {
    let recorder = Arc::new(NoopRecorder);
    AppState {
        storage: Arc::new(store.db.clone()),
        surreal: store.storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client: Arc::new(NoopLlmClient {
            profile: ModelProfile::new("docs-api-test".to_string(), 4096),
        }),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    }
}

/// Serve `app` over loopback. `http` is the caller's client: an Owner's
/// `OwnerSession::client()` for authenticated record-user requests.
async fn route_server(
    app: axum::Router,
    http: reqwest::Client,
) -> (String, reqwest::Client, DocServerGuard) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("docs api server");
    });
    (format!("http://{addr}"), http, DocServerGuard(Some(handle)))
}

/// Document routes whose client carries `owner`'s account-session credentials on every request.
async fn doc_server(
    store: &EmbeddedKnowledgeStore,
    owner: &OwnerSession,
) -> (String, reqwest::Client, DocServerGuard) {
    route_server(docs_api::routes(test_state(store).await), owner.client()).await
}

/// Loom routes whose client carries `owner`'s account-session credentials on every request.
async fn loom_server(
    store: &EmbeddedKnowledgeStore,
    owner: &OwnerSession,
) -> (String, reqwest::Client, DocServerGuard) {
    route_server(
        handshake_core::api::loom::routes(test_state(store).await),
        owner.client(),
    )
    .await
}

/// A workspace created through the real `POST /workspaces` route as `owner`, so it carries the
/// account-owned protected resource and grant every protected route authorizes against.
async fn owned_workspace(store: &EmbeddedKnowledgeStore, owner: &OwnerSession) -> String {
    owner.create_workspace(&test_state(store).await).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt032_schema_guard_drop_cleans_during_unwind_without_explicit_teardown() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires an isolated embedded store");
    let data_dir = store.data_dir.clone();
    let held_storage = store.storage.clone();
    let unwind = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                // Reverse drop order intentionally drops the fixture while a
                // cloned store handle is still outstanding. The fixture guard
                // must close the shared embedded authority and remove its
                // isolated directory while unwinding.
                let _held_storage = held_storage;
                let _store = store;
                panic!("intentional MT-032 embedded-store unwind");
            }))
        }),
    )
    .await
    .expect("panic-path cleanup must finish inside its external bound")
    .expect("join panic-path cleanup task");
    assert!(
        unwind.is_err(),
        "fixture must have traversed the panic path"
    );
    assert!(
        !data_dir.exists(),
        "fixture Drop must remove the isolated embedded-store directory"
    );
}

/// The required identity headers WITHOUT an actor kind (MT-158 absence case).
fn identity_headers(req: reqwest::RequestBuilder, label: &str) -> reqwest::RequestBuilder {
    req.header("x-hsk-actor-id", format!("docs-api-{label}"))
        .header("x-hsk-kernel-task-run-id", format!("KTR-DOCS-{label}"))
        .header("x-hsk-session-run-id", format!("SR-DOCS-{label}"))
}

/// Identity headers PLUS an explicitly asserted actor kind.
fn headers_with_kind(
    req: reqwest::RequestBuilder,
    label: &str,
    kind: &str,
) -> reqwest::RequestBuilder {
    identity_headers(req, label).header("x-hsk-actor-kind", kind)
}

fn doc_body(workspace_id: &str, title: &str) -> Value {
    json!({
        "workspace_id": workspace_id,
        "title": title,
        "content_json": {
            "type": "doc",
            "content": [
                { "type": "paragraph", "content": [{ "type": "text", "text": "hello" }] }
            ]
        }
    })
}

/// Create a document as the operator (the privileged setup path).
async fn create_doc(base: &str, http: &reqwest::Client, workspace_id: &str, title: &str) -> Value {
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "setup",
        "operator",
    )
    .json(&doc_body(workspace_id, title))
    .send()
    .await
    .expect("create send");
    assert_eq!(resp.status(), 200, "operator create must succeed");
    resp.json().await.expect("create json")
}

async fn embedded_table_count(store: &EmbeddedKnowledgeStore, table_name: &str) -> u64 {
    let inspector = store.storage.test_inspector();
    let table = inspector
        .table_selector(table_name)
        .await
        .expect("select embedded table");
    inspector
        .row_count(&table, RowFilter::All)
        .await
        .expect("count embedded rows")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explorer_document_rename_rejects_stale_token_without_overwrite() {
    let store = open_embedded_store()
        .await
        .expect("isolated embedded store is required for stale-rename proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "Original title").await;
    let document_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("created document id");
    let original_updated_at = created["document"]["updated_at"]
        .as_str()
        .expect("explorer concurrency token");

    let listed = identity_headers(
        http.get(format!(
            "{base}/knowledge/documents?workspace_id={workspace_id}"
        )),
        "explorer-list",
    )
    .send()
    .await
    .expect("explorer authority list");
    assert_eq!(listed.status(), 200);
    let listed: Value = listed.json().await.expect("explorer list body");
    assert_eq!(listed[0]["rich_document_id"], document_id);
    assert_eq!(listed[0]["updated_at"], original_updated_at);

    let first = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/{document_id}/rename")),
        "rename-first",
        "operator",
    )
    .json(&json!({
        "title": "First writer",
        "expected_updated_at": original_updated_at,
    }))
    .send()
    .await
    .expect("first rename");
    assert_eq!(first.status(), 200);

    let stale = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/{document_id}/rename")),
        "rename-stale",
        "operator",
    )
    .json(&json!({
        "title": "Stale overwrite",
        "expected_updated_at": original_updated_at,
    }))
    .send()
    .await
    .expect("stale rename");
    assert_eq!(stale.status(), 409, "stale explorer write must conflict");

    let readback = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{document_id}")),
        "rename-readback",
        "operator",
    )
    .send()
    .await
    .expect("document readback");
    assert_eq!(readback.status(), 200);
    let readback: Value = readback.json().await.expect("readback body");
    assert_eq!(readback["document"]["title"], "First writer");
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explorer_bookmark_rename_returns_409_and_preserves_first_writer() {
    let store = open_embedded_store()
        .await
        .expect("isolated embedded store is required for bookmark stale-rename proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = loom_server(&store, &account).await;
    // MT-109: the block is created through the real record-user create route as the Owner, so it
    // carries the account-owned protected resource the block routes authorize against (a root
    // `Database::create_loom_block` row has no grant and every block route would deny it).
    let created = http
        .post(format!("{base}/workspaces/{workspace_id}/loom/blocks"))
        .json(&json!({
            "content_type": LoomBlockContentType::Note,
            "title": "Pinned original",
            "pinned": true,
        }))
        .send()
        .await
        .expect("create pinned Loom block through the Loom route");
    assert_eq!(
        created.status(),
        200,
        "owner Loom block create must succeed"
    );
    let created: handshake_core::storage::LoomBlock =
        created.json().await.expect("created Loom block body");
    let url = format!(
        "{base}/workspaces/{workspace_id}/loom/blocks/{}",
        created.block_id
    );
    let expected_updated_at = created.updated_at.to_rfc3339();
    let first = headers_with_kind(http.patch(&url), "bookmark-first", "operator")
        .json(&json!({
            "title": "Pinned first writer",
            "expected_updated_at": expected_updated_at,
        }))
        .send()
        .await
        .expect("first bookmark rename");
    assert_eq!(first.status(), 200);

    let stale = headers_with_kind(http.patch(&url), "bookmark-stale", "operator")
        .json(&json!({
            "title": "Pinned stale overwrite",
            "expected_updated_at": expected_updated_at,
        }))
        .send()
        .await
        .expect("stale bookmark rename");
    assert_eq!(stale.status(), 409);

    let readback = http.get(&url).send().await.expect("bookmark readback");
    assert_eq!(readback.status(), 200);
    let readback: Value = readback.json().await.expect("bookmark readback body");
    assert_eq!(readback["title"], "Pinned first writer");
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_create_if_title_absent_returns_one_canonical_document() {
    let store = open_embedded_store()
        .await
        .expect("isolated embedded store is required for concurrent-create proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let title = "Concurrent   Design Note";
    let mut body = doc_body(&workspace_id, title);
    body["create_if_title_absent"] = Value::Bool(true);

    let send = |label: &'static str| {
        headers_with_kind(
            http.post(format!("{base}/knowledge/documents")),
            label,
            "operator",
        )
        .json(&body)
        .send()
    };
    let (left, right) = tokio::join!(send("create-race-left"), send("create-race-right"));
    let left = left.expect("left concurrent create response");
    let right = right.expect("right concurrent create response");
    assert_eq!(left.status(), 200);
    assert_eq!(right.status(), 200);
    let left: Value = left.json().await.expect("left create body");
    let right: Value = right.json().await.expect("right create body");
    assert_eq!(
        left["document"]["rich_document_id"], right["document"]["rich_document_id"],
        "both clients must converge on the backend-authoritative document"
    );
    assert_ne!(
        left["created"], right["created"],
        "exactly one caller creates and one idempotently observes"
    );

    let documents = store
        .db
        .list_knowledge_rich_documents(&workspace_id, None, None)
        .await
        .expect("canonical title list");
    let count = documents
        .iter()
        .filter(|document| {
            document
                .title
                .trim()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .eq_ignore_ascii_case("concurrent design note")
        })
        .count();
    assert_eq!(
        count, 1,
        "concurrent create leaves one canonical authority row"
    );
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_if_title_absent_rejects_preexisting_normalized_title_ambiguity() {
    let store = open_embedded_store()
        .await
        .expect("isolated embedded store is required for ambiguity proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    create_doc(&base, &http, &workspace_id, "Ambiguous   Design Note").await;
    create_doc(&base, &http, &workspace_id, "ambiguous design note").await;

    let mut body = doc_body(&workspace_id, "AMBIGUOUS DESIGN NOTE");
    body["create_if_title_absent"] = Value::Bool(true);
    let response = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "create-ambiguous",
        "operator",
    )
    .json(&body)
    .send()
    .await
    .expect("ambiguous create response");
    assert_eq!(response.status(), 409);
    let error: Value = response.json().await.expect("typed ambiguity body");
    assert_eq!(error["error"], "conflict");
    assert_eq!(error["detail"], "knowledge_rich_document_title_ambiguous");

    let documents = store
        .db
        .list_knowledge_rich_documents(&workspace_id, None, None)
        .await
        .expect("ambiguous title list");
    let count = documents
        .iter()
        .filter(|document| {
            document
                .title
                .trim()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .eq_ignore_ascii_case("ambiguous design note")
        })
        .count();
    assert_eq!(count, 2, "failed special create must not add a third row");
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// WP-KERNEL-012 MT-032: RichDocument <-> LoomBlock atomic projection and
// target-inbound backlink route.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt032_rich_documents_are_addressable_and_target_backlinks_are_inbound() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    let b = create_doc(&base, &http, &workspace_id, "MT032 Target B").await;
    let b_id = b["document"]["rich_document_id"]
        .as_str()
        .expect("B document id")
        .to_string();
    assert_eq!(b["document"]["block_id"].as_str(), Some(b_id.as_str()));

    let loaded_b = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{b_id}")),
        "mt032-load-b",
        "operator",
    )
    .send()
    .await
    .expect("load B");
    assert_eq!(loaded_b.status(), 200);
    let loaded_b: Value = loaded_b.json().await.expect("load B body");
    assert_eq!(loaded_b["document"]["block_id"], b_id);

    let a_body = json!({
        "workspace_id": workspace_id,
        "title": "MT032 Source A",
        "content_json": {
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{"type": "text", "text": "see [[MT032 Target B]]"}]
            }]
        }
    });
    let a_response = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt032-a",
        "operator",
    )
    .json(&a_body)
    .send()
    .await
    .expect("create A");
    assert_eq!(a_response.status(), 200);
    let a: Value = a_response.json().await.expect("A body");
    let a_id = a["document"]["rich_document_id"]
        .as_str()
        .expect("A document id")
        .to_string();

    let direct_inbound = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{b_id}/backlinks")),
        "mt032-direct-create-inbound",
        "operator",
    )
    .send()
    .await
    .expect("list direct-create inbound backlinks");
    assert_eq!(direct_inbound.status(), 200);
    let direct_inbound: Value = direct_inbound.json().await.expect("direct inbound body");
    assert!(direct_inbound["backlinks"]
        .as_array()
        .expect("direct inbound backlinks")
        .iter()
        .any(|row| row["source_document_id"] == a_id
            && row["source_title"] == "MT032 Source A"
            && row["target"] == b_id));

    let rebuild = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/{a_id}/backlinks")),
        "mt032-rebuild",
        "operator",
    )
    .send()
    .await
    .expect("rebuild A backlinks");
    assert_eq!(rebuild.status(), 200);
    let rebuilt: Value = rebuild.json().await.expect("rebuild body");
    assert!(rebuilt["backlinks"]
        .as_array()
        .expect("rebuilt backlinks")
        .iter()
        .any(|row| row["target"] == b_id));

    let inbound = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{b_id}/backlinks")),
        "mt032-inbound",
        "operator",
    )
    .send()
    .await
    .expect("list B inbound backlinks");
    assert_eq!(inbound.status(), 200);
    let inbound: Value = inbound.json().await.expect("inbound body");
    assert_eq!(inbound["source_document_id"], b_id);
    assert!(inbound["backlinks"]
        .as_array()
        .expect("backlinks array")
        .iter()
        .any(|row| row["source_document_id"] == a_id && row["target"] == b_id));

    // An ordinary wikilink title is promoted to a stable id only when the
    // target title is unambiguous in the workspace. Duplicate titles must
    // remain unresolved instead of silently corrupting either target's
    // inbound graph.
    let duplicate_one = create_doc(&base, &http, &workspace_id, "MT032 Duplicate").await;
    let duplicate_one_id = duplicate_one["document"]["rich_document_id"]
        .as_str()
        .expect("first duplicate id")
        .to_string();
    let duplicate_two = create_doc(&base, &http, &workspace_id, "MT032 Duplicate").await;
    let duplicate_two_id = duplicate_two["document"]["rich_document_id"]
        .as_str()
        .expect("second duplicate id")
        .to_string();
    let ambiguous_source_response = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt032-ambiguous-source",
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": "MT032 Ambiguous Source",
        "content_json": {
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{"type": "text", "text": "see [[MT032 Duplicate]]"}]
            }]
        }
    }))
    .send()
    .await
    .expect("create ambiguous source");
    assert_eq!(ambiguous_source_response.status(), 200);
    let ambiguous_source: Value = ambiguous_source_response
        .json()
        .await
        .expect("ambiguous source body");
    let ambiguous_source_id = ambiguous_source["document"]["rich_document_id"]
        .as_str()
        .expect("ambiguous source id")
        .to_string();
    let ambiguous_rebuild = headers_with_kind(
        http.post(format!(
            "{base}/knowledge/documents/{ambiguous_source_id}/backlinks"
        )),
        "mt032-ambiguous-rebuild",
        "operator",
    )
    .send()
    .await
    .expect("rebuild ambiguous backlinks");
    assert_eq!(ambiguous_rebuild.status(), 200);
    let ambiguous_rebuild: Value = ambiguous_rebuild
        .json()
        .await
        .expect("ambiguous rebuild body");
    assert!(ambiguous_rebuild["backlinks"]
        .as_array()
        .expect("ambiguous backlinks")
        .iter()
        .any(|row| row["target"] == "MT032 Duplicate"));
    for duplicate_id in [&duplicate_one_id, &duplicate_two_id] {
        let duplicate_inbound = headers_with_kind(
            http.get(format!(
                "{base}/knowledge/documents/{duplicate_id}/backlinks"
            )),
            "mt032-ambiguous-inbound",
            "operator",
        )
        .send()
        .await
        .expect("list duplicate inbound backlinks");
        assert_eq!(duplicate_inbound.status(), 200);
        let duplicate_inbound: Value = duplicate_inbound
            .json()
            .await
            .expect("duplicate inbound body");
        assert!(!duplicate_inbound["backlinks"]
            .as_array()
            .expect("duplicate inbound backlinks")
            .iter()
            .any(|row| row["source_document_id"] == ambiguous_source_id));
    }
    let delete_duplicate = headers_with_kind(
        http.delete(format!("{base}/knowledge/documents/{duplicate_one_id}")),
        "mt032-delete-one-duplicate",
        "operator",
    )
    .send()
    .await
    .expect("delete one duplicate");
    assert_eq!(delete_duplicate.status(), 200);
    let remaining_duplicate_inbound = headers_with_kind(
        http.get(format!(
            "{base}/knowledge/documents/{duplicate_two_id}/backlinks"
        )),
        "mt032-remaining-duplicate-inbound",
        "operator",
    )
    .send()
    .await
    .expect("list remaining duplicate inbound backlinks");
    assert_eq!(remaining_duplicate_inbound.status(), 200);
    let remaining_duplicate_inbound: Value = remaining_duplicate_inbound
        .json()
        .await
        .expect("remaining duplicate inbound body");
    assert!(remaining_duplicate_inbound["backlinks"]
        .as_array()
        .expect("remaining duplicate backlinks")
        .iter()
        .any(|row| {
            row["source_document_id"] == ambiguous_source_id && row["target"] == "MT032 Duplicate"
        }));

    let saved_content = json!({
        "type": "doc",
        "content": [{
            "type": "paragraph",
            "content": [
                {"type": "text", "text": "saved B "},
                {"type": "hsLink", "attrs": {
                    "refKind": "locus",
                    "refValue": "mt/MT-032-SEARCH-PROJECTION",
                    "label": "MT"
                }}
            ]
        }]
    });
    let save = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{b_id}/save")),
        "mt032-save",
        "operator",
    )
    .json(&json!({"expected_version": 1, "content_json": saved_content.clone()}))
    .send()
    .await
    .expect("save B");
    assert_eq!(save.status(), 200);
    let saved: Value = save.json().await.expect("save body");
    assert_eq!(saved["document"]["block_id"], b_id);
    let document_hash = saved["document"]["content_sha256"]
        .as_str()
        .expect("document hash")
        .to_string();

    let block = store
        .db
        .get_loom_block(&workspace_id, &b_id)
        .await
        .expect("same-id LoomBlock projection");
    assert_eq!(block.block_id, b_id);
    assert_eq!(block.content_hash.as_deref(), Some(document_hash.as_str()));

    let rename = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/{b_id}/rename")),
        "mt032-rename-b",
        "operator",
    )
    .json(&json!({"title": "MT032 Target B Renamed"}))
    .send()
    .await
    .expect("rename B");
    assert_eq!(rename.status(), 200);
    let renamed: Value = rename.json().await.expect("rename body");
    assert_eq!(renamed["document"]["block_id"], b_id);
    let projected_block = store
        .db
        .get_loom_block(&workspace_id, &b_id)
        .await
        .expect("renamed LoomBlock");
    assert_eq!(
        projected_block.title.as_deref(),
        Some("MT032 Target B Renamed")
    );

    let resave_a = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{a_id}/save")),
        "mt032-resave-after-target-rename",
        "operator",
    )
    .json(&json!({
        "expected_version": 1,
        "content_json": a_body["content_json"].clone()
    }))
    .send()
    .await
    .expect("resave source after target rename");
    assert_eq!(resave_a.status(), 200);
    let renamed_target_inbound = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{b_id}/backlinks")),
        "mt032-renamed-target-inbound",
        "operator",
    )
    .send()
    .await
    .expect("list renamed target inbound backlinks");
    assert_eq!(renamed_target_inbound.status(), 200);
    let renamed_target_inbound: Value = renamed_target_inbound
        .json()
        .await
        .expect("renamed target inbound body");
    assert!(renamed_target_inbound["backlinks"]
        .as_array()
        .expect("renamed target backlinks")
        .iter()
        .any(|row| row["source_document_id"] == a_id && row["target"] == b_id));

    let batch = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/batch")),
        "mt032-batch-block-id",
        "operator",
    )
    .json(&json!({
        "operations": [{
            "op": "set_authority_label",
            "document_id": b_id,
            "authority_label": "promoted"
        }]
    }))
    .send()
    .await
    .expect("batch stable block id");
    assert_eq!(batch.status(), 200);
    let batch: Value = batch.json().await.expect("batch body");
    assert_eq!(batch["results"][0]["block_id"], b_id);

    let local_model_create = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt032-local-model",
        "local_model",
    )
    .json(&doc_body(&workspace_id, "MT032 Local Model"))
    .send()
    .await
    .expect("local-model create");
    assert_eq!(local_model_create.status(), 200);

    let imported = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/import")),
        "mt032-import",
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": "MT032 Imported",
        "format": "markdown",
        "snippet": "# Imported\n\nbody [[MT032 Target B Renamed]]"
    }))
    .send()
    .await
    .expect("import document");
    assert_eq!(imported.status(), 200);
    let imported: Value = imported.json().await.expect("import body");
    let imported_id = imported["document"]["rich_document_id"]
        .as_str()
        .expect("imported document id");
    assert_eq!(imported["document"]["block_id"], imported_id);
    let imported_block = store
        .db
        .get_loom_block(&workspace_id, imported_id)
        .await
        .expect("one same-id imported block");
    assert_eq!(imported_block.block_id, imported_id);
    let imported_inbound = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{b_id}/backlinks")),
        "mt032-direct-import-inbound",
        "operator",
    )
    .send()
    .await
    .expect("list direct-import inbound backlinks");
    assert_eq!(imported_inbound.status(), 200);
    let imported_inbound: Value = imported_inbound.json().await.expect("import inbound body");
    assert!(imported_inbound["backlinks"]
        .as_array()
        .expect("import inbound backlinks")
        .iter()
        .any(|row| row["source_document_id"] == imported_id && row["target"] == b_id));
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test]
async fn mt032_loom_projection_failure_rolls_back_document_create() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let tables = [
        "knowledge_rich_documents",
        "knowledge_rich_document_versions",
        "loom_blocks",
        "loom_block_search_index",
        "knowledge_document_backlinks",
    ];
    let mut baseline = Vec::new();
    for table in tables {
        baseline.push((table, embedded_table_count(&store, table).await));
    }
    store
        .storage
        .test_set_rich_document_projection_failpoint(true)
        .await
        .expect("arm RichDocument projection failpoint");
    let failed = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt032-create-rollback",
        "operator",
    )
    .json(&doc_body(&workspace_id, "MT032 projection rollback"))
    .send()
    .await
    .expect("send failing create");
    assert_eq!(failed.status(), 500);
    store
        .storage
        .test_set_rich_document_projection_failpoint(false)
        .await
        .expect("reset RichDocument projection failpoint");
    for (table, expected) in baseline {
        assert_eq!(
            embedded_table_count(&store, table).await,
            expected,
            "{table} must not retain a partial create"
        );
    }
    let retried = create_doc(&base, &http, &workspace_id, "MT032 projection rollback").await;
    let document_id = retried["document"]["rich_document_id"]
        .as_str()
        .expect("retried document id");
    assert!(store
        .db
        .get_loom_block(&workspace_id, document_id)
        .await
        .is_ok());
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// MT-032 same-id wrong-type LoomBlock collision.
///
/// The PostgreSQL-era proof corrupted the same-id LoomBlock's `content_type`
/// through a test seam and expected the save transaction to detect the
/// collision (409). The embedded SurrealDB authority makes that corruption
/// state unrepresentable instead of merely detectable: `loom_blocks.
/// source_rich_document_id` asserts `content_type = 'note'` and the MT-109
/// `mt109_loom_source_integrity` event refuses to retype or unlink a block
/// that projects a live RichDocument. The proof therefore asserts the stronger
/// property: the corruption itself is refused by the store, the document and
/// its version history are untouched, and a save afterwards still succeeds.
#[tokio::test]
async fn mt032_save_rejects_same_workspace_wrong_type_projection_collision() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "MT032 Loom collision").await;
    let document_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("collision document id")
        .to_owned();
    let corruption = store
        .storage
        .test_set_rich_document_loom_identity(&document_id, LoomBlockContentType::File)
        .await
        .expect_err("the store must refuse a wrong-type same-id LoomBlock for a live RichDocument");
    let corruption = corruption.to_string();
    assert!(
        corruption.contains("source_rich_document_id")
            || corruption.contains("HSK-MT109-LOOM-SOURCE"),
        "collision must be refused by the schema/source-integrity authority, got {corruption}"
    );
    let retained = store
        .db
        .get_knowledge_rich_document(&document_id)
        .await
        .expect("read retained document")
        .expect("document remains live");
    assert_eq!(retained.doc_version, 1);
    assert_eq!(
        store
            .db
            .count_knowledge_rich_document_versions(&document_id)
            .await
            .expect("count retained versions"),
        1
    );
    let content = json!({"type": "doc", "content": [{
        "type": "paragraph", "content": [{"type": "text", "text": "identity intact"}]
    }]});
    let save = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{document_id}/save")),
        "mt032-intact-loom-type",
        "operator",
    )
    .json(&json!({"expected_version": 1, "content_json": content}))
    .send()
    .await
    .expect("save after refused corruption");
    assert_eq!(save.status(), 200);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test]
async fn mt032_save_and_rename_reject_search_projection_identity_collisions() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let foreign_workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "MT032 search collision").await;
    let document_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("search collision document id")
        .to_owned();
    let content = json!({"type": "doc", "content": [{
        "type": "paragraph", "content": [{"type": "text", "text": "collision save"}]
    }]});

    for (collision_workspace, collision_type) in [
        (workspace_id.as_str(), LoomBlockContentType::File),
        (foreign_workspace_id.as_str(), LoomBlockContentType::Note),
    ] {
        store
            .storage
            .test_set_rich_document_search_identity(
                &document_id,
                collision_workspace,
                collision_type,
            )
            .await
            .expect("seed search identity collision");
        let save = headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{document_id}/save")),
            "mt032-search-collision-save",
            "operator",
        )
        .json(&json!({"expected_version": 1, "content_json": content.clone()}))
        .send()
        .await
        .expect("send collision save");
        assert_eq!(save.status(), 409);
        let rename = headers_with_kind(
            http.post(format!("{base}/knowledge/documents/{document_id}/rename")),
            "mt032-search-collision-rename",
            "operator",
        )
        .json(&json!({"title": "must not persist"}))
        .send()
        .await
        .expect("send collision rename");
        assert_eq!(rename.status(), 409);
        let retained = store
            .db
            .get_knowledge_rich_document(&document_id)
            .await
            .expect("read retained collision document")
            .expect("collision document remains live");
        assert_eq!(retained.doc_version, 1);
        assert_eq!(retained.title, "MT032 search collision");
        store
            .storage
            .test_set_rich_document_search_identity(
                &document_id,
                &workspace_id,
                LoomBlockContentType::Note,
            )
            .await
            .expect("restore search identity");
    }
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test]
async fn mt032_delete_rejects_search_projection_identity_collisions_atomically() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let foreign_workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "MT032 delete collision").await;
    let document_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("delete collision document id")
        .to_owned();
    for (collision_workspace, collision_type) in [
        (workspace_id.as_str(), LoomBlockContentType::File),
        (foreign_workspace_id.as_str(), LoomBlockContentType::Note),
    ] {
        store
            .storage
            .test_set_rich_document_search_identity(
                &document_id,
                collision_workspace,
                collision_type,
            )
            .await
            .expect("seed delete search collision");
        let failed = headers_with_kind(
            http.delete(format!("{base}/knowledge/documents/{document_id}")),
            "mt032-delete-search-collision",
            "operator",
        )
        .send()
        .await
        .expect("send collision delete");
        assert_eq!(failed.status(), 409);
        assert!(store
            .db
            .get_knowledge_rich_document(&document_id)
            .await
            .expect("read retained delete collision document")
            .is_some());
        assert!(store
            .db
            .get_loom_block(&workspace_id, &document_id)
            .await
            .is_ok());
        let delete_receipts = store
            .db
            .list_kernel_events_for_aggregate("knowledge_rich_document", &document_id)
            .await
            .expect("read collision delete receipts")
            .into_iter()
            .filter(|event| event.event_type.as_str() == "KNOWLEDGE_RICH_DOCUMENT_DELETED")
            .count();
        assert_eq!(delete_receipts, 0);
        store
            .storage
            .test_set_rich_document_search_identity(
                &document_id,
                &workspace_id,
                LoomBlockContentType::Note,
            )
            .await
            .expect("restore delete search identity");
    }
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt032_idempotent_save_projects_body_once_and_replays_without_writes() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "MT032 Idempotent").await;
    let document_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("idempotent document id")
        .to_string();
    let content = json!({
        "type": "doc",
        "content": [{
            "type": "paragraph",
            "content": [{"type": "text", "text": "idempotent projected body"}]
        }]
    });
    let first = store
        .db
        .save_knowledge_rich_document_version_idempotent(
            "mt032-idempotent-save-key",
            &document_id,
            1,
            content.clone(),
            None,
            None,
            None,
        )
        .await
        .expect("first idempotent save");
    assert!(!first.replayed);
    assert_eq!(first.value.doc_version, 2);
    assert_eq!(first.value.block_id, document_id);

    let replay = store
        .db
        .save_knowledge_rich_document_version_idempotent(
            "mt032-idempotent-save-key",
            &document_id,
            1,
            content,
            None,
            None,
            None,
        )
        .await
        .expect("replayed idempotent save");
    assert!(replay.replayed);
    assert_eq!(replay.value.doc_version, 2);
    assert_eq!(replay.value.content_sha256, first.value.content_sha256);

    let block = store
        .db
        .get_loom_block(&workspace_id, &document_id)
        .await
        .expect("idempotent Loom projection");
    assert_eq!(
        block.content_hash.as_deref(),
        Some(first.value.content_sha256.as_str())
    );
    assert_eq!(
        block.derived.full_text_index.as_deref(),
        Some("idempotent projected body")
    );
    let version_count = store
        .db
        .count_knowledge_rich_document_versions(&document_id)
        .await
        .expect("idempotent version count");
    assert_eq!(version_count, 2);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test]
async fn mt032_markdown_import_bridge_failure_rolls_back_and_retry_creates_one() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let tables = [
        "knowledge_rich_documents",
        "knowledge_rich_document_versions",
        "loom_blocks",
        "loom_block_search_index",
    ];
    let mut baseline = Vec::new();
    for table in tables {
        baseline.push((table, embedded_table_count(&store, table).await));
    }
    let request = json!({
        "workspace_id": workspace_id,
        "title": "MT032 import rollback",
        "format": "markdown",
        "snippet": "# Imported rollback\n\nbody"
    });
    store
        .storage
        .test_set_rich_document_projection_failpoint(true)
        .await
        .expect("arm import projection failpoint");
    let failed = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/import")),
        "mt032-import-rollback",
        "operator",
    )
    .json(&request)
    .send()
    .await
    .expect("send failing import");
    assert_eq!(failed.status(), 500);
    store
        .storage
        .test_set_rich_document_projection_failpoint(false)
        .await
        .expect("reset import projection failpoint");
    for (table, expected) in baseline {
        assert_eq!(
            embedded_table_count(&store, table).await,
            expected,
            "{table} must roll back with the failed import"
        );
    }
    let retry = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/import")),
        "mt032-import-retry",
        "operator",
    )
    .json(&request)
    .send()
    .await
    .expect("retry import");
    assert_eq!(retry.status(), 200);
    let retry: Value = retry.json().await.expect("retry import body");
    let document_id = retry["document"]["rich_document_id"]
        .as_str()
        .expect("retry import document id");
    assert!(store
        .db
        .get_loom_block(&workspace_id, document_id)
        .await
        .is_ok());
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt032_save_delete_and_backlink_rebuild_delete_races_do_not_resurrect() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let updated_content = json!({"type": "doc", "content": [{
        "type": "paragraph", "content": [{"type": "text", "text": "race update"}]
    }]});

    let save_first = create_doc(&base, &http, &workspace_id, "MT032 save waits").await;
    let save_first_id = save_first["document"]["rich_document_id"]
        .as_str()
        .expect("save-waits document id")
        .to_owned();
    docs_api::test_arm_document_pause(
        &save_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::SaveBeforeMutation,
    );
    let save_http = http.clone();
    let save_base = base.clone();
    let save_id = save_first_id.clone();
    let save_content = updated_content.clone();
    let waiting_save = tokio::spawn(async move {
        headers_with_kind(
            save_http.put(format!("{save_base}/knowledge/documents/{save_id}/save")),
            "mt032-waiting-save",
            "operator",
        )
        .json(&json!({"expected_version": 1, "content_json": save_content}))
        .send()
        .await
        .expect("waiting save response")
    });
    docs_api::test_wait_for_document_pause(
        &save_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::SaveBeforeMutation,
    )
    .await;
    let deleted = headers_with_kind(
        http.delete(format!("{base}/knowledge/documents/{save_first_id}")),
        "mt032-delete-before-save",
        "operator",
    )
    .send()
    .await
    .expect("delete before waiting save");
    assert_eq!(deleted.status(), 200);
    docs_api::test_release_document_pause(
        &save_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::SaveBeforeMutation,
    );
    assert_eq!(
        waiting_save
            .await
            .expect("waiting save task joins")
            .status(),
        404,
        "a stale queued save must not resurrect a deleted document"
    );

    let delete_first = create_doc(&base, &http, &workspace_id, "MT032 delete waits").await;
    let delete_first_id = delete_first["document"]["rich_document_id"]
        .as_str()
        .expect("delete-waits document id")
        .to_owned();
    docs_api::test_arm_document_pause(
        &delete_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::DeleteBeforeMutation,
    );
    let delete_http = http.clone();
    let delete_base = base.clone();
    let delete_id = delete_first_id.clone();
    let waiting_delete = tokio::spawn(async move {
        headers_with_kind(
            delete_http.delete(format!("{delete_base}/knowledge/documents/{delete_id}")),
            "mt032-waiting-delete",
            "operator",
        )
        .send()
        .await
        .expect("waiting delete response")
    });
    docs_api::test_wait_for_document_pause(
        &delete_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::DeleteBeforeMutation,
    )
    .await;
    let saved = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{delete_first_id}/save")),
        "mt032-save-before-delete",
        "operator",
    )
    .json(&json!({"expected_version": 1, "content_json": updated_content.clone()}))
    .send()
    .await
    .expect("save before waiting delete");
    assert_eq!(saved.status(), 200);
    docs_api::test_release_document_pause(
        &delete_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::DeleteBeforeMutation,
    );
    assert_eq!(
        waiting_delete
            .await
            .expect("waiting delete task joins")
            .status(),
        409,
        "a delete with a stale predecessor snapshot must not erase the committed save"
    );
    let retained = store
        .db
        .get_knowledge_rich_document(&delete_first_id)
        .await
        .expect("read save-before-delete document")
        .expect("save-before-delete document remains live");
    assert_eq!(retained.doc_version, 2);

    let rebuild_first = create_doc(&base, &http, &workspace_id, "MT032 rebuild waits").await;
    let rebuild_first_id = rebuild_first["document"]["rich_document_id"]
        .as_str()
        .expect("rebuild-waits document id")
        .to_owned();
    docs_api::test_arm_document_pause(
        &rebuild_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::BacklinkRebuildBeforeMutation,
    );
    let rebuild_http = http.clone();
    let rebuild_base = base.clone();
    let rebuild_id = rebuild_first_id.clone();
    let waiting_rebuild = tokio::spawn(async move {
        headers_with_kind(
            rebuild_http.post(format!(
                "{rebuild_base}/knowledge/documents/{rebuild_id}/backlinks"
            )),
            "mt032-waiting-rebuild",
            "operator",
        )
        .send()
        .await
        .expect("waiting rebuild response")
    });
    docs_api::test_wait_for_document_pause(
        &rebuild_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::BacklinkRebuildBeforeMutation,
    )
    .await;
    let rebuild_deleted = headers_with_kind(
        http.delete(format!("{base}/knowledge/documents/{rebuild_first_id}")),
        "mt032-delete-before-rebuild",
        "operator",
    )
    .send()
    .await
    .expect("delete before waiting rebuild");
    assert_eq!(rebuild_deleted.status(), 200);
    docs_api::test_release_document_pause(
        &rebuild_first_id,
        docs_api::KnowledgeDocumentTestPausePoint::BacklinkRebuildBeforeMutation,
    );
    assert_eq!(
        waiting_rebuild
            .await
            .expect("waiting rebuild task joins")
            .status(),
        404,
        "a stale queued backlink rebuild must not recreate deleted projections"
    );
    assert!(
        store
            .db
            .list_knowledge_document_backlinks_from(&rebuild_first_id)
            .await
            .expect("read post-delete backlink projection")
            .is_empty(),
        "deleted document backlinks must remain absent"
    );

    let cleanup = headers_with_kind(
        http.delete(format!("{base}/knowledge/documents/{delete_first_id}")),
        "mt032-delete-after-stale-delete",
        "operator",
    )
    .send()
    .await
    .expect("fresh cleanup delete");
    assert_eq!(cleanup.status(), 200);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[allow(dead_code)]
const MT141_MIGRATION_0343_DISPOSITION: &str =
    "RETIRED migration 0343: schema.surql lines under \
     `0343_knowledge_rich_document_loom_projection` explicitly omit legacy backfill DML because \
     embedded bootstrap opens an empty latest-schema database; current projection identity is proved \
     by loom_blocks and loom_block_search_index schema plus the atomic runtime create/save transactions.";

#[allow(dead_code)]
const MT141_MIGRATION_0347_DISPOSITION: &str =
    "RETIRED migration 0347: current schema.surql defines knowledge_document_backlinks.workspace_id \
     as record<workspaces>, source_document_id as record<knowledge_rich_documents>, and target as the \
     stable string target; current same-workspace Loom resolution is runtime behavior in \
     knowledge::resolve_backlink_rows, while cross-workspace Loom ids are dropped before persistence.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt032_delete_is_atomic_and_removes_canvas_references() {
    let store = open_embedded_store()
        .await
        .expect("MT-032 requires an isolated embedded store");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let target = create_doc(&base, &http, &workspace_id, "MT032 Delete Target").await;
    let document_id = target["document"]["rich_document_id"]
        .as_str()
        .expect("delete target id")
        .to_owned();

    let referrer_response = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt032-delete-referrer",
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": "MT032 Delete Referrer",
        "content_json": {
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{
                    "type": "hsLink",
                    "attrs": {
                        "refKind": "note",
                        "refValue": document_id,
                        "label": "MT032 Delete Target"
                    }
                }]
            }]
        }
    }))
    .send()
    .await
    .expect("create delete referrer");
    assert_eq!(referrer_response.status(), 200);
    let referrer: Value = referrer_response
        .json()
        .await
        .expect("delete referrer body");
    let referrer_id = referrer["document"]["rich_document_id"]
        .as_str()
        .expect("delete referrer id")
        .to_owned();

    let rebuilt = headers_with_kind(
        http.post(format!(
            "{base}/knowledge/documents/{referrer_id}/backlinks"
        )),
        "mt032-delete-referrer-rebuild",
        "operator",
    )
    .send()
    .await
    .expect("rebuild delete referrer backlinks");
    assert_eq!(rebuilt.status(), 200);
    let projected = store
        .db
        .list_knowledge_document_backlinks_from(&referrer_id)
        .await
        .expect("projected delete-target backlink");
    let relationship_id = projected
        .iter()
        .find(|row| row.target == document_id)
        .expect("stable delete-target relationship")
        .relationship_id
        .clone();

    // Recreate the former independently-owned edge collision through public
    // typed APIs only. Rebuild must fail atomically without deleting or
    // overwriting the independent edge.
    let write_ctx = WriteContext::human(Some("mt032-delete-proof".to_owned()));
    store
        .db
        .delete_loom_edge(&write_ctx, &workspace_id, &relationship_id)
        .await
        .expect("remove projector-owned edge before collision setup");
    store
        .db
        .replace_knowledge_document_backlinks(&referrer_id, Vec::new())
        .await
        .expect("remove rebuildable backlink before collision setup");
    store
        .db
        .create_loom_edge(
            &write_ctx,
            NewLoomEdge {
                edge_id: Some(relationship_id.clone()),
                workspace_id: workspace_id.clone(),
                source_block_id: referrer_id.clone(),
                target_block_id: document_id.clone(),
                edge_type: LoomEdgeType::Mention,
                created_by: LoomEdgeCreatedBy::User,
                crdt_site_id: None,
                source_anchor: None,
            },
        )
        .await
        .expect("create independently-owned collision edge");
    let collision_rebuild = headers_with_kind(
        http.post(format!(
            "{base}/knowledge/documents/{referrer_id}/backlinks"
        )),
        "mt032-independent-edge-collision",
        "operator",
    )
    .send()
    .await
    .expect("rebuild against independently-owned edge collision");
    assert_eq!(collision_rebuild.status(), 409);
    assert!(
        store
            .db
            .list_knowledge_document_backlinks_from(&referrer_id)
            .await
            .expect("collision rollback backlink state")
            .is_empty(),
        "failed rebuild must roll its backlink insert back"
    );
    let independent_edges = store
        .db
        .list_loom_edges_for_block(&workspace_id, &referrer_id)
        .await
        .expect("independent collision edge readback");
    assert!(
        independent_edges.iter().any(|edge| {
            edge.edge_id == relationship_id
                && edge.source_block_id == referrer_id
                && edge.target_block_id == document_id
                && edge.created_by == LoomEdgeCreatedBy::User
        }),
        "failed rebuild must preserve the independently-owned edge"
    );
    store
        .db
        .delete_loom_edge(&write_ctx, &workspace_id, &relationship_id)
        .await
        .expect("remove independent collision fixture");
    let restored = headers_with_kind(
        http.post(format!(
            "{base}/knowledge/documents/{referrer_id}/backlinks"
        )),
        "mt032-restore-owned-edge",
        "operator",
    )
    .send()
    .await
    .expect("restore projector-owned edge");
    assert_eq!(restored.status(), 200);

    // The cleanup must exercise the owner's real board grant, not a root-only fixture.
    let (loom_base, loom_http, loom_server) = loom_server(&store, &account).await;
    let canvas_response = headers_with_kind(
        loom_http.post(format!(
            "{loom_base}/workspaces/{workspace_id}/loom/canvas-boards"
        )),
        "mt032-delete-canvas-create",
        "operator",
    )
    .json(&json!({"title": "MT032 Delete Canvas"}))
    .send()
    .await
    .expect("create owner-authorized delete canvas");
    assert_eq!(canvas_response.status(), 200);
    let canvas_block: handshake_core::storage::LoomCanvasBoard =
        canvas_response.json().await.expect("owner canvas response");
    let placement_response = headers_with_kind(
        loom_http.post(format!(
            "{loom_base}/workspaces/{workspace_id}/loom/canvas-boards/{}/placements",
            canvas_block.block_id,
        )),
        "mt032-delete-canvas-place",
        "operator",
    )
    .json(&json!({"placed_block_id": document_id, "x": 0.0, "y": 0.0, "w": 320.0, "h": 180.0}))
    .send()
    .await
    .expect("place delete target through owner route");
    assert_eq!(placement_response.status(), 200);
    let placement: handshake_core::storage::LoomCanvasPlacement = placement_response
        .json()
        .await
        .expect("owner placement response");
    loom_server.shutdown().await;
    let source_before = store
        .db
        .get_knowledge_source_by_document_id(&workspace_id, &document_id)
        .await
        .expect("delete target source lookup")
        .expect("delete target is indexed");
    assert!(!source_before.stale);

    let deleted = headers_with_kind(
        http.delete(format!("{base}/knowledge/documents/{document_id}")),
        "mt032-delete-success",
        "operator",
    )
    .send()
    .await
    .expect("delete with dependency cleanup");
    assert_eq!(deleted.status(), 200);
    let deleted: Value = deleted.json().await.expect("delete response");
    assert_eq!(deleted["loom_block_deleted"], true);
    assert_eq!(deleted["source_marked_stale"], true);
    let receipt_id = deleted["deleted_receipt_event_id"]
        .as_str()
        .expect("delete receipt id");

    let inspector = store.storage.test_inspector();
    let documents = inspector
        .table_selector("knowledge_rich_documents")
        .await
        .expect("rich-document table selector");
    let tombstone = inspector
        .project(
            &documents,
            &[
                documents.field("deleted_at").expect("deleted_at field"),
                documents
                    .field("deleted_receipt_event_id")
                    .expect("delete receipt field"),
            ],
            RowFilter::IdEquals(document_id.clone()),
        )
        .await
        .expect("tombstone projection");
    assert_eq!(tombstone.len(), 1, "authority row remains as one tombstone");
    assert!(!tombstone[0].values["deleted_at"].is_null());
    assert!(!tombstone[0].values["deleted_receipt_event_id"].is_null());

    let loom_blocks = inspector
        .table_selector("loom_blocks")
        .await
        .expect("LoomBlock table selector");
    assert_eq!(
        inspector
            .row_count(&loom_blocks, RowFilter::IdEquals(document_id.clone()))
            .await
            .expect("deleted LoomBlock count"),
        0
    );
    let placements = inspector
        .table_selector("loom_canvas_placements")
        .await
        .expect("canvas placement table selector");
    assert_eq!(
        inspector
            .row_count(
                &placements,
                RowFilter::IdEquals(placement.placement_id.clone()),
            )
            .await
            .expect("deleted placement count"),
        0
    );
    assert!(
        store
            .db
            .get_knowledge_rich_document(&document_id)
            .await
            .expect("deleted document readback")
            .is_none(),
        "tombstone must not remain live"
    );
    let source_after = store
        .db
        .get_knowledge_source_by_document_id(&workspace_id, &document_id)
        .await
        .expect("deleted source lookup")
        .expect("deleted source remains auditable");
    assert!(source_after.stale);
    assert!(store
        .db
        .list_knowledge_document_backlinks_from(&referrer_id)
        .await
        .expect("deleted-target backlink cleanup")
        .is_empty());
    assert!(store
        .db
        .list_loom_edges_for_block(&workspace_id, &referrer_id)
        .await
        .expect("deleted-target Loom edge cleanup")
        .iter()
        .all(|edge| edge.target_block_id != document_id));
    let board = store
        .db
        .get_canvas_board(&workspace_id, &canvas_block.block_id)
        .await
        .expect("canvas readback after target deletion");
    assert!(
        board
            .placements
            .iter()
            .all(|row| row.placement_id != placement.placement_id),
        "atomic delete must remove every canvas reference to the target"
    );
    let events = store
        .db
        .list_kernel_events_for_aggregate("knowledge_rich_document", &document_id)
        .await
        .expect("delete EventLedger readback");
    assert!(events.iter().any(|event| event.event_id == receipt_id));

    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// MT-158 adversarial-v2: actor-kind fail-closed boundary.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt158_missing_actor_kind_is_least_privileged_never_system() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt158_missing_actor_kind...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    let created = create_doc(&base, &http, &workspace_id, "Boundary").await;
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();

    // ABSENT actor-kind header on a CREATE (write) -> 403, never a system
    // write. Before the hardening this fell open to `system` (full access).
    let resp = identity_headers(
        http.post(format!("{base}/knowledge/documents")),
        "no-kind-create",
    )
    .json(&doc_body(&workspace_id, "Sneak"))
    .send()
    .await
    .expect("send");
    assert_eq!(
        resp.status(),
        403,
        "create without x-hsk-actor-kind must be denied"
    );
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"], "forbidden");
    assert_eq!(body["reason"], "unauthenticated_write_denied");

    // ABSENT actor-kind on a SAVE (write) -> 403 and the document is unchanged.
    let resp = identity_headers(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "no-kind-save",
    )
    .json(&json!({
        "expected_version": 1,
        "content_json": {"type": "doc", "content": [
            { "type": "paragraph", "content": [{ "type": "text", "text": "tampered" }] }
        ]}
    }))
    .send()
    .await
    .expect("send");
    assert_eq!(
        resp.status(),
        403,
        "save without x-hsk-actor-kind must be denied"
    );

    // ABSENT actor-kind on rename / move / backlink-rebuild -> all denied.
    let resp = identity_headers(
        http.post(format!("{base}/knowledge/documents/{doc_id}/rename")),
        "no-kind-rename",
    )
    .json(&json!({"title": "Hijacked"}))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 403);
    let resp = identity_headers(
        http.post(format!("{base}/knowledge/documents/{doc_id}/backlinks")),
        "no-kind-index",
    )
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 403, "index without kind must be denied");

    // The least-privileged caller can still READ (attributable read law).
    let resp = identity_headers(
        http.get(format!("{base}/knowledge/documents/{doc_id}")),
        "no-kind-read",
    )
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200, "read stays available without a kind");
    let body: Value = resp.json().await.expect("json");
    // The document content was NOT tampered by the denied save.
    assert_eq!(
        body["document"]["content_json"]["content"][0]["content"][0]["text"],
        "hello"
    );
    assert_eq!(body["document"]["doc_version"], 1);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt158_cloud_model_cannot_write_and_bogus_kind_is_rejected() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt158_cloud_model...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "CloudBoundary").await;
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();

    // cloud_model write -> 403 with the stable reason code.
    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "cloud-save",
        "cloud_model",
    )
    .json(&json!({
        "expected_version": 1,
        "content_json": {"type": "doc", "content": []}
    }))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 403, "cloud_model write must be denied");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["reason"], "cloud_model_write_denied");

    // cloud_model create -> 403 too (no document authoring).
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "cloud-create",
        "cloud_model",
    )
    .json(&doc_body(&workspace_id, "CloudDoc"))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 403);

    // A bogus asserted kind is a 400 (strict vocabulary), never a coercion.
    for bogus in ["root", "SYSTEM", "model_adapter", "admin"] {
        let resp = headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
            "bogus",
            bogus,
        )
        .json(&json!({
            "expected_version": 1,
            "content_json": {"type": "doc", "content": []}
        }))
        .send()
        .await
        .expect("send");
        assert_eq!(
            resp.status(),
            400,
            "bogus actor kind `{bogus}` must be rejected"
        );
    }

    // cloud_model can still read (the allowed half of its matrix row).
    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}")),
        "cloud-read",
        "cloud_model",
    )
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// MT-151 adversarial-v2: import -> load -> save -> export round-trips.
// ---------------------------------------------------------------------------

/// Drive one full import -> load -> save -> export cycle through the real
/// routes and return (document_id, loaded body). Before the ImportedRaw
/// hardening, the LOAD step 400'd for any imported HTML/table document.
async fn import_roundtrip(
    base: &str,
    http: &reqwest::Client,
    workspace_id: &str,
    label: &str,
    format: &str,
    snippet: &str,
) -> (String, Value) {
    // IMPORT.
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/import")),
        label,
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": format!("Imported {label}"),
        "format": format,
        "snippet": snippet,
    }))
    .send()
    .await
    .expect("import send");
    assert_eq!(resp.status(), 200, "import must succeed");
    let imported: Value = resp.json().await.expect("import json");
    let doc_id = imported["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();

    // LOAD (typed block tree) — the adversarial-v2 finding: this was a 400.
    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}")),
        label,
        "operator",
    )
    .send()
    .await
    .expect("load send");
    assert_eq!(
        resp.status(),
        200,
        "imported {format} document must LOAD through the typed API"
    );
    let loaded: Value = resp.json().await.expect("load json");
    assert_eq!(loaded["tree"]["schema_matches"], true);

    // BLOCKS endpoint loads too.
    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}/blocks")),
        label,
        "operator",
    )
    .send()
    .await
    .expect("blocks send");
    assert_eq!(resp.status(), 200, "blocks endpoint must load");

    // SAVE the loaded content back (v1 -> v2): the round-trip must validate.
    let content = loaded["document"]["content_json"].clone();
    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        label,
        "operator",
    )
    .json(&json!({"expected_version": 1, "content_json": content}))
    .send()
    .await
    .expect("save send");
    assert_eq!(resp.status(), 200, "imported document must SAVE");
    let saved: Value = resp.json().await.expect("save json");
    assert_eq!(saved["document"]["doc_version"], 2);
    assert_eq!(
        saved["document"]["content_json"], loaded["document"]["content_json"],
        "save round-trip is lossless"
    );

    // EXPORT projections (markdown + html) — render, never 400.
    for proj in ["markdown", "html"] {
        let resp = headers_with_kind(
            http.get(format!(
                "{base}/knowledge/documents/{doc_id}/projection?format={proj}"
            )),
            label,
            "operator",
        )
        .send()
        .await
        .expect("projection send");
        assert_eq!(
            resp.status(),
            200,
            "imported {format} document must EXPORT as {proj}"
        );
    }
    (doc_id, loaded)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt151_imported_html_document_roundtrips_load_save_export() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt151_imported_html...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    let html = "<h1>Doc</h1><table><tr><td>cell</td></tr></table>";
    let (doc_id, loaded) =
        import_roundtrip(&base, &http, &workspace_id, "html", "html", html).await;

    // The importedRaw block is present in the typed tree with its source.
    let blocks = loaded["tree"]["blocks"].as_array().expect("blocks");
    assert!(
        blocks.iter().any(|b| b["kind"] == "imported_raw"),
        "typed tree exposes the imported_raw block: {blocks:?}"
    );

    // The markdown export carries the captured source INERT (fenced).
    let resp = headers_with_kind(
        http.get(format!(
            "{base}/knowledge/documents/{doc_id}/projection?format=markdown"
        )),
        "html-md",
        "operator",
    )
    .send()
    .await
    .expect("send");
    let body: Value = resp.json().await.expect("json");
    let content = body["projection"]["content"].as_str().expect("content");
    assert!(
        content.contains("```html") && content.contains("<table>"),
        "markdown export fences the imported source: {content}"
    );
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// MT-152 adversarial-v2: the save path validates + persists content embeds.
// ---------------------------------------------------------------------------

fn doc_with_embed(workspace_id: &str, title: &str, target: &str) -> Value {
    json!({
        "workspace_id": workspace_id,
        "title": title,
        "content_json": {
            "type": "doc",
            "content": [
                { "type": "paragraph", "content": [{ "type": "text", "text": "intro" }] },
                { "type": "image", "attrs": { "target": target },
                  "content": [{ "type": "text", "text": "diagram" }] }
            ]
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt152_save_path_validates_and_persists_content_embeds() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt152_save_path...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    // CREATE with a valid typed embed target -> the side table is synced.
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "embed-create",
        "operator",
    )
    .json(&doc_with_embed(&workspace_id, "Embeds", "KMED-ok"))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let created: Value = resp.json().await.expect("json");
    assert_eq!(
        created["embeds_persisted"], 1,
        "create syncs the embed table"
    );
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();

    let list_embeds = |label: &'static str| {
        headers_with_kind(
            http.get(format!("{base}/knowledge/documents/{doc_id}/embeds")),
            label,
            "operator",
        )
        .send()
    };
    let body: Value = list_embeds("e1")
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let embeds = body["embeds"].as_array().expect("embeds");
    assert_eq!(embeds.len(), 1);
    assert_eq!(embeds[0]["ref_value"], "KMED-ok");
    assert_eq!(embeds[0]["ref_kind"], "media");

    // SAVE v2 with two embeds (media id + https url) -> table resyncs to 2.
    let v2 = json!({
        "type": "doc",
        "content": [
            { "type": "image", "attrs": { "target": "KMED-ok" },
              "content": [{ "type": "text", "text": "diagram" }] },
            { "type": "video", "attrs": { "src": "https://cdn.example/clip.mp4" },
              "content": [{ "type": "text", "text": "clip" }] }
        ]
    });
    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "embed-save2",
        "operator",
    )
    .json(&json!({"expected_version": 1, "content_json": v2}))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let saved: Value = resp.json().await.expect("json");
    assert_eq!(saved["embeds_persisted"], 2);
    let body: Value = list_embeds("e2")
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let embeds = body["embeds"].as_array().expect("embeds");
    assert_eq!(embeds.len(), 2);
    assert!(embeds
        .iter()
        .any(|e| e["ref_kind"] == "url" && e["ref_value"] == "https://cdn.example/clip.mp4"));

    // SAVE with a dangerous embed target -> 400 BEFORE commit; version stays 2.
    for bad in [
        "javascript:alert(1)",
        "JaVa\tScRiPt:alert(1)",
        "data:text/html,<script>",
        "C:\\secrets\\x.png",
        "/etc/passwd",
        "file:///etc/passwd",
    ] {
        let v3 = json!({
            "type": "doc",
            "content": [
                { "type": "image", "attrs": { "target": bad },
                  "content": [{ "type": "text", "text": "evil" }] }
            ]
        });
        let resp = headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
            "embed-bad",
            "operator",
        )
        .json(&json!({"expected_version": 2, "content_json": v3}))
        .send()
        .await
        .expect("send");
        assert_eq!(
            resp.status(),
            400,
            "embed target `{bad}` must reject the save fail-closed"
        );
    }
    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}")),
        "embed-check",
        "operator",
    )
    .send()
    .await
    .expect("send");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(
        body["document"]["doc_version"], 2,
        "rejected saves never committed"
    );

    // SAVE v3 with NO embeds -> the side table empties (true sync, no drift).
    let v3 = json!({
        "type": "doc",
        "content": [
            { "type": "paragraph", "content": [{ "type": "text", "text": "no embeds left" }] }
        ]
    });
    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "embed-save3",
        "operator",
    )
    .json(&json!({"expected_version": 2, "content_json": v3}))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = list_embeds("e3")
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    assert_eq!(body["embeds"].as_array().expect("embeds").len(), 0);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt246_save_rejects_cross_document_crdt_id() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt246_save_rejects_cross_document_crdt_id: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "CRDT Boundary").await;
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();
    let expected_crdt_id = doc_id.replacen("KRD-", "KCRDT-", 1);

    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "crdt-bad-save",
        "operator",
    )
    .json(&json!({
        "expected_version": 1,
        "content_json": {"type": "doc", "content": []},
        "crdt_document_id": "KCRDT-ffffffffffffffffffffffffffffffff"
    }))
    .send()
    .await
    .expect("send");
    assert_eq!(
        resp.status(),
        400,
        "save must reject a CRDT id that does not belong to this rich document"
    );

    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "crdt-good-save",
        "operator",
    )
    .json(&json!({
        "expected_version": 1,
        "content_json": {"type": "doc", "content": []},
        "crdt_document_id": expected_crdt_id
    }))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200, "canonical CRDT id should save");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["document"]["crdt_document_id"], expected_crdt_id);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// MT-156 adversarial-v2: history is paginated and omits version bodies.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt156_history_is_paginated_and_omits_version_bodies() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt156_history...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let created = create_doc(&base, &http, &workspace_id, "History").await;
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();

    // Build 5 versions (v1 from create + 4 saves with distinct bodies).
    for v in 1..=4i64 {
        let resp = headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
            "hist-save",
            "operator",
        )
        .json(&json!({
            "expected_version": v,
            "content_json": {"type": "doc", "content": [
                { "type": "paragraph", "content": [{ "type": "text", "text": format!("body v{}", v + 1) }] }
            ]}
        }))
        .send()
        .await
        .expect("send");
        assert_eq!(resp.status(), 200, "save v{} must succeed", v + 1);
    }

    // Paginated page: limit=2 offset=1 -> versions 2 and 3, metadata ONLY.
    let resp = headers_with_kind(
        http.get(format!(
            "{base}/knowledge/documents/{doc_id}/history?limit=2&offset=1"
        )),
        "hist-page",
        "operator",
    )
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["total_versions"], 5);
    assert_eq!(body["limit"], 2);
    assert_eq!(body["offset"], 1);
    let versions = body["versions"].as_array().expect("versions");
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0]["doc_version"], 2);
    assert_eq!(versions[1]["doc_version"], 3);
    for version in versions {
        assert!(
            version.get("content_json").is_none(),
            "history list must omit version bodies: {version}"
        );
        assert!(version["content_sha256"].is_string());
    }

    // The limit is capped server-side: a huge requested limit clamps to 200.
    let resp = headers_with_kind(
        http.get(format!(
            "{base}/knowledge/documents/{doc_id}/history?limit=100000"
        )),
        "hist-cap",
        "operator",
    )
    .send()
    .await
    .expect("send");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["limit"], 200, "requested limit must clamp to the cap");
    assert_eq!(body["versions"].as_array().expect("versions").len(), 5);

    // Lazy single-version body load: GET history/3 returns the v3 content.
    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}/history/3")),
        "hist-one",
        "operator",
    )
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["version"]["doc_version"], 3);
    assert_eq!(
        body["version"]["content_json"]["content"][0]["content"][0]["text"],
        "body v3"
    );

    // A missing version is a 404, not an empty 200.
    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}/history/99")),
        "hist-missing",
        "operator",
    )
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 404);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// MT-154 adversarial-v2: documents are indexed into the Project Knowledge
// Index (source row + title entity + staleness on change).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_save_indexes_document_into_project_knowledge_index() {
    use handshake_core::storage::knowledge::{KnowledgeEntityKind, KnowledgeStore};

    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt154_save_indexes...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    // CREATE indexes the document: a rich_document SOURCE row + title ENTITY.
    let created = create_doc(&base, &http, &workspace_id, "Indexed Doc").await;
    assert_eq!(created["knowledge_indexed"], true, "{created}");
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();
    let doc_sha = created["document"]["content_sha256"]
        .as_str()
        .expect("sha")
        .to_string();

    let source = store
        .db
        .get_knowledge_source_by_document_id(&workspace_id, &doc_id)
        .await
        .expect("source lookup")
        .expect("document source row exists in the Project Knowledge Index");
    assert_eq!(source.content_hash, doc_sha);
    assert!(!source.stale, "freshly indexed source is not stale");
    let entity = store
        .db
        .get_knowledge_entity_by_identity(&workspace_id, KnowledgeEntityKind::RichDocument, &doc_id)
        .await
        .expect("entity lookup")
        .expect("document title entity exists in the Project Knowledge Index");
    assert_eq!(entity.display_name, "Indexed Doc");

    // SAVE with changed content marks the source STALE (the truthful index
    // state: the indexed bytes no longer match the document).
    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "index-save",
        "operator",
    )
    .json(&json!({
        "expected_version": 1,
        "content_json": {"type": "doc", "content": [
            { "type": "paragraph", "content": [{ "type": "text", "text": "changed body" }] }
        ]}
    }))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["knowledge_indexed"], true);
    let source = store
        .db
        .get_knowledge_source_by_document_id(&workspace_id, &doc_id)
        .await
        .expect("source lookup")
        .expect("source row persists");
    assert!(
        source.stale,
        "a content change marks the document source stale for re-indexing"
    );

    // RENAME refreshes the indexed title entity.
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/{doc_id}/rename")),
        "index-rename",
        "operator",
    )
    .json(&json!({"title": "Indexed Doc Renamed"}))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let entity = store
        .db
        .get_knowledge_entity_by_identity(&workspace_id, KnowledgeEntityKind::RichDocument, &doc_id)
        .await
        .expect("entity lookup")
        .expect("entity persists");
    assert_eq!(
        entity.display_name, "Indexed Doc Renamed",
        "rename refreshes the indexed title"
    );

    // The indexed document is now a CONFIRMABLE authoritative handle for the
    // retrieval planner (ties MT-154 into the MT-130 existence checks).
    assert_eq!(entity.entity_kind, KnowledgeEntityKind::RichDocument);
    assert_eq!(entity.entity_key, doc_id);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// MT-157 adversarial-v2: move absent != null; batch with per-item reporting.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt157_move_empty_body_preserves_membership_and_batch_reports_per_item() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt157_move...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    // A document WITH project + folder membership.
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "move-setup",
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": "Membership",
        "project_ref": "PRJ-alpha",
        "folder_ref": "runbooks",
        "content_json": {"type": "doc", "content": []}
    }))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200);
    let created: Value = resp.json().await.expect("json");
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();
    assert_eq!(created["document"]["project_ref"], "PRJ-alpha");

    let do_move = |label: &'static str, body: Value| {
        headers_with_kind(
            http.post(format!("{base}/knowledge/documents/{doc_id}/move")),
            label,
            "operator",
        )
        .json(&body)
        .send()
    };

    // EMPTY body: a no-op move — membership is PRESERVED (the review found it
    // silently cleared both refs).
    let resp = do_move("empty", json!({})).await.expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(
        body["document"]["project_ref"], "PRJ-alpha",
        "empty move body must not clear project membership"
    );
    assert_eq!(body["document"]["folder_ref"], "runbooks");

    // Explicit null clears ONLY the named field.
    let resp = do_move("clear-folder", json!({"folder_ref": null}))
        .await
        .expect("send");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["document"]["project_ref"], "PRJ-alpha");
    assert!(body["document"]["folder_ref"].is_null());

    // A value sets only the named field; the absent one stays.
    let resp = do_move("set-project", json!({"project_ref": "PRJ-beta"}))
        .await
        .expect("send");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["document"]["project_ref"], "PRJ-beta");
    assert!(body["document"]["folder_ref"].is_null());

    // BATCH: rename (ok) + move on a ghost doc (not_found) + bad label
    // (validation) -> 200 with per-item outcomes + per-item receipt on the
    // success; one failure never aborts the batch.
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/batch")),
        "batch",
        "operator",
    )
    .json(&json!({"operations": [
        {"op": "rename", "document_id": doc_id, "title": "Membership v2"},
        {"op": "move", "document_id": "KRD-00000000000000000000000000000000", "project_ref": "PRJ-x"},
        {"op": "set_authority_label", "document_id": doc_id, "authority_label": "published"}
    ]}))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 200, "partial failure is per-item, not a 4xx");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["succeeded"], 1);
    assert_eq!(body["failed"], 2);
    let results = body["results"].as_array().expect("results");
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["ok"], true);
    assert!(results[0]["save_receipt_event_id"].is_string());
    assert_eq!(results[1]["ok"], false);
    assert_eq!(results[1]["error"], "not_found");
    assert_eq!(results[2]["ok"], false);
    assert_eq!(results[2]["error"], "validation");

    // The successful rename landed; the failed label change did not.
    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}")),
        "batch-check",
        "operator",
    )
    .send()
    .await
    .expect("send");
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["document"]["title"], "Membership v2");
    assert_eq!(body["document"]["authority_label"], "promoted");

    // A cloud model cannot batch-write (the MT-158 boundary covers batch too).
    let resp = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/batch")),
        "batch-cloud",
        "cloud_model",
    )
    .json(&json!({"operations": [
        {"op": "rename", "document_id": doc_id, "title": "Hijack"}
    ]}))
    .send()
    .await
    .expect("send");
    assert_eq!(resp.status(), 403);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// MT-149 adversarial-v2: a committed save never returns an error.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mt149_committed_save_never_errors_when_post_commit_steps_fail() {
    let store = open_embedded_store()
        .await
        .expect("MT-149 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let target = create_doc(&base, &http, &workspace_id, "MT149 link target").await;
    let target_id = target["document"]["rich_document_id"]
        .as_str()
        .expect("MT149 target id")
        .to_owned();
    let created = create_doc(&base, &http, &workspace_id, "MT149 post-commit").await;
    let document_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("MT149 document id")
        .to_owned();
    for point in [
        docs_api::KnowledgeDocumentPostCommitFailpoint::Receipt,
        docs_api::KnowledgeDocumentPostCommitFailpoint::Backlinks,
        docs_api::KnowledgeDocumentPostCommitFailpoint::Embeds,
    ] {
        docs_api::test_arm_document_post_commit_failpoint(&document_id, point);
    }
    let content = json!({
        "type": "doc",
        "content": [
            {
                "type": "paragraph",
                "content": [{
                    "type": "hsLink",
                    "attrs": {
                        "refKind": "note",
                        "refValue": target_id,
                        "label": "MT149 link target"
                    }
                }]
            },
            {
                "type": "image",
                "attrs": {"target": "KMED-mt149"},
                "content": [{"type": "text", "text": "MT149 embed"}]
            }
        ]
    });
    let response = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{document_id}/save")),
        "mt149-post-commit-failures",
        "operator",
    )
    .json(&json!({"expected_version": 1, "content_json": content.clone()}))
    .send()
    .await
    .expect("send failpoint save");
    assert_eq!(
        response.status(),
        200,
        "post-commit failures must not turn a committed save into an error"
    );
    let body: Value = response.json().await.expect("post-commit failure body");
    assert_eq!(body["document"]["doc_version"], 2);
    assert!(body["save_receipt_event_id"].is_null());
    assert!(body["receipt_error"].is_string());
    assert_eq!(body["backlinks_persisted"], 0);
    assert!(body["backlinks_error"].is_string());
    assert_eq!(body["embeds_persisted"], 0);
    assert!(body["embeds_error"].is_string());
    let committed = store
        .db
        .get_knowledge_rich_document(&document_id)
        .await
        .expect("read committed save")
        .expect("saved document remains live");
    assert_eq!(committed.doc_version, 2);
    assert_eq!(committed.content_json, content);

    let retry = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{document_id}/save")),
        "mt149-failpoints-reset",
        "operator",
    )
    .json(&json!({"expected_version": 2, "content_json": content}))
    .send()
    .await
    .expect("send save after failpoint reset");
    assert_eq!(retry.status(), 200);
    let retry: Value = retry.json().await.expect("reset save body");
    assert!(retry["save_receipt_event_id"].is_string());
    assert!(retry["receipt_error"].is_null());
    assert_eq!(retry["backlinks_persisted"], 1);
    assert!(retry["backlinks_error"].is_null());
    assert_eq!(retry["embeds_persisted"], 1);
    assert!(retry["embeds_error"].is_null());
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt151_imported_markdown_table_document_roundtrips_load_save_export() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt151_imported_markdown_table...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    let md = "# Title\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\ntail paragraph";
    let (_doc_id, loaded) =
        import_roundtrip(&base, &http, &workspace_id, "mdtable", "markdown", md).await;

    let blocks = loaded["tree"]["blocks"].as_array().expect("blocks");
    assert!(blocks.iter().any(|b| b["kind"] == "imported_raw"));
    assert!(blocks.iter().any(|b| b["kind"] == "heading"));
    assert!(blocks.iter().any(|b| b["kind"] == "paragraph"));
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt255_backend_draft_recovery_roundtrips_and_clears_on_save_or_discard() {
    let Some(store) = open_embedded_store().await else {
        eprintln!("SKIP mt255_backend_draft_recovery...: embedded store unavailable");
        return;
    };
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    let created = create_doc(&base, &http, &workspace_id, "Draft Recovery").await;
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("doc id")
        .to_string();
    let base_hash = created["document"]["content_sha256"]
        .as_str()
        .expect("base hash")
        .to_string();
    let recovered_content = json!({
        "type": "doc",
        "content": [
            { "type": "paragraph", "content": [{ "type": "text", "text": "crash sentinel draft" }] }
        ]
    });

    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/draft")),
        "draft-save",
        "operator",
    )
    .json(&json!({
        "base_doc_version": 1,
        "base_content_sha256": base_hash,
        "content_json": recovered_content,
    }))
    .send()
    .await
    .expect("draft upsert send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("draft upsert json");
    assert_eq!(body["cleared"], false);
    assert!(
        body["draft_receipt_event_id"].is_string(),
        "draft write must leave an EventLedger receipt: {body}"
    );

    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}/draft")),
        "draft-load",
        "operator",
    )
    .send()
    .await
    .expect("draft load send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("draft load json");
    assert_eq!(
        body["draft"]["draft_content_json"]["content"][0]["content"][0]["text"],
        "crash sentinel draft"
    );

    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
        "draft-clean-save",
        "operator",
    )
    .json(&json!({
        "expected_version": 1,
        "content_json": recovered_content,
    }))
    .send()
    .await
    .expect("clean save send");
    assert_eq!(resp.status(), 200);
    let saved: Value = resp.json().await.expect("clean save json");
    assert_eq!(saved["document"]["doc_version"], 2);

    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}/draft")),
        "draft-load-after-save",
        "operator",
    )
    .send()
    .await
    .expect("draft load after save send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("draft load after save json");
    assert!(
        body["draft"].is_null(),
        "clean save must clear draft: {body}"
    );

    let discard_content = json!({
        "type": "doc",
        "content": [
            { "type": "paragraph", "content": [{ "type": "text", "text": "discard me" }] }
        ]
    });
    let saved_hash = saved["document"]["content_sha256"]
        .as_str()
        .expect("saved hash")
        .to_string();
    let resp = headers_with_kind(
        http.put(format!("{base}/knowledge/documents/{doc_id}/draft")),
        "draft-discard-save",
        "operator",
    )
    .json(&json!({
        "base_doc_version": 2,
        "base_content_sha256": saved_hash,
        "content_json": discard_content,
    }))
    .send()
    .await
    .expect("discard draft upsert send");
    assert_eq!(resp.status(), 200);

    let resp = headers_with_kind(
        http.delete(format!("{base}/knowledge/documents/{doc_id}/draft")),
        "draft-discard",
        "operator",
    )
    .send()
    .await
    .expect("draft discard send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("draft discard json");
    assert_eq!(body["cleared"], true);
    assert!(
        body["clear_receipt_event_id"].is_string(),
        "explicit discard must leave an EventLedger receipt: {body}"
    );

    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}")),
        "load-after-discard",
        "operator",
    )
    .send()
    .await
    .expect("load after discard send");
    assert_eq!(resp.status(), 200);
    let loaded: Value = resp.json().await.expect("load after discard json");
    assert_eq!(
        loaded["document"]["content_json"]["content"][0]["content"][0]["text"],
        "crash sentinel draft",
        "discarding a recovery draft must leave the saved head untouched"
    );

    let resp = headers_with_kind(
        http.get(format!("{base}/knowledge/documents/{doc_id}/draft")),
        "draft-load-after-discard",
        "operator",
    )
    .send()
    .await
    .expect("draft load after discard send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("draft load after discard json");
    assert!(body["draft"].is_null(), "discard must remove draft: {body}");
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

// ---------------------------------------------------------------------------
// WP-KERNEL-012 MT-120: `handshake-native:` reserved-principal spoof guard.
//
// These three tests were deleted (commit 4f92cc25) from the PostgreSQL-backed
// suite `wp_kernel_012_native_editor_routes_pg_tests.rs` and are restored here
// against the embedded SurrealDB store so the guard at
// `api::knowledge_documents.rs:463-471` (constant `RESERVED_NATIVE_PRINCIPAL_PREFIX`
// at :98) keeps test coverage. Without this guard an unauthenticated caller
// forges the server-derived native principal with a single header.
// ---------------------------------------------------------------------------

use sha2::{Digest, Sha256};

/// Process-global guard: `HANDSHAKE_STAGE_BINDING_FILE` is read by
/// `api::stage::capture_context` (used by every document route's optional
/// `x-hsk-session-token` check) and is process-wide env state. Every test in
/// this binary that installs a native-MCP binding MUST hold this while it
/// runs, or two `#[tokio::test]` bodies executing concurrently in the same
/// process would race each other's binding file. It is the SAME per-binary lock
/// `account_session_support::AccountFixture` takes, so file-local and shared
/// binding installs can never interleave.
use account_session_support::NATIVE_BINDING_ENV_LOCK as MT120_NATIVE_BINDING_LOCK;

/// A live `handshake-native:` session binding for THIS test process. Mirrors
/// `api::stage::capture_context`'s on-disk contract (`token`/`pid`/
/// `process_birth`) so a presented `x-hsk-session-token` genuinely
/// authenticates. Must be installed only while holding
/// `MT120_NATIVE_BINDING_LOCK`.
struct Mt120NativeBinding {
    path: std::path::PathBuf,
    previous: Option<std::ffi::OsString>,
    token: String,
}

impl Mt120NativeBinding {
    fn install() -> Self {
        let token = hex::encode(Sha256::digest(uuid::Uuid::now_v7().as_bytes()));
        let pid = std::process::id();
        let process_birth = mt120_process_birth_identity(pid)
            .expect("MT-120 test process must have a verifiable live birth identity");
        let path = std::env::temp_dir().join(format!(
            "handshake-stage-binding-mt120-{}.json",
            uuid::Uuid::now_v7()
        ));
        let bytes = serde_json::to_vec(&json!({
            "token": token,
            "pid": pid,
            "process_birth": process_birth,
        }))
        .expect("serialize MT-120 native binding");
        std::fs::write(&path, &bytes).expect("write MT-120 native binding");
        let previous = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &path);
        Self {
            path,
            previous,
            token,
        }
    }
}

impl Drop for Mt120NativeBinding {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", value),
            None => std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE"),
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Mirrors `api::stage::process_birth_identity` (Windows branch) so the
/// binding this test writes independently re-derives to the SAME
/// `ProcessBirthIdentity` the real guard computes for this live process.
#[cfg(windows)]
fn mt120_process_birth_identity(pid: u32) -> Option<Value> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const SYNCHRONIZE_RIGHT: u32 = 0x0010_0000;
    if pid == 0 {
        return None;
    }
    // SAFETY: mirrors `api::stage::process_birth_identity` (Windows branch): the PID is this
    // test's own live process id, the access mask is query/synchronize only, the handle is
    // checked before use and closed exactly once after the zero-timeout wait.
    let handle = unsafe {
        OpenProcess(
            SYNCHRONIZE_RIGHT | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return None;
    }
    let live = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let queried = live
        && unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) }
            != 0;
    unsafe {
        let _ = CloseHandle(handle);
    }
    queried.then(|| {
        json!({
            "kind": "windows",
            "creation_time_100ns": (u64::from(creation.dwHighDateTime) << 32)
                | u64::from(creation.dwLowDateTime),
        })
    })
}

#[cfg(target_os = "linux")]
fn mt120_process_birth_identity(pid: u32) -> Option<Value> {
    if pid == 0 {
        return None;
    }
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()?
        .trim()
        .to_owned();
    if boot_id.is_empty() {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, tail) = stat.rsplit_once(") ")?;
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let state = fields.first()?.as_bytes().first().copied()?;
    if matches!(state, b'Z' | b'X' | b'x') {
        return None;
    }
    Some(json!({
        "kind": "linux",
        "boot_id": boot_id,
        "start_time_ticks": fields.get(19)?.parse::<u64>().ok()?,
    }))
}

#[cfg(target_os = "macos")]
fn mt120_process_birth_identity(pid: u32) -> Option<Value> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        pbi_reserved: u32,
        pbi_comm: [u8; 16],
        pbi_name: [u8; 32],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    #[link(name = "proc")]
    extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut c_void,
            buffer_size: i32,
        ) -> i32;
    }

    const PROC_PIDTBSDINFO: i32 = 3;
    const SZOMB: u32 = 5;
    const PROC_FLAG_INEXIT: u32 = 4;
    if pid == 0 {
        return None;
    }
    let mut info = ProcBsdInfo::default();
    let expected_size = std::mem::size_of::<ProcBsdInfo>();
    // SAFETY: mirrors `api::stage::process_birth_identity` (macOS branch).
    let queried = unsafe {
        proc_pidinfo(
            i32::try_from(pid).ok()?,
            PROC_PIDTBSDINFO,
            0,
            std::ptr::from_mut(&mut info).cast::<c_void>(),
            i32::try_from(expected_size).ok()?,
        )
    };
    if queried != i32::try_from(expected_size).ok()?
        || info.pbi_pid != pid
        || info.pbi_status == SZOMB
        || info.pbi_flags & PROC_FLAG_INEXIT != 0
        || info.pbi_start_tvsec == 0
        || info.pbi_start_tvusec >= 1_000_000
    {
        return None;
    }
    Some(json!({
        "kind": "mac_os",
        "start_time_seconds": info.pbi_start_tvsec,
        "start_time_microseconds": info.pbi_start_tvusec,
    }))
}

#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn mt120_process_birth_identity(_pid: u32) -> Option<Value> {
    None
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
fn mt120_process_birth_identity(_pid: u32) -> Option<Value> {
    None
}

#[cfg(not(any(unix, windows)))]
fn mt120_process_birth_identity(_pid: u32) -> Option<Value> {
    None
}

/// Create a document and return `(rich_document_id, doc_version)` so saves carry the REAL
/// optimistic-concurrency token instead of a guessed one. Reuses the shared `create_doc` harness.
async fn mt120_seed_document(
    base: &str,
    http: &reqwest::Client,
    workspace_id: &str,
    title: &str,
) -> (String, i64) {
    let created = create_doc(base, http, workspace_id, title).await;
    let doc_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("mt120 rich_document_id")
        .to_string();
    let doc_version = created["document"]["doc_version"]
        .as_i64()
        .expect("mt120 doc_version");
    (doc_id, doc_version)
}

fn mt120_save_body(expected_version: i64, text: &str) -> Value {
    json!({
        "expected_version": expected_version,
        "content_json": {
            "type": "doc",
            "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": text }] }]
        }
    })
}

/// Read back the `KNOWLEDGE_RICH_DOCUMENT_SAVED` receipts recorded for `document_id`, in ledger
/// order, straight from the embedded store `Database` (the same table `record_receipt` in
/// `api::knowledge_documents.rs` writes to via `append_kernel_event`).
async fn mt120_save_receipts(
    store: &EmbeddedKnowledgeStore,
    document_id: &str,
) -> Vec<handshake_core::kernel::KernelEvent> {
    store
        .db
        .list_kernel_events_for_aggregate("knowledge_rich_document", document_id)
        .await
        .expect("mt120 read save receipts")
        .into_iter()
        .filter(|event| event.event_type.as_str() == "KNOWLEDGE_RICH_DOCUMENT_SAVED")
        .collect()
}

/// WP-KERNEL-012 MT-120 (restored): an unauthenticated caller — NO `x-hsk-session-token` at all —
/// cannot forge the reserved `handshake-native:` principal namespace by declaring it in
/// `x-hsk-actor-id`. Guards `api::knowledge_documents.rs:467-471`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt120_unauthenticated_caller_cannot_forge_the_reserved_native_principal() {
    let store = open_embedded_store()
        .await
        .expect("MT-120 forgery-denial proof requires an isolated embedded store");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let (doc_id, doc_version) =
        mt120_seed_document(&base, &http, &workspace_id, "MT120 Forgery Denial").await;

    let forged = "handshake-native:1:deadbeef";
    // NO session token at all — the exact positive control from the original MT-120 contract: an
    // unauthenticated caller declares an actor id inside the reserved namespace. The forged
    // requests use a credential-free client (the Owner client above seeded the document only).
    let unauthenticated = reqwest::Client::new();
    let response = unauthenticated
        .put(format!("{base}/knowledge/documents/{doc_id}/save"))
        .header("x-hsk-actor-id", forged)
        .header("x-hsk-kernel-task-run-id", "KTR-MT120-FORGE")
        .header("x-hsk-session-run-id", "SR-MT120-FORGE")
        .header("x-hsk-actor-kind", "operator")
        .json(&mt120_save_body(doc_version, "forged"))
        .send()
        .await
        .expect("mt120 forged save request");
    assert_eq!(response.status(), 403);
    let body: Value = response.json().await.expect("mt120 forged save body");
    // MT-109 C2: the credential-free request is refused by the constant protected-resource denial
    // before any actor-spoof check runs.
    assert_eq!(body["error"], "HSK-403-PROTECTED-RESOURCE");

    // The guard sits on the shared identity path, so a READ route forges nothing either.
    let read = unauthenticated
        .get(format!("{base}/knowledge/documents/{doc_id}"))
        .header("x-hsk-actor-id", forged)
        .header("x-hsk-kernel-task-run-id", "KTR-MT120-FORGE")
        .header("x-hsk-session-run-id", "SR-MT120-FORGE")
        .send()
        .await
        .expect("mt120 forged read request");
    assert_eq!(read.status(), 403);

    // Confirm no document mutation occurred.
    let unchanged = store
        .db
        .get_knowledge_rich_document(&doc_id)
        .await
        .expect("mt120 read document after forgery attempt")
        .expect("mt120 document remains live");
    assert_eq!(
        unchanged.doc_version, doc_version,
        "a denied forged save must not mutate the document"
    );

    // Confirm no ledger row exists for the forged principal on this document.
    let events = mt120_save_receipts(&store, &doc_id).await;
    assert!(
        events.iter().all(|event| event.actor.actor_id() != forged),
        "a forged principal must leave no ledger row"
    );
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// WP-KERNEL-012 MT-120 (restored): a PRESENTED-but-invalid `x-hsk-session-token` must fail closed
/// as 401 and must NEVER be silently laundered into the header-declared actor identity. Guards
/// `api::knowledge_documents.rs:436-444` (`authenticated_native_principal`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt120_invalid_session_token_is_401_and_never_downgrades_to_the_header_identity() {
    let _binding_test_guard = MT120_NATIVE_BINDING_LOCK.lock().await;
    let binding = Mt120NativeBinding::install();
    let store = open_embedded_store()
        .await
        .expect("MT-120 invalid-session proof requires an isolated embedded store");
    // The lock is already held: bind the Owner to THIS test's independently written binding.
    let account = OwnerSession::provision(&store.storage, &binding.token).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let (doc_id, doc_version) =
        mt120_seed_document(&base, &http, &workspace_id, "MT120 Invalid Session").await;

    let before = mt120_save_receipts(&store, &doc_id).await.len();

    // Well-formed but WRONG token: a live binding is installed above, this credential is not its
    // token, so `capture_context` fails — the stale/forged-credential case.
    let stale_token = "b".repeat(64);
    let response = http
        .put(format!("{base}/knowledge/documents/{doc_id}/save"))
        .header("x-hsk-session-token", &stale_token)
        .header("x-hsk-actor-id", "mt120-agent-stale")
        .header("x-hsk-kernel-task-run-id", "KTR-MT120-STALE")
        .header("x-hsk-session-run-id", "SR-MT120-STALE")
        .header("x-hsk-actor-kind", "operator")
        .json(&mt120_save_body(doc_version, "stale"))
        .send()
        .await
        .expect("mt120 stale-token save request");
    // MT-109 C2: a presented-but-invalid account session is the constant protected-resource 403.
    assert_eq!(
        response.status(),
        403,
        "a presented-but-invalid token must fail closed, not fall back"
    );
    let body: Value = response.json().await.expect("mt120 stale-token body");
    assert_eq!(body["error"], "HSK-403-PROTECTED-RESOURCE");

    // Proof it did NOT silently continue as the header identity: no save happened at all.
    let after = mt120_save_receipts(&store, &doc_id).await;
    assert_eq!(after.len(), before, "a rejected credential must not save");
    assert!(
        after
            .iter()
            .all(|event| event.actor.actor_id() != "mt120-agent-stale"),
        "a rejected credential must never be laundered into the header identity"
    );
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// WP-KERNEL-012 MT-120 (restored): an authenticated save (valid `x-hsk-session-token`) stamps the
/// server-derived principal into the receipt's `minted_by_principal` field WITHOUT rebinding the
/// client-declared per-agent `actor_id` — and the authenticated owner of that derived principal may
/// declare its own id without tripping the spoof guard. Guards `api::knowledge_documents.rs:1405-1412`
/// and the `SAVE_RECEIPT_MINTED_BY_PRINCIPAL_FIELD` contract at :94.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt120_authenticated_save_stamps_derived_principal_without_rebinding_actor_id() {
    let _binding_test_guard = MT120_NATIVE_BINDING_LOCK.lock().await;
    let binding = Mt120NativeBinding::install();
    let store = open_embedded_store()
        .await
        .expect("MT-120 authenticated-save proof requires an isolated embedded store");
    // The lock is already held: bind the Owner to THIS test's independently written binding.
    let account = OwnerSession::provision(&store.storage, &binding.token).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let (doc_id, doc_version) =
        mt120_seed_document(&base, &http, &workspace_id, "MT120 Save Attribution").await;

    // A per-agent save actor that is NOT the derived principal — exactly what the product sends.
    let agent_actor = "mt120-agent-a";
    let saved = account
        .apply(http.put(format!("{base}/knowledge/documents/{doc_id}/save")))
        .header("x-hsk-actor-id", agent_actor)
        .header("x-hsk-kernel-task-run-id", "KTR-MT120-A")
        .header("x-hsk-session-run-id", "SR-MT120-A")
        .header("x-hsk-actor-kind", "operator")
        .json(&mt120_save_body(doc_version, "after"))
        .send()
        .await
        .expect("mt120 authenticated save");
    assert_eq!(saved.status(), 200, "authenticated save must succeed");
    let saved: Value = saved.json().await.expect("mt120 save json");
    let receipt_id = saved["save_receipt_event_id"]
        .as_str()
        .expect("mt120 save receipt id")
        .to_string();

    let events = mt120_save_receipts(&store, &doc_id).await;
    let receipt = events
        .iter()
        .find(|event| event.event_id == receipt_id)
        .expect("mt120 save receipt readback");
    // AC-120-2: per-agent attribution SURVIVES, in the server-written payload `declared_actor_id`
    // (two agents saving the same document must remain individually attributable). MT-109: the
    // ledger actor_id column is the authenticated session principal's actor id, which
    // fn::mt120_document_receipt requires ($actor_id = $session.principal_id.actor_id).
    assert_eq!(
        receipt.payload["declared_actor_id"].as_str(),
        Some(agent_actor),
        "per-agent attribution must survive in declared_actor_id"
    );
    assert_eq!(receipt.actor.actor_id(), account.actor_id);
    // AC-120-1: the ownership anchor is server-written and IS the Flight Recorder's derived
    // principal — never equal to the client-declared per-agent actor.
    let derived = receipt.payload["minted_by_principal"]
        .as_str()
        .expect("mt120 minted_by_principal present")
        .to_string();
    assert_ne!(derived, agent_actor);
    // MT-109 C2: the server-derived principal is the authenticated account principal, not a
    // `handshake-native:` Stage-binding principal.
    assert_eq!(
        derived, account.principal_id,
        "the server-derived principal must be the authenticated account principal: {derived}"
    );

    // The owner of the reserved namespace may declare its own id; the guard permits exactly that.
    let owner_save = account
        .apply(http.put(format!("{base}/knowledge/documents/{doc_id}/save")))
        .header("x-hsk-actor-id", &derived)
        .header("x-hsk-kernel-task-run-id", "KTR-MT120-OWNER")
        .header("x-hsk-session-run-id", "SR-MT120-OWNER")
        .header("x-hsk-actor-kind", "operator")
        .json(&mt120_save_body(doc_version + 1, "owner"))
        .send()
        .await
        .expect("mt120 owner save");
    assert_eq!(
        owner_save.status(),
        200,
        "the authenticated owner of the reserved namespace is not a spoofer"
    );
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// A save and its receipt are stored together. A login that is revoked after the request was
/// authorized, but before the save is written, leaves neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt169_a_login_revoked_before_the_save_leaves_neither_the_version_nor_its_receipt() {
    let store = open_embedded_store()
        .await
        .expect("MT-169 requires an isolated embedded store");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let (doc_id, version) = mt120_seed_document(&base, &http, &workspace_id, "MT169 save").await;
    let save = |version: i64, text: &str| {
        headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
            "mt169-save",
            "operator",
        )
        .json(&mt120_save_body(version, text))
        .send()
    };

    let saved = save(version, "kept").await.expect("first save");
    assert_eq!(saved.status(), 200);
    let saved: Value = saved.json().await.expect("first save body");
    let before = mt120_save_receipts(&store, &doc_id).await;
    let receipt = before
        .iter()
        .find(|event| Some(event.event_id.as_str()) == saved["save_receipt_event_id"].as_str())
        .expect("the receipt of the first save");
    assert_eq!(receipt.payload["doc_version"], version + 1);
    assert_eq!(
        receipt.payload["content_hash"],
        saved["document"]["content_sha256"]
    );

    let point = docs_api::KnowledgeDocumentTestPausePoint::SaveBeforeMutation;
    docs_api::test_arm_document_pause(&doc_id, point);
    let waiting = tokio::spawn(save(version + 1, "refused"));
    docs_api::test_wait_for_document_pause(&doc_id, point).await;
    store
        .storage
        .revoke_session(&account.session_id)
        .await
        .expect("revoke the login");
    docs_api::test_release_document_pause(&doc_id, point);
    let refused = waiting.await.expect("join").expect("refused save");
    assert!(!refused.status().is_success(), "{}", refused.status());

    let document = store
        .db
        .get_knowledge_rich_document(&doc_id)
        .await
        .expect("read the document")
        .expect("the document remains");
    assert_eq!(document.doc_version, version + 1);
    assert_eq!(
        mt120_save_receipts(&store, &doc_id).await.len(),
        before.len()
    );
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// A receipt that cannot be written stops the whole save. The answer is a server error, for which the desktop
/// keeps the unsaved text, and the same save goes through as soon as the ledger takes receipts again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt169_a_save_without_its_receipt_leaves_nothing_half_and_can_be_repeated() {
    let store = open_embedded_store()
        .await
        .expect("MT-169 requires an isolated embedded store");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let (doc_id, version) = mt120_seed_document(&base, &http, &workspace_id, "MT169 receipt").await;
    let ledger = |statement: &'static str| {
        store.storage.with_data_operation(move |ctx| {
            Box::pin(async move { ctx.query_values::<Value, _>(statement, ()).await })
        })
    };
    let save = || {
        headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
            "mt169-receipt",
            "operator",
        )
        .json(&mt120_save_body(version, "typed text"))
        .send()
    };
    let before = store
        .db
        .get_knowledge_rich_document(&doc_id)
        .await
        .expect("read the document")
        .expect("the document exists");
    let receipts = mt120_save_receipts(&store, &doc_id).await.len();

    ledger(
        "RETURN true; DEFINE EVENT mt169_refuse_receipt ON TABLE kernel_event_ledger \
         WHEN $event = 'CREATE' AND $after.event_type = 'KNOWLEDGE_RICH_DOCUMENT_SAVED' \
         THEN { THROW 'mt169 no receipt'; };",
    )
    .await
    .expect("let the ledger refuse the receipt");
    let refused = save().await.expect("refused save");
    assert_eq!(refused.status(), 500);
    let refused: Value = refused.json().await.expect("refused save body");
    assert_eq!(refused, json!({"error": "internal_error"}));
    let after = store
        .db
        .get_knowledge_rich_document(&doc_id)
        .await
        .expect("read the document")
        .expect("the document remains");
    assert_eq!(after.doc_version, before.doc_version);
    assert_eq!(after.content_json, before.content_json);
    assert_eq!(mt120_save_receipts(&store, &doc_id).await.len(), receipts);

    ledger("RETURN true; REMOVE EVENT mt169_refuse_receipt ON TABLE kernel_event_ledger;")
        .await
        .expect("let the ledger take receipts again");
    let saved = save().await.expect("repeated save");
    assert_eq!(saved.status(), 200);
    let saved: Value = saved.json().await.expect("repeated save body");
    assert_eq!(saved["document"]["doc_version"], version + 1);
    assert!(saved["save_receipt_event_id"].is_string(), "{saved}");
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// The app saves a note by itself after every pause in typing. The history keeps the versions that matter: the
/// first one, each one the person asked for, one for each five minutes of automatic saves, and those of anybody else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_history_of_a_note_keeps_one_version_for_a_run_of_automatic_saves() {
    let store = open_embedded_store()
        .await
        .expect("the history test requires an isolated embedded store");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let (doc_id, first) = mt120_seed_document(&base, &http, &workspace_id, "Kept versions").await;
    let save = |after: i64, automatic: bool| {
        let mut body = mt120_save_body(first + after, &format!("text {}", after + 1));
        if automatic {
            body["automatic"] = json!(true);
        }
        let request = headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{doc_id}/save")),
            "kept-versions",
            "operator",
        )
        .json(&body);
        async move { request.send().await.expect("save").status().as_u16() }
    };
    let kept = || async {
        store
            .db
            .list_knowledge_rich_document_version_metas(&doc_id, 50, 0)
            .await
            .expect("read the history")
            .into_iter()
            .map(|version| version.doc_version - first)
            .collect::<Vec<_>>()
    };
    let change = |statement: &'static str| {
        store.storage.with_data_operation(move |ctx| {
            Box::pin(async move { ctx.query_values::<Value, _>(statement, ()).await })
        })
    };

    for (after, automatic) in [
        (0, false),
        (1, true),
        (2, true),
        (3, true),
        (4, false),
        (5, true),
        (6, true),
    ] {
        assert_eq!(save(after, automatic).await, 200, "save after {after}");
    }
    assert_eq!(kept().await, [0, 1, 4, 5, 7]);
    assert_eq!(
        save(6, true).await,
        409,
        "a replaced version is still an old one"
    );

    change(
        "RETURN true; UPDATE knowledge_rich_document_versions \
         SET automatic_in_session_id = type::record('authenticated_sessions', 'somebody-else') \
         WHERE automatic_since != NONE;",
    )
    .await
    .expect("let the automatic versions be those of somebody else");
    assert_eq!(save(7, true).await, 200);
    assert_eq!(kept().await, [0, 1, 4, 5, 7, 8]);

    change(
        "RETURN true; UPDATE knowledge_rich_document_versions \
         SET automatic_since = time::now() - 6m WHERE automatic_since != NONE;",
    )
    .await
    .expect("let the automatic saves have begun six minutes ago");
    assert_eq!(save(8, true).await, 200);
    assert_eq!(kept().await, [0, 1, 4, 5, 7, 8, 9]);
    let latest = store
        .db
        .get_knowledge_rich_document(&doc_id)
        .await
        .expect("read the document")
        .expect("the document exists");
    assert_eq!(latest.doc_version, first + 9);
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// AC-169-3: creating a note stays fast when the same person has many notes in another workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt169_document_create_cost_is_independent_of_other_workspaces() {
    const SAMPLES: usize = 5;
    const OTHER_DOCUMENTS: usize = 60;
    const MAXIMUM_MEDIAN: std::time::Duration = std::time::Duration::from_secs(2);
    let store = open_embedded_store()
        .await
        .expect("MT-169 requires an isolated embedded store");
    let account = AccountFixture::install(&store.storage).await;
    let measured = owned_workspace(&store, &account).await;
    let other = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;

    let mut medians = Vec::new();
    for round in 0..2 {
        create_doc(&base, &http, &measured, &format!("MT169 warm-up {round}")).await;
        let mut samples = Vec::new();
        for sample in 0..SAMPLES {
            let started = std::time::Instant::now();
            let created = create_doc(
                &base,
                &http,
                &measured,
                &format!("MT169 {round} {sample}"),
            )
            .await;
            samples.push(started.elapsed());
            assert_eq!(created["knowledge_indexed"], true, "{created}");
            assert!(created["save_receipt_event_id"].is_string(), "{created}");
        }
        samples.sort();
        medians.push(samples[SAMPLES / 2]);
        if round == 0 {
            for other_document in 0..OTHER_DOCUMENTS {
                create_doc(&base, &http, &other, &format!("MT169 other {other_document}")).await;
            }
        }
    }
    println!("MT169_CREATE_MEDIANS before={:?} after={:?}", medians[0], medians[1]);
    assert!(medians[1] < MAXIMUM_MEDIAN, "{medians:?}");
    assert!(medians[1] < medians[0] * 2, "{medians:?}");
    server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// A standalone `note` Loom block created through the real Loom route by the client's owner.
async fn mt170_create_note(
    base: &str,
    http: &reqwest::Client,
    workspace_id: &str,
    title: &str,
) -> String {
    let response = headers_with_kind(
        http.post(format!("{base}/workspaces/{workspace_id}/loom/blocks")),
        "mt170-note",
        "operator",
    )
    .json(&json!({"content_type": "note", "title": title}))
    .send()
    .await
    .expect("create standalone note");
    assert_eq!(response.status(), 200, "standalone note create");
    let body: Value = response.json().await.expect("standalone note body");
    body["block_id"]
        .as_str()
        .expect("standalone note id")
        .to_string()
}

async fn mt170_create_file(
    base: &str,
    http: &reqwest::Client,
    workspace_id: &str,
    title: &str,
) -> String {
    let response = headers_with_kind(
        http.post(format!("{base}/workspaces/{workspace_id}/loom/blocks")),
        "mt170-file",
        "operator",
    )
    .json(&json!({"content_type": "file", "title": title}))
    .send()
    .await
    .expect("create wrong-type fixture");
    assert_eq!(response.status(), 200, "wrong-type fixture create");
    let body: Value = response.json().await.expect("wrong-type fixture body");
    body["block_id"]
        .as_str()
        .expect("wrong-type fixture id")
        .to_string()
}

async fn mt170_assert_record_user_note_read(
    base: &str,
    http: &reqwest::Client,
    workspace_id: &str,
    block_id: &str,
    label: &str,
) {
    let response = headers_with_kind(
        http.get(format!(
            "{base}/workspaces/{workspace_id}/loom/blocks/{block_id}"
        )),
        "mt170-record-user-read-check",
        "operator",
    )
    .send()
    .await
    .expect("MT-170 canonical record-user fixture read");
    assert_eq!(
        response.status(),
        200,
        "MT-170 canonical fixture read: {label}"
    );
    let block: Value = response
        .json()
        .await
        .expect("MT-170 canonical fixture read body");
    assert!(
        block["block_id"].as_str() == Some(block_id),
        "MT-170 canonical fixture identity is stable: {label}"
    );
    assert!(
        block["workspace_id"].as_str() == Some(workspace_id),
        "MT-170 canonical fixture workspace is stable: {label}"
    );
}

/// MT-170 AC-170-2 / AC-170-4: a wikilink to a standalone same-workspace Loom block projects
/// exactly one mention edge, readable through the Loom backlinks route and still one edge after a
/// rebuild; links to a block in another workspace of the same owner, or to a block owned by another
/// account, project nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt170_wikilink_to_standalone_loom_block_projects_one_mention_edge() {
    #[cfg(feature = "surreal-test-support")]
    assert!(
        mt170_resolver_observation_capture::install_and_clear(),
        "MT-170 diagnostic subscriber is isolated in the focused test process"
    );
    let store = open_embedded_store()
        .await
        .expect("MT-170 requires isolated embedded-store proof");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let other_workspace_id = owned_workspace(&store, &account).await;
    let stranger = OwnerSession::provision(&store.storage, account.binding_token()).await;
    let stranger_workspace_id = owned_workspace(&store, &stranger).await;
    let (base, http, doc_server_guard) = doc_server(&store, &account).await;
    let (loom_base, loom_http, loom_server_guard) = loom_server(&store, &account).await;
    let (stranger_loom_base, stranger_loom_http, stranger_loom_server_guard) =
        loom_server(&store, &stranger).await;

    let target_id = mt170_create_note(
        &loom_base,
        &loom_http,
        &workspace_id,
        "MT170 standalone target",
    )
    .await;
    let unreadable_document =
        create_doc(&base, &http, &workspace_id, "MT170 update-only target").await;
    let unreadable_target_id = unreadable_document["document"]["rich_document_id"]
        .as_str()
        .expect("MT-170 update-only target id")
        .to_owned();
    let inspector = store.storage.test_inspector();
    let protected_resources = inspector
        .table_selector("protected_resources")
        .await
        .expect("MT-170 protected resource table");
    let resource_grants = inspector
        .table_selector("resource_grants")
        .await
        .expect("MT-170 resource grant table");
    let creator_grant_field = protected_resources
        .field("creator_grant_id")
        .expect("protected resource creator grant field");
    let creator_grant_rows = inspector
        .project(
            &protected_resources,
            &[creator_grant_field],
            RowFilter::FieldEquals {
                field: protected_resources
                    .field("external_resource_id")
                    .expect("protected resource external id field"),
                value: ScalarValue::String(unreadable_target_id.clone()),
            },
        )
        .await
        .expect("MT-170 target creator grant projection");
    assert_eq!(
        creator_grant_rows.len(),
        1,
        "one protected resource backs the update-only target"
    );
    let creator_grant_record_id = creator_grant_rows[0]
        .values
        .get("creator_grant_id")
        .and_then(Value::as_str)
        .expect("creator grant record id string");
    let grant_id = creator_grant_record_id
        .strip_prefix("resource_grants:`")
        .and_then(|key| key.strip_suffix('`'))
        .expect("creator grant is a backtick-quoted resource_grants record id");
    uuid::Uuid::parse_str(grant_id).expect("creator grant key is a UUIDv7 string");
    store
        .storage
        .test_mutator()
        .update_row(
            &resource_grants,
            grant_id.to_owned(),
            &[
                TestFieldMutation::new(
                    resource_grants
                        .field("actions")
                        .expect("grant actions field"),
                    TestMutationValue::array([
                        TestMutationValue::string("read"),
                        TestMutationValue::string("update"),
                    ]),
                ),
                TestFieldMutation::new(
                    resource_grants
                        .field("capability_ids")
                        .expect("grant capability field"),
                    TestMutationValue::array([
                        TestMutationValue::string("memory.read"),
                        TestMutationValue::string("fs.write"),
                    ]),
                ),
            ],
        )
        .await
        .expect("MT-170 restrict target to update/write while retaining source read");
    let unreadable_endpoint = headers_with_kind(
        loom_http.get(format!(
            "{loom_base}/workspaces/{workspace_id}/loom/blocks/{unreadable_target_id}"
        )),
        "mt170-update-only-target-read-check",
        "operator",
    )
    .send()
    .await
    .expect("MT-170 endpoint-read denial for update-only fixture");
    assert_eq!(
        unreadable_endpoint.status(),
        403,
        "update/write authority does not imply endpoint read authority"
    );
    let other_workspace_id_block = mt170_create_note(
        &loom_base,
        &loom_http,
        &other_workspace_id,
        "MT170 other workspace",
    )
    .await;
    let stranger_block = mt170_create_note(
        &stranger_loom_base,
        &stranger_loom_http,
        &stranger_workspace_id,
        "MT170 stranger note",
    )
    .await;
    let wrong_type_block =
        mt170_create_file(&loom_base, &loom_http, &workspace_id, "MT170 wrong type").await;
    let missing_block = "LOOM-MT170-MISSING-TARGET";

    mt170_assert_record_user_note_read(
        &loom_base,
        &loom_http,
        &workspace_id,
        &target_id,
        "same_workspace_before_save",
    )
    .await;
    mt170_assert_record_user_note_read(
        &loom_base,
        &loom_http,
        &other_workspace_id,
        &other_workspace_id_block,
        "same_owner_other_workspace_before_save",
    )
    .await;
    mt170_assert_record_user_note_read(
        &stranger_loom_base,
        &stranger_loom_http,
        &stranger_workspace_id,
        &stranger_block,
        "other_account_before_save",
    )
    .await;

    let source_response = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt170-source",
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": "MT170 Source",
        "content_json": {
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{"type": "text", "text": format!(
                    "see [[{target_id}]] and [[{other_workspace_id_block}]] and [[{stranger_block}]] and [[{missing_block}]]"
                )}]
            }]
        }
    }))
    .send()
    .await
    .expect("create MT-170 source document");
    assert_eq!(source_response.status(), 200, "MT-170 source create");
    let source: Value = source_response.json().await.expect("MT-170 source body");
    let source_id = source["document"]["rich_document_id"]
        .as_str()
        .expect("MT-170 source id")
        .to_string();

    mt170_assert_record_user_note_read(
        &loom_base,
        &loom_http,
        &workspace_id,
        &target_id,
        "same_workspace_after_save",
    )
    .await;
    mt170_assert_record_user_note_read(
        &loom_base,
        &loom_http,
        &other_workspace_id,
        &other_workspace_id_block,
        "same_owner_other_workspace_after_save",
    )
    .await;
    mt170_assert_record_user_note_read(
        &stranger_loom_base,
        &stranger_loom_http,
        &stranger_workspace_id,
        &stranger_block,
        "other_account_after_save",
    )
    .await;

    #[cfg(feature = "surreal-test-support")]
    {
        let observations = mt170_resolver_observation_capture::snapshot();
        let resolver_observations = observations
            .iter()
            .filter(|event| {
                event
                    .get("capture_kind")
                    .is_some_and(|kind| kind == "resolver")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            resolver_observations.len(),
            1,
            "one resolver read was observed before rebuild"
        );
        let observation = resolver_observations
            .iter()
            .next()
            .expect("MT-170 redacted record-user resolver observation");
        assert_eq!(
            observation.get("owning_module").map(String::as_str),
            Some("handshake_document_surreal")
        );
        assert_eq!(
            observation.get("producer_module_path").map(String::as_str),
            Some("handshake_document_surreal")
        );
        assert_eq!(
            observation
                .get("candidate_input_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(4)
        );
        assert_eq!(
            observation
                .get("candidate_id_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(4)
        );
        assert_eq!(
            observation
                .get("returned_row_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(2)
        );
        assert_eq!(
            observation
                .get("same_workspace_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            observation
                .get("foreign_workspace_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            observation
                .get("same_workspace_readable_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            observation
                .get("same_workspace_unreadable_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(0)
        );
        assert_eq!(
            observation.get("query_outcome").map(String::as_str),
            Some("ok")
        );
        let _elapsed_micros = observation
            .get("elapsed_micros")
            .and_then(|value| value.parse::<u64>().ok())
            .expect("elapsed interval is recorded");

        let skip_reasons = observations
            .iter()
            .filter(|event| event.get("capture_kind").is_some_and(|kind| kind == "skip"))
            .filter_map(|event| event.get("reason").map(String::as_str))
            .collect::<Vec<_>>();
        assert!(
            skip_reasons.contains(&"foreign_workspace"),
            "foreign-workspace targets retain their typed skip reason"
        );
        assert!(
            skip_reasons.contains(&"no_readable_loom_target"),
            "targets hidden from the record user retain their typed skip reason"
        );

        let phases = observations
            .iter()
            .filter(|event| {
                event
                    .get("capture_kind")
                    .is_some_and(|kind| kind == "phase")
            })
            .collect::<Vec<_>>();
        let phase_events = phases
            .iter()
            .filter_map(|event| event.get("event").map(String::as_str))
            .collect::<Vec<_>>();
        assert!(
            phase_events.contains(&"begin"),
            "a core phase begin reached capture"
        );
        assert!(
            phase_events.contains(&"end"),
            "a core phase end reached capture"
        );
        let statements = observations
            .iter()
            .filter(|event| {
                event
                    .get("capture_kind")
                    .is_some_and(|kind| kind == "statement")
            })
            .collect::<Vec<_>>();
        assert!(
            !statements.is_empty(),
            "core statement timing reached capture"
        );
        for statement in &statements {
            let index = statement
                .get("statement_index")
                .and_then(|value| value.parse::<u64>().ok())
                .expect("allowlisted statement index");
            let count = statement
                .get("statement_count")
                .and_then(|value| value.parse::<u64>().ok())
                .expect("allowlisted statement count");
            let timing_available = statement
                .get("timing_available")
                .and_then(|value| value.parse::<bool>().ok())
                .expect("allowlisted timing availability");
            let execution_time_us = statement
                .get("execution_time_us")
                .and_then(|value| value.parse::<u64>().ok())
                .expect("allowlisted execution time");
            assert!(index < count, "statement index is within its query result");
            if !timing_available {
                assert_eq!(
                    execution_time_us, 0,
                    "unavailable statement timing preserves the emitted zero"
                );
            }
        }
    }

    let mention_edges_to = |edges: &[handshake_core::storage::LoomEdge], target: &str| {
        edges
            .iter()
            .filter(|edge| {
                edge.source_block_id == source_id
                    && edge.target_block_id == target
                    && edge.edge_type == LoomEdgeType::Mention
            })
            .count()
    };
    let edges = store
        .db
        .list_loom_edges_for_block(&workspace_id, &source_id)
        .await
        .expect("MT-170 edge readback");
    assert_eq!(
        mention_edges_to(&edges, &target_id),
        1,
        "a wikilink to a standalone same-workspace block projects exactly one mention edge"
    );
    assert_eq!(
        mention_edges_to(&edges, &other_workspace_id_block),
        0,
        "a block in another workspace is never projected"
    );
    assert_eq!(
        mention_edges_to(&edges, &stranger_block),
        0,
        "a block owned by another account is never projected"
    );
    assert_eq!(
        mention_edges_to(&edges, missing_block),
        0,
        "a missing block identity is never projected"
    );

    let backlinks = headers_with_kind(
        loom_http.get(format!(
            "{loom_base}/workspaces/{workspace_id}/loom/blocks/{target_id}/backlinks"
        )),
        "mt170-backlinks",
        "operator",
    )
    .send()
    .await
    .expect("MT-170 Loom backlinks");
    assert_eq!(backlinks.status(), 200, "MT-170 Loom backlinks route");
    let backlinks: Value = backlinks.json().await.expect("MT-170 Loom backlinks body");
    assert!(
        backlinks
            .as_array()
            .expect("Loom backlinks array")
            .iter()
            .any(|row| row["edge"]["source_block_id"] == source_id.as_str()),
        "the projected edge is visible through the Loom backlinks route: {backlinks}"
    );

    let rebuild = headers_with_kind(
        http.post(format!("{base}/knowledge/documents/{source_id}/backlinks")),
        "mt170-rebuild",
        "operator",
    )
    .send()
    .await
    .expect("MT-170 backlink rebuild");
    assert_eq!(rebuild.status(), 200, "MT-170 rebuild");
    let edges = store
        .db
        .list_loom_edges_for_block(&workspace_id, &source_id)
        .await
        .expect("MT-170 edge readback after rebuild");
    assert_eq!(
        mention_edges_to(&edges, &target_id),
        1,
        "rebuild keeps exactly one projected mention edge"
    );

    let wrong_type_source = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt170-wrong-type-source",
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": "MT170 Wrong Type Source",
        "content_json": {
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": format!("see [[{wrong_type_block}]]")}]}]
        }
    }))
    .send()
    .await
    .expect("attempt wrong-type projection");
    assert_eq!(
        wrong_type_source.status(),
        403,
        "a same-workspace non-note cannot pass the note-only record-user target guard"
    );
    let wrong_type_backlinks = headers_with_kind(
        loom_http.get(format!(
            "{loom_base}/workspaces/{workspace_id}/loom/blocks/{wrong_type_block}/backlinks"
        )),
        "mt170-wrong-type-backlinks",
        "operator",
    )
    .send()
    .await
    .expect("read wrong-type backlinks");
    assert_eq!(wrong_type_backlinks.status(), 200);
    let wrong_type_backlinks: Value = wrong_type_backlinks
        .json()
        .await
        .expect("wrong-type backlinks body");
    assert_eq!(
        wrong_type_backlinks.as_array().map(Vec::len),
        Some(0),
        "a failed wrong-type transaction creates no projected backlink"
    );

    #[cfg(feature = "surreal-test-support")]
    assert!(mt170_resolver_observation_capture::install_and_clear());
    let unreadable_source_response = headers_with_kind(
        http.post(format!("{base}/knowledge/documents")),
        "mt170-unreadable-source",
        "operator",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "title": "MT170 Unreadable Target Source",
        "content_json": {
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": format!(
                "see [[{unreadable_target_id}]]"
            )}]}]
        }
    }))
    .send()
    .await
    .expect("save source with update-only target");
    assert_eq!(
        unreadable_source_response.status(),
        200,
        "update/write on the target permits the source save"
    );
    let unreadable_source: Value = unreadable_source_response
        .json()
        .await
        .expect("update-only source body");
    let unreadable_source_id = unreadable_source["document"]["rich_document_id"]
        .as_str()
        .expect("update-only source id")
        .to_owned();
    let unreadable_backlinks = store
        .db
        .list_knowledge_document_backlinks_from(&unreadable_source_id)
        .await
        .expect("retained textual backlink for unreadable target");
    assert!(
        unreadable_backlinks
            .iter()
            .any(|backlink| backlink.target == unreadable_target_id),
        "the textual backlink is retained without a Loom projection"
    );
    let unreadable_edges = store
        .db
        .list_loom_edges_for_block(&workspace_id, &unreadable_source_id)
        .await
        .expect("no projected edge for unreadable target");
    assert_eq!(
        mention_edges_to(&unreadable_edges, &unreadable_target_id),
        0,
        "visible but endpoint-unreadable targets stay textual"
    );
    #[cfg(feature = "surreal-test-support")]
    {
        let observations = mt170_resolver_observation_capture::snapshot();
        let resolver = observations
            .iter()
            .find(|event| {
                event
                    .get("capture_kind")
                    .is_some_and(|kind| kind == "resolver")
            })
            .expect("isolated unreadable-target resolver observation");
        assert_eq!(
            resolver
                .get("candidate_input_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            resolver
                .get("candidate_id_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            resolver
                .get("returned_row_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            resolver
                .get("same_workspace_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            resolver
                .get("same_workspace_readable_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(0)
        );
        assert_eq!(
            resolver
                .get("same_workspace_unreadable_count")
                .and_then(|value| value.parse::<usize>().ok()),
            Some(1)
        );
        assert_eq!(
            resolver.get("query_outcome").map(String::as_str),
            Some("ok")
        );
        let skips = observations
            .iter()
            .filter(|event| event.get("capture_kind").is_some_and(|kind| kind == "skip"))
            .filter_map(|event| event.get("reason").map(String::as_str))
            .collect::<Vec<_>>();
        assert_eq!(
            skips,
            vec!["no_readable_loom_target"],
            "the visible-but-unreadable target emits its typed skip reason"
        );
    }
    doc_server_guard.shutdown().await;
    loom_server_guard.shutdown().await;
    stranger_loom_server_guard.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("cleanup embedded knowledge test store");
}

/// Tags typed in notes lead somewhere: the tag gets one hub, the hub lists the notes, a click on the tag finds the
/// hub, and a tag that is taken out of a note takes the connection with it. A hub that nothing uses is not shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_note_is_connected_with_the_hubs_of_its_tags() {
    async fn get(http: &reqwest::Client, url: String) -> Value {
        let response = http.get(&url).send().await.expect("loom read");
        assert_eq!(response.status(), 200, "{url}");
        response.json().await.expect("loom body")
    }
    async fn save(http: &reqwest::Client, base: &str, note: &Value, version: i64, text: &str) {
        let id = note["document"]["rich_document_id"].as_str().expect("note id");
        let response = headers_with_kind(
            http.put(format!("{base}/knowledge/documents/{id}/save")),
            "note-tags",
            "operator",
        )
        .json(&mt120_save_body(version, text))
        .send()
        .await
        .expect("save note");
        assert_eq!(response.status(), 200, "save `{text}`");
    }
    fn ids(blocks: &Value) -> Vec<&str> {
        let mut ids: Vec<&str> = blocks
            .as_array()
            .expect("blocks")
            .iter()
            .map(|block| block["block_id"].as_str().expect("block id"))
            .collect();
        ids.sort_unstable();
        ids
    }

    let store = open_embedded_store()
        .await
        .expect("isolated embedded store");
    let account = AccountFixture::install(&store.storage).await;
    let workspace_id = owned_workspace(&store, &account).await;
    let (base, http, server) = doc_server(&store, &account).await;
    let (loom_base, loom_http, loom_server) = loom_server(&store, &account).await;
    let tags = format!("{loom_base}/workspaces/{workspace_id}/loom/tags");

    let first = create_doc(&base, &http, &workspace_id, "First tagged note").await;
    let second = create_doc(&base, &http, &workspace_id, "Second tagged note").await;
    let first_id = first["document"]["block_id"].as_str().expect("first id");
    let second_id = second["document"]["block_id"].as_str().expect("second id");
    // The same new tag from two notes at the same moment, written in two ways; `C#` and `#1` are no tags.
    tokio::join!(
        save(&http, &base, &first, 1, "issue #1, written in C# at #Home, twice: #home"),
        save(&http, &base, &second, 1, "also at #home"),
    );

    let hubs = get(&loom_http, tags.clone()).await;
    let hub = match ids(&hubs).as_slice() {
        [hub] => (*hub).to_owned(),
        other => panic!("one hub for one tag: {other:?}"),
    };
    assert_eq!(hubs[0]["title"], "home");
    let mut both = vec![first_id, second_id];
    both.sort_unstable();
    let members = get(&loom_http, format!("{tags}/{hub}/blocks")).await;
    assert_eq!(ids(&members), both, "the hub lists each note once");
    let resolved = get(
        &loom_http,
        format!("{tags}/resolve-name?canonical_name=home"),
    )
    .await;
    assert_eq!(resolved, json!({"status": "resolved", "block_id": hub}));

    save(&http, &base, &first, 2, "the tag is gone").await;
    let members = get(&loom_http, format!("{tags}/{hub}/blocks")).await;
    assert_eq!(
        ids(&members),
        [second_id],
        "only the note that kept the tag"
    );

    save(&http, &base, &second, 2, "gone here too").await;
    let graph = format!("{loom_base}/workspaces/{workspace_id}/loom/graph/global");
    assert_eq!(get(&loom_http, tags.clone()).await, json!([]));
    let shown = get(&loom_http, graph.clone()).await.to_string();
    assert!(shown.contains(second_id) && !shown.contains(&hub));
    save(&http, &base, &second, 3, "back at #home").await;
    assert_eq!(ids(&get(&loom_http, tags.clone()).await), [hub.as_str()]);
    let shown = get(&loom_http, graph).await.to_string();
    assert!(shown.contains(&hub), "used again, shown again");

    server.shutdown().await;
    loom_server.shutdown().await;
    store
        .close_and_remove()
        .await
        .expect("remove embedded store");
}
