use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::kernel::{KernelActor, KernelEvent, KernelEventType, NewKernelEvent};
use crate::storage::surreal::{current_record_user_scope, with_current_record_user_scope};
use crate::storage::{Database, StorageResult};
use crate::swarm_orchestration::resource_scope::ResourceScopeQuery;

use super::{
    EventFilter, FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
    RecorderError,
};

const TERMINAL_AGGREGATE_TYPE: &str = "terminal_session";
const TERMINAL_MIRROR_SOURCE: &str = "terminal_event_ledger_mirror";

/// Mirrors canonical terminal Flight Recorder events into the kernel
/// EventLedger while delegating the normal FlightRecorder API to an inner
/// recorder.
///
/// MT-252 needs real durable session receipts for the integrated terminal.
/// The terminal runtime already emits canonical `terminal_command` FR events,
/// so this adapter preserves the existing FR sink and adds durable kernel
/// ledger receipts keyed by terminal session id.
///
/// The receipt is written in the background, so the terminal does not wait for the ledger and no
/// command fails because of it. A receipt that is not written is logged as an error.
pub struct EventLedgerFlightRecorderMirror {
    inner: Arc<dyn FlightRecorder>,
    event_sink: Arc<dyn KernelEventSink>,
}

impl EventLedgerFlightRecorderMirror {
    pub fn new(inner: Arc<dyn FlightRecorder>, database: Arc<dyn Database>) -> Self {
        Self::new_with_event_sink(inner, Arc::new(DatabaseKernelEventSink { database }))
    }

    fn new_with_event_sink(
        inner: Arc<dyn FlightRecorder>,
        event_sink: Arc<dyn KernelEventSink>,
    ) -> Self {
        Self { inner, event_sink }
    }

    /// A new task does not inherit the login of a request, so it is carried on: the ledger decides
    /// with the rights of that login whether it takes the receipt.
    fn mirror_in_background(&self, event: FlightRecorderEvent) {
        let event_sink = Arc::clone(&self.event_sink);
        let login = current_record_user_scope();
        tokio::spawn(async move {
            let append = Self::mirror_terminal_event(event_sink.as_ref(), &event);
            let mirrored = match login {
                Some(login) => with_current_record_user_scope(login, append).await,
                None => append.await,
            };
            match mirrored {
                Ok(receipt) => tracing::info!(
                    target: "handshake_core::flight_recorder",
                    event_id = %event.event_id,
                    receipt_event_id = %receipt.event_id,
                    terminal_session_id = %receipt.aggregate_id,
                    "terminal event mirrored to the EventLedger"
                ),
                Err(error) => tracing::error!(
                    target: "handshake_core::flight_recorder",
                    event_id = %event.event_id,
                    %error,
                    "a terminal event has no EventLedger receipt"
                ),
            }
        });
    }

    async fn mirror_terminal_event(
        event_sink: &dyn KernelEventSink,
        event: &FlightRecorderEvent,
    ) -> Result<KernelEvent, RecorderError> {
        let session_id = terminal_session_id(event).ok_or_else(|| {
            RecorderError::InvalidEvent(
                "terminal EventLedger mirror requires session_id".to_string(),
            )
        })?;
        let kernel_task_run_id = terminal_task_run_id(event, &session_id);
        let fr_event = payload_string(&event.payload, "fr_event")
            .unwrap_or_else(|| event.event_type.to_string());
        let payload = json!({
            "event_type": KernelEventType::FlightRecorderMirrorRecorded.as_str(),
            "receipt_kind": "terminal_flight_recorder_mirror",
            "fr_event": fr_event,
            "fr_event_id": event.event_id.to_string(),
            "fr_event_type": event.event_type.to_string(),
            "trace_id": event.trace_id.to_string(),
            "terminal_session_id": session_id,
            "actor_kind": event.actor.to_string(),
            "actor_id": event.actor_id,
            "source_component": TERMINAL_MIRROR_SOURCE,
            "payload": event.payload,
        });

        let kernel_event = NewKernelEvent::builder(
            kernel_task_run_id,
            session_id.clone(),
            KernelEventType::FlightRecorderMirrorRecorded,
            kernel_actor(event),
        )
        .aggregate(TERMINAL_AGGREGATE_TYPE, session_id)
        .idempotency_key(format!("terminal-fr-mirror:{}", event.event_id))
        .source_component(TERMINAL_MIRROR_SOURCE)
        .correlation_id(event.trace_id.to_string())
        .payload(payload)
        .build()
        .map_err(|err| RecorderError::InvalidEvent(err.to_string()))?;

        event_sink
            .append_kernel_event(kernel_event)
            .await
            .map_err(|err| {
                RecorderError::SinkError(format!(
                    "terminal EventLedger mirror append failed: {err}"
                ))
            })
    }
}

#[async_trait]
trait KernelEventSink: Send + Sync {
    async fn append_kernel_event(&self, event: NewKernelEvent) -> StorageResult<KernelEvent>;
}

struct DatabaseKernelEventSink {
    database: Arc<dyn Database>,
}

#[async_trait]
impl KernelEventSink for DatabaseKernelEventSink {
    async fn append_kernel_event(&self, event: NewKernelEvent) -> StorageResult<KernelEvent> {
        self.database.append_kernel_event(event).await
    }
}

#[async_trait]
impl FlightRecorder for EventLedgerFlightRecorderMirror {
    async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
        event.validate()?;
        if event.event_type != FlightRecorderEventType::TerminalCommand {
            return self.inner.record_event(event).await;
        }
        self.inner.record_event(event.clone()).await?;
        self.mirror_in_background(event);
        Ok(())
    }

    fn recorder_store(&self) -> Option<super::surreal::SurrealFlightRecorder> {
        self.inner.recorder_store()
    }

    async fn delete_workspace_events(&self, workspace_id: &str) -> Result<u64, RecorderError> {
        self.inner.delete_workspace_events(workspace_id).await
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        self.inner.enforce_retention().await
    }

    async fn list_events(
        &self,
        filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.inner.list_events(filter).await
    }

    async fn list_session_scoped_events(
        &self,
        session_id: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.inner
            .list_session_scoped_events(session_id, from, to)
            .await
    }

    async fn list_session_events_for_scope(
        &self,
        session_id: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        scope: ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.inner
            .list_session_events_for_scope(session_id, from, to, scope)
            .await
    }

    async fn list_resource_scoped_events(
        &self,
        scope: ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.inner.list_resource_scoped_events(scope).await
    }
}

fn terminal_session_id(event: &FlightRecorderEvent) -> Option<String> {
    event
        .session_span_id
        .clone()
        .or_else(|| payload_string(&event.payload, "session_id"))
        .filter(|value| !value.trim().is_empty())
}

fn terminal_task_run_id(event: &FlightRecorderEvent, session_id: &str) -> String {
    event
        .job_id
        .clone()
        .or_else(|| payload_string(&event.payload, "job_id"))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("KTR-TERMINAL-{session_id}"))
}

fn payload_string(payload: &Value, key: &str) -> Option<String> {
    payload
        .as_object()
        .and_then(|object| object.get(key))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn kernel_actor(event: &FlightRecorderEvent) -> KernelActor {
    match event.actor {
        FlightRecorderActor::Human => KernelActor::Operator(event.actor_id.clone()),
        FlightRecorderActor::Agent | FlightRecorderActor::System => {
            KernelActor::System(event.actor_id.clone())
        }
    }
}
