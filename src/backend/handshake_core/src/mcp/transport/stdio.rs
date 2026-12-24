use std::process::Stdio;

use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use super::framing::line_connection;
use super::{ConnectedTransport, McpTransport, DEFAULT_MAX_MESSAGE_BYTES};
use crate::mcp::errors::{McpError, McpResult};
use crate::mcp::jsonrpc::JsonRpcMessage;

pub struct StdioTransport {
    cmd: String,
    args: Vec<String>,
    child: Option<Child>,
    /// Closed once the connection made for `child` has ended.
    outgoing: Option<mpsc::WeakSender<JsonRpcMessage>>,
}

impl StdioTransport {
    pub fn new(cmd: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            cmd: cmd.into(),
            args,
            child: None,
            outgoing: None,
        }
    }
}

#[async_trait::async_trait]
impl McpTransport for StdioTransport {
    async fn connect(&mut self) -> McpResult<ConnectedTransport> {
        if let Some(mut existing) = self.child.take() {
            match existing.try_wait() {
                Ok(Some(_status)) => {
                    // child already exited; allow reconnect
                }
                Ok(None) => {
                    let connection_severed = self
                        .outgoing
                        .as_ref()
                        .is_some_and(|outgoing| {
                            outgoing.upgrade().map_or(true, |sender| sender.is_closed())
                        });
                    if connection_severed {
                        // The replacement waits until the old child is gone.
                        existing
                            .kill()
                            .await
                            .map_err(|e| McpError::Transport(e.to_string()))?;
                    } else {
                        self.child = Some(existing);
                        return Err(McpError::Transport(
                            "StdioTransport already connected".to_string(),
                        ));
                    }
                }
                Err(e) => return Err(McpError::Transport(e.to_string())),
            }
        }

        let mut command = Command::new(&self.cmd);
        command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // HBR-QUIET: a backgrounded MCP server must not pop a console window on
        // Windows. tokio's Command exposes creation_flags as an inherent method
        // on Windows, so no CommandExt import is needed here.
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command
            .spawn()
            .map_err(|e| McpError::Transport(e.to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Transport("child stdin missing".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("child stdout missing".to_string()))?;

        self.child = Some(child);
        let connected = line_connection(stdout, stdin, DEFAULT_MAX_MESSAGE_BYTES);
        self.outgoing = Some(connected.io.outgoing.downgrade());
        Ok(connected)
    }
}
