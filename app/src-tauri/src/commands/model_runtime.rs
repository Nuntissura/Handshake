use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, RwLock},
};

use chrono::Utc;
use handshake_core::model_runtime::{
    candle::{load_local_candle_model, LoadedCandleModel},
    BaseModelTag, KvQuantSupport, ModelCapabilities, ModelId, ModelRegistration, ModelRegistry,
    ModelRuntime, OperatorId, ProviderKind, RuntimeBinding,
};
use serde::{Deserialize, Serialize};
use tauri::State;
use uuid::Uuid;

pub const KERNEL_MODEL_RUNTIME_LOAD_IPC_CHANNEL: &str = "kernel_model_runtime_load";
pub const KERNEL_MODEL_RUNTIME_UNLOAD_IPC_CHANNEL: &str = "kernel_model_runtime_unload";
pub const FR_EVT_LLM_MODEL_LOAD: &str = "FR-EVT-LLM-MODEL-LOAD";
pub const FR_EVT_LLM_MODEL_UNLOAD: &str = "FR-EVT-LLM-MODEL-UNLOAD";

pub const KERNEL_MODEL_RUNTIME_CAPABILITIES_IPC_CHANNEL: &str = "kernel_model_runtime_capabilities";
pub const KERNEL_MODEL_RUNTIME_LIST_LOADED_IPC_CHANNEL: &str = "kernel_model_runtime_list_loaded";
pub const FR_EVT_LLM_INFER_CAPS_LOOKUP: &str = "FR-EVT-LLM-INFER-CAPS-LOOKUP";

/// MT-068: Model runtime IPC state. Holds:
/// - `registry`: declared metadata (model_id -> ModelRegistration) for capability
///   lookup and loaded-projection queries.
/// - `live_runtimes`: model_id -> `Arc<dyn ModelRuntime>` so MT-068 capability
///   queries dispatch into the production adapter (CandleRuntime for steering
///   models) and MT-096 steering commands dispatch into the adapter's live
///   `steering_hooks(model_id)` SteeringHookOps. Tests compose real
///   CandleRuntime-shaped fakes through this same path.
///
/// ## Multiple concurrent instances (MT-204)
///
/// Both maps are keyed by `ModelId`, so this state already holds MANY concurrent
/// loaded models cleanly — each `kernel_model_runtime_load` mints a fresh
/// `ModelId` and attaches its own owning `Arc<dyn ModelRuntime>`; loads and
/// unloads of different models are fully independent. This is the single-load
/// IPC surface. The orchestrated SWARM multi-instance authority is the managed
/// `SwarmRuntimeState` / `SwarmCoordinator` (see `commands::swarm_runtime`),
/// whose `ModelInstanceId = (model_id, instance)` registry lets the SAME
/// artifact run as several concurrent instances. The two coexist without
/// contention: the coordinator owns its sessions' runtimes inside its own
/// registry + teardown closures and never reaches into `live_runtimes`.
#[derive(Default)]
pub struct ModelRuntimeState {
    registry: RwLock<ModelRegistry>,
    live_runtimes: RwLock<HashMap<ModelId, Arc<dyn ModelRuntime>>>,
}

impl std::fmt::Debug for ModelRuntimeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelRuntimeState")
            .field("registry", &"<ModelRegistry>")
            .field(
                "live_runtimes",
                &"<HashMap<ModelId, Arc<dyn ModelRuntime>>>",
            )
            .finish()
    }
}

impl ModelRuntimeState {

    /// Attach a live `ModelRuntime` adapter for `model_id`. After this call,
    /// MT-068 capability queries and MT-096 steering dispatches will go through
    /// the adapter's real implementation. Returns the previous binding if any.
    ///
    /// Called by the model load flow when a CandleRuntime adapter completes
    /// `load()` and exposes activation hooks per MT-082. Tests attach a fake
    /// adapter shaped like CandleRuntime via the same path. The production
    /// caller is `kernel_model_runtime_load` (MT-202).
    pub fn attach_live_runtime(
        &self,
        model_id: ModelId,
        runtime: Arc<dyn ModelRuntime>,
    ) -> Result<Option<Arc<dyn ModelRuntime>>, String> {
        let mut guard = self
            .live_runtimes
            .write()
            .map_err(|_| "live runtime registry lock poisoned".to_string())?;
        Ok(guard.insert(model_id, runtime))
    }

    /// Detach a live runtime adapter. Returns the removed runtime if any.
    /// Called by the model unload flow (`kernel_model_runtime_unload`, MT-202).
    /// Dropping the returned `Arc` frees the per-model `CandleRuntime` and its
    /// loaded weights — detaching the sole owning `Arc` IS the unload.
    pub fn detach_live_runtime(
        &self,
        model_id: ModelId,
    ) -> Result<Option<Arc<dyn ModelRuntime>>, String> {
        let mut guard = self
            .live_runtimes
            .write()
            .map_err(|_| "live runtime registry lock poisoned".to_string())?;
        Ok(guard.remove(&model_id))
    }

    /// Production: register a freshly-loaded model and mark it loaded under a
    /// single write lock. Used by `kernel_model_runtime_load` (MT-202) after
    /// `CandleRuntime::load()` returns the runtime-minted `ModelId`. This is the
    /// non-test sibling of `register_for_tests` + `mark_loaded_for_tests`.
    pub fn register_loaded(&self, registration: ModelRegistration) -> Result<(), String> {
        let model_id = registration.model_id;
        let mut registry = self
            .registry
            .write()
            .map_err(|_| "model runtime registry lock poisoned".to_string())?;
        registry
            .register(registration)
            .map_err(|error| error.to_string())?;
        registry
            .mark_loaded(model_id)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Production: remove a model's registration after its live runtime has been
    /// detached. Used by `kernel_model_runtime_unload` (MT-202).
    pub fn unregister(&self, model_id: ModelId) -> Result<(), String> {
        let mut registry = self
            .registry
            .write()
            .map_err(|_| "model runtime registry lock poisoned".to_string())?;
        registry
            .unregister(model_id)
            .map_err(|error| error.to_string())
    }

    /// Resolve the live `ModelRuntime` for `model_id` if one is attached.
    pub fn live_runtime(&self, model_id: ModelId) -> Result<Option<Arc<dyn ModelRuntime>>, String> {
        let guard = self
            .live_runtimes
            .read()
            .map_err(|_| "live runtime registry lock poisoned".to_string())?;
        Ok(guard.get(&model_id).cloned())
    }

    pub(crate) fn activation_steering_command_binding(
        &self,
        model_id: ModelId,
    ) -> Result<RuntimeBinding, String> {
        let registry = self
            .registry
            .read()
            .map_err(|_| "model runtime registry lock poisoned".to_string())?;
        let registration = registry
            .lookup(model_id)
            .ok_or_else(|| format!("model runtime registration not found: {model_id}"))?;
        if !registration
            .declared_capabilities
            .supports_activation_steering
        {
            return Err(format!(
                "capability activation_steering is not supported by adapter {}",
                registration.runtime_binding.adapter_id()
            ));
        }
        if !registry.is_loaded(model_id) {
            return Err(format!(
                "activation_steering requires a loaded model runtime handle: {model_id}"
            ));
        }
        Ok(registration.runtime_binding)
    }

    pub(crate) fn lora_command_binding(&self, model_id: ModelId) -> Result<RuntimeBinding, String> {
        let registry = self
            .registry
            .read()
            .map_err(|_| "model runtime registry lock poisoned".to_string())?;
        let registration = registry
            .lookup(model_id)
            .ok_or_else(|| format!("model runtime registration not found: {model_id}"))?;
        if !registration.declared_capabilities.supports_lora {
            return Err(format!(
                "capability lora_stack is not supported by adapter {}",
                registration.runtime_binding.adapter_id()
            ));
        }
        if !registry.is_loaded(model_id) {
            return Err(format!(
                "lora_stack requires a loaded model runtime handle: {model_id}"
            ));
        }
        Ok(registration.runtime_binding)
    }

    /// MT-093 KV cache technique surface preflight. `quantization_required`
    /// gates the `set_quantization` channel on declared
    /// `supports_kv_quantization`; mutating prefix ops gate on declared
    /// `supports_kv_prefix_cache`; the read-only `occupancy` op accepts
    /// either capability and rejects only when both are absent.
    pub(crate) fn kv_cache_command_binding(
        &self,
        model_id: ModelId,
        gate: KvCacheCommandGate,
    ) -> Result<RuntimeBinding, String> {
        use handshake_core::model_runtime::KvQuantSupport;

        let registry = self
            .registry
            .read()
            .map_err(|_| "model runtime registry lock poisoned".to_string())?;
        let registration = registry
            .lookup(model_id)
            .ok_or_else(|| format!("model runtime registration not found: {model_id}"))?;
        let capabilities = &registration.declared_capabilities;
        match gate {
            KvCacheCommandGate::Quantization => {
                if capabilities.supports_kv_quantization == KvQuantSupport::None {
                    return Err(format!(
                        "capability kv_cache_quantization is not supported by adapter {}",
                        registration.runtime_binding.adapter_id()
                    ));
                }
            }
            KvCacheCommandGate::PrefixCache => {
                if !capabilities.supports_kv_prefix_cache {
                    return Err(format!(
                        "capability kv_cache_prefix is not supported by adapter {}",
                        registration.runtime_binding.adapter_id()
                    ));
                }
            }
            KvCacheCommandGate::Telemetry => {
                if !capabilities.supports_kv_prefix_cache
                    && capabilities.supports_kv_quantization == KvQuantSupport::None
                {
                    return Err(format!(
                        "capability kv_cache is not supported by adapter {}",
                        registration.runtime_binding.adapter_id()
                    ));
                }
            }
        }
        if !registry.is_loaded(model_id) {
            return Err(format!(
                "kv_cache requires a loaded model runtime handle: {model_id}"
            ));
        }
        Ok(registration.runtime_binding)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KvCacheCommandGate {
    Quantization,
    PrefixCache,
    Telemetry,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilitiesIpc {
    pub supports_lora: bool,
    pub supports_kv_prefix_cache: bool,
    pub supports_kv_quantization: KvQuantSupport,
    pub supports_activation_steering: bool,
    pub supports_subquadratic: bool,
    pub supports_speculative_draft: bool,
    pub supports_eagle3: bool,
}

impl From<ModelCapabilities> for ModelCapabilitiesIpc {
    fn from(value: ModelCapabilities) -> Self {
        Self {
            supports_lora: value.supports_lora,
            supports_kv_prefix_cache: value.supports_kv_prefix_cache,
            supports_kv_quantization: value.supports_kv_quantization,
            supports_activation_steering: value.supports_activation_steering,
            supports_subquadratic: value.supports_subquadratic,
            supports_speculative_draft: value.supports_speculative_draft,
            supports_eagle3: value.supports_eagle3,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRuntimePerfStatsIpc {
    pub tokens_per_second: Option<f64>,
    pub context_tokens: Option<u64>,
    pub last_latency_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedModelRuntimeIpc {
    pub model_id: String,
    pub runtime_binding: RuntimeBinding,
    pub artifact_path: String,
    pub sha256: String,
    pub perf_stats: ModelRuntimePerfStatsIpc,
}

#[tauri::command]
pub async fn kernel_model_runtime_capabilities(
    model_id: String,
    state: State<'_, ModelRuntimeState>,
) -> Result<ModelCapabilitiesIpc, String> {
    let _ = KERNEL_MODEL_RUNTIME_CAPABILITIES_IPC_CHANNEL;
    model_runtime_capabilities(&model_id, state.inner()).map_err(|error| {
        eprintln!("{FR_EVT_LLM_INFER_CAPS_LOOKUP}: {error}");
        error
    })
}

#[tauri::command]
pub async fn kernel_model_runtime_list_loaded(
    state: State<'_, ModelRuntimeState>,
) -> Result<Vec<LoadedModelRuntimeIpc>, String> {
    let _ = KERNEL_MODEL_RUNTIME_LIST_LOADED_IPC_CHANNEL;
    model_runtime_list_loaded(state.inner())
}

/// MT-202 production model-load request. The caller supplies the artifact path
/// and its expected sha256 (the integrity gate — `CandleRuntime::load` verifies
/// the file hash against this value and fails loud on mismatch).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelLoadRequest {
    pub artifact_path: String,
    pub sha256_expected: String,
    pub base_model_tag: String,
    pub registered_by: String,
}

/// MT-202 THE-ONE-THING: the production model-load flow.
///
/// Constructs a REAL `CandleRuntime` (not a fake), loads the local model
/// artifact, then registers + marks-loaded + `attach_live_runtime` under the
/// runtime-minted `ModelId`. This is the first non-test caller of
/// `attach_live_runtime`, and it is what lights up `preflight_capability_and_loaded`
/// (registry capability + is_loaded) and `require_live_runtime` (live adapter)
/// for every inference-lab IPC command (steering / refusal / CAA / LoRA / KV),
/// which otherwise fail-closed with the typed `capture_not_available` prefix.
///
/// One `CandleRuntime` owns one loaded model; the runtime is moved into the
/// `Arc<dyn ModelRuntime>` stored in `live_runtimes`. Unload detaches and drops
/// that sole `Arc`, freeing the weights.
#[tauri::command]
pub async fn kernel_model_runtime_load(
    request: ModelLoadRequest,
    state: State<'_, ModelRuntimeState>,
) -> Result<String, String> {
    let _ = KERNEL_MODEL_RUNTIME_LOAD_IPC_CHANNEL;
    model_runtime_load(request, state.inner()).await
}

/// Inner load logic (testable with `&ModelRuntimeState`). See
/// `kernel_model_runtime_load` for the full contract.
pub async fn model_runtime_load(
    request: ModelLoadRequest,
    state: &ModelRuntimeState,
) -> Result<String, String> {
    let artifact_path = PathBuf::from(request.artifact_path.trim());
    if artifact_path.as_os_str().is_empty() {
        return Err("artifact_path must not be empty".to_string());
    }
    let base_model_tag = request.base_model_tag.trim();
    if base_model_tag.is_empty() {
        return Err("base_model_tag must not be empty".to_string());
    }
    let registered_by =
        OperatorId::try_new(request.registered_by.trim()).map_err(|error| error.to_string())?;
    let sha256 = decode_sha256_hex(&request.sha256_expected)?;

    // Reuse the shared, proven candle-load path (the same helper the swarm
    // production factory uses) so the single-load IPC and the swarm never drift.
    // It builds the permissive base LoadSpec, constructs a real CandleRuntime,
    // verifies the artifact sha256 + loads, and reads back the real capabilities.
    let LoadedCandleModel {
        runtime,
        model_id,
        capabilities,
    } = load_local_candle_model(
        artifact_path.clone(),
        request.sha256_expected.trim().to_string(),
    )
    .await
    .map_err(|error| {
        eprintln!("{FR_EVT_LLM_MODEL_LOAD}: load failed: {error}");
        error.to_string()
    })?;

    let registration = ModelRegistration {
        model_id,
        artifact_path,
        sha256,
        runtime_binding: RuntimeBinding::Candle,
        declared_capabilities: capabilities,
        base_model_tag: BaseModelTag::new(base_model_tag),
        registered_at_utc: Utc::now(),
        registered_by,
        provider: ProviderKind::Local,
    };
    state.register_loaded(registration)?;
    state.attach_live_runtime(model_id, Arc::new(runtime))?;

    eprintln!("{FR_EVT_LLM_MODEL_LOAD}: model_id={model_id} binding=candle");
    Ok(model_id.to_string())
}

/// MT-202 production model-unload flow. Detaches and drops the live runtime
/// (freeing the model weights) and removes the registration. A subsequent
/// inference-lab command on this `model_id` then fails its loaded/live gates.
#[tauri::command]
pub async fn kernel_model_runtime_unload(
    model_id: String,
    state: State<'_, ModelRuntimeState>,
) -> Result<(), String> {
    let _ = KERNEL_MODEL_RUNTIME_UNLOAD_IPC_CHANNEL;
    model_runtime_unload(&model_id, state.inner()).await
}

/// Inner unload logic (testable with `&ModelRuntimeState`). See
/// `kernel_model_runtime_unload` for the full contract.
pub async fn model_runtime_unload(model_id: &str, state: &ModelRuntimeState) -> Result<(), String> {
    let parsed = parse_model_id(model_id)?;
    // Detaching the sole owning Arc frees the CandleRuntime + loaded weights.
    let detached = state.detach_live_runtime(parsed)?;
    let unregistered = state.unregister(parsed);
    drop(detached);
    // If neither a live runtime nor a registration existed, surface the typed
    // "not registered" error from unregister; otherwise the unload succeeded.
    unregistered?;
    eprintln!("{FR_EVT_LLM_MODEL_UNLOAD}: model_id={parsed}");
    Ok(())
}

fn decode_sha256_hex(value: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(value.trim())
        .map_err(|error| format!("sha256_expected is not valid hex: {error}"))?;
    bytes
        .try_into()
        .map_err(|_| "sha256_expected must be exactly 32 bytes (64 hex chars)".to_string())
}

/// MT-068 capability introspection IPC body.
///
/// Production path: when a live `ModelRuntime` adapter is attached for the
/// model_id, dispatch into the adapter's `capabilities(model_id)` and surface
/// real per-loaded-model capabilities. Otherwise fall back to the
/// declared capabilities recorded in the metadata registry — which is the
/// real registration data, not a placeholder.
///
/// If the model is not in the registry at all, this returns a typed
/// "registration not found" error so callers can distinguish "no such model"
/// from "live runtime not yet attached".
pub fn model_runtime_capabilities(
    model_id: &str,
    state: &ModelRuntimeState,
) -> Result<ModelCapabilitiesIpc, String> {
    let model_id = parse_model_id(model_id)?;

    // Live runtime dispatch wins when present: real adapter answers the call.
    if let Some(runtime) = state.live_runtime(model_id)? {
        return match runtime.capabilities(model_id) {
            Ok(caps) => Ok(caps.clone().into()),
            Err(error) => Err(format!(
                "live capability lookup failed via adapter {}: {error}",
                runtime.adapter_name()
            )),
        };
    }

    // Fallback path: real declared capabilities from the metadata registry.
    let registry = state
        .registry
        .read()
        .map_err(|_| "model runtime registry lock poisoned".to_string())?;
    let registration = registry
        .lookup(model_id)
        .ok_or_else(|| format!("model runtime registration not found: {model_id}"))?;

    Ok(registration.declared_capabilities.clone().into())
}

pub fn model_runtime_list_loaded(
    state: &ModelRuntimeState,
) -> Result<Vec<LoadedModelRuntimeIpc>, String> {
    let registry = state
        .registry
        .read()
        .map_err(|_| "model runtime registry lock poisoned".to_string())?;

    Ok(registry
        .list()
        .into_iter()
        .filter(|registration| registry.is_loaded(registration.model_id))
        .map(loaded_model_from_registration)
        .collect())
}

pub(crate) fn parse_model_id(value: &str) -> Result<ModelId, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("model_id must not be empty".to_string());
    }
    let uuid = Uuid::parse_str(trimmed).map_err(|error| format!("invalid model_id: {error}"))?;
    let model_id = ModelId::from(uuid);
    if model_id.as_uuid().get_version_num() != 7 {
        return Err(format!("model_id must be UUID v7: {trimmed}"));
    }
    Ok(model_id)
}

fn loaded_model_from_registration(registration: &ModelRegistration) -> LoadedModelRuntimeIpc {
    LoadedModelRuntimeIpc {
        model_id: registration.model_id.to_string(),
        runtime_binding: registration.runtime_binding,
        artifact_path: registration.artifact_path.to_string_lossy().to_string(),
        sha256: hex::encode(registration.sha256),
        perf_stats: ModelRuntimePerfStatsIpc::default(),
    }
}
