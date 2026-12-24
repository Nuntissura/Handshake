use tokio::io::DuplexStream;

use super::framing::line_connection;
use super::{ConnectedTransport, McpTransport, DEFAULT_MAX_MESSAGE_BYTES};
use crate::mcp::errors::{McpError, McpResult};

pub struct DuplexTransport {
    stream: Option<DuplexStream>,
    max_message_bytes: usize,
}

impl DuplexTransport {
    pub fn new(stream: DuplexStream) -> Self {
        Self {
            stream: Some(stream),
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
        }
    }

    pub fn with_max_message_bytes(mut self, max_message_bytes: usize) -> Self {
        self.max_message_bytes = max_message_bytes;
        self
    }
}

#[async_trait::async_trait]
impl McpTransport for DuplexTransport {
    async fn connect(&mut self) -> McpResult<ConnectedTransport> {
        let stream = self
            .stream
            .take()
            .ok_or_else(|| McpError::Transport("DuplexTransport already connected".to_string()))?;

        let (read_half, write_half) = tokio::io::split(stream);
        Ok(line_connection(
            read_half,
            write_half,
            self.max_message_bytes,
        ))
    }
}
