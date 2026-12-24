//! The single owner of an MCP connection: writes what the bounded queue holds, reads what the
//! server sends, and replaces a lost connection within finite attempts and time.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::{ConnectedTransport, McpTransport, OutboundQueue, RequestTicket, TransportIo};
use crate::mcp::errors::McpError;
use crate::mcp::jsonrpc::{JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest};

#[derive(Clone, Debug)]
pub struct ReconnectConfig {
    pub enabled: bool,
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Attempts of one round; `None` leaves only `max_elapsed` as the bound.
    pub max_attempts: Option<u32>,
    pub max_elapsed: Duration,
    /// How long an open circuit refuses requests before one new round may start.
    pub cooldown: Duration,
    pub handshake_timeout: Duration,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(5),
            max_attempts: Some(6),
            max_elapsed: Duration::from_secs(30),
            cooldown: Duration::from_secs(10),
            handshake_timeout: Duration::from_secs(10),
        }
    }
}

/// The initialize exchange that a replacement connection has to repeat with the same result.
#[derive(Clone, Debug)]
pub(crate) struct Handshake {
    pub(crate) params: Value,
    pub(crate) protocol_version: String,
    pub(crate) capabilities: Value,
}

impl Handshake {
    pub(crate) fn matches(&self, result: &Value) -> bool {
        result.get("protocolVersion").and_then(Value::as_str) == Some(&self.protocol_version)
            && result.get("capabilities") == Some(&self.capabilities)
    }
}

/// What the client does with the events of its connection. No method waits.
pub(crate) trait ConnectionOwner: Send + Sync {
    fn inbound(&self, message: JsonRpcMessage, handlers: &mut JoinSet<()>);
    /// A request that may not be sent anymore.
    fn rejected(&self, id: &JsonRpcId, ticket: &Arc<RequestTicket>, error: McpError);
    /// Requests that were handed over will get no answer. Moves the queue to its next state:
    /// restoring, or closed when no replacement will be made.
    fn connection_lost(&self, fault: Option<&'static str>, will_reconnect: bool);
    fn connection_restored(&self, attempts: u32);
    /// Opens the circuit until `retry_after` and ends every waiting request.
    fn circuit_opened(&self, reason: &'static str, retry_after: Instant);
    fn handshake(&self) -> Option<Handshake>;
}

#[derive(PartialEq, Eq)]
enum ConnectionEnd {
    Lost,
    Closed,
}

async fn write_loop(
    queue: &OutboundQueue,
    owner: &dyn ConnectionOwner,
    outgoing: &mpsc::Sender<JsonRpcMessage>,
) -> ConnectionEnd {
    loop {
        // Room in the transport is reserved first, so a message leaves the queue only when it can
        // be handed over.
        let permit = tokio::select! {
            _ = queue.closed() => return ConnectionEnd::Closed,
            permit = outgoing.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return ConnectionEnd::Lost,
            },
        };
        let head = tokio::select! {
            _ = outgoing.closed() => return ConnectionEnd::Lost,
            head = queue.head() => match head {
                Some(head) => head,
                None => return ConnectionEnd::Closed,
            },
        };
        if let Some((id, ticket, Some(check))) = &head.request {
            if let Ok(Err(error)) = tokio::time::timeout_at(ticket.deadline(), check()).await {
                owner.rejected(id, ticket, error);
                continue;
            }
        }
        if outgoing.is_closed() {
            return ConnectionEnd::Lost;
        }
        // `claim` refuses a request that expired, which covers a check that ran out of time.
        let Some(message) = queue.take(head.sequence).and_then(|item| item.claim()) else {
            continue;
        };
        permit.send(message);
    }
}

async fn read_loop(
    owner: &dyn ConnectionOwner,
    incoming: &mut mpsc::Receiver<JsonRpcMessage>,
    handlers: &mut JoinSet<()>,
) {
    while let Some(message) = incoming.recv().await {
        while handlers.try_join_next().is_some() {}
        owner.inbound(message, handlers);
    }
}

pub(crate) async fn run_connection<T: McpTransport>(
    mut transport: T,
    mut connected: ConnectedTransport,
    queue: Arc<OutboundQueue>,
    config: ReconnectConfig,
    owner: Arc<dyn ConnectionOwner>,
) {
    // Attempts that led to connections which were lost again at once; they stay counted, so a
    // server that always dies right after its start is not restarted without end.
    let mut unstable_attempts: u32 = 0;
    loop {
        let connected_at = Instant::now();
        let ConnectedTransport { io, tasks } = connected;
        let TransportIo {
            outgoing,
            mut incoming,
        } = io;
        let mut handlers = JoinSet::new();
        let end = tokio::select! {
            end = write_loop(&queue, owner.as_ref(), &outgoing) => end,
            _ = read_loop(owner.as_ref(), &mut incoming, &mut handlers) => ConnectionEnd::Lost,
        };
        if end == ConnectionEnd::Lost {
            // Answers that arrived before the loss still count.
            while let Ok(message) = incoming.try_recv() {
                owner.inbound(message, &mut handlers);
            }
        }
        // A handler of this connection must not answer into the next one.
        handlers.abort_all();
        let fault = tasks.fault();
        drop(tasks);
        drop(outgoing);
        drop(incoming);

        if end == ConnectionEnd::Closed {
            let _ = transport.retire().await;
            return;
        }
        // Not asked to close: the end of what served this connection is unexpected.
        transport.note_unexpected_end();
        owner.connection_lost(fault, config.enabled);
        if !config.enabled {
            let _ = transport.retire().await;
            return;
        }
        if connected_at.elapsed() >= config.max_elapsed {
            unstable_attempts = 0;
        }
        match restore(&mut transport, &queue, &config, owner.as_ref(), unstable_attempts).await {
            Some((next, attempts)) => {
                connected = next;
                unstable_attempts = attempts;
            }
            None => return,
        }
    }
}

/// Returns the next connection and the attempts it took, or `None` once the client is closed.
/// `used_attempts` count against the first round only.
async fn restore<T: McpTransport>(
    transport: &mut T,
    queue: &OutboundQueue,
    config: &ReconnectConfig,
    owner: &dyn ConnectionOwner,
    mut used_attempts: u32,
) -> Option<(ConnectedTransport, u32)> {
    loop {
        let started = Instant::now();
        let mut attempt: u32 = std::mem::take(&mut used_attempts);
        let mut reason = "reconnect attempts are used up";
        let connected = loop {
            // No replacement while the old server is not shown to be gone.
            if transport.retire().await.is_err() {
                reason = "the previous server could not be shown to be gone";
                break None;
            }
            let remaining = config.max_elapsed.saturating_sub(started.elapsed());
            if remaining.is_zero() || config.max_attempts.is_some_and(|max| attempt >= max) {
                break None;
            }
            tokio::select! {
                _ = queue.closed() => return None,
                _ = tokio::time::sleep(backoff_delay(config, attempt).min(remaining)) => {}
            }
            attempt = attempt.saturating_add(1);
            // Not cancelled from here: a transport bounds its own start and keeps ownership of
            // what it started.
            if let Ok(mut next) = transport.connect().await {
                match replay_handshake(&mut next, owner.handshake(), config.handshake_timeout).await
                {
                    Ok(()) => break Some(next),
                    Err(failure) => {
                        reason = failure;
                        transport.note_unexpected_end();
                    }
                }
            }
        };
        if let Some(next) = connected {
            queue.connection_restored();
            owner.connection_restored(attempt);
            return Some((next, attempt));
        }
        owner.circuit_opened(reason, Instant::now() + config.cooldown);
        tokio::select! {
            _ = queue.closed() => {
                let _ = transport.retire().await;
                return None;
            }
            _ = queue.recovery_requested() => {}
        }
    }
}

async fn replay_handshake(
    next: &mut ConnectedTransport,
    handshake: Option<Handshake>,
    limit: Duration,
) -> Result<(), &'static str> {
    let Some(handshake) = handshake else {
        return Ok(());
    };
    const LOST: &str = "the connection ended during initialize";
    let id = JsonRpcId::String("hsk-reinitialize".to_string());
    let exchange = async {
        next.io
            .outgoing
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                id.clone(),
                "initialize",
                Some(handshake.params.clone()),
            )))
            .await
            .map_err(|_| LOST)?;
        while let Some(message) = next.io.incoming.recv().await {
            // No request of ours was sent on this connection, so only this answer matters.
            let JsonRpcMessage::Response(response) = message else {
                continue;
            };
            if response.id != id {
                continue;
            }
            let result = response
                .into_result()
                .map_err(|_| "the server refused to initialize")?;
            if !handshake.matches(&result) {
                return Err("the server changed its protocol version or capabilities");
            }
            return next
                .io
                .outgoing
                .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                    "notifications/initialized",
                    None,
                )))
                .await
                .map_err(|_| LOST);
        }
        Err(LOST)
    };
    tokio::time::timeout(limit, exchange)
        .await
        .unwrap_or(Err("initialize timed out"))
}

fn backoff_delay(config: &ReconnectConfig, attempt: u32) -> Duration {
    let base_ms = config.base_delay.as_millis().max(1);
    let max_ms = config.max_delay.as_millis().max(base_ms);
    let capped = base_ms.saturating_mul(1u128 << attempt.min(63)).min(max_ms);
    // Jitter in the upper half, so clients of one server do not return in step.
    let random = u128::from(uuid::Uuid::new_v4().as_bytes()[15]);
    let ms = capped / 2 + (capped - capped / 2) * random / 255;
    Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX))
}
