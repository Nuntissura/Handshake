//! WP-KERNEL-005 atelier Stealth Reference Window: embedded SurrealDB round-trip
//! proofs for the stealth_window submodule (MT-205). Run with a live
//! Run with the focused handshake_core test target when validation is enabled.
//!
//! No mocks: each test connects the actual `AtelierStore` to an isolated
//! embedded database,
//! ensures the schema, exercises the stealth-window registry with REAL data,
//! and asserts the load-bearing invariants: idempotent window create on
//! (owner_actor, title), append-only seq monotonicity + UNIQUE(window, seq),
//! two-phase reorder permutation guard, idempotent capture receipt on
//! (window, manifest_id), governed-resolver LAW rejection, redaction assertion,
//! soft-close audit retention, and EventLedger emission via count_events.
//! Tables persist between runs, so all titles / resolvers / manifest ids are
//! made unique per run via `Uuid::new_v4()` to avoid cross-run collisions. Only
//! `handshake_core` + `tokio` + `uuid` (+ serde_json + std) are used for
//! behavioral proofs; application-bound UUID v7 ids are checked through the
//! typed store and embedded schema inspector.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use handshake_core::api::atelier as atelier_api;
use handshake_core::atelier::search::search_event_family;
use handshake_core::atelier::stealth_window::stealth_ref_event_family::{
    STEALTH_REF_ADDED, STEALTH_REF_CAPTURED, STEALTH_REF_REMOVED, STEALTH_REF_REORDERED,
    STEALTH_REF_WINDOW_CLOSED, STEALTH_REF_WINDOW_CREATED,
};
use handshake_core::atelier::stealth_window::{
    ContentRefKind, NewContentRef, NewStealthWindow, QuietFlags, StealthRefStatus, VisibilityFlag,
};
use handshake_core::atelier::{
    AtelierStore, MediaSidecarRelationKind, NewCharacter, NewMediaAsset, NewMediaSidecarRelation,
    NewSheetVersion,
};
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::diagnostics::{DiagFilter, Diagnostic, DiagnosticsStore, ProblemGroup};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::llm::{
    CompletionRequest, CompletionResponse, LlmClient, LlmError, ModelProfile, TokenUsage,
};
use handshake_core::storage::surreal::{RowFilter, SurrealStorage};
use handshake_core::storage::Database;
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use uuid::Uuid;

mod atelier_surreal_support;

// WP-KERNEL-012 MT-109 / LM-RLS-002: the Atelier route proofs run as an authenticated record user
// (persisted account session bound to the live native-MCP channel binding installed below).
#[path = "account_session_support/mod.rs"]
mod account_session_support;

use account_session_support::{AccountFixture, OwnerSession};

// `HANDSHAKE_STAGE_BINDING_FILE` is process-global; every test in this binary that installs a
// binding holds the shared per-binary lock of `account_session_support`.
use account_session_support::NATIVE_BINDING_ENV_LOCK;

const SIDECAR_VISIBILITY_HEALTH_LOCK_ID: i64 = 5_023_022;

struct NativeSessionBinding {
    token: String,
    binding_path: PathBuf,
    previous_binding_path: Option<std::ffi::OsString>,
}

impl NativeSessionBinding {
    fn install() -> Self {
        let token = format!("{:064x}", Uuid::new_v4().as_u128());
        let binding_path = std::env::temp_dir().join(format!(
            "atelier-native-session-binding-{}.json",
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

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root resolves from handshake_core manifest")
}

async fn connected_store() -> atelier_surreal_support::ConnectedAtelier {
    let harness = atelier_surreal_support::AtelierSurrealHarness::create().await;
    let store = harness.atelier.clone();
    atelier_surreal_support::ConnectedAtelier { store, harness }
}

async fn embedded_row_count(storage: &SurrealStorage, table_name: &str) -> i64 {
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector(table_name)
        .await
        .expect("inspect embedded table");
    inspector
        .row_count(&table, RowFilter::All)
        .await
        .expect("count embedded rows") as i64
}

async fn fresh_api_media_asset(store: &AtelierStore, label: &str) -> Uuid {
    let artifact = atelier_surreal_support::write_native_media_artifact(label.as_bytes());
    store
        .materialize_media_asset(&NewMediaAsset {
            content_hash: artifact.content_hash,
            mime: "image/png".to_string(),
            byte_len: artifact.byte_len,
            source_provenance: Some(format!("atelier-api-{label}")),
            artifact_ref: artifact.artifact_ref,
        })
        .await
        .expect("materialize API test media asset")
        .asset_id
}

async fn sidecar_visibility_constraints(_store: &AtelierStore) -> Vec<(String, String)> {
    vec![
        (
            "embedded_hidden_from_gallery".to_string(),
            "hidden_from_gallery = TRUE".to_string(),
        ),
        (
            "embedded_searchable_by_relation".to_string(),
            "searchable_by_relation = TRUE".to_string(),
        ),
    ]
}

async fn drop_sidecar_visibility_constraints(
    store: &AtelierStore,
    constraints: &[(String, String)],
) {
    let _ = (store, constraints);
}

async fn restore_sidecar_visibility_constraints(
    store: &AtelierStore,
    constraints: &[(String, String)],
    sidecar_id: Uuid,
) {
    let _ = (store, constraints, sidecar_id);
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

impl NoopLlmClient {
    fn new() -> Self {
        Self {
            profile: ModelProfile::new("atelier-api-test".to_string(), 4096),
        }
    }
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

async fn test_app_state_embedded() -> Option<AppState> {
    let harness = atelier_surreal_support::AtelierSurrealHarness::create().await;

    let recorder = Arc::new(NoopRecorder);
    Some(AppState {
        storage: harness.database.clone(),
        surreal: harness.storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client: Arc::new(NoopLlmClient::new()),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    })
}

async fn start_atelier_api_server(
    state: AppState,
) -> Result<(String, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = atelier_api::routes(state);
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("atelier api server");
    });
    Ok((format!("http://{addr}"), server))
}

/// MT-154 (D-154-3): Atelier rows are account-owned ProtectedResources, so a route proof seeds the
/// rows its Owner reads through the routes as that Owner's record user (a root-seeded row has no
/// owning account and is invisible to every account session).
async fn as_owner<T>(
    state: &AppState,
    owner: &OwnerSession,
    operation: impl std::future::Future<Output = T>,
) -> T {
    atelier_api::with_account_session(state, &owner.headers(), operation)
        .await
        .expect("the Owner's account session seeds Atelier rows")
}

/// Build a run-unique `NewStealthWindow` with default (all-ON) quiet flags and
/// the non-intrusive off-screen-only visibility.
fn fresh_window_input() -> NewStealthWindow {
    NewStealthWindow {
        owner_actor: format!("operator-{}", Uuid::new_v4()),
        title: format!("stealth-window-{}", Uuid::new_v4()),
        visibility: VisibilityFlag::OffScreenOnly,
        quiet: QuietFlags::default(),
        layout: None,
    }
}

/// A run-unique governed resolver id (never a localhost / network / file
/// authority, never a machine-local path), accepted by `validate_resolver`.
fn governed_resolver() -> String {
    format!("artifact-manifest-{}", Uuid::new_v4())
}

fn assert_uuid_v7(id: Uuid, label: &str) {
    assert_eq!(id.get_version_num(), 7, "{label} must be UUID v7");
}

#[test]
fn stealth_ref_tauri_commands_are_registered_and_embedded_backed() {
    let repo = repo_root();
    let stealth_ref_rs =
        std::fs::read_to_string(repo.join("app/src-tauri/src/commands/stealth_ref.rs"))
            .expect("read stealth_ref Tauri command source");
    let lib_rs = std::fs::read_to_string(repo.join("app/src-tauri/src/lib.rs"))
        .expect("read Tauri lib source");

    for command in [
        "kernel_stealth_ref_list_windows",
        "kernel_stealth_ref_list_refs",
        "kernel_stealth_ref_resolve_ref",
    ] {
        assert!(
            stealth_ref_rs.contains(&format!("pub async fn {command}")),
            "missing Tauri command function {command}"
        );
        assert!(
            lib_rs.contains(&format!("commands::stealth_ref::{command}")),
            "missing invoke_handler registration for {command}"
        );
    }

    assert!(lib_rs.contains("pub mod stealth_ref"));
    assert!(lib_rs.contains("init_control_plane_storage"));
    assert!(lib_rs.contains("AtelierStore::with_event_ledger"));
    assert!(lib_rs.contains("StealthRefIpcState::with_store(atelier_store)"));
    assert!(stealth_ref_rs.contains("list_stealth_windows"));
    assert!(stealth_ref_rs.contains("list_stealth_refs"));
    assert!(stealth_ref_rs.contains("resolve_stealth_ref"));
    assert!(!stealth_ref_rs.contains("InMemory"));
}

#[tokio::test]
async fn stealth_window_api_list_is_scoped_to_calling_actor(
) -> Result<(), Box<dyn std::error::Error>> {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let store = AtelierStore::new(state.surreal.clone());
    // The lock is already held: the Owner is bound to THIS test's native binding.
    let owner = OwnerSession::provision(&state.surreal, &binding.token).await;

    let mut caller_input = fresh_window_input();
    // MT-109 C2: the route attributes the account principal, not the Stage-binding actor.
    caller_input.owner_actor.clone_from(&owner.actor_id);
    let caller_actor = caller_input.owner_actor.clone();
    let foreign_input = fresh_window_input();
    let foreign_actor = foreign_input.owner_actor.clone();

    let caller_window = as_owner(&state, &owner, store.create_stealth_window(&caller_input))
        .await
        .expect("create caller window");
    let foreign_window = store
        .create_stealth_window(&foreign_input)
        .await
        .expect("create foreign window");

    let (base_url, server) = start_atelier_api_server(state).await?;
    let response = owner
        .client()
        .get(format!("{base_url}/atelier/stealth/windows"))
        .header("x-hsk-actor-id", "forged-caller")
        .send()
        .await?;

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let rows: Vec<serde_json::Value> = response.json().await?;
    server.abort();

    let visible_ids: Vec<String> = rows
        .iter()
        .filter_map(|row| row.get("window_ref_id").and_then(serde_json::Value::as_str))
        .map(ToOwned::to_owned)
        .collect();

    assert!(
        visible_ids.contains(&caller_window.window_ref_id.to_string()),
        "caller must see its own stealth window"
    );
    assert!(
        !visible_ids.contains(&foreign_window.window_ref_id.to_string()),
        "stealth list route must not expose windows owned by another actor"
    );
    assert!(
        rows.iter().all(|row| {
            row.get("owner_actor").and_then(serde_json::Value::as_str) == Some(&caller_actor)
        }),
        "every listed stealth window must be scoped to the calling actor {caller_actor}; foreign actor was {foreign_actor}"
    );

    Ok(())
}

#[tokio::test]
async fn atelier_filesystem_health_api_records_read_only_check(
) -> Result<(), Box<dyn std::error::Error>> {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let store = AtelierStore::new(state.surreal.clone());
    let owner = OwnerSession::provision(&state.surreal, &binding.token).await;
    let parent = as_owner(
        &state,
        &owner,
        fresh_api_media_asset(&store, "health-parent"),
    )
    .await;
    let sidecar = as_owner(
        &state,
        &owner,
        fresh_api_media_asset(&store, "health-sidecar"),
    )
    .await;
    let sidecar_relation = as_owner(
        &state,
        &owner,
        store.record_media_sidecar_relation(&NewMediaSidecarRelation {
            parent_asset_id: parent,
            sidecar_asset_id: sidecar,
            relation_kind: MediaSidecarRelationKind::OpenPoseJson,
            created_by: "operator-health".to_string(),
        }),
    )
    .await
    .expect("record sidecar relation for API health drift proof");
    let (base_url, server) = start_atelier_api_server(state).await?;
    let client = owner.client();

    let check_response_result = client
        .post(format!("{base_url}/atelier/filesystem-health/checks"))
        .header("x-hsk-actor-id", "operator-health")
        .json(&serde_json::json!({ "scope_label": "api-health" }))
        .send()
        .await;
    let check_response = check_response_result?;
    assert_eq!(check_response.status(), reqwest::StatusCode::CREATED);
    let report: serde_json::Value = check_response.json().await?;
    let check_id = report
        .get("check")
        .and_then(|check| check.get("check_id"))
        .and_then(serde_json::Value::as_str)
        .expect("health response includes check_id")
        .to_string();
    assert_eq!(
        report
            .get("check")
            .and_then(|check| check.get("requested_by")),
        // MT-109 C2: the authenticated principal is the account actor, not the Stage binding.
        Some(&serde_json::json!(&owner.actor_id)),
        "health check route must attribute the authenticated account-session principal"
    );
    assert_eq!(
        report
            .get("check")
            .and_then(|check| check.get("summary"))
            .and_then(|summary| summary.get("auto_resync")),
        Some(&serde_json::json!(false)),
        "health route must not auto-resync"
    );
    assert_eq!(
        report
            .get("check")
            .and_then(|check| check.get("summary"))
            .and_then(|summary| summary.get("auto_delete")),
        Some(&serde_json::json!(false)),
        "health route must not auto-delete"
    );
    let report_findings = report
        .get("findings")
        .and_then(serde_json::Value::as_array)
        .expect("health response includes findings");
    assert!(
        report_findings.iter().all(|finding| {
            finding.get("finding_kind") != Some(&serde_json::json!("sidecar_visibility_anomaly"))
        }),
        "embedded schema keeps valid sidecar visibility flags free of anomalies"
    );
    assert_eq!(
        report
            .get("check")
            .and_then(|check| check.get("summary"))
            .and_then(|summary| summary.get("sidecar_visibility_anomalies_count")),
        Some(&serde_json::json!(0)),
        "health route summary must report no anomaly for a valid sidecar"
    );

    let findings_response = client
        .get(format!(
            "{base_url}/atelier/filesystem-health/checks/{check_id}/findings"
        ))
        .send()
        .await?;
    assert_eq!(findings_response.status(), reqwest::StatusCode::OK);
    let findings: serde_json::Value = findings_response.json().await?;
    assert!(
        findings.is_array(),
        "health findings route must return a list even when no issues are present"
    );
    assert!(
        findings
            .as_array()
            .expect("findings list response is an array")
            .iter()
            .all(|finding| finding.get("finding_kind")
                != Some(&serde_json::json!("sidecar_visibility_anomaly"))),
        "health findings list route must preserve the valid sidecar matrix"
    );
    server.abort();

    Ok(())
}

#[tokio::test]
async fn atelier_deletion_controls_api_preview_archive_and_restore(
) -> Result<(), Box<dyn std::error::Error>> {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let store = AtelierStore::new(state.surreal.clone());
    let owner = OwnerSession::provision(&state.surreal, &binding.token).await;
    let character = as_owner(
        &state,
        &owner,
        store.create_character(&NewCharacter {
            public_id: format!("api-delete-{}", Uuid::new_v4()),
            display_name: "API Delete Subject".to_string(),
        }),
    )
    .await
    .expect("create API deletion character");
    let sheet = as_owner(
        &state,
        &owner,
        store.append_sheet_version(&NewSheetVersion {
            character_internal_id: character.internal_id,
            raw_text: "API delete sheet".to_string(),
            author: "api-delete-test".to_string(),
            tool: Some("api-delete-test".to_string()),
        }),
    )
    .await
    .expect("append API deletion sheet");
    let asset_id = as_owner(
        &state,
        &owner,
        fresh_api_media_asset(&store, "deletion-controls"),
    )
    .await;
    let targets = serde_json::json!([
        { "target_type": "media_asset", "target_id": asset_id },
        { "target_type": "sheet_version", "target_id": sheet.version_id },
    ]);
    let (base_url, server) = start_atelier_api_server(state).await?;
    let client = owner.client();

    let preview_response = client
        .post(format!("{base_url}/atelier/deletion/impact-preview"))
        .header("x-hsk-actor-id", "operator-delete")
        .json(&serde_json::json!({
            "targets": targets,
            "reason": "api preview",
        }))
        .send()
        .await?;
    assert_eq!(preview_response.status(), reqwest::StatusCode::OK);
    let preview: serde_json::Value = preview_response.json().await?;
    // MT-109 C2: the authenticated principal is the account actor, not the Stage binding.
    assert_eq!(preview["requested_by"], owner.actor_id);
    assert_eq!(preview["target_count"], 2);
    assert_eq!(preview["would_archive_count"], 2);
    assert_eq!(preview["already_archived_count"], 0);
    assert!(
        !store
            .is_media_asset_trashed(asset_id)
            .await
            .expect("media marker after API preview"),
        "API preview must not archive media"
    );
    assert!(
        !store
            .is_sheet_version_trashed(sheet.version_id)
            .await
            .expect("sheet marker after API preview"),
        "API preview must not archive sheet versions"
    );

    let archive_response = client
        .post(format!("{base_url}/atelier/deletion/archive"))
        .header("x-hsk-actor-id", "operator-delete")
        .json(&serde_json::json!({
            "targets": preview["targets"],
            "reason": "api archive",
        }))
        .send()
        .await?;
    assert_eq!(archive_response.status(), reqwest::StatusCode::CREATED);
    let archive: serde_json::Value = archive_response.json().await?;
    assert_eq!(archive["operation"], "archive_deletion_targets");
    assert_eq!(archive["target_count"], 2);
    assert!(store
        .is_media_asset_trashed(asset_id)
        .await
        .expect("media marker after API archive"));
    assert!(store
        .is_sheet_version_trashed(sheet.version_id)
        .await
        .expect("sheet marker after API archive"));

    let restore_response = client
        .post(format!("{base_url}/atelier/deletion/restore"))
        .header("x-hsk-actor-id", "operator-delete")
        .json(&serde_json::json!({
            "targets": preview["targets"],
            "reason": "api restore",
        }))
        .send()
        .await?;
    assert_eq!(restore_response.status(), reqwest::StatusCode::CREATED);
    let restore: serde_json::Value = restore_response.json().await?;
    assert_eq!(restore["operation"], "restore_deletion_targets");
    assert_eq!(restore["target_count"], 2);
    assert!(!store
        .is_media_asset_trashed(asset_id)
        .await
        .expect("media marker after API restore"));
    assert!(!store
        .is_sheet_version_trashed(sheet.version_id)
        .await
        .expect("sheet marker after API restore"));
    server.abort();

    Ok(())
}

/// Two people import the same picture: each gets an own asset and cannot open the other's.
#[tokio::test]
async fn mt171_the_same_picture_of_two_accounts_stays_two_private_assets(
) -> Result<(), Box<dyn std::error::Error>> {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let people = [
        OwnerSession::provision(&state.surreal, &binding.token).await,
        OwnerSession::provision(&state.surreal, &binding.token).await,
    ];
    let (base_url, server) = start_atelier_api_server(state).await?;
    let picture = format!("mt-171 shared picture {}", Uuid::new_v4());

    let mut assets = Vec::new();
    for person in &people {
        let artifact = atelier_surreal_support::write_native_media_artifact(picture.as_bytes());
        let response = person
            .client()
            .post(format!("{base_url}/atelier/image-import/clipboard"))
            .json(&serde_json::json!({
                "idempotency_key": format!("mt171-shared-{}", Uuid::new_v4()),
                "mime": "image/png",
                "content_hash": artifact.content_hash,
                "byte_len": artifact.byte_len,
                "artifact_ref": artifact.artifact_ref,
                "source_application": "system-clipboard",
            }))
            .send()
            .await?;
        let status = response.status();
        let body: serde_json::Value = response.json().await?;
        assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
        assets.push(body["asset_id"].as_str().expect("asset id").to_owned());
    }
    assert_ne!(assets[0], assets[1]);

    for (person, own, foreign) in [
        (&people[0], &assets[0], &assets[1]),
        (&people[1], &assets[1], &assets[0]),
    ] {
        let open = |asset: &str| {
            person
                .client()
                .get(format!("{base_url}/atelier/media-assets/{asset}/bytes"))
                .send()
        };
        let own = open(own).await?;
        assert_eq!(own.status(), reqwest::StatusCode::OK);
        assert_eq!(own.bytes().await?.as_ref(), picture.as_bytes());
        assert_eq!(
            open(foreign).await?.status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }
    server.abort();
    Ok(())
}

#[tokio::test]
async fn atelier_image_import_api_records_clipboard_and_url_imports(
) -> Result<(), Box<dyn std::error::Error>> {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let store = AtelierStore::new(state.surreal.clone());
    let owner = OwnerSession::provision(&state.surreal, &binding.token).await;
    let count_storage = state.surreal.clone();
    let artifact = atelier_surreal_support::write_native_media_artifact(b"mt-025 api clipboard");
    let url_source = format!(
        "https://example.com/api-import/{}.png?token=api-secret#fragment",
        Uuid::new_v4()
    );
    let (base_url, server) = start_atelier_api_server(state).await?;
    let client = owner.client();

    let clipboard_response = client
        .post(format!("{base_url}/atelier/image-import/clipboard"))
        .header("x-hsk-actor-id", "operator-import-api")
        .json(&serde_json::json!({
            "idempotency_key": format!("api-clipboard-import-{}", Uuid::new_v4()),
            "mime": "image/png",
            "content_hash": artifact.content_hash,
            "byte_len": artifact.byte_len,
            "artifact_ref": artifact.artifact_ref,
            "source_application": "system-clipboard",
        }))
        .send()
        .await?;
    assert_eq!(clipboard_response.status(), reqwest::StatusCode::CREATED);
    let clipboard: serde_json::Value = clipboard_response.json().await?;
    assert_eq!(clipboard["source_kind"], "clipboard");
    assert_eq!(clipboard["status"], "materialized");
    // MT-109 C2: the authenticated principal is the account actor, not the Stage binding.
    assert_eq!(clipboard["requested_by"], owner.actor_id);
    assert!(
        clipboard
            .get("asset_id")
            .and_then(serde_json::Value::as_str)
            .is_some(),
        "clipboard API response must expose the materialized media asset id"
    );

    let before_url_rows = embedded_row_count(&count_storage, "atelier_image_import_request").await;
    let url_response = client
        .post(format!("{base_url}/atelier/image-import/url"))
        .header("x-hsk-actor-id", "operator-import-api")
        .json(&serde_json::json!({
            "idempotency_key": format!("api-url-import-{}", Uuid::new_v4()),
            "source_url": url_source,
            "expected_mime": "image/png",
            "source_label": "api url import",
            "capability_profile_id": "MediaDownloader",
            "capability_grant_ref": format!(
                "capgrant://media_downloader/MediaDownloader/evidence-{}",
                Uuid::new_v4()
            ),
        }))
        .send()
        .await?;
    assert_eq!(url_response.status(), reqwest::StatusCode::CREATED);
    let url_record: serde_json::Value = url_response.json().await?;
    assert_eq!(url_record["source_kind"], "url");
    assert_eq!(url_record["status"], "queued");
    // MT-109 C2: the authenticated principal is the account actor, not the Stage binding.
    assert_eq!(url_record["requested_by"], owner.actor_id);
    assert_eq!(url_record["asset_id"], serde_json::Value::Null);
    assert!(
        url_record["source_url_hash"]
            .as_str()
            .is_some_and(|value| value.starts_with("sha256:")),
        "URL API response must expose hashed source provenance"
    );
    let url_response_json = url_record.to_string();
    assert!(
        !url_response_json.contains("api-secret")
            && !url_response_json.contains("fragment")
            && !url_response_json.contains(url_source.as_str()),
        "URL API response must not leak query secrets, fragments, or raw source URLs"
    );

    let rejected_response = client
        .post(format!("{base_url}/atelier/image-import/url"))
        .header("x-hsk-actor-id", "operator-import-api")
        .json(&serde_json::json!({
            "idempotency_key": format!("api-url-import-blocked-{}", Uuid::new_v4()),
            "source_url": "http://127.0.0.1/private.png",
            "expected_mime": "image/png",
            "source_label": null,
            "capability_profile_id": "MediaDownloader",
            "capability_grant_ref": format!(
                "capgrant://media_downloader/MediaDownloader/evidence-{}",
                Uuid::new_v4()
            ),
        }))
        .send()
        .await?;
    assert_eq!(rejected_response.status(), reqwest::StatusCode::BAD_REQUEST);
    let after_url_rows = embedded_row_count(&count_storage, "atelier_image_import_request").await;
    assert_eq!(
        after_url_rows,
        before_url_rows + 1,
        "only the accepted URL import should persist; blocked localhost must not create a row"
    );
    server.abort();

    Ok(())
}

#[tokio::test]
async fn atelier_image_import_api_rejects_caller_supplied_artifact_workspace_root(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let store = AtelierStore::new(state.surreal.clone());
    let count_storage = state.surreal.clone();
    let hostile_workspace =
        tempfile::tempdir().expect("create hostile caller-controlled ArtifactStore root");
    let artifact = atelier_surreal_support::write_native_media_artifact_in_workspace(
        hostile_workspace.path(),
        b"mt-016 hostile workspace root",
    );
    let assets_before = embedded_row_count(&count_storage, "atelier_media_asset").await;
    let imports_before = embedded_row_count(&count_storage, "atelier_image_import_request").await;

    let (base_url, server) = start_atelier_api_server(state).await?;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base_url}/atelier/image-import/clipboard"))
        .header("x-hsk-actor-id", "operator-import-api")
        .json(&serde_json::json!({
            "idempotency_key": format!("api-hostile-root-import-{}", Uuid::new_v4()),
            "mime": "image/png",
            "content_hash": artifact.content_hash,
            "byte_len": artifact.byte_len,
            "artifact_ref": artifact.artifact_ref,
            "artifact_workspace_root": artifact.workspace_root.to_string_lossy(),
            "source_application": "system-clipboard",
        }))
        .send()
        .await?;
    server.abort();

    assert_ne!(
        response.status(),
        reqwest::StatusCode::CREATED,
        "clipboard import must not follow caller-supplied ArtifactStore workspace roots"
    );
    assert_eq!(
        assets_before,
        embedded_row_count(&count_storage, "atelier_media_asset").await,
        "rejected hostile ArtifactStore root must not create a media asset"
    );
    assert_eq!(
        imports_before,
        embedded_row_count(&count_storage, "atelier_image_import_request").await,
        "rejected hostile ArtifactStore root must not create an image import row"
    );

    Ok(())
}

#[tokio::test]
async fn atelier_ai_tag_suggestion_api_exposes_review_lifecycle(
) -> Result<(), Box<dyn std::error::Error>> {
    let _binding_guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeSessionBinding::install();
    let _ = tracing_subscriber::fmt()
        .with_env_filter("off,handshake_core::atelier=error")
        .with_test_writer()
        .try_init();
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let store = AtelierStore::new(state.surreal.clone());
    let owner = OwnerSession::provision(&state.surreal, &binding.token).await;
    let count_storage = state.surreal.clone();
    let character = as_owner(
        &state,
        &owner,
        store.create_character(&NewCharacter {
            public_id: format!("api-ai-suggest-{}", Uuid::new_v4()),
            display_name: "API AI Suggestion Subject".to_string(),
        }),
    )
    .await
    .expect("create character for API AI tag suggestion");

    let (base_url, server) = start_atelier_api_server(state).await?;
    let client = owner.client();
    let record_response = client
        .post(format!("{base_url}/atelier/ai-tag-suggestions"))
        .json(&serde_json::json!({
            "character_internal_id": character.internal_id,
            "asset_id": null,
            "tag_text": "  Cinematic Lighting  ",
            "confidence": 0.91,
            "model_receipt_ref": format!("receipt://atelier/model/{}", Uuid::new_v4()),
            "tool_receipt_ref": format!("receipt://atelier/tool/{}", Uuid::new_v4()),
            "suggested_by": "api-model-worker",
        }))
        .send()
        .await?;

    let record_status = record_response.status();
    let record_body = record_response.text().await?;
    assert_eq!(record_status, reqwest::StatusCode::CREATED, "{record_body}");
    let recorded: serde_json::Value = serde_json::from_str(&record_body)?;
    let suggestion_id = recorded
        .get("suggestion_id")
        .and_then(serde_json::Value::as_str)
        .expect("record response includes suggestion_id")
        .to_string();
    assert_eq!(recorded.get("status"), Some(&serde_json::json!("proposed")));
    assert_eq!(
        recorded.get("tag_text"),
        Some(&serde_json::json!("cinematic lighting")),
        "route must expose normalized proposal text without applying it"
    );

    let listed: Vec<serde_json::Value> = client
        .get(format!(
            "{base_url}/atelier/ai-tag-suggestions/characters/{}",
            character.internal_id
        ))
        .send()
        .await?
        .json()
        .await?;
    assert!(
        listed.iter().any(|row| {
            row.get("suggestion_id").and_then(serde_json::Value::as_str)
                == Some(suggestion_id.as_str())
        }),
        "list route must expose recorded proposals by character"
    );

    let accept_response = client
        .post(format!(
            "{base_url}/atelier/ai-tag-suggestions/{suggestion_id}/accept"
        ))
        .header("x-hsk-actor-id", "operator-api-reviewer")
        .json(&serde_json::json!({ "reason": "matches image" }))
        .send()
        .await?;
    assert_eq!(accept_response.status(), reqwest::StatusCode::OK);
    let accepted: serde_json::Value = accept_response.json().await?;
    assert_eq!(accepted.get("status"), Some(&serde_json::json!("accepted")));
    assert_eq!(
        accepted.get("decided_by"),
        // MT-109 C2: the authenticated principal is the account actor, not the Stage binding.
        Some(&serde_json::json!(&owner.actor_id)),
        "decision route must attribute the authenticated account-session principal"
    );

    let reject_record_response = client
        .post(format!("{base_url}/atelier/ai-tag-suggestions"))
        .json(&serde_json::json!({
            "character_internal_id": character.internal_id,
            "asset_id": null,
            "tag_text": "  Reject Candidate  ",
            "confidence": 0.42,
            "model_receipt_ref": format!("receipt://atelier/model/{}", Uuid::new_v4()),
            "tool_receipt_ref": format!("receipt://atelier/tool/{}", Uuid::new_v4()),
            "suggested_by": "api-model-worker",
        }))
        .send()
        .await?;
    assert_eq!(
        reject_record_response.status(),
        reqwest::StatusCode::CREATED
    );
    let reject_recorded: serde_json::Value = reject_record_response.json().await?;
    let reject_suggestion_id = reject_recorded
        .get("suggestion_id")
        .and_then(serde_json::Value::as_str)
        .expect("reject record response includes suggestion_id")
        .to_string();
    let reject_response = client
        .post(format!(
            "{base_url}/atelier/ai-tag-suggestions/{reject_suggestion_id}/reject"
        ))
        .header("x-hsk-actor-id", "operator-api-rejecter")
        .json(&serde_json::json!({ "reason": "does not match image" }))
        .send()
        .await?;
    assert_eq!(reject_response.status(), reqwest::StatusCode::OK);
    let rejected: serde_json::Value = reject_response.json().await?;
    assert_eq!(rejected.get("status"), Some(&serde_json::json!("rejected")));
    assert_eq!(
        rejected.get("decided_by"),
        // MT-109 C2: the authenticated principal is the account actor, not the Stage binding.
        Some(&serde_json::json!(&owner.actor_id)),
        "reject route must attribute the authenticated account-session principal"
    );

    let apply_response = client
        .post(format!(
            "{base_url}/atelier/ai-tag-suggestions/{suggestion_id}/apply"
        ))
        .header("x-hsk-actor-id", "operator-api-reviewer")
        .send()
        .await?;
    assert_eq!(apply_response.status(), reqwest::StatusCode::OK);
    let applied: serde_json::Value = apply_response.json().await?;
    server.abort();

    assert_eq!(applied.get("status"), Some(&serde_json::json!("applied")));
    assert!(
        applied
            .get("applied_tag_id")
            .and_then(serde_json::Value::as_str)
            .is_some(),
        "apply route must promote accepted proposal into reviewed manual tag surface"
    );

    Ok(())
}

#[tokio::test]
async fn atelier_ai_tag_suggestion_api_rejects_non_receipt_refs(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(state) = test_app_state_embedded().await else {
        return Ok(());
    };
    let account = AccountFixture::install(&state.surreal).await;
    let store = AtelierStore::new(state.surreal.clone());
    let count_storage = state.surreal.clone();
    let character = store
        .create_character(&NewCharacter {
            public_id: format!("api-ai-receipt-{}", Uuid::new_v4()),
            display_name: "API AI Receipt Subject".to_string(),
        })
        .await
        .expect("create character for API AI receipt validation");
    let before_rows = embedded_row_count(&count_storage, "atelier_ai_tag_suggestion").await;
    let before_events = store
        .count_events(search_event_family::AI_TAG_SUGGESTION_RECORDED)
        .await
        .expect("count AI suggestion events before invalid API receipt refs");

    let (base_url, server) = start_atelier_api_server(state).await?;
    let client = account.client();

    let invalid_model = client
        .post(format!("{base_url}/atelier/ai-tag-suggestions"))
        .json(&serde_json::json!({
            "character_internal_id": character.internal_id,
            "asset_id": null,
            "tag_text": "receipt check",
            "confidence": 0.74,
            "model_receipt_ref": "model-worker-output-1",
            "tool_receipt_ref": format!("receipt://atelier/tool/{}", Uuid::new_v4()),
            "suggested_by": "api-model-worker",
        }))
        .send()
        .await?;
    assert_eq!(invalid_model.status(), reqwest::StatusCode::BAD_REQUEST);

    let invalid_tool = client
        .post(format!("{base_url}/atelier/ai-tag-suggestions"))
        .json(&serde_json::json!({
            "character_internal_id": character.internal_id,
            "asset_id": null,
            "tag_text": "receipt check",
            "confidence": 0.74,
            "model_receipt_ref": format!("receipt://atelier/model/{}", Uuid::new_v4()),
            "tool_receipt_ref": "tool-output-1",
            "suggested_by": "api-model-worker",
        }))
        .send()
        .await?;
    assert_eq!(invalid_tool.status(), reqwest::StatusCode::BAD_REQUEST);
    server.abort();

    let after_rows = embedded_row_count(&count_storage, "atelier_ai_tag_suggestion").await;
    assert_eq!(
        after_rows, before_rows,
        "invalid API receipt refs must not persist proposal rows"
    );
    assert_eq!(
        store
            .count_events(search_event_family::AI_TAG_SUGGESTION_RECORDED)
            .await
            .expect("count AI suggestion events after invalid API receipt refs"),
        before_events,
        "invalid API receipt refs must not emit proposal events"
    );

    Ok(())
}

#[tokio::test]
async fn stealth_window_runtime_ids_are_uuid_v7() {
    let store = connected_store().await;

    let window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create stealth window");
    assert_uuid_v7(window.window_ref_id, "window_ref_id");
    let next_window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create next stealth window");
    assert_uuid_v7(next_window.window_ref_id, "next window_ref_id");
    assert!(
        window.window_ref_id.as_u128() <= next_window.window_ref_id.as_u128(),
        "sequential stealth window UUID v7 values are nondecreasing"
    );

    let content_ref = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: true,
            },
        )
        .await
        .expect("add content ref");
    assert_uuid_v7(content_ref.ref_id, "ref_id");
    let next_content_ref = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: true,
            },
        )
        .await
        .expect("add next content ref");
    assert_uuid_v7(next_content_ref.ref_id, "next ref_id");
    assert!(
        content_ref.ref_id.as_u128() <= next_content_ref.ref_id.as_u128(),
        "sequential stealth ref UUID v7 values are nondecreasing"
    );

    let receipt = store
        .record_stealth_capture(
            window.window_ref_id,
            &governed_resolver(),
            &format!("sha256-{}", Uuid::new_v4()),
        )
        .await
        .expect("record capture receipt");
    assert_uuid_v7(receipt.capture_id, "capture_id");
    let next_receipt = store
        .record_stealth_capture(
            window.window_ref_id,
            &governed_resolver(),
            &format!("sha256-{}", Uuid::new_v4()),
        )
        .await
        .expect("record next capture receipt");
    assert_uuid_v7(next_receipt.capture_id, "next capture_id");
    assert!(
        receipt.capture_id.as_u128() <= next_receipt.capture_id.as_u128(),
        "sequential stealth capture UUID v7 values are nondecreasing"
    );
}

#[tokio::test]
async fn stealth_window_id_columns_have_no_database_defaults() {
    let store = connected_store().await;
    let schema = std::fs::read_to_string(
        repo_root().join("src/backend/handshake_core/src/storage/surreal/schema.surql"),
    )
    .expect("read embedded schema authority");
    for field in ["window_ref_id", "ref_id", "capture_id"] {
        let definition = schema
            .lines()
            .find(|line| line.contains("DEFINE FIELD") && line.contains(field))
            .expect("stealth id field is defined in embedded schema");
        assert!(
            !definition.contains("DEFAULT"),
            "{field} must have no database default: {definition}"
        );
    }
    let window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create application-bound stealth window");
    assert_uuid_v7(window.window_ref_id, "application-bound window_ref_id");
}

#[tokio::test]
async fn stealth_window_create_idempotent_and_quiet_default() {
    let store = connected_store().await;

    // --- create a window; round-trips with quiet-default + open status ---
    let input = fresh_window_input();
    let window = store
        .create_stealth_window(&input)
        .await
        .expect("create stealth window");
    assert_eq!(window.owner_actor, input.owner_actor, "owner round-trips");
    assert_eq!(window.title, input.title, "title round-trips");
    assert_eq!(
        window.visibility,
        VisibilityFlag::OffScreenOnly,
        "visibility round-trips as off-screen-only"
    );
    assert!(
        window.quiet.all_quiet(),
        "default quiet flags are all ON (non-intrusive by construction, HBR-QUIET)"
    );
    assert_eq!(window.status, StealthRefStatus::Open, "new window is Open");
    assert_eq!(window.revision, 1, "fresh window starts at revision 1");

    // --- IDEMPOTENCY: re-creating the same (owner, title) wins, no duplicate ---
    let window_again = store
        .create_stealth_window(&NewStealthWindow {
            owner_actor: input.owner_actor.clone(),
            title: input.title.clone(),
            // Even with different visibility input, the existing entry wins.
            visibility: VisibilityFlag::DiagnosticEmbed,
            quiet: QuietFlags::default(),
            layout: Some(serde_json::json!({ "panels": ["a", "b"] })),
        })
        .await
        .expect("re-create same (owner, title)");
    assert_eq!(
        window.window_ref_id, window_again.window_ref_id,
        "re-creating the same (owner, title) returns the existing window id"
    );
    assert_eq!(
        window_again.visibility,
        VisibilityFlag::OffScreenOnly,
        "the existing entry wins; the second call does not overwrite visibility"
    );

    // get-by-title resolves to the same single registry row.
    let by_title = store
        .get_stealth_window_by_title(&input.owner_actor, &input.title)
        .await
        .expect("get by title")
        .expect("window present by title");
    assert_eq!(by_title.window_ref_id, window.window_ref_id);

    // Only ONE window for this owner exists (idempotent create did not duplicate).
    let listed = store
        .list_stealth_windows(&input.owner_actor, None, 100)
        .await
        .expect("list windows for owner");
    assert_eq!(
        listed.len(),
        1,
        "idempotent create yields exactly one registry row for the owner"
    );

    let concurrent_input = fresh_window_input();
    let concurrent = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        futures::future::join_all((0..12).map(|_| store.create_stealth_window(&concurrent_input))),
    )
    .await
    .expect("concurrent first creation is bounded");
    let windows = concurrent
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("every concurrent caller receives the canonical window");
    let winner = windows[0].window_ref_id;
    assert_uuid_v7(winner, "concurrent window winner");
    assert!(windows.iter().all(|window| window.window_ref_id == winner));
    assert_eq!(
        store
            .harness
            .row_count_by_field(
                "atelier_stealth_window",
                "owner_actor",
                &concurrent_input.owner_actor
            )
            .await,
        1,
        "concurrent first creation persists one physical window"
    );
    assert_eq!(
        store
            .harness
            .row_count_by_field("kernel_event_ledger", "aggregate_id", &winner.to_string())
            .await,
        1,
        "concurrent first creation persists one canonical event"
    );

    // --- INVARIANT: non-quiet off-screen window is rejected (HBR-QUIET) ---
    let mut loud = fresh_window_input();
    loud.quiet = QuietFlags {
        no_focus_steal: true,
        no_foreground: false, // inverted outside a foreground-exception window
        no_taskbar: true,
        no_global_shortcut: true,
        no_synthetic_input: true,
    };
    let loud_err = store.create_stealth_window(&loud).await;
    assert!(
        loud_err.is_err(),
        "a non-quiet off-screen-only window must be rejected (quiet flags must stay ON)"
    );

    // --- EVENT EMISSION: exactly one new window_created (idempotent re-create + ---
    // --- the rejected loud window emit nothing) ---
    let created = store
        .count_events_for_aggregate(
            STEALTH_REF_WINDOW_CREATED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count window_created events for window");
    assert_eq!(
        created, 1,
        "exactly one window_created event for the single materialized window"
    );
}

#[tokio::test]
async fn stealth_window_add_refs_seq_monotonic_and_resolver_law() {
    let store = connected_store().await;

    let window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create stealth window");

    // --- append two refs; seq is append-only monotonic 0, 1 ---
    let ref0 = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: true,
            },
        )
        .await
        .expect("add first content ref");
    assert_eq!(ref0.seq, 0, "first appended ref is seq 0");
    assert!(ref0.redaction_state, "redaction assertion round-trips");
    assert_eq!(
        ref0.window_ref_id, window.window_ref_id,
        "ref is bound to its window"
    );

    let ref1 = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::SpecAnchor,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: true,
            },
        )
        .await
        .expect("add second content ref");
    assert_eq!(
        ref1.seq, 1,
        "second appended ref is seq 1 (monotonic increment)"
    );

    // round-trip via the read-only projection, ascending by seq.
    let refs = store
        .list_stealth_refs(window.window_ref_id)
        .await
        .expect("list refs");
    assert_eq!(refs.len(), 2, "both refs present");
    assert_eq!(refs[0].ref_id, ref0.ref_id, "ordered by seq ascending");
    assert_eq!(refs[1].ref_id, ref1.ref_id);
    assert_eq!(
        refs[0].ref_kind,
        ContentRefKind::Artifact,
        "kind round-trips"
    );
    assert_eq!(refs[1].ref_kind, ContentRefKind::SpecAnchor);
    assert!(
        refs[1].seq > refs[0].seq,
        "append-only sequence is strictly monotonic"
    );

    // --- INVARIANT: a non-governed resolver (machine-local path) is rejected ---
    let path_err = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Screenshot,
                resolver: "C:\\Users\\op\\capture.png".to_string(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: true,
            },
        )
        .await;
    assert!(
        path_err.is_err(),
        "a machine-local filesystem path resolver must be rejected (governed-id LAW)"
    );

    // --- INVARIANT: a non-redacted ref is rejected (secret hygiene) ---
    let redact_err = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: false,
            },
        )
        .await;
    assert!(
        redact_err.is_err(),
        "a ref that does not assert redaction_state must be rejected"
    );

    // The two rejected adds did not append anything.
    let refs_after = store
        .list_stealth_refs(window.window_ref_id)
        .await
        .expect("list refs after rejected adds");
    assert_eq!(refs_after.len(), 2, "rejected adds appended no rows");

    // --- EVENT EMISSION: exactly two ref-added events (rejected adds emit none) ---
    let added = store
        .count_events_for_aggregate(
            STEALTH_REF_ADDED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count added events for window");
    assert_eq!(
        added, 2,
        "exactly two ref-added events for the two successful appends"
    );
}

#[tokio::test]
async fn stealth_window_resolve_ref_returns_redacted_governed_single_ref_view() {
    let store = connected_store().await;

    let window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create stealth window");
    let other_window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create other stealth window");
    let resolver = governed_resolver();
    let content_sha256 = format!("sha256-{}", Uuid::new_v4());
    let content_ref = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: resolver.clone(),
                content_sha256: content_sha256.clone(),
                redaction_state: true,
            },
        )
        .await
        .expect("add content ref");
    let added_events_before = store
        .count_events_for_aggregate(
            STEALTH_REF_ADDED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count added events before resolve");

    let resolved = store
        .resolve_stealth_ref(window.window_ref_id, content_ref.ref_id)
        .await
        .expect("resolve governed content ref");
    assert_eq!(resolved.ref_id, content_ref.ref_id);
    assert_eq!(resolved.window_ref_id, window.window_ref_id);
    assert_eq!(resolved.ref_kind, ContentRefKind::Artifact);
    assert_eq!(resolved.resolver, resolver);
    assert_eq!(resolved.content_sha256, content_sha256);
    assert!(resolved.redaction_state, "resolved view stays redacted");
    assert_eq!(
        resolved.source_authority, "artifact_store",
        "artifact refs resolve through ArtifactStore authority metadata"
    );
    assert!(
        !resolved.payload_included,
        "resolve_ref returns metadata only, never raw payload"
    );
    let resolved_json = serde_json::to_value(&resolved).expect("serialize resolved ref");
    assert!(
        resolved_json.get("payload").is_none() && resolved_json.get("raw_payload").is_none(),
        "resolved view must not expose raw payload fields"
    );
    let added_events_after = store
        .count_events_for_aggregate(
            STEALTH_REF_ADDED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count added events after resolve");
    assert_eq!(
        added_events_after, added_events_before,
        "read-only resolve_ref does not emit mutation events"
    );

    let wrong_window = store
        .resolve_stealth_ref(other_window.window_ref_id, content_ref.ref_id)
        .await;
    assert!(
        wrong_window.is_err(),
        "resolve_ref must not resolve a ref through the wrong window id"
    );

    let poisoned = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: false,
            },
        )
        .await;
    assert!(
        poisoned
            .expect_err("unredacted ref must fail at the typed boundary")
            .to_string()
            .contains("redacted"),
        "typed ref creation refuses to persist an unredacted view"
    );
}

#[tokio::test]
async fn stealth_window_reorder_permutation_guard_and_remove() {
    let store = connected_store().await;

    let window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create stealth window");

    // Append three refs at seq 0, 1, 2.
    let mut ref_ids = Vec::new();
    for _ in 0..3 {
        let r = store
            .add_stealth_ref(
                window.window_ref_id,
                &NewContentRef {
                    ref_kind: ContentRefKind::Artifact,
                    resolver: governed_resolver(),
                    content_sha256: format!("sha256-{}", Uuid::new_v4()),
                    redaction_state: true,
                },
            )
            .await
            .expect("add ref");
        ref_ids.push(r.ref_id);
    }

    // --- INVARIANT: reorder must be an exact permutation (no missing ids) ---
    let partial_err = store
        .reorder_stealth_refs(window.window_ref_id, &ref_ids[..2], None)
        .await;
    assert!(
        partial_err.is_err(),
        "a reorder list missing a current ref must be rejected (no silent drop)"
    );

    // --- INVARIANT: reorder rejects duplicate ids in the supplied order ---
    let dup_err = store
        .reorder_stealth_refs(
            window.window_ref_id,
            &[ref_ids[0], ref_ids[0], ref_ids[1]],
            None,
        )
        .await;
    assert!(
        dup_err.is_err(),
        "a reorder list with a duplicate ref id must be rejected"
    );

    // --- valid reorder (two-phase) reverses the order and repins layout ---
    let new_order = vec![ref_ids[2], ref_ids[1], ref_ids[0]];
    let new_layout = serde_json::json!({ "panels": ["c", "b", "a"] });
    let window_after = store
        .reorder_stealth_refs(window.window_ref_id, &new_order, Some(&new_layout))
        .await
        .expect("reorder refs");
    assert_eq!(
        window_after.layout, new_layout,
        "the optional new layout is repinned in the same mutation"
    );
    assert!(
        window_after.revision > window.revision,
        "reorder bumps the window revision monotonically"
    );

    let refs_reordered = store
        .list_stealth_refs(window.window_ref_id)
        .await
        .expect("list refs after reorder");
    assert_eq!(
        refs_reordered.iter().map(|r| r.ref_id).collect::<Vec<_>>(),
        new_order,
        "refs now list in the requested new order"
    );
    // Seqs are re-assigned 0..N (no gaps, no UNIQUE(window, seq) collision).
    assert_eq!(refs_reordered[0].seq, 0);
    assert_eq!(refs_reordered[1].seq, 1);
    assert_eq!(refs_reordered[2].seq, 2);

    // --- remove one ref; remaining rows are preserved (no silent cascade) ---
    let removed = store
        .remove_stealth_ref(window.window_ref_id, new_order[0])
        .await
        .expect("remove ref");
    assert!(removed, "removing an existing ref returns true");
    let removed_again = store
        .remove_stealth_ref(window.window_ref_id, new_order[0])
        .await
        .expect("remove already-removed ref");
    assert!(
        !removed_again,
        "removing an already-removed ref returns false (no spurious event)"
    );
    let refs_post_remove = store
        .list_stealth_refs(window.window_ref_id)
        .await
        .expect("list refs after remove");
    assert_eq!(refs_post_remove.len(), 2, "exactly one ref removed");

    // --- EVENT EMISSION: exactly one reorder event (rejected reorders emit none) ---
    let reordered_events = store
        .count_events_for_aggregate(
            STEALTH_REF_REORDERED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count reordered events for window");
    assert_eq!(
        reordered_events, 1,
        "exactly one reorder event for the single valid reorder"
    );
    // And the remove path emitted a removed event for the single real removal.
    let removed_events = store
        .count_events_for_aggregate(
            STEALTH_REF_REMOVED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count removed events for window");
    assert_eq!(removed_events, 1, "one ref-removed event was emitted");
}

#[tokio::test]
async fn stealth_window_capture_idempotent_and_close_audit() {
    let store = connected_store().await;

    let window = store
        .create_stealth_window(&fresh_window_input())
        .await
        .expect("create stealth window");
    let pinned_ref = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: true,
            },
        )
        .await
        .expect("add ref before close");

    // --- record a capture receipt; round-trips manifest id + hash ---
    let manifest_id = governed_resolver();
    let sha = format!("sha256-{}", Uuid::new_v4());
    let receipt = store
        .record_stealth_capture(window.window_ref_id, &manifest_id, &sha)
        .await
        .expect("record capture receipt");
    assert_eq!(
        receipt.window_ref_id, window.window_ref_id,
        "receipt bound to window"
    );
    assert_eq!(
        receipt.artifact_manifest_id, manifest_id,
        "manifest id round-trips"
    );
    assert_eq!(receipt.content_sha256, sha, "content hash round-trips");

    // --- IDEMPOTENCY: re-recording the same (window, manifest_id) is stable ---
    let receipt_again = store
        .record_stealth_capture(window.window_ref_id, &manifest_id, &sha)
        .await
        .expect("re-record same capture");
    assert_eq!(
        receipt.capture_id, receipt_again.capture_id,
        "re-recording the same (window, manifest_id) returns the same receipt id (ON CONFLICT)"
    );
    let captures = store
        .list_stealth_captures(window.window_ref_id)
        .await
        .expect("list captures");
    assert_eq!(
        captures.len(),
        1,
        "idempotent capture did not duplicate the receipt row"
    );

    // --- INVARIANT: a non-governed manifest id (URL authority) is rejected ---
    let bad_manifest = store
        .record_stealth_capture(
            window.window_ref_id,
            "http://localhost:9222/screenshot",
            &format!("sha256-{}", Uuid::new_v4()),
        )
        .await;
    assert!(
        bad_manifest.is_err(),
        "a localhost / network manifest id must be rejected (governed-id LAW)"
    );

    // --- soft-close retains the row for audit; status flips to Closed ---
    let closed = store
        .close_stealth_window(window.window_ref_id)
        .await
        .expect("close window");
    assert_eq!(
        closed.status,
        StealthRefStatus::Closed,
        "status flips to Closed"
    );
    assert!(
        closed.revision > window.revision,
        "close bumps the window revision"
    );
    // Audit retention: the closed row is still fetchable, not deleted.
    let fetched = store
        .get_stealth_window(window.window_ref_id)
        .await
        .expect("get closed window (retained for audit)");
    assert_eq!(
        fetched.status,
        StealthRefStatus::Closed,
        "closed row retained"
    );
    // The capture receipt survives the close (no silent cascade delete).
    let captures_after_close = store
        .list_stealth_captures(window.window_ref_id)
        .await
        .expect("list captures after close");
    assert_eq!(
        captures_after_close.len(),
        1,
        "capture receipt retained after close"
    );
    let closed_again = store
        .close_stealth_window(window.window_ref_id)
        .await
        .expect("closing an already-closed window is idempotent");
    assert_eq!(
        closed_again.status,
        StealthRefStatus::Closed,
        "second close keeps the window closed"
    );
    assert_eq!(
        closed_again.revision, closed.revision,
        "second close returns the existing closed revision without churn"
    );
    let closed_revision = closed.revision;

    // --- INVARIANT: a closed window refuses new refs ---
    let add_on_closed = store
        .add_stealth_ref(
            window.window_ref_id,
            &NewContentRef {
                ref_kind: ContentRefKind::Artifact,
                resolver: governed_resolver(),
                content_sha256: format!("sha256-{}", Uuid::new_v4()),
                redaction_state: true,
            },
        )
        .await;
    assert!(
        add_on_closed.is_err(),
        "a closed window must refuse new content refs"
    );
    let remove_on_closed = store
        .remove_stealth_ref(window.window_ref_id, pinned_ref.ref_id)
        .await;
    assert!(
        remove_on_closed.is_err(),
        "a closed window must refuse ref removal so audit-retained refs cannot be deleted"
    );
    let refs_after_rejected_remove = store
        .list_stealth_refs(window.window_ref_id)
        .await
        .expect("list refs after rejected closed-window remove");
    assert_eq!(
        refs_after_rejected_remove
            .iter()
            .map(|r| r.ref_id)
            .collect::<Vec<_>>(),
        vec![pinned_ref.ref_id],
        "rejected closed-window remove preserves the pinned ref"
    );
    let after_rejected_remove = store
        .get_stealth_window(window.window_ref_id)
        .await
        .expect("get window after rejected closed-window remove");
    assert_eq!(
        after_rejected_remove.revision, closed_revision,
        "rejected closed-window remove does not bump revision"
    );

    let blocked_existing_manifest_hash = format!("sha256-{}", Uuid::new_v4());
    let capture_update_on_closed = store
        .record_stealth_capture(
            window.window_ref_id,
            &manifest_id,
            &blocked_existing_manifest_hash,
        )
        .await;
    assert!(
        capture_update_on_closed.is_err(),
        "a closed window must refuse updates to an existing capture receipt"
    );
    let capture_on_closed = store
        .record_stealth_capture(
            window.window_ref_id,
            &governed_resolver(),
            &format!("sha256-{}", Uuid::new_v4()),
        )
        .await;
    assert!(
        capture_on_closed.is_err(),
        "a closed window must refuse new capture receipts so closed audit state stays immutable"
    );
    let captures_after_rejected_closed_capture = store
        .list_stealth_captures(window.window_ref_id)
        .await
        .expect("list captures after rejected closed-window capture");
    assert_eq!(
        captures_after_rejected_closed_capture.len(),
        1,
        "rejected closed-window capture does not append another capture receipt"
    );
    assert_eq!(
        captures_after_rejected_closed_capture[0].capture_id, receipt.capture_id,
        "rejected closed-window capture keeps the original receipt id"
    );
    assert_eq!(
        captures_after_rejected_closed_capture[0].content_sha256, sha,
        "rejected closed-window capture cannot update the existing receipt hash"
    );
    let after_rejected_captures = store
        .get_stealth_window(window.window_ref_id)
        .await
        .expect("get window after rejected closed-window captures");
    assert_eq!(
        after_rejected_captures.revision, closed_revision,
        "rejected closed-window capture attempts do not bump revision"
    );

    // --- EVENT EMISSION: capture + close each emitted (idempotent re-record ---
    // --- and rejected capture do not inflate the capture count beyond +2) ---
    let captured_events = store
        .count_events_for_aggregate(
            STEALTH_REF_CAPTURED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count captured events for window");
    // Two successful captures (initial + idempotent re-record both emit), the
    // rejected bad-manifest capture emits nothing.
    assert_eq!(
        captured_events, 2,
        "two capture events (initial + idempotent re-record); rejected capture emits none"
    );
    let closed_events = store
        .count_events_for_aggregate(
            STEALTH_REF_WINDOW_CLOSED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count closed events for window");
    assert_eq!(
        closed_events, 1,
        "exactly one window_closed event for the single close"
    );
    let removed_events = store
        .count_events_for_aggregate(
            STEALTH_REF_REMOVED,
            "atelier_stealth_window",
            &window.window_ref_id.to_string(),
        )
        .await
        .expect("count removed events for window");
    assert_eq!(
        removed_events, 0,
        "rejected closed-window remove emits no ref-removed event"
    );
}
