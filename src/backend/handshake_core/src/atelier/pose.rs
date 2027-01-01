//! Pose / rig artifacts for the Photo Studio (WP-KERNEL-005, MT-PoseKit).
//!
//! Translates the legacy source `posekit` subsystem (`src/posekit/core.mjs`,
//! `src/posekit/poseDetection.worker.ts`) into the Handshake atelier domain.
//! legacy source computes OpenPose-style rigs in an Electron renderer / web worker and
//! serializes them to local JSON sidecars; Handshake forbids that model (no
//! SQLite, no Electron, no localhost authority, no in-module detector). The
//! actual keypoint detection (MediaPipe/OpenPose) runs OUT OF THIS MODULE as a
//! capability-gated Workflow-Engine job. This module is the GOVERNED DATA +
//! RECEIPT model the job writes through: it stores rig artifacts, OpenPose
//! keypoint arrays, head-pose quaternions, identity profiles, deterministic
//! sidecar refs, and BLOCKED calibration state, and emits an event per mutation.
//! It never opens a socket, spawns a process, or calls an external endpoint.
//!
//! Spec authority: master-spec-v02.189 module 10 (Photo Studio, 10.10; the
//! Calibration Panel 10.10.4.1.9 is recorded but kept BLOCKED/unresolved here,
//! never faked). Storage authority is the single Handshake store + EventLedger
//! only (MT-004), backed exclusively by embedded SurrealDB with no legacy
//! database fallback.
//!
//! legacy source source (intent only; SQLite/Electron/localhost/polling never copied):
//!   * `src/posekit/core.mjs` -- BODY_18 / HAND_21 / face-70 taxonomy,
//!     `createHeadPose` / `normalizeHeadPose` (YXZ Euler -> quaternion, deg
//!     limits yaw +-90 / pitch +-75 / roll +-45), `rigToOpenposeJson`
//!     (`pose_keypoints_2d` 18, `face_keypoints_2d` 70, `hand_*_keypoints_2d`
//!     21, zero-triple fill for absent face/hands), `createDefaultCalibration`.
//!   * `src/posekit/poseDetection.worker.ts` -- detector provider/status, the
//!     fallback ("deterministic body-18 fallback") detail string.
//!
//! Data contract (MT-PoseKit):
//!   * `atelier_pose_rig`        -- one detected/authored rig artifact for a
//!     (character, source media) pair, with canvas geometry, the OpenPose
//!     keypoint arrays as JSONB, the redacted detector descriptor, and the
//!     deterministic sidecar ref. Unique per `(character, source_media,
//!     content_hash)` for idempotent re-ingest.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use surrealdb::types::{RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

pub use handshake_openpose_render::{
    BODY_KEYPOINT_COUNT, FACE_KEYPOINT_COUNT, HAND_KEYPOINT_COUNT,
    POSEKIT_OPENPOSE_EXPORT_HEIGHT, POSEKIT_OPENPOSE_EXPORT_WIDTH,
};
use handshake_openpose_render::{openpose_points, render_posekit_openpose_png};

use crate::storage::artifacts::{
    artifact_root_dir, read_artifact_manifest, resolve_workspace_root, sha256_hex,
    validate_artifact_content_hash, ArtifactLayer,
};

use super::{
    atelier_event_sql, reject_legacy_runtime_ref, AtelierError, AtelierResult,
    AtelierStore,
};

struct PoseRow(serde_json::Map<String, serde_json::Value>);

impl PoseRow {
    fn get<T, I>(&self, field: I) -> T
    where
        T: serde::de::DeserializeOwned,
        I: AsRef<str>,
    {
        let field = field.as_ref();
        serde_json::from_value(
            self.0
                .get(field)
                .unwrap_or_else(|| panic!("missing persisted pose field {field}"))
                .clone(),
        )
        .unwrap_or_else(|err| panic!("invalid persisted pose field {field}: {err}"))
    }
}

fn pose_row(value: serde_json::Value) -> AtelierResult<PoseRow> {
    value
        .as_object()
        .cloned()
        .map(PoseRow)
        .ok_or_else(|| AtelierError::Internal("pose query returned a non-object row".to_owned()))
}

/// Pose event families (MT-005).
pub mod pose_event_family {
    /// A typed OpenPose/conditioning sidecar artifact was registered.
    pub const POSE_SIDECAR_RECORDED: &str = "atelier.pose.sidecar_recorded";
}

/// Re-export at module root so callers can write `pose::POSE_SIDECAR_RECORDED`.
pub use pose_event_family::POSE_SIDECAR_RECORDED;

/// WP-CKC-posekit-overhaul: schema id stamped into every native Posekit OpenPose
/// export (JSON payload, PNG manifest `hash_basis`, receipt).
pub const POSEKIT_OPENPOSE_EXPORT_SCHEMA_ID: &str = "hsk.atelier.posekit.openpose_export@1";

/// Provider/status of the detector that produced a rig. Mirrors legacy source
/// `detector.provider` / `detector.status` (e.g. `mediapipe.tasks-vision.pose`
/// detected, or the deterministic `fallback`). The detector runs out-of-module;
/// this only records which one the Workflow-Engine job reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectorStatus {
    /// Keypoints were detected by a model.
    Detected,
    /// legacy source "deterministic body-18 fallback" -- no model assets were used.
    Fallback,
    /// The detector failed; the rig is a placeholder pending re-run.
    Failed,
}

impl DetectorStatus {
    /// Stable lowercase DB token.
    pub fn as_token(self) -> &'static str {
        match self {
            DetectorStatus::Detected => "detected",
            DetectorStatus::Fallback => "fallback",
            DetectorStatus::Failed => "failed",
        }
    }

    /// Parse a stored token; unknown tokens are a validation error so a corrupt
    /// row never masquerades as a real detection.
    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "detected" => Ok(DetectorStatus::Detected),
            "fallback" => Ok(DetectorStatus::Fallback),
            "failed" => Ok(DetectorStatus::Failed),
            other => Err(AtelierError::Validation(format!(
                "unknown detector status token: {other}"
            ))),
        }
    }
}

/// Canvas geometry for a rig (legacy source `canvas` / `image` width+height). Keypoint
/// coordinates are absolute pixels in this canvas space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasSize {
    pub width: i32,
    pub height: i32,
}

/// A detected/authored pose rig artifact (MT-PoseKit).
///
/// `keypoints_json` holds the OpenPose payload shape produced by legacy source
/// `rigToOpenposeJson`: `pose_keypoints_2d` (18 triples), `face_keypoints_2d`
/// (70 triples, zero-filled when absent), `hand_left_keypoints_2d` /
/// `hand_right_keypoints_2d` (21 triples each, zero-filled when a hand is
/// absent). It is stored verbatim as JSONB; structural validation happens on
/// the way in.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PoseRig {
    pub rig_id: Uuid,
    pub character_internal_id: Uuid,
    /// Optional FK to the source media asset (DAM, MT-015). The rig may also be
    /// authored without a stored asset (e.g. fallback rig), in which case this
    /// is None and `source_ref` carries the deterministic source identity.
    pub source_asset_id: Option<Uuid>,
    /// Stable source identity (legacy source `portraitImageId`); part of the idempotency
    /// key so re-detecting the same source never duplicates rigs.
    pub source_ref: String,
    /// Content hash of the rig payload for idempotent re-ingest and audit.
    pub content_hash: String,
    pub canvas: CanvasSize,
    pub detector_provider: String,
    pub detector_model: String,
    pub detector_model_version: String,
    pub source_asset_version_ref: Option<String>,
    pub source_asset_path_ref: Option<String>,
    pub confidence_available: bool,
    pub detector_status: DetectorStatus,
    pub error_reason: Option<String>,
    /// OpenPose keypoint arrays (body-18 / face-70 / hand-21), JSONB verbatim.
    pub keypoints_json: serde_json::Value,
    /// Deterministic sidecar ArtifactStore ref (legacy source wrote a JSON sidecar to
    /// disk; Handshake records an ArtifactStore ref instead of a local path).
    pub sidecar_ref: Option<String>,
    pub created_at_utc: DateTime<Utc>,
}

/// Typed sidecar artifact emitted by an out-of-module pose/OpenPose job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoseSidecarKind {
    /// OpenPose JSON payload sidecar.
    OpenPoseJson,
    /// Human-inspectable OpenPose PNG preview.
    OpenPosePng,
    /// PNG conditioning image for downstream generation workflows.
    ConditioningPng,
}

impl PoseSidecarKind {
    pub fn as_token(self) -> &'static str {
        match self {
            PoseSidecarKind::OpenPoseJson => "openpose_json",
            PoseSidecarKind::OpenPosePng => "openpose_png",
            PoseSidecarKind::ConditioningPng => "conditioning_png",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "openpose_json" => Ok(PoseSidecarKind::OpenPoseJson),
            "openpose_png" => Ok(PoseSidecarKind::OpenPosePng),
            "conditioning_png" => Ok(PoseSidecarKind::ConditioningPng),
            other => Err(AtelierError::Validation(format!(
                "unknown pose sidecar kind token: {other}"
            ))),
        }
    }

    fn expected_mime(self) -> &'static str {
        match self {
            PoseSidecarKind::OpenPoseJson => "application/json",
            PoseSidecarKind::OpenPosePng | PoseSidecarKind::ConditioningPng => "image/png",
        }
    }
}

/// Render lifecycle for a pose sidecar artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoseSidecarStatus {
    Rendered,
    Failed,
}

impl PoseSidecarStatus {
    pub fn as_token(self) -> &'static str {
        match self {
            PoseSidecarStatus::Rendered => "rendered",
            PoseSidecarStatus::Failed => "failed",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "rendered" => Ok(PoseSidecarStatus::Rendered),
            "failed" => Ok(PoseSidecarStatus::Failed),
            other => Err(AtelierError::Validation(format!(
                "unknown pose sidecar status token: {other}"
            ))),
        }
    }
}

/// Input to register a typed pose sidecar artifact.
#[derive(Clone, Debug)]
pub struct NewPoseSidecar {
    pub rig_id: Uuid,
    pub kind: PoseSidecarKind,
    pub artifact_ref: String,
    pub manifest_ref: String,
    pub content_hash: String,
    pub byte_len: i64,
    pub mime: String,
    pub width: i32,
    pub height: i32,
    pub status: PoseSidecarStatus,
    pub error_message: Option<String>,
}

/// Persisted typed pose sidecar artifact.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PoseSidecar {
    pub sidecar_id: Uuid,
    pub rig_id: Uuid,
    pub source_asset_id: Option<Uuid>,
    pub source_ref: String,
    pub kind: PoseSidecarKind,
    pub role: String,
    pub artifact_ref: String,
    pub manifest_ref: String,
    pub content_hash: String,
    pub byte_len: i64,
    pub mime: String,
    pub width: i32,
    pub height: i32,
    pub status: PoseSidecarStatus,
    pub error_message: Option<String>,
    pub created_at_utc: DateTime<Utc>,
}

/// Native Posekit view/export request. This is a render/view rotation, not
/// [`HeadPose`] calibration; yaw spans the operator 360 workflow as
/// -180..=180 degrees.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PosekitOpenPoseExportRequest {
    pub source_ref: String,
    #[serde(default)]
    pub rig_id: Option<Uuid>,
    pub yaw_deg: f32,
    pub pitch_deg: f32,
    pub zoom: f32,
    pub include_face: bool,
    pub include_body: bool,
    pub include_hands: bool,
    #[serde(default)]
    pub marker_edits: Vec<PosekitMarkerEdit>,
    #[serde(default)]
    pub framing: PosekitExportFraming,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PosekitMarkerLayers {
    pub face: bool,
    pub body: bool,
    pub hands: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PosekitMarkerFamily {
    Body,
    Face,
    LeftHand,
    RightHand,
}

impl PosekitMarkerFamily {
    fn as_token(self) -> &'static str {
        match self {
            Self::Body => "body",
            Self::Face => "face",
            Self::LeftHand => "left_hand",
            Self::RightHand => "right_hand",
        }
    }

    fn field_and_count(self) -> (&'static str, usize) {
        match self {
            Self::Body => ("pose_keypoints_2d", BODY_KEYPOINT_COUNT),
            Self::Face => ("face_keypoints_2d", FACE_KEYPOINT_COUNT),
            Self::LeftHand => ("hand_left_keypoints_2d", HAND_KEYPOINT_COUNT),
            Self::RightHand => ("hand_right_keypoints_2d", HAND_KEYPOINT_COUNT),
        }
    }

    fn layer_enabled(self, layers: &PosekitMarkerLayers) -> bool {
        match self {
            Self::Body => layers.body,
            Self::Face => layers.face,
            Self::LeftHand | Self::RightHand => layers.hands,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PosekitMarkerEditAction {
    Set,
    Add,
    Remove,
}

impl PosekitMarkerEditAction {
    fn as_token(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Add => "add",
            Self::Remove => "remove",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PosekitMarkerEdit {
    pub family: PosekitMarkerFamily,
    pub index: usize,
    pub action: PosekitMarkerEditAction,
    #[serde(default)]
    pub x: Option<f32>,
    #[serde(default)]
    pub y: Option<f32>,
    #[serde(default)]
    pub confidence: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PosekitFramingPreset {
    #[default]
    Standard,
    FullBodyWithFeet,
    Portrait,
    Custom,
}

impl PosekitFramingPreset {
    fn as_token(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::FullBodyWithFeet => "full_body_with_feet",
            Self::Portrait => "portrait",
            Self::Custom => "custom",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PosekitExportFraming {
    #[serde(default)]
    pub preset: PosekitFramingPreset,
    pub lens_mm: i32,
    pub padding_top_px: i32,
    pub padding_right_px: i32,
    pub padding_bottom_px: i32,
    pub padding_left_px: i32,
}

impl Default for PosekitExportFraming {
    fn default() -> Self {
        Self {
            preset: PosekitFramingPreset::Standard,
            lens_mm: 50,
            padding_top_px: 0,
            padding_right_px: 0,
            padding_bottom_px: 0,
            padding_left_px: 0,
        }
    }
}

/// A generated native Posekit OpenPose export: the OpenPose JSON, the rendered
/// PNG skeleton, and the content hashes the ArtifactStore manifests and
/// `atelier_pose_sidecar` rows are bound to.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PosekitOpenPoseExport {
    pub schema_id: String,
    pub source_ref: String,
    pub yaw_deg: i32,
    pub pitch_deg: i32,
    pub zoom_percent: i32,
    pub framing: PosekitExportFraming,
    pub marker_layers: PosekitMarkerLayers,
    pub applied_marker_edit_count: usize,
    pub width: i32,
    pub height: i32,
    pub openpose_json: serde_json::Value,
    pub openpose_json_bytes: Vec<u8>,
    pub openpose_png_bytes: Vec<u8>,
    pub openpose_json_sha256: String,
    pub openpose_png_sha256: String,
    pub content_hash: String,
    pub receipt_ref: String,
}

/// Validate the OpenPose keypoint payload shape (legacy source `rigToOpenposeJson`).
/// Body must be 18 triples; when present, face must be 70 triples and each hand
/// 21 triples. Absent face/hands are allowed (legacy source zero-fills them). This is a
/// structural gate, not detector execution.
fn validate_keypoints(json: &serde_json::Value) -> AtelierResult<()> {
    let person = json
        .get("people")
        .and_then(|p| p.as_array())
        .and_then(|p| p.first())
        .ok_or_else(|| {
            AtelierError::Validation(
                "pose keypoints_json must contain a non-empty people[] array".into(),
            )
        })?;

    let check = |field: &str, expected: usize, required: bool| -> AtelierResult<()> {
        match person.get(field) {
            Some(serde_json::Value::Array(arr)) => {
                if arr.len() != expected * 3 {
                    return Err(AtelierError::Validation(format!(
                        "pose keypoints field {field} must have {} numbers ({} triples), got {}",
                        expected * 3,
                        expected,
                        arr.len()
                    )));
                }
                Ok(())
            }
            Some(serde_json::Value::Null) | None => {
                if required {
                    Err(AtelierError::Validation(format!(
                        "pose keypoints field {field} is required"
                    )))
                } else {
                    Ok(())
                }
            }
            Some(_) => Err(AtelierError::Validation(format!(
                "pose keypoints field {field} must be an array"
            ))),
        }
    };

    check("pose_keypoints_2d", BODY_KEYPOINT_COUNT, true)?;
    check("face_keypoints_2d", FACE_KEYPOINT_COUNT, false)?;
    check("hand_left_keypoints_2d", HAND_KEYPOINT_COUNT, false)?;
    check("hand_right_keypoints_2d", HAND_KEYPOINT_COUNT, false)?;
    Ok(())
}

/// Generate a procedural Posekit OpenPose export (no stored rig keypoints):
/// the skeleton is synthesized from yaw/pitch/zoom, framed, marker-edited,
/// validated, and rendered to a 768x768 PNG. Deterministic for equal input.
pub fn generate_posekit_openpose_export(
    request: &PosekitOpenPoseExportRequest,
) -> AtelierResult<PosekitOpenPoseExport> {
    generate_posekit_openpose_export_with_source_keypoints(request, None)
}

/// Generate a Posekit OpenPose export by projecting a rig's stored
/// `keypoints_json` through the requested view rotation instead of the
/// procedural skeleton.
pub fn generate_posekit_openpose_export_from_keypoints(
    request: &PosekitOpenPoseExportRequest,
    source_keypoints: &serde_json::Value,
) -> AtelierResult<PosekitOpenPoseExport> {
    generate_posekit_openpose_export_with_source_keypoints(request, Some(source_keypoints))
}

fn generate_posekit_openpose_export_with_source_keypoints(
    request: &PosekitOpenPoseExportRequest,
    source_keypoints: Option<&serde_json::Value>,
) -> AtelierResult<PosekitOpenPoseExport> {
    validate_posekit_openpose_export_request(request)?;
    let yaw = request.yaw_deg.round() as i32;
    let pitch = request.pitch_deg.round() as i32;
    let zoom_percent = (request.zoom.clamp(0.4, 2.2) * 100.0).round() as i32;
    let marker_layers = PosekitMarkerLayers {
        face: request.include_face,
        body: request.include_body,
        hands: request.include_hands,
    };
    let mut openpose_json = match source_keypoints {
        Some(source_keypoints) => posekit_openpose_json_from_source_keypoints(
            request,
            yaw,
            pitch,
            zoom_percent,
            source_keypoints,
        )?,
        None => posekit_openpose_json(request, yaw, pitch, zoom_percent),
    };
    apply_posekit_framing(&mut openpose_json, &request.framing)?;
    let applied_marker_edit_count =
        apply_posekit_marker_edits(&mut openpose_json, &request.marker_edits, &marker_layers)?;
    validate_keypoints(&openpose_json)?;
    validate_posekit_export_keypoints(&openpose_json, &marker_layers)?;
    let openpose_json_bytes = serde_json::to_vec(&openpose_json)
        .map_err(|err| AtelierError::Validation(err.to_string()))?;
    let openpose_png_bytes = render_posekit_openpose_png(&openpose_json).map_err(AtelierError::Validation)?;
    let openpose_json_sha256 = sha256_hex(&openpose_json_bytes);
    let openpose_png_sha256 = sha256_hex(&openpose_png_bytes);
    let content_hash = sha256_hex_joined(&[&openpose_json_bytes, &openpose_png_bytes]);
    let receipt_ref = format!("preview://atelier/posekit/openpose/{content_hash}/receipt");
    Ok(PosekitOpenPoseExport {
        schema_id: POSEKIT_OPENPOSE_EXPORT_SCHEMA_ID.to_string(),
        source_ref: request.source_ref.trim().to_string(),
        yaw_deg: yaw,
        pitch_deg: pitch,
        zoom_percent,
        framing: request.framing,
        marker_layers,
        applied_marker_edit_count,
        width: POSEKIT_OPENPOSE_EXPORT_WIDTH,
        height: POSEKIT_OPENPOSE_EXPORT_HEIGHT,
        openpose_json,
        openpose_json_bytes,
        openpose_png_bytes,
        openpose_json_sha256,
        openpose_png_sha256,
        content_hash,
        receipt_ref,
    })
}

fn validate_posekit_openpose_export_request(
    request: &PosekitOpenPoseExportRequest,
) -> AtelierResult<()> {
    if request.source_ref.trim().is_empty() || request.source_ref.trim() != request.source_ref {
        return Err(AtelierError::Validation(
            "Posekit OpenPose export source_ref must be non-empty and unpadded".into(),
        ));
    }
    validate_pose_context_ref("source_ref", &request.source_ref)?;
    validate_finite_range("yaw_deg", request.yaw_deg, -180.0, 180.0)?;
    validate_finite_range("pitch_deg", request.pitch_deg, -45.0, 45.0)?;
    validate_finite_range("zoom", request.zoom, 0.4, 2.2)?;
    validate_posekit_framing(&request.framing)?;
    if !(request.include_face || request.include_body || request.include_hands) {
        return Err(AtelierError::Validation(
            "Posekit OpenPose export requires at least one marker layer".into(),
        ));
    }
    Ok(())
}

fn validate_finite_range(field: &str, value: f32, min: f32, max: f32) -> AtelierResult<()> {
    if !value.is_finite() {
        return Err(AtelierError::Validation(format!(
            "Posekit OpenPose export {field} must be finite"
        )));
    }
    if value < min || value > max {
        return Err(AtelierError::Validation(format!(
            "Posekit OpenPose export {field}={value} outside [{min}, {max}]"
        )));
    }
    Ok(())
}

fn posekit_openpose_json(
    request: &PosekitOpenPoseExportRequest,
    yaw_deg: i32,
    pitch_deg: i32,
    zoom_percent: i32,
) -> serde_json::Value {
    serde_json::json!({
        "version": 1.3,
        "handshake_schema": POSEKIT_OPENPOSE_EXPORT_SCHEMA_ID,
        "source_ref": request.source_ref.trim(),
        "rig_id": request.rig_id.map(|rig_id| rig_id.to_string()),
        "canvas": {
            "width": POSEKIT_OPENPOSE_EXPORT_WIDTH,
            "height": POSEKIT_OPENPOSE_EXPORT_HEIGHT,
        },
        "pose_state": {
            "yaw_deg": yaw_deg,
            "pitch_deg": pitch_deg,
            "zoom_percent": zoom_percent,
            "openpose_generation": {
                "mode": "procedural-posekit-preview",
                "yaw_deg": yaw_deg,
                "pitch_deg": pitch_deg,
                "zoom_percent": zoom_percent,
            },
            "marker_layers": {
                "face": request.include_face,
                "body": request.include_body,
                "hands": request.include_hands,
            },
            "framing": posekit_framing_json(&request.framing),
            "marker_edits": posekit_marker_edits_json(&request.marker_edits),
        },
        "people": [{
            "pose_keypoints_2d": posekit_body_keypoints(
                request.yaw_deg,
                request.pitch_deg,
                request.zoom,
                request.include_body,
            ),
            "face_keypoints_2d": posekit_face_keypoints(
                request.yaw_deg,
                request.pitch_deg,
                request.zoom,
                request.include_face,
            ),
            "hand_left_keypoints_2d": posekit_hand_keypoints(
                request.yaw_deg,
                request.pitch_deg,
                request.zoom,
                request.include_hands,
                -1.0,
            ),
            "hand_right_keypoints_2d": posekit_hand_keypoints(
                request.yaw_deg,
                request.pitch_deg,
                request.zoom,
                request.include_hands,
                1.0,
            ),
        }],
    })
}

fn posekit_openpose_json_from_source_keypoints(
    request: &PosekitOpenPoseExportRequest,
    yaw_deg: i32,
    pitch_deg: i32,
    zoom_percent: i32,
    source_keypoints: &serde_json::Value,
) -> AtelierResult<serde_json::Value> {
    validate_keypoints(source_keypoints)?;
    validate_source_keypoints_for_posekit_projection(source_keypoints)?;
    Ok(serde_json::json!({
        "version": 1.3,
        "handshake_schema": POSEKIT_OPENPOSE_EXPORT_SCHEMA_ID,
        "source_ref": request.source_ref.trim(),
        "rig_id": request.rig_id.map(|rig_id| rig_id.to_string()),
        "source_keypoints_ref": "atelier_pose_rig.keypoints_json",
        "canvas": {
            "width": POSEKIT_OPENPOSE_EXPORT_WIDTH,
            "height": POSEKIT_OPENPOSE_EXPORT_HEIGHT,
        },
        "pose_state": {
            "yaw_deg": yaw_deg,
            "pitch_deg": pitch_deg,
            "zoom_percent": zoom_percent,
            "source_keypoint_projection": {
                "mode": "native-rig-to-openpose",
                "yaw_deg": yaw_deg,
                "pitch_deg": pitch_deg,
                "zoom_percent": zoom_percent,
            },
            "marker_layers": {
                "face": request.include_face,
                "body": request.include_body,
                "hands": request.include_hands,
            },
            "framing": posekit_framing_json(&request.framing),
            "marker_edits": posekit_marker_edits_json(&request.marker_edits),
        },
        "people": [{
            "pose_keypoints_2d": if request.include_body {
                projected_source_keypoint_array(
                    request,
                    source_keypoints,
                    "pose_keypoints_2d",
                    BODY_KEYPOINT_COUNT,
                    true,
                )?
            } else {
                zero_keypoints(BODY_KEYPOINT_COUNT)
            },
            "face_keypoints_2d": if request.include_face {
                projected_source_keypoint_array(
                    request,
                    source_keypoints,
                    "face_keypoints_2d",
                    FACE_KEYPOINT_COUNT,
                    false,
                )?
            } else {
                zero_keypoints(FACE_KEYPOINT_COUNT)
            },
            "hand_left_keypoints_2d": if request.include_hands {
                projected_source_keypoint_array(
                    request,
                    source_keypoints,
                    "hand_left_keypoints_2d",
                    HAND_KEYPOINT_COUNT,
                    false,
                )?
            } else {
                zero_keypoints(HAND_KEYPOINT_COUNT)
            },
            "hand_right_keypoints_2d": if request.include_hands {
                projected_source_keypoint_array(
                    request,
                    source_keypoints,
                    "hand_right_keypoints_2d",
                    HAND_KEYPOINT_COUNT,
                    false,
                )?
            } else {
                zero_keypoints(HAND_KEYPOINT_COUNT)
            },
        }],
    }))
}

fn projected_source_keypoint_array(
    request: &PosekitOpenPoseExportRequest,
    source_keypoints: &serde_json::Value,
    field: &str,
    count: usize,
    required: bool,
) -> AtelierResult<Vec<f32>> {
    let mut points = source_keypoint_array(source_keypoints, field, count, required)?;
    apply_posekit_source_projection(&mut points, request);
    Ok(points)
}

fn source_keypoint_array(
    source_keypoints: &serde_json::Value,
    field: &str,
    count: usize,
    required: bool,
) -> AtelierResult<Vec<f32>> {
    let Some(person) = source_keypoints
        .get("people")
        .and_then(|people| people.as_array())
        .and_then(|people| people.first())
    else {
        return Err(AtelierError::Validation(
            "pose keypoints_json must contain a non-empty people[] array".into(),
        ));
    };
    let Some(value) = person.get(field) else {
        return if required {
            Err(AtelierError::Validation(format!(
                "pose keypoints_json missing required {field}"
            )))
        } else {
            Ok(zero_keypoints(count))
        };
    };
    let array = value.as_array().ok_or_else(|| {
        AtelierError::Validation(format!("pose keypoints field {field} must be an array"))
    })?;
    if array.len() != count * 3 {
        return Err(AtelierError::Validation(format!(
            "pose keypoints field {field} must have {} values",
            count * 3
        )));
    }
    array
        .iter()
        .map(|value| {
            value.as_f64().map(|value| value as f32).ok_or_else(|| {
                AtelierError::Validation(format!(
                    "pose keypoints field {field} contains a non-number"
                ))
            })
        })
        .collect()
}

fn validate_source_keypoints_for_posekit_projection(
    source_keypoints: &serde_json::Value,
) -> AtelierResult<()> {
    let Some(person) = source_keypoints
        .get("people")
        .and_then(|people| people.as_array())
        .and_then(|people| people.first())
    else {
        return Err(AtelierError::Validation(
            "pose keypoints_json must contain a non-empty people[] array".into(),
        ));
    };

    for (field, count, required) in [
        ("pose_keypoints_2d", BODY_KEYPOINT_COUNT, true),
        ("face_keypoints_2d", FACE_KEYPOINT_COUNT, false),
        ("hand_left_keypoints_2d", HAND_KEYPOINT_COUNT, false),
        ("hand_right_keypoints_2d", HAND_KEYPOINT_COUNT, false),
    ] {
        let Some(value) = person.get(field) else {
            if required {
                return Err(AtelierError::Validation(format!(
                    "pose keypoints_json missing required {field}"
                )));
            }
            continue;
        };
        if value.is_null() {
            if required {
                return Err(AtelierError::Validation(format!(
                    "pose keypoints_json missing required {field}"
                )));
            }
            continue;
        }
        let array = value.as_array().ok_or_else(|| {
            AtelierError::Validation(format!("pose keypoints field {field} must be an array"))
        })?;
        if array.len() != count * 3 {
            return Err(AtelierError::Validation(format!(
                "pose keypoints field {field} must have {} values",
                count * 3
            )));
        }
        for triple in array.chunks_exact(3) {
            let x = value_as_f32(&triple[0], field)?;
            let y = value_as_f32(&triple[1], field)?;
            let confidence = value_as_f32(&triple[2], field)?;
            if !(0.0..=1.0).contains(&confidence) {
                return Err(AtelierError::Validation(format!(
                    "pose source keypoints field {field} confidence must be in 0..=1 before projection"
                )));
            }
            if confidence <= 0.0 {
                continue;
            }
            if x < 0.0
                || y < 0.0
                || x > POSEKIT_OPENPOSE_EXPORT_WIDTH as f32
                || y > POSEKIT_OPENPOSE_EXPORT_HEIGHT as f32
            {
                return Err(AtelierError::Validation(format!(
                    "pose source keypoints field {field} has a visible point outside the export canvas before projection"
                )));
            }
        }
    }

    Ok(())
}

fn apply_posekit_source_projection(points: &mut [f32], request: &PosekitOpenPoseExportRequest) {
    let yaw_bias = request.yaw_deg.clamp(-180.0, 180.0) / 180.0;
    let yaw_squash = 1.0 - yaw_bias.abs() * 0.35;
    let pitch_shift = request.pitch_deg.clamp(-45.0, 45.0) / 45.0 * 42.0;
    let zoom = request.zoom.clamp(0.4, 2.2);
    let center_x = POSEKIT_OPENPOSE_EXPORT_WIDTH as f32 * 0.5;
    let center_y = POSEKIT_OPENPOSE_EXPORT_HEIGHT as f32 * 0.5;

    for triple in points.chunks_exact_mut(3) {
        let confidence = triple[2];
        if confidence <= 0.0 {
            continue;
        }

        let dx = (triple[0] - center_x) * zoom;
        let dy = (triple[1] - center_y) * zoom;
        let projected_x = center_x + dx * yaw_squash + yaw_bias * 72.0;
        let projected_y = center_y + dy + pitch_shift;

        triple[0] = round_posekit_coordinate(projected_x)
            .clamp(1.0, (POSEKIT_OPENPOSE_EXPORT_WIDTH - 1) as f64) as f32;
        triple[1] = round_posekit_coordinate(projected_y)
            .clamp(1.0, (POSEKIT_OPENPOSE_EXPORT_HEIGHT - 1) as f64) as f32;
        triple[2] = round_posekit_confidence(confidence.clamp(0.0, 1.0)) as f32;
    }
}

fn validate_posekit_framing(framing: &PosekitExportFraming) -> AtelierResult<()> {
    if !(18..=120).contains(&framing.lens_mm) {
        return Err(AtelierError::Validation(
            "Posekit OpenPose export lens_mm must be in 18..=120".into(),
        ));
    }
    for (field, value) in [
        ("padding_top_px", framing.padding_top_px),
        ("padding_right_px", framing.padding_right_px),
        ("padding_bottom_px", framing.padding_bottom_px),
        ("padding_left_px", framing.padding_left_px),
    ] {
        if !(0..=256).contains(&value) {
            return Err(AtelierError::Validation(format!(
                "Posekit OpenPose export {field} must be in 0..=256"
            )));
        }
    }
    let content_width =
        POSEKIT_OPENPOSE_EXPORT_WIDTH - framing.padding_left_px - framing.padding_right_px;
    let content_height =
        POSEKIT_OPENPOSE_EXPORT_HEIGHT - framing.padding_top_px - framing.padding_bottom_px;
    if content_width < 128 || content_height < 128 {
        return Err(AtelierError::Validation(
            "Posekit OpenPose export black-space padding leaves less than 128px content area"
                .into(),
        ));
    }
    Ok(())
}

fn posekit_framing_json(framing: &PosekitExportFraming) -> serde_json::Value {
    serde_json::json!({
        "preset": framing.preset.as_token(),
        "lens_mm": framing.lens_mm,
        "padding_top_px": framing.padding_top_px,
        "padding_right_px": framing.padding_right_px,
        "padding_bottom_px": framing.padding_bottom_px,
        "padding_left_px": framing.padding_left_px,
        "content_rect": {
            "x": framing.padding_left_px,
            "y": framing.padding_top_px,
            "width": POSEKIT_OPENPOSE_EXPORT_WIDTH - framing.padding_left_px - framing.padding_right_px,
            "height": POSEKIT_OPENPOSE_EXPORT_HEIGHT - framing.padding_top_px - framing.padding_bottom_px,
        },
    })
}

fn posekit_marker_edits_json(edits: &[PosekitMarkerEdit]) -> serde_json::Value {
    serde_json::Value::Array(
        edits
            .iter()
            .map(|edit| {
                serde_json::json!({
                    "family": edit.family.as_token(),
                    "index": edit.index,
                    "action": edit.action.as_token(),
                    "x": edit.x,
                    "y": edit.y,
                    "confidence": edit.confidence,
                })
            })
            .collect(),
    )
}

fn apply_posekit_framing(
    openpose_json: &mut serde_json::Value,
    framing: &PosekitExportFraming,
) -> AtelierResult<()> {
    validate_posekit_framing(framing)?;
    let scale = framing.lens_mm as f32 / 50.0;
    let source_center_x = POSEKIT_OPENPOSE_EXPORT_WIDTH as f32 * 0.5;
    let source_center_y = POSEKIT_OPENPOSE_EXPORT_HEIGHT as f32 * 0.5;
    let content_width =
        (POSEKIT_OPENPOSE_EXPORT_WIDTH - framing.padding_left_px - framing.padding_right_px) as f32;
    let content_height = (POSEKIT_OPENPOSE_EXPORT_HEIGHT
        - framing.padding_top_px
        - framing.padding_bottom_px) as f32;
    let content_center_x = framing.padding_left_px as f32 + content_width * 0.5;
    let content_center_y = framing.padding_top_px as f32 + content_height * 0.5;

    for field in [
        "pose_keypoints_2d",
        "face_keypoints_2d",
        "hand_left_keypoints_2d",
        "hand_right_keypoints_2d",
    ] {
        let values = openpose_keypoint_array_mut(openpose_json, field)?;
        for triple in values.chunks_exact_mut(3) {
            let confidence = value_as_f32(&triple[2], field)?;
            if confidence <= 0.0 {
                continue;
            }
            let x = value_as_f32(&triple[0], field)?;
            let y = value_as_f32(&triple[1], field)?;
            let framed_x = content_center_x + (x - source_center_x) * scale;
            let framed_y = content_center_y + (y - source_center_y) * scale;
            triple[0] = serde_json::json!(round_posekit_coordinate(framed_x));
            triple[1] = serde_json::json!(round_posekit_coordinate(framed_y));
        }
    }
    if let Some(pose_state) = openpose_json
        .get_mut("pose_state")
        .and_then(|value| value.as_object_mut())
    {
        pose_state.insert("framing".to_owned(), posekit_framing_json(framing));
    }
    Ok(())
}

fn apply_posekit_marker_edits(
    openpose_json: &mut serde_json::Value,
    edits: &[PosekitMarkerEdit],
    layers: &PosekitMarkerLayers,
) -> AtelierResult<usize> {
    for edit in edits {
        let (field, expected_count) = edit.family.field_and_count();
        if edit.index >= expected_count {
            return Err(AtelierError::Validation(format!(
                "Posekit marker edit index {} is outside {} marker count {}",
                edit.index,
                edit.family.as_token(),
                expected_count
            )));
        }
        if !edit.family.layer_enabled(layers) {
            return Err(AtelierError::Validation(format!(
                "Posekit marker edit family {} is disabled by marker layers",
                edit.family.as_token()
            )));
        }
        let values = openpose_keypoint_array_mut(openpose_json, field)?;
        let offset = edit.index * 3;
        match edit.action {
            PosekitMarkerEditAction::Remove => {
                values[offset] = serde_json::json!(0.0);
                values[offset + 1] = serde_json::json!(0.0);
                values[offset + 2] = serde_json::json!(0.0);
            }
            PosekitMarkerEditAction::Set | PosekitMarkerEditAction::Add => {
                let x = edit.x.ok_or_else(|| {
                    AtelierError::Validation("Posekit marker edit x is required".into())
                })?;
                let y = edit.y.ok_or_else(|| {
                    AtelierError::Validation("Posekit marker edit y is required".into())
                })?;
                let confidence = edit.confidence.ok_or_else(|| {
                    AtelierError::Validation("Posekit marker edit confidence is required".into())
                })?;
                validate_posekit_marker_coordinate("x", x)?;
                validate_posekit_marker_coordinate("y", y)?;
                validate_posekit_marker_confidence(confidence)?;
                if matches!(edit.action, PosekitMarkerEditAction::Add)
                    && !is_zero_marker_slot(&values[offset..offset + 3])?
                {
                    return Err(AtelierError::Validation(
                        "Posekit marker add can only fill an empty zero-confidence slot".into(),
                    ));
                }
                values[offset] = serde_json::json!(round_posekit_coordinate(x));
                values[offset + 1] = serde_json::json!(round_posekit_coordinate(y));
                values[offset + 2] = serde_json::json!(round_posekit_confidence(confidence));
            }
        }
    }
    Ok(edits.len())
}

fn openpose_keypoint_array_mut<'a>(
    openpose_json: &'a mut serde_json::Value,
    field: &str,
) -> AtelierResult<&'a mut Vec<serde_json::Value>> {
    openpose_json
        .get_mut("people")
        .and_then(|people| people.as_array_mut())
        .and_then(|people| people.first_mut())
        .and_then(|person| person.get_mut(field))
        .and_then(|value| value.as_array_mut())
        .ok_or_else(|| {
            AtelierError::Validation(format!("Posekit OpenPose JSON missing array {field}"))
        })
}

fn value_as_f32(value: &serde_json::Value, field: &str) -> AtelierResult<f32> {
    let number = value.as_f64().ok_or_else(|| {
        AtelierError::Validation(format!(
            "pose keypoints field {field} contains a non-number"
        ))
    })?;
    if !number.is_finite() {
        return Err(AtelierError::Validation(format!(
            "pose keypoints field {field} contains a non-finite number"
        )));
    }
    Ok(number as f32)
}

fn is_zero_marker_slot(values: &[serde_json::Value]) -> AtelierResult<bool> {
    Ok(value_as_f32(&values[0], "marker")? == 0.0
        && value_as_f32(&values[1], "marker")? == 0.0
        && value_as_f32(&values[2], "marker")? == 0.0)
}

fn validate_posekit_marker_coordinate(field: &str, value: f32) -> AtelierResult<()> {
    if !value.is_finite() {
        return Err(AtelierError::Validation(format!(
            "Posekit marker edit {field} must be finite"
        )));
    }
    let max = if field == "x" {
        POSEKIT_OPENPOSE_EXPORT_WIDTH as f32
    } else {
        POSEKIT_OPENPOSE_EXPORT_HEIGHT as f32
    };
    if value < 0.0 || value > max {
        return Err(AtelierError::Validation(format!(
            "Posekit marker edit {field} must be inside the export canvas"
        )));
    }
    Ok(())
}

fn validate_posekit_marker_confidence(value: f32) -> AtelierResult<()> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(AtelierError::Validation(
            "Posekit marker edit confidence must be finite and in 0..=1".into(),
        ));
    }
    Ok(())
}

fn validate_posekit_export_keypoints(
    openpose_json: &serde_json::Value,
    layers: &PosekitMarkerLayers,
) -> AtelierResult<()> {
    let mut visible = 0usize;
    let body_visible = validate_posekit_export_keypoint_field(
        openpose_json,
        "pose_keypoints_2d",
        BODY_KEYPOINT_COUNT,
    )?;
    visible += body_visible;
    if layers.body && body_visible == 0 {
        return Err(AtelierError::Validation(
            "Posekit body export cannot be all-zero after marker edits and framing".into(),
        ));
    }
    visible += validate_posekit_export_keypoint_field(
        openpose_json,
        "face_keypoints_2d",
        FACE_KEYPOINT_COUNT,
    )?;
    visible += validate_posekit_export_keypoint_field(
        openpose_json,
        "hand_left_keypoints_2d",
        HAND_KEYPOINT_COUNT,
    )?;
    visible += validate_posekit_export_keypoint_field(
        openpose_json,
        "hand_right_keypoints_2d",
        HAND_KEYPOINT_COUNT,
    )?;
    if visible == 0 {
        return Err(AtelierError::Validation(
            "Posekit OpenPose export would be blank after marker edits and framing".into(),
        ));
    }
    Ok(())
}

fn validate_posekit_export_keypoint_field(
    openpose_json: &serde_json::Value,
    field: &str,
    expected_count: usize,
) -> AtelierResult<usize> {
    let points = openpose_points(openpose_json, field, expected_count).map_err(AtelierError::Validation)?;
    let mut visible = 0usize;
    for (x, y, confidence) in points {
        if !x.is_finite() || !y.is_finite() || !confidence.is_finite() {
            return Err(AtelierError::Validation(format!(
                "Posekit OpenPose field {field} contains non-finite values"
            )));
        }
        if !(0.0..=1.0).contains(&confidence) {
            return Err(AtelierError::Validation(format!(
                "Posekit OpenPose field {field} confidence must be in 0..=1"
            )));
        }
        if confidence <= 0.0 {
            continue;
        }
        if x < 0.0
            || y < 0.0
            || x > POSEKIT_OPENPOSE_EXPORT_WIDTH as f32
            || y > POSEKIT_OPENPOSE_EXPORT_HEIGHT as f32
        {
            return Err(AtelierError::Validation(format!(
                "Posekit OpenPose field {field} has a visible point outside the export canvas"
            )));
        }
        visible += 1;
    }
    Ok(visible)
}

fn round_posekit_coordinate(value: f32) -> f64 {
    ((value as f64) * 10.0).round() / 10.0
}

fn round_posekit_confidence(value: f32) -> f64 {
    ((value as f64) * 100.0).round() / 100.0
}

fn posekit_pose_center(yaw_deg: f32, pitch_deg: f32) -> (f32, f32) {
    (
        POSEKIT_OPENPOSE_EXPORT_WIDTH as f32 * 0.5 + yaw_deg / 180.0 * 72.0,
        POSEKIT_OPENPOSE_EXPORT_HEIGHT as f32 * 0.51 + pitch_deg / 45.0 * 42.0,
    )
}

fn posekit_body_keypoints(yaw_deg: f32, pitch_deg: f32, zoom: f32, visible: bool) -> Vec<f32> {
    if !visible {
        return zero_keypoints(BODY_KEYPOINT_COUNT);
    }
    let (center_x, center_y) = posekit_pose_center(yaw_deg, pitch_deg);
    let scale = zoom.clamp(0.4, 2.2);
    let yaw_bias = yaw_deg / 180.0;
    let shoulder = 86.0 * scale * (1.0 - yaw_bias.abs() * 0.28);
    let hip = 52.0 * scale * (1.0 - yaw_bias.abs() * 0.18);
    let points = [
        (center_x, center_y - 170.0 * scale, 0.95),
        (center_x, center_y - 102.0 * scale, 0.94),
        (center_x - shoulder, center_y - 92.0 * scale, 0.91),
        (
            center_x - shoulder - 54.0 * scale,
            center_y - 34.0 * scale,
            0.86,
        ),
        (
            center_x - shoulder - 70.0 * scale,
            center_y + 34.0 * scale,
            0.82,
        ),
        (center_x + shoulder, center_y - 92.0 * scale, 0.91),
        (
            center_x + shoulder + 54.0 * scale,
            center_y - 34.0 * scale,
            0.86,
        ),
        (
            center_x + shoulder + 70.0 * scale,
            center_y + 34.0 * scale,
            0.82,
        ),
        (center_x - hip, center_y + 46.0 * scale, 0.90),
        (
            center_x - hip - 22.0 * scale,
            center_y + 142.0 * scale,
            0.86,
        ),
        (
            center_x - hip - 18.0 * scale,
            center_y + 238.0 * scale,
            0.82,
        ),
        (center_x + hip, center_y + 46.0 * scale, 0.90),
        (
            center_x + hip + 22.0 * scale,
            center_y + 142.0 * scale,
            0.86,
        ),
        (
            center_x + hip + 18.0 * scale,
            center_y + 238.0 * scale,
            0.82,
        ),
        (
            center_x - 18.0 * scale - yaw_bias * 8.0,
            center_y - 180.0 * scale,
            0.80,
        ),
        (
            center_x + 18.0 * scale - yaw_bias * 8.0,
            center_y - 180.0 * scale,
            0.80,
        ),
        (
            center_x - 42.0 * scale - yaw_bias * 10.0,
            center_y - 164.0 * scale,
            0.76,
        ),
        (
            center_x + 42.0 * scale - yaw_bias * 10.0,
            center_y - 164.0 * scale,
            0.76,
        ),
    ];
    flatten_posekit_keypoints(&points)
}

fn posekit_face_keypoints(yaw_deg: f32, pitch_deg: f32, zoom: f32, visible: bool) -> Vec<f32> {
    if !visible {
        return zero_keypoints(FACE_KEYPOINT_COUNT);
    }
    let (center_x, center_y) = posekit_pose_center(yaw_deg, pitch_deg);
    let scale = zoom.clamp(0.4, 2.2);
    let yaw_bias = yaw_deg / 180.0;
    let mut points = Vec::with_capacity(FACE_KEYPOINT_COUNT);
    for index in 0..FACE_KEYPOINT_COUNT {
        let theta = index as f32 / FACE_KEYPOINT_COUNT as f32 * std::f32::consts::TAU;
        let x = center_x
            + theta.cos() * 34.0 * scale * (1.0 - yaw_bias.abs() * 0.32)
            + yaw_bias * 14.0 * scale;
        let y = center_y - 170.0 * scale + theta.sin() * 45.0 * scale;
        points.push((x, y, 0.78));
    }
    flatten_posekit_keypoints(&points)
}

fn posekit_hand_keypoints(
    yaw_deg: f32,
    pitch_deg: f32,
    zoom: f32,
    visible: bool,
    side: f32,
) -> Vec<f32> {
    if !visible {
        return zero_keypoints(HAND_KEYPOINT_COUNT);
    }
    let (center_x, center_y) = posekit_pose_center(yaw_deg, pitch_deg);
    let scale = zoom.clamp(0.4, 2.2);
    let wrist_x = center_x + side * 158.0 * scale;
    let wrist_y = center_y + 34.0 * scale;
    let mut points = Vec::with_capacity(HAND_KEYPOINT_COUNT);
    for index in 0..HAND_KEYPOINT_COUNT {
        let finger = (index / 4) as f32;
        let joint = (index % 4) as f32;
        points.push((
            wrist_x + side * (finger - 2.0) * 8.0 * scale,
            wrist_y - joint * 13.0 * scale - finger * 2.0 * scale,
            0.70,
        ));
    }
    flatten_posekit_keypoints(&points)
}

fn flatten_posekit_keypoints(points: &[(f32, f32, f32)]) -> Vec<f32> {
    let mut flattened = Vec::with_capacity(points.len() * 3);
    for (x, y, confidence) in points {
        flattened.push((x * 10.0).round() / 10.0);
        flattened.push((y * 10.0).round() / 10.0);
        flattened.push((confidence * 100.0).round() / 100.0);
    }
    flattened
}

fn zero_keypoints(count: usize) -> Vec<f32> {
    vec![0.0; count * 3]
}

/// sha256 over several buffers in order (the export `content_hash` binds the
/// JSON and PNG payloads together). Single-buffer hashing goes through the
/// crate-level `storage::artifacts::sha256_hex`.
fn sha256_hex_joined(chunks: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for chunk in chunks {
        hasher.update(chunk);
    }
    hex::encode(hasher.finalize())
}

fn validate_pose_content_hash(content_hash: &str) -> AtelierResult<()> {
    let trimmed = content_hash.trim();
    if trimmed.is_empty()
        || trimmed != content_hash
        || content_hash.chars().any(char::is_whitespace)
    {
        return Err(AtelierError::Validation(
            "content_hash must be non-empty, unpadded, and no-space".into(),
        ));
    }
    Ok(())
}

fn validate_pose_sidecar_artifact_ref(artifact_ref: &str) -> AtelierResult<()> {
    reject_legacy_runtime_ref("artifact_ref", artifact_ref)?;
    if !artifact_ref.starts_with("artifact://.handshake/artifacts/") {
        return Err(AtelierError::Validation(
            "artifact_ref must be a native ArtifactStore payload handle".into(),
        ));
    }
    if artifact_ref.chars().any(char::is_whitespace) || artifact_ref.contains('\\') {
        return Err(AtelierError::Validation(
            "artifact_ref must be a portable no-space ArtifactStore handle".into(),
        ));
    }
    Ok(())
}

fn validate_pose_sidecar_manifest_ref(artifact_ref: &str, manifest_ref: &str) -> AtelierResult<()> {
    reject_legacy_runtime_ref("manifest_ref", manifest_ref)?;
    if !manifest_ref.starts_with("artifact://.handshake/artifacts/")
        || !manifest_ref.ends_with("/artifact.json")
    {
        return Err(AtelierError::Validation(
            "manifest_ref must be a native ArtifactStore artifact manifest handle".into(),
        ));
    }
    if manifest_ref.chars().any(char::is_whitespace) || manifest_ref.contains('\\') {
        return Err(AtelierError::Validation(
            "manifest_ref must be a portable no-space ArtifactStore handle".into(),
        ));
    }
    let expected = artifact_ref
        .strip_suffix("/payload")
        .map(|artifact_root| format!("{artifact_root}/artifact.json"))
        .ok_or_else(|| {
            AtelierError::Validation(
                "artifact_ref must be a native ArtifactStore payload handle ending in /payload"
                    .into(),
            )
        })?;
    if manifest_ref != expected {
        return Err(AtelierError::Validation(format!(
            "manifest_ref must point to the same ArtifactStore artifact manifest: expected {expected}"
        )));
    }
    Ok(())
}

fn validate_pose_context_ref(field: &str, value: &str) -> AtelierResult<()> {
    reject_legacy_runtime_ref(field, value)?;
    if value.chars().any(char::is_whitespace) || value.contains('\\') {
        return Err(AtelierError::Validation(format!(
            "{field} must be a portable no-space ref"
        )));
    }
    Ok(())
}

fn validate_pose_sidecar(new: &NewPoseSidecar) -> AtelierResult<()> {
    validate_pose_sidecar_artifact_ref(&new.artifact_ref)?;
    validate_pose_sidecar_manifest_ref(&new.artifact_ref, &new.manifest_ref)?;
    validate_pose_content_hash(&new.content_hash)?;
    if new.byte_len <= 0 {
        return Err(AtelierError::Validation("byte_len must be positive".into()));
    }
    if new.width <= 0 || new.height <= 0 {
        return Err(AtelierError::Validation(
            "pose sidecar width/height must be positive".into(),
        ));
    }
    let mime = new.mime.trim();
    if mime != new.mime || mime != new.kind.expected_mime() {
        return Err(AtelierError::Validation(format!(
            "mime for {} must be {}",
            new.kind.as_token(),
            new.kind.expected_mime()
        )));
    }
    match new.status {
        PoseSidecarStatus::Rendered if new.error_message.is_some() => {
            return Err(AtelierError::Validation(
                "rendered pose sidecar error_message must be empty".into(),
            ));
        }
        PoseSidecarStatus::Failed => {
            let Some(error_message) = &new.error_message else {
                return Err(AtelierError::Validation(
                    "failed pose sidecar must include error_message".into(),
                ));
            };
            if error_message.trim().is_empty() || error_message.trim() != error_message {
                return Err(AtelierError::Validation(
                    "failed pose sidecar error_message must be non-empty and unpadded".into(),
                ));
            }
        }
        _ => {}
    }
    validate_pose_sidecar_artifact_payload(new)?;
    Ok(())
}

/// A sidecar row is only as trustworthy as the ArtifactStore payload it points
/// at: the manifest must exist, the payload must re-hash to the manifest, the
/// row's hash/size/mime must equal the manifest, and the payload must decode
/// as what the `kind` claims (OpenPose JSON with valid keypoints, or a PNG whose
/// dimensions match `width`/`height`). This is what lets the Posekit byte route
/// serve sidecar-bound bytes without re-deriving trust at read time.
fn validate_pose_sidecar_artifact_payload(new: &NewPoseSidecar) -> AtelierResult<()> {
    let (layer, artifact_id) = parse_pose_sidecar_artifact_handle(&new.artifact_ref)?;
    let workspace_root = resolve_workspace_root().map_err(|err| {
        AtelierError::Validation(format!("ArtifactStore root unavailable: {err}"))
    })?;
    let manifest = read_artifact_manifest(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!("ArtifactStore manifest validation failed: {err}"))
    })?;
    validate_artifact_content_hash(&workspace_root, layer, artifact_id).map_err(|err| {
        AtelierError::Validation(format!(
            "ArtifactStore content hash validation failed: {err}"
        ))
    })?;
    if manifest.content_hash != new.content_hash {
        return Err(AtelierError::Validation(
            "pose sidecar content_hash does not match ArtifactStore manifest".into(),
        ));
    }
    if manifest.size_bytes != new.byte_len as u64 {
        return Err(AtelierError::Validation(
            "pose sidecar byte_len does not match ArtifactStore manifest".into(),
        ));
    }
    if manifest.mime != new.mime {
        return Err(AtelierError::Validation(
            "pose sidecar mime does not match ArtifactStore manifest".into(),
        ));
    }
    let payload_path = artifact_root_dir(&workspace_root, layer, artifact_id).join("payload");
    let payload = fs::read(&payload_path).map_err(|err| {
        AtelierError::Validation(format!(
            "pose sidecar ArtifactStore payload could not be read: {err}"
        ))
    })?;
    match new.kind {
        PoseSidecarKind::OpenPoseJson => {
            let payload_json: serde_json::Value =
                serde_json::from_slice(&payload).map_err(|err| {
                    AtelierError::Validation(format!(
                        "openpose_json sidecar payload is not valid JSON: {err}"
                    ))
                })?;
            validate_keypoints(&payload_json)?;
        }
        PoseSidecarKind::OpenPosePng | PoseSidecarKind::ConditioningPng => {
            let image = image::load_from_memory(&payload).map_err(|err| {
                AtelierError::Validation(format!(
                    "pose PNG sidecar payload is not a decodable image: {err}"
                ))
            })?;
            if image.width() as i32 != new.width || image.height() as i32 != new.height {
                return Err(AtelierError::Validation(
                    "pose PNG sidecar dimensions do not match decoded payload".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Split a native ArtifactStore payload ref
/// (`artifact://.handshake/artifacts/<layer>/<uuid>/payload`) into its layer and
/// artifact id. Shared with the Posekit byte route so both sides accept exactly
/// the same ref grammar.
pub fn parse_pose_sidecar_artifact_handle(
    artifact_ref: &str,
) -> AtelierResult<(ArtifactLayer, Uuid)> {
    let path = artifact_ref
        .strip_prefix("artifact://.handshake/artifacts/")
        .and_then(|value| value.strip_suffix("/payload"))
        .ok_or_else(|| {
            AtelierError::Validation(
                "artifact_ref must be artifact://.handshake/artifacts/<layer>/<uuid>/payload"
                    .into(),
            )
        })?;
    let mut parts = path.split('/');
    let layer = match parts.next() {
        Some("L1") => ArtifactLayer::L1,
        Some("L2") => ArtifactLayer::L2,
        Some("L3") => ArtifactLayer::L3,
        Some("L4") => ArtifactLayer::L4,
        Some(other) => {
            return Err(AtelierError::Validation(format!(
                "unsupported ArtifactStore layer in pose sidecar ref: {other}"
            )));
        }
        None => {
            return Err(AtelierError::Validation(
                "missing ArtifactStore layer in pose sidecar ref".into(),
            ));
        }
    };
    let artifact_id = parts
        .next()
        .ok_or_else(|| {
            AtelierError::Validation("missing ArtifactStore artifact id in pose sidecar ref".into())
        })
        .and_then(|value| {
            Uuid::parse_str(value).map_err(|err| {
                AtelierError::Validation(format!("invalid pose sidecar artifact id: {err}"))
            })
        })?;
    if parts.next().is_some() {
        return Err(AtelierError::Validation(
            "pose sidecar artifact ref has unexpected path suffix".into(),
        ));
    }
    Ok((layer, artifact_id))
}

fn rig_from_row(row: &PoseRow) -> AtelierResult<PoseRig> {
    let detector_status: String = row.get("detector_status");
    Ok(PoseRig {
        rig_id: row.get("rig_id"),
        character_internal_id: row.get("character_internal_id"),
        source_asset_id: row.get("source_asset_id"),
        source_ref: row.get("source_ref"),
        content_hash: row.get("content_hash"),
        canvas: CanvasSize {
            width: row.get("canvas_width"),
            height: row.get("canvas_height"),
        },
        detector_provider: row.get("detector_provider"),
        detector_model: row.get("detector_model"),
        detector_model_version: row.get("detector_model_version"),
        source_asset_version_ref: row.get("source_asset_version_ref"),
        source_asset_path_ref: row.get("source_asset_path_ref"),
        confidence_available: row.get("confidence_available"),
        detector_status: DetectorStatus::from_token(&detector_status)?,
        error_reason: row.get("error_reason"),
        keypoints_json: row.get("keypoints_json"),
        sidecar_ref: row.get("sidecar_ref"),
        created_at_utc: row.get("created_at_utc"),
    })
}

fn sidecar_from_row(row: &PoseRow) -> AtelierResult<PoseSidecar> {
    let kind: String = row.get("kind");
    let status: String = row.get("status");
    Ok(PoseSidecar {
        sidecar_id: row.get("sidecar_id"),
        rig_id: row.get("rig_id"),
        source_asset_id: row.get("source_asset_id"),
        source_ref: row.get("source_ref"),
        kind: PoseSidecarKind::from_token(&kind)?,
        role: row.get("role"),
        artifact_ref: row.get("artifact_ref"),
        manifest_ref: row.get("manifest_ref"),
        content_hash: row.get("content_hash"),
        byte_len: row.get("byte_len"),
        mime: row.get("mime"),
        width: row.get("width"),
        height: row.get("height"),
        status: PoseSidecarStatus::from_token(&status)?,
        error_message: row.get("error_message"),
        created_at_utc: row.get("created_at_utc"),
    })
}

#[derive(SurrealValue)]
struct PoseRigIdBinding {
    rig_ref: RecordId,
}

#[derive(Clone, SurrealValue)]
struct PoseSidecarWriteBindings {
    record_id: RecordId,
    rig_ref: RecordId,
    source_asset_ref: Option<RecordId>,
    source_ref: String,
    kind: String,
    role: String,
    artifact_ref: String,
    manifest_ref: String,
    content_hash: String,
    byte_len: i64,
    mime: String,
    width: i32,
    height: i32,
    status: String,
    error_message: Option<String>,
}

#[derive(SurrealValue)]
struct PoseSidecarIdentityBinding {
    rig_ref: RecordId,
    kind: String,
}

#[derive(SurrealValue)]
struct PoseSidecarArtifactRefBinding {
    artifact_ref: String,
}

macro_rules! rig_columns {
    () => {
        "rig_id, record::id(character_internal_id) AS character_internal_id, \
         IF source_asset_id = NONE { NONE } ELSE { record::id(source_asset_id) } AS source_asset_id, \
         source_ref, content_hash, canvas_width, canvas_height, detector_provider, \
         detector_model, detector_model_version, source_asset_version_ref, \
         source_asset_path_ref, confidence_available, detector_status, error_reason, \
         keypoints_json, sidecar_ref, created_at_utc"
    };
}

macro_rules! sidecar_columns {
    () => {
        "sidecar_id, record::id(rig_id) AS rig_id, \
         IF source_asset_id = NONE { NONE } ELSE { record::id(source_asset_id) } AS source_asset_id, \
         source_ref, kind, role, artifact_ref, manifest_ref, content_hash, byte_len, \
         mime, width, height, status, error_message, created_at_utc"
    };
}

const GET_POSE_RIG_STATEMENT: &str = concat!("SELECT ", rig_columns!(), " FROM $rig_ref LIMIT 1;");

const WRITE_POSE_SIDECAR_STATEMENT: &str = concat!(
    "RETURN { LET $existing = (SELECT VALUE id FROM atelier_pose_sidecar \
       WHERE rig_id = $domain.rig_ref AND kind = $domain.kind LIMIT 1)[0]; ",
    "LET $rid = IF $existing = NONE { $domain.record_id } ELSE { $existing }; ",
    atelier_event_sql!(),
    " UPSERT $rid MERGE { sidecar_id: record::id($rid), rig_id: $domain.rig_ref, \
       source_asset_id: $domain.source_asset_ref, source_ref: $domain.source_ref, \
       kind: $domain.kind, role: $domain.role, artifact_ref: $domain.artifact_ref, \
       manifest_ref: $domain.manifest_ref, content_hash: $domain.content_hash, \
       byte_len: $domain.byte_len, mime: $domain.mime, width: $domain.width, \
       height: $domain.height, status: $domain.status, error_message: $domain.error_message, \
       created_at_utc: time::now() }; ",
    "RETURN (SELECT ",
    sidecar_columns!(),
    " FROM ONLY $rid); };"
);

const FIND_POSE_SIDECAR_ID_STATEMENT: &str = "SELECT VALUE sidecar_id FROM atelier_pose_sidecar \
     WHERE rig_id = $rig_ref AND kind = $kind LIMIT 1;";

/// Reverse lookup for the Posekit byte route: the ONE sidecar row bound to an
/// ArtifactStore payload ref. `artifact_ref` is not unique in the schema, so
/// the newest row wins deterministically if a ref were ever re-bound.
const GET_POSE_SIDECAR_BY_ARTIFACT_REF_STATEMENT: &str = concat!(
    "SELECT ",
    sidecar_columns!(),
    " FROM atelier_pose_sidecar WHERE artifact_ref = $artifact_ref \
     ORDER BY created_at_utc DESC, sidecar_id DESC LIMIT 1;"
);

impl AtelierStore {
    /// Fetch a pose rig by id.
    pub async fn get_pose_rig(&self, rig_id: Uuid) -> AtelierResult<PoseRig> {
        let binding = PoseRigIdBinding {
            rig_ref: RecordId::new("atelier_pose_rig", SurrealUuid::from(rig_id)),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_POSE_RIG_STATEMENT, binding).await })
            })
            .await?;
        let row = row.ok_or_else(|| AtelierError::NotFound(format!("pose rig_id={rig_id}")))?;
        rig_from_row(&pose_row(row)?)
    }

    /// Register multiple typed pose sidecars for one rig (the OpenPose JSON +
    /// PNG pair a Posekit export produces). Every sidecar is validated against
    /// its ArtifactStore payload BEFORE the first write, so a bad member fails
    /// the whole batch without leaving a partial pair behind. Each row is then
    /// written together with its own `POSE_SIDECAR_RECORDED` event in one
    /// atomic statement (the `write_with_event` contract), preserving the
    /// one-event-per-sidecar ledger shape of the reference implementation.
    pub async fn record_pose_sidecars(
        &self,
        sidecars: &[NewPoseSidecar],
    ) -> AtelierResult<Vec<PoseSidecar>> {
        let Some(first) = sidecars.first() else {
            return Ok(Vec::new());
        };
        let rig_id = first.rig_id;
        for sidecar in sidecars {
            if sidecar.rig_id != rig_id {
                return Err(AtelierError::Validation(
                    "pose sidecar batch must target one rig_id".into(),
                ));
            }
            validate_pose_sidecar(sidecar)?;
        }
        let rig = self.get_pose_rig(rig_id).await?;
        let mut recorded = Vec::with_capacity(sidecars.len());
        for new in sidecars {
            recorded.push(self.write_pose_sidecar_row(new, &rig).await?);
        }
        Ok(recorded)
    }

    /// Resolve the sidecar row bound to an ArtifactStore payload ref, if any.
    /// This is the authority check the Posekit PNG byte route performs before
    /// serving bytes: a Posekit-shaped manifest alone is not enough.
    pub async fn get_pose_sidecar_by_artifact_ref(
        &self,
        artifact_ref: &str,
    ) -> AtelierResult<Option<PoseSidecar>> {
        let trimmed = artifact_ref.trim();
        if trimmed.is_empty() {
            return Err(AtelierError::Validation(
                "artifact_ref lookup must be non-empty".into(),
            ));
        }
        let binding = PoseSidecarArtifactRefBinding {
            artifact_ref: trimmed.to_owned(),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(GET_POSE_SIDECAR_BY_ARTIFACT_REF_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        row.map(|row| sidecar_from_row(&pose_row(row)?)).transpose()
    }

    async fn write_pose_sidecar_row(
        &self,
        new: &NewPoseSidecar,
        rig: &PoseRig,
    ) -> AtelierResult<PoseSidecar> {
        let identity = PoseSidecarIdentityBinding {
            rig_ref: RecordId::new("atelier_pose_rig", SurrealUuid::from(new.rig_id)),
            kind: new.kind.as_token().to_owned(),
        };
        let existing_id: Option<SurrealUuid> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(FIND_POSE_SIDECAR_ID_STATEMENT, identity)
                        .await
                })
            })
            .await?;
        let sidecar_id = existing_id.map(Into::into).unwrap_or_else(Uuid::now_v7);
        let bindings = PoseSidecarWriteBindings {
            record_id: RecordId::new("atelier_pose_sidecar", SurrealUuid::from(sidecar_id)),
            rig_ref: RecordId::new("atelier_pose_rig", SurrealUuid::from(new.rig_id)),
            source_asset_ref: rig
                .source_asset_id
                .map(|asset_id| RecordId::new("atelier_media_asset", SurrealUuid::from(asset_id))),
            source_ref: rig.source_ref.clone(),
            kind: new.kind.as_token().to_owned(),
            role: new.kind.as_token().to_owned(),
            artifact_ref: new.artifact_ref.clone(),
            manifest_ref: new.manifest_ref.clone(),
            content_hash: new.content_hash.clone(),
            byte_len: new.byte_len,
            mime: new.mime.clone(),
            width: new.width,
            height: new.height,
            status: new.status.as_token().to_owned(),
            error_message: new.error_message.clone(),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_POSE_SIDECAR_STATEMENT,
                bindings,
                POSE_SIDECAR_RECORDED,
                "atelier_pose_sidecar",
                &sidecar_id.to_string(),
                serde_json::json!({
                    "sidecar_id": sidecar_id,
                    "rig_id": new.rig_id,
                    "source_asset_id": rig.source_asset_id,
                    "source_ref": rig.source_ref,
                    "kind": new.kind.as_token(),
                    "role": new.kind.as_token(),
                    "artifact_ref": new.artifact_ref,
                    "manifest_ref": new.manifest_ref,
                    "content_hash": new.content_hash,
                    "byte_len": new.byte_len,
                    "mime": new.mime,
                    "width": new.width,
                    "height": new.height,
                    "status": new.status.as_token(),
                    "has_error_message": new.error_message.is_some(),
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("recording pose sidecar returned no row".to_owned())
        })?;
        sidecar_from_row(&pose_row(row)?)
    }
}
