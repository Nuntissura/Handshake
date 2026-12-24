//! WP-KERNEL-012 MT-172 r07 sec-review-01 required negative tests N2, N3, N4, N6, N7, N8
//! (N1, N5, N9 live with the other specialist). Test file outside MT-172 product scope under
//! Operator waiver WP012-MT172-OUTSCOPE-TEST-WAIVER-20261127.
//!
//! Every negative case carries exactly one defect, asserts that no row was written in the
//! affected tables (always including `kernel_event_ledger`), and is paired with a positive
//! control in the same harness that proves the identical path succeeds without the defect.
//! `authorization_audit_events` rows are expected side effects of each re-authorization and are
//! deliberately not counted.
//!
//! N2/N3/N4 are exercised at the DB boundary as the real record user: the statements below mirror
//! the production context-coordination acquisition / fence / CRDT-admission stamp / release
//! statements in `storage/surreal/model_lane.rs` (`ACQUIRE_CONTEXT_COORDINATION`,
//! `fence_in_transaction`, `stamp_crdt_admission`, `release`) and run through the public
//! `AuthenticatedModelLaneTestOperation::run` + `SurrealStorage::with_data_operation` path, so the
//! table permissions, field VALUE clauses and the `wp012_context_coordination_transition` event
//! decide. The test holds its own token, which makes the correct-token positive control possible.
#![cfg(all(feature = "app-runtime", feature = "surreal-test-support", feature = "test-utils"))]

mod account_session_support;
#[allow(dead_code)]
mod large_stack_support;
mod surreal_test_store_support;

use std::collections::BTreeMap;
use std::sync::Arc;

use handshake_core::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind;
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationDecision, AuthorizationRequest, ResourceAction, ResourceKind,
};
use handshake_core::storage::surreal::{
    bootstrap_production_schemas, RowFilter, ScalarValue, SurrealStorage, TestFieldMutation,
    TestMutationValue,
};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneCrdtProposalDecision, ModelLaneError, ModelLaneStore,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceAccessLifecycleRegistry, ResourceScope, WorkspaceScopeRef,
};
use handshake_core::test_harness::crdt_workspace::{
    build_surreal_admissible_crdt_posture_authenticated, AuthenticatedModelLaneTestOperation,
    SurrealAdmissibleCrdtPosture,
};
use large_stack_support::{run_on_large_stack, Flavor};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surreal_test_store_support::IsolatedSurrealTestStore;

// ---------------------------------------------------------------------------------------------
// Record-user statements (mirrors of the production statements; workspace domain only).
// ---------------------------------------------------------------------------------------------

const ACQUIRE_WORKSPACE_COORDINATION: &str = "IF true {
    LET $domain = { domain_kind: 'workspace', domain_id: $workspace_id, owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id };
    LET $key = fn::wp012_context_coordination_key($domain);
    LET $record = type::record('model_lane_context_coordination', $key);
    LET $existing = SELECT domain_key, generation, revision, state, deadline FROM $record;
    IF array::len($existing) = 0 {
        RETURN CREATE $record CONTENT { domain_key: $key, domain_kind: 'workspace', domain_id: $workspace_id, run_id: NONE, canonical_run: NONE, canonical_lane: NONE, owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id, canonical_workspace: type::record('protected_resources', $canonical_workspace_id), authority_subject_kind: $subject_kind, authority_subject_id: $subject_id, authority_resource_id: type::record('protected_resources', $resource_id), authority_grant_id: type::record('resource_grants', $grant_id), authority_session_id: type::record('authenticated_sessions', $authenticated_session_id), authority_capability_id: $capability_id, authority_action: $coordination_action, authority_purpose: $coordination_purpose, state: 'held', holder_operation_id: <uuid>$operation_id, generation: 1, revision: 1, token_hash: $token_hash, admitted_at: time::now(), deadline: time::now() + 5m, released_at: NONE } RETURN domain_key, generation, revision, admitted_at, validated_admission_at;
    } ELSE {
        IF array::len($existing) != 1 { THROW 'HSK-403-CONTEXT-COORDINATION'; };
        IF $existing[0].state = 'held' AND $existing[0].deadline > time::now() { RETURN []; };
        RETURN UPDATE $record SET authority_resource_id = type::record('protected_resources', $resource_id), authority_subject_kind = $subject_kind, authority_subject_id = $subject_id, authority_grant_id = type::record('resource_grants', $grant_id), authority_capability_id = $capability_id, authority_action = $coordination_action, authority_purpose = $coordination_purpose, state = 'held', holder_operation_id = <uuid>$operation_id, generation = generation + 1, revision = revision + 1, token_hash = $token_hash, token_proof = NONE, validated_admission_at = NONE, admitted_at = time::now(), deadline = time::now() + 5m, released_at = NONE WHERE generation = $existing[0].generation AND revision = $existing[0].revision AND (state = 'released' OR deadline <= time::now()) RETURN domain_key, generation, revision, admitted_at, validated_admission_at;
    };
};";

const FENCE: &str = "UPDATE type::record('model_lane_context_coordination', $domain_key) SET revision = revision + 1, token_proof = $token_proof, token_hash = $token_hash WHERE state = 'held' AND holder_operation_id = <uuid>$operation_id AND generation = $generation AND revision = $revision AND deadline > time::now() RETURN domain_key, generation, revision, admitted_at, validated_admission_at;";

/// FENCE plus one extra SET of admitted_at inside the held generation (N3 defect).
const FENCE_SETTING_ADMITTED_AT: &str = "UPDATE type::record('model_lane_context_coordination', $domain_key) SET revision = revision + 1, token_proof = $token_proof, token_hash = $token_hash, admitted_at = time::now() WHERE state = 'held' AND holder_operation_id = <uuid>$operation_id AND generation = $generation AND revision = $revision AND deadline > time::now() RETURN domain_key, generation, revision, admitted_at, validated_admission_at;";

/// FENCE plus an attempt to clear the admission stamp inside the same generation (N4).
const FENCE_CLEARING_STAMP: &str = "UPDATE type::record('model_lane_context_coordination', $domain_key) SET revision = revision + 1, token_proof = $token_proof, token_hash = $token_hash, validated_admission_at = NONE WHERE state = 'held' AND holder_operation_id = <uuid>$operation_id AND generation = $generation AND revision = $revision AND deadline > time::now() RETURN domain_key, generation, revision, admitted_at, validated_admission_at;";

/// The production `stamp_crdt_admission` UPDATE (its Rust-side covering precheck is omitted;
/// the transition event re-checks the covering lease from `$admission_*`).
const STAMP: &str = "UPDATE type::record('model_lane_context_coordination', $domain_key) SET validated_admission_at = time::now(), revision = revision + 1, token_proof = $token_proof, token_hash = $token_hash WHERE domain_kind = 'workspace' AND state = 'held' AND holder_operation_id = <uuid>$operation_id AND generation = $generation AND revision = $revision AND deadline > time::now() AND validated_admission_at = NONE RETURN domain_key, generation, revision, admitted_at, validated_admission_at;";

const RELEASE: &str = "UPDATE type::record('model_lane_context_coordination', $domain_key) SET state = 'released', revision = revision + 1, token_proof = $token_proof, token_hash = $token_hash, released_at = time::now() WHERE state = 'held' AND holder_operation_id = <uuid>$operation_id AND generation = $generation AND revision = $revision AND deadline > time::now() RETURN domain_key, generation, revision, admitted_at, validated_admission_at;";

const COORDINATION_FIELDS: [&str; 9] = [
    "state", "generation", "revision", "holder_operation_id", "admitted_at",
    "validated_admission_at", "token_hash", "authority_grant_id", "authority_purpose",
];

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn fresh_token() -> String {
    sha256_hex(uuid::Uuid::now_v7().as_bytes())
}

fn parse_utc(value: &Value) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap_or_else(|| panic!("datetime expected, got {value}")))
        .unwrap_or_else(|error| panic!("RFC 3339 datetime expected, got {value}: {error}"))
        .with_timezone(&chrono::Utc)
}

// ---------------------------------------------------------------------------------------------
// Harness (same construction as tests/model_lane_context_bundle_surreal_tests.rs Harness).
// ---------------------------------------------------------------------------------------------

struct Harness {
    isolated: IsolatedSurrealTestStore,
    storage: SurrealStorage,
    store: ModelLaneStore,
    account: account_session_support::AccountFixture,
    state: handshake_core::AppState,
    workspace_create: AuthenticatedModelLaneTestOperation,
    document_update: AuthenticatedModelLaneTestOperation,
    workspace_id: String,
    document_id: String,
    model_id: String,
}

impl Harness {
    async fn create(label: &str) -> Self {
        let isolated = IsolatedSurrealTestStore::create().await.expect("allocate MT-172 negative-test scope");
        let storage = isolated.storage().clone();
        bootstrap_production_schemas(&storage).await.expect("bootstrap canonical schema");
        let account = account_session_support::AccountFixture::install(&storage).await;
        let state = app_state(&storage);
        let workspace_id = account.create_workspace(&state).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind owned document fixture");
        let address = listener.local_addr().expect("document fixture address");
        let app = handshake_core::api::knowledge_documents::routes(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("owned document fixture server"); });
        let response = account.apply(reqwest::Client::new().post(format!("http://{address}/knowledge/documents")))
            .header("x-hsk-actor-id", &account.actor_id).header("x-hsk-actor-kind", "operator")
            .header("x-hsk-kernel-task-run-id", format!("mt172-neg-fixture-{label}"))
            .header("x-hsk-session-run-id", &account.session_id)
            .json(&json!({"workspace_id": workspace_id, "title": format!("MT-172 negatives {label}"),
                "content_json": {"type": "doc", "content": []}})).send().await.expect("authenticated document create");
        let status = response.status();
        let body: Value = response.json().await.expect("canonical document response");
        server.abort();
        let _ = server.await;
        // POST /knowledge/documents answers 200 with `created: true` for a fresh document
        // (api/knowledge_documents.rs create_document returns Json; no 201 contract in the spec).
        assert_eq!(status, reqwest::StatusCode::OK, "actual document producer failed: {body}");
        assert_eq!(body.get("created").and_then(Value::as_bool), Some(true),
            "document producer must create a fresh document: {body}");
        let document_id = body["document"]["rich_document_id"].as_str().expect("canonical document ID").to_owned();
        let scope = ResourceScope::new(
            OwnerAccountId::from_uuid(uuid::Uuid::parse_str(&account.account_id).expect("account UUID")),
            ActorPrincipalId::from_uuid(uuid::Uuid::parse_str(&account.principal_id).expect("principal UUID")))
            .with_session(AuthenticatedSessionRef::from_uuid(uuid::Uuid::parse_str(&account.session_id).expect("session UUID")))
            .with_access_space(AccessSpaceRef::from_uuid(uuid::Uuid::parse_str(&account.access_space_id).expect("Space UUID")))
            .with_workspace(WorkspaceScopeRef::new(workspace_id.clone()).expect("canonical workspace"));
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("complete attribution");
        let lifecycle = ResourceAccessLifecycleRegistry::default();
        lifecycle.register_active(exact.clone()).expect("register authenticated lifecycle");
        let model = handshake_core::model_runtime::ModelId::new_v7();
        let model_id = model.to_string();
        let mut registry = handshake_core::model_runtime::ModelRegistry::default();
        registry.register(handshake_core::model_runtime::ModelRegistration {
            model_id: model.clone(), artifact_path: "models/mt172-negatives-fixture.gguf".into(), sha256: [0x5a; 32],
            runtime_binding: handshake_core::model_runtime::RuntimeBinding::LlamaCpp,
            declared_capabilities: handshake_core::model_runtime::ModelCapabilities::default(),
            base_model_tag: handshake_core::model_runtime::BaseModelTag::new("mt172-negatives-fixture"),
            registered_at_utc: chrono::Utc::now(),
            registered_by: handshake_core::model_runtime::OperatorId::new("mt172-negatives-fixture"),
            provider: handshake_core::model_runtime::ProviderKind::Local,
        }).expect("register component catalog identity");
        registry.mark_loaded(model).expect("mark component catalog identity loaded");
        let catalog = handshake_core::model_runtime::ModelCatalog::from_registry(Arc::new(registry));
        let store = ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope.clone(), lifecycle)
            .with_model_catalog(catalog);
        let workspace_create = AuthenticatedModelLaneTestOperation::authorize(storage.clone(),
            request(&account, ResourceKind::Workspace, workspace_id.clone(), ResourceAction::Create, "fs.write"), exact.clone())
            .await.expect("original workspace producer authorization");
        let document_update = AuthenticatedModelLaneTestOperation::authorize(storage.clone(),
            request(&account, ResourceKind::RichDocument, document_id.clone(), ResourceAction::Update, "fs.write"), exact)
            .await.expect("original document editing authorization");
        bootstrap_production_schemas(&storage).await
            .expect("administratively prepare canonical metadata for the persisted session/workspace");
        Self { isolated, storage, store, account, state, workspace_create, document_update,
            workspace_id, document_id, model_id }
    }

    async fn posture(&self, label: &str) -> SurrealAdmissibleCrdtPosture {
        let mut posture = build_surreal_admissible_crdt_posture_authenticated(
            &self.store, &self.workspace_id, label, &self.model_id, &self.document_id,
            &self.workspace_create, &self.document_update,
        ).await.expect("build production CRDT posture");
        let payload = json!({"schema_id": "hsk.model_lane_context_payload@1",
            "message_id": posture.message.message_id, "summary": posture.message.summary});
        posture.message.payload_sha256 = sha256_hex(
            &handshake_storage_support::canonical_json::canonical_json_bytes(&payload));
        posture
    }

    async fn decision(&self, kind: ResourceKind, external: &str, action: ResourceAction) -> AuthorizationDecision {
        self.storage.authorize_protected_resource(request(&self.account, kind, external.to_owned(), action, "fs.write"))
            .await.expect("authorize original resource")
    }

    async fn ledger_rows(&self) -> u64 {
        let inspector = self.storage.test_inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger selector");
        inspector.row_count(&ledger, RowFilter::All).await.expect("count kernel_event_ledger")
    }

    async fn table_rows(&self, table: &str) -> u64 {
        let inspector = self.storage.test_inspector();
        let selector = inspector.table_selector(table).await.expect("table selector");
        inspector.row_count(&selector, RowFilter::All).await.expect("count rows")
    }

    async fn coordination_row(&self, domain_key: &str) -> BTreeMap<String, Value> {
        project_one(&self.storage, "model_lane_context_coordination", &COORDINATION_FIELDS,
            RowFilter::IdEquals(domain_key.to_owned())).await
    }

    async fn cleanup(self) {
        let Self { mut isolated, storage, store, account, state, workspace_create, document_update, .. } = self;
        drop(store);
        drop(state);
        drop(workspace_create);
        drop(document_update);
        drop(storage);
        isolated.cleanup().await.expect("clean MT-172 negative-test scope");
        drop(account);
    }
}

fn request(account: &account_session_support::AccountFixture, kind: ResourceKind, external_resource_id: String,
    action: ResourceAction, capability: &str) -> AuthorizationRequest {
    AuthorizationRequest {
        session_token: account.session_token.clone(),
        channel_binding_hash: Some(sha256_hex(account.channel_binding_token.as_bytes())),
        capability_id: capability.into(), resource_kind: kind, external_resource_id, action,
    }
}

fn app_state(storage: &SurrealStorage) -> handshake_core::AppState {
    let recorder = Arc::new(handshake_core::flight_recorder::surreal::SurrealFlightRecorder::new(storage.clone(), 7)
        .expect("create bounded recorder"));
    handshake_core::AppState {
        storage: Arc::new(handshake_core::storage::surreal::SurrealDatabase::new(storage.clone())),
        surreal: storage.clone(), flight_recorder: recorder.clone(), diagnostics: recorder,
        llm_client: Arc::new(handshake_core::llm::InMemoryLlmClient::new("mt172-negatives".into())),
        capability_registry: Arc::new(handshake_core::capabilities::CapabilityRegistry::new()),
        session_registry: Arc::new(handshake_core::workflows::SessionRegistry::new_from_env()),
    }
}

async fn project_one(storage: &SurrealStorage, table: &str, fields: &[&str], filter: RowFilter) -> BTreeMap<String, Value> {
    let inspector = storage.test_inspector();
    let selector = inspector.table_selector(table).await.expect("table selector");
    let fields = fields.iter().map(|field| selector.field(field).expect("catalog field")).collect::<Vec<_>>();
    let rows = inspector.project(&selector, &fields, filter).await.expect("project rows");
    assert_eq!(rows.len(), 1, "exactly one {table} row expected");
    rows.into_iter().next().expect("one row").values
}

/// Runs one raw statement as the authenticated record user of `operation`.
async fn record_user(operation: &AuthenticatedModelLaneTestOperation, storage: &SurrealStorage,
    statement: &'static str, bindings: Value) -> Result<Vec<Value>, String> {
    let storage = storage.clone();
    operation.run(async move {
        storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<Value, _>(statement, bindings).await
        })).await.map_err(ModelLaneError::from)
    }).await.map_err(|error| error.to_string())
}

/// The original authority envelope a coordination statement is evaluated against.
struct Envelope {
    resource_id: String,
    grant_id: String,
    capability_id: &'static str,
    action: &'static str,
    purpose: &'static str,
    subject_kind: &'static str,
    subject_id: String,
}

impl Envelope {
    fn bindings(&self) -> serde_json::Map<String, Value> {
        let mut map = serde_json::Map::new();
        map.insert("resource_id".into(), json!(self.resource_id));
        map.insert("grant_id".into(), json!(self.grant_id));
        map.insert("capability_id".into(), json!(self.capability_id));
        map.insert("coordination_action".into(), json!(self.action));
        map.insert("coordination_purpose".into(), json!(self.purpose));
        map.insert("subject_kind".into(), json!(self.subject_kind));
        map.insert("subject_id".into(), json!(self.subject_id));
        map
    }
}

/// The test-owned holder of the workspace coordination domain.
#[derive(Clone, Debug)]
struct Held {
    domain_key: String,
    operation_id: String,
    generation: i64,
    revision: i64,
    token: String,
}

fn transition(envelope: &Envelope, held: &Held, token_proof: &str, next_token: &str, extra: &[(&str, &str)]) -> Value {
    let mut map = envelope.bindings();
    map.insert("domain_key".into(), json!(held.domain_key));
    map.insert("operation_id".into(), json!(held.operation_id));
    map.insert("generation".into(), json!(held.generation));
    map.insert("revision".into(), json!(held.revision));
    map.insert("token_proof".into(), json!(token_proof));
    map.insert("token_hash".into(), json!(sha256_hex(next_token.as_bytes())));
    for (key, value) in extra {
        map.insert((*key).into(), json!(value));
    }
    Value::Object(map)
}

fn guarded_message_envelope(decision: &AuthorizationDecision, workspace_id: &str) -> Envelope {
    Envelope { resource_id: decision.resource_id.clone(), grant_id: decision.grant_id.clone(),
        capability_id: "fs.write", action: "create", purpose: "guarded_message",
        subject_kind: "workspace", subject_id: workspace_id.to_owned() }
}

/// Acquire the workspace domain as the `workspace_create` record user (purpose guarded_message),
/// waiting while another holder still holds it.
async fn acquire(harness: &Harness, envelope: &Envelope, canonical_workspace_id: &str) -> Held {
    let token = fresh_token();
    let operation_id = uuid::Uuid::now_v7().to_string();
    let mut map = envelope.bindings();
    for (key, value) in [
        ("owner_account_id", harness.account.account_id.as_str()),
        ("actor_principal_id", harness.account.principal_id.as_str()),
        ("authenticated_session_id", harness.account.session_id.as_str()),
        ("access_space_id", harness.account.access_space_id.as_str()),
        ("workspace_id", harness.workspace_id.as_str()),
        ("canonical_workspace_id", canonical_workspace_id),
        ("operation_id", operation_id.as_str()),
    ] {
        map.insert(key.into(), json!(value));
    }
    map.insert("token_hash".into(), json!(sha256_hex(token.as_bytes())));
    let bindings = Value::Object(map);
    let started = std::time::Instant::now();
    loop {
        let rows = record_user(&harness.workspace_create, &harness.storage, ACQUIRE_WORKSPACE_COORDINATION, bindings.clone())
            .await.expect("record-user workspace coordination acquisition");
        if let [row] = rows.as_slice() {
            return Held {
                domain_key: row["domain_key"].as_str().expect("domain_key").to_owned(),
                operation_id,
                generation: row["generation"].as_i64().expect("generation"),
                revision: row["revision"].as_i64().expect("revision"),
                token,
            };
        }
        assert!(rows.is_empty(), "acquisition returns at most one row: {rows:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "workspace coordination stayed busy");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Applies a holder transition that must succeed and returns the rotated holder.
async fn holder_transition(harness: &Harness, envelope: &Envelope, held: &Held, statement: &'static str,
    extra: &[(&str, &str)], what: &str) -> (Held, Value) {
    let next = fresh_token();
    let rows = record_user(&harness.workspace_create, &harness.storage, statement,
        transition(envelope, held, &held.token, &next, extra)).await
        .unwrap_or_else(|error| panic!("{what}: holder transition with the correct token must succeed: {error}"));
    assert_eq!(rows.len(), 1, "{what}: exactly one fenced acknowledgement: {rows:?}");
    let row = rows.into_iter().next().expect("one row");
    assert_eq!(row["generation"].as_i64(), Some(held.generation), "{what}: generation is unchanged");
    assert_eq!(row["revision"].as_i64(), Some(held.revision + 1), "{what}: revision advances by one");
    (Held { revision: held.revision + 1, token: next, ..held.clone() }, row)
}

fn assert_coordination_denied(result: &Result<Vec<Value>, String>, what: &str) {
    match result {
        Err(error) => assert!(error.contains("HSK-403-CONTEXT-COORDINATION"),
            "{what}: denial must come from the coordination transition guard: {error}"),
        Ok(rows) => panic!("{what}: must THROW HSK-403-CONTEXT-COORDINATION, got rows {rows:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// N2 (297866a8): wrong token_proof on a held row -> HSK-403-CONTEXT-COORDINATION, row unchanged.
// ---------------------------------------------------------------------------------------------

#[test]
fn n2_wrong_token_proof_on_held_coordination_is_rejected_and_row_unchanged() {
    run_on_large_stack("n2_wrong_token_proof", Flavor::CurrentThread, n2_body);
}

async fn n2_body() {
    let harness = Harness::create("n2").await;
    let posture = harness.posture("n2").await;
    let decision = harness.decision(ResourceKind::Workspace, &harness.workspace_id, ResourceAction::Create).await;
    let envelope = guarded_message_envelope(&decision, &harness.workspace_id);
    let held = acquire(&harness, &envelope, &decision.resource_id).await;
    let admission = [("admission_document_id", posture.document_id.as_str()),
        ("admission_crdt_document_id", posture.crdt_document_id.as_str())];

    for (what, statement, extra) in [
        ("fence", FENCE, &[][..]),
        ("CRDT admission stamp", STAMP, &admission[..]),
        ("release", RELEASE, &[][..]),
    ] {
        let before_row = harness.coordination_row(&held.domain_key).await;
        let before_ledger = harness.ledger_rows().await;
        let before_coordination = harness.table_rows("model_lane_context_coordination").await;
        let wrong = fresh_token();
        assert_ne!(wrong, held.token);
        let result = record_user(&harness.workspace_create, &harness.storage, statement,
            transition(&envelope, &held, &wrong, &fresh_token(), extra)).await;
        assert_coordination_denied(&result, &format!("N2 {what} with a wrong token_proof"));
        assert_eq!(harness.coordination_row(&held.domain_key).await, before_row,
            "N2 {what}: revision, token_hash, state and stamp are unchanged");
        assert_eq!(harness.ledger_rows().await, before_ledger, "N2 {what}: no kernel_event_ledger row");
        assert_eq!(harness.table_rows("model_lane_context_coordination").await, before_coordination,
            "N2 {what}: no coordination row");
    }

    // Positive controls in the same harness: the identical statements with the correct token.
    let before = harness.coordination_row(&held.domain_key).await;
    let (held, _) = holder_transition(&harness, &envelope, &held, FENCE, &[], "N2 positive fence").await;
    let after = harness.coordination_row(&held.domain_key).await;
    assert_ne!(after["token_hash"], before["token_hash"], "the correct-token fence rotates token_hash");
    assert_eq!(after["token_hash"], json!(sha256_hex(held.token.as_bytes())));
    let (held, stamped) = holder_transition(&harness, &envelope, &held, STAMP, &admission, "N2 positive stamp").await;
    assert!(!stamped["validated_admission_at"].is_null(), "the correct-token stamp records the admission");
    let (held, _) = holder_transition(&harness, &envelope, &held, RELEASE, &[], "N2 positive release").await;
    assert_eq!(harness.coordination_row(&held.domain_key).await["state"], json!("released"));
    harness.cleanup().await;
}

// ---------------------------------------------------------------------------------------------
// N3 (e0b515bb): a non-holder cannot fence; SET admitted_at within a held generation THROWs.
// ---------------------------------------------------------------------------------------------

#[test]
fn n3_non_holder_cannot_fence_and_admitted_at_is_immutable_within_held_generation() {
    run_on_large_stack("n3_non_holder_fence", Flavor::CurrentThread, n3_body);
}

async fn n3_body() {
    let harness = Harness::create("n3").await;
    let workspace = harness.decision(ResourceKind::Workspace, &harness.workspace_id, ResourceAction::Create).await;
    let document = harness.decision(ResourceKind::RichDocument, &harness.document_id, ResourceAction::Update).await;
    assert_ne!(workspace.grant_id, document.grant_id, "the non-holder uses a different grant");
    let envelope = guarded_message_envelope(&workspace, &harness.workspace_id);
    let held = acquire(&harness, &envelope, &workspace.resource_id).await;

    // Case 1: same account, different grant/purpose/capability scope, with the holder's
    // operation_id/generation/revision AND the holder's current token.
    let non_holder = Envelope { resource_id: document.resource_id.clone(), grant_id: document.grant_id.clone(),
        capability_id: "fs.write", action: "update", purpose: "crdt_update",
        subject_kind: "rich_document", subject_id: harness.document_id.clone() };
    let before_row = harness.coordination_row(&held.domain_key).await;
    let before_ledger = harness.ledger_rows().await;
    let result = record_user(&harness.document_update, &harness.storage, FENCE,
        transition(&non_holder, &held, &held.token, &fresh_token(), &[])).await;
    match &result {
        Err(error) => assert!(error.contains("HSK-403"), "N3 non-holder fence denial: {error}"),
        Ok(rows) => assert!(rows.is_empty(), "N3 non-holder fence must match 0 rows: {rows:?}"),
    }
    assert_eq!(harness.coordination_row(&held.domain_key).await, before_row, "N3 non-holder: row unchanged");
    assert_eq!(harness.ledger_rows().await, before_ledger, "N3 non-holder: no kernel_event_ledger row");

    // Case 2: the real holder, correct token, but also SETs admitted_at inside the held generation.
    let result = record_user(&harness.workspace_create, &harness.storage, FENCE_SETTING_ADMITTED_AT,
        transition(&envelope, &held, &held.token, &fresh_token(), &[])).await;
    assert_coordination_denied(&result, "N3 SET admitted_at within the held generation");
    assert_eq!(harness.coordination_row(&held.domain_key).await, before_row, "N3 admitted_at: row unchanged");
    assert_eq!(harness.ledger_rows().await, before_ledger, "N3 admitted_at: no kernel_event_ledger row");

    // Positive control: the holder's plain fence with the same token succeeds, which also proves
    // neither denial rotated the token; admitted_at stays as acquired.
    let (held, row) = holder_transition(&harness, &envelope, &held, FENCE, &[], "N3 positive fence").await;
    assert_eq!(parse_utc(&row["admitted_at"]), parse_utc(&before_row["admitted_at"]));
    let _ = holder_transition(&harness, &envelope, &held, RELEASE, &[], "N3 release").await;
    harness.cleanup().await;
}

// ---------------------------------------------------------------------------------------------
// N4 (2cc5537b): validated_admission_at lifecycle.
// ---------------------------------------------------------------------------------------------

#[test]
fn n4_validated_admission_at_is_stamped_once_immutable_and_reset_on_reacquire() {
    run_on_large_stack("n4_validated_admission_lifecycle", Flavor::CurrentThread, n4_body);
}

async fn n4_body() {
    let harness = Harness::create("n4").await;
    let posture = harness.posture("n4").await;
    let decision = harness.decision(ResourceKind::Workspace, &harness.workspace_id, ResourceAction::Create).await;
    let envelope = guarded_message_envelope(&decision, &harness.workspace_id);
    let admission = [("admission_document_id", posture.document_id.as_str()),
        ("admission_crdt_document_id", posture.crdt_document_id.as_str())];
    let held = acquire(&harness, &envelope, &decision.resource_id).await;
    let generation = held.generation;
    assert!(harness.coordination_row(&held.domain_key).await["validated_admission_at"].is_null(),
        "a freshly acquired generation carries no admission stamp");

    // Positive: the first stamp in the generation records a server-side admission time.
    let (held, row) = holder_transition(&harness, &envelope, &held, STAMP, &admission, "N4 first stamp").await;
    let stamp = row["validated_admission_at"].clone();
    assert!(!stamp.is_null(), "first stamp is recorded");
    assert!(parse_utc(&stamp) >= parse_utc(&row["admitted_at"]), "stamp is not earlier than the admission");

    // Negative: the production stamp statement a second time in the same generation -> 0 rows.
    let before_row = harness.coordination_row(&held.domain_key).await;
    let before_ledger = harness.ledger_rows().await;
    let rows = record_user(&harness.workspace_create, &harness.storage, STAMP,
        transition(&envelope, &held, &held.token, &fresh_token(), &admission)).await
        .expect("a second stamp is filtered, not an engine error");
    assert!(rows.is_empty(), "N4 second stamp in the same generation must match 0 rows: {rows:?}");
    assert_eq!(harness.coordination_row(&held.domain_key).await, before_row, "N4 double stamp: row unchanged");
    assert_eq!(harness.ledger_rows().await, before_ledger, "N4 double stamp: no kernel_event_ledger row");

    // Negative: clearing the stamp in the same generation keeps the stored stamp (VALUE clause).
    let (held, row) = holder_transition(&harness, &envelope, &held, FENCE_CLEARING_STAMP, &[],
        "N4 clear attempt (holder fence)").await;
    assert_eq!(row["validated_admission_at"], stamp, "N4 clear: the stamp cannot be cleared within the generation");
    assert_eq!(harness.coordination_row(&held.domain_key).await["validated_admission_at"], stamp);
    assert_eq!(harness.ledger_rows().await, before_ledger, "N4 clear: no kernel_event_ledger row");

    // Release keeps the stamp of the finished generation.
    let (held, row) = holder_transition(&harness, &envelope, &held, RELEASE, &[], "N4 release").await;
    assert_eq!(row["validated_admission_at"], stamp, "release preserves the generation's stamp");

    // Reacquire: new generation, stamp reset to NONE; a fresh stamp is then possible again.
    let reacquired = acquire(&harness, &envelope, &decision.resource_id).await;
    assert_eq!(reacquired.domain_key, held.domain_key);
    assert_eq!(reacquired.generation, generation + 1, "reacquire opens the next generation");
    let row = harness.coordination_row(&reacquired.domain_key).await;
    assert!(row["validated_admission_at"].is_null(), "N4 reacquire resets validated_admission_at to NONE");
    assert!(parse_utc(&row["admitted_at"]) > parse_utc(&stamp), "new generation admitted after the old stamp");
    let (reacquired, row) = holder_transition(&harness, &envelope, &reacquired, STAMP, &admission, "N4 new-generation stamp").await;
    assert!(!row["validated_admission_at"].is_null());
    assert_ne!(row["validated_admission_at"], stamp, "the new generation carries its own stamp");
    let _ = holder_transition(&harness, &envelope, &reacquired, RELEASE, &[], "N4 final release").await;
    harness.cleanup().await;
}

#[test]
#[ignore = "needs a test-utils API that runs record_message with a caller-chosen crdt_authority_binding.lease_admitted_at_utc (N1 owns message-binding tampering)"]
fn n4_message_bound_to_previous_generation_admission_is_denied() {
    // The review's last N4 clause (a message bound to the old generation's admitted time is
    // denied) needs a message whose binding carries a stale admitted time. record_message derives
    // the binding internally from the live guard; no public/test-utils API lets a test supply it,
    // and the guarded message CREATE needs $wp012_fences, which original_operation_bindings always
    // overwrites from crate-private task-locals. Covered by N1 (case a) in the other suite.
    panic!("not expressible with existing public/test-utils APIs");
}

// ---------------------------------------------------------------------------------------------
// N6 (5f5dd6c8): proposal with a dangling event link.
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "needs a test-utils seam that issues a record-user proposal CREATE/UPDATE with caller-chosen recorded/decided/applied event ids under proposal_record/decide/apply purpose and a valid workspace fence"]
fn n6_proposal_with_dangling_event_link_is_denied_with_zero_rows() {
    // Not expressible with existing APIs (verified in source at product head 032c17b7):
    // * knowledge_crdt_ai_edit_proposals create/update PERMISSIONS require
    //   $wp012_original_purpose IN proposal_record/decide/apply and fn::wp012_context_coordination_fence
    //   over $wp012_fences; SurrealStorage::original_operation_bindings overwrites both keys from
    //   crate-private task-locals (MODEL_LANE_OPERATION_PURPOSE, MODEL_LANE_CURRENT_GUARDS), so a raw
    //   record-user statement through AuthenticatedModelLaneTestOperation::run cannot set them;
    // * the production writers create the ledger row in the same transaction as the link;
    // * root rewrites of a scoped proposal THROW in event wp012_model_lane_proposal_transition, so the
    //   admin SurrealTestMutator cannot retarget a link either; the links are declared
    //   REFERENCE ON DELETE REJECT (runtime enforcement of ledger-row deletion not verified here).
    // Wanted body: record-user CREATE with recorded_event_id -> nonexistent kernel_event_ledger id
    // -> Err; 0 proposal rows, 0 ledger rows; same statement with the real receipt -> 1 row.
    panic!("not expressible with existing public/test-utils APIs");
}

// ---------------------------------------------------------------------------------------------
// N7 (f351057f): ledger actor_kind that does not map from the row kind is denied.
// ---------------------------------------------------------------------------------------------

fn forged_kernel_actor_kind(original: &str) -> &'static str {
    if original == "operator" { "model_adapter" } else { "operator" }
}

#[test]
fn n7_proposal_with_unmapped_ledger_actor_kind_is_denied() {
    run_on_large_stack("n7_proposal_actor_kind", Flavor::CurrentThread, n7_proposal_body);
}

async fn n7_proposal_body() {
    let harness = Harness::create("n7-proposal").await;
    let posture = harness.posture("n7-proposal").await;
    assert_eq!(posture.actor_kind, "local_model", "fixture proposal is a local_model proposal");
    let inspector = harness.storage.test_inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.unwrap();
    let recorded = posture.proposal.recorded_event_id.clone();
    let original = project_one(&harness.storage, "kernel_event_ledger", &["actor_kind"],
        RowFilter::IdEquals(recorded.clone())).await["actor_kind"].clone();
    assert_eq!(original, json!("model_adapter"), "fn::wp012_kernel_actor_kind(local_model) on the real receipt");
    let forged = forged_kernel_actor_kind(original.as_str().unwrap());
    let actor_kind = |value: TestMutationValue| [TestFieldMutation::new(ledger.field("actor_kind").unwrap(), value)];
    let mutator = harness.storage.test_mutator();
    mutator.update_row(&ledger, recorded.clone(), &actor_kind(TestMutationValue::string(forged))).await
        .expect("forge the recorded receipt actor_kind (ledger 'operator' vs proposal local_model)");

    let proposal_fields = ["review_state", "last_transition_event_id", "promotion_requested_event_id",
        "promotion_accepted_event_id", "decided_event_id", "applied_event_id"];
    let proposals = inspector.table_selector("knowledge_crdt_ai_edit_proposals").await.unwrap();
    let proposal_filter = || RowFilter::FieldEquals { field: proposals.field("proposal_id").unwrap(),
        value: ScalarValue::String(posture.proposal.proposal_id.clone()) };
    let (reviewer, reviewer_session) = harness.document_update
        .run(harness.store.authenticated_crdt_proposal_reviewer()).await.expect("authenticated reviewer");
    let before_proposal = project_one(&harness.storage, "knowledge_crdt_ai_edit_proposals", &proposal_fields, proposal_filter()).await;
    let before_ledger = harness.ledger_rows().await;
    let before_proposals = harness.table_rows("knowledge_crdt_ai_edit_proposals").await;
    let denied = harness.document_update.run(harness.store.decide_crdt_proposal(&posture.proposal.proposal_id,
        ModelLaneCrdtProposalDecision::Promoted, &reviewer, Some("mt172 n7".into()), &posture.run_id,
        &reviewer_session, "mt172-n7-promote-forged-actor-kind")).await;
    assert!(!matches!(denied, Ok(Some(_))), "N7: a proposal whose ledger actor_kind does not map must be denied: {denied:?}");
    assert_eq!(project_one(&harness.storage, "knowledge_crdt_ai_edit_proposals", &proposal_fields, proposal_filter()).await,
        before_proposal, "N7: proposal row unchanged");
    assert_eq!(harness.table_rows("knowledge_crdt_ai_edit_proposals").await, before_proposals, "N7: no proposal row");
    assert_eq!(harness.ledger_rows().await, before_ledger, "N7: no kernel_event_ledger row");

    // Positive control: restore the real mapped kind; the identical promotion succeeds.
    mutator.update_row(&ledger, recorded, &actor_kind(TestMutationValue::json(original))).await
        .expect("restore the recorded receipt actor_kind");
    let promoted = harness.document_update.run(harness.store.decide_crdt_proposal(&posture.proposal.proposal_id,
        ModelLaneCrdtProposalDecision::Promoted, &reviewer, Some("mt172 n7".into()), &posture.run_id,
        &reviewer_session, "mt172-n7-promote-mapped-actor-kind")).await
        .expect("positive control: promotion with the mapped actor kind").expect("proposal present");
    assert_eq!(promoted.review_state, "promoted");
    assert_eq!(harness.ledger_rows().await, before_ledger + 2, "promotion writes its request/accept receipts");
    harness.cleanup().await;
}

#[test]
fn n7_lease_with_unmapped_ledger_actor_kind_is_denied() {
    run_on_large_stack("n7_lease_actor_kind", Flavor::CurrentThread, n7_lease_body);
}

async fn n7_lease_body() {
    let harness = Harness::create("n7-lease").await;
    let posture = harness.posture("n7-lease").await;
    assert_eq!(posture.lease.actor_kind, "local_model");
    assert_eq!(posture.lease.scope_kind, "document");
    let inspector = harness.storage.test_inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.unwrap();
    let recorded = posture.lease.recorded_event_id.clone();
    let original = project_one(&harness.storage, "kernel_event_ledger", &["actor_kind"],
        RowFilter::IdEquals(recorded.clone())).await["actor_kind"].clone();
    assert_eq!(original, json!("model_adapter"));
    let actor_kind = |value: TestMutationValue| [TestFieldMutation::new(ledger.field("actor_kind").unwrap(), value)];
    let mutator = harness.storage.test_mutator();
    mutator.update_row(&ledger, recorded.clone(),
        &actor_kind(TestMutationValue::string(forged_kernel_actor_kind(original.as_str().unwrap())))).await
        .expect("forge the lease claim receipt actor_kind");

    let lease_fields = ["renewal_count", "last_transition_event_id", "expires_at_utc", "released_at_utc", "transition_revision"];
    let leases = inspector.table_selector("knowledge_crdt_agent_lane_leases").await.unwrap();
    let lease_filter = || RowFilter::FieldEquals { field: leases.field("lease_id").unwrap(),
        value: ScalarValue::String(posture.lease.lease_id.clone()) };
    let before_lease = project_one(&harness.storage, "knowledge_crdt_agent_lane_leases", &lease_fields, lease_filter()).await;
    let before_ledger = harness.ledger_rows().await;
    let before_leases = harness.table_rows("knowledge_crdt_agent_lane_leases").await;
    let denied = harness.document_update.run(harness.store.renew_crdt_lease(&posture.lease.lease_id,
        KnowledgeLeaseScopeKind::Document, &posture.document_id, 3600, "mt172-n7-renew-forged-actor-kind")).await;
    assert!(!matches!(denied, Ok(Some(_))), "N7: a lease whose ledger actor_kind does not map must be denied: {denied:?}");
    assert_eq!(project_one(&harness.storage, "knowledge_crdt_agent_lane_leases", &lease_fields, lease_filter()).await,
        before_lease, "N7 lease: row unchanged");
    assert_eq!(harness.table_rows("knowledge_crdt_agent_lane_leases").await, before_leases, "N7 lease: no lease row");
    assert_eq!(harness.ledger_rows().await, before_ledger, "N7 lease: no kernel_event_ledger row");

    mutator.update_row(&ledger, recorded, &actor_kind(TestMutationValue::json(original))).await
        .expect("restore the lease claim receipt actor_kind");
    let renewed = harness.document_update.run(harness.store.renew_crdt_lease(&posture.lease.lease_id,
        KnowledgeLeaseScopeKind::Document, &posture.document_id, 3600, "mt172-n7-renew-mapped-actor-kind")).await
        .expect("positive control: renew with the mapped actor kind").expect("lease present");
    assert_eq!(renewed.renewal_count, posture.lease.renewal_count + 1);
    assert!(harness.ledger_rows().await > before_ledger, "renewal writes its transition receipt");
    harness.cleanup().await;
}

// ---------------------------------------------------------------------------------------------
// N8 (8e04e243): workspace delete with a revoked session is denied and never retried into success.
// ---------------------------------------------------------------------------------------------

#[test]
fn n8_workspace_delete_with_revoked_session_is_denied_without_retry() {
    run_on_large_stack("n8_workspace_delete_revoked", Flavor::MultiThread { worker_threads: 2 }, n8_body);
}

async fn n8_body() {
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate MT-172 N8 scope");
    let storage = isolated.storage().clone();
    bootstrap_production_schemas(&storage).await.expect("bootstrap canonical schema");
    let account = account_session_support::AccountFixture::install(&storage).await;
    let state = app_state(&storage);
    let control_workspace = account.create_workspace(&state).await;
    let target_workspace = account.create_workspace(&state).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind workspace routes");
    let address = listener.local_addr().expect("workspace route address");
    let app = handshake_core::api::workspaces::routes(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("workspace route server"); });
    let client = account.client();
    let inspector = storage.test_inspector();
    let workspaces = inspector.table_selector("workspaces").await.unwrap();
    let ledger = inspector.table_selector("kernel_event_ledger").await.unwrap();
    let resources = inspector.table_selector("protected_resources").await.unwrap();
    let present = |id: &str| RowFilter::IdEquals(id.to_owned());

    // Positive control: the same owner deletes another owned workspace while the session is live.
    let response = client.delete(format!("http://{address}/workspaces/{control_workspace}")).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT, "positive control delete succeeds");
    assert_eq!(inspector.row_count(&workspaces, present(&control_workspace)).await.unwrap(), 0);

    storage.revoke_session(&account.session_id).await.expect("revoke the owner's persisted session");
    let resource_filter = || RowFilter::FieldEquals { field: resources.field("external_resource_id").unwrap(),
        value: ScalarValue::String(target_workspace.clone()) };
    // A workspace owns one protected_resources row per resource kind under the same
    // external_resource_id (workspace, flight_recorder, memory_*); the workspace row is the one
    // whose resource_kind is 'workspace'. Every row of the workspace is also asserted unchanged.
    let resource_fields = [resources.field("resource_kind").unwrap(), resources.field("lifecycle_state").unwrap(),
        resources.field("policy_version").unwrap()];
    let workspace_kind = |rows: &[handshake_core::storage::surreal::ProjectedRow]| rows.iter()
        .filter(|row| row.values.get("resource_kind") == Some(&json!("workspace"))).cloned().collect::<Vec<_>>();
    let before_resources = inspector.project(&resources, &resource_fields, resource_filter()).await.unwrap();
    let before_resource = workspace_kind(&before_resources);
    assert_eq!(before_resource.len(), 1, "exactly one workspace-kind protected resource: {before_resources:?}");
    assert_eq!(before_resource[0].values.get("lifecycle_state"), Some(&json!("active")));
    let before_ledger = inspector.row_count(&ledger, RowFilter::All).await.unwrap();
    let before_workspaces = inspector.row_count(&workspaces, RowFilter::All).await.unwrap();
    for attempt in 1..=2 {
        let response = client.delete(format!("http://{address}/workspaces/{target_workspace}")).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN,
            "N8 attempt {attempt}: delete with a revoked session is denied");
        assert_eq!(inspector.row_count(&workspaces, present(&target_workspace)).await.unwrap(), 1,
            "N8 attempt {attempt}: workspace still present (no retry into success)");
        assert_eq!(inspector.row_count(&workspaces, RowFilter::All).await.unwrap(), before_workspaces);
        let after_resources = inspector.project(&resources, &resource_fields, resource_filter()).await.unwrap();
        assert_eq!(workspace_kind(&after_resources), before_resource,
            "N8 attempt {attempt}: workspace protected resource unchanged");
        assert_eq!(after_resources, before_resources,
            "N8 attempt {attempt}: every protected resource of the workspace unchanged");
        assert_eq!(inspector.row_count(&ledger, RowFilter::All).await.unwrap(), before_ledger,
            "N8 attempt {attempt}: no kernel_event_ledger row");
    }

    server.abort();
    let _ = server.await;
    drop(client);
    drop(state);
    drop(inspector);
    drop(storage);
    isolated.cleanup().await.expect("clean MT-172 N8 scope");
    drop(account);
}

#[test]
#[ignore = "needs a test-utils hook in storage::surreal::retry::retry_transaction_conflicts (or delete_account_workspace) that forces one engine commit conflict on attempt 1 and runs a callback (session revocation) before attempt 2"]
fn n8_conflict_then_revocation_replay_is_denied_and_workspace_remains() {
    // 8e04e243 wraps only the record-user delete transaction in retry_transaction_conflicts; the
    // session is authenticated once before the loop. The review case (forced transaction conflict,
    // then revocation, then replay -> denied, workspace present) needs a deterministic conflict
    // injection point between attempts; none exists in public/test-utils APIs, and a concurrent
    // writer race (R172-20 style) is not deterministic. Wanted body: arm conflict + revoke-on-retry,
    // DELETE /workspaces/{id} -> 403, workspace row and protected resource unchanged, 0 ledger rows;
    // positive control: arm conflict only -> 204 on attempt 2.
    panic!("not expressible with existing public/test-utils APIs");
}

#[test]
#[ignore = "needs a test-utils hook to fence/stamp/release through an existing production ContextCoordinationGuard (ContextCoordinationGuard is pub(crate)); covered at the DB boundary by n2_/n3_/n4_ above"]
fn n2_n3_production_guard_paths_with_forged_proof() {
    // The DB-boundary tests above exercise the exact production statements with a test-owned
    // holder. Exercising them through the production guard object itself (forging its token or
    // calling fence_in_transaction from another authority) needs a test-utils accessor to the
    // pub(crate) guard; ContextCoordinationTestHolder exposes only release().
    panic!("not expressible with existing public/test-utils APIs");
}

// ---------------------------------------------------------------------------------------------
// sec-review-02 SR2-01 / DX-172-PAYLOAD-BINDING-PAIR-01: message payload-binding pair.
// ---------------------------------------------------------------------------------------------

/// Mirror of the binding half of the production GUARDED_MESSAGE_QUERY (ledger receipt then
/// authority row), run as the record user under the GuardedMessage purpose.
const PAYLOAD_BINDING_PROBE: &str = "BEGIN TRANSACTION;
LET $ledger = CREATE type::record('kernel_event_ledger', $event_id) CONTENT { event_id: $event_id, event_version: 'kernel_event_v1', kernel_task_run_id: $run_id, session_run_id: $stream, aggregate_type: 'context_artifact', aggregate_id: $aggregate_id, idempotency_key: $event_id, event_type: 'MODEL_LANE_AUTHORITY_RECORDED', actor_kind: 'principal', actor_id: $actor_principal_id, causation_id: $causation_id, correlation_id: NONE, payload_hash: $payload_hash, source_component: 'model_lane', payload: { record_kind: 'context_artifact', run_id: $run_id, event_stream_version: 1, event_payload_json: $event_payload_json }, authority_resource_id: type::record('protected_resources', $wp012_original_resource), authority_grant_id: type::record('resource_grants', $wp012_original_grant), authority_session_id: $auth.id, authority_capability_id: $wp012_original_capability, authority_action: $wp012_original_action, wsids: [$workspace_id], owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id };
LET $seq = $ledger[0].event_sequence;
LET $row = CREATE type::record('model_lane_authority', $record_id) CONTENT { record_kind: 'context_artifact', aggregate_id: $aggregate_id, run_id: $run_id, idempotency_key: $idempotency_key, record_json: $record_json, search_terms: [], event_id: $event_id, event_ledger_event_id: type::record('kernel_event_ledger', $event_id), event_seq: $seq, event_stream_version: 1, transaction_seq: $seq, owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id };
IF array::len($ledger) != 1 OR array::len($row) != 1 { THROW 'payload binding probe was not admitted'; };
RETURN $row;
COMMIT TRANSACTION;";

fn model_lane_record_id(kind: &str, aggregate_id: &str, harness: &Harness) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"handshake.model-lane.authority.v1\0");
    hasher.update(kind.as_bytes());
    hasher.update([0]);
    hasher.update(aggregate_id.as_bytes());
    for value in [&harness.account.account_id, &harness.account.principal_id, &harness.account.session_id,
        &harness.account.access_space_id, &harness.workspace_id] {
        hasher.update([0]);
        hasher.update(value.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Bindings for one raw binding attempt built from a stored binding record (`template`).
fn binding_probe(harness: &Harness, template: &Value, aggregate_id: &str, causation_id: Option<&str>,
    edits: &[(&str, Value)]) -> Value {
    let mut record = template.clone();
    record["artifact_binding_id"] = json!(aggregate_id);
    record["idempotency_key"] = json!(format!("{aggregate_id}-idempotency"));
    for (field, value) in edits {
        record[*field] = value.clone();
    }
    let event_payload_json = serde_json::to_string(&json!({
        "schema_id": "hsk.model_lane_context_bundle_artifact@1", "dexterity_kernel": "Dexterity",
        "owner_account_id": harness.account.account_id, "actor_principal_id": harness.account.principal_id,
        "authenticated_session_id": harness.account.session_id, "access_space_id": harness.account.access_space_id,
        "workspace_id": harness.workspace_id, "record": record,
    })).expect("binding probe payload");
    json!({
        "event_id": format!("evt-model-lane-{}", uuid::Uuid::now_v7()),
        "record_id": model_lane_record_id("context_artifact", aggregate_id, harness),
        "aggregate_id": aggregate_id, "idempotency_key": record["idempotency_key"],
        "run_id": record["run_id"], "stream": record["event_ledger_stream_id"],
        "causation_id": causation_id, "payload_hash": sha256_hex(event_payload_json.as_bytes()),
        "event_payload_json": event_payload_json,
        "record_json": serde_json::to_string(&record).expect("binding probe record"),
        "owner_account_id": harness.account.account_id, "actor_principal_id": harness.account.principal_id,
        "authenticated_session_id": harness.account.session_id, "access_space_id": harness.account.access_space_id,
        "workspace_id": harness.workspace_id,
    })
}

async fn binding_attempt(harness: &Harness, bindings: Value) -> Result<Vec<Value>, String> {
    let storage = harness.storage.clone();
    harness.workspace_create.run(handshake_core::storage::surreal::test_with_guarded_message_operation(async move {
        storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<Value, _>(PAYLOAD_BINDING_PROBE, bindings).await
        })).await.map_err(ModelLaneError::from)
    })).await.map_err(|error| error.to_string())
}

async fn authority_rows_for(harness: &Harness, aggregate_id: &str) -> u64 {
    let inspector = harness.storage.test_inspector();
    let selector = inspector.table_selector("model_lane_authority").await.expect("authority selector");
    inspector.row_count(&selector, RowFilter::FieldEquals { field: selector.field("aggregate_id").expect("aggregate_id"),
        value: ScalarValue::String(aggregate_id.to_owned()) }).await.expect("count authority rows")
}

#[test]
fn sr2_01_message_payload_binding_pair_is_admitted_only_as_its_message_pair() {
    run_on_large_stack("sr2_01_payload_binding_pair", Flavor::CurrentThread, sr2_01_body);
}

async fn sr2_01_body() {
    let harness = Harness::create("sr2-01").await;
    let posture = harness.posture("sr2-01").await;
    let plain = |label: &str, payload: &Value| {
        let hash = hex::encode(Sha256::digest(serde_json::to_vec(payload).expect("payload bytes")));
        let reference = format!("artifact://sr2-01/{label}/payload");
        let mut message = posture.message.clone();
        message.message_id = format!("sr2-01-message-{label}");
        message.idempotency_key = format!("sr2-01-message-{label}");
        message.replay_order_key = format!("sr2-01:{label}");
        message.crdt_update_ref = None;
        message.crdt_base_snapshot_ref = None;
        message.crdt_state_vector = None;
        message.crdt_proposal_ref = None;
        message.crdt_stale_base_ref = None;
        message.payload_ref = reference.clone();
        message.payload_sha256 = hash.clone();
        message.work_packet_id.get_or_insert_with(|| "WP-KERNEL-012".to_owned());
        message.micro_task_id.get_or_insert_with(|| "MT-172".to_owned());
        message.task_board_id.get_or_insert_with(|| "task-board://wp-kernel-012".to_owned());
        let binding: handshake_core::swarm_orchestration::model_lane::NewModelLaneContextBundleArtifactBinding = serde_json::from_value(json!({
            "artifact_binding_id": format!("sr2-01-payload-{label}"), "run_id": message.run_id,
            "trace_id": message.trace_id, "artifact_ref": reference, "artifact_sha256": hash, "content_hash": hash,
            "artifact_kind": "diagnostics_payload", "artifact_manifest_ref": format!("artifact-manifest://sr2-01/{label}"),
            "artifact_payload_ref": reference, "payload_json": payload,
            "event_ledger_stream_id": message.event_ledger_stream_id,
            "work_packet_id": message.work_packet_id, "micro_task_id": message.micro_task_id,
            "task_board_id": message.task_board_id, "owner_session": message.owner_session,
            "idempotency_key": format!("sr2-01-payload-{label}"), "created_at_utc": chrono::Utc::now().to_rfc3339(),
            "diagnostic_payload": {},
        })).expect("typed payload binding input");
        (message, binding)
    };

    // Production positive: the record user's GuardedMessage operation stores the message and its
    // payload binding atomically (2 authority rows, 2 ledger rows).
    let (first, first_binding) = plain("first", &json!({"message": "sr2-01 first payload"}));
    let ledger_before = harness.ledger_rows().await;
    let authority_before = harness.table_rows("model_lane_authority").await;
    let recorded = harness.workspace_create
        .run(harness.store.record_message_with_payload_binding(first.clone(), first_binding.clone())).await
        .expect("SR2-01 positive: message with its payload binding");
    assert_eq!(recorded.message_id, first.message_id);
    assert_eq!(harness.table_rows("model_lane_authority").await, authority_before + 2, "message + binding rows");
    assert_eq!(harness.ledger_rows().await, ledger_before + 2, "message + binding receipts");

    // A second message without a binding; raw binding attempts target it at the DB boundary.
    let (second, _) = plain("second", &json!({"message": "sr2-01 second payload"}));
    harness.workspace_create.run(harness.store.record_message(second.clone())).await
        .expect("plain message without binding");
    let template = project_one(&harness.storage, "model_lane_authority", &["record_json"],
        RowFilter::FieldEquals { field: harness.storage.test_inspector().table_selector("model_lane_authority").await
            .unwrap().field("aggregate_id").unwrap(), value: ScalarValue::String(first_binding.artifact_binding_id.clone()) })
        .await["record_json"].clone();
    let template: Value = serde_json::from_str(template.as_str().expect("binding record_json")).expect("binding record");
    let second_event = project_one(&harness.storage, "model_lane_authority", &["event_id"],
        RowFilter::FieldEquals { field: harness.storage.test_inspector().table_selector("model_lane_authority").await
            .unwrap().field("aggregate_id").unwrap(), value: ScalarValue::String(second.message_id.clone()) })
        .await["event_id"].as_str().expect("second message event").to_owned();
    let matching = [("run_id", json!(second.run_id)), ("trace_id", json!(second.trace_id)),
        ("artifact_ref", json!(second.payload_ref)), ("artifact_payload_ref", json!(second.payload_ref)),
        ("artifact_sha256", json!(second.payload_sha256)), ("content_hash", json!(second.payload_sha256))];
    let with = |extra: &[(&'static str, Value)]| {
        let mut edits = matching.to_vec();
        edits.extend(extra.iter().cloned());
        edits
    };
    let refused = |label: &'static str, bindings: Value, aggregate_id: String| {
        let harness = &harness;
        async move {
            let ledger = harness.ledger_rows().await;
            let authority = harness.table_rows("model_lane_authority").await;
            let result = binding_attempt(harness, bindings).await;
            assert!(result.is_err(), "SR2-01 {label}: a non-paired binding must be refused: {result:?}");
            eprintln!("SR2-01 {label} refused: {}", result.unwrap_err());
            assert_eq!(authority_rows_for(harness, &aggregate_id).await, 0, "SR2-01 {label}: no binding row");
            assert_eq!(harness.table_rows("model_lane_authority").await, authority, "SR2-01 {label}: no authority row");
            assert_eq!(harness.ledger_rows().await, ledger, "SR2-01 {label}: no kernel_event_ledger row");
        }
    };
    refused("standalone", binding_probe(&harness, &template, "sr2-01-standalone", Some("evt-model-lane-sr2-01-no-such-message"), &with(&[])),
        "sr2-01-standalone".into()).await;
    refused("foreign-run", binding_probe(&harness, &template, "sr2-01-foreign-run", Some(&second_event),
        &with(&[("run_id", json!(format!("{}-foreign", second.run_id)))])), "sr2-01-foreign-run".into()).await;
    refused("sha-mismatch", binding_probe(&harness, &template, "sr2-01-sha-mismatch", Some(&second_event),
        &with(&[("artifact_sha256", json!("0".repeat(64))), ("content_hash", json!("0".repeat(64)))])),
        "sr2-01-sha-mismatch".into()).await;

    // DB-boundary positive control: the exactly paired binding for the second message is admitted.
    let ledger = harness.ledger_rows().await;
    binding_attempt(&harness, binding_probe(&harness, &template, "sr2-01-paired", Some(&second_event), &with(&[])))
        .await.expect("SR2-01 positive control: the exact pair binding is admitted at the DB boundary");
    assert_eq!(authority_rows_for(&harness, "sr2-01-paired").await, 1);
    assert_eq!(harness.ledger_rows().await, ledger + 1);

    refused("second-binding", binding_probe(&harness, &template, "sr2-01-second", Some(&second_event), &with(&[])),
        "sr2-01-second".into()).await;
    harness.cleanup().await;
}
