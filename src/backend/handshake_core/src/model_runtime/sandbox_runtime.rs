//! WP-KERNEL-004 Wave 1: [`SandboxModelRuntime`] — a swarm `ModelRuntime` that
//! drives a REAL local model (a llama.cpp runner + a GGUF) INSIDE a Tier-3
//! Cloud Hypervisor microVM through the injected [`SandboxAdapter`] seam.
//!
//! # Design: ephemeral-exec-per-`generate`
//!
//! `generate()` does ONE `adapter.exec()` that boots a fresh CH microVM, runs
//! the llama runner one-shot on the prompt, captures the framed serial
//! completion, and chunks it into [`GeneratedToken`]s. This is forced, not
//! preferred:
//!
//! - The persistent-VM adapter now has a generic serial-socket command channel,
//!   but this model runtime still does not claim warm model inference: keeping a
//!   GGUF loaded across calls requires a resident model-serving guest agent/image,
//!   not just generic shell command exec.
//! - The ephemeral `exec` path is real and complete: it bakes the declared
//!   binds into a per-exec initramfs, base64-encodes argv onto the kernel
//!   cmdline, boots CH, parses the `---HSK-BEGIN .. ---HSK-END rc=N---` framing,
//!   and returns `ExecResult{ exit_code, stdout, stderr: <empty by design>,
//!   duration_ms }`.
//!
//! HONESTY BOUNDARY (stated in code + reports): the model RELOADS every
//! `generate()` (cold start per call), and the per-token stream is post-hoc
//! chunking of a captured completion, NOT live per-token decode. A persistent
//! in-VM model daemon with real per-token streaming is a FLAGGED FOLLOW-ON,
//! blocked on the model-serving guest image/agent gap.
//!
//! The live end-to-end (a model actually inferring inside a CH microVM) requires
//! the operator KVM/WSL/Cloud-Hypervisor desktop environment and CANNOT run in
//! the headless agent/CI. The plumbing is built for real and unit-tested against
//! a FAKE [`SandboxAdapter`] (injected); the live CH end-to-end is an
//! `#[ignore]`-d operator-desktop test (see `tests`). The live path is NEVER
//! faked as passing.
//!
//! # Bridge shape
//!
//! `generate()` mirrors `model_runtime/cloud/cli_bridge_runtime.rs` exactly: a
//! dedicated OS thread owns the `Arc<dyn SandboxAdapter>` + the built `Command`
//! and `block_on(adapter.exec(..))` (the blocking boot must not occupy a tokio
//! worker), sending each decoded chunk onto a `tokio::sync::mpsc` channel; the
//! async side drains the channel through `stream::unfold` and appends the single
//! terminal token. Exec failure / non-zero exit surface as an HONEST stream
//! error item — never a silently empty stream.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream;

use crate::sandbox::cloud_hypervisor::adapter::is_exec_killed;
use crate::sandbox::{
    AdapterId, BindMode, BindSpec, Command, ImageRef, NetPolicy, ProcessHandle, ProcessSpec,
    ResourceLimits, SandboxAdapter, Signal, TrustClass,
};

use super::{
    error::ModelRuntimeError, CancellationToken, Embedding, FinishReason, GenerateRequest,
    GeneratedToken, KvCacheHandle, LoadSpec, LoraStackHandle, ModelCapabilities, ModelId,
    ModelRuntime, Score, SteeringHookHandle, TokenStream,
};

/// Adapter name surfaced through [`ModelRuntime::adapter_name`] and used as the
/// `adapter` field on `CapabilityNotSupported` errors.
pub const SANDBOX_RUNTIME_ADAPTER: &str = "sandbox_model_runtime";

/// Guest mount point for the directory containing the GGUF. The runner reads the
/// model at `<GGUF_GUEST_ROOT>/<filename>`. Must match the bind root (asserted
/// in the unit test) so a guest-path mismatch (research risk #4) cannot ship.
pub const GGUF_GUEST_ROOT: &str = "/models";
/// Guest mount point for a host-provided llama.cpp runner. Tier-3 product
/// routing uses this instead of assuming the guest image happens to contain a
/// `llama-cli` binary on PATH.
pub const SANDBOX_RUNNER_GUEST_ROOT: &str = "/runtime";

/// Configuration for one boxed local model: the host GGUF, the dir bound
/// read-only into the guest, the runner's guest path, and the sizing/trust
/// inputs that flow onto the [`ProcessSpec`]/[`Command`].
#[derive(Clone, Debug)]
pub struct SandboxModelConfig {
    /// Host path to the `.gguf` weights file (validated to exist at `load`).
    pub gguf_host_path: PathBuf,
    /// Host directory bound ReadOnly under [`GGUF_GUEST_ROOT`]. The GGUF must
    /// live under this dir; the guest sees it at
    /// `<GGUF_GUEST_ROOT>/<gguf filename>`.
    pub gguf_root_bind: PathBuf,
    /// Guest path / PATH name of the llama runner (e.g. `"llama-cli"` if on the
    /// guest rootfs PATH, or an absolute `/usr/bin/llama-cli`).
    pub runner_guest_path: String,
    /// Optional host path to the runner binary. When set, `load()` validates the
    /// file and binds its parent directory ReadOnly at
    /// [`SANDBOX_RUNNER_GUEST_ROOT`], while `runner_guest_path` points at the
    /// mounted binary.
    pub runner_host_path: Option<PathBuf>,
    /// Trust class for the boxed workload. Defaults to the conservative
    /// [`TrustClass::UntrustedAgent`], whose `min_isolation_tier()` is
    /// `Tier3Microvm`, so registry selection enforces the microVM minimum.
    pub trust_class: TrustClass,
    /// Optional guest memory cap (research risk #2: a 3B-Q4 model is ~2-4 GB).
    pub memory_bytes: Option<u64>,
    /// Optional per-exec timeout; falls back to the adapter's configured default.
    pub timeout_ms: Option<u64>,
}

impl SandboxModelConfig {
    /// Construct a config with the conservative `UntrustedAgent` trust class
    /// (forces the Tier-3 microVM minimum at selection time).
    pub fn new(
        gguf_host_path: impl Into<PathBuf>,
        gguf_root_bind: impl Into<PathBuf>,
        runner_guest_path: impl Into<String>,
    ) -> Self {
        Self {
            gguf_host_path: gguf_host_path.into(),
            gguf_root_bind: gguf_root_bind.into(),
            runner_guest_path: runner_guest_path.into(),
            runner_host_path: None,
            trust_class: TrustClass::UntrustedAgent,
            memory_bytes: None,
            timeout_ms: None,
        }
    }

    pub fn with_runner_host_path(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if let Some(file_name) = path.file_name() {
            self.runner_guest_path = format!(
                "{}/{}",
                SANDBOX_RUNNER_GUEST_ROOT.trim_end_matches('/'),
                file_name.to_string_lossy()
            );
        }
        self.runner_host_path = Some(path);
        self
    }

    pub fn with_memory_bytes(mut self, bytes: u64) -> Self {
        self.memory_bytes = Some(bytes);
        self
    }

    pub fn with_timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    pub fn with_trust_class(mut self, trust_class: TrustClass) -> Self {
        self.trust_class = trust_class;
        self
    }

    /// The GGUF filename (last path component) the guest sees under
    /// [`GGUF_GUEST_ROOT`]. Used both to build the guest `--model` path and to
    /// assert the bind/guest-path agreement.
    pub fn gguf_filename(&self) -> String {
        self.gguf_host_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Absolute guest path the runner reads the model from.
    pub fn guest_gguf_path(&self) -> String {
        format!(
            "{}/{}",
            GGUF_GUEST_ROOT.trim_end_matches('/'),
            self.gguf_filename()
        )
    }

    fn runner_bind_spec(&self) -> Option<Result<BindSpec, ModelRuntimeError>> {
        self.runner_host_path.as_ref().map(|runner| {
            let file_name = runner.file_name().ok_or_else(|| {
                ModelRuntimeError::LoadError(format!(
                    "sandbox runner path has no file name: {}",
                    runner.display()
                ))
            })?;
            let expected_guest_path = format!(
                "{}/{}",
                SANDBOX_RUNNER_GUEST_ROOT.trim_end_matches('/'),
                file_name.to_string_lossy()
            );
            if self.runner_guest_path != expected_guest_path {
                return Err(ModelRuntimeError::LoadError(format!(
                    "sandbox runner guest path {} must match host runner file name at {}",
                    self.runner_guest_path, expected_guest_path
                )));
            }
            let runner_parent = runner.parent().ok_or_else(|| {
                ModelRuntimeError::LoadError(format!(
                    "sandbox runner path has no parent directory to bind: {}",
                    runner.display()
                ))
            })?;
            Ok(BindSpec {
                host_path: runner_parent.to_path_buf(),
                guest_path: PathBuf::from(SANDBOX_RUNNER_GUEST_ROOT),
                mode: BindMode::ReadOnly,
            })
        })
    }
}

/// Fallible builder for the inference [`ProcessSpec`] for a boxed local model.
/// Lifts the builder SHAPE from
/// `model_runtime/sandbox_binding.rs::process_spec_from_model_spec` but carries
/// the runner argv on the per-exec [`Command`] (the ephemeral CH path takes argv
/// from the command, not `ProcessSpec.cmd`). The GGUF dir is declared as the
/// ReadOnly bind under [`GGUF_GUEST_ROOT`]; `net_policy` is `DenyAll` (CH
/// microVMs boot with no network device); `trust_class` flows from the config so
/// an `UntrustedAgent` workload forces the Tier-3 minimum.
pub fn try_inference_process_spec(
    model_id: ModelId,
    cfg: &SandboxModelConfig,
) -> Result<ProcessSpec, ModelRuntimeError> {
    let mut binds = vec![BindSpec {
        host_path: cfg.gguf_root_bind.clone(),
        guest_path: PathBuf::from(GGUF_GUEST_ROOT),
        mode: BindMode::ReadOnly,
    }];
    if let Some(runner_bind) = cfg.runner_bind_spec().transpose()? {
        binds.push(runner_bind);
    }
    Ok(ProcessSpec {
        id: AdapterId::new(format!("sandbox-model:{model_id}")),
        image_or_root: ImageRef::new("llama_cpp"),
        // argv is carried on the per-exec Command (ephemeral exec path), not here.
        cmd: vec![],
        env: BTreeMap::new(),
        cwd: None,
        binds,
        net_policy: NetPolicy::DenyAll,
        resource_limits: ResourceLimits {
            memory_bytes: cfg.memory_bytes,
            timeout_ms: cfg.timeout_ms,
            ..Default::default()
        },
        idle_timeout_ms: None,
        required_capabilities: std::collections::BTreeSet::new(),
        trust_class: cfg.trust_class,
        // No `hsk.sandbox.mode=persistent` marker => the proven ephemeral
        // per-exec boot path. Persistent mode is the snapshot/restore seam only.
        metadata: BTreeMap::new(),
    })
}

/// Infallible compatibility wrapper for existing call sites. Production paths
/// should prefer [`try_inference_process_spec`] so malformed runner delivery
/// config returns a typed load/factory error instead of panicking.
pub fn inference_process_spec(model_id: ModelId, cfg: &SandboxModelConfig) -> ProcessSpec {
    try_inference_process_spec(model_id, cfg).expect("invalid sandbox model inference process spec")
}

/// Build the per-exec inference [`Command`]: the runner reads the bound GGUF and
/// runs the prompt one-shot, with stdout = completion only (research risk #5:
/// `--no-display-prompt` + `--log-disable` keep prompt echo / log noise off the
/// captured serial stream; `stderr` is empty by adapter design).
pub fn inference_command(cfg: &SandboxModelConfig, req: &GenerateRequest) -> Command {
    Command {
        argv: vec![
            cfg.runner_guest_path.clone(),
            "--model".to_string(),
            cfg.guest_gguf_path(),
            "-p".to_string(),
            req.prompt.text.clone(),
            "-n".to_string(),
            req.max_tokens.to_string(),
            // one-shot, no interactive REPL
            "-no-cnv".to_string(),
            "--single-turn".to_string(),
            // stdout = completion only
            "--no-display-prompt".to_string(),
            // keep llama.cpp's own logs off the captured stream
            "--log-disable".to_string(),
        ],
        env_overlay: BTreeMap::new(),
        stdin: None,
        timeout_ms: cfg.timeout_ms,
    }
}

/// One-shot stream that yields a single error item (preflight failure surfaced
/// inside the [`TokenStream`] contract). Mirrors the CLI bridge sibling.
fn single_error_stream(err: ModelRuntimeError) -> TokenStream {
    Box::pin(stream::iter([Err(err)]))
}

/// Terminal token carrying only a finish reason (mirrors the CLI bridge sibling).
fn terminal_token(reason: FinishReason) -> GeneratedToken {
    GeneratedToken {
        token_id: 0,
        text: String::new(),
        logprob: None,
        finish_reason: Some(reason),
    }
}

/// Chunk size (bytes of completion) per emitted [`GeneratedToken`]. The captured
/// serial completion is post-hoc chunked into pseudo-tokens (HONEST: not real
/// per-token decode). A modest size keeps the swarm capture seam's terminal
/// panel responsive without flooding it.
const COMPLETION_CHUNK_BYTES: usize = 24;

/// Split a UTF-8 completion into `COMPLETION_CHUNK_BYTES`-ish pieces on CHAR
/// boundaries (never mid-codepoint, so each `GeneratedToken::text` is valid
/// UTF-8 — the trait contract).
fn chunk_completion(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if current.len() + ch.len_utf8() > COMPLETION_CHUNK_BYTES && !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Async stream state carried through `stream::unfold`. The blocking exec thread
/// produces tokens onto the channel; the async side drains them and appends the
/// terminal token exactly once when the producer closes.
struct StreamState {
    rx: tokio::sync::mpsc::UnboundedReceiver<Result<GeneratedToken, ModelRuntimeError>>,
}

/// First-class swarm `ModelRuntime` that proxies `generate()` into a Tier-3
/// Cloud Hypervisor microVM via the injected [`SandboxAdapter`].
pub struct SandboxModelRuntime {
    /// Injected sandbox adapter (the real `CloudHypervisorAdapter` in
    /// production, a fake in tests). Shared so the OS thread in `generate()`
    /// can own a clone for the blocking `exec`.
    adapter: Arc<dyn SandboxAdapter>,
    /// Boxed-model config (GGUF host path/root, runner guest path, sizing).
    cfg: SandboxModelConfig,
    /// The ephemeral handle minted at `load()` via `adapter.spawn`, with the
    /// GGUF dir bound via `adapter.fs_bind` so the per-exec initramfs bakes it.
    handle: Option<ProcessHandle>,
    /// The `ModelId` minted at `load()`.
    model_id: ModelId,
    /// All-false declared capabilities (mirror the CLI bridge: a sandbox runner
    /// exposes no local inference techniques through the serial exec channel).
    declared_capabilities: ModelCapabilities,
    /// Runtime-wide cancellation flag, set by `cancel()`; mirrors the CLI
    /// bridge `runtime_cancel`.
    runtime_cancel: CancellationToken,
}

impl std::fmt::Debug for SandboxModelRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxModelRuntime")
            .field("adapter", &"<Arc<dyn SandboxAdapter>>")
            .field("cfg", &self.cfg)
            .field("model_id", &self.model_id)
            .finish()
    }
}

impl SandboxModelRuntime {
    /// Construct an unloaded runtime around an injected adapter + config. Call
    /// [`ModelRuntime::load`] to validate the GGUF, mint the ephemeral handle,
    /// and bind the model dir before `generate()`.
    pub fn new(adapter: Arc<dyn SandboxAdapter>, cfg: SandboxModelConfig) -> Self {
        Self {
            adapter,
            cfg,
            handle: None,
            model_id: ModelId::new_v7(),
            declared_capabilities: ModelCapabilities::default(),
            runtime_cancel: CancellationToken::new(),
        }
    }

    /// The ephemeral sandbox handle minted at `load()`, if loaded. Exposed so
    /// the factory can read `sandbox_internal_id` for the process-ledger START
    /// and so teardown can `kill` it.
    pub fn handle(&self) -> Option<&ProcessHandle> {
        self.handle.as_ref()
    }

    /// The adapter id of the selected sandbox (e.g. `cloud_hypervisor`), read
    /// from the adapter capabilities. Used by the factory for the ledger
    /// `sandbox_adapter_id` field.
    pub fn adapter_id(&self) -> AdapterId {
        self.adapter.capabilities().adapter_id
    }

    pub fn model_id(&self) -> ModelId {
        self.model_id
    }

    /// Shared clone of the injected adapter (so the factory teardown can `kill`
    /// the handle without holding the runtime).
    pub fn adapter(&self) -> Arc<dyn SandboxAdapter> {
        Arc::clone(&self.adapter)
    }

    fn streaming_generate(&self, req: GenerateRequest) -> TokenStream {
        let Some(handle) = self.handle.clone() else {
            return single_error_stream(ModelRuntimeError::GenerateError(
                "sandbox model runtime generate before load: call load() to mint the microVM \
                 handle and bind the GGUF first"
                    .to_string(),
            ));
        };

        let (tx, rx) =
            tokio::sync::mpsc::unbounded_channel::<Result<GeneratedToken, ModelRuntimeError>>();

        let adapter = Arc::clone(&self.adapter);
        let command = inference_command(&self.cfg, &req);
        let req_cancel = req.cancel.clone();
        let runtime_cancel = self.runtime_cancel.clone();

        // The blocking microVM boot must NOT run on a tokio worker thread: run it
        // on a dedicated OS thread that owns the adapter + command and drives the
        // async `exec` to completion on a tiny current-thread runtime, then sends
        // the decoded completion onto the tokio channel (mirror the CLI bridge).
        std::thread::spawn(move || {
            // Pre-exec cancellation: if cancelled before the boot starts, end the
            // stream as Cancelled without booting a VM.
            if req_cancel.is_cancelled() || runtime_cancel.is_cancelled() {
                let _ = tx.send(Ok(terminal_token(FinishReason::Cancelled)));
                return;
            }

            let exec_result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(adapter.exec(&handle, command)),
                Err(err) => {
                    let _ = tx.send(Err(ModelRuntimeError::GenerateError(format!(
                        "sandbox exec runtime build failed: {err}"
                    ))));
                    return;
                }
            };

            match exec_result {
                Ok(result) => {
                    if result.exit_code != 0 {
                        // A cancel kills the VM, so this exit is the asked-for end.
                        if req_cancel.is_cancelled() || runtime_cancel.is_cancelled() {
                            tracing::warn!(
                                sandbox = %handle.id,
                                exit_code = result.exit_code,
                                "a cancelled sandbox exec ended with an exit code"
                            );
                            let _ = tx.send(Ok(terminal_token(FinishReason::Cancelled)));
                            return;
                        }
                        // HONEST error item — non-zero runner exit (e.g. OOM,
                        // research risk #2) is surfaced, NOT a silent empty
                        // stream. stderr is empty by adapter design, so the exit
                        // code carries the signal.
                        let _ = tx.send(Err(ModelRuntimeError::GenerateError(format!(
                            "sandbox runner exited non-zero (exit_code={}); the microVM serial \
                             capture returned {} stdout bytes",
                            result.exit_code,
                            result.stdout.len()
                        ))));
                        return;
                    }
                    let completion = String::from_utf8_lossy(&result.stdout).into_owned();
                    let mut token_index: u32 = 0;
                    for chunk in chunk_completion(&completion) {
                        token_index = token_index.saturating_add(1);
                        if tx
                            .send(Ok(GeneratedToken {
                                token_id: token_index,
                                text: chunk,
                                logprob: None,
                                finish_reason: None,
                            }))
                            .is_err()
                        {
                            // Receiver dropped: caller no longer cares.
                            return;
                        }
                    }
                    // Terminal token reflects late cancellation vs normal stop.
                    let finish = if req_cancel.is_cancelled() || runtime_cancel.is_cancelled() {
                        FinishReason::Cancelled
                    } else {
                        FinishReason::Stop
                    };
                    let _ = tx.send(Ok(terminal_token(finish)));
                }
                Err(err) => {
                    // A cancel kills the VM, so the failed exec is the asked-for end. As an
                    // error it could make a caller send the prompt to another model.
                    if req_cancel.is_cancelled() || runtime_cancel.is_cancelled() {
                        if is_exec_killed(&err) {
                            tracing::info!(sandbox = %handle.id, "a cancel ended a sandbox exec");
                        } else {
                            tracing::warn!(
                                sandbox = %handle.id,
                                error = %err,
                                "a cancelled sandbox exec ended with an error"
                            );
                        }
                        let _ = tx.send(Ok(terminal_token(FinishReason::Cancelled)));
                        return;
                    }
                    // HONEST error item — exec/boot failure is never a silent
                    // empty stream.
                    let _ = tx.send(Err(ModelRuntimeError::GenerateError(format!(
                        "sandbox exec failed: {err}"
                    ))));
                }
            }
            // `tx` drops here -> the receiver stream ends.
        });

        Box::pin(stream::unfold(StreamState { rx }, |mut st| async move {
            match st.rx.recv().await {
                Some(item) => Some((item, st)),
                None => None,
            }
        }))
    }
}

#[async_trait]
impl ModelRuntime for SandboxModelRuntime {
    fn adapter_name(&self) -> &'static str {
        SANDBOX_RUNTIME_ADAPTER
    }

    /// Validate the GGUF exists, `spawn` the ephemeral microVM handle, and bind
    /// the GGUF dir into the guest (so the per-exec initramfs bakes it). No model
    /// weights load here in ephemeral mode — they load per-exec inside the VM
    /// (documented honesty cost).
    async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> {
        if !self.cfg.gguf_host_path.is_file() {
            return Err(ModelRuntimeError::LoadError(format!(
                "sandbox model gguf not found: {}",
                self.cfg.gguf_host_path.display()
            )));
        }
        if !self.cfg.gguf_root_bind.is_dir() {
            return Err(ModelRuntimeError::LoadError(format!(
                "sandbox model gguf_root_bind must be an existing directory: {}",
                self.cfg.gguf_root_bind.display()
            )));
        }
        let runner_bind = if let Some(bind) = self.cfg.runner_bind_spec() {
            let bind = bind?;
            let runner = self.cfg.runner_host_path.as_ref().ok_or_else(|| {
                ModelRuntimeError::LoadError(
                    "sandbox runner bind requested but runner_host_path is missing".to_string(),
                )
            })?;
            if !runner.is_file() {
                return Err(ModelRuntimeError::LoadError(format!(
                    "sandbox runner binary not found: {}",
                    runner.display()
                )));
            }
            if !bind.host_path.is_dir() {
                return Err(ModelRuntimeError::LoadError(format!(
                    "sandbox runner bind root must be an existing directory: {}",
                    bind.host_path.display()
                )));
            }
            Some(bind)
        } else {
            None
        };
        // The GGUF must live under the bound dir so the guest path
        // `<GGUF_GUEST_ROOT>/<file>` actually resolves (research risk #4).
        if self.cfg.gguf_host_path.parent() != Some(self.cfg.gguf_root_bind.as_path()) {
            // Allow nested layouts only when the gguf is under the bind root.
            if !self
                .cfg
                .gguf_host_path
                .starts_with(&self.cfg.gguf_root_bind)
            {
                return Err(ModelRuntimeError::LoadError(format!(
                    "sandbox model gguf {} must live under gguf_root_bind {}",
                    self.cfg.gguf_host_path.display(),
                    self.cfg.gguf_root_bind.display()
                )));
            }
        }

        let spec = try_inference_process_spec(self.model_id, &self.cfg)?;
        let handle =
            self.adapter.spawn(spec).await.map_err(|err| {
                ModelRuntimeError::LoadError(format!("sandbox spawn failed: {err}"))
            })?;
        // Register the GGUF dir bind so the ephemeral per-exec initramfs bakes
        // it (the CH adapter reads binds from handle state, not ProcessSpec.binds).
        self.adapter
            .fs_bind(
                &handle,
                self.cfg.gguf_root_bind.clone(),
                PathBuf::from(GGUF_GUEST_ROOT),
                BindMode::ReadOnly,
            )
            .await
            .map_err(|err| {
                ModelRuntimeError::LoadError(format!("sandbox gguf fs_bind failed: {err}"))
            })?;
        if let Some(bind) = runner_bind {
            self.adapter
                .fs_bind(&handle, bind.host_path, bind.guest_path, bind.mode)
                .await
                .map_err(|err| {
                    ModelRuntimeError::LoadError(format!("sandbox runner fs_bind failed: {err}"))
                })?;
        }

        self.handle = Some(handle);
        Ok(self.model_id)
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        if let Some(handle) = self.handle.take() {
            // Best-effort terminate the ephemeral handle. An error here is not
            // fatal, but it means that a VM may still run: dropping its host
            // command does not end it. A later kill of the handle tries again.
            let _ = self.adapter.kill(&handle, Signal::Term).await;
        }
        Ok(())
    }

    fn generate(&self, req: GenerateRequest) -> TokenStream {
        self.streaming_generate(req)
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "score (sandbox serial exec transports text only; no per-token logprobs)"
                .to_string(),
            adapter: SANDBOX_RUNTIME_ADAPTER.to_string(),
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "embed (sandbox serial exec has no embeddings surface)".to_string(),
            adapter: SANDBOX_RUNTIME_ADAPTER.to_string(),
        })
    }

    fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        Ok(&self.declared_capabilities)
    }

    fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "kv_cache (sandbox serial exec exposes no local KV cache)".to_string(),
            adapter: SANDBOX_RUNTIME_ADAPTER.to_string(),
        })
    }

    fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "lora_stack (sandbox serial exec mounts no LoRAs)".to_string(),
            adapter: SANDBOX_RUNTIME_ADAPTER.to_string(),
        })
    }

    fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        Err(ModelRuntimeError::CapabilityNotSupported {
            capability: "steering_hooks (sandbox serial exec has no residual stream to hook)"
                .to_string(),
            adapter: SANDBOX_RUNTIME_ADAPTER.to_string(),
        })
    }

    fn cancel(&self, token: CancellationToken) {
        token.cancel();
        self.runtime_cancel.cancel();
        // Tear down the in-flight microVM via the adapter so a cancel actually
        // kills the boxed boot; dropping the host command alone does not end the
        // VM. Best-effort, fire-and-forget on a detached task because `cancel`
        // is a sync trait method.
        if let Some(handle) = self.handle.clone() {
            let adapter = Arc::clone(&self.adapter);
            tokio::spawn(async move {
                let _ = adapter.kill(&handle, Signal::Kill).await;
            });
        }
    }
}
