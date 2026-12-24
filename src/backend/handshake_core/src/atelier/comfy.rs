//! ComfyUI custom-node intake -- governed records + receipts (MT-202).
//!
//! Spec authority: master-spec-v02.189 / spec-modules/06-mechanical-integrations.md
//! Section 6.9 "ComfyUI Custom-Node Intake (Normative)" (6.9.1 governed-job
//! containment LAW; 6.9.2 bridge-node presence detection; 6.9.3 capability
//! registration; 6.9.4 output routing into ArtifactStore; 6.9.5 EventLedger +
//! Flight-Recorder evidence; 6.9.6 SaveImage fallback boundary).
//!
//! legacy source (INTENT ONLY, never copied): `comfyui_node/legacy_bridge.py`
//! (the `LegacyBridgeNode` node: IMAGE outputs, `workflow_json`/`prompt`,
//! `seed`/`model`/`sampler`/`cfg`/`steps`, `filename_hint`, `character_id`,
//! and a bearer-token POST). The legacy source node executes generation, saves to a
//! ComfyUI output directory, and POSTs to a `localhost`/HTTP intake endpoint
//! with the raw image bytes and a bearer token. Handshake DELIBERATELY does NOT
//! reproduce any of that execution surface here: there is no socket, no process
//! spawn, no localhost endpoint, no polling, and no bytes-in-DB. This module is
//! the GOVERNED DATA + RECEIPT model only -- the durable records a
//! Workflow-Engine `engine.comfyui` AI Job writes THROUGH after it has already
//! probed/registered/materialized through the shared ArtifactStore. Actual tool
//! execution lives in the capability-gated Workflow-Engine job, OUT OF THIS
//! MODULE (LAW-COMFY-INTAKE-001).
//!
//! Translated contract (the load-bearing invariants from Section 6.9):
//!   * Containment (6.9.1): every record pins a `workflow_run_id`; this module
//!     stores/queries records, it never executes ComfyUI.
//!   * Probe (6.9.2): one `ComfyBridgeNodeProbeV1` per job start, idempotent on
//!     `workflow_run_id` (one probe per run); records `probe_outcome` and the
//!     `fallback_reason` required when the outcome is not `bridge_present`.
//!   * Registration (6.9.3): exactly one `ComfyBridgeCapabilityRecordV1` per
//!     job (idempotent on `workflow_run_id`); declared bridge outputs are stored
//!     as ordered child rows, and capability-rejected outputs are recorded as
//!     typed reject rows that are never routed.
//!   * Output routing (6.9.4): one `ComfyIntakeOutputRecordV1` per routed
//!     output, idempotent on `(workflow_run_id, content_hash)` so a retry
//!     re-delivery resolves to the existing `artifact_ref` (dedup evidence,
//!     6.9.5). Carries the workflow-receipt lineage: prompt-json ref, output
//!     image artifact_ref, graph hash, and seed (Section 9.12 STOCHASTIC pins).
//!   * SaveImage fallback (6.9.6): the same output record table, with
//!     `source_output_slot = 'saveimage_fallback'` and a null `registration_id`,
//!     marked by an explicit fallback-engaged record so the operator sees why the
//!     bridge path was not taken.
//!   * Receipt (6.9.5): a `ComfyIntakeReceiptV1` summary per run, recoverable so
//!     a no-context model can reconstruct exactly what intake produced.
//!   * Scrubbing (6.9.5 / LAW-COMFY-INTAKE-005): secrets, cookies, API tokens,
//!     and auth headers are never persisted. Records reference artifacts and
//!     graph node ids only. Free-form provenance is scrubbed on the way in
//!     (settings.rs redaction style) and never embeds credential material or
//!     machine-local absolute paths.
//!
//! Storage authority is the single embedded SurrealDB Handshake store only
//! (LAW-COMFY-INTAKE-004); legacy database fallbacks are forbidden.
//! Microtasks: MT-202 (ComfyUI intake records), MT-005 (event coverage).

use crate::capabilities::CapabilityRegistry;
use crate::storage::surreal::keyed_lock::LockKey;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use surrealdb::types::{RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

use super::intake::IntakeLane;
use super::{
    atelier_event_sql, reject_legacy_runtime_ref, AtelierError, AtelierResult, AtelierStore,
};

struct ComfyRow(serde_json::Map<String, serde_json::Value>);

impl ComfyRow {
    fn get<T, I>(&self, field: I) -> T
    where
        T: serde::de::DeserializeOwned,
        I: AsRef<str>,
    {
        let field = field.as_ref();
        serde_json::from_value(
            self.0
                .get(field)
                .unwrap_or_else(|| panic!("missing persisted Comfy field {field}"))
                .clone(),
        )
        .unwrap_or_else(|err| panic!("invalid persisted Comfy field {field}: {err}"))
    }
}

fn comfy_row(value: serde_json::Value) -> AtelierResult<ComfyRow> {
    value
        .as_object()
        .cloned()
        .map(ComfyRow)
        .ok_or_else(|| AtelierError::Internal("Comfy query returned a non-object row".to_owned()))
}

/// ComfyUI intake event families (MT-202, extends the MT-005 coverage set).
///
/// Mirrors the Section 6.9.5 evidence shape. Defined here so the parent can
/// fold these into [`super::event_family::ALL`] and the MT-005 coverage check
/// picks up every intake mutation.
pub mod comfy_event_family {
    /// A bridge-node presence probe was recorded (6.9.2; carries
    /// `probe_outcome`, `fallback_reason`).
    pub const PROBE_RECORDED: &str = "atelier.comfy.intake.probe.recorded";
    /// The bridge capability was registered for a job (6.9.3; carries declared
    /// output count + reject count).
    pub const CAPABILITY_REGISTERED: &str = "atelier.comfy.intake.capability.registered";
    /// A declared output was dropped by the capability gate (6.9.3 / 6.9.5;
    /// carries `output_slot`, reason). Never routed.
    pub const CAPABILITY_REJECTED: &str = "atelier.comfy.intake.capability.rejected";
    /// A routed output was materialized into the ArtifactStore (6.9.4; carries
    /// `artifact_ref`, `artifact_manifest_ref`, `routing_intent`).
    pub const OUTPUT_MATERIALIZED: &str = "atelier.comfy.intake.output.materialized";
    /// An idempotent re-delivery resolved to an existing artifact (6.9.4 /
    /// 6.9.5; carries the existing `artifact_ref`).
    pub const OUTPUT_DEDUPLICATED: &str = "atelier.comfy.intake.output.deduplicated";
    /// Routing degraded to the SaveImage scan fallback (6.9.6; carries
    /// `fallback_reason`).
    pub const FALLBACK_ENGAGED: &str = "atelier.comfy.intake.fallback.engaged";
    /// A per-job intake receipt was produced at job completion (6.9.5).
    pub const RECEIPT_PRODUCED: &str = "atelier.comfy.intake.receipt.produced";
    /// A durable workflow-level receipt was recorded for a ComfyUI run.
    pub const WORKFLOW_RECEIPT_RECORDED: &str = "atelier.comfy.workflow.receipt.recorded";
    /// A generated output was preserved because registration failed after save.
    pub const OUTPUT_REGISTRATION_FAILURE_RECORDED: &str =
        "atelier.comfy.output.registration_failure.recorded";
    /// A preserved generated output was retried into a normal intake output.
    pub const OUTPUT_REGISTRATION_FAILURE_RETRIED: &str =
        "atelier.comfy.output.registration_failure.retried";
    /// A replayable-workflow-inputs resolution was requested (MT-104/MT-130).
    pub const REPLAY_REQUESTED: &str = "atelier.replay.requested";
    /// All replay input artifact refs resolved to stored artifacts (MT-130).
    pub const REPLAY_COMPLETED: &str = "atelier.replay.completed";
    /// A replay request was rejected (unresolved/invalid/legacy ref) (MT-130).
    pub const REPLAY_FAILED: &str = "atelier.replay.failed";
    /// A versioned workflow spec was registered/upserted (MT-106).
    pub const WORKFLOW_SPEC_REGISTERED: &str = "atelier.comfy.workflow.spec.registered";
    /// Version metadata (pose/image-tool/comfy versions) was pinned for a run
    /// (MT-110).
    pub const VERSION_METADATA_RECORDED: &str = "atelier.comfy.version_metadata.recorded";
    /// A Comfy-compatible job request was enqueued (QUEUED) (MT-126).
    pub const JOB_ENQUEUED: &str = "atelier.comfy.job.enqueued";
    /// A queued job advanced to RUNNING (MT-127).
    pub const JOB_RUNNING: &str = "atelier.comfy.job.running";
    /// A running job resolved to COMPLETED (MT-127).
    pub const JOB_COMPLETED: &str = "atelier.comfy.job.completed";
    /// A job resolved to FAILED; partial evidence preserved if any (MT-128).
    pub const JOB_FAILED: &str = "atelier.comfy.job.failed";
    /// A QUEUED/RUNNING job was cancelled; partial evidence preserved (MT-128).
    pub const JOB_CANCELLED: &str = "atelier.comfy.job.cancelled";
    /// A QUEUED/RUNNING job timed out; partial evidence preserved (MT-128).
    pub const JOB_TIMED_OUT: &str = "atelier.comfy.job.timed_out";
    /// Partial evidence was attached to a job so no evidence is lost (MT-128).
    pub const JOB_PARTIAL_EVIDENCE_PRESERVED: &str = "atelier.comfy.job.partial_evidence.preserved";
    /// A structured diagnostic bundle was recorded for a failed pose/ComfyUI
    /// operation (MT-112; carries request/refs/versions/logs/artifacts +
    /// error taxonomy).
    pub const DIAGNOSTIC_BUNDLE_RECORDED: &str = "atelier.comfy.diagnostic_bundle.recorded";

    /// All ComfyUI intake event families (parity/coverage helper).
    pub const ALL: &[&str] = &[
        PROBE_RECORDED,
        CAPABILITY_REGISTERED,
        CAPABILITY_REJECTED,
        OUTPUT_MATERIALIZED,
        OUTPUT_DEDUPLICATED,
        FALLBACK_ENGAGED,
        RECEIPT_PRODUCED,
        WORKFLOW_RECEIPT_RECORDED,
        OUTPUT_REGISTRATION_FAILURE_RECORDED,
        OUTPUT_REGISTRATION_FAILURE_RETRIED,
        REPLAY_REQUESTED,
        REPLAY_COMPLETED,
        REPLAY_FAILED,
        WORKFLOW_SPEC_REGISTERED,
        VERSION_METADATA_RECORDED,
        JOB_ENQUEUED,
        JOB_RUNNING,
        JOB_COMPLETED,
        JOB_FAILED,
        JOB_CANCELLED,
        JOB_TIMED_OUT,
        JOB_PARTIAL_EVIDENCE_PRESERVED,
        DIAGNOSTIC_BUNDLE_RECORDED,
    ];
}

/// Re-export at module root so callers can write `comfy::PROBE_RECORDED`.
pub use comfy_event_family::{
    CAPABILITY_REGISTERED, CAPABILITY_REJECTED, DIAGNOSTIC_BUNDLE_RECORDED, FALLBACK_ENGAGED,
    JOB_CANCELLED, JOB_COMPLETED, JOB_ENQUEUED, JOB_FAILED, JOB_PARTIAL_EVIDENCE_PRESERVED,
    JOB_RUNNING, JOB_TIMED_OUT, OUTPUT_DEDUPLICATED, OUTPUT_MATERIALIZED,
    OUTPUT_REGISTRATION_FAILURE_RECORDED, OUTPUT_REGISTRATION_FAILURE_RETRIED, PROBE_RECORDED,
    RECEIPT_PRODUCED, REPLAY_COMPLETED, REPLAY_FAILED, REPLAY_REQUESTED, VERSION_METADATA_RECORDED,
    WORKFLOW_RECEIPT_RECORDED, WORKFLOW_SPEC_REGISTERED,
};

/// The slot token used for SaveImage-fallback output rows (Section 6.9.6). A
/// fallback output carries no in-graph slot, so this stable sentinel is stored
/// in `source_output_slot` with a null `registration_id`.
pub const SAVEIMAGE_FALLBACK_SLOT: &str = "saveimage_fallback";

/// Capability required to register and route governed ComfyUI bridge outputs.
pub const ENGINE_COMFYUI_CAPABILITY: &str = "engine.comfyui";

pub const COMFY_WORKFLOW_RECEIPT_SCHEMA: &str = "hsk.atelier.comfy.workflow_receipt@1";

const ENGINE_COMFYUI_GRANT_PREFIX: &str = "capgrant://engine.comfyui/";
const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Scrub credential-bearing keys from a free-form provenance JSON object before
/// it is persisted or echoed into an event payload (LAW-COMFY-INTAKE-005).
///
/// legacy source's node POSTed a bearer token and raw image bytes; Handshake stores
/// neither. Any object key whose (lowercased) name looks like an auth header,
/// cookie, token, secret, password, or bearer credential is replaced with a
/// redaction placeholder, recursively. This is intentionally conservative: it
/// matches by key name, never by value, so a benign value under a sensitive key
/// is still masked. Non-object inputs (scalars, arrays of scalars) pass through
/// unchanged because they cannot carry a credential under a key.
pub fn scrub_provenance(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, child) in map {
                if is_secret_key(key) {
                    out.insert(
                        key.clone(),
                        serde_json::Value::String(REDACTED_PLACEHOLDER.into()),
                    );
                } else {
                    out.insert(key.clone(), scrub_provenance(child));
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(scrub_provenance).collect())
        }
        other => other.clone(),
    }
}

/// Whether a JSON object key names credential material that must be scrubbed.
fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "authorization",
        "auth_header",
        "auth_token",
        "cookie",
        "token",
        "secret",
        "password",
        "passwd",
        "bearer",
        "api_key",
        "apikey",
        "access_key",
        "credential",
        "session_token",
    ];
    NEEDLES.iter().any(|needle| lowered.contains(needle))
}

/// Map a recorded governed ComfyUI output (`IntakeOutput`, Section 6.9.4) to the
/// Core intake lane it lands in (MT-107 / MT-108).
///
/// This is the image-sourcing adapter → Core intake-state bridge: a workflow
/// output that has been materialized through the ArtifactStore is routed into
/// the operator's accepted / pending / rejected lane vocabulary
/// ([`IntakeLane`]) so generated and imported outputs join the same triage
/// surface as folder-scanned sources. The decision is derived from the output's
/// [`RoutingIntent`]:
///   * `Artifact` — a first-class durable artifact → `Accepted` (it is a real,
///     gallery-visible output of the run).
///   * `Sidecar` — a durable sidecar bound to a primary → `Accepted` (it is a
///     materialized, lineage-bound output; sidecar visibility is a gallery
///     concern, not a triage-lane concern).
///   * `Transient` — a preview that is not persisted as a durable artifact →
///     `Skipped` (nothing durable to accept; the operator can re-run for a
///     persisted variant).
///
/// The function is pure and deterministic: the same output always maps to the
/// same lane, so the comfy→intake path produces idempotent, replay-stable lane
/// assignments. It never inspects credentials or raw bytes.
pub fn map_comfy_output_to_intake_lane(output: &IntakeOutput) -> IntakeLane {
    map_comfy_routing_intent_to_intake_lane(output.routing_intent)
}

/// Lane decision for a [`RoutingIntent`] without a full [`IntakeOutput`] record
/// (MT-108). Used to decide a lane at capability-declaration time, before an
/// output row exists, so the accepted/pending/rejected lanes are preserved for
/// both generated and imported outputs. Kept consistent with
/// [`map_comfy_output_to_intake_lane`] so there is exactly one routing rule.
pub fn map_comfy_routing_intent_to_intake_lane(routing_intent: RoutingIntent) -> IntakeLane {
    match routing_intent {
        RoutingIntent::Artifact | RoutingIntent::Sidecar => IntakeLane::Accepted,
        RoutingIntent::Transient => IntakeLane::Skipped,
    }
}

/// A Handshake-native ComfyUI execution endpoint reference and its declared
/// kind (MT-109). This is the adapter-boundary contract: Comfy-compatible
/// workflow execution is an integrated, capability-gated Handshake-native
/// adapter, never a manual ComfyUI app on a direct endpoint. The config carries
/// only a portable `endpoint_ref` (e.g. a capability-profile / managed-adapter
/// handle) — never a raw socket, localhost URL, or direct LLM/model-server
/// endpoint.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComfyEndpointConfig {
    /// Portable Handshake-native reference to the managed execution adapter.
    pub endpoint_ref: String,
    /// Declared adapter kind; only the Handshake-native managed kind is
    /// authorized for execution.
    pub adapter_kind: ComfyAdapterKind,
}

/// The declared execution-adapter kind for a [`ComfyEndpointConfig`] (MT-109).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComfyAdapterKind {
    /// The only authorized kind: execution runs through the capability-gated
    /// Handshake-native Workflow-Engine `engine.comfyui` adapter.
    HandshakeNativeManaged,
    /// A direct, un-managed ComfyUI endpoint (e.g. a raw `localhost:8188`
    /// server). Never authorized for execution; declaring this kind is a
    /// validation error.
    DirectComfyEndpoint,
    /// A direct LLM / model-server endpoint. Never authorized; declaring this
    /// kind is a validation error.
    DirectLlmEndpoint,
}

impl ComfyAdapterKind {
    pub fn as_token(self) -> &'static str {
        match self {
            ComfyAdapterKind::HandshakeNativeManaged => "handshake_native_managed",
            ComfyAdapterKind::DirectComfyEndpoint => "direct_comfy_endpoint",
            ComfyAdapterKind::DirectLlmEndpoint => "direct_llm_endpoint",
        }
    }

    /// Whether this adapter kind is authorized to execute Comfy-compatible
    /// workflows. Only the Handshake-native managed adapter is authorized.
    pub fn is_authorized_for_execution(self) -> bool {
        matches!(self, ComfyAdapterKind::HandshakeNativeManaged)
    }
}

impl ComfyEndpointConfig {
    /// Validate this endpoint config for the ComfyUI adapter boundary (MT-109).
    ///
    /// REJECTS any non-Handshake-native execution endpoint: a direct ComfyUI
    /// endpoint kind, a direct LLM / model-server endpoint kind, or an
    /// `endpoint_ref` that resolves to a localhost / direct-LLM / machine-local
    /// authority (reusing the canonical [`reject_legacy_runtime_ref`] boundary
    /// shared with every other atelier ref). Only a Handshake-native managed
    /// adapter with a portable ref passes.
    pub fn validate(&self) -> AtelierResult<()> {
        if !self.adapter_kind.is_authorized_for_execution() {
            return Err(AtelierError::Validation(format!(
                "ComfyUI endpoint adapter_kind {} is not authorized for execution; \
                 only the Handshake-native managed engine.comfyui adapter may execute workflows",
                self.adapter_kind.as_token()
            )));
        }
        // The ref itself must be a portable Handshake-native handle, not a
        // localhost / direct-LLM / machine-local execution endpoint. This is the
        // direct-localhost ComfyUI execution rejection (also exercised by MT-119
        // via reject_direct_localhost_comfy_execution).
        reject_legacy_runtime_ref("comfy endpoint_ref", &self.endpoint_ref)?;
        Ok(())
    }
}

/// Explicit guard rejecting DIRECT localhost ComfyUI execution (MT-119).
///
/// Comfy-compatible workflow execution is only permitted through the
/// capability-gated Handshake-native managed adapter. A direct
/// `localhost:8188`-style execution endpoint (or any loopback / machine-local /
/// direct-LLM authority) is never an authorized execution path. Returns an
/// error when `endpoint_ref` names such a direct endpoint; returns `Ok(())`
/// only for a portable Handshake-native ref. Reuses the canonical
/// [`reject_legacy_runtime_ref`] boundary so the localhost/loopback rejection
/// rule has a single source of truth.
pub fn reject_direct_localhost_comfy_execution(endpoint_ref: &str) -> AtelierResult<()> {
    reject_legacy_runtime_ref("comfy execution endpoint_ref", endpoint_ref)
}

fn validate_identity_metadata_component(
    field: &str,
    value: Option<&serde_json::Value>,
) -> AtelierResult<()> {
    if let Some(value) = value {
        if !value.is_object() && !value.is_array() {
            return Err(AtelierError::Validation(format!(
                "identity metadata {field} must be a JSON object or array"
            )));
        }
    }
    Ok(())
}

fn workflow_input_metadata_from_identity(
    metadata: Option<&IdentityWorkflowMetadata>,
) -> AtelierResult<serde_json::Value> {
    let Some(metadata) = metadata else {
        return Ok(serde_json::json!({ "identity": {} }));
    };
    validate_identity_metadata_component("landmarks", metadata.landmarks.as_ref())?;
    validate_identity_metadata_component("measurements", metadata.measurements.as_ref())?;
    validate_identity_metadata_component("pose_metadata", metadata.pose_metadata.as_ref())?;

    let mut identity = serde_json::Map::new();
    if let Some(landmarks) = &metadata.landmarks {
        identity.insert("landmarks".to_string(), scrub_provenance(landmarks));
    }
    if let Some(measurements) = &metadata.measurements {
        identity.insert("measurements".to_string(), scrub_provenance(measurements));
    }
    if let Some(pose_metadata) = &metadata.pose_metadata {
        identity.insert("pose_metadata".to_string(), scrub_provenance(pose_metadata));
    }
    Ok(serde_json::json!({ "identity": serde_json::Value::Object(identity) }))
}

/// Outcome of the bounded bridge-node presence probe (Section 6.9.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOutcome {
    /// Bridge node present and protocol-compatible; the governed bridge path is
    /// taken.
    BridgePresent,
    /// Bridge node absent (including probe timeout); routes to SaveImage
    /// fallback (Section 6.9.6).
    BridgeAbsent,
    /// Bridge node present but `bridge_protocol_version` is outside the
    /// supported range; routes to fallback with the version in `fallback_reason`.
    BridgeIncompatible,
}

impl ProbeOutcome {
    /// Stable DB token.
    pub fn as_token(self) -> &'static str {
        match self {
            ProbeOutcome::BridgePresent => "bridge_present",
            ProbeOutcome::BridgeAbsent => "bridge_absent",
            ProbeOutcome::BridgeIncompatible => "bridge_incompatible",
        }
    }

    /// Parse a stored token; unknown tokens are a validation error rather than a
    /// silent default so a corrupt row never masquerades as a present bridge.
    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "bridge_present" => Ok(ProbeOutcome::BridgePresent),
            "bridge_absent" => Ok(ProbeOutcome::BridgeAbsent),
            "bridge_incompatible" => Ok(ProbeOutcome::BridgeIncompatible),
            other => Err(AtelierError::Validation(format!(
                "unknown comfy probe outcome token: {other}"
            ))),
        }
    }

    /// Whether this outcome takes the governed bridge path (vs. fallback).
    pub fn is_bridge_present(self) -> bool {
        matches!(self, ProbeOutcome::BridgePresent)
    }
}

/// Declared media kind of a bridge output port (Section 6.9.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Mask,
    LatentPreview,
    Video,
    SidecarJson,
}

impl MediaKind {
    pub fn as_token(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Mask => "mask",
            MediaKind::LatentPreview => "latent_preview",
            MediaKind::Video => "video",
            MediaKind::SidecarJson => "sidecar_json",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "image" => Ok(MediaKind::Image),
            "mask" => Ok(MediaKind::Mask),
            "latent_preview" => Ok(MediaKind::LatentPreview),
            "video" => Ok(MediaKind::Video),
            "sidecar_json" => Ok(MediaKind::SidecarJson),
            other => Err(AtelierError::Validation(format!(
                "unknown comfy media kind token: {other}"
            ))),
        }
    }
}

/// Routing intent of a declared/produced bridge output (Section 6.9.3/6.9.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingIntent {
    /// Materialized as a first-class ArtifactStore artifact with its own
    /// manifest.
    Artifact,
    /// Materialized as a sidecar bound to a `parent_artifact_ref`; never an
    /// orphan primary.
    Sidecar,
    /// Streamed to the operator preview surface; NOT persisted as a durable
    /// artifact unless the capability profile permits preview persistence.
    Transient,
}

impl RoutingIntent {
    pub fn as_token(self) -> &'static str {
        match self {
            RoutingIntent::Artifact => "artifact",
            RoutingIntent::Sidecar => "sidecar",
            RoutingIntent::Transient => "transient",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "artifact" => Ok(RoutingIntent::Artifact),
            "sidecar" => Ok(RoutingIntent::Sidecar),
            "transient" => Ok(RoutingIntent::Transient),
            other => Err(AtelierError::Validation(format!(
                "unknown comfy routing intent token: {other}"
            ))),
        }
    }
}

/// Durable ComfyUI workflow receipt status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComfyWorkflowStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl ComfyWorkflowStatus {
    pub fn as_token(self) -> &'static str {
        match self {
            ComfyWorkflowStatus::Queued => "queued",
            ComfyWorkflowStatus::Running => "running",
            ComfyWorkflowStatus::Succeeded => "succeeded",
            ComfyWorkflowStatus::Failed => "failed",
            ComfyWorkflowStatus::Cancelled => "cancelled",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "queued" => Ok(ComfyWorkflowStatus::Queued),
            "running" => Ok(ComfyWorkflowStatus::Running),
            "succeeded" => Ok(ComfyWorkflowStatus::Succeeded),
            "failed" => Ok(ComfyWorkflowStatus::Failed),
            "cancelled" => Ok(ComfyWorkflowStatus::Cancelled),
            other => Err(AtelierError::Validation(format!(
                "unknown comfy workflow status token: {other}"
            ))),
        }
    }
}

/// Recovery state for a generated output preserved before registration finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComfyOutputRegistrationFailureStatus {
    Retryable,
    Registered,
}

impl ComfyOutputRegistrationFailureStatus {
    pub fn as_token(self) -> &'static str {
        match self {
            ComfyOutputRegistrationFailureStatus::Retryable => "retryable",
            ComfyOutputRegistrationFailureStatus::Registered => "registered",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "retryable" => Ok(ComfyOutputRegistrationFailureStatus::Retryable),
            "registered" => Ok(ComfyOutputRegistrationFailureStatus::Registered),
            other => Err(AtelierError::Validation(format!(
                "unknown comfy output registration failure status token: {other}"
            ))),
        }
    }
}

/// A bridge-node presence probe record (`ComfyBridgeNodeProbeV1`, Section 6.9.2).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeProbe {
    pub probe_id: Uuid,
    pub workflow_run_id: Uuid,
    /// Bridge node class name, e.g. `HandshakeIntakeBridge`.
    pub node_class_id: String,
    pub detected: bool,
    /// Semver of the detected bridge protocol; null when not detected.
    pub bridge_protocol_version: Option<String>,
    /// Graph node ids bound to the bridge class within this graph.
    pub node_instance_ids: Vec<String>,
    pub probe_outcome: ProbeOutcome,
    /// Required when outcome != `bridge_present` (enforced server-side).
    pub fallback_reason: Option<String>,
    pub probed_at_utc: DateTime<Utc>,
}

/// Parameters to record a bridge probe (the engine writes this after probing).
#[derive(Clone, Debug)]
pub struct NewBridgeProbe {
    pub workflow_run_id: Uuid,
    pub node_class_id: String,
    pub bridge_protocol_version: Option<String>,
    pub node_instance_ids: Vec<String>,
    pub probe_outcome: ProbeOutcome,
    pub fallback_reason: Option<String>,
}

/// A declared output port from the bridge capability registration (6.9.3).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeclaredOutput {
    /// Node output port name.
    pub output_slot: String,
    pub media_kind: MediaKind,
    pub expected_mime: String,
    pub routing_intent: RoutingIntent,
}

/// A bridge capability registration record (`ComfyBridgeCapabilityRecordV1`,
/// Section 6.9.3). Exactly one per job; declared outputs and rejects are stored
/// as ordered child rows keyed on `registration_id`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapabilityRegistration {
    pub registration_id: Uuid,
    pub workflow_run_id: Uuid,
    pub node_class_id: String,
    pub bridge_protocol_version: String,
    /// Outputs accepted by the capability gate (the routable set).
    pub declared_outputs: Vec<DeclaredOutput>,
    /// FK to the granted `engine.comfyui` capability registry entry / profile.
    pub capability_grant_ref: String,
    /// FK to a consent decision when escalation/consent applied; null otherwise.
    pub consent_decision_ref: Option<String>,
    pub registered_at_utc: DateTime<Utc>,
}

/// Parameters to register the bridge capability for a job.
#[derive(Clone, Debug)]
pub struct NewCapabilityRegistration {
    pub workflow_run_id: Uuid,
    pub node_class_id: String,
    pub bridge_protocol_version: String,
    /// Outputs that passed the capability gate (routable).
    pub accepted_outputs: Vec<DeclaredOutput>,
    /// Outputs dropped by the gate: `(output_slot, reason)`. Recorded as typed
    /// reject rows + `CAPABILITY_REJECTED` events; never routed.
    pub rejected_outputs: Vec<(String, String)>,
    pub capability_grant_ref: String,
    pub consent_decision_ref: Option<String>,
}

/// Deterministic offline adapter for the Section 6.9 bridge-node contract.
///
/// This adapter never opens a socket, spawns ComfyUI, reads local output
/// folders, or persists bytes. It produces the same probe + capability
/// registration shape as the governed bridge path so acceptance tests can prove
/// the storage, gating, EventLedger, and reject-row behavior without external
/// runtime dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComfyBridgeFakeAdapterV1 {
    accepted_outputs: Vec<DeclaredOutput>,
    rejected_outputs: Vec<(String, String)>,
}

impl Default for ComfyBridgeFakeAdapterV1 {
    fn default() -> Self {
        Self {
            accepted_outputs: vec![
                DeclaredOutput {
                    output_slot: "IMAGE".to_string(),
                    media_kind: MediaKind::Image,
                    expected_mime: "image/png".to_string(),
                    routing_intent: RoutingIntent::Artifact,
                },
                DeclaredOutput {
                    output_slot: "MASK".to_string(),
                    media_kind: MediaKind::Mask,
                    expected_mime: "image/png".to_string(),
                    routing_intent: RoutingIntent::Sidecar,
                },
            ],
            rejected_outputs: vec![(
                "PREVIEW".to_string(),
                "transient preview not permitted by capability profile".to_string(),
            )],
        }
    }
}

impl ComfyBridgeFakeAdapterV1 {
    pub const NODE_CLASS_ID: &'static str = "ComfyBridgeFakeAdapterV1";
    pub const BRIDGE_PROTOCOL_VERSION: &'static str = "1.0.0";
    pub const CAPABILITY_PROFILE_ID: &'static str = "ComfyUIWorker";

    pub fn accepted_outputs(&self) -> &[DeclaredOutput] {
        &self.accepted_outputs
    }

    pub fn rejected_outputs(&self) -> &[(String, String)] {
        &self.rejected_outputs
    }

    pub fn probe(&self, workflow_run_id: Uuid) -> NewBridgeProbe {
        NewBridgeProbe {
            workflow_run_id,
            node_class_id: Self::NODE_CLASS_ID.to_string(),
            bridge_protocol_version: Some(Self::BRIDGE_PROTOCOL_VERSION.to_string()),
            node_instance_ids: vec!["fake-bridge-node".to_string()],
            probe_outcome: ProbeOutcome::BridgePresent,
            fallback_reason: None,
        }
    }

    pub fn capability_grant_ref(profile_id: &str, evidence_ref: &str) -> String {
        format!("{ENGINE_COMFYUI_GRANT_PREFIX}{profile_id}/{evidence_ref}")
    }

    pub fn capability_registration(
        &self,
        workflow_run_id: Uuid,
        capability_profile_id: &str,
        evidence_ref: &str,
    ) -> NewCapabilityRegistration {
        NewCapabilityRegistration {
            workflow_run_id,
            node_class_id: Self::NODE_CLASS_ID.to_string(),
            bridge_protocol_version: Self::BRIDGE_PROTOCOL_VERSION.to_string(),
            accepted_outputs: self.accepted_outputs.clone(),
            rejected_outputs: self.rejected_outputs.clone(),
            capability_grant_ref: Self::capability_grant_ref(capability_profile_id, evidence_ref),
            consent_decision_ref: None,
        }
    }
}

fn validate_engine_comfyui_grant_ref(grant_ref: &str) -> AtelierResult<()> {
    let trimmed = grant_ref.trim();
    let rest = trimmed.strip_prefix(ENGINE_COMFYUI_GRANT_PREFIX).ok_or_else(|| {
        AtelierError::Validation(format!(
            "capability_grant_ref must start with {ENGINE_COMFYUI_GRANT_PREFIX} and name a profile granted {ENGINE_COMFYUI_CAPABILITY}"
        ))
    })?;
    let (profile_id, evidence_ref) = rest.split_once('/').ok_or_else(|| {
        AtelierError::Validation(format!(
            "capability_grant_ref must include profile/evidence for {ENGINE_COMFYUI_CAPABILITY}"
        ))
    })?;
    if profile_id.trim().is_empty() || evidence_ref.trim().is_empty() {
        return Err(AtelierError::Validation(format!(
            "capability_grant_ref must include non-empty profile/evidence for {ENGINE_COMFYUI_CAPABILITY}"
        )));
    }
    reject_legacy_runtime_ref("capability_grant_ref evidence_ref", evidence_ref)?;

    match CapabilityRegistry::new().profile_can(profile_id, ENGINE_COMFYUI_CAPABILITY) {
        Ok(true) => Ok(()),
        Ok(false) => Err(AtelierError::Validation(format!(
            "capability profile {profile_id} is not granted {ENGINE_COMFYUI_CAPABILITY}"
        ))),
        Err(err) => Err(AtelierError::Validation(format!(
            "capability profile {profile_id} cannot grant {ENGINE_COMFYUI_CAPABILITY}: {err}"
        ))),
    }
}

/// One governed intake output record (`ComfyIntakeOutputRecordV1`, 6.9.4), with
/// the workflow-receipt lineage (prompt-json ref, output image artifact_ref,
/// graph hash, seed). Used both for bridge-routed outputs and SaveImage-fallback
/// outputs (the fallback variant has `registration_id = None`,
/// `source_output_slot = SAVEIMAGE_FALLBACK_SLOT`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IntakeOutput {
    pub intake_output_id: Uuid,
    pub workflow_run_id: Uuid,
    /// FK -> `PRIM-WorkflowNodeExecution` (string handle; portable).
    pub node_execution_id: String,
    /// FK to the capability registration; null for SaveImage-fallback rows.
    pub registration_id: Option<Uuid>,
    /// Graph node id that produced this output; the fallback sentinel for scans.
    pub source_node_instance_id: String,
    /// Output port name; `SAVEIMAGE_FALLBACK_SLOT` for fallback rows.
    pub source_output_slot: String,
    pub media_kind: MediaKind,
    pub mime: String,
    /// ArtifactStore content-addressed handle (portable; never a machine-local
    /// path).
    pub artifact_ref: String,
    /// Manifest produced at materialization (content hash, byte length, mime,
    /// provenance pins). Stored as a ref, never inlined bytes.
    pub artifact_manifest_ref: String,
    /// Content hash used for idempotent dedup on `(workflow_run_id, *)`.
    pub content_hash: String,
    pub routing_intent: RoutingIntent,
    /// For `sidecar`: the primary artifact it annotates; null otherwise.
    pub parent_artifact_ref: Option<String>,
    // --- Workflow receipt lineage (Section 6.9.4 + 9.12 STOCHASTIC pins) ---
    /// ArtifactStore ref to the captured prompt/graph JSON (legacy source `workflow_json`).
    pub prompt_json_ref: Option<String>,
    /// Graph hash pin (9.12 determinism).
    pub graph_hash: Option<String>,
    /// Seed pin (9.12 STOCHASTIC determinism).
    pub seed: Option<i64>,
    /// Workflow input metadata preserved for receipt reconstruction. Identity
    /// metadata is optional; absence is stored as `{ "identity": {} }`.
    pub workflow_input_metadata: serde_json::Value,
    pub materialized_at_utc: DateTime<Utc>,
}

/// Optional identity metadata serialized into workflow receipt inputs (MT-100).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IdentityWorkflowMetadata {
    pub landmarks: Option<serde_json::Value>,
    pub measurements: Option<serde_json::Value>,
    pub pose_metadata: Option<serde_json::Value>,
}

/// Parameters to record a routed intake output. Use [`Self::saveimage_fallback`]
/// for the no-bridge variant.
#[derive(Clone, Debug)]
pub struct NewIntakeOutput {
    pub workflow_run_id: Uuid,
    pub node_execution_id: String,
    pub registration_id: Option<Uuid>,
    pub source_node_instance_id: String,
    pub source_output_slot: String,
    pub media_kind: MediaKind,
    pub mime: String,
    pub artifact_ref: String,
    pub artifact_manifest_ref: String,
    pub content_hash: String,
    pub routing_intent: RoutingIntent,
    pub parent_artifact_ref: Option<String>,
    pub prompt_json_ref: Option<String>,
    pub graph_hash: Option<String>,
    pub seed: Option<i64>,
    pub identity_metadata: Option<IdentityWorkflowMetadata>,
}

impl NewIntakeOutput {
    /// Build a SaveImage-fallback output record (Section 6.9.6): no
    /// registration, the fallback sentinel slot, and `artifact` routing (the
    /// fallback only materializes durable artifacts, never sidecars/transients).
    pub fn saveimage_fallback(
        workflow_run_id: Uuid,
        node_execution_id: impl Into<String>,
        source_node_instance_id: impl Into<String>,
        mime: impl Into<String>,
        artifact_ref: impl Into<String>,
        artifact_manifest_ref: impl Into<String>,
        content_hash: impl Into<String>,
    ) -> Self {
        NewIntakeOutput {
            workflow_run_id,
            node_execution_id: node_execution_id.into(),
            registration_id: None,
            source_node_instance_id: source_node_instance_id.into(),
            source_output_slot: SAVEIMAGE_FALLBACK_SLOT.to_string(),
            media_kind: MediaKind::Image,
            mime: mime.into(),
            artifact_ref: artifact_ref.into(),
            artifact_manifest_ref: artifact_manifest_ref.into(),
            content_hash: content_hash.into(),
            routing_intent: RoutingIntent::Artifact,
            parent_artifact_ref: None,
            prompt_json_ref: None,
            graph_hash: None,
            seed: None,
            identity_metadata: None,
        }
    }
}

/// Result of recording an intake output: whether it was a fresh materialization
/// or an idempotent dedup hit (Section 6.9.4 dedup evidence).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordOutputOutcome {
    pub output: IntakeOutput,
    /// `true` when this content hash was already present for the run and the
    /// existing artifact was returned instead of a duplicate.
    pub deduplicated: bool,
}

/// The per-job intake receipt summary (`ComfyIntakeReceiptV1`, Section 6.9.5),
/// derived from the recorded records so a no-context model can reconstruct what
/// intake produced for the job.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IntakeReceipt {
    pub workflow_run_id: Uuid,
    pub probe_outcome: Option<ProbeOutcome>,
    pub registered_output_count: i64,
    pub materialized_artifact_refs: Vec<String>,
    pub workflow_inputs: Vec<serde_json::Value>,
    pub fallback_engaged: bool,
}

/// Parameters to record the durable ComfyUI workflow receipt (MT-101).
#[derive(Clone, Debug)]
pub struct NewComfyWorkflowReceipt {
    pub system_id: String,
    pub workflow_run_id: Uuid,
    pub workflow_spec_ref: String,
    pub workflow_json_ref: String,
    pub prompt_ref: String,
    pub status: ComfyWorkflowStatus,
    pub error_ref: Option<String>,
    pub evidence: serde_json::Value,
}

/// Durable workflow-level ComfyUI receipt, including all refs and output rows.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComfyWorkflowReceipt {
    pub receipt_id: Uuid,
    pub system_id: String,
    pub workflow_run_id: Uuid,
    pub character_ref: Option<String>,
    pub workflow_spec_ref: String,
    pub workflow_json_ref: String,
    pub prompt_ref: String,
    pub all_refs: serde_json::Value,
    pub outputs: Vec<serde_json::Value>,
    pub status: ComfyWorkflowStatus,
    pub error_ref: Option<String>,
    pub evidence: serde_json::Value,
    pub receipt_json: serde_json::Value,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

/// Filters for workflow receipt history and stats queries (MT-103).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComfyWorkflowHistoryQuery {
    pub character_ref: Option<String>,
    pub workflow_spec_ref: Option<String>,
    pub status: Option<ComfyWorkflowStatus>,
    pub from_utc: Option<DateTime<Utc>>,
    pub to_utc: Option<DateTime<Utc>>,
}

/// Aggregate stats over the same filtered receipt set returned by history.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComfyWorkflowStats {
    pub total_count: i64,
    pub failure_count: i64,
    pub status_counts: BTreeMap<String, i64>,
}

/// Parameters to preserve a generated output when registration failed after save.
#[derive(Clone, Debug)]
pub struct NewComfyOutputRegistrationFailure {
    pub workflow_run_id: Uuid,
    pub node_execution_id: String,
    pub attempted_registration_id: Option<Uuid>,
    pub source_node_instance_id: String,
    pub source_output_slot: String,
    pub media_kind: MediaKind,
    pub mime: String,
    pub artifact_ref: String,
    pub artifact_manifest_ref: String,
    pub content_hash: String,
    pub routing_intent: RoutingIntent,
    pub parent_artifact_ref: Option<String>,
    pub prompt_json_ref: Option<String>,
    pub graph_hash: Option<String>,
    pub seed: Option<i64>,
    pub identity_metadata: Option<IdentityWorkflowMetadata>,
    pub failure_stage: String,
    pub failure_reason: String,
    pub evidence: serde_json::Value,
}

/// Durable retryable evidence for output-first registration failure recovery.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComfyOutputRegistrationFailure {
    pub failure_id: Uuid,
    pub workflow_run_id: Uuid,
    pub node_execution_id: String,
    pub attempted_registration_id: Option<Uuid>,
    pub source_node_instance_id: String,
    pub source_output_slot: String,
    pub media_kind: MediaKind,
    pub mime: String,
    pub artifact_ref: String,
    pub artifact_manifest_ref: String,
    pub content_hash: String,
    pub routing_intent: RoutingIntent,
    pub parent_artifact_ref: Option<String>,
    pub prompt_json_ref: Option<String>,
    pub graph_hash: Option<String>,
    pub seed: Option<i64>,
    pub workflow_input_metadata: serde_json::Value,
    pub failure_stage: String,
    pub failure_reason: String,
    pub evidence: serde_json::Value,
    pub status: ComfyOutputRegistrationFailureStatus,
    pub retry_count: i32,
    pub resolved_intake_output_id: Option<Uuid>,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// Replay Input Contract (MT-104) + Replay Event Family wiring (MT-130).
//
// A `ReplayRequest` captures exactly what a no-context engine needs to replay a
// prior Comfy-compatible workflow run: the workflow identity (run id + spec/json
// refs) plus the set of input artifact refs the graph consumed. Resolution
// proves every input ref is (a) a Handshake-native PORTABLE handle (never a
// legacy/`.GOV`/SQLite/localhost/machine-local ref -- rejected via the canonical
// `reject_legacy_runtime_ref` boundary) AND (b) resolves to a STORED artifact:
// an `atelier_comfy_intake_output` row for THIS run carrying that `artifact_ref`.
// Replay never executes ComfyUI; it only resolves durable inputs, exactly like
// the rest of this module (LAW-COMFY-INTAKE-001). Storage stays in the existing
// `atelier_comfy_intake_output` + `atelier_event` tables; no new table.
// ---------------------------------------------------------------------------

/// A replayable-workflow-inputs request (MT-104). Captures the workflow identity
/// and the set of input artifact refs required to replay the run.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplayRequest {
    /// The workflow run being replayed; replay inputs are resolved within this
    /// run's stored outputs (containment, Section 6.9.1).
    pub workflow_run_id: Uuid,
    /// Portable ArtifactStore ref to the captured workflow spec.
    pub workflow_spec_ref: String,
    /// Portable ArtifactStore ref to the captured workflow/prompt graph JSON.
    pub workflow_json_ref: String,
    /// Optional graph hash pin (9.12 determinism) preserved for replay identity.
    pub graph_hash: Option<String>,
    /// Optional seed pin (9.12 STOCHASTIC determinism) preserved for replay.
    pub seed: Option<i64>,
    /// The set of input artifact refs the graph consumed and that must resolve to
    /// stored artifacts for the replay to be reproducible.
    pub input_artifact_refs: Vec<String>,
}

/// The resolution outcome for one replay input artifact ref (MT-104).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedReplayInput {
    /// The portable ref that was requested.
    pub artifact_ref: String,
    /// The stored intake output the ref resolved to (containment evidence).
    pub intake_output_id: Uuid,
    /// The stored content hash for the resolved artifact (replay determinism).
    pub content_hash: String,
}

/// The successful resolution of a [`ReplayRequest`] (MT-104): every input ref
/// resolved to a stored artifact for the run.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedReplayInputs {
    pub workflow_run_id: Uuid,
    pub workflow_spec_ref: String,
    pub workflow_json_ref: String,
    pub graph_hash: Option<String>,
    pub seed: Option<i64>,
    pub resolved_inputs: Vec<ResolvedReplayInput>,
}

// ---------------------------------------------------------------------------
// Workflow Spec Registry (MT-106) + External Tool/Model Version Policy (MT-110).
//
// A workflow spec is the durable, versioned, replay-stable contract for a
// ComfyUI/pose workflow graph: the graph/spec JSON, a content hash pin, the
// handler that routes the workflow, and an optional compatibility pin. Identity
// is (workflow_kind, spec_version); re-registration is an idempotent upsert.
// Version metadata pins the three named provenance versions (pose model-asset,
// image tool, ComfyUI model) per workflow run so provenance is reproducible.
// Storage stays in embedded SurrealDB only (LAW-COMFY-INTAKE-004). Neither path executes
// ComfyUI; they only persist durable governed records (LAW-COMFY-INTAKE-001).
// ---------------------------------------------------------------------------

/// A registered, versioned ComfyUI/pose workflow spec (MT-106).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowSpec {
    pub spec_id: Uuid,
    /// Workflow family/kind, e.g. `pose_rig_v1`.
    pub workflow_kind: String,
    /// The spec version pin (part of identity).
    pub spec_version: String,
    /// Content-addressed pin over the spec graph/contract.
    pub spec_hash: String,
    /// Handler that routes this workflow (engine.comfyui adapter handler id).
    pub handler_id: String,
    /// Optional compatibility pin (bridge protocol / engine version).
    pub compatibility_pin: Option<String>,
    /// The workflow graph / contract JSON.
    pub spec_json: serde_json::Value,
    /// Optional portable, read-only source ref the spec was lifted from.
    pub source_ref: Option<String>,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

/// Parameters to register a versioned workflow spec (MT-106). Registration is
/// idempotent on `(workflow_kind, spec_version)`.
#[derive(Clone, Debug)]
pub struct NewWorkflowSpec {
    pub workflow_kind: String,
    pub spec_version: String,
    pub spec_hash: String,
    pub handler_id: String,
    pub compatibility_pin: Option<String>,
    pub spec_json: serde_json::Value,
    pub source_ref: Option<String>,
}

/// Pinned external tool and model versions for a workflow run (MT-110).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComfyVersionMetadata {
    pub version_metadata_id: Uuid,
    pub workflow_run_id: Uuid,
    /// Optional registered workflow spec this run executed.
    pub spec_id: Option<Uuid>,
    /// Pinned pose model-asset version.
    pub pose_model_asset_version: String,
    /// Pinned image-tool version (blur/sharpen/etc).
    pub image_tool_version: String,
    /// Pinned ComfyUI model version.
    pub comfy_model_version: String,
    /// Optional preflight discovery evidence.
    pub preflight_evidence: serde_json::Value,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

/// Parameters to record version metadata for a run (MT-110). Idempotent on
/// `workflow_run_id`.
#[derive(Clone, Debug)]
pub struct NewComfyVersionMetadata {
    pub workflow_run_id: Uuid,
    pub spec_id: Option<Uuid>,
    pub pose_model_asset_version: String,
    pub image_tool_version: String,
    pub comfy_model_version: String,
    pub preflight_evidence: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Diagnostic Bundle (MT-112).
//
// A `DiagnosticBundle` is the structured failure-evidence record for a failed
// pose/ComfyUI operation: the captured (scrubbed) request, the portable refs
// involved (workflow/prompt/artifact refs -- never machine-local, never
// .GOV/SQLite/localhost), the pinned versions, a portable ref to logs, the
// involved artifacts, and a stable error-taxonomy token. It carries the
// minimum a no-context model needs to triage a failed run without re-running
// it. No raw bytes, no credentials, no socket: this is the GOVERNED DATA +
// RECEIPT model only (LAW-COMFY-INTAKE-001/005). Storage authority is
// embedded SurrealDB only (LAW-COMFY-INTAKE-004).
// ---------------------------------------------------------------------------

/// A structured diagnostic bundle for a failed pose/ComfyUI operation (MT-112).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiagnosticBundle {
    pub bundle_id: Uuid,
    pub workflow_run_id: Uuid,
    /// The captured (scrubbed) request that failed.
    pub request: serde_json::Value,
    /// The portable refs involved (object of named refs). Every string value is
    /// rejected if it is a machine-local / .GOV / SQLite / localhost ref.
    pub refs: serde_json::Value,
    /// The pinned versions in effect at failure (pose/image-tool/comfy, etc).
    pub versions: serde_json::Value,
    /// Portable Handshake-native ref to the failure logs (never inline bytes).
    pub logs_ref: String,
    /// The artifacts involved in the failed operation (array/object of refs).
    pub artifacts: serde_json::Value,
    /// Stable error-taxonomy token classifying the failure.
    pub error_taxonomy: String,
    pub created_at_utc: DateTime<Utc>,
}

/// Parameters to record a diagnostic bundle for a failed run (MT-112).
/// Idempotent on `workflow_run_id` (one bundle per run).
#[derive(Clone, Debug)]
pub struct NewDiagnosticBundle {
    pub workflow_run_id: Uuid,
    pub request: serde_json::Value,
    pub refs: serde_json::Value,
    pub versions: serde_json::Value,
    pub logs_ref: String,
    pub artifacts: serde_json::Value,
    pub error_taxonomy: String,
}

// ---------------------------------------------------------------------------
// ComfyUI Job Lifecycle (MT-126 enqueue, MT-127 poll/advance, MT-128
// timeout/cancel + partial-evidence preservation).
//
// A `ComfyJob` is the Handshake-native, Comfy-compatible JOB LIFECYCLE record:
// a job request is enqueued (QUEUED), advanced to RUNNING, and resolved to a
// terminal state (COMPLETED, FAILED, CANCELLED, TIMED_OUT). This is the managed
// Workflow-Engine ownership surface; it never executes ComfyUI, never opens a
// socket, never spawns a process (LAW-COMFY-INTAKE-001). The queue is
// Handshake-managed durable state, NOT a live ComfyUI daemon dependency. It is
// distinct from the workflow *receipt* in `atelier_comfy_workflow_receipt`: the
// receipt summarizes a completed run's refs/outputs, while this is the
// request + poll + cancel/timeout state machine that precedes/drives a run.
// Storage stays in embedded SurrealDB only (LAW-COMFY-INTAKE-004).
// ---------------------------------------------------------------------------

/// Lifecycle status of a Comfy-compatible job (MT-126/127/128).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ComfyJobStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl ComfyJobStatus {
    /// Stable DB token (the value persisted in the `status` column).
    pub fn as_token(self) -> &'static str {
        match self {
            ComfyJobStatus::Queued => "QUEUED",
            ComfyJobStatus::Running => "RUNNING",
            ComfyJobStatus::Completed => "COMPLETED",
            ComfyJobStatus::Failed => "FAILED",
            ComfyJobStatus::Cancelled => "CANCELLED",
            ComfyJobStatus::TimedOut => "TIMED_OUT",
        }
    }

    /// Parse a stored token; unknown tokens are a validation error rather than a
    /// silent default so a corrupt row never masquerades as a live job.
    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "QUEUED" => Ok(ComfyJobStatus::Queued),
            "RUNNING" => Ok(ComfyJobStatus::Running),
            "COMPLETED" => Ok(ComfyJobStatus::Completed),
            "FAILED" => Ok(ComfyJobStatus::Failed),
            "CANCELLED" => Ok(ComfyJobStatus::Cancelled),
            "TIMED_OUT" => Ok(ComfyJobStatus::TimedOut),
            other => Err(AtelierError::Validation(format!(
                "unknown comfy job status token: {other}"
            ))),
        }
    }

    /// Whether this is a terminal status (no further transitions allowed).
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            ComfyJobStatus::Completed
                | ComfyJobStatus::Failed
                | ComfyJobStatus::Cancelled
                | ComfyJobStatus::TimedOut
        )
    }
}

/// A queued/active Comfy-compatible job record (MT-126).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComfyJob {
    pub job_id: Uuid,
    pub workflow_run_id: Uuid,
    /// Optional registered workflow spec this job executes.
    pub spec_id: Option<Uuid>,
    /// The captured (scrubbed) job request.
    pub request_json: serde_json::Value,
    pub status: ComfyJobStatus,
    /// Portable Handshake-native ref to preserved partial evidence (MT-128).
    pub partial_evidence_ref: Option<String>,
    /// Terminal failure/cancel/timeout reason, when one applies.
    pub error_reason: Option<String>,
    pub queued_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// The Comfy-compatible job request contract (MT-126). Captures exactly what a
/// no-context engine needs to create + queue a job: the workflow identity, an
/// optional spec pin, and the request body. No raw bytes, no credentials.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComfyJobRequest {
    pub workflow_run_id: Uuid,
    pub spec_id: Option<Uuid>,
    /// The request body (graph/prompt parameters, etc). Scrubbed on enqueue.
    pub request_json: serde_json::Value,
}

/// Parameters to enqueue a new Comfy-compatible job (MT-126).
#[derive(Clone, Debug)]
pub struct NewComfyJobRequest {
    pub workflow_run_id: Uuid,
    pub spec_id: Option<Uuid>,
    pub request_json: serde_json::Value,
}

impl NewComfyJobRequest {
    /// Build a queue entry from a typed [`ComfyJobRequest`].
    pub fn from_request(request: ComfyJobRequest) -> Self {
        NewComfyJobRequest {
            workflow_run_id: request.workflow_run_id,
            spec_id: request.spec_id,
            request_json: request.request_json,
        }
    }
}

/// The typed poll state a [`ComfyJobStatus`] maps to (MT-127). Distinct from the
/// raw status token so a poller reasons over a stable, named vocabulary rather
/// than over storage strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComfyJobPollState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
    TimedOut,
}

impl ComfyJobPollState {
    pub fn as_token(self) -> &'static str {
        match self {
            ComfyJobPollState::Queued => "queued",
            ComfyJobPollState::Running => "running",
            ComfyJobPollState::Done => "done",
            ComfyJobPollState::Failed => "failed",
            ComfyJobPollState::Cancelled => "cancelled",
            ComfyJobPollState::TimedOut => "timed_out",
        }
    }

    /// Map a raw lifecycle status to its typed poll state (MT-127). COMPLETED
    /// maps to `done`; every other status maps one-to-one.
    pub fn from_status(status: ComfyJobStatus) -> Self {
        match status {
            ComfyJobStatus::Queued => ComfyJobPollState::Queued,
            ComfyJobStatus::Running => ComfyJobPollState::Running,
            ComfyJobStatus::Completed => ComfyJobPollState::Done,
            ComfyJobStatus::Failed => ComfyJobPollState::Failed,
            ComfyJobStatus::Cancelled => ComfyJobPollState::Cancelled,
            ComfyJobStatus::TimedOut => ComfyJobPollState::TimedOut,
        }
    }

    /// Whether this poll state is terminal (the poller can stop polling).
    pub fn is_terminal(self) -> bool {
        !matches!(self, ComfyJobPollState::Queued | ComfyJobPollState::Running)
    }
}

/// A poll request against a job (MT-127). Identifies the job to poll.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PollingRequest {
    pub job_id: Uuid,
}

/// The typed poll response for a job (MT-127): the job's current lifecycle
/// status mapped to a stable poll state, plus the preserved/terminal evidence a
/// poller needs to decide what to do next.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PollingResponse {
    pub job_id: Uuid,
    pub workflow_run_id: Uuid,
    /// The raw lifecycle status of the job.
    pub status: ComfyJobStatus,
    /// The typed poll state the status maps to (MT-127).
    pub poll_state: ComfyJobPollState,
    /// Whether polling can stop (terminal state reached).
    pub terminal: bool,
    /// Preserved partial-evidence ref, when one exists (MT-128).
    pub partial_evidence_ref: Option<String>,
    /// Terminal failure/cancel/timeout reason, when one applies.
    pub error_reason: Option<String>,
}

fn comfy_job_from_row(row: &ComfyRow) -> AtelierResult<ComfyJob> {
    let status: String = row.get("status");
    Ok(ComfyJob {
        job_id: row.get("job_id"),
        workflow_run_id: row.get("workflow_run_id"),
        spec_id: row.get("spec_id"),
        request_json: row.get("request_json"),
        status: ComfyJobStatus::from_token(&status)?,
        partial_evidence_ref: row.get("partial_evidence_ref"),
        error_reason: row.get("error_reason"),
        queued_at: row.get("queued_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
    })
}

fn workflow_spec_from_row(row: &ComfyRow) -> WorkflowSpec {
    WorkflowSpec {
        spec_id: row.get("spec_id"),
        workflow_kind: row.get("workflow_kind"),
        spec_version: row.get("spec_version"),
        spec_hash: row.get("spec_hash"),
        handler_id: row.get("handler_id"),
        compatibility_pin: row.get("compatibility_pin"),
        spec_json: row.get("spec_json"),
        source_ref: row.get("source_ref"),
        created_at_utc: row.get("created_at_utc"),
        updated_at_utc: row.get("updated_at_utc"),
    }
}

fn version_metadata_from_row(row: &ComfyRow) -> ComfyVersionMetadata {
    ComfyVersionMetadata {
        version_metadata_id: row.get("version_metadata_id"),
        workflow_run_id: row.get("workflow_run_id"),
        spec_id: row.get("spec_id"),
        pose_model_asset_version: row.get("pose_model_asset_version"),
        image_tool_version: row.get("image_tool_version"),
        comfy_model_version: row.get("comfy_model_version"),
        preflight_evidence: row.get("preflight_evidence"),
        created_at_utc: row.get("created_at_utc"),
        updated_at_utc: row.get("updated_at_utc"),
    }
}

/// Recursively reject any legacy/machine-local ref reachable as a string value
/// inside a JSON value (MT-112). Reuses the canonical
/// [`reject_legacy_runtime_ref`] boundary on every string, so a forbidden
/// .GOV/SQLite/localhost/machine-local ref anywhere in `refs` fails the record.
/// Non-string scalars pass through (they cannot carry a ref).
fn reject_legacy_runtime_refs_in_json(field: &str, value: &serde_json::Value) -> AtelierResult<()> {
    match value {
        serde_json::Value::String(text) => reject_legacy_runtime_ref(field, text),
        serde_json::Value::Array(items) => {
            for item in items {
                reject_legacy_runtime_refs_in_json(field, item)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                reject_legacy_runtime_refs_in_json(field, item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn diagnostic_bundle_from_row(row: &ComfyRow) -> DiagnosticBundle {
    DiagnosticBundle {
        bundle_id: row.get("bundle_id"),
        workflow_run_id: row.get("workflow_run_id"),
        request: row.get("request_json"),
        refs: row.get("refs_json"),
        versions: row.get("versions_json"),
        logs_ref: row.get("logs_ref"),
        artifacts: row.get("artifacts_json"),
        error_taxonomy: row.get("error_taxonomy"),
        created_at_utc: row.get("created_at_utc"),
    }
}

fn require_token_field(field: &str, value: &str) -> AtelierResult<()> {
    if value.trim().is_empty() || value.trim() != value {
        return Err(AtelierError::Validation(format!(
            "{field} must not be empty or padded"
        )));
    }
    Ok(())
}

fn probe_from_row(row: &ComfyRow) -> AtelierResult<BridgeProbe> {
    let outcome: String = row.get("probe_outcome");
    let node_instance_ids: serde_json::Value = row.get("node_instance_ids");
    let node_instance_ids: Vec<String> = serde_json::from_value(node_instance_ids)
        .map_err(|e| AtelierError::Validation(format!("invalid node_instance_ids json: {e}")))?;
    Ok(BridgeProbe {
        probe_id: row.get("probe_id"),
        workflow_run_id: row.get("workflow_run_id"),
        node_class_id: row.get("node_class_id"),
        detected: row.get("detected"),
        bridge_protocol_version: row.get("bridge_protocol_version"),
        node_instance_ids,
        probe_outcome: ProbeOutcome::from_token(&outcome)?,
        fallback_reason: row.get("fallback_reason"),
        probed_at_utc: row.get("probed_at_utc"),
    })
}

fn declared_output_from_row(row: &ComfyRow) -> AtelierResult<DeclaredOutput> {
    let media_kind: String = row.get("media_kind");
    let routing_intent: String = row.get("routing_intent");
    Ok(DeclaredOutput {
        output_slot: row.get("output_slot"),
        media_kind: MediaKind::from_token(&media_kind)?,
        expected_mime: row.get("expected_mime"),
        routing_intent: RoutingIntent::from_token(&routing_intent)?,
    })
}

fn output_from_row(row: &ComfyRow) -> AtelierResult<IntakeOutput> {
    let media_kind: String = row.get("media_kind");
    let routing_intent: String = row.get("routing_intent");
    Ok(IntakeOutput {
        intake_output_id: row.get("intake_output_id"),
        workflow_run_id: row.get("workflow_run_id"),
        node_execution_id: row.get("node_execution_id"),
        registration_id: row.get("registration_id"),
        source_node_instance_id: row.get("source_node_instance_id"),
        source_output_slot: row.get("source_output_slot"),
        media_kind: MediaKind::from_token(&media_kind)?,
        mime: row.get("mime"),
        artifact_ref: row.get("artifact_ref"),
        artifact_manifest_ref: row.get("artifact_manifest_ref"),
        content_hash: row.get("content_hash"),
        routing_intent: RoutingIntent::from_token(&routing_intent)?,
        parent_artifact_ref: row.get("parent_artifact_ref"),
        prompt_json_ref: row.get("prompt_json_ref"),
        graph_hash: row.get("graph_hash"),
        seed: row.get("seed"),
        workflow_input_metadata: row.get("workflow_input_metadata"),
        materialized_at_utc: row.get("materialized_at_utc"),
    })
}

fn validate_workflow_system_id(system_id: &str) -> AtelierResult<()> {
    if system_id.trim().is_empty() || system_id.trim() != system_id {
        return Err(AtelierError::Validation(
            "system_id must not be empty or padded".into(),
        ));
    }
    if !system_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(AtelierError::Validation(
            "system_id must be a stable ASCII token".into(),
        ));
    }
    Ok(())
}

fn workflow_receipt_outputs_from_value(
    value: serde_json::Value,
) -> AtelierResult<Vec<serde_json::Value>> {
    match value {
        serde_json::Value::Array(values) => Ok(values),
        _ => Err(AtelierError::Validation(
            "workflow receipt outputs must be a JSON array".into(),
        )),
    }
}

fn workflow_receipt_output_from_output(output: &IntakeOutput) -> serde_json::Value {
    serde_json::json!({
        "intake_output_id": output.intake_output_id,
        "workflow_run_id": output.workflow_run_id,
        "node_execution_id": output.node_execution_id,
        "registration_id": output.registration_id,
        "source_node_instance_id": output.source_node_instance_id,
        "source_output_slot": output.source_output_slot,
        "media_kind": output.media_kind.as_token(),
        "mime": output.mime,
        "artifact_ref": output.artifact_ref,
        "artifact_manifest_ref": output.artifact_manifest_ref,
        "content_hash": output.content_hash,
        "routing_intent": output.routing_intent.as_token(),
        "parent_artifact_ref": output.parent_artifact_ref,
        "prompt_json_ref": output.prompt_json_ref,
        "graph_hash": output.graph_hash,
        "seed": output.seed,
        "workflow_input_metadata": output.workflow_input_metadata,
        "materialized_at_utc": output.materialized_at_utc,
    })
}

fn workflow_receipt_refs(
    new: &NewComfyWorkflowReceipt,
    outputs: &[serde_json::Value],
) -> serde_json::Value {
    let output_refs: Vec<serde_json::Value> = outputs
        .iter()
        .map(|output| {
            serde_json::json!({
                "intake_output_id": output["intake_output_id"].clone(),
                "artifact_ref": output["artifact_ref"].clone(),
                "artifact_manifest_ref": output["artifact_manifest_ref"].clone(),
                "prompt_json_ref": output["prompt_json_ref"].clone(),
            })
        })
        .collect();
    serde_json::json!({
        "workflow_spec_ref": &new.workflow_spec_ref,
        "workflow_json_ref": &new.workflow_json_ref,
        "prompt_ref": &new.prompt_ref,
        "error_ref": &new.error_ref,
        "outputs": output_refs,
    })
}

fn workflow_receipt_character_ref(evidence: &serde_json::Value) -> AtelierResult<Option<String>> {
    let Some(value) = evidence.get("character_ref") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(character_ref) = value.as_str() else {
        return Err(AtelierError::Validation(
            "workflow receipt character_ref evidence must be a string".into(),
        ));
    };
    reject_legacy_runtime_ref("character_ref", character_ref)?;
    Ok(Some(character_ref.to_string()))
}

fn workflow_receipt_from_row(row: &ComfyRow) -> AtelierResult<ComfyWorkflowReceipt> {
    let status: String = row.get("status");
    let outputs: serde_json::Value = row.get("outputs");
    Ok(ComfyWorkflowReceipt {
        receipt_id: row.get("receipt_id"),
        system_id: row.get("system_id"),
        workflow_run_id: row.get("workflow_run_id"),
        character_ref: row.get("character_ref"),
        workflow_spec_ref: row.get("workflow_spec_ref"),
        workflow_json_ref: row.get("workflow_json_ref"),
        prompt_ref: row.get("prompt_ref"),
        all_refs: row.get("all_refs"),
        outputs: workflow_receipt_outputs_from_value(outputs)?,
        status: ComfyWorkflowStatus::from_token(&status)?,
        error_ref: row.get("error_ref"),
        evidence: row.get("evidence"),
        receipt_json: row.get("receipt_json"),
        created_at_utc: row.get("created_at_utc"),
        updated_at_utc: row.get("updated_at_utc"),
    })
}

fn validate_registration_failure_shape(
    artifact_ref: &str,
    artifact_manifest_ref: &str,
    content_hash: &str,
    parent_artifact_ref: Option<&String>,
    prompt_json_ref: Option<&String>,
    routing_intent: RoutingIntent,
    failure_stage: &str,
    failure_reason: &str,
    evidence: &serde_json::Value,
) -> AtelierResult<()> {
    reject_legacy_runtime_ref("artifact_ref", artifact_ref)?;
    reject_legacy_runtime_ref("artifact_manifest_ref", artifact_manifest_ref)?;
    if content_hash.trim().is_empty() || content_hash.trim() != content_hash {
        return Err(AtelierError::Validation(
            "content_hash must not be empty or padded".into(),
        ));
    }
    if let Some(parent_artifact_ref) = parent_artifact_ref {
        reject_legacy_runtime_ref("parent_artifact_ref", parent_artifact_ref)?;
    }
    if let Some(prompt_json_ref) = prompt_json_ref {
        reject_legacy_runtime_ref("prompt_json_ref", prompt_json_ref)?;
    }
    if matches!(routing_intent, RoutingIntent::Sidecar)
        && parent_artifact_ref
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
    {
        return Err(AtelierError::Validation(
            "sidecar output registration failure requires parent_artifact_ref".into(),
        ));
    }
    if failure_stage.trim().is_empty() || failure_stage.trim() != failure_stage {
        return Err(AtelierError::Validation(
            "failure_stage must not be empty or padded".into(),
        ));
    }
    if failure_reason.trim().is_empty() || failure_reason.trim() != failure_reason {
        return Err(AtelierError::Validation(
            "failure_reason must not be empty or padded".into(),
        ));
    }
    if !evidence.is_object() {
        return Err(AtelierError::Validation(
            "output registration failure evidence must be a JSON object".into(),
        ));
    }
    Ok(())
}

fn output_registration_failure_from_row(
    row: &ComfyRow,
) -> AtelierResult<ComfyOutputRegistrationFailure> {
    let media_kind: String = row.get("media_kind");
    let routing_intent: String = row.get("routing_intent");
    let status: String = row.get("status");
    Ok(ComfyOutputRegistrationFailure {
        failure_id: row.get("failure_id"),
        workflow_run_id: row.get("workflow_run_id"),
        node_execution_id: row.get("node_execution_id"),
        attempted_registration_id: row.get("attempted_registration_id"),
        source_node_instance_id: row.get("source_node_instance_id"),
        source_output_slot: row.get("source_output_slot"),
        media_kind: MediaKind::from_token(&media_kind)?,
        mime: row.get("mime"),
        artifact_ref: row.get("artifact_ref"),
        artifact_manifest_ref: row.get("artifact_manifest_ref"),
        content_hash: row.get("content_hash"),
        routing_intent: RoutingIntent::from_token(&routing_intent)?,
        parent_artifact_ref: row.get("parent_artifact_ref"),
        prompt_json_ref: row.get("prompt_json_ref"),
        graph_hash: row.get("graph_hash"),
        seed: row.get("seed"),
        workflow_input_metadata: row.get("workflow_input_metadata"),
        failure_stage: row.get("failure_stage"),
        failure_reason: row.get("failure_reason"),
        evidence: row.get("evidence"),
        status: ComfyOutputRegistrationFailureStatus::from_token(&status)?,
        retry_count: row.get("retry_count"),
        resolved_intake_output_id: row.get("resolved_intake_output_id"),
        created_at_utc: row.get("created_at_utc"),
        updated_at_utc: row.get("updated_at_utc"),
    })
}

#[derive(SurrealValue)]
struct WorkflowRunBinding {
    workflow_run_id: SurrealUuid,
}

#[derive(SurrealValue)]
struct NoBindings {}

#[derive(SurrealValue)]
struct RegistrationIdBinding {
    registration_id: RecordId,
}

#[derive(Clone, SurrealValue)]
struct BridgeProbeBindings {
    record_id: RecordId,
    probe_id: SurrealUuid,
    workflow_run_id: SurrealUuid,
    node_class_id: String,
    detected: bool,
    bridge_protocol_version: Option<String>,
    node_instance_ids: serde_json::Value,
    probe_outcome: String,
    fallback_reason: Option<String>,
}

#[derive(Clone, SurrealValue)]
struct CapabilityRegistrationBindings {
    record_id: RecordId,
    registration_id: SurrealUuid,
    workflow_run_id: SurrealUuid,
    node_class_id: String,
    bridge_protocol_version: String,
    capability_grant_ref: String,
    consent_decision_ref: Option<String>,
    accepted_outputs: serde_json::Value,
    rejected_outputs: serde_json::Value,
}

#[derive(SurrealValue)]
struct IntakeOutputLookupBinding {
    workflow_run_id: SurrealUuid,
    content_hash: String,
}

#[derive(Clone, SurrealValue)]
struct IntakeOutputBindings {
    record_id: RecordId,
    intake_output_id: SurrealUuid,
    workflow_run_id: SurrealUuid,
    node_execution_id: String,
    registration_id: Option<RecordId>,
    source_node_instance_id: String,
    source_output_slot: String,
    media_kind: String,
    mime: String,
    artifact_ref: String,
    artifact_manifest_ref: String,
    content_hash: String,
    routing_intent: String,
    parent_artifact_ref: Option<String>,
    prompt_json_ref: Option<String>,
    graph_hash: Option<String>,
    seed: Option<i64>,
    workflow_input_metadata: serde_json::Value,
}

#[derive(Clone, SurrealValue)]
struct FallbackBindings {
    record_id: RecordId,
    workflow_run_id: SurrealUuid,
    fallback_reason: String,
}

#[derive(SurrealValue)]
struct FailureLookupBinding {
    workflow_run_id: SurrealUuid,
    content_hash: String,
    failure_stage: String,
}

#[derive(SurrealValue)]
struct FailureIdBinding {
    failure_id: SurrealUuid,
}

#[derive(Clone, SurrealValue)]
struct FailureWriteBindings {
    record_id: RecordId,
    failure_id: SurrealUuid,
    data: serde_json::Value,
}

#[derive(Clone, SurrealValue)]
struct FailureRetryBindings {
    record_id: RecordId,
    resolved_intake_output_id: RecordId,
}

#[derive(Clone, SurrealValue)]
struct WorkflowReceiptBindings {
    record_id: RecordId,
    receipt_id: SurrealUuid,
    data: serde_json::Value,
}

#[derive(SurrealValue)]
struct WorkflowSpecKeyBinding {
    workflow_kind: String,
    spec_version: String,
}

#[derive(SurrealValue)]
struct ComfyRecordBinding {
    record_id: RecordId,
}

#[derive(Clone, SurrealValue)]
struct WorkflowSpecBindings {
    record_id: RecordId,
    spec_id: SurrealUuid,
    workflow_kind: String,
    spec_version: String,
    spec_hash: String,
    handler_id: String,
    compatibility_pin: Option<String>,
    spec_json: serde_json::Value,
    source_ref: Option<String>,
}

#[derive(Clone, SurrealValue)]
struct VersionMetadataBindings {
    record_id: RecordId,
    version_metadata_id: SurrealUuid,
    workflow_run_id: SurrealUuid,
    spec_id: Option<RecordId>,
    pose_model_asset_version: String,
    image_tool_version: String,
    comfy_model_version: String,
    preflight_evidence: serde_json::Value,
}

#[derive(Clone, SurrealValue)]
struct DiagnosticBundleBindings {
    record_id: RecordId,
    bundle_id: SurrealUuid,
    workflow_run_id: SurrealUuid,
    request_json: serde_json::Value,
    refs_json: serde_json::Value,
    versions_json: serde_json::Value,
    logs_ref: String,
    artifacts_json: serde_json::Value,
    error_taxonomy: String,
}

#[derive(Clone, SurrealValue)]
struct ComfyJobBindings {
    record_id: RecordId,
    job_id: SurrealUuid,
    workflow_run_id: SurrealUuid,
    spec_id: Option<RecordId>,
    request_json: serde_json::Value,
}

#[derive(Clone, SurrealValue)]
struct ComfyJobTransitionBindings {
    record_id: RecordId,
}

#[derive(Clone, SurrealValue)]
struct ComfyJobEvidenceBindings {
    record_id: RecordId,
    partial_evidence_ref: String,
}

#[derive(Clone, SurrealValue)]
struct ComfyJobTerminalBindings {
    record_id: RecordId,
    status: String,
    reason: Option<String>,
    partial_evidence_ref: Option<String>,
}

const GET_WORKFLOW_SPEC_BY_KEY_STATEMENT: &str =
    "SELECT spec_id, workflow_kind, spec_version, spec_hash, handler_id, compatibility_pin, \
            spec_json, source_ref, created_at_utc, updated_at_utc \
     FROM atelier_comfy_workflow_spec \
     WHERE workflow_kind = $workflow_kind AND spec_version = $spec_version \
       AND owner_account_id = $auth.account_id LIMIT 1;";
const GET_WORKFLOW_SPEC_STATEMENT: &str =
    "SELECT spec_id, workflow_kind, spec_version, spec_hash, handler_id, compatibility_pin, \
            spec_json, source_ref, created_at_utc, updated_at_utc FROM $record_id LIMIT 1;";
const LIST_WORKFLOW_SPECS_STATEMENT: &str =
    "SELECT spec_id, workflow_kind, spec_version, spec_hash, handler_id, compatibility_pin, \
            spec_json, source_ref, created_at_utc, updated_at_utc \
     FROM atelier_comfy_workflow_spec ORDER BY created_at_utc DESC, spec_id DESC;";
const WRITE_WORKFLOW_SPEC_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { spec_id: $domain.spec_id, workflow_kind: $domain.workflow_kind, \
         spec_version: $domain.spec_version, spec_hash: $domain.spec_hash, \
         handler_id: $domain.handler_id, compatibility_pin: $domain.compatibility_pin, \
         spec_json: $domain.spec_json, source_ref: $domain.source_ref, \
         updated_at_utc: time::now() }; ",
    atelier_event_sql!(),
    " RETURN (SELECT spec_id, workflow_kind, spec_version, spec_hash, handler_id, \
       compatibility_pin, spec_json, source_ref, created_at_utc, updated_at_utc \
       FROM $rid)[0]; };"
);

const GET_VERSION_METADATA_STATEMENT: &str =
    "SELECT version_metadata_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, \
            pose_model_asset_version, image_tool_version, comfy_model_version, \
            preflight_evidence, created_at_utc, updated_at_utc \
     FROM atelier_comfy_version_metadata WHERE workflow_run_id = $workflow_run_id LIMIT 1;";
const WRITE_VERSION_METADATA_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { version_metadata_id: $domain.version_metadata_id, \
         workflow_run_id: $domain.workflow_run_id, spec_id: $domain.spec_id, \
         pose_model_asset_version: $domain.pose_model_asset_version, \
         image_tool_version: $domain.image_tool_version, \
         comfy_model_version: $domain.comfy_model_version, \
         preflight_evidence: $domain.preflight_evidence, updated_at_utc: time::now() }; ",
    atelier_event_sql!(),
    " RETURN (SELECT version_metadata_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, \
       pose_model_asset_version, image_tool_version, comfy_model_version, \
       preflight_evidence, created_at_utc, updated_at_utc FROM $rid)[0]; };"
);

const GET_DIAGNOSTIC_BUNDLE_STATEMENT: &str =
    "SELECT bundle_id, workflow_run_id, request_json, refs_json, versions_json, logs_ref, \
            artifacts_json, error_taxonomy, created_at_utc \
     FROM atelier_comfy_diagnostic_bundle WHERE workflow_run_id = $workflow_run_id LIMIT 1;";
const WRITE_DIAGNOSTIC_BUNDLE_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { bundle_id: $domain.bundle_id, workflow_run_id: $domain.workflow_run_id, \
         request_json: $domain.request_json, refs_json: $domain.refs_json, \
         versions_json: $domain.versions_json, logs_ref: $domain.logs_ref, \
         artifacts_json: $domain.artifacts_json, error_taxonomy: $domain.error_taxonomy }; ",
    atelier_event_sql!(),
    " RETURN (SELECT bundle_id, workflow_run_id, request_json, refs_json, versions_json, \
       logs_ref, artifacts_json, error_taxonomy, created_at_utc FROM $rid)[0]; };"
);

const FIND_COMFY_JOB_BY_RUN_STATEMENT: &str =
    "SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, status, \
            partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
     FROM atelier_comfy_job WHERE workflow_run_id = $workflow_run_id LIMIT 1;";
const GET_COMFY_JOB_STATEMENT: &str =
    "SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, status, \
            partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
     FROM $record_id LIMIT 1;";
const LIST_COMFY_JOBS_STATEMENT: &str =
    "SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, status, \
            partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
     FROM atelier_comfy_job ORDER BY queued_at ASC, job_id ASC;";
const WRITE_COMFY_JOB_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { job_id: $domain.job_id, workflow_run_id: $domain.workflow_run_id, \
         spec_id: $domain.spec_id, request_json: $domain.request_json, status: 'QUEUED', \
         partial_evidence_ref: NONE, error_reason: NONE, queued_at: time::now(), \
         started_at: NONE, finished_at: NONE }; ",
    atelier_event_sql!(),
    " RETURN (SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, \
       status, partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
       FROM $rid)[0]; };"
);
const MARK_COMFY_JOB_RUNNING_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       IF (SELECT VALUE status FROM $rid LIMIT 1)[0] != 'QUEUED' { \
         THROW 'atelier comfy job transition source changed'; }; \
       UPDATE $rid SET status = 'RUNNING', started_at = time::now(); ",
    atelier_event_sql!(),
    " RETURN (SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, \
       status, partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
       FROM $rid)[0]; };"
);
const MARK_COMFY_JOB_COMPLETED_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       IF (SELECT VALUE status FROM $rid LIMIT 1)[0] != 'RUNNING' { \
         THROW 'atelier comfy job transition source changed'; }; \
       UPDATE $rid SET status = 'COMPLETED', finished_at = time::now(); ",
    atelier_event_sql!(),
    " RETURN (SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, \
       status, partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
       FROM $rid)[0]; };"
);
const ATTACH_COMFY_JOB_EVIDENCE_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       IF !record::exists($rid) { THROW 'atelier comfy job disappeared'; }; \
       UPDATE $rid SET partial_evidence_ref = $domain.partial_evidence_ref; ",
    atelier_event_sql!(),
    " RETURN (SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, \
       status, partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
       FROM $rid)[0]; };"
);
const TERMINATE_COMFY_JOB_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       IF (SELECT VALUE status FROM $rid LIMIT 1)[0] NOT IN ['QUEUED', 'RUNNING'] { \
         THROW 'atelier comfy job transition source changed'; }; \
       UPDATE $rid SET status = $domain.status, error_reason = $domain.reason, \
         partial_evidence_ref = IF $domain.partial_evidence_ref = NONE { partial_evidence_ref } \
           ELSE { $domain.partial_evidence_ref }, finished_at = time::now(); ",
    atelier_event_sql!(),
    " RETURN (SELECT job_id, workflow_run_id, IF spec_id = NONE { NONE } ELSE { record::id(spec_id) } AS spec_id, request_json, \
       status, partial_evidence_ref, error_reason, queued_at, started_at, finished_at \
       FROM $rid)[0]; };"
);

macro_rules! bridge_probe_columns {
    () => {
        "probe_id, workflow_run_id, node_class_id, detected, bridge_protocol_version, \
         node_instance_ids, probe_outcome, fallback_reason, probed_at_utc"
    };
}
const GET_BRIDGE_PROBE_STATEMENT: &str = concat!(
    "SELECT ",
    bridge_probe_columns!(),
    " FROM atelier_comfy_bridge_probe WHERE workflow_run_id = $workflow_run_id LIMIT 1;"
);
const WRITE_BRIDGE_PROBE_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { probe_id: $domain.probe_id, \
       workflow_run_id: $domain.workflow_run_id, node_class_id: $domain.node_class_id, \
       detected: $domain.detected, bridge_protocol_version: $domain.bridge_protocol_version, \
       node_instance_ids: $domain.node_instance_ids, probe_outcome: $domain.probe_outcome, \
       fallback_reason: $domain.fallback_reason, probed_at_utc: time::now() }; ",
    atelier_event_sql!(),
    " RETURN (SELECT ",
    bridge_probe_columns!(),
    " FROM $rid)[0]; };"
);
const GET_CAPABILITY_REGISTRATION_STATEMENT: &str =
    "SELECT registration_id, workflow_run_id, node_class_id, bridge_protocol_version, \
            capability_grant_ref, consent_decision_ref, registered_at_utc \
     FROM atelier_comfy_capability_registration \
     WHERE workflow_run_id = $workflow_run_id LIMIT 1;";
const LIST_DECLARED_OUTPUTS_STATEMENT: &str =
    "SELECT seq, output_slot, media_kind, expected_mime, routing_intent \
     FROM atelier_comfy_declared_output WHERE registration_id = $registration_id \
     ORDER BY seq ASC;";
const LIST_CAPABILITY_REJECTS_STATEMENT: &str =
    "SELECT seq, output_slot, reason FROM atelier_comfy_capability_reject \
     WHERE registration_id.workflow_run_id = $workflow_run_id ORDER BY seq ASC;";
const WRITE_CAPABILITY_REGISTRATION_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid CONTENT { registration_id: $domain.registration_id, \
         workflow_run_id: $domain.workflow_run_id, node_class_id: $domain.node_class_id, \
         bridge_protocol_version: $domain.bridge_protocol_version, \
         capability_grant_ref: $domain.capability_grant_ref, \
         consent_decision_ref: $domain.consent_decision_ref, registered_at_utc: time::now() }; \
       DELETE atelier_comfy_declared_output WHERE registration_id = $rid; \
       DELETE atelier_comfy_capability_reject WHERE registration_id = $rid; \
       FOR $out IN $domain.accepted_outputs { \
         LET $child = type::record('atelier_comfy_declared_output', rand::uuid::v7()); \
         CREATE $child CONTENT { declared_output_id: record::id($child), registration_id: $rid, \
           seq: $out.seq, output_slot: $out.output_slot, media_kind: $out.media_kind, \
           expected_mime: $out.expected_mime, routing_intent: $out.routing_intent }; \
       }; \
       FOR $reject IN $domain.rejected_outputs { \
         LET $child = type::record('atelier_comfy_capability_reject', rand::uuid::v7()); \
         CREATE $child CONTENT { reject_id: record::id($child), registration_id: $rid, \
           seq: $reject.seq, output_slot: $reject.output_slot, reason: $reject.reason }; \
       }; ",
    atelier_event_sql!(),
    " RETURN (SELECT registration_id, workflow_run_id, node_class_id, \
       bridge_protocol_version, capability_grant_ref, consent_decision_ref, registered_at_utc \
       FROM $rid)[0]; };"
);
macro_rules! intake_output_columns {
    () => {
        "intake_output_id, workflow_run_id, node_execution_id, \
         IF registration_id = NONE { NONE } ELSE { record::id(registration_id) } AS registration_id, source_node_instance_id, \
         source_output_slot, media_kind, mime, artifact_ref, artifact_manifest_ref, \
         content_hash, routing_intent, parent_artifact_ref, prompt_json_ref, graph_hash, seed, \
         workflow_input_metadata, materialized_at_utc"
    };
}
const GET_INTAKE_OUTPUT_STATEMENT: &str = concat!(
    "SELECT ",
    intake_output_columns!(),
    " FROM atelier_comfy_intake_output WHERE workflow_run_id = $workflow_run_id \
      AND content_hash = $content_hash LIMIT 1;"
);
const LIST_INTAKE_OUTPUTS_STATEMENT: &str = concat!(
    "SELECT ",
    intake_output_columns!(),
    " FROM atelier_comfy_intake_output WHERE workflow_run_id = $workflow_run_id \
      ORDER BY materialized_at_utc ASC, intake_output_id ASC;"
);
const WRITE_INTAKE_OUTPUT_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       CREATE $rid CONTENT { intake_output_id: $domain.intake_output_id, \
       workflow_run_id: $domain.workflow_run_id, node_execution_id: $domain.node_execution_id, \
       registration_id: $domain.registration_id, \
       source_node_instance_id: $domain.source_node_instance_id, \
       source_output_slot: $domain.source_output_slot, media_kind: $domain.media_kind, \
       mime: $domain.mime, artifact_ref: $domain.artifact_ref, \
       artifact_manifest_ref: $domain.artifact_manifest_ref, content_hash: $domain.content_hash, \
       routing_intent: $domain.routing_intent, parent_artifact_ref: $domain.parent_artifact_ref, \
       prompt_json_ref: $domain.prompt_json_ref, graph_hash: $domain.graph_hash, seed: $domain.seed, \
       workflow_input_metadata: $domain.workflow_input_metadata }; ",
    atelier_event_sql!(),
    " RETURN (SELECT ", intake_output_columns!(), " FROM $rid)[0]; };"
);
const WRITE_FALLBACK_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { workflow_run_id: $domain.workflow_run_id, \
         fallback_reason: $domain.fallback_reason, engaged_at_utc: time::now() }; ",
    atelier_event_sql!(),
    " RETURN (SELECT workflow_run_id, fallback_reason, engaged_at_utc FROM $rid)[0]; };"
);
const GET_FALLBACK_STATEMENT: &str =
    "RETURN (SELECT VALUE fallback_reason FROM atelier_comfy_fallback_marker \
     WHERE workflow_run_id = $workflow_run_id LIMIT 1)[0];";
macro_rules! failure_columns {
    () => {
        "failure_id, workflow_run_id, node_execution_id, attempted_registration_id, \
         source_node_instance_id, source_output_slot, media_kind, mime, artifact_ref, \
         artifact_manifest_ref, content_hash, routing_intent, parent_artifact_ref, \
         prompt_json_ref, graph_hash, seed, workflow_input_metadata, failure_stage, \
         failure_reason, evidence, status, retry_count, \
         IF resolved_intake_output_id = NONE { NONE } ELSE { record::id(resolved_intake_output_id) } AS resolved_intake_output_id, \
         created_at_utc, updated_at_utc"
    };
}
const FIND_FAILURE_STATEMENT: &str = concat!(
    "SELECT ",
    failure_columns!(),
    " FROM atelier_comfy_output_registration_failure \
      WHERE workflow_run_id = $workflow_run_id AND content_hash = $content_hash \
      AND failure_stage = $failure_stage LIMIT 1;"
);
const GET_FAILURE_STATEMENT: &str = concat!(
    "SELECT ",
    failure_columns!(),
    " FROM atelier_comfy_output_registration_failure WHERE failure_id = $failure_id LIMIT 1;"
);
const LIST_FAILURES_STATEMENT: &str = concat!(
    "SELECT ",
    failure_columns!(),
    " FROM atelier_comfy_output_registration_failure WHERE workflow_run_id = $workflow_run_id \
      ORDER BY created_at_utc ASC, failure_id ASC;"
);
const WRITE_FAILURE_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { failure_id: $domain.failure_id, \
       workflow_run_id: type::uuid($domain.data.workflow_run_id), \
       node_execution_id: $domain.data.node_execution_id, \
       attempted_registration_id: IF $domain.data.attempted_registration_id IN [NONE, NULL] { NONE } \
         ELSE { type::uuid($domain.data.attempted_registration_id) }, \
       source_node_instance_id: $domain.data.source_node_instance_id, \
       source_output_slot: $domain.data.source_output_slot, media_kind: $domain.data.media_kind, \
       mime: $domain.data.mime, artifact_ref: $domain.data.artifact_ref, \
       artifact_manifest_ref: $domain.data.artifact_manifest_ref, content_hash: $domain.data.content_hash, \
       routing_intent: $domain.data.routing_intent, \
       parent_artifact_ref: IF $domain.data.parent_artifact_ref IN [NONE, NULL] { NONE } \
         ELSE { $domain.data.parent_artifact_ref }, \
       prompt_json_ref: IF $domain.data.prompt_json_ref IN [NONE, NULL] { NONE } \
         ELSE { $domain.data.prompt_json_ref }, \
       graph_hash: IF $domain.data.graph_hash IN [NONE, NULL] { NONE } \
         ELSE { $domain.data.graph_hash }, \
       seed: IF $domain.data.seed IN [NONE, NULL] { NONE } ELSE { $domain.data.seed }, \
       workflow_input_metadata: $domain.data.workflow_input_metadata, \
       failure_stage: $domain.data.failure_stage, failure_reason: $domain.data.failure_reason, \
       evidence: $domain.data.evidence, updated_at_utc: time::now() }; ",
    atelier_event_sql!(),
    " RETURN (SELECT ", failure_columns!(), " FROM $rid)[0]; };"
);
const RETRY_FAILURE_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPDATE $rid SET status = 'registered', retry_count += 1, \
       resolved_intake_output_id = $domain.resolved_intake_output_id, \
       updated_at_utc = time::now(); ",
    atelier_event_sql!(),
    " RETURN (SELECT ",
    failure_columns!(),
    " FROM $rid)[0]; };"
);
macro_rules! workflow_receipt_columns {
    () => {
        "receipt_id, system_id, workflow_run_id, character_ref, workflow_spec_ref, \
         workflow_json_ref, prompt_ref, all_refs, outputs, status, error_ref, evidence, \
         receipt_json, created_at_utc, updated_at_utc"
    };
}
const GET_WORKFLOW_RECEIPT_STATEMENT: &str = concat!(
    "SELECT ",
    workflow_receipt_columns!(),
    " FROM atelier_comfy_workflow_receipt WHERE workflow_run_id = $workflow_run_id LIMIT 1;"
);
const LIST_WORKFLOW_RECEIPTS_STATEMENT: &str = concat!(
    "SELECT ",
    workflow_receipt_columns!(),
    " FROM atelier_comfy_workflow_receipt ORDER BY created_at_utc ASC, receipt_id ASC;"
);
const WRITE_WORKFLOW_RECEIPT_STATEMENT: &str = concat!(
    "RETURN { LET $rid = $domain.record_id; \
       UPSERT $rid MERGE { receipt_id: $domain.receipt_id, \
       system_id: $domain.data.system_id, workflow_run_id: type::uuid($domain.data.workflow_run_id), \
       character_ref: IF $domain.data.character_ref IN [NONE, NULL] { NONE } ELSE { $domain.data.character_ref }, workflow_spec_ref: $domain.data.workflow_spec_ref, \
       workflow_json_ref: $domain.data.workflow_json_ref, prompt_ref: $domain.data.prompt_ref, \
       all_refs: $domain.data.all_refs, outputs: $domain.data.outputs, status: $domain.data.status, \
       error_ref: IF $domain.data.error_ref IN [NONE, NULL] { NONE } ELSE { $domain.data.error_ref }, evidence: $domain.data.evidence, \
       receipt_json: $domain.data.receipt_json, updated_at_utc: time::now() }; ",
    atelier_event_sql!(),
    " RETURN (SELECT ", workflow_receipt_columns!(), " FROM $rid)[0]; };"
);

impl AtelierStore {
    /// Record the bounded bridge-node presence probe for a job (Section 6.9.2).
    ///
    /// Idempotent on `workflow_run_id`: a job probes exactly once, so
    /// re-recording the same run returns/refreshes the single probe row rather
    /// than duplicating it (ON CONFLICT on the unique run column). Enforces the
    /// normative rule that `fallback_reason` is required whenever the outcome is
    /// not `bridge_present`. Emits `PROBE_RECORDED`.
    pub async fn record_bridge_probe(&self, new: &NewBridgeProbe) -> AtelierResult<BridgeProbe> {
        if new.node_class_id.trim().is_empty() {
            return Err(AtelierError::Validation(
                "node_class_id must not be empty".into(),
            ));
        }
        if !new.probe_outcome.is_bridge_present()
            && new
                .fallback_reason
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            return Err(AtelierError::Validation(format!(
                "fallback_reason is required when probe outcome is {}",
                new.probe_outcome.as_token()
            )));
        }
        let detected = new.probe_outcome.is_bridge_present();
        let node_instance_ids = serde_json::to_value(&new.node_instance_ids)
            .map_err(|e| AtelierError::Validation(format!("node_instance_ids: {e}")))?;

        let existing = self.get_bridge_probe(new.workflow_run_id).await?;
        let probe_id = existing
            .as_ref()
            .map(|probe| probe.probe_id)
            .unwrap_or_else(Uuid::now_v7);
        let bindings = BridgeProbeBindings {
            record_id: RecordId::new("atelier_comfy_bridge_probe", SurrealUuid::from(probe_id)),
            probe_id: SurrealUuid::from(probe_id),
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
            node_class_id: new.node_class_id.clone(),
            detected,
            bridge_protocol_version: new.bridge_protocol_version.clone(),
            node_instance_ids,
            probe_outcome: new.probe_outcome.as_token().to_owned(),
            fallback_reason: new.fallback_reason.clone(),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_BRIDGE_PROBE_STATEMENT,
                bindings,
                PROBE_RECORDED,
                "atelier_comfy_bridge_probe",
                &new.workflow_run_id.to_string(),
                serde_json::json!({
                    "probe_id": probe_id,
                    "node_class_id": new.node_class_id,
                    "probe_outcome": new.probe_outcome.as_token(),
                    "fallback_reason": new.fallback_reason,
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("recording a bridge probe returned no row".to_owned())
        })?;
        probe_from_row(&comfy_row(row)?)
    }

    /// Fetch the single probe for a job, if one was recorded.
    pub async fn get_bridge_probe(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Option<BridgeProbe>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_BRIDGE_PROBE_STATEMENT, binding).await })
            })
            .await?;
        match row {
            Some(row) => Ok(Some(probe_from_row(&comfy_row(row)?)?)),
            None => Ok(None),
        }
    }

    /// Register the bridge capability for a job (Section 6.9.3).
    ///
    /// Exactly one registration per job (idempotent on `workflow_run_id`):
    /// re-registering the same pinned graph + profile rebuilds the same shape
    /// (replay-stable, modulo ids/timestamps). Accepted declared outputs and
    /// capability-rejected outputs are written atomically inside one
    /// transaction. Each accepted output is an ordered child row; each rejected
    /// output is a typed reject row and emits a `CAPABILITY_REJECTED` event and
    /// MUST NOT be routed. Emits `CAPABILITY_REGISTERED`.
    pub async fn register_bridge_capability(
        &self,
        new: &NewCapabilityRegistration,
    ) -> AtelierResult<CapabilityRegistration> {
        if new.node_class_id.trim().is_empty() {
            return Err(AtelierError::Validation(
                "node_class_id must not be empty".into(),
            ));
        }
        if new.capability_grant_ref.trim().is_empty() {
            return Err(AtelierError::Validation(
                "capability_grant_ref must not be empty".into(),
            ));
        }
        validate_engine_comfyui_grant_ref(&new.capability_grant_ref)?;

        let existing = self
            .get_capability_registration(new.workflow_run_id)
            .await?;
        let registration_id = existing
            .as_ref()
            .map(|registration| registration.registration_id)
            .unwrap_or_else(Uuid::now_v7);
        let mut accepted_outputs = Vec::with_capacity(new.accepted_outputs.len());
        for (seq, out) in new.accepted_outputs.iter().enumerate() {
            if out.output_slot.trim().is_empty() {
                return Err(AtelierError::Validation(
                    "declared output_slot must not be empty".into(),
                ));
            }
            accepted_outputs.push(serde_json::json!({
                "seq": seq as i64,
                "output_slot": out.output_slot,
                "media_kind": out.media_kind.as_token(),
                "expected_mime": out.expected_mime,
                "routing_intent": out.routing_intent.as_token(),
            }));
        }
        let mut rejected_outputs = Vec::with_capacity(new.rejected_outputs.len());
        for (seq, (slot, reason)) in new.rejected_outputs.iter().enumerate() {
            require_token_field("rejected output_slot", slot)?;
            require_token_field("rejected reason", reason)?;
            rejected_outputs.push(serde_json::json!({
                "seq": seq as i64,
                "output_slot": slot,
                "reason": reason,
            }));
        }

        let bindings = CapabilityRegistrationBindings {
            record_id: RecordId::new(
                "atelier_comfy_capability_registration",
                SurrealUuid::from(registration_id),
            ),
            registration_id: SurrealUuid::from(registration_id),
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
            node_class_id: new.node_class_id.clone(),
            bridge_protocol_version: new.bridge_protocol_version.clone(),
            capability_grant_ref: new.capability_grant_ref.clone(),
            consent_decision_ref: new.consent_decision_ref.clone(),
            accepted_outputs: serde_json::Value::Array(accepted_outputs),
            rejected_outputs: serde_json::Value::Array(rejected_outputs),
        };
        let _: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_CAPABILITY_REGISTRATION_STATEMENT,
                bindings,
                CAPABILITY_REGISTERED,
                "atelier_comfy_capability_registration",
                &registration_id.to_string(),
                serde_json::json!({
                    "registration_id": registration_id,
                    "workflow_run_id": new.workflow_run_id,
                    "declared_output_count": new.accepted_outputs.len(),
                    "reject_count": new.rejected_outputs.len(),
                }),
            )
            .await?;

        // One reject event per dropped output (Section 6.9.5).
        for (slot, reason) in &new.rejected_outputs {
            self.record_event(
                CAPABILITY_REJECTED,
                "atelier_comfy_capability_registration",
                &registration_id.to_string(),
                serde_json::json!({
                    "registration_id": registration_id,
                    "output_slot": slot,
                    "reason": reason,
                }),
            )
            .await?;
        }

        self.get_capability_registration(new.workflow_run_id)
            .await?
            .ok_or_else(|| {
                AtelierError::NotFound(format!(
                    "capability registration for run {}",
                    new.workflow_run_id
                ))
            })
    }

    /// Fetch the capability registration (with its ordered accepted outputs) for
    /// a job, if one was recorded.
    pub async fn get_capability_registration(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Option<CapabilityRegistration>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let reg_row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(GET_CAPABILITY_REGISTRATION_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        let reg_row = match reg_row {
            Some(row) => comfy_row(row)?,
            None => return Ok(None),
        };
        let registration_id: Uuid = reg_row.get("registration_id");

        let binding = RegistrationIdBinding {
            registration_id: RecordId::new(
                "atelier_comfy_capability_registration",
                SurrealUuid::from(registration_id),
            ),
        };
        let out_rows: Vec<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_values(LIST_DECLARED_OUTPUTS_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        let mut declared_outputs = Vec::with_capacity(out_rows.len());
        for row in out_rows {
            declared_outputs.push(declared_output_from_row(&comfy_row(row)?)?);
        }

        Ok(Some(CapabilityRegistration {
            registration_id,
            workflow_run_id: reg_row.get("workflow_run_id"),
            node_class_id: reg_row.get("node_class_id"),
            bridge_protocol_version: reg_row.get("bridge_protocol_version"),
            declared_outputs,
            capability_grant_ref: reg_row.get("capability_grant_ref"),
            consent_decision_ref: reg_row.get("consent_decision_ref"),
            registered_at_utc: reg_row.get("registered_at_utc"),
        }))
    }

    /// The capability-rejected outputs for a job's registration (Section 6.9.3).
    /// Returns `(output_slot, reason)` pairs in declaration order.
    pub async fn list_capability_rejects(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Vec<(String, String)>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let rows: Vec<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_values(LIST_CAPABILITY_REJECTS_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        rows.into_iter()
            .map(|row| {
                let row = comfy_row(row)?;
                Ok((row.get("output_slot"), row.get("reason")))
            })
            .collect()
    }

    /// Record one governed intake output, materialized through the ArtifactStore
    /// by the engine (Section 6.9.4). Works for both bridge-routed and
    /// SaveImage-fallback outputs.
    ///
    /// Idempotent on `(workflow_run_id, content_hash)`: re-delivery of the same
    /// output (e.g. on job retry) resolves to the existing `artifact_ref` and is
    /// recorded as dedup evidence via `OUTPUT_DEDUPLICATED` rather than creating
    /// a duplicate row (Section 6.9.4 / 6.9.5). A fresh materialization emits
    /// `OUTPUT_MATERIALIZED`. `artifact_ref` and `artifact_manifest_ref` must be
    /// portable ArtifactStore handles, never machine-local paths (validated as
    /// non-empty here; portability is the engine's contract). Any caller-supplied
    /// provenance must already be scrubbed; this method never persists raw bytes
    /// or credential material.
    pub async fn record_intake_output(
        &self,
        new: &NewIntakeOutput,
    ) -> AtelierResult<RecordOutputOutcome> {
        if new.artifact_ref.trim().is_empty() {
            return Err(AtelierError::Validation(
                "artifact_ref must not be empty".into(),
            ));
        }
        reject_legacy_runtime_ref("artifact_ref", &new.artifact_ref)?;
        if new.artifact_manifest_ref.trim().is_empty() {
            return Err(AtelierError::Validation(
                "artifact_manifest_ref must not be empty".into(),
            ));
        }
        reject_legacy_runtime_ref("artifact_manifest_ref", &new.artifact_manifest_ref)?;
        if let Some(parent_artifact_ref) = &new.parent_artifact_ref {
            reject_legacy_runtime_ref("parent_artifact_ref", parent_artifact_ref)?;
        }
        if let Some(prompt_json_ref) = &new.prompt_json_ref {
            reject_legacy_runtime_ref("prompt_json_ref", prompt_json_ref)?;
        }
        if new.content_hash.trim().is_empty() {
            return Err(AtelierError::Validation(
                "content_hash must not be empty".into(),
            ));
        }
        let workflow_input_metadata =
            workflow_input_metadata_from_identity(new.identity_metadata.as_ref())?;
        // Sidecars must bind to a primary; primaries must not (Section 6.9.4).
        match new.routing_intent {
            RoutingIntent::Sidecar => {
                if new
                    .parent_artifact_ref
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(AtelierError::Validation(
                        "sidecar output requires a parent_artifact_ref".into(),
                    ));
                }
            }
            RoutingIntent::Artifact | RoutingIntent::Transient => {}
        }

        // Idempotent fast path: an existing output with this content hash for the
        // run is a dedup hit; return it and record dedup evidence.
        if let Some(existing) = self
            .get_intake_output_by_hash(new.workflow_run_id, &new.content_hash)
            .await?
        {
            self.record_event(
                OUTPUT_DEDUPLICATED,
                "atelier_comfy_intake_output",
                &existing.intake_output_id.to_string(),
                serde_json::json!({
                    "workflow_run_id": existing.workflow_run_id,
                    "content_hash": existing.content_hash,
                    "artifact_ref": existing.artifact_ref,
                }),
            )
            .await?;
            return Ok(RecordOutputOutcome {
                output: existing,
                deduplicated: true,
            });
        }

        let intake_output_id = Uuid::now_v7();
        let bindings = IntakeOutputBindings {
            record_id: RecordId::new(
                "atelier_comfy_intake_output",
                SurrealUuid::from(intake_output_id),
            ),
            intake_output_id: SurrealUuid::from(intake_output_id),
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
            node_execution_id: new.node_execution_id.clone(),
            registration_id: new.registration_id.map(|id| {
                RecordId::new(
                    "atelier_comfy_capability_registration",
                    SurrealUuid::from(id),
                )
            }),
            source_node_instance_id: new.source_node_instance_id.clone(),
            source_output_slot: new.source_output_slot.clone(),
            media_kind: new.media_kind.as_token().to_owned(),
            mime: new.mime.clone(),
            artifact_ref: new.artifact_ref.clone(),
            artifact_manifest_ref: new.artifact_manifest_ref.clone(),
            content_hash: new.content_hash.clone(),
            routing_intent: new.routing_intent.as_token().to_owned(),
            parent_artifact_ref: new.parent_artifact_ref.clone(),
            prompt_json_ref: new.prompt_json_ref.clone(),
            graph_hash: new.graph_hash.clone(),
            seed: new.seed,
            workflow_input_metadata: workflow_input_metadata.clone(),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_INTAKE_OUTPUT_STATEMENT,
                bindings,
                OUTPUT_MATERIALIZED,
                "atelier_comfy_intake_output",
                &intake_output_id.to_string(),
                serde_json::json!({
                    "workflow_run_id": new.workflow_run_id,
                    "artifact_ref": new.artifact_ref,
                    "artifact_manifest_ref": new.artifact_manifest_ref,
                    "routing_intent": new.routing_intent.as_token(),
                    "source_output_slot": new.source_output_slot,
                    "graph_hash": new.graph_hash,
                    "seed": new.seed,
                    "workflow_input_metadata": workflow_input_metadata,
                }),
            )
            .await?;
        let output = output_from_row(&comfy_row(row.ok_or_else(|| {
            AtelierError::Internal("recording a Comfy intake output returned no row".to_owned())
        })?)?)?;
        Ok(RecordOutputOutcome {
            output,
            deduplicated: false,
        })
    }

    /// Fetch an intake output by its dedup key `(workflow_run_id, content_hash)`.
    pub async fn get_intake_output_by_hash(
        &self,
        workflow_run_id: Uuid,
        content_hash: &str,
    ) -> AtelierResult<Option<IntakeOutput>> {
        let binding = IntakeOutputLookupBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
            content_hash: content_hash.to_owned(),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_INTAKE_OUTPUT_STATEMENT, binding).await })
            })
            .await?;
        match row {
            Some(row) => Ok(Some(output_from_row(&comfy_row(row)?)?)),
            None => Ok(None),
        }
    }

    /// List all intake outputs for a job in materialization order.
    pub async fn list_intake_outputs(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Vec<IntakeOutput>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let rows: Vec<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_values(LIST_INTAKE_OUTPUTS_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        rows.into_iter()
            .map(|row| output_from_row(&comfy_row(row)?))
            .collect()
    }

    /// Mark that intake degraded to the SaveImage scan fallback for a job
    /// (Section 6.9.6). Idempotent on `workflow_run_id` (one fallback marker per
    /// run); records the `fallback_reason` so the operator sees why the bridge
    /// path was not taken. Emits `FALLBACK_ENGAGED`.
    pub async fn mark_saveimage_fallback(
        &self,
        workflow_run_id: Uuid,
        fallback_reason: &str,
    ) -> AtelierResult<()> {
        if fallback_reason.trim().is_empty() {
            return Err(AtelierError::Validation(
                "fallback_reason must not be empty".into(),
            ));
        }
        let bindings = FallbackBindings {
            record_id: RecordId::new(
                "atelier_comfy_fallback_marker",
                SurrealUuid::from(workflow_run_id),
            ),
            workflow_run_id: SurrealUuid::from(workflow_run_id),
            fallback_reason: fallback_reason.to_owned(),
        };
        let _: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_FALLBACK_STATEMENT,
                bindings,
                FALLBACK_ENGAGED,
                "atelier_comfy_fallback_marker",
                &workflow_run_id.to_string(),
                serde_json::json!({
                    "workflow_run_id": workflow_run_id,
                    "fallback_reason": fallback_reason,
                }),
            )
            .await?;
        Ok(())
    }

    /// Whether a job engaged the SaveImage fallback, and why.
    pub async fn get_saveimage_fallback(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Option<String>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let reason: Option<String> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_FALLBACK_STATEMENT, binding).await })
            })
            .await?;
        Ok(reason)
    }

    /// Preserve a generated output when registration fails after the image was
    /// saved. This records retryable evidence without creating a successful
    /// intake output row.
    pub async fn record_comfy_output_registration_failure(
        &self,
        new: &NewComfyOutputRegistrationFailure,
    ) -> AtelierResult<ComfyOutputRegistrationFailure> {
        if new.node_execution_id.trim().is_empty()
            || new.source_node_instance_id.trim().is_empty()
            || new.source_output_slot.trim().is_empty()
            || new.mime.trim().is_empty()
        {
            return Err(AtelierError::Validation(
                "node, output slot, and mime fields must not be empty".into(),
            ));
        }
        validate_registration_failure_shape(
            &new.artifact_ref,
            &new.artifact_manifest_ref,
            &new.content_hash,
            new.parent_artifact_ref.as_ref(),
            new.prompt_json_ref.as_ref(),
            new.routing_intent,
            &new.failure_stage,
            &new.failure_reason,
            &new.evidence,
        )?;
        let workflow_input_metadata =
            workflow_input_metadata_from_identity(new.identity_metadata.as_ref())?;
        let evidence = scrub_provenance(&new.evidence);

        let lookup = FailureLookupBinding {
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
            content_hash: new.content_hash.clone(),
            failure_stage: new.failure_stage.clone(),
        };
        let existing: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(FIND_FAILURE_STATEMENT, lookup).await })
            })
            .await?;
        let existing = existing.map(comfy_row).transpose()?;
        let failure_id = existing
            .as_ref()
            .map(|row| row.get("failure_id"))
            .unwrap_or_else(Uuid::now_v7);
        let status = existing
            .as_ref()
            .map(|row| row.get("status"))
            .unwrap_or_else(|| "retryable".to_owned());
        let data = serde_json::json!({
            "workflow_run_id": new.workflow_run_id,
            "node_execution_id": new.node_execution_id,
            "attempted_registration_id": new.attempted_registration_id,
            "source_node_instance_id": new.source_node_instance_id,
            "source_output_slot": new.source_output_slot,
            "media_kind": new.media_kind.as_token(),
            "mime": new.mime,
            "artifact_ref": new.artifact_ref,
            "artifact_manifest_ref": new.artifact_manifest_ref,
            "content_hash": new.content_hash,
            "routing_intent": new.routing_intent.as_token(),
            "parent_artifact_ref": new.parent_artifact_ref,
            "prompt_json_ref": new.prompt_json_ref,
            "graph_hash": new.graph_hash,
            "seed": new.seed,
            "workflow_input_metadata": workflow_input_metadata,
            "failure_stage": new.failure_stage,
            "failure_reason": new.failure_reason,
            "evidence": evidence,
        });
        let bindings = FailureWriteBindings {
            record_id: RecordId::new(
                "atelier_comfy_output_registration_failure",
                SurrealUuid::from(failure_id),
            ),
            failure_id: SurrealUuid::from(failure_id),
            data,
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_FAILURE_STATEMENT,
                bindings,
                OUTPUT_REGISTRATION_FAILURE_RECORDED,
                "atelier_comfy_output_registration_failure",
                &failure_id.to_string(),
                serde_json::json!({
                    "failure_id": failure_id,
                    "workflow_run_id": new.workflow_run_id,
                    "artifact_ref": new.artifact_ref,
                    "artifact_manifest_ref": new.artifact_manifest_ref,
                    "content_hash": new.content_hash,
                    "failure_stage": new.failure_stage,
                    "status": status,
                }),
            )
            .await?;
        output_registration_failure_from_row(&comfy_row(row.ok_or_else(|| {
            AtelierError::Internal(
                "recording a Comfy registration failure returned no row".to_owned(),
            )
        })?)?)
    }

    pub async fn get_comfy_output_registration_failure(
        &self,
        failure_id: Uuid,
    ) -> AtelierResult<Option<ComfyOutputRegistrationFailure>> {
        let binding = FailureIdBinding {
            failure_id: SurrealUuid::from(failure_id),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_FAILURE_STATEMENT, binding).await })
            })
            .await?;
        match row {
            Some(row) => Ok(Some(output_registration_failure_from_row(&comfy_row(
                row,
            )?)?)),
            None => Ok(None),
        }
    }

    pub async fn list_comfy_output_registration_failures(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Vec<ComfyOutputRegistrationFailure>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let rows: Vec<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_values(LIST_FAILURES_STATEMENT, binding).await })
            })
            .await?;
        rows.into_iter()
            .map(|row| output_registration_failure_from_row(&comfy_row(row)?))
            .collect()
    }

    /// Retry a preserved output-first registration failure into the normal
    /// intake output table, then mark the failure evidence as resolved.
    pub async fn retry_comfy_output_registration_failure(
        &self,
        failure_id: Uuid,
        registration_id: Option<Uuid>,
    ) -> AtelierResult<RecordOutputOutcome> {
        let failure = self
            .get_comfy_output_registration_failure(failure_id)
            .await?
            .ok_or_else(|| {
                AtelierError::NotFound(format!("comfy output registration failure {failure_id}"))
            })?;
        if !matches!(
            failure.status,
            ComfyOutputRegistrationFailureStatus::Retryable
        ) {
            return Err(AtelierError::Validation(format!(
                "output registration failure {failure_id} is not retryable"
            )));
        }

        let retry = NewIntakeOutput {
            workflow_run_id: failure.workflow_run_id,
            node_execution_id: failure.node_execution_id.clone(),
            registration_id,
            source_node_instance_id: failure.source_node_instance_id.clone(),
            source_output_slot: failure.source_output_slot.clone(),
            media_kind: failure.media_kind,
            mime: failure.mime.clone(),
            artifact_ref: failure.artifact_ref.clone(),
            artifact_manifest_ref: failure.artifact_manifest_ref.clone(),
            content_hash: failure.content_hash.clone(),
            routing_intent: failure.routing_intent,
            parent_artifact_ref: failure.parent_artifact_ref.clone(),
            prompt_json_ref: failure.prompt_json_ref.clone(),
            graph_hash: failure.graph_hash.clone(),
            seed: failure.seed,
            identity_metadata: None,
        };
        let outcome = self.record_intake_output(&retry).await?;

        let bindings = FailureRetryBindings {
            record_id: RecordId::new(
                "atelier_comfy_output_registration_failure",
                SurrealUuid::from(failure_id),
            ),
            resolved_intake_output_id: RecordId::new(
                "atelier_comfy_intake_output",
                SurrealUuid::from(outcome.output.intake_output_id),
            ),
        };
        let _: Option<serde_json::Value> = self
            .write_with_event(
                RETRY_FAILURE_STATEMENT,
                bindings,
                OUTPUT_REGISTRATION_FAILURE_RETRIED,
                "atelier_comfy_output_registration_failure",
                &failure_id.to_string(),
                serde_json::json!({
                    "failure_id": failure_id,
                    "workflow_run_id": outcome.output.workflow_run_id,
                    "intake_output_id": outcome.output.intake_output_id,
                    "registration_id": registration_id,
                    "deduplicated": outcome.deduplicated,
                }),
            )
            .await?;
        Ok(outcome)
    }

    /// Produce the per-job intake receipt (`ComfyIntakeReceiptV1`, Section
    /// 6.9.5) by summarizing the recorded probe, registration, and outputs. The
    /// receipt is the recoverable artifact that lets a no-context model
    /// reconstruct exactly what intake produced for the job. Emits
    /// `RECEIPT_PRODUCED`. All refs are by-reference; no bytes or credentials are
    /// included.
    pub async fn produce_intake_receipt(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<IntakeReceipt> {
        let probe_outcome = self
            .get_bridge_probe(workflow_run_id)
            .await?
            .map(|p| p.probe_outcome);

        let registered_output_count = self
            .get_capability_registration(workflow_run_id)
            .await?
            .map(|registration| registration.declared_outputs.len() as i64)
            .unwrap_or_default();

        let outputs = self.list_intake_outputs(workflow_run_id).await?;
        let mut materialized_artifact_refs = Vec::with_capacity(outputs.len());
        let mut workflow_inputs = Vec::with_capacity(outputs.len());
        for output in outputs {
            let artifact_ref = output.artifact_ref;
            let workflow_input_metadata = output.workflow_input_metadata;
            let identity = workflow_input_metadata
                .get("identity")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            materialized_artifact_refs.push(artifact_ref.clone());
            workflow_inputs.push(serde_json::json!({
                "artifact_ref": artifact_ref,
                "identity": identity,
            }));
        }

        let fallback_engaged = self
            .get_saveimage_fallback(workflow_run_id)
            .await?
            .is_some();

        let receipt = IntakeReceipt {
            workflow_run_id,
            probe_outcome,
            registered_output_count,
            materialized_artifact_refs,
            workflow_inputs,
            fallback_engaged,
        };

        self.record_event(
            RECEIPT_PRODUCED,
            "atelier_comfy_intake_receipt",
            &workflow_run_id.to_string(),
            serde_json::json!({
                "workflow_run_id": receipt.workflow_run_id,
                "probe_outcome": receipt.probe_outcome.map(|o| o.as_token()),
                "registered_output_count": receipt.registered_output_count,
                "materialized_artifact_count": receipt.materialized_artifact_refs.len(),
                "workflow_input_count": receipt.workflow_inputs.len(),
                "fallback_engaged": receipt.fallback_engaged,
            }),
        )
        .await?;
        Ok(receipt)
    }

    /// Record the durable workflow-level ComfyUI receipt (MT-101).
    pub async fn record_comfy_workflow_receipt(
        &self,
        new: &NewComfyWorkflowReceipt,
    ) -> AtelierResult<ComfyWorkflowReceipt> {
        validate_workflow_system_id(&new.system_id)?;
        reject_legacy_runtime_ref("workflow_spec_ref", &new.workflow_spec_ref)?;
        reject_legacy_runtime_ref("workflow_json_ref", &new.workflow_json_ref)?;
        reject_legacy_runtime_ref("prompt_ref", &new.prompt_ref)?;
        if let Some(error_ref) = &new.error_ref {
            reject_legacy_runtime_ref("error_ref", error_ref)?;
        }
        if matches!(new.status, ComfyWorkflowStatus::Failed)
            && new
                .error_ref
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            return Err(AtelierError::Validation(
                "failed workflow receipt requires error_ref".into(),
            ));
        }
        if !new.evidence.is_object() {
            return Err(AtelierError::Validation(
                "workflow receipt evidence must be a JSON object".into(),
            ));
        }

        let intake_outputs = self.list_intake_outputs(new.workflow_run_id).await?;
        let outputs: Vec<serde_json::Value> = intake_outputs
            .iter()
            .map(workflow_receipt_output_from_output)
            .collect();
        let all_refs = workflow_receipt_refs(new, &outputs);
        let evidence = scrub_provenance(&new.evidence);
        let character_ref = workflow_receipt_character_ref(&evidence)?;
        let receipt_json = serde_json::json!({
            "schema": COMFY_WORKFLOW_RECEIPT_SCHEMA,
            "system_id": &new.system_id,
            "workflow_run_id": new.workflow_run_id,
            "character_ref": &character_ref,
            "refs": all_refs.clone(),
            "outputs": outputs.clone(),
            "status": new.status.as_token(),
            "error_ref": &new.error_ref,
            "evidence": evidence.clone(),
        });

        let existing = self.get_comfy_workflow_receipt(new.workflow_run_id).await?;
        let receipt_id = existing
            .map(|receipt| receipt.receipt_id)
            .unwrap_or_else(Uuid::now_v7);
        let data = serde_json::json!({
            "system_id": new.system_id,
            "workflow_run_id": new.workflow_run_id,
            "character_ref": character_ref,
            "workflow_spec_ref": new.workflow_spec_ref,
            "workflow_json_ref": new.workflow_json_ref,
            "prompt_ref": new.prompt_ref,
            "all_refs": all_refs,
            "outputs": outputs,
            "status": new.status.as_token(),
            "error_ref": new.error_ref,
            "evidence": evidence,
            "receipt_json": receipt_json,
        });
        let bindings = WorkflowReceiptBindings {
            record_id: RecordId::new(
                "atelier_comfy_workflow_receipt",
                SurrealUuid::from(receipt_id),
            ),
            receipt_id: SurrealUuid::from(receipt_id),
            data,
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_WORKFLOW_RECEIPT_STATEMENT,
                bindings,
                WORKFLOW_RECEIPT_RECORDED,
                "atelier_comfy_workflow_receipt",
                &new.workflow_run_id.to_string(),
                serde_json::json!({
                    "receipt_id": receipt_id,
                    "workflow_run_id": new.workflow_run_id,
                    "system_id": new.system_id,
                    "character_ref": character_ref,
                    "status": new.status.as_token(),
                    "output_count": outputs.len(),
                    "error_ref": new.error_ref,
                }),
            )
            .await?;
        workflow_receipt_from_row(&comfy_row(row.ok_or_else(|| {
            AtelierError::Internal("recording a Comfy workflow receipt returned no row".to_owned())
        })?)?)
    }

    /// Fetch the durable workflow-level ComfyUI receipt by workflow run.
    pub async fn get_comfy_workflow_receipt(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Option<ComfyWorkflowReceipt>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(GET_WORKFLOW_RECEIPT_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        match row {
            Some(row) => Ok(Some(workflow_receipt_from_row(&comfy_row(row)?)?)),
            None => Ok(None),
        }
    }

    fn validate_comfy_workflow_history_query(
        query: &ComfyWorkflowHistoryQuery,
    ) -> AtelierResult<()> {
        if let Some(character_ref) = &query.character_ref {
            reject_legacy_runtime_ref("character_ref", character_ref)?;
        }
        if let Some(workflow_spec_ref) = &query.workflow_spec_ref {
            reject_legacy_runtime_ref("workflow_spec_ref", workflow_spec_ref)?;
        }
        if let (Some(from_utc), Some(to_utc)) = (query.from_utc, query.to_utc) {
            if from_utc > to_utc {
                return Err(AtelierError::Validation(
                    "workflow history from_utc must be <= to_utc".into(),
                ));
            }
        }
        Ok(())
    }

    /// List durable ComfyUI workflow receipts by character, spec, status, and
    /// time range. Failed receipts are included by default.
    pub async fn list_comfy_workflow_history(
        &self,
        query: &ComfyWorkflowHistoryQuery,
    ) -> AtelierResult<Vec<ComfyWorkflowReceipt>> {
        Self::validate_comfy_workflow_history_query(query)?;
        let rows: Vec<serde_json::Value> = self
            .with_data(|ctx| {
                Box::pin(
                    async move { ctx.query_values(LIST_WORKFLOW_RECEIPTS_STATEMENT, ()).await },
                )
            })
            .await?;
        let mut receipts = rows
            .into_iter()
            .map(|row| workflow_receipt_from_row(&comfy_row(row)?))
            .collect::<AtelierResult<Vec<_>>>()?;
        receipts.retain(|receipt| {
            query
                .character_ref
                .as_ref()
                .map(|value| receipt.character_ref.as_ref() == Some(value))
                .unwrap_or(true)
                && query
                    .workflow_spec_ref
                    .as_ref()
                    .map(|value| &receipt.workflow_spec_ref == value)
                    .unwrap_or(true)
                && query
                    .status
                    .map(|value| receipt.status == value)
                    .unwrap_or(true)
                && query
                    .from_utc
                    .map(|value| receipt.created_at_utc >= value)
                    .unwrap_or(true)
                && query
                    .to_utc
                    .map(|value| receipt.created_at_utc <= value)
                    .unwrap_or(true)
        });
        Ok(receipts)
    }

    /// Aggregate ComfyUI workflow receipt stats over the same filter contract as
    /// history. This counts failures even when no output rows were materialized.
    pub async fn comfy_workflow_stats(
        &self,
        query: &ComfyWorkflowHistoryQuery,
    ) -> AtelierResult<ComfyWorkflowStats> {
        Self::validate_comfy_workflow_history_query(query)?;
        let receipts = self.list_comfy_workflow_history(query).await?;
        let mut status_counts = BTreeMap::new();
        for receipt in &receipts {
            *status_counts
                .entry(receipt.status.as_token().to_owned())
                .or_insert(0_i64) += 1;
        }
        let total_count = receipts.len() as i64;
        let failure_count = status_counts.get("failed").copied().unwrap_or(0);
        Ok(ComfyWorkflowStats {
            total_count,
            failure_count,
            status_counts,
        })
    }

    /// Resolve every input artifact ref required to replay a workflow run
    /// (MT-104). For each ref this proves: (a) it is a Handshake-native portable
    /// handle (legacy/`.GOV`/SQLite/localhost/machine-local refs are rejected via
    /// [`reject_legacy_runtime_ref`]), and (b) it resolves to a STORED artifact --
    /// an `atelier_comfy_intake_output` row for THIS run carrying that
    /// `artifact_ref`. The workflow identity refs are validated as portable too.
    /// Returns the resolved set; an unresolved or invalid ref is a hard error.
    /// This method performs NO event emission -- callers that want EventLedger
    /// evidence use [`Self::request_replay`] (MT-130).
    pub async fn resolve_replay_inputs(
        &self,
        request: &ReplayRequest,
    ) -> AtelierResult<ResolvedReplayInputs> {
        // Workflow identity refs must be portable Handshake-native handles.
        reject_legacy_runtime_ref("workflow_spec_ref", &request.workflow_spec_ref)?;
        reject_legacy_runtime_ref("workflow_json_ref", &request.workflow_json_ref)?;
        if request.input_artifact_refs.is_empty() {
            return Err(AtelierError::Validation(
                "replay request must declare at least one input artifact ref".into(),
            ));
        }

        let mut resolved = Vec::with_capacity(request.input_artifact_refs.len());
        for artifact_ref in &request.input_artifact_refs {
            // Reject legacy/.GOV/SQLite/localhost/machine-local refs up front so a
            // forbidden ref never reaches a lookup.
            reject_legacy_runtime_ref("replay input artifact_ref", artifact_ref)?;

            // The ref must resolve to a stored artifact for THIS run (containment,
            // Section 6.9.1). Reuse the existing intake-output store as the
            // portable-handle resolution surface.
            let output = self
                .list_intake_outputs(request.workflow_run_id)
                .await?
                .into_iter()
                .find(|output| &output.artifact_ref == artifact_ref)
                .ok_or_else(|| {
                    AtelierError::Validation(format!(
                        "replay input artifact_ref {artifact_ref} does not resolve to a stored \
                     artifact for workflow run {}",
                        request.workflow_run_id
                    ))
                })?;
            resolved.push(ResolvedReplayInput {
                artifact_ref: artifact_ref.clone(),
                intake_output_id: output.intake_output_id,
                content_hash: output.content_hash,
            });
        }

        Ok(ResolvedReplayInputs {
            workflow_run_id: request.workflow_run_id,
            workflow_spec_ref: request.workflow_spec_ref.clone(),
            workflow_json_ref: request.workflow_json_ref.clone(),
            graph_hash: request.graph_hash.clone(),
            seed: request.seed,
            resolved_inputs: resolved,
        })
    }

    /// Request a replay (MT-130): emit `REPLAY_REQUESTED`, resolve all input
    /// refs, and emit `REPLAY_COMPLETED` on success or `REPLAY_FAILED` on
    /// rejection. All events are run-scoped on `workflow_run_id` (the aggregate
    /// id) so replay history is reconstructable per run. Resolution itself is
    /// delegated to [`Self::resolve_replay_inputs`]; this wrapper only adds the
    /// EventLedger evidence seam. Returns the resolved inputs on success and
    /// propagates the resolution error (after emitting `REPLAY_FAILED`) on
    /// failure.
    pub async fn request_replay(
        &self,
        request: &ReplayRequest,
    ) -> AtelierResult<ResolvedReplayInputs> {
        let aggregate_id = request.workflow_run_id.to_string();
        self.record_event(
            comfy_event_family::REPLAY_REQUESTED,
            "atelier_comfy_intake_output",
            &aggregate_id,
            serde_json::json!({
                "workflow_run_id": request.workflow_run_id,
                "workflow_spec_ref": request.workflow_spec_ref,
                "workflow_json_ref": request.workflow_json_ref,
                "input_artifact_ref_count": request.input_artifact_refs.len(),
            }),
        )
        .await?;

        match self.resolve_replay_inputs(request).await {
            Ok(resolved) => {
                self.record_event(
                    comfy_event_family::REPLAY_COMPLETED,
                    "atelier_comfy_intake_output",
                    &aggregate_id,
                    serde_json::json!({
                        "workflow_run_id": request.workflow_run_id,
                        "resolved_input_count": resolved.resolved_inputs.len(),
                    }),
                )
                .await?;
                Ok(resolved)
            }
            Err(err) => {
                self.record_event(
                    comfy_event_family::REPLAY_FAILED,
                    "atelier_comfy_intake_output",
                    &aggregate_id,
                    serde_json::json!({
                        "workflow_run_id": request.workflow_run_id,
                        "reason": err.to_string(),
                    }),
                )
                .await?;
                Err(err)
            }
        }
    }

    /// Register a versioned ComfyUI/pose workflow spec (MT-106).
    ///
    /// Idempotent upsert keyed on `(workflow_kind, spec_version)`: re-registering
    /// the same kind+version refreshes the spec body/handler/pin in place rather
    /// than duplicating. For each signed-in person `spec_hash` is unique as well,
    /// so a graph hash never registers under two conflicting identities; without
    /// a signed-in person only the kind and version are. Any `source_ref` must be a
    /// portable Handshake-native handle (legacy/`.GOV`/SQLite/localhost/
    /// machine-local refs are rejected via [`reject_legacy_runtime_ref`]). Emits
    /// `WORKFLOW_SPEC_REGISTERED`.
    pub async fn register_workflow_spec(
        &self,
        new: &NewWorkflowSpec,
    ) -> AtelierResult<WorkflowSpec> {
        require_token_field("workflow_kind", &new.workflow_kind)?;
        require_token_field("spec_version", &new.spec_version)?;
        require_token_field("spec_hash", &new.spec_hash)?;
        require_token_field("handler_id", &new.handler_id)?;
        if let Some(compatibility_pin) = &new.compatibility_pin {
            require_token_field("compatibility_pin", compatibility_pin)?;
        }
        if let Some(source_ref) = &new.source_ref {
            reject_legacy_runtime_ref("workflow spec source_ref", source_ref)?;
        }
        if !new.spec_json.is_object() {
            return Err(AtelierError::Validation(
                "workflow spec spec_json must be a JSON object".into(),
            ));
        }

        // The unique index does not hold for rows without an owner (a tuple with NONE is not compared).
        let _guard = self
            .lock_registry()
            .acquire(LockKey::natural_key(
                format!("{}|{}", new.workflow_kind, new.spec_version),
                "atelier_comfy_workflow_spec",
                "register",
            ))
            .await;
        let lookup = WorkflowSpecKeyBinding {
            workflow_kind: new.workflow_kind.clone(),
            spec_version: new.spec_version.clone(),
        };
        let existing: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(GET_WORKFLOW_SPEC_BY_KEY_STATEMENT, lookup)
                        .await
                })
            })
            .await?;
        let spec_id = existing
            .map(comfy_row)
            .transpose()?
            .map(|row| row.get("spec_id"))
            .unwrap_or_else(Uuid::now_v7);
        let bindings = WorkflowSpecBindings {
            record_id: RecordId::new("atelier_comfy_workflow_spec", SurrealUuid::from(spec_id)),
            spec_id: SurrealUuid::from(spec_id),
            workflow_kind: new.workflow_kind.clone(),
            spec_version: new.spec_version.clone(),
            spec_hash: new.spec_hash.clone(),
            handler_id: new.handler_id.clone(),
            compatibility_pin: new.compatibility_pin.clone(),
            spec_json: new.spec_json.clone(),
            source_ref: new.source_ref.clone(),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_WORKFLOW_SPEC_STATEMENT,
                bindings,
                comfy_event_family::WORKFLOW_SPEC_REGISTERED,
                "atelier_comfy_workflow_spec",
                &spec_id.to_string(),
                serde_json::json!({
                    "spec_id": spec_id,
                    "workflow_kind": new.workflow_kind,
                    "spec_version": new.spec_version,
                    "spec_hash": new.spec_hash,
                    "handler_id": new.handler_id,
                    "compatibility_pin": new.compatibility_pin,
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("registering a workflow spec returned no row".to_owned())
        })?;
        Ok(workflow_spec_from_row(&comfy_row(row)?))
    }

    /// Fetch a registered workflow spec by id.
    pub async fn get_workflow_spec(&self, spec_id: Uuid) -> AtelierResult<Option<WorkflowSpec>> {
        let binding = ComfyRecordBinding {
            record_id: RecordId::new("atelier_comfy_workflow_spec", SurrealUuid::from(spec_id)),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_WORKFLOW_SPEC_STATEMENT, binding).await })
            })
            .await?;
        row.map(comfy_row)
            .transpose()
            .map(|row| row.as_ref().map(workflow_spec_from_row))
    }

    /// List registered workflow specs, newest first, optionally filtered by kind.
    pub async fn list_workflow_specs(
        &self,
        workflow_kind: Option<&str>,
    ) -> AtelierResult<Vec<WorkflowSpec>> {
        let rows: Vec<serde_json::Value> = self
            .with_data(|ctx| {
                Box::pin(async move {
                    ctx.query_values(LIST_WORKFLOW_SPECS_STATEMENT, NoBindings {})
                        .await
                })
            })
            .await?;
        rows.into_iter()
            .map(comfy_row)
            .map(|row| row.map(|row| workflow_spec_from_row(&row)))
            .filter(|result| {
                result
                    .as_ref()
                    .map(|spec| {
                        workflow_kind
                            .map(|kind| spec.workflow_kind == kind)
                            .unwrap_or(true)
                    })
                    .unwrap_or(true)
            })
            .collect()
    }

    /// Record (pin) external tool/model version metadata for a workflow run
    /// (MT-110).
    ///
    /// Captures the three named provenance versions -- pose model-asset, image
    /// tool, ComfyUI model -- so a run's provenance is reproducible. Idempotent
    /// on `workflow_run_id` (one metadata row per run): re-recording refreshes
    /// the pinned versions in place. When `spec_id` is set it must reference a
    /// registered workflow spec (FK enforced). Emits `VERSION_METADATA_RECORDED`.
    pub async fn record_version_metadata(
        &self,
        new: &NewComfyVersionMetadata,
    ) -> AtelierResult<ComfyVersionMetadata> {
        require_token_field("pose_model_asset_version", &new.pose_model_asset_version)?;
        require_token_field("image_tool_version", &new.image_tool_version)?;
        require_token_field("comfy_model_version", &new.comfy_model_version)?;
        if !new.preflight_evidence.is_object() {
            return Err(AtelierError::Validation(
                "version metadata preflight_evidence must be a JSON object".into(),
            ));
        }
        let preflight_evidence = scrub_provenance(&new.preflight_evidence);

        let existing = self.get_version_metadata(new.workflow_run_id).await?;
        let version_metadata_id = existing
            .as_ref()
            .map(|metadata| metadata.version_metadata_id)
            .unwrap_or_else(Uuid::now_v7);
        let bindings = VersionMetadataBindings {
            record_id: RecordId::new(
                "atelier_comfy_version_metadata",
                SurrealUuid::from(version_metadata_id),
            ),
            version_metadata_id: SurrealUuid::from(version_metadata_id),
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
            spec_id: new.spec_id.map(|spec_id| {
                RecordId::new("atelier_comfy_workflow_spec", SurrealUuid::from(spec_id))
            }),
            pose_model_asset_version: new.pose_model_asset_version.clone(),
            image_tool_version: new.image_tool_version.clone(),
            comfy_model_version: new.comfy_model_version.clone(),
            preflight_evidence,
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_VERSION_METADATA_STATEMENT,
                bindings,
                comfy_event_family::VERSION_METADATA_RECORDED,
                "atelier_comfy_version_metadata",
                &new.workflow_run_id.to_string(),
                serde_json::json!({
                    "version_metadata_id": version_metadata_id,
                    "workflow_run_id": new.workflow_run_id,
                    "spec_id": new.spec_id,
                    "pose_model_asset_version": new.pose_model_asset_version,
                    "image_tool_version": new.image_tool_version,
                    "comfy_model_version": new.comfy_model_version,
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("recording version metadata returned no row".to_owned())
        })?;
        Ok(version_metadata_from_row(&comfy_row(row)?))
    }

    /// Fetch the pinned version metadata for a workflow run, if recorded.
    pub async fn get_version_metadata(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Option<ComfyVersionMetadata>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(GET_VERSION_METADATA_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        row.map(comfy_row)
            .transpose()
            .map(|row| row.as_ref().map(version_metadata_from_row))
    }

    /// Record a structured diagnostic bundle for a failed pose/ComfyUI
    /// operation (MT-112).
    ///
    /// Captures the failure evidence a no-context model needs to triage without
    /// re-running: the (scrubbed) request, the portable refs involved, the
    /// pinned versions, a portable logs ref, the involved artifacts, and a
    /// stable error-taxonomy token. Idempotent on `workflow_run_id` (one bundle
    /// per run): re-recording refreshes the bundle in place. The request,
    /// versions, and artifacts are JSON objects/arrays scrubbed of credential
    /// material before storage (LAW-COMFY-INTAKE-005). Every ref string -- the
    /// `logs_ref` and every string value reachable in `refs` -- is rejected via
    /// the canonical [`reject_legacy_runtime_ref`] boundary, so machine-local,
    /// .GOV, SQLite, and localhost/loopback refs never persist. Emits
    /// `DIAGNOSTIC_BUNDLE_RECORDED`.
    pub async fn record_diagnostic_bundle(
        &self,
        new: &NewDiagnosticBundle,
    ) -> AtelierResult<DiagnosticBundle> {
        if !new.request.is_object() {
            return Err(AtelierError::Validation(
                "diagnostic bundle request must be a JSON object".into(),
            ));
        }
        if !new.refs.is_object() {
            return Err(AtelierError::Validation(
                "diagnostic bundle refs must be a JSON object".into(),
            ));
        }
        if !new.versions.is_object() {
            return Err(AtelierError::Validation(
                "diagnostic bundle versions must be a JSON object".into(),
            ));
        }
        if !new.artifacts.is_object() {
            return Err(AtelierError::Validation(
                "diagnostic bundle artifacts must be a JSON object".into(),
            ));
        }
        require_token_field("error_taxonomy", &new.error_taxonomy)?;
        reject_legacy_runtime_ref("diagnostic bundle logs_ref", &new.logs_ref)?;
        reject_legacy_runtime_refs_in_json("diagnostic bundle refs", &new.refs)?;

        let request = scrub_provenance(&new.request);
        let refs = scrub_provenance(&new.refs);
        let versions = scrub_provenance(&new.versions);
        let artifacts = scrub_provenance(&new.artifacts);

        let existing = self.get_diagnostic_bundle(new.workflow_run_id).await?;
        let bundle_id = existing
            .as_ref()
            .map(|bundle| bundle.bundle_id)
            .unwrap_or_else(Uuid::now_v7);
        let bindings = DiagnosticBundleBindings {
            record_id: RecordId::new(
                "atelier_comfy_diagnostic_bundle",
                SurrealUuid::from(bundle_id),
            ),
            bundle_id: SurrealUuid::from(bundle_id),
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
            request_json: request,
            refs_json: refs,
            versions_json: versions,
            logs_ref: new.logs_ref.clone(),
            artifacts_json: artifacts,
            error_taxonomy: new.error_taxonomy.clone(),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_DIAGNOSTIC_BUNDLE_STATEMENT,
                bindings,
                comfy_event_family::DIAGNOSTIC_BUNDLE_RECORDED,
                "atelier_comfy_diagnostic_bundle",
                &new.workflow_run_id.to_string(),
                serde_json::json!({
                    "bundle_id": bundle_id,
                    "workflow_run_id": new.workflow_run_id,
                    "logs_ref": new.logs_ref,
                    "error_taxonomy": new.error_taxonomy,
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("recording a diagnostic bundle returned no row".to_owned())
        })?;
        Ok(diagnostic_bundle_from_row(&comfy_row(row)?))
    }

    /// Fetch the diagnostic bundle for a workflow run, if recorded (MT-112).
    pub async fn get_diagnostic_bundle(
        &self,
        workflow_run_id: Uuid,
    ) -> AtelierResult<Option<DiagnosticBundle>> {
        let binding = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(workflow_run_id),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(GET_DIAGNOSTIC_BUNDLE_STATEMENT, binding)
                        .await
                })
            })
            .await?;
        row.map(comfy_row)
            .transpose()
            .map(|row| row.as_ref().map(diagnostic_bundle_from_row))
    }

    // -----------------------------------------------------------------------
    // ComfyUI Job Lifecycle (MT-126 / MT-127 / MT-128).
    // -----------------------------------------------------------------------

    /// Enqueue a Comfy-compatible job (MT-126).
    ///
    /// Builds a QUEUED job from the request and persists it (the "queued
    /// receipt"), then emits `JOB_ENQUEUED`. Idempotent on `workflow_run_id`
    /// (one job per run): re-enqueue of the same run refreshes the request body
    /// and resets it to QUEUED rather than creating a duplicate. The request
    /// body is scrubbed of credential material before storage
    /// (LAW-COMFY-INTAKE-005); it never persists raw bytes or secrets. The queue
    /// is Handshake-managed durable state, not a live ComfyUI daemon dependency
    /// (LAW-COMFY-INTAKE-001).
    pub async fn enqueue_comfy_job(&self, new: &NewComfyJobRequest) -> AtelierResult<ComfyJob> {
        if !new.request_json.is_object() {
            return Err(AtelierError::Validation(
                "comfy job request_json must be a JSON object".into(),
            ));
        }
        let request_json = scrub_provenance(&new.request_json);

        let lookup = WorkflowRunBinding {
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
        };
        let existing: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(FIND_COMFY_JOB_BY_RUN_STATEMENT, lookup)
                        .await
                })
            })
            .await?;
        let job_id = existing
            .map(comfy_row)
            .transpose()?
            .map(|row| row.get("job_id"))
            .unwrap_or_else(Uuid::now_v7);
        let bindings = ComfyJobBindings {
            record_id: RecordId::new("atelier_comfy_job", SurrealUuid::from(job_id)),
            job_id: SurrealUuid::from(job_id),
            workflow_run_id: SurrealUuid::from(new.workflow_run_id),
            spec_id: new.spec_id.map(|spec_id| {
                RecordId::new("atelier_comfy_workflow_spec", SurrealUuid::from(spec_id))
            }),
            request_json,
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                WRITE_COMFY_JOB_STATEMENT,
                bindings,
                JOB_ENQUEUED,
                "atelier_comfy_job",
                &job_id.to_string(),
                serde_json::json!({
                    "job_id": job_id,
                    "workflow_run_id": new.workflow_run_id,
                    "spec_id": new.spec_id,
                    "status": ComfyJobStatus::Queued.as_token(),
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("enqueuing a Comfy job returned no row".to_owned())
        })?;
        comfy_job_from_row(&comfy_row(row)?)
    }

    /// Fetch a job by id.
    pub async fn get_comfy_job(&self, job_id: Uuid) -> AtelierResult<Option<ComfyJob>> {
        let binding = ComfyRecordBinding {
            record_id: RecordId::new("atelier_comfy_job", SurrealUuid::from(job_id)),
        };
        let row: Option<serde_json::Value> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_COMFY_JOB_STATEMENT, binding).await })
            })
            .await?;
        row.map(comfy_row)
            .transpose()?
            .map(|row| comfy_job_from_row(&row))
            .transpose()
    }

    /// List all jobs in queue order (oldest queued first). Optionally filter to
    /// a single status.
    pub async fn list_comfy_jobs(
        &self,
        status: Option<ComfyJobStatus>,
    ) -> AtelierResult<Vec<ComfyJob>> {
        let rows: Vec<serde_json::Value> = self
            .with_data(|ctx| {
                Box::pin(async move {
                    ctx.query_values(LIST_COMFY_JOBS_STATEMENT, NoBindings {})
                        .await
                })
            })
            .await?;
        rows.into_iter()
            .map(comfy_row)
            .map(|row| row.and_then(|row| comfy_job_from_row(&row)))
            .filter(|result| {
                result
                    .as_ref()
                    .map(|job| status.map(|wanted| job.status == wanted).unwrap_or(true))
                    .unwrap_or(true)
            })
            .collect()
    }

    /// Poll a job's lifecycle status and map it to a typed poll response
    /// (MT-127). The raw lifecycle status is mapped to a stable
    /// [`ComfyJobPollState`] (queued/running/done/failed/cancelled/timed_out) so
    /// a poller reasons over a named vocabulary, not storage strings. Carries
    /// the preserved partial-evidence ref + terminal reason so a poller can stop
    /// and recover on a terminal state without a second query.
    pub async fn poll_comfy_job(&self, job_id: Uuid) -> AtelierResult<PollingResponse> {
        let job = self
            .get_comfy_job(job_id)
            .await?
            .ok_or_else(|| AtelierError::NotFound(format!("comfy job {job_id}")))?;
        let poll_state = ComfyJobPollState::from_status(job.status);
        Ok(PollingResponse {
            job_id: job.job_id,
            workflow_run_id: job.workflow_run_id,
            status: job.status,
            poll_state,
            terminal: job.status.is_terminal(),
            partial_evidence_ref: job.partial_evidence_ref,
            error_reason: job.error_reason,
        })
    }

    /// Advance a QUEUED job to RUNNING (MT-127), stamping `started_at`. Rejects a
    /// transition from any non-QUEUED status so a terminal or already-running
    /// job is never silently re-started. Emits `JOB_RUNNING`.
    pub async fn mark_comfy_job_running(&self, job_id: Uuid) -> AtelierResult<ComfyJob> {
        let existing = self
            .require_job_source_status(job_id, ComfyJobStatus::Queued, "RUNNING")
            .await?;
        let bindings = ComfyJobTransitionBindings {
            record_id: RecordId::new("atelier_comfy_job", SurrealUuid::from(job_id)),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                MARK_COMFY_JOB_RUNNING_STATEMENT,
                bindings,
                JOB_RUNNING,
                "atelier_comfy_job",
                &job_id.to_string(),
                serde_json::json!({
                    "job_id": job_id,
                    "workflow_run_id": existing.workflow_run_id,
                    "status": ComfyJobStatus::Running.as_token(),
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("marking a Comfy job running returned no row".to_owned())
        })?;
        comfy_job_from_row(&comfy_row(row)?)
    }

    /// Resolve a RUNNING job to COMPLETED (MT-127), stamping `finished_at`.
    /// Rejects completion of a non-RUNNING job. Emits `JOB_COMPLETED`.
    pub async fn mark_comfy_job_completed(&self, job_id: Uuid) -> AtelierResult<ComfyJob> {
        let existing = self
            .require_job_source_status(job_id, ComfyJobStatus::Running, "COMPLETED")
            .await?;
        let bindings = ComfyJobTransitionBindings {
            record_id: RecordId::new("atelier_comfy_job", SurrealUuid::from(job_id)),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                MARK_COMFY_JOB_COMPLETED_STATEMENT,
                bindings,
                JOB_COMPLETED,
                "atelier_comfy_job",
                &job_id.to_string(),
                serde_json::json!({
                    "job_id": job_id,
                    "workflow_run_id": existing.workflow_run_id,
                    "status": ComfyJobStatus::Completed.as_token(),
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("completing a Comfy job returned no row".to_owned())
        })?;
        comfy_job_from_row(&comfy_row(row)?)
    }

    /// Fail a QUEUED/RUNNING job (MT-128), preserving partial evidence so no
    /// evidence is lost. `error_reason` is required; `partial_evidence_ref`, when
    /// provided, must be a portable Handshake-native ref. Rejects failing a
    /// terminal job. Emits `JOB_FAILED` (+ `JOB_PARTIAL_EVIDENCE_PRESERVED` when
    /// evidence was attached).
    pub async fn fail_comfy_job(
        &self,
        job_id: Uuid,
        error_reason: &str,
        partial_evidence_ref: Option<&str>,
    ) -> AtelierResult<ComfyJob> {
        self.terminate_comfy_job(
            job_id,
            ComfyJobStatus::Failed,
            Some(error_reason),
            partial_evidence_ref,
            JOB_FAILED,
        )
        .await
    }

    /// Cancel a QUEUED/RUNNING job (MT-128) -> CANCELLED, preserving any partial
    /// evidence. Cancel of a terminal job (COMPLETED/FAILED/CANCELLED/TIMED_OUT)
    /// is rejected. `partial_evidence_ref`, when provided, must be a portable
    /// Handshake-native ref. Emits `JOB_CANCELLED` (+
    /// `JOB_PARTIAL_EVIDENCE_PRESERVED` when evidence was attached).
    pub async fn cancel_comfy_job(
        &self,
        job_id: Uuid,
        reason: Option<&str>,
        partial_evidence_ref: Option<&str>,
    ) -> AtelierResult<ComfyJob> {
        self.terminate_comfy_job(
            job_id,
            ComfyJobStatus::Cancelled,
            reason,
            partial_evidence_ref,
            JOB_CANCELLED,
        )
        .await
    }

    /// Time out a QUEUED/RUNNING job (MT-128) -> TIMED_OUT, preserving any partial
    /// evidence. The `deadline` is recorded in the error reason for audit.
    /// Timeout of a terminal job is rejected. `partial_evidence_ref`, when
    /// provided, must be a portable Handshake-native ref. Emits `JOB_TIMED_OUT`
    /// (+ `JOB_PARTIAL_EVIDENCE_PRESERVED` when evidence was attached).
    pub async fn timeout_comfy_job(
        &self,
        job_id: Uuid,
        deadline: DateTime<Utc>,
        partial_evidence_ref: Option<&str>,
    ) -> AtelierResult<ComfyJob> {
        let reason = format!("job exceeded deadline {}", deadline.to_rfc3339());
        self.terminate_comfy_job(
            job_id,
            ComfyJobStatus::TimedOut,
            Some(&reason),
            partial_evidence_ref,
            JOB_TIMED_OUT,
        )
        .await
    }

    /// Alias for [`Self::timeout_comfy_job`] without a deadline argument
    /// (MT-128), for callers that only have a reason.
    pub async fn mark_comfy_job_timed_out(
        &self,
        job_id: Uuid,
        reason: &str,
        partial_evidence_ref: Option<&str>,
    ) -> AtelierResult<ComfyJob> {
        self.terminate_comfy_job(
            job_id,
            ComfyJobStatus::TimedOut,
            Some(reason),
            partial_evidence_ref,
            JOB_TIMED_OUT,
        )
        .await
    }

    /// Attach (preserve) partial evidence to a job without changing its status
    /// (MT-128). Used to record an artifact/log ref produced before a
    /// cancel/timeout/fail so no evidence is lost. The ref must be a portable
    /// Handshake-native handle. Emits `JOB_PARTIAL_EVIDENCE_PRESERVED`.
    pub async fn attach_comfy_job_partial_evidence(
        &self,
        job_id: Uuid,
        partial_evidence_ref: &str,
    ) -> AtelierResult<ComfyJob> {
        reject_legacy_runtime_ref("partial_evidence_ref", partial_evidence_ref)?;
        let existing = self
            .get_comfy_job(job_id)
            .await?
            .ok_or_else(|| AtelierError::NotFound(format!("comfy job {job_id}")))?;
        let bindings = ComfyJobEvidenceBindings {
            record_id: RecordId::new("atelier_comfy_job", SurrealUuid::from(job_id)),
            partial_evidence_ref: partial_evidence_ref.to_owned(),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                ATTACH_COMFY_JOB_EVIDENCE_STATEMENT,
                bindings,
                JOB_PARTIAL_EVIDENCE_PRESERVED,
                "atelier_comfy_job",
                &job_id.to_string(),
                serde_json::json!({
                    "job_id": job_id,
                    "workflow_run_id": existing.workflow_run_id,
                    "partial_evidence_ref": partial_evidence_ref,
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("attaching Comfy job evidence returned no row".to_owned())
        })?;
        comfy_job_from_row(&comfy_row(row)?)
    }

    /// Shared terminator for cancel/timeout/fail (MT-128). Transitions a
    /// QUEUED/RUNNING job to the given terminal status, preserving partial
    /// evidence, stamping `finished_at`, and rejecting any transition from an
    /// already-terminal status. Emits the given terminal event and, when
    /// evidence was attached, `JOB_PARTIAL_EVIDENCE_PRESERVED`.
    async fn terminate_comfy_job(
        &self,
        job_id: Uuid,
        target: ComfyJobStatus,
        reason: Option<&str>,
        partial_evidence_ref: Option<&str>,
        event_family: &str,
    ) -> AtelierResult<ComfyJob> {
        if let Some(reason) = reason {
            if reason.trim().is_empty() {
                return Err(AtelierError::Validation(
                    "comfy job terminal reason must not be empty".into(),
                ));
            }
        }
        if let Some(partial_evidence_ref) = partial_evidence_ref {
            reject_legacy_runtime_ref("partial_evidence_ref", partial_evidence_ref)?;
        }

        let existing = self
            .get_comfy_job(job_id)
            .await?
            .ok_or_else(|| AtelierError::NotFound(format!("comfy job {job_id}")))?;
        if existing.status.is_terminal() {
            return Err(AtelierError::Validation(format!(
                "comfy job {job_id} cannot transition to {} from terminal status {}",
                target.as_token(),
                existing.status.as_token()
            )));
        }
        let bindings = ComfyJobTerminalBindings {
            record_id: RecordId::new("atelier_comfy_job", SurrealUuid::from(job_id)),
            status: target.as_token().to_owned(),
            reason: reason.map(str::to_owned),
            partial_evidence_ref: partial_evidence_ref.map(str::to_owned),
        };
        let row: Option<serde_json::Value> = self
            .write_with_event(
                TERMINATE_COMFY_JOB_STATEMENT,
                bindings,
                event_family,
                "atelier_comfy_job",
                &job_id.to_string(),
                serde_json::json!({
                    "job_id": job_id,
                    "workflow_run_id": existing.workflow_run_id,
                    "status": target.as_token(),
                    "error_reason": reason,
                    "partial_evidence_ref": partial_evidence_ref.or(existing.partial_evidence_ref.as_deref()),
                }),
            )
            .await?;
        let row = row.ok_or_else(|| {
            AtelierError::Internal("terminating a Comfy job returned no row".to_owned())
        })?;
        let job = comfy_job_from_row(&comfy_row(row)?)?;

        if job.partial_evidence_ref.is_some() {
            self.record_event(
                JOB_PARTIAL_EVIDENCE_PRESERVED,
                "atelier_comfy_job",
                &job.job_id.to_string(),
                serde_json::json!({
                    "job_id": job.job_id,
                    "workflow_run_id": job.workflow_run_id,
                    "partial_evidence_ref": job.partial_evidence_ref,
                    "status": job.status.as_token(),
                }),
            )
            .await?;
        }

        Ok(job)
    }

    /// Resolve a single-source-status transition update row into a job, or a
    /// clear error distinguishing not-found from wrong-source-status (MT-127).
    /// Used by the QUEUED->RUNNING and RUNNING->COMPLETED transitions which each
    /// require one specific source status.
    async fn require_job_source_status(
        &self,
        job_id: Uuid,
        expected_from: ComfyJobStatus,
        target_token: &str,
    ) -> AtelierResult<ComfyJob> {
        match self.get_comfy_job(job_id).await? {
            Some(existing) if existing.status == expected_from => Ok(existing),
            Some(existing) => Err(AtelierError::Validation(format!(
                "comfy job {job_id} cannot transition to {target_token} from status {}; \
                     it must be {}",
                existing.status.as_token(),
                expected_from.as_token()
            ))),
            None => Err(AtelierError::NotFound(format!("comfy job {job_id}"))),
        }
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::*;

    #[test]
    fn scrubs_credential_keys_recursively() {
        let raw = serde_json::json!({
            "title": "front yaw",
            "Authorization": "Bearer abc123",
            "metadata": {
                "seed": 42,
                "api_key": "sk-secret",
                "nested": { "cookie": "sid=xyz", "model": "sdxl" }
            },
            "headers": [ { "token": "t" }, { "ok": "v" } ]
        });
        let scrubbed = scrub_provenance(&raw);
        assert_eq!(scrubbed["title"], serde_json::json!("front yaw"));
        assert_eq!(scrubbed["Authorization"], serde_json::json!("[REDACTED]"));
        assert_eq!(scrubbed["metadata"]["seed"], serde_json::json!(42));
        assert_eq!(
            scrubbed["metadata"]["api_key"],
            serde_json::json!("[REDACTED]")
        );
        assert_eq!(
            scrubbed["metadata"]["nested"]["cookie"],
            serde_json::json!("[REDACTED]")
        );
        assert_eq!(
            scrubbed["metadata"]["nested"]["model"],
            serde_json::json!("sdxl")
        );
        assert_eq!(
            scrubbed["headers"][0]["token"],
            serde_json::json!("[REDACTED]")
        );
        assert_eq!(scrubbed["headers"][1]["ok"], serde_json::json!("v"));
    }

    #[test]
    fn probe_outcome_round_trips() {
        for o in [
            ProbeOutcome::BridgePresent,
            ProbeOutcome::BridgeAbsent,
            ProbeOutcome::BridgeIncompatible,
        ] {
            assert_eq!(ProbeOutcome::from_token(o.as_token()).unwrap(), o);
        }
        assert!(ProbeOutcome::from_token("nope").is_err());
    }

    #[test]
    fn routing_and_media_round_trip() {
        for r in [
            RoutingIntent::Artifact,
            RoutingIntent::Sidecar,
            RoutingIntent::Transient,
        ] {
            assert_eq!(RoutingIntent::from_token(r.as_token()).unwrap(), r);
        }
        for m in [
            MediaKind::Image,
            MediaKind::Mask,
            MediaKind::LatentPreview,
            MediaKind::Video,
            MediaKind::SidecarJson,
        ] {
            assert_eq!(MediaKind::from_token(m.as_token()).unwrap(), m);
        }
    }
}
