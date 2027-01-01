//! Resident Cloud Hypervisor warm-model guest agent.
//!
//! Research basis, checked 2026-06-02 against ggml-org/llama.cpp
//! `tools/server/README.md`: `llama-server` keeps a GGUF model resident behind
//! an HTTP server, accepts `--host` and `--port`, exposes `GET /health`, and
//! streams native `/completion` responses with `content`, `tokens`, and `stop`.
//! This binary translates that resident server into Handshake's
//! `hsk.warm_agent` JSONL protocol on stdin/stdout. It intentionally does not
//! shell out to `llama-cli` per request.

use std::{
    collections::BTreeMap,
    env,
    net::TcpListener,
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use handshake_core::model_runtime::{
    decode_warm_agent_frame, encode_warm_agent_frame, WarmAgentGenerateRequest,
    WarmAgentGuestFrame, WarmAgentHostFrame, WARM_AGENT_PROTOCOL_ID, WARM_AGENT_PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader, Stdout},
    process::{Child, Command},
    sync::{mpsc, Mutex},
    time,
};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 600_000;
const HEALTH_POLL_MS: u64 = 250;
const MODEL_ALIAS: &str = "hsk-warm-model";
const CANCEL_POLL_MS: u64 = 50;

#[derive(Debug, thiserror::Error)]
enum AgentError {
    #[error("warm-agent config error: {0}")]
    Config(String),
    #[error("warm-agent protocol error: {0}")]
    Protocol(String),
    #[error("warm-agent I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("llama-server HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("llama-server error: {0}")]
    Server(String),
}

#[derive(Clone, Debug)]
struct AgentConfig {
    server_bin: String,
    host: String,
    port: u16,
    ctx_size: Option<u32>,
    startup_timeout: Duration,
    request_timeout: Duration,
    extra_args: Vec<String>,
    persistent_serial_input: bool,
}

impl AgentConfig {
    fn from_env() -> Result<Self, AgentError> {
        let persistent_serial_input =
            env::var("HSK_WARM_AGENT_TRANSPORT").ok().as_deref() == Some("serial");
        let host = env::var("HSK_WARM_AGENT_HOST").unwrap_or_else(|_| DEFAULT_HOST.to_string());
        let port = match env_u16("HSK_WARM_AGENT_PORT")? {
            Some(port) => port,
            None => allocate_loopback_port(&host)?,
        };
        Ok(Self {
            server_bin: env::var("HSK_WARM_AGENT_LLAMA_SERVER")
                .unwrap_or_else(|_| default_llama_server_bin()),
            host,
            port,
            ctx_size: env_u32("HSK_WARM_AGENT_CTX")?,
            startup_timeout: Duration::from_millis(
                env_u64("HSK_WARM_AGENT_STARTUP_TIMEOUT_MS")?.unwrap_or(DEFAULT_STARTUP_TIMEOUT_MS),
            ),
            request_timeout: Duration::from_millis(
                env_u64("HSK_WARM_AGENT_REQUEST_TIMEOUT_MS")?.unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS),
            ),
            extra_args: env::var("HSK_WARM_AGENT_LLAMA_SERVER_ARGS")
                .ok()
                .map(|raw| raw.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default(),
            persistent_serial_input,
        })
    }

    fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    fn completion_url(&self) -> String {
        format!("{}/completion", self.base_url())
    }

    fn health_url(&self) -> String {
        format!("{}/health", self.base_url())
    }
}

fn default_llama_server_bin() -> String {
    env::current_exe()
        .ok()
        .and_then(|path| sibling_llama_server_path(&path))
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|| "llama-server".to_string())
}

fn sibling_llama_server_path(agent_exe_path: &Path) -> Option<std::path::PathBuf> {
    let parent = agent_exe_path.parent()?;
    let candidate = parent.join(if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    });
    candidate.is_file().then_some(candidate)
}

fn allocate_loopback_port(host: &str) -> Result<u16, AgentError> {
    let listener = TcpListener::bind((host, 0)).map_err(|error| {
        AgentError::Config(format!(
            "failed to allocate ephemeral warm-agent port on {host}: {error}"
        ))
    })?;
    listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|error| {
            AgentError::Config(format!(
                "failed to read allocated ephemeral warm-agent port on {host}: {error}"
            ))
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LoadedModel {
    guest_path: String,
    artifact_sha256: String,
    ready_nonce: String,
}

#[derive(Clone, Default)]
struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct ActiveGeneration {
    cancel: CancelFlag,
}

#[derive(Debug, PartialEq, Eq)]
struct LegacyExecRequest {
    request_id: String,
    command: String,
    stdin: Option<Vec<u8>>,
}

enum AgentEvent {
    HostFrame(Result<WarmAgentHostFrame, AgentError>),
    LegacyExec {
        request_id: String,
        request: Result<LegacyExecRequest, AgentError>,
    },
    HostInputClosed,
    GenerationDone {
        request_id: String,
        result: Result<(), AgentError>,
    },
}

struct WarmAgent {
    cfg: AgentConfig,
    client: reqwest::Client,
    server: Option<Child>,
    loaded: Option<LoadedModel>,
    active: BTreeMap<String, ActiveGeneration>,
    output: Arc<Mutex<Stdout>>,
}

impl WarmAgent {
    fn new(cfg: AgentConfig) -> Self {
        Self {
            cfg,
            client: reqwest::Client::new(),
            server: None,
            loaded: None,
            active: BTreeMap::new(),
            output: Arc::new(Mutex::new(io::stdout())),
        }
    }

    async fn run(mut self) -> Result<(), AgentError> {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        tokio::spawn(read_stdin_frames(
            sender.clone(),
            self.cfg.persistent_serial_input,
        ));

        self.run_event_loop(&mut receiver, sender, self.cfg.persistent_serial_input)
            .await
    }

    async fn run_event_loop(
        &mut self,
        receiver: &mut mpsc::UnboundedReceiver<AgentEvent>,
        events: mpsc::UnboundedSender<AgentEvent>,
        exit_on_input_close: bool,
    ) -> Result<(), AgentError> {
        let mut input_closed = false;
        while let Some(event) = receiver.recv().await {
            match event {
                AgentEvent::HostFrame(Ok(frame)) => {
                    self.handle_frame(frame, &events).await?;
                }
                AgentEvent::HostFrame(Err(error)) => {
                    self.emit_error(None, "decode_error", &error.to_string())
                        .await?;
                }
                AgentEvent::LegacyExec {
                    request_id,
                    request,
                } => match request {
                    Ok(request) => self.execute_legacy_exec(request).await?,
                    Err(error) => {
                        emit_legacy_exec_error(&self.output, &request_id, &error.to_string())
                            .await?
                    }
                },
                AgentEvent::HostInputClosed => {
                    if exit_on_input_close {
                        for active in self.active.values() {
                            active.cancel.cancel();
                        }
                        self.active.clear();
                        break;
                    }
                    input_closed = true;
                    if self.active.is_empty() {
                        break;
                    }
                }
                AgentEvent::GenerationDone { request_id, result } => {
                    self.active.remove(&request_id);
                    if let Err(error) = result {
                        self.emit_error(Some(&request_id), "generate_error", &error.to_string())
                            .await?;
                    }
                    if input_closed && self.active.is_empty() {
                        break;
                    }
                }
            }
        }
        self.shutdown().await
    }

    async fn handle_frame(
        &mut self,
        frame: WarmAgentHostFrame,
        events: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<(), AgentError> {
        match frame {
            WarmAgentHostFrame::Load {
                request_id,
                model_guest_path,
                model_artifact_sha256,
            } => {
                if !self.active.is_empty() {
                    return self
                        .emit_error(
                            Some(&request_id),
                            "active_generation",
                            "load refused while a generation is active",
                        )
                        .await;
                }
                match self
                    .load_model(model_guest_path, model_artifact_sha256)
                    .await
                {
                    Ok(ready) => emit_frame(&self.output, &ready).await,
                    Err(error) => {
                        self.emit_error(Some(&request_id), "load_error", &error.to_string())
                            .await
                    }
                }
            }
            WarmAgentHostFrame::Generate { request } => self.start_generate(request, events).await,
            WarmAgentHostFrame::Cancel { request_id } => {
                if let Some(active) = self.active.get(&request_id) {
                    active.cancel.cancel();
                }
                Ok(())
            }
            WarmAgentHostFrame::Ping { request_id } => {
                emit_frame(
                    &self.output,
                    &WarmAgentGuestFrame::Heartbeat {
                        request_id: Some(request_id),
                    },
                )
                .await
            }
        }
    }

    async fn execute_legacy_exec(&self, request: LegacyExecRequest) -> Result<(), AgentError> {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(&request.command)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if request.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = command.spawn().map_err(|error| {
            AgentError::Io(std::io::Error::new(
                error.kind(),
                format!("legacy guest exec spawn failed: {error}"),
            ))
        })?;
        if let Some(stdin) = request.stdin.as_deref() {
            let mut child_stdin = child.stdin.take().ok_or_else(|| {
                AgentError::Protocol("legacy guest exec stdin pipe missing".to_string())
            })?;
            child_stdin.write_all(stdin).await?;
            child_stdin.shutdown().await?;
        }
        let result = child.wait_with_output().await?;
        emit_legacy_exec_done(
            &self.output,
            &request.request_id,
            result.status.code().unwrap_or(1),
            &result.stdout,
            &result.stderr,
        )
        .await
    }

    async fn load_model(
        &mut self,
        model_guest_path: String,
        model_artifact_sha256: String,
    ) -> Result<WarmAgentGuestFrame, AgentError> {
        validate_model_path(&model_guest_path)?;
        if let Some(loaded) = self.loaded.as_ref() {
            if loaded.guest_path == model_guest_path
                && loaded.artifact_sha256 == model_artifact_sha256
                && self.health_ok().await
            {
                return Ok(ready_frame(loaded));
            }
        }

        self.stop_server().await?;
        let mut command = Command::new(&self.cfg.server_bin);
        command
            .arg("-m")
            .arg(&model_guest_path)
            .arg("--host")
            .arg(&self.cfg.host)
            .arg("--port")
            .arg(self.cfg.port.to_string())
            .arg("--alias")
            .arg(MODEL_ALIAS)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if let Some(ctx_size) = self.cfg.ctx_size {
            command.arg("-c").arg(ctx_size.to_string());
        }
        for arg in &self.cfg.extra_args {
            command.arg(arg);
        }

        let child = command.spawn().map_err(|error| {
            AgentError::Server(format!(
                "failed to spawn `{}` for resident warm model: {error}",
                self.cfg.server_bin
            ))
        })?;
        self.server = Some(child);
        if let Err(error) = self.wait_until_ready().await {
            let _ = self.stop_server().await;
            return Err(error);
        }

        let loaded = LoadedModel {
            guest_path: model_guest_path,
            artifact_sha256: model_artifact_sha256,
            ready_nonce: uuid::Uuid::now_v7().simple().to_string(),
        };
        let ready = ready_frame(&loaded);
        self.loaded = Some(loaded);
        Ok(ready)
    }

    async fn start_generate(
        &mut self,
        request: WarmAgentGenerateRequest,
        events: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<(), AgentError> {
        let Some(loaded) = self.loaded.clone() else {
            self.emit_error(
                Some(&request.request_id),
                "model_not_loaded",
                "generate received before a matching load frame",
            )
            .await?;
            return Ok(());
        };
        if loaded.guest_path != request.model_guest_path
            || loaded.artifact_sha256 != request.model_artifact_sha256
        {
            self.emit_error(
                Some(&request.request_id),
                "model_identity_mismatch",
                "generate model path or sha does not match resident loaded model",
            )
            .await?;
            return Ok(());
        }
        if !self.active.is_empty() {
            self.emit_error(
                Some(&request.request_id),
                "active_generation",
                "warm-agent handles one active generation on the serial channel",
            )
            .await?;
            return Ok(());
        }

        let cancel = CancelFlag::default();
        let request_id = request.request_id.clone();
        self.active.insert(
            request_id.clone(),
            ActiveGeneration {
                cancel: cancel.clone(),
            },
        );
        emit_frame(
            &self.output,
            &WarmAgentGuestFrame::Heartbeat {
                request_id: Some(request_id.clone()),
            },
        )
        .await?;
        let output = Arc::clone(&self.output);
        let client = self.client.clone();
        let cfg = self.cfg.clone();
        let events = events.clone();
        tokio::spawn(async move {
            let result = stream_completion(client, cfg, request, cancel, output).await;
            let _ = events.send(AgentEvent::GenerationDone { request_id, result });
        });
        Ok(())
    }

    async fn emit_error(
        &self,
        request_id: Option<&str>,
        code: &str,
        message: &str,
    ) -> Result<(), AgentError> {
        emit_frame(
            &self.output,
            &WarmAgentGuestFrame::Error {
                request_id: request_id.map(str::to_string),
                code: code.to_string(),
                message: message.to_string(),
            },
        )
        .await
    }

    async fn wait_until_ready(&mut self) -> Result<(), AgentError> {
        let deadline = time::Instant::now() + self.cfg.startup_timeout;
        loop {
            if self.health_ok().await {
                return Ok(());
            }
            if let Some(child) = self.server.as_mut() {
                if let Some(status) = child.try_wait()? {
                    return Err(AgentError::Server(format!(
                        "llama-server exited before /health became ready: {status}"
                    )));
                }
            }
            if time::Instant::now() >= deadline {
                return Err(AgentError::Server(format!(
                    "llama-server did not become ready at {} within {:?}",
                    self.cfg.health_url(),
                    self.cfg.startup_timeout
                )));
            }
            time::sleep(Duration::from_millis(HEALTH_POLL_MS)).await;
        }
    }

    async fn health_ok(&self) -> bool {
        match self.client.get(self.cfg.health_url()).send().await {
            Ok(response) => response.status().is_success(),
            Err(_) => false,
        }
    }

    async fn shutdown(&mut self) -> Result<(), AgentError> {
        for active in self.active.values() {
            active.cancel.cancel();
        }
        self.active.clear();
        self.stop_server().await
    }

    async fn stop_server(&mut self) -> Result<(), AgentError> {
        let Some(mut child) = self.server.take() else {
            return Ok(());
        };
        let _ = child.kill().await;
        let _ = child.wait().await;
        self.loaded = None;
        Ok(())
    }
}

#[tokio::main]
async fn main() {
    let result = async {
        let cfg = AgentConfig::from_env()?;
        WarmAgent::new(cfg).run().await
    }
    .await;

    if let Err(error) = result {
        let output = Arc::new(Mutex::new(io::stdout()));
        let _ = emit_frame(
            &output,
            &WarmAgentGuestFrame::Error {
                request_id: None,
                code: "agent_exit".to_string(),
                message: error.to_string(),
            },
        )
        .await;
        std::process::exit(1);
    }
}

async fn read_stdin_frames(sender: mpsc::UnboundedSender<AgentEvent>, persistent_serial: bool) {
    let stdin = BufReader::new(io::stdin());
    let mut lines = stdin.lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let serial_line = line.trim_start_matches('\0');
                if serial_line.starts_with("HSK-EXEC ") {
                    let request_id = serial_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("unknown")
                        .to_string();
                    let request = parse_legacy_exec_request(serial_line);
                    let _ = sender.send(AgentEvent::LegacyExec {
                        request_id,
                        request,
                    });
                    continue;
                }
                let decoded = decode_host_json_line(&line);
                let _ = sender.send(AgentEvent::HostFrame(decoded));
            }
            Ok(None) => {
                if persistent_serial {
                    eprintln!("warm-agent serial stdin closed; exiting for init-wrapper restart");
                }
                let _ = sender.send(AgentEvent::HostInputClosed);
                return;
            }
            Err(error) => {
                if persistent_serial {
                    eprintln!(
                        "warm-agent serial stdin read failed; exiting for init-wrapper restart"
                    );
                }
                let _ = sender.send(AgentEvent::HostFrame(Err(AgentError::Io(error))));
                let _ = sender.send(AgentEvent::HostInputClosed);
                return;
            }
        }
    }
}

fn decode_host_json_line(line: &str) -> Result<WarmAgentHostFrame, AgentError> {
    let serial_line = line.trim_start_matches('\0');
    decode_warm_agent_frame::<WarmAgentHostFrame>(serial_line).map_err(|error| {
        let prefix_len = line.len().min(128);
        AgentError::Protocol(format!(
            "{error}; input_len={}; leading_nul_bytes={}; input_prefix_b64={}",
            line.len(),
            line.len().saturating_sub(serial_line.len()),
            BASE64.encode(&line.as_bytes()[..prefix_len])
        ))
    })
}

fn parse_legacy_exec_request(line: &str) -> Result<LegacyExecRequest, AgentError> {
    let mut fields = line.split_whitespace();
    if fields.next() != Some("HSK-EXEC") {
        return Err(AgentError::Protocol(
            "legacy guest exec frame is missing HSK-EXEC prefix".to_string(),
        ));
    }
    let request_id = fields
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AgentError::Protocol("legacy guest exec request id missing".to_string()))?
        .to_string();
    let command_b64 = fields.next().ok_or_else(|| {
        AgentError::Protocol("legacy guest exec command payload missing".to_string())
    })?;
    let stdin_b64 = fields.next().ok_or_else(|| {
        AgentError::Protocol("legacy guest exec stdin payload missing".to_string())
    })?;
    if fields.next().is_some() {
        return Err(AgentError::Protocol(
            "legacy guest exec frame contains trailing fields".to_string(),
        ));
    }
    let command = String::from_utf8(BASE64.decode(command_b64).map_err(|error| {
        AgentError::Protocol(format!("legacy guest exec command base64 error: {error}"))
    })?)
    .map_err(|error| {
        AgentError::Protocol(format!("legacy guest exec command UTF-8 error: {error}"))
    })?;
    let stdin = if stdin_b64 == "-" {
        None
    } else {
        Some(BASE64.decode(stdin_b64).map_err(|error| {
            AgentError::Protocol(format!("legacy guest exec stdin base64 error: {error}"))
        })?)
    };
    Ok(LegacyExecRequest {
        request_id,
        command,
        stdin,
    })
}

fn legacy_exec_payload(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        "-".to_string()
    } else {
        BASE64.encode(bytes)
    }
}

async fn emit_legacy_exec_done(
    output: &Arc<Mutex<Stdout>>,
    request_id: &str,
    exit_code: i32,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(), AgentError> {
    let line = format!(
        "HSK-EXEC-DONE {request_id} {exit_code} {} {}\n",
        legacy_exec_payload(stdout),
        legacy_exec_payload(stderr)
    );
    let mut guard = output.lock().await;
    guard.write_all(line.as_bytes()).await?;
    guard.flush().await?;
    Ok(())
}

async fn emit_legacy_exec_error(
    output: &Arc<Mutex<Stdout>>,
    request_id: &str,
    message: &str,
) -> Result<(), AgentError> {
    let line = format!(
        "HSK-AGENT-ERROR {request_id} EXEC {}\n",
        legacy_exec_payload(message.as_bytes())
    );
    let mut guard = output.lock().await;
    guard.write_all(line.as_bytes()).await?;
    guard.flush().await?;
    Ok(())
}

async fn stream_completion(
    client: reqwest::Client,
    cfg: AgentConfig,
    request: WarmAgentGenerateRequest,
    cancel: CancelFlag,
    output: Arc<Mutex<Stdout>>,
) -> Result<(), AgentError> {
    let body = json!({
        "prompt": request.prompt,
        "n_predict": request.max_tokens,
        "stream": true,
        "return_tokens": true,
        "cache_prompt": true
    });
    let send_request = client
        .post(cfg.completion_url())
        .timeout(cfg.request_timeout)
        .json(&body)
        .send();
    tokio::pin!(send_request);
    let response = tokio::select! {
        response = &mut send_request => response?,
        () = wait_for_cancel(cancel.clone()) => {
            emit_cancelled(&output, &request.request_id).await?;
            return Ok(());
        }
    };
    if !response.status().is_success() {
        return Err(AgentError::Server(format!(
            "/completion returned HTTP {}",
            response.status()
        )));
    }

    let mut token_index = 0_u32;
    let mut events = response.bytes_stream().eventsource();
    loop {
        if cancel.is_cancelled() {
            emit_cancelled(&output, &request.request_id).await?;
            return Ok(());
        }

        let next_event =
            match time::timeout(Duration::from_millis(CANCEL_POLL_MS), events.next()).await {
                Ok(item) => item,
                Err(_) => continue,
            };
        let Some(event) = next_event else {
            emit_frame(
                &output,
                &WarmAgentGuestFrame::Error {
                    request_id: Some(request.request_id.clone()),
                    code: "stream_closed".to_string(),
                    message: "llama-server stream closed before stop frame".to_string(),
                },
            )
            .await?;
            return Ok(());
        };
        let event = event.map_err(|error| AgentError::Server(error.to_string()))?;
        let data = event.data.trim();
        if data.is_empty() {
            continue;
        }
        if data == "[DONE]" {
            emit_frame(
                &output,
                &WarmAgentGuestFrame::Complete {
                    request_id: request.request_id.clone(),
                    finish_reason: "stop".to_string(),
                },
            )
            .await?;
            return Ok(());
        }
        let frames = completion_event_to_guest_frames(data, &request.request_id, token_index)?;
        let mut terminal = false;
        for frame in frames {
            if matches!(frame, WarmAgentGuestFrame::Token { .. }) {
                token_index = token_index.saturating_add(1);
            }
            terminal = matches!(frame, WarmAgentGuestFrame::Complete { .. })
                || matches!(frame, WarmAgentGuestFrame::Error { .. });
            emit_frame(&output, &frame).await?;
            if terminal {
                break;
            }
        }
        if terminal {
            return Ok(());
        }
    }
}

async fn wait_for_cancel(cancel: CancelFlag) {
    while !cancel.is_cancelled() {
        time::sleep(Duration::from_millis(CANCEL_POLL_MS)).await;
    }
}

async fn emit_cancelled(output: &Arc<Mutex<Stdout>>, request_id: &str) -> Result<(), AgentError> {
    emit_frame(
        output,
        &WarmAgentGuestFrame::Complete {
            request_id: request_id.to_string(),
            finish_reason: "cancelled".to_string(),
        },
    )
    .await
}

fn completion_event_to_guest_frames(
    raw_json: &str,
    request_id: &str,
    token_index: u32,
) -> Result<Vec<WarmAgentGuestFrame>, AgentError> {
    let value: Value = serde_json::from_str(raw_json)
        .map_err(|error| AgentError::Protocol(format!("invalid llama-server SSE JSON: {error}")))?;
    if let Some(error) = value.get("error") {
        return Ok(vec![WarmAgentGuestFrame::Error {
            request_id: Some(request_id.to_string()),
            code: error
                .get("type")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("server_error")
                .to_string(),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("llama-server returned an error")
                .to_string(),
        }]);
    }
    let mut frames = Vec::new();
    let content = value
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !content.is_empty() {
        frames.push(WarmAgentGuestFrame::Token {
            request_id: request_id.to_string(),
            token_id: token_id_from_value(&value).unwrap_or(token_index),
            token_index: Some(token_index),
            text: content.to_string(),
        });
    }
    if value.get("stop").and_then(Value::as_bool).unwrap_or(false) {
        frames.push(WarmAgentGuestFrame::Complete {
            request_id: request_id.to_string(),
            finish_reason: finish_reason_from_stop_type(&value),
        });
    }
    Ok(frames)
}

fn token_id_from_value(value: &Value) -> Option<u32> {
    value
        .get("tokens")?
        .as_array()?
        .iter()
        .rev()
        .find_map(|token| token.as_u64())
        .and_then(|token| u32::try_from(token).ok())
}

fn finish_reason_from_stop_type(value: &Value) -> String {
    match value.get("stop_type").and_then(Value::as_str) {
        Some("limit") | Some("length") => "length".to_string(),
        Some("cancelled") | Some("canceled") => "cancelled".to_string(),
        Some("error") => "error".to_string(),
        _ => "stop".to_string(),
    }
}

async fn emit_frame(
    output: &Arc<Mutex<Stdout>>,
    frame: &WarmAgentGuestFrame,
) -> Result<(), AgentError> {
    let encoded =
        encode_warm_agent_frame(frame).map_err(|error| AgentError::Protocol(error.to_string()))?;
    let mut guard = output.lock().await;
    guard.write_all(encoded.as_bytes()).await?;
    guard.flush().await?;
    Ok(())
}

fn ready_frame(loaded: &LoadedModel) -> WarmAgentGuestFrame {
    WarmAgentGuestFrame::Ready {
        protocol_id: WARM_AGENT_PROTOCOL_ID.to_string(),
        protocol_version: WARM_AGENT_PROTOCOL_VERSION,
        agent_id: "hsk-warm-agent-llama-server".to_string(),
        ready_nonce: loaded.ready_nonce.clone(),
        loaded_model_sha256: Some(loaded.artifact_sha256.clone()),
        loaded_model_guest_path: Some(loaded.guest_path.clone()),
    }
}

fn validate_model_path(path: &str) -> Result<(), AgentError> {
    if path.trim() != path || !path.starts_with('/') || path.contains(char::is_whitespace) {
        return Err(AgentError::Protocol(
            "load model_guest_path must be an absolute guest path without whitespace".to_string(),
        ));
    }
    if path.starts_with("/tmp/") {
        return Err(AgentError::Protocol(
            "load model_guest_path must not live under /tmp".to_string(),
        ));
    }
    if !Path::new(path).is_file() {
        return Err(AgentError::Protocol(format!(
            "load model_guest_path does not exist as a file: {path}"
        )));
    }
    Ok(())
}

fn env_u16(name: &str) -> Result<Option<u16>, AgentError> {
    env::var(name)
        .ok()
        .map(|raw| {
            raw.parse::<u16>()
                .map_err(|error| AgentError::Config(format!("{name}={raw}: {error}")))
        })
        .transpose()
}

fn env_u32(name: &str) -> Result<Option<u32>, AgentError> {
    env::var(name)
        .ok()
        .map(|raw| {
            raw.parse::<u32>()
                .map_err(|error| AgentError::Config(format!("{name}={raw}: {error}")))
        })
        .transpose()
}

fn env_u64(name: &str) -> Result<Option<u64>, AgentError> {
    env::var(name)
        .ok()
        .map(|raw| {
            raw.parse::<u64>()
                .map_err(|error| AgentError::Config(format!("{name}={raw}: {error}")))
        })
        .transpose()
}
