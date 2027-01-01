//! Observable lifecycle events + the [`SwarmEventSink`] abstraction.
//!
//! The coordinator never reaches into the flight recorder directly; it emits
//! typed [`SwarmEvent`]s through a [`SwarmEventSink`]. Production wires a
//! [`FlightRecorderSwarmSink`] that maps each event to a
//! [`crate::flight_recorder::FlightRecorderEvent`]; tests wire a
//! [`RecordingSwarmSink`] that captures events for assertions.
//!
//! ## FR-EVT-SWARM-* registry note
//!
//! The canonical `FrEventId` enum + its JSON manifest live under `.GOV/` and
//! are locked by an alignment test (`tests/fr_event_registry_tests.rs`) that
//! fails CI if the Rust enum and the on-disk manifest drift. This backend wave
//! is constrained to product code only and must not edit `.GOV/`. So the
//! FR-EVT-SWARM-* identifiers are defined here as their own self-contained,
//! round-trippable constant table ([`SwarmFrEventId`]) — the same shape and
//! discipline as `FrEventId` — ready to be folded into the master `FrEventId`
//! enum + `.GOV/` manifest by the governance-owning wave. Until then the
//! production sink stamps the FR-EVT-SWARM-* id into the event payload's
//! `fr_event_id` field so downstream filtering still works.

use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use surrealdb::types::{RecordId, SurrealValue};

use crate::flight_recorder::{FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType};
use crate::storage::surreal::{SurrealSwarmOutboxEvent, SurrealSwarmOutboxPersistOutcome, SurrealSwarmOutboxStore};
use uuid::Uuid;

use super::ids::ModelInstanceId;
use super::resource_scope::ExactResourceScopeAttribution;
use super::state::ModelSessionState;

pub use handshake_swarm_event_ids::SwarmFrEventId;

/// Typed lifecycle event emitted by the coordinator. `Serialize`/`Deserialize`
/// so the rank-4 board forwarder can `app.emit` it to the React operator board as
/// a typed delta (externally-tagged JSON), and tests can round-trip it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SwarmEvent {
    SessionSpawned {
        instance_id: ModelInstanceId,
        parent_session_id: String,
        process_uuid: Uuid,
        swarm_id: Option<String>,
        worktree_id: Option<String>,
    },
    SessionReady {
        instance_id: ModelInstanceId,
    },
    SessionStateChanged {
        instance_id: ModelInstanceId,
        from: ModelSessionState,
        to: ModelSessionState,
    },
    ModelInvocationStarted {
        instance_id: ModelInstanceId,
        trace_id: Uuid,
        run_id: String,
        session_id: String,
        max_tokens: u32,
    },
    ModelInvocationFinished {
        instance_id: ModelInstanceId,
        trace_id: Uuid,
        run_id: String,
        session_id: String,
        outcome: String,
        generated_tokens: u64,
        error: Option<String>,
        /// The same for every attempt to send this end, so that a repeat settles a refusal and a
        /// generation never gets a second end.
        event_id: Uuid,
    },
    SessionCancelled {
        instance_id: ModelInstanceId,
        reason: String,
        /// Stable across cleanup retry so a partial fanout/outbox success is
        /// deduplicated by the durable event ID.
        event_id: Option<Uuid>,
    },
    SessionCompleted {
        instance_id: ModelInstanceId,
        event_id: Option<Uuid>,
    },
    SessionFailed {
        instance_id: ModelInstanceId,
        error: String,
        event_id: Option<Uuid>,
    },
    ResourceAllocated {
        instance_id: ModelInstanceId,
        permits_in_use: usize,
        permits_cap: usize,
    },
    ResourceEvicted {
        instance_id: ModelInstanceId,
        terminal_state: ModelSessionState,
        event_id: Option<Uuid>,
    },
    BreakerTripped {
        signature: String,
        consecutive_failures: u32,
    },
    LeaseExpired {
        instance_id: ModelInstanceId,
        owner: String,
    },
    SpawnRejected {
        instance_id: ModelInstanceId,
        reason: String,
    },
}

impl SwarmEvent {
    /// The identity that an event keeps when it is sent again after a refusal.
    pub fn stable_event_id(&self) -> Option<Uuid> {
        match self {
            Self::SessionCancelled { event_id, .. }
            | Self::SessionCompleted { event_id, .. }
            | Self::SessionFailed { event_id, .. }
            | Self::ResourceEvicted { event_id, .. } => *event_id,
            Self::ModelInvocationFinished { event_id, .. } => Some(*event_id),
            _ => None,
        }
    }

    pub fn fr_event_id(&self) -> SwarmFrEventId {
        match self {
            Self::SessionSpawned { .. } => SwarmFrEventId::SessionSpawned,
            Self::SessionReady { .. } => SwarmFrEventId::SessionReady,
            Self::SessionStateChanged { to, .. } => match to {
                ModelSessionState::Generating => SwarmFrEventId::SessionGenerating,
                ModelSessionState::Ready => SwarmFrEventId::SessionReady,
                ModelSessionState::Completed => SwarmFrEventId::SessionCompleted,
                ModelSessionState::Failed => SwarmFrEventId::SessionFailed,
                ModelSessionState::Cancelled => SwarmFrEventId::SessionCancelled,
                _ => SwarmFrEventId::SessionGenerating,
            },
            Self::ModelInvocationStarted { .. } => SwarmFrEventId::SessionGenerating,
            Self::ModelInvocationFinished { outcome, .. } => match outcome.as_str() {
                "failed" => SwarmFrEventId::SessionFailed,
                "cancelled" | "dropped" => SwarmFrEventId::SessionCancelled,
                _ => SwarmFrEventId::SessionReady,
            },
            Self::SessionCancelled { .. } => SwarmFrEventId::SessionCancelled,
            Self::SessionCompleted { .. } => SwarmFrEventId::SessionCompleted,
            Self::SessionFailed { .. } => SwarmFrEventId::SessionFailed,
            Self::ResourceAllocated { .. } => SwarmFrEventId::ResourceAllocated,
            Self::ResourceEvicted { .. } => SwarmFrEventId::ResourceEvicted,
            Self::BreakerTripped { .. } => SwarmFrEventId::BreakerTripped,
            Self::LeaseExpired { .. } => SwarmFrEventId::LeaseExpired,
            Self::SpawnRejected { .. } => SwarmFrEventId::SpawnRejected,
        }
    }
}

/// Sink the coordinator emits lifecycle events through. Persistence rejection
/// is part of the producer contract: terminal lifecycle producers must observe
/// and propagate a durable-outbox failure instead of logging and continuing as
/// though the terminal record were accepted.
pub trait SwarmEventSink: Send + Sync + 'static {
    fn emit(&self, event: SwarmEvent) -> Result<(), String>;
}

/// Test/diagnostic sink that records every event in order for assertions.
#[derive(Default)]
pub struct RecordingSwarmSink {
    events: Mutex<Vec<SwarmEvent>>,
}

impl RecordingSwarmSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<SwarmEvent> {
        self.events.lock().expect("recording sink poisoned").clone()
    }

    pub fn count_of(&self, id: SwarmFrEventId) -> usize {
        self.events()
            .iter()
            .filter(|e| e.fr_event_id() == id)
            .count()
    }

    pub fn contains(&self, id: SwarmFrEventId) -> bool {
        self.count_of(id) > 0
    }
}

impl SwarmEventSink for RecordingSwarmSink {
    fn emit(&self, event: SwarmEvent) -> Result<(), String> {
        self.events
            .lock()
            .expect("recording sink poisoned")
            .push(event);
        Ok(())
    }
}

/// The time that a stable event id carries. A repeat of the event must be identical, or the outbox
/// refuses it as other content, so this never reads the clock. An id without a time gives the Unix epoch.
fn stable_event_time(event_id: Uuid) -> DateTime<Utc> {
    event_id
        .get_timestamp()
        .and_then(|timestamp| {
            let (seconds, nanos) = timestamp.to_unix();
            DateTime::<Utc>::from_timestamp(i64::try_from(seconds).ok()?, nanos)
        })
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

/// Production sink: maps swarm events to flight-recorder envelopes. The
/// FR-EVT-SWARM-* id is stamped into `payload.fr_event_id` (see registry note
/// at the top of this file). Uses the generic [`FlightRecorderEventType::System`]
/// carrier type until the dedicated swarm variants are folded into the locked
/// `.GOV/` enum, keeping the event structurally valid today.
pub struct FlightRecorderSwarmSink<F>
where
    F: Fn(FlightRecorderEvent) -> Result<(), String> + Send + Sync + 'static,
{
    trace_id: Uuid,
    emit_fn: F,
    resource_scope: Option<ExactResourceScopeAttribution>,
}

impl<F> FlightRecorderSwarmSink<F>
where
    F: Fn(FlightRecorderEvent) -> Result<(), String> + Send + Sync + 'static,
{
    pub fn new(trace_id: Uuid, emit_fn: F) -> Self {
        Self {
            trace_id,
            emit_fn,
            resource_scope: None,
        }
    }

    /// Account-facing production sink. Every emitted payload is stamped with
    /// the exact five-field scope frozen from the durable ModelLaneStore.
    pub fn new_scoped(
        trace_id: Uuid,
        resource_scope: ExactResourceScopeAttribution,
        emit_fn: F,
    ) -> Self {
        Self {
            trace_id,
            emit_fn,
            resource_scope: Some(resource_scope),
        }
    }

    fn build(&self, event: &SwarmEvent) -> Result<FlightRecorderEvent, String> {
        let fr_id = event.fr_event_id().as_str();
        let trace_id = match event {
            SwarmEvent::ModelInvocationStarted { trace_id, .. }
            | SwarmEvent::ModelInvocationFinished { trace_id, .. } => *trace_id,
            _ => self.trace_id,
        };
        let (mut payload, model_id) = match event {
            SwarmEvent::SessionSpawned {
                instance_id,
                parent_session_id,
                process_uuid,
                swarm_id,
                worktree_id,
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "instance": instance_id.instance,
                    "parent_session_id": parent_session_id,
                    "process_uuid": process_uuid.to_string(),
                    "swarm_id": swarm_id,
                    "worktree_id": worktree_id,
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::SessionReady { instance_id }
            | SwarmEvent::SessionCompleted { instance_id, .. } => (
                json!({ "fr_event_id": fr_id, "instance_id": instance_id.to_string() }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::SessionStateChanged {
                instance_id,
                from,
                to,
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "from": from.as_str(),
                    "to": to.as_str(),
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::ModelInvocationStarted {
                instance_id,
                trace_id,
                run_id,
                session_id,
                max_tokens,
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "invocation_event": "started",
                    "instance_id": instance_id.to_string(),
                    "trace_id": trace_id.to_string(),
                    "run_id": run_id,
                    "session_id": session_id,
                    "max_tokens": max_tokens,
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::ModelInvocationFinished {
                instance_id,
                trace_id,
                run_id,
                session_id,
                outcome,
                generated_tokens,
                error,
                ..
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "invocation_event": "finished",
                    "instance_id": instance_id.to_string(),
                    "trace_id": trace_id.to_string(),
                    "run_id": run_id,
                    "session_id": session_id,
                    "outcome": outcome,
                    "generated_tokens": generated_tokens,
                    "error": error,
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::SessionCancelled {
                instance_id,
                reason,
                ..
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "reason": reason,
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::SessionFailed {
                instance_id, error, ..
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "error": error,
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::ResourceAllocated {
                instance_id,
                permits_in_use,
                permits_cap,
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "permits_in_use": permits_in_use,
                    "permits_cap": permits_cap,
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::ResourceEvicted {
                instance_id,
                terminal_state,
                ..
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "terminal_state": terminal_state.as_str(),
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::BreakerTripped {
                signature,
                consecutive_failures,
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "signature": signature,
                    "consecutive_failures": consecutive_failures,
                }),
                None,
            ),
            SwarmEvent::LeaseExpired { instance_id, owner } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "owner": owner,
                }),
                Some(instance_id.model_id.to_string()),
            ),
            SwarmEvent::SpawnRejected {
                instance_id,
                reason,
            } => (
                json!({
                    "fr_event_id": fr_id,
                    "instance_id": instance_id.to_string(),
                    "reason": reason,
                }),
                Some(instance_id.model_id.to_string()),
            ),
        };

        if let Some(resource_scope) = self.resource_scope.as_ref() {
            resource_scope
                .stamp_json_object(&mut payload)
                .map_err(|error| error.to_string())?;
        }

        let mut fr_event = FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::System,
            trace_id,
            payload,
        );
        if let Some(event_id) = event.stable_event_id() {
            fr_event.event_id = event_id;
            fr_event.timestamp = stable_event_time(event_id);
        }
        if let Some(model_id) = model_id {
            fr_event = fr_event.with_model_id(model_id);
        }
        Ok(fr_event)
    }
}

impl<F> SwarmEventSink for FlightRecorderSwarmSink<F>
where
    F: Fn(FlightRecorderEvent) -> Result<(), String> + Send + Sync + 'static,
{
    fn emit(&self, event: SwarmEvent) -> Result<(), String> {
        let fr_event = self.build(&event)?;
        (self.emit_fn)(fr_event)
    }
}

/// rank-3: durable persistence bridge for swarm Flight-Recorder events.
///
/// `SwarmEventSink::emit` (and the `FlightRecorderSwarmSink` closure) is
/// synchronous and fallible, while `FlightRecorder::record_event` is async and
/// fallible. This bridge converts an async persistence rejection into the
/// synchronous producer result after terminal outbox commit acknowledgement:
/// `emit` does a non-blocking `try_send` into a bounded channel, and a spawned
/// drain task records each event into the async recorder (the Flight Recorder).
/// A full channel increments a `dropped` counter so event loss is OBSERVABLE
/// (mirrors the process-ledger overflow counter) rather than silently swallowed.
///
/// Wire it by capturing a clone in the `FlightRecorderSwarmSink` closure:
/// `FlightRecorderSwarmSink::new(trace, move |ev| bridge.emit(ev))`.
#[derive(Clone)]
pub struct DurableSwarmFrBridge {
    tx: tokio::sync::mpsc::Sender<FlightRecorderEvent>,
    terminal_tx: tokio::sync::mpsc::Sender<DurableTerminalCommand>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    flush_tx: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<bool>>,
    accepting: Arc<AtomicBool>,
    terminal_fenced: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    terminal_retry_count: Arc<AtomicU64>,
}

#[derive(Clone)]
pub struct DurableSwarmFrDrain {
    bridge: DurableSwarmFrBridge,
    task: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    drain_failed: Arc<AtomicBool>,
}

impl DurableSwarmFrDrain {
    /// Records the events that wait, within `timeout`, and leaves the bridge open: its producer may still
    /// emit. The worker goes on after the timeout. True: every event so far is recorded, or it is a terminal event
    /// that the recorder refused for good and that stays in the outbox. A bridge that only has the outbox
    /// answers false while rows wait there, although they are stored.
    pub async fn flush_queued(&self, timeout: Duration) -> bool {
        let (done, answer) = tokio::sync::oneshot::channel();
        self.bridge.flush_tx.send(done).is_ok()
            && matches!(tokio::time::timeout(timeout, answer).await, Ok(Ok(true)))
            && self.nothing_lost()
    }

    fn nothing_lost(&self) -> bool {
        !self.drain_failed.load(Ordering::Acquire)
            && !self.bridge.terminal_is_fenced()
            && self.bridge.dropped_count() == 0
    }

    pub async fn drain_and_join(&self, timeout: Duration) -> bool {
        self.bridge.begin_shutdown();
        let mut task = self.task.lock().await;
        let Some(join_handle) = task.as_mut() else {
            return true;
        };
        let joined = match tokio::time::timeout(timeout, join_handle).await {
            Ok(result) => {
                task.take();
                result.is_ok()
            }
            Err(_) => false,
        };
        joined && self.nothing_lost()
    }
}

struct DurableTerminalCommand {
    event: FlightRecorderEvent,
    ack: std::sync::mpsc::SyncSender<Result<(), String>>,
}

impl DurableSwarmFrBridge {

    /// Production bridge backed by the embedded Surreal outbox.
    /// Terminal emit returns success only after its outbox transaction commits.
    pub fn spawn_with_surreal_outbox(
        recorder: std::sync::Arc<dyn crate::flight_recorder::FlightRecorder>,
        outbox: SurrealSwarmOutboxStore,
        capacity: usize,
    ) -> (Self, DurableSwarmFrDrain) {
        let (bridge, task, drain_failed) = Self::spawn_inner(recorder, Some(outbox), capacity);
        let drain = DurableSwarmFrDrain {
            bridge: bridge.clone(),
            task: Arc::new(tokio::sync::Mutex::new(Some(task))),
            drain_failed,
        };
        (bridge, drain)
    }

    /// Degraded production mode when the embedded authority is available but the primary
    /// Flight Recorder is not. Terminal events are still acknowledged only
    /// after an outbox commit and deliberately remain there for a later healthy
    /// startup to deliver; they are never downgraded to stderr-only success.
    pub fn spawn_outbox_only(
        outbox: SurrealSwarmOutboxStore,
        capacity: usize,
    ) -> (Self, DurableSwarmFrDrain) {
        let (bridge, task, drain_failed) =
            Self::spawn_inner(Arc::new(UnavailableFlightRecorder), Some(outbox), capacity);
        let drain = DurableSwarmFrDrain {
            bridge: bridge.clone(),
            task: Arc::new(tokio::sync::Mutex::new(Some(task))),
            drain_failed,
        };
        (bridge, drain)
    }

    fn spawn_inner(
        recorder: std::sync::Arc<dyn crate::flight_recorder::FlightRecorder>,
        outbox: Option<SurrealSwarmOutboxStore>,
        capacity: usize,
    ) -> (
        Self,
        tokio::task::JoinHandle<()>,
        Arc<AtomicBool>,
    ) {
        let capacity = capacity.max(1);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<FlightRecorderEvent>(capacity.max(1));
        let (terminal_tx, mut terminal_rx) =
            tokio::sync::mpsc::channel::<DurableTerminalCommand>(capacity);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let (flush_tx, mut flush_rx) =
            tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<bool>>();
        let accepting = Arc::new(AtomicBool::new(true));
        let terminal_fenced = Arc::new(AtomicBool::new(false));
        let task_terminal_fenced = Arc::clone(&terminal_fenced);
        let terminal_retry_count = Arc::new(AtomicU64::new(0));
        let task_retry_count = Arc::clone(&terminal_retry_count);
        let drain_failed = Arc::new(AtomicBool::new(false));
        let task_drain_failed = Arc::clone(&drain_failed);
        let task = tokio::spawn(async move {
            let mut retry_tick = tokio::time::interval(Duration::from_millis(100));
            // Terminal events that the outbox refused and that no repeat has stored since.
            let mut refused = HashSet::new();
            // Outbox rows that the recorder refused for good. They stay stored, and the next worker
            // of the same scope tries them once more.
            let mut set_aside = HashSet::new();
            let mut flush = None;
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            terminal_rx.close();
                            rx.close();
                            while let Some(command) = terminal_rx.recv().await {
                                persist_and_attempt_terminal(
                                    &recorder,
                                    outbox.as_ref(),
                                    capacity,
                                    command,
                                    &task_retry_count,
                                    &mut refused,
                                    &mut set_aside,
                                    &|| !terminal_rx.is_empty(),
                                ).await;
                            }
                            // The fence may be lifted by now, but these events are not stored.
                            if !refused.is_empty() {
                                task_drain_failed.store(true, Ordering::Release);
                            }
                            while let Some(event) = rx.recv().await {
                                if let Err(error) = recorder.record_event(event).await {
                                    task_drain_failed.store(true, Ordering::Release);
                                    tracing::warn!(
                                        target: "handshake_core::swarm_orchestration",
                                        %error,
                                        "non-terminal swarm Flight Recorder event failed during shutdown drain"
                                    );
                                }
                            }
                            if let Some(outbox) = outbox.as_ref() {
                                loop {
                                    match retry_one_terminal_outbox(
                                        outbox, &recorder, &task_retry_count, &mut set_aside,
                                    ).await {
                                        Ok(Some(_)) => {
                                            task_terminal_fenced.store(false, Ordering::Release);
                                        }
                                        Ok(None) => break,
                                        Err(error) => {
                                            task_drain_failed.store(true, Ordering::Release);
                                            tracing::warn!(
                                                target: "handshake_core::swarm_orchestration",
                                                %error,
                                                "terminal swarm outbox remains pending after shutdown drain"
                                            );
                                            break;
                                        }
                                    }
                                }
                                // A row that can never be delivered is reported with its reason. It does not
                                // fail the shutdown: nothing removes it, so every later one would fail too.
                                match undelivered_terminal_events(outbox).await {
                                    Ok(rows) => for row in rows {
                                        if let Some(reason) = row.undeliverable_reason(&set_aside) {
                                            tracing::error!(
                                                target: "handshake_core::swarm_orchestration",
                                                event_id = %row.event_id,
                                                reason,
                                                "terminal swarm event can never be delivered; it stays in the outbox"
                                            );
                                        } else {
                                            task_drain_failed.store(true, Ordering::Release);
                                            tracing::error!(
                                                target: "handshake_core::swarm_orchestration",
                                                event_id = %row.event_id,
                                                "terminal swarm event is not delivered at shutdown"
                                            );
                                        }
                                    },
                                    Err(error) => {
                                        task_drain_failed.store(true, Ordering::Release);
                                        tracing::warn!(
                                            target: "handshake_core::swarm_orchestration",
                                            %error,
                                            "the terminal swarm outbox was not readable at shutdown"
                                        );
                                    }
                                }
                            }
                            break;
                        }
                    },
                    command = terminal_rx.recv() => if let Some(command) = command {
                        persist_and_attempt_terminal(
                            &recorder,
                            outbox.as_ref(),
                            capacity,
                            command,
                            &task_retry_count,
                            &mut refused,
                            &mut set_aside,
                            &|| !terminal_rx.is_empty() || !rx.is_empty(),
                        ).await;
                    },
                    event = rx.recv() => match event {
                        Some(event) => {
                            if let Err(error) = recorder.record_event(event).await {
                                task_drain_failed.store(true, Ordering::Release);
                                tracing::warn!(
                                    target: "handshake_core::swarm_orchestration",
                                    %error,
                                    "non-terminal swarm Flight Recorder event persistence failed"
                                );
                            }
                        }
                        None => {
                            if terminal_rx.is_closed() { break; }
                        }
                    },
                    Some(done) = flush_rx.recv(), if flush.is_none() => flush = Some(done),
                    // Only while no event waits, so a new one is served before the next row of the outbox.
                    _ = std::future::ready(()),
                        if flush.is_some() && terminal_rx.is_empty() && rx.is_empty() => {
                        let delivered = match outbox.as_ref() {
                            Some(outbox) => retry_one_terminal_outbox(
                                outbox, &recorder, &task_retry_count, &mut set_aside,
                            ).await,
                            None => Ok(None),
                        };
                        if delivered.is_ok() {
                            task_terminal_fenced.store(false, Ordering::Release);
                        }
                        if !matches!(delivered, Ok(Some(_))) {
                            if let Some(done) = flush.take() {
                                let _ = done.send(delivered.is_ok() && refused.is_empty());
                            }
                        }
                    }
                    _ = retry_tick.tick(), if outbox.is_some() => {
                        if let Some(outbox) = outbox.as_ref() {
                            // The fence holds no event: a refused producer has its error and may repeat.
                            // A readable outbox is enough to lift it, also when no row waits.
                            if retry_one_terminal_outbox(
                                outbox, &recorder, &task_retry_count, &mut set_aside,
                            ).await.is_ok() {
                                task_terminal_fenced.store(false, Ordering::Release);
                            }
                        }
                    },
                }
            }
        });
        (
            Self {
                tx,
                terminal_tx,
                shutdown_tx,
                flush_tx,
                accepting,
                terminal_fenced,
                dropped: Arc::new(AtomicU64::new(0)),
                terminal_retry_count,
            },
            task,
            drain_failed,
        )
    }

    /// Synchronous emit for the `FlightRecorderSwarmSink` closure. Terminal
    /// success means the embedded outbox commit was acknowledged; rejection
    /// is returned to the lifecycle producer and fences later terminal writes
    /// until the worker has read the outbox and delivered its next row, if any.
    pub fn emit(&self, event: FlightRecorderEvent) -> Result<(), String> {
        if !self.accepting.load(Ordering::Acquire) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Err("swarm Flight Recorder bridge is not accepting events".to_string());
        }
        if is_terminal_flight_recorder_event(&event) {
            if self.terminal_fenced.load(Ordering::Acquire) {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return Err("terminal swarm Flight Recorder producer is fenced".to_string());
            }
            let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
            let command = DurableTerminalCommand { event, ack: ack_tx };
            if let Err(error) = self.terminal_tx.try_send(command) {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.terminal_fenced.store(true, Ordering::Release);
                return Err(format!(
                    "terminal swarm Flight Recorder spool capacity exhausted; producer fenced: {error}"
                ));
            }
            // The shutdown of the backend emits here from inside the LocalSet of `main`.
            let acknowledgement = crate::storage::block_briefly(|| {
                ack_rx.recv_timeout(Duration::from_secs(5))
            });
            match acknowledgement {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => {
                    self.terminal_fenced.store(true, Ordering::Release);
                    Err(error)
                }
                Err(error) => {
                    self.terminal_fenced.store(true, Ordering::Release);
                    Err(format!(
                        "terminal swarm Flight Recorder durable acknowledgement failed; producer fenced: {error}"
                    ))
                }
            }
        } else if self.tx.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            Err("non-terminal swarm Flight Recorder queue is full".to_string())
        } else {
            Ok(())
        }
    }

    /// Stop new acceptance and ask the owner-held drain task to flush every
    /// queued terminal event before it exits. The app must then await the join
    /// handle under its shutdown deadline.
    pub fn begin_shutdown(&self) {
        if self.accepting.swap(false, Ordering::AcqRel) {
            let _ = self.shutdown_tx.send(true);
        }
    }

    /// Number of FR events dropped because the durable queue was full
    /// (observability — a non-zero value means the recorder cannot keep up).
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn terminal_retry_count(&self) -> u64 {
        self.terminal_retry_count.load(Ordering::Relaxed)
    }

    pub fn terminal_is_fenced(&self) -> bool {
        self.terminal_fenced.load(Ordering::Acquire)
    }
}

struct UnavailableFlightRecorder;

#[async_trait::async_trait]
impl crate::flight_recorder::FlightRecorder for UnavailableFlightRecorder {
    async fn record_event(
        &self,
        _event: FlightRecorderEvent,
    ) -> Result<(), crate::flight_recorder::RecorderError> {
        Err(crate::flight_recorder::RecorderError::SinkError(
            "primary Flight Recorder unavailable; retain embedded outbox row".to_string(),
        ))
    }

    async fn enforce_retention(&self) -> Result<u64, crate::flight_recorder::RecorderError> {
        Ok(0)
    }

    async fn list_events(
        &self,
        _filter: crate::flight_recorder::EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, crate::flight_recorder::RecorderError> {
        Ok(Vec::new())
    }
}

/// Stores the event and acknowledges it. Then it delivers from the oldest waiting row until this
/// event is out, a delivery fails, or `others_wait` says that the worker has other work.
async fn persist_and_attempt_terminal(
    recorder: &Arc<dyn crate::flight_recorder::FlightRecorder>,
    outbox: Option<&SurrealSwarmOutboxStore>,
    capacity: usize,
    command: DurableTerminalCommand,
    retry_count: &AtomicU64,
    refused: &mut HashSet<Uuid>,
    set_aside: &mut HashSet<String>,
    others_wait: &(dyn Fn() -> bool + Sync),
) {
    let DurableTerminalCommand { event, ack } = command;
    if let Some(outbox) = outbox {
        match persist_terminal_outbox(outbox, &event, capacity).await {
            Ok(outcome) => {
                refused.remove(&event.event_id);
                let _ = ack.send(Ok(()));
                if outcome == SurrealSwarmOutboxPersistOutcome::AlreadyCommitted {
                    return;
                }
                let event_id = event.event_id.to_string();
                loop {
                    match retry_one_terminal_outbox(outbox, recorder, retry_count, set_aside).await {
                        Ok(Some(settled)) if settled != event_id && !others_wait() => {}
                        Ok(_) => break,
                        Err(error) => {
                            tracing::warn!(
                                target: "handshake_core::swarm_orchestration",
                                %error,
                                %event_id,
                                "terminal swarm event remains in durable embedded outbox"
                            );
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                refused.insert(event.event_id);
                let _ = ack.send(Err(error));
            }
        }
    } else {
        // Focused test seam: the recorder itself is the durable acknowledgement.
        match recorder.record_event(event).await {
            Ok(()) => {
                let _ = ack.send(Ok(()));
            }
            Err(error) => {
                retry_count.fetch_add(1, Ordering::Relaxed);
                let _ = ack.send(Err(format!(
                    "terminal Flight Recorder persistence failed: {error}"
                )));
            }
        }
    }
}

async fn persist_terminal_outbox(
    outbox: &SurrealSwarmOutboxStore,
    event: &FlightRecorderEvent,
    capacity: usize,
) -> Result<SurrealSwarmOutboxPersistOutcome, String> {
    let event_json = serde_json::to_string(event).map_err(|error| error.to_string())?;
    outbox
        .persist(&event.event_id.to_string(), event_json, capacity)
        .await
        .map_err(|error| error.to_string())
}

/// Delivers the oldest waiting row and returns its id, or `None` when no row waits. An error means
/// that the recorder or the outbox is down: the row stays the oldest one. A row whose content is
/// refused can never be delivered. It is set aside with its reason, so that later rows get out.
async fn retry_one_terminal_outbox(
    outbox: &SurrealSwarmOutboxStore,
    recorder: &Arc<dyn crate::flight_recorder::FlightRecorder>,
    retry_count: &AtomicU64,
    set_aside: &mut HashSet<String>,
) -> Result<Option<String>, String> {
    use crate::flight_recorder::RecorderError;

    let Some(row) = next_terminal_row(outbox, set_aside).await? else {
        return Ok(None);
    };
    let event_id = row.event_id.clone();
    let recorded = match serde_json::from_str::<FlightRecorderEvent>(&row.event_json) {
        Ok(event) if event.event_id.to_string() == event_id => {
            let recorded_id = event.event_id;
            // The recorder may write later. The outbox row is the only safe copy until then.
            match recorder.record_event(event).await {
                Ok(()) => recorder.confirm_recorded(recorded_id).await,
                failed => failed,
            }
        }
        Ok(_) => Err(RecorderError::InvalidEvent(
            "embedded swarm outbox event identity mismatch".to_string(),
        )),
        Err(error) => Err(RecorderError::InvalidEvent(error.to_string())),
    };
    let Err(error) = recorded else {
        outbox.mark_delivered(&row).await.map_err(|error| error.to_string())?;
        return Ok(Some(event_id));
    };
    retry_count.fetch_add(1, Ordering::Relaxed);
    let refused = matches!(error, RecorderError::InvalidEvent(_));
    if refused {
        tracing::error!(
            target: "handshake_core::swarm_orchestration",
            %error,
            %event_id,
            "terminal swarm event is refused for good; it stays in the outbox and later events pass it"
        );
        set_aside.insert(event_id.clone());
    }
    outbox
        .record_failure(&row, &error.to_string())
        .await
        .map_err(|update_error| update_error.to_string())?;
    if refused { Ok(Some(event_id)) } else { Err(error.to_string()) }
}

#[derive(SurrealValue)]
struct TerminalRowBindings {
    set_aside: Vec<String>,
    owner_account_id: String,
    actor_principal_id: String,
    access_space_id: String,
    workspace_id: String,
}

impl TerminalRowBindings {
    fn new(scope: &ExactResourceScopeAttribution, set_aside: &HashSet<String>) -> Self {
        Self {
            set_aside: set_aside.iter().cloned().collect(),
            owner_account_id: scope.owner_account_id.as_uuid().to_string(),
            actor_principal_id: scope.actor_principal_id.as_uuid().to_string(),
            access_space_id: scope.access_space_id.as_uuid().to_string(),
            workspace_id: scope.workspace_id.as_str().to_owned(),
        }
    }
}

#[derive(SurrealValue)]
struct TerminalRow {
    id: RecordId,
    event_id: String,
    event_json: String,
}

#[derive(SurrealValue)]
struct UndeliveredTerminalEvent {
    event_id: String,
    last_error: Option<String>,
    receipt_matches: bool,
}

impl UndeliveredTerminalEvent {
    /// Why no delivery can ever succeed, or `None` when the event can still be delivered.
    fn undeliverable_reason(&self, set_aside: &HashSet<String>) -> Option<&str> {
        if !self.receipt_matches {
            Some("its ledger receipt belongs to another scope or source")
        } else if set_aside.contains(&self.event_id) {
            Some(self.last_error.as_deref().unwrap_or("the recorder refused its content"))
        } else {
            None
        }
    }
}

/// `SurrealSwarmOutboxStore::next_pending` without the rows that are set aside.
const NEXT_TERMINAL_ROW: &str = "\
SELECT id, event_id, event_json, created_at FROM swarm_terminal_event_outbox \
WHERE owner_account_id = $owner_account_id \
  AND actor_principal_id = $actor_principal_id \
  AND access_space_id = $access_space_id \
  AND workspace_id = $workspace_id \
  AND storage_authority = 'embedded_surrealdb' \
  AND event_ledger_event_id.owner_account_id = $owner_account_id \
  AND event_ledger_event_id.actor_principal_id = $actor_principal_id \
  AND event_ledger_event_id.authenticated_session_id = authenticated_session_id \
  AND event_ledger_event_id.access_space_id = $access_space_id \
  AND event_ledger_event_id.workspace_id = $workspace_id \
  AND event_ledger_event_id.source_component = 'swarm_terminal_outbox' \
  AND event_ledger_event_id.aggregate_type = 'swarm_terminal_event' \
  AND event_id NOT IN $set_aside \
ORDER BY created_at ASC, event_id ASC LIMIT 1;";

/// Every row of this person in the space and workspace, of any login. `receipt_matches` is the
/// condition of `NEXT_TERMINAL_ROW` on the receipt.
const UNDELIVERED_TERMINAL_ROWS: &str = "\
SELECT event_id, last_error, created_at, \
  (event_ledger_event_id.owner_account_id = $owner_account_id \
  AND event_ledger_event_id.actor_principal_id = $actor_principal_id \
  AND event_ledger_event_id.authenticated_session_id = authenticated_session_id \
  AND event_ledger_event_id.access_space_id = $access_space_id \
  AND event_ledger_event_id.workspace_id = $workspace_id \
  AND event_ledger_event_id.source_component = 'swarm_terminal_outbox' \
  AND event_ledger_event_id.aggregate_type = 'swarm_terminal_event') AS receipt_matches \
FROM swarm_terminal_event_outbox \
WHERE owner_account_id = $owner_account_id \
  AND actor_principal_id = $actor_principal_id \
  AND access_space_id = $access_space_id \
  AND workspace_id = $workspace_id \
ORDER BY created_at ASC, event_id ASC;";

async fn next_terminal_row(
    outbox: &SurrealSwarmOutboxStore,
    set_aside: &HashSet<String>,
) -> Result<Option<SurrealSwarmOutboxEvent>, String> {
    let head = outbox.next_pending().await.map_err(|error| error.to_string())?;
    match head {
        Some(row) if set_aside.contains(&row.event_id) => {}
        head => return Ok(head),
    }
    let (storage, scope) = outbox.storage_and_scope();
    let bindings = TerminalRowBindings::new(scope, set_aside);
    let rows = storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database.query_values::<TerminalRow, _>(NEXT_TERMINAL_ROW, bindings).await
            })
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(rows.into_iter().next().map(|row| SurrealSwarmOutboxEvent {
        record: row.id,
        event_id: row.event_id,
        event_json: row.event_json,
    }))
}

/// All events of this person in the space and workspace that are still in the outbox, oldest first.
async fn undelivered_terminal_events(
    outbox: &SurrealSwarmOutboxStore,
) -> Result<Vec<UndeliveredTerminalEvent>, String> {
    outbox.prepare().await.map_err(|error| error.to_string())?;
    let (storage, scope) = outbox.storage_and_scope();
    let bindings = TerminalRowBindings::new(scope, &HashSet::new());
    storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<UndeliveredTerminalEvent, _>(UNDELIVERED_TERMINAL_ROWS, bindings)
                    .await
            })
        })
        .await
        .map_err(|error| error.to_string())
}

fn is_terminal_flight_recorder_event(event: &FlightRecorderEvent) -> bool {
    event.event_type == FlightRecorderEventType::LlmInference
        || event
            .payload
            .get("invocation_event")
            .and_then(|value| value.as_str())
            == Some("finished")
        || event
            .payload
            .get("fr_event_id")
            .and_then(|value| value.as_str())
            .is_some_and(|id| {
                matches!(
                    id,
                    "FR-EVT-SWARM-SESSION-CANCELLED"
                        | "FR-EVT-SWARM-SESSION-COMPLETED"
                        | "FR-EVT-SWARM-SESSION-FAILED"
                        | "FR-EVT-SWARM-RESOURCE-EVICTED"
                )
            })
}

/// rank-4: live-update broadcast source for the operator board. Implements
/// `SwarmEventSink` by re-publishing each `SwarmEvent` into a `tokio::broadcast`
/// channel; the Tauri layer subscribes and forwards to `app.emit("swarm://event")`
/// so the React board updates IN PLACE (replacing the 1500ms poll). A slow
/// subscriber observes `RecvError::Lagged` and full-snapshot reconciles, which
/// guards against silent board drift (the Vibe-Kanban snapshot+live-deltas shape).
pub struct BroadcastSwarmSink {
    tx: tokio::sync::broadcast::Sender<SwarmEvent>,
}

impl BroadcastSwarmSink {
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = tokio::sync::broadcast::channel(capacity.max(1));
        Self { tx }
    }

    /// Subscribe to the live `SwarmEvent` stream (the Tauri forwarder / tests).
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SwarmEvent> {
        self.tx.subscribe()
    }

    /// Current live subscriber count (0 = no board open; emit is a cheap no-op).
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

impl SwarmEventSink for BroadcastSwarmSink {
    fn emit(&self, event: SwarmEvent) -> Result<(), String> {
        // `send` errors only when there are no receivers (no board open) — fine.
        // A full ring drops the OLDEST for slow receivers, who see Lagged and
        // reconcile. Never blocks the coordinator.
        let _ = self.tx.send(event);
        Ok(())
    }
}

/// Composes multiple `SwarmEventSink`s so one coordinator drives BOTH durable
/// Flight-Recorder persistence AND the live board broadcast (and any future sink)
/// from a single emit. Every child gets the event, also after another one refused it; the first
/// refusal is returned. An event that is repeated after a refusal therefore reaches the other
/// children again; a child that must not act twice recognizes it by [`SwarmEvent::stable_event_id`].
pub struct FanoutSwarmSink {
    sinks: Vec<std::sync::Arc<dyn SwarmEventSink>>,
}

impl FanoutSwarmSink {
    pub fn new(sinks: Vec<std::sync::Arc<dyn SwarmEventSink>>) -> Self {
        Self { sinks }
    }
}

impl SwarmEventSink for FanoutSwarmSink {
    fn emit(&self, event: SwarmEvent) -> Result<(), String> {
        let mut result = Ok(());
        for sink in &self.sinks {
            result = result.and(sink.emit(event.clone()));
        }
        result
    }
}
