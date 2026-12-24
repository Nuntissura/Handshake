use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{oneshot, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant as TokioInstant;

use crate::bundles::redactor::SecretRedactor;
use crate::bundles::schemas::RedactionMode;

use super::errors::{McpError, McpResult};
use super::jsonrpc::{
    JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use super::transport::reconnect::{run_connection, ConnectionOwner, Handshake};
use super::transport::{
    DispatchCheck, McpConnectionState, McpLimits, McpQueueHealth, McpTransport, OutboundQueue,
    ReconnectConfig, RequestTicket,
};

/// The protocol version this client offers, and the versions it accepts from a server.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Long enough for a server process to be ended and its stop to be recorded.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(20);

/// Finite bounds and deadlines of one client.
#[derive(Clone, Debug)]
pub struct McpClientConfig {
    pub limits: McpLimits,
    pub reconnect: ReconnectConfig,
    /// The deadline of a request, counted from its admission.
    pub request_timeout: Duration,
}

impl Default for McpClientConfig {
    fn default() -> Self {
        Self {
            limits: McpLimits::default(),
            reconnect: ReconnectConfig::default(),
            request_timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PendingMeta {
    pub started_at: Instant,
    pub method: String,
    pub ctx: Option<super::gate::McpContext>,
    pub tool_name: Option<String>,
    pub capability_id: Option<String>,
}

/// Local observations only; a matched response does not prove process termination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpCallerState {
    Waiting,
    Completed,
    CallerRetired,
    Expired,
    /// The check right before dispatch refused the request.
    Rejected,
    TransportClosed,
    ClientDropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpDispatchState {
    Queued,
    Dispatched,
    NotSent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpCancellationState {
    NotRequested,
    Enqueued,
    EnqueueFailed,
    NotPermittedInitialize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpRemoteObservation {
    Unknown,
    MatchedResponse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct McpCallObservation {
    pub caller: McpCallerState,
    pub dispatch: McpDispatchState,
    pub cancellation: McpCancellationState,
    pub remote: McpRemoteObservation,
}

/// An observation capability for one already-owned call, not a scoped lookup API.
/// After caller retirement, unmatched late responses cannot upgrade Unknown.
/// Dispatch means the request was handed to the transport; it does not establish receipt,
/// remote cancellation or child exit.
#[derive(Clone)]
pub struct McpCallObservationHandle {
    state: Arc<Mutex<McpCallObservation>>,
    ticket: Arc<RequestTicket>,
}

impl McpCallObservationHandle {
    pub fn snapshot(&self) -> McpResult<McpCallObservation> {
        let mut snapshot = *self
            .state
            .lock()
            .map_err(|_| McpError::Transport("request observation lock error".into()))?;
        snapshot.dispatch = if self.ticket.dispatched() {
            McpDispatchState::Dispatched
        } else if self.ticket.abandoned() {
            McpDispatchState::NotSent
        } else {
            McpDispatchState::Queued
        };
        Ok(snapshot)
    }

    fn update(&self, change: impl FnOnce(&mut McpCallObservation)) {
        change(&mut lock(&self.state));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpLifecycleKind {
    AdmissionRejected,
    DispatchRefused,
    Timeout,
    CancelRequested,
    LateResponse,
    ConnectionLost,
    Reconnected,
    CircuitOpen,
}

/// One observable outcome of a request or of the connection. It carries no payload.
#[derive(Clone, Debug)]
pub struct McpLifecycleEvent {
    pub kind: McpLifecycleKind,
    pub method: Option<String>,
    pub request_id: Option<JsonRpcId>,
    pub generation: u64,
    pub detail: Option<&'static str>,
    pub ctx: Option<super::gate::McpContext>,
}

/// Typed state of a client, counted against the work it admitted.
#[derive(Clone, Debug, Serialize)]
pub struct McpClientHealth {
    pub queue: McpQueueHealth,
    pub limits: McpLimits,
    pub request_timeout_ms: u64,
    pub pending: usize,
    pub high_water_pending: usize,
    pub refused_pending: u64,
    /// Written requests that were given up and whose remote outcome is unknown.
    pub unsettled: usize,
    pub late_responses: u64,
    pub timeouts: u64,
    pub cancel_requests: u64,
    pub inbound_refused: u64,
    pub notifications_dropped: u64,
    pub reconnect_attempts: u64,
    pub last_fault: Option<&'static str>,
}

#[derive(Default)]
struct Counters {
    refused_pending: u64,
    late_responses: u64,
    timeouts: u64,
    cancel_requests: u64,
    inbound_refused: u64,
    notifications_dropped: u64,
    reconnect_attempts: u64,
    last_fault: Option<&'static str>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct PendingRequest {
    tx: oneshot::Sender<McpResult<JsonRpcResponse>>,
    meta: Option<PendingMeta>,
    observation: McpCallObservationHandle,
    cancellation_permitted: bool,
    response_observed: bool,
}

struct PendingRequests {
    open: bool,
    high_water: usize,
    entries: HashMap<JsonRpcId, PendingRequest>,
}

impl PendingRequests {
    fn remove_owned(
        &mut self,
        id: &JsonRpcId,
        observation: &McpCallObservationHandle,
    ) -> Option<PendingRequest> {
        if self
            .entries
            .get(id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.observation.state, &observation.state))
        {
            self.entries.remove(id)
        } else {
            None
        }
    }
}

#[async_trait]
pub trait McpDispatcher: Send + Sync {
    /// Runs on the connection, in the order the server sent, so it must not wait.
    fn handle_notification(&self, notification: JsonRpcNotification);
    /// Runs beside the connection, bounded in number and time.
    async fn handle_request(&self, request: JsonRpcRequest) -> JsonRpcResponse;
    /// Runs on the connection before the waiting caller gets the answer, so it must not wait.
    fn handle_response(&self, meta: Option<PendingMeta>, response: &JsonRpcResponse);
    fn handle_lifecycle(&self, _event: &McpLifecycleEvent) {}
}

struct ClientCore {
    config: McpClientConfig,
    queue: Arc<OutboundQueue>,
    dispatcher: Arc<dyn McpDispatcher>,
    pending: Mutex<PendingRequests>,
    unsettled: Mutex<VecDeque<JsonRpcId>>,
    counters: Mutex<Counters>,
    handlers: Arc<Semaphore>,
    notification_window: Mutex<(TokioInstant, usize)>,
    initialize_params: Mutex<Option<Value>>,
    handshake: Mutex<Option<Handshake>>,
    redactor: SecretRedactor,
}

impl ClientCore {
    fn emit(
        &self,
        kind: McpLifecycleKind,
        request_id: Option<JsonRpcId>,
        meta: Option<&PendingMeta>,
        detail: Option<&'static str>,
    ) {
        self.dispatcher.handle_lifecycle(&McpLifecycleEvent {
            kind,
            method: meta.map(|meta| meta.method.clone()),
            request_id,
            generation: self.queue.health().generation,
            detail,
            ctx: meta.and_then(|meta| meta.ctx.clone()),
        });
    }

    fn remember_unsettled(&self, id: JsonRpcId) {
        let mut unsettled = lock(&self.unsettled);
        if unsettled.len() >= self.config.limits.max_unsettled_requests {
            unsettled.pop_front();
        }
        unsettled.push_back(id);
    }

    fn complete(&self, mut response: JsonRpcResponse) {
        let matched = {
            let mut pending = lock(&self.pending);
            pending.entries.get_mut(&response.id).and_then(|entry| {
                if entry.response_observed {
                    return None;
                }
                entry.response_observed = true;
                entry
                    .observation
                    .update(|state| state.remote = McpRemoteObservation::MatchedResponse);
                Some((entry.meta.clone(), entry.observation.clone()))
            })
        };

        let Some((meta, observation)) = matched else {
            let late = {
                let mut unsettled = lock(&self.unsettled);
                let position = unsettled.iter().position(|id| *id == response.id);
                position.and_then(|position| unsettled.remove(position))
            };
            if let Some(id) = late {
                lock(&self.counters).late_responses += 1;
                self.emit(McpLifecycleKind::LateResponse, Some(id), None, None);
            }
            self.dispatcher.handle_response(None, &response);
            return;
        };

        if let Some(meta) = meta.as_ref() {
            if meta.method == "tools/call" {
                self.redact(&mut response);
            }
            if meta.method == "initialize" {
                self.remember_handshake(&response);
            }
        }
        self.dispatcher.handle_response(meta, &response);
        let mut pending = lock(&self.pending);
        if let Some(entry) = pending.remove_owned(&response.id, &observation) {
            // Keep terminal-cause custody under the admission lock until delivery.
            let _ = entry.tx.send(Ok(response));
        }
    }

    fn redact(&self, response: &mut JsonRpcResponse) {
        response.result = response.result.take().map(|value| {
            self.redactor
                .redact_value(
                    &value,
                    RedactionMode::SafeDefault,
                    "mcp/tools_call/result",
                )
                .0
        });
        let Some(error) = response.error.as_mut() else {
            return;
        };
        let (message, _) = self.redactor.redact_value(
            &Value::String(error.message.clone()),
            RedactionMode::SafeDefault,
            "mcp/tools_call/error/message",
        );
        if let Value::String(message) = message {
            error.message = message;
        }
        error.data = error.data.take().map(|value| {
            self.redactor
                .redact_value(
                    &value,
                    RedactionMode::SafeDefault,
                    "mcp/tools_call/error/data",
                )
                .0
        });
    }

    fn remember_handshake(&self, response: &JsonRpcResponse) {
        let Some(result) = response.result.as_ref() else {
            return;
        };
        let version = result.get("protocolVersion").and_then(Value::as_str);
        let (Some(params), Some(version), Some(capabilities)) = (
            lock(&self.initialize_params).clone(),
            version,
            result.get("capabilities"),
        ) else {
            return;
        };
        *lock(&self.handshake) = Some(Handshake {
            params,
            protocol_version: version.to_string(),
            capabilities: capabilities.clone(),
        });
    }

    fn admit_notification(&self) -> bool {
        let window = Duration::from_millis(self.config.limits.notification_window_ms);
        let admitted = {
            let mut current = lock(&self.notification_window);
            if current.0.elapsed() >= window {
                *current = (TokioInstant::now(), 0);
            }
            if current.1 >= self.config.limits.max_notifications_per_window {
                false
            } else {
                current.1 += 1;
                true
            }
        };
        if !admitted {
            lock(&self.counters).notifications_dropped += 1;
        }
        admitted
    }

    fn serve(&self, request: JsonRpcRequest, handlers: &mut JoinSet<()>) {
        let Ok(permit) = Arc::clone(&self.handlers).try_acquire_owned() else {
            lock(&self.counters).inbound_refused += 1;
            let _ = self.queue.push_control(JsonRpcMessage::Response(JsonRpcResponse::err(
                request.id,
                -32000,
                "too many requests are being handled",
                None,
            )));
            return;
        };
        let dispatcher = Arc::clone(&self.dispatcher);
        let queue = Arc::clone(&self.queue);
        let limit = self.config.request_timeout;
        handlers.spawn(async move {
            let _permit = permit;
            let id = request.id.clone();
            let response = tokio::time::timeout(limit, dispatcher.handle_request(request))
                .await
                .unwrap_or_else(|_| {
                    JsonRpcResponse::err(id, -32000, "the request handler timed out", None)
                });
            let _ = queue.push_control(JsonRpcMessage::Response(response));
        });
    }

    /// Ends the entries that `ends` selects, each with the error that says what happened.
    fn settle(
        &self,
        pending: &mut PendingRequests,
        reason: &'static str,
        ends: impl Fn(&PendingRequest) -> bool,
        unsent: impl Fn(String) -> McpError,
    ) {
        let ids = pending
            .entries
            .iter()
            .filter(|(_, entry)| ends(entry))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            let Some(entry) = pending.entries.remove(&id) else {
                continue;
            };
            let ticket = Arc::clone(&entry.observation.ticket);
            let sent = !ticket.abandon();
            if sent && !entry.response_observed {
                self.remember_unsettled(id);
            }
            entry
                .observation
                .update(|state| state.caller = McpCallerState::TransportClosed);
            let error = if sent {
                McpError::OutcomeUnknown(format!(
                    "{reason}; the request was sent and its outcome is unknown"
                ))
            } else {
                unsent(format!("{reason}; nothing was sent"))
            };
            let _ = entry.tx.send(Err(error));
        }
    }

    /// Admission is over: every waiter ends and the sender side is dropped.
    fn retire_all(&self, reason: McpCallerState) {
        let mut pending = lock(&self.pending);
        pending.open = false;
        for (_, entry) in pending.entries.drain() {
            entry.observation.ticket.abandon();
            entry.observation.update(|state| state.caller = reason);
            // Dropping the sender completes the local waiter; remote work remains unknown.
        }
        self.queue.close();
    }
}

impl ConnectionOwner for ClientCore {
    fn inbound(&self, message: JsonRpcMessage, handlers: &mut JoinSet<()>) {
        match message {
            JsonRpcMessage::Response(response) => self.complete(response),
            JsonRpcMessage::Notification(notification) => {
                if self.admit_notification() {
                    self.dispatcher.handle_notification(notification);
                }
            }
            JsonRpcMessage::Request(request) => self.serve(request, handlers),
        }
    }

    fn rejected(&self, id: &JsonRpcId, ticket: &Arc<RequestTicket>, error: McpError) {
        let entry = {
            let mut pending = lock(&self.pending);
            ticket.abandon();
            self.queue.withdraw(ticket);
            if pending
                .entries
                .get(id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.observation.ticket, ticket))
            {
                pending.entries.remove(id)
            } else {
                None
            }
        };
        let Some(entry) = entry else {
            return;
        };
        entry
            .observation
            .update(|state| state.caller = McpCallerState::Rejected);
        self.emit(
            McpLifecycleKind::DispatchRefused,
            Some(id.clone()),
            entry.meta.as_ref(),
            None,
        );
        let _ = entry.tx.send(Err(error));
    }

    fn connection_lost(&self, fault: Option<&'static str>, will_reconnect: bool) {
        let reason = fault.unwrap_or("the connection to the server was lost");
        lock(&self.counters).last_fault = Some(reason);
        {
            let mut pending = lock(&self.pending);
            if will_reconnect {
                self.queue.connection_lost();
                self.settle(
                    &mut pending,
                    reason,
                    |entry| entry.observation.ticket.dispatched(),
                    McpError::Disconnected,
                );
            } else {
                pending.open = false;
                self.queue.close();
                self.settle(&mut pending, reason, |_| true, McpError::Disconnected);
            }
        }
        self.emit(McpLifecycleKind::ConnectionLost, None, None, Some(reason));
    }

    fn connection_restored(&self, attempts: u32) {
        lock(&self.counters).reconnect_attempts += u64::from(attempts);
        self.emit(McpLifecycleKind::Reconnected, None, None, None);
    }

    fn circuit_opened(&self, reason: &'static str, retry_after: TokioInstant) {
        lock(&self.counters).last_fault = Some(reason);
        {
            let mut pending = lock(&self.pending);
            self.queue.open_circuit(retry_after);
            self.settle(&mut pending, reason, |_| true, McpError::CircuitOpen);
        }
        self.emit(McpLifecycleKind::CircuitOpen, None, None, Some(reason));
    }

    fn handshake(&self) -> Option<Handshake> {
        lock(&self.handshake).clone()
    }
}

pub struct JsonRpcMcpClient {
    core: Arc<ClientCore>,
    next_id: AtomicI64,
    connection: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl JsonRpcMcpClient {
    pub async fn connect<T: McpTransport + 'static>(
        mut transport: T,
        dispatcher: Arc<dyn McpDispatcher>,
        config: McpClientConfig,
    ) -> McpResult<Self> {
        let connected = transport.connect().await?;
        let core = Arc::new(ClientCore {
            queue: OutboundQueue::new(config.limits.clone()),
            dispatcher,
            pending: Mutex::new(PendingRequests {
                open: true,
                high_water: 0,
                entries: HashMap::new(),
            }),
            unsettled: Mutex::new(VecDeque::new()),
            counters: Mutex::new(Counters::default()),
            handlers: Arc::new(Semaphore::new(config.limits.max_inbound_handlers)),
            notification_window: Mutex::new((TokioInstant::now(), 0)),
            initialize_params: Mutex::new(None),
            handshake: Mutex::new(None),
            redactor: SecretRedactor::new(),
            config,
        });
        let connection = tokio::spawn(run_connection(
            transport,
            connected,
            Arc::clone(&core.queue),
            core.config.reconnect.clone(),
            Arc::clone(&core) as Arc<dyn ConnectionOwner>,
        ));

        Ok(Self {
            core,
            next_id: AtomicI64::new(1),
            connection: Mutex::new(Some(connection)),
        })
    }

    pub fn health(&self) -> McpClientHealth {
        let (pending, high_water_pending) = {
            let pending = lock(&self.core.pending);
            (pending.entries.len(), pending.high_water)
        };
        let unsettled = lock(&self.core.unsettled).len();
        let queue = self.core.queue.health();
        let counters = lock(&self.core.counters);
        McpClientHealth {
            queue,
            limits: self.core.queue.limits().clone(),
            request_timeout_ms: u64::try_from(self.core.config.request_timeout.as_millis())
                .unwrap_or(u64::MAX),
            pending,
            high_water_pending,
            refused_pending: counters.refused_pending,
            unsettled,
            late_responses: counters.late_responses,
            timeouts: counters.timeouts,
            cancel_requests: counters.cancel_requests,
            inbound_refused: counters.inbound_refused,
            notifications_dropped: counters.notifications_dropped,
            reconnect_attempts: counters.reconnect_attempts,
            last_fault: counters.last_fault,
        }
    }

    pub fn connection_state(&self) -> McpConnectionState {
        self.core.queue.health().state
    }

    /// The MCP initialize exchange. A replacement connection repeats it and must get the same
    /// protocol version and capabilities.
    pub async fn initialize(&self) -> McpResult<Value> {
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "handshake", "version": env!("CARGO_PKG_VERSION") },
        });
        *lock(&self.core.initialize_params) = Some(params.clone());
        let result = self.send_request("initialize", Some(params), None)?.await?;
        let version = result.get("protocolVersion").and_then(Value::as_str);
        if !version.is_some_and(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(&version))
            || result.get("capabilities").is_none()
        {
            return Err(McpError::Protocol(
                "the server answered initialize with no supported protocol version or without \
                 capabilities"
                    .to_string(),
            ));
        }
        self.send_notification("notifications/initialized", None)?;
        Ok(result)
    }

    pub fn send_notification(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
    ) -> McpResult<()> {
        let notification = JsonRpcNotification::new(method, params);
        self.core
            .queue
            .push_control(JsonRpcMessage::Notification(notification))
    }

    pub fn send_request(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
        meta: Option<PendingMeta>,
    ) -> McpResult<McpCall> {
        self.send_request_with_id(self.next_request_id(), method, params, meta)
    }

    pub fn next_request_id(&self) -> JsonRpcId {
        JsonRpcId::Number(self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    pub fn reserve_progress_token(&self) -> String {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        format!("mcp-progress-{id}")
    }

    pub fn send_request_with_id(
        &self,
        id: JsonRpcId,
        method: impl Into<String>,
        params: Option<Value>,
        meta: Option<PendingMeta>,
    ) -> McpResult<McpCall> {
        self.send_request_checked(id, method, params, meta, None)
    }

    /// Admits a request. Its deadline starts now; waiting for the queue, for a reconnect, for the
    /// server to read and for the answer all use it up.
    pub fn send_request_checked(
        &self,
        id: JsonRpcId,
        method: impl Into<String>,
        params: Option<Value>,
        meta: Option<PendingMeta>,
        check: Option<DispatchCheck>,
    ) -> McpResult<McpCall> {
        let method = method.into();
        let deadline = TokioInstant::now() + self.core.config.request_timeout;
        let ticket = RequestTicket::new(deadline);
        let observation = McpCallObservationHandle {
            state: Arc::new(Mutex::new(McpCallObservation {
                caller: McpCallerState::Waiting,
                dispatch: McpDispatchState::Queued,
                cancellation: McpCancellationState::NotRequested,
                remote: McpRemoteObservation::Unknown,
            })),
            ticket: Arc::clone(&ticket),
        };
        let meta = meta.unwrap_or_else(|| PendingMeta {
            started_at: Instant::now(), // WAIVER [CX-573E] duration/timeout bookkeeping only
            method: method.clone(),
            ctx: None,
            tool_name: None,
            capability_id: None,
        });
        let (tx, rx) = oneshot::channel();
        let admitted = {
            let mut pending = lock(&self.core.pending);
            if !pending.open {
                Err(McpError::Transport("request admission closed".into()))
            } else if pending.entries.contains_key(&id) {
                Err(McpError::Protocol(format!(
                    "json-rpc request id already in use: {id:?}"
                )))
            } else if pending.entries.len() >= self.core.config.limits.max_pending_requests {
                lock(&self.core.counters).refused_pending += 1;
                Err(McpError::Overloaded(format!(
                    "{} requests are already waiting for the server",
                    pending.entries.len()
                )))
            } else {
                pending.entries.insert(
                    id.clone(),
                    PendingRequest {
                        tx,
                        meta: Some(meta.clone()),
                        observation: observation.clone(),
                        cancellation_permitted: method != "initialize",
                        response_observed: false,
                    },
                );
                let request = JsonRpcRequest::new(id.clone(), method, params);
                let pushed = self.core.queue.push_request(
                    id.clone(),
                    JsonRpcMessage::Request(request),
                    Arc::clone(&ticket),
                    check,
                );
                match pushed {
                    Ok(()) => {
                        pending.high_water = pending.high_water.max(pending.entries.len());
                        Ok(())
                    }
                    Err(error) => {
                        pending.entries.remove(&id);
                        Err(error)
                    }
                }
            }
        };
        if let Err(error) = admitted {
            ticket.abandon();
            let detail = match &error {
                McpError::Overloaded(_) => "overloaded",
                McpError::CircuitOpen(_) => "circuit_open",
                McpError::Disconnected(_) => "disconnected",
                McpError::Protocol(_) => "protocol",
                _ => "closed",
            };
            self.core.emit(
                McpLifecycleKind::AdmissionRejected,
                Some(id),
                Some(&meta),
                Some(detail),
            );
            return Err(error);
        }

        Ok(McpCall {
            id,
            rx,
            expiry: Box::pin(tokio::time::sleep_until(deadline)),
            core: Arc::clone(&self.core),
            completed: false,
            observation,
        })
    }

    /// Ends admission and waits until the connection has been retired.
    pub async fn shutdown(&self) {
        self.core.retire_all(McpCallerState::ClientDropped);
        let connection = lock(&self.connection).take();
        if let Some(connection) = connection {
            let _ = tokio::time::timeout(SHUTDOWN_LIMIT, connection).await;
        }
    }
}

impl Drop for JsonRpcMcpClient {
    fn drop(&mut self) {
        // The connection task is not aborted: it sees the closed queue, retires the transport and
        // ends, so the owner of a server process can record its stop.
        self.core.retire_all(McpCallerState::ClientDropped);
    }
}

pub struct McpCall {
    id: JsonRpcId,
    rx: oneshot::Receiver<McpResult<JsonRpcResponse>>,
    expiry: Pin<Box<tokio::time::Sleep>>,
    core: Arc<ClientCore>,
    completed: bool,
    observation: McpCallObservationHandle,
}

impl McpCall {
    pub fn observation_handle(&self) -> McpCallObservationHandle {
        self.observation.clone()
    }

    /// The caller stops waiting: what was not sent is withdrawn, what was sent gets a
    /// cancellation request whose effect stays unknown.
    fn give_up(&self, cause: McpCallerState) {
        let mut pending = lock(&self.core.pending);
        let Some(entry) = pending.remove_owned(&self.id, &self.observation) else {
            drop(pending);
            self.observation.update(|state| {
                if state.caller == McpCallerState::Waiting {
                    state.caller = cause;
                }
            });
            return;
        };
        let ticket = &self.observation.ticket;
        let cancellation = if entry.response_observed {
            McpCancellationState::NotRequested
        } else if ticket.abandon() {
            self.core.queue.withdraw(ticket);
            McpCancellationState::NotRequested
        } else {
            self.core.remember_unsettled(self.id.clone());
            if !entry.cancellation_permitted {
                McpCancellationState::NotPermittedInitialize
            } else if self
                .core
                .queue
                .push_control(JsonRpcMessage::Notification(JsonRpcNotification::cancelled(
                    self.id.clone(),
                )))
                .is_ok()
            {
                McpCancellationState::Enqueued
            } else {
                McpCancellationState::EnqueueFailed
            }
        };
        // A reused ID may be admitted only after its old cancellation is enqueued.
        drop(pending);
        self.observation.update(|state| {
            state.caller = cause;
            state.cancellation = cancellation;
            // Enqueue success is not remote cancellation acknowledgement.
        });
        if cause == McpCallerState::Expired {
            lock(&self.core.counters).timeouts += 1;
            self.core.emit(
                McpLifecycleKind::Timeout,
                Some(self.id.clone()),
                entry.meta.as_ref(),
                None,
            );
        }
        if matches!(
            cancellation,
            McpCancellationState::Enqueued | McpCancellationState::EnqueueFailed
        ) {
            lock(&self.core.counters).cancel_requests += 1;
            self.core.emit(
                McpLifecycleKind::CancelRequested,
                Some(self.id.clone()),
                entry.meta.as_ref(),
                (cancellation == McpCancellationState::EnqueueFailed).then_some("not_delivered"),
            );
        }
    }
}

impl Drop for McpCall {
    fn drop(&mut self) {
        if !self.completed {
            self.give_up(McpCallerState::CallerRetired);
        }
    }
}

impl Future for McpCall {
    type Output = McpResult<Value>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(received) = Pin::new(&mut self.rx).poll(cx) {
            self.completed = true;
            let answered = matches!(received, Ok(Ok(_)));
            self.observation.update(|state| {
                if state.caller == McpCallerState::Waiting {
                    state.caller = if answered {
                        McpCallerState::Completed
                    } else {
                        McpCallerState::TransportClosed
                    };
                }
            });
            return Poll::Ready(match received {
                Ok(Ok(response)) => response.into_result().map_err(|error| {
                    McpError::Protocol(format!(
                        "json-rpc error {}: {}",
                        error.code, error.message
                    ))
                }),
                Ok(Err(error)) => Err(error),
                Err(error) => Err(McpError::Transport(error.to_string())),
            });
        }
        if self.expiry.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.completed = true;
        self.give_up(McpCallerState::Expired);
        Poll::Ready(Err(McpError::Timeout(format!(
            "request timed out after {:?}",
            self.core.config.request_timeout
        ))))
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use super::super::transport::{ConnectedTransport, TransportIo, TransportTasks};
    use tokio::sync::mpsc;

    struct Dispatcher;
    #[async_trait]
    impl McpDispatcher for Dispatcher {
        fn handle_notification(&self, _: JsonRpcNotification) {}
        async fn handle_request(&self, request: JsonRpcRequest) -> JsonRpcResponse {
            JsonRpcResponse::ok(request.id, Value::Null)
        }
        fn handle_response(&self, _: Option<PendingMeta>, _: &JsonRpcResponse) {}
    }

    struct ChannelTransport(Option<TransportIo>);
    #[async_trait]
    impl McpTransport for ChannelTransport {
        async fn connect(&mut self) -> McpResult<ConnectedTransport> {
            Ok(ConnectedTransport { io: self.0.take().unwrap(), tasks: TransportTasks::new(vec![]) })
        }
    }

    async fn client_with_dispatcher(dispatcher: Arc<dyn McpDispatcher>) -> (
        JsonRpcMcpClient, mpsc::Receiver<JsonRpcMessage>, mpsc::Sender<JsonRpcMessage>,
    ) {
        let (outgoing, sent) = mpsc::channel(8);
        let (responses, incoming) = mpsc::channel(8);
        let transport = ChannelTransport(Some(TransportIo { outgoing, incoming }));
        let config = McpClientConfig {
            reconnect: ReconnectConfig { enabled: false, ..ReconnectConfig::default() },
            ..McpClientConfig::default()
        };
        (JsonRpcMcpClient::connect(transport, dispatcher, config).await.unwrap(), sent, responses)
    }

    async fn client() -> (JsonRpcMcpClient, mpsc::Receiver<JsonRpcMessage>,
        mpsc::Sender<JsonRpcMessage>) {
        client_with_dispatcher(Arc::new(Dispatcher)).await
    }

    #[tokio::test]
    async fn failed_send_releases_both_request_entrypoints() {
        let (client, sent, _responses) = client().await;
        drop(sent);
        // Admitted before the connection task has run, so the failed hand-over settles it.
        let call = client.send_request("tools/list", None, None).unwrap();
        let observation = call.observation_handle();
        assert!(matches!(call.await, Err(McpError::Disconnected(_))));
        assert_eq!(observation.snapshot().unwrap().dispatch, McpDispatchState::NotSent);
        assert!(client.send_request_with_id(JsonRpcId::String("explicit".into()), "tools/list", None, None).is_err());
        assert!(client.core.pending.lock().unwrap().entries.is_empty());
        assert_eq!(client.health().queue.queued_requests, 0);
    }

    #[tokio::test]
    async fn dropped_call_reports_only_enqueued_cancellation_and_unknown_remote() {
        let (client, mut sent, _responses) = client().await;
        let call = client.send_request("tools/call", None, None).unwrap();
        let observation = call.observation_handle();
        assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Request(_))));
        drop(call);
        assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Notification(notification))
            if notification.method == "notifications/cancelled"));
        assert_eq!(observation.snapshot().unwrap(), McpCallObservation {
            caller: McpCallerState::CallerRetired, dispatch: McpDispatchState::Dispatched,
            cancellation: McpCancellationState::Enqueued,
            remote: McpRemoteObservation::Unknown,
        });
    }

    #[tokio::test]
    async fn initialize_drop_never_emits_protocol_invalid_cancellation() {
        let (client, mut sent, _responses) = client().await;
        let call = client.send_request("initialize", None, None).unwrap();
        let observation = call.observation_handle();
        assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Request(_))));
        drop(call);
        assert!(matches!(sent.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_eq!(observation.snapshot().unwrap().cancellation, McpCancellationState::NotPermittedInitialize);
        assert_eq!(observation.snapshot().unwrap().remote, McpRemoteObservation::Unknown);
    }

    #[tokio::test]
    async fn matched_response_is_observed_without_a_later_drop_cancellation() {
        let (client, mut sent, responses) = client().await;
        let call = client.send_request("tools/list", None, None).unwrap();
        let observation = call.observation_handle();
        let Some(JsonRpcMessage::Request(request)) = sent.recv().await else { panic!("request missing") };
        responses.send(JsonRpcMessage::Response(JsonRpcResponse::ok(request.id, serde_json::json!({"tools":[]})))).await.unwrap();
        assert_eq!(call.await.unwrap(), serde_json::json!({"tools":[]}));
        assert_eq!(observation.snapshot().unwrap().remote, McpRemoteObservation::MatchedResponse);
        assert_eq!(observation.snapshot().unwrap().caller, McpCallerState::Completed);
        assert_eq!(observation.snapshot().unwrap().cancellation, McpCancellationState::NotRequested);
        assert!(matches!(sent.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn eof_and_client_destruction_retire_waiters_without_remote_settlement() {
        let (first, _sent, responses) = client().await;
        let call = first.send_request("tools/list", None, None).unwrap();
        let observation = call.observation_handle();
        drop(responses);
        assert!(call.await.is_err());
        assert_eq!(observation.snapshot().unwrap().caller, McpCallerState::TransportClosed);
        assert_eq!(observation.snapshot().unwrap().remote, McpRemoteObservation::Unknown);
        assert!(first.core.pending.lock().unwrap().entries.is_empty());
        let (second, _sent, _responses) = client().await;
        let call = second.send_request("tools/list", None, None).unwrap();
        let observation = call.observation_handle();
        drop(second);
        assert!(call.await.is_err());
        assert_eq!(observation.snapshot().unwrap().caller, McpCallerState::ClientDropped);
        assert_eq!(observation.snapshot().unwrap().remote, McpRemoteObservation::Unknown);
    }

    #[tokio::test]
    async fn eof_atomically_closes_both_request_admission_paths() {
        let (client, mut sent, responses) = client().await;
        let call = client.send_request("tools/list", None, None).unwrap();
        assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Request(_))));
        drop(responses);
        assert!(call.await.is_err());
        assert!(matches!(client.send_request("tools/list", None, None), Err(McpError::Transport(_))));
        assert!(matches!(client.send_request_with_id(JsonRpcId::Number(50), "tools/list", None, None), Err(McpError::Transport(_))));
        // Nothing more was sent; the retired connection may already have dropped its sender.
        assert!(sent.try_recv().is_err());
    }

    struct DeliveryBarrier(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl McpDispatcher for DeliveryBarrier {
        fn handle_notification(&self, _: JsonRpcNotification) { self.0.notify_one(); }
        async fn handle_request(&self, request: JsonRpcRequest) -> JsonRpcResponse {
            JsonRpcResponse::ok(request.id, Value::Null)
        }
        fn handle_response(&self, _: Option<PendingMeta>, _: &JsonRpcResponse) {}
    }

    #[tokio::test]
    async fn unpolled_old_call_drop_cannot_remove_or_cancel_reused_id() {
        let delivered = Arc::new(tokio::sync::Notify::new());
        let (client, mut sent, responses) = client_with_dispatcher(Arc::new(DeliveryBarrier(delivered.clone()))).await;
        let id = JsonRpcId::String("reused".into());
        let old = client.send_request_with_id(id.clone(), "tools/list", None, None).unwrap();
        let old_observation = old.observation_handle();
        assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Request(_))));
        responses.send(JsonRpcMessage::Response(JsonRpcResponse::ok(id.clone(), Value::Null))).await.unwrap();
        responses.send(JsonRpcMessage::Notification(JsonRpcNotification::new("test/delivery-barrier", None))).await.unwrap();
        delivered.notified().await;
        let new = client.send_request_with_id(id.clone(), "tools/list", None, None).unwrap();
        let new_observation = new.observation_handle();
        assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Request(_))));
        drop(old);
        assert_eq!(old_observation.snapshot().unwrap().caller, McpCallerState::CallerRetired);
        assert_eq!(old_observation.snapshot().unwrap().remote, McpRemoteObservation::MatchedResponse);
        assert_eq!(old_observation.snapshot().unwrap().cancellation, McpCancellationState::NotRequested);
        assert!(matches!(sent.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_eq!(new_observation.snapshot().unwrap().caller, McpCallerState::Waiting);
        responses.send(JsonRpcMessage::Response(JsonRpcResponse::ok(id, serde_json::json!({"new":true})))).await.unwrap();
        assert_eq!(new.await.unwrap(), serde_json::json!({"new":true}));
        assert_eq!(new_observation.snapshot().unwrap().caller, McpCallerState::Completed);
    }

    /// Blocks its thread inside the response callback until the test releases it.
    struct BlockResponse {
        entered: Arc<tokio::sync::Notify>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    #[async_trait]
    impl McpDispatcher for BlockResponse {
        fn handle_notification(&self, _: JsonRpcNotification) {}
        async fn handle_request(&self, request: JsonRpcRequest) -> JsonRpcResponse {
            JsonRpcResponse::ok(request.id, Value::Null)
        }
        fn handle_response(&self, _: Option<PendingMeta>, _: &JsonRpcResponse) {
            self.entered.notify_one();
            let _ = self.release.lock().unwrap().recv();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_drop_keeps_terminal_cause_during_blocked_response_callback() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, released) = std::sync::mpsc::channel();
        let (client, mut sent, responses) = client_with_dispatcher(Arc::new(BlockResponse {
            entered: entered.clone(), release: Mutex::new(released),
        })).await;
        let call = client.send_request("tools/list", None, None).unwrap();
        let observation = call.observation_handle();
        let Some(JsonRpcMessage::Request(request)) = sent.recv().await else { panic!("request missing") };
        responses.send(JsonRpcMessage::Response(JsonRpcResponse::ok(request.id, Value::Null))).await.unwrap();
        entered.notified().await;
        assert_eq!(observation.snapshot().unwrap().remote, McpRemoteObservation::MatchedResponse);
        assert_eq!(observation.snapshot().unwrap().caller, McpCallerState::Waiting);
        drop(client);
        assert!(call.await.is_err());
        release.send(()).unwrap();
        assert_eq!(observation.snapshot().unwrap().caller, McpCallerState::ClientDropped);
        assert_eq!(observation.snapshot().unwrap().remote, McpRemoteObservation::MatchedResponse);
        assert_eq!(observation.snapshot().unwrap().cancellation, McpCancellationState::NotRequested);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_retirement_enqueues_cancel_before_reused_id_request() {
        let (client, mut sent, responses) = client().await;
        let client = Arc::new(client);
        // Repeat the exact concurrent public operation, without sleeps or child processes.
        for index in 0..64 {
            let id = JsonRpcId::Number(index);
            let old = client.send_request_with_id(id.clone(), "tools/call", None, None).unwrap();
            let old_observation = old.observation_handle();
            assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Request(request)) if request.id == id));
            let start = Arc::new(tokio::sync::Barrier::new(2));
            let retire_start = start.clone();
            let retirement = tokio::spawn(async move {
                retire_start.wait().await;
                drop(old);
            });
            let next_client = client.clone();
            let next_id = id.clone();
            let readmission = tokio::spawn(async move {
                start.wait().await;
                loop {
                    match next_client.send_request_with_id(next_id.clone(), "tools/list", None, None) {
                        Ok(call) => break call,
                        Err(McpError::Protocol(_)) => tokio::task::yield_now().await,
                        Err(error) => panic!("unexpected readmission failure: {error}"),
                    }
                }
            });
            retirement.await.unwrap();
            let new = readmission.await.unwrap();
            let new_observation = new.observation_handle();
            let Some(JsonRpcMessage::Notification(cancel)) = sent.recv().await else {
                panic!("reused-ID request overtook its old cancellation")
            };
            assert_eq!(cancel.method, "notifications/cancelled");
            assert_eq!(cancel.params.as_ref().and_then(|params| params.get("requestId")), Some(&id.to_value()));
            assert!(matches!(sent.recv().await, Some(JsonRpcMessage::Request(request)) if request.id == id));
            assert_eq!(old_observation.snapshot().unwrap().cancellation, McpCancellationState::Enqueued);
            assert_eq!(old_observation.snapshot().unwrap().remote, McpRemoteObservation::Unknown);
            assert_eq!(new_observation.snapshot().unwrap().caller, McpCallerState::Waiting);
            responses.send(JsonRpcMessage::Response(JsonRpcResponse::ok(id, serde_json::json!({"new":true})))).await.unwrap();
            assert_eq!(new.await.unwrap(), serde_json::json!({"new":true}));
            assert_eq!(new_observation.snapshot().unwrap().cancellation, McpCancellationState::NotRequested);
            assert!(matches!(sent.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
    }
}
