//! The egui host's MCP sessions: `mcp_wire::session` bound to egui.

use crate::mcp::host::EguiHost;
pub use mcp_wire::session::SNAPSHOT_RESOURCE;

pub type McpSession = mcp_wire::session::McpSession<EguiHost>;
pub type SwarmSafetyState = mcp_wire::session::SwarmSafetyState<EguiHost>;
