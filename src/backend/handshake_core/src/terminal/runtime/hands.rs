//! Who types in the terminal of a model: the model, or a person who took it over.
//!
//! Every change of hands has a number, its turn, and holds only once the Flight Recorder has it. What a person types
//! names the turn it was typed in, so a key of an earlier turn reaches nobody. While hands change, nobody types.

use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::json;
use uuid::Uuid;

use super::{SessionInfo, SessionKind, TerminalRuntime};
use crate::flight_recorder::{FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType, RecorderError};
use crate::terminal::pty::{PtyError, PtySession};
use crate::terminal::session::TerminalSessionType;
use crate::terminal::stream::{redact_new, LOOK_BACK};

/// The sign-in that holds a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Login {
    pub account_id: String,
    pub principal_id: String,
    pub session_id: String,
}

/// Why the model got its terminal back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Returned {
    GivenBack,
    SignedOut,
    /// The app of the holder stopped reading the terminal.
    NotRead,
    RightWithdrawn,
    TerminalClosed,
}

impl Returned {
    fn as_str(self) -> &'static str {
        match self {
            Self::GivenBack => "given_back",
            Self::SignedOut => "signed_out",
            Self::NotRead => "not_read",
            Self::RightWithdrawn => "right_withdrawn",
            Self::TerminalClosed => "terminal_closed",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Held {
    /// `None` is the model.
    pub holder: Option<Login>,
    /// Goes up with every change.
    pub turn: u64,
    /// The event of the last change.
    pub record: Option<Uuid>,
    /// A change is under way.
    changing: bool,
    /// The terminal was closed.
    ended: bool,
    /// The holder stopped; only the record of it is missing.
    pub returning: Option<Returned>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HandsError {
    #[error("the terminal has changed hands")]
    NotYourTurn,
    #[error("the change of hands could not be recorded: {0}")]
    NotRecorded(String),
    #[error(transparent)]
    Pty(#[from] PtyError),
}

pub(crate) struct Hands {
    held: Mutex<Held>,
    /// Held from the look at the hands until the bytes are written, so a change waits for a write under way.
    writing: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Default for Hands {
    fn default() -> Self {
        let held = Held { holder: None, turn: 1, record: None, changing: false, ended: false, returning: None };
        Self { held: Mutex::new(held), writing: Mutex::new(()) }
    }
}

impl Hands {
    pub fn held(&self) -> Held {
        lock(&self.held).clone()
    }

    /// Types for the model. Blocks while the program does not read.
    pub fn model_types(&self, pty: &PtySession, bytes: &[u8]) -> Result<(), HandsError> {
        self.write(pty, bytes, |held| held.holder.is_none())
    }

    /// Types for the sign-in that has the terminal in this turn. Blocks while the program does not read.
    pub fn holder_types(&self, pty: &PtySession, login: &str, turn: u64, bytes: &[u8]) -> Result<(), HandsError> {
        self.write(pty, bytes, |held| held.returning.is_none() && held.is_of(login, turn))
    }

    fn write(&self, pty: &PtySession, bytes: &[u8], may: impl Fn(&Held) -> bool) -> Result<(), HandsError> {
        let _writing = lock(&self.writing);
        let allowed = {
            let held = lock(&self.held);
            !held.changing && !held.ended && may(&held)
        };
        if !allowed {
            return Err(HandsError::NotYourTurn);
        }
        Ok(pty.write_stdin(bytes)?)
    }
}

impl Held {
    pub fn is_of(&self, login: &str, turn: u64) -> bool {
        self.turn == turn && self.holder.as_ref().is_some_and(|holder| holder.session_id == login)
    }
}

/// The terminal of a model with everything its watchers need.
#[derive(Clone)]
pub(crate) struct ModelSession {
    pub info: SessionInfo,
    pub pty: Arc<PtySession>,
    pub hands: Arc<Hands>,
    pub size: (u16, u16),
}

impl TerminalRuntime {
    /// The terminals in which a model works for this workspace. One without a workspace is shown to nobody.
    pub(crate) fn model_sessions(&self, workspace_id: &str) -> Vec<ModelSession> {
        let mut found: Vec<ModelSession> = self
            .lock_sessions()
            .values()
            .filter(|entry| {
                entry.info.kind == SessionKind::Interactive
                    && entry.info.session_type == TerminalSessionType::AiJob
                    && entry
                        .info
                        .binding
                        .opened_for
                        .as_ref()
                        .is_some_and(|opened_for| opened_for.workspace_id.as_str() == workspace_id)
            })
            .filter_map(|entry| {
                Some(ModelSession {
                    info: super::session_info_snapshot(entry),
                    pty: entry.pty.clone()?,
                    hands: Arc::clone(&entry.hands),
                    size: entry.size,
                })
            })
            .collect();
        found.sort_by(|a, b| a.info.session_id.cmp(&b.info.session_id));
        found
    }

    /// The model stops typing at once; `login` has the terminal when this returns. Runs to its end also when the
    /// caller stops waiting for it.
    pub(crate) async fn take_over(&self, session: &ModelSession, login: Login, turn: u64) -> Result<Held, HandsError> {
        {
            let mut held = lock(&session.hands.held);
            if held.changing || held.ended || held.holder.is_some() || held.turn != turn {
                return Err(HandsError::NotYourTurn);
            }
            held.changing = true;
        }
        self.change(session, Some(login.clone()), login, None).await
    }

    /// The holder stops typing at once, also when the recorder fails; then the model waits for the next try.
    pub(crate) async fn give_back(
        &self,
        session: &ModelSession,
        login: &str,
        turn: u64,
        reason: Returned,
    ) -> Result<Held, HandsError> {
        let (holder, reason) = {
            let mut held = lock(&session.hands.held);
            let holder = held.holder.clone().filter(|_| !held.changing && !held.ended && held.is_of(login, turn));
            let Some(holder) = holder else {
                return Err(HandsError::NotYourTurn);
            };
            held.changing = true;
            (holder, *held.returning.get_or_insert(reason))
        };
        self.change(session, None, holder, Some(reason)).await
    }

    async fn change(
        &self,
        session: &ModelSession,
        next: Option<Login>,
        person: Login,
        returned: Option<Returned>,
    ) -> Result<Held, HandsError> {
        let (runtime, session) = (self.clone(), session.clone());
        let change = tokio::spawn(async move {
            let hands = Arc::clone(&session.hands);
            // What is being written still belongs to the old turn.
            let _ = tokio::task::spawn_blocking(move || drop(lock(&hands.writing))).await;
            let turn = session.hands.held().turn + 1;
            let recorded = runtime.record_hands(&session.info, &person, turn, returned).await;
            let now = {
                let mut held = lock(&session.hands.held);
                held.changing = false;
                held.record = Some(recorded?);
                held.holder = next;
                held.turn = turn;
                held.returning = None;
                held.clone()
            };
            // Closed while the takeover was being recorded: that turn has ended too.
            if now.ended && now.holder.is_some() {
                runtime.record_end(&session.info, &person, turn + 1, Returned::TerminalClosed).await;
            }
            Ok(now)
        });
        change.await.unwrap_or_else(|error| Err(HandsError::NotRecorded(error.to_string())))
    }

    /// The terminal ends. If a person had it, that turn ends with it.
    pub(super) async fn end_hands(&self, info: &SessionInfo, hands: &Hands) {
        let held = {
            let mut held = lock(&hands.held);
            held.ended = true;
            held.clone()
        };
        // A change under way records what it leads to itself.
        if let Some(person) = held.holder.filter(|_| !held.changing) {
            self.record_end(info, &person, held.turn + 1, held.returning.unwrap_or(Returned::TerminalClosed)).await;
        }
    }

    async fn record_end(&self, info: &SessionInfo, person: &Login, turn: u64, reason: Returned) {
        if let Err(error) = self.record_hands(info, person, turn, Some(reason)).await {
            tracing::warn!(target: "handshake_core::terminal", %error, "end of a turn");
        }
    }

    /// FR-EVT-TERMINAL-HANDS. Who had the terminal and why it changed; nothing of what was typed.
    async fn record_hands(
        &self,
        info: &SessionInfo,
        person: &Login,
        turn: u64,
        returned: Option<Returned>,
    ) -> Result<Uuid, HandsError> {
        let payload = json!({
            "type": "terminal_command",
            "fr_event": "FR-EVT-TERMINAL-HANDS",
            "session_id": info.session_id,
            "session_type": info.session_type.as_str(),
            "kind": info.kind,
            "swarm_id": info.binding.swarm_id,
            "worktree_id": info.binding.worktree_id,
            "instance_id": info.binding.instance_id,
            "command": if returned.is_some() { "<hands-given-back>" } else { "<hands-taken-over>" },
            "hands": {
                "turn": turn,
                "holder": if returned.is_some() { "model" } else { "person" },
                "reason": returned.map_or("taken_over", Returned::as_str),
                "person_account_id": person.account_id,
                "person_principal_id": person.principal_id,
                "person_session_id": person.session_id,
            },
            "cwd": "",
            "exit_code": 0,
            "duration_ms": 0,
            "timed_out": false,
            "cancelled": false,
            "truncated_bytes": 0,
            "redaction_applied": false,
            "human_consent_obtained": returned.is_none(),
        });
        // The person took it or gave it back; everything else Handshake did by itself.
        let (actor, actor_id) = match returned {
            None | Some(Returned::GivenBack) => (FlightRecorderActor::Human, person.principal_id.as_str()),
            Some(_) => (FlightRecorderActor::System, "terminal_runtime"),
        };
        let trace = Uuid::parse_str(&info.trace_id).unwrap_or_else(|_| Uuid::now_v7());
        let event = FlightRecorderEvent::new(FlightRecorderEventType::TerminalCommand, actor, trace, payload)
            .with_actor_id(actor_id)
            .with_session_span(info.session_id.clone());
        let event = super::with_opener(&info.binding, event, "terminal_hands");
        let id = event.event_id;
        let recorder = &self.inner.flight_recorder;
        let not_recorded = |error: RecorderError| HandsError::NotRecorded(error.to_string());
        recorder.record_event(event).await.map_err(not_recorded)?;
        // Recording is queued; the terminal changes hands only when the store has it.
        recorder.confirm_recorded(id).await.map_err(not_recorded)?;
        Ok(id)
    }

    /// Output of a model's terminal as a watcher may see it, without secrets. `bytes` are the ones before `next`; what
    /// stood in front of them is judged with them.
    pub(crate) fn for_watchers(&self, pty: &PtySession, bytes: &[u8], next: u64) -> Vec<u8> {
        if !self.inner.redaction_enabled || bytes.is_empty() {
            return bytes.to_vec();
        }
        let start = next - bytes.len() as u64;
        let from = start.saturating_sub(LOOK_BACK as u64);
        let (mut text, end, _) = pty.output_since(from, (start - from) as usize);
        // Old output may have been dropped since `bytes` were read.
        let first = end - text.len() as u64;
        text.truncate(start.saturating_sub(first) as usize);
        let new = text.len();
        text.extend_from_slice(bytes);
        redact_new(&*self.inner.redactor, &text, new, start == new as u64)
    }
}
