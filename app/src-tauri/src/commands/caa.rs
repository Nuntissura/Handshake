//! MT-105 + MT-103 adjacent Tauri IPC surface for INF-5 CAA extraction.
//!
//! Wraps `handshake_core::model_runtime::techniques::caa::extract_caa_vector`
//! and `register_steering_vector` for the Inference Lab `CaaWizard`. Mirrors
//! the MT-098 / MT-102 dispatch pattern:
//!
//! 1. Validate the request shape.
//! 2. Preflight `ModelRuntimeState::activation_steering_command_binding` so
//!    capability gating + loaded-handle gating runs identically to the
//!    pre-MT-082 contract.
//! 3. Dispatch into the live `dyn ModelRuntime` adapter attached to the model.
//!    The adapter is `CandleRuntime` in the app binary or `FakeCandleRuntime`
//!    in unit tests; both compose the same `SteeringHookHandle` +
//!    `SteeringHookOps` contract.
//! 4. Extract the CAA vector AND register it through the shared steering
//!    hook ops so the resulting vector is available to `set_active` and
//!    `list_vectors` exactly like a manually-authored steering vector.
//! 5. If no live runtime is attached, return the typed
//!    `capture_not_available` prefix the wizard already surfaces.

use std::sync::Arc;

use handshake_core::model_runtime::{
    techniques::{
        activation_steering::register_steering_vector,
        caa::{extract_caa_vector, CaaPromptPair},
    },
    LayerIndex, ModelId, ModelRuntime,
};
use serde::{Deserialize, Serialize};
use tauri::State;

use super::model_runtime::{parse_model_id, ModelRuntimeState};
use super::steering::STEERING_CAPTURE_NOT_AVAILABLE_PREFIX;

pub const KERNEL_MODEL_RUNTIME_CAA_EXTRACT_IPC_CHANNEL: &str = "kernel_model_runtime_caa_extract";

/// FR event tag emitted on a successful CAA vector extract + register. Mirrors
/// the steering register surface so the UI can correlate CAA extract events
/// on the same event channel.
pub const FR_EVT_LLM_INFER_CAA_EXTRACT: &str = "FR-EVT-LLM-INFER-CAA-EXTRACT";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaaPromptPairIpc {
    pub context: String,
    pub positive: String,
    pub negative: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaaExtractRequestIpc {
    pub model_id: String,
    pub name: String,
    pub description: String,
    pub pairs: Vec<CaaPromptPairIpc>,
    pub layer: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaaExtractResultIpc {
    pub vector_id: String,
    pub values: Vec<f32>,
    pub layer: u32,
    pub event_type: String,
}

#[tauri::command]
pub async fn kernel_model_runtime_caa_extract(
    request: CaaExtractRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<CaaExtractResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_CAA_EXTRACT_IPC_CHANNEL;
    caa_extract(request, state.inner()).await
}

pub async fn caa_extract(
    request: CaaExtractRequestIpc,
    state: &ModelRuntimeState,
) -> Result<CaaExtractResultIpc, String> {
    validate_caa_request(&request)?;
    let model_id = preflight_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state, "caa_extract")?;
    let layer = LayerIndex::new(request.layer);

    // CAA semantics per Rimsky 2024: the kernel-side helper treats the
    // operator-authored prompts as full prefixes-up-to-and-including the
    // completion token. The kernel CaaPromptPair only carries positive +
    // negative; the IPC `context` field is supplied by operators as a UI
    // affordance and is concatenated by joining context + positive /
    // context + negative below so the kernel sees full prompts.
    let pairs: Vec<CaaPromptPair> = request
        .pairs
        .iter()
        .map(|pair| {
            let positive = compose_prompt(&pair.context, &pair.positive);
            let negative = compose_prompt(&pair.context, &pair.negative);
            CaaPromptPair { positive, negative }
        })
        .collect();

    let vector = extract_caa_vector(
        runtime.as_ref(),
        model_id,
        pairs,
        layer,
        request.name.clone(),
        request.description.clone(),
    )
    .await
    .map_err(|error| capture_not_available_message(&error.to_string()))?;

    let values_clone = vector.values.values().to_vec();

    let vector_id = register_steering_vector(runtime.as_ref(), model_id, vector)
        .await
        .map_err(|error| format!("CAA register dispatch failed: {error}"))?;

    Ok(CaaExtractResultIpc {
        vector_id: vector_id.to_string(),
        values: values_clone,
        layer: request.layer,
        event_type: FR_EVT_LLM_INFER_CAA_EXTRACT.to_string(),
    })
}

/// If the operator supplied a non-empty context, concatenate it as a prefix.
/// Otherwise pass the completion through unchanged. Trimming the joiner keeps
/// existing newline / punctuation choices in either field intact (no
/// sanitisation per GLOBAL-PRODUCTION-005..009).
fn compose_prompt(context: &str, completion: &str) -> String {
    if context.is_empty() {
        completion.to_string()
    } else {
        format!("{context}{completion}")
    }
}

fn validate_caa_request(request: &CaaExtractRequestIpc) -> Result<(), String> {
    if request.name.trim().is_empty() {
        return Err("CAA extraction requires a non-empty vector name".to_string());
    }
    if request.description.trim().is_empty() {
        return Err("CAA extraction requires a non-empty description".to_string());
    }
    if request.pairs.is_empty() {
        return Err("CAA extraction requires at least one prompt pair".to_string());
    }
    for (idx, pair) in request.pairs.iter().enumerate() {
        if pair.positive.trim().is_empty() {
            return Err(format!(
                "CAA extraction pair {idx} positive completion must not be blank"
            ));
        }
        if pair.negative.trim().is_empty() {
            return Err(format!(
                "CAA extraction pair {idx} negative completion must not be blank"
            ));
        }
    }
    let _ = LayerIndex::new(request.layer);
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
