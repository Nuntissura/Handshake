//! Proof tests for the swarm coordinator, exercised against a REAL controllable
//! worker adapter (genuine async work + state) — never a result-faking mock.
//!
//! The adapter implements the real [`ModelRuntime`] trait. The factory drives a
//! genuine `tokio` load (an awaitable gate + a real counter of created/loaded
//! sessions) so the orchestration logic under test is exercised end to end:
//! concurrency cap, lifetime ceiling, lease reaper, failure-fingerprint breaker,
//! budget exhaustion, cancel teardown, and no-orphan ledger reconciliation.

#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
use crate::ac9_surreal_test_store_support;
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
mod ac9_lifecycle_surreal_tests;
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
mod ac9_policy_surreal_tests;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream;
use tokio::task::JoinSet;

use crate::llm::{CompletionRequest, CompletionResponse, LlmClient, LlmError, ModelProfile};
use crate::model_runtime::error::ModelRuntimeError;
use crate::model_runtime::registry::RuntimeBinding;
use crate::model_runtime::{
    CancellationToken, Embedding, GenerateRequest, KvCacheHandle, KvCachePolicy, KvQuantSupport,
    LoadSpec, LoraStackHandle, ModelCapabilities, ModelId, ModelRuntime, ProviderKind, RuntimeKind,
    SamplingParams, Score, SteeringHookHandle, TokenStream,
};
use crate::process_ledger::{
    LedgerBatcher, LedgerBatcherConfig, LedgerEvent, LedgerOverflowEvent, NoopOverflowSink,
    ProcessEngineKind, ProcessLedgerDrain, ProcessLedgerError, ProcessLedgerOverflowSink,
    ProcessLedgerStore, ProcessOwnershipRecordId, ProcessStart, PumpedProcessLedgerDrain,
};

use super::breaker::BreakerConfig;
use super::coordinator::{SwarmConfig, SwarmCoordinator};
use super::error::SwarmError;
use super::events::{RecordingSwarmSink, SwarmEvent, SwarmEventSink, SwarmFrEventId};
use super::factory::{LiveSession, ModelSessionFactory};
use super::ids::{ModelInstanceId, PersonRunLimits, RunBudget, SpawnRequest};
use super::state::ModelSessionState;

// ---------------------------------------------------------------------------
// Real controllable worker adapter (implements the real ModelRuntime trait).
// ---------------------------------------------------------------------------

/// A genuine model-runtime adapter the tests can drive deterministically. It
/// holds real state (cancel flag, capability + handle values for the trait's
/// reference-returning methods) and produces a real (bounded) token stream that
/// respects cancellation. Nothing here fakes a *result* — it is a controllable
/// worker, exactly the kind of real adapter the task permits for exercising
/// orchestration.
struct ControllableWorker {
    capabilities: ModelCapabilities,
    kv: KvCacheHandle,
    lora: LoraStackHandle,
    steering: SteeringHookHandle,
    cancelled: Arc<AtomicBool>,
    /// Shared counter bumped by the real `unload` so the test can prove the
    /// teardown seam actually freed the model (D1).
    unloaded: Arc<AtomicUsize>,
    /// Shared resource-liveness bit for the owned teardown handle and the
    /// session-serving wrapper. This makes the proof exercise one underlying
    /// loaded resource instead of two unrelated worker instances.
    loaded: Arc<AtomicBool>,
    output_tokens: Option<Arc<[String]>>,
    /// How the answer is read from the complete output. `None`: the output is the answer.
    answer: Option<fn(String) -> Result<String, ModelRuntimeError>>,
}

struct CountingLlmClient {
    inner: Arc<dyn LlmClient>,
    stream_calls: Arc<AtomicUsize>,
    /// How long the provider waits before its first, second and next item.
    pauses: Arc<[Duration]>,
}

struct ProviderErrorLlmClient {
    profile: ModelProfile,
    message: String,
}

#[derive(Clone)]
enum GatedProviderTerminal {
    Eof,
    Error(String),
}

#[derive(Clone)]
struct GatedProviderTerminalConfig {
    arrived: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    terminal: GatedProviderTerminal,
}

struct GatedProviderTerminalLlmClient {
    profile: ModelProfile,
    config: GatedProviderTerminalConfig,
}

#[async_trait]
impl LlmClient for GatedProviderTerminalLlmClient {
    async fn completion(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        Err(LlmError::ProviderError(
            "gated terminal client supports streaming only".into(),
        ))
    }

    fn stream_completion(self: Arc<Self>, _req: GenerateRequest) -> TokenStream {
        let config = self.config.clone();
        Box::pin(stream::unfold(Some(config), |state| async move {
            let config = state?;
            config.arrived.notify_one();
            config.release.notified().await;
            match config.terminal {
                GatedProviderTerminal::Eof => None,
                GatedProviderTerminal::Error(message) => {
                    Some((Err(ModelRuntimeError::GenerateError(message)), None))
                }
            }
        }))
    }

    fn profile(&self) -> &ModelProfile {
        &self.profile
    }
}

#[async_trait]
impl LlmClient for ProviderErrorLlmClient {
    async fn completion(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        Err(LlmError::ProviderError(self.message.clone()))
    }

    fn stream_completion(self: Arc<Self>, _req: GenerateRequest) -> TokenStream {
        let message = self.message.clone();
        Box::pin(stream::once(async move {
            Err(ModelRuntimeError::GenerateError(message))
        }))
    }

    fn profile(&self) -> &ModelProfile {
        &self.profile
    }
}

#[async_trait]
impl LlmClient for CountingLlmClient {
    async fn completion(&self, req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        self.inner.completion(req).await
    }

    fn stream_completion(self: Arc<Self>, req: GenerateRequest) -> TokenStream {
        use futures::StreamExt;

        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        let pauses = Arc::clone(&self.pauses);
        let items = Arc::clone(&self.inner).stream_completion(req).enumerate();
        Box::pin(items.then(move |(index, item)| {
            let pause = pauses.get(index).copied();
            async move {
                if let Some(pause) = pause {
                    tokio::time::sleep(pause).await;
                }
                item
            }
        }))
    }

    fn profile(&self) -> &ModelProfile {
        self.inner.profile()
    }
}

impl ControllableWorker {
    fn new(unloaded: Arc<AtomicUsize>, loaded: Arc<AtomicBool>) -> Self {
        Self {
            capabilities: ModelCapabilities::default(),
            kv: KvCacheHandle::new("swarm-test-kv"),
            lora: LoraStackHandle::new("swarm-test-lora"),
            steering: SteeringHookHandle::new("swarm-test-steering"),
            cancelled: Arc::new(AtomicBool::new(false)),
            unloaded,
            loaded,
            output_tokens: None,
            answer: None,
        }
    }
}

#[async_trait]
impl ModelRuntime for ControllableWorker {
    async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> {
        self.loaded.store(true, Ordering::SeqCst);
        Ok(ModelId::new_v7())
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        self.cancelled.store(true, Ordering::SeqCst);
        self.loaded.store(false, Ordering::SeqCst);
        self.unloaded.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn generate(&self, req: GenerateRequest) -> TokenStream {
        if !self.loaded.load(Ordering::SeqCst) {
            return Box::pin(stream::iter(vec![Err(ModelRuntimeError::GenerateError(
                "shared model resource is unloaded".to_string(),
            ))]));
        }
        // Real bounded stream that stops early if the request's cancel token
        // fires — genuine generation semantics, not a canned result.
        let cancel = req.cancel.clone();
        let output_tokens = self.output_tokens.clone();
        let max = (req.max_tokens as usize)
            .min(output_tokens.as_ref().map_or(8, |tokens| tokens.len()));
        let items = (0..max).map(move |i| {
            if cancel.is_cancelled() {
                Err(ModelRuntimeError::Cancelled)
            } else {
                Ok(crate::model_runtime::GeneratedToken {
                    token_id: i as u32,
                    text: output_tokens
                        .as_ref()
                        .map_or_else(|| format!("t{i}"), |tokens| tokens[i].clone()),
                    logprob: None,
                    finish_reason: None,
                })
            }
        });
        Box::pin(stream::iter(items.collect::<Vec<_>>()))
    }

    fn answer_from_output(&self, output: String) -> Result<String, ModelRuntimeError> {
        match self.answer {
            Some(answer) => answer(output),
            None => Ok(output),
        }
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        if !self.loaded.load(Ordering::SeqCst) {
            return Err(ModelRuntimeError::ScoreError(
                "shared model resource is unloaded".to_string(),
            ));
        }
        Ok(Score {
            token_logprobs: vec![],
            mean_logprob: 0.0,
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        if !self.loaded.load(Ordering::SeqCst) {
            return Err(ModelRuntimeError::EmbedError(
                "shared model resource is unloaded".to_string(),
            ));
        }
        Ok(Embedding { vector: vec![] })
    }

    fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        Ok(&self.capabilities)
    }

    fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        Ok(self.kv.clone())
    }

    fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        Ok(self.lora.clone())
    }

    fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        Ok(self.steering.clone())
    }

    fn cancel(&self, token: CancellationToken) {
        token.cancel();
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Controllable factory: drives a REAL async load and records ledger starts.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum FactoryBehavior {
    /// Succeed after a real `load_delay` await.
    Succeed,
    /// Fail with a stable factory error message (same fingerprint every time).
    AlwaysFail,
}

struct ControllableFactory {
    behavior: FactoryBehavior,
    load_delay: Duration,
    ledger: LedgerBatcher,
    /// Observable counters so tests can assert on real factory activity.
    created: Arc<AtomicUsize>,
    /// Total times `create()` was ENTERED (regardless of success/failure). The
    /// D3 admission-gate proof asserts this does NOT increment while the breaker
    /// suppresses admission.
    create_calls: Arc<AtomicUsize>,
    /// Peak number of factory loads in flight at once (the concurrency probe).
    in_flight: Arc<AtomicUsize>,
    peak_in_flight: Arc<AtomicUsize>,
    /// Number of times a session's teardown was actually invoked (D1 proof):
    /// the teardown closure increments this AND calls the worker's `unload`.
    teardown_invocations: Arc<AtomicUsize>,
    fail_teardown_remaining: Arc<AtomicUsize>,
    hold_teardown: Arc<AtomicBool>,
    /// Number of times the worker's real `unload` ran (D1 proof): proves the
    /// teardown frees the model, not just cancels.
    unload_invocations: Arc<AtomicUsize>,
    handed_out:
        Arc<Mutex<std::collections::HashMap<ModelInstanceId, (Arc<dyn ModelRuntime>, ModelId)>>>,
    fail_message: String,
    llm_stream_calls: Arc<AtomicUsize>,
    provider_stream_error: Option<String>,
    provider_terminal_gate: Option<GatedProviderTerminalConfig>,
    provider_pauses: Arc<[Duration]>,
    output_tokens: std::collections::HashMap<ModelInstanceId, Arc<[String]>>,
    answer: Option<fn(String) -> Result<String, ModelRuntimeError>>,
}

impl ControllableFactory {
    fn new(behavior: FactoryBehavior, load_delay: Duration, ledger: LedgerBatcher) -> Self {
        Self {
            behavior,
            load_delay,
            ledger,
            created: Arc::new(AtomicUsize::new(0)),
            create_calls: Arc::new(AtomicUsize::new(0)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak_in_flight: Arc::new(AtomicUsize::new(0)),
            teardown_invocations: Arc::new(AtomicUsize::new(0)),
            fail_teardown_remaining: Arc::new(AtomicUsize::new(0)),
            hold_teardown: Arc::new(AtomicBool::new(false)),
            unload_invocations: Arc::new(AtomicUsize::new(0)),
            handed_out: Arc::new(Mutex::new(std::collections::HashMap::new())),
            fail_message: "controllable factory deterministic failure".to_string(),
            llm_stream_calls: Arc::new(AtomicUsize::new(0)),
            provider_stream_error: None,
            provider_terminal_gate: None,
            provider_pauses: Arc::from(Vec::new()),
            output_tokens: std::collections::HashMap::new(),
            answer: None,
        }
    }

    fn with_answer(mut self, answer: fn(String) -> Result<String, ModelRuntimeError>) -> Self {
        self.answer = Some(answer);
        self
    }

    fn with_output_tokens(mut self, instance_id: ModelInstanceId, tokens: Vec<String>) -> Self {
        self.output_tokens.insert(instance_id, Arc::from(tokens));
        self
    }

    fn with_provider_stream_error(mut self, message: impl Into<String>) -> Self {
        self.provider_stream_error = Some(message.into());
        self
    }

    fn with_provider_terminal_gate(mut self, config: GatedProviderTerminalConfig) -> Self {
        self.provider_terminal_gate = Some(config);
        self
    }

    fn with_provider_pauses(mut self, pauses: &[Duration]) -> Self {
        self.provider_pauses = Arc::from(pauses);
        self
    }
}

#[async_trait]
impl ModelSessionFactory for ControllableFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        // Count every entry into create() (D3 admission-gate proof).
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        // Track real in-flight concurrency at the factory boundary.
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_in_flight.fetch_max(now, Ordering::SeqCst);

        // Real async work: yield + sleep so multiple loads genuinely overlap.
        tokio::time::sleep(self.load_delay).await;

        let result = match self.behavior {
            FactoryBehavior::Succeed => {
                // Record a real process-ledger start row, mirroring production.
                let record_id = ProcessOwnershipRecordId::new_v7();
                let os_pid = 40000 + request.instance_id.instance;
                // The START and the session name the same engine kind, as in the factory of the app.
                let engine_kind = match request.provider {
                    Some(ProviderKind::ByokCloud) => ProcessEngineKind::ExternalCompat,
                    Some(ProviderKind::OfficialCli) => ProcessEngineKind::OfficialCliBridge,
                    _ => ProcessEngineKind::LlamaCpp,
                };
                let start = ProcessStart::new(
                    engine_kind,
                    request.owner_role.clone(),
                    request.owner_wp.clone(),
                )
                .with_process_uuid(record_id.as_uuid())
                .with_os_pid(os_pid)
                .with_parent_session_id(request.parent_session_id.clone());
                self.ledger
                    .record_start(start)
                    .map_err(|e| SwarmError::LedgerFailed(e.to_string()))?;

                // Real load: drive the runtime's `load` to obtain a genuine
                // ModelId (no longer discarded — D1) and keep an OWNED worker
                // the teardown closure frees via `unload`, mirroring an owned
                // candle runtime whose Drop/unload releases the engine.
                let loaded = Arc::new(AtomicBool::new(false));
                let output_tokens = self.output_tokens.get(&request.instance_id).cloned();
                let mut owned =
                    ControllableWorker::new(self.unload_invocations.clone(), Arc::clone(&loaded));
                owned.output_tokens = output_tokens.clone();
                let model_id = owned
                    .load(test_load_spec())
                    .await
                    .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
                let owned = Arc::new(tokio::sync::Mutex::new(owned));
                let mut shared = ControllableWorker::new(
                    self.unload_invocations.clone(),
                    loaded,
                );
                shared.output_tokens = output_tokens;
                shared.answer = self.answer;
                let shared: Arc<dyn ModelRuntime> = Arc::new(shared);
                self.handed_out
                    .lock()
                    .unwrap()
                    .insert(request.instance_id, (shared.clone(), model_id));
                let cancel = CancellationToken::new();
                self.created.fetch_add(1, Ordering::SeqCst);

                let teardown_invocations = self.teardown_invocations.clone();
                let fail_teardown_remaining = self.fail_teardown_remaining.clone();
                let hold_teardown = self.hold_teardown.clone();
                let teardown: super::factory::SessionTeardown = Arc::new(move || {
                    let teardown_invocations = teardown_invocations.clone();
                    let fail_teardown_remaining = fail_teardown_remaining.clone();
                    let hold_teardown = hold_teardown.clone();
                    let owned = Arc::clone(&owned);
                    Box::pin(async move {
                        teardown_invocations.fetch_add(1, Ordering::SeqCst);
                        while hold_teardown.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        if fail_teardown_remaining
                            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                                (value > 0).then(|| value - 1)
                            })
                            .is_ok()
                        {
                            return Err(SwarmError::Internal(
                                "injected retryable teardown failure".into(),
                            ));
                        }
                        // Free the model on the owned runtime — the real
                        // teardown contract (D1). This bumps `unloaded`.
                        owned
                            .lock()
                            .await
                            .unload(model_id)
                            .await
                            .map_err(|e| SwarmError::Internal(e.to_string()))
                    })
                });

                let mut live = LiveSession::new(shared, model_id, cancel, teardown, record_id, os_pid);
                live.ledger_engine_kind_override = Some(engine_kind);
                let inner_client: Arc<dyn LlmClient> = match (
                    self.provider_terminal_gate.as_ref(),
                    self.provider_stream_error.as_ref(),
                ) {
                    (Some(config), _) => Arc::new(GatedProviderTerminalLlmClient {
                        profile: ModelProfile::new(model_id.to_string(), 4_096),
                        config: config.clone(),
                    }),
                    (None, Some(message)) => Arc::new(ProviderErrorLlmClient {
                        profile: ModelProfile::new(model_id.to_string(), 4_096),
                        message: message.clone(),
                    }),
                    (None, None) => Arc::clone(&live.llm_client),
                };
                let counted_client: Arc<dyn LlmClient> = Arc::new(CountingLlmClient {
                    inner: inner_client,
                    stream_calls: Arc::clone(&self.llm_stream_calls),
                    pauses: Arc::clone(&self.provider_pauses),
                });
                Ok(live.with_llm_client(counted_client))
            }
            FactoryBehavior::AlwaysFail => {
                Err(SwarmError::FactoryFailed(self.fail_message.clone()))
            }
        };

        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

#[tokio::test]
async fn application_generation_crosses_llm_client_once_and_preserves_streaming() {
    use futures::StreamExt;

    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(1)
                .with_concurrency(1)
                .with_lifetime_spawns(1),
        ),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let instance_id = instance(400);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn mediated session");
    let model_id = coordinator
        .session_model_id(instance_id)
        .expect("session model id");
    let request_cancel = CancellationToken::new();
    let mut stream = coordinator
        .generate_session(
            instance_id,
            GenerateRequest {
                id: ModelId::new_v7(),
                prompt: "mediated".into(),
                sampling: SamplingParams::default(),
                lora_overrides: Vec::new(),
                steering_overrides: Vec::new(),
                kv_prefix_handle: None,
                cancel: request_cancel,
                max_tokens: 3,
                stop_sequences: Vec::new(),
                speculative_mode: None,
                structured_decoding: None,
            },
        )
        .expect("start mediated generation");
    let tokens = stream
        .by_ref()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("stream tokens");

    assert_eq!(factory.llm_stream_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        tokens.len(),
        3,
        "runtime token streaming remains unbuffered"
    );
    assert_eq!(
        coordinator.session_model_id(instance_id),
        Some(model_id),
        "coordinator-owned runtime model identity remains authoritative"
    );
}

/// The runtime, the client and the model id of a session are handed out only while it can work.
#[tokio::test]
async fn a_session_hands_out_its_runtime_client_and_model_only_while_ready_or_generating() {
    let (ledger, _drain) = ledger_pair();
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        Arc::new(ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let instance_id = instance(401);
    let handed_out = || {
        (
            coordinator.session_runtime(instance_id).is_some(),
            coordinator.session_llm_client(instance_id).is_some(),
            coordinator.session_model_id(instance_id).is_some(),
        )
    };
    assert_eq!(handed_out(), (false, false, false), "before the start");
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("start the session");
    assert_eq!(handed_out(), (true, true, true), "Ready");
    for (state, expected) in [
        (ModelSessionState::Generating, true),
        (ModelSessionState::Cancelling, false),
        (ModelSessionState::Cancelled, false),
    ] {
        coordinator
            .transition(instance_id, state)
            .expect("a transition the state machine allows");
        assert_eq!(coordinator.session_state(instance_id), Some(state));
        assert_eq!(handed_out(), (expected, expected, expected), "{state:?}");
    }
}

fn managed_generate_request(max_tokens: u32) -> GenerateRequest {
    GenerateRequest {
        id: ModelId::new_v7(),
        prompt: "managed generation proof".into(),
        sampling: SamplingParams::default(),
        lora_overrides: Vec::new(),
        steering_overrides: Vec::new(),
        kv_prefix_handle: None,
        cancel: CancellationToken::new(),
        max_tokens,
        stop_sequences: Vec::new(),
        speculative_mode: None,
        structured_decoding: None,
    }
}

#[tokio::test]
async fn managed_generation_eof_records_one_correlated_invocation_and_usage() {
    use futures::StreamExt;

    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(1)
                .with_concurrency(1)
                .with_lifetime_spawns(2)
                .with_token_ceiling(10),
        ),
        factory,
        sink.clone(),
        ledger,
    );
    let instance_id = instance(401);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn managed session");

    let tokens = coordinator
        .generate_session_managed(instance_id, managed_generate_request(3))
        .expect("start managed generation")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("managed stream completes");
    assert_eq!(tokens.len(), 3);
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Ready)
    );
    assert_eq!(coordinator.remaining().tokens_remaining, Some(7));

    let invocation_events = sink
        .events()
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                SwarmEvent::ModelInvocationStarted { instance_id: id, .. }
                    | SwarmEvent::ModelInvocationFinished { instance_id: id, .. }
                    if *id == instance_id
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        invocation_events.len(),
        2,
        "one START plus one terminal receipt"
    );
    match (&invocation_events[0], &invocation_events[1]) {
        (
            SwarmEvent::ModelInvocationStarted {
                trace_id: start_trace,
                run_id: start_run,
                session_id: start_session,
                ..
            },
            SwarmEvent::ModelInvocationFinished {
                trace_id: finish_trace,
                run_id: finish_run,
                session_id: finish_session,
                outcome,
                generated_tokens,
                error,
                ..
            },
        ) => {
            assert_eq!(start_trace, finish_trace);
            assert_eq!(start_run, finish_run);
            assert_eq!(start_session, finish_session);
            assert_eq!(outcome, "completed");
            assert_eq!(*generated_tokens, 3);
            assert_eq!(error, &None);
        }
        events => panic!("unexpected invocation event order: {events:?}"),
    }
}

/// The review of a validator is the answer that its runtime reads from the output. An output without a
/// readable answer, or with an empty one, is a failed review with a reason and leaves nothing to store.
#[tokio::test]
async fn a_validator_review_is_the_answer_of_the_runtime_and_never_its_event_log() {
    use futures::StreamExt;

    fn answer(output: String) -> Result<String, ModelRuntimeError> {
        output
            .strip_prefix("LOG answer=")
            .map(str::to_owned)
            .ok_or_else(|| ModelRuntimeError::GenerateError("no answer in the output".into()))
    }

    for (number, last_piece, expected) in [
        (411, "answer=two defects", Ok("two defects")),
        (412, "tool result: approved", Err("no answer in the output")),
        (413, "answer= ", Err("the validator gave no review text")),
    ] {
        let instance_id = instance(number);
        let (ledger, _drain) = ledger_pair();
        let factory = Arc::new(
            ControllableFactory::new(
                FactoryBehavior::Succeed,
                Duration::from_millis(1),
                ledger.clone(),
            )
            .with_output_tokens(instance_id, vec!["LOG ".into(), last_piece.into()])
            .with_answer(answer),
        );
        let sink = Arc::new(RecordingSwarmSink::new());
        let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
            SwarmConfig::new(RunBudget::defaulted(1)),
            factory,
            sink.clone(),
            ledger,
        );
        coordinator
            .spawn_session(spawn_req(instance_id))
            .await
            .expect("start the validator session");
        let registered = coordinator
            .registered_validator_instance(instance_id)
            .expect("the live validator session");
        let (stream, mut observation) = coordinator
            .run_registered_validator_review(
                &registered,
                managed_generate_request(8),
                "run".into(),
                "session".into(),
                1024,
            )
            .expect("start the review");
        let stream_error = stream
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .find_map(Result::err)
            .map(|error| error.to_string());
        let (outcome, event_error) = sink
            .events()
            .into_iter()
            .find_map(|event| match event {
                SwarmEvent::ModelInvocationFinished { outcome, error, .. } => Some((outcome, error)),
                _ => None,
            })
            .expect("the end of the invocation is recorded");
        match expected {
            Ok(review) => {
                assert_eq!(stream_error, None);
                assert_eq!((outcome.as_str(), event_error), ("completed", None));
                let observed = observation.take_output().expect("a completed review");
                assert_eq!(observed.output(), review);
                assert_eq!(observed.terminal().generated_tokens(), 2);
                assert_eq!(
                    coordinator.session_state(instance_id),
                    Some(ModelSessionState::Ready)
                );
            }
            Err(reason) => {
                assert_eq!(outcome, "failed", "{last_piece}");
                for error in [stream_error, event_error] {
                    let error = error.expect("a failed review has a reason");
                    assert!(error.contains(reason), "{error}");
                    assert!(!error.contains("LOG"), "the reason repeats the log: {error}");
                }
                assert!(
                    observation.take_output().is_err(),
                    "a failed review gives nothing to store: {last_piece}"
                );
                assert_eq!(coordinator.session_state(instance_id), None);
            }
        }
    }
}

#[tokio::test]
async fn managed_generation_provider_error_records_failed_terminal_without_ready_resurrection() {
    use futures::StreamExt;

    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(
        ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )
        .with_provider_stream_error("injected provider failure"),
    );
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(1)
                .with_concurrency(1)
                .with_lifetime_spawns(2)
                .with_token_ceiling(10),
        ),
        factory,
        sink.clone(),
        ledger,
    );
    let instance_id = instance(402);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn failing managed session");

    let mut stream = coordinator
        .generate_session_managed(instance_id, managed_generate_request(3))
        .expect("start failing managed generation");
    let error = stream
        .next()
        .await
        .expect("provider returns one terminal error")
        .expect_err("provider error must remain an error");
    assert!(error.to_string().contains("injected provider failure"));
    assert_eq!(coordinator.session_state(instance_id), None);
    assert_eq!(coordinator.remaining().tokens_remaining, Some(10));

    let terminal = sink.events().into_iter().filter(|event| {
        matches!(
            event,
            SwarmEvent::ModelInvocationFinished {
                instance_id: id,
                outcome,
                generated_tokens: 0,
                error: Some(_),
                ..
            } if *id == instance_id && outcome == "failed"
        )
    });
    assert_eq!(terminal.count(), 1);
    assert!(!sink.events().iter().any(|event| matches!(
        event,
        SwarmEvent::SessionStateChanged {
            instance_id: id,
            from: ModelSessionState::Generating,
            to: ModelSessionState::Ready,
        } if *id == instance_id
    )));
}

/// A generation by a provider that waits as given before each of its items and ignores a cancel.
struct GenerationWithPauses {
    coordinator: SwarmCoordinator,
    sink: Arc<RecordingSwarmSink>,
    instance_id: ModelInstanceId,
    _drain: PumpedProcessLedgerDrain,
}

impl GenerationWithPauses {
    async fn start(
        request: SpawnRequest,
        pauses: &[Duration],
        (invocation, idle): (Duration, Duration),
    ) -> (Self, TokenStream) {
        let (ledger, _drain) = ledger_pair();
        let factory = ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )
        .with_provider_pauses(pauses);
        let sink = Arc::new(RecordingSwarmSink::new());
        let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
            SwarmConfig::new(RunBudget::defaulted(1).with_concurrency(1))
                .with_provider_deadlines(invocation, idle),
            Arc::new(factory),
            sink.clone(),
            ledger,
        );
        let instance_id = request.instance_id;
        coordinator
            .spawn_session(request)
            .await
            .expect("spawn managed session");
        let items = u32::try_from(pauses.len()).expect("a few items");
        let stream = coordinator
            .generate_session_managed(instance_id, managed_generate_request(items))
            .expect("start managed generation");
        let generation = Self { coordinator, sink, instance_id, _drain };
        (generation, stream)
    }

    /// The state of the session after its generation and its clean-up, and the recorded end of the invocation.
    async fn end(&self) -> (Option<ModelSessionState>, (String, Option<String>)) {
        let state = || self.coordinator.session_state(self.instance_id);
        tokio::time::timeout(Duration::from_secs(30), async {
            while !matches!(state(), None | Some(ModelSessionState::Ready)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the session is ready again or gone");
        let mut ends = self.sink.events().into_iter().filter_map(|event| match event {
            SwarmEvent::ModelInvocationFinished { outcome, error, .. } => Some((outcome, error)),
            _ => None,
        });
        let end = ends.next().expect("the end of the invocation is recorded");
        assert_eq!(ends.next(), None, "and only once");
        (state(), end)
    }
}

/// A model that is still loading or thinking has not paused: the limit between two items does not count yet.
/// An official CLI sends its first lines before its model thinks, so the limit never counts for it.
#[tokio::test]
async fn managed_generation_waits_longer_than_the_idle_limit_for_a_model_that_thinks() {
    use futures::StreamExt;

    let pause = Duration::from_secs(2);
    for (request, pauses) in [
        (spawn_req(instance(411)), [pause, Duration::ZERO]),
        (
            spawn_req(instance(412)).with_cloud_provider(ProviderKind::OfficialCli, "claude-sonnet"),
            [Duration::ZERO, pause],
        ),
    ] {
        let limits = (Duration::from_secs(60), Duration::from_millis(500));
        let (generation, stream) = GenerationWithPauses::start(request, &pauses, limits).await;
        let items = stream.collect::<Vec<_>>().await;
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(items.iter().all(Result::is_ok), "{items:?}");
        assert_eq!(
            generation.end().await,
            (Some(ModelSessionState::Ready), ("completed".to_owned(), None))
        );
    }
}

/// The caller learns which limit ended the generation: a pause after the first item, or the whole time without one.
#[tokio::test]
async fn managed_generation_that_exceeds_a_limit_ends_with_its_reason() {
    use futures::StreamExt;

    let long = Duration::from_secs(60);
    for (number, pauses, limits, answered, reason) in [
        (
            413,
            [Duration::ZERO, long],
            (long, Duration::from_millis(500)),
            1,
            "provider generation idle deadline elapsed",
        ),
        (
            414,
            [long, Duration::ZERO],
            (Duration::from_secs(1), Duration::from_millis(500)),
            0,
            "provider generation invocation deadline elapsed",
        ),
    ] {
        let (generation, stream) =
            GenerationWithPauses::start(spawn_req(instance(number)), &pauses, limits).await;
        let mut items = stream.collect::<Vec<_>>().await;
        let last = items
            .pop()
            .expect("the generation reports its end")
            .expect_err("a generation that was ended is no answer");
        assert!(last.to_string().contains(reason), "{last}");
        assert_eq!(items.len(), answered, "{reason}");
        assert!(items.iter().all(Result::is_ok), "{items:?}");
        assert_eq!(
            generation.end().await,
            (None, ("cancelled".to_owned(), Some(reason.to_owned())))
        );
    }
}

/// A cancel ends the wait although the provider ignores it: before its first item, after it, when the session was only
/// asked to stop, and while it goes on sending.
#[tokio::test]
async fn managed_generation_ends_after_a_cancel_that_its_provider_ignores() {
    use futures::StreamExt;

    const CANCELLED: &str = "cancelled by the person";
    const OVERDUE: &str = "provider generation did not end after it was cancelled";
    let long = Duration::from_secs(60);
    for (number, pauses, answered, only_asked, reason) in [
        (415, vec![long], 0..=0, false, CANCELLED),
        (416, vec![Duration::ZERO, long], 1..=1, false, CANCELLED),
        (417, vec![long], 0..=0, true, OVERDUE),
        (418, vec![Duration::from_millis(500); 8], 0..=7, false, CANCELLED),
    ] {
        let (generation, stream) =
            GenerationWithPauses::start(spawn_req(instance(number)), &pauses, (long, long)).await;
        let cancel = async {
            if only_asked {
                generation.coordinator.request_session_stop(generation.instance_id);
            } else {
                generation
                    .coordinator
                    .cancel_session(generation.instance_id, CANCELLED)
                    .await
                    .expect("cancel the session");
            }
        };
        let (items, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(30), stream.collect::<Vec<_>>()),
            cancel,
        );
        let mut items = items.expect("the wait ends soon after the cancel");
        let last = items.pop().expect("the generation reports its end");
        assert!(matches!(last, Err(ModelRuntimeError::Cancelled)), "{number}: {last:?}");
        assert!(answered.contains(&items.len()), "{number}: {items:?}");
        assert!(items.iter().all(Result::is_ok), "{number}: {items:?}");
        assert_eq!(
            generation.end().await,
            (None, ("cancelled".to_owned(), Some(reason.to_owned()))),
            "{number}"
        );
    }
}

/// A limit that runs out after a cancel did not end the generation, so the caller does not get its text.
#[tokio::test]
async fn managed_generation_whose_limit_runs_out_after_a_cancel_reports_the_cancel() {
    use futures::StreamExt;

    let long = Duration::from_secs(60);
    let (generation, mut stream) = GenerationWithPauses::start(
        spawn_req(instance(419)),
        &[Duration::ZERO, long],
        (long, Duration::from_millis(500)),
    )
    .await;
    stream
        .next()
        .await
        .expect("a first item")
        .expect("which is no error");
    generation
        .coordinator
        .cancel_session(generation.instance_id, "cancelled by the person")
        .await
        .expect("cancel the session");
    let rest = stream.collect::<Vec<_>>().await;
    assert!(matches!(rest.as_slice(), [Err(ModelRuntimeError::Cancelled)]), "{rest:?}");
    assert_eq!(
        generation.end().await,
        (None, ("cancelled".to_owned(), Some("cancelled by the person".to_owned())))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_evicted_generation_then_late_eof_emits_only_cancelled_invocation() {
    use futures::StreamExt;

    let (ledger, _drain) = ledger_pair();
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let factory = Arc::new(
        ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )
        .with_provider_terminal_gate(GatedProviderTerminalConfig {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
            terminal: GatedProviderTerminal::Eof,
        }),
    );
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1).with_concurrency(1)),
        factory,
        sink.clone(),
        ledger,
    ));
    let instance_id = instance(405);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn late-EOF managed session");
    let stream = coordinator
        .generate_session_managed(instance_id, managed_generate_request(1))
        .expect("start gated late-EOF generation");
    let stream_task = tokio::spawn(async move { stream.collect::<Vec<_>>().await });
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .expect("provider reaches gated EOF");

    coordinator
        .cancel_session(instance_id, "operator cancellation before delayed EOF")
        .await
        .expect("exact generation cancellation evicts before EOF");
    assert_eq!(coordinator.session_state(instance_id), None);
    release.notify_one();
    let tokens = stream_task.await.expect("late-EOF stream joins");
    assert!(tokens.is_empty());

    let outcomes = sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SwarmEvent::ModelInvocationFinished {
                instance_id: observed,
                outcome,
                ..
            } if observed == instance_id => Some(outcome),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(outcomes, ["cancelled"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_all_emits_cancelled_invocation_before_sink_close_and_late_eof() {
    use futures::StreamExt;

    let (ledger, _drain) = ledger_pair();
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let factory = Arc::new(
        ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )
        .with_provider_terminal_gate(GatedProviderTerminalConfig {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
            terminal: GatedProviderTerminal::Eof,
        }),
    );
    let sink = Arc::new(CloseRejectingSwarmSink::default());
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1).with_concurrency(1)),
        factory,
        sink.clone(),
        ledger,
    ));
    let instance_id = instance(407);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn drain-owned managed session");
    let mut stream = coordinator
        .generate_session_managed(instance_id, managed_generate_request(1))
        .expect("start gated managed generation");
    let stream_task = tokio::spawn(async move {
        let terminal = stream.next().await;
        drop(stream);
        terminal
    });
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .expect("provider reaches gated EOF");

    coordinator
        .drain_all()
        .await
        .expect("drain persists the active invocation terminal before returning");
    assert_eq!(coordinator.session_state(instance_id), None);
    let terminal_events = sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SwarmEvent::ModelInvocationFinished {
                instance_id: observed,
                outcome,
                ..
            } if observed == instance_id => Some(outcome),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(terminal_events, ["cancelled"]);

    sink.close();
    release.notify_one();
    assert!(stream_task.await.expect("late-EOF stream joins").is_none());
    assert_eq!(
        sink.rejections.load(Ordering::SeqCst),
        0,
        "late EOF/Drop must observe the drain-owned emission state and not touch the closed sink"
    );
    let outcomes = sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SwarmEvent::ModelInvocationFinished {
                instance_id: observed,
                outcome,
                ..
            } if observed == instance_id => Some(outcome),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(outcomes, ["cancelled"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_evicted_generation_then_late_error_emits_only_cancelled_invocation() {
    use futures::StreamExt;

    let (ledger, _drain) = ledger_pair();
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let factory = Arc::new(
        ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )
        .with_provider_terminal_gate(GatedProviderTerminalConfig {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
            terminal: GatedProviderTerminal::Error("late generic provider error".into()),
        }),
    );
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1).with_concurrency(1)),
        factory,
        sink.clone(),
        ledger,
    ));
    let instance_id = instance(406);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn late-error managed session");
    let mut stream = coordinator
        .generate_session_managed(instance_id, managed_generate_request(1))
        .expect("start gated late-error generation");
    let stream_task = tokio::spawn(async move { stream.next().await });
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .expect("provider reaches gated generic error");

    coordinator
        .cancel_session(
            instance_id,
            "operator cancellation before delayed provider error",
        )
        .await
        .expect("exact generation cancellation evicts before provider error");
    assert_eq!(coordinator.session_state(instance_id), None);
    release.notify_one();
    let error = stream_task
        .await
        .expect("late-error stream joins")
        .expect("provider emits one terminal error")
        .expect_err("late provider result remains an error");
    assert!(error.to_string().contains("late generic provider error"));

    let outcomes = sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SwarmEvent::ModelInvocationFinished {
                instance_id: observed,
                outcome,
                ..
            } if observed == instance_id => Some(outcome),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(outcomes, ["cancelled"]);
}

#[tokio::test]
async fn managed_generation_drop_records_terminal_and_cancels_session() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(1)
                .with_concurrency(1)
                .with_lifetime_spawns(2)
                .with_token_ceiling(10),
        ),
        factory,
        sink.clone(),
        ledger,
    );
    let instance_id = instance(403);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn dropped managed session");

    let stream = coordinator
        .generate_session_managed(instance_id, managed_generate_request(3))
        .expect("start dropped managed generation");
    drop(stream);
    tokio::time::timeout(Duration::from_secs(2), async {
        while coordinator.session_state(instance_id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("drop cleanup reaches terminal state");

    assert_eq!(coordinator.remaining().tokens_remaining, Some(10));
    assert_eq!(
        sink.events()
            .iter()
            .filter(|event| matches!(
                event,
                SwarmEvent::ModelInvocationFinished {
                    instance_id: id,
                    outcome,
                    generated_tokens: 0,
                    ..
                } if *id == instance_id && outcome == "dropped"
            ))
            .count(),
        1
    );
    assert!(!sink.events().iter().any(|event| matches!(
        event,
        SwarmEvent::SessionStateChanged {
            instance_id: id,
            from: ModelSessionState::Generating,
            to: ModelSessionState::Ready,
        } if *id == instance_id
    )));
}

#[tokio::test]
async fn managed_generation_drop_without_tokio_handle_fences_and_durably_cleans_session() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(1)
                .with_concurrency(1)
                .with_lifetime_spawns(2)
                .with_token_ceiling(10),
        ),
        factory,
        sink.clone(),
        ledger,
    );
    let instance_id = instance(404);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("spawn no-Tokio-drop managed session");

    let stream = coordinator
        .generate_session_managed(instance_id, managed_generate_request(3))
        .expect("start no-Tokio-drop managed generation");
    std::thread::spawn(move || {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "negative path must drop outside any Tokio runtime"
        );
        drop(stream);
    })
    .join()
    .expect("plain drop thread");

    assert!(
        !matches!(
            coordinator.session_state(instance_id),
            Some(ModelSessionState::Ready | ModelSessionState::Generating)
        ),
        "drop must synchronously fence the registry before background cleanup"
    );
    assert!(sink.events().iter().any(|event| matches!(
        event,
        SwarmEvent::SessionStateChanged {
            instance_id: id,
            from: ModelSessionState::Generating,
            to: ModelSessionState::Cancelling,
        } if *id == instance_id
    )));

    tokio::time::timeout(Duration::from_secs(2), async {
        while coordinator.session_state(instance_id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("no-Tokio drop cleanup reaches durable terminal eviction");
    assert_eq!(coordinator.remaining().tokens_remaining, Some(10));
    assert_eq!(
        sink.events()
            .iter()
            .filter(|event| matches!(
                event,
                SwarmEvent::ModelInvocationFinished {
                    instance_id: id,
                    outcome,
                    generated_tokens: 0,
                    ..
                } if *id == instance_id && outcome == "dropped"
            ))
            .count(),
        1
    );
}

#[test]
fn coordinator_source_forbids_direct_application_runtime_generate() {
    let source = include_str!("coordinator.rs");
    let distillation_source = include_str!("../distillation/parallel_distill.rs");
    assert!(source.contains("llm_client.stream_completion(request)"));
    assert!(
        !source.contains("runtime.generate(request)"),
        "SwarmCoordinator application generation must not bypass LlmClient"
    );
    // Parallel distillation drives application generation through the
    // coordinator's LlmClient-mediated `generate_session_managed`, which
    // internally dispatches `llm_client.stream_completion_with_context`. It must
    // never reach a raw `ModelRuntime::generate` on the application path.
    assert!(distillation_source.contains("generate_session_managed("));
    assert!(
        !distillation_source.contains("runtime.generate(req)"),
        "parallel distillation application generation must not bypass LlmClient"
    );
}

struct ReadyHookFactory {
    inner: ControllableFactory,
    ready_commits: Arc<AtomicUsize>,
}

struct BlockingReadyHookFactory {
    inner: ControllableFactory,
    hook_entered: Arc<AtomicBool>,
    release_hook: Arc<AtomicBool>,
    ready_commits: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelSessionFactory for BlockingReadyHookFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        let live = self.inner.create(request).await?;
        let hook_entered = Arc::clone(&self.hook_entered);
        let release_hook = Arc::clone(&self.release_hook);
        let ready_commits = Arc::clone(&self.ready_commits);
        Ok(live.with_ready_hook(Arc::new(move || {
            hook_entered.store(true, Ordering::SeqCst);
            while !release_hook.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            ready_commits.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })))
    }
}

#[async_trait]
impl ModelSessionFactory for ReadyHookFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        let live = self.inner.create(request).await?;
        let ready_commits = Arc::clone(&self.ready_commits);
        Ok(live.with_ready_hook(Arc::new(move || {
            ready_commits.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })))
    }
}

// ---------------------------------------------------------------------------
// In-memory process ledger store (real drain of real rows).
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct InMemoryStore {
    events: Arc<Mutex<Vec<LedgerEvent>>>,
}

struct FailingOverflowSink;

#[derive(Default)]
struct CloseRejectingSwarmSink {
    events: Mutex<Vec<SwarmEvent>>,
    closed: AtomicBool,
    rejections: AtomicUsize,
}

impl CloseRejectingSwarmSink {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn events(&self) -> Vec<SwarmEvent> {
        self.events
            .lock()
            .expect("close-rejecting sink poisoned")
            .clone()
    }
}

impl SwarmEventSink for CloseRejectingSwarmSink {
    fn emit(&self, event: SwarmEvent) -> Result<(), String> {
        if self.closed.load(Ordering::SeqCst) {
            self.rejections.fetch_add(1, Ordering::SeqCst);
            return Err("sink closed after coordinator drain".to_string());
        }
        self.events
            .lock()
            .expect("close-rejecting sink poisoned")
            .push(event);
        Ok(())
    }
}

#[derive(Default)]
struct FailResourceAllocatedSink {
    events: Mutex<Vec<SwarmEvent>>,
}

impl SwarmEventSink for FailResourceAllocatedSink {
    fn emit(&self, event: SwarmEvent) -> Result<(), String> {
        if matches!(event, SwarmEvent::ResourceAllocated { .. }) {
            return Err("injected ResourceAllocated persistence failure".to_string());
        }
        self.events
            .lock()
            .expect("resource-allocation failure sink poisoned")
            .push(event);
        Ok(())
    }
}

impl ProcessLedgerOverflowSink for FailingOverflowSink {
    fn emit_overflow(&self, _event: LedgerOverflowEvent) -> Result<(), ProcessLedgerError> {
        Err(ProcessLedgerError::OverflowEmit(
            "injected STOP overflow failure".into(),
        ))
    }
}

#[async_trait]
impl ProcessLedgerStore for InMemoryStore {
    async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
        self.events.lock().unwrap().extend(events);
        Ok(())
    }
}

/// The coordinator persists every session STOP with a store-level durable ACK
/// (`persist_session_stop`), so the test ledger is pumped like the production
/// background writer; `drain` still observes each row exactly once.
fn ledger_pair() -> (LedgerBatcher, PumpedProcessLedgerDrain) {
    let (ledger, drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 4096,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual ledger");
    (ledger, PumpedProcessLedgerDrain::start(drain))
}

async fn drain(drain: &PumpedProcessLedgerDrain, store: Arc<InMemoryStore>) -> Vec<LedgerEvent> {
    drain.drain_available_to(store.clone()).await.unwrap();
    store.events.lock().unwrap().clone()
}

fn instance(i: u32) -> ModelInstanceId {
    ModelInstanceId::new(ModelId::new_v7(), i)
}

fn spawn_req(iid: ModelInstanceId) -> SpawnRequest {
    SpawnRequest::new(
        iid,
        RuntimeBinding::LlamaCpp,
        "swarm_test",
        "parent-session-1",
    )
}

/// Minimal LoadSpec for the controllable worker (which ignores the spec body —
/// it exists only so the real `load` seam runs and returns a genuine ModelId).
fn test_load_spec() -> LoadSpec {
    LoadSpec {
        artifact_path: std::path::PathBuf::from("swarm-test-artifact"),
        sha256_expected: "swarm-test-sha".to_string(),
        runtime_kind: RuntimeKind::LlamaCpp,
        sampling_defaults: SamplingParams::default(),
        kv_cache_policy: KvCachePolicy::Default {
            quant: KvQuantSupport::Q4,
            prefix_cache_ttl_seconds: 0,
            max_bytes: None,
        },
        declared_capabilities: ModelCapabilities::default(),
        provider: ProviderKind::Local,
        engine_origin: None,
        external_engine_import: None,
    }
}

// ===========================================================================
// RANK-2: board/lineage grouping (swarm_id / worktree_id) flows request -> handle.
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rank2_spawned_session_carries_swarm_and_worktree_grouping() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());
    let budget = RunBudget::defaulted(8)
        .with_concurrency(8)
        .with_lifetime_spawns(8);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        sink.clone(),
        ledger,
    );

    // A grouped spawn: the swarm + worktree grouping copied from the SpawnRequest
    // is readable per session (board swimlane / Flight-Recorder drill-down join).
    let iid = instance(1);
    let req = spawn_req(iid)
        .with_swarm("swarm-alpha")
        .with_worktree("wt-7");
    coordinator.spawn_session(req).await.unwrap();
    assert_eq!(
        coordinator.session_grouping(iid),
        Some((Some("swarm-alpha".to_string()), Some("wt-7".to_string())))
    );
    let spawned = sink
        .events()
        .into_iter()
        .find_map(|event| match event {
            SwarmEvent::SessionSpawned {
                instance_id,
                swarm_id,
                worktree_id,
                ..
            } if instance_id == iid => Some((swarm_id, worktree_id)),
            _ => None,
        })
        .expect("SessionSpawned event recorded");
    assert_eq!(
        spawned,
        (Some("swarm-alpha".to_string()), Some("wt-7".to_string())),
        "durable swarm events carry the same grouping as the live registry"
    );

    // An ungrouped spawn carries (None, None) — source-compatible default.
    let iid2 = instance(2);
    coordinator.spawn_session(spawn_req(iid2)).await.unwrap();
    assert_eq!(coordinator.session_grouping(iid2), Some((None, None)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_lease_blocks_factory_until_terminal_teardown_and_stop_release() {
    let checkout = std::env::temp_dir().join(format!(
        "handshake-coordinator-checkout-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(checkout.join(".git")).expect("create checkout marker");

    let (ledger, ledger_drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(8)
                .with_concurrency(8)
                .with_lifetime_spawns(8),
        ),
        factory.clone(),
        sink,
        ledger,
    );

    let first = instance(201);
    coordinator
        .spawn_session(
            spawn_req(first)
                .with_worktree("wt-checkout-owner")
                .with_working_dir(checkout.display().to_string()),
        )
        .await
        .expect("first checkout owner starts");

    let second = instance(202);
    let conflict = coordinator
        .spawn_session(
            spawn_req(second)
                .with_worktree("wt-checkout-spoof")
                .with_working_dir(checkout.display().to_string()),
        )
        .await
        .expect_err("same canonical checkout must be exclusive");
    assert!(matches!(
        conflict,
        SwarmError::CheckoutLeaseConflict { key_kind, .. } if key_kind == "canonical_path"
    ));
    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        1,
        "lease conflict must reject before factory.create"
    );

    coordinator
        .cancel_session(first, "checkout-lease-release-proof")
        .await
        .expect("terminal teardown and STOP release first checkout lease");
    coordinator
        .spawn_session(
            spawn_req(second)
                .with_worktree("wt-checkout-spoof")
                .with_working_dir(checkout.display().to_string()),
        )
        .await
        .expect("checkout reacquires after terminal cleanup");
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 2);
    coordinator
        .cancel_session(second, "checkout-lease-final-cleanup")
        .await
        .expect("clean up second owner");

    let store = Arc::new(InMemoryStore::default());
    let events = drain(&ledger_drain, store).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, LedgerEvent::Start(_)))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_)))
            .count(),
        2
    );
    std::fs::remove_dir_all(checkout).expect("remove checkout fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_orphan_cleanup_retains_checkout_lease_until_retry_teardown_and_stop() {
    let checkout = std::env::temp_dir().join(format!(
        "handshake-orphan-checkout-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(checkout.join(".git")).expect("create orphan checkout marker");

    let (ledger, ledger_drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(200),
        ledger.clone(),
    ));
    factory.fail_teardown_remaining.store(1, Ordering::SeqCst);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(8)
                .with_concurrency(8)
                .with_lifetime_spawns(8)
                .with_committed_memory_ceiling(1024),
        ),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));

    let pending_id = instance(204);
    let pending_request = spawn_req(pending_id)
        .with_worktree("wt-orphan-owner")
        .with_committed_memory_bytes(512)
        .with_working_dir(checkout.display().to_string());
    let spawn = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.spawn_session(pending_request).await })
    };
    for _ in 0..100 {
        if factory.in_flight.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        factory.in_flight.load(Ordering::SeqCst),
        1,
        "factory create must be in flight before pending-spawn cancellation"
    );
    coordinator
        .cancel_session(
            pending_id,
            "cancel pending spawn for orphan retention proof",
        )
        .await
        .expect("pending spawn cancellation token is delivered");
    let spawn_error = spawn
        .await
        .expect("pending spawn task joins")
        .expect_err("injected first orphan teardown attempt must fail");
    assert!(
        spawn_error
            .to_string()
            .contains("injected retryable teardown failure"),
        "spawn must surface the retained orphan cleanup failure: {spawn_error}"
    );
    let retained_capacity = coordinator.remaining();
    assert_eq!(retained_capacity.concurrency_permits_available, 7);
    assert_eq!(
        retained_capacity.committed_memory_bytes_remaining,
        Some(512),
        "cancelled post-factory orphan must retain its permit and memory charge"
    );

    let contender_id = instance(205);
    let contender_request = spawn_req(contender_id)
        .with_worktree("wt-orphan-contender")
        // A positive estimate within the remaining ceiling: zero is unestimated, which the
        // ceiling rejects before the checkout lease (coordinator committed-memory admission).
        .with_committed_memory_bytes(1)
        .with_working_dir(checkout.display().to_string());
    let conflict = coordinator
        .spawn_session(contender_request.clone())
        .await
        .expect_err("failed orphan cleanup must keep the canonical checkout locked");
    assert!(matches!(
        conflict,
        SwarmError::CheckoutLeaseConflict { key_kind, .. } if key_kind == "canonical_path"
    ));
    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        1,
        "retained orphan checkout lock rejects before a second factory create"
    );

    coordinator
        .retry_pending_orphan_cleanups()
        .await
        .expect("retry completes teardown and matching STOP before lease release");
    assert_eq!(factory.unload_invocations.load(Ordering::SeqCst), 1);
    let released_capacity = coordinator.remaining();
    assert_eq!(released_capacity.concurrency_permits_available, 8);
    assert_eq!(
        released_capacity.committed_memory_bytes_remaining,
        Some(1024)
    );
    coordinator
        .spawn_session(contender_request)
        .await
        .expect("checkout becomes available only after orphan teardown and STOP succeed");
    coordinator
        .cancel_session(contender_id, "orphan retention proof cleanup")
        .await
        .expect("clean up checkout contender");

    let store = Arc::new(InMemoryStore::default());
    let events = drain(&ledger_drain, store).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, LedgerEvent::Start(_)))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_)))
            .count(),
        2
    );
    std::fs::remove_dir_all(checkout).expect("remove orphan checkout fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_spawn_compensation_never_commits_ready_hook_for_loser() {
    let (ledger, ledger_drain) = ledger_pair();
    let ready_commits = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(ReadyHookFactory {
        inner: ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        ),
        ready_commits: Arc::clone(&ready_commits),
    });
    let create_calls = Arc::clone(&factory.inner.create_calls);
    let teardown_invocations = Arc::clone(&factory.inner.teardown_invocations);
    let unload_invocations = Arc::clone(&factory.inner.unload_invocations);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(8)
                .with_concurrency(8)
                .with_lifetime_spawns(8),
        ),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    let instance_id = instance(203);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("first spawn commits ready hook");
    assert_eq!(ready_commits.load(Ordering::SeqCst), 1);

    // Create a genuine second live session and inject it at the exact
    // post-factory/pre-registry boundary. A normal same-id call is rejected by
    // the earlier pending/live admission check and cannot prove this rollback.
    let duplicate_request = spawn_req(instance_id);
    let loser = factory
        .create(&duplicate_request)
        .await
        .expect("second factory create crosses the external side-effect boundary");
    factory.inner.hold_teardown.store(true, Ordering::SeqCst);
    let mut duplicate_future = Box::pin(
        coordinator.duplicate_insert_after_factory_create_for_test(duplicate_request, loser),
    );
    tokio::select! {
        result = &mut duplicate_future => panic!("duplicate rollback returned before blocked teardown: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(30)) => {}
    }
    assert_eq!(teardown_invocations.load(Ordering::SeqCst), 1);
    assert_eq!(
        coordinator.remaining().concurrency_permits_available,
        6,
        "winner and duplicate loser must both retain permits until loser teardown completes"
    );
    factory.inner.hold_teardown.store(false, Ordering::SeqCst);
    let duplicate = duplicate_future
        .await
        .expect_err("factory-created loser is rejected by atomic registry insertion");
    assert!(matches!(duplicate, SwarmError::DuplicateInstance(id) if id == instance_id));
    assert_eq!(create_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        ready_commits.load(Ordering::SeqCst),
        1,
        "duplicate loser must be compensated without publishing its ready hook"
    );
    assert_eq!(teardown_invocations.load(Ordering::SeqCst), 1);
    assert_eq!(unload_invocations.load(Ordering::SeqCst), 1);

    coordinator
        .cancel_session(instance_id, "ready-hook-test-cleanup")
        .await
        .expect("clean up winning session");
    assert_eq!(teardown_invocations.load(Ordering::SeqCst), 2);
    assert_eq!(unload_invocations.load(Ordering::SeqCst), 2);
    let store = Arc::new(InMemoryStore::default());
    let events = drain(&ledger_drain, store).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, LedgerEvent::Start(_)))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_)))
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_duplicate_cleanup_retains_permit_and_memory_until_retry_succeeds() {
    let (ledger, _ledger_drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(8)
                .with_concurrency(2)
                .with_lifetime_spawns(8)
                // Winner 256 + duplicate 512 exactly fill the ceiling; zero would be
                // unestimated, which a configured ceiling rejects.
                .with_committed_memory_ceiling(768),
        ),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    let instance_id = instance(206);
    coordinator
        .spawn_session(spawn_req(instance_id).with_committed_memory_bytes(256))
        .await
        .expect("winner occupies one concurrency permit");

    let duplicate_request = spawn_req(instance_id).with_committed_memory_bytes(512);
    let loser = factory
        .create(&duplicate_request)
        .await
        .expect("duplicate loser crosses the factory side-effect boundary");
    factory.fail_teardown_remaining.store(1, Ordering::SeqCst);
    let cleanup_error = coordinator
        .duplicate_insert_after_factory_create_for_test(duplicate_request, loser)
        .await
        .expect_err("first duplicate teardown attempt is injected to fail");
    assert!(
        cleanup_error
            .to_string()
            .contains("injected retryable teardown failure"),
        "duplicate rollback must expose the retryable cleanup error: {cleanup_error}"
    );

    let pending = coordinator.remaining();
    assert_eq!(
        pending.concurrency_permits_available, 0,
        "winner and pending duplicate cleanup must retain both permits"
    );
    assert_eq!(
        pending.committed_memory_bytes_remaining,
        Some(0),
        "pending duplicate cleanup must retain its committed-memory reservation"
    );

    coordinator
        .retry_pending_orphan_cleanups()
        .await
        .expect("retry completes duplicate teardown and matching STOP");
    let released = coordinator.remaining();
    assert_eq!(released.concurrency_permits_available, 1);
    assert_eq!(released.committed_memory_bytes_remaining, Some(512));

    coordinator
        .cancel_session(instance_id, "duplicate capacity retention test cleanup")
        .await
        .expect("clean up winning session");
    assert_eq!(coordinator.remaining().concurrency_permits_available, 2);
}

/// A refused session whose START the ledger does not know is ended like any other. It gives its
/// permit and its memory back, and no STOP is made up for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_session_without_a_start_is_torn_down_and_gives_its_capacity_back() {
    let (ledger, ledger_drain) = ledger_pair();
    let (other_ledger, _other_drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let unknown_to_the_ledger = ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        other_ledger,
    );
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(8)
                .with_concurrency(2)
                .with_lifetime_spawns(8)
                .with_committed_memory_ceiling(768),
        ),
        factory.clone(),
        sink.clone(),
        ledger,
    );
    let instance_id = instance(207);
    coordinator
        .spawn_session(spawn_req(instance_id).with_committed_memory_bytes(256))
        .await
        .expect("the first session starts");

    let request = spawn_req(instance_id).with_committed_memory_bytes(512);
    let loser = unknown_to_the_ledger
        .create(&request)
        .await
        .expect("create the duplicate");
    let loser_uuid = loser.process_record_id.as_uuid();
    let cancelled = loser.cancel.clone();
    unknown_to_the_ledger
        .fail_teardown_remaining
        .store(1, Ordering::SeqCst);
    let error = coordinator
        .duplicate_insert_after_factory_create_for_test(request, loser)
        .await
        .expect_err("the first teardown fails");
    assert!(
        error.to_string().contains("injected retryable teardown failure"),
        "{error}"
    );
    assert!(cancelled.is_cancelled());
    let held = coordinator.remaining();
    assert_eq!(held.concurrency_permits_available, 0);
    assert_eq!(held.committed_memory_bytes_remaining, Some(0));

    coordinator
        .retry_pending_orphan_cleanups()
        .await
        .expect("the second teardown ends the refused session");
    assert_eq!(
        unknown_to_the_ledger.unload_invocations.load(Ordering::SeqCst),
        1
    );
    let released = coordinator.remaining();
    assert_eq!(released.concurrency_permits_available, 1);
    assert_eq!(released.committed_memory_bytes_remaining, Some(512));
    assert_eq!(sink.count_of(SwarmFrEventId::ResourceEvicted), 1);
    coordinator
        .retry_pending_orphan_cleanups()
        .await
        .expect("nothing is pending any more");
    assert_eq!(
        unknown_to_the_ledger
            .teardown_invocations
            .load(Ordering::SeqCst),
        2
    );

    coordinator
        .cancel_session(instance_id, "test cleanup")
        .await
        .expect("end the first session");
    let rows = drain(&ledger_drain, Arc::new(InMemoryStore::default())).await;
    assert!(rows.iter().all(|row| row.process_uuid() != loser_uuid));
    assert_eq!(count_start_stop(&rows), (1, 1));
}

/// A refused session may carry the lifecycle of another START. Its end proves nothing about that
/// process, so the START stays open and dropping the lifecycle writes no STOP either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_session_with_the_lifecycle_of_another_start_leaves_that_start_open() {
    let (ledger, ledger_drain) = ledger_pair();
    let (other_ledger, _other_drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let unknown_to_the_ledger = ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        other_ledger,
    );
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(4).with_concurrency(2)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger.clone(),
    );
    let instance_id = instance(209);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .expect("the first session starts");

    let request = spawn_req(instance_id);
    let mut loser = unknown_to_the_ledger
        .create(&request)
        .await
        .expect("create the duplicate");
    let foreign = ProcessStart::new(ProcessEngineKind::HelperSubprocess, "another-process", None);
    let foreign_uuid = foreign.process_uuid;
    assert_ne!(foreign_uuid, loser.process_record_id.as_uuid());
    loser.ledger_lifecycle = Some(Arc::new(
        ledger
            .try_reserve_lifecycles(1)
            .expect("reserve the lifecycle")
            .remove(0)
            .begin(foreign)
            .expect("begin the other START"),
    ));
    coordinator
        .duplicate_insert_after_factory_create_for_test(request, loser)
        .await
        .expect_err("the duplicate is refused");
    coordinator
        .retry_pending_orphan_cleanups()
        .await
        .expect("the refused session has ended");
    coordinator
        .cancel_session(instance_id, "test cleanup")
        .await
        .expect("end the first session");

    let rows = drain(&ledger_drain, Arc::new(InMemoryStore::default())).await;
    let of_the_other: Vec<_> = rows.iter().filter(|row| row.process_uuid() == foreign_uuid).collect();
    assert!(
        matches!(of_the_other.as_slice(), [LedgerEvent::Start(_)]),
        "only its START: {of_the_other:?}"
    );
}

/// Two callers may see the same orphan as pending. The one that comes too late has nothing to report.
#[tokio::test]
async fn an_orphan_that_another_caller_finished_is_no_error() {
    let (ledger, _ledger_drain) = ledger_pair();
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        Arc::new(ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    coordinator
        .retry_orphan_if_pending_for_test(uuid::Uuid::now_v7())
        .await
        .expect("a finished orphan is not in the list any more");
}

/// The STOP of a refused session names why it was refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_whose_spawned_event_is_refused_is_not_stored_as_a_duplicate() {
    struct RefuseSpawnedSink;
    impl SwarmEventSink for RefuseSpawnedSink {
        fn emit(&self, event: SwarmEvent) -> Result<(), String> {
            match event {
                SwarmEvent::SessionSpawned { .. } => Err("injected SessionSpawned refusal".into()),
                _ => Ok(()),
            }
        }
    }
    let (ledger, ledger_drain) = ledger_pair();
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1).with_concurrency(1)),
        Arc::new(ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        )),
        Arc::new(RefuseSpawnedSink),
        ledger,
    );
    let error = coordinator
        .spawn_session(spawn_req(instance(208)))
        .await
        .expect_err("the start is refused with its event");
    assert!(
        error.to_string().contains("injected SessionSpawned refusal"),
        "{error}"
    );
    let rows = drain(&ledger_drain, Arc::new(InMemoryStore::default())).await;
    let reasons: Vec<_> = rows
        .iter()
        .filter_map(|row| match row {
            LedgerEvent::Stop(stop) => stop.stop_reason.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(reasons, vec!["session_spawned_event_persistence_failed"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_orphan_holds_back_neither_an_expired_lease_nor_the_other_orphans() {
    const OTHER_ORPHANS: usize = 6;
    let (ledger, _ledger_drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(16)
                .with_concurrency(16)
                .with_lifetime_spawns(16),
        )
        .with_lease_ttl(Duration::from_secs(60))
        .with_reaper_scan_interval(Duration::from_millis(10)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    let winner = instance(208);
    coordinator
        .spawn_session(spawn_req(winner))
        .await
        .expect("the winner of every duplicate insert");

    // Each orphan fails its first teardown. Afterwards the stuck one never ends a teardown again and
    // the others succeed.
    let stuck_attempts = Arc::new(AtomicUsize::new(0));
    for index in 0..=OTHER_ORPHANS {
        let stuck = index == 0;
        let request = spawn_req(winner);
        let mut loser = factory
            .create(&request)
            .await
            .expect("the loser crosses the factory boundary");
        let teardown = loser.teardown.clone();
        let attempts = if stuck {
            Arc::clone(&stuck_attempts)
        } else {
            Arc::new(AtomicUsize::new(0))
        };
        loser.teardown = Arc::new(move || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let teardown = teardown.clone();
            Box::pin(async move {
                if attempt == 0 {
                    return Err(SwarmError::Internal("injected first failure".into()));
                }
                if stuck {
                    std::future::pending::<()>().await;
                }
                teardown().await
            })
        });
        coordinator
            .duplicate_insert_after_factory_create_for_test(request, loser)
            .await
            .expect_err("the first teardown of every orphan fails");
    }
    let timed = instance(209);
    coordinator
        .spawn_session(spawn_req(timed).with_time_box(Duration::from_millis(30)))
        .await
        .expect("the session whose lease expires");
    assert_eq!(
        coordinator.remaining().concurrency_permits_available,
        16 - 2 - 1 - OTHER_ORPHANS
    );

    // One attempt of the stuck orphan lasts five seconds, so whatever waits for it is too late here.
    coordinator.start_reaper();
    let ended = tokio::time::timeout(Duration::from_secs(4), async {
        while coordinator.session_state(timed).is_some()
            || coordinator.remaining().concurrency_permits_available != 16 - 2
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    coordinator.stop_reaper();
    assert!(
        ended.is_ok(),
        "the lease and the other orphans must end while one orphan is stuck: lease open {}, permits {}",
        coordinator.session_state(timed).is_some(),
        coordinator.remaining().concurrency_permits_available
    );
    assert_eq!(
        stuck_attempts.load(Ordering::SeqCst),
        2,
        "the stuck orphan was in its second attempt all the time"
    );
    assert!(
        coordinator.session_state(winner).is_some(),
        "a session with a valid lease stays"
    );
}

#[tokio::test]
async fn the_withdrawal_of_a_validator_login_is_bounded_and_can_be_repeated() {
    use super::coordinator::await_session_revocation;

    let bound = Duration::from_millis(20);
    let hanging = std::future::pending::<Result<(), &str>>();
    let late = tokio::time::timeout(
        Duration::from_secs(10),
        await_session_revocation(bound, hanging),
    )
    .await
    .expect("the wait ends at its limit")
    .expect_err("a withdrawal without an answer keeps the clean-up open");
    assert!(
        late.to_string().contains("exceeded 20ms and remains pending"),
        "{late}"
    );

    let bound = Duration::from_secs(10);
    let refused = await_session_revocation(bound, async { Err("refused") })
        .await
        .expect_err("a failed withdrawal keeps the clean-up open");
    assert!(
        refused.to_string().contains("revocation remains pending"),
        "{refused}"
    );
    await_session_revocation(bound, async { Ok::<(), &str>(()) })
        .await
        .expect("the repeat closes it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_insert_transfers_capacity_before_spawn_future_cancellation() {
    let (ledger, _ledger_drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(1)
                .with_concurrency(1)
                .with_lifetime_spawns(1)
                .with_committed_memory_ceiling(512),
        ),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));

    let instance_id = instance(207);
    let request = spawn_req(instance_id).with_committed_memory_bytes(512);
    let live = factory
        .create(&request)
        .await
        .expect("factory creates the session for the insertion handoff seam");
    let insertion = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .successful_insert_ownership_handoff_for_test(request, live)
                .await
        })
    };
    // Bounded deadline poll (5 ms x 200): bare yields can finish before a worker polls the
    // spawned seam. A seam that returned early is surfaced with its result.
    for _ in 0..200 {
        if coordinator.session_state(instance_id).is_some() || insertion.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    if coordinator.session_state(instance_id).is_none() {
        let seam = if insertion.is_finished() {
            match insertion.await {
                Ok(Ok(id)) => format!("returned Ok({id:?})"),
                Ok(Err(error)) => format!("returned Err({error})"),
                Err(join) => format!("join error: {join}"),
            }
        } else {
            "still pending after 1 s".to_owned()
        };
        panic!("test seam must reach successful registry insertion before cancellation; seam: {seam}");
    }
    let inserted = coordinator.remaining();
    assert_eq!(inserted.concurrency_permits_available, 0);
    assert_eq!(inserted.committed_memory_bytes_remaining, Some(0));

    insertion.abort();
    let _ = insertion.await;
    let after_abort = coordinator.remaining();
    assert_eq!(
        after_abort.concurrency_permits_available, 0,
        "registry handle remains the sole permit owner after spawn future abort"
    );
    assert_eq!(
        after_abort.committed_memory_bytes_remaining,
        Some(0),
        "disarmed outer guard cannot release registry-owned memory on abort"
    );

    coordinator
        .cancel_session(
            instance_id,
            "successful insertion ownership handoff cleanup",
        )
        .await
        .expect("terminal cleanup releases registry-owned capacity");
    let released = coordinator.remaining();
    assert_eq!(released.concurrency_permits_available, 1);
    assert_eq!(released.committed_memory_bytes_remaining, Some(512));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_cleanup_waits_for_in_progress_ready_hook_publication_fence() {
    let (ledger, _drain) = ledger_pair();
    let hook_entered = Arc::new(AtomicBool::new(false));
    let release_hook = Arc::new(AtomicBool::new(false));
    let ready_commits = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(BlockingReadyHookFactory {
        inner: ControllableFactory::new(
            FactoryBehavior::Succeed,
            Duration::from_millis(1),
            ledger.clone(),
        ),
        hook_entered: Arc::clone(&hook_entered),
        release_hook: Arc::clone(&release_hook),
        ready_commits: Arc::clone(&ready_commits),
    });
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(8)
                .with_concurrency(8)
                .with_lifetime_spawns(8),
        ),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(206);
    let spawn = {
        let coordinator = Arc::clone(&coordinator);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(coordinator.spawn_session(spawn_req(instance_id)))
        })
    };
    for _ in 0..100 {
        if hook_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let hook_was_entered = hook_entered.load(Ordering::SeqCst);
    if !hook_was_entered {
        release_hook.store(true, Ordering::SeqCst);
        let _ = spawn.await;
        panic!("ready hook must enter before the concurrent terminal probe");
    }
    let complete = {
        let coordinator = Arc::clone(&coordinator);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(coordinator.complete_session(instance_id))
        })
    };
    tokio::time::sleep(Duration::from_millis(25)).await;
    let terminal_waited_for_publication = !complete.is_finished();
    release_hook.store(true, Ordering::SeqCst);
    spawn
        .await
        .expect("spawn task joins")
        .expect("Ready publication commits before terminal cleanup acquires the fence");
    complete
        .await
        .expect("completion task joins")
        .expect("terminal cleanup succeeds after Ready publication releases the fence");
    assert!(
        terminal_waited_for_publication,
        "terminal cleanup must wait on the same registry fence as Ready publication"
    );
    assert_eq!(ready_commits.load(Ordering::SeqCst), 1);
    assert_eq!(
        coordinator.session_state(instance_id),
        None,
        "terminal cleanup removes the published session exactly once"
    );
}

/// The read-only `live_instances_in_swarm` accessor enumerates EXACTLY the live
/// instances registered under a swarm — including manually-spawned ones — and
/// excludes other swarms, ungrouped sessions, terminal sessions, blank queries,
/// and unknown swarms. This is the authoritative source the calendar teardown
/// uses to cancel ALL sessions in a swarm.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_instances_in_swarm_enumerates_all_live_and_excludes_terminal_and_other_swarms() {
    use std::collections::HashSet;

    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());
    let budget = RunBudget::defaulted(16)
        .with_concurrency(16)
        .with_lifetime_spawns(16);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        sink,
        ledger,
    );

    // Three sessions in alpha, one in beta, one ungrouped.
    let a1 = instance(1);
    let a2 = instance(2);
    let a3 = instance(3);
    let b1 = instance(4);
    let u1 = instance(5);
    for (iid, swarm) in [
        (a1, Some("swarm-alpha")),
        (a2, Some("swarm-alpha")),
        (a3, Some("swarm-alpha")),
        (b1, Some("swarm-beta")),
    ] {
        let mut req = spawn_req(iid);
        if let Some(s) = swarm {
            req = req.with_swarm(s);
        }
        coordinator.spawn_session(req).await.unwrap();
    }
    coordinator.spawn_session(spawn_req(u1)).await.unwrap(); // ungrouped

    let alpha: HashSet<_> = coordinator
        .live_instances_in_swarm("swarm-alpha")
        .into_iter()
        .collect();
    assert_eq!(
        alpha,
        HashSet::from([a1, a2, a3]),
        "all three alpha sessions"
    );
    assert_eq!(
        coordinator.live_instances_in_swarm("swarm-beta"),
        vec![b1],
        "exactly the one beta session"
    );

    // Blank query and unknown swarm both return empty — a teardown must never
    // fan out to ungrouped or unrelated sessions.
    assert!(coordinator.live_instances_in_swarm("").is_empty());
    assert!(coordinator.live_instances_in_swarm("   ").is_empty());
    assert!(coordinator
        .live_instances_in_swarm("swarm-unknown")
        .is_empty());

    // Cancelling a2 makes it terminal -> the accessor drops it (no dead id).
    coordinator
        .cancel_session(a2, "test_teardown")
        .await
        .unwrap();
    let alpha_after: HashSet<_> = coordinator
        .live_instances_in_swarm("swarm-alpha")
        .into_iter()
        .collect();
    assert_eq!(
        alpha_after,
        HashSet::from([a1, a3]),
        "terminal session excluded after cancel"
    );
}

// ===========================================================================
// RANK-6: cold-start admission bounds SIMULTANEOUS boots below run-concurrency.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_budget_rejects_no_overcommit_before_factory_create() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_committed_memory_ceiling(1024);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        sink.clone(),
        ledger,
    );

    coordinator
        .spawn_session(spawn_req(instance(1)).with_committed_memory_bytes(768))
        .await
        .unwrap();

    let calls_before = factory.create_calls.load(Ordering::SeqCst);
    let err = coordinator
        .spawn_session(spawn_req(instance(2)).with_committed_memory_bytes(512))
        .await
        .unwrap_err();
    match err {
        SwarmError::BudgetExhausted { dimension } => {
            assert_eq!(dimension, "committed_memory");
        }
        other => panic!("expected committed-memory BudgetExhausted, got {other}"),
    }
    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        calls_before,
        "memory admission must reject before factory.create so no model/VM boot starts"
    );
    assert!(sink.events().iter().any(|event| matches!(
        event,
        super::events::SwarmEvent::SpawnRejected { reason, .. }
            if reason == "budget:committed_memory"
    )));
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_reservation_releases_on_terminal_teardown() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(2)
        .with_concurrency(2)
        .with_committed_memory_ceiling(1024);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        sink,
        ledger,
    );

    let first = instance(10);
    coordinator
        .spawn_session(spawn_req(first).with_committed_memory_bytes(1024))
        .await
        .unwrap();
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(0)
    );

    coordinator
        .cancel_session(first, "memory-release-test")
        .await
        .unwrap();
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024),
        "terminal teardown must return the committed-memory reservation"
    );

    coordinator
        .spawn_session(spawn_req(instance(11)).with_committed_memory_bytes(1024))
        .await
        .unwrap();
}

#[test]
fn rank6_committed_memory_budget_serde_accepts_legacy_snapshots() {
    let budget: RunBudget = serde_json::from_value(serde_json::json!({
        "max_concurrent": 4,
        "max_concurrent_cold_starts": 2,
        "max_lifetime_spawns": 99,
        "max_total_tokens": null,
        "max_total_cost_micros": null
    }))
    .expect("legacy RunBudget without committed-memory field must decode");
    assert_eq!(budget.max_committed_memory_bytes, None);

    let remaining: super::ids::BudgetRemaining = serde_json::from_value(serde_json::json!({
        "concurrency_permits_available": 1,
        "lifetime_spawns_remaining": 2,
        "tokens_remaining": null,
        "cost_micros_remaining": null,
        "exhausted": false
    }))
    .expect("legacy BudgetRemaining without committed-memory field must decode");
    assert_eq!(remaining.committed_memory_bytes_remaining, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_ceiling_rejects_unestimated_spawn_before_factory_create() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(1)
        .with_concurrency(1)
        .with_committed_memory_ceiling(1024);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    let err = coordinator
        .spawn_session(spawn_req(instance(20)))
        .await
        .unwrap_err();
    match err {
        SwarmError::BudgetExhausted { dimension } => {
            assert_eq!(dimension, "committed_memory_unestimated");
        }
        other => panic!("expected unestimated committed-memory refusal, got {other}"),
    }
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_ceiling_allows_cloud_without_host_estimate() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(1)
        .with_concurrency(1)
        .with_committed_memory_ceiling(1);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    coordinator
        .spawn_session(
            spawn_req(instance(21)).with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o"),
        )
        .await
        .expect("cloud request does not reserve host committed memory");

    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        1,
        "cloud admission should reach the factory even without a host-memory estimate"
    );
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1),
        "cloud session leaves the local committed-memory budget untouched"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_saturated_local_budget_still_allows_cloud() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(2)
        .with_concurrency(2)
        .with_committed_memory_ceiling(1024);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    coordinator
        .spawn_session(spawn_req(instance(30)).with_committed_memory_bytes(1024))
        .await
        .expect("local session saturates committed-memory budget");
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(0)
    );

    coordinator
        .spawn_session(
            spawn_req(instance(31)).with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o"),
        )
        .await
        .expect("cloud request must bypass local committed-memory saturation");

    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        2,
        "both local and cloud spawns should reach the factory"
    );
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(0),
        "cloud spawn does not consume additional committed memory"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_ceiling_ignores_a_memory_estimate_on_a_cloud_request() {
    const ESTIMATE: u64 = 8 * 1024 * 1024 * 1024;
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(1)
        .with_concurrency(1)
        .with_committed_memory_ceiling(1024);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    // The same estimate on a local request is over the ceiling.
    let err = coordinator
        .spawn_session(spawn_req(instance(33)).with_committed_memory_bytes(ESTIMATE))
        .await
        .expect_err("a local request over the ceiling is refused");
    match err {
        SwarmError::BudgetExhausted { dimension } => assert_eq!(dimension, "committed_memory"),
        other => panic!("expected committed-memory BudgetExhausted, got {other}"),
    }
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 0);

    coordinator
        .spawn_session(
            spawn_req(instance(34))
                .with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o")
                .with_committed_memory_bytes(ESTIMATE),
        )
        .await
        .expect("a cloud request is not measured against the memory of this host");
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024),
        "a cloud session reserves no host memory, whatever estimate it carries"
    );
}

/// Local starts fail and cloud starts succeed. A start of the `held` provider stays in the factory
/// until the test releases it.
struct ProviderSplitFactory {
    held: Option<ProviderKind>,
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
    local: ControllableFactory,
    cloud: ControllableFactory,
}

#[async_trait]
impl ModelSessionFactory for ProviderSplitFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        if request.provider == self.held {
            self.arrived.notify_one();
            tokio::time::timeout(Duration::from_secs(60), self.release.notified())
                .await
                .expect("the test releases the held start");
        }
        match request.provider {
            Some(ProviderKind::ByokCloud) => self.cloud.create(request).await,
            _ => self.local.create(request).await,
        }
    }
}

/// Both orders, each made certain by signals: the local start fails while the cloud start is still in
/// the factory, and the local start, already in the factory, fails after the cloud session is registered.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_local_start_does_not_disturb_a_cloud_start_at_the_same_time() {
    for cloud_is_held in [true, false] {
        let (ledger, _drain) = ledger_pair();
        let part =
            |behavior| ControllableFactory::new(behavior, Duration::from_millis(1), ledger.clone());
        let factory = Arc::new(ProviderSplitFactory {
            held: cloud_is_held.then_some(ProviderKind::ByokCloud),
            arrived: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            local: part(FactoryBehavior::AlwaysFail),
            cloud: part(FactoryBehavior::Succeed),
        });
        let budget = RunBudget::defaulted(2)
            .with_concurrency(2)
            .with_cold_start_concurrency(2);
        let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
            SwarmConfig::new(budget),
            factory.clone(),
            Arc::new(RecordingSwarmSink::new()),
            ledger.clone(),
        );

        let cloud_id = instance(2);
        let local = coordinator.spawn_session(spawn_req(instance(1)));
        let cloud = coordinator.spawn_session(
            spawn_req(cloud_id).with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o"),
        );
        let (held, other) = if cloud_is_held {
            (cloud, local)
        } else {
            (local, cloud)
        };
        // The other start runs from its beginning to its end while the held one is in the factory.
        let whole_other_start = async {
            tokio::time::timeout(Duration::from_secs(10), factory.arrived.notified())
                .await
                .expect("the held start is in the factory");
            let other = tokio::time::timeout(Duration::from_secs(10), other)
                .await
                .expect("the other start does not wait for the held one");
            let registered = (!cloud_is_held).then_some(ModelSessionState::Ready);
            assert_eq!(
                coordinator.session_state(cloud_id),
                registered,
                "cloud start held: {cloud_is_held}"
            );
            factory.release.notify_one();
            other
        };
        let (held, other) = tokio::join!(held, whole_other_start);
        let (local, cloud) = if cloud_is_held {
            (other, held)
        } else {
            (held, other)
        };

        match local {
            Err(SwarmError::FactoryFailed(message)) => {
                assert_eq!(message, factory.local.fail_message)
            }
            other => panic!("expected the failure of the local factory, got {other:?}"),
        }
        let cloud = cloud.expect("the cloud start is live");
        assert_eq!(
            coordinator.session_state(cloud),
            Some(ModelSessionState::Ready)
        );
        assert_eq!(coordinator.live_session_count(), 1);
        assert_eq!(
            coordinator.remaining().concurrency_permits_available,
            1,
            "only the cloud session holds a place; the failed local start gave its place back"
        );

        coordinator
            .cancel_session(cloud, "test_cancel")
            .await
            .expect("cancel the cloud session");
        assert_eq!(coordinator.live_session_count(), 0);
        assert_eq!(coordinator.remaining().concurrency_permits_available, 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_provider_split_still_honors_global_token_budget_for_cloud() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(1)
        .with_concurrency(1)
        .with_token_ceiling(1)
        .with_committed_memory_ceiling(1024);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    coordinator.record_usage(1, 0);
    let err = coordinator
        .spawn_session(
            spawn_req(instance(32)).with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o"),
        )
        .await
        .expect_err("global token exhaustion still blocks cloud");

    match err {
        SwarmError::BudgetExhausted { dimension } => assert_eq!(dimension, "tokens"),
        other => panic!("expected token BudgetExhausted, got {other}"),
    }
    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        0,
        "global token exhaustion rejects before factory.create"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_reservation_releases_on_factory_failure() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::AlwaysFail,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(1)
        .with_concurrency(1)
        .with_committed_memory_ceiling(1024);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    let err = coordinator
        .spawn_session(spawn_req(instance(21)).with_committed_memory_bytes(512))
        .await
        .unwrap_err();
    assert!(matches!(err, SwarmError::FactoryFailed(_)));
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024),
        "factory failure must roll back the pre-factory memory reservation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rank6_committed_memory_and_lifetime_release_when_spawn_future_is_aborted_before_insert() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_secs(30),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_lifetime_spawns(4)
        .with_committed_memory_ceiling(1024);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));

    let coordinator_for_task = coordinator.clone();
    let task = tokio::spawn(async move {
        coordinator_for_task
            .spawn_session(spawn_req(instance(28)).with_committed_memory_bytes(1024))
            .await
    });

    for _ in 0..100 {
        if factory.create_calls.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        1,
        "spawn must have crossed reservation and entered factory.create before abort"
    );
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(0),
        "the in-flight spawn owns the full committed-memory reservation before abort"
    );

    task.abort();
    let join_error = task.await.expect_err("spawn task should be cancelled");
    assert!(
        join_error.is_cancelled(),
        "expected cancellation join error, got {join_error}"
    );

    let remaining = coordinator.remaining();
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(
        remaining.committed_memory_bytes_remaining,
        Some(1024),
        "aborting before registry insertion must release committed memory"
    );
    assert_eq!(
        remaining.lifetime_spawns_remaining, 4,
        "aborting before registry insertion must roll back lifetime admission"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_reservation_rolls_back_on_lifetime_and_concurrency_refusals() {
    let (ledger_a, _drain_a) = ledger_pair();
    let factory_a = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger_a.clone(),
    ));
    let lifetime_budget = RunBudget::defaulted(1)
        .with_concurrency(1)
        .with_lifetime_spawns(0)
        .with_committed_memory_ceiling(1024);
    let lifetime_coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(lifetime_budget),
        factory_a.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger_a,
    );
    let lifetime_err = lifetime_coordinator
        .spawn_session(spawn_req(instance(22)).with_committed_memory_bytes(512))
        .await
        .unwrap_err();
    assert!(matches!(
        lifetime_err,
        SwarmError::LifetimeSpawnCeilingReached { .. }
    ));
    assert_eq!(factory_a.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        lifetime_coordinator
            .remaining()
            .committed_memory_bytes_remaining,
        Some(1024)
    );

    let (ledger_b, _drain_b) = ledger_pair();
    let factory_b = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger_b.clone(),
    ));
    let concurrency_budget = RunBudget::defaulted(2)
        .with_concurrency(1)
        .with_committed_memory_ceiling(1024);
    let concurrency_coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(concurrency_budget),
        factory_b.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger_b,
    );
    concurrency_coordinator
        .spawn_session(spawn_req(instance(23)).with_committed_memory_bytes(512))
        .await
        .unwrap();
    let calls_before = factory_b.create_calls.load(Ordering::SeqCst);
    let concurrency_err = concurrency_coordinator
        .spawn_session(spawn_req(instance(24)).with_committed_memory_bytes(256))
        .await
        .unwrap_err();
    assert!(matches!(
        concurrency_err,
        SwarmError::ConcurrencyCapReached { .. }
    ));
    assert_eq!(factory_b.create_calls.load(Ordering::SeqCst), calls_before);
    assert_eq!(
        concurrency_coordinator
            .remaining()
            .committed_memory_bytes_remaining,
        Some(512),
        "concurrency refusal must release the second request's reservation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rank6_committed_memory_duplicate_loser_releases_reservation() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(40),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(2)
        .with_concurrency(2)
        .with_committed_memory_ceiling(1024);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let iid = instance(25);
    let mut js = JoinSet::new();
    for _ in 0..2 {
        let coordinator = coordinator.clone();
        js.spawn(async move {
            coordinator
                .spawn_session(spawn_req(iid).with_committed_memory_bytes(512))
                .await
        });
    }
    let mut ok = 0;
    let mut duplicate = 0;
    while let Some(joined) = js.join_next().await {
        match joined.expect("join duplicate spawn task") {
            Ok(_) => ok += 1,
            Err(SwarmError::DuplicateInstance(_)) => duplicate += 1,
            Err(other) => panic!("unexpected duplicate-race result: {other}"),
        }
    }

    assert_eq!(ok, 1);
    assert_eq!(duplicate, 1);
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(512),
        "only the winning live session may retain a memory reservation"
    );
    coordinator.drain_all().await.unwrap();
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rank6_committed_memory_reaper_releases_reservation() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(1)
        .with_concurrency(1)
        .with_committed_memory_ceiling(1024);
    let config = SwarmConfig::new(budget)
        .with_lease_ttl(Duration::from_millis(40))
        .with_reaper_scan_interval(Duration::from_millis(20));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    coordinator.start_reaper();
    coordinator
        .spawn_session(spawn_req(instance(26)).with_committed_memory_bytes(1024))
        .await
        .unwrap();
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(0)
    );

    tokio::time::sleep(Duration::from_millis(180)).await;

    coordinator.stop_reaper();
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024),
        "lease reaper must return the live session's memory reservation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rank6_committed_memory_concurrent_reservations_never_overcommit() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(40),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(16)
        .with_concurrency(16)
        .with_committed_memory_ceiling(1024);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));

    let n = 8usize;
    let mut js = JoinSet::new();
    for i in 0..n {
        let coordinator = coordinator.clone();
        js.spawn(async move {
            coordinator
                .spawn_session(spawn_req(instance(100 + i as u32)).with_committed_memory_bytes(512))
                .await
        });
    }
    let mut accepted = 0;
    let mut memory_refused = 0;
    while let Some(joined) = js.join_next().await {
        match joined.expect("join concurrent reservation task") {
            Ok(_) => accepted += 1,
            Err(SwarmError::BudgetExhausted { dimension }) if dimension == "committed_memory" => {
                memory_refused += 1;
            }
            Err(other) => panic!("unexpected concurrent reservation result: {other}"),
        }
    }
    assert!(
        accepted <= 2,
        "accepted {accepted} would exceed 1024/512 cap"
    );
    assert_eq!(accepted + memory_refused, n);
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024 - (accepted as u64 * 512))
    );
    coordinator.drain_all().await.unwrap();
    assert_eq!(
        coordinator.remaining().committed_memory_bytes_remaining,
        Some(1024)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rank6_cold_start_bound_throttles_concurrent_boots_below_run_concurrency() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(40),
        ledger.clone(),
    ));
    let peak = factory.peak_in_flight.clone();
    let sink = Arc::new(RecordingSwarmSink::new());

    // Run-concurrency is WIDE (16) so it never bottlenecks; the cold-start bound
    // is 2, so at most 2 boots run simultaneously even under a burst of admitted
    // spawns (the boot/networking layer is the scale wall, not the running count).
    let budget = RunBudget::defaulted(16)
        .with_concurrency(16)
        .with_lifetime_spawns(64)
        .with_cold_start_concurrency(2);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        sink.clone(),
        ledger,
    ));

    // Fire 8 parallel spawns. All are ADMITTED by run-concurrency, but they QUEUE
    // on the cold-start bound, so boots happen at most 2 at a time -- none rejected
    // (this is what distinguishes cold-start admission from the concurrency cap).
    let n = 8usize;
    let mut js = JoinSet::new();
    let accepted = Arc::new(AtomicUsize::new(0));
    for i in 0..n {
        let c = coordinator.clone();
        let acc = accepted.clone();
        js.spawn(async move {
            if c.spawn_session(spawn_req(instance(i as u32))).await.is_ok() {
                acc.fetch_add(1, Ordering::SeqCst);
            }
        });
    }
    while js.join_next().await.is_some() {}

    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "cold-start bound must cap simultaneous boots at 2; saw peak {}",
        peak.load(Ordering::SeqCst)
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        n,
        "all spawns are admitted (queued on the boot bound, not rejected)"
    );
}

// ===========================================================================
// MT-206: the limits that a person set.
// ===========================================================================

#[test]
fn mt206_set_limits_apply_unset_limits_keep_defaults_and_junk_is_refused() {
    let built = RunBudget::defaulted(4);
    let none = PersonRunLimits::from_settings_state(&serde_json::json!({ "settings": {} })).unwrap();
    assert_eq!(none.applied_to(built), built, "no stored limit changes nothing");

    let set = PersonRunLimits::from_settings_state(&serde_json::json!({ "settings": {
        "swarm_model_sessions_max_concurrent": 2,
        "swarm_max_concurrent_cold_starts": 1,
        "swarm_max_lifetime_spawns": u64::MAX,
        "swarm_max_total_tokens": 500,
        "swarm_max_total_cost_micros": 700,
        "swarm_max_committed_memory_bytes": 900
    }}))
    .unwrap()
    .applied_to(built);
    assert_eq!(set.max_concurrent, 2);
    assert_eq!(set.max_concurrent_cold_starts, 1);
    assert!(set.refuse_saturated_cold_start);
    assert_eq!(set.max_lifetime_spawns, built.max_lifetime_spawns, "the loop cap cannot be raised");
    assert_eq!(set.max_total_tokens, Some(500));
    assert_eq!(set.max_total_cost_micros, Some(700));
    assert_eq!(set.max_committed_memory_bytes, Some(900));

    assert_eq!(
        PersonRunLimits::from_settings_state(
            &serde_json::json!({ "settings": { "swarm_max_total_tokens": "many" } })
        ),
        Err("swarm_max_total_tokens")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mt206_work_unit_ceiling_refuses_another_work_unit_until_teardown() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_work_unit_ceiling(1);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let launch = |i: u32, mt: &str| spawn_req(instance(i)).with_wp("WP-TEST").with_mt(mt);

    let first = instance(60);
    coordinator
        .spawn_session(spawn_req(first).with_wp("WP-TEST").with_mt("MT-1"))
        .await
        .expect("the first work unit fits");
    coordinator
        .spawn_session(launch(61, "MT-1"))
        .await
        .expect("a second lane of the same work unit fits");
    let refused = coordinator.spawn_session(launch(62, "MT-2")).await.unwrap_err();
    assert!(matches!(refused, SwarmError::BudgetExhausted { dimension } if dimension == "work_units"));
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn mt206_cost_limit_refuses_paid_cloud_and_memory_limit_charges_model_files() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let model = tempfile::NamedTempFile::new().expect("model file");
    std::fs::write(model.path(), [0u8; 20]).expect("model bytes");
    let artifact = model.path().to_string_lossy().into_owned();
    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_cost_ceiling(1_000)
        .with_committed_memory_ceiling(30);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let local = |i: u32| spawn_req(instance(i)).with_local_artifact(artifact.clone(), "sha");

    let cloud = coordinator
        .spawn_session(
            spawn_req(instance(63)).with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o"),
        )
        .await
        .unwrap_err();
    assert!(matches!(cloud, SwarmError::BudgetExhausted { dimension } if dimension == "cost_unmeasured"));
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 0);

    coordinator.spawn_session(local(64)).await.expect("20 of 30 bytes fit");
    let second = coordinator.spawn_session(local(65)).await.unwrap_err();
    assert!(matches!(second, SwarmError::BudgetExhausted { dimension } if dimension == "committed_memory"));
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(coordinator.remaining().committed_memory_bytes_remaining, Some(10));
    assert!(coordinator.remaining().cost_usage_unknown);
}

#[tokio::test]
async fn mt206_generations_side_by_side_cannot_pass_the_token_limit_together() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1).with_token_ceiling(1_000)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let refused = |tokens| {
        matches!(coordinator.reserve_tokens(tokens),
            Err(SwarmError::BudgetExhausted { dimension }) if dimension == "tokens")
    };
    let running = coordinator.reserve_tokens(600).expect("600 of 1000 fit");
    assert!(refused(600), "the running generation has taken its share");
    drop(running);
    coordinator.record_usage(500, 0);
    assert!(refused(501));
    assert!(coordinator.reserve_tokens(500).is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mt206_set_cold_start_limit_refuses_instead_of_waiting() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(200),
        ledger.clone(),
    ));
    let mut budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_cold_start_concurrency(1);
    budget.refuse_saturated_cold_start = true;
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    let (first, second) = tokio::join!(
        coordinator.spawn_session(spawn_req(instance(66))),
        coordinator.spawn_session(spawn_req(instance(67))),
    );
    assert_eq!(
        [&first, &second].iter().filter(|result| result.is_ok()).count(),
        1,
        "one boots and one is refused"
    );
    for result in [first, second] {
        if let Err(error) = result {
            assert!(matches!(error, SwarmError::BudgetExhausted { dimension } if dimension == "cold_start"));
        }
    }
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 1);
}

// ===========================================================================
// PROOF 1: concurrency cap holds under N>cap parallel spawns.
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proof_1_concurrency_cap_holds_under_parallel_spawns() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(40),
        ledger.clone(),
    ));
    let peak = factory.peak_in_flight.clone();
    let sink = Arc::new(RecordingSwarmSink::new());

    let cap = 3usize;
    let budget = RunBudget::defaulted(16).with_concurrency(cap);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        sink.clone(),
        ledger,
    ));

    // Fire N=16 parallel spawns. Only `cap` may load at once; the rest get a
    // typed ConcurrencyCapReached (we hold each accepted session live by not
    // completing it until the JoinSet drains).
    let n = 16usize;
    let mut js = JoinSet::new();
    let accepted = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    for i in 0..n {
        let c = coordinator.clone();
        let acc = accepted.clone();
        let rej = rejected.clone();
        js.spawn(async move {
            match c.spawn_session(spawn_req(instance(i as u32))).await {
                Ok(_) => {
                    acc.fetch_add(1, Ordering::SeqCst);
                }
                Err(SwarmError::ConcurrencyCapReached { .. }) => {
                    rej.fetch_add(1, Ordering::SeqCst);
                }
                Err(other) => panic!("unexpected error: {other}"),
            }
        });
    }
    while js.join_next().await.is_some() {}

    // The factory NEVER had more than `cap` loads in flight simultaneously.
    assert!(
        peak.load(Ordering::SeqCst) <= cap,
        "peak factory in-flight {} exceeded cap {cap}",
        peak.load(Ordering::SeqCst)
    );
    // Slot occupancy in the registry never exceeds cap right now either.
    assert!(coordinator.slot_occupancy() <= cap);
    // Some were accepted (<= cap live) and the remainder were cap-rejected.
    assert!(accepted.load(Ordering::SeqCst) <= cap);
    assert_eq!(
        accepted.load(Ordering::SeqCst) + rejected.load(Ordering::SeqCst),
        n
    );
    assert!(rejected.load(Ordering::SeqCst) >= n - cap);

    coordinator.drain_all().await.unwrap();
}

// ===========================================================================
// PROOF 2: lifetime spawn ceiling rejects past the cap with a typed error.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_2_lifetime_spawn_ceiling_rejects_with_typed_error() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    // Concurrency wide enough; lifetime ceiling = 4.
    let budget = RunBudget::defaulted(8)
        .with_concurrency(8)
        .with_lifetime_spawns(4);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        sink,
        ledger,
    );

    // Spawn + immediately complete so a slot is always free; the lifetime
    // counter is monotonic and never replenished.
    for i in 0..4u32 {
        let iid = instance(i);
        coordinator.spawn_session(spawn_req(iid)).await.unwrap();
        coordinator.complete_session(iid).await.unwrap();
    }
    // The 5th spawn must be rejected by the lifetime ceiling, typed.
    let err = coordinator
        .spawn_session(spawn_req(instance(99)))
        .await
        .unwrap_err();
    match err {
        SwarmError::LifetimeSpawnCeilingReached { spawned, ceiling } => {
            assert_eq!(ceiling, 4);
            assert_eq!(spawned, 4);
        }
        other => panic!("expected LifetimeSpawnCeilingReached, got {other}"),
    }
    assert_eq!(coordinator.remaining().lifetime_spawns_remaining, 0);
}

// ===========================================================================
// PROOF 3: lease expiry -> reaper reclaims + cancels + records reclaim.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_3_lease_expiry_reaper_reclaims_cancels_records() {
    let (ledger, drain_h) = ledger_pair();
    let store = Arc::new(InMemoryStore::default());
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4).with_concurrency(4);
    let config = SwarmConfig::new(budget)
        .with_lease_ttl(Duration::from_millis(50))
        .with_reaper_scan_interval(Duration::from_millis(20));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        sink.clone(),
        ledger,
    );
    coordinator.start_reaper();

    let iid = instance(0);
    coordinator.spawn_session(spawn_req(iid)).await.unwrap();
    assert_eq!(coordinator.live_session_count(), 1);

    // Do NOT renew the lease; wait past TTL + a scan interval.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The reaper reclaimed it: gone from the registry, lease-expired event,
    // and evicted event emitted.
    assert_eq!(coordinator.live_session_count(), 0);
    assert!(sink.contains(SwarmFrEventId::LeaseExpired));
    assert!(sink.contains(SwarmFrEventId::ResourceEvicted));

    coordinator.stop_reaper();

    // The ledger has a matching stop row for the reclaimed process.
    let rows = drain(&drain_h, store).await;
    let stops = rows
        .iter()
        .filter(|e| matches!(e, LedgerEvent::Stop(_)))
        .count();
    assert_eq!(stops, 1, "reaper must record exactly one reclaim stop");
}

/// Hands its sessions over with a reserved lifecycle, as the production lanes do.
struct LifecycleFactory {
    inner: ControllableFactory,
    ledger: LedgerBatcher,
}

#[async_trait]
impl ModelSessionFactory for LifecycleFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        let mut live = self.inner.create(request).await?;
        let start = ProcessStart::new(
            ProcessEngineKind::LlamaCpp,
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(live.process_record_id.as_uuid())
        .with_os_pid(live.os_pid)
        .with_parent_session_id(request.parent_session_id.clone());
        let lifecycle = self
            .ledger
            .try_reserve_lifecycles(1)
            .expect("reserve the session lifecycle")
            .remove(0)
            .begin(start)
            .expect("begin the session lifecycle");
        live.ledger_lifecycle = Some(Arc::new(lifecycle));
        Ok(live)
    }
}

/// The STOP of an expired lease names its trigger and whether the respawn limit is passed; the
/// count goes on over the respawns of one instance until then. Any other STOP carries neither.
#[tokio::test(flavor = "multi_thread")]
async fn the_stop_of_an_expired_lease_names_its_trigger_and_the_respawn_limit() {
    for with_lifecycle in [false, true] {
        println!("session with a lifecycle: {with_lifecycle}");
        let (ledger, drain_h) = ledger_pair();
        let (other_ledger, _other_drain) = ledger_pair();
        let controllable = |ledger| {
            ControllableFactory::new(FactoryBehavior::Succeed, Duration::from_millis(1), ledger)
        };
        let factory: Arc<dyn ModelSessionFactory> = if with_lifecycle {
            Arc::new(LifecycleFactory {
                inner: controllable(other_ledger),
                ledger: ledger.clone(),
            })
        } else {
            Arc::new(controllable(ledger.clone()))
        };
        let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
            SwarmConfig::new(RunBudget::defaulted(8).with_concurrency(4))
                .with_lease_ttl(Duration::from_millis(50))
                .with_reaper_scan_interval(Duration::from_millis(20))
                .with_max_respawns(1),
            factory,
            Arc::new(RecordingSwarmSink::new()),
            ledger,
        );

        let completed = instance(1);
        coordinator
            .spawn_session(spawn_req(completed).with_time_box(Duration::from_secs(60)))
            .await
            .unwrap();
        coordinator.complete_session(completed).await.unwrap();

        coordinator.start_reaper();
        let flapping = instance(0);
        for counts_kept in [1, 0] {
            coordinator.spawn_session(spawn_req(flapping)).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while coordinator.live_session_count() > 0
                    || coordinator.accounting_map_sizes().0 != counts_kept
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the reaper ends the expired session");
        }
        coordinator.stop_reaper();

        let rows = drain(&drain_h, Arc::new(InMemoryStore::default())).await;
        let stops: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                LedgerEvent::Stop(stop) => Some((
                    stop.stop_reason.as_deref().unwrap_or_default(),
                    stop.metadata_jsonb.get("reclaim_trigger").cloned(),
                    stop.metadata_jsonb.get("respawn_storm_capped").cloned(),
                )),
                _ => None,
            })
            .collect();
        let expired = |capped: bool| {
            (
                "lease_expired_reclaim",
                Some(serde_json::json!("stale")),
                Some(serde_json::json!(capped)),
            )
        };
        assert_eq!(
            stops,
            vec![("completed", None, None), expired(false), expired(true)]
        );
    }
}

// ===========================================================================
// RANK-7: a per-spawn time_box drives reaping independently of the config TTL.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn rank7_time_boxed_session_is_reaped_at_its_box_while_untimed_survives() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    // Configured lease_ttl is LONG (60s) so an untimed session never expires
    // during the test; the reaper scans frequently.
    let budget = RunBudget::defaulted(4).with_concurrency(4);
    let config = SwarmConfig::new(budget)
        .with_lease_ttl(Duration::from_secs(60))
        .with_reaper_scan_interval(Duration::from_millis(20));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        sink.clone(),
        ledger,
    );
    coordinator.start_reaper();

    // A is time-boxed to 30ms; B uses the 60s default (no time_box).
    let a = instance(0);
    let b = instance(1);
    coordinator
        .spawn_session(spawn_req(a).with_time_box(Duration::from_millis(30)))
        .await
        .unwrap();
    coordinator.spawn_session(spawn_req(b)).await.unwrap();
    assert_eq!(coordinator.live_session_count(), 2);

    // Wait past A's box + a scan interval; B's 60s lease is nowhere near expiry.
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert!(
        coordinator.session_state(a).is_none(),
        "the time-boxed session must be reaped at its box (no new teardown code)"
    );
    assert!(
        coordinator.session_state(b).is_some(),
        "the untimed session (60s lease) must survive"
    );
    assert_eq!(coordinator.live_session_count(), 1);
    assert!(sink.contains(SwarmFrEventId::LeaseExpired));

    coordinator.stop_reaper();
}

// ===========================================================================
// PROOF 4: failure-fingerprint breaker trips after threshold + suppresses.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_4_failure_fingerprint_breaker_trips_and_suppresses() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::AlwaysFail,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(8)
        .with_concurrency(8)
        .with_lifetime_spawns(1000);
    let config = SwarmConfig::new(budget).with_breaker(BreakerConfig {
        failure_threshold: 3,
        cooldown: Duration::from_secs(60),
    });
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        sink.clone(),
        ledger,
    );

    // Each spawn fails with the SAME fingerprint (same class + message).
    // First `threshold` calls return FactoryFailed; once tripped, the breaker
    // suppresses with BreakerOpen.
    let mut factory_failed = 0;
    let mut breaker_open = 0;
    for i in 0..8u32 {
        match coordinator
            .spawn_session(spawn_req(instance(i)))
            .await
            .unwrap_err()
        {
            SwarmError::FactoryFailed(_) => factory_failed += 1,
            SwarmError::BreakerOpen { .. } => breaker_open += 1,
            other => panic!("unexpected: {other}"),
        }
    }

    assert!(sink.contains(SwarmFrEventId::BreakerTripped));
    assert_eq!(
        sink.count_of(SwarmFrEventId::BreakerTripped),
        1,
        "trip once"
    );
    assert!(
        breaker_open >= 1,
        "breaker must suppress at least one later spawn"
    );
    // The lifetime budget was NOT drained by the retries (rolled back on the
    // suppressed/failed path): far fewer than 8 lifetime spawns consumed.
    assert!(factory_failed <= 4);
}

// ===========================================================================
// PROOF 5: budget exhaustion stops spawning.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_5_budget_exhaustion_stops_spawning() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(8)
        .with_concurrency(8)
        .with_token_ceiling(100);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        sink,
        ledger,
    );

    // First spawn ok.
    let iid = instance(0);
    coordinator.spawn_session(spawn_req(iid)).await.unwrap();
    // Report usage that exhausts the token ceiling.
    coordinator.record_usage(100, 0);
    assert!(coordinator.remaining().exhausted);

    // Next spawn must be refused with a typed BudgetExhausted.
    let err = coordinator
        .spawn_session(spawn_req(instance(1)))
        .await
        .unwrap_err();
    match err {
        SwarmError::BudgetExhausted { dimension } => assert_eq!(dimension, "tokens"),
        other => panic!("expected BudgetExhausted, got {other}"),
    }
    coordinator.complete_session(iid).await.unwrap();
}

// ===========================================================================
// PROOF 6: cancel_session cancels + unloads + evicts + emits the event.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_6_cancel_session_cancels_unloads_evicts_emits() {
    let (ledger, drain_h) = ledger_pair();
    let store = Arc::new(InMemoryStore::default());
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4).with_concurrency(4);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        sink.clone(),
        ledger,
    );

    let iid = instance(0);
    coordinator.spawn_session(spawn_req(iid)).await.unwrap();
    assert_eq!(
        coordinator.session_state(iid),
        Some(ModelSessionState::Ready)
    );

    coordinator
        .cancel_session(iid, "operator_cancel")
        .await
        .unwrap();

    // Evicted from registry, cancelled + evicted events emitted.
    assert_eq!(coordinator.session_state(iid), None);
    assert!(sink.contains(SwarmFrEventId::SessionCancelled));
    assert!(sink.contains(SwarmFrEventId::ResourceEvicted));
    // Permit returned: a fresh spawn can take the slot.
    assert_eq!(coordinator.remaining().concurrency_permits_available, 4);

    // Ledger has a matching stop row.
    let rows = drain(&drain_h, store).await;
    let stops = rows
        .iter()
        .filter(|e| matches!(e, LedgerEvent::Stop(_)))
        .count();
    assert_eq!(stops, 1);
}

// ===========================================================================
// PROOF 7: no orphan — after a run all sessions are terminal and every
// started process has a matching stop row.
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proof_7_no_orphan_after_run() {
    let (ledger, drain_h) = ledger_pair();
    let store = Arc::new(InMemoryStore::default());
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(5),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_lifetime_spawns(1000);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory.clone(),
        sink,
        ledger,
    ));

    // Drive a real run: spawn many (respecting cap via retry), complete each.
    let n = 12u32;
    let completed = Arc::new(AtomicU32::new(0));
    for i in 0..n {
        let iid = instance(i);
        // Retry on concurrency cap until admitted (real backpressure loop).
        loop {
            match coordinator.spawn_session(spawn_req(iid)).await {
                Ok(_) => break,
                Err(SwarmError::ConcurrencyCapReached { .. }) => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(e) => panic!("unexpected: {e}"),
            }
        }
        coordinator.complete_session(iid).await.unwrap();
        completed.fetch_add(1, Ordering::SeqCst);
    }

    // No live sessions remain.
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(completed.load(Ordering::SeqCst), n);

    // Ledger reconciliation: equal number of START and STOP rows, and every
    // start process_uuid has a matching stop.
    let rows = drain(&drain_h, store).await;
    let starts: Vec<_> = rows
        .iter()
        .filter_map(|e| match e {
            LedgerEvent::Start(s) => Some(s.process_uuid),
            _ => None,
        })
        .collect();
    let stops: Vec<_> = rows
        .iter()
        .filter_map(|e| match e {
            LedgerEvent::Stop(s) => Some(s.process_uuid),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len() as u32, n, "one start per spawn");
    assert_eq!(stops.len(), starts.len(), "one stop per start: no orphan");
    for uuid in &starts {
        assert!(stops.contains(uuid), "orphan start with no stop: {uuid}");
    }
}

// ===========================================================================
// D1: teardown actually frees the model — BOTH explicit terminate (cancel/
// complete) AND lease-expiry reclaim invoke the teardown seam, which runs the
// runtime's real `unload`. Without the fix, terminate only called
// runtime.cancel() and the model leaked forever.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_d1_teardown_frees_model_on_terminate_and_lease_expiry() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let teardown_calls = factory.teardown_invocations.clone();
    let unload_calls = factory.unload_invocations.clone();
    let sink = Arc::new(RecordingSwarmSink::new());

    // Short lease so the reaper reclaims the second instance.
    let budget = RunBudget::defaulted(4).with_concurrency(4);
    let config = SwarmConfig::new(budget)
        .with_lease_ttl(Duration::from_millis(40))
        .with_reaper_scan_interval(Duration::from_millis(15));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory.clone(),
        sink,
        ledger,
    );

    // (a) Explicit cancel path invokes teardown -> unload exactly once.
    let iid0 = instance(0);
    coordinator.spawn_session(spawn_req(iid0)).await.unwrap();
    let (served_runtime0, served_model0) = factory
        .handed_out
        .lock()
        .unwrap()
        .get(&iid0)
        .cloned()
        .expect("session-serving runtime");
    served_runtime0
        .score(served_model0, Vec::new())
        .await
        .expect("serving runtime uses the loaded resource before teardown");
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 0);
    assert_eq!(unload_calls.load(Ordering::SeqCst), 0);
    coordinator
        .cancel_session(iid0, "operator_cancel")
        .await
        .unwrap();
    assert_eq!(
        teardown_calls.load(Ordering::SeqCst),
        1,
        "terminate must invoke the teardown seam"
    );
    assert_eq!(
        unload_calls.load(Ordering::SeqCst),
        1,
        "teardown must actually free the model (real unload), not just cancel"
    );
    assert!(
        matches!(
            served_runtime0.score(served_model0, Vec::new()).await,
            Err(ModelRuntimeError::ScoreError(message)) if message.contains("unloaded")
        ),
        "the exact session-serving runtime must lose access to the unloaded resource"
    );

    // (b) Lease-expiry reclaim path also invokes teardown -> unload.
    coordinator.start_reaper();
    let iid1 = instance(1);
    coordinator.spawn_session(spawn_req(iid1)).await.unwrap();
    let (served_runtime1, served_model1) = factory
        .handed_out
        .lock()
        .unwrap()
        .get(&iid1)
        .cloned()
        .expect("lease-reaped session-serving runtime");
    // Do not renew; wait past TTL + a scan.
    tokio::time::sleep(Duration::from_millis(160)).await;
    coordinator.stop_reaper();
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(
        teardown_calls.load(Ordering::SeqCst),
        2,
        "reaper reclaim must invoke the teardown seam"
    );
    assert_eq!(
        unload_calls.load(Ordering::SeqCst),
        2,
        "reaper teardown must actually free the model"
    );
    assert!(
        matches!(
            served_runtime1.score(served_model1, Vec::new()).await,
            Err(ModelRuntimeError::ScoreError(message)) if message.contains("unloaded")
        ),
        "lease reclaim must free the resource used by the exact serving runtime"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn teardown_failure_retains_live_cleanup_handle_until_retry_succeeds() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.fail_teardown_remaining.store(1, Ordering::SeqCst);
    let teardown_calls = factory.teardown_invocations.clone();
    let unload_calls = factory.unload_invocations.clone();
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let instance_id = instance(90);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();

    let error = coordinator
        .cancel_session(instance_id, "teardown_failure_probe")
        .await
        .expect_err("first teardown must fail");
    assert!(error
        .to_string()
        .contains("injected retryable teardown failure"));
    assert_eq!(coordinator.live_session_count(), 1);
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Cancelling)
    );
    assert_eq!(unload_calls.load(Ordering::SeqCst), 0);

    coordinator.retry_pending_session_cleanups().await.unwrap();
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 2);
    assert_eq!(unload_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_queue_failure_retains_teardown_receipt_and_retries_without_double_unload() {
    let (ledger, drain_handle) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 1,
            batch_size: 1,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(FailingOverflowSink),
    )
    .expect("manual ledger");
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let teardown_calls = factory.teardown_invocations.clone();
    let unload_calls = factory.unload_invocations.clone();
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let instance_id = instance(91);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();

    coordinator
        .cancel_session(instance_id, "stop_queue_failure_probe")
        .await
        .expect_err("full queue must reject STOP");
    assert_eq!(coordinator.live_session_count(), 1);
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Cancelling)
    );
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(unload_calls.load(Ordering::SeqCst), 1);

    // Queue-full rejection is observed; the retried STOP waits for a store-level durable
    // ACK, so the drain is now pumped like the production writer (as in ledger_pair).
    let drain_handle = PumpedProcessLedgerDrain::start(drain_handle);
    let store = Arc::new(InMemoryStore::default());
    drain_handle.drain_available_to(store).await.unwrap();
    coordinator.retry_pending_session_cleanups().await.unwrap();
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(unload_calls.load(Ordering::SeqCst), 1);
}

/// Refuses the first eviction event; everything else reaches `inner`.
struct RefuseFirstEvictionSink {
    inner: Box<dyn SwarmEventSink>,
    refused: AtomicBool,
}

impl SwarmEventSink for RefuseFirstEvictionSink {
    fn emit(&self, event: SwarmEvent) -> Result<(), String> {
        if matches!(event, SwarmEvent::ResourceEvicted { .. })
            && !self.refused.swap(true, Ordering::SeqCst)
        {
            return Err("injected eviction refusal".to_string());
        }
        self.inner.emit(event)
    }
}

/// The production sink, bridge and outbox in `storage`, with a recorder that a test can read.
struct DurableEvents {
    outbox: crate::storage::surreal::SurrealSwarmOutboxStore,
    drain: super::events::DurableSwarmFrDrain,
    recorded: Arc<Mutex<Vec<crate::flight_recorder::FlightRecorderEvent>>>,
}

impl DurableEvents {
    async fn open(
        storage: &crate::storage::surreal::SurrealStorage,
        scope: super::resource_scope::ExactResourceScopeAttribution,
    ) -> (Self, Box<dyn SwarmEventSink>) {
        let outbox = crate::storage::surreal::SurrealSwarmOutboxStore::new_exact(
            storage.clone(),
            scope.clone(),
        );
        outbox.prepare().await.expect("prepare the outbox before its worker starts");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::new(super::events::tests::CollectingRecorder {
            events: recorded.clone(),
        });
        let (bridge, drain) = super::events::DurableSwarmFrBridge::spawn_with_surreal_outbox(
            recorder,
            outbox.clone(),
            64,
        );
        let sink = Box::new(super::events::FlightRecorderSwarmSink::new_scoped(
            uuid::Uuid::now_v7(),
            scope,
            move |event| bridge.emit(event),
        ));
        (Self { outbox, drain, recorded }, sink)
    }

    /// Every session of `ended` was reported as cancelled and as evicted, once each.
    async fn assert_each_ended_once(self, ended: &[ModelInstanceId]) {
        assert!(
            self.drain.drain_and_join(Duration::from_secs(30)).await,
            "no terminal event was refused or left behind"
        );
        assert_eq!(self.outbox.next_pending().await.expect("read the outbox"), None);
        let recorded = self.recorded.lock().unwrap();
        for instance_id in ended {
            for kind in [SwarmFrEventId::SessionCancelled, SwarmFrEventId::ResourceEvicted] {
                let count = recorded
                    .iter()
                    .filter(|event| {
                        event.payload["fr_event_id"] == kind.as_str()
                            && event.payload["instance_id"] == instance_id.to_string()
                    })
                    .count();
                assert_eq!(count, 1, "{} of {instance_id}", kind.as_str());
            }
        }
    }
}

/// The session end is stored, its eviction is not. The next pass sends both again under their ids.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_with_a_refused_eviction_event_finishes_on_the_next_pass() {
    use super::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
        OwnerAccountId, WorkspaceScopeRef,
    };

    let backend = crate::storage::tests::embedded_test_backend()
        .await
        .expect("isolated embedded database");
    let scope = ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::mint(),
        actor_principal_id: ActorPrincipalId::mint(),
        authenticated_session_id: AuthenticatedSessionRef::mint(),
        access_space_id: AccessSpaceRef::mint(),
        workspace_id: WorkspaceScopeRef::new("workspace-refused-eviction")
            .expect("valid workspace scope"),
    };
    let (events, inner) = DurableEvents::open(&backend.storage, scope).await;
    let (ledger, _drain) = ledger_pair();
    let factory = ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    );
    let teardowns = factory.teardown_invocations.clone();
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2)),
        Arc::new(factory),
        Arc::new(RefuseFirstEvictionSink { inner, refused: AtomicBool::new(false) }),
        ledger,
    );
    let (first, second) = (instance(93), instance(94));
    for instance_id in [first, second] {
        coordinator.spawn_session(spawn_req(instance_id)).await.expect("spawn the session");
    }

    let error = coordinator
        .cancel_session(first, "refused_eviction")
        .await
        .expect_err("the eviction event is refused");
    assert!(
        matches!(&error, SwarmError::EventSinkFailed(detail) if detail == "injected eviction refusal"),
        "{error:?}"
    );
    assert_eq!(coordinator.session_state(first), Some(ModelSessionState::Cancelling));
    coordinator
        .retry_pending_session_cleanups()
        .await
        .expect("the repeat of the stored session end is accepted");
    assert_eq!(coordinator.session_state(first), None);
    coordinator
        .cancel_session(second, "ends_afterwards")
        .await
        .expect("another session can end");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardowns.load(Ordering::SeqCst), 2, "one teardown per session");

    events.assert_each_ended_once(&[first, second]).await;
    drop(coordinator);
    backend.close_and_remove().await.expect("close and remove the database");
}

/// Records nothing of `held_back` until `open`; everything else is recorded at once.
struct HoldBackRecorder {
    held_back: ModelInstanceId,
    open: AtomicBool,
    events: Mutex<Vec<crate::flight_recorder::FlightRecorderEvent>>,
}

#[async_trait]
impl crate::flight_recorder::FlightRecorder for HoldBackRecorder {
    async fn record_event(
        &self,
        event: crate::flight_recorder::FlightRecorderEvent,
    ) -> Result<(), crate::flight_recorder::RecorderError> {
        if !self.open.load(Ordering::SeqCst)
            && event.payload["instance_id"] == self.held_back.to_string()
        {
            return Err(crate::flight_recorder::RecorderError::SinkError(
                "held back".to_string(),
            ));
        }
        self.events.lock().unwrap().push(event);
        Ok(())
    }

    async fn enforce_retention(&self) -> Result<u64, crate::flight_recorder::RecorderError> {
        Ok(0)
    }

    async fn list_events(
        &self,
        _filter: crate::flight_recorder::EventFilter,
    ) -> Result<Vec<crate::flight_recorder::FlightRecorderEvent>, crate::flight_recorder::RecorderError>
    {
        Ok(self.events.lock().unwrap().clone())
    }
}

/// The outbox is full when a generation ends, so its end is refused. The drain sends the end again
/// under the same id: it is stored once, and the shutdown reports everything as delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_generation_end_refused_by_a_full_outbox_is_settled_by_the_drain() {
    use super::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
        OwnerAccountId, WorkspaceScopeRef,
    };
    use futures::StreamExt;

    const CAPACITY: usize = 16;
    let backend = crate::storage::tests::embedded_test_backend()
        .await
        .expect("isolated embedded database");
    let scope = ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::mint(),
        actor_principal_id: ActorPrincipalId::mint(),
        authenticated_session_id: AuthenticatedSessionRef::mint(),
        access_space_id: AccessSpaceRef::mint(),
        workspace_id: WorkspaceScopeRef::new("workspace-full-outbox")
            .expect("valid workspace scope"),
    };
    let outbox = crate::storage::surreal::SurrealSwarmOutboxStore::new_exact(
        backend.storage.clone(),
        scope.clone(),
    );
    outbox.prepare().await.expect("prepare the outbox before its worker starts");
    let earlier = instance(95);
    let recorder = Arc::new(HoldBackRecorder {
        held_back: earlier,
        open: AtomicBool::new(false),
        events: Default::default(),
    });
    let (bridge, drain) = super::events::DurableSwarmFrBridge::spawn_with_surreal_outbox(
        recorder.clone(),
        outbox.clone(),
        CAPACITY,
    );
    let producer = bridge.clone();
    let sink: Arc<dyn SwarmEventSink> = Arc::new(super::events::FlightRecorderSwarmSink::new_scoped(
        uuid::Uuid::now_v7(),
        scope,
        move |event| producer.emit(event),
    ));

    let (ledger, _drain) = ledger_pair();
    let factory = ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    );
    let (teardowns, hold_teardown) =
        (factory.teardown_invocations.clone(), factory.hold_teardown.clone());
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        // The cleanup is held below for as long as the outbox needs to empty.
        SwarmConfig::new(RunBudget::defaulted(1)).with_teardown_timeout(Duration::from_secs(60)),
        Arc::new(factory),
        sink.clone(),
        ledger,
    ));
    let instance_id = instance(96);
    coordinator.spawn_session(spawn_req(instance_id)).await.expect("spawn the session");
    for number in 0..CAPACITY {
        sink.emit(SwarmEvent::SessionCancelled {
            instance_id: earlier,
            reason: format!("waiting row {number}"),
            event_id: Some(uuid::Uuid::now_v7()),
        })
        .expect("the outbox still has room");
    }

    // The refused end makes the session fail. Its cleanup is held until the outbox has room again,
    // so that only the end of the generation is refused.
    hold_teardown.store(true, Ordering::SeqCst);
    let stream = coordinator
        .generate_session_managed(instance_id, managed_generate_request(3))
        .expect("start the generation");
    let generation = tokio::spawn(stream.collect::<Vec<_>>());
    tokio::time::timeout(Duration::from_secs(30), async {
        while teardowns.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cleanup of the session starts");
    assert!(bridge.terminal_is_fenced());
    recorder.open.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(30), async {
        while bridge.terminal_is_fenced()
            || outbox.next_pending().await.expect("read the outbox").is_some()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("every waiting row is delivered");
    hold_teardown.store(false, Ordering::SeqCst);
    let output = generation.await.expect("the stream ends");
    let error = output.last().expect("an end").as_ref().expect_err("the end was refused");
    assert!(error.to_string().contains("bounded capacity"), "{error}");
    assert_eq!(coordinator.live_session_count(), 0);

    // As in `main`, which shuts the backend down inside a LocalSet.
    tokio::task::LocalSet::new()
        .run_until(coordinator.drain_all())
        .await
        .expect("the drain sends the end again");
    assert!(
        drain.drain_and_join(Duration::from_secs(30)).await,
        "the stored end settles its refusal"
    );
    assert_eq!(bridge.dropped_count(), 0, "nothing was lost on the way");
    assert_eq!(outbox.next_pending().await.expect("read the outbox"), None);
    {
        let events = recorder.events.lock().unwrap();
        let ends = events
            .iter()
            .filter(|event| event.payload["invocation_event"] == "finished")
            .collect::<Vec<_>>();
        assert_eq!(ends.len(), 1, "one end for one generation");
        assert_eq!(ends[0].payload["instance_id"], instance_id.to_string());
        assert_eq!(ends[0].payload["outcome"], "completed");
        assert_eq!(ends[0].payload["generated_tokens"], 3);
    }
    drop((coordinator, sink, bridge, drain, outbox));
    backend.close_and_remove().await.expect("close and remove the database");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cancel_and_cleanup_retry_have_one_owner_one_teardown_and_one_stop() {
    let (ledger, drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.hold_teardown.store(true, Ordering::SeqCst);
    let teardown_calls = factory.teardown_invocations.clone();
    let unload_calls = factory.unload_invocations.clone();
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory.clone(),
        sink.clone(),
        ledger,
    ));
    let instance_id = instance(92);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();

    let cancelling = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "overlap_cleanup_probe")
                .await
        })
    };
    for _ in 0..200 {
        if teardown_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Cancelling)
    );
    assert!(!sink.events().iter().any(|event| matches!(
        event,
        SwarmEvent::SessionCancelled { instance_id: observed, .. } if *observed == instance_id
    )));

    tokio::time::timeout(
        Duration::from_millis(250),
        coordinator.retry_pending_session_cleanups(),
    )
    .await
    .expect("concurrent retry must skip instead of waiting on the active cleanup owner")
    .expect("a busy cleanup is not an error for unrelated retry work");
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);

    factory.hold_teardown.store(false, Ordering::SeqCst);
    cancelling
        .await
        .expect("join owning cancellation")
        .expect("owning cleanup reaches durable receipt and terminalization");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(unload_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        sink.events().iter().filter(|event| matches!(
            event,
            SwarmEvent::SessionCancelled { instance_id: observed, .. } if *observed == instance_id
        )).count(),
        1
    );

    let rows = drain(&drain_handle, Arc::new(InMemoryStore::default())).await;
    assert_eq!(
        rows.iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_)))
            .count(),
        1,
        "cleanup ownership fence must emit exactly one lossless STOP"
    );
}

/// The cancellation is held in its teardown, before the session's STOP is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_being_cancelled_starts_no_further_generation() {
    let (ledger, _drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.hold_teardown.store(true, Ordering::SeqCst);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(92);
    coordinator.spawn_session(spawn_req(instance_id)).await.unwrap();

    let cancelling = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator.cancel_session(instance_id, "generation_fence_probe").await
        })
    };
    for _ in 0..200 {
        if factory.teardown_invocations.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(factory.teardown_invocations.load(Ordering::SeqCst), 1);
    assert_eq!(coordinator.session_state(instance_id), Some(ModelSessionState::Cancelling));

    let refused = coordinator
        .generate_session(instance_id, managed_generate_request(1))
        .err()
        .expect("a session being cancelled must not start a generation");
    assert!(
        matches!(&refused, SwarmError::LedgerFailed(message)
            if message.contains("must be Ready before generation; got Cancelling")),
        "{refused:?}"
    );
    assert_eq!(factory.llm_stream_calls.load(Ordering::SeqCst), 0, "the model was not called");
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Cancelling),
        "the refusal leaves the cancellation as it is"
    );

    factory.hold_teardown.store(false, Ordering::SeqCst);
    cancelling
        .await
        .expect("join the cancellation")
        .expect("the cancellation completes");
    assert_eq!(coordinator.session_state(instance_id), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleanup_retry_skips_busy_owner_and_completes_other_pending_session() {
    let (ledger, drain_handle) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 1,
            batch_size: 1,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(FailingOverflowSink),
    )
    .expect("manual ledger");
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let teardown_calls = factory.teardown_invocations.clone();
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let idle_pending = instance(98);
    let busy = instance(99);

    coordinator
        .spawn_session(spawn_req(idle_pending))
        .await
        .unwrap();
    coordinator
        .cancel_session(idle_pending, "idle_pending_original")
        .await
        .expect_err("full queue leaves teardown-complete cleanup pending");
    assert_eq!(
        coordinator.session_state(idle_pending),
        Some(ModelSessionState::Cancelling)
    );
    // Queue-full rejection is observed; every later STOP waits for a store-level durable
    // ACK, so the drain is now pumped like the production writer (as in ledger_pair).
    let drain_handle = PumpedProcessLedgerDrain::start(drain_handle);
    drain_handle
        .drain_available_to(Arc::new(InMemoryStore::default()))
        .await
        .unwrap();

    coordinator.spawn_session(spawn_req(busy)).await.unwrap();
    drain_handle
        .drain_available_to(Arc::new(InMemoryStore::default()))
        .await
        .unwrap();
    factory.hold_teardown.store(true, Ordering::SeqCst);
    let busy_owner = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move { coordinator.cancel_session(busy, "busy_owner").await })
    };
    for _ in 0..200 {
        if teardown_calls.load(Ordering::SeqCst) == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 2);

    coordinator
        .retry_pending_session_cleanups()
        .await
        .expect("busy owner is skipped while the idle cleanup completes");
    assert_eq!(coordinator.session_state(idle_pending), None);
    assert_eq!(
        coordinator.session_state(busy),
        Some(ModelSessionState::Cancelling)
    );
    assert_eq!(
        teardown_calls.load(Ordering::SeqCst),
        2,
        "idle retry must not repeat its already-successful teardown"
    );
    drain_handle
        .drain_available_to(Arc::new(InMemoryStore::default()))
        .await
        .unwrap();

    factory.hold_teardown.store(false, Ordering::SeqCst);
    busy_owner
        .await
        .expect("join busy owner")
        .expect("busy owner completes after release");
    assert_eq!(coordinator.live_session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_spawn_generation_cannot_cancel_replacement_session_with_same_instance_id() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let teardown_calls = factory.teardown_invocations.clone();
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let instance_id = instance(100);

    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();
    let stale_generation = coordinator
        .session_spawn_generation_for_test(instance_id)
        .expect("first registry incarnation");
    coordinator
        .cancel_session(instance_id, "replace first incarnation")
        .await
        .unwrap();
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();
    let replacement_generation = coordinator
        .session_spawn_generation_for_test(instance_id)
        .expect("replacement registry incarnation");
    assert_ne!(stale_generation, replacement_generation);

    coordinator
        .cancel_session_generation_for_test(
            instance_id,
            stale_generation,
            "stale generation finalizer",
        )
        .await
        .expect("stale generation cleanup is an idempotent no-op");
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Ready)
    );
    assert_eq!(coordinator.live_session_count(), 1);
    assert_eq!(
        teardown_calls.load(Ordering::SeqCst),
        1,
        "stale generation must not tear down the replacement session"
    );

    coordinator
        .cancel_session(instance_id, "cleanup replacement")
        .await
        .unwrap();
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_cleanup_retry_snapshot_cannot_cancel_replacement_incarnation() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.fail_teardown_remaining.store(1, Ordering::SeqCst);
    let teardown_calls = factory.teardown_invocations.clone();
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(102);

    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();
    let stale_spawn_generation = coordinator
        .session_spawn_generation_for_test(instance_id)
        .expect("first registry incarnation");
    coordinator
        .cancel_session(instance_id, "old cleanup intent")
        .await
        .expect_err("first teardown must leave cleanup pending");
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);

    let snapshot_arrived = Arc::new(tokio::sync::Notify::new());
    let release_snapshot = Arc::new(tokio::sync::Notify::new());
    coordinator.set_cleanup_retry_after_snapshot_pause_for_test(
        snapshot_arrived.clone(),
        release_snapshot.clone(),
    );
    let stale_retry = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move { coordinator.retry_pending_session_cleanups().await })
    };
    tokio::time::timeout(Duration::from_secs(5), snapshot_arrived.notified())
        .await
        .expect("cleanup retry must pause after snapshotting the old incarnation");

    coordinator
        .cancel_session(instance_id, "finish original cleanup")
        .await
        .expect("another owner completes and removes the original incarnation");
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 2);
    assert_eq!(coordinator.live_session_count(), 0);

    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();
    let replacement_spawn_generation = coordinator
        .session_spawn_generation_for_test(instance_id)
        .expect("replacement registry incarnation");
    assert_ne!(stale_spawn_generation, replacement_spawn_generation);
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Ready)
    );

    release_snapshot.notify_one();
    stale_retry
        .await
        .expect("join stale cleanup retry")
        .expect("stale-generation cleanup retry must be an idempotent no-op");

    assert_eq!(
        coordinator.session_spawn_generation_for_test(instance_id),
        Some(replacement_spawn_generation),
        "an old cleanup snapshot must not remove a same-ID replacement"
    );
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Ready),
        "an old cleanup snapshot must not terminalize a same-ID replacement"
    );
    assert_eq!(coordinator.live_session_count(), 1);
    assert_eq!(
        teardown_calls.load(Ordering::SeqCst),
        2,
        "stale cleanup retry must not invoke the replacement teardown"
    );

    coordinator
        .cancel_session(instance_id, "cleanup replacement")
        .await
        .unwrap();
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleanup_owner_guard_is_scoped_to_spawn_generation() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let teardown_calls = factory.teardown_invocations.clone();
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(101);

    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();
    let stale_spawn_generation = coordinator
        .session_spawn_generation_for_test(instance_id)
        .expect("first registry incarnation");
    coordinator
        .cancel_session(instance_id, "retire first incarnation")
        .await
        .unwrap();

    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();
    let replacement_spawn_generation = coordinator
        .session_spawn_generation_for_test(instance_id)
        .expect("replacement registry incarnation");
    assert_ne!(stale_spawn_generation, replacement_spawn_generation);

    factory.hold_teardown.store(true, Ordering::SeqCst);
    let replacement_owner = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "replacement cleanup owner")
                .await
        })
    };
    for _ in 0..200 {
        if teardown_calls.load(Ordering::SeqCst) == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 2);

    // Recreate the exact late-Drop boundary: the old incarnation's owner has
    // already removed its handle, a same-ID replacement now owns cleanup
    // generation 1, and only the stale owner's guard remains to be dropped.
    coordinator.drop_cleanup_owner_guard_for_test(instance_id, stale_spawn_generation, 1);

    let (replacement_still_owned, replacement_outcome_in_progress) = coordinator
        .cleanup_owner_state_for_test(instance_id)
        .expect("replacement cleanup state");
    let replacement_waiter = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "replacement cleanup waiter")
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(75)).await;
    let overlap_teardown_calls = teardown_calls.load(Ordering::SeqCst);

    factory.hold_teardown.store(false, Ordering::SeqCst);
    let owner_result = replacement_owner.await.expect("join replacement owner");
    let waiter_result = replacement_waiter.await.expect("join replacement waiter");

    assert!(
        replacement_still_owned,
        "a stale incarnation guard must not clear replacement cleanup ownership"
    );
    assert!(
        replacement_outcome_in_progress,
        "a stale incarnation guard must not publish Idle to replacement waiters"
    );
    assert_eq!(
        overlap_teardown_calls, 2,
        "a stale guard must not let a second replacement owner invoke teardown"
    );
    owner_result.expect("replacement cleanup owner succeeds");
    waiter_result.expect("replacement cleanup waiter receives owner success");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_terminalizer_waits_for_the_single_owner_result() {
    let (ledger, drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.hold_teardown.store(true, Ordering::SeqCst);
    let teardown_calls = factory.teardown_invocations.clone();
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(96);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();

    let owner = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "single_flight_owner")
                .await
        })
    };
    for _ in 0..200 {
        if teardown_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);

    let mut waiter = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "single_flight_waiter")
                .await
        })
    };
    tokio::select! {
        result = &mut waiter => panic!("concurrent terminalizer returned before its owner completed: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
    }

    factory.hold_teardown.store(false, Ordering::SeqCst);
    owner
        .await
        .expect("join cleanup owner")
        .expect("cleanup owner succeeds");
    waiter
        .await
        .expect("join cleanup waiter")
        .expect("cleanup waiter receives owner success");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);

    let rows = drain(&drain_handle, Arc::new(InMemoryStore::default())).await;
    assert_eq!(
        rows.iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_)))
            .count(),
        1,
        "single-flight owner must emit exactly one STOP"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_terminalizer_receives_the_owner_failure() {
    let (ledger, drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.hold_teardown.store(true, Ordering::SeqCst);
    factory.fail_teardown_remaining.store(1, Ordering::SeqCst);
    let teardown_calls = factory.teardown_invocations.clone();
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory.clone(),
        sink.clone(),
        ledger,
    ));
    let instance_id = instance(97);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();

    let owner = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "single_flight_failure_owner")
                .await
        })
    };
    for _ in 0..200 {
        if teardown_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let waiter = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "single_flight_failure_waiter")
                .await
        })
    };
    factory.hold_teardown.store(false, Ordering::SeqCst);

    let owner_error = owner
        .await
        .expect("join failing cleanup owner")
        .expect_err("teardown failure without a reclaimer must fail the owner");
    let waiter_error = waiter
        .await
        .expect("join cleanup waiter")
        .expect_err("waiter must not report success when its owner failed");
    assert!(owner_error.to_string().contains("teardown"));
    assert!(waiter_error
        .to_string()
        .contains("concurrent cleanup owner failed"));
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(coordinator.live_session_count(), 1);

    // A later caller with a different requested terminal state may adopt the
    // abandoned generation, but first-writer-wins means it must retry the
    // original Cancelled intent instead of silently replacing it with Completed.
    coordinator
        .complete_session(instance_id)
        .await
        .expect("adopter retries the original pending terminal intent");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        sink.events()
            .iter()
            .filter(|event| matches!(
                event,
                SwarmEvent::SessionCancelled {
                    instance_id: observed,
                    reason,
                    ..
                } if *observed == instance_id && reason == "single_flight_failure_owner"
            ))
            .count(),
        1
    );
    assert!(!sink.events().iter().any(|event| matches!(
        event,
        SwarmEvent::SessionCompleted {
            instance_id: observed,
            ..
        } if *observed == instance_id
    )));
    let rows = drain(&drain_handle, Arc::new(InMemoryStore::default())).await;
    assert_eq!(
        rows.iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_)))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_cleanup_outlives_an_aborted_caller_without_duplicate_teardown() {
    let (ledger, drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.hold_teardown.store(true, Ordering::SeqCst);
    let teardown_calls = factory.teardown_invocations.clone();
    let unload_calls = factory.unload_invocations.clone();
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(93);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();

    let caller = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .cancel_session(instance_id, "aborted_caller_cleanup_probe")
                .await
        })
    };
    for _ in 0..200 {
        if teardown_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(coordinator.live_session_count(), 1);

    caller.abort();
    caller
        .await
        .expect_err("the requesting caller is deliberately aborted");
    factory.hold_teardown.store(false, Ordering::SeqCst);

    tokio::time::timeout(Duration::from_secs(2), async {
        while coordinator.live_session_count() != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("owned terminal cleanup must survive caller cancellation and evict the session");
    assert_eq!(teardown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(unload_calls.load(Ordering::SeqCst), 1);

    let rows = drain(&drain_handle, Arc::new(InMemoryStore::default())).await;
    assert_eq!(
        rows.iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_)))
            .count(),
        1,
        "detached owner must still record exactly one lossless STOP"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_cleanup_clone_does_not_abort_the_shared_lease_reaper() {
    let (ledger, _drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let teardown_calls = factory.teardown_invocations.clone();
    let config = SwarmConfig::new(RunBudget::defaulted(2).with_concurrency(2))
        .with_lease_ttl(Duration::from_millis(80))
        .with_reaper_scan_interval(Duration::from_millis(10));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    coordinator.start_reaper();
    let explicitly_cancelled = instance(94);
    coordinator
        .spawn_session(spawn_req(explicitly_cancelled))
        .await
        .unwrap();
    coordinator
        .cancel_session(explicitly_cancelled, "reaper_lifetime_probe")
        .await
        .unwrap();

    let lease_expired = instance(95);
    coordinator
        .spawn_session(spawn_req(lease_expired))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while coordinator.live_session_count() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("terminal cleanup must not abort the shared reaper before the next lease expires");
    coordinator.stop_reaper();
    assert_eq!(
        teardown_calls.load(Ordering::SeqCst),
        2,
        "explicit cancellation and later lease expiry each own one teardown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_reaper_snapshot_cannot_cancel_replacement_incarnation() {
    let (ledger, _drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(
            RunBudget::defaulted(2)
                .with_concurrency(1)
                .with_lifetime_spawns(2),
        )
        .with_lease_ttl(Duration::from_millis(40))
        .with_reaper_scan_interval(Duration::from_millis(10)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let instance_id = instance(96);
    coordinator
        .spawn_session(spawn_req(instance_id))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let snapshot_arrived = Arc::new(tokio::sync::Notify::new());
    let release_snapshot = Arc::new(tokio::sync::Notify::new());
    coordinator.set_reaper_after_snapshot_pause_for_test(
        Arc::clone(&snapshot_arrived),
        Arc::clone(&release_snapshot),
    );
    coordinator.start_reaper();
    tokio::time::timeout(Duration::from_secs(2), snapshot_arrived.notified())
        .await
        .expect("reaper must capture the expired first incarnation");

    coordinator
        .cancel_session(
            instance_id,
            "replace expired incarnation under paused reaper",
        )
        .await
        .unwrap();
    coordinator
        .spawn_session(spawn_req(instance_id).with_time_box(Duration::from_secs(5)))
        .await
        .expect("replacement incarnation spawns while old reaper snapshot is paused");
    release_snapshot.notify_one();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        coordinator.session_state(instance_id),
        Some(ModelSessionState::Ready),
        "stale reaper work must be generation-fenced from the replacement"
    );
    coordinator.stop_reaper();
    coordinator
        .cancel_session(instance_id, "replacement cleanup")
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_all_fences_pending_create_and_closes_future_admission() {
    let (ledger, _drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(200),
        ledger.clone(),
    ));
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2).with_concurrency(2)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(97);
    let spawn = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.spawn_session(spawn_req(instance_id)).await })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while factory.in_flight.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("factory create must enter before orderly drain");

    coordinator
        .drain_all()
        .await
        .expect("drain waits for pending-create compensation");
    spawn
        .await
        .expect("pending spawn task joins")
        .expect_err("drain cancellation prevents the pending spawn from succeeding");
    assert_eq!(coordinator.live_session_count(), 0);
    assert!(coordinator
        .spawn_session(spawn_req(instance(98)))
        .await
        .expect_err("orderly drain permanently closes coordinator admission")
        .to_string()
        .contains("coordinator is draining"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_all_attempts_every_live_session_and_retries_transient_cleanup_failure() {
    let (ledger, _drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    factory.fail_teardown_remaining.store(1, Ordering::SeqCst);
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2).with_concurrency(2)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    coordinator
        .spawn_session(spawn_req(instance(101)))
        .await
        .expect("first live session");
    coordinator
        .spawn_session(spawn_req(instance(102)))
        .await
        .expect("second live session");

    coordinator
        .drain_all()
        .await
        .expect("late drain pass retries the one transient teardown failure");

    assert_eq!(
        factory.teardown_invocations.load(Ordering::SeqCst),
        3,
        "both live sessions must be attempted on the first pass and the failed one retried"
    );
    assert_eq!(
        factory.unload_invocations.load(Ordering::SeqCst),
        2,
        "both owned model runtimes must be unloaded"
    );
    assert_eq!(coordinator.live_session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_pending_spawn_preserves_incumbent_cancellation_owner() {
    let (ledger, _drain_handle) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(250),
        ledger.clone(),
    ));
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(2).with_concurrency(2)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    ));
    let instance_id = instance(99);
    let incumbent = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.spawn_session(spawn_req(instance_id)).await })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while factory.in_flight.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("incumbent factory create must start");
    assert_eq!(coordinator.pending_spawn_count_for_test(), 1);

    assert!(matches!(
        coordinator.spawn_session(spawn_req(instance_id)).await,
        Err(SwarmError::DuplicateInstance(duplicate)) if duplicate == instance_id
    ));
    assert_eq!(
        factory.create_calls.load(Ordering::SeqCst),
        1,
        "a duplicate must not replace the incumbent pending owner or enter the factory"
    );
    assert_eq!(coordinator.pending_spawn_count_for_test(), 1);

    coordinator
        .drain_all()
        .await
        .expect("drain must fence the incumbent pending owner");
    incumbent
        .await
        .expect("incumbent spawn task joins")
        .expect_err("drain cancellation must stop the incumbent create");
    assert_eq!(coordinator.pending_spawn_count_for_test(), 0);
    assert_eq!(coordinator.live_session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resource_allocated_event_failure_exactly_reclaims_spawned_session() {
    let (ledger, drain_handle) = ledger_pair();
    let store = Arc::new(InMemoryStore::default());
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(FailResourceAllocatedSink::default());
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(1).with_concurrency(1)),
        factory.clone(),
        sink.clone(),
        ledger,
    );
    let instance_id = instance(100);

    assert!(matches!(
        coordinator.spawn_session(spawn_req(instance_id)).await,
        Err(SwarmError::EventSinkFailed(message))
            if message.contains("injected ResourceAllocated persistence failure")
    ));
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(factory.teardown_invocations.load(Ordering::SeqCst), 1);
    assert_eq!(factory.unload_invocations.load(Ordering::SeqCst), 1);

    let rows = drain(&drain_handle, store).await;
    assert_eq!(
        count_start_stop(&rows),
        (1, 1),
        "event persistence failure must still close the exact process lifecycle"
    );
    let events = sink
        .events
        .lock()
        .expect("resource-allocation failure sink poisoned");
    assert!(events.iter().any(|event| matches!(
        event,
        SwarmEvent::SessionCancelled {
            instance_id: cancelled,
            ..
        } if *cancelled == instance_id
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        SwarmEvent::ResourceEvicted {
            instance_id: evicted,
            ..
        } if *evicted == instance_id
    )));
}

// ===========================================================================
// D2: concurrent same-instance spawn — exactly one Ready, one
// DuplicateInstance, and ledger START count == STOP count (no orphan START).
// Without the fix the non-atomic check+insert recorded two STARTs and dropped
// the first handle (orphan START, no STOP).
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proof_d2_concurrent_same_instance_no_orphan_start() {
    let (ledger, drain_h) = ledger_pair();
    let store = Arc::new(InMemoryStore::default());
    // Non-trivial load delay so both spawns are genuinely in the factory at the
    // same time, maximising the race window.
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(30),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(8)
        .with_concurrency(8)
        .with_lifetime_spawns(1000);
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(budget),
        factory,
        sink,
        ledger,
    ));

    // Fire the SAME instance_id concurrently many times.
    let iid = instance(0);
    let racers = 6usize;
    let mut js = JoinSet::new();
    let ready = Arc::new(AtomicUsize::new(0));
    let dup = Arc::new(AtomicUsize::new(0));
    for _ in 0..racers {
        let c = coordinator.clone();
        let r = ready.clone();
        let d = dup.clone();
        js.spawn(async move {
            match c.spawn_session(spawn_req(iid)).await {
                Ok(_) => {
                    r.fetch_add(1, Ordering::SeqCst);
                }
                Err(SwarmError::DuplicateInstance(_)) => {
                    d.fetch_add(1, Ordering::SeqCst);
                }
                Err(other) => panic!("unexpected error: {other}"),
            }
        });
    }
    while js.join_next().await.is_some() {}

    assert_eq!(ready.load(Ordering::SeqCst), 1, "exactly one spawn wins");
    assert_eq!(
        dup.load(Ordering::SeqCst),
        racers - 1,
        "all other concurrent spawns get DuplicateInstance"
    );
    assert_eq!(coordinator.live_session_count(), 1);

    // Tear the winner down so its START also gets a STOP.
    coordinator.cancel_session(iid, "cleanup").await.unwrap();

    // Ledger reconciliation: START count == STOP count, no orphan START. Every
    // session that recorded a START (winner + each loser that created before
    // losing the race) has a matching STOP.
    let rows = drain(&drain_h, store).await;
    let (starts, stops) = count_start_stop(&rows);
    assert_eq!(
        starts, stops,
        "START count must equal STOP count: no orphan START (got {starts} starts, {stops} stops)"
    );
}

// ===========================================================================
// D3: an Open breaker GATES the factory — once tripped, subsequent spawns
// return BreakerOpen WITHOUT the factory's create being called (the create
// counter does not increment while suppressed).
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_d3_open_breaker_gates_factory_admission() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::AlwaysFail,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let create_calls = factory.create_calls.clone();
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_lifetime_spawns(1000);
    let config = SwarmConfig::new(budget).with_breaker(BreakerConfig {
        failure_threshold: 3,
        cooldown: Duration::from_secs(60),
    });
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory.clone(),
        sink,
        ledger,
    );

    // Trip the breaker on a SINGLE instance with the same fingerprint. The
    // admission gate keys on the instance's last-seen signature, so we drive
    // the same instance_id to threshold.
    let iid = instance(7);
    for _ in 0..3u32 {
        match coordinator.spawn_session(spawn_req(iid)).await {
            Err(SwarmError::FactoryFailed(_)) | Err(SwarmError::BreakerOpen { .. }) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    // The factory was genuinely entered while tripping (real failures).
    let calls_at_trip = create_calls.load(Ordering::SeqCst);
    assert!(calls_at_trip >= 1, "real factory create() calls happened");

    // Now attempt more spawns of the SAME instance. They must be suppressed
    // BEFORE the factory is called: the create-call counter must NOT increment.
    let mut breaker_open = 0usize;
    for _ in 0..5u32 {
        match coordinator.spawn_session(spawn_req(iid)).await {
            Err(SwarmError::BreakerOpen { .. }) => breaker_open += 1,
            Err(SwarmError::FactoryFailed(_)) => {
                panic!("factory was called while breaker should suppress admission")
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(breaker_open >= 1, "open breaker must suppress later spawns");
    assert_eq!(
        create_calls.load(Ordering::SeqCst),
        calls_at_trip,
        "factory create() must NOT be entered while the breaker gates admission \
         (D3): expected {calls_at_trip}, got {}",
        create_calls.load(Ordering::SeqCst)
    );
}

// ===========================================================================
// C4: a signature that tripped the breaker recovers after a REAL success, not
// only via cooldown. We trip on a failing factory, then swap in a succeeding
// factory and prove the next spawn of that instance heals the breaker.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_c4_breaker_heals_via_real_success() {
    use super::breaker::{BreakerState, FailureFingerprint};
    use super::error::SwarmErrorClass;

    let (ledger, _drain) = ledger_pair();
    // A factory that fails its first 2 creates (same fingerprint) then succeeds
    // once `allow_success` is set. Same instance is re-spawned throughout.
    let factory = Arc::new(HealableFactory::new(ledger.clone(), 2));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_lifetime_spawns(1000);
    // Short cooldown so the breaker half-opens and admits a probe; the REAL
    // success on that probe is what must heal it. The probe alone (half-open)
    // does NOT reset consecutive_failures to 0 — only record_success does, which
    // is exactly the wiring C4 fixes (the old breaker_success_for_instance was a
    // no-op).
    let config = SwarmConfig::new(budget).with_breaker(BreakerConfig {
        failure_threshold: 2,
        cooldown: Duration::from_millis(60),
    });
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory.clone(),
        sink.clone(),
        ledger,
    );

    let fp = FailureFingerprint::compute(SwarmErrorClass::FactoryFailed, &factory.fail_message);

    // Drive the SAME instance to trip the breaker for this signature.
    let iid = instance(3);
    for _ in 0..2 {
        match coordinator.spawn_session(spawn_req(iid)).await {
            Err(SwarmError::FactoryFailed(_)) | Err(SwarmError::BreakerOpen { .. }) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(
        coordinator.breaker_state_for_test(&fp),
        BreakerState::Open,
        "breaker Open after threshold failures"
    );
    assert!(coordinator.breaker_consecutive_failures_for_test(&fp) >= 2);

    // Let the factory succeed from now on, and wait past the cooldown so the
    // breaker half-opens and admits the next probe.
    factory.allow_success();
    tokio::time::sleep(Duration::from_millis(90)).await;

    // The next spawn of this instance is admitted (half-open probe) and the
    // factory now SUCCEEDS. The Ok path heals the tracked signature via a real
    // record_success — fully closing the breaker and resetting the failure
    // count. Without the C4 fix this success would NOT have healed `fp`.
    coordinator.spawn_session(spawn_req(iid)).await.unwrap();

    assert_eq!(
        coordinator.breaker_state_for_test(&fp),
        BreakerState::Closed,
        "a real success must heal the tripped signature (not only cooldown)"
    );
    assert_eq!(
        coordinator.breaker_consecutive_failures_for_test(&fp),
        0,
        "real success resets the consecutive-failure count to 0"
    );
    assert!(
        coordinator.breaker_admits(&fp),
        "healed signature admitted again"
    );

    coordinator.cancel_session(iid, "cleanup").await.unwrap();
}

// ===========================================================================
// C6: cancelling an already-reaped instance does NOT emit a spurious
// SessionCancelled. The event is folded into terminate, after the handle was
// actually removed.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_c6_no_spurious_cancel_event_for_reaped_instance() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4).with_concurrency(4);
    let config = SwarmConfig::new(budget)
        .with_lease_ttl(Duration::from_millis(30))
        .with_reaper_scan_interval(Duration::from_millis(12));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        sink.clone(),
        ledger,
    );
    coordinator.start_reaper();

    let iid = instance(0);
    coordinator.spawn_session(spawn_req(iid)).await.unwrap();
    // Let the reaper reclaim it.
    tokio::time::sleep(Duration::from_millis(140)).await;
    coordinator.stop_reaper();
    assert_eq!(coordinator.live_session_count(), 0);
    let cancels_before = sink.count_of(SwarmFrEventId::SessionCancelled);

    // Cancelling the already-reaped instance must return UnknownInstance and
    // emit NO SessionCancelled event.
    let err = coordinator
        .cancel_session(iid, "late_cancel")
        .await
        .unwrap_err();
    assert!(
        matches!(err, SwarmError::UnknownInstance(_)),
        "cancel of reaped instance is UnknownInstance, got {err}"
    );
    assert_eq!(
        sink.count_of(SwarmFrEventId::SessionCancelled),
        cancels_before,
        "no spurious SessionCancelled for an already-reaped instance"
    );
}

// ===========================================================================
// C5: after many terminal sessions the per-instance accounting maps and the
// breaker signature map do NOT grow without bound (pruned on terminal/evict).
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn proof_c5_maps_do_not_grow_unbounded_after_many_terminals() {
    let (ledger, _drain) = ledger_pair();
    // Each instance: one real factory FAILURE (records a per-instance signature
    // AND a breaker signature) followed by a successful spawn + complete. The
    // failure populates the maps; the terminal eviction + heal must prune them
    // so they stay bounded regardless of how many instances churn through.
    let factory = Arc::new(FailThenSucceedFactory::new(ledger.clone()));
    let sink = Arc::new(RecordingSwarmSink::new());

    let budget = RunBudget::defaulted(4)
        .with_concurrency(4)
        .with_lifetime_spawns(10_000);
    // High breaker threshold so a single failure per instance never trips it
    // (we are testing map growth, not tripping).
    let config = SwarmConfig::new(budget).with_breaker(BreakerConfig {
        failure_threshold: 1000,
        cooldown: Duration::from_secs(1),
    });
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory.clone(),
        sink,
        ledger,
    );

    let n = 200u32;
    let mut peak_signatures = 0usize;
    for i in 0..n {
        let iid = instance(i);
        // First attempt fails for this instance (populates the maps).
        match coordinator.spawn_session(spawn_req(iid)).await {
            Err(SwarmError::FactoryFailed(_)) => {}
            other => panic!("expected first attempt to fail: {other:?}"),
        }
        // Track how big the per-instance signature map ever gets mid-run.
        let (_r, sig) = coordinator.accounting_map_sizes();
        peak_signatures = peak_signatures.max(sig);
        // Second attempt succeeds (heals the signature) then completes.
        coordinator.spawn_session(spawn_req(iid)).await.unwrap();
        coordinator.complete_session(iid).await.unwrap();
    }

    // The maps were populated mid-run (proving the test is not vacuous) ...
    assert!(
        peak_signatures >= 1,
        "the per-instance signature map must have been populated by failures"
    );
    // ... but after each instance terminates they are pruned, so the final size
    // is bounded (here: empty) regardless of n=200.
    assert_eq!(coordinator.live_session_count(), 0);
    let (respawns, signatures) = coordinator.accounting_map_sizes();
    assert_eq!(respawns, 0, "respawn map must be pruned on terminal");
    assert_eq!(
        signatures, 0,
        "per-instance signature map must be pruned (heal-on-success + terminal evict), not grow to n"
    );
    // The breaker signature map is also bounded well below n: healed/settled
    // signatures are pruned by the reaper and closed by success.
    assert!(
        coordinator.breaker_signature_count() < n as usize,
        "breaker signature map must not grow to one-per-instance (got {}, n={n})",
        coordinator.breaker_signature_count()
    );
}

// ---------------------------------------------------------------------------
// Helpers + extra factories used by the new proofs.
// ---------------------------------------------------------------------------

fn count_start_stop(rows: &[LedgerEvent]) -> (usize, usize) {
    let starts = rows
        .iter()
        .filter(|e| matches!(e, LedgerEvent::Start(_)))
        .count();
    let stops = rows
        .iter()
        .filter(|e| matches!(e, LedgerEvent::Stop(_)))
        .count();
    (starts, stops)
}

// ===========================================================================
// FAIL-SCENARIO (2): FAILURE-FINGERPRINT STORM CONTAINMENT. MANY sessions fail
// concurrently with the SAME signature. The class-keyed breaker must trip ONCE
// and then suppress the whole class — NOT spin up N independent breakers. We
// fire a concurrent storm of distinct-instance spawns through an always-failing
// factory (one stable fingerprint), and assert: (a) exactly one BreakerTripped
// event, (b) the breaker tracks exactly ONE signature for the whole storm, and
// (c) the suppression actually bites (later same-signature spawns return
// BreakerOpen), proving the storm was contained by a single breaker.
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fail_scenario_failure_fingerprint_storm_trips_one_breaker_for_the_class() {
    let (ledger, _drain) = ledger_pair();
    // Every create fails with the SAME message -> one stable fingerprint.
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::AlwaysFail,
        Duration::from_millis(2),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    // Wide concurrency + huge lifetime budget so neither cap (not the breaker)
    // is what stops the storm — the breaker must be the thing that contains it.
    let budget = RunBudget::defaulted(32)
        .with_concurrency(32)
        .with_lifetime_spawns(10_000);
    let config = SwarmConfig::new(budget).with_breaker(BreakerConfig {
        failure_threshold: 5,
        cooldown: Duration::from_secs(60),
    });
    let coordinator = Arc::new(SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        sink.clone(),
        ledger,
    ));

    // Storm: 40 DISTINCT instances all fail with the same signature, concurrently.
    let storm = 40u32;
    let mut js = JoinSet::new();
    for i in 0..storm {
        let c = coordinator.clone();
        js.spawn(async move {
            // Drive each instance to its terminal failure; ignore the typed error.
            let _ = c.spawn_session(spawn_req(instance(i))).await;
        });
    }
    while js.join_next().await.is_some() {}

    // (a) The breaker tripped EXACTLY ONCE for the whole storm — one trip event,
    // not one-per-failure and not one-per-instance.
    assert_eq!(
        sink.count_of(SwarmFrEventId::BreakerTripped),
        1,
        "a same-signature storm must trip the class breaker exactly once"
    );
    // (b) ONE breaker for the class: the signature map holds exactly one entry
    // regardless of how many distinct instances stormed (NOT N breakers).
    assert_eq!(
        coordinator.breaker_signature_count(),
        1,
        "the storm must be absorbed by a single class-keyed breaker, not N breakers"
    );
    // (c) The suppression bites: a fresh distinct instance carrying the same
    // signature is gated. We need its last-failure signature recorded first, so
    // spawn once (records the signature, returns BreakerOpen since the class is
    // already open), then confirm a follow-up is also BreakerOpen.
    let probe = instance(9_999);
    let first = coordinator.spawn_session(spawn_req(probe)).await;
    let second = coordinator.spawn_session(spawn_req(probe)).await;
    assert!(
        matches!(second, Err(SwarmError::BreakerOpen { .. })),
        "while the class breaker is open the same-signature spawn is suppressed, got {second:?} \
         (first probe: {first:?})"
    );
}

// ===========================================================================
// FAIL-SCENARIO (3): LEASE-REAPER MASS-RECLAIM. MANY time-boxed sessions all
// expire at (about) the same time. The single reaper must reclaim ALL of them
// with NO orphan: every START the factory recorded gets a matching STOP, so the
// ledger START count == STOP count and the registry is fully drained. This is
// the mass version of proof_3 (which reaped a single session).
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fail_scenario_lease_reaper_mass_reclaim_start_count_equals_stop_count() {
    let (ledger, drain_h) = ledger_pair();
    let store = Arc::new(InMemoryStore::default());
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let sink = Arc::new(RecordingSwarmSink::new());

    // Wide concurrency so all sessions can be live at once; a long configured
    // lease so ONLY the per-spawn time_box drives expiry; a tight scan interval.
    let n = 24u32;
    let budget = RunBudget::defaulted(n as usize)
        .with_concurrency(n as usize)
        .with_lifetime_spawns(10_000);
    let config = SwarmConfig::new(budget)
        .with_lease_ttl(Duration::from_secs(60))
        .with_reaper_scan_interval(Duration::from_millis(20));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        config,
        factory,
        sink.clone(),
        ledger,
    );

    // Spawn ALL N time-boxed sessions FIRST (reaper not yet running) so every
    // session is genuinely live and has recorded its START before any reclaim —
    // a deterministic mass-expiry, not a spawn/reap race. Each is boxed to
    // ~120ms (comfortably longer than the spawn loop) so none expires mid-spawn.
    for i in 0..n {
        coordinator
            .spawn_session(spawn_req(instance(i)).with_time_box(Duration::from_millis(120)))
            .await
            .unwrap();
    }
    assert_eq!(coordinator.live_session_count(), n as usize);

    // NOW start the reaper: every session's box expires (about) together and the
    // single reaper must mass-reclaim them all.
    coordinator.start_reaper();
    // Wait past the box + several scan intervals so the reaper reclaims ALL.
    tokio::time::sleep(Duration::from_millis(500)).await;
    coordinator.stop_reaper();

    // The reaper reclaimed EVERY session — none orphaned in the registry.
    assert_eq!(
        coordinator.live_session_count(),
        0,
        "the reaper must mass-reclaim every expired time-boxed session"
    );
    assert!(sink.contains(SwarmFrEventId::LeaseExpired));
    // One LeaseExpired + one ResourceEvicted per reclaimed session.
    assert_eq!(
        sink.count_of(SwarmFrEventId::LeaseExpired),
        n as usize,
        "exactly one lease-expired event per reclaimed session"
    );

    // Ledger reconciliation: START count == STOP count, no orphan START.
    let rows = drain(&drain_h, store).await;
    let (starts, stops) = count_start_stop(&rows);
    assert_eq!(starts, n as usize, "one START per spawned session");
    assert_eq!(
        starts, stops,
        "mass reclaim must produce START==STOP (no orphan): {starts} starts, {stops} stops"
    );
}

/// The restart of an ended local or official CLI lane, signed in: what a relaunch may change, and who reads it afterwards.
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
mod lane_restart {
    use super::*;
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use crate::storage::surreal::{
        ModelLaneRecordKind, ModelLaneScope, RowFilter, SurrealModelLaneStore, SurrealStorageError, TestFieldMutation,
        TestMutationValue,
    };
    use crate::swarm_orchestration::coordinator::{
        is_no_process_subagent_lane, routing_launch_generation, RoutingRunFailure,
    };
    use crate::swarm_orchestration::model_lane::{
        build_failed_launch_records, build_successful_launch_records, dexterity_spawn_model_session_id,
        lane_restart_model_tests::engine_profile,
        revocation_purpose_tests::{projection, receipt}, DexterityLaunchContract, LaunchAuthority, ModelLaneError,
        ModelLaneKind, ModelLaneProviderKind,
        ModelLaneRecord, ModelLaneResult, ModelLaneRoutingPolicy, ModelLaneRunRecord, ModelLaneStatus,
        ModelLaneStore, NewModelLane, NewModelLaneCloudConsentReceipt, NewModelLaneCloudProjectionPlan,
        NewModelLaneContextBundleArtifactBinding, NewModelLaneMessage, NewModelLanePromotionDecision,
        RuntimeBinding as LaneBinding,
    };
    use crate::swarm_orchestration::routing::{
        ModelLaneRoutingAuthority, ModelLaneRoutingDispatchTarget, ModelLaneRoutingGraph, ModelLaneRoutingStageLaunchPlan,
    };
    use crate::swarm_orchestration::routing_execution::{
        ModelLaneRoutingExecutionContext, ModelLaneRoutingExecutionStore,
    };
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;
    use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    const EXECUTION: &str = "restarted-lane-reader";
    /// What a restart changes in its lane. A local or CLI lane has a new `model_id` as well.
    const RESTARTED_FIELDS: [&str; 9] = ["heartbeat_at_utc", "last_runtime_status_ref", "lease_expires_at_utc", "locus_binding",
        "model_session_id", "process_ownership_ref", "reclaim_after_utc", "restart_generation", "session_id"];

    async fn signed_in<T>(authority: &AuthenticatedModelLaneFixture, action: ResourceAction,
        operation: impl std::future::Future<Output = ModelLaneResult<T>>) -> ModelLaneResult<T> {
        let capability = if action == ResourceAction::Read { "fs.read" } else { "fs.write" };
        authority.operation(ResourceKind::Workspace, &authority.identity.workspace_id, action, capability).await?
            .run_with_configured_registry(authority.capabilities.clone(), operation).await
    }

    /// One stored run and the launches of its only lane.
    struct Launches {
        isolated: IsolatedSurrealTestStore,
        authority: AuthenticatedModelLaneFixture,
        store: ModelLaneStore,
        run: ModelLaneRunRecord,
        request: SpawnRequest,
        live: LiveSession,
        _drain: PumpedProcessLedgerDrain,
    }

    impl Launches {
        async fn create(label: &str) -> Self {
            Self::of(label, spawn_req(instance(51))).await
        }
        /// `request` is a launch without its contract.
        async fn of(label: &str, request: SpawnRequest) -> Self {
            let isolated = IsolatedSurrealTestStore::create().await.expect("isolated restart database");
            let authority = AuthenticatedModelLaneFixture::create(isolated.storage(), label, &[]).await
                .expect("canonical authenticated ModelLane fixture");
            let store = authority.store();
            let (ledger, drain) = ledger_pair();
            let request = DexterityLaunchContract::attach_to_spawn_request(request,
                "WP-KERNEL-012", "MT-172").expect("launch contract");
            let live = ControllableFactory::new(FactoryBehavior::Succeed, Duration::from_millis(1), ledger)
                .create(&request).await.expect("in-process runtime");
            assert_ne!(live.model_id, request.instance_id.model_id, "a load names itself, as in production");
            let (run, _) = build_successful_launch_records(&request, &live).expect("launch records");
            let run = signed_in(&authority, ResourceAction::Create, store.record_run(run)).await.expect("store the run");
            Self { isolated, authority, store, run, request, live, _drain: drain }
        }
        /// The lane of a new launch: another process, load and instance of the same planned model.
        fn launch(&mut self, generation: i64) -> NewModelLane {
            self.live.process_record_id = ProcessOwnershipRecordId::new_v7();
            self.live.model_id = ModelId::new_v7();
            self.request.instance_id.instance += 1;
            self.request.dexterity_launch.as_mut().expect("launch contract").restart_generation = generation;
            build_successful_launch_records(&self.request, &self.live).expect("launch records").1
        }
        /// The lane of the last `launch` if its runtime had not started.
        fn failed_launch(&self) -> NewModelLane {
            build_failed_launch_records(&self.request, &SwarmError::FactoryFailed("no runtime".into()))
                .expect("failed launch records").1
        }
        /// Stores the projection plan and the consent that a cloud `lane` names.
        async fn consent_to(&self, lane: &NewModelLane) {
            let scope = &self.authority.identity.scope;
            let plan_id = lane.projection_plan_ref.clone().expect("projection plan of a cloud lane");
            let plan = signed_in(&self.authority, ResourceAction::Create,
                self.store.record_cloud_projection_plan(NewModelLaneCloudProjectionPlan {
                    projection_plan_id: plan_id.clone(), run_id: lane.run_id.clone(), trace_id: lane.trace_id.clone(),
                    lane_id: Some(lane.lane_id.clone()), model_session_id: Some(lane.model_session_id.clone()),
                    requested_model_id: lane.model_id.clone(), event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
                    ..projection(scope)
                })).await.expect("store the projection plan");
            signed_in(&self.authority, ResourceAction::Create,
                self.store.record_cloud_consent_receipt(NewModelLaneCloudConsentReceipt {
                    consent_receipt_id: lane.consent_receipt_ref.clone().expect("consent of a cloud lane"),
                    projection_plan_id: plan_id, run_id: lane.run_id.clone(), trace_id: lane.trace_id.clone(),
                    lane_id: Some(lane.lane_id.clone()), model_session_id: Some(lane.model_session_id.clone()),
                    requested_model_id: lane.model_id.clone(), event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
                    ..receipt(scope, &plan.projection_plan_hash)
                })).await.expect("store the consent");
        }
        async fn record(&self, lane: NewModelLane) -> ModelLaneResult<ModelLaneRecord> {
            signed_in(&self.authority, ResourceAction::Create, self.store.record_lane(lane)).await
        }
        async fn end(&self, lane: &NewModelLane, status: ModelLaneStatus) -> ModelLaneRecord {
            signed_in(&self.authority, ResourceAction::Create,
                self.store.record_lane_terminal_status(&lane.lane_id, status, "worker stopped")).await.expect("end the lane")
        }
        async fn lanes(&self) -> Vec<ModelLaneRecord> {
            signed_in(&self.authority, ResourceAction::Read, self.store.replay_run(&self.run.run_id)).await
                .expect("signed-in replay").lanes
        }
        /// Whether the database takes `lane` as the successor of version `version`, without the checks of the writer.
        async fn database_accepts(&self, version: i64, lane: &NewModelLane, terms: Vec<String>) -> bool {
            let identity = &self.authority.identity;
            let scope = ModelLaneScope {
                owner_account_id: identity.account_id.clone(), actor_principal_id: identity.principal_id.clone(),
                authenticated_session_id: identity.session_id.clone(), access_space_id: identity.access_space_id.clone(),
                workspace_id: identity.workspace_id.clone(),
            };
            let payload = json!({ "schema_id": "hsk.model_lane@1", "dexterity_kernel": "Dexterity",
                "owner_account_id": &scope.owner_account_id, "actor_principal_id": &scope.actor_principal_id,
                "authenticated_session_id": &scope.authenticated_session_id, "access_space_id": &scope.access_space_id,
                "workspace_id": &scope.workspace_id, "record": lane }).to_string();
            let provider = SurrealModelLaneStore::initialize(self.authority.storage.clone()).await.expect("lane storage");
            let (worker, target, record) = (provider.clone(), scope.clone(), serde_json::to_string(lane).expect("lane JSON"));
            let lane_id = lane.lane_id.clone();
            let written = signed_in(&self.authority, ResourceAction::Create, provider.with_lane_replacement_transaction(
                lane.run_id.clone(), lane.lane_id.clone(), scope, lane.runtime_binding == LaneBinding::Cloud, move || async move {
                    worker.replace_if_version_with_event_id(ModelLaneRecordKind::Lane, &lane_id, version, record, terms, payload,
                        format!("evt-model-lane-{}", uuid::Uuid::now_v7()), &target).await.map_err(ModelLaneError::from)
                })).await;
            matches!(written, Ok(Some(_)))
        }
        /// The database alone and the writer both refuse `lane`, and `stored` stays the only lane. The database
        /// gives no reason: what isolates one is the unaltered lane that it accepts afterwards.
        async fn assert_refused(&self, label: &str, version: i64, lane: NewModelLane, stored: &ModelLaneRecord) {
            assert!(!self.database_accepts(version, &lane, search_terms(&lane)).await, "{label}: the database");
            assert_eq!(self.lanes().await, [stored.clone()], "{label}: the database");
            assert!(self.record(lane).await.is_err(), "{label}: the writer");
            assert_eq!(self.lanes().await, [stored.clone()], "{label}: the writer");
        }
        async fn cleanup(self) {
            let Self { mut isolated, authority, store, .. } = self;
            drop(store);
            drop(authority);
            isolated.cleanup().await.expect("close and clean the restart database");
        }
    }

    /// An official CLI launch as the operator chat requests it. The runtime behind it is the in-process one.
    fn cli_request() -> SpawnRequest {
        spawn_req(instance(51))
            .with_cloud_provider(ProviderKind::OfficialCli, "claude-sonnet")
            .with_official_cli_provider("claude_code")
            .with_sandbox_posture(crate::sandbox::TrustClass::Trusted, crate::sandbox::IsolationTier::Tier1Container,
                std::collections::BTreeSet::from([crate::sandbox::RequiredCapability::HighStdioThroughput]),
                crate::sandbox::NetPolicy::HostInherited, crate::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF)
    }

    fn cloud_request() -> SpawnRequest {
        spawn_req(instance(51))
            .with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o-mini")
            .with_byok_cloud_provider(crate::swarm_orchestration::ByokCloudProvider::OpenAi)
    }

    fn changed_fields(before: &NewModelLane, after: &NewModelLane) -> Vec<String> {
        let (before, after) = (json!(before), json!(after));
        let mut changed = after.as_object().expect("lane object").iter()
            .filter(|&(field, value)| before.get(field) != Some(value)).map(|(field, _)| field.clone()).collect::<Vec<_>>();
        changed.sort();
        changed
    }

    fn search_terms(lane: &NewModelLane) -> Vec<String> {
        vec![format!("lane_id={}", lane.lane_id), format!("run_id={}", lane.run_id), format!("trace_id={}", lane.trace_id),
            format!("session_id={}", lane.session_id), format!("model_session_id={}", lane.model_session_id)]
    }

    fn altered(lane: &NewModelLane, change: impl FnOnce(&mut NewModelLane)) -> NewModelLane {
        let mut lane = lane.clone();
        change(&mut lane);
        lane
    }

    fn set_session(lane: &mut NewModelLane, session: &str) {
        lane.session_id = session.into();
        lane.model_session_id = session.into();
        let locus = lane.locus_binding.as_mut().expect("lane locus");
        locus.session_id = session.into();
        locus.model_session_id = session.into();
    }

    fn set_process(lane: &mut NewModelLane, process: Option<String>) {
        lane.last_runtime_status_ref = process.clone();
        lane.process_ownership_ref = process;
    }

    /// A lease of five minutes as in a launch.
    fn set_times(lane: &mut NewModelLane, heartbeat: chrono::DateTime<chrono::Utc>, reclaim_after_minutes: i64) {
        let after = |minutes| Some((heartbeat + chrono::Duration::minutes(minutes)).to_rfc3339());
        lane.heartbeat_at_utc = after(0);
        lane.lease_expires_at_utc = after(5);
        lane.reclaim_after_utc = after(reclaim_after_minutes);
    }

    #[tokio::test]
    async fn an_ended_local_lane_restarts_with_a_new_launch_and_nothing_else() {
        let mut launches = Launches::create("restart-launch").await;
        let first = launches.launch(0);
        launches.record(first.clone()).await.expect("launch generation 0");
        let ended = launches.end(&first, ModelLaneStatus::Failed).await;
        let mut second = launches.launch(1);
        let mut restarted = RESTARTED_FIELDS.to_vec();
        restarted.push("model_id");
        restarted.sort_unstable();
        assert_eq!(changed_fields(&first, &second), restarted);
        // Each refused lane differs from the accepted one in the named point alone. The exception is the restart that failed
        // to start: it differs in many fields and proves only that the failed form as a whole is refused.
        let now = chrono::Utc::now();
        set_times(&mut second, now, 6);

        let refused: Vec<(&str, NewModelLane)> = vec![
            ("another planned model", altered(&second, |lane| set_session(lane, &format!("swarm-session:{}#9", ModelId::new_v7())))),
            ("a load id that is no UUID", altered(&second, |lane| lane.model_id = Some("model://dexterity/other".into()))),
            ("a session that is no worker", altered(&second, |lane| set_session(lane, "session-by-hand"))),
            ("a locus of another session", altered(&second, |lane|
                lane.locus_binding.as_mut().expect("lane locus").session_id = first.session_id.clone())),
            ("a foreign process prefix", altered(&second, |lane| set_process(lane, Some(format!("process://{}", ModelId::new_v7()))))),
            ("the process of the ended launch", altered(&second, |lane| set_process(lane, first.process_ownership_ref.clone()))),
            ("a status of another process", altered(&second, |lane| lane.last_runtime_status_ref = first.process_ownership_ref.clone())),
            ("a skipped generation", altered(&second, |lane| lane.restart_generation = 2)),
            ("a longer lease", altered(&second, |lane| lane.lease_expires_at_utc = lane.reclaim_after_utc.clone())),
            ("the times of the ended launch", altered(&second, |lane| {
                lane.heartbeat_at_utc = first.heartbeat_at_utc.clone();
                lane.lease_expires_at_utc = first.lease_expires_at_utc.clone();
                lane.reclaim_after_utc = first.reclaim_after_utc.clone();
            })),
            ("a heartbeat in the future", altered(&second, |lane| set_times(lane, now + chrono::Duration::hours(1), 6))),
            ("another reclaim time", altered(&second, |lane| set_times(lane, now, 7))),
            ("another capability", altered(&second, |lane| lane.capability_token_ids.push("capability://added".into()))),
            ("another tool gate", altered(&second, |lane| lane.tool_gate_decision_refs = vec!["toolgate://added".into()])),
            ("another recovery hint", altered(&second, |lane| lane.recovery_hint_ref = Some("usermanual://added".into()))),
            ("another role", altered(&second, |lane| lane.role = "added-role".into())),
            // The lane keeps its ending when a restart fails to start.
            ("a restart that failed to start", launches.failed_launch()),
        ];
        for (label, lane) in refused {
            launches.assert_refused(label, 2, lane, &ended).await;
        }

        assert!(launches.database_accepts(2, &second, search_terms(&second)).await, "restart as generation 1");
        assert_eq!(launches.lanes().await[0].inner, second);
        // The second restart is compared with the launch before it, not with the first one.
        launches.end(&second, ModelLaneStatus::Cancelled).await;
        let third = launches.launch(2);
        let reused = altered(&third, |lane| set_process(lane, second.process_ownership_ref.clone()));
        assert!(launches.record(reused).await.is_err(), "the process of generation 1");
        let stored = launches.record(third.clone()).await.expect("restart as generation 2");
        assert_eq!((&stored.inner, launches.lanes().await), (&third, vec![stored.clone()]));

        let completed = launches.end(&third, ModelLaneStatus::Completed).await;
        let fourth = launches.launch(3);
        assert!(matches!(launches.record(fourth).await, Err(ModelLaneError::IdempotencyConflict(_))), "a completed lane");
        assert_eq!(launches.lanes().await, [completed]);
        launches.cleanup().await;
    }

    #[tokio::test]
    async fn a_lane_whose_first_launch_failed_restarts_without_an_ending() {
        restart_a_failed_launch("restart-unstarted", spawn_req(instance(51))).await;
    }

    #[tokio::test]
    async fn a_cli_lane_whose_first_launch_failed_restarts_without_an_ending() {
        restart_a_failed_launch("restart-cli-unstarted", cli_request()).await;
    }

    async fn restart_a_failed_launch(label: &str, request: SpawnRequest) {
        let mut launches = Launches::of(label, request).await;
        let failed = launches.failed_launch();
        assert!(failed.model_session_id.starts_with("failed-model-session:"));
        let failed = launches.record(failed).await.expect("store the failed launch");
        let restart = launches.launch(1);
        for (label, lane) in [
            ("another planned model", altered(&restart, |lane| set_session(lane, &format!("swarm-session:{}#9", ModelId::new_v7())))),
            ("a kept failure", altered(&restart, |lane| lane.reason_ref = failed.reason_ref.clone())),
            ("the reclaim policy of the failure", altered(&restart, |lane| lane.reclaim_policy_ref = failed.reclaim_policy_ref.clone())),
            ("a second failed launch", launches.failed_launch()),
        ] {
            launches.assert_refused(label, 1, lane, &failed).await;
        }
        launches.record(restart.clone()).await.expect("restart as generation 1");
        launches.end(&restart, ModelLaneStatus::Failed).await;
        let next = launches.launch(2);
        let stored = launches.record(next.clone()).await.expect("restart as generation 2");
        assert_eq!((&stored.inner, launches.lanes().await), (&next, vec![stored.clone()]));
        launches.cleanup().await;
    }

    /// The writer derives the terms itself, so this calls the storage below it.
    #[tokio::test]
    async fn a_restart_stores_exactly_the_search_terms_of_its_new_session() {
        let mut launches = Launches::create("restart-terms").await;
        let first = launches.launch(0);
        launches.record(first.clone()).await.expect("launch generation 0");
        let ended = launches.end(&first, ModelLaneStatus::Failed).await;
        let restart = launches.launch(1);
        let mut additional = search_terms(&restart);
        additional.push("session_id=added".into());
        let mut reordered = search_terms(&restart);
        reordered.swap(0, 1);
        for (label, terms, accepted) in [
            ("the terms of the ended session", search_terms(&first), false), ("an additional term", additional, false),
            ("another order", reordered, false), ("the terms of the new session", search_terms(&restart), true),
        ] {
            assert_eq!(launches.database_accepts(2, &restart, terms).await, accepted, "{label}");
            if !accepted { assert_eq!(launches.lanes().await, [ended.clone()], "{label}"); }
        }
        assert_eq!(launches.lanes().await[0].inner, restart);
        launches.cleanup().await;
    }

    #[tokio::test]
    async fn an_ended_cli_lane_restarts_with_a_new_load_id_and_nothing_else() {
        let mut launches = Launches::of("restart-cli", cli_request()).await;
        let first = launches.launch(0);
        assert_eq!((&first.kind, &first.runtime_binding, &first.launch_authority, &first.provider_kind),
            (&ModelLaneKind::CliModel, &LaneBinding::CliBridge, &LaunchAuthority::CliBridge, &ModelLaneProviderKind::OfficialCli));
        launches.record(first.clone()).await.expect("launch generation 0");
        let ended = launches.end(&first, ModelLaneStatus::Failed).await;
        let second = launches.launch(1);
        assert_ne!(first.model_id, second.model_id, "every registration of the CLI model has its own id");

        let refused: Vec<(&str, NewModelLane)> = vec![
            ("another planned model", altered(&second, |lane| set_session(lane, &format!("swarm-session:{}#9", ModelId::new_v7())))),
            ("a load id that is no UUID", altered(&second, |lane| lane.model_id = Some("claude-sonnet".into()))),
            ("an added engine profile", altered(&second, |lane| lane.engine_profile = Some(engine_profile()))),
            ("a local lane", altered(&second, |lane| {
                lane.kind = ModelLaneKind::LocalModel;
                lane.runtime_binding = LaneBinding::Local;
                lane.launch_authority = LaunchAuthority::ModelRuntime;
                lane.provider_kind = ModelLaneProviderKind::LocalRuntime;
            })),
            ("a local kind", altered(&second, |lane| lane.kind = ModelLaneKind::LocalModel)),
            ("a local runtime", altered(&second, |lane| lane.runtime_binding = LaneBinding::Local)),
            ("a local launch authority", altered(&second, |lane| lane.launch_authority = LaunchAuthority::ModelRuntime)),
            ("a local provider", altered(&second, |lane| lane.provider_kind = ModelLaneProviderKind::LocalRuntime)),
        ];
        for (label, lane) in refused {
            launches.assert_refused(label, 2, lane, &ended).await;
        }
        let stored = launches.record(second.clone()).await.expect("restart as generation 1");
        assert_eq!((&stored.inner, launches.lanes().await), (&second, vec![stored.clone()]));
        launches.cleanup().await;
    }

    /// The model id of a lane with an engine profile is the name in that profile, whatever launched the lane.
    /// Production creates no CLI lane with a profile: this tests the profile condition that both lane types share.
    #[tokio::test]
    async fn an_ended_cli_lane_with_an_engine_profile_keeps_its_model_name() {
        let mut launches = Launches::of("restart-cli-profile", cli_request()).await;
        let named = |lane: &NewModelLane, name: &str| altered(lane, |lane| {
            lane.engine_profile = Some(engine_profile());
            lane.model_id = Some(name.into());
        });
        let first = named(&launches.launch(0), "profile-model");
        launches.record(first.clone()).await.expect("launch generation 0");
        launches.end(&first, ModelLaneStatus::Failed).await;
        let second = launches.launch(1);
        for name in ["other-model".to_owned(), ModelId::new_v7().to_string()] {
            let lane = named(&second, &name);
            assert!(!launches.database_accepts(2, &lane, search_terms(&lane)).await, "{name}: the database");
            assert!(launches.record(lane).await.is_err(), "{name}: the writer");
        }
        let second = named(&second, "profile-model");
        assert_eq!(launches.record(second.clone()).await.expect("restart under the same name").inner, second);
        launches.cleanup().await;
    }

    /// The database half proves the rule. The writer refuses earlier and for another reason: the stored consent names the
    /// first model session, and `record_lane_authorized` checks that before any restart. It has no cloud restart rule there.
    #[tokio::test]
    async fn an_ended_cloud_lane_does_not_restart() {
        let mut launches = Launches::of("restart-cloud", cloud_request()).await;
        let first = launches.launch(0);
        assert_eq!((&first.kind, &first.runtime_binding, &first.launch_authority, &first.provider_kind),
            (&ModelLaneKind::CloudModel, &LaneBinding::Cloud, &LaunchAuthority::CloudLane, &ModelLaneProviderKind::OpenAi));
        launches.consent_to(&first).await;
        launches.record(first.clone()).await.expect("launch generation 0");
        let ended = launches.end(&first, ModelLaneStatus::Failed).await;
        let second = launches.launch(1);
        // The ending above came through the same transaction. The restart changes what an accepted local one changes.
        assert_eq!(changed_fields(&first, &second), RESTARTED_FIELDS);
        launches.assert_refused("a cloud lane", 2, second, &ended).await;
        launches.cleanup().await;
    }

    /// Both terminal events are stored when the last receipt of a cleanup fails. The next pass sends them
    /// again under their ids, and finishes without another teardown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cleanup_whose_completed_receipt_fails_finishes_on_the_next_pass() {
        let mut isolated = IsolatedSurrealTestStore::create().await.expect("isolated cleanup database");
        let authority = AuthenticatedModelLaneFixture::create(isolated.storage(), "completed-receipt", &[]).await
            .expect("canonical authenticated ModelLane fixture");
        let store = authority.store();
        let create = authority.workspace_create().await.expect("the Workspace Create of the login");
        let (events, sink) = DurableEvents::open(&authority.storage, authority.identity.exact.clone()).await;
        let (ledger, _drain) = ledger_pair();
        let factory = ControllableFactory::new(FactoryBehavior::Succeed, Duration::from_millis(1), ledger.clone());
        let teardowns = factory.teardown_invocations.clone();
        let mut config = SwarmConfig::new(RunBudget::defaulted(2)).with_lease_ttl(Duration::from_secs(3600));
        config.teardown_timeout = Duration::from_secs(60);
        let coordinator = SwarmCoordinator::new_with_model_lane_store(config, Arc::new(factory),
            Arc::from(sink), ledger, store.clone());
        let (first, second) = (instance(61), instance(62));
        for instance_id in [first, second] {
            let request = DexterityLaunchContract::attach_to_spawn_request(spawn_req(instance_id),
                "WP-KERNEL-012", "MT-172").expect("local launch contract");
            create.run_with_configured_registry(authority.capabilities.clone(), async {
                Ok(coordinator.spawn_session(request).await)
            }).await.expect("sign in for the launch").expect("spawn the session");
        }
        let cancel = |instance_id: ModelInstanceId, reason: &'static str| {
            let coordinator = &coordinator;
            create.run_with_configured_registry(authority.capabilities.clone(), async move {
                Ok(coordinator.cancel_session(instance_id, reason).await)
            })
        };

        authority.storage.test_admin_query("DEFINE EVENT completed_receipt_failure ON TABLE model_lane_authority \
            WHEN $after.record_kind = 'session_cleanup_receipt' \
                AND encoding::json::decode($after.record_json).status = 'completed' \
            THEN { THROW 'INJECTED_COMPLETED_RECEIPT_FAILURE'; };".to_owned()).await.expect("inject the failure");
        let error = cancel(first, "failed-receipt").await.expect("sign in for the cancel")
            .expect_err("the completed receipt fails");
        assert!(matches!(&error, SwarmError::LedgerFailed(detail)
            if detail.contains("session cleanup receipt persistence failed")), "{error:?}");
        assert_eq!(coordinator.session_state(first), Some(ModelSessionState::Cancelling));
        authority.storage.test_admin_query(
            "REMOVE EVENT completed_receipt_failure ON TABLE model_lane_authority;".to_owned()).await
            .expect("remove the failure");

        coordinator.retry_pending_session_cleanups().await.expect("the repeat of both events is accepted");
        assert_eq!(coordinator.session_state(first), None);
        cancel(second, "ends-afterwards").await.expect("sign in for the cancel").expect("another session can end");
        assert_eq!(coordinator.live_session_count(), 0);
        assert_eq!(teardowns.load(Ordering::SeqCst), 2, "one teardown per session");
        let mut receipts = store.test_cleanup_receipts_bounded(8).await
            .expect("read the cleanup receipts").into_iter()
            .map(|receipt| (receipt.instance_id, receipt.status, receipt.reason)).collect::<Vec<_>>();
        receipts.sort();
        let mut expected = [(first, "failed-receipt"), (second, "ends-afterwards")]
            .map(|(instance_id, reason)| (instance_id.to_string(), "completed".to_owned(), reason.to_owned()));
        expected.sort();
        assert_eq!(receipts, expected);

        events.assert_each_ended_once(&[first, second]).await;
        drop((coordinator, create, store, authority));
        isolated.cleanup().await.expect("close and clean the cleanup database");
    }

    fn anthropic_request() -> SpawnRequest {
        spawn_req(instance(51))
            .with_cloud_provider(ProviderKind::ByokCloud, "claude-3-5-haiku")
            .with_byok_cloud_provider(crate::swarm_orchestration::ByokCloudProvider::Anthropic)
    }

    /// A stored run and the consent to one launch of its cloud lane. The consent names what the preflight of
    /// that launch asks for; no failed lane exists yet.
    async fn consented_launch(label: &str, request: SpawnRequest) -> Launches {
        let mut launches = Launches::of(label, request).await;
        let planned = launches.launch(0);
        assert_eq!(planned.model_session_id, dexterity_spawn_model_session_id(&launches.request));
        let contract = launches.request.dexterity_launch.as_ref().expect("launch contract");
        assert_eq!(planned.model_id.as_ref(), contract.candidate_model_ids.first());
        launches.authority.record_consent_for(&planned).await.expect("store the consent to the planned launch");
        launches
    }

    /// The kinds of all cloud authority rows of the run, read as root.
    async fn cloud_rows(launches: &Launches) -> Vec<String> {
        let inspector = launches.authority.storage.test_inspector();
        let table = inspector.table_selector("model_lane_cloud_authority").await.expect("cloud authority table");
        let of_run = RowFilter::FieldEquals {
            field: table.field("run_id").expect("run id field"), value: launches.run.run_id.as_str().into(),
        };
        let rows = inspector.project(&table, &[table.field("kind").expect("kind field")], of_run).await.expect("cloud rows");
        let mut kinds = rows.iter().map(|row| row.values["kind"].as_str().expect("row kind").to_owned()).collect::<Vec<_>>();
        kinds.sort();
        kinds
    }

    #[tokio::test]
    async fn a_failed_openai_launch_on_an_existing_run_uses_up_its_consent() {
        Box::pin(fail_a_cloud_launch_on_an_existing_run("failed-openai-run", cloud_request())).await;
    }

    #[tokio::test]
    async fn a_failed_anthropic_launch_on_an_existing_run_uses_up_its_consent() {
        Box::pin(fail_a_cloud_launch_on_an_existing_run("failed-anthropic-run", anthropic_request())).await;
    }

    /// The coordinator stores the failed lane under the consent. The stored lane then ends the use of that
    /// consent: neither the routing stage nor a direct second start gets past it.
    async fn fail_a_cloud_launch_on_an_existing_run(label: &str, request: SpawnRequest) {
        let launches = consented_launch(label, request).await;
        let contract = launches.request.dexterity_launch.clone().expect("launch contract");
        let (ledger, _drain) = ledger_pair();
        let factory = ControllableFactory::new(FactoryBehavior::AlwaysFail, Duration::from_millis(1), ledger.clone());
        let failure = factory.fail_message.clone();
        let coordinator = SwarmCoordinator::new_with_model_lane_store(SwarmConfig::new(RunBudget::defaulted(8)),
            Arc::new(factory), Arc::new(RecordingSwarmSink::new()), ledger, launches.store.clone());
        let error = signed_in(&launches.authority, ResourceAction::Create, Box::pin(async {
            Ok(coordinator.spawn_session_for_existing_run(launches.request.clone(), launches.run.clone()).await)
        })).await.expect("sign in for the launch").expect_err("the factory fails");
        // The exact text: the coordinator appends to it when it could not store the failed lane.
        assert!(matches!(&error, SwarmError::FactoryFailed(text) if *text == failure), "{error:?}");
        assert_eq!(coordinator.live_session_count(), 0);

        let lanes = launches.lanes().await;
        let [stored] = lanes.as_slice() else { panic!("one lane, found {}", lanes.len()) };
        assert_eq!((&stored.lane_id, &stored.status, stored.restart_generation),
            (&contract.lane_id, &ModelLaneStatus::Failed, 0));
        assert_eq!(stored.model_session_id, dexterity_spawn_model_session_id(&launches.request));
        assert_eq!(stored.model_id.as_ref(), contract.candidate_model_ids.first());
        assert_eq!((stored.failstate_code.as_deref(), stored.process_ownership_ref.as_deref()), (Some("factory_failed"), None));
        assert!(stored.startup_failure_ref.is_some() && stored.no_os_process_reason_ref.is_some());
        assert_eq!(cloud_rows(&launches).await, ["cloud_lane", "consent_receipt", "projection_plan"], "one lane and no denial");

        // What a routing stage reads before it launches, and what it makes of it.
        let routed = signed_in(&launches.authority, ResourceAction::Update,
            launches.store.routing_stage_lane(&contract.run_id, &contract.lane_id)).await
            .expect("the stage reads its lane").expect("the failed lane is stored");
        assert_eq!(&routed.lane, stored);
        let refused = routing_launch_generation(Some((&routed.lane.status, routed.cloud, routed.lane.restart_generation)));
        assert!(matches!(&refused, Err(RoutingRunFailure::Definite(text))
            if text.contains("one consent covers one launch, and generation 0 is stored as failed")), "{refused:?}");
        // The same session and model, so the consent itself would still allow this start.
        let mut again = launches.request.clone();
        again.dexterity_launch.as_mut().expect("launch contract").restart_generation = 1;
        let started = build_successful_launch_records(&again, &launches.live).expect("launch records").1;
        launches.assert_refused("a second start under the same consent", 1, started, stored).await;
        assert!(build_failed_launch_records(&again, &SwarmError::FactoryFailed("no runtime".into())).is_err(),
            "a cloud lane has no failed restart");

        let consent = contract.consent_receipt_ref.as_deref().expect("consent of the cloud lane");
        let cancelled = signed_in(&launches.authority, ResourceAction::Update, Box::pin(async {
            Ok(coordinator.revoke_cloud_consent_receipt(consent, "operator-action://failed-launch", "no longer needed").await)
        })).await.expect("sign in for the revocation").expect("the consent of a failed lane can be revoked");
        assert!(cancelled.is_empty(), "the lane had ended before: {cancelled:?}");
        assert_eq!(launches.lanes().await, [stored.clone()], "the lane stays failed");
        assert_eq!(cloud_rows(&launches).await, ["cloud_lane", "consent_receipt", "consent_revocation", "projection_plan"]);
        drop(coordinator);
        launches.cleanup().await;
    }

    /// A direct official CLI launch whose contract names a consent. Withdrawn, it is refused before the factory: red
    /// when the launch does not read the consent. A reference without a stored consent reaches the factory, as before.
    #[tokio::test]
    async fn a_cli_launch_reads_its_stored_consent_and_only_records_an_unknown_one() {
        const CONSENT: &str = "cloud-consent-receipt://direct-cli";
        let mut launches = Launches::of("cli-consent-direct", cli_request()).await;
        let mut lane = launches.launch(0);
        lane.projection_plan_ref = Some("cloud-projection-plan://direct-cli".into());
        lane.consent_receipt_ref = Some(CONSENT.into());
        launches.authority.record_consent_with(&lane, |plan, consent| {
            // The writer takes only a BYOK provider. The check of a CLI launch does not compare it.
            plan.provider_kind = Some("openai".into());
            consent.provider_kind = plan.provider_kind.clone();
        }).await.expect("store the consent");
        let (ledger, _drain) = ledger_pair();
        let factory = ControllableFactory::new(FactoryBehavior::AlwaysFail, Duration::from_millis(1), ledger.clone());
        let (failure, calls) = (factory.fail_message.clone(), factory.create_calls.clone());
        let coordinator = SwarmCoordinator::new_with_model_lane_store(SwarmConfig::new(RunBudget::defaulted(8)),
            Arc::new(factory), Arc::new(RecordingSwarmSink::new()), ledger, launches.store.clone());
        signed_in(&launches.authority, ResourceAction::Update, Box::pin(async {
            Ok(coordinator.revoke_cloud_consent_receipt(CONSENT, "operator-action://direct-cli", "no longer wanted").await)
        })).await.expect("sign in for the withdrawal").expect("withdraw the consent");

        for (reference, started) in [(CONSENT, 0), ("cloud-consent-receipt://never-stored", 1)] {
            let mut request = launches.request.clone();
            request.dexterity_launch.as_mut().expect("launch contract").consent_receipt_ref = Some(reference.into());
            let error = signed_in(&launches.authority, ResourceAction::Create, Box::pin(async {
                Ok(coordinator.spawn_session_for_existing_run(request, launches.run.clone()).await)
            })).await.expect("sign in for the launch").expect_err("no session starts");
            assert_eq!(calls.load(Ordering::SeqCst), started, "{reference}: {error:?}");
            match &error {
                SwarmError::LedgerFailed(text) if started == 0 => assert!(
                    text.contains("Dexterity cloud consent preflight failed") && text.contains("ConsentReceipt is revoked"), "{text}"),
                SwarmError::FactoryFailed(text) if started == 1 => assert!(text.contains(&failure), "{text}"),
                other => panic!("{reference}: {other:?}"),
            }
            assert_eq!(coordinator.live_session_count(), 0);
        }
        drop(coordinator);
        launches.cleanup().await;
    }

    /// A consent covers only the login that it was given in. Red when a later login of the same person takes it for an
    /// unknown reference: the program then starts, also on a withdrawn consent. A consent of another person is unknown.
    #[tokio::test]
    async fn a_cli_launch_refuses_a_consent_of_an_earlier_login_and_does_not_know_that_of_another_person() {
        use crate::storage::surreal::CloudModelLaneScope;
        use crate::swarm_orchestration::resource_scope::{AuthenticatedSessionRef, ExactResourceScopeAttribution};
        use crate::test_harness::crdt_workspace::AuthenticatedModelLaneIdentity;
        const WITHDRAWN: &str = "cloud-consent-receipt://withdrawn";
        const KEPT: &str = "cloud-consent-receipt://kept";
        const FOREIGN: &str = "cloud-consent-receipt://foreign";
        const UNKNOWN: &str = "cloud-consent-receipt://never-stored";
        async fn give(login: &AuthenticatedModelLaneFixture, lane: &NewModelLane, consent_id: &str) {
            let name = consent_id.rsplit('/').next().expect("name of the consent");
            let lane = altered(lane, |lane| {
                lane.lane_id = format!("{}-{name}", lane.lane_id);
                lane.projection_plan_ref = Some(format!("cloud-projection-plan://{name}"));
                lane.consent_receipt_ref = Some(consent_id.into());
            });
            login.record_consent_with(&lane, |plan, consent| {
                // The writer takes only a BYOK provider. The check of a CLI launch does not compare it.
                plan.provider_kind = Some("openai".into());
                consent.provider_kind = plan.provider_kind.clone();
            }).await.unwrap_or_else(|error| panic!("{consent_id}: {error}"));
        }

        let mut launches = Launches::of("cli-consent-earlier-login", cli_request()).await;
        let lane = launches.launch(0);
        let first = &launches.authority;
        for consent in [WITHDRAWN, KEPT] { give(first, &lane, consent).await; }
        let other = AuthenticatedModelLaneFixture::create(launches.isolated.storage(), "cli-consent-other-person", &[]).await
            .expect("another person");
        give(&other, &lane, FOREIGN).await;

        let start = |store: ModelLaneStore| {
            let (ledger, drain) = ledger_pair();
            let factory = ControllableFactory::new(FactoryBehavior::AlwaysFail, Duration::from_millis(1), ledger.clone());
            let (failure, calls) = (factory.fail_message.clone(), factory.create_calls.clone());
            let coordinator = SwarmCoordinator::new_with_model_lane_store(SwarmConfig::new(RunBudget::defaulted(8)),
                Arc::new(factory), Arc::new(RecordingSwarmSink::new()), ledger, store);
            (coordinator, failure, calls, drain)
        };
        let (earlier, _, _, _earlier_drain) = start(first.store());
        signed_in(first, ResourceAction::Update, Box::pin(async {
            Ok(earlier.revoke_cloud_consent_receipt(WITHDRAWN, "operator-action://earlier-login", "no longer wanted").await)
        })).await.expect("sign in for the withdrawal").expect("withdraw the consent");

        let identity = &first.identity;
        let session = first.storage.issue_authenticated_session(&identity.account_id, &identity.principal_id,
            &identity.access_space_id, Some(&identity.channel_binding_hash), Duration::from_secs(3600)).await
            .expect("a second login of the same person");
        let scope = identity.scope.clone().with_session(AuthenticatedSessionRef::from_uuid(
            uuid::Uuid::parse_str(&session.session_id).expect("session UUID")));
        let second = AuthenticatedModelLaneFixture::attach(AuthenticatedModelLaneIdentity {
            exact: ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("complete scope"),
            scope, session_id: session.session_id, session_token: session.token, ..identity.clone()
        }, launches.isolated.storage()).await.expect("attach the second login");

        let (coordinator, failure, calls, _drain) = start(second.store());
        for (consent, started) in [(WITHDRAWN, 0), (KEPT, 0), (FOREIGN, 1)] {
            let mut request = launches.request.clone();
            request.dexterity_launch.as_mut().expect("launch contract").consent_receipt_ref = Some(consent.into());
            let error = signed_in(&second, ResourceAction::Create, Box::pin(async {
                Ok(coordinator.spawn_session_for_existing_run(request, launches.run.clone()).await)
            })).await.expect("sign in for the launch").expect_err("no session starts");
            assert_eq!(calls.load(Ordering::SeqCst), started, "{consent}: {error:?}");
            match &error {
                SwarmError::LedgerFailed(text) if started == 0 => assert!(
                    text.contains("Dexterity cloud consent preflight failed") && text.contains(&format!(
                        "ConsentReceipt {consent} belongs to an earlier login; give the consent again in this login")), "{text}"),
                // The run belongs to the first login, so the text also names the failed lane that was not stored.
                SwarmError::FactoryFailed(text) if started == 1 => assert!(text.contains(&failure), "{text}"),
                other => panic!("{consent}: {other:?}"),
            }
            assert_eq!(coordinator.live_session_count(), 0);
        }
        // The check gives the same answer for a consent of another person as for one that nobody stored.
        for consent in [FOREIGN, UNKNOWN] {
            signed_in(&second, ResourceAction::Create, second.store().preflight_cli_consent(consent)).await
                .unwrap_or_else(|error| panic!("{consent}: {error}"));
        }

        // Each value of the login decides on its own, and a login is not another login to itself.
        let of = |login: &AuthenticatedModelLaneIdentity| CloudModelLaneScope {
            owner_account_id: login.account_id.clone(), actor_principal_id: login.principal_id.clone(),
            authenticated_session_id: login.session_id.clone(), access_space_id: login.access_space_id.clone(),
            workspace_id: login.workspace_id.clone(),
        };
        let (own, foreign) = (of(&second.identity), of(&other.identity));
        for (label, scope, stored) in [
            ("the second login", own.clone(), true),
            ("the first login", of(identity), false),
            ("another account", CloudModelLaneScope { owner_account_id: foreign.owner_account_id, ..own.clone() }, false),
            ("another principal", CloudModelLaneScope { actor_principal_id: foreign.actor_principal_id, ..own.clone() }, false),
            ("another access space", CloudModelLaneScope { access_space_id: foreign.access_space_id, ..own.clone() }, false),
            ("another workspace", CloudModelLaneScope { workspace_id: foreign.workspace_id, ..own.clone() }, false),
        ] {
            assert_eq!(first.storage.another_login_stored_cloud_consent(KEPT, &scope).await.expect(label), stored, "{label}");
        }
        drop((earlier, coordinator, second, other));
        launches.cleanup().await;
    }

    /// A failed lane gets no exception from the consent check, in the writer or in the database alone.
    #[tokio::test]
    async fn a_failed_cloud_lane_needs_the_session_and_the_model_of_its_consent() {
        let launches = consented_launch("failed-cloud-identity", cloud_request()).await;
        let (run, failed) = build_failed_launch_records(&launches.request, &SwarmError::FactoryFailed("no runtime".into()))
            .expect("failed launch records");
        let in_session = |session: String| altered(&failed, |lane| {
            lane.locus_binding.as_mut().expect("lane locus").model_session_id = session.clone();
            lane.model_session_id = session;
        });
        let instance_id = launches.request.instance_id;
        for (label, field, lane) in [
            ("the placeholder of a local lane", "ProjectionPlan.model_session_id must match lane.model_session_id",
                in_session(format!("failed-model-session:{instance_id}"))),
            ("another session", "ProjectionPlan.model_session_id must match lane.model_session_id",
                in_session(format!("swarm-session:{}#9", ModelId::new_v7()))),
            ("the planned id instead of the model", "ProjectionPlan.requested_model_id must match lane.model_id",
                altered(&failed, |lane| lane.model_id = Some(instance_id.model_id.to_string()))),
            ("another model", "ProjectionPlan.requested_model_id must match lane.model_id",
                altered(&failed, |lane| lane.model_id = Some("model://dexterity/byok_cloud/other".into()))),
        ] {
            let writer = signed_in(&launches.authority, ResourceAction::Create,
                launches.store.record_existing_run_launch(&launches.run, (run.clone(), lane.clone()), None)).await;
            assert!(matches!(&writer, Err(ModelLaneError::InvalidInput(text)) if text == field), "{label}: {writer:?}");
            let database = signed_in(&launches.authority, ResourceAction::Create,
                launches.store.test_record_cloud_lane_without_launch_check(lane)).await;
            assert!(matches!(&database, Err(ModelLaneError::Surreal(SurrealStorageError::InvalidCloudModelLaneRecord {
                reason: "authority write returned no unique row" }))), "{label}: {database:?}");
            assert_eq!(cloud_rows(&launches).await, ["consent_receipt", "projection_plan"], "{label}");
            assert!(launches.lanes().await.is_empty(), "{label}");
        }
        // The unaltered lane passes the same database rule, so each refusal above comes from its one change.
        signed_in(&launches.authority, ResourceAction::Create,
            launches.store.test_record_cloud_lane_without_launch_check(failed)).await.expect("the consented failed lane");
        assert_eq!(cloud_rows(&launches).await, ["cloud_lane", "consent_receipt", "projection_plan"]);
        launches.cleanup().await;
    }

    /// The SubagentManager may write only for a lane of its own that has no process.
    #[test]
    fn a_lane_belongs_to_the_subagent_manager_only_with_each_of_its_marks() {
        let request = DexterityLaunchContract::attach_to_spawn_request(spawn_req(instance(52)),
            "WP-KERNEL-012", "MT-172").expect("launch contract");
        let (_, local) = build_failed_launch_records(&request, &SwarmError::FactoryFailed("no runtime".into()))
            .expect("the lane of a local launch");
        assert!(!is_no_process_subagent_lane(&local), "a local lane");
        let subagent = altered(&local, |lane| {
            lane.kind = ModelLaneKind::Subagent;
            lane.runtime_binding = LaneBinding::Subagent;
            lane.launch_authority = LaunchAuthority::SubagentManager;
            lane.process_ownership_ref = None;
            lane.no_os_process_reason_ref = Some("no-os-process://subagent".into());
        });
        assert!(is_no_process_subagent_lane(&subagent));
        for (label, lane) in [
            ("another kind", altered(&subagent, |lane| lane.kind = ModelLaneKind::LocalModel)),
            ("another runtime", altered(&subagent, |lane| lane.runtime_binding = LaneBinding::Local)),
            ("another launch authority", altered(&subagent, |lane| lane.launch_authority = LaunchAuthority::ModelRuntime)),
            ("a process", altered(&subagent, |lane| lane.process_ownership_ref = Some("process-ledger://subagent".into()))),
            ("no reason for the missing process", altered(&subagent, |lane| lane.no_os_process_reason_ref = None)),
        ] {
            assert!(!is_no_process_subagent_lane(&lane), "{label}");
        }
    }

    /// Stores an execution on the run of `launches` whose local stage has its lane.
    async fn begin_routing(launches: &Launches, lane: &NewModelLane) {
        let (run, store) = (&launches.run, &launches.store);
        let locus = run.locus_binding.clone().expect("run locus");
        let payload = json!({ "schema_id": "hsk.model_lane_promoted_artifact@1", "artifact_version": "1", "body": "routing input" });
        let sha256 = hex::encode(Sha256::digest(payload.to_string()));
        let artifact_ref = format!("artifact://routing-input/{}", run.run_id);
        let artifact: NewModelLaneContextBundleArtifactBinding = serde_json::from_value(json!({
            "artifact_binding_id": format!("artifact-binding-{}", run.run_id), "run_id": &run.run_id, "trace_id": &run.trace_id,
            "artifact_ref": &artifact_ref, "artifact_payload_ref": &artifact_ref, "artifact_sha256": &sha256, "content_hash": &sha256,
            "artifact_kind": "model_lane_promoted_artifact",
            "artifact_manifest_ref": format!("artifact-manifest://routing-input/{}", run.run_id), "payload_json": payload,
            "event_ledger_stream_id": &run.event_ledger_stream_id, "work_packet_id": &run.work_packet_id,
            "micro_task_id": &run.micro_task_id, "task_board_id": &run.task_board_id, "owner_session": &run.owner_session,
            "idempotency_key": format!("artifact-binding-{}", run.run_id), "created_at_utc": "2026-09-02T00:01:00Z",
            "diagnostic_payload": {},
        })).expect("routing input artifact");
        let message: NewModelLaneMessage = serde_json::from_value(json!({
            "message_id": format!("message-{}", run.run_id), "run_id": &run.run_id, "trace_id": &run.trace_id,
            "message_span_id": format!("span-message-{}", run.run_id), "parent_span_id": &lane.lane_span_id,
            "linked_span_contexts": [&run.trace_id], "from_lane_id": &lane.lane_id, "to_lane": { "target_kind": "coordinator" },
            "routing": { "target_role": "coordinator", "target_session": &run.coordinator_session_id,
                "correlation_id": format!("correlation-{}", run.run_id), "requires_ack": true },
            "kind": "proposal", "authority": "advisory", "summary": "routing input",
            "payload_ref": &artifact_ref, "payload_sha256": &sha256,
            "event_ledger_stream_id": &run.event_ledger_stream_id, "tool_gate_decision_refs": ["tool-gate://routing-input"],
            "coordinator_session_id": &run.coordinator_session_id, "work_packet_id": &run.work_packet_id,
            "micro_task_id": &run.micro_task_id, "task_board_id": &run.task_board_id, "owner_session": &run.owner_session,
            "locus_binding": &locus, "idempotency_key": format!("message-{}", run.run_id), "replay_order_key": "0010-input",
            "created_at_utc": "2026-09-02T00:01:30Z", "diagnostic_payload": {},
        })).expect("routing input message");
        let message = signed_in(&launches.authority, ResourceAction::Create, async {
            store.record_context_bundle_artifact_binding(artifact).await?;
            store.record_message(message).await
        }).await.expect("persist the routing input");
        let input_ref = format!("model-lane-message://{}", message.message_id);
        let policy = ModelLaneRoutingPolicy::OperatorLane;
        let plan = ModelLaneRoutingGraph::for_policy(policy).stages.iter().map(|stage| {
            let local = stage.target == ModelLaneRoutingDispatchTarget::LocalModel;
            ModelLaneRoutingStageLaunchPlan {
                stage_id: stage.stage_id.clone(), dispatch_target: stage.target, provider: None,
                lane_id: Some(if local { lane.lane_id.clone() } else { format!("operator-{}", lane.lane_id) }),
                model_id: local.then(|| launches.request.instance_id.model_id.to_string()),
            }
        }).collect::<Vec<_>>();
        let decision: NewModelLanePromotionDecision = serde_json::from_value(json!({
            "decision_id": format!("select-{}", run.run_id), "run_id": &run.run_id, "trace_id": &run.trace_id,
            "decision_span_id": format!("span-select-{}", run.run_id), "linked_span_contexts": [&run.trace_id],
            "coordinator_session_id": &run.coordinator_session_id, "routing_policy": policy, "routing_launch_plan": plan,
            "input_refs": [&input_ref], "selected_input_refs": [&input_ref], "rejected_input_refs": [],
            "operator_authority_ref": "operator://lane-restart",
            "expected_event_ledger_aggregate_type": "model_lane_message",
            "expected_event_ledger_aggregate_id": &message.message_id, "expected_event_ledger_version": message.event_stream_version,
            "base_snapshot_ref": "not-applicable", "current_base_snapshot_ref": "not-applicable",
            "state_vector": "not-applicable", "current_state_vector": "not-applicable",
            "schema_id": "hsk.model_lane_message@1", "deterministic_tie_break_rule": "lowest_event_seq",
            "promotion_gate_ref": "promotion-gate://lane-restart", "promotion_receipt_ref": "promotion-receipt://lane-restart",
            "promoted_artifact_ref": &artifact_ref, "promoted_artifact_sha256": &sha256, "promoted_artifact_version": "1",
            "event_ledger_stream_id": &run.event_ledger_stream_id, "work_packet_id": &run.work_packet_id,
            "micro_task_id": &run.micro_task_id, "task_board_id": &run.task_board_id, "owner_session": &run.owner_session,
            "idempotency_key": format!("select-{}", run.run_id), "replay_order_key": "0020-select",
            "created_at_utc": "2026-09-02T00:02:00Z", "diagnostic_payload": {},
        })).expect("selecting decision");
        let decision = launches.authority.seed_selecting_decision(decision).await;
        let authority = ModelLaneRoutingAuthority { cloud_consent_receipt_ref: None, validator_authority_ref: None,
            operator_authority_ref: decision.operator_authority_ref.clone() };
        let context = ModelLaneRoutingExecutionContext {
            run_id: run.run_id.clone(), trace_id: run.trace_id.clone(), run_span_id: run.run_span_id.clone(),
            coordinator_session_id: run.coordinator_session_id.clone(), locus_ref: locus.locus_binding_ref,
            work_packet_id: run.work_packet_id.clone().expect("run work packet"), micro_task_id: run.micro_task_id.clone(),
            task_board_id: run.task_board_id.clone().expect("run task board"), owner_session: run.owner_session.clone(),
            initial_input_ref: input_ref, initial_input_sha256: sha256,
        };
        let executor = ModelLaneRoutingExecutionStore::with_lease(store.clone(), "worker", 600_000);
        signed_in(&launches.authority, ResourceAction::Create, async {
            executor.begin_execution(EXECUTION, &decision.decision_id, &authority, context).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("create the execution under Create");
    }

    /// The lanes that `authority` reads as sources of a transition of the execution.
    async fn transition_lanes(authority: &AuthenticatedModelLaneFixture, run_id: &str) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        let store = authority.store();
        let (reader, run_id) = (store.clone(), run_id.to_owned());
        signed_in(authority, ResourceAction::Update, store.with_routing_transition(EXECUTION.into(), false, move || async move {
            Ok(reader.routing_source_replay(&run_id).await?.lanes)
        })).await
    }

    #[tokio::test]
    async fn a_routing_transition_reads_an_ended_and_a_restarted_lane_of_its_own_scope_alone() {
        let mut launches = Launches::create("restart-routing").await;
        let first = launches.launch(0);
        let stored = launches.record(first.clone()).await.expect("launch generation 0");
        begin_routing(&launches, &first).await;
        let run_id = launches.run.run_id.clone();
        assert_eq!(transition_lanes(&launches.authority, &run_id).await.expect("a live lane"), [stored]);
        let ended = launches.end(&first, ModelLaneStatus::Failed).await;
        assert_eq!(transition_lanes(&launches.authority, &run_id).await.expect("an ended lane"), [ended.clone()]);
        let second = launches.launch(1);
        let restarted = launches.record(second).await.expect("restart as generation 1");
        assert_eq!(transition_lanes(&launches.authority, &run_id).await.expect("a restarted lane"), [restarted.clone()]);

        let foreign = AuthenticatedModelLaneFixture::create(launches.isolated.storage(), "restart-routing-foreign", &[]).await
            .expect("another authenticated account");
        assert!(transition_lanes(&foreign, &run_id).await.is_err(), "another account cannot open the transition");

        // The head receipt of the lane with one foreign or broken field, written as root.
        let storage = &launches.authority.storage;
        let ledger = storage.test_inspector().table_selector("kernel_event_ledger").await.expect("select the EventLedger");
        let identity = &launches.authority.identity;
        for (label, event, field, own, wrong) in [
            ("a foreign workspace", &restarted, "workspace_id", &identity.workspace_id, &foreign.identity.workspace_id),
            ("a foreign session", &restarted, "authenticated_session_id", &identity.session_id, &foreign.identity.session_id),
            ("a skipped predecessor", &restarted, "causation_id", &ended.event_ledger_event_id, &launches.run.event_ledger_event_id),
        ] {
            let write = |value: &String| TestFieldMutation::new(ledger.field(field).expect("cataloged field"),
                TestMutationValue::string(value.clone()));
            let mutator = storage.test_mutator();
            mutator.update_row(&ledger, event.event_ledger_event_id.as_str(), &[write(wrong)]).await.expect("damage the receipt");
            let read = transition_lanes(&launches.authority, &run_id).await;
            assert!(!matches!(&read, Ok(lanes) if !lanes.is_empty()), "{label}: {read:?}");
            mutator.update_row(&ledger, event.event_ledger_event_id.as_str(), &[write(own)]).await.expect("restore the receipt");
            assert_eq!(transition_lanes(&launches.authority, &run_id).await.expect(label), [restarted.clone()], "{label}");
        }
        drop(ledger);
        drop(foreign);
        launches.cleanup().await;
    }
}

// ===========================================================================
// FAIL-SCENARIO (4): OVERLOAD ESCALATION under saturation. When the local lane
// reports LocalOutcome::Overloaded (concurrency saturated / memory pressure),
// the routing policy escalates the task to CLOUD to relieve load — WITHOUT
// tripping the local breaker (overload is transient capacity, not a lane
// fault), so the local lane stays admissible afterward. A ForceLocal task under
// the same saturation must NOT escalate (data-residency blocks egress). This
// drives the real RoutingPolicy through a saturation-driven Overloaded storm.
// ===========================================================================
#[test]
fn fail_scenario_overload_escalates_to_cloud_without_tripping_local_breaker() {
    use super::routing::{
        CloudProvider, LocalOutcome, RoutingDecision, RoutingPolicy, RoutingRequest, TaskClass,
        TaskTier,
    };
    use std::time::Instant;

    let mut policy = RoutingPolicy::with_default();
    let now = Instant::now();

    let base = |class: TaskClass| {
        RoutingRequest::new(class, 100, 100)
            .with_local_model("tinyllama.safetensors")
            .with_cloud_model("claude-sonnet-4")
    };

    // Saturation storm: 16 routine tasks each report Overloaded from the local
    // lane. Every one must escalate to CLOUD (relieve load) AND must NOT charge
    // the local breaker (healthy lane, just saturated).
    let saturation = 16;
    for _ in 0..saturation {
        let decision = policy
            .route(
                &base(TaskClass::Routine).with_local_outcome(LocalOutcome::Overloaded),
                now,
            )
            .expect("overloaded routine escalates to cloud");
        assert_eq!(
            decision.tier(),
            TaskTier::Cloud,
            "an overloaded local lane must escalate the task to cloud to relieve load"
        );
        assert!(
            matches!(
                decision,
                RoutingDecision::Cloud {
                    provider: CloudProvider::Anthropic,
                    ..
                }
            ),
            "escalation targets the first-preference cloud provider"
        );
    }

    // The local breaker was NOT tripped by the overload storm: a fresh routine
    // task with NO prior outcome still routes LOCAL (the healthy lane is intact).
    // Had overload (wrongly) charged the breaker, 16 > threshold 5 would have
    // suppressed local and forced this to cloud.
    let healthy = policy
        .route(&base(TaskClass::Routine), now)
        .expect("local lane still admissible after overload storm");
    assert_eq!(
        healthy.tier(),
        TaskTier::Local,
        "overload must NOT trip the local breaker; the healthy local lane stays admissible"
    );

    // Data-residency: a ForceLocal task under the SAME saturation must NOT
    // escalate — ForceLocal blocks egress to cloud even when overloaded.
    let force_local = policy
        .route(
            &base(TaskClass::ForceLocal).with_local_outcome(LocalOutcome::Overloaded),
            now,
        )
        .expect("force-local task routes locally even under overload");
    assert_eq!(
        force_local.tier(),
        TaskTier::Local,
        "ForceLocal blocks overload escalation: no data egress to cloud under load"
    );
}

/// A factory that fails the FIRST create attempt for each distinct instance
/// (same fingerprint) and succeeds on every subsequent attempt. Used to
/// populate then prune the per-instance accounting maps (C5).
struct FailThenSucceedFactory {
    ledger: LedgerBatcher,
    seen: Mutex<std::collections::HashSet<ModelInstanceId>>,
    unloaded: Arc<AtomicUsize>,
    fail_message: String,
}

impl FailThenSucceedFactory {
    fn new(ledger: LedgerBatcher) -> Self {
        Self {
            ledger,
            seen: Mutex::new(std::collections::HashSet::new()),
            unloaded: Arc::new(AtomicUsize::new(0)),
            fail_message: "fail-then-succeed deterministic first-attempt failure".to_string(),
        }
    }
}

#[async_trait]
impl ModelSessionFactory for FailThenSucceedFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let first_time = {
            let mut seen = self.seen.lock().unwrap();
            seen.insert(request.instance_id)
        };
        if first_time {
            return Err(SwarmError::FactoryFailed(self.fail_message.clone()));
        }
        let record_id = ProcessOwnershipRecordId::new_v7();
        let os_pid = 60000 + request.instance_id.instance;
        let start = ProcessStart::new(
            ProcessEngineKind::LlamaCpp,
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(record_id.as_uuid())
        .with_os_pid(os_pid)
        .with_parent_session_id(request.parent_session_id.clone());
        self.ledger
            .record_start(start)
            .map_err(|e| SwarmError::LedgerFailed(e.to_string()))?;

        let loaded = Arc::new(AtomicBool::new(false));
        let mut owned = ControllableWorker::new(self.unloaded.clone(), Arc::clone(&loaded));
        let model_id = owned
            .load(test_load_spec())
            .await
            .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
        let owned = Arc::new(tokio::sync::Mutex::new(owned));
        let shared = ControllableWorker::new(self.unloaded.clone(), loaded);
        let teardown: super::factory::SessionTeardown = Arc::new(move || {
            let owned = Arc::clone(&owned);
            Box::pin(async move {
                owned
                    .lock()
                    .await
                    .unload(model_id)
                    .await
                    .map_err(|e| SwarmError::Internal(e.to_string()))
            })
        });
        Ok(LiveSession::new(
            Arc::new(shared),
            model_id,
            CancellationToken::new(),
            teardown,
            record_id,
            os_pid,
        ))
    }
}

/// A factory that fails its first `fail_first` creates (same fingerprint) then
/// succeeds once `allow_success` is set — used to prove the breaker heals via a
/// real success (C4).
struct HealableFactory {
    ledger: LedgerBatcher,
    fail_remaining: AtomicUsize,
    allow_success: AtomicBool,
    unloaded: Arc<AtomicUsize>,
    fail_message: String,
}

impl HealableFactory {
    fn new(ledger: LedgerBatcher, fail_first: usize) -> Self {
        Self {
            ledger,
            fail_remaining: AtomicUsize::new(fail_first),
            allow_success: AtomicBool::new(false),
            unloaded: Arc::new(AtomicUsize::new(0)),
            fail_message: "healable factory deterministic failure".to_string(),
        }
    }

    fn allow_success(&self) {
        self.allow_success.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl ModelSessionFactory for HealableFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let still_failing = self.fail_remaining.load(Ordering::SeqCst) > 0;
        if still_failing && !self.allow_success.load(Ordering::SeqCst) {
            self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
            return Err(SwarmError::FactoryFailed(self.fail_message.clone()));
        }
        let record_id = ProcessOwnershipRecordId::new_v7();
        let os_pid = 50000 + request.instance_id.instance;
        let start = ProcessStart::new(
            ProcessEngineKind::LlamaCpp,
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(record_id.as_uuid())
        .with_os_pid(os_pid)
        .with_parent_session_id(request.parent_session_id.clone());
        self.ledger
            .record_start(start)
            .map_err(|e| SwarmError::LedgerFailed(e.to_string()))?;

        let loaded = Arc::new(AtomicBool::new(false));
        let mut owned = ControllableWorker::new(self.unloaded.clone(), Arc::clone(&loaded));
        let model_id = owned
            .load(test_load_spec())
            .await
            .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
        let owned = Arc::new(tokio::sync::Mutex::new(owned));
        let shared = ControllableWorker::new(self.unloaded.clone(), loaded);
        let teardown: super::factory::SessionTeardown = Arc::new(move || {
            let owned = Arc::clone(&owned);
            Box::pin(async move {
                owned
                    .lock()
                    .await
                    .unload(model_id)
                    .await
                    .map_err(|e| SwarmError::Internal(e.to_string()))
            })
        });
        Ok(LiveSession::new(
            Arc::new(shared),
            model_id,
            CancellationToken::new(),
            teardown,
            record_id,
            os_pid,
        ))
    }
}

// ===========================================================================
// WP-1 MT-021 AC-3: the operator-facing swarm concurrency control must bind to
// real runtime behaviour.
//
// These exist because the route and `set_max_concurrent` previously had NO
// behavioural coverage at all, and the uncovered path was wrong: lowering
// reclaimed only the permits that were free at request time and then FORGOT the
// remainder, so a cap lowered while sessions ran settled at an arbitrary
// intermediate value and the freed permits were recycled into new spawns. The
// control appeared to work and did not. AC-3 exists to remove exactly that.
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn mt021_lowering_max_concurrent_is_cooperative_and_converges_to_the_request() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(16).with_concurrency(4)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    assert_eq!(coordinator.max_concurrent(), 4);

    let a = instance(1);
    let b = instance(2);
    coordinator.spawn_session(spawn_req(a)).await.unwrap();
    coordinator.spawn_session(spawn_req(b)).await.unwrap();

    // Ask for 1 while two of the four permits are held by running sessions.
    let in_force = coordinator.set_max_concurrent(1);
    assert_eq!(
        in_force, 2,
        "only the two FREE permits may be reclaimed; the held ones must not be"
    );
    assert_eq!(
        coordinator.requested_max_concurrent(),
        1,
        "the unapplied remainder of the request must be remembered"
    );
    assert_eq!(
        coordinator.live_session_count(),
        2,
        "HBR-QUIET-003: a settings change must never kill a running session"
    );

    // The cap in force is 2 and both are held, so admission is closed.
    assert!(matches!(
        coordinator
            .spawn_session(spawn_req(instance(3)))
            .await
            .unwrap_err(),
        SwarmError::ConcurrencyCapReached { .. }
    ));

    // One session finishes. THIS is the regression: its permit must be retired
    // toward the target, not recycled into the next spawn.
    coordinator.complete_session(a).await.unwrap();
    assert_eq!(
        coordinator.max_concurrent(),
        1,
        "a permit freed after a lowering request must be retired, not reused"
    );
    assert!(
        matches!(
            coordinator
                .spawn_session(spawn_req(instance(4)))
                .await
                .unwrap_err(),
            SwarmError::ConcurrencyCapReached { .. }
        ),
        "the freed permit must not admit a spawn above the requested cap"
    );

    // With the last session done the request is fully applied, and the one
    // remaining permit still admits work: converged to 1, not wedged at 0.
    coordinator.complete_session(b).await.unwrap();
    assert_eq!(coordinator.max_concurrent(), 1);
    assert_eq!(coordinator.requested_max_concurrent(), 1);
    coordinator
        .spawn_session(spawn_req(instance(5)))
        .await
        .expect("the converged cap of 1 must still admit one session");

    coordinator.drain_all().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mt021_raising_max_concurrent_admits_at_once_and_cancels_a_pending_lowering() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(16).with_concurrency(2)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    let a = instance(11);
    let b = instance(12);
    coordinator.spawn_session(spawn_req(a)).await.unwrap();
    coordinator.spawn_session(spawn_req(b)).await.unwrap();
    assert!(matches!(
        coordinator
            .spawn_session(spawn_req(instance(13)))
            .await
            .unwrap_err(),
        SwarmError::ConcurrencyCapReached { .. }
    ));

    // A lowering that cannot apply at all (both permits held) leaves a deficit.
    assert_eq!(coordinator.set_max_concurrent(1), 2);
    assert_eq!(coordinator.requested_max_concurrent(), 1);

    // Raising again must CANCEL that pending lowering rather than let it drain
    // later and silently undo the operator's newer instruction.
    assert_eq!(coordinator.set_max_concurrent(4), 4);
    assert_eq!(coordinator.requested_max_concurrent(), 4);
    coordinator
        .spawn_session(spawn_req(instance(14)))
        .await
        .expect("raising the cap must admit a waiting spawn immediately");

    // Completing a session must not now retire its permit: nothing is pending.
    coordinator.complete_session(a).await.unwrap();
    assert_eq!(coordinator.max_concurrent(), 4);

    coordinator.drain_all().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mt021_max_concurrent_of_zero_is_clamped_to_one_not_wedged() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(8).with_concurrency(3)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );

    // Zero would leave no way to admit the spawn that releases a permit, so it
    // is held at 1. `requested` must report the CLAMPED value, otherwise
    // `fully_applied` on the route could never become true.
    assert_eq!(coordinator.set_max_concurrent(0), 1);
    assert_eq!(coordinator.requested_max_concurrent(), 1);
    coordinator
        .spawn_session(spawn_req(instance(21)))
        .await
        .expect("a clamped cap of 1 must still admit one session");

    coordinator.drain_all().await.unwrap();
}

/// N1 / MT-172: the production constructors require the Dexterity launch
/// contract. A contract-less spawn is refused before the factory is entered;
/// only the test-only constructor may dispatch without one. Fails if
/// `dexterity_launch_required` goes back to a constant false.
#[tokio::test(flavor = "multi_thread")]
async fn n1_production_constructor_refuses_launch_without_dexterity_contract() {
    let (ledger, _drain) = ledger_pair();
    let factory = Arc::new(ControllableFactory::new(
        FactoryBehavior::Succeed,
        Duration::from_millis(1),
        ledger.clone(),
    ));
    let coordinator = SwarmCoordinator::new(
        SwarmConfig::new(RunBudget::defaulted(8).with_concurrency(3)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger.clone(),
    );
    let err = coordinator
        .spawn_session(spawn_req(instance(31)))
        .await
        .expect_err("a production coordinator must refuse a launch without the contract");
    match &err {
        SwarmError::LedgerFailed(detail) => assert!(
            detail.contains("require SpawnRequest::with_dexterity_launch"),
            "must be the Dexterity launch-contract guard; got {detail}"
        ),
        other => panic!("expected the Dexterity launch-contract guard, got {other}"),
    }
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(coordinator.live_session_count(), 0);

    let legacy = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
        SwarmConfig::new(RunBudget::defaulted(8).with_concurrency(3)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    legacy
        .spawn_session(spawn_req(instance(32)))
        .await
        .expect("the test-only constructor may dispatch without the contract");
    assert_eq!(factory.create_calls.load(Ordering::SeqCst), 1);
    legacy.drain_all().await.unwrap();
}

/// The store side of a routing execution under its signed-in login: the launch of a stage through
/// `record_existing_run_launch`, and the first transition of the execution.
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
mod stage_enrollment {
    use super::*;
    use crate::storage::surreal::resource_authority::{
        AuthorizationDecision, AuthorizationRequest, RecordUserScope, ResourceAction, ResourceGrantSpec, ResourceKind,
    };
    use crate::storage::surreal::{
        current_record_user_scope, with_model_lane_operation, ContextCoordinationPurpose, ModelLaneScope,
        SurrealModelLaneStore, SurrealStorageError,
    };
    use crate::swarm_orchestration::model_lane::{
        build_successful_launch_records, DexterityLaunchContract, LaunchAuthority, ModelLaneError, ModelLaneKind,
        ModelLaneProviderKind, ModelLaneRecord, ModelLaneResult, ModelLaneRoutingPolicy, ModelLaneRunRecord,
        ModelLaneStatus, ModelLaneStore, NewModelLane, RuntimeBinding as LaneBinding,
        NewModelLaneContextBundleArtifactBinding, NewModelLaneMessage, NewModelLanePromotionDecision, NewModelLaneRun,
    };
    use crate::storage::surreal::RowFilter;
    use crate::swarm_orchestration::routing::{
        ModelLaneRoutingAuthority, ModelLaneRoutingDispatchTarget, ModelLaneRoutingGraph, ModelLaneRoutingStageLaunchPlan,
    };
    use crate::swarm_orchestration::routing_execution::{
        ModelLaneRoutingDispatchBatch, ModelLaneRoutingExecutionContext, ModelLaneRoutingExecutionState,
        ModelLaneRoutingExecutionStatus, ModelLaneRoutingExecutionStore, ModelLaneRoutingStageClaim,
        ModelLaneRoutingStageStateKind,
    };
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;
    use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};

    async fn signed_in<T>(authority: &AuthenticatedModelLaneFixture, action: ResourceAction,
        operation: impl std::future::Future<Output = ModelLaneResult<T>>) -> ModelLaneResult<T> {
        let capability = if action == ResourceAction::Read { "fs.read" } else { "fs.write" };
        authority.operation(ResourceKind::Workspace, &authority.identity.workspace_id, action, capability).await?
            .run_with_configured_registry(authority.capabilities.clone(), operation).await
    }

    /// A stored run and the launch of its only lane, which is not stored yet.
    struct Enrollment {
        isolated: IsolatedSurrealTestStore,
        authority: AuthenticatedModelLaneFixture,
        store: ModelLaneStore,
        run: ModelLaneRunRecord,
        request: SpawnRequest,
        live: LiveSession,
        factory: ControllableFactory,
        _drain: PumpedProcessLedgerDrain,
    }

    impl Enrollment {
        async fn create(label: &str) -> Self { Self::open(label, None).await }
        /// `projection_plan` is the plan reference of the run, for a cloud lane.
        async fn open(label: &str, projection_plan: Option<String>) -> Self {
            let isolated = IsolatedSurrealTestStore::create().await.expect("isolated enrollment database");
            let authority = AuthenticatedModelLaneFixture::create(isolated.storage(), label, &[]).await
                .expect("canonical authenticated ModelLane fixture");
            let store = authority.store();
            let (ledger, drain) = ledger_pair();
            let request = DexterityLaunchContract::attach_to_spawn_request(spawn_req(instance(41)),
                "WP-KERNEL-012", "MT-172").expect("local launch contract");
            let factory = ControllableFactory::new(FactoryBehavior::Succeed, Duration::from_millis(1), ledger);
            let live = factory.create(&request).await.expect("in-process runtime");
            let (mut run, _) = build_successful_launch_records(&request, &live).expect("launch records");
            run.projection_plan_ref = projection_plan;
            let run = signed_in(&authority, ResourceAction::Create, store.record_run(run)).await.expect("store the run");
            Self { isolated, authority, store, run, request, live, factory, _drain: drain }
        }
        fn records(&self) -> (NewModelLaneRun, NewModelLane) {
            build_successful_launch_records(&self.request, &self.live).expect("launch records")
        }
        /// The same launch as the next instance of the planned model, with its own process and model load.
        async fn restart_records(&self) -> (NewModelLaneRun, NewModelLane) {
            let mut request = self.request.clone();
            request.instance_id.instance += 1;
            request.dexterity_launch.as_mut().expect("launch contract").restart_generation = 1;
            let live = self.factory.create(&request).await.expect("in-process runtime of the restart");
            build_successful_launch_records(&request, &live).expect("restart records")
        }
        async fn enroll(&self, expected: &ModelLaneRunRecord, records: (NewModelLaneRun, NewModelLane))
            -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
            signed_in(&self.authority, ResourceAction::Update, self.store.record_existing_run_launch(expected, records, None)).await
        }
        async fn lanes(&self) -> Vec<ModelLaneRecord> {
            signed_in(&self.authority, ResourceAction::Read, self.store.replay_run(&self.run.run_id)).await
                .expect("signed-in replay").lanes
        }
        /// The live grant of the login for a Create on its workspace.
        async fn creator(&self) -> AuthorizationDecision {
            let identity = &self.authority.identity;
            self.authority.storage.authorize_protected_resource(AuthorizationRequest {
                session_token: identity.session_token.clone(),
                channel_binding_hash: Some(identity.channel_binding_hash.clone()), capability_id: "fs.write".into(),
                resource_kind: ResourceKind::Workspace, external_resource_id: identity.workspace_id.clone(),
                action: ResourceAction::Create,
            }).await.expect("the login holds a live Create grant")
        }
        /// Grants the login `action` alone, on the resource and under the delegation of `creator`.
        async fn grant(&self, creator: &AuthorizationDecision, action: ResourceAction) -> String {
            let identity = &self.authority.identity;
            let capability = if action == ResourceAction::Read { "fs.read" } else { "fs.write" };
            self.authority.storage.grant_resource(&identity.account_id, &identity.access_space_id, ResourceGrantSpec {
                principal_id: identity.principal_id.clone(), resource_id: creator.resource_id.clone(),
                actions: vec![action], capability_ids: vec![capability.into()], expires_at: None,
                delegation_chain: creator.delegation_chain.clone(),
            }).await.expect("grant one action").grant_id
        }
        /// A cloud lane beside the one of this run, under the projection plan of the run and with its stored
        /// consent. The lane itself is not stored.
        async fn consented_cloud_lane(&self) -> NewModelLane {
            let mut lane = self.records().1;
            let session = format!("swarm-session:{}#1", ModelId::new_v7());
            lane.lane_id = format!("cloud-{}", lane.lane_id);
            lane.lane_span_id = format!("span-{}", lane.lane_id);
            lane.kind = ModelLaneKind::CloudModel;
            lane.runtime_binding = LaneBinding::Cloud;
            lane.launch_authority = LaunchAuthority::CloudLane;
            lane.provider_kind = ModelLaneProviderKind::OpenAi;
            lane.backend = "cloud_lane_openai".into();
            lane.adapter_id = "openai_byok".into();
            lane.model_id = Some("consented-cloud-model".into());
            lane.projection_plan_ref = self.run.projection_plan_ref.clone();
            lane.consent_receipt_ref = Some(format!("cloud-consent-receipt://{}", lane.lane_id));
            lane.process_ownership_ref = Some(format!("process-ledger://{}", uuid::Uuid::now_v7()));
            lane.last_runtime_status_ref = lane.process_ownership_ref.clone();
            lane.session_id = session.clone();
            lane.model_session_id = session.clone();
            let locus = lane.locus_binding.as_mut().expect("lane locus");
            locus.session_id = session.clone();
            locus.model_session_id = session;
            self.authority.record_consent_for(&lane).await.expect("store the consent for the cloud lane");
            lane
        }
        /// Stores the input of a routing execution on this run and seeds its selecting decision. The local stage
        /// of `policy` gets the lane of this run, and its cloud stage `cloud`; without one it can only be claimed.
        /// Returns the decision, the authority and the context.
        async fn select_routing(&self, policy: ModelLaneRoutingPolicy, cloud: Option<&NewModelLane>)
            -> (String, ModelLaneRoutingAuthority, ModelLaneRoutingExecutionContext) {
            self.select_routing_naming(policy, cloud, None).await
        }
        /// With `models` as the `routing_stage_models` of the decision.
        async fn select_routing_naming(&self, policy: ModelLaneRoutingPolicy, cloud: Option<&NewModelLane>, models: Option<Value>)
            -> (String, ModelLaneRoutingAuthority, ModelLaneRoutingExecutionContext) {
            let run = &self.run;
            let lane = self.records().1;
            let locus = run.locus_binding.clone().expect("run locus");
            let payload = json!({ "schema_id": "hsk.model_lane_promoted_artifact@1", "artifact_version": "1",
                "body": "routing input" });
            let payload_sha256 = hex::encode(Sha256::digest(payload.to_string()));
            let artifact_ref = format!("artifact://routing-input/{}", run.run_id);
            let artifact: NewModelLaneContextBundleArtifactBinding = serde_json::from_value(json!({
                "artifact_binding_id": format!("artifact-binding-{}", run.run_id),
                "run_id": &run.run_id, "trace_id": &run.trace_id,
                "artifact_ref": &artifact_ref, "artifact_payload_ref": &artifact_ref,
                "artifact_sha256": &payload_sha256, "content_hash": &payload_sha256,
                "artifact_kind": "model_lane_promoted_artifact",
                "artifact_manifest_ref": format!("artifact-manifest://routing-input/{}", run.run_id),
                "payload_json": payload,
                "event_ledger_stream_id": &run.event_ledger_stream_id,
                "work_packet_id": &run.work_packet_id, "micro_task_id": &run.micro_task_id,
                "task_board_id": &run.task_board_id, "owner_session": &run.owner_session,
                "idempotency_key": format!("artifact-binding-{}", run.run_id),
                "created_at_utc": "2026-09-02T00:01:00Z", "diagnostic_payload": {},
            })).expect("routing input artifact");
            let message: NewModelLaneMessage = serde_json::from_value(json!({
                "message_id": format!("message-{}", run.run_id), "run_id": &run.run_id, "trace_id": &run.trace_id,
                "message_span_id": format!("span-message-{}", run.run_id), "parent_span_id": &lane.lane_span_id,
                "linked_span_contexts": [&run.trace_id],
                "from_lane_id": &lane.lane_id, "to_lane": { "target_kind": "coordinator" },
                "routing": { "target_role": "coordinator", "target_session": &run.coordinator_session_id,
                    "correlation_id": format!("correlation-{}", run.run_id), "requires_ack": true },
                "kind": "proposal", "authority": "advisory", "summary": "routing input",
                "payload_ref": &artifact_ref, "payload_sha256": &payload_sha256,
                "event_ledger_stream_id": &run.event_ledger_stream_id, "tool_gate_decision_refs": ["tool-gate://routing-input"],
                "coordinator_session_id": &run.coordinator_session_id,
                "work_packet_id": &run.work_packet_id, "micro_task_id": &run.micro_task_id,
                "task_board_id": &run.task_board_id, "owner_session": &run.owner_session,
                "locus_binding": &locus, "idempotency_key": format!("message-{}", run.run_id),
                "replay_order_key": "0010-input", "created_at_utc": "2026-09-02T00:01:30Z", "diagnostic_payload": {},
            })).expect("routing input message");
            let model_id = self.live.model_id.to_string();
            let message = signed_in(&self.authority, ResourceAction::Create, async {
                self.store.record_lane(lane.clone()).await?;
                self.store.record_context_bundle_artifact_binding(artifact).await?;
                self.store.record_message(message).await
            }).await.expect("persist the routing input signed in");

            let input_ref = format!("model-lane-message://{}", message.message_id);
            let plan = ModelLaneRoutingGraph::for_policy(policy).stages.iter().map(|stage| {
                let (lane_id, model_id, provider) = match stage.target {
                    ModelLaneRoutingDispatchTarget::LocalModel => (Some(lane.lane_id.clone()), Some(model_id.clone()), None),
                    ModelLaneRoutingDispatchTarget::CloudModel => match cloud {
                        Some(cloud) => (Some(cloud.lane_id.clone()), cloud.model_id.clone(), Some(ProviderKind::ByokCloud)),
                        None => (Some(format!("cloud-{}", lane.lane_id)),
                            Some("never-launched-model".into()), Some(ProviderKind::OfficialCli)),
                    },
                    ModelLaneRoutingDispatchTarget::CoordinatorJoin => (None, None, None),
                    _ => (Some(format!("operator-{}", lane.lane_id)), None, None),
                };
                ModelLaneRoutingStageLaunchPlan { stage_id: stage.stage_id.clone(), dispatch_target: stage.target,
                    lane_id, model_id, provider }
            }).collect::<Vec<_>>();
            let consent = (policy == ModelLaneRoutingPolicy::ParallelDebate)
                .then(|| cloud.and_then(|cloud| cloud.consent_receipt_ref.clone())
                    .unwrap_or_else(|| format!("cloud-consent-receipt://never-used/{}", run.run_id)));
            let mut diagnostics = match &consent {
                Some(consent) => json!({ "cloud_consent_receipt_ref": consent }),
                None => json!({}),
            };
            if let Some(models) = models { diagnostics["routing_stage_models"] = models; }
            let decision: NewModelLanePromotionDecision = serde_json::from_value(json!({
                "decision_id": format!("select-{}", run.run_id), "run_id": &run.run_id, "trace_id": &run.trace_id,
                "decision_span_id": format!("span-select-{}", run.run_id), "linked_span_contexts": [&run.trace_id],
                "coordinator_session_id": &run.coordinator_session_id, "routing_policy": policy,
                "routing_launch_plan": plan,
                "input_refs": [&input_ref], "selected_input_refs": [&input_ref], "rejected_input_refs": [],
                "operator_authority_ref": "operator://routing-claim",
                "expected_event_ledger_aggregate_type": "model_lane_message",
                "expected_event_ledger_aggregate_id": &message.message_id,
                "expected_event_ledger_version": message.event_stream_version,
                "base_snapshot_ref": "not-applicable", "current_base_snapshot_ref": "not-applicable",
                "state_vector": "not-applicable", "current_state_vector": "not-applicable",
                "schema_id": "hsk.model_lane_message@1", "deterministic_tie_break_rule": "lowest_event_seq",
                "promotion_gate_ref": "promotion-gate://routing-claim",
                "promotion_receipt_ref": "promotion-receipt://routing-claim",
                "promoted_artifact_ref": &artifact_ref, "promoted_artifact_sha256": &payload_sha256,
                "promoted_artifact_version": "1",
                "event_ledger_stream_id": &run.event_ledger_stream_id,
                "work_packet_id": &run.work_packet_id, "micro_task_id": &run.micro_task_id,
                "task_board_id": &run.task_board_id, "owner_session": &run.owner_session,
                "idempotency_key": format!("select-{}", run.run_id), "replay_order_key": "0020-select",
                "created_at_utc": "2026-09-02T00:02:00Z", "diagnostic_payload": diagnostics,
            })).expect("selecting decision");
            let decision = self.authority.seed_selecting_decision(decision).await;
            let authority = ModelLaneRoutingAuthority { cloud_consent_receipt_ref: consent, validator_authority_ref: None,
                operator_authority_ref: decision.operator_authority_ref.clone() };
            let context = ModelLaneRoutingExecutionContext {
                run_id: run.run_id.clone(), trace_id: run.trace_id.clone(), run_span_id: run.run_span_id.clone(),
                coordinator_session_id: run.coordinator_session_id.clone(), locus_ref: locus.locus_binding_ref,
                work_packet_id: run.work_packet_id.clone().expect("run work packet"),
                micro_task_id: run.micro_task_id.clone(),
                task_board_id: run.task_board_id.clone().expect("run task board"),
                owner_session: run.owner_session.clone(), initial_input_ref: input_ref, initial_input_sha256: payload_sha256,
            };
            (decision.decision_id.clone(), authority, context)
        }
        /// `fields` of every row of `table`, read as root.
        async fn stored(&self, table: &str, fields: &[&str]) -> Vec<Vec<Value>> {
            let inspector = self.authority.storage.test_inspector();
            let table = inspector.table_selector(table).await.expect("select a stored table");
            let selected = fields.iter().map(|field| table.field(field).expect("cataloged field")).collect::<Vec<_>>();
            inspector.project(&table, &selected, RowFilter::All).await.expect("read a stored table as root").into_iter()
                .map(|row| fields.iter().map(|field| row.values[*field].clone()).collect()).collect()
        }
        async fn cleanup(self) {
            let Self { mut isolated, authority, store, .. } = self;
            drop(store);
            drop(authority);
            isolated.cleanup().await.expect("close and clean the enrollment database");
        }
    }

    #[tokio::test]
    async fn an_update_stores_the_first_lane_and_its_restart_on_the_existing_run() {
        let enrollment = Enrollment::create("enroll-restart").await;
        let first = enrollment.records();
        let (run, lane) = enrollment.enroll(&enrollment.run, first.clone()).await.expect("enroll the first lane under Update");
        assert_eq!((&run, &lane.inner), (&enrollment.run, &first.1));
        assert_eq!(enrollment.lanes().await, [lane]);

        signed_in(&enrollment.authority, ResourceAction::Create, enrollment.store.record_lane_terminal_status(
            &first.1.lane_id, ModelLaneStatus::Cancelled, "worker stopped")).await.expect("end the first generation");
        let restart = enrollment.restart_records().await;
        let planned = format!("swarm-session:{}#", enrollment.request.instance_id.model_id);
        assert!(first.1.session_id.starts_with(&planned) && restart.1.session_id.starts_with(&planned));
        assert_ne!(first.1.session_id, restart.1.session_id);
        assert_ne!(first.1.model_id, restart.1.model_id, "every load has its own id");
        assert_ne!(first.1.process_ownership_ref, restart.1.process_ownership_ref);
        let (run, lane) = enrollment.enroll(&enrollment.run, restart.clone()).await.expect("enroll the restart under Update");
        assert_eq!((&run, &lane.inner), (&enrollment.run, &restart.1));
        assert_eq!((lane.restart_generation, lane.status.clone()), (1, ModelLaneStatus::Ready));
        assert_eq!(enrollment.lanes().await, [lane]);
        enrollment.cleanup().await;
    }

    /// The lane is stored by its login. Its process rows are built here and written by the real process store, because
    /// the runtime of this fixture keeps its ledger in memory.
    #[tokio::test]
    async fn the_supervision_read_finds_the_process_of_a_stored_lane_and_its_open_siblings() {
        use crate::process_ledger::{ProcessRuntimeOwner, ProcessStop, ReclaimResourceScope,
            EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID, EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL};
        let enrollment = Enrollment::create("lane-process-state").await;
        let (_, lane) = enrollment.enroll(&enrollment.run, enrollment.records()).await.expect("store the lane");
        let exact = &enrollment.authority.identity.exact;
        let scope = ReclaimResourceScope::from_exact(exact).expect("the ids of the login");
        let processes = crate::storage::surreal::SurrealProcessLedgerStore::open(enrollment.authority.storage.clone())
            .await.expect("open the process store");
        let process = lane.process_ownership_ref.as_deref().and_then(|process| process.strip_prefix("process-ledger://"))
            .and_then(|process| uuid::Uuid::parse_str(process).ok()).expect("the process of the lane");
        let instance = lane.model_session_id.strip_prefix("swarm-session:").expect("the session of the lane").to_owned();
        assert_eq!(instance, enrollment.request.instance_id.to_string());
        macro_rules! state {
            () => { processes.session_process_state(&scope, process, instance.clone()).await.expect("read as the program") };
        }
        let owner = ProcessRuntimeOwner {
            runtime_instance_id: uuid::Uuid::now_v7(), host_scope_id: "this-host".into(),
            lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.into(),
            lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.into(),
            lease_address: "127.0.0.1".into(), lease_port: 43210,
        };
        let start = |process: uuid::Uuid, session: Option<(&str, &str)>| {
            let mut metadata = json!({
                "owner_account_id": exact.owner_account_id.to_string(),
                "actor_principal_id": exact.actor_principal_id.to_string(),
                "authenticated_session_id": exact.authenticated_session_id.to_string(),
                "access_space_id": exact.access_space_id.to_string(),
                "workspace_id": exact.workspace_id.as_str(),
            });
            if let Some((key, session)) = session { metadata[key] = json!(session); }
            ProcessStart::new(ProcessEngineKind::LlamaCpp, "swarm_test", Some("WP-KERNEL-012".into()))
                .with_process_uuid(process).with_runtime_owner(owner.clone()).with_metadata_jsonb(metadata)
        };

        assert_eq!(state!(), Err("process_row_missing"));
        let named = Some(("instance_id", instance.as_str()));
        let main = start(process, named);
        // Rows that are no siblings: another session, and the crash watcher in both spellings of its adapter.
        let mut others = vec![LedgerEvent::Start(main.clone()),
            LedgerEvent::Start(start(uuid::Uuid::now_v7(), Some(("instance_id", "another-session"))))];
        for watcher in ["palmistry_watcher", "palmistry-watcher"] {
            others.push(LedgerEvent::Start(start(uuid::Uuid::now_v7(), named).with_sandbox_adapter_id(watcher)
                .with_parent_process_id(process)));
        }
        processes.write_batch(others).await.expect("store the process rows");
        let running = state!().expect("the process of the lane");
        assert_eq!(running.owner.as_ref(), Some(&owner));
        assert_eq!((running.stopped_at, running.stop_reason.as_deref(), running.exit_code), (None, None, None));
        assert!(!running.sibling_open, "a crash watcher does not keep a lane open");

        let stop = ProcessStop::from_start(&main, Some(0)).with_stop_reason("exit");
        processes.write_batch(vec![LedgerEvent::Stop(stop.clone())]).await.expect("store the STOP");
        let ended = state!().expect("the ended process");
        assert_eq!((ended.stop_reason.as_deref(), ended.exit_code), (Some("exit"), Some(0)));
        assert!(ended.stopped_at.is_some_and(|stopped| stopped >= ended.started_at));

        // A sibling is found by either name of the session or by its parent process, and counts until its end is proven.
        // The children of the official command-line programs carry only `session_id`.
        for sibling in [start(uuid::Uuid::now_v7(), named),
            start(uuid::Uuid::now_v7(), Some(("session_id", instance.as_str()))),
            start(uuid::Uuid::now_v7(), None).with_parent_process_id(process)] {
            processes.write_batch(vec![LedgerEvent::Start(sibling.clone())]).await.expect("store a sibling");
            assert!(state!().expect("the process of the lane").sibling_open);
            let stop = ProcessStop::from_start(&sibling, None).with_stop_reason("kill:kill");
            processes.write_batch(vec![LedgerEvent::Stop(stop)]).await.expect("end the sibling");
            assert!(!state!().expect("the process of the lane").sibling_open);
        }
        // A request to end is not an end: this row has a stop time and still counts. A stored STOP is final, so it is the last.
        let asked = start(uuid::Uuid::now_v7(), named);
        let stop = ProcessStop::from_start(&asked, None).with_stop_reason("kill:term");
        processes.write_batch(vec![LedgerEvent::Start(asked), LedgerEvent::Stop(stop)]).await.expect("store a request to end");
        assert!(state!().expect("the process of the lane").sibling_open);

        let refused = signed_in(&enrollment.authority, ResourceAction::Read,
            async { Ok(processes.session_process_state(&scope, process, instance.clone()).await) }).await.expect("a signed-in caller");
        assert!(matches!(&refused, Err(ProcessLedgerError::InvalidConfig(_))), "{refused:?}");
        let mut foreign = scope.clone();
        foreign.session_uuid = uuid::Uuid::now_v7();
        let read = processes.session_process_state(&foreign, process, instance.clone()).await.expect("read");
        assert_eq!(read, Err("process_row_missing"));
        drop(processes);
        enrollment.cleanup().await;
    }

    #[tokio::test]
    async fn an_update_refuses_a_changed_or_foreign_run_and_stores_no_lane() {
        let enrollment = Enrollment::create("enroll-refused").await;
        let mut changed = enrollment.run.clone();
        changed.inner.context_bundle_id.push_str("-changed");
        let refused = enrollment.enroll(&changed, enrollment.records()).await.expect_err("a changed run");
        assert!(matches!(&refused, ModelLaneError::AuthorityDenied(detail)
            if detail == "existing-run runtime enrollment identity differs"), "{refused}");

        let foreign = AuthenticatedModelLaneFixture::create(enrollment.isolated.storage(), "enroll-foreign", &[]).await
            .expect("another authenticated account");
        let foreign_store = foreign.store();
        let refused = signed_in(&foreign, ResourceAction::Update,
            foreign_store.record_existing_run_launch(&enrollment.run, enrollment.records(), None)).await
            .expect_err("a run of another account");
        assert!(matches!(&refused, ModelLaneError::AuthorityDenied(detail)
            if detail == "resource authority denied: the stored run or lane of this launch is not visible under its grant"),
            "{refused}");
        drop(foreign_store);
        drop(foreign);

        assert!(enrollment.lanes().await.is_empty(), "a refused enrollment stores no lane");
        enrollment.cleanup().await;
    }

    /// Run this directly after the schema gate. Only a signed-in update shows that the update permission of
    /// each routing table recognizes the stored row: root skips permissions. The production executor commits
    /// both revisions. A refused row is skipped by the engine, and the claim then fails.
    #[tokio::test]
    async fn a_signed_in_claim_updates_the_execution_the_attempt_and_the_outbox() {
        const RECEIPTS: [&str; 3] = ["model_lane_routing_execution", "model_lane_routing_stage_attempt",
            "model_lane_routing_outbox"];
        let enrollment = Enrollment::create("routing-claim").await;
        let (decision, authority, context) = enrollment.select_routing(ModelLaneRoutingPolicy::OperatorLane, None).await;
        let executor = ModelLaneRoutingExecutionStore::with_lease(enrollment.store.clone(), "worker-a", 600_000);
        signed_in(&enrollment.authority, ResourceAction::Create, async {
            executor.begin_execution("routing-claim", &decision, &authority, context).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("create the execution under Create");
        assert_eq!(enrollment.stored(RECEIPTS[0], &["revision"]).await, [[json!(1)]]);
        assert_eq!(enrollment.stored(RECEIPTS[1], &["state", "lease_owner"]).await, [[json!("scheduled"), Value::Null]]);
        assert_eq!(enrollment.stored(RECEIPTS[2], &["status", "lease_owner"]).await, [[json!("pending"), Value::Null]]);

        let (claims, _) = signed_in(&enrollment.authority, ResourceAction::Update, async {
            executor.claim_ready("routing-claim", &[]).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("claim the first stage under Update");
        assert_eq!(claims.len(), 1);
        let fence = json!(claims[0].fencing_token);
        assert_eq!(enrollment.stored(RECEIPTS[0], &["revision"]).await, [[json!(2)]]);
        assert_eq!(enrollment.stored(RECEIPTS[1], &["state", "lease_owner", "fencing_token"]).await,
            [[json!("claimed"), json!("worker-a"), fence.clone()]]);
        assert_eq!(enrollment.stored(RECEIPTS[2], &["status", "lease_owner", "fencing_token"]).await,
            [[json!("claimed"), json!("worker-a"), fence]]);

        // Two revisions with one receipt each, and every row names the newer one.
        let ledger = enrollment.stored("kernel_event_ledger", &["aggregate_type", "event_sequence"]).await;
        for table in RECEIPTS {
            let receipts = ledger.iter().filter(|receipt| receipt[0] == table)
                .map(|receipt| receipt[1].as_i64().expect("event sequence")).collect::<Vec<_>>();
            assert_eq!(receipts.len(), 2, "{table}");
            assert_eq!(enrollment.stored(table, &["event_ledger_seq"]).await, [[json!(receipts.iter().max())]], "{table}");
        }
        enrollment.cleanup().await;
    }

    /// A claim inside a routing transition takes the guarded sources of that transition, which carry the selecting
    /// decision, and reads the named models with them.
    #[tokio::test]
    async fn a_claim_inside_a_transition_reads_the_named_models_with_its_guarded_sources() {
        const EXECUTION: &str = "guarded-claim";
        let local = json!({ "artifact_sha256": "a1".repeat(32) });
        let cloud = json!({ "official_cli_provider": "codex", "model": "never-launched-model" });
        for (label, models, named) in [
            ("routing-guarded-none", None, Ok(false)),
            ("routing-guarded-named", Some(json!({ "debate-local": &local, "debate-cloud": &cloud })), Ok(true)),
            ("routing-guarded-missing", Some(json!({ "debate-local": &local })),
                Err("routing_stage_models has no readable entry for model stage debate-cloud")),
        ] {
            let enrollment = Enrollment::create(label).await;
            let (decision, authority, context) =
                enrollment.select_routing_naming(ModelLaneRoutingPolicy::ParallelDebate, None, models).await;
            let executor = ModelLaneRoutingExecutionStore::with_lease(enrollment.store.clone(), "worker-a", 600_000);
            signed_in(&enrollment.authority, ResourceAction::Create, async {
                executor.begin_execution(EXECUTION, &decision, &authority, context).await.map_err(ModelLaneError::InvalidInput)
            }).await.expect("create the execution under Create");
            let claimed = signed_in(&enrollment.authority, ResourceAction::Update,
                Box::pin(enrollment.store.with_routing_transition(EXECUTION.into(), false, move || async move {
                    let sources = crate::storage::surreal::resource_authority::current_routing_original_sources()
                        .expect("the sources of the transition");
                    assert_eq!(sources.selecting_decision_id(), Some(decision.as_str()));
                    executor.claim_ready(EXECUTION, &[]).await.map_err(ModelLaneError::InvalidInput)
                }))).await;
            let revision = match named {
                Ok(named) => {
                    let (claims, plan_names_models) = claimed.unwrap_or_else(|error| panic!("{label}: {error}"));
                    assert_eq!((claims.len(), plan_names_models), (2, named), "{label}");
                    3
                }
                Err(refusal) => {
                    let error = claimed.expect_err(label).to_string();
                    assert!(error.contains(refusal), "{label}: {error}");
                    assert_eq!(enrollment.stored("model_lane_routing_stage_attempt", &["state", "lease_owner"]).await,
                        [[json!("scheduled"), Value::Null]], "{label}");
                    1
                }
            };
            assert_eq!(enrollment.stored("model_lane_routing_execution", &["revision"]).await, [[json!(revision)]], "{label}");
            enrollment.cleanup().await;
        }
    }

    /// The launch of a recovery stores its lane under the Create of the login itself. No other authority
    /// takes its place, whether the login lost the grant of its creator or, after that, one for Create alone.
    #[tokio::test]
    async fn an_update_without_a_live_create_grant_stores_no_lane() {
        for (label, revoked) in [("enroll-no-create", false), ("enroll-lost-create", true)] {
            let enrollment = Enrollment::create(label).await;
            let creator = enrollment.creator().await;
            enrollment.grant(&creator, ResourceAction::Read).await;
            enrollment.grant(&creator, ResourceAction::Update).await;
            enrollment.authority.storage.revoke_grant(&creator.grant_id).await.expect("withdraw the creator's grant");
            if revoked {
                let create = enrollment.grant(&creator, ResourceAction::Create).await;
                enrollment.authority.storage.revoke_grant(&create).await.expect("revoke the Create");
            }
            // Every lane, message and receipt has a row in one of these.
            let rows = || async { (enrollment.stored("model_lane_authority", &["record_kind"]).await.len(),
                enrollment.stored("kernel_event_ledger", &["event_id"]).await.len()) };
            let before = rows().await;
            let refused = enrollment.enroll(&enrollment.run, enrollment.records()).await.expect_err(label);
            assert!(matches!(&refused, ModelLaneError::AuthorityDenied(detail) if detail == "resource authority denied"),
                "{label}: {refused}");
            assert_eq!(rows().await, before, "{label}");

            enrollment.grant(&creator, ResourceAction::Create).await;
            let (_, lane) = enrollment.enroll(&enrollment.run, enrollment.records()).await
                .expect("the same launch with a Create grant");
            assert_eq!(enrollment.lanes().await, [lane], "{label}");
            enrollment.cleanup().await;
        }
    }

    /// Both root stages of a debate are claimed in one transaction. After their leases ended, one more
    /// compensates and reschedules both, so each of its four commits must see the one before.
    #[tokio::test]
    async fn one_recovery_compensates_and_reschedules_two_expired_claims() {
        const TABLES: [&str; 3] = ["model_lane_routing_execution", "model_lane_routing_stage_attempt",
            "model_lane_routing_outbox"];
        let enrollment = Enrollment::create("routing-two-claims").await;
        let (decision, authority, context) = enrollment.select_routing(ModelLaneRoutingPolicy::ParallelDebate, None).await;
        let executor = ModelLaneRoutingExecutionStore::with_lease(enrollment.store.clone(), "stopped-worker", 1);
        signed_in(&enrollment.authority, ResourceAction::Create, async {
            executor.begin_execution("two-claims", &decision, &authority, context).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("create the execution under Create");
        let (claims, _) = signed_in(&enrollment.authority, ResourceAction::Update, async {
            executor.claim_ready("two-claims", &[]).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("claim both root stages");
        let mut stages = claims.iter().map(|claim| claim.stage_id.clone()).collect::<Vec<_>>();
        stages.sort();
        assert_eq!(stages, ["debate-cloud", "debate-local"]);
        assert_eq!(enrollment.stored(TABLES[0], &["revision"]).await, [[json!(3)]]);

        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut recovered = signed_in(&enrollment.authority, ResourceAction::Update, async {
            executor.recover_expired_claims("two-claims").await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("recover both claims");
        recovered.sort();
        assert_eq!(recovered, stages);

        // 4 and 6 compensated, 5 and 7 scheduled.
        assert_eq!(enrollment.stored(TABLES[0], &["revision"]).await, [[json!(7)]]);
        let mut attempts = enrollment.stored(TABLES[1], &["stage_id", "attempt", "state", "lease_owner"]).await;
        let mut outbox = enrollment.stored(TABLES[2], &["stage_id", "attempt", "status", "lease_owner"]).await;
        for rows in [&mut attempts, &mut outbox] { rows.sort_by_key(|row| (row[0].to_string(), row[1].as_u64())); }
        let expected = |ended: &str, next: &str| stages.iter().flat_map(|stage| [
            vec![json!(stage), json!(1), json!(ended), Value::Null], vec![json!(stage), json!(2), json!(next), Value::Null],
        ]).collect::<Vec<_>>();
        assert_eq!(attempts, expected("compensated", "scheduled"));
        assert_eq!(outbox, expected("compensated", "pending"));
        let ledger = enrollment.stored("kernel_event_ledger", &["aggregate_type"]).await;
        for table in TABLES {
            assert_eq!(ledger.iter().filter(|receipt| receipt[0] == table).count(), 7, "{table}");
        }
        enrollment.cleanup().await;
    }

    /// The join reads its two sources in a routing transition, after both lanes have ended. The cloud lane has
    /// its own rules for an ending. No model runs: the test stores the BYOK lane directly and records the outputs
    /// of both stages itself. The coordinator cannot launch a BYOK stage today: its consent names one session, and
    /// routing numbers the session per call.
    #[tokio::test]
    async fn a_debate_join_reads_an_ended_local_and_an_ended_cloud_lane() {
        const EXECUTION: &str = "ended-debate";
        let enrollment = Enrollment::open("routing-ended-debate", Some("cloud-projection-plan://ended-debate".into())).await;
        let cloud = enrollment.consented_cloud_lane().await;
        signed_in(&enrollment.authority, ResourceAction::Create, enrollment.store.record_lane(cloud.clone())).await
            .expect("store the consented cloud lane");
        let (decision, authority, context) =
            enrollment.select_routing(ModelLaneRoutingPolicy::ParallelDebate, Some(&cloud)).await;
        let local = enrollment.records().1.lane_id;
        let executor = ModelLaneRoutingExecutionStore::with_lease(enrollment.store.clone(), "worker-a", 600_000);
        signed_in(&enrollment.authority, ResourceAction::Create, async {
            executor.begin_execution(EXECUTION, &decision, &authority, context).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("create the execution under Create");
        let (claims, _) = signed_in(&enrollment.authority, ResourceAction::Update, async {
            executor.claim_ready(EXECUTION, &[]).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("claim both root stages");
        assert_eq!(claims.len(), 2);
        for claim in &claims {
            let lane = if claim.stage_id == "debate-cloud" { &cloud.lane_id } else { &local };
            let instance = Some(format!("instance-{}", claim.stage_id));
            signed_in(&enrollment.authority, ResourceAction::Update, async {
                executor.record_transition(claim, ModelLaneRoutingStageStateKind::InFlight, instance.clone(), None).await
                    .map_err(ModelLaneError::InvalidInput)?;
                executor.record_generated_output(claim, ModelLaneRoutingStageStateKind::Succeeded, instance,
                    Some(lane.clone()), format!("proposal of {}", claim.stage_id), None).await.map_err(ModelLaneError::InvalidInput)
            }).await.unwrap_or_else(|error| panic!("record the output of {}: {error}", claim.stage_id));
        }
        for lane in [&local, &cloud.lane_id] {
            signed_in(&enrollment.authority, ResourceAction::Create, enrollment.store.record_lane_terminal_status(
                lane, ModelLaneStatus::Completed, "completed")).await.unwrap_or_else(|error| panic!("end {lane}: {error}"));
        }
        let ledger = enrollment.stored("kernel_event_ledger", &["aggregate_type", "aggregate_id"]).await;
        let lanes = enrollment.lanes().await;
        assert_eq!(lanes.len(), 2);
        for lane in &lanes {
            assert_eq!(lane.status, ModelLaneStatus::Completed, "{}", lane.lane_id);
            assert_eq!(ledger.iter().filter(|event| event[0] == "lane" && event[1] == lane.lane_id.as_str()).count(), 2,
                "{} was stored and ended", lane.lane_id);
        }

        let execution = signed_in(&enrollment.authority, ResourceAction::Update, async {
            let (claims, _) = executor.claim_ready(EXECUTION, &[]).await.map_err(ModelLaneError::InvalidInput)?;
            assert_eq!(claims.iter().map(|claim| claim.stage_id.as_str()).collect::<Vec<_>>(), ["debate-join"]);
            executor.record_transition(&claims[0], ModelLaneRoutingStageStateKind::InFlight, None, None).await
                .map_err(ModelLaneError::InvalidInput)?;
            let input = executor.stage_input_envelope(EXECUTION, "debate-join").await.map_err(ModelLaneError::InvalidInput)?;
            executor.record_generated_output(&claims[0], ModelLaneRoutingStageStateKind::Joined, None, None, input, None).await
                .map_err(ModelLaneError::InvalidInput)
        }).await.expect("join the outputs of two ended lanes");
        let join = &execution.stages["debate-join"];
        assert_eq!((execution.status, join.state),
            (ModelLaneRoutingExecutionStatus::Succeeded, ModelLaneRoutingStageStateKind::Joined));
        assert!(join.output_ref.is_some() && join.output_message_ref.is_none(), "{join:?}");
        let mut sources = ["debate-cloud", "debate-local"]
            .map(|stage| execution.stages[stage].output_ref.clone().expect("the output of a root stage"));
        let mut joined: Vec<String> = serde_json::from_value(
            join.output_payload.as_ref().expect("join output")["typed_output"]["predecessor_refs"].clone())
            .expect("joined references");
        sources.sort();
        joined.sort();
        assert_eq!(joined, sources);
        // The join has no lane. Its source lane is that of the first stage, by id, whose output it reads.
        let source = execution.stages.values().find(|stage| stage.lane_id.is_some()
            && stage.output_ref.as_ref().is_some_and(|output| join.input_refs.contains(output))).expect("the source stage");
        assert_eq!(source.lane_id.as_ref(), Some(&cloud.lane_id));
        enrollment.cleanup().await;
    }

    /// Runs `operation` signed in for a Create, but under `grant` instead of the one that the lookup returns.
    async fn under_create<T>(enrollment: &Enrollment, grant: &str,
        operation: impl std::future::Future<Output = ModelLaneResult<T>>) -> ModelLaneResult<T> {
        signed_in(&enrollment.authority, ResourceAction::Create, async {
            let found = current_record_user_scope().expect("the signed-in scope");
            let named = RecordUserScope { grant_id: Some(grant.to_owned()), ..found };
            enrollment.authority.storage.with_record_user_scope(named, operation).await
        }).await
    }

    /// Acquires the coordination of the run for `purpose` under `grant` and releases it.
    async fn coordinate(enrollment: &Enrollment, purpose: ContextCoordinationPurpose, grant: &str) -> ModelLaneResult<()> {
        let exact = &enrollment.authority.identity.exact;
        let scope = ModelLaneScope {
            owner_account_id: exact.owner_account_id.as_uuid().to_string(),
            actor_principal_id: exact.actor_principal_id.as_uuid().to_string(),
            authenticated_session_id: exact.authenticated_session_id.as_uuid().to_string(),
            access_space_id: exact.access_space_id.as_uuid().to_string(),
            workspace_id: exact.workspace_id.as_str().to_owned(),
        };
        let storage = &enrollment.authority.storage;
        let run_id = enrollment.run.run_id.as_str();
        let lanes = SurrealModelLaneStore::initialize(storage.clone()).await?;
        under_create(enrollment, grant, with_model_lane_operation(purpose, async {
            let guard = lanes.acquire_context_coordination(purpose, "run", run_id, Some(run_id), &scope).await?;
            guard.release(storage).await?;
            Ok::<_, ModelLaneError>(())
        })).await
    }

    /// Only a lane write may name a live Create that the lookup does not return.
    #[tokio::test]
    async fn a_live_create_that_the_lookup_does_not_return_is_accepted_for_a_lane_write_only() {
        let enrollment = Enrollment::create("enroll-named-create").await;
        let found = enrollment.creator().await;
        let other = enrollment.grant(&found, ResourceAction::Create).await;
        assert_eq!(enrollment.creator().await.grant_id, found.grant_id, "this test needs the lookup to return the first Create");

        coordinate(&enrollment, ContextCoordinationPurpose::LaneCreate, &other).await.expect("a lane write names its live Create");
        coordinate(&enrollment, ContextCoordinationPurpose::ArtifactBinding, &found.grant_id).await
            .expect("another purpose under the Create that the lookup returns");
        let refused = coordinate(&enrollment, ContextCoordinationPurpose::ArtifactBinding, &other).await
            .expect_err("another purpose under a Create that the lookup does not return");
        assert!(matches!(&refused, ModelLaneError::Surreal(SurrealStorageError::TransactionAuthorityRequired)), "{refused}");
        assert_eq!(enrollment.creator().await.grant_id, found.grant_id, "the lookup returned the first Create throughout");
        enrollment.cleanup().await;
    }

    /// Both Creates stay live, and the lookup returns the one that did not launch the lane.
    #[tokio::test]
    async fn another_live_create_neither_restarts_nor_ends_a_lane() {
        let enrollment = Enrollment::create("enroll-other-create").await;
        let found = enrollment.creator().await;
        let bound = enrollment.grant(&found, ResourceAction::Create).await;
        let first = enrollment.records().1;
        under_create(&enrollment, &bound, async {
            enrollment.store.record_lane(first.clone()).await?;
            enrollment.store.record_lane_terminal_status(&first.lane_id, ModelLaneStatus::Cancelled, "worker stopped").await
        }).await.expect("store and end the first generation under its launch grant");
        // The lane rows and every receipt, with the grant that each receipt names.
        let rows = || async { (enrollment.stored("model_lane_authority", &["aggregate_id", "event_id", "record_json"]).await,
            enrollment.stored("kernel_event_ledger", &["event_id", "payload_hash", "authority_grant_id"]).await) };
        let lookup = || async { assert_eq!(enrollment.creator().await.grant_id, found.grant_id,
            "this test needs the lookup to return the Create that did not launch the lane") };
        lookup().await;

        let restart = enrollment.restart_records().await;
        let relaunch = |grant: &str| {
            let (grant, records) = (std::sync::OnceLock::from(grant.to_owned()), restart.clone());
            let enrollment = &enrollment;
            async move {
                signed_in(&enrollment.authority, ResourceAction::Update,
                    enrollment.store.record_existing_run_launch(&enrollment.run, records, Some(&grant))).await
            }
        };
        let before = rows().await;
        let refused = relaunch(&found.grant_id).await.expect_err("a restart under the other Create");
        assert!(matches!(&refused, ModelLaneError::AuthorityDenied(detail) if detail.contains("grant")), "{refused}");
        assert_eq!(rows().await, before, "a refused restart stores nothing");
        let (_, lane) = relaunch(&bound).await.expect("the same restart under the launch grant");
        assert_eq!((lane.restart_generation, &lane.status), (1, &ModelLaneStatus::Ready));

        let end = || enrollment.store.record_lane_terminal_status(&first.lane_id, ModelLaneStatus::Cancelled, "operator stop");
        lookup().await;
        let before = rows().await;
        let refused = signed_in(&enrollment.authority, ResourceAction::Create, end()).await
            .expect_err("an ending under the other Create");
        assert!(matches!(&refused, ModelLaneError::NotFound(detail) if detail == "ModelLane lifecycle authority"), "{refused}");
        assert_eq!(rows().await, before, "a refused ending stores nothing");
        let ended = under_create(&enrollment, &bound, end()).await.expect("the same ending under the launch grant");
        assert_eq!((ended.restart_generation, &ended.status), (1, &ModelLaneStatus::Cancelled));
        lookup().await;
        enrollment.cleanup().await;
    }

    /// Routing sources hold the lock that every logout waits for. The dispatch refuses a launch under them, so no routing
    /// execution shows what a session would keep of them; this test puts them around that step alone. Red when the
    /// session keeps them: the logout then waits for as long as the session lives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_keeps_no_routing_sources_that_would_hold_up_a_logout() {
        use crate::storage::surreal::resource_authority::with_routing_original_sources;
        let mut isolated = IsolatedSurrealTestStore::create().await.expect("isolated launch database");
        let authority = AuthenticatedModelLaneFixture::create(isolated.storage(), "kept-sources", &[]).await
            .expect("canonical authenticated ModelLane fixture");
        let store = authority.store();
        let (ledger, _drain) = ledger_pair();
        let factory = ControllableFactory::new(FactoryBehavior::Succeed, Duration::from_millis(1), ledger.clone());
        let coordinator = SwarmCoordinator::new_with_model_lane_store(SwarmConfig::new(RunBudget::defaulted(8)),
            Arc::new(factory), Arc::new(RecordingSwarmSink::new()), ledger, store.clone());
        let request = DexterityLaunchContract::attach_to_spawn_request(spawn_req(instance(43)),
            "WP-KERNEL-012", "MT-172").expect("local launch contract");
        let instance_id = request.instance_id;
        let run_id = request.dexterity_launch.as_ref().expect("launch contract").run_id.clone();
        signed_in(&authority, ResourceAction::Create, Box::pin(async {
            Ok(coordinator.spawn_session(request).await)
        })).await.expect("sign in for the launch").expect("spawn the session");

        let sources = signed_in(&authority, ResourceAction::Update, Box::pin(async {
            let sources = authority.storage.capture_routing_original_sources(&store, ResourceAction::Update, "fs.write",
                run_id, String::new(), None, None, false).await.map_err(ModelLaneError::from)?;
            let kept = with_routing_original_sources(sources.clone(), async {
                coordinator.keep_launch_operation_again_for_test(instance_id)
            }).await;
            assert!(kept, "the session keeps the operation");
            Ok(sources)
        })).await.expect("capture the routing sources");

        let mut logout = Box::pin(authority.storage.revoke_session(&authority.identity.session_id));
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut logout).await.is_err(),
            "the sources of the request hold up a logout");
        drop(sources);
        tokio::time::timeout(Duration::from_secs(5), logout).await
            .expect("the running session does not hold up the logout").expect("log out");
        assert_eq!(coordinator.live_session_count(), 1, "the session still runs");
        coordinator.drain_all().await.expect("the shutdown closes the session");
        assert_eq!(coordinator.live_session_count(), 0);

        drop(coordinator);
        drop(store);
        drop(authority);
        isolated.cleanup().await.expect("close and clean the launch database");
    }

    /// A debate whose sessions run without the workers of their stages: the test claims the stages and binds the
    /// sessions to them.
    struct DebateSessions {
        enrollment: Enrollment,
        execution: &'static str,
        claims: Vec<ModelLaneRoutingStageClaim>,
        coordinator: SwarmCoordinator,
        ledger_drain: PumpedProcessLedgerDrain,
        teardowns: Arc<AtomicUsize>,
        unloads: Arc<AtomicUsize>,
        failing_teardowns: Arc<AtomicUsize>,
        hold_teardown: Arc<AtomicBool>,
    }

    impl DebateSessions {
        /// Both root stages are claimed, with a lease of `lease_ms`. No session runs.
        async fn begin(execution: &'static str, lease_ms: u64) -> Self {
            let enrollment = Enrollment::create(execution).await;
            let (decision, authority, context) = enrollment.select_routing(ModelLaneRoutingPolicy::ParallelDebate, None).await;
            let executor = ModelLaneRoutingExecutionStore::with_lease(enrollment.store.clone(), "stage-worker", lease_ms);
            signed_in(&enrollment.authority, ResourceAction::Create, async {
                executor.begin_execution(execution, &decision, &authority, context).await.map_err(ModelLaneError::InvalidInput)
            }).await.expect("create the execution under Create");
            let (mut claims, _) = signed_in(&enrollment.authority, ResourceAction::Update, async {
                executor.claim_ready(execution, &[]).await.map_err(ModelLaneError::InvalidInput)
            }).await.expect("claim both root stages");
            claims.sort_by(|left, right| left.stage_id.cmp(&right.stage_id));
            assert_eq!(claims.iter().map(|claim| claim.stage_id.as_str()).collect::<Vec<_>>(), ["debate-cloud", "debate-local"]);

            let (ledger, ledger_drain) = ledger_pair();
            let factory = ControllableFactory::new(FactoryBehavior::Succeed, Duration::from_millis(1), ledger.clone());
            let (teardowns, unloads) = (factory.teardown_invocations.clone(), factory.unload_invocations.clone());
            let failing_teardowns = factory.fail_teardown_remaining.clone();
            let hold_teardown = factory.hold_teardown.clone();
            let config = SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600))
                .with_teardown_timeout(Duration::from_secs(60));
            let coordinator = SwarmCoordinator::new_with_model_lane_store(config, Arc::new(factory),
                Arc::new(RecordingSwarmSink::new()), ledger, enrollment.store.clone());
            Self { enrollment, execution, claims, coordinator, ledger_drain, teardowns, unloads, failing_teardowns,
                hold_teardown }
        }
        /// Starts a session for a claimed stage, which is then in flight with a lease of ten minutes.
        async fn start(&self, claim: &ModelLaneRoutingStageClaim, number: u32) -> ModelInstanceId {
            let instance_id = instance(number);
            let executor = ModelLaneRoutingExecutionStore::with_lease(self.enrollment.store.clone(), "stage-worker", 600_000);
            signed_in(&self.enrollment.authority, ResourceAction::Update, async {
                executor.record_transition(claim, ModelLaneRoutingStageStateKind::InFlight, Some(instance_id.to_string()),
                    Some("the session runs".into())).await.map_err(ModelLaneError::InvalidInput)
            }).await.expect("the stage is in flight");
            self.spawn(claim, instance_id).await;
            instance_id
        }
        /// Starts a session that counts as the attempt of `claim`. The stored stage does not name it.
        async fn spawn(&self, claim: &ModelLaneRoutingStageClaim, instance_id: ModelInstanceId) {
            let request = DexterityLaunchContract::attach_to_spawn_request(spawn_req(instance_id),
                "WP-KERNEL-012", "MT-172").expect("local launch contract");
            signed_in(&self.enrollment.authority, ResourceAction::Create, Box::pin(async {
                Ok(self.coordinator.spawn_session(request).await)
            })).await.expect("sign in for the launch").expect("spawn the session");
            self.coordinator.set_session_routing_stage_for_test(instance_id, self.execution, &claim.stage_id, claim.attempt);
        }
        /// Ends one session, as its worker does.
        async fn end(&self, instance_id: ModelInstanceId) -> Result<(), SwarmError> {
            signed_in(&self.enrollment.authority, ResourceAction::Update, Box::pin(async {
                Ok(self.coordinator.cancel_session(instance_id, "its worker ended").await)
            })).await.expect("sign in for the end of the session")
        }
        async fn cancel(&self, reason: &str) -> Result<ModelLaneRoutingExecutionState, SwarmError> {
            let cancel = signed_in(&self.enrollment.authority, ResourceAction::Update, Box::pin(async {
                Ok(self.coordinator.cancel_routing_execution(self.execution, reason).await)
            }));
            tokio::time::timeout(Duration::from_secs(60), cancel).await.expect("the cancel is bounded")
                .expect("sign in for the cancel")
        }
        /// A recovery without a launch for any stage.
        async fn recover(&self) -> ModelLaneRoutingDispatchBatch {
            signed_in(&self.enrollment.authority, ResourceAction::Update, Box::pin(async {
                Ok(self.coordinator.recover_routing_execution(self.execution, Vec::new()).await)
            })).await.expect("sign in for the recovery").expect("recover the execution")
        }
        async fn snapshot(&self) -> ModelLaneRoutingExecutionState {
            signed_in(&self.enrollment.authority, ResourceAction::Read,
                self.enrollment.store.routing_execution_snapshot(self.execution)).await
                .expect("signed-in routing snapshot").expect("the stored execution")
        }
        /// Session, status, end and error of each stored cleanup receipt.
        async fn receipts(&self) -> Vec<(String, String, String, Option<String>)> {
            let mut receipts = self.enrollment.store.test_cleanup_receipts_bounded(8).await.expect("read the cleanup receipts")
                .into_iter().map(|receipt| (receipt.instance_id, receipt.status, receipt.terminal_state, receipt.last_error))
                .collect::<Vec<_>>();
            receipts.sort();
            receipts
        }
        async fn execution_events(&self) -> usize {
            self.enrollment.stored("kernel_event_ledger", &["aggregate_type"]).await.into_iter()
                .filter(|receipt| receipt[0] == "model_lane_routing_execution").count()
        }
        /// Teardowns that were tried, those that unloaded the runtime, and sessions that still hold their slot.
        fn counts(&self) -> (usize, usize, usize) {
            (self.teardowns.load(Ordering::SeqCst), self.unloads.load(Ordering::SeqCst), self.coordinator.live_session_count())
        }
        async fn cleanup(self) {
            let Self { enrollment, coordinator, .. } = self;
            drop(coordinator);
            enrollment.cleanup().await;
        }
    }

    /// One failed cleanup does not keep the cancel from the other session, and the answer shows it. When the cancel
    /// answers, the cleanup receipt of the failed session is stored as `cleanup_pending`, with the end `Cancelled` and
    /// the error. A repeated cancel ends the session and changes nothing in the stored execution.
    ///
    /// Before the move to the embedded store this test ran with the workers of both stages. They are now part of the
    /// HTTP test `a_cancel_ends_the_other_sibling_after_a_failed_unload_and_a_repeated_cancel_ends_both`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ac9_cancel_attempts_every_live_sibling_after_first_cleanup_error() {
        const REASON: &str = "operator AC-9 cancellation with one cleanup failure";
        let debate = DebateSessions::begin("cancel-cleanup-error", 600_000).await;
        let sessions = [debate.start(&debate.claims[0], 71).await, debate.start(&debate.claims[1], 72).await];
        assert_eq!(debate.counts(), (0, 0, 2));
        let expected = |open: Option<ModelInstanceId>| {
            let mut expected = sessions.map(|instance_id| {
                let (status, error) = if open == Some(instance_id) {
                    ("cleanup_pending", Some("SWARM_INTERNAL: injected retryable teardown failure".to_owned()))
                } else {
                    ("completed", None)
                };
                (instance_id.to_string(), status.to_owned(), "Cancelled".to_owned(), error)
            });
            expected.sort();
            expected
        };

        debate.failing_teardowns.store(1, Ordering::SeqCst);
        let first_error = debate.cancel(REASON).await
            .expect_err("one failed cleanup must keep cancellation observably incomplete");
        assert!(first_error.to_string().contains("injected retryable teardown failure"),
            "the returned error must retain the cleanup failure: {first_error}");
        let SwarmError::RoutingCancelCleanupIncomplete { cancelled: true, instance_ids, .. } = &first_error else {
            panic!("{first_error:?}");
        };
        let [open] = instance_ids.as_slice() else { panic!("one session is left: {instance_ids:?}") };
        assert_eq!(debate.counts(), (2, 1, 1), "both teardowns are tried, and only the failed one keeps its session");
        assert_eq!(debate.coordinator.session_state(*open), Some(ModelSessionState::Cancelling));
        assert_eq!(debate.receipts().await, expected(Some(*open)));

        let cancelled = debate.snapshot().await;
        assert_eq!((cancelled.status, cancelled.cancel_reason.as_deref(), cancelled.stages.len()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some(REASON), 2));
        for stage in cancelled.stages.values() {
            assert_eq!(stage.state, ModelLaneRoutingStageStateKind::Cancelled, "{}", stage.stage_id);
        }
        let events = debate.execution_events().await;

        let retried = debate.cancel("operator retry must not rewrite the first cancellation intent").await
            .expect("a repeated cancel must finish the retained cleanup");
        assert_eq!(retried, cancelled, "the first cancellation intent must remain canonical on retry");
        assert_eq!(debate.snapshot().await, cancelled, "a retry must not revise the stored execution");
        assert_eq!(debate.execution_events().await, events, "a retry must not append a second cancellation event");
        assert_eq!(debate.counts(), (3, 2, 0));
        assert_eq!(debate.receipts().await, expected(None));
        let stops = drain(&debate.ledger_drain, Arc::new(InMemoryStore::default())).await.iter()
            .filter(|event| matches!(event, LedgerEvent::Stop(_))).count();
        assert_eq!(stops, 2, "one STOP for each session");
        debate.cleanup().await;
    }

    /// The local stage was started by an earlier call, so the recovery that fails the cloud stage does not name it. The
    /// cleanup of its session fails when the recovery cancels it. The failed execution and the cancelled stage stay
    /// stored, and the answer names the session. The next recovery ends it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_recovery_names_a_sibling_session_of_an_earlier_wave_whose_cleanup_failed() {
        // The local claim must still hold when its session is recorded, also on a loaded computer. The test then waits
        // until the cloud claim has run out.
        let debate = DebateSessions::begin("sibling-cleanup-error", 30_000).await;
        let [cloud, local] = debate.claims.as_slice() else { panic!("two claims") };
        let session = debate.start(local, 73).await;
        while chrono::Utc::now().timestamp_millis() as u64 <= cloud.lease_expires_at_unix_ms {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        debate.failing_teardowns.store(1, Ordering::SeqCst);
        let batch = debate.recover().await;
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state, stage.detail.as_deref()))
            .collect::<Vec<_>>(), [("debate-cloud", ModelLaneRoutingStageStateKind::Failed,
                Some("ready model stage debate-cloud has no launch contract"))]);
        assert_eq!(batch.cleanup_pending_instance_ids, [session.to_string()]);
        assert_eq!(debate.counts(), (1, 0, 1));
        let ended = debate.snapshot().await;
        assert_eq!((ended.status, ended.stages["debate-local"].state),
            (ModelLaneRoutingExecutionStatus::Failed, ModelLaneRoutingStageStateKind::Cancelled));
        assert_eq!(batch.execution, ended);

        let batch = debate.recover().await;
        assert!(batch.dispatched.is_empty() && batch.cleanup_pending_instance_ids.is_empty(), "{batch:?}");
        assert_eq!(batch.execution, ended);
        assert_eq!(debate.counts(), (2, 1, 0));
        debate.cleanup().await;
    }

    /// Two sessions of an earlier attempt are left when both stages are at their second attempt, so the stored execution
    /// names neither. The cleanup of the first one has failed and waits: the cancel tries it again, names the session when
    /// that fails, and ends it when it is repeated. The second one still runs and is left alone, also while its worker is
    /// closing it. Only a recovery names it then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_retries_the_waiting_cleanup_of_an_earlier_attempt_and_leaves_the_others_to_their_workers() {
        let debate = DebateSessions::begin("earlier-attempt-cleanup", 1).await;
        let [waiting, running] = [instance(74), instance(75)];
        for (claim, session) in debate.claims.iter().zip([waiting, running]) {
            debate.spawn(claim, session).await;
        }
        let running_state = debate.coordinator.session_state(running);
        debate.failing_teardowns.store(1, Ordering::SeqCst);
        debate.end(waiting).await.expect_err("the cleanup of the first session fails");
        assert_eq!(debate.counts(), (1, 0, 2));

        let executor = ModelLaneRoutingExecutionStore::with_lease(debate.enrollment.store.clone(), "stage-worker", 1);
        signed_in(&debate.enrollment.authority, ResourceAction::Update, async {
            executor.recover_expired_claims(debate.execution).await.map_err(ModelLaneError::InvalidInput)
        }).await.expect("schedule the second attempts");
        for stage in debate.snapshot().await.stages.values() {
            assert_eq!((stage.state, stage.attempt, stage.instance_id.as_deref()),
                (ModelLaneRoutingStageStateKind::Scheduled, 2, None), "{}", stage.stage_id);
        }

        debate.failing_teardowns.store(1, Ordering::SeqCst);
        let error = debate.cancel("operator stop").await.expect_err("the cleanup of the first session fails again");
        let SwarmError::RoutingCancelCleanupIncomplete { cancelled: true, instance_ids, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(instance_ids.as_slice(), [waiting]);
        assert_eq!(debate.counts(), (2, 0, 2), "tried once, and the running session is not touched");
        let cancelled = debate.snapshot().await;
        assert_eq!(cancelled.status, ModelLaneRoutingExecutionStatus::Cancelled);
        assert_eq!(debate.cancel("operator stop again").await.expect("the cleanup succeeds"), cancelled);
        assert_eq!(debate.counts(), (3, 1, 1));
        assert_eq!((debate.coordinator.session_state(waiting), debate.coordinator.session_state(running)), (None, running_state));

        debate.hold_teardown.store(true, Ordering::SeqCst);
        let during = async {
            tokio::time::timeout(Duration::from_secs(60), async {
                while debate.counts().0 < 4 { tokio::time::sleep(Duration::from_millis(5)).await; }
            }).await.expect("the worker closes the second session");
            // The answers come while the teardown is held, so neither call waits for it.
            let cancel = debate.cancel("operator stop once more").await;
            let batch = debate.recover().await;
            debate.hold_teardown.store(false, Ordering::SeqCst);
            (cancel, batch)
        };
        let (ended, (cancel, batch)) = tokio::join!(debate.end(running), during);
        ended.expect("the worker ends the second session");
        assert_eq!(cancel.expect("nothing failed"), cancelled);
        assert_eq!(batch.cleanup_pending_instance_ids, [running.to_string()]);
        assert_eq!(debate.counts(), (4, 2, 0));
        debate.cleanup().await;
    }

    /// Only the own row of a login counts as proof that its access has ended. In each case the access has really ended,
    /// the proof counts at first, and then one row is taken away, made another's or made unreadable. Red when any of
    /// these counts: the shutdown would then close the session and be Ok.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shutdown_takes_no_missing_foreign_or_unreadable_row_as_the_end_of_an_access() {
        use crate::storage::surreal::resource_authority::EndedLaunchAccess;
        for case in ["missing", "foreign", "unreadable"] {
            let mut isolated = IsolatedSurrealTestStore::create().await.expect("isolated launch database");
            let authority = AuthenticatedModelLaneFixture::create(isolated.storage(), "no-proof", &[]).await
                .expect("canonical authenticated ModelLane fixture");
            let (storage, identity) = (&authority.storage, &authority.identity);
            let (ledger, _drain) = ledger_pair();
            let factory = ControllableFactory::new(FactoryBehavior::Succeed, Duration::from_millis(1), ledger.clone());
            let teardowns = factory.teardown_invocations.clone();
            let coordinator = SwarmCoordinator::new_with_model_lane_store(SwarmConfig::new(RunBudget::defaulted(8)),
                Arc::new(factory), Arc::new(RecordingSwarmSink::new()), ledger, authority.store());
            let request = DexterityLaunchContract::attach_to_spawn_request(spawn_req(instance(44)),
                "WP-KERNEL-012", "MT-172").expect("local launch contract");
            let instance_id = request.instance_id;
            signed_in(&authority, ResourceAction::Create, Box::pin(async {
                Ok(coordinator.spawn_session(request).await)
            })).await.expect("sign in for the launch").expect("spawn the session");
            let grant = storage.authorize_protected_resource(AuthorizationRequest {
                session_token: identity.session_token.clone(),
                channel_binding_hash: Some(identity.channel_binding_hash.clone()), capability_id: "fs.write".into(),
                resource_kind: ResourceKind::Workspace, external_resource_id: identity.workspace_id.clone(),
                action: ResourceAction::Create,
            }).await.expect("the login holds a live Create grant").grant_id;

            // Changed as root in the rows alone: the registry in memory still calls the access active, so the shutdown
            // has to ask the rows.
            let change = |statement: String| async move {
                storage.test_admin_query(statement).await.unwrap_or_else(|error| panic!("{case}: {error}"));
            };
            let ended = || storage.ended_launch_access(&identity.exact, Some(grant.as_str()), Duration::from_secs(30));
            let session = format!("type::record('authenticated_sessions', '{}')", identity.session_id);
            let own_grants = format!("principal_id = type::record('principals', '{}')", identity.principal_id);
            if case == "missing" {
                change(format!("UPDATE resource_grants SET status = 'revoked' WHERE {own_grants};")).await;
                assert_eq!(ended().await.expect("read both rows"), Some(EndedLaunchAccess::GrantRevoked));
                change(format!("DELETE {session};")).await;
                assert_eq!(ended().await.expect("read what is left"), None, "the session row is missing");
            } else {
                change(format!("UPDATE {session} SET revoked_at = time::now();")).await;
                assert_eq!(ended().await.expect("read both rows"), Some(EndedLaunchAccess::Session));
            }
            if case == "foreign" {
                for (field, table, own) in [
                    ("account_id", "local_accounts", &identity.account_id),
                    ("access_space_id", "access_spaces", &identity.access_space_id),
                    ("principal_id", "principals", &identity.principal_id),
                ] {
                    let set = |id: &str| format!("UPDATE {session} SET {field} = type::record('{table}', '{id}');");
                    change(set(&uuid::Uuid::now_v7().to_string())).await;
                    assert_eq!(ended().await.expect("read both rows"), None, "the session row has another {field}");
                    // The last one stays foreign for the shutdown.
                    if field != "principal_id" { change(set(own)).await; }
                }
            }
            if case == "unreadable" {
                change("DEFINE FIELD OVERWRITE account_id ON TABLE resource_grants TYPE any;".to_owned()).await;
                change(format!("UPDATE resource_grants SET account_id = 'unreadable' WHERE {own_grants};")).await;
                ended().await.expect_err("the read of the grant fails, although the session row alone would prove it");
            }

            let error = coordinator.drain_all().await.expect_err("nothing proves that the access has ended");
            assert!(error.to_string().contains(&instance_id.to_string()), "{case}: {error}");
            assert_eq!(coordinator.live_session_count(), 1, "{case}: the session stays registered");
            assert_eq!(teardowns.load(Ordering::SeqCst), 1, "{case}: its program is stopped all the same");

            drop(coordinator);
            drop(authority);
            isolated.cleanup().await.expect("close and clean the launch database");
        }
    }
}
