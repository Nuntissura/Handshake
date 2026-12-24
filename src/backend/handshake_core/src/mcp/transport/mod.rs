pub mod duplex;
pub(crate) mod framing;
mod queue;
pub mod reconnect;
pub mod server_process;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::mcp::errors::McpResult;
use crate::mcp::jsonrpc::JsonRpcMessage;

pub(crate) use queue::{OutboundQueue, RequestTicket};
pub use queue::{
    DispatchCheck, McpConnectionState, McpLimits, McpQueueHealth, DEFAULT_MAX_MESSAGE_BYTES,
};
pub use reconnect::ReconnectConfig;

/// Messages that may wait inside one connection. The bounded request queue of the client holds
/// what waits beyond this, so a slow server or reader pushes back instead of growing memory.
pub const OUTGOING_CHANNEL_CAPACITY: usize = 1;
pub const INCOMING_CHANNEL_CAPACITY: usize = 4;

pub struct TransportIo {
    pub outgoing: mpsc::Sender<JsonRpcMessage>,
    pub incoming: mpsc::Receiver<JsonRpcMessage>,
}

/// Why a connection ended on its own side, if the transport knows.
pub type TransportFault = Arc<OnceLock<&'static str>>;

pub struct TransportTasks {
    handles: Vec<tokio::task::JoinHandle<()>>,
    fault: TransportFault,
}

impl TransportTasks {
    pub fn new(handles: Vec<tokio::task::JoinHandle<()>>) -> Self {
        Self {
            handles,
            fault: TransportFault::default(),
        }
    }

    pub fn with_fault(mut self, fault: TransportFault) -> Self {
        self.fault = fault;
        self
    }

    pub fn fault(&self) -> Option<&'static str> {
        self.fault.get().copied()
    }
}

impl Drop for TransportTasks {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            handle.abort();
        }
    }
}

pub struct ConnectedTransport {
    pub io: TransportIo,
    pub tasks: TransportTasks,
}

#[async_trait]
pub trait McpTransport: Send {
    async fn connect(&mut self) -> McpResult<ConnectedTransport>;

    /// Ends what the last connection left behind before another one is made. An error means the
    /// old server could not be shown to be gone, so no replacement may be started.
    async fn retire(&mut self) -> McpResult<()> {
        Ok(())
    }

    /// Told before [`retire`](Self::retire) when the last connection was lost, not closed on request.
    fn note_unexpected_end(&mut self) {}
}
