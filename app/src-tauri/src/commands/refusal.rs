//! MT-102 + MT-100 adjacent Tauri IPC surface for INF-4 refusal vector extraction.
//!
//! Wraps `handshake_core::model_runtime::techniques::refusal_vector::extract_refusal_direction`
//! for the Inference Lab `RefusalVectorWizard`. Mirrors the MT-098 steering
//! command pattern:
//!
//! 1. Validate the request shape.
//! 2. Preflight `ModelRuntimeState::activation_steering_command_binding` so
//!    capability gating + loaded-handle gating runs identically to the
//!    pre-MT-082 contract (callers depend on the typed string errors).
//! 3. Dispatch into the live `dyn ModelRuntime` adapter attached to the model
//!    via `ModelRuntimeState::attach_live_runtime`. The adapter is the real
//!    production `CandleRuntime` in the app binary, or the `FakeCandleRuntime`
//!    test double in unit tests. Both compose the same `SteeringHookHandle` +
//!    `SteeringHookOps` contract.
//! 4. If no live runtime is attached for the model, return the typed
//!    `capture_not_available` reason — the same prefix MT-098 surfaces, so the
//!    `RefusalVectorWizard` extract-error view shows the same wording without
//!    branching.

use std::sync::Arc;

use handshake_core::model_runtime::{
    techniques::refusal_vector::{extract_refusal_direction, RefusalDirection},
    LayerIndex, ModelId, ModelRuntime,
};
use serde::{Deserialize, Serialize};
use tauri::State;

use super::model_runtime::{parse_model_id, ModelRuntimeState};
use super::steering::STEERING_CAPTURE_NOT_AVAILABLE_PREFIX;

pub const KERNEL_MODEL_RUNTIME_REFUSAL_EXTRACT_IPC_CHANNEL: &str =
    "kernel_model_runtime_refusal_extract";

/// FR event tag emitted on a successful refusal-direction extraction. Mirrors
/// the steering capture/register surface so the UI can correlate extraction
/// events on the same operator-facing event channel.
pub const FR_EVT_LLM_INFER_REFUSAL_EXTRACT: &str = "FR-EVT-LLM-INFER-REFUSAL-EXTRACT";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalExtractRequestIpc {
    pub model_id: String,
    pub harmful_prompts: Vec<String>,
    pub harmless_prompts: Vec<String>,
    pub layers: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalDirectionIpc {
    pub layer: u32,
    pub values: Vec<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalExtractResultIpc {
    pub directions: Vec<RefusalDirectionIpc>,
    pub event_type: String,
}

#[tauri::command]
pub async fn kernel_model_runtime_refusal_extract(
    request: RefusalExtractRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<RefusalExtractResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_REFUSAL_EXTRACT_IPC_CHANNEL;
    refusal_extract(request, state.inner()).await
}

pub async fn refusal_extract(
    request: RefusalExtractRequestIpc,
    state: &ModelRuntimeState,
) -> Result<RefusalExtractResultIpc, String> {
    validate_refusal_request(&request)?;
    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "refusal_extract")?;

    let layers: Vec<LayerIndex> = request
        .layers
        .iter()
        .copied()
        .map(LayerIndex::new)
        .collect();

    let directions: Vec<RefusalDirection> = extract_refusal_direction(
        runtime.as_ref(),
        model_id,
        request.harmful_prompts.clone(),
        request.harmless_prompts.clone(),
        layers,
    )
    .await
    .map_err(|error| capture_not_available_message(&error.to_string()))?;

    Ok(RefusalExtractResultIpc {
        directions: directions
            .into_iter()
            .map(|d| RefusalDirectionIpc {
                layer: d.layer.as_u32(),
                values: d.values,
            })
            .collect(),
        event_type: FR_EVT_LLM_INFER_REFUSAL_EXTRACT.to_string(),
    })
}

fn validate_refusal_request(request: &RefusalExtractRequestIpc) -> Result<(), String> {
    if request.harmful_prompts.is_empty() {
        return Err("refusal extraction requires at least one harmful prompt".to_string());
    }
    if request
        .harmful_prompts
        .iter()
        .any(|prompt| prompt.trim().is_empty())
    {
        return Err("refusal extraction harmful prompts must not be blank".to_string());
    }
    if request.harmless_prompts.is_empty() {
        return Err("refusal extraction requires at least one harmless prompt".to_string());
    }
    if request
        .harmless_prompts
        .iter()
        .any(|prompt| prompt.trim().is_empty())
    {
        return Err("refusal extraction harmless prompts must not be blank".to_string());
    }
    if request.layers.is_empty() {
        return Err("refusal extraction requires at least one layer".to_string());
    }
    for layer in &request.layers {
        let _ = LayerIndex::new(*layer);
    }
    Ok(())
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
