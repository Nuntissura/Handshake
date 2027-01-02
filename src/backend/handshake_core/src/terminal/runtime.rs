//! `TerminalRuntime`: the registry of many concurrent Integrated Terminal
//! sessions (spec §10.1), plus the capture seam that lets background producers
//! (cloud CLI bridge, sandbox adapters, MCP stdio, swarm spawns) mirror their
//! piped stdout/stderr into a read-only AiJob capture session.
//!
//! This is the CORE deliverable: the "inspect all background work" seam. Each
//! session carries:
//!   * a [`TerminalSessionType`] (HumanDev / AiJob / PluginTool),
//!   * optional `swarm_id` / `worktree_id` / `instance_id` binding (board
//!     swimlane + Flight Recorder correlation),
//!   * a capability scope (granted capability ids),
//!   * a Flight Recorder trace id.
//!
//! Invariants enforced here (TERM-INVARIANTS):
//!   * AI interactive exec is capability-checked before stdin is wired.
//!   * AI MUST NOT type into a HumanDev session by default.
//!   * In the terminal of an AI types either the AI or the person who took it over, see [`hands`].
//!   * Every AI-run command / session lifecycle appears in the Flight Recorder.
//!   * Captured output is secret-redacted before it leaves the runtime.

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use handshake_program_environment::{environment, Reader};
use serde::Serialize;
use serde_json::json;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::capabilities::CapabilityRegistry;
use crate::flight_recorder::{
    FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use crate::terminal::pty::{PtyError, PtyOutput, PtySession, PtySpawnConfig};
use crate::terminal::redaction::{PatternRedactor, SecretRedactor};
use crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution;
use crate::terminal::session::TerminalSessionType;
use crate::terminal::stream::{redact_new, Redacted};

mod hands;
mod lost;
pub(crate) use hands::{Hands, HandsError, Held, Login, ModelSession, Returned};

/// Capability id required before an AI session may write interactive stdin.
pub const CAP_TERMINAL_INTERACT: &str = "terminal.interact";
/// Capability id required before an AI session may attach to a human terminal.
pub const CAP_TERMINAL_ATTACH_HUMAN: &str = "terminal.attach_human";

/// Errors surfaced by the runtime IPC surface.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("HSK-TRT-001: unknown session: {0}")]
    UnknownSession(String),
    #[error("HSK-TRT-002: capability denied: {0}")]
    CapabilityDenied(String),
    #[error("HSK-TRT-003: isolation violation: {0}")]
    Isolation(String),
    #[error("HSK-TRT-004: capture session is read-only and cannot accept stdin")]
    CaptureReadOnly,
    #[error("HSK-TRT-005: capture session close must be driven by its producer sink")]
    CaptureCloseDenied,
    #[error("HSK-TRT-006: a person has taken over this terminal")]
    HeldByPerson,
    #[error(transparent)]
    Pty(#[from] PtyError),
}

/// How a session's output originates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SessionKind {
    /// A live interactive PTY (a real shell).
    Interactive,
    /// A read-only capture session fed by a background producer's piped output.
    Capture,
}

/// Board/Flight-Recorder binding for a session.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SessionBinding {
    pub swarm_id: Option<String>,
    pub worktree_id: Option<String>,
    pub instance_id: Option<String>,
    /// The signed-in person and the workspace that the session was opened for. Its events carry
    /// them, also those that are recorded after the request.
    #[serde(skip)]
    pub opened_for: Option<ExactResourceScopeAttribution>,
}

/// Public, serializable descriptor of a live session (for `list`).
#[derive(Clone, Debug, Serialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub kind: SessionKind,
    pub session_type: TerminalSessionType,
    pub binding: SessionBinding,
    pub trace_id: String,
    pub title: Option<String>,
    /// True when AI stdin has been authorized for an interactive AiJob session.
    pub interactive_authorized: bool,
    /// True once the underlying terminal producer has exited but the session
    /// remains inspectable until explicit close/reap.
    pub exited: bool,
    /// Exit code when known for an exited terminal producer.
    pub exit_code: Option<i32>,
}

/// One output fan-out item exposed to the Tauri forwarder. Mirrors
/// [`PtyOutput`] but also carries capture-session chunks.
#[derive(Clone, Debug)]
pub enum SessionOutput {
    Chunk(Vec<u8>),
    Exit(i32),
}

impl From<PtyOutput> for SessionOutput {
    fn from(v: PtyOutput) -> Self {
        match v {
            PtyOutput::Chunk(b) => SessionOutput::Chunk(b),
            PtyOutput::Exit(c) => SessionOutput::Exit(c),
        }
    }
}

/// Internal per-session record.
struct SessionEntry {
    info: SessionInfo,
    capability_scope: Vec<String>,
    // Exactly one of these is populated depending on `kind`.
    pty: Option<Arc<PtySession>>,
    capture_tx: Option<broadcast::Sender<SessionOutput>>,
    capture: Option<Arc<Mutex<Captured>>>,
    // Forwarder relay: interactive PTY output is re-broadcast through a
    // SessionOutput channel so the runtime exposes one uniform stream type.
    relay_tx: broadcast::Sender<SessionOutput>,
    /// Who types in the terminal of an AI.
    hands: Arc<Hands>,
    /// Rows and columns.
    size: (u16, u16),
    /// What the AI typed last, to judge its next piece. May end with a few characters that are not recorded yet.
    typed: Arc<Mutex<Redacted>>,
}

/// The shared runtime. Cheaply clonable (`Arc` inside) so it can be both the
/// Tauri managed state and the handle handed to capture producers.
#[derive(Clone)]
pub struct TerminalRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    sessions: Mutex<HashMap<String, SessionEntry>>,
    capabilities: Arc<CapabilityRegistry>,
    flight_recorder: Arc<dyn FlightRecorder>,
    redactor: Arc<dyn SecretRedactor>,
    redaction_enabled: bool,
    broadcast_capacity: usize,
    scrollback_bytes: usize,
    terminal_receipt_failures: AtomicU64,
}

impl TerminalRuntime {
    pub fn new(
        capabilities: Arc<CapabilityRegistry>,
        flight_recorder: Arc<dyn FlightRecorder>,
    ) -> Self {
        Self {
            inner: Arc::new(RuntimeInner {
                sessions: Mutex::new(HashMap::new()),
                capabilities,
                flight_recorder,
                redactor: Arc::new(PatternRedactor),
                redaction_enabled: true,
                broadcast_capacity: crate::terminal::pty::DEFAULT_BROADCAST_CAPACITY,
                scrollback_bytes: crate::terminal::pty::DEFAULT_SCROLLBACK_BYTES,
                terminal_receipt_failures: AtomicU64::new(0),
            }),
        }
    }

    /// Number of terminal Flight Recorder/EventLedger receipt writes that failed
    /// while terminal operation continued best-effort.
    pub fn terminal_receipt_failure_count(&self) -> u64 {
        self.inner.terminal_receipt_failures.load(Ordering::Acquire)
    }

    /// Subscribe to one session's output stream (chunks + exit).
    pub fn subscribe(
        &self,
        session_id: &str,
    ) -> Result<broadcast::Receiver<SessionOutput>, RuntimeError> {
        let sessions = self.lock_sessions();
        let entry = sessions
            .get(session_id)
            .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
        Ok(entry.relay_tx.subscribe())
    }

    /// Create an interactive PTY session (a real shell). For an AiJob session,
    /// stdin remains BLOCKED until [`authorize_interactive`] succeeds — the
    /// session is inspect-only on creation, honoring TERM-INVARIANTS.
    pub async fn create_session(
        &self,
        session_type: TerminalSessionType,
        binding: SessionBinding,
        capability_scope: Vec<String>,
        spawn: PtySpawnConfig,
        title: Option<String>,
    ) -> Result<SessionInfo, RuntimeError> {
        let mut spawn = spawn;
        spawn.broadcast_capacity = spawn.broadcast_capacity.max(self.inner.broadcast_capacity);
        spawn.scrollback_bytes = if spawn.scrollback_bytes == 0 {
            self.inner.scrollback_bytes
        } else {
            spawn.scrollback_bytes
        };

        if !spawn.env_clear {
            let reader = match session_type {
                TerminalSessionType::HumanDev => Reader::Person,
                _ => Reader::Model,
            };
            let mut env = environment(reader).map_err(|e| PtyError::Spawn(e.to_string()))?;
            env.append(&mut spawn.env);
            spawn.env = env;
            spawn.env_clear = true;
        }

        let size = (spawn.rows, spawn.cols);
        let pty = Arc::new(PtySession::spawn(spawn)?);
        let session_id = Uuid::now_v7().to_string();
        let trace_id = Uuid::now_v7();

        let (relay_tx, _r) = broadcast::channel(self.inner.broadcast_capacity.max(1));

        // Relay PTY output through the uniform SessionOutput channel. A
        // dedicated thread bridges the blocking-free async broadcast; redaction
        // is applied to chunk bytes before they leave the runtime.
        let relay = relay_tx.clone();
        let mut pty_rx = pty.subscribe();
        let redactor = Arc::clone(&self.inner.redactor);
        let redaction_enabled = self.inner.redaction_enabled;
        tokio::spawn(async move {
            let mut stream = Redacted::default();
            loop {
                match pty_rx.recv().await {
                    Ok(PtyOutput::Chunk(bytes)) => {
                        let out = redact_next(&mut stream, &*redactor, redaction_enabled, &bytes);
                        let _ = relay.send(SessionOutput::Chunk(out));
                    }
                    Ok(PtyOutput::Exit(code)) => {
                        let _ = relay.send(SessionOutput::Exit(code));
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => stream.skip(),
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let info = SessionInfo {
            session_id: session_id.clone(),
            kind: SessionKind::Interactive,
            session_type,
            binding: binding.clone(),
            trace_id: trace_id.to_string(),
            title,
            interactive_authorized: matches!(session_type, TerminalSessionType::HumanDev),
            exited: false,
            exit_code: None,
        };

        {
            let mut sessions = self.lock_sessions();
            sessions.insert(
                session_id.clone(),
                SessionEntry {
                    info: info.clone(),
                    capability_scope,
                    pty: Some(pty),
                    capture_tx: None,
                    capture: None,
                    relay_tx,
                    hands: Arc::default(),
                    size,
                    typed: Arc::new(Mutex::new(Redacted::record())),
                },
            );
        }

        self.record_session_open(&info).await;
        Ok(info)
    }

    /// Create a read-only capture session bound to a background producer (the
    /// CORE seam). Returns both the session info and a [`CaptureSink`] the
    /// producer feeds piped bytes into.
    pub async fn create_capture_session(
        &self,
        binding: SessionBinding,
        title: Option<String>,
    ) -> (SessionInfo, CaptureSink) {
        let session_id = Uuid::now_v7().to_string();
        let trace_id = Uuid::now_v7();
        let (relay_tx, _r) = broadcast::channel(self.inner.broadcast_capacity.max(1));
        let captured = Arc::new(Mutex::new(Captured { kept: Vec::new(), record: Redacted::record(), live: Redacted::default() }));

        let info = SessionInfo {
            session_id: session_id.clone(),
            kind: SessionKind::Capture,
            // Background producers are AI work; capture sessions are AiJob and
            // read-only by construction.
            session_type: TerminalSessionType::AiJob,
            binding: binding.clone(),
            trace_id: trace_id.to_string(),
            title,
            interactive_authorized: false,
            exited: false,
            exit_code: None,
        };

        {
            let mut sessions = self.lock_sessions();
            sessions.insert(
                session_id.clone(),
                SessionEntry {
                    info: info.clone(),
                    capability_scope: Vec::new(),
                    pty: None,
                    capture_tx: Some(relay_tx.clone()),
                    capture: Some(Arc::clone(&captured)),
                    relay_tx,
                    hands: Arc::default(),
                    size: (0, 0),
                    typed: Arc::default(),
                },
            );
        }

        self.record_session_open(&info).await;

        let sink = CaptureSink {
            runtime: self.clone(),
            session_id,
            trace_id,
            tx: self.capture_tx_for(&info.session_id),
            captured,
            binding,
            redactor: Arc::clone(&self.inner.redactor),
            redaction_enabled: self.inner.redaction_enabled,
            scrollback_cap: self.inner.scrollback_bytes,
            closed: std::sync::atomic::AtomicBool::new(false),
        };
        (info, sink)
    }

    fn capture_tx_for(&self, session_id: &str) -> broadcast::Sender<SessionOutput> {
        let sessions = self.lock_sessions();
        sessions
            .get(session_id)
            .and_then(|e| e.capture_tx.clone())
            .expect("capture session just inserted")
    }

    /// Authorize interactive stdin for an AiJob session. This is the explicit
    /// "Take control / interact" gate: it MUST pass a capability check before
    /// any stdin is accepted (TERM-INVARIANTS: AI command exec is
    /// capability-checked + trace-linked).
    pub async fn authorize_interactive(&self, session_id: &str) -> Result<(), RuntimeError> {
        let (kind, session_type, scope, trace_id, binding) = {
            let sessions = self.lock_sessions();
            let entry = sessions
                .get(session_id)
                .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
            (
                entry.info.kind,
                entry.info.session_type,
                entry.capability_scope.clone(),
                entry.info.trace_id.clone(),
                entry.info.binding.clone(),
            )
        };

        if !matches!(kind, SessionKind::Interactive) {
            return Err(RuntimeError::CaptureReadOnly);
        }

        // HumanDev sessions are interactive for the human by default.
        if matches!(session_type, TerminalSessionType::HumanDev) {
            return Ok(());
        }

        let allowed = self
            .inner
            .capabilities
            .enforce_can_perform(CAP_TERMINAL_INTERACT, &scope)
            .map_err(|e| RuntimeError::CapabilityDenied(e.to_string()))?;
        let outcome = if allowed { "allow" } else { "deny" };
        self.record_capability_action(
            CAP_TERMINAL_INTERACT,
            session_id,
            &trace_id,
            &binding,
            outcome,
        )
        .await;
        if !allowed {
            return Err(RuntimeError::CapabilityDenied(format!(
                "{CAP_TERMINAL_INTERACT} not granted for AI session {session_id}"
            )));
        }

        let mut sessions = self.lock_sessions();
        if let Some(entry) = sessions.get_mut(session_id) {
            entry.info.interactive_authorized = true;
        }
        Ok(())
    }

    /// Write stdin to an interactive session. Enforces:
    ///   * capture sessions are read-only (HSK-TRT-004),
    ///   * AI may not type into a HumanDev session unless explicitly attached
    ///     (HSK-TRT-003) — by default AI is BLOCKED,
    ///   * AI interactive write requires prior [`authorize_interactive`],
    ///   * nobody but the AI writes to its terminal here, and the AI only while no
    ///     person has it (HSK-TRT-006).
    ///
    /// `as_ai` marks whether the caller acts on behalf of an AI job (vs. the
    /// human operator at the keyboard).
    pub fn write_stdin(
        &self,
        session_id: &str,
        bytes: &[u8],
        as_ai: bool,
    ) -> Result<(), RuntimeError> {
        let sessions = self.lock_sessions();
        let entry = sessions
            .get(session_id)
            .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;

        if entry.info.kind == SessionKind::Capture {
            return Err(RuntimeError::CaptureReadOnly);
        }

        // TERM-INVARIANT: AI MUST NOT type into a human terminal by default.
        if as_ai && matches!(entry.info.session_type, TerminalSessionType::HumanDev) {
            return Err(RuntimeError::Isolation(
                "AI cannot write to a HUMAN_DEV terminal".to_string(),
            ));
        }

        // TERM-INVARIANT: AI interactive exec must be authorized first.
        if as_ai && !entry.info.interactive_authorized {
            return Err(RuntimeError::CapabilityDenied(format!(
                "AI session {session_id} not authorized for interactive stdin"
            )));
        }

        let pty = entry.pty.clone().ok_or(RuntimeError::CaptureReadOnly)?;
        if matches!(entry.info.session_type, TerminalSessionType::HumanDev) {
            pty.write_stdin(bytes)?;
            return Ok(());
        }
        if !as_ai {
            return Err(RuntimeError::Isolation(
                "a person types in the terminal of an AI only after taking it over".to_string(),
            ));
        }
        let hands = Arc::clone(&entry.hands);
        // The write can block; the other terminals go on.
        drop(sessions);
        hands.model_types(&pty, bytes).map_err(|error| match error {
            HandsError::Pty(error) => RuntimeError::Pty(error),
            _ => RuntimeError::HeldByPerson,
        })
    }

    /// Write stdin AND, when the caller is an AI, record a per-command Flight
    /// Recorder event so EVERY AI interactive command is trace-linked (not just
    /// the one-time `authorize_interactive` decision).
    ///
    /// TERM-INVARIANT ("AI command exec MUST be capability-checked + trace-linked";
    /// "every AI-run command MUST appear in the Flight Recorder"): the one-time
    /// capability gate at [`authorize_interactive`] authorizes the *channel*; this
    /// method records each individual AI-typed command so the per-command audit
    /// trail is complete. The (redacted) stdin payload is carried so the FR shows
    /// what the AI ran, with secrets stripped. Human writes (`as_ai == false`) are
    /// not per-command recorded here (they are the operator at the keyboard, not
    /// AI-attributable exec).
    pub async fn write_stdin_recorded(
        &self,
        session_id: &str,
        bytes: &[u8],
        as_ai: bool,
    ) -> Result<(), RuntimeError> {
        // Enforce the gates + perform the write synchronously first; only on a
        // successful AI write do we emit the per-command FR event (so a denied
        // command is not recorded as executed).
        self.write_stdin(session_id, bytes, as_ai)?;
        if as_ai {
            let (session_type, trace_id, binding, typed) = {
                let sessions = self.lock_sessions();
                match sessions.get(session_id) {
                    Some(e) => (
                        e.info.session_type,
                        e.info.trace_id.clone(),
                        e.info.binding.clone(),
                        Arc::clone(&e.typed),
                    ),
                    None => return Ok(()),
                }
            };
            let command = {
                let mut typed = typed.lock().unwrap_or_else(|p| p.into_inner());
                let command = redact_next(&mut typed, &*self.inner.redactor, self.inner.redaction_enabled, bytes);
                typed.end_line(&*self.inner.redactor);
                match String::from_utf8_lossy(&command).into_owned() {
                    command if !command.is_empty() || bytes.is_empty() => command,
                    _ if typed.waiting(&*self.inner.redactor).is_empty() => "<rest of a secret>".to_owned(),
                    _ => "<in the next event>".to_owned(),
                }
            };
            self.record_interactive_command(
                session_id,
                &trace_id,
                session_type,
                &binding,
                &command,
                FlightRecorderActor::Agent,
                "ai_interactive_stdin",
            )
            .await;
        }
        Ok(())
    }

    /// Record the actual command executed through the one-shot terminal command
    /// IPC path, including its final timeout/exit metadata.
    pub async fn record_one_shot_command_result(
        &self,
        info: &SessionInfo,
        command_line: &str,
        cwd: Option<&std::path::Path>,
        exit_code: i32,
        timed_out: bool,
        duration: std::time::Duration,
    ) {
        let redacted = if self.inner.redaction_enabled {
            self.inner
                .redactor
                .redact_chunk(command_line.as_bytes())
                .redacted
        } else {
            command_line.to_string()
        };
        let payload = json!({
            "type": "terminal_command",
            "fr_event": "FR-EVT-TERMINAL-COMMAND-EXEC",
            "session_id": info.session_id,
            "session_type": info.session_type.as_str(),
            "kind": info.kind,
            "swarm_id": info.binding.swarm_id,
            "worktree_id": info.binding.worktree_id,
            "instance_id": info.binding.instance_id,
            "command": redacted,
            "origin": "one_shot_run_command",
            "cwd": cwd.map(|path| path.display().to_string()).unwrap_or_default(),
            "exit_code": exit_code,
            "duration_ms": duration.as_millis().min(u64::MAX as u128) as u64,
            "timed_out": timed_out,
            "cancelled": false,
            "truncated_bytes": 0,
            "redaction_applied": self.inner.redaction_enabled,
            "human_consent_obtained": false,
        });
        let trace = Uuid::parse_str(&info.trace_id).unwrap_or_else(|_| Uuid::now_v7());
        let mut event = FlightRecorderEvent::new(
            FlightRecorderEventType::TerminalCommand,
            FlightRecorderActor::Agent,
            trace,
            payload,
        )
        .with_actor_id("terminal_runtime")
        .with_session_span(info.session_id.clone());
        if let Some(swarm) = &info.binding.swarm_id {
            event = event.with_job_id(swarm.clone());
        }
        self.record_terminal_receipt_event(&info.binding, event, "terminal_one_shot_command")
            .await;
    }

    /// Resize an interactive session. No-op for capture sessions.
    pub fn resize(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), RuntimeError> {
        let mut sessions = self.lock_sessions();
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
        if let Some(pty) = &entry.pty {
            pty.resize(rows, cols)?;
            entry.size = (rows, cols);
        }
        Ok(())
    }

    /// Block until an interactive session's child exits (or `timeout` elapses),
    /// returning the exit code. Latch-based, so it is correct even for a fast
    /// child that finished before the caller attached. Capture sessions have no
    /// child and return `None`.
    pub fn wait_for_exit(
        &self,
        session_id: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<i32>, RuntimeError> {
        let pty = {
            let sessions = self.lock_sessions();
            let entry = sessions
                .get(session_id)
                .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
            entry.pty.clone()
        };
        match pty {
            Some(pty) => Ok(pty.wait_for_exit(timeout)),
            None => Ok(None),
        }
    }

    /// A command line that the shell says was entered at its prompt, secrets redacted (TERM-LOG-001 commands only; no
    /// output). It tells what ran, not who typed it: a program in that shell can type and report too.
    pub(crate) async fn record_typed_command(&self, session_id: &str, line: &str) {
        let found = self
            .lock_sessions()
            .get(session_id)
            .map(|entry| {
                (
                    entry.info.trace_id.clone(),
                    entry.info.session_type,
                    entry.info.binding.clone(),
                )
            });
        if let Some((trace_id, session_type, binding)) = found {
            self.record_interactive_command(
                session_id,
                &trace_id,
                session_type,
                &binding,
                &self.redact_line(line),
                FlightRecorderActor::System,
                "reported_by_shell",
            )
            .await;
        }
    }

    /// The live shell of an interactive session.
    pub(crate) fn pty(&self, session_id: &str) -> Result<Arc<PtySession>, RuntimeError> {
        self.lock_sessions()
            .get(session_id)
            .and_then(|entry| entry.pty.clone())
            .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))
    }

    /// Scrollback snapshot for backfilling a freshly attached screen. That of an AI without its secrets.
    pub fn scrollback(&self, session_id: &str) -> Result<Vec<u8>, RuntimeError> {
        let sessions = self.lock_sessions();
        let entry = sessions
            .get(session_id)
            .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
        if let Some(pty) = &entry.pty {
            let (all, next, _) = pty.output_since(0, usize::MAX);
            Ok(match entry.info.session_type {
                TerminalSessionType::HumanDev => all,
                _ if !self.inner.redaction_enabled => all,
                _ => redact_new(&*self.inner.redactor, &all, 0, next == all.len() as u64),
            })
        } else if let Some(captured) = &entry.capture {
            let captured = captured.lock().unwrap_or_else(|p| p.into_inner());
            // The screen gets the next piece live, so it needs what the record still waits with.
            Ok([&captured.kept[..], &captured.record.waiting(&*self.inner.redactor)].concat())
        } else {
            Ok(Vec::new())
        }
    }

    /// Close an interactive session: kill the child, drop the entry, and record
    /// the close to the Flight Recorder. Capture sessions are producer-owned and
    /// must be finished by their [`CaptureSink`]; a public close would hide live
    /// background output while the producer can still emit bytes.
    pub async fn close_session(&self, session_id: &str) -> Result<(), RuntimeError> {
        let (info, hands, typed) = {
            let mut sessions = self.lock_sessions();
            let entry = sessions
                .get(session_id)
                .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
            if entry.info.kind == SessionKind::Capture {
                return Err(RuntimeError::CaptureCloseDenied);
            }
            let entry = sessions
                .remove(session_id)
                .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
            let mut info = entry.info;
            if let Some(pty) = &entry.pty {
                if let Some(code) = pty.exit_code() {
                    info.exited = true;
                    info.exit_code = Some(code);
                }
                pty.kill();
            }
            (info, entry.hands, entry.typed)
        };
        self.end_hands(&info, &hands).await;
        let typed = typed.lock().unwrap_or_else(|p| p.into_inner()).rest(&*self.inner.redactor);
        if !typed.is_empty() {
            self.record_interactive_command(
                session_id,
                &info.trace_id,
                info.session_type,
                &info.binding,
                &String::from_utf8_lossy(&typed),
                FlightRecorderActor::Agent,
                "ai_interactive_stdin",
            )
            .await;
        }
        self.record_session_close(&info).await;
        Ok(())
    }

    /// Ends every shell, for a backend that stops. Background producers end their own output.
    pub async fn close_all(&self) {
        let shells: Vec<String> = self
            .lock_sessions()
            .values()
            .filter(|entry| entry.info.kind == SessionKind::Interactive)
            .map(|entry| entry.info.session_id.clone())
            .collect();
        // The only failure is that one has just ended by itself.
        futures::future::join_all(shells.iter().map(|session_id| self.close_session(session_id))).await;
        if let Some(store) = self.inner.flight_recorder.recorder_store() {
            if let Err(error) = store.flush().await {
                tracing::warn!(target: "handshake_core::terminal", %error, "the ends of the terminals");
            }
        }
    }

    async fn close_capture_session_from_producer(
        &self,
        session_id: &str,
    ) -> Result<(), RuntimeError> {
        let info = {
            let mut sessions = self.lock_sessions();
            let entry = sessions
                .remove(session_id)
                .ok_or_else(|| RuntimeError::UnknownSession(session_id.to_string()))?;
            entry.info
        };
        self.record_session_close(&info).await;
        Ok(())
    }

    /// Synchronously remove a capture session from the registry without the
    /// async FR close event. Used by [`CaptureSink`]'s [`Drop`] leak guard, which
    /// runs in a synchronous (possibly non-async) context — a dropped producer
    /// must not leave a ghost session in the "inspect all background work" panel.
    /// Returns the removed session info so the drop path can emit a best-effort
    /// close receipt from an async runtime when one is available.
    fn reap_capture_session(&self, session_id: &str) -> Option<SessionInfo> {
        let mut sessions = self.lock_sessions();
        sessions.remove(session_id).map(|entry| entry.info)
    }

    /// List all live sessions (for the panel's tab strip / board affordance).
    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        let sessions = self.lock_sessions();
        let mut out: Vec<SessionInfo> = sessions.values().map(session_info_snapshot).collect();
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionEntry>> {
        // Poisoned mutex: recover the guard; session map is plain data.
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    // ---- Flight Recorder emission ----------------------------------------

    async fn record_session_open(&self, info: &SessionInfo) {
        // FR-EVT-TERMINAL-SESSION-OPEN
        let payload = json!({
            "type": "terminal_command",
            "fr_event": "FR-EVT-TERMINAL-SESSION-OPEN",
            "session_id": info.session_id,
            "session_type": info.session_type.as_str(),
            "kind": info.kind,
            "swarm_id": info.binding.swarm_id,
            "worktree_id": info.binding.worktree_id,
            "instance_id": info.binding.instance_id,
            "command": "<session-open>",
            "cwd": "",
            "exit_code": 0,
            "duration_ms": 0,
            "timed_out": false,
            "cancelled": false,
            "truncated_bytes": 0,
            "redaction_applied": false,
            "human_consent_obtained": false,
        });
        self.emit(info, FlightRecorderEventType::TerminalCommand, payload)
            .await;
    }

    async fn record_session_close(&self, info: &SessionInfo) {
        // FR-EVT-TERMINAL-SESSION-CLOSE
        let payload = json!({
            "type": "terminal_command",
            "fr_event": "FR-EVT-TERMINAL-SESSION-CLOSE",
            "session_id": info.session_id,
            "session_type": info.session_type.as_str(),
            "kind": info.kind,
            "swarm_id": info.binding.swarm_id,
            "worktree_id": info.binding.worktree_id,
            "instance_id": info.binding.instance_id,
            "command": "<session-close>",
            "cwd": "",
            "exit_code": info.exit_code.unwrap_or(0),
            "duration_ms": 0,
            "timed_out": false,
            "cancelled": false,
            "truncated_bytes": 0,
            "redaction_applied": false,
            "human_consent_obtained": false,
        });
        self.emit(info, FlightRecorderEventType::TerminalCommand, payload)
            .await;
    }

    async fn emit(
        &self,
        info: &SessionInfo,
        event_type: FlightRecorderEventType,
        payload: serde_json::Value,
    ) {
        let trace = Uuid::parse_str(&info.trace_id).unwrap_or_else(|_| Uuid::now_v7());
        let mut event =
            FlightRecorderEvent::new(event_type, FlightRecorderActor::Agent, trace, payload)
                .with_actor_id("terminal_runtime")
                .with_session_span(info.session_id.clone());
        if let Some(swarm) = &info.binding.swarm_id {
            event = event.with_job_id(swarm.clone());
        }
        self.record_terminal_receipt_event(&info.binding, event, "terminal_session_lifecycle")
            .await;
    }

    fn redact_line(&self, line: &str) -> String {
        if self.inner.redaction_enabled {
            self.inner.redactor.redact_chunk(line.as_bytes()).redacted
        } else {
            line.to_owned()
        }
    }

    /// FR-EVT-TERMINAL-COMMAND-EXEC for one AI interactive stdin write or one reported command line. The caller has
    /// taken the secrets out of it; the event is trace-linked to the session.
    async fn record_interactive_command(
        &self,
        session_id: &str,
        trace_id: &str,
        session_type: TerminalSessionType,
        binding: &SessionBinding,
        redacted: &str,
        actor: FlightRecorderActor,
        origin: &str,
    ) {
        let trace = Uuid::parse_str(trace_id).unwrap_or_else(|_| Uuid::now_v7());
        let payload = json!({
            "type": "terminal_command",
            "fr_event": "FR-EVT-TERMINAL-COMMAND-EXEC",
            "session_id": session_id,
            "session_type": session_type.as_str(),
            "command": redacted.trim_end_matches(['\r', '\n']),
            "origin": origin,
            "cwd": "",
            "exit_code": 0,
            "duration_ms": 0,
            "timed_out": false,
            "cancelled": false,
            "truncated_bytes": 0,
            "redaction_applied": self.inner.redaction_enabled,
            "human_consent_obtained": false,
        });
        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::TerminalCommand,
            actor,
            trace,
            payload,
        )
        .with_actor_id("terminal_runtime")
        .with_session_span(session_id.to_string());
        self.record_terminal_receipt_event(binding, event, "terminal_interactive_command")
            .await;
    }

    async fn record_capability_action(
        &self,
        capability_id: &str,
        session_id: &str,
        trace_id: &str,
        binding: &SessionBinding,
        outcome: &str,
    ) {
        let trace = Uuid::parse_str(trace_id).unwrap_or_else(|_| Uuid::now_v7());
        // CapabilityAction payload is validated with exact keys
        // (capability_id, actor_id, job_id, decision_outcome). We thread the
        // session id through job_id so the action stays trace/session-linked.
        let payload = json!({
            "capability_id": capability_id,
            "actor_id": "terminal_runtime",
            "job_id": session_id,
            "decision_outcome": outcome,
        });
        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::CapabilityAction,
            FlightRecorderActor::Agent,
            trace,
            payload,
        )
        .with_actor_id("terminal_runtime")
        .with_capability(capability_id.to_string())
        .with_session_span(session_id.to_string());
        self.record_terminal_receipt_event(binding, event, "terminal_capability_action")
            .await;
    }

    async fn record_terminal_receipt_event(
        &self,
        binding: &SessionBinding,
        event: FlightRecorderEvent,
        context: &'static str,
    ) {
        let event = with_opener(binding, event, context);
        if let Err(err) = self.inner.flight_recorder.record_event(event).await {
            self.inner
                .terminal_receipt_failures
                .fetch_add(1, Ordering::AcqRel);
            tracing::warn!(
                target: "handshake_core::terminal",
                context,
                error = %err,
                "terminal_flight_recorder_receipt_failed"
            );
        }
    }
}

/// The event gets the workspace and the person of `binding`, or else the workspace of the
/// request that records it. A capability action has a closed payload and gets only the workspace.
fn with_opener(
    binding: &SessionBinding,
    mut event: FlightRecorderEvent,
    context: &'static str,
) -> FlightRecorderEvent {
    if let Some(opened_for) = &binding.opened_for {
        event = event.with_wsids(vec![opened_for.workspace_id.as_str().to_owned()]);
        if matches!(event.event_type, FlightRecorderEventType::TerminalCommand) {
            if let Err(error) = opened_for.stamp_json_object(&mut event.payload) {
                tracing::warn!(target: "handshake_core::terminal", context, %error,
                    "terminal event without its person");
            }
        }
    } else if let Some(workspace_id) = crate::storage::surreal::current_record_user_scope()
        .and_then(|scope| scope.workspace_id)
    {
        event = event.with_wsids(vec![workspace_id]);
    }
    event
}

fn session_info_snapshot(entry: &SessionEntry) -> SessionInfo {
    let mut info = entry.info.clone();
    if let Some(pty) = &entry.pty {
        if let Some(code) = pty.exit_code() {
            info.exited = true;
            info.exit_code = Some(code);
        }
    }
    info
}

/// The next piece of a stream, judged together with the ones before it.
fn redact_next(stream: &mut Redacted, redactor: &dyn SecretRedactor, enabled: bool, piece: &[u8]) -> Vec<u8> {
    if enabled {
        stream.next(redactor, piece)
    } else {
        piece.to_vec()
    }
}

/// Output of a background producer.
struct Captured {
    /// The last of it, without secrets.
    kept: Vec<u8>,
    record: Redacted,
    live: Redacted,
}

/// A producer-facing handle for feeding a background stream into a read-only
/// capture session. Cheap to hold; the producer calls [`CaptureSink::feed`] for
/// each chunk and [`CaptureSink::close`] when the stream ends.
///
/// Fan-out per chunk: (1) redact secrets, (2) append to the capture scrollback
/// under a byte cap, (3) broadcast to the relay (Tauri forwarder + board),
/// (4) record a Flight Recorder command-exec event.
pub struct CaptureSink {
    runtime: TerminalRuntime,
    session_id: String,
    trace_id: Uuid,
    tx: broadcast::Sender<SessionOutput>,
    captured: Arc<Mutex<Captured>>,
    binding: SessionBinding,
    redactor: Arc<dyn SecretRedactor>,
    redaction_enabled: bool,
    scrollback_cap: usize,
    /// Set once [`CaptureSink::close`] has run. Guards the [`Drop`] reaper so a
    /// normally-closed sink is not double-removed.
    closed: std::sync::atomic::AtomicBool,
}

impl CaptureSink {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Feed one chunk of a background producer's piped output into the capture
    /// session. Redacts, caps scrollback, fans out to broadcast + FR.
    pub async fn feed(&self, bytes: &[u8]) {
        {
            let mut captured = self.captured.lock().unwrap_or_else(|p| p.into_inner());
            let Captured { kept, record, live } = &mut *captured;
            kept.extend_from_slice(&redact_next(record, &*self.redactor, self.redaction_enabled, bytes));
            let overflow = kept.len().saturating_sub(self.scrollback_cap);
            kept.drain(..overflow);
            let _ = self.tx.send(SessionOutput::Chunk(redact_next(live, &*self.redactor, self.redaction_enabled, bytes)));
        }

        // FR-EVT-TERMINAL-COMMAND-EXEC: every captured background stream chunk
        // is trace-linked so AI background work appears in the Flight Recorder.
        let payload = json!({
            "type": "terminal_command",
            "fr_event": "FR-EVT-TERMINAL-COMMAND-EXEC",
            "session_id": self.session_id,
            "session_type": TerminalSessionType::AiJob.as_str(),
            "swarm_id": self.binding.swarm_id,
            "instance_id": self.binding.instance_id,
            "command": "<captured-output>",
            "cwd": "",
            "exit_code": 0,
            "duration_ms": 0,
            "timed_out": false,
            "cancelled": false,
            "truncated_bytes": 0,
            "redaction_applied": self.redaction_enabled,
            "human_consent_obtained": false,
        });
        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::TerminalCommand,
            FlightRecorderActor::Agent,
            self.trace_id,
            payload,
        )
        .with_actor_id("terminal_capture")
        .with_session_span(self.session_id.clone());
        self.runtime
            .record_terminal_receipt_event(&self.binding, event, "terminal_capture_feed")
            .await;
    }

    /// Close the capture session when the background stream ends. Marks the sink
    /// closed so the [`Drop`] reaper does not also try to remove the (now gone)
    /// session.
    pub async fn close(self, exit_code: i32) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = self.tx.send(SessionOutput::Exit(exit_code));
        let _ = self
            .runtime
            .close_capture_session_from_producer(&self.session_id)
            .await;
    }
}

impl Drop for CaptureSink {
    fn drop(&mut self) {
        // Leak guard (TERM hardening: "session leak -> teardown"): if a producer
        // is dropped WITHOUT awaiting `close()` — task cancellation, a producer
        // panic, or the future being dropped mid-stream — the capture session
        // would otherwise stay in the registry forever and accumulate as an
        // orphaned ghost in the "inspect all background work" panel. Best-effort,
        // synchronous reap: signal exit on the relay and remove the session
        // entry directly, then schedule the async close receipt when possible.
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        // Signal consumers the stream ended abnormally (exit code -1).
        let _ = self.tx.send(SessionOutput::Exit(-1));
        let Some(info) = self.runtime.reap_capture_session(&self.session_id) else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let runtime = self.runtime.clone();
                handle.spawn(async move {
                    runtime.record_session_close(&info).await;
                });
            }
            Err(err) => {
                self.runtime
                    .inner
                    .terminal_receipt_failures
                    .fetch_add(1, Ordering::AcqRel);
                tracing::warn!(
                    target: "handshake_core::terminal",
                    error = %err,
                    session_id = %self.session_id,
                    "terminal_capture_drop_close_receipt_unavailable"
                );
            }
        }
    }
}
