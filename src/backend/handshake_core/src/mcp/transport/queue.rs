//! The bounded way out to an MCP server.
//!
//! One queue per client holds what waits to be written. It outlives a single connection, so a
//! reconnect never copies messages into a second, unaccounted buffer. Requests and control traffic
//! (responses, cancellations, notifications) have separate budgets in one FIFO: a flood of requests
//! can never take the room of a cancellation, and a cancellation never overtakes its request.
//! Admission never waits: a full queue is an explicit refusal, so there are no waiting producers.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::mcp::errors::{McpError, McpResult};
use crate::mcp::jsonrpc::{JsonRpcId, JsonRpcMessage};

/// The largest message in either direction, as encoded JSON, unless a client sets another.
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// Finite bounds of one MCP client. `source` names the configuration the values come from, so a
/// report of a refusal can say which bound applied and where it is set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct McpLimits {
    /// Requests that are admitted and not yet answered or given up.
    pub max_pending_requests: usize,
    /// Requests that wait to be written.
    pub max_queued_requests: usize,
    pub max_queued_request_bytes: usize,
    /// Control messages that wait to be written; this room is never used by requests.
    pub control_reserve: usize,
    pub max_control_bytes: usize,
    pub max_message_bytes: usize,
    /// Server requests that are handled at the same time.
    pub max_inbound_handlers: usize,
    /// Server notifications that are handled per [`Self::notification_window_ms`].
    pub max_notifications_per_window: usize,
    pub notification_window_ms: u64,
    /// Written requests whose caller gave up and whose remote outcome is still unknown.
    pub max_unsettled_requests: usize,
    pub source: &'static str,
}

impl Default for McpLimits {
    fn default() -> Self {
        Self {
            max_pending_requests: 64,
            max_queued_requests: 32,
            max_queued_request_bytes: 8 * 1024 * 1024,
            control_reserve: 64,
            max_control_bytes: 1024 * 1024,
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            max_inbound_handlers: 8,
            max_notifications_per_window: 500,
            notification_window_ms: 10_000,
            max_unsettled_requests: 256,
            source: "mcp::transport::McpLimits::default",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionState {
    #[default]
    Ready,
    Reconnecting,
    /// Reconnecting gave up. A new attempt is made only for a request that arrives after the
    /// cool-down.
    CircuitOpen,
    Closed,
}

const TICKET_QUEUED: u8 = 0;
const TICKET_DISPATCHED: u8 = 1;
const TICKET_ABANDONED: u8 = 2;

/// The one-way state of a request on its way out. Exactly one of "handed to the transport" and
/// "given up before it was handed over" can happen.
#[derive(Debug)]
pub struct RequestTicket {
    state: AtomicU8,
    deadline: Instant,
}

impl RequestTicket {
    pub fn new(deadline: Instant) -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(TICKET_QUEUED),
            deadline,
        })
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn dispatched(&self) -> bool {
        self.state.load(Ordering::Acquire) == TICKET_DISPATCHED
    }

    pub fn abandoned(&self) -> bool {
        self.state.load(Ordering::Acquire) == TICKET_ABANDONED
    }

    fn claim_dispatch(&self) -> bool {
        if Instant::now() >= self.deadline {
            self.abandon();
            return false;
        }
        self.state
            .compare_exchange(
                TICKET_QUEUED,
                TICKET_DISPATCHED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Returns true when the request was not handed over, so nothing of it reached the server.
    pub fn abandon(&self) -> bool {
        match self.state.compare_exchange(
            TICKET_QUEUED,
            TICKET_ABANDONED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(state) => state == TICKET_ABANDONED,
        }
    }
}

/// Asked right before a request is handed to the transport, after any wait in the queue or for a
/// reconnect: an error keeps the request from being sent.
pub type DispatchCheck =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = McpResult<()>> + Send>> + Send + Sync>;

struct QueuedRequest {
    id: JsonRpcId,
    ticket: Arc<RequestTicket>,
    check: Option<DispatchCheck>,
}

/// One message that waits to be written.
pub(crate) struct Outbound {
    sequence: u64,
    message: JsonRpcMessage,
    request: Option<QueuedRequest>,
    bytes: usize,
}

impl Outbound {
    /// The message to write now, or `None` for a request that expired or was given up while it
    /// waited. Claiming marks a request as dispatched.
    pub(crate) fn claim(self) -> Option<JsonRpcMessage> {
        match self.request {
            Some(request) if !request.ticket.claim_dispatch() => None,
            _ => Some(self.message),
        }
    }
}

/// What the writer needs to know about the next message before it takes it.
pub(crate) struct Head {
    pub(crate) sequence: u64,
    pub(crate) request: Option<(JsonRpcId, Arc<RequestTicket>, Option<DispatchCheck>)>,
}

/// Counters of the queue against what was really admitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct McpQueueHealth {
    pub state: McpConnectionState,
    /// Counts the connections that replaced a lost one.
    pub generation: u64,
    pub queued_requests: usize,
    pub queued_request_bytes: usize,
    pub queued_control: usize,
    pub high_water_requests: usize,
    pub high_water_request_bytes: usize,
    pub high_water_control: usize,
    pub refused: u64,
}

struct QueueState {
    items: VecDeque<Outbound>,
    next_sequence: u64,
    control_bytes: usize,
    health: McpQueueHealth,
    /// Set while the circuit is open: no new attempt before this moment.
    retry_after: Option<Instant>,
}

pub(crate) struct OutboundQueue {
    limits: McpLimits,
    state: Mutex<QueueState>,
    /// Wakes the single writer.
    changed: Notify,
    /// Wakes the single connection owner when a request asks an open circuit for a new attempt.
    recover: Notify,
    closed: CancellationToken,
}

impl OutboundQueue {
    pub(crate) fn new(limits: McpLimits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            state: Mutex::new(QueueState {
                items: VecDeque::new(),
                next_sequence: 0,
                control_bytes: 0,
                health: McpQueueHealth::default(),
                retry_after: None,
            }),
            changed: Notify::new(),
            recover: Notify::new(),
            closed: CancellationToken::new(),
        })
    }

    pub(crate) fn limits(&self) -> &McpLimits {
        &self.limits
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn health(&self) -> McpQueueHealth {
        self.lock().health
    }

    fn encoded_len(&self, message: &JsonRpcMessage) -> McpResult<usize> {
        let bytes = serde_json::to_vec(message)?.len();
        if bytes > self.limits.max_message_bytes {
            self.lock().health.refused += 1;
            return Err(McpError::Overloaded(format!(
                "message of {bytes} bytes exceeds the limit of {} bytes",
                self.limits.max_message_bytes
            )));
        }
        Ok(bytes)
    }

    fn not_usable(state: McpConnectionState) -> McpError {
        match state {
            McpConnectionState::Closed => McpError::Transport("request admission closed".into()),
            McpConnectionState::CircuitOpen => {
                McpError::CircuitOpen("reconnecting gave up; nothing was sent".into())
            }
            McpConnectionState::Ready | McpConnectionState::Reconnecting => McpError::Disconnected(
                "the server connection is being restored; nothing was sent".into(),
            ),
        }
    }

    pub(crate) fn push_request(
        &self,
        id: JsonRpcId,
        message: JsonRpcMessage,
        ticket: Arc<RequestTicket>,
        check: Option<DispatchCheck>,
    ) -> McpResult<()> {
        let bytes = self.encoded_len(&message)?;
        let mut state = self.lock();
        match state.health.state {
            McpConnectionState::Closed => return Err(Self::not_usable(state.health.state)),
            McpConnectionState::CircuitOpen => {
                if state
                    .retry_after
                    .is_some_and(|retry| Instant::now() < retry)
                {
                    state.health.refused += 1;
                    return Err(Self::not_usable(state.health.state));
                }
                // The explicit way out of an open circuit: the first request after the cool-down
                // asks for one new round of attempts and waits for it within its own deadline.
                state.health.state = McpConnectionState::Reconnecting;
                state.retry_after = None;
                self.recover.notify_one();
            }
            McpConnectionState::Ready | McpConnectionState::Reconnecting => {}
        }
        if state.health.queued_requests >= self.limits.max_queued_requests
            || state.health.queued_request_bytes + bytes > self.limits.max_queued_request_bytes
        {
            state.health.refused += 1;
            return Err(McpError::Overloaded(format!(
                "the request queue is full ({} requests, {} bytes waiting)",
                state.health.queued_requests, state.health.queued_request_bytes
            )));
        }
        state.health.queued_requests += 1;
        state.health.queued_request_bytes += bytes;
        state.health.high_water_requests = state
            .health
            .high_water_requests
            .max(state.health.queued_requests);
        state.health.high_water_request_bytes = state
            .health
            .high_water_request_bytes
            .max(state.health.queued_request_bytes);
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        state.items.push_back(Outbound {
            sequence,
            message,
            request: Some(QueuedRequest { id, ticket, check }),
            bytes,
        });
        drop(state);
        self.changed.notify_one();
        Ok(())
    }

    /// Control messages belong to the current connection, so they are refused while there is none.
    pub(crate) fn push_control(&self, message: JsonRpcMessage) -> McpResult<()> {
        let bytes = self.encoded_len(&message)?;
        let mut state = self.lock();
        if state.health.state != McpConnectionState::Ready {
            return Err(Self::not_usable(state.health.state));
        }
        if state.health.queued_control >= self.limits.control_reserve
            || state.control_bytes + bytes > self.limits.max_control_bytes
        {
            state.health.refused += 1;
            return Err(McpError::Overloaded("the control queue is full".into()));
        }
        state.health.queued_control += 1;
        state.control_bytes += bytes;
        state.health.high_water_control = state
            .health
            .high_water_control
            .max(state.health.queued_control);
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        state.items.push_back(Outbound {
            sequence,
            message,
            request: None,
            bytes,
        });
        drop(state);
        self.changed.notify_one();
        Ok(())
    }

    fn release(state: &mut QueueState, item: &Outbound) {
        if item.request.is_some() {
            state.health.queued_requests -= 1;
            state.health.queued_request_bytes -= item.bytes;
        } else {
            state.health.queued_control -= 1;
            state.control_bytes -= item.bytes;
        }
    }

    /// The next message for the single writer, left in place; `None` once the queue is closed.
    pub(crate) async fn head(&self) -> Option<Head> {
        loop {
            {
                let state = self.lock();
                if state.health.state == McpConnectionState::Closed {
                    return None;
                }
                if let Some(item) = state.items.front() {
                    return Some(Head {
                        sequence: item.sequence,
                        request: item.request.as_ref().map(|request| {
                            (
                                request.id.clone(),
                                Arc::clone(&request.ticket),
                                request.check.clone(),
                            )
                        }),
                    });
                }
            }
            self.changed.notified().await;
        }
    }

    /// Takes the head that was looked at, unless it was withdrawn in the meantime.
    pub(crate) fn take(&self, sequence: u64) -> Option<Outbound> {
        let mut state = self.lock();
        if state.items.front().map(|item| item.sequence) != Some(sequence) {
            return None;
        }
        let item = state.items.pop_front()?;
        Self::release(&mut state, &item);
        Some(item)
    }

    /// Frees the room of a request that will never be written.
    pub(crate) fn withdraw(&self, ticket: &Arc<RequestTicket>) {
        let mut state = self.lock();
        let position = state.items.iter().position(|item| {
            item.request
                .as_ref()
                .is_some_and(|request| Arc::ptr_eq(&request.ticket, ticket))
        });
        if let Some(item) = position.and_then(|position| state.items.remove(position)) {
            Self::release(&mut state, &item);
        }
    }

    /// The connection was lost. Control messages of that connection are dropped; requests that were
    /// never handed over stay, bounded by their deadline, and are checked again before dispatch.
    pub(crate) fn connection_lost(&self) {
        let mut state = self.lock();
        if state.health.state == McpConnectionState::Closed {
            return;
        }
        state.health.state = McpConnectionState::Reconnecting;
        state.items.retain(|item| item.request.is_some());
        state.health.queued_control = 0;
        state.control_bytes = 0;
    }

    pub(crate) fn connection_restored(&self) {
        let mut state = self.lock();
        if state.health.state == McpConnectionState::Closed {
            return;
        }
        state.health.state = McpConnectionState::Ready;
        state.health.generation += 1;
        state.retry_after = None;
        drop(state);
        self.changed.notify_one();
    }

    fn clear(state: &mut QueueState) {
        state.items.clear();
        state.control_bytes = 0;
        state.health.queued_requests = 0;
        state.health.queued_request_bytes = 0;
        state.health.queued_control = 0;
    }

    pub(crate) fn open_circuit(&self, retry_after: Instant) {
        let mut state = self.lock();
        if state.health.state == McpConnectionState::Closed {
            return;
        }
        state.health.state = McpConnectionState::CircuitOpen;
        state.retry_after = Some(retry_after);
        Self::clear(&mut state);
    }

    pub(crate) fn close(&self) {
        let mut state = self.lock();
        state.health.state = McpConnectionState::Closed;
        Self::clear(&mut state);
        drop(state);
        self.closed.cancel();
        self.changed.notify_one();
    }

    /// Resolves once the client is closed or dropped.
    pub(crate) async fn closed(&self) {
        self.closed.cancelled().await;
    }

    /// Resolves when a request asks the open circuit for a new attempt.
    pub(crate) async fn recovery_requested(&self) {
        self.recover.notified().await;
    }
}
