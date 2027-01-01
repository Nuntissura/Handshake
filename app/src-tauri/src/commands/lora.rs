use std::{path::PathBuf, sync::Arc};

use handshake_core::distillation::candidate_registry::CandidateRegistry;
use handshake_core::model_runtime::{
    techniques::lora_hotswap, BaseModelTag, LicenseTag, LoraDescriptor, LoraId, LoraStackEntry,
    LoraStackSnapshot, LoraStackSnapshotEntry, LoraStrength, ModelId, ModelRuntime,
};
use serde::{Deserialize, Serialize};
use tauri::State;
use uuid::Uuid;

use super::model_runtime::{parse_model_id, ModelRuntimeState};

pub const KERNEL_MODEL_RUNTIME_LORA_MOUNT_IPC_CHANNEL: &str = "kernel_model_runtime_lora_mount";
pub const KERNEL_MODEL_RUNTIME_LORA_UNMOUNT_IPC_CHANNEL: &str = "kernel_model_runtime_lora_unmount";
pub const KERNEL_MODEL_RUNTIME_LORA_SWAP_IPC_CHANNEL: &str = "kernel_model_runtime_lora_swap";
pub const KERNEL_MODEL_RUNTIME_LORA_LIST_IPC_CHANNEL: &str = "kernel_model_runtime_lora_list";
pub const LORA_NOT_AVAILABLE_PREFIX: &str = "lora_not_available";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraDescriptorIpc {
    pub lora_id: String,
    pub artifact_path: String,
    pub sha256: String,
    pub rank: u32,
    pub target_modules: Vec<String>,
    pub base_model_compat: String,
    pub license_tag: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraStackItemIpc {
    pub descriptor: LoraDescriptorIpc,
    pub strength: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraExecPolicyIpc {
    #[serde(default)]
    pub lora_stack: Vec<LoraStackItemIpc>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraCommandSettingsIpc {
    #[serde(default)]
    pub exec_policy: Option<LoraExecPolicyIpc>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraMountRequestIpc {
    pub model_id: String,
    pub descriptor: LoraDescriptorIpc,
    pub strength: f32,
    /// Operator per-session opt-in to mount an unpromoted (Pending)
    /// distillation candidate for experimental work
    /// (`settings.exec_policy.allow_unpromoted_distill`). Defaults to
    /// `false`: the mount-side PromotionGate (MT-123) refuses Pending /
    /// Rejected candidates unless the operator explicitly opts in.
    /// Non-candidate (externally-provided) LoRAs are unaffected.
    #[serde(default)]
    pub allow_unpromoted_distill: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraUnmountRequestIpc {
    pub model_id: String,
    pub lora_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraSwapRequestIpc {
    pub model_id: String,
    #[serde(default)]
    pub stack: Vec<LoraStackItemIpc>,
    #[serde(default)]
    pub settings: Option<LoraCommandSettingsIpc>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraListRequestIpc {
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraStackEntryIpc {
    pub lora_id: String,
    pub strength: f32,
    pub mounted_at_utc: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraStackSnapshotEntryIpc {
    pub descriptor: LoraDescriptorIpc,
    pub strength: f32,
    pub mounted_at_utc: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraMutationResultIpc {
    pub model_id: String,
    pub event_type: String,
    pub active_stack: Vec<LoraStackEntryIpc>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraSwapResultIpc {
    pub model_id: String,
    pub event_type: String,
    pub previous_stack: Vec<LoraStackSnapshotEntryIpc>,
    pub active_stack: Vec<LoraStackEntryIpc>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoraListResultIpc {
    pub model_id: String,
    pub active_stack: Vec<LoraStackEntryIpc>,
}

#[tauri::command]
pub async fn kernel_model_runtime_lora_mount(
    request: LoraMountRequestIpc,
    state: State<'_, ModelRuntimeState>,
    candidate_state: State<'_, super::distillation::DistillationCandidateState>,
) -> Result<LoraMutationResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_LORA_MOUNT_IPC_CHANNEL;
    lora_mount(request, state.inner(), candidate_state.registry()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_lora_unmount(
    request: LoraUnmountRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<LoraMutationResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_LORA_UNMOUNT_IPC_CHANNEL;
    lora_unmount(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_lora_swap(
    request: LoraSwapRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<LoraSwapResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_LORA_SWAP_IPC_CHANNEL;
    lora_swap(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_lora_list(
    request: LoraListRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<LoraListResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_LORA_LIST_IPC_CHANNEL;
    lora_list(request, state.inner()).await
}

pub async fn lora_mount(
    request: LoraMountRequestIpc,
    state: &ModelRuntimeState,
    candidate_registry: &CandidateRegistry,
) -> Result<LoraMutationResultIpc, String> {
    let model_id = preflight_lora_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state)?;
    let descriptor = descriptor_from_ipc(request.descriptor)?;
    let strength = LoraStrength::try_new(request.strength).map_err(|error| error.to_string())?;
    // MT-123 mount-side PromotionGate: an unpromoted (Pending/Rejected)
    // distilled candidate is refused before it reaches the live stack unless
    // the operator explicitly opted in via allow_unpromoted_distill.
    // Externally-provided LoRAs pass through untouched.
    let receipt = lora_hotswap::mount_gated(
        runtime.as_ref(),
        model_id,
        descriptor,
        strength,
        candidate_registry,
        request.allow_unpromoted_distill,
    )
    .await
    .map_err(|error| format!("lora mount dispatch failed: {error}"))?;
    Ok(LoraMutationResultIpc {
        model_id: receipt.model_id.to_string(),
        event_type: receipt.event_type,
        active_stack: active_stack_to_ipc(receipt.active_stack),
    })
}

pub async fn lora_unmount(
    request: LoraUnmountRequestIpc,
    state: &ModelRuntimeState,
) -> Result<LoraMutationResultIpc, String> {
    let model_id = preflight_lora_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state)?;
    let lora_id = parse_lora_id(&request.lora_id)?;
    let receipt = lora_hotswap::unmount(runtime.as_ref(), model_id, lora_id)
        .await
        .map_err(|error| format!("lora unmount dispatch failed: {error}"))?;
    Ok(LoraMutationResultIpc {
        model_id: receipt.model_id.to_string(),
        event_type: receipt.event_type,
        active_stack: active_stack_to_ipc(receipt.active_stack),
    })
}

pub async fn lora_swap(
    request: LoraSwapRequestIpc,
    state: &ModelRuntimeState,
) -> Result<LoraSwapResultIpc, String> {
    let model_id = preflight_lora_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state)?;
    let stack_items = effective_stack_items(request);
    let new_stack = stack_items
        .into_iter()
        .map(stack_item_from_ipc)
        .collect::<Result<Vec<_>, _>>()?;
    let receipt = lora_hotswap::swap(runtime.as_ref(), model_id, new_stack)
        .await
        .map_err(|error| format!("lora swap dispatch failed: {error}"))?;
    Ok(LoraSwapResultIpc {
        model_id: receipt.model_id.to_string(),
        event_type: receipt.event_type,
        previous_stack: snapshot_to_ipc(receipt.previous_stack),
        active_stack: active_stack_to_ipc(receipt.active_stack),
    })
}

pub async fn lora_list(
    request: LoraListRequestIpc,
    state: &ModelRuntimeState,
) -> Result<LoraListResultIpc, String> {
    let model_id = preflight_lora_capability_and_loaded(&request.model_id, state)?;
    let runtime = require_live_runtime(model_id, state)?;
    let receipt = lora_hotswap::list(runtime.as_ref(), model_id)
        .map_err(|error| format!("lora list dispatch failed: {error}"))?;
    Ok(LoraListResultIpc {
        model_id: receipt.model_id.to_string(),
        active_stack: active_stack_to_ipc(receipt.active_stack),
    })
}

fn preflight_lora_capability_and_loaded(
    model_id: &str,
    state: &ModelRuntimeState,
) -> Result<ModelId, String> {
    let model_id = parse_model_id(model_id)?;
    state.lora_command_binding(model_id)?;
    Ok(model_id)
}

fn require_live_runtime(
    model_id: ModelId,
    state: &ModelRuntimeState,
) -> Result<Arc<dyn ModelRuntime>, String> {
    state.live_runtime(model_id)?.ok_or_else(|| {
        format!(
            "{LORA_NOT_AVAILABLE_PREFIX}: LoRA hot-swap requires a live ModelRuntime adapter attached for model {model_id}; the adapter is not yet bound to this model in this app session"
        )
    })
}

fn effective_stack_items(request: LoraSwapRequestIpc) -> Vec<LoraStackItemIpc> {
    request
        .settings
        .and_then(|settings| settings.exec_policy)
        .map(|policy| policy.lora_stack)
        .filter(|stack| !stack.is_empty())
        .unwrap_or(request.stack)
}

fn stack_item_from_ipc(item: LoraStackItemIpc) -> Result<(LoraDescriptor, LoraStrength), String> {
    Ok((
        descriptor_from_ipc(item.descriptor)?,
        LoraStrength::try_new(item.strength).map_err(|error| error.to_string())?,
    ))
}

fn descriptor_from_ipc(value: LoraDescriptorIpc) -> Result<LoraDescriptor, String> {
    Ok(LoraDescriptor {
        id: parse_lora_id(&value.lora_id)?,
        artifact_path: PathBuf::from(non_empty(value.artifact_path, "artifact_path")?),
        sha256: parse_sha256(&value.sha256)?,
        rank: value.rank,
        target_modules: non_empty_vec(value.target_modules, "target_modules")?,
        base_model_compat: BaseModelTag::try_new(value.base_model_compat)
            .map_err(|error| error.to_string())?,
        license_tag: LicenseTag::try_new(value.license_tag).map_err(|error| error.to_string())?,
    })
}

fn descriptor_to_ipc(value: LoraDescriptor) -> LoraDescriptorIpc {
    LoraDescriptorIpc {
        lora_id: value.id.to_string(),
        artifact_path: value.artifact_path.to_string_lossy().to_string(),
        sha256: hex::encode(value.sha256),
        rank: value.rank,
        target_modules: value.target_modules,
        base_model_compat: value.base_model_compat.as_str().to_string(),
        license_tag: value.license_tag.as_str().to_string(),
    }
}

fn parse_lora_id(value: &str) -> Result<LoraId, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("lora_id must not be empty".to_string());
    }
    let uuid = Uuid::parse_str(trimmed).map_err(|error| format!("invalid lora_id: {error}"))?;
    LoraId::try_from_uuid(uuid).map_err(|error| error.to_string())
}

fn parse_sha256(value: &str) -> Result<[u8; 32], String> {
    let trimmed = value.trim();
    let bytes = hex::decode(trimmed).map_err(|error| format!("invalid sha256 hex: {error}"))?;
    bytes
        .try_into()
        .map_err(|bytes: Vec<u8>| format!("sha256 must decode to 32 bytes, got {}", bytes.len()))
}

fn non_empty(value: String, field: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    Ok(trimmed.to_string())
}

fn non_empty_vec(values: Vec<String>, field: &str) -> Result<Vec<String>, String> {
    let normalized = values
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if normalized.is_empty() {
        return Err(format!("{field} must contain at least one value"));
    }
    Ok(normalized)
}

fn active_stack_to_ipc(entries: Vec<LoraStackEntry>) -> Vec<LoraStackEntryIpc> {
    entries
        .into_iter()
        .map(|entry| LoraStackEntryIpc {
            lora_id: entry.id.to_string(),
            strength: entry.strength.value(),
            mounted_at_utc: entry.mounted_at_utc.to_rfc3339(),
        })
        .collect()
}

fn snapshot_to_ipc(snapshot: LoraStackSnapshot) -> Vec<LoraStackSnapshotEntryIpc> {
    snapshot
        .entries
        .into_iter()
        .map(snapshot_entry_to_ipc)
        .collect()
}

fn snapshot_entry_to_ipc(entry: LoraStackSnapshotEntry) -> LoraStackSnapshotEntryIpc {
    LoraStackSnapshotEntryIpc {
        descriptor: descriptor_to_ipc(entry.descriptor),
        strength: entry.strength.value(),
        mounted_at_utc: entry.mounted_at_utc.to_rfc3339(),
    }
}
