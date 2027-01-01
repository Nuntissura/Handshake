//! The MCP tools live in `mcp_wire::tools`, shared with the Vulkan shell.

pub use mcp_wire::tools::{
    dispatch_request, McpError, McpRequest, McpResponse, McpToolError, SessionToken,
    ERR_ACTION_QUEUE_FULL, ERR_INVALID_PARAMS, ERR_LEASE_TIMEOUT, ERR_METHOD_NOT_FOUND,
    ERR_RATE_LIMITED, ERR_TOOL_FAILED, ERR_UNAUTHORIZED,
};
