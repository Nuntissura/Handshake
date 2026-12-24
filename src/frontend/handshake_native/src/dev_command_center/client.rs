//! The reads and acts of the view, over the routes the backend publishes.

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::projection::{ActionAnswer, Command, Fault, Readings, Ticket};
use crate::backend_client::{AccountContext, HttpMethod, RequestSpec};
use crate::waiting_items::{send, Answer, Job};

/// The states of a job that has not ended.
const ACTIVE_STATES: [&str; 5] = ["queued", "running", "stalled", "awaiting_user", "awaiting_validation"];

/// `GET /mcp/status`: the tool servers of the backend and their requests since it started.
#[derive(Clone, Debug, Deserialize)]
pub struct McpStatus {
    pub configuration_problem: Option<String>,
    pub servers: Vec<McpServer>,
    pub requests: Vec<McpRequest>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct McpServer {
    pub server_id: String,
    pub configured: bool,
    pub network: Option<String>,
    pub tools: Vec<String>,
    pub process: McpProcess,
    pub connection: Option<String>,
    pub health: Option<McpHealth>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct McpProcess {
    pub state: String,
    pub pid: Option<u32>,
    pub starts: u64,
    pub problem: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct McpHealth {
    pub request_timeout_ms: u64,
    pub pending: u64,
    /// Requests that were given up and whose outcome at the server is unknown.
    pub unsettled: u64,
    pub timeouts: u64,
    pub reconnect_attempts: u64,
    pub last_fault: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct McpRequest {
    pub request_id: String,
    pub job_id: String,
    pub server_id: String,
    pub tool: String,
    pub state: String,
    pub started_at: String,
    pub finished_at: Option<String>,
}

/// `GET /operator-chat/swarm/budget`: the limits in force. `null` stands for no limit.
#[derive(Clone, Debug, Deserialize)]
pub struct Limits {
    pub budget: Map<String, Value>,
    pub remaining: Map<String, Value>,
    pub live_sessions: u64,
}

fn get(base_url: &str, path: &str, query: &[(&str, &str)]) -> RequestSpec {
    let mut url = format!("{base_url}{path}");
    if !query.is_empty() {
        url = reqwest::Url::parse_with_params(&url, query).map(String::from).unwrap_or(url);
    }
    RequestSpec { method: HttpMethod::Get, url, body: None }
}

/// The request that carries out `command`.
pub fn request(base_url: &str, command: &Command) -> RequestSpec {
    let (path, body) = match command {
        Command::StopJob { job_id } => (format!("/jobs/{job_id}/cancel"), None),
        Command::ResumeJob { job_id } => (format!("/jobs/{job_id}/resume"), None),
        Command::RetryAttempt { job_id, attempt_id } => (
            format!("/jobs/{job_id}/resume"),
            Some(json!({ "retry_unconfirmed_attempt": attempt_id })),
        ),
        Command::CancelToolRequest { request_id } => (format!("/mcp/requests/{request_id}/cancel"), None),
        Command::StopToolServer { server_id } => (format!("/mcp/servers/{server_id}/stop"), None),
    };
    RequestSpec { method: HttpMethod::Post, url: format!("{base_url}{path}"), body }
}

fn read_as<T: DeserializeOwned>(answer: Answer) -> Result<T, Fault> {
    let (status, body) = answer.map_err(|_| Fault::Unreachable)?;
    match status {
        200..=299 => serde_json::from_value(body).map_err(|_| Fault::Unexpected),
        401 | 403 => Err(Fault::Denied),
        404 => Err(Fault::NotPublished),
        status => Err(Fault::Status(status)),
    }
}

async fn read_jobs(base_url: &str, account: &AccountContext, workspace_id: &str) -> Result<Vec<Job>, Fault> {
    let mut jobs = Vec::new();
    for state in ACTIVE_STATES {
        let request = get(base_url, "/jobs", &[("status", state), ("wsid", workspace_id)]);
        jobs.extend(read_as::<Vec<Job>>(send(account.clone(), request).await)?);
    }
    Ok(jobs)
}

/// One reading of everything the view shows. `ticket` names the jobs that are read by their id, so that the
/// view can tell how a job ended that the person acted on.
pub async fn read(base_url: &str, account: AccountContext, workspace_id: &str, ticket: &Ticket) -> Readings {
    let jobs = read_jobs(base_url, &account, workspace_id).await;
    let mut followed = Vec::new();
    for job_id in &ticket.followed {
        let request = get(base_url, &format!("/jobs/{job_id}"), &[]);
        followed.extend(read_as::<Job>(send(account.clone(), request).await).ok());
    }
    let tools = read_as(send(account.clone(), get(base_url, "/mcp/status", &[])).await);
    let limits = read_as(send(account, get(base_url, "/operator-chat/swarm/budget", &[])).await);
    Readings { jobs, followed, tools, limits }
}

/// Sends the request of an act once. A resume is answered only when the run ends, so it can run into the
/// time limit of the request; the job's state then tells what happened.
pub async fn act(base_url: &str, account: AccountContext, command: &Command) -> ActionAnswer {
    match send(account, request(base_url, command)).await {
        Ok((200..=299, _)) => ActionAnswer::Accepted,
        Ok((status, body)) => ActionAnswer::Refused {
            status,
            code: body["error"].as_str().unwrap_or_default().to_owned(),
        },
        Err(_) => ActionAnswer::NoAnswer,
    }
}
