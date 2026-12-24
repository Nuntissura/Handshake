use async_trait::async_trait;
use std::time::Duration;

use super::CancellationToken;
use super::{
    activity::RuntimeQuiesceError, error::ModelRuntimeError, Embedding, GenerateRequest,
    KvCacheHandle, LoadSpec, LoraStackHandle, ModelCapabilities, ModelId, RuntimePerfSnapshot,
    RuntimeArtifactIntegrityReceipt, Score, SteeringHookHandle, TokenStream,
};

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RuntimeExecutionProfile {
    pub max_context_tokens: u32,
    pub context_source: String,
    pub supports_streaming: bool,
    pub configuration: serde_json::Value,
}

#[async_trait]
pub trait ModelRuntime: Send + Sync {
    fn adapter_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    async fn load(&mut self, spec: LoadSpec) -> Result<ModelId, ModelRuntimeError>;

    async fn unload(&mut self, id: ModelId) -> Result<(), ModelRuntimeError>;

    fn generate(&self, req: GenerateRequest) -> TokenStream;

    /// The answer of the model in the complete text of one generation that ended normally. Only a
    /// runtime whose stream is an event log, and not the answer itself, overrides this.
    fn answer_from_output(&self, output: String) -> Result<String, ModelRuntimeError> {
        Ok(output)
    }

    /// The number of tokens that a generation with this prompt starts from.
    fn count_prompt_tokens(&self, _id: ModelId, _prompt: &str) -> Result<u64, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "count_prompt_tokens".into(),
            adapter: self.adapter_name().into(),
        })
    }

    async fn score(&self, id: ModelId, sequence: Vec<u32>) -> Result<Score, ModelRuntimeError>;

    async fn embed(&self, id: ModelId, text: &str) -> Result<Embedding, ModelRuntimeError>;

    /// Stop admitting detached work and await every worker owned by this runtime.
    ///
    /// The default fails closed. Runtimes with no detached work may explicitly
    /// return `Ok(())`; any runtime that starts a thread, `spawn_blocking` job,
    /// or detached task must override this method with a real barrier.
    async fn quiesce(&self, _timeout: Duration) -> Result<(), RuntimeQuiesceError> {
        Err(RuntimeQuiesceError::Unsupported {
            adapter: self.adapter_name().to_string(),
        })
    }

    /// Fail-closed model-scoped admission/cancellation barrier. Implementations
    /// must leave sibling model admission open.
    async fn quiesce_model(
        &self,
        _id: ModelId,
        _timeout: Duration,
    ) -> Result<(), RuntimeQuiesceError> {
        Err(RuntimeQuiesceError::Unsupported {
            adapter: self.adapter_name().to_string(),
        })
    }

    fn resume_model_admission(&self, _id: ModelId) -> Result<(), RuntimeQuiesceError> {
        Err(RuntimeQuiesceError::Unsupported {
            adapter: self.adapter_name().to_string(),
        })
    }

    /// Return the receipt for the exact behavior-bearing artifact bytes used
    /// to construct a loaded model. Runtimes that cannot prove this invariant
    /// fail closed through the default implementation.
    fn artifact_integrity(
        &self,
        _id: ModelId,
    ) -> Result<RuntimeArtifactIntegrityReceipt, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "exact_artifact_integrity_receipt".to_string(),
            adapter: self.adapter_name().to_string(),
        })
    }

    fn capabilities(&self, id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError>;

    fn execution_profile(&self, _id: ModelId) -> Result<RuntimeExecutionProfile, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "loaded_runtime_execution_profile".into(),
            adapter: self.adapter_name().into(),
        })
    }

    fn kv_cache(&self, id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError>;

    fn lora_stack(&self, id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError>;

    fn steering_hooks(&self, id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError>;

    /// Live perf telemetry for the Section 10.13 operator control panel:
    /// tokens/sec, VRAM residency, and time-since-last-call derived from the
    /// runtime's real recorded generation activity. The default fails closed so
    /// an adapter that records no activity cannot silently pass off zeroes as
    /// telemetry; adapters that record activity override this with real values.
    fn perf_snapshot(&self, _id: ModelId) -> Result<RuntimePerfSnapshot, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "runtime_perf_snapshot".to_string(),
            adapter: self.adapter_name().to_string(),
        })
    }

    /// Adapter-specific engine-internals drilldown for the Section 10.13.2
    /// "Inspect engine internals" action: the real, engine-known configuration
    /// (engine kind, quantization, device, capabilities, load timing, ...). The
    /// default fails closed; adapters override with the internals they actually
    /// know. No invented numbers.
    fn engine_internals(&self, _id: ModelId) -> Result<serde_json::Value, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "engine_internals".to_string(),
            adapter: self.adapter_name().to_string(),
        })
    }

    fn cancel(&self, token: CancellationToken);
}
