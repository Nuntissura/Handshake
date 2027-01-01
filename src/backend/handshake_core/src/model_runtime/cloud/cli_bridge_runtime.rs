//! WP-KERNEL-004 (follow-up #2): Official-CLI bridge as a FIRST-CLASS swarm
//! cloud `ModelRuntime`.
//!
//! [`CliBridgeModelRuntime`] makes the operator's official CLI subscription
//! (Claude Code / Codex CLI / gemini-cli) a real swarm cloud runtime. Its
//! `generate()` streams the CLI subprocess's raw stdout LIVE as
//! [`GeneratedToken`]s, so the existing swarm capture seam
//! (`app/src-tauri/src/commands/swarm_runtime.rs`) — which fans EVERY runtime's
//! generated token stream into the bound `CaptureSink` → terminal panel +
//! Flight Recorder — automatically mirrors the CLI's stdout into the in-app
//! terminal with no new capture wiring.
//!
//! Posture (mirrors the BYOK siblings [`super::AnthropicByokRuntime`] /
//! `OpenAiByokRuntime`):
//!
//! - `load(LoadSpec{ provider: OfficialCli, engine_origin = CLI model name })`
//!   registers the operator's [`CliBridgeConfig`] through the existing
//!   [`OfficialCliBridgeRuntime::register_bridge`] (which validates
//!   exe-exists / `{prompt}`-placeholder / timeout and mints a runtime-keyed
//!   `ModelId` v7) — the same tested code path the CLI bridge already uses.
//! - `generate()` bridges the SYNC, blocking
//!   [`CliSubprocessSpawner::spawn_streaming_cancellable`] to the async
//!   [`TokenStream`] via a dedicated OS thread + a tokio mpsc channel +
//!   `stream::unfold` (the same channel→unfold shape the BYOK adapters use,
//!   but fed by an OS thread because `generate` is a sync trait method and the
//!   spawner's poll loop must not occupy a tokio worker).
//! - Spawn/exit failures surface as an HONEST stream error item
//!   ([`ModelRuntimeError::GenerateError`]) — never a silently empty stream.
//! - Cancellation (request or runtime [`CancellationToken`]) kills the child
//!   via the spawner's cancel-kill path and ends the stream with
//!   [`FinishReason::Cancelled`].
//! - score / embed / kv_cache / lora_stack / steering_hooks all return
//!   [`ModelRuntimeError::CapabilityNotSupported`]: none of the inference
//!   techniques work through a CLI subprocess (the bridge is a
//!   usability-not-feature lane; capabilities are all-false).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures::stream;
use uuid::Uuid;

use super::agent_activity::{parse_line as parse_agent_line, AgentActivity};
use super::official_cli_bridge::{
    CliBridgeConfig, CliCancellationContext, CliInvocationContext, CliKind, CliOutputFormat,
    CliSubprocessSpawner, OfficialCliBridgeRuntime,
};
use super::CloudLaneObservability;
use crate::flight_recorder::events_agent_activity::agent_activity_event;
use crate::flight_recorder::events_llm_infer::{
    infer_end_event, infer_start_event, infer_token_event, new_llm_infer_request_id,
    should_emit_token_event,
};
use crate::flight_recorder::{FlightRecorder, FlightRecorderEvent};
use crate::model_runtime::{
    error::ModelRuntimeError, CancellationToken, Embedding, FinishReason, GenerateRequest,
    GeneratedToken, KvCacheHandle, LoadSpec, LoraStackHandle, ModelCapabilities, ModelId,
    ModelRuntime, ProviderKind, Score, SteeringHookHandle, TokenStream,
};
use crate::terminal::redaction::{PatternRedactor, SecretRedactor};

/// Hard cap on a single un-terminated stdout line buffered for structured
/// parsing. A pathological CLI that never emits `\n` would otherwise grow the
/// buffer unbounded; at the cap the accumulated bytes are flushed as ONE line
/// (which the defensive parser turns into an `Other` activity — never dropped,
/// never OOM). 1 MiB comfortably exceeds any real JSONL event line.
const AGENT_ACTIVITY_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Reserved composition metadata used by the durable Tauri CLI-bridge store to
/// carry its operator-approved model allowlist through the legacy
/// `CliBridgeConfig` boundary. `CliBridgeModelRuntime::new` consumes and removes
/// this entry before the config reaches executable registration or child env
/// projection, so it is never exposed to the spawned CLI process.
pub const CLI_BRIDGE_MODEL_ALLOWLIST_METADATA_ENV: &str =
    "HANDSHAKE_INTERNAL_CLI_MODEL_ALLOWLIST_V1";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliModelAllowlist {
    allowed: BTreeSet<String>,
}

impl CliModelAllowlist {
    pub fn new(models: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let allowed = models
            .into_iter()
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty())
            .collect::<BTreeSet<_>>();
        if allowed.is_empty() {
            Err("official CLI model allowlist must not be empty".to_string())
        } else {
            Ok(Self { allowed })
        }
    }

    pub fn contains(&self, model_name: &str) -> bool {
        self.allowed.contains(model_name)
    }

    fn validate(&self, model_name: &str) -> Result<(), ModelRuntimeError> {
        if self.contains(model_name) {
            Ok(())
        } else {
            Err(ModelRuntimeError::LoadError(format!(
                "official CLI model '{model_name}' is not in the operator allowlist [{}]",
                self.allowed.iter().cloned().collect::<Vec<_>>().join(", ")
            )))
        }
    }
}

#[derive(Clone, Debug)]
pub struct AllowlistedCliBridgeConfig {
    config: CliBridgeConfig,
    model_allowlist: CliModelAllowlist,
}

impl AllowlistedCliBridgeConfig {
    pub fn new(mut config: CliBridgeConfig, model_allowlist: CliModelAllowlist) -> Self {
        config
            .env_vars
            .remove(CLI_BRIDGE_MODEL_ALLOWLIST_METADATA_ENV);
        Self {
            config,
            model_allowlist,
        }
    }

    pub fn from_config_metadata(mut config: CliBridgeConfig) -> Result<Self, String> {
        let encoded = config
            .env_vars
            .remove(CLI_BRIDGE_MODEL_ALLOWLIST_METADATA_ENV)
            .ok_or_else(|| {
                "official CLI model allowlist metadata is required; refusing unrestricted runtime construction"
                    .to_string()
            })?;
        let decoded = serde_json::from_str::<Vec<String>>(&encoded).map_err(|error| {
            format!("stored official CLI model allowlist metadata is invalid: {error}")
        })?;
        let model_allowlist = CliModelAllowlist::new(decoded)
            .map_err(|_| "stored official CLI model allowlist is empty".to_string())?;
        Ok(Self::new(config, model_allowlist))
    }

    pub fn into_parts(self) -> (CliBridgeConfig, CliModelAllowlist) {
        (self.config, self.model_allowlist)
    }

    /// Borrow the exact launch configuration that was paired with the model
    /// allowlist. Auxiliary provider-owned probes use this accessor so they
    /// cannot rediscover and execute an independent PATH candidate.
    pub fn launch_config(&self) -> &CliBridgeConfig {
        &self.config
    }
}

/// Accumulates decoded stdout text and splits it into complete lines on `\n`,
/// so the structured agent-activity parser sees one JSON event per line even
/// though the raw pipe arrives in arbitrary byte chunks. A trailing partial line
/// is retained until the next chunk completes it (or [`Self::flush`] at stream
/// end). Only constructed in JSON-stream output modes — in `RawText` mode the
/// buffer is never built and there is zero behaviour change.
struct AgentActivityLineBuffer {
    pending: String,
}

impl AgentActivityLineBuffer {
    fn new() -> Self {
        Self {
            pending: String::new(),
        }
    }

    /// Append decoded `text` and return every COMPLETE line (without the `\n`).
    /// A partial trailing line is retained. If the retained buffer exceeds the
    /// max-line cap, it is force-flushed as one line so memory stays bounded.
    fn push(&mut self, text: &str) -> Vec<String> {
        self.pending.push_str(text);
        let mut lines = Vec::new();
        while let Some(idx) = self.pending.find('\n') {
            let mut line: String = self.pending.drain(..=idx).collect();
            // Strip the trailing '\n' (and a preceding '\r' for CRLF streams).
            if line.ends_with('\n') {
                line.pop();
            }
            if line.ends_with('\r') {
                line.pop();
            }
            lines.push(line);
        }
        if self.pending.len() > AGENT_ACTIVITY_MAX_LINE_BYTES {
            let forced = std::mem::take(&mut self.pending);
            lines.push(forced);
        }
        lines
    }

    /// Flush any retained partial final line at end-of-stream (a JSONL stream may
    /// not end with `\n`). Returns `None` when nothing is pending.
    fn flush(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.pending))
        }
    }
}

/// Best-effort emit of an `FR-EVT-LLM-INFER-*` event through the cloud-lane
/// recorder. Mirrors the BYOK siblings' posture (`anthropic_byok.rs`): a
/// recorder error is logged and ignored — observability NEVER affects
/// generation. A `None` recorder is a no-op (the lane was built without
/// observability).
async fn emit_infer(recorder: &Option<Arc<dyn FlightRecorder>>, event: FlightRecorderEvent) {
    if let Some(recorder) = recorder.as_ref() {
        if let Err(err) = recorder.record_event(event).await {
            tracing::debug!(
                target: "handshake_core::model_runtime::cloud::cli_bridge",
                error = %err,
                "official CLI bridge FR-EVT-LLM-INFER emit failed; generation unaffected"
            );
        }
    }
}

type InferEmitMessage = (
    FlightRecorderEvent,
    Option<tokio::sync::oneshot::Sender<()>>,
);

struct InferEventEmitter {
    tx: Option<tokio::sync::mpsc::UnboundedSender<InferEmitMessage>>,
}

impl InferEventEmitter {
    /// The worker runs beside the request that generates, so it takes the login of that request along:
    /// only inside it does the recorder store an owner, and only for an event of the workspace the
    /// request is authorized for. A generation without a signed-in request stays without an owner.
    fn new(recorder: Option<Arc<dyn FlightRecorder>>) -> Self {
        let Some(recorder) = recorder else {
            return Self { tx: None };
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<InferEmitMessage>();
        let caller = crate::storage::surreal::current_record_user_scope();
        let wsids: Vec<String> = caller.iter().filter_map(|scope| scope.workspace_id.clone()).collect();
        let events = async move {
            while let Some((event, acknowledgement)) = rx.recv().await {
                let event = event.with_wsids(wsids.clone());
                emit_infer(&Some(recorder.clone()), event).await;
                if let Some(acknowledgement) = acknowledgement {
                    let _ = acknowledgement.send(());
                }
            }
        };
        let worker = async move {
            match caller {
                Some(scope) => {
                    crate::storage::surreal::with_current_record_user_scope(scope, events).await
                }
                None => events.await,
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(worker);
            }
            Err(_) => {
                std::thread::spawn(move || futures::executor::block_on(worker));
            }
        }
        Self { tx: Some(tx) }
    }

    fn emit(&self, event: FlightRecorderEvent) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let tx = self.tx.as_ref()?;
        let (acknowledgement, received) = tokio::sync::oneshot::channel();
        tx.send((event, Some(acknowledgement))).ok()?;
        Some(received)
    }

    async fn emit_and_wait(&self, event: FlightRecorderEvent) {
        if let Some(received) = self.emit(event) {
            let _ = received.await;
        }
    }
}

/// Best-effort emit of an `FR-EVT-AGENT-*` event. Same posture as
/// [`emit_infer`]: a `None` recorder is a no-op, a recorder error is logged and
/// ignored — structured agent-activity capture NEVER affects generation.
async fn emit_agent(recorder: &Option<Arc<dyn FlightRecorder>>, event: FlightRecorderEvent) {
    if let Some(recorder) = recorder.as_ref() {
        if let Err(err) = recorder.record_event(event).await {
            tracing::debug!(
                target: "handshake_core::model_runtime::cloud::cli_bridge",
                error = %err,
                "official CLI bridge FR-EVT-AGENT emit failed; generation unaffected"
            );
        }
    }
}

/// Whether an output format is a JSON-stream mode the structured parser should
/// run on. `RawText` => no structured capture (unchanged behaviour).
fn is_json_stream_mode(format: CliOutputFormat) -> bool {
    matches!(format, CliOutputFormat::Json | CliOutputFormat::JsonStream)
}

/// The answer of the tool in its complete stdout: in a JSON mode its last message, in raw text mode
/// the text itself. Tool results, thoughts, messages of subagents and the partial pieces that the full
/// message repeats are no answer. Without an answer this is an error that does not contain the log.
/// The Gemini CLI: `packages/core/src/output/types.ts` of its v0.74.1.
fn cli_answer(
    kind: CliKind,
    format: CliOutputFormat,
    stdout: String,
) -> Result<String, ModelRuntimeError> {
    if !is_json_stream_mode(format) {
        return Ok(stdout);
    }
    let no_answer = |reason: &str| {
        ModelRuntimeError::GenerateError(format!("the official CLI gave no answer: {reason}"))
    };
    if (kind, format) == (CliKind::GeminiCli, CliOutputFormat::Json) {
        // One object over several lines.
        let output: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_default();
        return match output["response"].as_str() {
            Some(response) if output["error"].is_null() && !response.trim().is_empty() => {
                Ok(response.to_owned())
            }
            _ => Err(no_answer("its JSON output has no response or an error")),
        };
    }
    let mut answer = String::new();
    for line in stdout.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
        let text: String = parse_agent_line(kind, line)
            .into_iter()
            .filter_map(|activity| match activity {
                AgentActivity::Text { text } => Some(text),
                _ => None,
            })
            .collect();
        let message = match (kind, event["type"].as_str()) {
            // The parser leaves this event out, but it repeats the last message, and with the output
            // format `json` it is the only event.
            (CliKind::ClaudeCode, Some("result")) => match event["result"].as_str() {
                Some(result) if event["is_error"] != true && !result.trim().is_empty() => {
                    result.to_owned()
                }
                _ => return Err(no_answer("its result is empty or an error")),
            },
            (CliKind::ClaudeCode, Some("assistant")) if event["parent_tool_use_id"].is_null() => {
                text
            }
            (CliKind::ClaudeCode, _) => continue,
            (CliKind::CodexCli, Some("turn.failed")) => {
                return Err(no_answer("its turn failed"));
            }
            (CliKind::CodexCli, _) => text,
            (CliKind::GeminiCli, Some("result")) if event["status"] == "error" => {
                return Err(no_answer("its result is an error"));
            }
            // It sends the message only in pieces. A tool call ends a message, as in the format `json`.
            (CliKind::GeminiCli, Some("message")) if event["role"] == "assistant" => {
                answer.push_str(event["content"].as_str().unwrap_or_default());
                continue;
            }
            (CliKind::GeminiCli, Some("tool_use")) => {
                answer.clear();
                continue;
            }
            (CliKind::GeminiCli, _) => continue,
            // It is not known whether the program sends pieces or whole messages, so nothing is left out.
            (CliKind::Other, _) => {
                answer.push_str(&text);
                continue;
            }
        };
        if !message.trim().is_empty() {
            answer = message;
        }
    }
    if answer.trim().is_empty() {
        return Err(no_answer(match kind {
            CliKind::Other => {
                "the form of the JSON output of this program is not known; set its output format to raw text"
            }
            _ => "its JSON output has no message",
        }));
    }
    Ok(answer)
}

/// Parse a complete stdout line and emit one `FR-EVT-AGENT-*` event per parsed
/// activity, advancing `ordered_index`. Best-effort; the parser never panics and
/// never drops a line (a malformed line yields an `Other` activity).
#[allow(clippy::too_many_arguments)]
async fn emit_agent_line(
    recorder: &Option<Arc<dyn FlightRecorder>>,
    cli_kind: CliKind,
    model_id: ModelId,
    request_id: Uuid,
    instance_id: Option<&str>,
    redactor: &dyn SecretRedactor,
    ordered_index: &mut u64,
    line: &str,
) {
    if recorder.is_none() {
        return;
    }
    for activity in parse_agent_line(cli_kind, line) {
        let event = agent_activity_event(
            model_id,
            request_id,
            *ordered_index,
            instance_id,
            CLI_BRIDGE_ADAPTER,
            &activity,
            redactor,
        );
        *ordered_index = ordered_index.saturating_add(1);
        emit_agent(recorder, event).await;
    }
}

/// Async stream state carried through `stream::unfold` so the CLI bridge can
/// emit the lane-normalised `FR-EVT-LLM-INFER-{START,TOKEN,END}` events on the
/// ASYNC side of the channel (where `record_event().await` is legal) while the
/// blocking spawn thread only ever produces tokens. START is emitted lazily on
/// the first poll, TOKEN is emitted on the sampled indices
/// (`should_emit_token_event`), and END is emitted exactly once when the
/// producer channel closes — so START/END are always paired even for an empty
/// or immediately-failing generation.
struct InferEmitStreamState {
    rx: tokio::sync::mpsc::UnboundedReceiver<Result<GeneratedToken, ModelRuntimeError>>,
    recorder: Option<Arc<dyn FlightRecorder>>,
    infer_emitter: InferEventEmitter,
    model_id: ModelId,
    request_id: Uuid,
    start: Instant,
    prompt_tokens: u64,
    started: bool,
    generated: u32,
    finish: FinishReason,
    ended: bool,
    /// Per-generation cancellation owned by the returned stream. Dropping an
    /// unpolled or silent stream cancels the blocking CLI invocation instead of
    /// leaving it alive until its configured timeout.
    stream_cancel: CancellationToken,
    /// Structured agent-activity capture (JSON-stream modes only). When
    /// `agent_capture` is `Some`, each streamed token's text is fed through the
    /// line buffer and complete lines are parsed into `FR-EVT-AGENT-*` events.
    /// `None` in `RawText` mode => zero structured behaviour, unchanged output.
    agent_capture: Option<AgentCaptureState>,
}

impl Drop for InferEmitStreamState {
    fn drop(&mut self) {
        if !self.ended {
            self.stream_cancel.cancel();
            let _ = self.claim_terminal_emit(FinishReason::Cancelled);
        }
    }
}

impl InferEmitStreamState {
    fn claim_terminal_emit(
        &mut self,
        finish: FinishReason,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        if !self.started || self.ended {
            return None;
        }
        self.ended = true;
        let total = self.start.elapsed().as_millis() as u64;
        self.infer_emitter.emit(infer_end_event(
            self.model_id,
            self.request_id,
            self.prompt_tokens,
            self.generated,
            total,
            0,
            total,
            finish,
            CLI_BRIDGE_ADAPTER,
        ))
    }
}

/// Per-request structured agent-activity capture state, carried on the async
/// side of the stream so parsing/emit happens where `record_event().await` is
/// legal. Only present in JSON-stream output modes.
struct AgentCaptureState {
    cli_kind: CliKind,
    instance_id: Option<String>,
    redactor: Arc<dyn SecretRedactor>,
    line_buf: AgentActivityLineBuffer,
    ordered_index: u64,
}

/// Adapter name surfaced through [`ModelRuntime::adapter_name`] and used as the
/// `adapter` field on `CapabilityNotSupported` errors. Matches the CLI bridge
/// label used elsewhere (process ledger, sandbox adapter id).
const CLI_BRIDGE_ADAPTER: &str = "official_cli_bridge";

/// Incremental UTF-8 decoder for raw stdout chunks read off the CLI subprocess
/// pipe. The pipe is read in fixed-size byte blocks, so a multibyte UTF-8
/// codepoint can split across two chunks. Per-chunk `from_utf8_lossy` would
/// corrupt such a boundary (emit replacement chars mid-codepoint), so the
/// decoder carries the trailing incomplete-sequence bytes forward to the next
/// `push` and decodes them once the rest arrives. Each returned `String` is
/// guaranteed valid UTF-8 (the contract for `GeneratedToken::text`).
struct Utf8ChunkDecoder {
    pending: Vec<u8>,
}

impl Utf8ChunkDecoder {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    /// Append `bytes`, decode the longest valid UTF-8 prefix, and return it.
    /// Any trailing bytes that form an INCOMPLETE (but potentially valid)
    /// multibyte sequence are retained for the next call; genuinely invalid
    /// bytes are emitted lossily (replacement char) and consumed so the decoder
    /// makes forward progress.
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        match std::str::from_utf8(&self.pending) {
            Ok(s) => {
                let out = s.to_string();
                self.pending.clear();
                out
            }
            Err(e) => {
                let valid = e.valid_up_to();
                // SAFETY-equivalent: `valid_up_to` is a guaranteed char boundary.
                let good = String::from_utf8_lossy(&self.pending[..valid]).into_owned();
                match e.error_len() {
                    // `None` => the bytes after `valid` are an INCOMPLETE trailing
                    // sequence that may complete on the next chunk: carry them.
                    None => {
                        let remainder = self.pending.split_off(valid);
                        self.pending = remainder;
                        good
                    }
                    // `Some(n)` => genuinely invalid bytes at `valid`: emit the
                    // valid prefix plus a lossy decode of the invalid run, then
                    // keep only what follows so the decoder never stalls.
                    Some(n) => {
                        let bad_end = valid + n;
                        let bad =
                            String::from_utf8_lossy(&self.pending[valid..bad_end]).into_owned();
                        let remainder = self.pending.split_off(bad_end);
                        self.pending = remainder;
                        format!("{good}{bad}")
                    }
                }
            }
        }
    }

    /// Flush any retained trailing bytes at end-of-stream. A genuinely truncated
    /// tail is decoded lossily (non-fatal). Returns an empty string when nothing
    /// is pending.
    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

/// First-class swarm cloud `ModelRuntime` backed by the official CLI bridge.
/// Reuses [`OfficialCliBridgeRuntime`] for registration + validation +
/// handle lookup, and a shared [`CliSubprocessSpawner`] as the live byte source.
pub struct CliBridgeModelRuntime {
    /// Reused CLI bridge runtime: owns `register_bridge` / `handle_for` /
    /// `unregister` and the model-id → config map.
    inner: OfficialCliBridgeRuntime,
    /// The live byte source. Shared (`Arc`) so the OS thread in `generate()`
    /// can own a clone for the blocking spawn.
    spawner: Arc<dyn CliSubprocessSpawner>,
    /// The operator CLI config registered on every `load()` (exe path, args
    /// template, env, timeout). One runtime serves one configured CLI.
    config_template: CliBridgeConfig,
    model_allowlist: CliModelAllowlist,
    /// Governance and correlation captured at the production spawn boundary.
    /// Generation clones this template and adds only request-scoped identifiers;
    /// it never invents an owner, role, work packet, or parent session.
    invocation_context: Option<CliInvocationContext>,
    /// Runtime-wide cancellation flag, set by `cancel()`; mirrors the BYOK
    /// `runtime_cancel`. Polled by `generate()`'s cancel hook so a runtime-level
    /// cancel kills in-flight CLI subprocesses.
    runtime_cancel: CancellationToken,
    /// Declared capabilities: all-false (the CLI bridge is a usability lane).
    declared_capabilities: ModelCapabilities,
    /// Optional cloud-lane observability. When present, `generate()` emits
    /// `FR-EVT-LLM-INFER-{START,TOKEN,END}` through the FlightRecorder for
    /// HBR-INT-005 lane normalisation, mirroring the BYOK siblings
    /// ([`super::AnthropicByokRuntime::with_lane_observability`]). Emission is
    /// best-effort and never affects generation.
    lane_obs: Option<Arc<CloudLaneObservability>>,
    /// Optional swarm composite `instance_id` (`<model_id>#<instance>`) used as
    /// the session correlation tag stamped onto the `FR-EVT-AGENT-*` events
    /// (`session_span_id` + `payload.instance_id`) so the session-transcript raw
    /// seam scopes them. On the production swarm path the factory threads this
    /// (see `CliBridgeCloudRuntimeBuilder::build_loaded`). `None` => agent events
    /// still emit (model_id only) and are durably recorded, but are NOT
    /// transcript-retrievable (there is no bare-model_id seam in the transcript
    /// fetch). Never dropped, but invisible to the per-session timeline. Set via
    /// [`Self::with_session_correlation`].
    session_instance_id: Option<String>,
    /// Redactor applied to structured agent-activity surfaces (tool input,
    /// thinking/text/raw bodies) at emit time, so the structured surface is no
    /// leakier than the raw terminal capture. Defaults to [`PatternRedactor`]
    /// (the same default the capture lane uses).
    redactor: Arc<dyn SecretRedactor>,
    /// Whether JSON-stream output should also be converted into structured
    /// `FR-EVT-AGENT-*` events by this runtime. Defaults to true for direct
    /// CLI-lane usage. Operator Chat disables this because it already replays
    /// the same stdout into canonical lane messages and emits its own
    /// `FR-EVT-AGENT-*` evidence there; infer telemetry remains separately
    /// controlled by `lane_obs`.
    emit_agent_activity_events: bool,
}

impl std::fmt::Debug for CliBridgeModelRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliBridgeModelRuntime")
            .field("inner", &self.inner)
            .field("spawner", &"<Arc<dyn CliSubprocessSpawner>>")
            .field("config_template", &self.config_template)
            .finish()
    }
}

impl CliBridgeModelRuntime {
    /// Construct a CLI-bridge swarm runtime from a live byte-source spawner
    /// (`LiveCliSpawner` in production, a mock in tests) and the operator CLI
    /// config that every `load()` registers.
    pub fn new(spawner: Arc<dyn CliSubprocessSpawner>, config: AllowlistedCliBridgeConfig) -> Self {
        let (config_template, model_allowlist) = config.into_parts();
        Self {
            inner: OfficialCliBridgeRuntime::new(spawner.clone()),
            spawner,
            config_template,
            model_allowlist,
            invocation_context: None,
            runtime_cancel: CancellationToken::new(),
            declared_capabilities: OfficialCliBridgeRuntime::cli_bridge_capabilities(),
            lane_obs: None,
            session_instance_id: None,
            redactor: Arc::new(PatternRedactor),
            emit_agent_activity_events: true,
        }
    }

    /// Attach the authoritative invocation context composed from the swarm
    /// [`SpawnRequest`](crate::swarm_orchestration::SpawnRequest). A runtime
    /// without this context fails generation closed before spawning a child.
    pub fn with_invocation_context(mut self, context: CliInvocationContext) -> Self {
        self.session_instance_id = context.session_id.clone();
        self.invocation_context = Some(context);
        self
    }

    /// Thread a [`CloudLaneObservability`] bundle so `generate()` emits
    /// `FR-EVT-LLM-INFER-{START,TOKEN,END}` through the FlightRecorder
    /// (HBR-INT-005 lane normalisation), mirroring
    /// [`super::AnthropicByokRuntime::with_lane_observability`]. Best-effort: a
    /// recorder error is logged and ignored; generation is unaffected.
    pub fn with_lane_observability(mut self, lane_obs: Arc<CloudLaneObservability>) -> Self {
        self.lane_obs = Some(lane_obs);
        self
    }

    /// Thread the swarm composite `instance_id` (`<model_id>#<instance>`) used as
    /// the session correlation tag on the structured `FR-EVT-AGENT-*` events, so
    /// the session-transcript raw seam scopes agent-activity rows to the session.
    /// Set at lane-bind / spawn-capture time where the composite is known (the
    /// production factory threads it in `build_loaded`). When absent, agent
    /// events still emit (carrying `model_id`) and are durably recorded, but they
    /// are NOT transcript-retrievable — the transcript fetch has no bare-model_id
    /// seam, only the composite session-id seams. Never dropped, but invisible to
    /// the per-session timeline until correlation is threaded.
    pub fn with_session_correlation(mut self, instance_id: impl Into<String>) -> Self {
        let instance_id = instance_id.into();
        self.session_instance_id = Some(instance_id.clone());
        if let Some(context) = self.invocation_context.as_mut() {
            context.session_id = Some(instance_id);
        }
        self
    }

    /// Override the structured agent-activity redactor (defaults to
    /// [`PatternRedactor`], the same default the terminal capture lane uses).
    pub fn with_redactor(mut self, redactor: Arc<dyn SecretRedactor>) -> Self {
        self.redactor = redactor;
        self
    }

    /// Suppress runtime-level structured `FR-EVT-AGENT-*` emission while
    /// leaving raw token streaming and `FR-EVT-LLM-INFER-*` observability
    /// unchanged. Used by replay-captured lanes such as Operator Chat to avoid
    /// duplicate agent evidence for the same official-CLI JSONL stream.
    pub fn without_agent_activity_events(mut self) -> Self {
        self.emit_agent_activity_events = false;
        self
    }

    /// The CLI model name (allowlisted by the operator's config + spec) is
    /// carried on `LoadSpec::engine_origin`, mirroring how the BYOK adapters
    /// carry the cloud model name. Looks up the registered handle to resolve
    /// the per-request model name for the spawn.
    fn streaming_generate(&self, req: GenerateRequest) -> TokenStream {
        // Resolve the registered handle first; a missing model fails as a single
        // error item rather than an empty stream (mirror BYOK `messages_stream`).
        let handle = match self.inner.handle_for(req.id) {
            Ok(handle) => handle,
            Err(err) => {
                return single_error_stream(ModelRuntimeError::GenerateError(format!(
                    "official CLI bridge generate: {err}"
                )));
            }
        };

        let (tx, rx) =
            tokio::sync::mpsc::unbounded_channel::<Result<GeneratedToken, ModelRuntimeError>>();

        // Observability is read on the ASYNC side (the unfold below) where
        // `record_event().await` is legal; the blocking spawn thread only ever
        // produces tokens. A coarse prompt-token proxy (whitespace word count)
        // is used because the CLI does not expose tokenisation — it is for the
        // observability payload only, never billing/control.
        let recorder = self.lane_obs.as_ref().map(|o| o.flight_recorder.clone());
        let request_id = new_llm_infer_request_id();
        let prompt_tokens = req.prompt.text.split_whitespace().count() as u64;
        let infer_start = Instant::now();
        let infer_model_id = req.id;

        let spawner = Arc::clone(&self.spawner);
        let config = self.config_template.clone();
        let model_name = handle.model_name.clone();
        let prompt = req.prompt.text.clone();
        let req_cancel = req.cancel.clone();
        let runtime_cancel = self.runtime_cancel.clone();
        let stream_cancel = CancellationToken::new();
        let worker_stream_cancel = stream_cancel.clone();
        let request_correlation = request_id.to_string();
        let mut invocation = match self.invocation_context.clone() {
            Some(context) => context,
            None => {
                return single_error_stream(ModelRuntimeError::GenerateError(
                    "official CLI bridge generate: missing authoritative invocation context"
                        .to_string(),
                ));
            }
        };
        invocation.registered_model_id = Some(req.id);
        invocation.model_identity = model_name.clone();
        let session_id = invocation.session_id.clone();
        if invocation.trace_id.is_none() {
            invocation.trace_id = Some(
                invocation
                    .parent_session_id
                    .clone()
                    .or_else(|| session_id.clone())
                    .unwrap_or_else(|| request_correlation.clone()),
            );
        }
        invocation.span_id = Some(request_correlation.clone());
        invocation.cancellation_id = Some(format!("cli-cancel-{request_correlation}"));
        invocation.reclaim_key = Some(format!("cli-reclaim-{request_correlation}"));

        // The blocking, poll-based spawn must NOT run on a tokio worker thread.
        // A separate owned decoder worker consumes a bounded chunk queue; the
        // subprocess timeout/cancel loop never executes decoding or callbacks.
        std::thread::spawn(move || {
            let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
            let token_tx = tx.clone();
            let decoder_worker = std::thread::spawn(move || {
                let mut token_index: u32 = 0;
                let mut decoder = Utf8ChunkDecoder::new();
                let mut send_failed = false;
                while let Some(bytes) = chunk_rx.blocking_recv() {
                    let text = decoder.push(&bytes);
                    if !text.is_empty() {
                        token_index = token_index.saturating_add(1);
                        if token_tx
                            .send(Ok(GeneratedToken {
                                token_id: token_index,
                                text,
                                logprob: None,
                                finish_reason: None,
                            }))
                            .is_err()
                        {
                            send_failed = true;
                            break;
                        }
                    }
                }
                let tail = decoder.finish();
                if !send_failed && !tail.is_empty() {
                    token_index = token_index.saturating_add(1);
                    send_failed = token_tx
                        .send(Ok(GeneratedToken {
                            token_id: token_index,
                            text: tail,
                            logprob: None,
                            finish_reason: None,
                        }))
                        .is_err();
                }
                send_failed
            });

            let cancellation =
                CliCancellationContext::new(vec![req_cancel, runtime_cancel, worker_stream_cancel]);
            let result = spawner.spawn_streaming_cancellable(
                &config,
                &invocation,
                &model_name,
                &prompt,
                &chunk_tx,
                &cancellation,
            );
            drop(chunk_tx);
            let send_failed = decoder_worker.join().unwrap_or(true);

            if !send_failed {
                match result {
                    Ok(receipt) => {
                        let finish = if receipt.cancelled {
                            FinishReason::Cancelled
                        } else {
                            FinishReason::Stop
                        };
                        let _ = tx.send(Ok(terminal_token(finish)));
                    }
                    Err(err) => {
                        let _ = tx.send(Err(ModelRuntimeError::GenerateError(format!(
                            "official CLI bridge generate failed: {err}"
                        ))));
                    }
                }
            }
            // `tx` drops here -> the receiver stream ends.
        });

        // Structured agent-activity capture is built ONLY in a JSON-stream output
        // mode. In RawText mode the line buffer is never constructed and there is
        // zero behaviour change (the raw GeneratedToken text streams as before).
        let agent_capture = if self.emit_agent_activity_events
            && is_json_stream_mode(self.config_template.output_format)
        {
            Some(AgentCaptureState {
                cli_kind: self.config_template.cli_kind,
                instance_id: self.session_instance_id.clone(),
                redactor: self.redactor.clone(),
                line_buf: AgentActivityLineBuffer::new(),
                ordered_index: 0,
            })
        } else {
            None
        };

        let state = InferEmitStreamState {
            rx,
            infer_emitter: InferEventEmitter::new(recorder.clone()),
            recorder,
            model_id: infer_model_id,
            request_id,
            start: infer_start,
            prompt_tokens,
            started: false,
            generated: 0,
            finish: FinishReason::Stop,
            ended: false,
            stream_cancel,
            agent_capture,
        };

        Box::pin(stream::unfold(state, |mut st| async move {
            // START: emitted lazily on the first poll, before the first token,
            // so START/END are paired even for an empty/immediately-failing run.
            if !st.started {
                st.started = true;
                st.infer_emitter
                    .emit_and_wait(infer_start_event(
                        st.model_id,
                        st.request_id,
                        st.prompt_tokens,
                        "",
                        CLI_BRIDGE_ADAPTER,
                    ))
                    .await;
            }
            match st.rx.recv().await {
                Some(item) => {
                    match &item {
                        Ok(token) => {
                            if let Some(reason) = token.finish_reason {
                                // The terminal token carries the real outcome.
                                st.finish = reason;
                            } else if !token.text.is_empty() {
                                st.generated = st.generated.saturating_add(1);
                                // TOKEN: sampled (matches the BYOK siblings) so a
                                // long generation does not flood the recorder.
                                if should_emit_token_event(st.generated) {
                                    let latency = st.start.elapsed().as_millis() as u64;
                                    st.infer_emitter
                                        .emit_and_wait(infer_token_event(
                                            st.model_id,
                                            st.request_id,
                                            st.generated,
                                            token.token_id,
                                            &token.text,
                                            latency,
                                            CLI_BRIDGE_ADAPTER,
                                        ))
                                        .await;
                                }
                                // STRUCTURED: in a JSON-stream mode, feed the raw
                                // token text through the line buffer and emit an
                                // `FR-EVT-AGENT-*` event per parsed activity on
                                // each COMPLETE line. Best-effort; never affects
                                // the raw token (which has already streamed). The
                                // raw `item` is returned unchanged below.
                                let InferEmitStreamState {
                                    recorder,
                                    model_id,
                                    request_id,
                                    agent_capture,
                                    ..
                                } = &mut st;
                                if let Some(cap) = agent_capture.as_mut() {
                                    let lines = cap.line_buf.push(&token.text);
                                    for line in lines {
                                        emit_agent_line(
                                            recorder,
                                            cap.cli_kind,
                                            *model_id,
                                            *request_id,
                                            cap.instance_id.as_deref(),
                                            cap.redactor.as_ref(),
                                            &mut cap.ordered_index,
                                            &line,
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            // An honest error item ends the run as Error.
                            st.finish = FinishReason::Error;
                        }
                    }
                    Some((item, st))
                }
                None => {
                    // Producer channel closed -> flush the final partial agent
                    // line (a JSONL stream may not end with '\n'), then emit END
                    // exactly once.
                    {
                        let InferEmitStreamState {
                            recorder,
                            model_id,
                            request_id,
                            agent_capture,
                            ..
                        } = &mut st;
                        if let Some(cap) = agent_capture.as_mut() {
                            if let Some(line) = cap.line_buf.flush() {
                                emit_agent_line(
                                    recorder,
                                    cap.cli_kind,
                                    *model_id,
                                    *request_id,
                                    cap.instance_id.as_deref(),
                                    cap.redactor.as_ref(),
                                    &mut cap.ordered_index,
                                    &line,
                                )
                                .await;
                            }
                        }
                    }
                    let finish = st.finish;
                    if let Some(received) = st.claim_terminal_emit(finish) {
                        let _ = received.await;
                    }
                    None
                }
            }
        }))
    }
}

/// One-shot stream that yields a single error item (preflight failure surfaced
/// inside the [`TokenStream`] contract). Mirrors the BYOK sibling helper.
fn single_error_stream(err: ModelRuntimeError) -> TokenStream {
    Box::pin(stream::iter([Err(err)]))
}

/// Terminal token carrying only a finish reason (mirrors the BYOK sibling).
fn terminal_token(reason: FinishReason) -> GeneratedToken {
    GeneratedToken {
        token_id: 0,
        text: String::new(),
        logprob: None,
        finish_reason: Some(reason),
    }
}

#[async_trait]
impl ModelRuntime for CliBridgeModelRuntime {
    fn adapter_name(&self) -> &'static str {
        CLI_BRIDGE_ADAPTER
    }

    async fn load(&mut self, spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> {
        if spec.provider != ProviderKind::OfficialCli {
            return Err(ModelRuntimeError::LoadError(format!(
                "CliBridgeModelRuntime requires provider=OfficialCli (got {:?})",
                spec.provider
            )));
        }
        let model_name = spec.engine_origin.as_deref().ok_or_else(|| {
            ModelRuntimeError::LoadError(
                "CliBridgeModelRuntime.load requires LoadSpec::engine_origin = the allowlisted \
                 CLI model name"
                    .to_string(),
            )
        })?;
        self.model_allowlist.validate(model_name)?;
        let now_utc = chrono::Utc::now().to_rfc3339();
        // register_bridge validates exe-exists / {prompt}-placeholder / timeout
        // and mints the runtime-keyed ModelId v7 — the existing tested path.
        let handle = self
            .inner
            .register_bridge(self.config_template.clone(), model_name, &now_utc)
            .map_err(|err| ModelRuntimeError::LoadError(format!("{err}")))?;
        Ok(handle.model_id)
    }

    async fn unload(&mut self, id: ModelId) -> Result<(), ModelRuntimeError> {
        self.inner
            .unregister(id)
            .map(|_| ())
            .map_err(|err| ModelRuntimeError::UnloadError(format!("{err}")))
    }

    fn generate(&self, req: GenerateRequest) -> TokenStream {
        self.streaming_generate(req)
    }

    fn answer_from_output(&self, output: String) -> Result<String, ModelRuntimeError> {
        cli_answer(
            self.config_template.cli_kind,
            self.config_template.output_format,
            output,
        )
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "score (CLI bridge transports text only; no per-token logprobs)"
                .to_string(),
            adapter: CLI_BRIDGE_ADAPTER.to_string(),
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "embed (CLI bridge has no embeddings surface)".to_string(),
            adapter: CLI_BRIDGE_ADAPTER.to_string(),
        })
    }

    fn capabilities(&self, id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        // Validate the model is registered, then return the all-false declared
        // capabilities (mirror the BYOK sibling's handle-gate).
        let _ = self
            .inner
            .handle_for(id)
            .map_err(|err| ModelRuntimeError::LoadError(format!("{err}")))?;
        Ok(&self.declared_capabilities)
    }

    fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "kv_cache (CLI bridge has no local KV cache to expose)".to_string(),
            adapter: CLI_BRIDGE_ADAPTER.to_string(),
        })
    }

    fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "lora_stack (CLI bridge has no local weights to mount LoRAs onto)"
                .to_string(),
            adapter: CLI_BRIDGE_ADAPTER.to_string(),
        })
    }

    fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "steering_hooks (CLI bridge has no residual stream to hook)".to_string(),
            adapter: CLI_BRIDGE_ADAPTER.to_string(),
        })
    }

    fn cancel(&self, token: CancellationToken) {
        token.cancel();
        self.runtime_cancel.cancel();
    }
}
