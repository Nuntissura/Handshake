#![cfg(feature = "candle-runtime-engine")]

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use candle_core::Tensor;
use candle_transformers::generation::{LogitsProcessor, Sampling};
use futures::stream;

use std::sync::Arc as StdArc;

use super::{hooks::CandleSteeringHooks, transformer::TransformerModel};
use crate::model_runtime::{
    CancellationToken, FinishReason, GenerateRequest, GeneratedToken, ModelRuntimeError,
    RuntimeActivityGuard, RuntimePerfCall, RuntimePerfRecorder, SamplingParams, TokenStream,
    MODEL_RUNTIME_TOKEN_STREAM_CAPACITY,
};

pub trait CandleGenerationCodec: Send + Sync {
    fn encode_prompt(&self, prompt: &str) -> Result<Vec<u32>, ModelRuntimeError>;

    fn decode_token(&self, token_id: u32) -> Result<String, ModelRuntimeError>;
}

pub struct TokenizerGenerationCodec {
    tokenizer: Arc<tokenizers::Tokenizer>,
    decode_state: Mutex<TokenizerDecodeState>,
}

#[derive(Default)]
struct TokenizerDecodeState {
    ids: Vec<u32>,
    prefix: String,
    prefix_index: usize,
}

impl TokenizerGenerationCodec {
    pub fn new(tokenizer: Arc<tokenizers::Tokenizer>) -> Self {
        Self { tokenizer, decode_state: Mutex::new(TokenizerDecodeState::default()) }
    }
}

impl CandleGenerationCodec for TokenizerGenerationCodec {
    fn encode_prompt(&self, prompt: &str) -> Result<Vec<u32>, ModelRuntimeError> {
        *self.decode_state.lock().map_err(|_| ModelRuntimeError::GenerateError("Candle decoder lock poisoned".into()))? = TokenizerDecodeState::default();
        let encoding = self.tokenizer.encode(prompt, true).map_err(|error| {
            ModelRuntimeError::GenerateError(format!("Candle tokenizer encode failed: {error}"))
        })?;
        Ok(encoding.get_ids().to_vec())
    }

    fn decode_token(&self, token_id: u32) -> Result<String, ModelRuntimeError> {
        let mut state = self.decode_state.lock().map_err(|_| ModelRuntimeError::GenerateError("Candle decoder lock poisoned".into()))?;
        let TokenizerDecodeState { ids, prefix, prefix_index } = &mut *state;
        tokenizers::tokenizer::step_decode_stream(&*self.tokenizer, vec![token_id], true, ids, prefix, prefix_index)
            .map(|piece| piece.unwrap_or_default())
            .map_err(|error| ModelRuntimeError::GenerateError(format!("Candle tokenizer decode failed: {error}")))
    }
}

pub(super) fn candle_generate_stream_tracked(
    model: Arc<Mutex<Box<dyn TransformerModel>>>,
    codec: Arc<dyn CandleGenerationCodec>,
    hooks: CandleSteeringHooks,
    req: GenerateRequest,
    runtime_cancel: CancellationToken,
    activity_guard: RuntimeActivityGuard,
    perf: StdArc<Mutex<RuntimePerfRecorder>>,
) -> TokenStream {
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<GeneratedToken, ModelRuntimeError>>(
        MODEL_RUNTIME_TOKEN_STREAM_CAPACITY,
    );

    let spawn_result = std::thread::Builder::new()
        .name("handshake-candle-generate".to_string())
        .spawn({
            let sender = sender.clone();
            move || {
                let _activity_guard = activity_guard;
                // MT-014b: measure the real decode call so the §10.13 panel
                // reports genuine tokens/sec and time-since-last-call.
                let started = std::time::Instant::now();
                let mut output = TokenOutput::new(&sender);
                match run_generation(model, codec, hooks, &req, &runtime_cancel, &mut output) {
                    Ok(tokens_generated) => {
                        let gen_eval_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        if let Ok(mut recorder) = perf.lock() {
                            recorder.record_call(RuntimePerfCall {
                                tokens_generated: u64::from(tokens_generated),
                                gen_eval_ms,
                                // Candle does not yet query device-resident VRAM;
                                // 0 surfaces as a typed reason in perf_snapshot.
                                vram_resident_bytes: 0,
                                completed_at_utc: chrono::Utc::now(),
                            });
                        }
                    }
                    Err(error) => {
                        output.offer(Err(error));
                    }
                }
                // The model is free by now: only this worker waits for a slow reader.
                output.send_waiting(&req, &runtime_cancel);
            }
        });

    if let Err(error) = spawn_result {
        return Box::pin(stream::iter([Err(ModelRuntimeError::GenerateError(
            format!("failed to spawn Candle generation worker: {error}"),
        ))]));
    }

    drop(sender);
    Box::pin(stream::unfold(receiver, |mut receiver| async {
        receiver.recv().await.map(|item| (item, receiver))
    }))
}

type StreamItem = Result<GeneratedToken, ModelRuntimeError>;

/// What a generation hands to its reader. The generation holds the model, so it never waits for
/// the reader: what the stream cannot take stays here, in order, until the model is free.
/// `max_tokens` bounds the number of waiting items.
struct TokenOutput<'a> {
    sender: &'a tokio::sync::mpsc::Sender<StreamItem>,
    waiting: VecDeque<StreamItem>,
}

impl<'a> TokenOutput<'a> {
    fn new(sender: &'a tokio::sync::mpsc::Sender<StreamItem>) -> Self {
        Self {
            sender,
            waiting: VecDeque::new(),
        }
    }

    /// Adds one item and sends what fits now. `false`: the reader has dropped the stream.
    fn offer(&mut self, item: StreamItem) -> bool {
        self.waiting.push_back(item);
        while let Some(next) = self.waiting.pop_front() {
            // The last slot stays free for the terminal item, as in `send_with_backpressure`.
            if !is_terminal(&next) && self.sender.capacity() <= 1 {
                self.waiting.push_front(next);
                break;
            }
            match self.sender.try_send(next) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_item)) => return false,
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                    self.waiting.push_front(returned);
                    break;
                }
            }
        }
        !self.sender.is_closed()
    }

    /// Sends the waiting items in order, at the pace of the reader, until the request is
    /// cancelled or the reader drops the stream.
    fn send_waiting(self, req: &GenerateRequest, runtime_cancel: &CancellationToken) {
        for item in self.waiting {
            if !send_with_backpressure(self.sender, item, req, runtime_cancel) {
                return;
            }
        }
    }
}

fn is_terminal(item: &StreamItem) -> bool {
    match item {
        Ok(token) => token.finish_reason.is_some(),
        Err(_) => true,
    }
}

/// Runs the Candle decode loop, returning the number of decode tokens produced
/// so the caller can record real perf telemetry (§10.13). Pre-generation exits
/// return `0`; loop exits return the running decode count. The model lock ends with this function.
fn run_generation(
    model: Arc<Mutex<Box<dyn TransformerModel>>>,
    codec: Arc<dyn CandleGenerationCodec>,
    hooks: CandleSteeringHooks,
    req: &GenerateRequest,
    runtime_cancel: &CancellationToken,
    output: &mut TokenOutput<'_>,
) -> Result<u32, ModelRuntimeError> {
    if req.structured_decoding.is_some() {
        return Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "structured_decoding".to_string(),
            adapter: "candle".to_string(),
        });
    }
    if req.kv_prefix_handle.is_some() {
        return Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "kv prefix cache".to_string(),
            adapter: "candle".to_string(),
        });
    }
    if is_cancelled(req, runtime_cancel) {
        output.offer(Ok(terminal_token(FinishReason::Cancelled)));
        return Ok(0);
    }
    if req.max_tokens == 0 {
        output.offer(Ok(terminal_token(FinishReason::Length)));
        return Ok(0);
    }

    let mut input_ids = codec.encode_prompt(req.prompt.as_str())?;
    if input_ids.is_empty() {
        return Err(ModelRuntimeError::GenerateError(
            "Candle tokenizer produced no prompt tokens".to_string(),
        ));
    }

    let mut logits_processor = logits_processor(&req.sampling);
    let mut stop_detector = StopSequenceDetector::new(req.stop_sequences.clone());
    let mut generated = 0_u32;
    let mut locked = model.lock().map_err(|_| {
        ModelRuntimeError::GenerateError("Candle transformer model lock is poisoned".to_string())
    })?;
    locked.reset_generation_state()?;
    locked.validate_lora_overrides(&req.lora_overrides)?;
    let prompt_tokens = input_ids.len();
    let context_capacity = locked.context_capacity_tokens().map(|capacity| capacity as usize);

    loop {
        if is_cancelled(req, runtime_cancel) {
            output.offer(Ok(terminal_token(FinishReason::Cancelled)));
            return Ok(generated);
        }

        let logits = {
            let device = locked.device();
            let input = Tensor::new(input_ids.as_slice(), &device)
                .and_then(|tensor| tensor.reshape((1, input_ids.len())))
                .map_err(|error| {
                    ModelRuntimeError::GenerateError(format!("Candle input tensor failed: {error}"))
                })?;
            locked.forward(&input, &hooks, &req.steering_overrides, &req.lora_overrides)?
        };

        let logits = normalize_logits(logits)?;
        let token_id = logits_processor.sample(&logits).map_err(|error| {
            ModelRuntimeError::GenerateError(format!("Candle logits sampling failed: {error}"))
        })?;
        generated += 1;

        let is_eos = locked.eos_token_ids().contains(&token_id);

        if is_eos {
            let text = stop_detector.flush();
            output.offer(Ok(generated_token(token_id, text, Some(FinishReason::Stop))));
            return Ok(generated);
        }

        let piece = codec.decode_token(token_id)?;
        let outcome = stop_detector.push(&piece);
        if outcome.stopped {
            output.offer(Ok(generated_token(
                token_id,
                outcome.text,
                Some(FinishReason::Stop),
            )));
            return Ok(generated);
        }

        // The next step would read this token as well. A full context ends the answer; it does not lose it.
        let context_is_full =
            context_capacity.is_some_and(|capacity| prompt_tokens + generated as usize > capacity);
        if generated == req.max_tokens || context_is_full {
            let mut text = outcome.text;
            text.push_str(&stop_detector.flush());
            output.offer(Ok(generated_token(token_id, text, Some(FinishReason::Length))));
            return Ok(generated);
        }

        if !outcome.text.is_empty() {
            if !output.offer(Ok(generated_token(token_id, outcome.text, None))) {
                return Ok(generated);
            }
        }
        input_ids = vec![token_id];
    }
}

fn send_with_backpressure(
    sender: &tokio::sync::mpsc::Sender<StreamItem>,
    mut item: StreamItem,
    req: &GenerateRequest,
    runtime_cancel: &CancellationToken,
) -> bool {
    let is_terminal = is_terminal(&item);
    loop {
        if !is_terminal && sender.capacity() <= 1 {
            if is_cancelled(req, runtime_cancel) {
                let _ = sender.try_send(Ok(terminal_token(FinishReason::Cancelled)));
                return false;
            }
            std::thread::park_timeout(Duration::from_millis(2));
            continue;
        }
        match sender.try_send(item) {
            Ok(()) => return true,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_item)) => return false,
            Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                if !is_terminal && is_cancelled(req, runtime_cancel) {
                    let _ = sender.try_send(Ok(terminal_token(FinishReason::Cancelled)));
                    return false;
                }
                item = returned;
                std::thread::park_timeout(Duration::from_millis(2));
            }
        }
    }
}

fn normalize_logits(logits: Tensor) -> Result<Tensor, ModelRuntimeError> {
    match logits.dims() {
        [_vocab] => Ok(logits),
        [1, _vocab] => logits.squeeze(0).map_err(|error| {
            ModelRuntimeError::GenerateError(format!("Candle logits squeeze failed: {error}"))
        }),
        dims => Err(ModelRuntimeError::GenerateError(format!(
            "Candle generation expected logits shape [vocab] or [1, vocab], got {dims:?}"
        ))),
    }
}

fn logits_processor(sampling: &SamplingParams) -> LogitsProcessor {
    let seed = u64::from(sampling.seed.unwrap_or(0));
    let temperature = sampling.temperature.unwrap_or(0.0).max(0.0) as f64;
    let top_p = sampling.top_p.unwrap_or(1.0).clamp(0.0, 1.0) as f64;
    // 0 means "no limit". Candle would keep no token at all with it.
    match (sampling.top_k.filter(|limit| *limit > 0), temperature <= 1e-7, top_p >= 1.0) {
        (Some(k), false, false) => LogitsProcessor::from_sampling(
            seed,
            Sampling::TopKThenTopP {
                k: k as usize,
                p: top_p,
                temperature,
            },
        ),
        (Some(k), false, true) => LogitsProcessor::from_sampling(
            seed,
            Sampling::TopK {
                k: k as usize,
                temperature,
            },
        ),
        (_, true, _) => LogitsProcessor::from_sampling(seed, Sampling::ArgMax),
        (_, false, false) => LogitsProcessor::from_sampling(
            seed,
            Sampling::TopP {
                p: top_p,
                temperature,
            },
        ),
        (_, false, true) => LogitsProcessor::from_sampling(seed, Sampling::All { temperature }),
    }
}

fn generated_token(
    token_id: u32,
    text: String,
    finish_reason: Option<FinishReason>,
) -> GeneratedToken {
    GeneratedToken {
        token_id,
        text,
        logprob: None,
        finish_reason,
    }
}

fn terminal_token(reason: FinishReason) -> GeneratedToken {
    generated_token(0, String::new(), Some(reason))
}

fn is_cancelled(req: &GenerateRequest, runtime_cancel: &CancellationToken) -> bool {
    req.cancel.is_cancelled() || runtime_cancel.is_cancelled()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StopSequenceDetector {
    stop_sequences: Vec<String>,
    pending: String,
}

impl StopSequenceDetector {
    fn new(stop_sequences: Vec<String>) -> Self {
        Self {
            stop_sequences: stop_sequences
                .into_iter()
                .filter(|sequence| !sequence.is_empty())
                .collect(),
            pending: String::new(),
        }
    }

    fn push(&mut self, text: &str) -> StopSequenceOutcome {
        if self.stop_sequences.is_empty() {
            return StopSequenceOutcome {
                text: text.to_string(),
                stopped: false,
            };
        }

        self.pending.push_str(text);
        if let Some(index) = self.find_stop() {
            let emitted = self.pending[..index].to_string();
            self.pending.clear();
            return StopSequenceOutcome {
                text: emitted,
                stopped: true,
            };
        }

        let keep = self.longest_pending_stop_prefix_suffix();
        let emit_until = self.pending.len().saturating_sub(keep);
        let emitted = self.pending[..emit_until].to_string();
        self.pending = self.pending[emit_until..].to_string();
        StopSequenceOutcome {
            text: emitted,
            stopped: false,
        }
    }

    fn flush(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }

    fn find_stop(&self) -> Option<usize> {
        self.stop_sequences
            .iter()
            .filter_map(|stop| self.pending.find(stop))
            .min()
    }

    fn longest_pending_stop_prefix_suffix(&self) -> usize {
        let mut keep = 0;
        for stop in &self.stop_sequences {
            for (prefix_len, _) in stop.char_indices().skip(1) {
                if self.pending.ends_with(&stop[..prefix_len]) {
                    keep = keep.max(prefix_len);
                }
            }
        }
        keep
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StopSequenceOutcome {
    text: String,
    stopped: bool,
}
