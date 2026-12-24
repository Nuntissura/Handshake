//! The loading policy of the local chat models (Master Spec 4.5).
//!
//! Hot: a model that this backend loaded when it started, and one other model, the one that a chat with an engine
//! profile used last. A hot model stays loaded after an answer.
//! On demand: every other model. It is loaded for one run and released with it.
//! Release of the other hot model: when no chat used it for [`IDLE`], when memory is short, when a chat needs another
//! model, and when the backend closes. A model in use is released only when the backend closes.
//!
//! A loaded model carries nothing from one chat to the next: both engines start each answer from an empty state, and
//! the prompt is the only text they get. A model of the start on which somebody mounted a LoRA or a steering vector is
//! not used here, because it is no longer the model that the engine profile names.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::json;

use super::{
    CancellationToken, Embedding, GenerateRequest, KvCacheHandle, LoadSpec, LoraStackHandle, ModelCapabilities,
    ModelId, ModelRuntime, ModelRuntimeError, RuntimeBinding, RuntimeExecutionProfile, Score, SteeringHookHandle,
    TokenStream,
};
use crate::flight_recorder::{FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType};

/// How long the other hot model stays loaded without a chat.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// Seconds instead of [`IDLE`]. `0` makes every model on demand that the backend did not load when it started.
const IDLE_VARIABLE: &str = "HANDSHAKE_CHAT_MODEL_IDLE_SECS";
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// Memory is short from this share of the memory in use.
const MEMORY_SHORT_PERCENT: u64 = 90;

type Recorder = Option<Arc<dyn FlightRecorder>>;
/// Finds a model that the backend loaded when it started. The result is never kept: an unload of that model needs to
/// be its only owner.
type FindAtStart = Arc<dyn Fn(ModelId) -> Option<Arc<dyn ModelRuntime>> + Send + Sync>;

/// What must be equal for a loaded model to serve a launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChatModelKey {
    pub(crate) engine: RuntimeBinding,
    /// The digest of all files of the model, as its engine profile names it.
    pub(crate) content_sha256: String,
    /// The context length that the model was loaded with, for an engine that fixes it at the load.
    pub(crate) context_tokens: Option<u32>,
}

/// A model as an engine loaded it, on the CPU or not.
pub(crate) struct FreshModel {
    pub(crate) runtime: Box<dyn ModelRuntime>,
    pub(crate) model_id: ModelId,
    pub(crate) on_cpu: bool,
}

pub(crate) struct ChatModels {
    at_start: RwLock<Option<FindAtStart>>,
    /// The other hot model.
    kept: tokio::sync::Mutex<Option<Arc<LoadedModel>>>,
    idle: Duration,
    memory_is_short: fn() -> bool,
    closed: AtomicBool,
}

impl Default for ChatModels {
    fn default() -> Self {
        let idle = std::env::var(IDLE_VARIABLE).ok().and_then(|value| value.trim().parse().ok());
        Self::new(idle.map_or(IDLE, Duration::from_secs), || {
            memory_in_use_percent().is_some_and(|percent| percent >= MEMORY_SHORT_PERCENT)
        })
    }
}

impl ChatModels {
    pub(crate) fn new(idle: Duration, memory_is_short: fn() -> bool) -> Self {
        Self {
            at_start: RwLock::default(),
            kept: Default::default(),
            idle,
            memory_is_short,
            closed: AtomicBool::new(false),
        }
    }

    pub(crate) fn find_at_start_with(&self, find: FindAtStart) {
        *self.at_start.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(find);
    }

    /// The model for one launch: a hot one when it is the same, else a freshly loaded one.
    pub(crate) async fn take<F, L>(
        self: &Arc<Self>,
        key: ChatModelKey,
        at_start: ModelId,
        recorder: Recorder,
        load: L,
    ) -> Result<Arc<ChatModel>, ModelRuntimeError>
    where
        F: Future<Output = Result<FreshModel, ModelRuntimeError>>,
        L: FnOnce() -> F,
    {
        if let Some(model) = self.model_of_the_start(&key, at_start) {
            return Ok(Arc::new(model));
        }
        if self.idle.is_zero() || self.closed.load(Ordering::Acquire) {
            return LoadedModel::load(key, recorder, load).await.map(|model| ChatModel::own(model, false));
        }
        let mut kept = self.kept.lock().await;
        if let Some(model) = kept.as_ref().filter(|model| model.key == key) {
            return Ok(ChatModel::own(model.clone(), true));
        }
        let in_use = kept.as_ref().is_some_and(|model| model.in_use());
        if !in_use {
            if let Some(model) = kept.take() {
                model.release("another_model").await;
            }
        }
        if in_use || (self.memory_is_short)() {
            drop(kept);
            return LoadedModel::load(key, recorder, load).await.map(|model| ChatModel::own(model, false));
        }
        let model = LoadedModel::load(key, recorder, load).await?;
        // Checked under the lock that `close` takes, so no model stays behind it.
        let hot = !self.closed.load(Ordering::Acquire) && model.is_what_the_key_names().await;
        if hot {
            *kept = Some(model.clone());
            self.watch(&model);
        }
        Ok(ChatModel::own(model, hot))
    }

    fn model_of_the_start(&self, key: &ChatModelKey, model_id: ModelId) -> Option<ChatModel> {
        let find = self.at_start.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()?;
        let runtime = find(model_id)?;
        // Only the Candle runtime reports the device that it chose. A llama.cpp model of the start gets its own copy.
        let on_cpu = key.engine == RuntimeBinding::Candle
            && runtime.engine_internals(model_id).ok()?.get("device")? == "Cpu";
        let same = runtime.artifact_integrity(model_id).ok()?.profile_content_sha256() == key.content_sha256;
        (on_cpu && same && unchanged(&*runtime, model_id))
            .then(|| ChatModel { id: model_id, on_cpu, source: Source::AtStart(find), ended: AtomicBool::new(false) })
    }

    fn watch(self: &Arc<Self>, model: &Arc<LoadedModel>) {
        let (models, model) = (Arc::downgrade(self), Arc::downgrade(model));
        let every = LOOK_EVERY.min(self.idle);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let (Some(models), Some(model)) = (models.upgrade(), model.upgrade()) else { return };
                let mut kept = models.kept.lock().await;
                if !kept.as_ref().is_some_and(|kept| Arc::ptr_eq(kept, &model)) {
                    return;
                }
                let reason = if model.in_use() {
                    continue;
                } else if model.unused_for() >= models.idle {
                    "idle"
                } else if (models.memory_is_short)() {
                    "memory_short"
                } else {
                    continue;
                };
                kept.take();
                model.release(reason).await;
                return;
            }
        });
    }

    /// Releases the other hot model for good. The models of the start are released by their own owner.
    pub(crate) async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(model) = self.kept.lock().await.take() {
            model.release("backend_closes").await;
        }
    }
}

/// Whether nobody mounted a LoRA or a steering vector on the model.
fn unchanged(runtime: &dyn ModelRuntime, model_id: ModelId) -> bool {
    runtime.lora_stack(model_id).map_or(true, |stack| stack.list_active().is_empty())
        && runtime.steering_hooks(model_id).map_or(true, |hooks| hooks.list_active().is_empty())
}

struct LoadedModel {
    key: ChatModelKey,
    id: ModelId,
    on_cpu: bool,
    runtime: tokio::sync::RwLock<Option<Box<dyn ModelRuntime>>>,
    /// The launches that use the model now. A kept model gets a new one only under the lock of `ChatModels::kept`.
    users: AtomicUsize,
    last_used: Mutex<Instant>,
    recorder: Recorder,
}

impl LoadedModel {
    async fn load<F, L>(key: ChatModelKey, recorder: Recorder, load: L) -> Result<Arc<Self>, ModelRuntimeError>
    where
        F: Future<Output = Result<FreshModel, ModelRuntimeError>>,
        L: FnOnce() -> F,
    {
        let fresh = load().await?;
        log_model(recorder.as_ref(), "loaded", "chat", &*fresh.runtime, fresh.model_id).await;
        Ok(Arc::new(Self {
            key,
            id: fresh.model_id,
            on_cpu: fresh.on_cpu,
            runtime: tokio::sync::RwLock::new(Some(fresh.runtime)),
            users: AtomicUsize::new(0),
            last_used: Mutex::new(Instant::now()),
            recorder,
        }))
    }

    /// False when the files changed after the engine profile was made. The launch then ends with that reason.
    async fn is_what_the_key_names(&self) -> bool {
        self.runtime.read().await.as_ref().and_then(|runtime| runtime.artifact_integrity(self.id).ok())
            .is_some_and(|receipt| receipt.profile_content_sha256() == self.key.content_sha256)
    }

    fn in_use(&self) -> bool {
        self.users.load(Ordering::Acquire) > 0
    }

    fn unused_for(&self) -> Duration {
        self.last_used.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).elapsed()
    }

    async fn unload(&self, reason: &str) -> Result<(), ModelRuntimeError> {
        let mut slot = self.runtime.write().await;
        let Some(runtime) = slot.as_mut() else { return Ok(()) };
        let event = model_event("unloaded", reason, &**runtime, self.id);
        runtime.unload(self.id).await?;
        *slot = None;
        drop(slot);
        record(self.recorder.as_ref(), event).await;
        Ok(())
    }

    /// As [`Self::unload`], for a model without a launch that could report the error. Its memory is free when the last
    /// owner lets it go.
    async fn release(&self, reason: &str) {
        if let Err(error) = self.unload(reason).await {
            tracing::warn!(target: "handshake_core::model_runtime", %error, reason, "a chat model was not unloaded");
        }
    }
}

enum Source {
    AtStart(FindAtStart),
    Own { model: Arc<LoadedModel>, hot: bool },
}

/// The loaded model of one launch. It ends with the launch; a hot model does not.
pub(crate) struct ChatModel {
    id: ModelId,
    on_cpu: bool,
    source: Source,
    ended: AtomicBool,
}

impl Drop for ChatModel {
    fn drop(&mut self) {
        self.end_use();
    }
}

impl ChatModel {
    fn own(model: Arc<LoadedModel>, hot: bool) -> Arc<Self> {
        model.users.fetch_add(1, Ordering::AcqRel);
        Arc::new(Self {
            id: model.id,
            on_cpu: model.on_cpu,
            source: Source::Own { model, hot },
            ended: AtomicBool::new(false),
        })
    }

    fn end_use(&self) {
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Source::Own { model, .. } = &self.source {
            *model.last_used.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
            model.users.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn id(&self) -> ModelId {
        self.id
    }

    pub(crate) fn on_cpu(&self) -> bool {
        self.on_cpu
    }

    /// Ends the use by the launch. Only a model on demand is unloaded.
    pub(crate) async fn end(&self) -> Result<(), ModelRuntimeError> {
        self.end_use();
        match &self.source {
            Source::Own { model, hot: false } => model.unload("on_demand").await,
            _ => Ok(()),
        }
    }

    fn with<T>(
        &self,
        ask: impl FnOnce(&dyn ModelRuntime) -> Result<T, ModelRuntimeError>,
    ) -> Result<T, ModelRuntimeError> {
        if self.ended.load(Ordering::Acquire) {
            return Err(gone());
        }
        match &self.source {
            Source::AtStart(find) => ask(&*self.found(find)?),
            Source::Own { model, .. } => match model.runtime.try_read() {
                Ok(slot) => ask(&**slot.as_ref().ok_or_else(gone)?),
                Err(_) => Err(gone()),
            },
        }
    }

    fn found(&self, find: &FindAtStart) -> Result<Arc<dyn ModelRuntime>, ModelRuntimeError> {
        find(self.id).filter(|runtime| unchanged(&**runtime, self.id)).ok_or_else(gone)
    }
}

fn gone() -> ModelRuntimeError {
    ModelRuntimeError::GenerateError("the model of this chat was unloaded or changed".into())
}

fn not_here(what: &str) -> ModelRuntimeError {
    ModelRuntimeError::CapabilityNotSupported { capability: what.into(), adapter: "chat_model".into() }
}

#[async_trait]
impl ModelRuntime for ChatModel {
    fn adapter_name(&self) -> &'static str {
        "chat_model"
    }

    async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> {
        Err(ModelRuntimeError::LoadError("the model of a launch is already loaded".into()))
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        self.end().await
    }

    fn generate(&self, req: GenerateRequest) -> TokenStream {
        match self.with(|runtime| Ok(runtime.generate(req))) {
            Ok(stream) => stream,
            Err(error) => Box::pin(futures::stream::once(async { Err(error) })),
        }
    }

    fn answer_from_output(&self, output: String) -> Result<String, ModelRuntimeError> {
        self.with(|runtime| runtime.answer_from_output(output))
    }

    async fn score(&self, id: ModelId, sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        match &self.source {
            Source::AtStart(find) => self.found(find)?.score(id, sequence).await,
            Source::Own { model, .. } => {
                model.runtime.read().await.as_ref().ok_or_else(gone)?.score(id, sequence).await
            }
        }
    }

    async fn embed(&self, id: ModelId, text: &str) -> Result<Embedding, ModelRuntimeError> {
        match &self.source {
            Source::AtStart(find) => self.found(find)?.embed(id, text).await,
            Source::Own { model, .. } => model.runtime.read().await.as_ref().ok_or_else(gone)?.embed(id, text).await,
        }
    }

    fn count_prompt_tokens(&self, id: ModelId, prompt: &str) -> Result<u64, ModelRuntimeError> {
        self.with(|runtime| runtime.count_prompt_tokens(id, prompt))
    }

    fn artifact_integrity(&self, id: ModelId) -> Result<super::RuntimeArtifactIntegrityReceipt, ModelRuntimeError> {
        self.with(|runtime| runtime.artifact_integrity(id))
    }

    fn execution_profile(&self, id: ModelId) -> Result<RuntimeExecutionProfile, ModelRuntimeError> {
        self.with(|runtime| runtime.execution_profile(id))
    }

    fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        Err(not_here("capabilities"))
    }

    fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        Err(not_here("kv_cache"))
    }

    fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        Err(not_here("lora_stack"))
    }

    fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        Err(not_here("steering_hooks"))
    }

    /// Ends the one generation of the token. The loaded model has other users, so its own runtime is not told.
    fn cancel(&self, token: CancellationToken) {
        token.cancel();
    }
}

/// Records that a local model was loaded or unloaded, with what its engine measured.
pub(crate) async fn log_model(
    recorder: Option<&Arc<dyn FlightRecorder>>,
    change: &str,
    reason: &str,
    runtime: &dyn ModelRuntime,
    model_id: ModelId,
) {
    let event = model_event(change, reason, runtime, model_id);
    record(recorder, event).await;
}

pub(crate) fn model_event(
    change: &str,
    reason: &str,
    runtime: &dyn ModelRuntime,
    model_id: ModelId,
) -> FlightRecorderEvent {
    let unknown = |error: ModelRuntimeError| json!({ "unavailable": error.to_string() });
    FlightRecorderEvent::new(
        FlightRecorderEventType::System,
        FlightRecorderActor::System,
        uuid::Uuid::now_v7(),
        json!({
            "schema_id": "hsk.local_model_residency@1",
            "change": change,
            "reason": reason,
            "content_sha256": runtime.artifact_integrity(model_id).ok()
                .map(|receipt| receipt.profile_content_sha256().to_owned()),
            // The load time and the device of the engine.
            "engine": runtime.engine_internals(model_id).unwrap_or_else(unknown),
            // Graphics memory, calls and tokens per second.
            "performance": runtime.perf_snapshot(model_id).map_or_else(unknown, |snapshot| json!(snapshot)),
            "memory_in_use_percent": memory_in_use_percent(),
        }),
    )
    .with_model_id(model_id.to_string())
}

pub(crate) async fn record(recorder: Option<&Arc<dyn FlightRecorder>>, event: FlightRecorderEvent) {
    let Some(recorder) = recorder else { return };
    if let Err(error) = recorder.record_event(event).await {
        tracing::warn!(target: "handshake_core::model_runtime", %error, "the load event of a local model was not recorded");
    }
}

#[cfg(windows)]
fn memory_status() -> Option<windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a plain structure of numbers, with the length that the call asks for.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut status) != 0).then_some(status)
    }
}

/// The physical memory that is free now; `None` where it cannot be asked for.
#[cfg(windows)]
pub(crate) fn free_memory_bytes() -> Option<u64> {
    memory_status().map(|status| status.ullAvailPhys)
}

#[cfg(not(windows))]
pub(crate) fn free_memory_bytes() -> Option<u64> {
    None
}

/// The larger share in use of the physical memory and of the memory that Windows can still promise.
#[cfg(windows)]
fn memory_in_use_percent() -> Option<u64> {
    let status = memory_status()?;
    let promised = status.ullTotalPageFile.saturating_sub(status.ullAvailPageFile);
    let promised_percent = (promised / 1024 * 100).checked_div(status.ullTotalPageFile / 1024)?;
    Some(promised_percent.max(u64::from(status.dwMemoryLoad)))
}

#[cfg(not(windows))]
fn memory_in_use_percent() -> Option<u64> {
    None
}
