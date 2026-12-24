//! WP-KERNEL-012 MT-033: real embedded-SurrealDB proof for the canonical
//! Atelier-intake-item -> Loom-block bridge consumed by native Canvas drops.
//!
//! The test drives the production Axum Atelier routes. It does not inject a
//! `loom_block_id` into a frontend fixture: it creates real authority rows,
//! publishes the relation through the production PUT endpoint, reloads the
//! real batch-items endpoint, and asserts that endpoint carries the identity.

mod atelier_surreal_support;

// WP-KERNEL-012 MT-109 / LM-RLS-002: the proof executes as an authenticated record user (persisted
// account session + live native-MCP channel binding) in an Owner-created workspace.
#[path = "account_session_support/mod.rs"]
mod account_session_support;

use std::sync::Arc;

use account_session_support::OwnerSession;
use async_trait::async_trait;
use atelier_surreal_support::AtelierSurrealHarness;
use handshake_core::atelier::intake::intake_event_family;
use handshake_core::atelier::NewMediaAsset;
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
use serde_json::{json, Value};
use uuid::Uuid;

/// `api::stage::capture_context` reads the native session binding through
/// `HANDSHAKE_STAGE_BINDING_FILE` (process-wide env); every test in this binary that installs
/// one holds this lock while it runs. It is the shared per-binary lock of
/// `account_session_support`.
use account_session_support::NATIVE_BINDING_ENV_LOCK;

/// A live `handshake-native:` session binding for THIS process, written through the product's
/// own `current_process_native_session_binding`, so `x-hsk-session-token` genuinely
/// authenticates on the routes guarded by `calling_actor` (MT-141 R15; the intake item and
/// Loom-link routes require an authenticated session per `api::stage::capture_context`).
struct NativeSessionBinding {
    token: String,
    binding_path: std::path::PathBuf,
    previous_binding_path: Option<std::ffi::OsString>,
}

impl NativeSessionBinding {
    fn install() -> Self {
        let token = format!("{:064x}", Uuid::new_v4().as_u128());
        let binding_path = std::env::temp_dir().join(format!(
            "atelier-loom-projection-session-binding-{}.json",
            Uuid::new_v4()
        ));
        std::fs::write(
            &binding_path,
            serde_json::to_vec(
                &handshake_core::api::stage::current_process_native_session_binding(&token),
            )
            .expect("serialize native session binding"),
        )
        .expect("write native session binding");
        let previous_binding_path = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &binding_path);
        handshake_core::api::stage::authenticate_native_session_token(Some(&token))
            .expect("current-process native session authenticates");
        Self {
            token,
            binding_path,
            previous_binding_path,
        }
    }
}

impl Drop for NativeSessionBinding {
    fn drop(&mut self) {
        if let Some(previous) = &self.previous_binding_path {
            std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", previous);
        } else {
            std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE");
        }
        let _ = std::fs::remove_file(&self.binding_path);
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
        _id: Uuid,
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

async fn app_state(harness: &AtelierSurrealHarness) -> AppState {
    let recorder = Arc::new(NoopRecorder);
    AppState {
        storage: harness.database.clone(),
        surreal: harness.storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client: Arc::new(NoopLlmClient {
            profile: ModelProfile::new("mt033-atelier-loom-test".to_string(), 4096),
        }),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    }
}

/// MT-154: the full product router (Atelier + Loom routes); every request carries the Owner's
/// account session, because every Atelier route is deny-by-default (AC-154-2).
async fn serve(state: AppState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        axum::serve(listener, handshake_core::api::routes(state))
            .await
            .expect("Atelier API server");
    });
    (format!("http://{addr}"), server)
}

/// A source-backed (asset) Loom block the Owner holds a `loom_block` grant on, created through the
/// real record-user Loom import route. MT-154 AC-154-4: the projection link authorizes read on the
/// exact target block, so a root-created block (no account grant) can no longer be linked.
async fn source_backed_block(
    http: &reqwest::Client,
    base: &str,
    workspace_id: &str,
    title: &str,
) -> String {
    use base64::Engine as _;
    let response = http
        .post(format!("{base}/workspaces/{workspace_id}/loom/import"))
        .json(&json!({
            "bytes_b64": base64::engine::general_purpose::STANDARD
                .encode(format!("MT-154 source for {title} {}", Uuid::new_v4())),
            "original_filename": format!("{title}.txt"),
            "mime": "text/plain",
        }))
        .send()
        .await
        .expect("import a source-backed Loom block as the Owner");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "Owner Loom import"
    );
    let imported: Value = response.json().await.expect("import response JSON");
    assert!(
        imported["asset_id"].is_string(),
        "imported block is asset-backed"
    );
    imported["block_id"]
        .as_str()
        .expect("import returns block_id")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_atelier_endpoint_returns_durable_canonical_loom_identity() {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let harness = AtelierSurrealHarness::create_with_production_schemas().await;
    let state = app_state(&harness).await;
    let store = harness.atelier.clone();
    // The Loom import writes the asset blob under the workspace root; keep it in a temp dir.
    let workspace_root = tempfile::tempdir().expect("Loom import workspace root");
    let previous_workspace_root = std::env::var_os("HANDSHAKE_WORKSPACE_ROOT");
    std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", workspace_root.path());
    // The lock is already held: the Owner is bound to THIS test's native binding, and the
    // workspace is created through the real `POST /workspaces` route as that Owner.
    let owner = OwnerSession::provision(&harness.storage, &binding.token)
        .await
        .named_as_in_the_app(&harness.storage)
        .await;
    let workspace_id = owner.create_workspace(&state).await;

    let (base, server) = serve(state).await;
    // MT-154 AC-154-2: every Atelier route requires the account session; the batch and every
    // row below are owned by this Owner's account (D-154-3).
    let http = owner.client();
    let batch_response = http
        .post(format!("{base}/atelier/intake/batches"))
        .json(&json!({
            "idempotency_key": format!("mt140-loom-projection-{}", Uuid::new_v4()),
            "source_label": "MT-140 canonical Loom projection",
            "mode": "manual",
            "profile_mode": "loose_profile"
        }))
        .send()
        .await
        .expect("create intake batch through product API");
    assert_eq!(batch_response.status(), reqwest::StatusCode::CREATED);
    let batch: Value = batch_response.json().await.expect("batch response JSON");
    let batch_id = Uuid::parse_str(
        batch["batch_id"]
            .as_str()
            .expect("batch response carries batch_id"),
    )
    .expect("batch_id is a UUID");
    let item_source = format!("source://mt140/{}/canonical.png", Uuid::new_v4());
    let item_url = format!("{base}/atelier/intake/batches/{batch_id}/items");
    let item_body = json!({
        "source_path": item_source,
        "file_name": "mt140-canonical.png",
        "byte_len": 33,
        "content_hash": null
    });
    let item_response = http
        .post(&item_url)
        .headers(owner.headers())
        .header("x-hsk-actor-id", "mt140-api-test")
        .json(&item_body)
        .send()
        .await
        .expect("create intake item through product API");
    assert_eq!(item_response.status(), reqwest::StatusCode::CREATED);
    let item: Value = item_response.json().await.expect("item response JSON");
    let item_id = Uuid::parse_str(
        item["item_id"]
            .as_str()
            .expect("item response carries item_id"),
    )
    .expect("item_id is a UUID");
    assert_eq!(item["lane"], "pending");
    assert_eq!(item["loom_block_id"], Value::Null);

    let replay = http
        .post(&item_url)
        .headers(owner.headers())
        .header("x-hsk-actor-id", "mt140-api-test-retry")
        .json(&item_body)
        .send()
        .await
        .expect("retry intake item creation");
    assert_eq!(replay.status(), reqwest::StatusCode::CREATED);
    let replay: Value = replay.json().await.expect("retry response JSON");
    assert_eq!(replay["item_id"], item_id.to_string());
    assert_eq!(
        store
            .count_events_for_aggregate(
                intake_event_family::INTAKE_ITEM_ADDED,
                "atelier_intake_item",
                &item_id.to_string(),
            )
            .await
            .expect("count item-added events"),
        1,
        "idempotent retry must not duplicate item-added evidence"
    );

    let unknown_batch = Uuid::new_v4();
    let missing = http
        .post(format!(
            "{base}/atelier/intake/batches/{unknown_batch}/items"
        ))
        .headers(owner.headers())
        .header("x-hsk-actor-id", "mt140-api-test")
        .json(&item_body)
        .send()
        .await
        .expect("unknown-batch request");
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    let no_actor = reqwest::Client::new()
        .post(&item_url)
        .json(&json!({
            "source_path": "source://mt140/no-actor.png",
            "file_name": "no-actor.png",
            "byte_len": 1,
            "content_hash": null
        }))
        .send()
        .await
        .expect("missing-actor request");
    // MT-141 R15 / MT-154 AC-154-2: an unauthenticated request is rejected before the body is
    // read or any table is touched, now with the constant protected-resource denial (403); the
    // proof intent (rejected, never created) is unchanged.
    assert_eq!(no_actor.status(), reqwest::StatusCode::FORBIDDEN);
    let no_actor: Value = no_actor.json().await.expect("constant denial body");
    assert_eq!(no_actor["error"], "HSK-403-PROTECTED-RESOURCE");

    let block_id = source_backed_block(&http, &base, &workspace_id, "MT-033 canonical block").await;
    let link_url = format!("{base}/atelier/intake/items/{}/loom-projection", item_id);
    let linked = http
        .put(&link_url)
        .headers(owner.headers())
        .header("x-hsk-actor-id", "mt033-api-test")
        .json(&json!({"loom_block_id": block_id}))
        .send()
        .await
        .expect("link request");
    assert_eq!(linked.status(), reqwest::StatusCode::OK);
    let linked_json: Value = linked.json().await.expect("link response JSON");
    assert_eq!(linked_json["item_id"], item_id.to_string());
    assert_eq!(linked_json["loom_block_id"], block_id);
    assert_eq!(linked_json["workspace_id"], workspace_id);

    let listed = http
        .get(format!("{base}/atelier/intake/batches/{}/items", batch_id))
        .send()
        .await
        .expect("list batch items");
    assert_eq!(listed.status(), reqwest::StatusCode::OK);
    let listed_json: Value = listed.json().await.expect("items response JSON");
    let listed_item = listed_json["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|row| row["item_id"] == item_id.to_string())
        .expect("linked item returned by real endpoint");
    assert_eq!(listed_item["loom_block_id"], block_id);

    let idempotent = http
        .put(&link_url)
        .headers(owner.headers())
        .header("x-hsk-actor-id", "mt033-api-test-retry")
        .json(&json!({"loom_block_id": block_id}))
        .send()
        .await
        .expect("idempotent link retry");
    assert_eq!(idempotent.status(), reqwest::StatusCode::OK);
    assert_eq!(
        store
            .count_events_for_aggregate(
                intake_event_family::INTAKE_ITEM_LOOM_PROJECTION_LINKED,
                "atelier_intake_item",
                &item_id.to_string(),
            )
            .await
            .expect("count relation events"),
        1,
        "an idempotent retry must not duplicate EventLedger evidence"
    );

    let different_block =
        source_backed_block(&http, &base, &workspace_id, "MT-033 conflicting block").await;
    let conflict = http
        .put(&link_url)
        .headers(owner.headers())
        .header("x-hsk-actor-id", "mt033-api-test")
        .json(&json!({"loom_block_id": different_block}))
        .send()
        .await
        .expect("conflicting relink request");
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);

    // MT-172: the owner deletes the workspace although the item is linked. The link goes, the item stays.
    let deleted = http
        .delete(format!("{base}/workspaces/{workspace_id}"))
        .headers(owner.headers())
        .send()
        .await
        .expect("delete the workspace with the linked item");
    let status = deleted.status();
    let body = deleted.text().await.unwrap_or_default();
    assert_eq!(status, reqwest::StatusCode::NO_CONTENT, "owner deletes the workspace: {body}");
    let after = http
        .get(format!("{base}/atelier/intake/batches/{batch_id}/items"))
        .send()
        .await
        .expect("list batch items after the delete");
    assert_eq!(after.status(), reqwest::StatusCode::OK);
    let after: Value = after.json().await.expect("items after the delete");
    let kept = after["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|row| row["item_id"] == item_id.to_string())
        .expect("the Atelier item stays");
    assert_eq!(kept["loom_block_id"], Value::Null, "the link is gone");

    server.abort();
    let _ = server.await;
    harness.shutdown().await;
    if let Some(previous) = previous_workspace_root {
        std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", previous);
    } else {
        std::env::remove_var("HANDSHAKE_WORKSPACE_ROOT");
    }
    drop(workspace_root);
}

/// MT-033: a picture larger than the 2 MiB JSON default of the router arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_picture_arrives_through_the_loom_import() {
    use base64::Engine as _;
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let harness = AtelierSurrealHarness::create_with_production_schemas().await;
    let state = app_state(&harness).await;
    let workspace_root = tempfile::tempdir().expect("Loom import workspace root");
    let previous_workspace_root = std::env::var_os("HANDSHAKE_WORKSPACE_ROOT");
    std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", workspace_root.path());
    let owner = OwnerSession::provision(&harness.storage, &binding.token)
        .await
        .named_as_in_the_app(&harness.storage)
        .await;
    let workspace_id = owner.create_workspace(&state).await;
    let (base, server) = serve(state).await;

    let picture: Vec<u8> = (0..5 * 1024 * 1024_u32).map(|i| (i % 251) as u8).collect();
    let response = owner
        .client()
        .post(format!("{base}/workspaces/{workspace_id}/loom/import"))
        .json(&json!({
            "bytes_b64": base64::engine::general_purpose::STANDARD.encode(&picture),
            "original_filename": "large.png",
            "mime": "image/png",
        }))
        .send()
        .await
        .expect("import a large picture");
    let status = response.status();
    let imported: Value = response.json().await.expect("import response JSON");
    assert_eq!(status, reqwest::StatusCode::OK, "large picture: {imported}");
    assert!(imported["asset_id"].is_string(), "{imported}");

    server.abort();
    let _ = server.await;
    harness.shutdown().await;
    if let Some(previous) = previous_workspace_root {
        std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", previous);
    } else {
        std::env::remove_var("HANDSHAKE_WORKSPACE_ROOT");
    }
    drop(workspace_root);
}

/// MT-033: an intake item whose file Atelier holds arrives by its id, with no path read; an item of
/// another account is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_picture_arrives_by_its_intake_item_and_another_account_is_refused() {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let harness = AtelierSurrealHarness::create_with_production_schemas().await;
    let state = app_state(&harness).await;
    let store = harness.atelier.clone();
    let workspace_root = tempfile::tempdir().expect("Loom import workspace root");
    let previous_workspace_root = std::env::var_os("HANDSHAKE_WORKSPACE_ROOT");
    std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", workspace_root.path());
    let owner = OwnerSession::provision(&harness.storage, &binding.token)
        .await
        .named_as_in_the_app(&harness.storage)
        .await;
    let workspace_id = owner.create_workspace(&state).await;
    let other = OwnerSession::provision(&harness.storage, &binding.token)
        .await
        .named_as_in_the_app(&harness.storage)
        .await;
    let other_workspace_id = other.create_workspace(&state).await;
    // The shape orphan recovery leaves behind: the file is a media asset, the item names it by
    // an artifact reference and its checksum.
    let artifact = atelier_surreal_support::write_native_media_artifact(
        format!("held picture {}", Uuid::new_v4()).as_bytes(),
    );
    handshake_core::api::atelier::with_account_session(&state, &owner.headers(), async {
        store
            .materialize_media_asset(&NewMediaAsset {
                content_hash: artifact.content_hash.clone(),
                mime: "image/png".to_owned(),
                byte_len: artifact.byte_len,
                source_provenance: Some("MT-033 held intake original".to_owned()),
                artifact_ref: artifact.artifact_ref.clone(),
            })
            .await
    })
    .await
    .expect("owner account session")
    .expect("materialize the held picture");
    let (base, server) = serve(state).await;
    let http = owner.client();

    let batch: Value = http
        .post(format!("{base}/atelier/intake/batches"))
        .json(&json!({
            "idempotency_key": format!("mt033-held-{}", Uuid::new_v4()),
            "source_label": "MT-033 held originals",
            "mode": "manual",
            "profile_mode": "loose_profile"
        }))
        .send()
        .await
        .expect("create intake batch")
        .json()
        .await
        .expect("batch JSON");
    let batch_id = batch["batch_id"].as_str().expect("batch_id");
    let item: Value = http
        .post(format!("{base}/atelier/intake/batches/{batch_id}/items"))
        .json(&json!({
            "source_path": artifact.artifact_ref,
            "file_name": "held.png",
            "byte_len": artifact.byte_len,
            "content_hash": format!("sha256:{}", artifact.content_hash)
        }))
        .send()
        .await
        .expect("create intake item")
        .json()
        .await
        .expect("item JSON");
    let item_id = item["item_id"].as_str().expect("item_id");
    let by_item = json!({ "intake_item_id": item_id });

    let response = http
        .post(format!("{base}/workspaces/{workspace_id}/loom/import"))
        .json(&by_item)
        .send()
        .await
        .expect("import by intake item");
    let status = response.status();
    let imported: Value = response.json().await.expect("import response JSON");
    assert_eq!(status, reqwest::StatusCode::OK, "held picture: {imported}");
    assert_eq!(imported["content_hash"], artifact.content_hash, "{imported}");

    // Another account cannot read the item, even into its own workspace.
    let refused = other
        .client()
        .post(format!("{base}/workspaces/{other_workspace_id}/loom/import"))
        .json(&by_item)
        .send()
        .await
        .expect("foreign import by item");
    assert_eq!(refused.status(), reqwest::StatusCode::NOT_FOUND);
    let refused = other
        .client()
        .post(format!("{base}/workspaces/{workspace_id}/loom/import"))
        .json(&by_item)
        .send()
        .await
        .expect("foreign import into the owner's workspace");
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    server.abort();
    let _ = server.await;
    harness.shutdown().await;
    if let Some(previous) = previous_workspace_root {
        std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", previous);
    } else {
        std::env::remove_var("HANDSHAKE_WORKSPACE_ROOT");
    }
    drop(workspace_root);
}
