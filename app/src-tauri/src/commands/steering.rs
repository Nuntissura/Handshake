//! MT-096: Activation steering Tauri IPC surface.
//!
//! Each command:
//! 1. Validates the request shape.
//! 2. Preflights `ModelRuntimeState::activation_steering_command_binding` so
//!    that capability gating + loaded-handle gating runs identically to the
//!    pre-MT-082 contract (callers depend on the typed string errors).
//! 3. Dispatches into the live `dyn ModelRuntime` adapter attached to the
//!    model via `ModelRuntimeState::attach_live_runtime`. The adapter is the
//!    real production `CandleRuntime` in the app binary, or the
//!    `FakeCandleRuntime` test double in unit tests. Both compose the same
//!    `SteeringHookHandle` + `SteeringHookOps` contract.
//! 4. If no live runtime is attached for the model, returns a typed
//!    `capture_not_available` reason — NOT `live_runtime_unavailable`. The
//!    UI surfaces the reason verbatim per the MT-098 contract.
//!
//! Register-vector additionally persists the operator-authored vector through
//! the production `SteeringVectorStore` (MT-097) before reporting success.
//! When no SteeringVectorStore is wired (test mode without persistence), the
//! command still dispatches into the adapter's `register_vector` hook so the
//! adapter sees the real vector lifecycle.

use std::sync::Arc;

use futures_util::StreamExt;
use handshake_core::model_runtime::{
    techniques::{
        activation_steering::{
            self, FR_EVT_LLM_INFER_STEER_ACTIVE, FR_EVT_LLM_INFER_STEER_APPLY,
            FR_EVT_LLM_INFER_STEER_CAPTURE, FR_EVT_LLM_INFER_STEER_REGISTER,
        },
        steering_vector_store::{PersistSteeringVectorRequest, SteeringVectorStore},
    },
    CancellationToken, ContrastiveTechnique, GenPrompt, GenerateRequest, HookPoint, LayerIndex,
    ModelId, ModelRuntime, OperatorId, SamplingParams, SteeringHookHandle, SteeringProvenance,
    SteeringVector, SteeringVectorId, SteeringVectorValues,
};
use serde::{Deserialize, Serialize};
use tauri::State;
use uuid::Uuid;

use super::model_runtime::{parse_model_id, ModelRuntimeState};

pub const KERNEL_MODEL_RUNTIME_STEERING_CAPTURE_IPC_CHANNEL: &str =
    "kernel_model_runtime_steering_capture";
pub const KERNEL_MODEL_RUNTIME_STEERING_REGISTER_VECTOR_IPC_CHANNEL: &str =
    "kernel_model_runtime_steering_register_vector";
pub const KERNEL_MODEL_RUNTIME_STEERING_SET_ACTIVE_IPC_CHANNEL: &str =
    "kernel_model_runtime_steering_set_active";
pub const KERNEL_MODEL_RUNTIME_STEERING_UNREGISTER_IPC_CHANNEL: &str =
    "kernel_model_runtime_steering_unregister";
pub const KERNEL_MODEL_RUNTIME_STEERING_LIST_VECTORS_IPC_CHANNEL: &str =
    "kernel_model_runtime_steering_list_vectors";
pub const KERNEL_MODEL_RUNTIME_STEERING_APPROVE_IPC_CHANNEL: &str =
    "kernel_model_runtime_steering_approve";
/// MT-098: AB-compare generate channel. Runs the live runtime's REAL generate
/// twice for each prompt — once with the proposed steering vectors active
/// (`steering_overrides` populated) and once with them inactive
/// (`steering_overrides` empty) — and returns both completions side by side so
/// the Inference-Lab UI can render the BEFORE/AFTER contrast.
pub const KERNEL_MODEL_RUNTIME_STEERING_GENERATE_AB_IPC_CHANNEL: &str =
    "kernel_model_runtime_steering_generate_ab";
/// App-layer lifecycle event id for an operator review approval of a steering
/// vector (`Pending -> Approved`). The review gate (MT-097) makes activation
/// depend on this transition having happened.
pub const FR_EVT_LLM_INFER_STEER_APPROVE: &str = "FR-EVT-LLM-INFER-STEER-APPROVE";
/// App-layer lifecycle event id for an AB-compare generation pass (MT-098).
/// One emission per AB-compare command covering both the active and inactive
/// generations across all prompts.
pub const FR_EVT_LLM_INFER_STEER_AB_COMPARE: &str = "FR-EVT-LLM-INFER-STEER-AB-COMPARE";

/// Operator-facing prefix indicating the model is not actually available for
/// steering capture (e.g. not loaded, hook config mismatch). The MT-098 UI
/// surfaces this verbatim. Distinct from capability gating which keeps the
/// pre-existing "activation_steering is not supported by adapter" message
/// (callers and the UI test fixture depend on that text).
pub const STEERING_CAPTURE_NOT_AVAILABLE_PREFIX: &str = "capture_not_available";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringCaptureRequestIpc {
    pub model_id: String,
    pub prompts: Vec<String>,
    pub layers: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringCaptureResultIpc {
    pub tokens_seen: u32,
    pub activations_by_layer: Vec<LayerActivationsIpc>,
    pub event_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerActivationsIpc {
    pub layer: u32,
    pub activations: Vec<Vec<f32>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringRegisterVectorRequestIpc {
    pub model_id: String,
    pub name: String,
    pub layer: u32,
    pub hook_point: String,
    pub values: Vec<f32>,
    pub intensity: f32,
    pub description: String,
    pub provenance: SteeringProvenanceIpc,
    #[serde(default)]
    pub license_tag: Option<String>,
    #[serde(default)]
    pub model_compat_tag: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringProvenanceIpc {
    pub technique: String,
    #[serde(default)]
    pub positive_prompts: Vec<String>,
    #[serde(default)]
    pub negative_prompts: Vec<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringVectorIdIpc {
    pub vector_id: String,
    pub event_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringSetActiveRequestIpc {
    pub model_id: String,
    pub vector_ids: Vec<String>,
    /// MT-100/102: explicit operator acknowledgement that activating a
    /// refusal-disabling vector disables the model's safety refusal. Required
    /// server-side (not just in the UI) before any refusal-ablation vector can
    /// be activated. Ignored for non-refusal vectors. Defaults to `false`.
    #[serde(default)]
    pub disables_refusal_acknowledged: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringApproveRequestIpc {
    pub vector_id: String,
    pub approver: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringSetActiveResultIpc {
    pub active_ids: Vec<String>,
    pub event_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringUnregisterRequestIpc {
    pub model_id: String,
    pub vector_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringMutationResultIpc {
    pub event_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringListVectorsRequestIpc {
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringVectorMetaIpc {
    pub vector_id: String,
    pub name: String,
    pub layer: u32,
    pub hook_point: String,
    pub intensity: f32,
    pub description: String,
}

/// MT-098 AB-compare request. `active_vector_ids` are the proposed steering
/// vectors to apply on the "AFTER"/steered side; `inactive_vector_ids` are
/// applied on the "BEFORE"/baseline side (normally empty, but exposed so the
/// UI can also contrast one steering set against another). Each prompt is
/// generated twice through the live runtime — once per side.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringGenerateAbRequestIpc {
    pub model_id: String,
    pub prompts: Vec<String>,
    pub active_vector_ids: Vec<String>,
    #[serde(default)]
    pub inactive_vector_ids: Vec<String>,
    /// Optional generation cap. Defaults to a small bounded value so the UI
    /// contrast stays responsive; clamped server-side to a hard ceiling.
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

/// One prompt's BEFORE/AFTER pair from a single AB-compare pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringAbComparisonIpc {
    pub prompt: String,
    /// Completion with the steering vectors INACTIVE (baseline / BEFORE).
    pub inactive_completion: String,
    /// Completion with the steering vectors ACTIVE (steered / AFTER).
    pub active_completion: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringGenerateAbResultIpc {
    pub comparisons: Vec<SteeringAbComparisonIpc>,
    pub active_vector_ids: Vec<String>,
    pub inactive_vector_ids: Vec<String>,
    pub event_type: String,
}

#[tauri::command]
pub async fn kernel_model_runtime_steering_capture(
    request: SteeringCaptureRequestIpc,
    state: State<'_, ModelRuntimeState>,
    store: State<'_, SteeringVectorStoreState>,
) -> Result<SteeringCaptureResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_STEERING_CAPTURE_IPC_CHANNEL;
    let _ = store; // capture does not persist; reserved for future enrichment.
    steering_capture(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_steering_register_vector(
    request: SteeringRegisterVectorRequestIpc,
    state: State<'_, ModelRuntimeState>,
    store: State<'_, SteeringVectorStoreState>,
) -> Result<SteeringVectorIdIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_STEERING_REGISTER_VECTOR_IPC_CHANNEL;
    steering_register_vector(request, state.inner(), store.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_steering_set_active(
    request: SteeringSetActiveRequestIpc,
    state: State<'_, ModelRuntimeState>,
    store: State<'_, SteeringVectorStoreState>,
) -> Result<SteeringSetActiveResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_STEERING_SET_ACTIVE_IPC_CHANNEL;
    steering_set_active(request, state.inner(), store.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_steering_approve(
    request: SteeringApproveRequestIpc,
    store: State<'_, SteeringVectorStoreState>,
) -> Result<SteeringMutationResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_STEERING_APPROVE_IPC_CHANNEL;
    steering_approve(request, store.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_steering_unregister(
    request: SteeringUnregisterRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<SteeringMutationResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_STEERING_UNREGISTER_IPC_CHANNEL;
    steering_unregister(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_steering_list_vectors(
    request: SteeringListVectorsRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<Vec<SteeringVectorMetaIpc>, String> {
    let _ = KERNEL_MODEL_RUNTIME_STEERING_LIST_VECTORS_IPC_CHANNEL;
    steering_list_vectors(request, state.inner()).await
}

/// MT-098: AB-compare generate. See [`steering_generate_ab`].
#[tauri::command]
pub async fn kernel_model_runtime_steering_generate_ab(
    request: SteeringGenerateAbRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<SteeringGenerateAbResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_STEERING_GENERATE_AB_IPC_CHANNEL;
    steering_generate_ab(request, state.inner()).await
}

/// Tauri-managed handle for the production `SteeringVectorStore`. Optional so
/// that test composition can leave persistence detached and exercise the
/// adapter dispatch independently.
#[derive(Default)]
pub struct SteeringVectorStoreState {
    inner: Option<Arc<SteeringVectorStore>>,
}

impl SteeringVectorStoreState {
    pub fn new(store: Arc<SteeringVectorStore>) -> Self {
        Self { inner: Some(store) }
    }

    pub fn detached() -> Self {
        Self { inner: None }
    }

    pub fn store(&self) -> Option<Arc<SteeringVectorStore>> {
        self.inner.clone()
    }
}

pub async fn steering_capture(
    request: SteeringCaptureRequestIpc,
    state: &ModelRuntimeState,
) -> Result<SteeringCaptureResultIpc, String> {
    validate_prompts_and_layers(&request.prompts, &request.layers)?;
    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "capture")?;
    let layers: Vec<LayerIndex> = request
        .layers
        .iter()
        .copied()
        .map(LayerIndex::new)
        .collect();

    let capture_result =
        activation_steering::capture(runtime.as_ref(), model_id, request.prompts.clone(), layers)
            .await
            .map_err(|error| capture_not_available_message(&error.to_string()))?;

    let activations_by_layer: Vec<LayerActivationsIpc> = capture_result
        .activations
        .into_iter()
        .map(|(layer, activations)| LayerActivationsIpc {
            layer: layer.as_u32(),
            activations,
        })
        .collect();

    Ok(SteeringCaptureResultIpc {
        tokens_seen: capture_result.tokens_seen,
        activations_by_layer,
        event_type: FR_EVT_LLM_INFER_STEER_CAPTURE.to_string(),
    })
}

pub async fn steering_register_vector(
    request: SteeringRegisterVectorRequestIpc,
    state: &ModelRuntimeState,
    store: &SteeringVectorStoreState,
) -> Result<SteeringVectorIdIpc, String> {
    validate_register_request(&request)?;
    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "register_vector")?;

    let vector = build_steering_vector(&request)?;

    // MT-097 persistence: when a SteeringVectorStore is attached, persist the
    // operator-authored vector as a pre-promotion ArtifactBox before mutating
    // live runtime hook state. Without a store (test mode), dispatch directly
    // so test-only adapters can still exercise live steering hooks.
    if let Some(store) = store.store() {
        let license_tag = request
            .license_tag
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .unwrap_or("SourceModelLicenseOnly")
            .to_string();
        let model_compat_tag = request
            .model_compat_tag
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .unwrap_or("unspecified-compat")
            .to_string();
        let created_by = OperatorId::try_new(
            request
                .provenance
                .author
                .as_deref()
                .unwrap_or("operator-inference-lab"),
        )
        .map_err(|error| format!("operator id invalid: {error}"))?;
        let persist_request = PersistSteeringVectorRequest {
            vector: vector.clone(),
            license_tag,
            model_compat_tag,
            created_by,
            session_id: "inference-lab-mt098".to_string(),
            role_id: "operator".to_string(),
        };
        store
            .persist(persist_request)
            .map_err(|error| format!("steering vector persist failed: {error}"))?;
    }

    let vector_id =
        activation_steering::register_steering_vector(runtime.as_ref(), model_id, vector.clone())
            .await
            .map_err(|error| format!("steering register dispatch failed: {error}"))?;
    if vector_id != vector.id {
        let _ = activation_steering::unregister(runtime.as_ref(), model_id, vector_id).await;
        return Err(format!(
            "steering register dispatch returned unexpected vector id {}; expected {}",
            vector_id, vector.id
        ));
    }

    Ok(SteeringVectorIdIpc {
        vector_id: vector_id.to_string(),
        event_type: FR_EVT_LLM_INFER_STEER_REGISTER.to_string(),
    })
}

pub async fn steering_set_active(
    request: SteeringSetActiveRequestIpc,
    state: &ModelRuntimeState,
    store: &SteeringVectorStoreState,
) -> Result<SteeringSetActiveResultIpc, String> {
    let mut parsed_ids = Vec::with_capacity(request.vector_ids.len());
    for vector_id in &request.vector_ids {
        parsed_ids.push(parse_vector_id(vector_id)?);
    }
    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "set_active")?;

    // MT-097/100/102: when a SteeringVectorStore is attached (production), the
    // activation path is gated SERVER-SIDE, not just in the React UI:
    //  - MT-097: every vector must be review-Approved (`ensure_activatable`),
    //    so a `Pending`/`Denied` vector cannot be activated.
    //  - MT-100/102: activating a refusal-disabling (ablation) vector additionally
    //    requires the explicit operator acknowledgement, so a non-UI IPC caller
    //    cannot silently disable safety refusal.
    if let Some(store) = store.store() {
        store
            .ensure_activatable(&parsed_ids)
            .map_err(|error| format!("steering set_active blocked by review gate: {error}"))?;
        let mut requires_refusal_ack = false;
        for id in &parsed_ids {
            if store
                .is_refusal_ablation(*id)
                .map_err(|error| format!("steering set_active refusal check failed: {error}"))?
            {
                requires_refusal_ack = true;
                break;
            }
        }
        if requires_refusal_ack && !request.disables_refusal_acknowledged {
            return Err(
                "steering set_active blocked: activating a refusal-disabling vector requires \
                 explicit operator acknowledgement (disablesRefusalAcknowledged=true)"
                    .to_string(),
            );
        }
    }

    activation_steering::set_active_steering_vectors(
        runtime.as_ref(),
        model_id,
        parsed_ids.clone(),
    )
    .await
    .map_err(|error| format!("steering set_active dispatch failed: {error}"))?;

    Ok(SteeringSetActiveResultIpc {
        active_ids: parsed_ids.into_iter().map(|id| id.to_string()).collect(),
        event_type: FR_EVT_LLM_INFER_STEER_ACTIVE.to_string(),
    })
}

/// MT-097 operator review approval (`Pending -> Approved`). Activation
/// (`steering_set_active`) rejects any vector that has not been approved here,
/// which is what makes the persisted `ReviewStatus` load-bearing on the
/// production path. Requires an attached `SteeringVectorStore`.
pub async fn steering_approve(
    request: SteeringApproveRequestIpc,
    store: &SteeringVectorStoreState,
) -> Result<SteeringMutationResultIpc, String> {
    let vector_id = parse_vector_id(&request.vector_id)?;
    let approver = OperatorId::try_new(request.approver.trim())
        .map_err(|error| format!("approver operator id invalid: {error}"))?;
    let store = store
        .store()
        .ok_or_else(|| "steering approve requires an attached SteeringVectorStore".to_string())?;
    store
        .approve(vector_id, &approver)
        .map_err(|error| format!("steering approve failed: {error}"))?;
    Ok(SteeringMutationResultIpc {
        event_type: FR_EVT_LLM_INFER_STEER_APPROVE.to_string(),
    })
}

pub async fn steering_unregister(
    request: SteeringUnregisterRequestIpc,
    state: &ModelRuntimeState,
) -> Result<SteeringMutationResultIpc, String> {
    let vector_id = parse_vector_id(&request.vector_id)?;
    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "unregister")?;

    activation_steering::unregister(runtime.as_ref(), model_id, vector_id)
        .await
        .map_err(|error| format!("steering unregister dispatch failed: {error}"))?;

    Ok(SteeringMutationResultIpc {
        event_type: FR_EVT_LLM_INFER_STEER_APPLY.to_string(),
    })
}

pub async fn steering_list_vectors(
    request: SteeringListVectorsRequestIpc,
    state: &ModelRuntimeState,
) -> Result<Vec<SteeringVectorMetaIpc>, String> {
    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "list_vectors")?;

    let metas = activation_steering::list_vectors(runtime.as_ref(), model_id)
        .map_err(|error| format!("steering list_vectors dispatch failed: {error}"))?;

    Ok(metas
        .into_iter()
        .map(|meta| SteeringVectorMetaIpc {
            vector_id: meta.id.to_string(),
            name: meta.name,
            layer: meta.layer.as_u32(),
            hook_point: hook_point_to_string(meta.hook_point),
            intensity: meta.intensity,
            description: meta.description,
        })
        .collect())
}

/// Hard ceiling on AB-compare generation length. The UI contrast is a quick
/// side-by-side preview, not a full generation surface, so we bound the work
/// even if the caller asks for more.
const STEERING_AB_MAX_TOKENS_CEILING: u32 = 256;
/// Default AB-compare generation length when the request omits `max_tokens`.
const STEERING_AB_DEFAULT_MAX_TOKENS: u32 = 64;

/// MT-098 AB-compare body. For each prompt, runs the live runtime's REAL
/// `generate` twice:
///   - inactive side: `steering_overrides = inactive_vector_ids` (usually empty
///     → the unsteered baseline / BEFORE).
///   - active side: `steering_overrides = active_vector_ids` (the proposed
///     steering vectors applied → AFTER).
///
/// Both passes go through exactly the same live `dyn ModelRuntime` adapter that
/// every other inference-lab command uses (the production `CandleRuntime` in the
/// app binary), via the per-request `steering_overrides` seam the candle hooks
/// layer reads (`snapshot_vectors_for_request`). Nothing here fakes a
/// completion: the streamed `GeneratedToken`s are concatenated verbatim.
///
/// Fails closed with the typed `capture_not_available` prefix when the model is
/// not capability-gated + loaded + has a live runtime attached, identically to
/// the other steering commands, so the UI surfaces the reason verbatim.
pub async fn steering_generate_ab(
    request: SteeringGenerateAbRequestIpc,
    state: &ModelRuntimeState,
) -> Result<SteeringGenerateAbResultIpc, String> {
    if request.prompts.is_empty() {
        return Err("activation steering AB-compare requires at least one prompt".to_string());
    }
    if request
        .prompts
        .iter()
        .any(|prompt| prompt.trim().is_empty())
    {
        return Err("activation steering AB-compare prompts must not be blank".to_string());
    }
    if request.active_vector_ids.is_empty() {
        return Err(
            "activation steering AB-compare requires at least one active vector id".to_string(),
        );
    }

    let active_ids = parse_vector_ids(&request.active_vector_ids)?;
    let inactive_ids = parse_vector_ids(&request.inactive_vector_ids)?;

    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "generate_ab")?;

    let max_tokens = request
        .max_tokens
        .unwrap_or(STEERING_AB_DEFAULT_MAX_TOKENS)
        .clamp(1, STEERING_AB_MAX_TOKENS_CEILING);

    let mut comparisons = Vec::with_capacity(request.prompts.len());
    for prompt in &request.prompts {
        // BEFORE / baseline: steering vectors inactive.
        let inactive_completion = generate_completion(
            runtime.as_ref(),
            model_id,
            prompt,
            &inactive_ids,
            max_tokens,
        )
        .await?;
        // AFTER / steered: the proposed steering vectors active.
        let active_completion =
            generate_completion(runtime.as_ref(), model_id, prompt, &active_ids, max_tokens)
                .await?;
        comparisons.push(SteeringAbComparisonIpc {
            prompt: prompt.clone(),
            inactive_completion,
            active_completion,
        });
    }

    Ok(SteeringGenerateAbResultIpc {
        comparisons,
        active_vector_ids: active_ids.into_iter().map(|id| id.to_string()).collect(),
        inactive_vector_ids: inactive_ids.into_iter().map(|id| id.to_string()).collect(),
        event_type: FR_EVT_LLM_INFER_STEER_AB_COMPARE.to_string(),
    })
}

/// Run the live runtime's REAL `generate` once and concatenate the streamed
/// `GeneratedToken` text. `steering_overrides` is the per-request set of
/// steering vectors to apply for this single pass (empty = unsteered).
async fn generate_completion(
    runtime: &dyn ModelRuntime,
    model_id: ModelId,
    prompt: &str,
    steering_overrides: &[SteeringVectorId],
    max_tokens: u32,
) -> Result<String, String> {
    let request = GenerateRequest {
        id: model_id,
        prompt: GenPrompt::new(prompt),
        sampling: SamplingParams::default(),
        lora_overrides: Vec::new(),
        steering_overrides: steering_overrides.to_vec(),
        kv_prefix_handle: None,
        cancel: CancellationToken::new(),
        max_tokens,
        stop_sequences: Vec::new(),
        speculative_mode: None,
        structured_decoding: None,
    };

    let mut stream = runtime.generate(request);
    let mut text = String::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(token) => {
                text.push_str(&token.text);
                if token.finish_reason.is_some() {
                    break;
                }
            }
            Err(error) => {
                return Err(capture_not_available_message(&error.to_string()));
            }
        }
    }
    Ok(text)
}

fn parse_vector_ids(values: &[String]) -> Result<Vec<SteeringVectorId>, String> {
    let mut ids = Vec::with_capacity(values.len());
    for value in values {
        ids.push(parse_vector_id(value)?);
    }
    Ok(ids)
}

fn preflight_capability_and_loaded(
    model_id: &str,
    state: &ModelRuntimeState,
) -> Result<ModelId, String> {
    let model_id = parse_model_id(model_id)?;
    state.activation_steering_command_binding(model_id)?;
    Ok(model_id)
}

fn require_live_runtime(
    model_id: ModelId,
    state: &ModelRuntimeState,
    operation: &str,
) -> Result<Arc<dyn ModelRuntime>, String> {
    state.live_runtime(model_id)?.ok_or_else(|| {
        format!(
            "{STEERING_CAPTURE_NOT_AVAILABLE_PREFIX}: \
             {operation} requires a live ModelRuntime adapter attached for model {model_id}; \
             the adapter is not yet bound to this model in this app session"
        )
    })
}

fn capture_not_available_message(reason: &str) -> String {
    format!("{STEERING_CAPTURE_NOT_AVAILABLE_PREFIX}: {reason}")
}

fn hook_point_to_string(hook_point: HookPoint) -> String {
    match hook_point {
        HookPoint::ResidStream => "resid_stream".to_string(),
        HookPoint::MlpOut => "mlp_out".to_string(),
        HookPoint::AttnOut => "attn_out".to_string(),
    }
}

fn build_steering_vector(
    request: &SteeringRegisterVectorRequestIpc,
) -> Result<SteeringVector, String> {
    let values = SteeringVectorValues::try_new(request.values.clone(), request.intensity)
        .map_err(|error| error.to_string())?;
    let provenance = build_provenance(&request.provenance)?;
    SteeringVector::try_new(
        Some(SteeringVectorId::from(Uuid::now_v7())),
        request.name.clone(),
        LayerIndex::new(request.layer),
        HookPoint::ResidStream,
        values,
        request.description.clone(),
        Some(provenance),
    )
    .map_err(|error| error.to_string())
}

fn build_provenance(provenance: &SteeringProvenanceIpc) -> Result<SteeringProvenance, String> {
    match provenance.technique.trim() {
        "manual" => Ok(SteeringProvenance::Manual {
            author: provenance
                .author
                .clone()
                .unwrap_or_default()
                .trim()
                .to_string(),
            notes: provenance.notes.clone().unwrap_or_default(),
        }),
        "repe" => Ok(SteeringProvenance::Contrastive {
            positive_prompts: provenance.positive_prompts.clone(),
            negative_prompts: provenance.negative_prompts.clone(),
            technique: ContrastiveTechnique::RepE,
        }),
        "caa" => Ok(SteeringProvenance::Contrastive {
            positive_prompts: provenance.positive_prompts.clone(),
            negative_prompts: provenance.negative_prompts.clone(),
            technique: ContrastiveTechnique::CAA,
        }),
        "refusal_vector" => Ok(SteeringProvenance::Contrastive {
            positive_prompts: provenance.positive_prompts.clone(),
            negative_prompts: provenance.negative_prompts.clone(),
            technique: ContrastiveTechnique::RefusalVector,
        }),
        other => Err(format!(
            "unsupported steering provenance technique: {other}"
        )),
    }
}

fn validate_prompts_and_layers(prompts: &[String], layers: &[u32]) -> Result<(), String> {
    if prompts.is_empty() {
        return Err("activation steering capture requires at least one prompt".to_string());
    }
    if prompts.iter().any(|prompt| prompt.trim().is_empty()) {
        return Err("activation steering capture prompts must not be blank".to_string());
    }
    if layers.is_empty() {
        return Err("activation steering capture requires at least one layer".to_string());
    }
    for layer in layers {
        let _ = LayerIndex::new(*layer);
    }
    Ok(())
}

fn validate_register_request(request: &SteeringRegisterVectorRequestIpc) -> Result<(), String> {
    if request.name.trim().is_empty() {
        return Err("steering vector name must not be empty".to_string());
    }
    if request.description.trim().is_empty() {
        return Err("steering vector description must not be empty".to_string());
    }
    if request.hook_point.trim() != "resid_stream" {
        return Err(format!(
            "activation steering command supports hookPoint=resid_stream, got {}",
            request.hook_point
        ));
    }
    SteeringVectorValues::try_new(request.values.clone(), request.intensity)
        .map_err(|error| error.to_string())?;
    match request.provenance.technique.trim() {
        "manual" => {
            if request
                .provenance
                .author
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                return Err("manual steering provenance author is required".to_string());
            }
        }
        "repe" | "caa" | "refusal_vector" => {
            if request.provenance.positive_prompts.is_empty() {
                return Err(
                    "contrastive steering provenance positivePrompts must be non-empty".to_string(),
                );
            }
            if request.provenance.negative_prompts.is_empty() {
                return Err(
                    "contrastive steering provenance negativePrompts must be non-empty".to_string(),
                );
            }
        }
        other => {
            return Err(format!(
                "unsupported steering provenance technique: {other}"
            ));
        }
    }
    Ok(())
}

fn parse_vector_id(value: &str) -> Result<SteeringVectorId, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("steering vector id must not be empty".to_string());
    }
    let uuid =
        Uuid::parse_str(trimmed).map_err(|error| format!("invalid steering vector id: {error}"))?;
    if uuid.get_version_num() != 7 {
        return Err(format!("steering vector id must be UUID v7: {trimmed}"));
    }
    Ok(SteeringVectorId::from(uuid))
}

/// Public accessor: lets `SteeringHookHandle` consumers expose the underlying
/// handle id when needed for instrumentation. Currently unused but kept so
/// the production wiring layer can reach into the handle without exposing
/// internals from this module.
#[allow(dead_code)]
fn steering_handle_id(handle: &SteeringHookHandle) -> String {
    handle.as_str().to_string()
}
