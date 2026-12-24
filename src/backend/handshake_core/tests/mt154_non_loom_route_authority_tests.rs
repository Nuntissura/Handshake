//! WP-KERNEL-012 MT-154: non-Loom route authority matrix through the real mounted router
//! (`handshake_core::api::routes`) against an isolated embedded SurrealDB store.
//!
//! Master Spec 02-system-architecture.md:2758 (deny by default on every executable backend
//! boundary), :2773 (privileged sessions never execute ordinary protected-resource flows), :2776
//! (record-user table/field permissions plus ResourceBroker are the non-bypassable data boundary),
//! LM-RLS-001/002. Every family proves: the owner succeeds and the canonical row reflects the change;
//! an anonymous caller gets the constant denial with no side effect; a second account gets the
//! constant denial (or an empty list) with no side effect; and, where a workspace grant can express
//! it, a same-account read-only (viewer) principal is denied the write.
#![cfg(all(feature = "surreal-test-support", feature = "test-utils"))]

#[path = "knowledge_ingestion_support/mod.rs"]
mod embedded_knowledge_support;

#[path = "account_session_support/mod.rs"]
mod account_session_support;

use std::sync::Arc;

use account_session_support::{NativeBindingEnv, OwnerSession, NATIVE_BINDING_ENV_LOCK};
use async_trait::async_trait;
use embedded_knowledge_support::{open_embedded_store, EmbeddedKnowledgeStore};
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::diagnostics::{DiagFilter, Diagnostic, DiagnosticsStore, ProblemGroup};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::llm::{
    CompletionRequest, CompletionResponse, LlmClient, LlmError, ModelProfile, TokenUsage,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use reqwest::StatusCode;
use serde_json::{json, Value};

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

fn app_state(store: &EmbeddedKnowledgeStore) -> AppState {
    let recorder = Arc::new(NoopRecorder);
    AppState {
        storage: Arc::new(store.db.clone()),
        surreal: store.storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client: Arc::new(NoopLlmClient {
            profile: ModelProfile::new("mt154-route-authority".to_string(), 4096),
        }),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    }
}

/// One test body: the isolated store, the full mounted router on loopback, and two accounts
/// (owner A and a different account B) bound to the same live native binding.
struct Matrix {
    store: EmbeddedKnowledgeStore,
    state: AppState,
    base: String,
    owner: OwnerSession,
    other: OwnerSession,
    workspace_id: String,
    server: Option<tokio::task::JoinHandle<()>>,
    // Drop order: binding (restores the env) before the lock.
    _binding: NativeBindingEnv,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl Matrix {
    async fn start() -> Self {
        // Open the isolated store before taking the process-wide binding lock: store open does not
        // read HANDSHAKE_STAGE_BINDING_FILE, and a stalled open must not serialize the whole file.
        let store = open_embedded_store()
            .await
            .expect("isolated embedded store is required for the MT-154 route matrix");
        let lock = NATIVE_BINDING_ENV_LOCK.lock().await;
        let binding = NativeBindingEnv::install();
        let owner = OwnerSession::provision(&store.storage, binding.token()).await;
        let other = OwnerSession::provision(&store.storage, binding.token()).await;
        let state = app_state(&store);
        let workspace_id = owner.create_workspace(&state).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind MT-154 loopback listener");
        let addr = listener.local_addr().expect("MT-154 listener addr");
        let app = handshake_core::api::routes(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("MT-154 route server");
        });
        Self {
            store,
            state,
            base: format!("http://{addr}"),
            owner,
            other,
            workspace_id,
            server: Some(server),
            _binding: binding,
            _lock: lock,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// The same Owner account's read-only principal (LM-RLS-001 viewer): a second principal in the
    /// owner's account and access space whose only grant on the workspace is Read with fs.read and
    /// fr.read. Returns `None` when the harness cannot express it.
    async fn viewer(&self) -> Option<OwnerSession> {
        use handshake_core::storage::surreal::resource_authority::{
            ProvisionedIdentity, ResourceAction, ResourceGrantSpec,
        };
        use sha2::{Digest, Sha256};
        let viewer_key = format!("route-harness-viewer-{}", uuid::Uuid::now_v7());
        let capabilities = vec!["fs.read".to_owned(), "fr.read".to_owned()];
        let principal = self
            .store
            .storage
            .provision_principal(
                &self.owner.actor_id,
                &viewer_key,
                "human_account",
                &viewer_key,
                "Operator",
                &capabilities,
                &self.owner.actor_id,
                Some(&hex::encode(Sha256::digest(
                    self.owner.channel_binding_token.as_bytes(),
                ))),
                std::time::Duration::from_secs(3600),
            )
            .await
            .ok()?;
        if principal.identity.account_id != self.owner.account_id
            || principal.identity.access_space_id != self.owner.access_space_id
        {
            return None;
        }
        let workspace_resource = self
            .store
            .storage
            .register_workspace_resource(
                &ProvisionedIdentity {
                    account_id: self.owner.account_id.clone(),
                    principal_id: self.owner.principal_id.clone(),
                    access_space_id: self.owner.access_space_id.clone(),
                },
                &self.workspace_id,
            )
            .await
            .ok()?;
        self.store
            .storage
            .grant_resource(
                &self.owner.account_id,
                &self.owner.access_space_id,
                ResourceGrantSpec {
                    principal_id: principal.identity.principal_id.clone(),
                    resource_id: workspace_resource.resource_id,
                    actions: vec![ResourceAction::Read],
                    capability_ids: capabilities,
                    expires_at: None,
                    delegation_chain: Vec::new(),
                },
            )
            .await
            .ok()?;
        Some(OwnerSession {
            session_token: principal.session.token,
            channel_binding_token: self.owner.channel_binding_token.clone(),
            account_id: principal.identity.account_id,
            principal_id: principal.identity.principal_id,
            access_space_id: principal.identity.access_space_id,
            session_id: principal.session.session_id,
            actor_id: viewer_key,
        })
    }
}

impl Drop for Matrix {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.abort();
        }
    }
}

/// Anonymous: no credential headers at all.
fn anonymous() -> reqwest::Client {
    reqwest::Client::new()
}

async fn status_and_json(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let text = response.text().await.expect("read response body");
    let body = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    (status, body)
}

/// The constant denial every protected route answers (api::authority::constant_denial).
fn assert_constant_denial(status: StatusCode, body: &Value, what: &str) {
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{what}: expected constant 403, got {body}"
    );
    assert_eq!(
        body["error"], "HSK-403-PROTECTED-RESOURCE",
        "{what}: constant denial body, got {body}"
    );
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: calendar (mt154_calendar_routes_authority)
// ---------------------------------------------------------------------------------------------

/// Seeds one timed calendar event through the storage layer (no route creates events; the calendar
/// sync workflow owns event writes). The source itself is created through the owner's PUT route.
async fn mt154_seed_calendar_event(m: &Matrix, source_id: &str, event_id: &str) {
    use chrono::TimeZone;
    use handshake_core::storage::{
        CalendarEventExportMode, CalendarEventStatus, CalendarEventUpsert, CalendarEventVisibility,
        WriteContext,
    };
    m.state
        .storage
        .upsert_calendar_event(
            &WriteContext::human(None),
            CalendarEventUpsert {
                id: event_id.to_owned(),
                workspace_id: m.workspace_id.clone(),
                source_id: source_id.to_owned(),
                external_id: None,
                external_etag: None,
                title: "MT-154 owner event".to_owned(),
                description: None,
                location: None,
                start_ts_utc: chrono::Utc.with_ymd_and_hms(2026, 7, 3, 9, 0, 0).unwrap(),
                end_ts_utc: chrono::Utc.with_ymd_and_hms(2026, 7, 3, 10, 0, 0).unwrap(),
                start_local: Some("2026-07-03T09:00:00".to_owned()),
                end_local: Some("2026-07-03T10:00:00".to_owned()),
                tzid: "UTC".to_owned(),
                all_day: false,
                start_date: None,
                end_date_exclusive: None,
                was_floating: false,
                normalization_note: None,
                status: CalendarEventStatus::Confirmed,
                visibility: CalendarEventVisibility::Private,
                export_mode: CalendarEventExportMode::FullExport,
                rrule: None,
                rdate: vec![],
                exdate: vec![],
                is_recurring: false,
                series_id: None,
                instance_key: None,
                is_override: false,
                source_last_seen_at: None,
                attendees: json!([]),
                links: json!([]),
                provider_payload: None,
            },
        )
        .await
        .expect("seed MT-154 calendar event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_calendar_routes_authority() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let source_url = |id: &str| m.url(&format!("/workspaces/{ws}/calendar/sources/{id}"));
    let events_url = m.url(&format!(
        "/workspaces/{ws}/calendar/events?from_date=2026-07-03&to_date_exclusive=2026-07-04\
         &from_utc=2026-07-03T00:00:00Z&to_utc=2026-07-04T00:00:00Z&view_tzid=UTC"
    ));
    let spans_url = m.url(&format!("/workspaces/{ws}/calendar/activity-spans"));
    let source_body = |name: &str| {
        json!({
            "display_name": name,
            "provider_type": "local",
            "write_policy": "read_only_import",
            "default_tzid": "UTC",
        })
    };

    // Owner positive: the source is created as the session principal, never the header actor.
    let (status, body) = status_and_json(
        owner
            .put(source_url("mt154-src"))
            .header("x-hsk-actor-id", "mt154-forged-header-actor")
            .json(&source_body("MT-154 owner calendar"))
            .send()
            .await
            .expect("owner PUT calendar source"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner PUT calendar source: {body}");
    assert_eq!(body["id"], "mt154-src");
    assert_eq!(body["workspace_id"], ws.as_str());

    // Anonymous: constant denial on every calendar route, no side effect.
    for (what, request) in [
        (
            "anonymous PUT source",
            anonymous()
                .put(source_url("mt154-anon-src"))
                .json(&source_body("anon")),
        ),
        ("anonymous GET events", anonymous().get(events_url.clone())),
        (
            "anonymous GET spans",
            anonymous().get(format!("{spans_url}?event_id=mt154-evt")),
        ),
        (
            "anonymous POST span",
            anonymous().post(spans_url.clone()).json(&json!({
                "span_id": "CAS-mt154-anon",
                "calendar_event_id": "mt154-evt",
                "started_utc": "2026-07-03T09:05:00Z"
            })),
        ),
    ] {
        let (status, body) = status_and_json(request.send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }

    // A different account: constant denial on the owner's workspace (read and write), no side effect.
    for (what, request) in [
        (
            "other PUT existing source",
            other
                .put(source_url("mt154-src"))
                .json(&source_body("hijacked")),
        ),
        (
            "other PUT new source",
            other
                .put(source_url("mt154-other-src"))
                .json(&source_body("other")),
        ),
        ("other GET events", other.get(events_url.clone())),
        (
            "other GET spans",
            other.get(format!("{spans_url}?event_id=mt154-evt")),
        ),
        (
            "other POST span",
            other.post(spans_url.clone()).json(&json!({
                "span_id": "CAS-mt154-other",
                "calendar_event_id": "mt154-evt",
                "started_utc": "2026-07-03T09:05:00Z"
            })),
        ),
    ] {
        let (status, body) = status_and_json(request.send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }

    // Same-account read-only principal: may read, may not write.
    if let Some(viewer) = m.viewer().await {
        let viewer = viewer.client();
        let (status, body) = status_and_json(
            viewer
                .put(source_url("mt154-src"))
                .json(&source_body("viewer edit"))
                .send()
                .await
                .expect("viewer PUT source"),
        )
        .await;
        assert_constant_denial(status, &body, "viewer PUT source");
        let (status, body) = status_and_json(
            viewer
                .post(spans_url.clone())
                .json(&json!({
                    "span_id": "CAS-mt154-viewer",
                    "calendar_event_id": "mt154-evt",
                    "started_utc": "2026-07-03T09:05:00Z"
                }))
                .send()
                .await
                .expect("viewer POST span"),
        )
        .await;
        assert_constant_denial(status, &body, "viewer POST span");
        let status = viewer
            .get(events_url.clone())
            .send()
            .await
            .expect("viewer GET events")
            .status();
        assert_eq!(status, StatusCode::OK, "viewer reads calendar events");
    }

    // Owner reads its events and records an activity span as the record user.
    mt154_seed_calendar_event(&m, "mt154-src", "mt154-evt").await;
    let (status, events) = status_and_json(
        owner
            .get(events_url.clone())
            .send()
            .await
            .expect("owner GET events"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner GET events: {events}");
    let events = events.as_array().expect("events array");
    assert_eq!(events.len(), 1, "exactly the owner's event: {events:?}");
    assert_eq!(events[0]["id"], "mt154-evt");
    let (status, span) = status_and_json(
        owner
            .post(spans_url.clone())
            .json(&json!({
                "span_id": "CAS-mt154-owner",
                "calendar_event_id": "mt154-evt",
                "started_utc": "2026-07-03T09:05:00Z",
                "edited_doc_ids": ["DOC-MT154"]
            }))
            .send()
            .await
            .expect("owner POST span"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "owner POST span: {span}");
    assert_eq!(span["span_id"], "CAS-mt154-owner");

    // The other account can neither read nor overwrite the owner's span id or event.
    let (status, body) = status_and_json(
        other
            .get(format!("{spans_url}?event_id=mt154-evt"))
            .send()
            .await
            .expect("other GET spans after owner write"),
    )
    .await;
    assert_constant_denial(status, &body, "other GET spans after owner write");
    let (status, body) = status_and_json(
        other
            .get(events_url.clone())
            .send()
            .await
            .expect("other GET events after seed"),
    )
    .await;
    assert_constant_denial(status, &body, "other GET events after seed");

    // Canonical re-read (owner routes + the stored rows).
    let (status, spans) = status_and_json(
        owner
            .get(format!("{spans_url}?event_id=mt154-evt"))
            .send()
            .await
            .expect("owner GET spans"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner GET spans: {spans}");
    assert_eq!(spans.as_array().map(Vec::len), Some(1), "{spans}");
    assert_eq!(spans[0]["span_id"], "CAS-mt154-owner");
    assert_eq!(spans[0]["edited_doc_ids"], json!(["DOC-MT154"]));
    let stored = m
        .state
        .storage
        .get_calendar_source(&ws, "mt154-src")
        .await
        .expect("re-read calendar source")
        .expect("owner source persisted");
    assert_eq!(stored.display_name, "MT-154 owner calendar");
    assert_eq!(
        stored.last_actor_id.as_deref(),
        Some(m.owner.actor_id.as_str()),
        "the write actor is the session principal, not the header actor"
    );
    for absent in ["mt154-anon-src", "mt154-other-src"] {
        assert!(
            m.state
                .storage
                .get_calendar_source(&ws, absent)
                .await
                .expect("re-read denied source")
                .is_none(),
            "denied PUT {absent} left no row"
        );
    }
    assert_eq!(
        m.state
            .storage
            .list_calendar_sources(&ws)
            .await
            .expect("list calendar sources")
            .len(),
        1
    );
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: stage (mt154_stage_routes_authority)
// ---------------------------------------------------------------------------------------------

fn mt154_stage_capture_body(idempotency_key: &str, bytes: &[u8]) -> Value {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    json!({
        "schema_version": handshake_core::api::stage::STAGE_CAPTURE_SCHEMA,
        "idempotency_key": idempotency_key,
        "correlation_id": format!("{idempotency_key}-correlation"),
        "content_kind": "selection",
        "label": "MT-154 stage capture",
        "content_type": "text/plain",
        "content_base64": BASE64.encode(bytes),
        "source_ref": "note://mt154-stage",
    })
}

async fn mt154_stage_artifact_rows(m: &Matrix) -> u64 {
    let inspector = m.store.storage.test_inspector();
    let selector = inspector
        .table_selector("stage_capture_artifacts")
        .await
        .expect("select stage_capture_artifacts");
    inspector
        .row_count(&selector, handshake_core::storage::surreal::RowFilter::All)
        .await
        .expect("count stage_capture_artifacts rows")
}

/// AC-154-2/3/5/9 for POST /workspaces/:ws/stage/artifacts and GET .../:id, .../:id/content.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_stage_routes_authority() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let create_url = m.url(&format!("/workspaces/{ws}/stage/artifacts"));
    let binding_token = m._binding.token().to_owned();
    let bytes = b"MT-154 exact stage bytes\0\xC3\xA9";
    let request = mt154_stage_capture_body("mt154-stage-capture", bytes);

    // Anonymous, binding-only (native MCP token without an account session: no record user),
    // another account and the same-account viewer are all refused before any row is written.
    let mut denied = vec![
        (
            "anonymous POST capture",
            anonymous().post(create_url.clone()),
        ),
        (
            "binding-only POST capture",
            anonymous()
                .post(create_url.clone())
                .header("x-hsk-session-token", &binding_token),
        ),
        (
            "binding token presented as a session POST capture",
            anonymous()
                .post(create_url.clone())
                .header("x-hsk-session-token", &binding_token)
                .header("x-hsk-channel-binding-token", &binding_token),
        ),
        ("other account POST capture", other.post(create_url.clone())),
    ];
    let viewer = m.viewer().await;
    if let Some(viewer) = &viewer {
        denied.push((
            "viewer POST capture",
            viewer.client().post(create_url.clone()),
        ));
    }
    for (what, request_builder) in denied {
        let (status, body) =
            status_and_json(request_builder.json(&request).send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }
    assert_eq!(
        mt154_stage_artifact_rows(&m).await,
        0,
        "denied Stage captures leave no artifact row"
    );

    // Owner positive: created as the session principal, never the header actor.
    let (status, created) = status_and_json(
        owner
            .post(create_url.clone())
            .header("x-hsk-actor-id", "mt154-forged-stage-actor")
            .header("x-hsk-actor-kind", "system")
            .json(&request)
            .send()
            .await
            .expect("owner POST capture"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "owner POST capture: {created}");
    let artifact_id = created["artifact_id"]
        .as_str()
        .expect("created artifact id")
        .to_owned();
    let artifact_url = m.url(&format!("/workspaces/{ws}/stage/artifacts/{artifact_id}"));
    let content_url = format!("{artifact_url}/content");

    let (status, fetched) = status_and_json(
        owner
            .get(artifact_url.clone())
            .send()
            .await
            .expect("owner GET artifact"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner GET artifact: {fetched}");
    assert_eq!(fetched["artifact_id"], artifact_id.as_str());
    assert_eq!(fetched["workspace_id"], ws.as_str());
    assert_eq!(
        fetched["event_ledger_event_id"],
        created["event_ledger_event_id"]
    );
    let content = owner
        .get(content_url.clone())
        .send()
        .await
        .expect("owner GET content");
    assert_eq!(content.status(), StatusCode::OK);
    assert_eq!(
        content.bytes().await.expect("owner content bytes").as_ref(),
        bytes
    );

    // Reads: anonymous, binding-only and the other account get the constant denial.
    for url in [&artifact_url, &content_url] {
        for (what, request_builder) in [
            ("anonymous GET", anonymous().get(url.as_str())),
            (
                "binding-only GET",
                anonymous()
                    .get(url.as_str())
                    .header("x-hsk-session-token", &binding_token),
            ),
            ("other account GET", other.get(url.as_str())),
        ] {
            let (status, body) = status_and_json(request_builder.send().await.expect(what)).await;
            assert_constant_denial(status, &body, what);
        }
    }
    // The same-account viewer holds the workspace read grant: it may read, but not capture.
    if let Some(viewer) = &viewer {
        let status = viewer
            .client()
            .get(artifact_url.clone())
            .send()
            .await
            .expect("viewer GET artifact")
            .status();
        assert_eq!(status, StatusCode::OK, "viewer reads the Stage artifact");
    }

    // The other account cannot overwrite or replay the owner's capture key.
    let (status, body) = status_and_json(
        other
            .post(create_url.clone())
            .json(&mt154_stage_capture_body("mt154-stage-capture", b"hijack"))
            .send()
            .await
            .expect("other POST same key"),
    )
    .await;
    assert_constant_denial(status, &body, "other POST same idempotency key");

    // Canonical re-read of the stored row and both receipts.
    assert_eq!(
        mt154_stage_artifact_rows(&m).await,
        1,
        "exactly the owner's artifact"
    );
    let stored = handshake_core::storage::StageArtifactStore::new(m.state.surreal.clone())
        .get_stage_artifact(&ws, &artifact_id)
        .await
        .expect("re-read stage artifact")
        .expect("owner stage artifact persisted");
    assert_eq!(stored.content_bytes, bytes.to_vec());
    assert_eq!(
        stored.actor_id, m.owner.actor_id,
        "the artifact actor is the session principal, not the header actor"
    );
    for (aggregate, event_type) in [
        (
            "stage_capture_artifact",
            handshake_core::kernel::KernelEventType::ArtifactStored,
        ),
        (
            "stage_capture_authorization",
            handshake_core::kernel::KernelEventType::ToolDecisionRecorded,
        ),
    ] {
        let receipts = m
            .state
            .storage
            .list_kernel_events_for_aggregate(aggregate, &artifact_id)
            .await
            .expect("list Stage receipts");
        assert_eq!(receipts.len(), 1, "{aggregate}: exactly one receipt");
        assert_eq!(receipts[0].event_type, event_type);
        assert_eq!(
            receipts[0].actor.actor_id(),
            m.owner.actor_id,
            "{aggregate}: the receipt actor is the session principal"
        );
        assert_eq!(receipts[0].payload["workspace_id"], ws.as_str());
        assert_eq!(receipts[0].payload["decision_outcome"], "allow");
    }
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: canvases (mt154_canvases_routes_authority)
// ---------------------------------------------------------------------------------------------

fn mt154_canvas_graph_body() -> Value {
    json!({
        "nodes": [
            {"id": "mt154-node-a", "kind": "note", "position_x": 1.0, "position_y": 2.0, "data": {"text": "a"}},
            {"id": "mt154-node-b", "kind": "note", "position_x": 3.0, "position_y": 4.0, "data": {"text": "b"}}
        ],
        "edges": [
            {"id": "mt154-edge-ab", "from_node_id": "mt154-node-a", "to_node_id": "mt154-node-b", "kind": "link"}
        ]
    })
}

/// Owner re-read of `/canvases/:id`: returns (title, node count, edge count).
async fn mt154_owner_canvas(m: &Matrix, canvas_id: &str) -> (String, usize, usize) {
    let (status, body) = status_and_json(
        m.owner
            .client()
            .get(m.url(&format!("/canvases/{canvas_id}")))
            .send()
            .await
            .expect("owner GET canvas"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner GET canvas: {body}");
    (
        body["title"].as_str().expect("canvas title").to_owned(),
        body["nodes"].as_array().map(Vec::len).unwrap_or(0),
        body["edges"].as_array().map(Vec::len).unwrap_or(0),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_canvases_routes_authority() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let list_url = m.url(&format!("/workspaces/{ws}/canvases"));

    // Owner positive: create, replace graph, rename, read back.
    let (status, created) = status_and_json(
        owner
            .post(list_url.clone())
            .header("x-hsk-actor-id", "mt154-forged-header-actor")
            .json(&json!({"title": "MT-154 owner canvas"}))
            .send()
            .await
            .expect("owner POST canvas"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "owner POST canvas: {created}");
    assert_eq!(created["workspace_id"], ws.as_str());
    let canvas_id = created["id"].as_str().expect("canvas id").to_owned();
    let canvas_url = m.url(&format!("/canvases/{canvas_id}"));
    let (status, graph) = status_and_json(
        owner
            .put(canvas_url.clone())
            .json(&mt154_canvas_graph_body())
            .send()
            .await
            .expect("owner PUT canvas graph"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner PUT canvas graph: {graph}");
    assert_eq!(graph["nodes"].as_array().map(Vec::len), Some(2));
    assert_eq!(graph["edges"].as_array().map(Vec::len), Some(1));
    let (status, renamed) = status_and_json(
        owner
            .patch(canvas_url.clone())
            .json(&json!({"title": "MT-154 renamed"}))
            .send()
            .await
            .expect("owner PATCH canvas"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner PATCH canvas: {renamed}");
    assert_eq!(
        mt154_owner_canvas(&m, &canvas_id).await,
        ("MT-154 renamed".to_owned(), 2, 1)
    );
    let (status, listed) = status_and_json(
        owner
            .get(list_url.clone())
            .send()
            .await
            .expect("owner GET canvases"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner GET canvases: {listed}");
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(listed[0]["id"], canvas_id.as_str());

    // Anonymous and a different account: constant denial everywhere, including for an unknown
    // canvas id (existence is never disclosed).
    let missing_url = m.url("/canvases/mt154-canvas-does-not-exist");
    for (who, client) in [("anonymous", anonymous()), ("other", other.clone())] {
        for (what, request) in [
            (
                "POST canvas",
                client
                    .post(list_url.clone())
                    .json(&json!({"title": "intruder"})),
            ),
            ("GET canvases", client.get(list_url.clone())),
            ("GET canvas", client.get(canvas_url.clone())),
            ("GET missing canvas", client.get(missing_url.clone())),
            (
                "PATCH canvas",
                client
                    .patch(canvas_url.clone())
                    .json(&json!({"title": "intruder"})),
            ),
            (
                "PUT canvas graph",
                client
                    .put(canvas_url.clone())
                    .json(&json!({"nodes": [], "edges": []})),
            ),
            ("DELETE canvas", client.delete(canvas_url.clone())),
        ] {
            let what = format!("{who} {what}");
            let (status, body) = status_and_json(request.send().await.expect(&what)).await;
            assert_constant_denial(status, &body, &what);
        }
    }

    // The other account works in its own workspace, and the owner cannot reach that canvas.
    let other_ws = m.other.create_workspace(&m.state).await;
    let (status, other_canvas) = status_and_json(
        other
            .post(m.url(&format!("/workspaces/{other_ws}/canvases")))
            .json(&json!({"title": "other canvas"}))
            .send()
            .await
            .expect("other POST own canvas"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "other POST own canvas: {other_canvas}"
    );
    let other_canvas_id = other_canvas["id"].as_str().expect("other canvas id");
    let (status, body) = status_and_json(
        owner
            .get(m.url(&format!("/canvases/{other_canvas_id}")))
            .send()
            .await
            .expect("owner GET other canvas"),
    )
    .await;
    assert_constant_denial(status, &body, "owner GET other account canvas");
    let (status, body) = status_and_json(
        owner
            .delete(m.url(&format!("/canvases/{other_canvas_id}")))
            .send()
            .await
            .expect("owner DELETE other canvas"),
    )
    .await;
    assert_constant_denial(status, &body, "owner DELETE other account canvas");

    // Same-account read-only principal: may read, may not write.
    if let Some(viewer) = m.viewer().await {
        let viewer = viewer.client();
        let status = viewer
            .get(canvas_url.clone())
            .send()
            .await
            .expect("viewer GET canvas")
            .status();
        assert_eq!(status, StatusCode::OK, "viewer reads the canvas");
        for (what, request) in [
            (
                "viewer POST canvas",
                viewer
                    .post(list_url.clone())
                    .json(&json!({"title": "viewer"})),
            ),
            (
                "viewer PATCH canvas",
                viewer
                    .patch(canvas_url.clone())
                    .json(&json!({"title": "viewer"})),
            ),
            (
                "viewer PUT canvas graph",
                viewer
                    .put(canvas_url.clone())
                    .json(&json!({"nodes": [], "edges": []})),
            ),
            ("viewer DELETE canvas", viewer.delete(canvas_url.clone())),
        ] {
            let (status, body) = status_and_json(request.send().await.expect(what)).await;
            assert_constant_denial(status, &body, what);
        }
    }

    // Canonical re-read: every denied request left the owner's canvas and list unchanged.
    assert_eq!(
        mt154_owner_canvas(&m, &canvas_id).await,
        ("MT-154 renamed".to_owned(), 2, 1)
    );
    let (_, listed) = status_and_json(
        owner
            .get(list_url.clone())
            .send()
            .await
            .expect("owner re-list canvases"),
    )
    .await;
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    let stored = m
        .state
        .storage
        .get_canvas_with_graph(&canvas_id)
        .await
        .expect("re-read stored canvas");
    assert_eq!(stored.canvas.title, "MT-154 renamed");
    assert_eq!((stored.nodes.len(), stored.edges.len()), (2, 1));

    // Owner delete; the canvas is then indistinguishable from one that never existed.
    let status = owner
        .delete(canvas_url.clone())
        .send()
        .await
        .expect("owner DELETE canvas")
        .status();
    assert_eq!(status, StatusCode::NO_CONTENT, "owner DELETE canvas");
    let (status, body) = status_and_json(
        owner
            .get(canvas_url.clone())
            .send()
            .await
            .expect("owner GET deleted canvas"),
    )
    .await;
    assert_constant_denial(status, &body, "owner GET deleted canvas");
    let (_, listed) = status_and_json(
        owner
            .get(list_url.clone())
            .send()
            .await
            .expect("owner list after delete"),
    )
    .await;
    assert_eq!(listed, json!([]));
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: preferences (mt154_preferences_routes_authority_and_receipt_visibility)
// ---------------------------------------------------------------------------------------------

/// AC-154-3 + AC-154-5: workspace preferences authorize the workspace resource and run as the record
/// user; the PREFERENCE_RECORD_CHANGED receipt carries the session principal (never the header actor)
/// and is readable by the owner through the aggregate route, while another account reads 0 receipts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_preferences_routes_authority_and_receipt_visibility() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let pref = "view-defaults.editor.tab-size";
    let list_url = m.url(&format!("/workspaces/{ws}/preferences"));
    let pref_url = m.url(&format!("/workspaces/{ws}/preferences/{pref}"));
    let reset_url = m.url(&format!("/workspaces/{ws}/preferences/{pref}/reset"));
    let history_url = m.url(&format!("/workspaces/{ws}/preferences/{pref}/history"));
    let aggregate_url = m.url(&format!(
        "/kernel/events/aggregates/preference_record/workspace:{ws}:{pref}"
    ));

    // Owner positive: the forged header actor is ignored; the session principal is the writer.
    let (status, body) = status_and_json(
        owner
            .put(pref_url.clone())
            .header("x-hsk-actor-id", "mt154-forged-header-actor")
            .json(&json!({ "value": 2 }))
            .send()
            .await
            .expect("owner PUT preference"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner PUT preference: {body}");
    assert_eq!(body["record"]["value"], json!(2));
    assert_eq!(body["record"]["updated_by"], m.owner.actor_id.as_str());
    assert_eq!(body["receipt"]["actor"], m.owner.actor_id.as_str());
    let event_id = body["receipt"]["event_ledger_event_id"]
        .as_str()
        .expect("receipt event id")
        .to_owned();

    // Canonical re-read through every read route.
    let owner_reads = |owner: &reqwest::Client| {
        let owner = owner.clone();
        let pref_url = pref_url.clone();
        let history_url = history_url.clone();
        let list_url = list_url.clone();
        async move {
            let (status, record) = status_and_json(
                owner
                    .get(pref_url)
                    .send()
                    .await
                    .expect("owner GET preference"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "owner GET preference: {record}");
            let (status, history) = status_and_json(
                owner
                    .get(history_url)
                    .send()
                    .await
                    .expect("owner GET history"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "owner GET history: {history}");
            let (status, list) =
                status_and_json(owner.get(list_url).send().await.expect("owner GET list")).await;
            assert_eq!(status, StatusCode::OK, "owner GET list: {list}");
            (record, history, list)
        }
    };
    let (record, history, list) = owner_reads(&owner).await;
    assert_eq!(record["record"]["value"], json!(2));
    assert_eq!(record["record"]["revision"], json!(1));
    assert_eq!(history["receipts"].as_array().map(Vec::len), Some(1));
    assert!(
        list["preferences"]
            .as_array()
            .expect("preference projection")
            .iter()
            .any(|row| row["preference_id"] == pref && row["value"] == json!(2)),
        "projection shows the owner's value: {list}"
    );

    // AC-154-5: the owner reads the session-attributed receipt through the aggregate route.
    let (status, events) = status_and_json(
        owner
            .get(aggregate_url.clone())
            .send()
            .await
            .expect("owner GET preference aggregate"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner aggregate read: {events}");
    let events = events.as_array().expect("owner aggregate events").clone();
    assert_eq!(
        events.len(),
        1,
        "owner sees the preference receipt: {events:?}"
    );
    assert_eq!(events[0]["event_id"], event_id.as_str());
    assert_eq!(events[0]["event_type"], "PREFERENCE_RECORD_CHANGED");
    assert_eq!(
        events[0]["actor"],
        json!({ "kind": "operator", "id": m.owner.actor_id })
    );
    assert_eq!(events[0]["payload"]["workspace_id"], ws.as_str());

    // Anonymous and a different account: constant denial on every route, no side effect.
    for (label, client) in [("anonymous", anonymous()), ("other", other.clone())] {
        for (what, request) in [
            ("GET list", client.get(list_url.clone())),
            ("GET preference", client.get(pref_url.clone())),
            ("GET history", client.get(history_url.clone())),
            (
                "PUT preference",
                client.put(pref_url.clone()).json(&json!({ "value": 9 })),
            ),
            ("POST reset", client.post(reset_url.clone())),
        ] {
            let what = format!("{label} {what}");
            let (status, body) = status_and_json(request.send().await.expect(&what)).await;
            assert_constant_denial(status, &body, &what);
        }
    }
    let (status, events) = status_and_json(
        other
            .get(aggregate_url.clone())
            .send()
            .await
            .expect("other GET preference aggregate"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "other aggregate read: {events}");
    assert_eq!(
        events,
        json!([]),
        "another account reads 0 preference receipts"
    );

    // Same-account read-only principal: reads, never writes.
    if let Some(viewer) = m.viewer().await {
        let viewer = viewer.client();
        let (status, body) = status_and_json(
            viewer
                .put(pref_url.clone())
                .json(&json!({ "value": 9 }))
                .send()
                .await
                .expect("viewer PUT preference"),
        )
        .await;
        assert_constant_denial(status, &body, "viewer PUT preference");
        let status = viewer
            .get(pref_url.clone())
            .send()
            .await
            .expect("viewer GET preference")
            .status();
        assert_eq!(status, StatusCode::OK, "viewer reads the preference");
    }

    // The owner's row is unchanged by every denied request.
    let (record, history, _) = owner_reads(&owner).await;
    assert_eq!(record["record"]["value"], json!(2));
    assert_eq!(record["record"]["revision"], json!(1));
    assert_eq!(history["receipts"].as_array().map(Vec::len), Some(1));

    // Owner reset: a second session-attributed receipt, value back to the registry default.
    let (status, body) = status_and_json(
        owner
            .post(reset_url.clone())
            .send()
            .await
            .expect("owner POST reset"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner reset: {body}");
    assert_eq!(body["record"]["value"], json!(4));
    assert_eq!(body["record"]["revision"], json!(2));
    let (status, events) = status_and_json(
        owner
            .get(aggregate_url.clone())
            .send()
            .await
            .expect("owner GET preference aggregate after reset"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(events.as_array().map(Vec::len), Some(2), "{events}");
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: locus (mt154_locus_routes_require_session)
// ---------------------------------------------------------------------------------------------

/// AC-154-2 + AC-154-4 (D-154-3): the Locus resolve routes need a live account session and the
/// path workspace's read grant, and the lookup runs as the record user. `work_packets` /
/// `micro_tasks` rows are account-owned: a row a root/system writer created (owner NONE) is
/// invisible to every account and indistinguishable from a missing id (no root-read bypass).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_locus_routes_require_session() {
    use handshake_core::storage::StructuredCollaborationStore;
    use handshake_core::workflows::locus::types as locus_types;
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let other_ws = m.other.create_workspace(&m.state).await;

    // A system-written (root) work packet: no owning account.
    m.store
        .db
        .execute_locus_operation(locus_types::LocusOperation::CreateWp(
            locus_types::LocusCreateWpParams {
                wp_id: "WP-MT154-SYSTEM".to_owned(),
                title: "MT-154 system work packet".to_owned(),
                description: "Root-written; no owner_account_id.".to_owned(),
                priority: 1,
                kind: locus_types::WorkPacketType::Test,
                phase: locus_types::WorkPacketPhase::Phase1,
                routing: locus_types::RoutingPolicy::GovStandard,
                task_packet_path: None,
                assignee: None,
                labels: None,
                spec_session_id: None,
                reporter: "mt154-locus-test".to_owned(),
            },
        ))
        .await
        .expect("root seeds a system work packet");

    let wp_url = |ws: &str, id: &str| m.url(&format!("/workspaces/{ws}/locus/work-packets/{id}"));
    let mt_url = |ws: &str, id: &str| m.url(&format!("/workspaces/{ws}/locus/microtasks/{id}"));

    // Anonymous: constant denial on both routes.
    for (what, url) in [
        ("anonymous GET work packet", wp_url(&ws, "WP-MT154-SYSTEM")),
        ("anonymous GET microtask", mt_url(&ws, "MT-MT154")),
    ] {
        let (status, body) = status_and_json(anonymous().get(url).send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }

    // A different account on the owner's workspace: constant denial before any lookup.
    for (what, url) in [
        ("other GET work packet", wp_url(&ws, "WP-MT154-SYSTEM")),
        ("other GET microtask", mt_url(&ws, "MT-MT154")),
    ] {
        let (status, body) = status_and_json(other.get(url).send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }

    // The owner, and the other account on its own workspace, run as record users: the unowned
    // system row is invisible and answers exactly like a missing id.
    for (what, client, url) in [
        (
            "owner system wp",
            owner.clone(),
            wp_url(&ws, "WP-MT154-SYSTEM"),
        ),
        (
            "owner missing wp",
            owner.clone(),
            wp_url(&ws, "WP-MT154-MISSING"),
        ),
        (
            "other own-workspace system wp",
            other.clone(),
            wp_url(&other_ws, "WP-MT154-SYSTEM"),
        ),
        ("owner missing mt", owner.clone(), mt_url(&ws, "MT-MT154")),
    ] {
        let (status, body) = status_and_json(client.get(url).send().await.expect(what)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{what}: {body}");
    }
    let (status, missing) = status_and_json(
        owner
            .get(wp_url(&ws, "WP-MT154-MISSING"))
            .send()
            .await
            .expect("owner missing wp body"),
    )
    .await;
    let (_, system) = status_and_json(
        owner
            .get(wp_url(&ws, "WP-MT154-SYSTEM"))
            .send()
            .await
            .expect("owner system wp body"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        system, missing,
        "an unowned row leaks nothing beyond a missing id"
    );
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: atelier (mt154_atelier_routes_require_session)
// ---------------------------------------------------------------------------------------------

/// AC-154-2 + AC-154-4 (D-154-3): every Atelier route needs a live account session and runs as the
/// account record user. Atelier rows are account-owned (owner_account_id stamped at create): account
/// B cannot list, count, read or write account A's intake batch or items, and B reads 0 of A's
/// Atelier receipts, which carry A's session principal. The loom-projection link additionally needs
/// read on the exact target block, so B cannot pin A's Loom block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_atelier_routes_require_session() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let batches_url = m.url("/atelier/intake/batches");
    let overview_url = m.url("/atelier/overview");
    let batch_count = |overview: &Value| {
        overview["tables"]
            .as_array()
            .expect("overview tables")
            .iter()
            .find(|table| table["name"] == "atelier_intake_batch")
            .map(|table| table["rows"].clone())
            .expect("atelier_intake_batch count")
    };

    // Anonymous: constant denial on representative read and write routes, no side effect.
    let fake = uuid::Uuid::now_v7();
    for (what, request) in [
        (
            "anonymous GET overview",
            anonymous().get(overview_url.clone()),
        ),
        (
            "anonymous GET batches",
            anonymous().get(batches_url.clone()),
        ),
        (
            "anonymous POST batch",
            anonymous().post(batches_url.clone()).json(&json!({
                "idempotency_key": "mt154-anon-batch",
                "source_label": "MT-154 anonymous"
            })),
        ),
        (
            "anonymous GET command corpus",
            anonymous().get(m.url("/atelier/command-corpus")),
        ),
        (
            "anonymous GET stealth windows",
            anonymous().get(m.url("/atelier/stealth/windows")),
        ),
        (
            "anonymous PUT loom projection",
            anonymous()
                .put(m.url(&format!("/atelier/intake/items/{fake}/loom-projection")))
                .json(&json!({ "loom_block_id": "mt154-anon-block" })),
        ),
    ] {
        let (status, body) = status_and_json(request.send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }

    // Owner positive: batch + item created as the account record user.
    let (status, batch) = status_and_json(
        owner
            .post(batches_url.clone())
            .json(&json!({
                "idempotency_key": "mt154-owner-batch",
                "source_label": "MT-154 owner intake"
            }))
            .send()
            .await
            .expect("owner POST batch"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "owner POST batch: {batch}");
    let batch_id = batch["batch_id"].as_str().expect("batch id").to_owned();
    let items_url = m.url(&format!("/atelier/intake/batches/{batch_id}/items"));
    let (status, item) = status_and_json(
        owner
            .post(items_url.clone())
            .json(&json!({
                "source_path": "mt154/owner/a.png",
                "file_name": "a.png",
                "byte_len": 10
            }))
            .send()
            .await
            .expect("owner POST item"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "owner POST item: {item}");
    let item_id = item["item_id"].as_str().expect("item id").to_owned();

    // Canonical re-read as the owner.
    let owner_view = |owner: &reqwest::Client| {
        let owner = owner.clone();
        let batches_url = batches_url.clone();
        let items_url = items_url.clone();
        let overview_url = overview_url.clone();
        async move {
            let (status, batches) = status_and_json(
                owner
                    .get(batches_url)
                    .send()
                    .await
                    .expect("owner GET batches"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "owner GET batches: {batches}");
            let (status, items) =
                status_and_json(owner.get(items_url).send().await.expect("owner GET items")).await;
            assert_eq!(status, StatusCode::OK, "owner GET items: {items}");
            let (status, overview) = status_and_json(
                owner
                    .get(overview_url)
                    .send()
                    .await
                    .expect("owner GET overview"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "owner GET overview: {overview}");
            (batches, items, overview)
        }
    };
    let (batches, items, overview) = owner_view(&owner).await;
    assert_eq!(batches.as_array().map(Vec::len), Some(1), "{batches}");
    assert_eq!(batches[0]["batch_id"], batch_id.as_str());
    assert_eq!(items["items"].as_array().map(Vec::len), Some(1), "{items}");
    assert_eq!(items["items"][0]["item_id"], item_id.as_str());
    assert_eq!(items["lane_counts"]["pending"], json!(1));
    assert_eq!(batch_count(&overview), json!(1));

    // The Atelier receipt carries the owner's session principal; another account reads 0 receipts.
    let aggregate_url = m.url(&format!(
        "/kernel/events/aggregates/atelier_intake_batch/{batch_id}"
    ));
    let (status, events) = status_and_json(
        owner
            .get(aggregate_url.clone())
            .send()
            .await
            .expect("owner GET atelier aggregate"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner atelier aggregate: {events}");
    let events = events.as_array().expect("owner atelier receipts").clone();
    assert!(!events.is_empty(), "owner reads its Atelier receipt");
    for event in &events {
        assert_eq!(event["event_type"], "ATELIER_DOMAIN_EVENT_RECORDED");
        assert_eq!(
            event["actor"],
            json!({ "kind": "operator", "id": m.owner.actor_id })
        );
    }
    let (status, events) = status_and_json(
        other
            .get(aggregate_url.clone())
            .send()
            .await
            .expect("other GET atelier aggregate"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "other atelier aggregate: {events}");
    assert_eq!(
        events,
        json!([]),
        "another account reads 0 Atelier receipts"
    );

    // Cross-account isolation (D-154-3): lists, counts and reads never include A's rows.
    let (status, other_batches) = status_and_json(
        other
            .get(batches_url.clone())
            .send()
            .await
            .expect("other GET batches"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "other GET batches: {other_batches}");
    assert_eq!(other_batches, json!([]), "B lists none of A's batches");
    let (status, other_overview) = status_and_json(
        other
            .get(overview_url.clone())
            .send()
            .await
            .expect("other GET overview"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "other GET overview: {other_overview}"
    );
    assert_eq!(
        batch_count(&other_overview),
        json!(0),
        "B's counts exclude A's rows"
    );
    let (status, other_items) = status_and_json(
        other
            .get(items_url.clone())
            .send()
            .await
            .expect("other GET A's items"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "other GET A's items: {other_items}");
    assert_eq!(other_items["items"], json!([]), "B reads none of A's items");
    assert_eq!(other_items["lane_counts"]["pending"], json!(0));
    let (status, body) = status_and_json(
        other
            .post(items_url.clone())
            .json(&json!({
                "source_path": "mt154/other/b.png",
                "file_name": "b.png",
                "byte_len": 5
            }))
            .send()
            .await
            .expect("other POST item into A's batch"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "B cannot write into A's batch (indistinguishable from a missing one): {body}"
    );

    // AC-154-4: B cannot pin A's Loom block through its own intake item.
    let (status, note) = status_and_json(
        owner
            .post(m.url(&format!("/workspaces/{ws}/loom/blocks")))
            .json(&json!({ "content_type": "note", "title": "MT-154 owner note" }))
            .send()
            .await
            .expect("owner creates a Loom note"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner Loom note: {note}");
    let block_id = note["block_id"].as_str().expect("block id").to_owned();
    let (status, other_batch) = status_and_json(
        other
            .post(batches_url.clone())
            .json(&json!({
                "idempotency_key": "mt154-other-batch",
                "source_label": "MT-154 other intake"
            }))
            .send()
            .await
            .expect("other POST own batch"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "other POST own batch: {other_batch}"
    );
    let other_batch_id = other_batch["batch_id"].as_str().expect("other batch id");
    let (status, other_item) = status_and_json(
        other
            .post(m.url(&format!("/atelier/intake/batches/{other_batch_id}/items")))
            .json(&json!({
                "source_path": "mt154/other/c.png",
                "file_name": "c.png",
                "byte_len": 7
            }))
            .send()
            .await
            .expect("other POST own item"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "other POST own item: {other_item}"
    );
    let other_item_id = other_item["item_id"].as_str().expect("other item id");
    let (status, body) = status_and_json(
        other
            .put(m.url(&format!(
                "/atelier/intake/items/{other_item_id}/loom-projection"
            )))
            .json(&json!({ "loom_block_id": block_id }))
            .send()
            .await
            .expect("other links A's block"),
    )
    .await;
    assert_constant_denial(status, &body, "other links A's Loom block");
    // The owner holds read on its own block, so the request passes authorization and reaches the
    // domain rule (a note has no source document or asset), which is not an authority denial.
    let (status, body) = status_and_json(
        owner
            .put(m.url(&format!("/atelier/intake/items/{item_id}/loom-projection")))
            .json(&json!({ "loom_block_id": block_id }))
            .send()
            .await
            .expect("owner links its own note"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "owner link reaches validation: {body}"
    );

    // B's own rows stay private too, and A's rows are unchanged by every denied request.
    let (_, other_batches) = status_and_json(
        other
            .get(batches_url.clone())
            .send()
            .await
            .expect("other GET own batches"),
    )
    .await;
    assert_eq!(other_batches.as_array().map(Vec::len), Some(1));
    assert_eq!(other_batches[0]["batch_id"], other_batch_id);
    let (batches, items, overview) = owner_view(&owner).await;
    assert_eq!(batches.as_array().map(Vec::len), Some(1), "{batches}");
    assert_eq!(batches[0]["batch_id"], batch_id.as_str());
    assert_eq!(items["items"].as_array().map(Vec::len), Some(1), "{items}");
    assert_eq!(items["items"][0]["loom_block_id"], Value::Null);
    assert_eq!(batch_count(&overview), json!(1));
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: knowledge (mt154_knowledge_crdt_ingestion_memory_retrieval_authority)
// ---------------------------------------------------------------------------------------------

/// Backend-navigation identity headers the knowledge routes require (the actor is ignored: every
/// receipt carries the session principal).
fn knowledge_nav(request: reqwest::RequestBuilder, label: &str) -> reqwest::RequestBuilder {
    request
        .header("x-hsk-actor-kind", "system")
        .header("x-hsk-actor-id", "mt154-header-actor")
        .header("x-hsk-kernel-task-run-id", format!("KTR-MT154-{label}"))
        .header("x-hsk-session-run-id", format!("SR-MT154-{label}"))
        .header("x-hsk-correlation-id", format!("CORR-MT154-{label}"))
}

/// One Yjs update envelope for `document_id` from the operator site `op-mt154`.
fn knowledge_crdt_envelope(
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
    update_id: &str,
) -> Value {
    use base64::Engine;
    use handshake_core::kernel::crdt::actor_site::{
        derive_knowledge_site_id, KnowledgeActorIdV1, KnowledgeActorKind,
    };
    use handshake_core::kernel::crdt::persistence::sha256_hex;
    use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;
    use handshake_core::kernel::crdt::yjs_bridge::{
        YjsUpdateEnvelopeV1, YJS_UPDATE_ENCODING_V1, YJS_UPDATE_ENVELOPE_SCHEMA_ID,
    };
    let actor = KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-mt154").expect("actor");
    let site = derive_knowledge_site_id(workspace_id, crdt_document_id, &actor);
    let before = KnowledgeStateVectorV1::new();
    let mut after = before.clone();
    after.increment(&site.site_id);
    let bytes = {
        use yrs::{Doc, ReadTxn, Text, Transact};
        let draft = Doc::with_client_id(u64::from(site.yjs_client_id));
        let empty = draft.transact().state_vector();
        draft
            .get_or_insert_text("body")
            .push(&mut draft.transact_mut(), &format!("mt154-{update_id}"));
        let update = draft.transact().encode_diff_v1(&empty);
        update
    };
    let envelope = YjsUpdateEnvelopeV1 {
        schema_id: YJS_UPDATE_ENVELOPE_SCHEMA_ID.to_string(),
        workspace_id: workspace_id.to_string(),
        document_id: document_id.to_string(),
        crdt_document_id: crdt_document_id.to_string(),
        update_id: update_id.to_string(),
        actor_id: actor.canonical(),
        site_id: site.site_id,
        session_id: "sr-mt154".to_string(),
        trace_id: format!("trace-{update_id}"),
        document_schema_id: "hsk.doc.rich_document@1".to_string(),
        update_b64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        update_sha256: sha256_hex(&bytes),
        state_vector_before: before.encode(),
        state_vector_after: after.encode(),
        encoding: YJS_UPDATE_ENCODING_V1.to_string(),
    };
    json!({ "envelope": envelope })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_knowledge_crdt_ingestion_memory_retrieval_authority() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let viewer = m.viewer().await;

    // ---- Ingestion: roots, runs, sources, receipts, repairs (workspace Create/Read + memory.*).
    let roots_url = m.url(&format!("/knowledge/ingestion/roots?workspace_id={ws}"));
    let root_body = json!({
        "workspace_id": ws,
        "display_name": "mt154 root",
        "root_kind": "project_repo",
        "repo_relative_path": "",
    });
    let (status, body) = status_and_json(
        knowledge_nav(
            anonymous().post(m.url("/knowledge/ingestion/roots")),
            "anon-root",
        )
        .json(&root_body)
        .send()
        .await
        .expect("anonymous root register"),
    )
    .await;
    assert_constant_denial(status, &body, "anonymous ingestion root register");
    let (status, body) = status_and_json(
        knowledge_nav(
            other.post(m.url("/knowledge/ingestion/roots")),
            "other-root",
        )
        .json(&root_body)
        .send()
        .await
        .expect("cross-account root register"),
    )
    .await;
    assert_constant_denial(status, &body, "cross-account ingestion root register");
    if let Some(viewer) = &viewer {
        let (status, body) = status_and_json(
            knowledge_nav(
                viewer.client().post(m.url("/knowledge/ingestion/roots")),
                "viewer-root",
            )
            .json(&root_body)
            .send()
            .await
            .expect("viewer root register"),
        )
        .await;
        assert_constant_denial(status, &body, "viewer ingestion root register");
    }
    let (status, body) = status_and_json(
        owner
            .get(&roots_url)
            .send()
            .await
            .expect("owner roots read"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner roots read: {body}");
    assert_eq!(
        body["roots"].as_array().map(Vec::len),
        Some(0),
        "denied registrations left no root: {body}"
    );

    let (status, body) = status_and_json(
        knowledge_nav(
            owner.post(m.url("/knowledge/ingestion/roots")),
            "owner-root",
        )
        .json(&root_body)
        .send()
        .await
        .expect("owner root register"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "owner root register: {body}");
    let root_id = body["root"]["root_id"]
        .as_str()
        .expect("root id")
        .to_owned();
    let (status, body) = status_and_json(
        owner
            .get(&roots_url)
            .send()
            .await
            .expect("owner roots re-read"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["roots"][0]["root_id"],
        root_id.as_str(),
        "canonical root re-read: {body}"
    );
    let (status, body) = status_and_json(
        other
            .get(&roots_url)
            .send()
            .await
            .expect("other roots read"),
    )
    .await;
    assert_constant_denial(status, &body, "cross-account roots read");
    let (status, body) = status_and_json(
        anonymous()
            .get(&roots_url)
            .send()
            .await
            .expect("anon roots read"),
    )
    .await;
    assert_constant_denial(status, &body, "anonymous roots read");

    let tree = tempfile::tempdir().expect("ingestion temp dir");
    std::fs::create_dir_all(tree.path().join("notes")).expect("notes dir");
    std::fs::write(
        tree.path().join("notes/mt154.md"),
        b"# MT-154\n\nowned note\n",
    )
    .expect("write note");
    let run_body = json!({
        "workspace_id": ws,
        "root_id": root_id,
        "fs_anchor": tree.path().to_string_lossy(),
    });
    for (client, what) in [(anonymous(), "anonymous"), (other.clone(), "cross-account")] {
        let (status, body) = status_and_json(
            knowledge_nav(
                client.post(m.url("/knowledge/ingestion/runs")),
                "denied-run",
            )
            .json(&run_body)
            .send()
            .await
            .expect("denied ingestion run"),
        )
        .await;
        assert_constant_denial(status, &body, &format!("{what} ingestion run"));
    }
    let sources_url = m.url(&format!(
        "/knowledge/ingestion/roots/{root_id}/sources?workspace_id={ws}"
    ));
    let (status, body) = status_and_json(
        owner
            .get(&sources_url)
            .send()
            .await
            .expect("owner sources read"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner sources read: {body}");
    assert_eq!(
        body["sources"].as_array().map(Vec::len),
        Some(0),
        "denied runs ingested nothing: {body}"
    );
    let (status, body) = status_and_json(
        knowledge_nav(owner.post(m.url("/knowledge/ingestion/runs")), "owner-run")
            .json(&run_body)
            .send()
            .await
            .expect("owner ingestion run"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner ingestion run: {body}");
    assert_eq!(body["outcomes"].as_array().map(Vec::len), Some(1), "{body}");
    let source_id = body["outcomes"][0]["source_id"]
        .as_str()
        .expect("ingested source id")
        .to_owned();
    let (status, body) = status_and_json(
        owner
            .get(&sources_url)
            .send()
            .await
            .expect("owner sources re-read"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["sources"][0]["source_id"],
        source_id.as_str(),
        "canonical re-read: {body}"
    );
    let receipts_url = m.url(&format!(
        "/knowledge/ingestion/sources/{source_id}/receipts?workspace_id={ws}"
    ));
    let (status, body) = status_and_json(
        owner
            .get(&receipts_url)
            .send()
            .await
            .expect("owner receipts"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner extraction receipts: {body}");
    assert_eq!(body["receipts"].as_array().map(Vec::len), Some(1), "{body}");
    let (status, body) = status_and_json(
        other
            .get(&receipts_url)
            .send()
            .await
            .expect("other receipts"),
    )
    .await;
    assert_constant_denial(status, &body, "cross-account extraction receipts");
    let repairs_url = m.url(&format!("/knowledge/ingestion/repairs?workspace_id={ws}"));
    let (status, body) = status_and_json(
        anonymous()
            .get(&repairs_url)
            .send()
            .await
            .expect("anon repairs"),
    )
    .await;
    assert_constant_denial(status, &body, "anonymous repair queue");
    let (status, body) = status_and_json(
        knowledge_nav(
            other.post(
                m.url("/knowledge/ingestion/repairs/KIRQ-00000000000000000000000000000000/retry"),
            ),
            "other-retry",
        )
        .json(&json!({"workspace_id": ws, "fs_anchor": tree.path().to_string_lossy()}))
        .send()
        .await
        .expect("cross-account retry"),
    )
    .await;
    assert_constant_denial(status, &body, "cross-account repair retry");

    // ---- CRDT draft log: exact RichDocument grant (push Update+fs.write, pull/conflict Read).
    let (status, body) = status_and_json(
        owner
            .post(m.url("/knowledge/documents"))
            .header("x-hsk-actor-id", "mt154-doc")
            .header("x-hsk-kernel-task-run-id", "KTR-MT154-doc")
            .header("x-hsk-session-run-id", "SR-MT154-doc")
            .header("x-hsk-actor-kind", "operator")
            .json(&json!({"workspace_id": ws, "title": "mt154 crdt"}))
            .send()
            .await
            .expect("owner document create"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner document create: {body}");
    let doc = body["document"]["rich_document_id"]
        .as_str()
        .expect("rich document id")
        .to_owned();
    let crdt_doc = format!("KCRDT-mt154-{}", uuid::Uuid::now_v7().simple());
    let pull_url = m.url(&format!(
        "/knowledge/crdt/updates/pull?workspace_id={ws}&document_id={doc}&crdt_document_id={crdt_doc}\
         &document_schema_id=hsk.doc.rich_document@1&actor_id=operator:op-mt154&session_id=sr-mt154\
         &correlation_id=corr-mt154"
    ));
    let push = knowledge_crdt_envelope(&ws, &doc, &crdt_doc, "mt154-u1");
    for (client, what) in [(anonymous(), "anonymous"), (other.clone(), "cross-account")] {
        let (status, body) = status_and_json(
            client
                .post(m.url("/knowledge/crdt/updates/push"))
                .json(&push)
                .send()
                .await
                .expect("denied crdt push"),
        )
        .await;
        assert_constant_denial(status, &body, &format!("{what} crdt push"));
    }
    if let Some(viewer) = &viewer {
        let (status, body) = status_and_json(
            viewer
                .client()
                .post(m.url("/knowledge/crdt/updates/push"))
                .json(&push)
                .send()
                .await
                .expect("viewer crdt push"),
        )
        .await;
        assert_constant_denial(status, &body, "viewer crdt push");
    }
    let (status, body) =
        status_and_json(owner.get(&pull_url).send().await.expect("owner pull")).await;
    assert_eq!(status, StatusCode::OK, "owner pull: {body}");
    assert_eq!(
        body["result"]["updates"].as_array().map(Vec::len),
        Some(0),
        "denied pushes stored nothing: {body}"
    );
    let (status, body) = status_and_json(
        owner
            .post(m.url("/knowledge/crdt/updates/push"))
            .json(&push)
            .send()
            .await
            .expect("owner push"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner crdt push: {body}");
    assert_eq!(body["result"]["outcome"], "stored", "{body}");
    let (status, body) =
        status_and_json(owner.get(&pull_url).send().await.expect("owner re-pull")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["result"]["updates"][0]["update_id"], "mt154-u1",
        "canonical re-read: {body}"
    );
    let (status, body) =
        status_and_json(other.get(&pull_url).send().await.expect("other pull")).await;
    assert_constant_denial(status, &body, "cross-account crdt pull");
    let conflict_url = m.url(&format!(
        "/knowledge/crdt/conflict_state?workspace_id={ws}&document_id={doc}&crdt_document_id={crdt_doc}\
         &actor_id=operator:op-mt154&session_id=sr-mt154&correlation_id=corr-mt154"
    ));
    let (status, body) = status_and_json(
        anonymous()
            .get(&conflict_url)
            .send()
            .await
            .expect("anon conflict state"),
    )
    .await;
    assert_constant_denial(status, &body, "anonymous crdt conflict state");
    let (status, body) = status_and_json(
        owner
            .get(&conflict_url)
            .send()
            .await
            .expect("owner conflict state"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner conflict state: {body}");
    assert_eq!(body["result"]["head_update_seq"], 1, "{body}");

    // ---- Memory graph navigation (workspace Read+fs.read; receipt attributed to the session).
    let visual_url = m.url(&format!("/knowledge/memory/visual-debug?workspace_id={ws}"));
    for (client, what) in [(anonymous(), "anonymous"), (other.clone(), "cross-account")] {
        let (status, body) = status_and_json(
            knowledge_nav(client.get(&visual_url), "denied-vd")
                .send()
                .await
                .expect("denied visual debug"),
        )
        .await;
        assert_constant_denial(status, &body, &format!("{what} memory visual-debug"));
    }
    let (status, body) = status_and_json(
        knowledge_nav(owner.get(&visual_url), "owner-vd")
            .send()
            .await
            .expect("owner visual debug"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner memory visual-debug: {body}");
    let receipt_id = body["retrieval_receipt_event_id"]
        .as_str()
        .expect("memory nav receipt id")
        .to_owned();
    let aggregate_url = m.url("/kernel/events/aggregates/knowledge_memory_nav/visual_debug");
    let (status, events) = status_and_json(
        owner
            .get(&aggregate_url)
            .send()
            .await
            .expect("owner receipts"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner receipt read: {events}");
    let rows = events.as_array().cloned().unwrap_or_default();
    let row = rows
        .iter()
        .find(|row| row["event_id"] == receipt_id.as_str())
        .unwrap_or_else(|| panic!("the owner reads its own nav receipt: {events}"));
    assert_eq!(
        row["actor"]["kind"], "operator",
        "session principal actor: {row}"
    );
    assert_ne!(
        row["actor"]["id"], "mt154-header-actor",
        "header actor ignored: {row}"
    );
    let (status, events) = status_and_json(
        other
            .get(&aggregate_url)
            .send()
            .await
            .expect("other receipts"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        events.as_array().map(Vec::len),
        Some(0),
        "another account reads none of the owner's receipts: {events}"
    );
    let (status, body) = status_and_json(
        knowledge_nav(
            owner.get(m.url(&format!(
                "/knowledge/memory/claims/KCLM-00000000000000000000000000000000?workspace_id={ws}"
            ))),
            "owner-claim",
        )
        .send()
        .await
        .expect("owner unknown claim"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown claim is a 404: {body}"
    );

    // ---- Retrieval debug (workspace Read+fs.read; repair Create+fs.write).
    let catalog_url = m.url(&format!("/knowledge/retrieval/catalog?workspace_id={ws}"));
    for (client, what) in [(anonymous(), "anonymous"), (other.clone(), "cross-account")] {
        let (status, body) = status_and_json(
            knowledge_nav(client.get(&catalog_url), "denied-catalog")
                .send()
                .await
                .expect("denied catalog"),
        )
        .await;
        assert_constant_denial(status, &body, &format!("{what} retrieval catalog"));
    }
    let (status, body) = status_and_json(
        knowledge_nav(owner.get(&catalog_url), "owner-catalog")
            .send()
            .await
            .expect("owner catalog"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner retrieval catalog: {body}");
    assert!(body["retrieval_receipt_event_id"].is_string(), "{body}");
    let ghost = m.url(&format!(
        "/knowledge/retrieval/bundles/CTX-ffffffffffffffff/staleness?workspace_id={ws}"
    ));
    let (status, body) = status_and_json(
        knowledge_nav(owner.get(&ghost), "owner-ghost")
            .send()
            .await
            .expect("owner ghost bundle"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown bundle is a 404: {body}"
    );
    let repair = m.url(&format!(
        "/knowledge/retrieval/bundles/CTX-ffffffffffffffff/repair?workspace_id={ws}"
    ));
    for (client, what) in [(anonymous(), "anonymous"), (other.clone(), "cross-account")] {
        let (status, body) = status_and_json(
            knowledge_nav(client.post(&repair), "denied-repair")
                .send()
                .await
                .expect("denied repair"),
        )
        .await;
        assert_constant_denial(status, &body, &format!("{what} retrieval repair"));
    }
    if let Some(viewer) = &viewer {
        let (status, body) = status_and_json(
            knowledge_nav(viewer.client().post(&repair), "viewer-repair")
                .send()
                .await
                .expect("viewer repair"),
        )
        .await;
        assert_constant_denial(status, &body, "viewer retrieval repair");
    }
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: trace projection (mt154_trace_projection_requires_session)
// ---------------------------------------------------------------------------------------------

/// GET /kernel/trace_projection reads the EventLedger (a protected resource, Master Spec
/// 02-system-architecture.md:2774): anonymous callers get the constant denial before any read, and
/// an authenticated account asking for a trace it holds no readable receipt of gets the same
/// constant denial (existence is never disclosed), never another account's receipts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_trace_projection_requires_session() {
    let m = Matrix::start().await;
    // The owner's runtime-chat ingestion writes a session-attributed receipt under a known run id.
    let session_id = uuid::Uuid::now_v7().to_string();
    let (status, body) = status_and_json(
        m.owner
            .client()
            .post(m.url(&format!(
                "/workspaces/{}/flight_recorder/runtime_chat_event",
                m.workspace_id
            )))
            .json(&runtime_chat_body(&session_id))
            .send()
            .await
            .expect("owner runtime-chat ingestion"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "owner runtime-chat ingestion: {body}"
    );
    let path = format!(
        "/kernel/trace_projection?kernel_task_run_id={}&session_run_id={session_id}",
        m.workspace_id
    );

    let (status, body) = status_and_json(
        anonymous()
            .get(m.url(&path))
            .send()
            .await
            .expect("anonymous trace projection"),
    )
    .await;
    assert_constant_denial(status, &body, "anonymous trace projection");

    let (status, body) = status_and_json(
        m.other
            .client()
            .get(m.url(&path))
            .send()
            .await
            .expect("other-account trace projection"),
    )
    .await;
    assert_constant_denial(status, &body, "other account reading the owner's trace");

    let unknown = format!(
        "/kernel/trace_projection?kernel_task_run_id=absent&session_run_id={}",
        uuid::Uuid::now_v7()
    );
    let (status, body) = status_and_json(
        m.owner
            .client()
            .get(m.url(&unknown))
            .send()
            .await
            .expect("owner unknown trace projection"),
    )
    .await;
    assert_constant_denial(status, &body, "owner reading an absent trace");

    // The owner's own receipts are readable through the authenticated aggregate route.
    let fr_event_id = body_str(&runtime_chat_last(&m, &session_id).await, "fr_event_id");
    let (status, events) = status_and_json(
        m.owner
            .client()
            .get(m.url(&format!(
                "/kernel/events/aggregates/runtime_chat_event/{fr_event_id}"
            )))
            .send()
            .await
            .expect("owner receipt read"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner receipt read: {events}");
    assert_eq!(
        events.as_array().map(Vec::len),
        Some(1),
        "the owner reads exactly its runtime-chat receipt: {events}"
    );
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: kernel projections and DCC actions (api/kernel.rs)
// ---------------------------------------------------------------------------------------------

/// A Flight Recorder that returns a fixed event list: the DCC projection emits a session record only
/// when a recorder event names the session.
struct SpawnEventRecorder(Vec<FlightRecorderEvent>);

#[async_trait]
impl FlightRecorder for SpawnEventRecorder {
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
        Ok(self.0.clone())
    }
}

/// Seeds (root; the model-run workflow owns these writes) an active parent/child model-session pair
/// whose job is bound to `workspace_id`, durable and in the live registry. Returns both session ids.
async fn mt154_seed_spawned_sessions(m: &Matrix, workspace_id: &str) -> [String; 2] {
    use handshake_core::storage::{
        AccessMode, EntityRef, JobKind, JobMetrics, ModelSessionState, NewAiJob, NewModelSession,
        SafetyMode,
    };
    let ids = [(); 2].map(|_| uuid::Uuid::now_v7().to_string());
    for (depth, id) in ids.iter().enumerate() {
        let job = m
            .state
            .storage
            .create_ai_job(NewAiJob {
                trace_id: uuid::Uuid::now_v7(),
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
            .expect("fixture: model-session job");
        let session = m
            .state
            .storage
            .upsert_model_session(NewModelSession {
                engine_profile_binding: None,
                session_id: id.clone(),
                parent_session_id: (depth == 1).then(|| ids[0].clone()),
                spawn_depth: depth as i32,
                state: ModelSessionState::Active,
                model_id: "mt154-model".to_owned(),
                backend: "local-test".to_owned(),
                parameter_class: "default".to_owned(),
                role: "CODER".to_owned(),
                wp_id: None,
                mt_id: None,
                work_profile_id: None,
                execution_mode: "STANDARD".to_owned(),
                memory_policy: "EPHEMERAL".to_owned(),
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
            .expect("fixture: durable model session");
        m.state.session_registry.upsert_session(session).await;
    }
    ids
}

/// GET /kernel/dcc_projection (Master Spec v02.230 2.3.13.12.3 rules 1, 2 and 6): anonymous callers
/// get the constant denial; each account gets only the session spawn records of its own sessions,
/// although the live registry holds both accounts' sessions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_dcc_projection_shows_only_the_callers_sessions() {
    use handshake_core::flight_recorder::{FlightRecorderActor, FlightRecorderEventType};
    let m = Matrix::start().await;
    let other_ws = m.other.create_workspace(&m.state).await;
    let owner_ids = mt154_seed_spawned_sessions(&m, &m.workspace_id).await;
    let other_ids = mt154_seed_spawned_sessions(&m, &other_ws).await;
    let events = owner_ids
        .iter()
        .chain(&other_ids)
        .map(|id| {
            FlightRecorderEvent::new(
                FlightRecorderEventType::SessionCreated,
                FlightRecorderActor::System,
                uuid::Uuid::now_v7(),
                json!({ "session_id": id }),
            )
        })
        .collect();
    let state = AppState {
        flight_recorder: Arc::new(SpawnEventRecorder(events)),
        ..m.state.clone()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind DCC projection listener");
    let url = format!(
        "http://{}/kernel/dcc_projection",
        listener.local_addr().expect("DCC projection listener addr")
    );
    let app = handshake_core::api::routes(state);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let (status, body) = status_and_json(
        anonymous()
            .get(&url)
            .send()
            .await
            .expect("anonymous DCC projection"),
    )
    .await;
    assert_constant_denial(status, &body, "anonymous DCC projection");

    for (who, session, own, foreign) in [
        ("owner", &m.owner, &owner_ids, &other_ids),
        ("other account", &m.other, &other_ids, &owner_ids),
    ] {
        let (status, body) =
            status_and_json(session.client().get(&url).send().await.expect(who)).await;
        assert_eq!(status, StatusCode::OK, "{who} DCC projection: {body}");
        assert_eq!(
            body["schema_id"], "hsk.kernel.dcc_mvp_runtime_surface@1",
            "{who} gets the DCC surface"
        );
        let mut shown: Vec<&str> = body["session_spawn_runtime_records"]
            .as_array()
            .expect("session_spawn_runtime_records array")
            .iter()
            .map(|record| record["session_id"].as_str().expect("record session_id"))
            .collect();
        shown.sort_unstable();
        let mut expected: Vec<&str> = own.iter().map(String::as_str).collect();
        expected.sort_unstable();
        assert_eq!(shown, expected, "{who} sees exactly its own sessions");
        let text = body.to_string();
        assert!(
            foreign.iter().all(|id| !text.contains(id.as_str())),
            "{who} must see nothing of the other account's sessions: {text}"
        );
    }
    server.abort();
}

/// GET /kernel/parallel_swarm/dashboard_projection (Master Spec v02.230 2.3.13.12.3 rules 2, 6 and 7,
/// 2.3.13.12.2): `workspace_id` is only a selector. Anonymous and other-account callers get the
/// constant denial, the same one as for a workspace that does not exist. The owner reads the rows its
/// record user may read, and sections that nothing writes yet are declared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_swarm_dashboard_requires_the_workspace_grant() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.as_str();
    // A backend-navigation read records one quiet-work row as the owner's record user.
    let (status, nav) = status_and_json(
        knowledge_nav(
            m.owner
                .client()
                .get(m.url("/knowledge/code/symbols"))
                .query(&[("workspace_id", ws), ("name", "missing")]),
            "dashboard",
        )
        .send()
        .await
        .expect("owner code navigation"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner code navigation: {nav}");
    let quiet_id = body_str(&nav, "quiet_background_work_receipt_id");

    let url = m.url("/kernel/parallel_swarm/dashboard_projection");
    let unknown = uuid::Uuid::now_v7().to_string();
    for (what, client, workspace) in [
        ("anonymous dashboard", anonymous(), ws),
        (
            "other account's dashboard read of the owner's workspace",
            m.other.client(),
            ws,
        ),
        (
            "owner dashboard read of an absent workspace",
            m.owner.client(),
            unknown.as_str(),
        ),
    ] {
        let (status, body) = status_and_json(
            client
                .get(&url)
                .query(&[("workspace_id", workspace)])
                .send()
                .await
                .expect(what),
        )
        .await;
        assert_constant_denial(status, &body, what);
        assert_eq!(
            body,
            json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
            "{what}"
        );
    }

    let (status, body) = status_and_json(
        m.owner
            .client()
            .get(&url)
            .query(&[("workspace_id", ws)])
            .send()
            .await
            .expect("owner dashboard"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner dashboard: {body}");
    assert_eq!(body["workspace_id"], ws);
    assert!(
        body["quiet_background_work"]
            .as_array()
            .expect("quiet_background_work array")
            .iter()
            .any(|row| row["receipt_id"] == quiet_id.as_str()),
        "the owner reads its own quiet-work row: {body}"
    );
    let warning = body["warnings"]
        .as_array()
        .expect("warnings array")
        .iter()
        .find(|warning| warning["code"] == "sections_not_readable_by_account")
        .unwrap_or_else(|| panic!("empty sections must be declared: {body}"));
    let detail = warning["detail"].as_str().expect("unreadable detail");
    assert!(detail.contains("knowledge_agent_worktree_claims"));
    assert!(detail.contains("only your own Workspace claims with a linked receipt"));
    assert!(detail.contains("Legacy and other scopes are hidden"));
    assert!(detail.contains("This version does not write these tables yet"));
    for table in [
        "knowledge_agent_role_mailbox_handoffs",
        "knowledge_agent_state_recovery_checkpoints",
        "knowledge_agent_recovery_receipts",
        "knowledge_parallel_indexing_lease_queue",
    ] {
        assert!(
            warning["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(table)),
            "{table} must be declared empty: {warning}"
        );
    }
}

/// POST /kernel/dcc_actions/trigger (Master Spec v02.230 2.3.13.12.3 rules 2 and 6): anonymous callers
/// and a read-only principal get the constant denial, before the body is judged and with no new
/// ledger or job row; a session holding fs.write passes the gate. The response of another account
/// carries only its own request.
/// A claimed actor kind is no login: the manual resync writes, and the adapter list names what
/// this computer can debug. Both refuse a caller without an account session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_manual_resync_and_adapter_list_require_session() {
    let m = Matrix::start().await;
    for (what, request) in [
        (
            "anonymous manual resync",
            anonymous()
                .post(m.url("/usermanual/resync"))
                .header("x-hsk-actor-kind", "operator"),
        ),
        (
            "anonymous debug adapter list",
            anonymous().get(m.url("/debug/adapters")),
        ),
    ] {
        let (status, body) = status_and_json(request.send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }
    let viewer = m.viewer().await.expect("read-only principal");
    let (status, body) = status_and_json(
        viewer
            .client()
            .post(m.url("/usermanual/resync"))
            .header("x-hsk-actor-kind", "operator")
            .send()
            .await
            .expect("viewer manual resync"),
    )
    .await;
    assert_constant_denial(status, &body, "read-only manual resync");
    let adapters = m.owner.client().get(m.url("/debug/adapters")).send().await;
    assert_eq!(
        adapters.expect("owner adapter list").status(),
        StatusCode::OK
    );
}

/// The product router mounts the contact-sheet, intake classification and facial routes: the owning
/// account reaches them, a caller without a login or of another account gets nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt171_intake_facial_routes_serve_only_the_owning_account() {
    let m = Matrix::start().await;
    let owner = m.owner.client();
    let (status, batch) = status_and_json(
        owner
            .post(m.url("/atelier/intake/batches"))
            .json(&json!({ "idempotency_key": "mt171-batch", "source_label": "MT-171 intake" }))
            .send()
            .await
            .expect("owner POST batch"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{batch}");
    let batch_id = batch["batch_id"].as_str().expect("batch id");
    let (status, item) = status_and_json(
        owner
            .post(m.url(&format!("/atelier/intake/batches/{batch_id}/items")))
            .json(&json!({ "source_path": "mt171/a.png", "file_name": "a.png", "byte_len": 10 }))
            .send()
            .await
            .expect("owner POST item"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{item}");
    let item_id = item["item_id"].as_str().expect("item id");

    let url = m.url(&format!("/atelier/intake/items/{item_id}/classification"));
    let body = json!({ "lane": "deferred" });
    let (status, denied) = status_and_json(
        anonymous()
            .post(&url)
            .json(&body)
            .send()
            .await
            .expect("anonymous classification"),
    )
    .await;
    assert_constant_denial(status, &denied, "anonymous classification");
    let (status, foreign) = status_and_json(
        m.other
            .client()
            .post(&url)
            .json(&body)
            .send()
            .await
            .expect("foreign classification"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another account's item: {foreign}"
    );
    let (status, applied) = status_and_json(
        owner
            .post(&url)
            .json(&body)
            .send()
            .await
            .expect("owner classification"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["item"]["lane"], "deferred", "{applied}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_dcc_action_trigger_requires_write_capability() {
    let m = Matrix::start().await;
    let viewer = m.viewer().await.expect("read-only principal fixture");
    let url = m.url("/kernel/dcc_actions/trigger");
    let trigger = json!({
        "work_id": "work-kernel002-mt050-preuse",
        "action_id": "kernel.write_box.promote",
        "approval_preview_id": "approval-preuse-promote",
        "same_turn_approval": true,
    });
    let ledger_before = mt154_ledger_rows(&m).await;
    let jobs_before = mt158_ai_job_rows(&m).await;
    for (what, client) in [
        ("anonymous DCC action trigger", anonymous()),
        ("viewer DCC action trigger", viewer.client()),
    ] {
        for body in [trigger.clone(), json!({ "malformed": true })] {
            let (status, body) =
                status_and_json(client.post(&url).json(&body).send().await.expect(what)).await;
            assert_constant_denial(status, &body, what);
        }
    }
    assert_eq!(
        mt154_ledger_rows(&m).await,
        ledger_before,
        "a denied trigger must leave no EventLedger row"
    );
    assert_eq!(
        mt158_ai_job_rows(&m).await,
        jobs_before,
        "a denied trigger must leave no ai_jobs row"
    );

    let mut accepted = Vec::new();
    for (what, session) in [
        ("owner trigger", &m.owner),
        ("other-account trigger", &m.other),
    ] {
        let (status, body) = status_and_json(
            session
                .client()
                .post(&url)
                .json(&trigger)
                .send()
                .await
                .expect(what),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
        assert_eq!(body["triggered"], true, "{what}: {body}");
        assert_eq!(body["gate_enforced"], true, "{what}: {body}");
        accepted.push(body);
    }
    assert_eq!(
        accepted[0], accepted[1],
        "the response depends only on the request, never on another account"
    );

    // The gate itself is unchanged: without the same-turn approval the owner is refused.
    let (status, body) = status_and_json(
        m.owner
            .client()
            .post(&url)
            .json(&json!({
                "work_id": "work-kernel002-mt050-preuse",
                "action_id": "kernel.write_box.promote",
            }))
            .send()
            .await
            .expect("owner trigger without approval"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "kernel_dcc_same_turn_approval_required");
}

async fn mt154_ledger_rows(m: &Matrix) -> u64 {
    let inspector = m.store.storage.test_inspector();
    let table = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("select kernel_event_ledger table");
    inspector
        .row_count(&table, handshake_core::storage::surreal::RowFilter::All)
        .await
        .expect("count kernel_event_ledger rows")
}

/// POST /kernel/session_spawn_tree_dcc_projection (Master Spec v02.230 2.3.13.12.3 rule 6): the route
/// projects only the records in the request body, but still answers no caller without a live session,
/// and denies before it judges the body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_session_spawn_tree_projection_requires_session() {
    let m = Matrix::start().await;
    let url = m.url("/kernel/session_spawn_tree_dcc_projection");
    let tree = json!({
        "schema_id": "hsk.kernel.session_spawn_tree_dcc@1",
        "tree_id": "tree-mt154",
        "folded_stub_ids": ["WP-1-Session-Spawn-Tree-DCC-Visualization-v1"],
        "panel_id": "session-spawn-tree",
        "visible_fields": ["SpawnHierarchy", "ChildCounts", "SpawnDepth", "CascadeCancel",
            "SpawnMode", "AnnounceBackBadges"],
        "runtime_records": [
            {
                "session_id": "session-root", "parent_session_id": null,
                "role_id": "orchestrator", "spawn_mode": "SessionPersistent",
                "runtime_state": "Active", "cascade_cancel_supported": true,
                "announce_back_badges": [{
                    "badge_id": "badge-root", "session_id": "session-root",
                    "label": "announce-back-ready",
                    "mailbox_route": "role-mailbox://session-root",
                }],
                "runtime_record_ref": "runtime://session-spawn/session-root",
                "flight_recorder_ref": "FR-EVT-SESSION-SPAWN-root",
            },
            {
                "session_id": "session-child", "parent_session_id": "session-root",
                "role_id": "coder", "spawn_mode": "OneShot",
                "runtime_state": "Active", "cascade_cancel_supported": false,
                "announce_back_badges": [],
                "runtime_record_ref": "runtime://session-spawn/session-child",
                "flight_recorder_ref": "FR-EVT-SESSION-SPAWN-child",
            },
        ],
        "product_authority_refs": ["kernel.dcc_mvp_runtime_surface",
            "kernel.role_mailbox_inbox_evidence_bridge", "kernel.session_anti_pattern_registry",
            "flight_recorder.session_spawn"],
        "folded_source_refs": [
            ".GOV/task_packets/stubs/WP-1-Session-Spawn-Tree-DCC-Visualization-v1.contract.json"],
    });
    for body in [tree.clone(), json!({ "malformed": true })] {
        let (status, body) = status_and_json(
            anonymous()
                .post(&url)
                .json(&body)
                .send()
                .await
                .expect("anonymous spawn-tree projection"),
        )
        .await;
        assert_constant_denial(status, &body, "anonymous spawn-tree projection");
    }
    let (status, body) = status_and_json(
        m.owner
            .client()
            .post(&url)
            .json(&tree)
            .send()
            .await
            .expect("owner spawn-tree projection"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "owner spawn-tree projection: {body}"
    );
    assert_eq!(body["tree_id"], "tree-mt154");
    assert_eq!(body["nodes"].as_array().map(Vec::len), Some(2), "{body}");

    // Another account holds no view of that projection: it sees only what it submits itself.
    let mut own = tree;
    own["tree_id"] = json!("tree-mt154-other");
    let (status, body) = status_and_json(
        m.other
            .client()
            .post(&url)
            .json(&own)
            .send()
            .await
            .expect("other-account spawn-tree projection"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tree_id"], "tree-mt154-other");
}

fn runtime_chat_body(session_id: &str) -> Value {
    json!({
        "schema_version": "hsk.runtime_chat@0.1",
        "event_id": uuid::Uuid::now_v7().to_string(),
        "ts_utc": "2026-09-23T12:00:00Z",
        "session_id": session_id,
        "type": "runtime_chat_message_appended",
        "message_id": uuid::Uuid::now_v7().to_string(),
        "role": "user",
    })
}

fn body_str(body: &Value, field: &str) -> String {
    body[field]
        .as_str()
        .unwrap_or_else(|| panic!("response field {field} must be a string: {body}"))
        .to_owned()
}

/// Posts one more runtime-chat event for `session_id` as the owner and returns the response body.
async fn runtime_chat_last(m: &Matrix, session_id: &str) -> Value {
    let (status, body) = status_and_json(
        m.owner
            .client()
            .post(m.url(&format!(
                "/workspaces/{}/flight_recorder/runtime_chat_event",
                m.workspace_id
            )))
            .json(&runtime_chat_body(session_id))
            .send()
            .await
            .expect("owner runtime-chat ingestion"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "owner runtime-chat ingestion: {body}"
    );
    body
}

// ---------------------------------------------------------------------------------------------
// MT154-FAMILY: flight recorder (mt154_flight_recorder_runtime_chat_receipt_is_session_attributed)
// ---------------------------------------------------------------------------------------------

/// POST /workspaces/:ws/flight_recorder/runtime_chat_event writes its durable receipt as the
/// account record user with the SESSION PRINCIPAL as actor (AC-154-5), the owner reads it and
/// another account reads none of it; anonymous and other-account ingestion are denied with no
/// receipt; and the DuckDB Flight Recorder read route (D-154-2) never returns another account's
/// workspace and refuses unscoped enumeration without fr.read.global.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt154_flight_recorder_runtime_chat_receipt_is_session_attributed() {
    let m = Matrix::start().await;
    let session_id = uuid::Uuid::now_v7().to_string();
    let ingest = m.url(&format!(
        "/workspaces/{}/flight_recorder/runtime_chat_event",
        m.workspace_id
    ));

    // Anonymous and other-account ingestion: denied before any durable write.
    let anonymous_status = anonymous()
        .post(&ingest)
        .json(&runtime_chat_body(&session_id))
        .send()
        .await
        .expect("anonymous ingestion")
        .status();
    assert!(
        anonymous_status == StatusCode::UNAUTHORIZED || anonymous_status == StatusCode::FORBIDDEN,
        "anonymous runtime-chat ingestion must be denied, got {anonymous_status}"
    );
    let other_status = m
        .other
        .client()
        .post(&ingest)
        .json(&runtime_chat_body(&session_id))
        .send()
        .await
        .expect("other-account ingestion")
        .status();
    assert_eq!(
        other_status,
        StatusCode::FORBIDDEN,
        "another account cannot ingest into the owner's workspace"
    );

    // Owner ingestion: one receipt attributed to the session principal.
    let accepted = runtime_chat_last(&m, &session_id).await;
    let fr_event_id = body_str(&accepted, "fr_event_id");
    let aggregate = m.url(&format!(
        "/kernel/events/aggregates/runtime_chat_event/{fr_event_id}"
    ));
    let (status, events) = status_and_json(
        m.owner
            .client()
            .get(&aggregate)
            .send()
            .await
            .expect("owner receipt read"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner receipt read: {events}");
    let events = events.as_array().cloned().unwrap_or_default();
    assert_eq!(events.len(), 1, "exactly one receipt: {events:?}");
    let receipt = &events[0];
    assert_eq!(
        receipt["event_id"], accepted["receipt_event_id"],
        "the readable receipt is the one the ingestion returned"
    );
    let actor = receipt["actor"].to_string();
    assert!(
        actor.contains(&m.owner.actor_id),
        "the receipt actor is the session principal {}, got {actor}",
        m.owner.actor_id
    );
    assert!(
        !actor.contains("runtime_chat"),
        "the receipt actor is never the runtime_chat system lane: {actor}"
    );

    let (status, other_events) = status_and_json(
        m.other
            .client()
            .get(&aggregate)
            .send()
            .await
            .expect("other-account receipt read"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "other-account receipt read: {other_events}"
    );
    assert_eq!(
        other_events.as_array().map(Vec::len),
        Some(0),
        "another account reads none of the owner's receipts: {other_events}"
    );

    // D-154-2: DuckDB Flight Recorder reads stay behind fr.read on the path workspace.
    let other_workspace = m.other.create_workspace(&m.state).await;
    let (status, body) = status_and_json(
        m.other
            .client()
            .get(m.url(&format!("/flight_recorder?wsid={}", m.workspace_id)))
            .send()
            .await
            .expect("other-account FR read of the owner's workspace"),
    )
    .await;
    assert!(
        status == StatusCode::FORBIDDEN,
        "another account cannot read the owner's Flight Recorder events: {status} {body}"
    );
    let (status, body) = status_and_json(
        m.other
            .client()
            .get(m.url("/flight_recorder"))
            .send()
            .await
            .expect("other-account unscoped FR read"),
    )
    .await;
    assert!(
        status == StatusCode::FORBIDDEN,
        "unscoped enumeration requires fr.read.global, which no profile holds: {status} {body}"
    );
    let (status, body) = status_and_json(
        m.other
            .client()
            .get(m.url(&format!("/flight_recorder?wsid={other_workspace}")))
            .send()
            .await
            .expect("other-account FR read of its own workspace"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "own-workspace FR read: {body}");
    assert!(
        !body.to_string().contains(&m.workspace_id),
        "an own-workspace FR read never returns the owner's workspace events: {body}"
    );
}

// ---------------------------------------------------------------------------------------------
// MT-158: the Locus job path (POST /jobs -> run_job -> locus_store) runs under the account session
// ---------------------------------------------------------------------------------------------

fn mt158_create_wp_request(workspace_id: Option<&str>, wp_id: &str) -> Value {
    use handshake_core::workflows::locus::types as locus_types;
    let inputs = serde_json::to_value(locus_types::LocusCreateWpParams {
        wp_id: wp_id.to_owned(),
        title: format!("MT-158 {wp_id}"),
        description: "Created through POST /jobs by an account session.".to_owned(),
        priority: 1,
        kind: locus_types::WorkPacketType::Test,
        phase: locus_types::WorkPacketPhase::Phase1,
        routing: locus_types::RoutingPolicy::GovStandard,
        task_packet_path: None,
        assignee: None,
        labels: None,
        spec_session_id: None,
        reporter: "mt158-locus-job-test".to_owned(),
    })
    .expect("serialize Locus create params");
    let mut request = json!({
        "job_kind": "locus_operation",
        "protocol_id": "locus_create_wp_v1",
        "job_inputs": inputs,
    });
    if let Some(workspace_id) = workspace_id {
        request["workspace_id"] = json!(workspace_id);
    }
    request
}

async fn mt158_ai_job_rows(m: &Matrix) -> u64 {
    let inspector = m.store.storage.test_inspector();
    let table = inspector
        .table_selector("ai_jobs")
        .await
        .expect("select ai_jobs table");
    inspector
        .row_count(&table, handshake_core::storage::surreal::RowFilter::All)
        .await
        .expect("count ai_jobs rows")
}

/// AC-158-1 (02:2758): POST /jobs for a Locus job needs a live account session holding the named
/// workspace's write grant, checked before any table access. Anonymous, workspace-less and
/// other-account requests get the constant denial and leave no ai_jobs row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt158_locus_jobs_require_account_session() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let before = mt158_ai_job_rows(&m).await;
    for (what, client, body) in [
        (
            "anonymous Locus job",
            anonymous(),
            mt158_create_wp_request(Some(&ws), "WP-MT158-ANON"),
        ),
        (
            "owner Locus job without a workspace",
            m.owner.client(),
            mt158_create_wp_request(None, "WP-MT158-NOWS"),
        ),
        (
            "other account's Locus job on the owner's workspace",
            m.other.client(),
            mt158_create_wp_request(Some(&ws), "WP-MT158-OTHER"),
        ),
    ] {
        let (status, body) = status_and_json(
            client
                .post(m.url("/jobs"))
                .json(&body)
                .send()
                .await
                .expect(what),
        )
        .await;
        assert_constant_denial(status, &body, what);
    }
    assert_eq!(
        mt158_ai_job_rows(&m).await,
        before,
        "a denied Locus job request must not create an ai_jobs row"
    );
}

/// AC-158-2..4 (02:2773/:2776, LM-RLS-001, D-154-3 extension): a Locus job created by account A runs
/// as A's record user, so the work packet is owned by A. A reads it through the Locus route; account
/// B on B's own workspace gets the same 404 as a missing id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt158_locus_job_rows_are_private_to_the_creating_account() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let other_ws = m.other.create_workspace(&m.state).await;
    let owner = m.owner.client();
    let other = m.other.client();

    let (status, run) = status_and_json(
        owner
            .post(m.url("/jobs"))
            .json(&mt158_create_wp_request(Some(&ws), "WP-MT158-OWNED"))
            .send()
            .await
            .expect("owner Locus job"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner Locus job accepted: {run}");
    let job_id = run["job_id"]
        .as_str()
        .expect("workflow run names its job")
        .to_owned();

    let wp_url = |ws: &str| {
        m.url(&format!(
            "/workspaces/{ws}/locus/work-packets/WP-MT158-OWNED"
        ))
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let body = loop {
        let (status, body) = status_and_json(
            owner
                .get(wp_url(&ws))
                .send()
                .await
                .expect("owner reads its work packet"),
        )
        .await;
        if status == StatusCode::OK {
            break body;
        }
        if std::time::Instant::now() > deadline {
            // Diagnostic only (root read of the job row; not proof).
            let job = m.state.storage.get_ai_job(&job_id).await;
            panic!("owner never saw its Locus work packet: last {status} {body}; job {job:?}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };
    assert_eq!(body["title"], "MT-158 WP-MT158-OWNED", "{body}");

    let (status, missing) = status_and_json(
        other
            .get(m.url(&format!(
                "/workspaces/{other_ws}/locus/work-packets/WP-MT158-MISSING"
            )))
            .send()
            .await
            .expect("other reads a missing id"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, foreign) = status_and_json(
        other
            .get(wp_url(&other_ws))
            .send()
            .await
            .expect("other reads the owner's work packet through its own workspace"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{foreign}");
    assert_eq!(
        foreign, missing,
        "another account's work packet is indistinguishable from a missing id"
    );
}

/// One `POST /jobs` body for a Locus operation on `workspace_id`.
fn mt158_locus_request(workspace_id: &str, protocol_id: &str, inputs: Value) -> Value {
    json!({
        "job_kind": "locus_operation",
        "protocol_id": protocol_id,
        "workspace_id": workspace_id,
        "job_inputs": inputs,
    })
}

/// `locus_create_wp_v1` inputs with a caller-chosen title.
fn mt158_wp_inputs(wp_id: &str, title: &str) -> Value {
    let mut inputs = mt158_create_wp_request(None, wp_id)["job_inputs"].take();
    inputs["title"] = json!(title);
    inputs
}

/// `locus_register_mts_v1` inputs registering one pending microtask on `wp_id`.
fn mt158_register_inputs(wp_id: &str, mt_id: &str, name: &str) -> Value {
    json!({
        "wp_id": wp_id,
        "micro_tasks": [{
            "mt_id": mt_id,
            "wp_id": wp_id,
            "name": name,
            "scope": "MT-158/MT-159 account ownership proof",
            "files": { "read": [], "modify": [], "create": [] },
            "status": "pending",
            "current_iteration": 0,
            "max_iterations": 1,
            "escalation": {
                "current_level": 0,
                "escalation_chain": [],
                "escalations_count": 0,
                "drop_backs_count": 0,
            },
        }],
    })
}

/// `locus_record_iteration_v1` inputs for iteration 1 at escalation level 0.
fn mt158_iteration_inputs(wp_id: &str, mt_id: &str, model_id: &str) -> Value {
    let now = chrono::Utc::now().to_rfc3339();
    json!({
        "wp_id": wp_id,
        "mt_id": mt_id,
        "iteration": {
            "iteration": 1,
            "model_id": model_id,
            "escalation_level": 0,
            "started_at": now,
            "completed_at": now,
            "duration_ms": 5,
            "tokens_prompt": 1,
            "tokens_completion": 1,
            "claimed_complete": false,
            "outcome": "RETRY",
            "output_artifact_ref": Value::Null,
        },
    })
}

/// `locus_add_dependency_v1` inputs.
fn mt158_dependency_inputs(
    dependency_id: &str,
    from_wp_id: &str,
    to_wp_id: &str,
    kind: &str,
) -> Value {
    json!({
        "dependency_id": dependency_id,
        "from_wp_id": from_wp_id,
        "to_wp_id": to_wp_id,
        "type": kind,
    })
}

/// The `mt_iterations.iteration_id` locus_store derives for (mt_id, iteration 1, escalation 0).
fn mt158_iteration_id(mt_id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(format!("{mt_id}\u{0}1\u{0}0").as_bytes())
    )
}

/// The caller's job, read back through `GET /jobs/:id` as `client` (record-user read).
async fn mt158_job(m: &Matrix, client: &reqwest::Client, job_id: &str) -> Value {
    let (status, job) = status_and_json(
        client
            .get(m.url(&format!("/jobs/{job_id}")))
            .send()
            .await
            .expect("read job"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "job {job_id} readable by its account: {job}"
    );
    job
}

/// Runs one Locus operation through `POST /jobs` as `client`; the job must complete. Returns the
/// job re-read through `GET /jobs/:id`.
async fn mt158_run_locus(
    m: &Matrix,
    client: &reqwest::Client,
    workspace_id: &str,
    protocol_id: &str,
    inputs: Value,
) -> Value {
    let (status, run) = status_and_json(
        client
            .post(m.url("/jobs"))
            .json(&mt158_locus_request(workspace_id, protocol_id, inputs))
            .send()
            .await
            .expect(protocol_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{protocol_id} accepted: {run}");
    let job_id = run["job_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{protocol_id}: workflow run names its job: {run}"))
        .to_owned();
    let job = mt158_job(m, client, &job_id).await;
    assert_eq!(
        job["state"], "completed",
        "{protocol_id} completes under the account session: {job}"
    );
    job
}

/// Runs one Locus operation the store must refuse (it names a row the caller does not own). The
/// request is authorized on the caller's own workspace, so the job row exists; it must end
/// `failed` and report no workflow run. Returns that job, found through the caller's own
/// record-user job list by `inputs[key] == value`.
async fn mt158_run_refused_locus(
    m: &Matrix,
    client: &reqwest::Client,
    workspace_id: &str,
    protocol_id: &str,
    inputs: Value,
    key: &str,
) -> Value {
    let value = inputs[key].clone();
    let (_, run) = status_and_json(
        client
            .post(m.url("/jobs"))
            .json(&mt158_locus_request(workspace_id, protocol_id, inputs))
            .send()
            .await
            .expect(protocol_id),
    )
    .await;
    assert!(
        run.get("job_id").is_none(),
        "{protocol_id} on a row the caller does not own never completes: {run}"
    );
    let (status, list) = status_and_json(
        client
            .get(m.url("/jobs?job_kind=locus_operation"))
            .send()
            .await
            .expect("list own Locus jobs"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let jobs = list
        .as_array()
        .expect("job list")
        .iter()
        .filter(|job| job["protocol_id"] == protocol_id && job["job_inputs"][key] == value)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        jobs.len(),
        1,
        "exactly one {protocol_id} job for {value}: {list}"
    );
    assert_eq!(
        jobs[0]["state"], "failed",
        "{protocol_id} refused: {}",
        jobs[0]
    );
    jobs[0].clone()
}

/// Canonical root re-read (proof inspector, never the route under test) of the rows of `table`
/// whose `field` equals `value`, projecting `fields`.
async fn mt158_rows(
    m: &Matrix,
    table: &str,
    field: &str,
    value: &str,
    fields: &[&str],
) -> Vec<handshake_core::storage::surreal::ProjectedRow> {
    use handshake_core::storage::surreal::{RowFilter, ScalarValue};
    let inspector = m.store.storage.test_inspector();
    let selector = inspector.table_selector(table).await.expect(table);
    let projection = fields
        .iter()
        .map(|name| selector.field(name).expect("projected field"))
        .collect::<Vec<_>>();
    inspector
        .project(
            &selector,
            &projection,
            RowFilter::FieldEquals {
                field: selector.field(field).expect("filter field"),
                value: ScalarValue::from(value),
            },
        )
        .await
        .expect("project rows")
}

/// Total row count of `table` (root proof re-read).
async fn mt158_table_rows(m: &Matrix, table: &str) -> u64 {
    let inspector = m.store.storage.test_inspector();
    let selector = inspector.table_selector(table).await.expect(table);
    inspector
        .row_count(&selector, handshake_core::storage::surreal::RowFilter::All)
        .await
        .expect("count rows")
}

/// The single row of `rows`, asserted to be owned by `account_id` and keyed by that account's
/// owner scope (`[account:<id>, id]`).
fn mt158_owned_row<'a>(
    rows: &'a [handshake_core::storage::surreal::ProjectedRow],
    account_id: &str,
    what: &str,
) -> &'a handshake_core::storage::surreal::ProjectedRow {
    let owned = rows
        .iter()
        .filter(|row| {
            row.values["owner_account_id"]
                .to_string()
                .contains(account_id)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        owned.len(),
        1,
        "{what}: one row owned by {account_id}: {rows:?}"
    );
    let key = owned[0].record_id.key.to_string();
    assert!(
        key.contains("account:") && key.contains(account_id),
        "{what}: the record key is the owner-scoped [account:<id>, id]: {key}"
    );
    owned[0]
}

/// The `work_packet_dependencies` anchors as (scope_key, version), root re-read.
async fn mt158_dependency_anchors(m: &Matrix) -> Vec<(String, i64)> {
    let mut anchors = mt158_rows(
        m,
        "storage_graph_anchors",
        "graph_kind",
        "work_packet_dependencies",
        &["anchor_key", "scope_key", "version"],
    )
    .await
    .into_iter()
    .map(|row| {
        let scope = row.values["scope_key"]
            .as_str()
            .expect("scope_key")
            .to_owned();
        assert_eq!(
            row.values["anchor_key"].as_str(),
            Some(format!("work_packet_dependencies|{scope}").as_str()),
            "anchor key names its scope: {row:?}"
        );
        (scope, row.values["version"].as_i64().expect("version"))
    })
    .collect::<Vec<_>>();
    anchors.sort();
    anchors
}

/// MT-158 B1 / AC-158-3, AC-158-4 (02:2740, LM-RLS-001/002): microtasks, iterations and
/// dependencies written through `POST /jobs` by account A are owned by A (owner_account_id and the
/// owner-scoped key), and A's dependency graph is versioned by A's own
/// `work_packet_dependencies|account:<A>` anchor. Account B cannot link to, register on, record
/// iterations on or read A's rows (each refused write is followed by a canonical re-read showing no
/// row was created or changed), and B's own graph gets its own anchor. A root (system) dependency
/// keeps the single `global` anchor and touches neither account anchor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt158_locus_dependencies_and_iterations_are_account_owned() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let other_ws = m.other.create_workspace(&m.state).await;
    let owner = m.owner.client();
    let other = m.other.client();
    let (wp_a1, wp_a2, mt_a, dep_a) = (
        "WP-MT158-OWN-A1",
        "WP-MT158-OWN-A2",
        "MT-MT158-OWN-A",
        "DEP-MT158-OWN-A",
    );

    for wp in [wp_a1, wp_a2] {
        mt158_run_locus(
            &m,
            &owner,
            &ws,
            "locus_create_wp_v1",
            mt158_wp_inputs(wp, wp),
        )
        .await;
    }
    mt158_run_locus(
        &m,
        &owner,
        &ws,
        "locus_register_mts_v1",
        mt158_register_inputs(wp_a1, mt_a, "owner microtask"),
    )
    .await;
    mt158_run_locus(
        &m,
        &owner,
        &ws,
        "locus_record_iteration_v1",
        mt158_iteration_inputs(wp_a1, mt_a, "owner-model"),
    )
    .await;
    mt158_run_locus(
        &m,
        &owner,
        &ws,
        "locus_add_dependency_v1",
        mt158_dependency_inputs(dep_a, wp_a1, wp_a2, "blocks"),
    )
    .await;

    // Canonical re-read: every row is A's (owner field and owner-scoped key).
    let account_a = m.owner.account_id.clone();
    let account_b = m.other.account_id.clone();
    let mts = mt158_rows(
        &m,
        "micro_tasks",
        "mt_id",
        mt_a,
        &["owner_account_id", "metadata"],
    )
    .await;
    assert_eq!(mts.len(), 1, "{mts:?}");
    let mt_metadata = mt158_owned_row(&mts, &account_a, "microtask").values["metadata"].clone();
    let iteration_id = mt158_iteration_id(mt_a);
    let iterations = mt158_rows(
        &m,
        "mt_iterations",
        "iteration_id",
        &iteration_id,
        &["owner_account_id", "mt_id", "model_id"],
    )
    .await;
    assert_eq!(iterations.len(), 1, "{iterations:?}");
    let iteration = mt158_owned_row(&iterations, &account_a, "iteration");
    assert_eq!(iteration.values["model_id"], "owner-model");
    assert!(
        iteration.values["mt_id"].to_string().contains(&account_a),
        "the iteration references A's own microtask: {iteration:?}"
    );
    let deps = mt158_rows(
        &m,
        "dependencies",
        "dependency_id",
        dep_a,
        &["owner_account_id", "from_wp_id", "to_wp_id"],
    )
    .await;
    assert_eq!(deps.len(), 1, "{deps:?}");
    let dep = mt158_owned_row(&deps, &account_a, "dependency");
    for end in ["from_wp_id", "to_wp_id"] {
        assert!(
            dep.values[end].to_string().contains(&account_a),
            "the dependency {end} is A's own work packet: {dep:?}"
        );
    }
    let anchors = mt158_dependency_anchors(&m).await;
    assert_eq!(
        anchors,
        vec![(format!("account:{account_a}"), 1)],
        "A's dependency graph is versioned by A's own anchor, never the global one"
    );

    // B's writes naming A's rows are refused; each is followed by a canonical re-read.
    mt158_run_locus(
        &m,
        &other,
        &other_ws,
        "locus_create_wp_v1",
        mt158_wp_inputs("WP-MT158-OWN-B1", "b1"),
    )
    .await;
    let dependencies_before = mt158_table_rows(&m, "dependencies").await;
    let micro_tasks_before = mt158_table_rows(&m, "micro_tasks").await;
    let iterations_before = mt158_table_rows(&m, "mt_iterations").await;

    mt158_run_refused_locus(
        &m,
        &other,
        &other_ws,
        "locus_add_dependency_v1",
        mt158_dependency_inputs("DEP-MT158-OWN-B-TO-A", "WP-MT158-OWN-B1", wp_a1, "blocks"),
        "dependency_id",
    )
    .await;
    assert_eq!(
        mt158_table_rows(&m, "dependencies").await,
        dependencies_before
    );
    assert!(
        mt158_rows(
            &m,
            "dependencies",
            "dependency_id",
            "DEP-MT158-OWN-B-TO-A",
            &["owner_account_id"]
        )
        .await
        .is_empty(),
        "no dependency links B's work packet to A's"
    );
    assert_eq!(
        mt158_dependency_anchors(&m).await,
        anchors,
        "a refused cross-account link bumps no anchor"
    );

    mt158_run_refused_locus(
        &m,
        &other,
        &other_ws,
        "locus_register_mts_v1",
        mt158_register_inputs(wp_a1, "MT-MT158-OWN-B-ON-A", "other on owner's packet"),
        "wp_id",
    )
    .await;
    assert_eq!(
        mt158_table_rows(&m, "micro_tasks").await,
        micro_tasks_before
    );
    assert!(
        mt158_rows(
            &m,
            "micro_tasks",
            "mt_id",
            "MT-MT158-OWN-B-ON-A",
            &["owner_account_id"]
        )
        .await
        .is_empty(),
        "B registers no microtask on A's work packet"
    );

    mt158_run_refused_locus(
        &m,
        &other,
        &other_ws,
        "locus_record_iteration_v1",
        mt158_iteration_inputs(wp_a1, mt_a, "other-model"),
        "mt_id",
    )
    .await;
    assert_eq!(
        mt158_table_rows(&m, "mt_iterations").await,
        iterations_before
    );
    let iterations_after = mt158_rows(
        &m,
        "mt_iterations",
        "iteration_id",
        &iteration_id,
        &["owner_account_id", "mt_id", "model_id"],
    )
    .await;
    assert_eq!(iterations_after, iterations, "A's iteration is unchanged");
    let mts_after = mt158_rows(
        &m,
        "micro_tasks",
        "mt_id",
        mt_a,
        &["owner_account_id", "metadata"],
    )
    .await;
    assert_eq!(
        mt158_owned_row(&mts_after, &account_a, "microtask").values["metadata"],
        mt_metadata,
        "A's microtask is unchanged"
    );

    // B cannot read A's microtask (404 identical to a missing id), nor write on A's workspace.
    let (status, missing) = status_and_json(
        other
            .get(m.url(&format!(
                "/workspaces/{other_ws}/locus/microtasks/MT-MT158-OWN-MISSING"
            )))
            .send()
            .await
            .expect("other reads a missing microtask"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    let (status, foreign) = status_and_json(
        other
            .get(m.url(&format!("/workspaces/{other_ws}/locus/microtasks/{mt_a}")))
            .send()
            .await
            .expect("other reads A's microtask"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{foreign}");
    assert_eq!(
        foreign, missing,
        "A's microtask is indistinguishable from a missing id"
    );
    let jobs_before = mt158_ai_job_rows(&m).await;
    let (status, body) = status_and_json(
        other
            .post(m.url("/jobs"))
            .json(&mt158_locus_request(
                &ws,
                "locus_add_dependency_v1",
                mt158_dependency_inputs("DEP-MT158-OWN-B-ON-A-WS", wp_a2, wp_a1, "related"),
            ))
            .send()
            .await
            .expect("other's dependency job on A's workspace"),
    )
    .await;
    assert_constant_denial(status, &body, "other's dependency job on A's workspace");
    assert_eq!(mt158_ai_job_rows(&m).await, jobs_before, "no ai_jobs row");
    assert_eq!(
        mt158_table_rows(&m, "dependencies").await,
        dependencies_before
    );

    // B's own dependency uses B's own anchor; A's anchor is untouched.
    mt158_run_locus(
        &m,
        &other,
        &other_ws,
        "locus_create_wp_v1",
        mt158_wp_inputs("WP-MT158-OWN-B2", "b2"),
    )
    .await;
    mt158_run_locus(
        &m,
        &other,
        &other_ws,
        "locus_add_dependency_v1",
        mt158_dependency_inputs(
            "DEP-MT158-OWN-B",
            "WP-MT158-OWN-B1",
            "WP-MT158-OWN-B2",
            "blocks",
        ),
    )
    .await;
    let deps_b = mt158_rows(
        &m,
        "dependencies",
        "dependency_id",
        "DEP-MT158-OWN-B",
        &["owner_account_id"],
    )
    .await;
    mt158_owned_row(&deps_b, &account_b, "B's dependency");
    let mut expected = vec![
        (format!("account:{account_a}"), 1),
        (format!("account:{account_b}"), 1),
    ];
    expected.sort();
    assert_eq!(
        mt158_dependency_anchors(&m).await,
        expected,
        "one anchor per account"
    );

    // A root (system) dependency keeps the single global anchor and no account owner.
    use handshake_core::workflows::locus::types::LocusOperation;
    for wp in ["WP-MT158-ROOT-1", "WP-MT158-ROOT-2"] {
        m.state
            .storage
            .execute_locus_operation(LocusOperation::CreateWp(
                serde_json::from_value(mt158_wp_inputs(wp, wp)).expect("root create params"),
            ))
            .await
            .expect("root creates a work packet");
    }
    m.state
        .storage
        .execute_locus_operation(LocusOperation::AddDependency(
            serde_json::from_value(mt158_dependency_inputs(
                "DEP-MT158-ROOT",
                "WP-MT158-ROOT-1",
                "WP-MT158-ROOT-2",
                "blocks",
            ))
            .expect("root dependency params"),
        ))
        .await
        .expect("root adds a dependency");
    let root_deps = mt158_rows(
        &m,
        "dependencies",
        "dependency_id",
        "DEP-MT158-ROOT",
        &["owner_account_id"],
    )
    .await;
    assert_eq!(root_deps.len(), 1, "{root_deps:?}");
    assert!(
        !root_deps[0].values["owner_account_id"]
            .to_string()
            .contains(&account_a)
            && !root_deps[0].values["owner_account_id"]
                .to_string()
                .contains(&account_b),
        "a root dependency has no account owner: {root_deps:?}"
    );
    expected.push(("global".to_owned(), 1));
    expected.sort();
    assert_eq!(
        mt158_dependency_anchors(&m).await,
        expected,
        "root keeps the global anchor; the account anchors are untouched"
    );
}

/// MT-158 B2 / AC-158-2 (02:2773, LM-RLS-001): `POST /jobs/:id/resume` of a Locus job re-authorizes
/// the job's workspace (Update + fs.write) and re-runs it as the owner's record user. A read-only
/// (fs.read) principal of the same account and another account are refused with the constant 403
/// and change nothing (canonical re-read of the job and the Locus table); a viewer cannot create a
/// Locus job either. The owner's resume completes the job and writes the row as the owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt158_locus_job_resume_runs_under_the_owner_session() {
    use handshake_core::storage::{JobState, JobStatusUpdate};
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let viewer = m
        .viewer()
        .await
        .expect("the harness expresses a same-account fs.read viewer")
        .client();
    let (wp, mt) = ("WP-MT158-RESUME", "MT-MT158-RESUME");

    // The register job runs before its work packet exists and fails; the work packet is then
    // created, and the failed job is put into Stalled (root test setup, not proof) so it is
    // resumable.
    let failed = mt158_run_refused_locus(
        &m,
        &owner,
        &ws,
        "locus_register_mts_v1",
        mt158_register_inputs(wp, mt, "resumed microtask"),
        "wp_id",
    )
    .await;
    let job_id = failed["job_id"].as_str().expect("job id").to_owned();
    mt158_run_locus(
        &m,
        &owner,
        &ws,
        "locus_create_wp_v1",
        mt158_wp_inputs(wp, wp),
    )
    .await;
    m.state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: uuid::Uuid::parse_str(&job_id).expect("job uuid"),
            state: JobState::Stalled,
            error_message: None,
            status_reason: "mt158 fixture: stalled for resume".to_owned(),
            metrics: None,
            workflow_run_id: None,
            trace_id: None,
            job_outputs: None,
        })
        .await
        .expect("fixture: stall the job");
    let stalled = serde_json::to_value(m.state.storage.get_ai_job(&job_id).await.expect("job"))
        .expect("job json");
    assert_eq!(stalled["state"], "stalled");

    for (what, client) in [("viewer resume", &viewer), ("other account resume", &other)] {
        let (status, body) = status_and_json(
            client
                .post(m.url(&format!("/jobs/{job_id}/resume")))
                .send()
                .await
                .expect(what),
        )
        .await;
        assert_constant_denial(status, &body, what);
        let reread = serde_json::to_value(m.state.storage.get_ai_job(&job_id).await.expect("job"))
            .expect("job json");
        assert_eq!(reread, stalled, "{what}: the job is unchanged");
        assert!(
            mt158_rows(&m, "micro_tasks", "mt_id", mt, &["owner_account_id"])
                .await
                .is_empty(),
            "{what}: no microtask was written"
        );
    }
    let jobs_before = mt158_ai_job_rows(&m).await;
    let (status, body) = status_and_json(
        viewer
            .post(m.url("/jobs"))
            .json(&mt158_create_wp_request(Some(&ws), "WP-MT158-VIEWER"))
            .send()
            .await
            .expect("viewer Locus job"),
    )
    .await;
    assert_constant_denial(status, &body, "viewer Locus job");
    assert_eq!(
        mt158_ai_job_rows(&m).await,
        jobs_before,
        "a viewer creates no ai_jobs row"
    );

    let (status, run) = status_and_json(
        owner
            .post(m.url(&format!("/jobs/{job_id}/resume")))
            .send()
            .await
            .expect("owner resume"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner resume: {run}");
    assert_eq!(run["job_id"], json!(job_id), "{run}");
    let job = mt158_job(&m, &owner, &job_id).await;
    assert_eq!(
        job["state"], "completed",
        "the resumed job completes: {job}"
    );
    let rows = mt158_rows(&m, "micro_tasks", "mt_id", mt, &["owner_account_id"]).await;
    mt158_owned_row(&rows, &m.owner.account_id, "resumed microtask");
    let (status, body) = status_and_json(
        owner
            .get(m.url(&format!("/workspaces/{ws}/locus/microtasks/{mt}")))
            .send()
            .await
            .expect("owner reads the resumed microtask"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "resumed microtask", "{body}");
}

/// MT-158 B2 / AC-158-2 (02:2773, workflows.rs run_child_locus_operation): a micro-task execution
/// job on account A's workspace, resumed by A through `POST /jobs/:id/resume`, runs as A's record
/// user and dispatches its child Locus jobs (register, start, iteration, ...) under A's session.
/// Every child carries exactly the parent's workspace ref; the
/// `locus_register_mts_v1` child completes and writes the microtask as A (canonical re-read).
/// Account B lists none of the children.
///
/// A micro_task_execution job cannot be created through `POST /jobs` (its contract requires the
/// micro_task_executor_v1 profile, `storage::validate_job_contract`), so the parent row is test
/// setup written by root on A's workspace and left Stalled; the proof is A's resume and the
/// children it dispatches. (The Spec Router path, the other child-job producer, needs artifact
/// publication, which fails under the route harness session; see the r05 report.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt158_child_locus_job_inherits_the_parent_workspace() {
    use handshake_core::storage::{
        AccessMode, EntityRef, JobKind, JobMetrics, JobState, JobStatusUpdate, NewAiJob, SafetyMode,
    };
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();
    let wp = "WP-MT158-CHILD";
    mt158_run_locus(
        &m,
        &owner,
        &ws,
        "locus_create_wp_v1",
        mt158_wp_inputs(wp, wp),
    )
    .await;

    let parent = m
        .state
        .storage
        .create_ai_job(NewAiJob {
            trace_id: uuid::Uuid::now_v7(),
            job_kind: JobKind::MicroTaskExecution,
            protocol_id: "micro_task_executor_v1".to_owned(),
            profile_id: "micro_task_executor_v1".to_owned(),
            capability_profile_id: "Coder".to_owned(),
            access_mode: AccessMode::AnalysisOnly,
            safety_mode: SafetyMode::Normal,
            entity_refs: vec![EntityRef {
                entity_id: ws.clone(),
                entity_kind: "workspace".to_owned(),
            }],
            planned_operations: Vec::new(),
            status_reason: "queued".to_owned(),
            metrics: JobMetrics::zero(),
            job_inputs: Some(json!({
                "wp_id": wp,
                "wp_scope": {
                    "in_scope_paths": ["src/backend/handshake_core/src/workflows.rs"],
                    "out_of_scope": [],
                    "done_means": ["MT-158 child-job proof"],
                    "test_plan": ["exit 0"],
                    "description": "MT-158 child Locus job proof",
                },
                "execution_policy": {
                    "max_iterations_per_mt": 1,
                    "max_total_iterations": 1,
                    "max_duration_ms": 600000,
                    "escalation_chain": [{
                        "level": 0, "model_id": "mt158-local", "lora_id": null,
                        "lora_selector": null, "is_cloud": false, "is_hard_gate": false,
                    }],
                    "cloud_escalation_allowed": false,
                },
            })),
        })
        .await
        .expect("fixture: micro-task execution job on A's workspace");
    let parent_id = parent.job_id.to_string();
    m.state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: parent.job_id,
            state: JobState::Stalled,
            error_message: None,
            status_reason: "mt158 fixture: stalled before its first run".to_owned(),
            metrics: None,
            workflow_run_id: None,
            trace_id: None,
            job_outputs: None,
        })
        .await
        .expect("fixture: stall the parent");

    let jobs_before_resume = mt158_ai_job_rows(&m).await;
    // The parent's own outcome (Noop model) is not under test; only the children it dispatches.
    let resume = owner
        .post(m.url(&format!("/jobs/{parent_id}/resume")))
        .timeout(std::time::Duration::from_secs(900))
        .send()
        .await;
    if let Ok(response) = resume {
        let (status, body) = status_and_json(response).await;
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "the owner may resume its job: {body}"
        );
    }

    let (status, list) = status_and_json(
        owner
            .get(m.url("/jobs?job_kind=locus_operation"))
            .send()
            .await
            .expect("owner lists its Locus jobs"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let children = list
        .as_array()
        .expect("job list")
        .iter()
        // Every Locus job on this work packet except the owner's own create is a child of the
        // resumed parent (each child run gets its own trace id, workflows.rs start_workflow_for_job).
        .filter(|job| {
            job["job_inputs"]["wp_id"] == wp && job["protocol_id"] != "locus_create_wp_v1"
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        mt158_ai_job_rows(&m).await,
        jobs_before_resume + children.len() as u64,
        "the children are the only jobs the resume created"
    );
    for protocol in [
        "locus_register_mts_v1",
        "locus_start_mt_v1",
        "locus_record_iteration_v1",
    ] {
        assert!(
            children.iter().any(|job| job["protocol_id"] == protocol),
            "the resumed parent dispatched its {protocol} child under A's session: {list}"
        );
    }
    for child in &children {
        assert_eq!(
            child["entity_refs"],
            json!([{ "entity_id": ws, "entity_kind": "workspace" }]),
            "every child inherits exactly the parent's workspace ref: {child}"
        );
        let child_id = child["job_id"].as_str().expect("child id");
        let canonical = serde_json::to_value(
            m.state
                .storage
                .get_ai_job(child_id)
                .await
                .expect("child row"),
        )
        .expect("child json");
        assert_eq!(
            canonical["entity_refs"], child["entity_refs"],
            "canonical child row"
        );
    }
    let register = children
        .iter()
        .find(|job| job["protocol_id"] == "locus_register_mts_v1")
        .expect("register child");
    assert_eq!(register["state"], "completed", "{register}");
    let mt_id = register["job_inputs"]["micro_tasks"][0]["mt_id"]
        .as_str()
        .expect("registered mt_id")
        .to_owned();
    let rows = mt158_rows(&m, "micro_tasks", "mt_id", &mt_id, &["owner_account_id"]).await;
    mt158_owned_row(&rows, &m.owner.account_id, "child-registered microtask");

    let (status, other_list) =
        status_and_json(other.get(m.url("/jobs")).send().await.expect("other lists")).await;
    assert_eq!(status, StatusCode::OK, "{other_list}");
    for child in &children {
        let child_id = child["job_id"].as_str().expect("child id");
        assert!(
            !other_list.to_string().contains(child_id),
            "another account never lists A's child job: {other_list}"
        );
    }
    assert!(!other_list.to_string().contains(&parent_id), "{other_list}");
}

// ---------------------------------------------------------------------------------------------
// MT-159: every /jobs route and job kind runs under the account session; Locus ids are per account
// ---------------------------------------------------------------------------------------------

/// AC-159-1..3 (02:2758/:2759/:2773): every /jobs route requires the account session. A job the
/// caller cannot see answers exactly like an unknown id, lists hold only visible jobs, and a
/// non-Locus job kind needs a named, authorized workspace too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt159_job_routes_require_account_session() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let owner = m.owner.client();
    let other = m.other.client();

    let (status, run) = status_and_json(
        owner
            .post(m.url("/jobs"))
            .json(&mt158_create_wp_request(Some(&ws), "WP-MT159-JOB"))
            .send()
            .await
            .expect("owner job"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner job accepted: {run}");
    let job_id = run["job_id"].as_str().expect("job id").to_owned();
    let unknown = uuid::Uuid::now_v7().to_string();

    let (status, body) = status_and_json(
        owner
            .get(m.url(&format!("/jobs/{job_id}")))
            .send()
            .await
            .expect("owner reads its job"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["job_id"], json!(job_id));
    let (status, list) =
        status_and_json(owner.get(m.url("/jobs")).send().await.expect("owner lists")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list.to_string().contains(&job_id),
        "owner list holds its job: {list}"
    );

    // Anonymous: every route is the constant denial.
    for (what, request) in [
        ("anonymous GET /jobs", anonymous().get(m.url("/jobs"))),
        (
            "anonymous GET /jobs/:id",
            anonymous().get(m.url(&format!("/jobs/{job_id}"))),
        ),
        (
            "anonymous resume",
            anonymous().post(m.url(&format!("/jobs/{job_id}/resume"))),
        ),
        (
            "anonymous consent",
            anonymous()
                .post(m.url(&format!("/jobs/{job_id}/cloud_escalation/consent")))
                .json(&json!({"request_id": "r", "approved": true, "user_id": "u"})),
        ),
        (
            "anonymous POST /jobs",
            anonymous()
                .post(m.url("/jobs"))
                .json(&json!({"job_kind": "terminal_exec", "protocol_id": "protocol-default", "workspace_id": ws})),
        ),
    ] {
        let (status, body) = status_and_json(request.send().await.expect(what)).await;
        assert_constant_denial(status, &body, what);
    }

    // Another account: the owner's job is indistinguishable from an unknown id on every route.
    for (what, path, unknown_path) in [
        (
            "other GET /jobs/:id",
            format!("/jobs/{job_id}"),
            format!("/jobs/{unknown}"),
        ),
        (
            "other resume",
            format!("/jobs/{job_id}/resume"),
            format!("/jobs/{unknown}/resume"),
        ),
        (
            "other consent",
            format!("/jobs/{job_id}/cloud_escalation/consent"),
            format!("/jobs/{unknown}/cloud_escalation/consent"),
        ),
    ] {
        let send = |path: String| {
            let request = if what == "other GET /jobs/:id" {
                other.get(m.url(&path))
            } else {
                other
                    .post(m.url(&path))
                    .json(&json!({"request_id": "r", "approved": true, "user_id": "u"}))
            };
            async move { status_and_json(request.send().await.expect("other request")).await }
        };
        let (status, foreign) = send(path).await;
        assert_constant_denial(status, &foreign, what);
        let (status, missing) = send(unknown_path).await;
        assert_constant_denial(status, &missing, what);
        assert_eq!(
            foreign, missing,
            "{what}: foreign and unknown ids answer alike"
        );
    }
    let (status, list) =
        status_and_json(other.get(m.url("/jobs")).send().await.expect("other lists")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        !list.to_string().contains(&job_id),
        "another account's list never holds the owner's job: {list}"
    );

    // A non-Locus job kind without a workspace, or on the owner's workspace from another account,
    // is denied before any table access.
    for (what, client, body) in [
        (
            "owner terminal job without a workspace",
            owner.clone(),
            json!({"job_kind": "terminal_exec", "protocol_id": "protocol-default"}),
        ),
        (
            "other terminal job on the owner's workspace",
            other.clone(),
            json!({"job_kind": "terminal_exec", "protocol_id": "protocol-default", "workspace_id": ws}),
        ),
    ] {
        let (status, body) = status_and_json(
            client
                .post(m.url("/jobs"))
                .json(&body)
                .send()
                .await
                .expect(what),
        )
        .await;
        assert_constant_denial(status, &body, what);
    }
}

/// Polls the Locus resolve route as `client` until the work packet is visible (200) or 300 s pass.
async fn mt159_wait_for_work_packet(
    m: &Matrix,
    client: &reqwest::Client,
    workspace_id: &str,
    wp_id: &str,
) -> Value {
    let url = m.url(&format!(
        "/workspaces/{workspace_id}/locus/work-packets/{wp_id}"
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    loop {
        let (status, body) = status_and_json(
            client
                .get(url.clone())
                .send()
                .await
                .expect("read work packet"),
        )
        .await;
        if status == StatusCode::OK {
            return body;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "work packet {wp_id} never became visible: last {status} {body}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// AC-159-4/5 (02:2752/:2759, LM-RLS-001): Locus ids are owner-scoped. Two accounts create the
/// same wp_id through POST /jobs; both creates succeed, each account reads only its own row, and
/// neither create reveals the other account's id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt159_locus_ids_do_not_reveal_existence_across_accounts() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let other_ws = m.other.create_workspace(&m.state).await;
    let owner = m.owner.client();
    let other = m.other.client();
    let shared = "WP-MT159-SHARED";

    let mut owner_request = mt158_create_wp_request(Some(&ws), shared);
    owner_request["job_inputs"]["title"] = json!("owner's packet");
    let mut other_request = mt158_create_wp_request(Some(&other_ws), shared);
    other_request["job_inputs"]["title"] = json!("other's packet");
    for (what, client, request) in [
        ("owner create", &owner, &owner_request),
        ("other create of the same id", &other, &other_request),
    ] {
        let (status, run) = status_and_json(
            client
                .post(m.url("/jobs"))
                .json(request)
                .send()
                .await
                .expect(what),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{what}: {run}");
    }

    let owner_row = mt159_wait_for_work_packet(&m, &owner, &ws, shared).await;
    let other_row = mt159_wait_for_work_packet(&m, &other, &other_ws, shared).await;
    assert_eq!(owner_row["title"], "owner's packet", "{owner_row}");
    assert_eq!(
        other_row["title"], "other's packet",
        "the second account's create succeeded with its own row: {other_row}"
    );
}

/// MT-159 B1 / AC-159-1 (02:2758/:2759): every non-Locus denial at `POST /jobs` happens before any
/// table access and leaves the ai_jobs row count unchanged (canonical root count before and after
/// each request): anonymous, workspace-less and other-account requests, a document of another
/// account named on the caller's own workspace, the same document on the other account's
/// workspace, and an unknown document. The foreign document answers exactly like the unknown one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt159_job_creation_denials_create_no_ai_jobs_row() {
    use handshake_core::storage::{NewDocument, WriteContext};
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let other_ws = m.other.create_workspace(&m.state).await;
    let owner = m.owner.client();
    let other = m.other.client();
    // Test setup (root, not proof): one legacy document in the other account's workspace.
    let foreign_doc = m
        .state
        .storage
        .create_document(
            &WriteContext::human(None),
            NewDocument {
                workspace_id: other_ws.clone(),
                title: "MT-159 other account's document".to_owned(),
            },
        )
        .await
        .expect("fixture: other account's document")
        .id;
    let unknown_doc = uuid::Uuid::now_v7().to_string();
    let request = |job_kind: &str, workspace: Option<&str>, doc: Option<&str>| {
        let mut body = json!({ "job_kind": job_kind, "protocol_id": "protocol-default" });
        if let Some(workspace) = workspace {
            body["workspace_id"] = json!(workspace);
        }
        if let Some(doc) = doc {
            body["doc_id"] = json!(doc);
        }
        body
    };
    let cases = [
        (
            "anonymous terminal job",
            anonymous(),
            request("terminal_exec", Some(ws.as_str()), None),
        ),
        (
            "owner terminal job without a workspace",
            owner.clone(),
            request("terminal_exec", None, None),
        ),
        (
            "other account's terminal job on the owner's workspace",
            other.clone(),
            request("terminal_exec", Some(ws.as_str()), None),
        ),
        (
            "owner job naming another account's document on its own workspace",
            owner.clone(),
            request(
                "doc_summarize",
                Some(ws.as_str()),
                Some(foreign_doc.as_str()),
            ),
        ),
        (
            "owner job on another account's workspace and document",
            owner.clone(),
            request(
                "doc_summarize",
                Some(other_ws.as_str()),
                Some(foreign_doc.as_str()),
            ),
        ),
        (
            "owner job naming an unknown document",
            owner.clone(),
            request(
                "doc_summarize",
                Some(ws.as_str()),
                Some(unknown_doc.as_str()),
            ),
        ),
    ];
    let mut bodies = Vec::new();
    for (what, client, body) in cases {
        let before = mt158_ai_job_rows(&m).await;
        let (status, denial) = status_and_json(
            client
                .post(m.url("/jobs"))
                .json(&body)
                .send()
                .await
                .expect(what),
        )
        .await;
        assert_constant_denial(status, &denial, what);
        assert_eq!(
            mt158_ai_job_rows(&m).await,
            before,
            "{what}: a denied job request creates no ai_jobs row"
        );
        bodies.push(denial);
    }
    assert_eq!(
        bodies[3], bodies[5],
        "another account's document is indistinguishable from an unknown one"
    );
}

/// MT-159 B2 / AC-159-4, AC-159-5 (02:2752/:2759, LM-RLS-001): two accounts use the same wp_id,
/// mt_id, dependency_id and (derived) iteration_id through `POST /jobs`. Every create succeeds and
/// yields two independent rows, one per owner (canonical re-read); each account reads only its own
/// microtask, and an id only the other account uses answers exactly like a missing id: a read gets
/// the same 404, and removing the other account's dependency fails exactly like removing a missing
/// one while that row stays in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt159_locus_mt_dependency_and_iteration_ids_are_per_account() {
    let m = Matrix::start().await;
    let ws = m.workspace_id.clone();
    let other_ws = m.other.create_workspace(&m.state).await;
    let owner = m.owner.client();
    let other = m.other.client();
    let (wp, wp2, mt, dep) = (
        "WP-MT159-IDS",
        "WP-MT159-IDS-2",
        "MT-MT159-IDS",
        "DEP-MT159-IDS",
    );
    for (who, client, workspace) in [("owner", &owner, &ws), ("other", &other, &other_ws)] {
        for id in [wp, wp2] {
            mt158_run_locus(
                &m,
                client,
                workspace,
                "locus_create_wp_v1",
                mt158_wp_inputs(id, who),
            )
            .await;
        }
        mt158_run_locus(
            &m,
            client,
            workspace,
            "locus_register_mts_v1",
            mt158_register_inputs(wp, mt, &format!("{who}'s microtask")),
        )
        .await;
        mt158_run_locus(
            &m,
            client,
            workspace,
            "locus_record_iteration_v1",
            mt158_iteration_inputs(wp, mt, &format!("{who}-model")),
        )
        .await;
        mt158_run_locus(
            &m,
            client,
            workspace,
            "locus_add_dependency_v1",
            mt158_dependency_inputs(dep, wp, wp2, "blocks"),
        )
        .await;
    }

    let (account_a, account_b) = (m.owner.account_id.clone(), m.other.account_id.clone());
    let mts = mt158_rows(
        &m,
        "micro_tasks",
        "mt_id",
        mt,
        &["owner_account_id", "name"],
    )
    .await;
    assert_eq!(mts.len(), 2, "one microtask per account: {mts:?}");
    assert_eq!(
        mt158_owned_row(&mts, &account_a, "owner mt").values["name"],
        "owner's microtask"
    );
    assert_eq!(
        mt158_owned_row(&mts, &account_b, "other mt").values["name"],
        "other's microtask"
    );
    let iterations = mt158_rows(
        &m,
        "mt_iterations",
        "iteration_id",
        &mt158_iteration_id(mt),
        &["owner_account_id", "model_id", "mt_id"],
    )
    .await;
    assert_eq!(
        iterations.len(),
        2,
        "one iteration per account: {iterations:?}"
    );
    for (account, model) in [(&account_a, "owner-model"), (&account_b, "other-model")] {
        let row = mt158_owned_row(&iterations, account, "iteration");
        assert_eq!(row.values["model_id"], model, "{row:?}");
        assert!(
            row.values["mt_id"].to_string().contains(account.as_str()),
            "{row:?}"
        );
    }
    let deps = mt158_rows(
        &m,
        "dependencies",
        "dependency_id",
        dep,
        &["owner_account_id", "from_wp_id", "to_wp_id"],
    )
    .await;
    assert_eq!(deps.len(), 2, "one dependency per account: {deps:?}");
    for account in [&account_a, &account_b] {
        let row = mt158_owned_row(&deps, account, "dependency");
        for end in ["from_wp_id", "to_wp_id"] {
            assert!(
                row.values[end].to_string().contains(account.as_str()),
                "{row:?}"
            );
        }
    }

    // Each account reads only its own microtask through its own workspace.
    for (client, workspace, name) in [
        (&owner, &ws, "owner's microtask"),
        (&other, &other_ws, "other's microtask"),
    ] {
        let (status, body) = status_and_json(
            client
                .get(m.url(&format!("/workspaces/{workspace}/locus/microtasks/{mt}")))
                .send()
                .await
                .expect("read own microtask"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["title"], name, "{body}");
    }

    // Ids only the owner uses are invisible to the other account.
    mt158_run_locus(
        &m,
        &owner,
        &ws,
        "locus_register_mts_v1",
        mt158_register_inputs(wp, "MT-MT159-ONLY-OWNER", "owner only"),
    )
    .await;
    mt158_run_locus(
        &m,
        &owner,
        &ws,
        "locus_add_dependency_v1",
        mt158_dependency_inputs("DEP-MT159-ONLY-OWNER", wp, wp2, "related"),
    )
    .await;
    let read = |id: &'static str| {
        let request = other.get(m.url(&format!("/workspaces/{other_ws}/locus/microtasks/{id}")));
        async move { status_and_json(request.send().await.expect("other reads")).await }
    };
    let (status, foreign) = read("MT-MT159-ONLY-OWNER").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{foreign}");
    let (status, missing) = read("MT-MT159-MISSING").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(
        foreign, missing,
        "the owner's microtask id is indistinguishable from a missing id"
    );

    // The same holds the other way round: an id only the other account uses is missing for the owner.
    mt158_run_locus(
        &m,
        &other,
        &other_ws,
        "locus_register_mts_v1",
        mt158_register_inputs(wp, "MT-MT159-ONLY-OTHER", "other only"),
    )
    .await;
    let only_other = mt158_rows(
        &m,
        "micro_tasks",
        "mt_id",
        "MT-MT159-ONLY-OTHER",
        &["owner_account_id"],
    )
    .await;
    assert_eq!(only_other.len(), 1, "{only_other:?}");
    mt158_owned_row(&only_other, &account_b, "other-only microtask");
    let owner_read = |id: &'static str| {
        let request = owner.get(m.url(&format!("/workspaces/{ws}/locus/microtasks/{id}")));
        async move { status_and_json(request.send().await.expect("owner reads")).await }
    };
    let (status, foreign) = owner_read("MT-MT159-ONLY-OTHER").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{foreign}");
    let (status, missing) = owner_read("MT-MT159-MISSING").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(
        foreign, missing,
        "the other account's microtask id is indistinguishable from a missing id"
    );

    let foreign_remove = mt158_run_refused_locus(
        &m,
        &other,
        &other_ws,
        "locus_remove_dependency_v1",
        json!({ "dependency_id": "DEP-MT159-ONLY-OWNER" }),
        "dependency_id",
    )
    .await;
    let missing_remove = mt158_run_refused_locus(
        &m,
        &other,
        &other_ws,
        "locus_remove_dependency_v1",
        json!({ "dependency_id": "DEP-MT159-MISSING" }),
        "dependency_id",
    )
    .await;
    assert_eq!(
        foreign_remove["error_message"], missing_remove["error_message"],
        "removing the owner's dependency fails exactly like removing a missing one"
    );
    let kept = mt158_rows(
        &m,
        "dependencies",
        "dependency_id",
        "DEP-MT159-ONLY-OWNER",
        &["owner_account_id"],
    )
    .await;
    assert_eq!(
        kept.len(),
        1,
        "the owner's dependency stays in place: {kept:?}"
    );
    mt158_owned_row(&kept, &account_a, "kept dependency");
}

/// The micro-task executor artifact directory the consent route reads and writes
/// (workflows.rs `micro_task_job_dir_rel` under the compile-time repo root).
fn mt159_job_dir(job_id: &str) -> std::path::PathBuf {
    handshake_core::capability_registry_workflow::repo_root_from_manifest_dir()
        .expect("repo root")
        .join("data")
        .join("micro_task_executor")
        .join(job_id)
}

/// Test setup (root writes and a fixture file, never proof): the owner creates a Locus job through
/// `POST /jobs`; the job is then put into the state the consent route serves, AwaitingUser with one
/// pending cloud escalation in its progress artifact, the shape the micro-task executor leaves at
/// `paused_cloud_consent` (workflows.rs). Returns (job id, request id, job directory).
async fn mt159_job_awaiting_consent(
    m: &Matrix,
    wp_id: &str,
) -> (String, String, std::path::PathBuf) {
    use handshake_core::storage::{JobState, JobStatusUpdate};
    let job = mt158_run_locus(
        m,
        &m.owner.client(),
        &m.workspace_id,
        "locus_create_wp_v1",
        mt158_wp_inputs(wp_id, wp_id),
    )
    .await;
    let job_id = job["job_id"].as_str().expect("job id").to_owned();
    m.state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: uuid::Uuid::parse_str(&job_id).expect("job uuid"),
            state: JobState::AwaitingUser,
            error_message: None,
            status_reason: "paused_cloud_consent".to_owned(),
            metrics: None,
            workflow_run_id: None,
            trace_id: None,
            job_outputs: None,
        })
        .await
        .expect("fixture: job awaits consent");
    let request_id = uuid::Uuid::now_v7().to_string();
    let dir = mt159_job_dir(&job_id);
    std::fs::create_dir_all(dir.join("cloud_escalation").join(&request_id))
        .expect("fixture: cloud escalation dir");
    let now = chrono::Utc::now().to_rfc3339();
    let progress = json!({
        "schema_version": "1.0",
        "wp_id": wp_id,
        "job_id": job_id,
        "created_at": now,
        "updated_at": now,
        "status": "paused",
        "policy": {
            "max_iterations_per_mt": 1,
            "max_total_iterations": 2,
            "max_duration_ms": 3600000,
            "automation_level": "AUTONOMOUS",
            "escalation_chain": [
                { "level": 0, "model_id": "local-model", "lora_id": null, "lora_selector": null, "is_cloud": false, "is_hard_gate": false },
                { "level": 1, "model_id": "cloud-model", "lora_id": null, "lora_selector": null, "is_cloud": true, "is_hard_gate": false }
            ],
            "cloud_escalation_allowed": true,
            "context_pack_policy": { "regen_allowed": false, "regen_required": false, "human_consent_obtained": false },
            "drop_back_strategy": "smart",
            "lora_selection": "auto_by_task_tags",
            "pause_points": [],
            "enable_distillation": false,
            "extensions": []
        },
        "learning_context": {
            "skill_bank_snapshot_at_start": now,
            "loras_available": [],
            "pending_distillation_jobs": 0
        },
        "current_state": {
            "active_mt": "MT-001",
            "active_model_level": 1,
            "total_iterations": 1,
            "total_escalations": 1,
            "total_model_swaps": 0,
            "total_drop_backs": 0,
            "pending_gov_gate": null,
            "pending_cloud_escalation": {
                "schema_version": "hsk.pending_cloud_escalation@0.1",
                "request_id": request_id,
                "mt_id": "MT-001",
                "requested_model_id": "cloud-model",
                "reason": "local attempts exhausted",
                "local_attempts": 1,
                "last_error_summary": "none",
                "projection_plan": {
                    "schema_version": "hsk.projection_plan@0.4",
                    "projection_plan_id": uuid::Uuid::now_v7().to_string(),
                    "include_artifact_refs": [],
                    "redactions_applied": ["none"],
                    "max_bytes": 0,
                    "payload_sha256": "0".repeat(64),
                    "created_at": now,
                    "job_id": job_id
                },
                "consent_receipt": null,
                "cloud_escalation_request": null
            }
        },
        "micro_tasks": [],
        "aggregate_stats": {
            "total_mts": 0, "completed_mts": 0, "failed_mts": 0, "skipped_mts": 0,
            "total_iterations": 1, "total_tokens_prompt": 0, "total_tokens_completion": 0,
            "total_duration_ms": 0, "escalation_count": 1, "drop_back_count": 0,
            "distillation_candidates_generated": 0
        }
    });
    std::fs::write(
        dir.join("progress_artifact.json"),
        serde_json::to_vec_pretty(&progress).expect("progress json"),
    )
    .expect("fixture: progress artifact");
    (job_id, request_id, dir)
}

/// The canonical consent receipt the route writes, if any.
fn mt159_consent_receipt(dir: &std::path::Path, request_id: &str) -> Option<Value> {
    let path = dir
        .join("cloud_escalation")
        .join(request_id)
        .join("consent_receipt.json");
    std::fs::read(path)
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("consent receipt json"))
}

/// Canonical re-read of the job row (root) and its progress artifact bytes.
async fn mt159_job_snapshot(m: &Matrix, job_id: &str, dir: &std::path::Path) -> (Value, Vec<u8>) {
    (
        serde_json::to_value(m.state.storage.get_ai_job(job_id).await.expect("job"))
            .expect("job json"),
        std::fs::read(dir.join("progress_artifact.json")).expect("progress artifact"),
    )
}

/// MT-159 B3 / AC-159-3 (02:2773, LM-RLS-001): resume and cloud-escalation consent re-authorize the
/// job's workspace (Update + fs.write). A same-account read-only (fs.read) principal and another
/// account get the constant 403 on both routes, and each denial is followed by a canonical re-read:
/// the job row, the progress artifact and the absent receipt are unchanged. The owner's consent is
/// then recorded under its record-user scope (receipt and progress artifact re-read; the job stays
/// AwaitingUser). The owner's own resume is proven by mt158_locus_job_resume_runs_under_the_owner_session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt159_resume_and_consent_denials_leave_the_job_unchanged() {
    let m = Matrix::start().await;
    let owner = m.owner.client();
    let other = m.other.client();
    let viewer = m
        .viewer()
        .await
        .expect("the harness expresses a same-account fs.read viewer")
        .client();
    let (job_id, request_id, dir) = mt159_job_awaiting_consent(&m, "WP-MT159-CONSENT").await;
    let before = mt159_job_snapshot(&m, &job_id, &dir).await;
    assert_eq!(before.0["state"], "awaiting_user");
    let consent =
        json!({ "request_id": request_id, "approved": true, "user_id": m.owner.principal_id });

    for (what, client) in [("viewer", &viewer), ("other account", &other)] {
        for (route, path) in [
            ("resume", format!("/jobs/{job_id}/resume")),
            (
                "consent",
                format!("/jobs/{job_id}/cloud_escalation/consent"),
            ),
        ] {
            let (status, body) = status_and_json(
                client
                    .post(m.url(&path))
                    .json(&consent)
                    .send()
                    .await
                    .expect(route),
            )
            .await;
            assert_constant_denial(status, &body, &format!("{what} {route}"));
            assert_eq!(
                mt159_job_snapshot(&m, &job_id, &dir).await,
                before,
                "{what} {route}: job and progress unchanged"
            );
            assert!(
                mt159_consent_receipt(&dir, &request_id).is_none(),
                "{what} {route}: no consent receipt"
            );
        }
    }

    let (status, body) = status_and_json(
        owner
            .post(m.url(&format!("/jobs/{job_id}/cloud_escalation/consent")))
            .json(&consent)
            .send()
            .await
            .expect("owner consent"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner consent: {body}");
    assert_eq!(body["status"], "recorded", "{body}");
    let receipt = mt159_consent_receipt(&dir, &request_id).expect("the owner's consent receipt");
    assert_eq!(receipt["approved"], true, "{receipt}");
    assert_eq!(receipt["user_id"], json!(m.owner.principal_id), "{receipt}");
    let progress: Value = serde_json::from_slice(
        &std::fs::read(dir.join("progress_artifact.json")).expect("progress artifact"),
    )
    .expect("progress json");
    assert_eq!(
        progress["current_state"]["pending_cloud_escalation"]["consent_receipt"]
            ["consent_receipt_id"],
        receipt["consent_receipt_id"],
        "the progress artifact records the same receipt: {progress}"
    );
    let job = mt158_job(&m, &owner, &job_id).await;
    assert_eq!(
        job["state"], "awaiting_user",
        "consent leaves the job awaiting resume: {job}"
    );
}

/// MT-159 SECURITY (non-blocking finding of validation_v4_20261216; Master Spec
/// 02-system-architecture.md:2774 "Client-supplied account ... identifiers are selectors only and
/// MUST NOT be trusted as authorization"): the owner consents with a request body whose `user_id`
/// names another account's principal. The recorded consent receipt names the authenticated
/// session's principal, never the body value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt159_consent_receipt_binds_the_session_principal_not_the_body_user_id() {
    let m = Matrix::start().await;
    let (job_id, request_id, dir) = mt159_job_awaiting_consent(&m, "WP-MT159-CONSENT-USER").await;
    let (status, body) = status_and_json(
        m.owner
            .client()
            .post(m.url(&format!("/jobs/{job_id}/cloud_escalation/consent")))
            .json(&json!({
                "request_id": request_id,
                "approved": true,
                "user_id": m.other.principal_id,
            }))
            .send()
            .await
            .expect("owner consent naming another account's principal"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let receipt = mt159_consent_receipt(&dir, &request_id).expect("consent receipt");
    assert_ne!(
        receipt["user_id"],
        json!(m.other.principal_id),
        "the receipt never names the principal from the request body: {receipt}"
    );
    assert_eq!(
        receipt["user_id"],
        json!(m.owner.principal_id),
        "the receipt names the authenticated session's principal: {receipt}"
    );
}
