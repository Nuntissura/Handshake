//! The MCP servers a person has configured. Nothing is configured by default, and a job or a model
//! names only the id of a server and one of its listed tools.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use super::gate::canonical_mcp_tool_id;

/// Overrides the place of the server list.
pub const MCP_SERVERS_CONFIG_PATH_ENV: &str = "HANDSHAKE_MCP_SERVERS_CONFIG_PATH";
/// The server list in Handshake's data folder.
pub const MCP_SERVERS_CONFIG_FILE_NAME: &str = "mcp_servers.json";

const MAX_CONFIG_BYTES: u64 = 512 * 1024;
const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum McpConfigError {
    /// Carries a place in the file and never a value from it, because values may be secrets.
    #[error("HSK-MCP-400-CONFIG: {0}")]
    Invalid(String),
    #[error("HSK-MCP-500-CONFIG-READ: the MCP server list cannot be read")]
    Unreadable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpNetworkAccess {
    #[default]
    None,
    /// Outbound connections only.
    Outbound,
}

/// One tool that a person has confirmed. A server runs nothing that is not listed.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpToolConfig {
    /// The name the server knows the tool by.
    pub name: String,
    pub input_schema: Value,
    /// `READ`, `WRITE` or `EXECUTE`.
    pub side_effect: String,
    #[serde(default = "non_idempotent")]
    pub idempotency: String,
    /// The capability a job needs to call the tool.
    pub capability: String,
    /// Allows a tool that would otherwise need consent to run without asking.
    #[serde(default)]
    pub approved_without_prompt: bool,
    /// The argument that holds a path; it has to stay inside the read or write paths.
    #[serde(default)]
    pub path_argument: Option<String>,
}

fn non_idempotent() -> String {
    "NON_IDEMPOTENT".to_string()
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    pub id: String,
    pub program: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    /// The environment the server gets besides what Windows needs to start a program.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub working_dir: Option<PathBuf>,
    #[serde(default)]
    pub read_paths: Vec<PathBuf>,
    #[serde(default)]
    pub write_paths: Vec<PathBuf>,
    #[serde(default)]
    pub network: McpNetworkAccess,
    #[serde(default = "default_request_timeout_ms")]
    pub request_timeout_ms: u64,
    #[serde(default = "default_startup_timeout_ms")]
    pub startup_timeout_ms: u64,
    #[serde(default = "default_memory_limit_mb")]
    pub memory_limit_mb: u64,
    #[serde(default)]
    pub tools: Vec<McpToolConfig>,
}

fn default_request_timeout_ms() -> u64 {
    60_000
}
fn default_startup_timeout_ms() -> u64 {
    30_000
}
fn default_memory_limit_mb() -> u64 {
    1024
}

// Arguments and environment values may be secrets.
impl fmt::Debug for McpServerConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpServerConfig")
            .field("id", &self.id)
            .field("args", &self.args.len())
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("tools", &self.tools.len())
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerList {
    schema_version: u32,
    #[serde(default)]
    servers: Vec<McpServerConfig>,
}

/// Where the server list comes from. A settings page can replace the file behind this.
pub trait McpServerStore: Send + Sync {
    fn load(&self) -> Result<Vec<McpServerConfig>, McpConfigError>;
}

pub struct FileMcpServerStore {
    path: PathBuf,
    /// A file that was named explicitly has to exist.
    required: bool,
}

impl FileMcpServerStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            required: true,
        }
    }

    pub fn from_environment() -> Self {
        if let Some(path) = std::env::var_os(MCP_SERVERS_CONFIG_PATH_ENV) {
            return Self::new(PathBuf::from(path));
        }
        let data_dir = std::env::var_os("HANDSHAKE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                crate::api::paths::repo_root()
                    .ok()
                    .map(|root| root.join("data"))
            })
            .unwrap_or_default();
        Self {
            path: data_dir.join(MCP_SERVERS_CONFIG_FILE_NAME),
            required: false,
        }
    }
}

impl McpServerStore for FileMcpServerStore {
    fn load(&self) -> Result<Vec<McpServerConfig>, McpConfigError> {
        let metadata = match std::fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !self.required => {
                return Ok(Vec::new())
            }
            Err(_) => return Err(McpConfigError::Unreadable),
        };
        if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
            return Err(McpConfigError::Invalid(
                "the server list is not a file within the size limit".to_string(),
            ));
        }
        let bytes = std::fs::read(&self.path).map_err(|_| McpConfigError::Unreadable)?;
        parse_server_list(&bytes)
    }
}

pub fn parse_server_list(bytes: &[u8]) -> Result<Vec<McpServerConfig>, McpConfigError> {
    let list: ServerList = serde_json::from_slice(bytes).map_err(|error| {
        McpConfigError::Invalid(format!(
            "line {} column {} does not fit the format",
            error.line(),
            error.column()
        ))
    })?;
    if list.schema_version != SCHEMA_VERSION {
        return Err(McpConfigError::Invalid(
            "unsupported schema_version".to_string(),
        ));
    }
    let mut ids = HashSet::new();
    for (index, server) in list.servers.iter().enumerate() {
        validate_server(server).map_err(|problem| {
            McpConfigError::Invalid(format!("server entry {index}: {problem}"))
        })?;
        if !ids.insert(server.id.as_str()) {
            return Err(McpConfigError::Invalid(format!(
                "server entry {index}: the id is used twice"
            )));
        }
    }
    Ok(list.servers)
}

fn validate_server(server: &McpServerConfig) -> Result<(), &'static str> {
    let id_ok = !server.id.is_empty()
        && server.id.len() <= 64
        && server
            .id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte));
    if !id_ok {
        return Err("the id needs 1 to 64 of a-z, 0-9, '-' and '_'");
    }
    // The running image is compared with this file when a left-over process is ended.
    let is_exe = server
        .program
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if !server.program.is_absolute() || !is_exe {
        return Err("program has to be the full path of an .exe file");
    }
    if server
        .working_dir
        .iter()
        .chain(&server.read_paths)
        .chain(&server.write_paths)
        .any(|path| !Path::is_absolute(path))
    {
        return Err("working_dir, read_paths and write_paths need full paths");
    }
    if server.request_timeout_ms == 0
        || server.startup_timeout_ms == 0
        || server.memory_limit_mb == 0
    {
        return Err("time limits and the memory limit have to be above zero");
    }
    let mut names = HashSet::new();
    for tool in &server.tools {
        // The gate compares tools by this id, so two names must not fall together.
        if tool.name.trim().is_empty()
            || !names.insert(canonical_mcp_tool_id(&server.id, &tool.name))
        {
            return Err("every tool needs its own name");
        }
        if !tool.input_schema.is_object() {
            return Err("every tool needs an input_schema object");
        }
        if !matches!(tool.side_effect.as_str(), "READ" | "WRITE" | "EXECUTE") {
            return Err("side_effect is READ, WRITE or EXECUTE");
        }
        if !matches!(
            tool.idempotency.as_str(),
            "IDEMPOTENT" | "IDEMPOTENT_WITH_KEY" | "NON_IDEMPOTENT"
        ) {
            return Err("idempotency is IDEMPOTENT, IDEMPOTENT_WITH_KEY or NON_IDEMPOTENT");
        }
        if tool.capability.trim().is_empty() {
            return Err("every tool needs a capability");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_list_errors_and_debug_output_hold_no_configured_values() {
        let listed = br#"{"schema_version":1,"servers":[{"id":"s","program":"C:\\s.exe",
            "args":["hsk-secret-arg"],"env":{"TOKEN":"hsk-secret-env"}}]}"#;
        let servers = parse_server_list(listed).expect("a valid server list");
        assert!(!format!("{servers:?}").contains("hsk-secret"));

        let wrong = br#"{"schema_version":1,"servers":[{"id":"s","program":"C:\\s.exe",
            "env":"hsk-secret-env"}]}"#;
        let error = parse_server_list(wrong).expect_err("env has to be a map");
        assert!(!error.to_string().contains("hsk-secret"));
    }
}
