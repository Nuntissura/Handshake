//! MT-093 — INF-2 KV cache Tauri IPC bridge.
//!
//! Wraps `handshake_core::model_runtime::techniques::kv_cache_technique::*`
//! with camelCase DTOs and the Work Profile knob bridge
//! `settings.execPolicy.kvCache.quantization`. Mirrors `commands::lora`
//! structurally: every command preflights through
//! `ModelRuntimeState::kv_cache_command_binding`, then requires a live
//! `Arc<dyn ModelRuntime>` and dispatches the technique surface.

use std::sync::Arc;

use handshake_core::model_runtime::{
    techniques::kv_cache_technique, KvCacheStats, KvPrefixHandle, KvQuantSupport, ModelId,
    ModelRuntime,
};
use serde::{Deserialize, Serialize};
use tauri::State;
use uuid::Uuid;

use super::model_runtime::{parse_model_id, KvCacheCommandGate, ModelRuntimeState};

pub const KERNEL_MODEL_RUNTIME_KV_SET_QUANTIZATION_IPC_CHANNEL: &str =
    "kernel_model_runtime_kv_set_quantization";
pub const KERNEL_MODEL_RUNTIME_KV_PREFIX_COMMIT_IPC_CHANNEL: &str =
    "kernel_model_runtime_kv_prefix_commit";
pub const KERNEL_MODEL_RUNTIME_KV_PREFIX_RESTORE_IPC_CHANNEL: &str =
    "kernel_model_runtime_kv_prefix_restore";
pub const KERNEL_MODEL_RUNTIME_KV_EVICT_ALL_IPC_CHANNEL: &str = "kernel_model_runtime_kv_evict_all";
pub const KERNEL_MODEL_RUNTIME_KV_OCCUPANCY_IPC_CHANNEL: &str = "kernel_model_runtime_kv_occupancy";
pub const KV_NOT_AVAILABLE_PREFIX: &str = "kv_not_available";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvCacheStatsIpc {
    pub bytes_used: u64,
    pub bytes_capacity: u64,
    pub prefix_cache_entries: u32,
    pub prefix_cache_hit_count: u64,
    pub prefix_cache_miss_count: u64,
    pub quant_level_current: KvQuantSupport,
}

impl From<KvCacheStats> for KvCacheStatsIpc {
    fn from(stats: KvCacheStats) -> Self {
        Self {
            bytes_used: stats.bytes_used,
            bytes_capacity: stats.bytes_capacity,
            prefix_cache_entries: stats.prefix_cache_entries,
            prefix_cache_hit_count: stats.prefix_cache_hit_count,
            prefix_cache_miss_count: stats.prefix_cache_miss_count,
            quant_level_current: stats.quant_level_current,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvPrefixHandleIpc {
    pub prefix_id: String,
    pub content_hash_hex: String,
    pub token_count: u32,
}

impl From<KvPrefixHandle> for KvPrefixHandleIpc {
    fn from(handle: KvPrefixHandle) -> Self {
        Self {
            prefix_id: handle.prefix_id().to_string(),
            content_hash_hex: hex::encode(handle.content_hash()),
            token_count: handle.token_count(),
        }
    }
}

impl KvPrefixHandleIpc {
    pub fn try_into_handle(self) -> Result<KvPrefixHandle, String> {
        let prefix_id = Uuid::parse_str(self.prefix_id.trim())
            .map_err(|error| format!("invalid prefix_id: {error}"))?;
        let bytes = hex::decode(self.content_hash_hex.trim())
            .map_err(|error| format!("invalid content_hash_hex: {error}"))?;
        let content_hash: [u8; 32] = bytes.try_into().map_err(|bytes: Vec<u8>| {
            format!("content_hash must decode to 32 bytes, got {}", bytes.len())
        })?;
        KvPrefixHandle::from_parts(prefix_id, content_hash, self.token_count)
            .map_err(|error| error.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvCacheExecPolicyIpc {
    pub quantization: Option<KvQuantSupport>,
    pub prefix_cache_ttl_seconds: Option<u64>,
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvCacheCommandSettingsIpc {
    #[serde(default)]
    pub exec_policy: Option<KvCacheExecPolicyIpc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvSetQuantizationRequestIpc {
    pub model_id: String,
    pub level: Option<KvQuantSupport>,
    #[serde(default)]
    pub settings: Option<KvCacheCommandSettingsIpc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvSetQuantizationResultIpc {
    pub model_id: String,
    pub event_type: String,
    pub previous_quantization: KvQuantSupport,
    pub current_quantization: KvQuantSupport,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvPrefixCommitRequestIpc {
    pub model_id: String,
    pub prefix_tokens: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvPrefixCommitResultIpc {
    pub model_id: String,
    pub event_type: String,
    pub prefix_handle: KvPrefixHandleIpc,
    pub occupancy: KvCacheStatsIpc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvPrefixRestoreRequestIpc {
    pub model_id: String,
    pub prefix_handle: KvPrefixHandleIpc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvPrefixRestoreResultIpc {
    pub model_id: String,
    pub event_type: String,
    pub prefix_handle: KvPrefixHandleIpc,
    pub occupancy: KvCacheStatsIpc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvEvictAllRequestIpc {
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvEvictAllResultIpc {
    pub model_id: String,
    pub event_type: String,
    pub previous_occupancy: KvCacheStatsIpc,
    pub current_occupancy: KvCacheStatsIpc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvOccupancyRequestIpc {
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvOccupancyResultIpc {
    pub model_id: String,
    pub occupancy: KvCacheStatsIpc,
}

#[tauri::command]
pub async fn kernel_model_runtime_kv_set_quantization(
    request: KvSetQuantizationRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<KvSetQuantizationResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_KV_SET_QUANTIZATION_IPC_CHANNEL;
    kv_set_quantization(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_kv_prefix_commit(
    request: KvPrefixCommitRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<KvPrefixCommitResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_KV_PREFIX_COMMIT_IPC_CHANNEL;
    kv_prefix_commit(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_kv_prefix_restore(
    request: KvPrefixRestoreRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<KvPrefixRestoreResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_KV_PREFIX_RESTORE_IPC_CHANNEL;
    kv_prefix_restore(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_kv_evict_all(
    request: KvEvictAllRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<KvEvictAllResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_KV_EVICT_ALL_IPC_CHANNEL;
    kv_evict_all(request, state.inner()).await
}

#[tauri::command]
pub async fn kernel_model_runtime_kv_occupancy(
    request: KvOccupancyRequestIpc,
    state: State<'_, ModelRuntimeState>,
) -> Result<KvOccupancyResultIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_KV_OCCUPANCY_IPC_CHANNEL;
    kv_occupancy(request, state.inner()).await
}

pub async fn kv_set_quantization(
    request: KvSetQuantizationRequestIpc,
    state: &ModelRuntimeState,
) -> Result<KvSetQuantizationResultIpc, String> {
    let model_id =
        preflight_kv_capability(&request.model_id, state, KvCacheCommandGate::Quantization)?;
    let runtime = require_live_runtime(model_id, state)?;
    let level = effective_quantization(&request).ok_or_else(|| {
        "set_quantization requires either request.level or settings.execPolicy.kvCache.quantization"
            .to_string()
    })?;
    let receipt = kv_cache_technique::set_quantization(runtime.as_ref(), model_id, level)
        .map_err(|error| format!("kv set_quantization dispatch failed: {error}"))?;
    Ok(KvSetQuantizationResultIpc {
        model_id: receipt.model_id.to_string(),
        event_type: receipt.event_type,
        previous_quantization: receipt.previous_quantization,
        current_quantization: receipt.current_quantization,
    })
}

pub async fn kv_prefix_commit(
    request: KvPrefixCommitRequestIpc,
    state: &ModelRuntimeState,
) -> Result<KvPrefixCommitResultIpc, String> {
    let model_id =
        preflight_kv_capability(&request.model_id, state, KvCacheCommandGate::PrefixCache)?;
    let runtime = require_live_runtime(model_id, state)?;
    let receipt =
        kv_cache_technique::prefix_commit(runtime.as_ref(), model_id, &request.prefix_tokens)
            .map_err(|error| format!("kv prefix_commit dispatch failed: {error}"))?;
    Ok(KvPrefixCommitResultIpc {
        model_id: receipt.model_id.to_string(),
        event_type: receipt.event_type,
        prefix_handle: receipt.prefix_handle.into(),
        occupancy: receipt.occupancy.into(),
    })
}

pub async fn kv_prefix_restore(
    request: KvPrefixRestoreRequestIpc,
    state: &ModelRuntimeState,
) -> Result<KvPrefixRestoreResultIpc, String> {
    let model_id =
        preflight_kv_capability(&request.model_id, state, KvCacheCommandGate::PrefixCache)?;
    let runtime = require_live_runtime(model_id, state)?;
    let handle = request.prefix_handle.try_into_handle()?;
    let receipt = kv_cache_technique::prefix_restore(runtime.as_ref(), model_id, &handle)
        .map_err(|error| format!("kv prefix_restore dispatch failed: {error}"))?;
    Ok(KvPrefixRestoreResultIpc {
        model_id: receipt.model_id.to_string(),
        event_type: receipt.event_type,
        prefix_handle: receipt.prefix_handle.into(),
        occupancy: receipt.occupancy.into(),
    })
}

pub async fn kv_evict_all(
    request: KvEvictAllRequestIpc,
    state: &ModelRuntimeState,
) -> Result<KvEvictAllResultIpc, String> {
    let model_id =
        preflight_kv_capability(&request.model_id, state, KvCacheCommandGate::PrefixCache)?;
    let runtime = require_live_runtime(model_id, state)?;
    let receipt = kv_cache_technique::evict_all(runtime.as_ref(), model_id)
        .map_err(|error| format!("kv evict_all dispatch failed: {error}"))?;
    Ok(KvEvictAllResultIpc {
        model_id: receipt.model_id.to_string(),
        event_type: receipt.event_type,
        previous_occupancy: receipt.previous_occupancy.into(),
        current_occupancy: receipt.current_occupancy.into(),
    })
}

pub async fn kv_occupancy(
    request: KvOccupancyRequestIpc,
    state: &ModelRuntimeState,
) -> Result<KvOccupancyResultIpc, String> {
    let model_id =
        preflight_kv_capability(&request.model_id, state, KvCacheCommandGate::Telemetry)?;
    let runtime = require_live_runtime(model_id, state)?;
    let receipt = kv_cache_technique::occupancy(runtime.as_ref(), model_id)
        .map_err(|error| format!("kv occupancy dispatch failed: {error}"))?;
    Ok(KvOccupancyResultIpc {
        model_id: receipt.model_id.to_string(),
        occupancy: receipt.occupancy.into(),
    })
}

fn preflight_kv_capability(
    model_id: &str,
    state: &ModelRuntimeState,
    gate: KvCacheCommandGate,
) -> Result<ModelId, String> {
    let model_id = parse_model_id(model_id)?;
    state.kv_cache_command_binding(model_id, gate)?;
    Ok(model_id)
}

fn require_live_runtime(
    model_id: ModelId,
    state: &ModelRuntimeState,
) -> Result<Arc<dyn ModelRuntime>, String> {
    state.live_runtime(model_id)?.ok_or_else(|| {
        format!(
            "{KV_NOT_AVAILABLE_PREFIX}: KV cache technique requires a live ModelRuntime adapter attached for model {model_id}; the adapter is not yet bound to this model in this app session"
        )
    })
}

fn effective_quantization(request: &KvSetQuantizationRequestIpc) -> Option<KvQuantSupport> {
    // Work Profile precedence: settings.execPolicy.kvCache.quantization
    // wins when present so the operator's saved policy outranks an
    // ad-hoc request value. Falls back to request.level otherwise.
    if let Some(settings) = request.settings.as_ref() {
        if let Some(policy) = settings.exec_policy.as_ref() {
            if let Some(level) = policy.quantization {
                return Some(level);
            }
        }
    }
    request.level
}
