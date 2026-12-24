#![cfg(feature = "candle-runtime-engine")]

use std::{fs, path::Path};

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::llama::{Config, LlamaConfig, LlamaEosToks};
use serde_json::Value;

use super::{
    hooks::CandleSteeringHooks,
    instrumented_llama::{InstrumentedLlama, InstrumentedLlamaCache},
    lora_impl::CandleLoraStack,
    state_vector::SSMStateSnapshot,
};
use crate::model_runtime::{LoraId, LoraStackHandle, ModelId, ModelRuntimeError, SteeringVectorId};

pub trait TransformerModel: Send {
    fn context_capacity_tokens(&self) -> Option<u32> { None }

    fn forward(
        &mut self,
        input_ids: &Tensor,
        hooks: &CandleSteeringHooks,
        steering_overrides: &[SteeringVectorId],
        lora_overrides: &[LoraId],
    ) -> Result<Tensor, ModelRuntimeError>;

    /// Teacher-forcing forward returning logits for EVERY position, shape
    /// `[batch, seq, vocab]` (F32). This is what `score()` needs to read the
    /// next-token log-probability at each position. The default impl reports
    /// capability-not-supported so a backend that genuinely cannot expose
    /// per-position logits fails honestly instead of faking a score.
    fn forward_full_logits(
        &mut self,
        _input_ids: &Tensor,
        _hooks: &CandleSteeringHooks,
        _steering_overrides: &[SteeringVectorId],
        _lora_overrides: &[LoraId],
    ) -> Result<Tensor, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "per_position_teacher_forcing_logits".to_string(),
            adapter: "candle_transformer_model".to_string(),
        })
    }

    /// Forward returning the post-final-norm hidden states for every position,
    /// shape `[batch, seq, hidden]` (F32) — the representation `embed()` pools
    /// over. Default impl is capability-not-supported for backends that do not
    /// cleanly expose a hidden state.
    fn forward_hidden_states(
        &mut self,
        _input_ids: &Tensor,
        _hooks: &CandleSteeringHooks,
        _steering_overrides: &[SteeringVectorId],
        _lora_overrides: &[LoraId],
    ) -> Result<Tensor, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "per_position_hidden_states".to_string(),
            adapter: "candle_transformer_model".to_string(),
        })
    }

    fn n_layers(&self) -> u32;

    fn hidden_dim(&self) -> u32;

    fn vocab_size(&self) -> u32;

    fn eos_token_ids(&self) -> &[u32];

    fn device(&self) -> Device;

    fn reset_generation_state(&mut self) -> Result<(), ModelRuntimeError>;

    fn lora_stack(&self) -> LoraStackHandle {
        LoraStackHandle::new("candle_transformer_unbound_lora_stack")
    }

    fn validate_lora_overrides(&self, _ids: &[LoraId]) -> Result<(), ModelRuntimeError> {
        Ok(())
    }

    /// CRIT-1 / MT-088 — serialize SSM-style mutable inference state to a
    /// portable [`SSMStateSnapshot`]. Non-SSM models (Llama, etc.) leave
    /// the default impl in place and report capability-not-supported so
    /// `StateVectorHandle::prefix_commit` never silently treats an empty
    /// payload as success.
    fn extract_ssm_snapshot(&self) -> Result<SSMStateSnapshot, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "ssm_state_snapshot_extract".to_string(),
            adapter: "non_ssm_transformer_model".to_string(),
        })
    }

    /// CRIT-1 / MT-088 — write a previously-extracted snapshot back into
    /// the model's mutable inference state. Mirror semantics of
    /// `extract_ssm_snapshot`.
    fn restore_ssm_snapshot(
        &mut self,
        _snapshot: &SSMStateSnapshot,
    ) -> Result<(), ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "ssm_state_snapshot_restore".to_string(),
            adapter: "non_ssm_transformer_model".to_string(),
        })
    }
}

pub struct CandleLlamaModel {
    model: InstrumentedLlama,
    cache: InstrumentedLlamaCache,
    config: Config,
    eos_token_ids: Vec<u32>,
    index_pos: usize,
    dtype: DType,
    device: Device,
    lora_stack: CandleLoraStack,
}

impl CandleLlamaModel {
    pub fn load_safetensors(
        artifact_path: &Path,
        device: &Device,
    ) -> Result<Self, ModelRuntimeError> {
        Self::load_safetensors_for_model(ModelId::new_v7(), artifact_path, device)
    }

    pub fn load_safetensors_for_model(
        model_id: ModelId,
        artifact_path: &Path,
        device: &Device,
    ) -> Result<Self, ModelRuntimeError> {
        let config_path = config_json_path_for_artifact(artifact_path);
        let config_json = fs::read_to_string(&config_path).map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to read Candle Llama config {}: {error}",
                config_path.display()
            ))
        })?;
        let llama_config = serde_json::from_str::<LlamaConfig>(&config_json).map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to parse Candle Llama config {}: {error}",
                config_path.display()
            ))
        })?;
        let eos_token_ids = eos_token_ids(&llama_config);
        let config = llama_config.into_config(false);
        let dtype = DType::F32;
        let vb = unsafe {
            VarBuilder::from_mmaped_safetensors(&[artifact_path], dtype, device).map_err(
                |error| {
                    ModelRuntimeError::LoadError(format!(
                        "failed to mmap Candle safetensors {}: {error}",
                        artifact_path.display()
                    ))
                },
            )?
        };
        Self::from_varbuilder_with_dtype(model_id, config, eos_token_ids, vb, dtype, device)
    }

    pub fn from_varbuilder(
        config: Config,
        vb: VarBuilder,
        device: &Device,
    ) -> Result<Self, ModelRuntimeError> {
        Self::from_varbuilder_for_model(ModelId::new_v7(), config, vb, device)
    }

    pub fn from_varbuilder_for_model(
        model_id: ModelId,
        config: Config,
        vb: VarBuilder,
        device: &Device,
    ) -> Result<Self, ModelRuntimeError> {
        Self::from_varbuilder_with_dtype(model_id, config, Vec::new(), vb, DType::F32, device)
    }

    pub(super) fn from_varbuilder_for_model_with_eos(
        model_id: ModelId,
        config: Config,
        eos_token_ids: Vec<u32>,
        vb: VarBuilder,
        device: &Device,
    ) -> Result<Self, ModelRuntimeError> {
        Self::from_varbuilder_with_dtype(model_id, config, eos_token_ids, vb, DType::F32, device)
    }

    fn from_varbuilder_with_dtype(
        model_id: ModelId,
        config: Config,
        eos_token_ids: Vec<u32>,
        vb: VarBuilder,
        dtype: DType,
        device: &Device,
    ) -> Result<Self, ModelRuntimeError> {
        let model = InstrumentedLlama::load(vb, &config)?;
        let cache = InstrumentedLlamaCache::new(true, dtype, &config, device)?;
        let lora_stack = CandleLoraStack::new_for_device(
            model_id,
            "candle-llama",
            CandleLoraStack::available_llama_targets(config.num_hidden_layers),
            device.clone(),
        );
        Ok(Self {
            model,
            cache,
            config,
            eos_token_ids,
            index_pos: 0,
            dtype,
            device: device.clone(),
            lora_stack,
        })
    }
}

impl TransformerModel for CandleLlamaModel {
    fn context_capacity_tokens(&self) -> Option<u32> {
        u32::try_from(self.config.max_position_embeddings).ok().filter(|limit| *limit > 0)
    }

    fn forward(
        &mut self,
        input_ids: &Tensor,
        hooks: &CandleSteeringHooks,
        steering_overrides: &[SteeringVectorId],
        lora_overrides: &[LoraId],
    ) -> Result<Tensor, ModelRuntimeError> {
        let seq_len = input_ids.dims().last().copied().ok_or_else(|| {
            ModelRuntimeError::GenerateError("empty Candle input tensor".to_string())
        })?;
        let logits = self.model.forward(
            input_ids,
            self.index_pos,
            &mut self.cache,
            hooks,
            steering_overrides,
            &self.lora_stack,
            lora_overrides,
        )?;
        self.index_pos = self.index_pos.saturating_add(seq_len);
        Ok(logits)
    }

    fn forward_full_logits(
        &mut self,
        input_ids: &Tensor,
        hooks: &CandleSteeringHooks,
        steering_overrides: &[SteeringVectorId],
        lora_overrides: &[LoraId],
    ) -> Result<Tensor, ModelRuntimeError> {
        // Teacher forcing is a single pass over the whole sequence from a clean
        // KV cache: reset, run from position 0 over all positions, then reset
        // again so the model is left in the same clean state a generate path
        // expects (no leftover index_pos / KV from the scoring pass).
        self.reset_generation_state()?;
        let result = self.model.forward_full_logits(
            input_ids,
            0,
            &mut self.cache,
            hooks,
            steering_overrides,
            &self.lora_stack,
            lora_overrides,
        );
        self.reset_generation_state()?;
        result
    }

    fn forward_hidden_states(
        &mut self,
        input_ids: &Tensor,
        hooks: &CandleSteeringHooks,
        steering_overrides: &[SteeringVectorId],
        lora_overrides: &[LoraId],
    ) -> Result<Tensor, ModelRuntimeError> {
        self.reset_generation_state()?;
        let result = self.model.forward_hidden_states(
            input_ids,
            0,
            &mut self.cache,
            hooks,
            steering_overrides,
            &self.lora_stack,
            lora_overrides,
        );
        self.reset_generation_state()?;
        result
    }

    fn n_layers(&self) -> u32 {
        self.config.num_hidden_layers as u32
    }

    fn hidden_dim(&self) -> u32 {
        self.config.hidden_size as u32
    }

    fn vocab_size(&self) -> u32 {
        self.config.vocab_size as u32
    }

    fn eos_token_ids(&self) -> &[u32] {
        &self.eos_token_ids
    }

    fn device(&self) -> Device {
        self.device.clone()
    }

    fn reset_generation_state(&mut self) -> Result<(), ModelRuntimeError> {
        self.cache = InstrumentedLlamaCache::new(true, self.dtype, &self.config, &self.device)?;
        self.index_pos = 0;
        Ok(())
    }

    fn lora_stack(&self) -> LoraStackHandle {
        self.lora_stack.handle()
    }

    fn validate_lora_overrides(&self, ids: &[LoraId]) -> Result<(), ModelRuntimeError> {
        self.lora_stack.ensure_overrides_mounted(ids)
    }
}

pub fn config_json_path_for_artifact(artifact_path: &Path) -> std::path::PathBuf {
    artifact_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("config.json")
}

fn eos_token_ids(config: &LlamaConfig) -> Vec<u32> {
    match &config.eos_token_id {
        Some(LlamaEosToks::Single(value)) => vec![*value],
        Some(LlamaEosToks::Multiple(values)) => values.clone(),
        None => Vec::new(),
    }
}

pub(super) fn decode_llama_config_value(
    value: &Value,
) -> Result<(Config, Vec<u32>), ModelRuntimeError> {
    let llama_config = serde_json::from_value::<LlamaConfig>(value.clone()).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to decode captured Candle Llama config: {error}"
        ))
    })?;
    let eos_token_ids = eos_token_ids(&llama_config);
    Ok((llama_config.into_config(false), eos_token_ids))
}

/// The pinned Candle model of one GGUF architecture.
enum GgufKernel {
    Qwen3(candle_transformers::models::quantized_qwen3::ModelWeights),
    Llama(candle_transformers::models::quantized_llama::ModelWeights),
}

/// Host adapter only. Quantized attention/MLP/cache math stays in pinned Candle.
pub(super) struct CandleQwen3GgufModel {
    model: GgufKernel,
    layers: u32,
    hidden: u32,
    vocab: u32,
    context: usize,
    eos: Vec<u32>,
    offset: usize,
    device: Device,
}

/// Candle's quantized Llama does not scale positions as a file of Llama 3.1 or later states and llama.cpp applies:
/// the same file would answer differently, without a word.
pub(crate) fn gguf_scales_positions(content: &candle_core::quantized::gguf_file::Content) -> bool {
    content.tensor_infos.contains_key("rope_freqs.weight")
        || matches!(content.metadata.get("llama.rope.scaling.type"),
            Some(candle_core::quantized::gguf_file::Value::String(kind)) if kind != "none")
}

/// Candle's quantized Llama takes the width of an attention head from the embedding; a file that states another
/// one loads and fails at its first answer.
pub(crate) fn gguf_llama_head_width_differs(content: &candle_core::quantized::gguf_file::Content) -> bool {
    let get = |key: &str| content.metadata.get(key).and_then(|value| value.to_u32().ok());
    let usual = get("llama.embedding_length")
        .zip(get("llama.attention.head_count"))
        .and_then(|(hidden, heads)| hidden.checked_div(heads));
    matches!((get("llama.attention.key_length"), usual), (Some(stated), Some(usual)) if stated != usual)
}

impl CandleQwen3GgufModel {
    pub(super) fn from_captured_gguf(
        content: candle_core::quantized::gguf_file::Content, bytes: &[u8],
        vocab: u32, eos: Vec<u32>, device: &Device,
    ) -> Result<Self, ModelRuntimeError> {
        let llama = matches!(content.metadata.get("general.architecture"),
            Some(candle_core::quantized::gguf_file::Value::String(name)) if name == "llama");
        if llama && gguf_scales_positions(&content) {
            return Err(ModelRuntimeError::LoadError(
                "Candle does not apply the position scaling of this GGUF file; llama.cpp does".into()));
        }
        if gguf_llama_head_width_differs(&content) {
            return Err(ModelRuntimeError::LoadError(
                "Candle reads only attention heads of the usual width; llama.cpp reads this GGUF file".into()));
        }
        let prefix = if llama { "llama" } else { "qwen3" };
        let get = |key: &str| -> Result<u32, ModelRuntimeError> {
            let key = format!("{prefix}.{key}");
            content.metadata.get(&key).ok_or_else(|| ModelRuntimeError::LoadError(format!("GGUF missing {key}")))?
                .to_u32().map_err(|e| ModelRuntimeError::LoadError(format!("GGUF {key}: {e}")))
        };
        let layers = get("block_count")?;
        let hidden = get("embedding_length")?;
        let mut context = get("context_length")? as usize;
        if llama {
            context = context.min(crate::model_runtime::built_in_profile::CANDLE_LLAMA_GGUF_CONTEXT as usize);
        }
        let heads = get("attention.head_count")?;
        let kv_heads = get("attention.head_count_kv")?;
        // A Llama file does not state the width of a head; it follows from the embedding.
        let key = if llama { hidden.checked_div(heads).unwrap_or(0) } else { get("attention.key_length")? };
        if layers == 0 || layers > 1024 || hidden == 0 || hidden > 65536 || context == 0 || context > 1_048_576
            || heads == 0 || kv_heads == 0 || heads % kv_heads != 0 || heads > 1024 || key == 0 || key > 1024 || key % 2 != 0 {
            return Err(ModelRuntimeError::LoadError("GGUF invalid architecture dimensions".into()));
        }
        if let Some(value) = content.metadata.get("qwen3.attention.value_length") {
            if value.to_u32().map_err(|e| ModelRuntimeError::LoadError(e.to_string()))? != key {
                return Err(ModelRuntimeError::LoadError("Qwen3 GGUF distinct key/value head dimensions unsupported".into()));
            }
        }
        if let Some(value) = content.metadata.get("general.dtype") {
            if !matches!(value, candle_core::quantized::gguf_file::Value::U32(0 | 1)) {
                return Err(ModelRuntimeError::LoadError("Qwen3 GGUF dtype metadata unsupported".into()));
            }
        }
        for name in ["attention.layer_norm_rms_epsilon", "rope.freq_base"] {
            let name = format!("{prefix}.{name}");
            let Some(value) = content.metadata.get(&name) else {
                // Candle has the usual base of Llama when a file names none.
                if llama && name.ends_with("freq_base") { continue; }
                return Err(ModelRuntimeError::LoadError(format!("GGUF missing {name}")));
            };
            let value = value.to_f32().map_err(|e| ModelRuntimeError::LoadError(e.to_string()))?;
            if !value.is_finite() || value <= 0.0 { return Err(ModelRuntimeError::LoadError(format!("GGUF invalid {name}"))); }
        }
        let embed = content.tensor_infos.get("token_embd.weight").ok_or_else(|| ModelRuntimeError::LoadError("Qwen3 GGUF missing embedding".into()))?;
        if embed.shape.dims() != [vocab as usize, hidden as usize] {
            return Err(ModelRuntimeError::LoadError("Qwen3 GGUF tokenizer/embedding dimensions differ".into()));
        }
        let mut reader = std::io::Cursor::new(bytes);
        let model = if llama {
            candle_transformers::models::quantized_llama::ModelWeights::from_gguf(content, &mut reader, device)
                .map(GgufKernel::Llama)
        } else {
            candle_transformers::models::quantized_qwen3::ModelWeights::from_gguf(content, &mut reader, device)
                .map(GgufKernel::Qwen3)
        }.map_err(|e| ModelRuntimeError::LoadError(format!("captured GGUF kernel load failed: {e}")))?;
        Ok(Self { model, layers, hidden, vocab, context, eos, offset: 0, device: device.clone() })
    }
}

impl TransformerModel for CandleQwen3GgufModel {
    fn context_capacity_tokens(&self) -> Option<u32> {
        u32::try_from(self.context).ok().filter(|limit| *limit > 0)
    }

    fn forward(&mut self, input_ids: &Tensor, hooks: &CandleSteeringHooks,
        steering: &[SteeringVectorId], lora: &[LoraId]) -> Result<Tensor, ModelRuntimeError> {
        self.validate_lora_overrides(lora)?;
        if !steering.is_empty() || !hooks.snapshot_vectors_for_request(&[])?.is_empty() {
            return Err(ModelRuntimeError::CapabilityNotSupported { capability: "activation_steering".into(), adapter: "candle_gguf".into() });
        }
        let (_, len) = input_ids.dims2().map_err(|e| ModelRuntimeError::GenerateError(e.to_string()))?;
        let next = self.offset.checked_add(len).filter(|next| *next <= self.context)
            .ok_or_else(|| ModelRuntimeError::GenerateError("GGUF context exhausted".into()))?;
        if len == 0 { return Err(ModelRuntimeError::GenerateError("GGUF empty forward input".into())); }
        let logits = match &mut self.model {
            GgufKernel::Qwen3(model) => model.forward(input_ids, self.offset),
            // Candle's Llama starts a new cache by itself at position 0.
            GgufKernel::Llama(model) => model.forward(input_ids, self.offset),
        }.map_err(|e| ModelRuntimeError::GenerateError(e.to_string()))?;
        self.offset = next;
        Ok(logits)
    }
    fn n_layers(&self) -> u32 { self.layers }
    fn hidden_dim(&self) -> u32 { self.hidden }
    fn vocab_size(&self) -> u32 { self.vocab }
    fn eos_token_ids(&self) -> &[u32] { &self.eos }
    fn device(&self) -> Device { self.device.clone() }
    fn reset_generation_state(&mut self) -> Result<(), ModelRuntimeError> {
        if let GgufKernel::Qwen3(model) = &mut self.model { model.clear_kv_cache(); }
        self.offset = 0;
        Ok(())
    }
    fn validate_lora_overrides(&self, ids: &[LoraId]) -> Result<(), ModelRuntimeError> {
        if !ids.is_empty() { return Err(ModelRuntimeError::CapabilityNotSupported { capability: "lora".into(), adapter: "candle_gguf".into() }); }
        Ok(())
    }
}
