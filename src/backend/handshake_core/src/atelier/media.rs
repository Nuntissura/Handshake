//! Media assets / DAM (MT-015): media identity, provenance, and content-hash
//! dedup. Bytes live in the ArtifactStore (`artifact_ref`), never on random
//! filesystem paths and never in `.GOV`. Identity is stable across file moves.

use crate::storage::artifacts::{
    artifact_root_rel, read_artifact_manifest, read_file_artifact_with_manifest,
    resolve_workspace_root, validate_artifact_content_hash, ArtifactError, ArtifactLayer,
    ArtifactManifest, ArtifactPayloadKind,
};
use crate::storage::surreal::keyed_lock::LockKey;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::PathBuf;
use surrealdb::types::{Datetime, RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

use super::{
    atelier_event_sql, event_family, reject_legacy_runtime_ref, AtelierError, AtelierResult,
    AtelierStore,
};

/// A media asset's catalog row, payload bytes, and ArtifactStore manifest.
/// [`AtelierStore::read_media_asset_bytes`] returns this value only after verifying that the
/// catalog row, manifest, and on-disk payload agree on content hash and size.
#[derive(Clone, Debug)]
pub struct MediaAssetBytes {
    pub asset: MediaAsset,
    pub manifest: ArtifactManifest,
    pub bytes: Vec<u8>,
}

/// Why a media asset's bytes could not be served. Distinguished so an HTTP surface can map a missing
/// payload to 404 while every integrity failure stays a hard 500 (never a partial or empty 200).
#[derive(Debug, thiserror::Error)]
pub enum MediaAssetBytesError {
    #[error("media asset row is not bound to a native ArtifactStore payload: {0}")]
    Validation(String),
    #[error("media asset payload or manifest is missing from ArtifactStore")]
    PayloadMissing,
    #[error("media asset row content_hash does not match the ArtifactStore manifest")]
    CatalogManifestMismatch,
    #[error("media asset payload is a bundle, not a byte-servable single file")]
    NotSingleFile,
    #[error("media asset payload failed ArtifactStore integrity validation: {0}")]
    Artifact(ArtifactError),
    #[error(transparent)]
    Store(AtelierError),
}

pub const MEDIA_ARTIFACT_MANIFEST_SCHEMA: &str = "hsk.atelier.media_artifact_manifest@1";
pub const MEDIA_ORIGINAL_RETENTION_CLASS: &str = "atelier.media.original.retained";
const INVALID_LEGACY_ARTIFACT_REF_STATE: &str = "invalid_legacy_artifact_ref";
const INVALID_LEGACY_ARTIFACT_REF_REASON: &str =
    "legacy artifact_ref is not a native ArtifactStore payload handle";
const INVALID_ARTIFACT_STORE_BINDING_STATE: &str = "invalid_artifact_store_binding";
const INVALID_ARTIFACT_STORE_BINDING_REASON: &str =
    "artifact_ref could not be validated against ArtifactStore";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaAsset {
    pub asset_id: Uuid,
    pub content_hash: String,
    pub mime: String,
    pub byte_len: i64,
    pub source_provenance: Option<String>,
    pub artifact_ref: String,
    pub retention_class: String,
    pub artifact_manifest: serde_json::Value,
    pub created_at_utc: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct NewMediaAsset {
    pub content_hash: String,
    pub mime: String,
    pub byte_len: i64,
    pub source_provenance: Option<String>,
    pub artifact_ref: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaSourceProvenanceRefs {
    pub asset_id: Uuid,
    pub source_url_ref: Option<String>,
    pub source_path_ref: Option<String>,
    pub source_note_ref: Option<String>,
    pub contact_sheet_ref: Option<String>,
    pub task_ref: Option<String>,
    pub run_ref: Option<String>,
    pub updated_by: String,
    pub updated_at_utc: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaReviewMetadata {
    pub asset_id: Uuid,
    pub favorite: bool,
    pub rating: i16,
    pub frontpage: bool,
    pub carousel: bool,
    pub notes: Option<String>,
    pub review_status: String,
    pub updated_by: String,
    pub updated_at_utc: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum MediaDerivativeKind {
    Thumbnail,
    Proxy,
    PhotoStudioSkeleton,
}

impl MediaDerivativeKind {
    pub fn as_token(self) -> &'static str {
        match self {
            MediaDerivativeKind::Thumbnail => "thumbnail",
            MediaDerivativeKind::Proxy => "proxy",
            MediaDerivativeKind::PhotoStudioSkeleton => "photo_studio_skeleton",
        }
    }

    fn from_token(value: &str) -> AtelierResult<Self> {
        match value {
            "thumbnail" => Ok(MediaDerivativeKind::Thumbnail),
            "proxy" => Ok(MediaDerivativeKind::Proxy),
            "photo_studio_skeleton" => Ok(MediaDerivativeKind::PhotoStudioSkeleton),
            other => Err(AtelierError::Validation(format!(
                "unsupported media derivative kind: {other}"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum MediaDerivativeStatus {
    Pending,
    Generating,
    Generated,
    RetryableError,
    Failed,
}

impl MediaDerivativeStatus {
    pub fn as_token(self) -> &'static str {
        match self {
            MediaDerivativeStatus::Pending => "pending",
            MediaDerivativeStatus::Generating => "generating",
            MediaDerivativeStatus::Generated => "generated",
            MediaDerivativeStatus::RetryableError => "retryable_error",
            MediaDerivativeStatus::Failed => "failed",
        }
    }

    fn from_token(value: &str) -> AtelierResult<Self> {
        match value {
            "pending" => Ok(MediaDerivativeStatus::Pending),
            "generating" => Ok(MediaDerivativeStatus::Generating),
            "generated" => Ok(MediaDerivativeStatus::Generated),
            "retryable_error" => Ok(MediaDerivativeStatus::RetryableError),
            "failed" => Ok(MediaDerivativeStatus::Failed),
            other => Err(AtelierError::Validation(format!(
                "unsupported media derivative status: {other}"
            ))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaDerivative {
    pub derivative_id: Uuid,
    pub asset_id: Uuid,
    pub derivative_kind: MediaDerivativeKind,
    pub target_width: i32,
    pub target_height: i32,
    pub format: String,
    pub status: MediaDerivativeStatus,
    pub artifact_ref: Option<String>,
    pub artifact_manifest_ref: Option<String>,
    pub mime: Option<String>,
    pub byte_len: Option<i64>,
    pub requested_by: String,
    pub updated_by: String,
    pub attempt_count: i64,
    pub retry_count: i64,
    pub last_error_code: Option<String>,
    pub last_error_ref: Option<String>,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct MediaDerivativeRequest {
    pub asset_id: Uuid,
    pub derivative_kind: MediaDerivativeKind,
    pub target_width: i32,
    pub target_height: i32,
    pub format: String,
    pub requested_by: String,
}

#[derive(Clone, Debug)]
pub struct MediaDerivativeGenerated {
    pub derivative_id: Uuid,
    pub artifact_ref: String,
    pub artifact_manifest_ref: String,
    pub mime: String,
    pub byte_len: i64,
    pub updated_by: String,
}

#[derive(SurrealValue)]
struct MediaAssetRow {
    asset_id: SurrealUuid,
    content_hash: String,
    mime: String,
    byte_len: i64,
    source_provenance: Option<String>,
    artifact_ref: String,
    retention_class: String,
    artifact_manifest: serde_json::Value,
    created_at_utc: Datetime,
}

impl From<MediaAssetRow> for MediaAsset {
    fn from(row: MediaAssetRow) -> Self {
        Self {
            asset_id: row.asset_id.into(),
            content_hash: row.content_hash,
            mime: row.mime,
            byte_len: row.byte_len,
            source_provenance: row.source_provenance,
            artifact_ref: row.artifact_ref,
            retention_class: row.retention_class,
            artifact_manifest: row.artifact_manifest,
            created_at_utc: row.created_at_utc.into(),
        }
    }
}

#[derive(SurrealValue)]
struct MediaSourceProvenanceRefsRow {
    asset_id: SurrealUuid,
    source_url_ref: Option<String>,
    source_path_ref: Option<String>,
    source_note_ref: Option<String>,
    contact_sheet_ref: Option<String>,
    task_ref: Option<String>,
    run_ref: Option<String>,
    updated_by: String,
    updated_at_utc: Datetime,
}

impl From<MediaSourceProvenanceRefsRow> for MediaSourceProvenanceRefs {
    fn from(row: MediaSourceProvenanceRefsRow) -> Self {
        Self {
            asset_id: row.asset_id.into(),
            source_url_ref: row.source_url_ref,
            source_path_ref: row.source_path_ref,
            source_note_ref: row.source_note_ref,
            contact_sheet_ref: row.contact_sheet_ref,
            task_ref: row.task_ref,
            run_ref: row.run_ref,
            updated_by: row.updated_by,
            updated_at_utc: row.updated_at_utc.into(),
        }
    }
}

#[derive(SurrealValue)]
struct MediaReviewMetadataRow {
    asset_id: SurrealUuid,
    favorite: bool,
    rating: i64,
    frontpage: bool,
    carousel: bool,
    notes: Option<String>,
    review_status: String,
    updated_by: String,
    updated_at_utc: Datetime,
}

impl TryFrom<MediaReviewMetadataRow> for MediaReviewMetadata {
    type Error = AtelierError;

    fn try_from(row: MediaReviewMetadataRow) -> AtelierResult<Self> {
        Ok(Self {
            asset_id: row.asset_id.into(),
            favorite: row.favorite,
            rating: i16::try_from(row.rating).map_err(|_| {
                AtelierError::Internal(format!("persisted media rating {} exceeds i16", row.rating))
            })?,
            frontpage: row.frontpage,
            carousel: row.carousel,
            notes: row.notes,
            review_status: row.review_status,
            updated_by: row.updated_by,
            updated_at_utc: row.updated_at_utc.into(),
        })
    }
}

#[derive(SurrealValue)]
struct MediaDerivativeRow {
    derivative_id: SurrealUuid,
    asset_id: SurrealUuid,
    derivative_kind: String,
    target_width: i64,
    target_height: i64,
    format: String,
    status: String,
    artifact_ref: Option<String>,
    artifact_manifest_ref: Option<String>,
    mime: Option<String>,
    byte_len: Option<i64>,
    requested_by: String,
    updated_by: String,
    attempt_count: i64,
    retry_count: i64,
    last_error_code: Option<String>,
    last_error_ref: Option<String>,
    created_at_utc: Datetime,
    updated_at_utc: Datetime,
}

impl TryFrom<MediaDerivativeRow> for MediaDerivative {
    type Error = AtelierError;

    fn try_from(row: MediaDerivativeRow) -> AtelierResult<Self> {
        let kind = row.derivative_kind;
        let status = row.status;
        Ok(MediaDerivative {
            derivative_id: row.derivative_id.into(),
            asset_id: row.asset_id.into(),
            derivative_kind: MediaDerivativeKind::from_token(&kind)?,
            target_width: i32::try_from(row.target_width).map_err(|_| {
                AtelierError::Internal("persisted derivative width exceeds i32".into())
            })?,
            target_height: i32::try_from(row.target_height).map_err(|_| {
                AtelierError::Internal("persisted derivative height exceeds i32".into())
            })?,
            format: row.format,
            status: MediaDerivativeStatus::from_token(&status)?,
            artifact_ref: row.artifact_ref,
            artifact_manifest_ref: row.artifact_manifest_ref,
            mime: row.mime,
            byte_len: row.byte_len,
            requested_by: row.requested_by,
            updated_by: row.updated_by,
            attempt_count: row.attempt_count,
            retry_count: row.retry_count,
            last_error_code: row.last_error_code,
            last_error_ref: row.last_error_ref,
            created_at_utc: row.created_at_utc.into(),
            updated_at_utc: row.updated_at_utc.into(),
        })
    }
}

macro_rules! media_asset_select {
    () => {
        "asset_id, content_hash, mime, byte_len, source_provenance, artifact_ref, \
         retention_class, artifact_manifest, created_at_utc"
    };
}

macro_rules! provenance_select {
    () => {
        "record::id(asset_id) AS asset_id, source_url_ref, source_path_ref, source_note_ref, \
         contact_sheet_ref, task_ref, run_ref, updated_by, updated_at_utc"
    };
}

macro_rules! derivative_select {
    () => {
        "derivative_id, record::id(asset_id) AS asset_id, derivative_kind, target_width, \
         target_height, format, status, artifact_ref, artifact_manifest_ref, mime, byte_len, \
         requested_by, updated_by, attempt_count, retry_count, last_error_code, last_error_ref, \
         created_at_utc, updated_at_utc"
    };
}

macro_rules! review_metadata_select {
    () => {
        "record::id(asset_id) AS asset_id, favorite, rating, frontpage, carousel, notes, \
         review_status, updated_by, updated_at_utc"
    };
}

#[derive(SurrealValue)]
struct AssetIdBinding {
    asset_id: SurrealUuid,
}

#[derive(SurrealValue)]
struct AssetRefBinding {
    asset_ref: RecordId,
}

#[derive(SurrealValue)]
struct ContentHashBinding {
    content_hash: String,
}

#[derive(Clone, SurrealValue)]
struct MaterializeMediaAssetBindings {
    asset_rid: RecordId,
    asset_id: SurrealUuid,
    content_hash: String,
    mime: String,
    byte_len: i64,
    source_provenance: Option<String>,
    artifact_ref: String,
    retention_class: String,
    artifact_manifest: serde_json::Value,
}

#[derive(Clone, SurrealValue)]
struct UpgradeMediaAssetBindings {
    asset_rid: RecordId,
    expected_artifact_ref: String,
    mime: String,
    byte_len: i64,
    source_provenance: Option<String>,
    artifact_ref: String,
    retention_class: String,
    artifact_manifest: serde_json::Value,
}

#[derive(SurrealValue)]
struct RepairManifestBindings {
    asset_rid: RecordId,
    retention_class: String,
    artifact_manifest: serde_json::Value,
}

#[derive(Clone, SurrealValue)]
struct RequestDerivativeBindings {
    derivative_rid: RecordId,
    derivative_id: SurrealUuid,
    asset_ref: RecordId,
    derivative_kind: String,
    target_width: i64,
    target_height: i64,
    format: String,
    requested_by: String,
}

#[derive(SurrealValue)]
struct FindDerivativeBindings {
    asset_ref: RecordId,
    derivative_kind: String,
    target_width: i64,
    target_height: i64,
    format: String,
}

#[derive(SurrealValue)]
struct DerivativeAssetBinding {
    asset_ref: RecordId,
}

#[derive(Clone, SurrealValue)]
struct DerivativeTransitionBindings {
    derivative_rid: RecordId,
    expected_statuses: Vec<String>,
    status: String,
    requested_by: Option<String>,
    updated_by: String,
    artifact_ref: Option<String>,
    artifact_manifest_ref: Option<String>,
    mime: Option<String>,
    byte_len: Option<i64>,
    last_error_code: Option<String>,
    last_error_ref: Option<String>,
    increment_attempt: bool,
    increment_retry: bool,
}

#[derive(SurrealValue)]
struct DerivativeIdBinding {
    derivative_id: SurrealUuid,
}

#[derive(SurrealValue)]
struct DerivativeStateRow {
    status: String,
    format: String,
}

const MATERIALIZE_MEDIA_ASSET_STATEMENT: &str = concat!(
    "RETURN { IF array::len((SELECT VALUE id FROM atelier_media_asset WHERE content_hash = $domain.content_hash AND owner_account_id = $auth.account_id LIMIT 1)) > 0 { RETURN NONE; }; ",
    atelier_event_sql!(),
    " CREATE $domain.asset_rid CONTENT { asset_id: $domain.asset_id, \
       content_hash: $domain.content_hash, mime: $domain.mime, byte_len: $domain.byte_len, \
       source_provenance: $domain.source_provenance, artifact_ref: $domain.artifact_ref, \
       retention_class: $domain.retention_class, artifact_manifest: $domain.artifact_manifest }; \
     RETURN (SELECT ",
    media_asset_select!(),
    " FROM atelier_media_asset WHERE content_hash = $domain.content_hash \
       AND owner_account_id = $auth.account_id LIMIT 1); };"
);

const UPGRADE_MEDIA_ASSET_STATEMENT: &str = concat!(
    "RETURN { LET $current = (SELECT VALUE artifact_ref FROM $domain.asset_rid)[0]; \
     IF $current != $domain.expected_artifact_ref { RETURN NONE; }; ",
    atelier_event_sql!(),
    " UPDATE $domain.asset_rid SET mime = $domain.mime, byte_len = $domain.byte_len, \
       source_provenance = $domain.source_provenance, artifact_ref = $domain.artifact_ref, \
       retention_class = $domain.retention_class, artifact_manifest = $domain.artifact_manifest; \
     RETURN (SELECT ",
    media_asset_select!(),
    " FROM $domain.asset_rid); };"
);

const REQUEST_DERIVATIVE_STATEMENT: &str = concat!(
    "RETURN { ",
    atelier_event_sql!(),
    " CREATE $domain.derivative_rid CONTENT { derivative_id: $domain.derivative_id, \
       asset_id: $domain.asset_ref, derivative_kind: $domain.derivative_kind, \
       target_width: $domain.target_width, target_height: $domain.target_height, \
       format: $domain.format, status: 'pending', requested_by: $domain.requested_by, \
       updated_by: $domain.requested_by }; \
     RETURN (SELECT ",
    derivative_select!(),
    " FROM $domain.derivative_rid); };"
);

const MARK_DERIVATIVE_GENERATING_STATEMENT: &str = concat!(
    "RETURN { LET $current = (SELECT VALUE status FROM $domain.derivative_rid)[0]; \
     IF $current NOT IN $domain.expected_statuses { RETURN NONE; }; ",
    atelier_event_sql!(),
    " UPDATE $domain.derivative_rid SET status = 'generating', updated_by = $domain.updated_by, \
       updated_at_utc = time::now(); RETURN (SELECT ",
    derivative_select!(),
    " FROM $domain.derivative_rid); };"
);

const MARK_DERIVATIVE_GENERATED_STATEMENT: &str = concat!(
    "RETURN { LET $current = (SELECT status, format FROM $domain.derivative_rid)[0]; \
     IF $current.status != 'generating' { RETURN NONE; }; \
     IF !(( $current.format = 'png' AND $domain.mime = 'image/png') OR \
          ( $current.format = 'jpeg' AND $domain.mime = 'image/jpeg')) { RETURN NONE; }; ",
    atelier_event_sql!(),
    " UPDATE $domain.derivative_rid SET status = 'generated', updated_by = $domain.updated_by, \
       artifact_ref = $domain.artifact_ref, artifact_manifest_ref = $domain.artifact_manifest_ref, \
       mime = $domain.mime, byte_len = $domain.byte_len, last_error_code = NONE, \
       last_error_ref = NONE, updated_at_utc = time::now(); RETURN (SELECT ",
    derivative_select!(),
    " FROM $domain.derivative_rid); };"
);

fn validate_artifact_ref(artifact_ref: &str) -> AtelierResult<()> {
    let trimmed = artifact_ref.trim();
    if trimmed.is_empty() || trimmed != artifact_ref {
        return Err(AtelierError::Validation(
            "artifact_ref must not be empty or padded".into(),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("artifact://") {
        return Err(AtelierError::Validation(
            "media artifact_ref must be an ArtifactStore handle (artifact://...)".into(),
        ));
    }

    let body = &trimmed["artifact://".len()..];
    let first_segment = body
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if lower.contains(".gov")
        || body.is_empty()
        || body.starts_with('/')
        || body.contains(':')
        || body.contains("..")
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_whitespace)
        || first_segment == "localhost"
        || first_segment == "0.0.0.0"
        || first_segment == "::1"
        || first_segment == "[::1]"
        || first_segment.starts_with("127.")
    {
        return Err(AtelierError::Validation(
            "media artifact_ref must be a native ArtifactStore handle, not a filesystem, URL, network host, whitespace, drive-letter, traversal, or .GOV path".into(),
        ));
    }
    Ok(())
}

pub(crate) fn normalized_sha256_hex(content_hash: &str) -> AtelierResult<&str> {
    let hash = content_hash.trim();
    if hash != content_hash {
        return Err(AtelierError::Validation(
            "content_hash must not be padded".into(),
        ));
    }
    let hex = hash.strip_prefix("sha256:").unwrap_or(hash);
    if hex.len() != 64 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(AtelierError::Validation(
            "content_hash must be sha256:<64 hex> or bare 64 hex".into(),
        ));
    }
    Ok(hex)
}

fn validate_sha256_content_hash(content_hash: &str) -> AtelierResult<()> {
    normalized_sha256_hex(content_hash).map(|_| ())
}

pub(crate) fn canonical_sha256_content_hash(content_hash: &str) -> AtelierResult<String> {
    Ok(normalized_sha256_hex(content_hash)?.to_ascii_lowercase())
}

fn validated_source_provenance(source_provenance: &Option<String>) -> AtelierResult<&str> {
    let Some(source) = source_provenance.as_deref() else {
        return Err(AtelierError::Validation(
            "source_provenance is required for media materialization".into(),
        ));
    };
    let trimmed = source.trim();
    if trimmed.is_empty() || trimmed != source {
        return Err(AtelierError::Validation(
            "source_provenance must not be empty or padded".into(),
        ));
    }
    reject_legacy_runtime_ref("source_provenance", source)?;
    Ok(source)
}

fn sha256_ref(text: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(text.as_bytes())))
}

fn require_derivative_actor<'a>(field: &str, value: &'a str) -> AtelierResult<&'a str> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AtelierError::Validation(format!(
            "{field} must not be empty"
        )));
    }
    Ok(value)
}

fn validate_derivative_dimensions(width: i32, height: i32) -> AtelierResult<()> {
    if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
        return Err(AtelierError::Validation(
            "media derivative target dimensions must be between 1 and 16384".into(),
        ));
    }
    Ok(())
}

fn normalize_derivative_format(format: &str) -> AtelierResult<String> {
    let normalized = format.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "png" | "jpeg" => Ok(normalized),
        _ => Err(AtelierError::Validation(format!(
            "unsupported media derivative format: {format}"
        ))),
    }
}

fn normalize_derivative_mime(mime: &str) -> AtelierResult<&str> {
    let mime = mime.trim();
    if mime.is_empty() {
        return Err(AtelierError::Validation(
            "media derivative mime must not be empty".into(),
        ));
    }
    match mime {
        "image/png" | "image/jpeg" => Ok(mime),
        _ => Err(AtelierError::Validation(format!(
            "unsupported media derivative mime: {mime}"
        ))),
    }
}

fn expected_mime_for_derivative_format(format: &str) -> AtelierResult<&'static str> {
    match format {
        "png" => Ok("image/png"),
        "jpeg" => Ok("image/jpeg"),
        other => Err(AtelierError::Validation(format!(
            "unsupported media derivative format: {other}"
        ))),
    }
}

fn event_safe_media_artifact_manifest(
    manifest: &serde_json::Value,
    source_provenance: &str,
) -> serde_json::Value {
    let mut safe = manifest.clone();
    if let Some(object) = safe.as_object_mut() {
        object.remove("source");
        object.remove("source_provenance");
        object.insert(
            "source_provenance_ref".to_string(),
            serde_json::Value::String(sha256_ref(source_provenance)),
        );
    }
    safe
}

fn build_media_artifact_manifest_from_parts(
    asset_id: Uuid,
    artifact_ref: &str,
    content_hash: &str,
    mime: &str,
    byte_len: i64,
    source_provenance: &str,
    retention_class: &str,
) -> serde_json::Value {
    serde_json::json!({
        "schema": MEDIA_ARTIFACT_MANIFEST_SCHEMA,
        "asset_id": asset_id,
        "artifact_ref": artifact_ref,
        "content_hash": content_hash,
        "mime": mime,
        "byte_len": byte_len,
        "size_bytes": byte_len,
        "source_provenance_ref": sha256_ref(source_provenance),
        "retention_class": retention_class,
        "artifact_store": {
            "handle": artifact_ref,
            "content_hash": content_hash,
            "size_bytes": byte_len,
            "retention_class": retention_class,
        },
    })
}

fn build_media_artifact_manifest(
    asset_id: Uuid,
    new: &NewMediaAsset,
    content_hash: &str,
    source_provenance: &str,
) -> serde_json::Value {
    build_media_artifact_manifest_from_parts(
        asset_id,
        &new.artifact_ref,
        content_hash,
        &new.mime,
        new.byte_len,
        source_provenance,
        MEDIA_ORIGINAL_RETENTION_CLASS,
    )
}

fn source_from_media_asset(asset: &MediaAsset) -> &str {
    asset
        .source_provenance
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("legacy:unknown")
}

fn retention_class_from_media_asset(asset: &MediaAsset) -> &str {
    if asset.retention_class.trim().is_empty() {
        MEDIA_ORIGINAL_RETENTION_CLASS
    } else {
        asset.retention_class.as_str()
    }
}

fn build_invalid_media_manifest(
    asset: &MediaAsset,
    source: &str,
    retention_class: &str,
    validation_state: &str,
    reason: &str,
) -> serde_json::Value {
    serde_json::json!({
        "schema": MEDIA_ARTIFACT_MANIFEST_SCHEMA,
        "asset_id": asset.asset_id,
        "content_hash": asset.content_hash,
        "mime": asset.mime,
        "byte_len": asset.byte_len,
        "size_bytes": asset.byte_len,
        "source_provenance_ref": sha256_ref(source),
        "retention_class": retention_class,
        "validation_state": validation_state,
        "artifact_store": {
            "status": "unresolved",
            "reason": reason,
        },
    })
}

fn build_invalid_legacy_media_manifest(
    asset: &MediaAsset,
    source: &str,
    retention_class: &str,
) -> serde_json::Value {
    build_invalid_media_manifest(
        asset,
        source,
        retention_class,
        INVALID_LEGACY_ARTIFACT_REF_STATE,
        INVALID_LEGACY_ARTIFACT_REF_REASON,
    )
}

fn build_invalid_artifact_store_binding_manifest(
    asset: &MediaAsset,
    source: &str,
    retention_class: &str,
) -> serde_json::Value {
    build_invalid_media_manifest(
        asset,
        source,
        retention_class,
        INVALID_ARTIFACT_STORE_BINDING_STATE,
        INVALID_ARTIFACT_STORE_BINDING_REASON,
    )
}

pub(crate) fn parse_native_artifact_payload_ref(artifact_ref: &str) -> AtelierResult<(ArtifactLayer, Uuid)> {
    let body = artifact_ref.strip_prefix("artifact://").ok_or_else(|| {
        AtelierError::Validation("artifact_ref missing artifact:// scheme".into())
    })?;
    let parts: Vec<&str> = body.split('/').collect();
    if parts.len() != 5
        || parts[0] != ".handshake"
        || parts[1] != "artifacts"
        || parts[4] != "payload"
    {
        return Err(AtelierError::Validation(
            "media artifact_ref must point to a native ArtifactStore payload (artifact://.handshake/artifacts/<layer>/<uuid>/payload)".into(),
        ));
    }
    let layer = match parts[2] {
        "L1" => ArtifactLayer::L1,
        "L2" => ArtifactLayer::L2,
        "L3" => ArtifactLayer::L3,
        "L4" => ArtifactLayer::L4,
        other => {
            return Err(AtelierError::Validation(format!(
                "unsupported ArtifactStore layer in media artifact_ref: {other}"
            )));
        }
    };
    let artifact_id = Uuid::parse_str(parts[3]).map_err(|err| {
        AtelierError::Validation(format!("invalid ArtifactStore artifact id: {err}"))
    })?;
    Ok((layer, artifact_id))
}

fn is_native_artifact_payload_ref(artifact_ref: &str) -> bool {
    parse_native_artifact_payload_ref(artifact_ref).is_ok()
        && !artifact_ref.to_ascii_lowercase().contains(".gov")
}

fn has_valid_row_hash(content_hash: &str) -> bool {
    validate_sha256_content_hash(content_hash).is_ok()
}

fn has_valid_row_mime(mime: &str) -> bool {
    let trimmed = mime.trim();
    !trimmed.is_empty() && trimmed == mime
}

fn has_valid_row_retention_class(retention_class: &str) -> bool {
    let trimmed = retention_class.trim();
    !trimmed.is_empty() && trimmed == retention_class
}

fn asset_can_have_full_artifact_manifest(asset: &MediaAsset) -> bool {
    is_native_artifact_payload_ref(&asset.artifact_ref)
        && has_valid_row_hash(&asset.content_hash)
        && asset.byte_len > 0
        && has_valid_row_mime(&asset.mime)
        && has_valid_row_retention_class(retention_class_from_media_asset(asset))
}

fn resolve_media_artifact_root() -> AtelierResult<PathBuf> {
    resolve_workspace_root()
        .map_err(|err| AtelierError::Validation(format!("ArtifactStore root unavailable: {err}")))
}

fn verify_artifact_store_binding(new: &NewMediaAsset) -> AtelierResult<()> {
    let (layer, artifact_id) = parse_native_artifact_payload_ref(&new.artifact_ref)?;
    let workspace_root = resolve_media_artifact_root()?;
    let manifest = read_artifact_manifest(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!("ArtifactStore manifest validation failed: {err}"))
    })?;
    validate_artifact_content_hash(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!(
            "ArtifactStore content hash validation failed: {err}"
        ))
    })?;
    if manifest.artifact_id != artifact_id || manifest.layer != layer {
        return Err(AtelierError::Validation(
            "media ArtifactStore manifest identity mismatch".into(),
        ));
    }
    let requested_hash = normalized_sha256_hex(&new.content_hash)?;
    if !manifest.content_hash.eq_ignore_ascii_case(requested_hash) {
        return Err(AtelierError::Validation(
            "media content_hash does not match ArtifactStore manifest".into(),
        ));
    }
    if manifest.size_bytes != new.byte_len as u64 {
        return Err(AtelierError::Validation(
            "media byte_len does not match ArtifactStore manifest".into(),
        ));
    }
    if manifest.mime != new.mime {
        return Err(AtelierError::Validation(
            "media mime does not match ArtifactStore manifest".into(),
        ));
    }
    Ok(())
}

fn verify_media_asset_artifact_store_binding(asset: &MediaAsset) -> AtelierResult<()> {
    let (layer, artifact_id) = parse_native_artifact_payload_ref(&asset.artifact_ref)?;
    let workspace_root = resolve_media_artifact_root()?;
    let manifest = read_artifact_manifest(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!("ArtifactStore manifest validation failed: {err}"))
    })?;
    validate_artifact_content_hash(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!(
            "ArtifactStore content hash validation failed: {err}"
        ))
    })?;
    if manifest.artifact_id != artifact_id || manifest.layer != layer {
        return Err(AtelierError::Validation(
            "media ArtifactStore manifest identity mismatch".into(),
        ));
    }
    let requested_hash = normalized_sha256_hex(&asset.content_hash)?;
    if !manifest.content_hash.eq_ignore_ascii_case(requested_hash) {
        return Err(AtelierError::Validation(
            "media content_hash does not match ArtifactStore manifest".into(),
        ));
    }
    if manifest.size_bytes != asset.byte_len as u64 {
        return Err(AtelierError::Validation(
            "media byte_len does not match ArtifactStore manifest".into(),
        ));
    }
    if manifest.mime != asset.mime {
        return Err(AtelierError::Validation(
            "media mime does not match ArtifactStore manifest".into(),
        ));
    }
    Ok(())
}

fn expected_artifact_manifest_ref(layer: ArtifactLayer, artifact_id: Uuid) -> String {
    format!(
        "artifact://{}/artifact.json",
        artifact_root_rel(layer, artifact_id)
    )
}

fn resolve_derivative_artifact_root() -> AtelierResult<PathBuf> {
    resolve_workspace_root()
        .map_err(|err| AtelierError::Validation(format!("ArtifactStore root unavailable: {err}")))
}

fn verify_derivative_artifact_binding(
    generated: &MediaDerivativeGenerated,
    normalized_mime: &str,
) -> AtelierResult<(ArtifactLayer, Uuid)> {
    let (layer, artifact_id) = parse_native_artifact_payload_ref(&generated.artifact_ref)?;
    let expected_manifest_ref = expected_artifact_manifest_ref(layer, artifact_id);
    if generated.artifact_manifest_ref != expected_manifest_ref {
        return Err(AtelierError::Validation(format!(
            "media derivative artifact_manifest_ref must point to the same ArtifactStore artifact manifest: expected {expected_manifest_ref}"
        )));
    }
    let workspace_root = resolve_derivative_artifact_root()?;
    let manifest = read_artifact_manifest(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!("ArtifactStore manifest validation failed: {err}"))
    })?;
    validate_artifact_content_hash(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!(
            "ArtifactStore content hash validation failed: {err}"
        ))
    })?;
    if manifest.artifact_id != artifact_id || manifest.layer != layer {
        return Err(AtelierError::Validation(
            "media derivative ArtifactStore manifest identity mismatch".into(),
        ));
    }
    if manifest.size_bytes != generated.byte_len as u64 {
        return Err(AtelierError::Validation(
            "media derivative byte_len does not match ArtifactStore manifest".into(),
        ));
    }
    if manifest.mime != normalized_mime {
        return Err(AtelierError::Validation(
            "media derivative mime does not match ArtifactStore manifest".into(),
        ));
    }
    Ok((layer, artifact_id))
}

impl AtelierStore {
    /// Materialize a media asset, deduplicating on the caller's `content_hash`. Re-ingesting
    /// identical bytes returns the caller's existing asset (idempotent) rather than creating a
    /// duplicate row. Another account's asset with the same bytes stays separate and unmentioned.
    pub async fn materialize_media_asset(&self, new: &NewMediaAsset) -> AtelierResult<MediaAsset> {
        let content_hash = canonical_sha256_content_hash(&new.content_hash)?;
        if new.byte_len <= 0 {
            return Err(AtelierError::Validation(
                "byte_len must be greater than zero".into(),
            ));
        }
        let mime = new.mime.trim();
        if mime.is_empty() || mime != new.mime {
            return Err(AtelierError::Validation(
                "mime must not be empty or padded".into(),
            ));
        }
        validate_artifact_ref(&new.artifact_ref)?;
        verify_artifact_store_binding(new)?;
        let source_provenance = validated_source_provenance(&new.source_provenance)?;
        // The unique index does not hold for rows without an owner (a tuple with NONE is not compared).
        let _hash_guard = self
            .lock_registry()
            .acquire(LockKey::natural_key(
                content_hash.clone(),
                "atelier_media_asset",
                "materialize",
            ))
            .await;

        if let Some(existing) = self.get_media_asset_by_hash(&content_hash).await? {
            let existing_binding_valid = is_native_artifact_payload_ref(&existing.artifact_ref)
                && verify_media_asset_artifact_store_binding(&existing).is_ok();
            if !existing_binding_valid {
                return self
                    .upgrade_media_asset_to_native_manifest(
                        existing,
                        new,
                        &content_hash,
                        source_provenance,
                    )
                    .await;
            }
            return self.repair_media_asset_manifest_if_needed(existing).await;
        }

        let asset_id = Uuid::now_v7();
        let artifact_manifest =
            build_media_artifact_manifest(asset_id, new, &content_hash, source_provenance);
        let bindings = MaterializeMediaAssetBindings {
            asset_rid: RecordId::new("atelier_media_asset", SurrealUuid::from(asset_id)),
            asset_id: SurrealUuid::from(asset_id),
            content_hash: content_hash.clone(),
            mime: new.mime.clone(),
            byte_len: new.byte_len,
            source_provenance: new.source_provenance.clone(),
            artifact_ref: new.artifact_ref.clone(),
            retention_class: MEDIA_ORIGINAL_RETENTION_CLASS.to_owned(),
            artifact_manifest,
        };
        let row: Option<MediaAssetRow> = self
            .write_with_event(
            MATERIALIZE_MEDIA_ASSET_STATEMENT,
            bindings,
            event_family::MEDIA_ASSET_MATERIALIZED,
            "atelier_media_asset",
            &content_hash,
            serde_json::json!({
                "asset_id": asset_id,
                "mime": new.mime,
                "byte_len": new.byte_len,
                "artifact_ref": new.artifact_ref,
                "retention_class": MEDIA_ORIGINAL_RETENTION_CLASS,
                "artifact_manifest": event_safe_media_artifact_manifest(
                    &build_media_artifact_manifest(asset_id, new, &content_hash, source_provenance),
                    source_provenance,
                ),
            }),
        )
        .await?;
        if let Some(row) = row {
            return Ok(row.into());
        }
        let existing = self
            .get_media_asset_by_hash(&content_hash)
            .await?
            .ok_or_else(|| {
                AtelierError::Internal("materializing a media asset returned no row".to_owned())
            })?;
        self.repair_media_asset_manifest_if_needed(existing).await
    }

    pub async fn get_media_source_provenance_refs(
        &self,
        asset_id: Uuid,
    ) -> AtelierResult<Option<MediaSourceProvenanceRefs>> {
        let bindings = AssetRefBinding {
            asset_ref: RecordId::new("atelier_media_asset", SurrealUuid::from(asset_id)),
        };
        let row: Option<MediaSourceProvenanceRefsRow> = self.store().with_data_operation(move |ctx| {
            Box::pin(async move {
                ctx.query_first(
                    concat!("SELECT ", provenance_select!(), " FROM atelier_media_source_provenance_ref WHERE asset_id = $asset_ref LIMIT 1;"),
                    bindings,
                ).await
            })
        }).await?;
        Ok(row.map(Into::into))
    }

    async fn upgrade_media_asset_to_native_manifest(
        &self,
        existing: MediaAsset,
        new: &NewMediaAsset,
        content_hash: &str,
        source_provenance: &str,
    ) -> AtelierResult<MediaAsset> {
        let manifest = build_media_artifact_manifest_from_parts(
            existing.asset_id,
            &new.artifact_ref,
            content_hash,
            &new.mime,
            new.byte_len,
            source_provenance,
            MEDIA_ORIGINAL_RETENTION_CLASS,
        );
        let bindings = UpgradeMediaAssetBindings {
            asset_rid: RecordId::new("atelier_media_asset", SurrealUuid::from(existing.asset_id)),
            expected_artifact_ref: existing.artifact_ref.clone(),
            mime: new.mime.clone(),
            byte_len: new.byte_len,
            source_provenance: new.source_provenance.clone(),
            artifact_ref: new.artifact_ref.clone(),
            retention_class: MEDIA_ORIGINAL_RETENTION_CLASS.to_owned(),
            artifact_manifest: manifest,
        };
        let row: Option<MediaAssetRow> = self.write_with_event(
            UPGRADE_MEDIA_ASSET_STATEMENT,
            bindings,
            event_family::MEDIA_ASSET_MATERIALIZED,
            "atelier_media_asset",
            content_hash,
            serde_json::json!({
                "asset_id": existing.asset_id,
                "mime": new.mime,
                "byte_len": new.byte_len,
                "artifact_ref": new.artifact_ref,
                "retention_class": MEDIA_ORIGINAL_RETENTION_CLASS,
                "artifact_manifest": event_safe_media_artifact_manifest(
                    &build_media_artifact_manifest_from_parts(existing.asset_id, &new.artifact_ref, content_hash, &new.mime, new.byte_len, source_provenance, MEDIA_ORIGINAL_RETENTION_CLASS),
                    source_provenance,
                ),
            }),
        ).await?;
        let Some(row) = row else {
            let existing = self
                .get_media_asset_by_hash(content_hash)
                .await?
                .ok_or_else(|| {
                    AtelierError::NotFound(format!(
                        "media content_hash={} after legacy upgrade race",
                        content_hash
                    ))
                })?;
            return self.repair_media_asset_manifest_if_needed(existing).await;
        };
        Ok(row.into())
    }

    async fn repair_media_asset_manifest_if_needed(
        &self,
        asset: MediaAsset,
    ) -> AtelierResult<MediaAsset> {
        let source = source_from_media_asset(&asset);
        let retention_class = retention_class_from_media_asset(&asset);
        let manifest = if asset_can_have_full_artifact_manifest(&asset)
            && verify_media_asset_artifact_store_binding(&asset).is_ok()
        {
            build_media_artifact_manifest_from_parts(
                asset.asset_id,
                &asset.artifact_ref,
                &asset.content_hash,
                &asset.mime,
                asset.byte_len,
                source,
                retention_class,
            )
        } else if is_native_artifact_payload_ref(&asset.artifact_ref)
            && has_valid_row_hash(&asset.content_hash)
            && asset.byte_len > 0
            && has_valid_row_mime(&asset.mime)
            && has_valid_row_retention_class(retention_class)
        {
            build_invalid_artifact_store_binding_manifest(&asset, source, retention_class)
        } else {
            build_invalid_legacy_media_manifest(&asset, source, retention_class)
        };
        if asset.artifact_manifest == manifest && asset.retention_class == retention_class {
            return Ok(asset);
        }
        let bindings = RepairManifestBindings {
            asset_rid: RecordId::new("atelier_media_asset", SurrealUuid::from(asset.asset_id)),
            retention_class: retention_class.to_owned(),
            artifact_manifest: manifest,
        };
        let row: Option<MediaAssetRow> = self.store().with_data_operation(move |ctx| {
            Box::pin(async move {
                ctx.query_first(
                    concat!("RETURN { UPDATE $asset_rid SET retention_class = $retention_class, artifact_manifest = $artifact_manifest; RETURN (SELECT ", media_asset_select!(), " FROM $asset_rid); };"),
                    bindings,
                ).await
            })
        }).await?;
        row.map(Into::into)
            .ok_or_else(|| AtelierError::NotFound(format!("media asset_id={}", asset.asset_id)))
    }

    /// Fetch one catalog row by `asset_id`. `None` when no such asset exists.
    pub async fn get_media_asset(&self, asset_id: Uuid) -> AtelierResult<Option<MediaAsset>> {
        let bindings = AssetIdBinding {
            asset_id: asset_id.into(),
        };
        let row: Option<MediaAssetRow> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(
                        concat!(
                            "SELECT ",
                            media_asset_select!(),
                            " FROM atelier_media_asset WHERE asset_id = $asset_id LIMIT 1;"
                        ),
                        bindings,
                    )
                    .await
                })
            })
            .await?;
        Ok(row.map(Into::into))
    }

    /// The canonical verified READ path for a media asset's bytes (the counterpart of
    /// [`Self::materialize_media_asset`]). Resolution order, every step fail-closed:
    ///
    /// 1. catalog row by `asset_id` (`None` when absent — the caller decides 404);
    /// 2. the row's `artifact_ref` must be a native `artifact://.handshake/artifacts/<layer>/<uuid>/payload`;
    /// 3. the ArtifactStore manifest is read and its `content_hash` must equal the catalog row's
    ///    `content_hash` (both normalised to bare lowercase hex) — a drifted or corrupt row can never
    ///    serve mismatched bytes;
    /// 4. the manifest must describe a single-file payload;
    /// 5. the payload is read and re-hashed against the manifest.
    ///
    /// This lives on the store, not the HTTP layer, so every consumer (the Atelier byte route, the
    /// Studio placed-asset resolver, exports) shares one integrity contract.
    pub async fn read_media_asset_bytes(
        &self,
        asset_id: Uuid,
    ) -> Result<Option<MediaAssetBytes>, MediaAssetBytesError> {
        let Some(asset) = self
            .get_media_asset(asset_id)
            .await
            .map_err(MediaAssetBytesError::Store)?
        else {
            return Ok(None);
        };
        let (layer, artifact_id) = parse_native_artifact_payload_ref(&asset.artifact_ref)
            .map_err(|err| MediaAssetBytesError::Validation(err.to_string()))?;
        let workspace_root = resolve_media_artifact_root()
            .map_err(|err| MediaAssetBytesError::Validation(err.to_string()))?;
        let manifest = match read_artifact_manifest(&workspace_root, layer, artifact_id) {
            Ok(manifest) => manifest,
            Err(ArtifactError::Io(io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
                return Err(MediaAssetBytesError::PayloadMissing);
            }
            Err(other) => return Err(MediaAssetBytesError::Artifact(other)),
        };
        if manifest.artifact_id != artifact_id || manifest.layer != layer {
            return Err(MediaAssetBytesError::Artifact(
                ArtifactError::ContentHashMismatch,
            ));
        }
        let row_hash = canonical_sha256_content_hash(&asset.content_hash)
            .map_err(|err| MediaAssetBytesError::Validation(err.to_string()))?;
        if !manifest.content_hash.eq_ignore_ascii_case(&row_hash)
            || manifest.size_bytes != asset.byte_len as u64
        {
            tracing::error!(
                target: "handshake_core::atelier",
                %asset_id,
                "media artifact content_hash/size mismatch between catalog row and ArtifactStore manifest"
            );
            return Err(MediaAssetBytesError::CatalogManifestMismatch);
        }
        if manifest.kind != ArtifactPayloadKind::File {
            return Err(MediaAssetBytesError::NotSingleFile);
        }
        let bytes = match read_file_artifact_with_manifest(&workspace_root, &manifest) {
            Ok(bytes) => bytes,
            Err(ArtifactError::Io(io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
                return Err(MediaAssetBytesError::PayloadMissing);
            }
            Err(ArtifactError::InvalidRelPath { .. }) => {
                return Err(MediaAssetBytesError::NotSingleFile);
            }
            Err(other) => return Err(MediaAssetBytesError::Artifact(other)),
        };
        Ok(Some(MediaAssetBytes {
            asset,
            manifest,
            bytes,
        }))
    }

    /// Of `artifact_refs`, those naming a media asset of the account this call runs as.
    pub async fn owned_media_artifact_refs(
        &self,
        artifact_refs: Vec<String>,
    ) -> AtelierResult<HashSet<String>> {
        #[derive(SurrealValue)]
        struct ArtifactRefsBinding {
            artifact_refs: Vec<String>,
        }
        let bindings = ArtifactRefsBinding { artifact_refs };
        let owned: Vec<String> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move {
                    ctx.query_values(
                        "SELECT VALUE artifact_ref FROM atelier_media_asset \
                         WHERE artifact_ref IN $artifact_refs;",
                        bindings,
                    )
                    .await
                })
            })
            .await?;
        Ok(owned.into_iter().collect())
    }

    pub async fn get_media_asset_by_hash(
        &self,
        content_hash: &str,
    ) -> AtelierResult<Option<MediaAsset>> {
        let bindings = ContentHashBinding {
            content_hash: content_hash.to_owned(),
        };
        let row: Option<MediaAssetRow> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(
                        concat!(
                            "SELECT ",
                            media_asset_select!(),
                            " FROM atelier_media_asset WHERE content_hash = $content_hash \
                               AND owner_account_id = $auth.account_id LIMIT 1;"
                        ),
                        bindings,
                    )
                    .await
                })
            })
            .await?;
        Ok(row.map(Into::into))
    }

    pub async fn request_media_derivative(
        &self,
        request: &MediaDerivativeRequest,
    ) -> AtelierResult<MediaDerivative> {
        validate_derivative_dimensions(request.target_width, request.target_height)?;
        let format = normalize_derivative_format(&request.format)?;
        let requested_by = require_derivative_actor("requested_by", &request.requested_by)?;
        let asset_ref = RecordId::new("atelier_media_asset", SurrealUuid::from(request.asset_id));
        let asset_exists: Option<bool> = self
            .store()
            .with_data_operation({
                let bindings = AssetRefBinding {
                    asset_ref: asset_ref.clone(),
                };
                move |ctx| {
                    Box::pin(async move {
                        ctx.query_first("RETURN record::exists($asset_ref);", bindings)
                            .await
                    })
                }
            })
            .await?;
        let asset_exists = asset_exists.unwrap_or(false);
        if !asset_exists {
            return Err(AtelierError::NotFound(format!(
                "media asset_id={}",
                request.asset_id
            )));
        }

        let find_bindings = FindDerivativeBindings {
            asset_ref: asset_ref.clone(),
            derivative_kind: request.derivative_kind.as_token().to_owned(),
            target_width: i64::from(request.target_width),
            target_height: i64::from(request.target_height),
            format: format.clone(),
        };
        let existing: Option<MediaDerivativeRow> = self.store().with_data_operation(move |ctx| {
            Box::pin(async move {
                ctx.query_first(concat!("SELECT ", derivative_select!(), " FROM atelier_media_derivative WHERE asset_id = $asset_ref AND derivative_kind = $derivative_kind AND target_width = $target_width AND target_height = $target_height AND format = $format LIMIT 1;"), find_bindings).await
            })
        }).await?;
        if let Some(existing) = existing {
            return existing.try_into();
        }

        let derivative_id = Uuid::now_v7();
        let bindings = RequestDerivativeBindings {
            derivative_rid: RecordId::new(
                "atelier_media_derivative",
                SurrealUuid::from(derivative_id),
            ),
            derivative_id: derivative_id.into(),
            asset_ref,
            derivative_kind: request.derivative_kind.as_token().to_owned(),
            target_width: i64::from(request.target_width),
            target_height: i64::from(request.target_height),
            format: format.clone(),
            requested_by: requested_by.to_owned(),
        };
        let row: Option<MediaDerivativeRow> = self
            .write_with_event(
                REQUEST_DERIVATIVE_STATEMENT,
                bindings,
                event_family::MEDIA_DERIVATIVE_REQUESTED,
                "atelier_media_derivative",
                &derivative_id.to_string(),
                serde_json::json!({
                    "derivative_id": derivative_id,
                    "asset_id": request.asset_id,
                    "derivative_kind": request.derivative_kind.as_token(),
                    "target_width": request.target_width,
                    "target_height": request.target_height,
                    "format": format,
                    "status": "pending",
                    "requested_by": requested_by,
                }),
            )
            .await?;
        row.ok_or_else(|| {
            AtelierError::Internal("requesting media derivative returned no row".into())
        })?
        .try_into()
    }

    pub async fn list_media_derivatives(
        &self,
        asset_id: Uuid,
    ) -> AtelierResult<Vec<MediaDerivative>> {
        let bindings = DerivativeAssetBinding {
            asset_ref: RecordId::new("atelier_media_asset", SurrealUuid::from(asset_id)),
        };
        let rows: Vec<MediaDerivativeRow> = self.store().with_data_operation(move |ctx| {
            Box::pin(async move { ctx.query_values(concat!("SELECT ", derivative_select!(), " FROM atelier_media_derivative WHERE asset_id = $asset_ref ORDER BY derivative_kind, target_width, target_height, format;"), bindings).await })
        }).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    async fn get_media_derivative_record(
        &self,
        derivative_id: Uuid,
    ) -> AtelierResult<Option<MediaDerivative>> {
        let bindings = DerivativeIdBinding {
            derivative_id: derivative_id.into(),
        };
        let row: Option<MediaDerivativeRow> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(
                        concat!("SELECT ", derivative_select!(), " FROM atelier_media_derivative WHERE derivative_id = $derivative_id LIMIT 1;"),
                        bindings,
                    )
                    .await
                })
            })
            .await?;
        row.map(TryInto::try_into).transpose()
    }

    pub async fn mark_media_derivative_generating(
        &self,
        derivative_id: Uuid,
        updated_by: &str,
    ) -> AtelierResult<MediaDerivative> {
        let updated_by = require_derivative_actor("updated_by", updated_by)?;
        let current = self
            .get_media_derivative_record(derivative_id)
            .await?
            .ok_or_else(|| {
                AtelierError::NotFound(format!("media derivative_id={derivative_id}"))
            })?;
        if current.status != MediaDerivativeStatus::Pending {
            return Err(AtelierError::Validation(format!(
                "media derivative {derivative_id} is not pending; retryable derivatives must be retried first"
            )));
        }
        let bindings = DerivativeTransitionBindings {
            derivative_rid: RecordId::new(
                "atelier_media_derivative",
                SurrealUuid::from(derivative_id),
            ),
            expected_statuses: vec!["pending".to_owned()],
            status: "generating".to_owned(),
            requested_by: None,
            updated_by: updated_by.to_owned(),
            artifact_ref: None,
            artifact_manifest_ref: None,
            mime: None,
            byte_len: None,
            last_error_code: None,
            last_error_ref: None,
            increment_attempt: false,
            increment_retry: false,
        };
        let row: Option<MediaDerivativeRow> = self
            .write_with_event(
                MARK_DERIVATIVE_GENERATING_STATEMENT,
                bindings,
                event_family::MEDIA_DERIVATIVE_GENERATING,
                "atelier_media_derivative",
                &derivative_id.to_string(),
                serde_json::json!({
                    "derivative_id": derivative_id,
                    "asset_id": current.asset_id,
                    "derivative_kind": current.derivative_kind.as_token(),
                    "status": "generating",
                    "updated_by": updated_by,
                }),
            )
            .await?;
        row.ok_or_else(|| AtelierError::Validation(format!("media derivative {derivative_id} is not pending; retryable derivatives must be retried first")))?.try_into()
    }

    pub async fn record_media_derivative_generated_with_artifact(
        &self,
        generated: &MediaDerivativeGenerated,
    ) -> AtelierResult<MediaDerivative> {
        validate_artifact_ref(&generated.artifact_ref)?;
        if generated.artifact_manifest_ref.trim().is_empty() {
            return Err(AtelierError::Validation(
                "artifact_manifest_ref must not be empty".into(),
            ));
        }
        reject_legacy_runtime_ref("artifact_manifest_ref", &generated.artifact_manifest_ref)?;
        let mime = normalize_derivative_mime(&generated.mime)?;
        if generated.byte_len <= 0 {
            return Err(AtelierError::Validation(
                "media derivative byte_len must be greater than zero".into(),
            ));
        }
        verify_derivative_artifact_binding(generated, &mime)?;
        let updated_by = require_derivative_actor("updated_by", &generated.updated_by)?;
        let current = self
            .get_media_derivative_record(generated.derivative_id)
            .await?
            .ok_or_else(|| {
                AtelierError::NotFound(format!("media derivative_id={}", generated.derivative_id))
            })?;
        if current.status != MediaDerivativeStatus::Generating {
            return Err(AtelierError::Validation(format!(
                "media derivative {} is not active for generated transition (status={})",
                generated.derivative_id,
                current.status.as_token()
            )));
        }
        let expected_mime = expected_mime_for_derivative_format(&current.format)?;
        if expected_mime != mime {
            return Err(AtelierError::Validation(format!(
                "media derivative format {} requires mime {expected_mime}, got {mime}",
                current.format
            )));
        }
        let bindings = DerivativeTransitionBindings {
            derivative_rid: RecordId::new(
                "atelier_media_derivative",
                SurrealUuid::from(generated.derivative_id),
            ),
            expected_statuses: vec!["generating".to_owned()],
            status: "generated".to_owned(),
            requested_by: None,
            updated_by: updated_by.to_owned(),
            artifact_ref: Some(generated.artifact_ref.clone()),
            artifact_manifest_ref: Some(generated.artifact_manifest_ref.clone()),
            mime: Some(mime.to_owned()),
            byte_len: Some(generated.byte_len),
            last_error_code: None,
            last_error_ref: None,
            increment_attempt: false,
            increment_retry: false,
        };
        let row: Option<MediaDerivativeRow> = self
            .write_with_event(
                MARK_DERIVATIVE_GENERATED_STATEMENT,
                bindings,
                event_family::MEDIA_DERIVATIVE_GENERATED,
                "atelier_media_derivative",
                &generated.derivative_id.to_string(),
                serde_json::json!({
                    "derivative_id": generated.derivative_id,
                    "asset_id": current.asset_id,
                    "derivative_kind": current.derivative_kind.as_token(),
                    "target_width": current.target_width,
                    "target_height": current.target_height,
                    "format": current.format,
                    "status": "generated",
                    "artifact_ref": generated.artifact_ref,
                    "artifact_manifest_ref": generated.artifact_manifest_ref,
                    "mime": mime,
                    "byte_len": generated.byte_len,
                    "updated_by": updated_by,
                }),
            )
            .await?;
        let Some(row) = row else {
            let current: Option<DerivativeStateRow> = self.store().with_data_operation({
                let bindings = DerivativeIdBinding { derivative_id: generated.derivative_id.into() };
                move |ctx| Box::pin(async move { ctx.query_first("SELECT status, format FROM atelier_media_derivative WHERE derivative_id = $derivative_id LIMIT 1;", bindings).await })
            }).await?;
            return match current {
                None => Err(AtelierError::NotFound(format!(
                    "media derivative_id={}",
                    generated.derivative_id
                ))),
                Some(row) => {
                    let status = row.status;
                    let format = row.format;
                    if status == "generating" {
                        let expected_mime = expected_mime_for_derivative_format(&format)?;
                        if expected_mime != mime {
                            return Err(AtelierError::Validation(format!(
                                "media derivative format {format} requires mime {expected_mime}, got {mime}"
                            )));
                        }
                    }
                    Err(AtelierError::Validation(format!(
                        "media derivative {} is not active for generated transition (status={status})",
                        generated.derivative_id
                    )))
                }
            };
        };
        row.try_into()
    }

    pub async fn get_media_review_metadata(
        &self,
        asset_id: Uuid,
    ) -> AtelierResult<Option<MediaReviewMetadata>> {
        let bindings = AssetRefBinding {
            asset_ref: RecordId::new("atelier_media_asset", SurrealUuid::from(asset_id)),
        };
        let row: Option<MediaReviewMetadataRow> = self.store().with_data_operation(move |ctx| {
            Box::pin(async move {
                ctx.query_first(concat!("SELECT ", review_metadata_select!(), " FROM atelier_media_review_metadata WHERE asset_id = $asset_ref LIMIT 1;"), bindings).await
            })
        }).await?;
        row.map(TryInto::try_into).transpose()
    }
}
