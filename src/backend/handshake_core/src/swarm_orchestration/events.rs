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
    /// Spawn the drain task against `recorder` and return the bridge plus the
    /// drain `JoinHandle` (hold it for the bridge's lifetime; it ends when every
    /// bridge clone is dropped, closing the channel). `capacity` bounds the
    /// in-flight queue; overflow is counted, never blocking the emitter.
    #[cfg(test)]
    pub fn spawn(
        recorder: std::sync::Arc<dyn crate::flight_recorder::FlightRecorder>,
        capacity: usize,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (bridge, task, _) = Self::spawn_inner(recorder, None, capacity);
        (bridge, task)
    }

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
                                #[cfg(feature = "test-utils")]
                                let proof_event_id = event.event_id;
                                if let Err(error) = recorder.record_event(event).await {
                                    task_drain_failed.store(true, Ordering::Release);
                                    #[cfg(feature = "test-utils")]
                                    if let Some(control) = recorder.recorder_proof_control() {
                                        control.swarm_failure_observed(proof_event_id);
                                    }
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
                            #[cfg(feature = "test-utils")]
                            let proof_event_id = event.event_id;
                            if let Err(error) = recorder.record_event(event).await {
                                task_drain_failed.store(true, Ordering::Release);
                                #[cfg(feature = "test-utils")]
                                if let Some(control) = recorder.recorder_proof_control() {
                                    control.swarm_failure_observed(proof_event_id);
                                }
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn retryable_terminal_events_preserve_their_durable_event_id() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&recorded);
        let sink = FlightRecorderSwarmSink::new(Uuid::now_v7(), move |event| {
            captured.lock().expect("capture poisoned").push(event);
            Ok(())
        });
        let event_id = Uuid::now_v7();
        let event = SwarmEvent::SessionCancelled {
            instance_id: ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 1),
            reason: "retryable terminal event".to_string(),
            event_id: Some(event_id),
        };
        // An id without a time must give a repeatable event as well.
        let timeless = SwarmEvent::ResourceEvicted {
            instance_id: ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 1),
            terminal_state: ModelSessionState::Cancelled,
            event_id: Some(Uuid::new_v4()),
        };
        let finished_id = Uuid::now_v7();
        let finished = SwarmEvent::ModelInvocationFinished {
            instance_id: ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 1),
            trace_id: Uuid::now_v7(),
            run_id: "run-1".to_string(),
            session_id: "session-1".to_string(),
            outcome: "completed".to_string(),
            generated_tokens: 2,
            error: None,
            event_id: finished_id,
        };
        for event in [event, timeless, finished] {
            sink.emit(event.clone()).unwrap();
            std::thread::sleep(Duration::from_millis(5));
            sink.emit(event).unwrap();
        }
        let events = recorded.lock().expect("capture poisoned");
        assert_eq!(events.len(), 6);
        assert!(events[4..].iter().all(|event| event.event_id == finished_id));
        assert!(events[..2].iter().all(|event| event.event_id == event_id));
        let (seconds, nanos) = event_id.get_timestamp().expect("a UUIDv7 has a time").to_unix();
        assert_eq!(u64::try_from(events[0].timestamp.timestamp()), Ok(seconds));
        assert_eq!(events[0].timestamp.timestamp_subsec_nanos(), nanos);
        assert_eq!(events[2].timestamp, DateTime::<Utc>::UNIX_EPOCH);
        for repeat in events.chunks(2) {
            assert_eq!(
                serde_json::to_string(&repeat[0]).unwrap(),
                serde_json::to_string(&repeat[1]).unwrap(),
                "the outbox compares the whole event"
            );
        }
    }

    #[test]
    fn flight_recorder_sink_produces_valid_events() {
        let captured: std::sync::Arc<Mutex<Vec<FlightRecorderEvent>>> =
            std::sync::Arc::new(Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let sink = FlightRecorderSwarmSink::new(Uuid::now_v7(), move |e| {
            cap2.lock().unwrap().push(e);
            Ok(())
        });
        let model_id = crate::model_runtime::ModelId::new_v7();
        let iid = ModelInstanceId::new(model_id, 0);
        sink.emit(SwarmEvent::SessionReady { instance_id: iid });
        let events = captured.lock().unwrap();
        assert_eq!(events.len(), 1);
        events[0]
            .validate()
            .expect("emitted FR event must validate");
        assert_eq!(
            events[0].payload["fr_event_id"],
            "FR-EVT-SWARM-SESSION-READY"
        );
    }

    #[test]
    fn flight_recorder_spawn_payload_carries_grouping_for_replay_search() {
        let captured: std::sync::Arc<Mutex<Vec<FlightRecorderEvent>>> =
            std::sync::Arc::new(Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let sink = FlightRecorderSwarmSink::new(Uuid::now_v7(), move |e| {
            cap2.lock().unwrap().push(e);
            Ok(())
        });
        let model_id = crate::model_runtime::ModelId::new_v7();
        let iid = ModelInstanceId::new(model_id, 4);
        sink.emit(SwarmEvent::SessionSpawned {
            instance_id: iid,
            parent_session_id: "parent-1".to_string(),
            process_uuid: Uuid::now_v7(),
            swarm_id: Some("swarm-alpha".to_string()),
            worktree_id: Some("wt-recovery-1".to_string()),
        });

        let events = captured.lock().unwrap();
        assert_eq!(events.len(), 1);
        events[0]
            .validate()
            .expect("emitted FR event must validate");
        assert_eq!(
            events[0].payload["fr_event_id"],
            "FR-EVT-SWARM-SESSION-SPAWNED"
        );
        assert_eq!(events[0].payload["swarm_id"], "swarm-alpha");
        assert_eq!(events[0].payload["worktree_id"], "wt-recovery-1");
    }

    #[test]
    fn flight_recorder_invocation_uses_call_trace_and_identity_payload() {
        let captured: std::sync::Arc<Mutex<Vec<FlightRecorderEvent>>> =
            std::sync::Arc::new(Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let sink = FlightRecorderSwarmSink::new(Uuid::now_v7(), move |event| {
            cap2.lock().unwrap().push(event);
            Ok(())
        });
        let invocation_trace = Uuid::now_v7();
        let iid = ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 5);
        sink.emit(SwarmEvent::ModelInvocationFinished {
            instance_id: iid,
            trace_id: invocation_trace,
            run_id: "run-1".to_string(),
            session_id: "session-1".to_string(),
            outcome: "failed".to_string(),
            generated_tokens: 2,
            error: Some("provider failed".to_string()),
            event_id: Uuid::now_v7(),
        });

        let events = captured.lock().unwrap();
        assert_eq!(events.len(), 1);
        events[0]
            .validate()
            .expect("invocation FR event must validate");
        assert_eq!(events[0].trace_id, invocation_trace);
        assert_eq!(events[0].payload["trace_id"], invocation_trace.to_string());
        assert_eq!(events[0].payload["run_id"], "run-1");
        assert_eq!(events[0].payload["session_id"], "session-1");
        assert_eq!(events[0].payload["outcome"], "failed");
    }

    /// Deterministic in-process recorder: the bridge contract is recorder-agnostic.
    pub(in crate::swarm_orchestration) struct CollectingRecorder {
        pub(in crate::swarm_orchestration) events: std::sync::Arc<Mutex<Vec<FlightRecorderEvent>>>,
    }

    #[async_trait::async_trait]
    impl crate::flight_recorder::FlightRecorder for CollectingRecorder {
        async fn record_event(
            &self,
            event: FlightRecorderEvent,
        ) -> Result<(), crate::flight_recorder::RecorderError> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }

        async fn enforce_retention(&self) -> Result<u64, crate::flight_recorder::RecorderError> {
            Ok(0)
        }

        async fn list_events(
            &self,
            _filter: crate::flight_recorder::EventFilter,
        ) -> Result<Vec<FlightRecorderEvent>, crate::flight_recorder::RecorderError> {
            Ok(self.events.lock().unwrap().clone())
        }
    }

    struct RecoveringRecorder {
        failures_remaining: AtomicU64,
        events: std::sync::Arc<Mutex<Vec<FlightRecorderEvent>>>,
    }

    #[async_trait::async_trait]
    impl crate::flight_recorder::FlightRecorder for RecoveringRecorder {
        async fn record_event(
            &self,
            event: FlightRecorderEvent,
        ) -> Result<(), crate::flight_recorder::RecorderError> {
            if self
                .failures_remaining
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    if remaining > 0 {
                        Some(remaining - 1)
                    } else {
                        None
                    }
                })
                .is_ok()
            {
                return Err(crate::flight_recorder::RecorderError::SinkError(
                    "injected transient recorder failure".to_string(),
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
        ) -> Result<Vec<FlightRecorderEvent>, crate::flight_recorder::RecorderError> {
            Ok(self.events.lock().unwrap().clone())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn durable_swarm_fr_bridge_records_events_to_recorder() {
        // rank-3: the bridge persists swarm events into the async FlightRecorder
        // from the SYNC sink emit, with an observable dropped counter.
        let collected = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorder: std::sync::Arc<dyn crate::flight_recorder::FlightRecorder> =
            std::sync::Arc::new(CollectingRecorder {
                events: collected.clone(),
            });
        let (bridge, drain) = DurableSwarmFrBridge::spawn(recorder, 64);

        // Wire the bridge into a swarm sink (the production shape) and emit.
        let sink = {
            let b = bridge.clone();
            FlightRecorderSwarmSink::new(Uuid::now_v7(), move |ev| b.emit(ev))
        };
        let iid = ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 1);
        sink.emit(SwarmEvent::SessionReady { instance_id: iid });
        assert_eq!(bridge.dropped_count(), 0, "no drops on a healthy queue");

        // Close every sender so the drain task finishes, then join it.
        drop(sink);
        drop(bridge);
        let _ = drain.await;

        // The swarm event was durably recorded into the recorder.
        let events = collected.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.payload.get("fr_event_id").and_then(|v| v.as_str())
                    == Some("FR-EVT-SWARM-SESSION-READY")),
            "the swarm SessionReady event must be durably recorded; got {} events",
            events.len()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn durable_swarm_fr_bridge_fences_terminal_producer_on_persistence_failure() {
        let collected = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorder: std::sync::Arc<dyn crate::flight_recorder::FlightRecorder> =
            std::sync::Arc::new(RecoveringRecorder {
                failures_remaining: AtomicU64::new(3),
                events: collected.clone(),
            });
        let (bridge, drain) = DurableSwarmFrBridge::spawn(recorder, 1);
        let sink = {
            let bridge = bridge.clone();
            FlightRecorderSwarmSink::new(Uuid::now_v7(), move |event| bridge.emit(event))
        };
        let iid = ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 1);
        let producer_error = sink
            .emit(SwarmEvent::ModelInvocationFinished {
                instance_id: iid,
                trace_id: Uuid::now_v7(),
                run_id: "run-terminal-fence".to_string(),
                session_id: "session-terminal-fence".to_string(),
                outcome: "failed".to_string(),
                generated_tokens: 0,
                error: Some("injected provider failure".to_string()),
                event_id: Uuid::now_v7(),
            })
            .expect_err("terminal persistence rejection must reach the producer");
        assert!(producer_error.contains("persistence failed"));
        assert!(bridge.terminal_is_fenced());
        bridge.begin_shutdown();
        drop(sink);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("terminal bridge drain completes after recorder failure")
            .expect("terminal bridge task joins");

        assert!(bridge.terminal_is_fenced());
        assert_eq!(bridge.terminal_retry_count(), 1);
        assert!(collected.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scoped_swarm_capture_filters_in_storage_and_reauthorizes_all_five_fields(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use super::super::resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId,
            ResourceScopeQuery, WorkspaceScopeRef,
        };
        use crate::flight_recorder::{surreal::SurrealFlightRecorder, EventFilter, FlightRecorder};

        let owner = OwnerAccountId::mint();
        let workspace = WorkspaceScopeRef::new("fr-private").expect("valid workspace scope");
        let attribution = ExactResourceScopeAttribution {
            owner_account_id: owner,
            actor_principal_id: ActorPrincipalId::mint(),
            authenticated_session_id: AuthenticatedSessionRef::mint(),
            access_space_id: AccessSpaceRef::mint(),
            workspace_id: workspace.clone(),
        };
        let captured = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&captured);
        let sink = FlightRecorderSwarmSink::new_scoped(
            Uuid::now_v7(),
            attribution.clone(),
            move |event| {
                capture.lock().expect("capture poisoned").push(event);
                Ok(())
            },
        );
        sink.emit(SwarmEvent::SessionSpawned {
            instance_id: ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 0),
            parent_session_id: "fr-private-parent".to_owned(),
            process_uuid: Uuid::now_v7(),
            swarm_id: Some("fr-private-swarm".to_owned()),
            worktree_id: Some("fr-private-worktree".to_owned()),
        })?;
        let event: FlightRecorderEvent = captured
            .lock()
            .expect("capture poisoned")
            .pop()
            .expect("captured scoped event");
        let stamped: ExactResourceScopeAttribution =
            serde_json::from_value(event.payload.clone())?;
        assert_eq!(stamped, attribution, "all five scope fields survive capture");

        let recorder = SurrealFlightRecorder::new_for_test(7).await?;
        recorder.record_event(event.clone()).await?;
        // Newer events of another account and of another workspace each fill the bounded result
        // window: the owner still sees the own event only when both are filtered in storage.
        for (field, value) in [
            ("owner_account_id", json!(OwnerAccountId::mint())),
            ("workspace_id", json!("fr-private-crowded")),
        ] {
            for _ in 0..200 {
                let mut foreign = event.clone();
                foreign.event_id = Uuid::now_v7();
                foreign.timestamp += chrono::Duration::seconds(1);
                foreign.payload[field] = value.clone();
                recorder.record_event(foreign).await?;
            }
        }
        // Storage matches owner and workspace only; an event without the other scope fields is
        // refused by the exact authorization after the read.
        let mut partial = event.clone();
        partial.event_id = Uuid::now_v7();
        partial
            .payload
            .as_object_mut()
            .expect("event payload object")
            .remove("access_space_id");
        recorder.record_event(partial).await?;

        let foreign_workspace =
            WorkspaceScopeRef::new("fr-private-other").expect("valid workspace scope");
        for (reader, query, visible) in [
            (
                "owner",
                ResourceScopeQuery::for_owner(owner).within_workspace(workspace.clone()),
                true,
            ),
            (
                "other account",
                ResourceScopeQuery::for_owner(OwnerAccountId::mint()).within_workspace(workspace),
                false,
            ),
            (
                "other workspace",
                ResourceScopeQuery::for_owner(owner).within_workspace(foreign_workspace),
                false,
            ),
        ] {
            let events = recorder
                .list_events(EventFilter::for_resource_scope(query))
                .await?;
            let seen = events.iter().map(|event| event.event_id).collect::<Vec<_>>();
            let expected = if visible { vec![event.event_id] } else { Vec::new() };
            assert_eq!(seen, expected, "{reader}");
        }
        Ok(())
    }

    /// The process stopped after the recorder took the oldest terminal event and before its
    /// outbox row was removed. The repeat must be accepted, or no later row is ever delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_event_recorded_before_its_outbox_mark_does_not_hold_later_events(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use super::super::resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId,
            WorkspaceScopeRef,
        };
        use crate::flight_recorder::{surreal::SurrealFlightRecorder, EventFilter, FlightRecorder};

        let scope = ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::mint(),
            actor_principal_id: ActorPrincipalId::mint(),
            authenticated_session_id: AuthenticatedSessionRef::mint(),
            access_space_id: AccessSpaceRef::mint(),
            workspace_id: WorkspaceScopeRef::new("workspace-outbox-repeat")
                .expect("valid workspace scope"),
        };
        let produced = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&produced);
        let sink =
            FlightRecorderSwarmSink::new_scoped(Uuid::now_v7(), scope.clone(), move |event| {
                captured.lock().expect("capture poisoned").push(event);
                Ok(())
            });
        for instance in [1, 2] {
            sink.emit(SwarmEvent::SessionCompleted {
                instance_id: ModelInstanceId::new(
                    crate::model_runtime::ModelId::new_v7(),
                    instance,
                ),
                event_id: Some(Uuid::now_v7()),
            })?;
        }
        let events: Vec<FlightRecorderEvent> =
            produced.lock().expect("capture poisoned").clone();

        let backend = crate::storage::tests::embedded_test_backend().await?;
        let outbox = SurrealSwarmOutboxStore::new_exact(backend.storage.clone(), scope);
        for event in &events {
            outbox
                .persist(&event.event_id.to_string(), serde_json::to_string(event)?, 8)
                .await?;
        }
        let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await?);
        recorder.record_event(events[0].clone()).await?;

        let (bridge, drain) =
            DurableSwarmFrBridge::spawn_with_surreal_outbox(recorder.clone(), outbox.clone(), 8);
        let drained = drain.drain_and_join(Duration::from_secs(30)).await;

        assert!(drained, "the shutdown drain must deliver both terminal events");
        assert_eq!(bridge.terminal_retry_count(), 0, "no delivery may be refused");
        assert_eq!(outbox.next_pending().await?, None, "no outbox row may remain");
        for event in &events {
            let stored = recorder
                .list_events(EventFilter {
                    event_id: Some(event.event_id),
                    ..EventFilter::default()
                })
                .await?;
            assert_eq!(stored.len(), 1, "each terminal event is recorded exactly once");
            assert_eq!(stored[0].payload, event.payload);
        }
        drop((bridge, drain, outbox));
        backend.close_and_remove().await?;
        Ok(())
    }

    /// Takes every event and never gets it into its store.
    struct UnwritingRecorder;

    #[async_trait::async_trait]
    impl crate::flight_recorder::FlightRecorder for UnwritingRecorder {
        async fn record_event(
            &self,
            _event: FlightRecorderEvent,
        ) -> Result<(), crate::flight_recorder::RecorderError> {
            Ok(())
        }

        async fn confirm_recorded(
            &self,
            _event_id: Uuid,
        ) -> Result<(), crate::flight_recorder::RecorderError> {
            Err(crate::flight_recorder::RecorderError::SinkError(
                "injected: the event is not written".to_string(),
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_end_the_store_does_not_have_stays_in_the_outbox() {
        let durable = DurableSwarmEvents::open(Arc::new(UnwritingRecorder)).await;
        let (event_id, event) = session_end(1, "queued but not written");
        durable.sink.emit(event).expect("the event is stored in the outbox");
        assert!(!durable.drain.drain_and_join(Duration::from_secs(30)).await);
        let pending = durable.outbox.next_pending().await.unwrap().expect("the row waits");
        assert_eq!(pending.event_id, event_id.to_string());
        durable.close().await;
    }

    /// Holds every delivery until it is opened.
    struct GatedRecorder {
        open: AtomicBool,
        events: Arc<Mutex<Vec<FlightRecorderEvent>>>,
    }

    #[async_trait::async_trait]
    impl crate::flight_recorder::FlightRecorder for GatedRecorder {
        async fn record_event(
            &self,
            event: FlightRecorderEvent,
        ) -> Result<(), crate::flight_recorder::RecorderError> {
            while !self.open.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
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
        ) -> Result<Vec<FlightRecorderEvent>, crate::flight_recorder::RecorderError> {
            Ok(self.events.lock().unwrap().clone())
        }
    }

    fn terminal_scope() -> ExactResourceScopeAttribution {
        use super::super::resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId,
            WorkspaceScopeRef,
        };
        ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::mint(),
            actor_principal_id: ActorPrincipalId::mint(),
            authenticated_session_id: AuthenticatedSessionRef::mint(),
            access_space_id: AccessSpaceRef::mint(),
            workspace_id: WorkspaceScopeRef::new("workspace-terminal-repeat")
                .expect("valid workspace scope"),
        }
    }

    /// The production sink on a bridge with its own outbox in an isolated database.
    struct DurableSwarmEvents {
        backend: crate::storage::tests::EmbeddedTestBackend,
        outbox: SurrealSwarmOutboxStore,
        bridge: DurableSwarmFrBridge,
        drain: DurableSwarmFrDrain,
        sink: Box<dyn SwarmEventSink>,
    }

    impl DurableSwarmEvents {
        async fn open(recorder: Arc<dyn crate::flight_recorder::FlightRecorder>) -> Self {
            let scope = terminal_scope();
            let backend = crate::storage::tests::embedded_test_backend()
                .await
                .expect("isolated embedded database");
            let outbox =
                SurrealSwarmOutboxStore::new_exact(backend.storage.clone(), scope.clone());
            outbox.prepare().await.expect("prepare the outbox before its worker starts");
            let (bridge, drain) =
                DurableSwarmFrBridge::spawn_with_surreal_outbox(recorder, outbox.clone(), 8);
            let producer = bridge.clone();
            let sink = Box::new(FlightRecorderSwarmSink::new_scoped(
                Uuid::now_v7(),
                scope,
                move |event| producer.emit(event),
            ));
            Self { backend, outbox, bridge, drain, sink }
        }

        /// Whether the producer is free again within ten seconds.
        async fn fence_lifts(&self) -> bool {
            for _ in 0..200 {
                if !self.bridge.terminal_is_fenced() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        }

        async fn close(self) {
            let Self { backend, outbox, bridge, drain, sink } = self;
            drain.drain_and_join(Duration::from_secs(30)).await;
            drop((outbox, bridge, drain, sink));
            backend.close_and_remove().await.expect("close and remove the database");
        }
    }

    /// The end of a session, and the id that every repeat of it keeps.
    fn session_end(instance: u32, reason: &str) -> (Uuid, SwarmEvent) {
        let event_id = Uuid::now_v7();
        let event = SwarmEvent::SessionCancelled {
            instance_id: ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), instance),
            reason: reason.to_string(),
            event_id: Some(event_id),
        };
        (event_id, event)
    }

    fn recorded_ids(events: &Mutex<Vec<FlightRecorderEvent>>) -> Vec<Uuid> {
        events.lock().unwrap().iter().map(|event| event.event_id).collect()
    }

    /// A repeat meets its first event either still in the outbox or already delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repeated_terminal_event_is_accepted_and_stored_once() {
        let undelivered = Arc::new(Mutex::new(Vec::new()));
        let durable = DurableSwarmEvents::open(Arc::new(RecoveringRecorder {
            failures_remaining: AtomicU64::new(u64::MAX),
            events: undelivered.clone(),
        }))
        .await;
        let (event_id, event) = session_end(1, "still queued");
        durable.sink.emit(event.clone()).expect("the first event is stored");
        durable.sink.emit(event).expect("its repeat is the same event");
        assert!(!durable.drain.drain_and_join(Duration::from_secs(30)).await, "nothing was recorded");
        let pending = durable.outbox.next_pending().await.unwrap().expect("one waiting row");
        assert_eq!(pending.event_id, event_id.to_string());
        durable.outbox.mark_delivered(&pending).await.expect("remove that row");
        assert_eq!(durable.outbox.next_pending().await.unwrap(), None, "the repeat added no row");
        assert!(undelivered.lock().unwrap().is_empty());
        durable.close().await;

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let durable = DurableSwarmEvents::open(Arc::new(CollectingRecorder {
            events: recorded.clone(),
        }))
        .await;
        let (event_id, event) = session_end(2, "already delivered");
        durable.sink.emit(event.clone()).expect("the first event is stored");
        durable.sink.emit(event).expect("its repeat is the same event");
        assert!(durable.drain.drain_and_join(Duration::from_secs(30)).await);
        assert_eq!(recorded_ids(&recorded), [event_id], "recorded once");
        durable.close().await;
    }

    /// The producer gives up on an acknowledgement, but the event is stored and delivered later. Then no
    /// row waits, and nothing but the readable outbox can free the producer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_acknowledgement_does_not_block_later_session_ends() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::new(GatedRecorder {
            open: AtomicBool::new(false),
            events: recorded.clone(),
        });
        let durable = DurableSwarmEvents::open(recorder.clone()).await;
        let (first_id, first) = session_end(1, "held at the recorder");
        let (late_id, late) = session_end(2, "acknowledged too late");
        let (next_id, next) = session_end(3, "ends afterwards");

        durable.sink.emit(first).expect("stored before its delivery");
        let error = durable.sink.emit(late.clone()).expect_err("the worker is held");
        assert!(error.contains("acknowledgement failed"), "{error}");
        assert!(durable.bridge.terminal_is_fenced());
        recorder.open.store(true, Ordering::Release);

        assert!(durable.fence_lifts().await, "an outbox without a waiting row frees the producer");
        durable.sink.emit(late).expect("the repeat finds its stored event");
        durable.sink.emit(next).expect("another session can end");
        assert!(durable.drain.drain_and_join(Duration::from_secs(30)).await);
        assert_eq!(durable.bridge.dropped_count(), 0);
        assert_eq!(recorded_ids(&recorded), [first_id, late_id, next_id], "each recorded once");
        durable.close().await;
    }

    /// Other content under a stored id stays refused, and the shutdown reports it as not delivered. It
    /// does not keep other sessions from ending.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_conflicting_terminal_event_stays_refused_without_blocking_other_sessions() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let durable = DurableSwarmEvents::open(Arc::new(CollectingRecorder {
            events: recorded.clone(),
        }))
        .await;
        let (first_id, first) = session_end(1, "first reason");
        let mut conflicting = first.clone();
        let SwarmEvent::SessionCancelled { reason, .. } = &mut conflicting else {
            unreachable!("a cancelled session");
        };
        *reason = "other reason".to_string();
        durable.sink.emit(first).expect("the first event is stored");
        let error = durable.sink.emit(conflicting).expect_err("the id belongs to other content");
        assert!(error.contains("reused for different content"), "{error}");

        assert!(durable.fence_lifts().await, "a refusal blocks no other session");
        let (other_id, other) = session_end(2, "another session");
        durable.sink.emit(other).expect("another session can end");
        assert!(
            !durable.drain.drain_and_join(Duration::from_secs(30)).await,
            "the refused event is not reported as delivered"
        );
        assert_eq!(durable.bridge.dropped_count(), 0, "only the refusal makes the drain fail");
        assert_eq!(recorded_ids(&recorded), [first_id, other_id]);
        assert_eq!(recorded.lock().unwrap()[0].payload["reason"], "first reason");
        durable.close().await;
    }

    /// The outbox refuses one write but stays readable, so the producer is freed and may repeat the
    /// event. The stored repeat settles the refusal: the shutdown reports everything as delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_terminal_event_is_settled_by_its_stored_repeat() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let durable = DurableSwarmEvents::open(Arc::new(CollectingRecorder {
            events: recorded.clone(),
        }))
        .await;
        let (event_id, event) = session_end(1, "refused once");
        durable
            .backend
            .storage
            .test_admin_query(
                "DEFINE EVENT terminal_outbox_refuses_writes ON TABLE swarm_terminal_event_outbox \
                 WHEN $event = 'CREATE' THEN { THROW 'INJECTED_TERMINAL_OUTBOX_REFUSAL'; };"
                    .to_owned(),
            )
            .await
            .expect("make the outbox refuse writes");
        let error = durable.sink.emit(event.clone()).expect_err("the outbox refuses the write");
        assert!(error.contains("outbox storage failed"), "{error}");
        assert!(durable.fence_lifts().await, "the outbox is still readable");
        assert_eq!(durable.outbox.next_pending().await.unwrap(), None, "nothing was stored");

        durable
            .backend
            .storage
            .test_admin_query(
                "REMOVE EVENT terminal_outbox_refuses_writes ON TABLE swarm_terminal_event_outbox;"
                    .to_owned(),
            )
            .await
            .expect("let the outbox accept writes again");
        durable.sink.emit(event).expect("the repeat is stored");
        assert!(
            durable.drain.drain_and_join(Duration::from_secs(30)).await,
            "a settled refusal must not fail the shutdown"
        );
        assert_eq!(durable.bridge.dropped_count(), 0);
        assert_eq!(recorded_ids(&recorded), [event_id], "recorded once");
        durable.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreadable_outbox_keeps_the_terminal_producer_fenced() {
        let durable = DurableSwarmEvents::open(Arc::new(CollectingRecorder {
            events: Arc::new(Mutex::new(Vec::new())),
        }))
        .await;
        durable.backend.storage.shutdown().await.expect("close the database under the worker");
        durable
            .sink
            .emit(session_end(1, "closed database").1)
            .expect_err("a closed database stores nothing");
        // Several passes of the worker, each of which fails to read.
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(durable.bridge.terminal_is_fenced());
        let error = durable
            .sink
            .emit(session_end(2, "still closed").1)
            .expect_err("the producer stays fenced");
        assert!(error.contains("fenced"), "{error}");
        assert!(!durable.drain.drain_and_join(Duration::from_secs(30)).await);
        durable.close().await;
    }

    /// The id of every remaining row, and why it can never be delivered.
    async fn remaining(
        outbox: &SurrealSwarmOutboxStore,
        set_aside: &[String],
    ) -> Vec<(String, Option<String>)> {
        let set_aside = set_aside.iter().cloned().collect();
        let rows = undelivered_terminal_events(outbox).await.expect("read the outbox");
        rows.iter()
            .map(|row| {
                let reason = row.undeliverable_reason(&set_aside).map(str::to_string);
                (row.event_id.clone(), reason)
            })
            .collect()
    }

    /// Is down until the outbox holds `needed`, and refuses the content of `refused`.
    struct SelectiveRecorder {
        outbox: std::sync::OnceLock<SurrealSwarmOutboxStore>,
        needed: Uuid,
        refused: Option<Uuid>,
        events: Arc<Mutex<Vec<FlightRecorderEvent>>>,
    }

    #[async_trait::async_trait]
    impl crate::flight_recorder::FlightRecorder for SelectiveRecorder {
        async fn record_event(
            &self,
            event: FlightRecorderEvent,
        ) -> Result<(), crate::flight_recorder::RecorderError> {
            use crate::flight_recorder::RecorderError;
            let down = |reason: &str| RecorderError::SinkError(reason.to_string());
            let outbox = self.outbox.get().ok_or_else(|| down("the test is not ready"))?;
            let waiting = undelivered_terminal_events(outbox).await.map_err(|error| down(&error))?;
            if !waiting.iter().any(|row| row.event_id == self.needed.to_string()) {
                return Err(down("the needed event is not stored yet"));
            }
            if Some(event.event_id) == self.refused {
                return Err(RecorderError::InvalidEvent("refused by the test".to_string()));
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
        ) -> Result<Vec<FlightRecorderEvent>, crate::flight_recorder::RecorderError> {
            Ok(self.events.lock().unwrap().clone())
        }
    }

    /// The recorder is up again exactly when the second event is stored. The first one still waits
    /// then and goes out first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_terminal_event_is_delivered_before_a_later_one() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let (first_id, first) = session_end(1, "the recorder is down");
        let (second_id, second) = session_end(2, "the recorder is up again");
        let recorder = Arc::new(SelectiveRecorder {
            outbox: Default::default(),
            needed: second_id,
            refused: None,
            events: recorded.clone(),
        });
        let durable = DurableSwarmEvents::open(recorder.clone()).await;
        assert!(recorder.outbox.set(durable.outbox.clone()).is_ok());
        durable.sink.emit(first).expect("the first event is stored");
        durable.sink.emit(second).expect("the second event is stored");
        for _ in 0..200 {
            if recorded_ids(&recorded).len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(recorded_ids(&recorded), [first_id, second_id]);
        assert!(durable.drain.drain_and_join(Duration::from_secs(30)).await);
        durable.close().await;
    }

    /// Neither an unreadable row nor one that the recorder refuses for its content holds back the
    /// rows behind it. Both stay stored with their reason, and they do not fail the shutdown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminal_event_refused_for_good_does_not_hold_back_later_ones() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let (refused_id, refused) = session_end(1, "refused content");
        let (later_id, later) = session_end(2, "good content");
        let recorder = Arc::new(SelectiveRecorder {
            outbox: Default::default(),
            needed: later_id,
            refused: Some(refused_id),
            events: recorded.clone(),
        });
        let durable = DurableSwarmEvents::open(recorder.clone()).await;
        durable.outbox.persist("unreadable", "{}".to_string(), 8).await.expect("store a bad row");
        durable.sink.emit(refused).expect("the refused event is stored");
        durable.sink.emit(later).expect("the later event is stored");
        assert!(recorder.outbox.set(durable.outbox.clone()).is_ok());

        assert!(durable.drain.drain_and_join(Duration::from_secs(30)).await);
        assert_eq!(recorded_ids(&recorded), [later_id]);
        let refused_id = refused_id.to_string();
        let rows = remaining(&durable.outbox, &["unreadable".to_string(), refused_id.clone()]).await;
        let [(first, Some(_)), (second, Some(reason))] = rows.as_slice() else {
            panic!("both rows stay stored with a reason: {rows:?}");
        };
        assert_eq!([first.as_str(), second.as_str()], ["unreadable", refused_id.as_str()]);
        assert!(reason.contains("refused by the test"), "{reason}");
        durable.close().await;
    }

    /// A row that can still be delivered fails the shutdown, also beside one that never can.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_shutdown_fails_for_a_terminal_event_that_can_still_be_delivered() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let durable = DurableSwarmEvents::open(Arc::new(RecoveringRecorder {
            failures_remaining: AtomicU64::new(u64::MAX),
            events: recorded.clone(),
        }))
        .await;
        durable.outbox.persist("unreadable", "{}".to_string(), 8).await.expect("store a bad row");
        let (event_id, event) = session_end(1, "the recorder stays down");
        durable.sink.emit(event).expect("the event is stored");

        assert!(!durable.drain.drain_and_join(Duration::from_secs(30)).await);
        assert!(recorded_ids(&recorded).is_empty());
        let rows = remaining(&durable.outbox, &["unreadable".to_string()]).await;
        let [(first, Some(_)), (second, None)] = rows.as_slice() else {
            panic!("only the second row can still be delivered: {rows:?}");
        };
        assert_eq!([first.as_str(), second.as_str()], ["unreadable", &event_id.to_string()]);
        assert_eq!(durable.bridge.dropped_count(), 0, "only the remaining row fails the drain");
        assert!(!durable.bridge.terminal_is_fenced());
        durable.close().await;
    }

    /// Rows of earlier logins are read, but the receipt has to belong to the login of its row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_receipt_of_another_login_does_not_count_for_a_row_of_an_earlier_login() {
        let durable = DurableSwarmEvents::open(Arc::new(RecoveringRecorder {
            failures_remaining: AtomicU64::new(u64::MAX),
            events: Arc::new(Mutex::new(Vec::new())),
        }))
        .await;
        let storage = &durable.backend.storage;
        let mut earlier = durable.outbox.storage_and_scope().1.clone();
        earlier.authenticated_session_id = super::super::resource_scope::AuthenticatedSessionRef::mint();
        let mut other = earlier.clone();
        other.authenticated_session_id = super::super::resource_scope::AuthenticatedSessionRef::mint();
        for (scope, event_id) in [(&earlier, "earlier"), (&other, "other")] {
            SurrealSwarmOutboxStore::new_exact(storage.clone(), scope.clone())
                .persist(event_id, "{}".to_string(), 8).await.expect("store an event");
        }
        let both = [("earlier".to_string(), None), ("other".to_string(), None)];
        assert_eq!(remaining(&durable.outbox, &[]).await, both, "both can still be delivered");
        // The worker updates the same row after each failed delivery, so this can meet a conflict.
        crate::storage::surreal::retry::retry_transaction_conflicts(
            storage,
            "replace-receipt-of-an-earlier-login".to_string(),
            || storage.test_admin_query(
                "UPDATE swarm_terminal_event_outbox SET event_ledger_event_id = \
                 (SELECT VALUE event_ledger_event_id FROM swarm_terminal_event_outbox \
                 WHERE event_id = 'other')[0] WHERE event_id = 'earlier';".to_string(),
            ),
        )
        .await
        .expect("replace the receipt");
        let pending = durable.outbox.next_pending().await.unwrap().expect("the other event waits");
        assert_eq!(pending.event_id, "other", "no delivery reaches the row with the wrong receipt");
        let rows = remaining(&durable.outbox, &[]).await;
        assert!(
            matches!(rows.as_slice(), [(first, Some(_)), (second, None)] if first == "earlier" && second == "other"),
            "{rows:?}"
        );
        durable.close().await;
    }

    /// No delivery can reach a row whose ledger receipt belongs to another scope. The shutdown
    /// reports it with that reason and does not fail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_shutdown_reports_a_terminal_event_that_no_delivery_can_reach() {
        let durable = DurableSwarmEvents::open(Arc::new(RecoveringRecorder {
            failures_remaining: AtomicU64::new(u64::MAX),
            events: Arc::new(Mutex::new(Vec::new())),
        }))
        .await;
        let (event_id, event) = session_end(1, "its receipt is replaced");
        durable.sink.emit(event).expect("the event is stored");
        SurrealSwarmOutboxStore::new_exact(durable.backend.storage.clone(), terminal_scope())
            .persist("foreign", "{}".to_string(), 8)
            .await
            .expect("store an event of another scope");
        // The worker updates the same row after each failed delivery, so this can meet a conflict.
        let storage = &durable.backend.storage;
        crate::storage::surreal::retry::retry_transaction_conflicts(
            storage,
            format!("replace-receipt-{event_id}"),
            || {
                storage.test_admin_query(format!(
                    "UPDATE swarm_terminal_event_outbox SET event_ledger_event_id = \
                     (SELECT VALUE event_ledger_event_id FROM swarm_terminal_event_outbox \
                     WHERE event_id = 'foreign')[0] WHERE event_id = '{event_id}';"
                ))
            },
        )
        .await
        .expect("replace the receipt");
        assert_eq!(durable.outbox.next_pending().await.unwrap(), None, "no delivery reaches it");

        assert!(durable.drain.drain_and_join(Duration::from_secs(30)).await);
        let rows = remaining(&durable.outbox, &[]).await;
        let [(remaining_id, Some(reason))] = rows.as_slice() else {
            panic!("the row stays stored with a reason: {rows:?}");
        };
        assert_eq!(*remaining_id, event_id.to_string());
        assert!(reason.contains("another scope"), "{reason}");
        durable.close().await;
    }

    struct TestRecordingSink {
        events: std::sync::Arc<Mutex<Vec<SwarmEvent>>>,
    }

    impl SwarmEventSink for TestRecordingSink {
        fn emit(&self, event: SwarmEvent) -> Result<(), String> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    #[tokio::test]
    async fn broadcast_swarm_sink_delivers_to_subscribers() {
        // rank-4: the live board source re-publishes each event to subscribers.
        let sink = BroadcastSwarmSink::new(16);
        let mut rx = sink.subscribe();
        assert_eq!(sink.receiver_count(), 1);
        let iid = ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 1);
        sink.emit(SwarmEvent::SessionReady { instance_id: iid });
        assert_eq!(
            rx.recv().await.expect("subscriber receives the event"),
            SwarmEvent::SessionReady { instance_id: iid }
        );
    }

    #[tokio::test]
    async fn fanout_swarm_sink_emits_to_every_child() {
        // rank-4: one coordinator drives BOTH the live broadcast AND a durable
        // sink from a single emit.
        let broadcast = std::sync::Arc::new(BroadcastSwarmSink::new(16));
        let mut rx = broadcast.subscribe();
        let collected = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recording = std::sync::Arc::new(TestRecordingSink {
            events: collected.clone(),
        });
        let fanout = FanoutSwarmSink::new(vec![broadcast.clone(), recording.clone()]);

        let iid = ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 2);
        fanout.emit(SwarmEvent::SessionReady { instance_id: iid });

        assert_eq!(
            rx.recv().await.expect("broadcast child delivered"),
            SwarmEvent::SessionReady { instance_id: iid }
        );
        assert_eq!(
            collected.lock().unwrap().len(),
            1,
            "the recording child also received the event"
        );
    }

    /// The recorder comes first in production; its refusal must not hide the event from the console.
    #[test]
    fn a_refusing_child_of_the_fanout_does_not_hide_the_event_from_the_others() {
        struct RefusingSink(&'static str);
        impl SwarmEventSink for RefusingSink {
            fn emit(&self, _event: SwarmEvent) -> Result<(), String> {
                Err(self.0.to_string())
            }
        }
        let last = std::sync::Arc::new(RecordingSwarmSink::new());
        let fanout = FanoutSwarmSink::new(vec![
            std::sync::Arc::new(RefusingSink("first")),
            std::sync::Arc::new(RefusingSink("second")),
            last.clone(),
        ]);
        let event = SwarmEvent::SessionReady {
            instance_id: ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 3),
        };
        assert_eq!(fanout.emit(event.clone()), Err("first".to_string()));
        assert_eq!(last.events(), vec![event]);
    }
}
