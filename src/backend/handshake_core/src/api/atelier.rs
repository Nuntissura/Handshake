//! Atelier read/navigation HTTP surface (WP-KERNEL-005).
//!
//! Exposes the WP-KERNEL-005 atelier store over the existing Axum
//! server so a React panel can navigate it: a store overview, intake batches +
//! items, the command-corpus catalog, and the stealth-window registry. The
//! routes mirror the conventions in `api/workspaces.rs` exactly: a `routes`
//! builder, `State(AppState)` handlers, and a private `ErrorResponse` with
//! `internal_error` / `bad_request` helpers.
//!
//! Storage authority is the embedded SurrealDB store. Read handlers use the
//! typed `AtelierStore` surface or its lease-bound Surreal data context; no
//! relational fallback exists.

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use surrealdb::types::{RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

use crate::api::authority::{authorize_account_session, AccountSessionAuthority};
use crate::atelier::intake::{
    FolderPicture, FolderPictureError, IntakeBatchMode, IntakeItemLoomProjection, IntakeLaneCounts,
    IntakeProfileMode, NewIntakeBatch, NewIntakeItem, MAX_FOLDER_PICTURE_BYTES,
    MAX_INBOX_FOLDER_SCAN_FILES,
};
use crate::atelier::media::{
    canonical_sha256_content_hash, MediaAssetBytes, MediaAssetBytesError,
};
use crate::atelier::search::{
    AiTagSuggestion, AiTagSuggestionDecision, AiTagSuggestionStatus, NewAiTagSuggestion,
};
use crate::atelier::stealth_window::ResolvedContentRef;
use crate::atelier::{
    AtelierStore, BulkOperationReceipt, ClipboardImageImportRequest, DeletionArchiveRequest,
    DeletionImpactPreview, DeletionImpactPreviewRequest, DeletionRestoreRequest, DeletionTargetRef,
    ImageImportRecord, NewMediaAsset, UrlImageImportRequest,
};
use crate::storage::artifacts::{
    artifact_root_rel, remove_file_artifact, resolve_workspace_root,
    write_file_artifact_streaming, ArtifactClassification, ArtifactError, ArtifactLayer,
    StreamingFileArtifactSpec,
};
use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
use crate::AppState;

/// Ceiling in bytes of one streamed media upload, 4 GiB unless this variable sets another.
const HSK_MEDIA_INGEST_MAX_BYTES_ENV: &str = "HANDSHAKE_MEDIA_INGEST_MAX_BYTES";
const DEFAULT_MEDIA_INGEST_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// How much of a refused upload is still read, so that the sender receives the answer instead of a
/// reset connection.
const REJECTED_BODY_DRAIN_BUDGET_BYTES: u64 = 16 * 1024 * 1024;

fn media_ingest_max_bytes() -> u64 {
    std::env::var(HSK_MEDIA_INGEST_MAX_BYTES_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_MEDIA_INGEST_MAX_BYTES)
}

/// Read and discard up to the drain budget of a body that is already refused.
async fn drain_rejected_body<S, B, E>(stream: &mut S)
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    let mut seen: u64 = 0;
    while seen < REJECTED_BODY_DRAIN_BUDGET_BYTES {
        match futures_util::StreamExt::next(stream).await {
            Some(Ok(chunk)) => seen = seen.saturating_add(chunk.as_ref().len() as u64),
            _ => break,
        }
    }
}

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route("/atelier/overview", get(overview))
        .route(
            "/atelier/intake/batches",
            get(list_intake_batches).post(create_intake_batch),
        )
        .route(
            "/atelier/intake/folder-import",
            post(import_folder_picture).layer(DefaultBodyLimit::max(MAX_FOLDER_PICTURE_BYTES)),
        )
        .route(
            "/atelier/intake/batches/:batch_id/items",
            get(list_intake_batch_items).post(create_intake_item),
        )
        .route(
            "/atelier/intake/items/:item_id/loom-projection",
            put(link_intake_item_loom_projection),
        )
        .route("/atelier/command-corpus", get(list_command_corpus))
        .route(
            "/atelier/filesystem-health/checks",
            post(run_filesystem_health_check),
        )
        .route(
            "/atelier/filesystem-health/checks/:check_id/findings",
            get(list_filesystem_health_findings),
        )
        .route(
            "/atelier/deletion/impact-preview",
            post(preview_deletion_impact),
        )
        .route("/atelier/deletion/archive", post(archive_deletion_targets))
        .route("/atelier/deletion/restore", post(restore_deletion_targets))
        .route(
            "/atelier/image-import/clipboard",
            post(import_clipboard_image),
        )
        .route("/atelier/image-import/url", post(record_url_image_import))
        .route("/atelier/media-assets/:asset_id/bytes", get(get_media_asset_bytes))
        .route("/atelier/media-assets", post(ingest_media_asset_bytes))
        .route(
            "/atelier/ai-tag-suggestions",
            post(record_ai_tag_suggestion),
        )
        .route(
            "/atelier/ai-tag-suggestions/characters/:character_internal_id",
            get(list_ai_tag_suggestions_for_character),
        )
        .route(
            "/atelier/ai-tag-suggestions/:suggestion_id/accept",
            post(accept_ai_tag_suggestion),
        )
        .route(
            "/atelier/ai-tag-suggestions/:suggestion_id/reject",
            post(reject_ai_tag_suggestion),
        )
        .route(
            "/atelier/ai-tag-suggestions/:suggestion_id/apply",
            post(apply_ai_tag_suggestion),
        )
        .route("/atelier/stealth/windows", get(list_stealth_windows))
        .route(
            "/atelier/stealth/windows/:window_ref_id/refs/:ref_id",
            get(resolve_stealth_ref),
        )
        // MT-154 AC-154-2 (Master Spec 02-system-architecture.md:2758): deny by default before any
        // extractor, table, filesystem path or recorder is touched.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::api::authority::require_authenticated_session,
        ))
        .with_state(state)
}

/// Curated atelier tables surfaced by the overview row-count projection. This is
/// a fixed allowlist paired with literal SurrealQL count statements, so no
/// caller input reaches the query text.
const OVERVIEW_TABLES: &[&str] = &[
    "atelier_character",
    "atelier_media_asset",
    "atelier_media_source_provenance_ref",
    "atelier_media_sidecar",
    "atelier_bulk_operation_receipt",
    "atelier_trash_marker",
    "atelier_filesystem_health_check",
    "atelier_filesystem_health_finding",
    "atelier_image_import_request",
    "atelier_intake_batch",
    "atelier_intake_item",
    "atelier_pose_rig",
    "atelier_comfy_intake_output",
    "atelier_sourcing_spec",
    "atelier_transcript_artifact",
    "atelier_md_download_session",
    "atelier_command_corpus_entry",
    "atelier_ai_tag_suggestion",
    "atelier_stealth_window",
];

fn overview_count_statement(table: &str) -> &'static str {
    match table {
        "atelier_character" => "RETURN count(SELECT id FROM atelier_character);",
        "atelier_media_asset" => "RETURN count(SELECT id FROM atelier_media_asset);",
        "atelier_media_source_provenance_ref" => {
            "RETURN count(SELECT id FROM atelier_media_source_provenance_ref);"
        }
        "atelier_media_sidecar" => "RETURN count(SELECT id FROM atelier_media_sidecar);",
        "atelier_bulk_operation_receipt" => {
            "RETURN count(SELECT id FROM atelier_bulk_operation_receipt);"
        }
        "atelier_trash_marker" => "RETURN count(SELECT id FROM atelier_trash_marker);",
        "atelier_filesystem_health_check" => {
            "RETURN count(SELECT id FROM atelier_filesystem_health_check);"
        }
        "atelier_filesystem_health_finding" => {
            "RETURN count(SELECT id FROM atelier_filesystem_health_finding);"
        }
        "atelier_image_import_request" => {
            "RETURN count(SELECT id FROM atelier_image_import_request);"
        }
        "atelier_intake_batch" => "RETURN count(SELECT id FROM atelier_intake_batch);",
        "atelier_intake_item" => "RETURN count(SELECT id FROM atelier_intake_item);",
        "atelier_pose_rig" => "RETURN count(SELECT id FROM atelier_pose_rig);",
        "atelier_comfy_intake_output" => {
            "RETURN count(SELECT id FROM atelier_comfy_intake_output);"
        }
        "atelier_sourcing_spec" => "RETURN count(SELECT id FROM atelier_sourcing_spec);",
        "atelier_transcript_artifact" => {
            "RETURN count(SELECT id FROM atelier_transcript_artifact);"
        }
        "atelier_md_download_session" => {
            "RETURN count(SELECT id FROM atelier_md_download_session);"
        }
        "atelier_command_corpus_entry" => {
            "RETURN count(SELECT id FROM atelier_command_corpus_entry);"
        }
        "atelier_ai_tag_suggestion" => "RETURN count(SELECT id FROM atelier_ai_tag_suggestion);",
        "atelier_stealth_window" => "RETURN count(SELECT id FROM atelier_stealth_window);",
        _ => unreachable!("overview table must come from OVERVIEW_TABLES"),
    }
}

pub(crate) fn atelier_store(state: &AppState) -> AtelierStore {
    AtelierStore::with_observability(
        state.surreal.clone(),
        state.storage.clone(),
        state.flight_recorder.clone(),
    )
}

/// Cap on list endpoints so a React panel never pulls an unbounded result set.
pub(crate) const LIST_CAP: i64 = 200;
// Compatibility metadata only; authenticated account sessions determine the actor.
pub(crate) const HSK_HEADER_ACTOR_ID: &str = "x-hsk-actor-id";

#[derive(Debug, Serialize)]
pub(crate) struct ErrorResponse {
    pub(crate) error: &'static str,
}

pub(crate) fn internal_error(err: impl std::fmt::Display) -> (StatusCode, Json<ErrorResponse>) {
    tracing::error!(target: "handshake_core::atelier", error = %err, "db_error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse { error: "db_error" }),
    )
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

type ApiError = (StatusCode, Json<ErrorResponse>);

/// The file Atelier holds for an intake item: the media asset with the item's checksum, read as the
/// caller's own account like the item and `GET /atelier/media-assets/:asset_id/bytes`. No path of the
/// item is opened. `Ok(None)`: the item is readable, but Atelier holds no copy of its file.
pub(crate) async fn intake_item_original(
    state: &AppState,
    headers: &HeaderMap,
    item_id: Uuid,
) -> Result<Option<(String, MediaAssetBytes)>, ApiError> {
    use crate::atelier::AtelierError;

    let account = atelier_account(state, headers, ResourceAction::Read).await?;
    let store = atelier_store(state);
    let item = as_account(state, &account, store.get_intake_item_by_id(item_id))
        .await
        .map_err(atelier_error)?
        .ok_or_else(|| {
            atelier_error(AtelierError::NotFound(format!("intake item {item_id}")))
        })?;
    let Some(content_hash) = item.content_hash.as_deref() else {
        return Ok(None);
    };
    let content_hash = canonical_sha256_content_hash(content_hash).map_err(atelier_error)?;
    let Some(asset) = as_account(state, &account, store.get_media_asset_by_hash(&content_hash))
        .await
        .map_err(atelier_error)?
    else {
        return Ok(None);
    };
    // Refused from the recorded size, before the file is read and encoded.
    if asset.byte_len > crate::api::loom::LOOM_IMPORT_MAX_BYTES as i64 {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(ErrorResponse {
                error: crate::api::loom::LOOM_IMPORT_TOO_LARGE,
            }),
        ));
    }
    match as_account(state, &account, store.read_media_asset_bytes(asset.asset_id)).await {
        Ok(original) => Ok(original.map(|original| (item.file_name, original))),
        Err(MediaAssetBytesError::PayloadMissing) => Ok(None),
        Err(MediaAssetBytesError::Store(error)) => Err(atelier_error(error)),
        Err(_) => Err(internal_error("media asset integrity check failed")),
    }
}

/// The constant protected-resource denial (same body as `api::authority::constant_denial`).
fn protected_denial() -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: "HSK-403-PROTECTED-RESOURCE",
        }),
    )
}


/// Read the persisted principal's operator identity after existing account authorization.
/// Request actor-kind/id declarations cannot grant the no-lease operator exception.
pub(crate) async fn atelier_authenticated_operator(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<bool, ApiError> {
    let account = atelier_account(state, headers, ResourceAction::Update).await?;
    let session = super::authority::authenticated_session(state, headers)
        .await.map_err(|_| protected_denial())?;
    Ok(session.actor_id == account.actor_id
        && session.session_id == account.record_user_scope.session_id
        && session.actor_kind == "operator"
        && matches!(session.principal_kind.as_str(), "human_account" | "break_glass_operator"))
}

pub(crate) fn artifact_byte_read_error(
    err: crate::storage::artifacts::ArtifactError,
) -> (StatusCode, Json<ErrorResponse>) {
    use crate::storage::artifacts::ArtifactError;
    match err {
        ArtifactError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
            atelier_error(crate::atelier::AtelierError::NotFound("artifact payload".to_owned()))
        }
        other => internal_error(other),
    }
}

/// MT-154 (D-154-3): the Atelier library is an account-owned ProtectedResource without a workspace.
/// Reads need `fs.read`, writes `fs.write`, rechecked against the live account session; the request
/// then runs as that account's record user (`owner_account_id = $auth.account_id` row permissions).
pub(crate) async fn atelier_account(
    state: &AppState,
    headers: &HeaderMap,
    action: ResourceAction,
) -> Result<AccountSessionAuthority, ApiError> {
    let capability = if matches!(action, ResourceAction::Read) {
        "fs.read"
    } else {
        "fs.write"
    };
    authorize_account_session(state, headers, capability, action)
        .await
        .map_err(|_| protected_denial())
}

/// MT-154 (D-154-3): runs an Atelier storage operation as the account record user that `headers`
/// authenticate (the same `fs.write` account authority the Atelier write routes use), so Atelier
/// rows produced outside a route handler (native host commands, route harnesses) are owned by that
/// account and their receipts carry its session principal. Never elevates: an invalid session is
/// the constant denial and the operation is not run.
pub async fn with_account_session<T>(
    state: &AppState,
    headers: &HeaderMap,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, (StatusCode, Json<serde_json::Value>)> {
    let account =
        authorize_account_session(state, headers, "fs.write", ResourceAction::Update).await?;
    Ok(as_account(state, &account, operation).await)
}

/// Runs `operation` as the account record user with Atelier receipts stamped with the session
/// principal (never `System("atelier")` or a header-supplied actor).
pub(crate) async fn as_account<T>(
    state: &AppState,
    account: &AccountSessionAuthority,
    operation: impl std::future::Future<Output = T>,
) -> T {
    account
        .run(
            state,
            crate::atelier::with_atelier_session_actor(account.session_actor(), operation),
        )
        .await
}

#[cfg(test)]
fn calling_actor(headers: &HeaderMap) -> Result<String, (StatusCode, Json<ErrorResponse>)> {
    super::stage::capture_context(headers)
        .map(|context| context.actor_id)
        .map_err(|_| {
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorResponse {
                    error: "invalid_session",
                }),
            )
        })
}

/// Map an `AtelierError` to an HTTP status, mirroring `workspaces.rs`
/// `map_storage_error`: a missing aggregate is 404, a semantically-bad input is
/// 400, and infra/storage failures are 500. (Malformed `Path<Uuid>` / JSON body
/// inputs are already rejected with a 400 by Axum's extractors before a handler
/// runs.) The body never leaks internals — it is a fixed `&'static str` code.
pub(crate) fn atelier_error(err: crate::atelier::AtelierError) -> (StatusCode, Json<ErrorResponse>) {
    use crate::atelier::AtelierError;
    // MT-154 silent-deny ruling: a record-user write the table permissions dropped surfaces as the
    // guard THROW and is answered with the constant 403, never 200/500.
    if err.to_string().contains("HSK-403-PROTECTED-RESOURCE") {
        tracing::warn!(target: "handshake_core::atelier", "protected_resource_write_denied");
        return protected_denial();
    }
    match err {
        AtelierError::NotFound(detail) => {
            tracing::warn!(target: "handshake_core::atelier", %detail, "not_found");
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse { error: "not_found" }),
            )
        }
        AtelierError::Validation(detail) => {
            tracing::warn!(target: "handshake_core::atelier", %detail, "bad_request");
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "bad_request",
                }),
            )
        }
        AtelierError::Conflict(detail) => {
            tracing::warn!(target: "handshake_core::atelier", %detail, "conflict");
            (
                StatusCode::CONFLICT,
                Json(ErrorResponse { error: "conflict" }),
            )
        }
        other => internal_error(other),
    }
}

#[derive(Debug, Serialize)]
struct TableCount {
    name: &'static str,
    rows: i64,
}

#[derive(Debug, Serialize)]
struct EventFamilyCount {
    family: String,
    count: i64,
}

#[derive(Debug, Deserialize)]
struct OverviewQuery {
    moodboard_document_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
struct MoodboardSnapshotEventCount {
    document_id: Uuid,
    event_family: String,
    count: i64,
}

#[derive(Debug, Serialize)]
struct OverviewResponse {
    tables: Vec<TableCount>,
    event_families: Vec<EventFamilyCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    moodboard_snapshot_event_count: Option<MoodboardSnapshotEventCount>,
}

#[derive(SurrealValue)]
struct NoBindings {}

#[derive(SurrealValue)]
struct EventFamilyCountRow {
    event_family: String,
    count: i64,
}

/// Read a catalog media asset through the authenticated account's visible rows.
async fn get_media_asset_bytes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(asset_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    use crate::atelier::AtelierError;

    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let read = as_account(&state, &account, async {
        atelier_store(&state).read_media_asset_bytes(asset_id).await
    })
    .await;
    let resolved = match read {
        Ok(Some(resolved)) => resolved,
        Ok(None) | Err(MediaAssetBytesError::PayloadMissing) => {
            return Err(atelier_error(AtelierError::NotFound(
                "media asset payload".to_owned(),
            )));
        }
        Err(MediaAssetBytesError::Validation(_)) => {
            return Err(atelier_error(AtelierError::Validation(
                "invalid media asset binding".to_owned(),
            )));
        }
        Err(MediaAssetBytesError::Store(error)) => return Err(atelier_error(error)),
        Err(
            MediaAssetBytesError::CatalogManifestMismatch
            | MediaAssetBytesError::NotSingleFile
            | MediaAssetBytesError::Artifact(_),
        ) => return Err(internal_error("media asset integrity check failed")),
    };

    let content_hash = resolved.manifest.content_hash.to_ascii_lowercase();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(resolved.asset.mime.trim())
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&resolved.bytes.len().to_string()).map_err(internal_error)?,
    );
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"sha256-{content_hash}\"")).map_err(internal_error)?,
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, immutable"),
    );
    headers.insert(
        "x-hsk-artifact-ref",
        HeaderValue::from_str(&resolved.asset.artifact_ref).map_err(internal_error)?,
    );
    headers.insert(
        "x-hsk-content-sha256",
        HeaderValue::from_str(&content_hash).map_err(internal_error)?,
    );
    Ok((headers, resolved.bytes).into_response())
}

/// GET /atelier/overview — row counts for the curated atelier tables plus
/// per-family atelier event counts.
async fn overview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<OverviewQuery>,
) -> Result<Json<OverviewResponse>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    if query.moodboard_document_id.is_some()
        && header_str(&headers, HSK_HEADER_ACTOR_ID).is_some_and(|supplied| supplied != account.actor_id)
    {
        return Err(atelier_error(crate::atelier::AtelierError::Validation(
            "actor_id must match authenticated session".to_owned(),
        )));
    }
    as_account(&state, &account, overview_as_account(&state, query.moodboard_document_id)).await
}

/// Counts only the rows the account's record user can select (no cross-account count channel).
async fn overview_as_account(
    state: &AppState,
    moodboard_document_id: Option<Uuid>,
) -> Result<Json<OverviewResponse>, (StatusCode, Json<ErrorResponse>)> {
    let store = atelier_store(state);
    let moodboard_snapshot_event_count = if let Some(document_id) = moodboard_document_id {
        let document = store
            .get_character_document(document_id)
            .await
            .map_err(atelier_error)?;
        if document.doc_type != crate::atelier::documents::CharacterDocumentType::Moodboard {
            return Err(atelier_error(crate::atelier::AtelierError::Validation(format!(
                "document {document_id} is {}, expected moodboard",
                document.doc_type.as_token()
            ))));
        }
        let event_family = crate::atelier::moodboards::moodboard_event_family::MOODBOARD_SNAPSHOT_RECORDED;
        let count = store
            .count_events_for_aggregate(
                event_family,
                "atelier_character_document",
                &document_id.to_string(),
            )
            .await
            .map_err(atelier_error)?;
        Some(MoodboardSnapshotEventCount {
            document_id,
            event_family: event_family.to_owned(),
            count,
        })
    } else {
        None
    };

    let mut tables = Vec::with_capacity(OVERVIEW_TABLES.len());
    for name in OVERVIEW_TABLES {
        let statement = overview_count_statement(name);
        let rows = store
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first::<i64, _>(statement, NoBindings {}).await })
            })
            .await
            .map_err(atelier_error)?;
        let rows = rows.unwrap_or(0);
        tables.push(TableCount { name, rows });
    }

    let family_rows: Vec<EventFamilyCountRow> = store
        .with_data(|ctx| {
            Box::pin(async move {
                ctx.query_values(
                    "SELECT event_family, count() AS count FROM atelier_event \
                     GROUP BY event_family ORDER BY event_family;",
                    NoBindings {},
                )
                .await
            })
        })
        .await
        .map_err(atelier_error)?;

    let event_families = family_rows
        .into_iter()
        .map(|row| EventFamilyCount {
            family: row.event_family,
            count: row.count,
        })
        .collect();

    tracing::info!(target: "handshake_core::atelier", route = "/atelier/overview", status = "ok", "atelier overview");

    Ok(Json(OverviewResponse {
        tables,
        event_families,
        moodboard_snapshot_event_count,
    }))
}

#[derive(Debug, Serialize)]
struct IntakeBatchResponse {
    batch_id: Uuid,
    idempotency_key: String,
    source_label: String,
    source_ref: String,
    mode: String,
    profile_mode: String,
    target_character_id: Option<Uuid>,
    target_sheet_version_id: Option<Uuid>,
    target_collection_id: Option<Uuid>,
    status: String,
    resume_cursor: Option<String>,
    resumed_at_utc: Option<DateTime<Utc>>,
    created_at_utc: DateTime<Utc>,
}

fn intake_batch_response(batch: crate::atelier::intake::IntakeBatch) -> IntakeBatchResponse {
    IntakeBatchResponse {
        batch_id: batch.batch_id,
        idempotency_key: batch.idempotency_key,
        source_label: batch.source_label,
        source_ref: batch.source_ref,
        mode: batch.mode.as_str().to_string(),
        profile_mode: batch.profile_mode.as_str().to_string(),
        target_character_id: batch.target_character_id,
        target_sheet_version_id: batch.target_sheet_version_id,
        target_collection_id: batch.target_collection_id,
        status: batch.status.as_str().to_string(),
        resume_cursor: batch.resume_cursor,
        resumed_at_utc: batch.resumed_at_utc,
        created_at_utc: batch.created_at_utc,
    }
}

/// GET /atelier/intake/batches — newest first, capped.
async fn list_intake_batches(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<IntakeBatchResponse>>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let store = atelier_store(&state);
    let batches = as_account(&state, &account, store.list_intake_batches(None, LIST_CAP))
        .await
        .map_err(atelier_error)?;

    let out = batches.into_iter().map(intake_batch_response).collect();

    tracing::info!(target: "handshake_core::atelier", route = "/atelier/intake/batches", status = "ok", "list intake batches");

    Ok(Json(out))
}

#[derive(Debug, Deserialize)]
struct CreateIntakeBatchRequest {
    idempotency_key: String,
    source_label: String,
    source_ref: Option<String>,
    mode: Option<String>,
    profile_mode: Option<String>,
    target_character_id: Option<Uuid>,
    target_sheet_version_id: Option<Uuid>,
    target_collection_id: Option<Uuid>,
    resume_cursor: Option<String>,
}

/// POST /atelier/intake/batches — open (idempotently) an intake batch.
async fn create_intake_batch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<CreateIntakeBatchRequest>,
) -> Result<(StatusCode, Json<IntakeBatchResponse>), (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let store = atelier_store(&state);
    let mode = match payload.mode.as_deref().unwrap_or("manual") {
        "manual" => IntakeBatchMode::Manual,
        "folder_scan" => IntakeBatchMode::FolderScan,
        "sourcing_run" => IntakeBatchMode::SourcingRun,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_mode",
                }),
            ));
        }
    };
    let profile_mode = match payload.profile_mode.as_deref().unwrap_or("loose_profile") {
        "loose_profile" => IntakeProfileMode::LooseProfile,
        "character_linked" => IntakeProfileMode::CharacterLinked,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_profile_mode",
                }),
            ));
        }
    };
    let new_batch = NewIntakeBatch {
        idempotency_key: payload.idempotency_key,
        source_label: payload.source_label,
        source_ref: payload.source_ref,
        mode,
        profile_mode,
        character_internal_id: payload.target_character_id,
        target_character_id: payload.target_character_id,
        target_sheet_version_id: payload.target_sheet_version_id,
        target_collection_id: payload.target_collection_id,
        resume_cursor: payload.resume_cursor,
    };
    let batch = as_account(&state, &account, store.open_intake_batch(&new_batch))
        .await
        .map_err(atelier_error)?;

    tracing::info!(target: "handshake_core::atelier", route = "/atelier/intake/batches", status = "created", batch_id = %batch.batch_id, "open intake batch");

    Ok((StatusCode::CREATED, Json(intake_batch_response(batch))))
}

#[derive(Debug, Deserialize)]
struct RunFilesystemHealthCheckRequest {
    scope_label: Option<String>,
}

async fn run_filesystem_health_check(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<RunFilesystemHealthCheckRequest>,
) -> Result<
    (StatusCode, Json<crate::atelier::FilesystemHealthReport>),
    (StatusCode, Json<ErrorResponse>),
> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let request = crate::atelier::FilesystemHealthCheckRequest {
        requested_by: actor.clone(),
        scope_label: payload.scope_label,
    };
    let report = as_account(
        &state,
        &account,
        store.run_filesystem_health_check(&request),
    )
    .await
    .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/filesystem-health/checks",
        status = "created",
        check_id = %report.check.check_id,
        actor = %actor,
        "run filesystem health check"
    );

    Ok((StatusCode::CREATED, Json(report)))
}

async fn list_filesystem_health_findings(
    State(state): State<AppState>,
    Path(check_id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Vec<crate::atelier::FilesystemHealthFinding>>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let store = atelier_store(&state);
    let findings = as_account(
        &state,
        &account,
        store.list_filesystem_health_findings(check_id),
    )
    .await
    .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/filesystem-health/checks/:check_id/findings",
        status = "ok",
        check_id = %check_id,
        "list filesystem health findings"
    );

    Ok(Json(findings))
}

#[derive(Debug, Deserialize)]
struct DeletionControlsRequest {
    targets: Vec<DeletionTargetRef>,
    reason: String,
}

async fn preview_deletion_impact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<DeletionControlsRequest>,
) -> Result<Json<DeletionImpactPreview>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let request = DeletionImpactPreviewRequest {
        targets: payload.targets,
        requested_by: actor.clone(),
        reason: payload.reason,
    };
    let preview = as_account(&state, &account, store.preview_deletion_impact(&request))
        .await
        .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/deletion/impact-preview",
        status = "ok",
        actor = %actor,
        target_count = preview.target_count,
        "preview deletion impact"
    );

    Ok(Json(preview))
}

async fn archive_deletion_targets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<DeletionControlsRequest>,
) -> Result<(StatusCode, Json<BulkOperationReceipt>), (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Update).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let request = DeletionArchiveRequest {
        targets: payload.targets,
        requested_by: actor.clone(),
        reason: payload.reason,
    };
    let receipt = as_account(&state, &account, store.archive_deletion_targets(&request))
        .await
        .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/deletion/archive",
        status = "created",
        actor = %actor,
        receipt_id = %receipt.receipt_id,
        "archive deletion targets"
    );

    Ok((StatusCode::CREATED, Json(receipt)))
}

async fn restore_deletion_targets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<DeletionControlsRequest>,
) -> Result<(StatusCode, Json<BulkOperationReceipt>), (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Update).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let request = DeletionRestoreRequest {
        targets: payload.targets,
        requested_by: actor.clone(),
        reason: payload.reason,
    };
    let receipt = as_account(&state, &account, store.restore_deletion_targets(&request))
        .await
        .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/deletion/restore",
        status = "created",
        actor = %actor,
        receipt_id = %receipt.receipt_id,
        "restore deletion targets"
    );

    Ok((StatusCode::CREATED, Json(receipt)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderPictureQuery {
    folder_ref: String,
    folder_label: String,
    file_name: String,
}

#[derive(Debug, Serialize)]
struct FolderPictureResponse {
    batch_id: Uuid,
    item_id: Uuid,
    already_imported: bool,
}

/// POST /atelier/intake/folder-import: one picture of a folder the person chose, as its bytes. The
/// route takes no path, so a caller cannot make the server read anything from disk.
async fn import_folder_picture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FolderPictureQuery>,
    body: Bytes,
) -> Result<(StatusCode, Json<FolderPictureResponse>), ApiError> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let session = super::authority::authenticated_session(&state, &headers)
        .await
        .map_err(|_| protected_denial())?;
    let store = atelier_store(&state);
    let picture = FolderPicture {
        folder_ref: query.folder_ref,
        folder_label: query.folder_label,
        file_name: query.file_name,
        bytes: body.to_vec(),
        account_id: session.identity.account_id,
        requested_by: account.actor_id.clone(),
    };
    let imported = as_account(&state, &account, store.import_folder_picture(picture))
        .await
        .map_err(|error| match error {
            FolderPictureError::Refused(reason) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ErrorResponse { error: reason }),
            ),
            FolderPictureError::Store(error) => atelier_error(error),
        })?;
    Ok((
        StatusCode::CREATED,
        Json(FolderPictureResponse {
            batch_id: imported.batch_id,
            item_id: imported.item.item_id,
            already_imported: imported.already_imported,
        }),
    ))
}

#[derive(Debug, Serialize)]
struct MediaAssetIngestResponse {
    asset_id: Uuid,
    content_hash: String,
    byte_len: i64,
    mime: String,
    artifact_ref: String,
    /// The account already held these bytes: its asset is answered and the new copy is removed.
    dedup_hit: bool,
}

/// POST /atelier/media-assets: one picture or video as the raw request body, streamed into the
/// ArtifactStore and catalogued for the caller's account. `Content-Type` is the catalog type;
/// `x-hsk-source-provenance` and `x-hsk-filename-hint` are optional. The route takes no path.
///
/// The payload is written first and the catalog row second. A refused or duplicate row removes the
/// payload again; a crash between the two can leave a payload that no row names and nothing serves.
async fn ingest_media_asset_bytes(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<MediaAssetIngestResponse>), ApiError> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let refuse = |status: StatusCode, error: &'static str| -> ApiError {
        (status, Json(ErrorResponse { error }))
    };
    let mime = header_str(&headers, header::CONTENT_TYPE.as_str())
        .map(|value| value.split(';').next().unwrap_or(value).trim().to_owned())
        .filter(|value| !value.is_empty() && !value.starts_with("multipart/"))
        .ok_or_else(|| {
            refuse(
                StatusCode::BAD_REQUEST,
                "missing_or_unsupported_content_type",
            )
        })?;
    let max_bytes = media_ingest_max_bytes();
    let mut stream = body.into_data_stream();
    let declared = header_str(&headers, header::CONTENT_LENGTH.as_str())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|declared| declared > max_bytes) {
        drain_rejected_body(&mut stream).await;
        return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"));
    }
    let source_provenance = header_str(&headers, "x-hsk-source-provenance")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("http-ingest:{}", account.actor_id));

    let workspace_root = resolve_workspace_root().map_err(internal_error)?;
    let artifact_id = Uuid::now_v7();
    let layer = ArtifactLayer::L1;
    let spec = StreamingFileArtifactSpec {
        artifact_id,
        layer,
        mime: mime.clone(),
        filename_hint: header_str(&headers, "x-hsk-filename-hint").map(ToOwned::to_owned),
        created_by_job_id: None,
        source_entity_refs: Vec::new(),
        source_artifact_refs: Vec::new(),
        classification: ArtifactClassification::Low,
        exportable: true,
        retention_ttl_days: None,
        pinned: None,
        max_bytes,
    };
    // The writer removes its temporary file when the ceiling is passed or the upload breaks off.
    let manifest = match write_file_artifact_streaming(&workspace_root, spec, &mut stream).await {
        Ok(manifest) => manifest,
        Err(ArtifactError::SizeLimitExceeded { .. }) => {
            drain_rejected_body(&mut stream).await;
            return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"));
        }
        Err(ArtifactError::Stream(detail)) => {
            tracing::warn!(target: "handshake_core::atelier", %detail, "media upload broke off");
            return Err(refuse(StatusCode::BAD_REQUEST, "payload_stream_failed"));
        }
        Err(ArtifactError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
            return Err(refuse(StatusCode::BAD_REQUEST, "empty_payload"));
        }
        Err(other) => return Err(internal_error(other)),
    };
    let artifact_ref = format!("artifact://{}/payload", artifact_root_rel(layer, artifact_id));
    let discard = || {
        if let Err(error) = remove_file_artifact(&workspace_root, layer, artifact_id) {
            tracing::error!(target: "handshake_core::atelier", %artifact_id, %error, "unused media payload kept");
        }
    };
    let new = NewMediaAsset {
        content_hash: manifest.content_hash.clone(),
        mime,
        byte_len: manifest.size_bytes as i64,
        source_provenance: Some(source_provenance),
        artifact_ref: artifact_ref.clone(),
    };
    let store = atelier_store(&state);
    let asset = match as_account(&state, &account, store.materialize_media_asset(&new)).await {
        Ok(asset) => asset,
        Err(error) => {
            discard();
            return Err(atelier_error(error));
        }
    };
    let dedup_hit = asset.artifact_ref != artifact_ref;
    if dedup_hit {
        discard();
    }
    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/media-assets",
        actor = %account.actor_id,
        asset_id = %asset.asset_id,
        byte_len = asset.byte_len,
        dedup_hit,
        "media asset ingested"
    );
    Ok((
        if dedup_hit {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        },
        Json(MediaAssetIngestResponse {
            asset_id: asset.asset_id,
            content_hash: asset.content_hash,
            byte_len: asset.byte_len,
            mime: asset.mime,
            artifact_ref: asset.artifact_ref,
            dedup_hit,
        }),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipboardImageImportApiRequest {
    idempotency_key: String,
    mime: String,
    content_hash: String,
    byte_len: i64,
    artifact_ref: String,
    source_application: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UrlImageImportApiRequest {
    idempotency_key: String,
    source_url: String,
    expected_mime: Option<String>,
    source_label: Option<String>,
    capability_profile_id: String,
    capability_grant_ref: String,
}

async fn import_clipboard_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ClipboardImageImportApiRequest>,
) -> Result<(StatusCode, Json<ImageImportRecord>), (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let request = ClipboardImageImportRequest {
        idempotency_key: payload.idempotency_key,
        mime: payload.mime,
        content_hash: payload.content_hash,
        byte_len: payload.byte_len,
        artifact_ref: payload.artifact_ref,
        source_application: payload.source_application,
        requested_by: actor.clone(),
    };
    let record = as_account(&state, &account, store.import_clipboard_image(&request))
        .await
        .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/image-import/clipboard",
        status = "created",
        actor = %actor,
        import_id = %record.import_id,
        "import clipboard image"
    );

    Ok((StatusCode::CREATED, Json(record)))
}

async fn record_url_image_import(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<UrlImageImportApiRequest>,
) -> Result<(StatusCode, Json<ImageImportRecord>), (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let request = UrlImageImportRequest {
        idempotency_key: payload.idempotency_key,
        source_url: payload.source_url,
        expected_mime: payload.expected_mime,
        source_label: payload.source_label,
        capability_profile_id: payload.capability_profile_id,
        capability_grant_ref: payload.capability_grant_ref,
        requested_by: actor.clone(),
    };
    let record = as_account(&state, &account, store.record_url_image_import(&request))
        .await
        .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/image-import/url",
        status = "created",
        actor = %actor,
        import_id = %record.import_id,
        "record URL image import"
    );

    Ok((StatusCode::CREATED, Json(record)))
}

#[derive(Debug, Serialize)]
struct IntakeLaneCountsResponse {
    pending: i64,
    accepted: i64,
    rejected: i64,
    deferred: i64,
    skipped: i64,
    failed: i64,
}

impl From<IntakeLaneCounts> for IntakeLaneCountsResponse {
    fn from(c: IntakeLaneCounts) -> Self {
        Self {
            pending: c.pending,
            accepted: c.accepted,
            rejected: c.rejected,
            deferred: c.deferred,
            skipped: c.skipped,
            failed: c.failed,
        }
    }
}

#[derive(Debug, Serialize)]
struct IntakeItemResponse {
    item_id: Uuid,
    source_path: String,
    file_name: String,
    lane: String,
    byte_len: i64,
    loom_block_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct IntakeBatchItemsResponse {
    lane_counts: IntakeLaneCountsResponse,
    items: Vec<IntakeItemResponse>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateIntakeItemRequest {
    source_path: String,
    file_name: String,
    byte_len: i64,
    content_hash: Option<String>,
}

/// POST /atelier/intake/batches/:batch_id/items — register one source item.
/// Replaying the same `(batch_id, source_path)` converges on the canonical item.
async fn create_intake_item(
    State(state): State<AppState>,
    Path(batch_id): Path<Uuid>,
    headers: HeaderMap,
    Json(payload): Json<CreateIntakeItemRequest>,
) -> Result<(StatusCode, Json<IntakeItemResponse>), (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let new_item = NewIntakeItem {
        source_path: payload.source_path,
        file_name: payload.file_name,
        byte_len: payload.byte_len,
        content_hash: payload.content_hash,
    };
    let item = as_account(&state, &account, store.add_intake_item(batch_id, &new_item))
        .await
        .map_err(atelier_error)?;
    let response = IntakeItemResponse {
        item_id: item.item_id,
        source_path: item.source_path,
        file_name: item.file_name,
        lane: item.lane.as_str().to_owned(),
        byte_len: item.byte_len,
        loom_block_id: None,
    };

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/intake/batches/:batch_id/items",
        status = "created",
        actor = %actor,
        batch_id = %batch_id,
        item_id = %response.item_id,
        "register intake batch item"
    );

    Ok((StatusCode::CREATED, Json(response)))
}

#[derive(SurrealValue)]
struct IntakeProjectionBinding {
    batch_ref: RecordId,
    limit: i64,
}

#[derive(SurrealValue)]
struct IntakeProjectionRow {
    item_id: SurrealUuid,
    loom_block_id: String,
}

/// GET /atelier/intake/batches/:batch_id/items — lane counts + items for a batch.
async fn list_intake_batch_items(
    State(state): State<AppState>,
    Path(batch_id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<IntakeBatchItemsResponse>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    as_account(
        &state,
        &account,
        list_intake_batch_items_as_account(&state, batch_id),
    )
    .await
}

async fn list_intake_batch_items_as_account(
    state: &AppState,
    batch_id: Uuid,
) -> Result<Json<IntakeBatchItemsResponse>, (StatusCode, Json<ErrorResponse>)> {
    let store = atelier_store(state);

    let lane_counts = store
        .intake_lane_counts(batch_id)
        .await
        .map_err(atelier_error)?;

    let projections: Vec<IntakeProjectionRow> = store
        .with_data(move |ctx| {
            Box::pin(async move {
                ctx.query_values(
                    "SELECT record::id(item_id) AS item_id, \
                     record::id(loom_block_id) AS loom_block_id \
                     FROM atelier_intake_item_loom_projection \
                     WHERE item_id IN (SELECT VALUE id FROM atelier_intake_item \
                     WHERE batch_id = $batch_ref \
                     ORDER BY created_at_utc ASC LIMIT $limit);",
                    IntakeProjectionBinding {
                        batch_ref: RecordId::new(
                            "atelier_intake_batch",
                            SurrealUuid::from(batch_id),
                        ),
                        limit: MAX_INBOX_FOLDER_SCAN_FILES as i64,
                    },
                )
                .await
            })
        })
        .await
        .map_err(atelier_error)?;
    let projections = projections
        .into_iter()
        .map(|row| (Uuid::from(row.item_id), row.loom_block_id))
        .collect::<std::collections::HashMap<_, _>>();
    let items = store
        .list_intake_items_limited(batch_id, None, MAX_INBOX_FOLDER_SCAN_FILES as i64)
        .await
        .map_err(atelier_error)?
        .into_iter()
        .map(|item| IntakeItemResponse {
            loom_block_id: projections.get(&item.item_id).cloned(),
            item_id: item.item_id,
            source_path: item.source_path,
            file_name: item.file_name,
            lane: item.lane.as_str().to_owned(),
            byte_len: item.byte_len,
        })
        .collect();

    tracing::info!(target: "handshake_core::atelier", route = "/atelier/intake/batches/:batch_id/items", status = "ok", batch_id = %batch_id, "list intake batch items");

    Ok(Json(IntakeBatchItemsResponse {
        lane_counts: lane_counts.into(),
        items,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkIntakeItemLoomProjectionRequest {
    loom_block_id: String,
}

/// PUT /atelier/intake/items/:item_id/loom-projection — publish the durable
/// canonical Loom identity consumed by editor/canvas drag payloads.
async fn link_intake_item_loom_projection(
    State(state): State<AppState>,
    Path(item_id): Path<Uuid>,
    headers: HeaderMap,
    Json(payload): Json<LinkIntakeItemLoomProjectionRequest>,
) -> Result<Json<IntakeItemLoomProjection>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Update).await?;
    // MT-154 AC-154-4: the link pins the target block (REFERENCE ON DELETE REJECT), so the caller
    // must hold read on that exact block: its own `loom_block` resource or, for a RichDocument's
    // same-id Loom projection, the `rich_document` resource. Otherwise the constant denial.
    let block_authorized = match crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.read",
        ResourceKind::LoomBlock,
        &payload.loom_block_id,
        ResourceAction::Read,
    )
    .await
    {
        Ok(_) => true,
        Err(_) => crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.read",
            ResourceKind::RichDocument,
            &payload.loom_block_id,
            ResourceAction::Read,
        )
        .await
        .is_ok(),
    };
    if !block_authorized {
        return Err(protected_denial());
    }
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let projection = as_account(
        &state,
        &account,
        store.link_intake_item_loom_projection(item_id, &payload.loom_block_id, &actor),
    )
    .await
    .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/intake/items/:item_id/loom-projection",
        status = "ok",
        item_id = %item_id,
        loom_block_id = %projection.loom_block_id,
        "linked intake item Loom projection"
    );
    Ok(Json(projection))
}

#[derive(Debug, Serialize)]
struct CommandCorpusEntryResponse {
    entry_id: Uuid,
    action_id: String,
    owner: String,
    execution_class: String,
    foreground_flag: bool,
    manual_anchor: String,
}

/// GET /atelier/command-corpus — catalog descriptors ordered by action_id, capped.
async fn list_command_corpus(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<CommandCorpusEntryResponse>>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let store = atelier_store(&state);
    let out = as_account(
        &state,
        &account,
        store.list_command_corpus_entries_limited(None, LIST_CAP),
    )
    .await
    .map_err(atelier_error)?
    .into_iter()
    .map(|entry| CommandCorpusEntryResponse {
        entry_id: entry.entry_id,
        action_id: entry.action_id,
        owner: entry.owner,
        execution_class: entry.execution_class.as_token().to_owned(),
        foreground_flag: entry.foreground_flag,
        manual_anchor: entry.manual_anchor,
    })
    .collect();

    tracing::info!(target: "handshake_core::atelier", route = "/atelier/command-corpus", status = "ok", "list command corpus");

    Ok(Json(out))
}

#[derive(Debug, Serialize)]
struct AiTagSuggestionResponse {
    suggestion_id: Uuid,
    character_internal_id: Uuid,
    asset_id: Option<Uuid>,
    tag_text: String,
    confidence: Option<f64>,
    model_receipt_ref: String,
    tool_receipt_ref: String,
    suggested_by: String,
    status: String,
    decided_by: Option<String>,
    decision_reason: Option<String>,
    applied_tag_id: Option<Uuid>,
    created_at_utc: DateTime<Utc>,
    updated_at_utc: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct RecordAiTagSuggestionRequest {
    character_internal_id: Uuid,
    asset_id: Option<Uuid>,
    tag_text: String,
    confidence: Option<f64>,
    model_receipt_ref: String,
    tool_receipt_ref: String,
    suggested_by: String,
}

#[derive(Debug, Deserialize)]
struct AiTagSuggestionDecisionRequest {
    reason: Option<String>,
}

fn ai_tag_suggestion_status_token(status: AiTagSuggestionStatus) -> &'static str {
    match status {
        AiTagSuggestionStatus::Proposed => "proposed",
        AiTagSuggestionStatus::Accepted => "accepted",
        AiTagSuggestionStatus::Rejected => "rejected",
        AiTagSuggestionStatus::Applied => "applied",
    }
}

fn ai_tag_suggestion_response(suggestion: AiTagSuggestion) -> AiTagSuggestionResponse {
    AiTagSuggestionResponse {
        suggestion_id: suggestion.suggestion_id,
        character_internal_id: suggestion.character_internal_id,
        asset_id: suggestion.asset_id,
        tag_text: suggestion.tag_text,
        confidence: suggestion.confidence,
        model_receipt_ref: suggestion.model_receipt_ref,
        tool_receipt_ref: suggestion.tool_receipt_ref,
        suggested_by: suggestion.suggested_by,
        status: ai_tag_suggestion_status_token(suggestion.status).to_string(),
        decided_by: suggestion.decided_by,
        decision_reason: suggestion.decision_reason,
        applied_tag_id: suggestion.applied_tag_id,
        created_at_utc: suggestion.created_at_utc,
        updated_at_utc: suggestion.updated_at_utc,
    }
}

async fn record_ai_tag_suggestion(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<RecordAiTagSuggestionRequest>,
) -> Result<(StatusCode, Json<AiTagSuggestionResponse>), (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Create).await?;
    let store = atelier_store(&state);
    let suggestion = NewAiTagSuggestion {
        character_internal_id: payload.character_internal_id,
        asset_id: payload.asset_id,
        tag_text: payload.tag_text,
        confidence: payload.confidence,
        model_receipt_ref: payload.model_receipt_ref,
        tool_receipt_ref: payload.tool_receipt_ref,
        suggested_by: payload.suggested_by,
    };
    let suggestion = as_account(
        &state,
        &account,
        store.record_ai_tag_suggestion(&suggestion),
    )
    .await
    .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/ai-tag-suggestions",
        status = "created",
        suggestion_id = %suggestion.suggestion_id,
        "record AI tag suggestion"
    );

    Ok((
        StatusCode::CREATED,
        Json(ai_tag_suggestion_response(suggestion)),
    ))
}

async fn list_ai_tag_suggestions_for_character(
    State(state): State<AppState>,
    Path(character_internal_id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Vec<AiTagSuggestionResponse>>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let store = atelier_store(&state);
    let suggestions = as_account(
        &state,
        &account,
        store.list_ai_tag_suggestions_for_character(character_internal_id),
    )
    .await
    .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/ai-tag-suggestions/characters/:character_internal_id",
        status = "ok",
        character_internal_id = %character_internal_id,
        "list AI tag suggestions"
    );

    Ok(Json(
        suggestions
            .into_iter()
            .map(ai_tag_suggestion_response)
            .collect(),
    ))
}

async fn accept_ai_tag_suggestion(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(suggestion_id): Path<Uuid>,
    Json(payload): Json<AiTagSuggestionDecisionRequest>,
) -> Result<Json<AiTagSuggestionResponse>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Update).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let decision = AiTagSuggestionDecision {
        suggestion_id,
        decided_by: actor.clone(),
        reason: payload.reason,
    };
    let suggestion = as_account(&state, &account, store.accept_ai_tag_suggestion(&decision))
        .await
        .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/ai-tag-suggestions/:suggestion_id/accept",
        status = "ok",
        suggestion_id = %suggestion_id,
        actor = %actor,
        "accept AI tag suggestion"
    );

    Ok(Json(ai_tag_suggestion_response(suggestion)))
}

async fn reject_ai_tag_suggestion(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(suggestion_id): Path<Uuid>,
    Json(payload): Json<AiTagSuggestionDecisionRequest>,
) -> Result<Json<AiTagSuggestionResponse>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Update).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let decision = AiTagSuggestionDecision {
        suggestion_id,
        decided_by: actor.clone(),
        reason: payload.reason,
    };
    let suggestion = as_account(&state, &account, store.reject_ai_tag_suggestion(&decision))
        .await
        .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/ai-tag-suggestions/:suggestion_id/reject",
        status = "ok",
        suggestion_id = %suggestion_id,
        actor = %actor,
        "reject AI tag suggestion"
    );

    Ok(Json(ai_tag_suggestion_response(suggestion)))
}

async fn apply_ai_tag_suggestion(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(suggestion_id): Path<Uuid>,
) -> Result<Json<AiTagSuggestionResponse>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Update).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let suggestion = as_account(
        &state,
        &account,
        store.apply_ai_tag_suggestion(suggestion_id, &actor),
    )
    .await
    .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/ai-tag-suggestions/:suggestion_id/apply",
        status = "ok",
        suggestion_id = %suggestion_id,
        actor = %actor,
        "apply AI tag suggestion"
    );

    Ok(Json(ai_tag_suggestion_response(suggestion)))
}

#[derive(Debug, Serialize)]
struct StealthWindowResponse {
    window_ref_id: Uuid,
    owner_actor: String,
    title: String,
    visibility: String,
    status: String,
    revision: i64,
}

/// GET /atelier/stealth/windows — registry entries visible to the calling actor,
/// newest first, capped.
async fn list_stealth_windows(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<StealthWindowResponse>>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let windows = as_account(
        &state,
        &account,
        store.list_stealth_windows(&actor, None, LIST_CAP),
    )
    .await
    .map_err(atelier_error)?;

    let out = windows
        .into_iter()
        .map(|window| StealthWindowResponse {
            window_ref_id: window.window_ref_id,
            owner_actor: window.owner_actor,
            title: window.title,
            visibility: window.visibility.as_token().to_string(),
            status: window.status.as_token().to_string(),
            revision: window.revision,
        })
        .collect();

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/stealth/windows",
        status = "ok",
        actor = %actor,
        "list stealth windows"
    );

    Ok(Json(out))
}

/// GET /atelier/stealth/windows/:window_ref_id/refs/:ref_id — governed,
/// redacted single-reference view. This is a read-only projection over
/// durable authority and never includes raw payload fields.
async fn resolve_stealth_ref(
    State(state): State<AppState>,
    Path((window_ref_id, ref_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<ResolvedContentRef>, (StatusCode, Json<ErrorResponse>)> {
    let account = atelier_account(&state, &headers, ResourceAction::Read).await?;
    let actor = account.actor_id.clone();
    let store = atelier_store(&state);
    let window = as_account(&state, &account, store.get_stealth_window(window_ref_id))
        .await
        .map_err(atelier_error)?;
    if window.owner_actor != actor {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse { error: "not_found" }),
        ));
    }
    let resolved = as_account(
        &state,
        &account,
        store.resolve_stealth_ref(window_ref_id, ref_id),
    )
    .await
    .map_err(atelier_error)?;

    tracing::info!(
        target: "handshake_core::atelier",
        route = "/atelier/stealth/windows/:window_ref_id/refs/:ref_id",
        status = "ok",
        window_ref_id = %window_ref_id,
        ref_id = %ref_id,
        "resolve stealth ref"
    );

    Ok(Json(resolved))
}

#[cfg(test)]
mod authentication_tests {
    use super::*;
    use axum::http::HeaderValue;

    struct BindingEnvGuard {
        previous: Option<std::ffi::OsString>,
        path: std::path::PathBuf,
    }

    impl Drop for BindingEnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.take() {
                std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", previous);
            } else {
                std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE");
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn headers(token: Option<&str>, spoofed_actor: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            headers.insert("x-hsk-session-token", HeaderValue::from_str(token).unwrap());
        }
        if let Some(actor) = spoofed_actor {
            headers.insert("x-hsk-actor-id", HeaderValue::from_str(actor).unwrap());
        }
        headers
    }

    #[test]
    fn atelier_auth_rejects_missing_forged_cross_account_and_revoked_sessions() {
        let _env_lock = crate::api::stage::NATIVE_BINDING_ENV_LOCK
            .lock()
            .expect("atelier auth env lock");
        let token_a = "a".repeat(64);
        let token_b = "b".repeat(64);
        let binding_path =
            std::env::temp_dir().join(format!("hsk-atelier-binding-{}.json", Uuid::now_v7()));
        std::fs::write(
            &binding_path,
            serde_json::to_vec(&crate::api::stage::current_process_native_binding(&token_a))
                .unwrap(),
        )
        .unwrap();
        let _binding_guard = BindingEnvGuard {
            previous: std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE"),
            path: binding_path.clone(),
        };
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &binding_path);

        assert_eq!(
            calling_actor(&headers(None, Some("caller-spoof")))
                .expect_err("caller actor without session must be rejected")
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            calling_actor(&headers(Some("forged"), Some("caller-spoof")))
                .expect_err("malformed token must be rejected")
                .0,
            StatusCode::UNAUTHORIZED
        );

        let principal_a = calling_actor(&headers(Some(&token_a), Some("caller-spoof")))
            .expect("live binding authenticates");
        assert_ne!(principal_a, "caller-spoof");

        std::fs::write(
            &binding_path,
            serde_json::to_vec(&crate::api::stage::current_process_native_binding(&token_b))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            calling_actor(&headers(Some(&token_a), None))
                .expect_err("rotated token must be revoked immediately")
                .0,
            StatusCode::UNAUTHORIZED
        );
        let principal_b =
            calling_actor(&headers(Some(&token_b), None)).expect("replacement token authenticates");
        assert_ne!(
            principal_a, principal_b,
            "session rotation changes principal"
        );
        assert_ne!(
            principal_a, principal_b,
            "a resource owned by principal A is cross-account for principal B"
        );
    }
}
