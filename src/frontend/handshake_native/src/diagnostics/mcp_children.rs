//! Palmistry watch of the MCP server processes the backend runs for the signed-in login.
//!
//! The process ids come from `GET /mcp/status` and go to the app-owned watcher through the existing
//! child-watch queue. A third-party MCP server publishes no progress counter, so none is written
//! here either: the watcher holds each server process and never a baseline for it, and therefore
//! never reports a stall. A server that no longer runs is deregistered, with the backend's word on whether it
//! ended without being asked to: only such an end shows in the Diagnostics panel.

use handshake_backend_connection::Authorize as _;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use super::{enqueue_palmistry_mcp_server, enqueue_palmistry_mcp_server_deregister};
use crate::local_account::AuthenticatedContext;

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Time after which the watcher notes, once, that a server has no progress counter.
const NO_COUNTER_NOTE_AFTER: Duration = Duration::from_secs(5);

static FOLLOWED_LOGIN: Mutex<Weak<AuthenticatedContext>> = Mutex::new(Weak::new());

/// A server process: its OS process id, the watch id taken from the backend's process record, and the
/// creation time that with the pid names the process.
type ServerProcess = (u32, u64, Option<u64>);

/// The servers of one status read: the running ones, and the watch ids of the processes that ended without
/// being asked to.
struct Servers {
    running: HashSet<ServerProcess>,
    ended_unexpectedly: HashSet<u64>,
}

fn is_followed(account: &Arc<AuthenticatedContext>) -> bool {
    FOLLOWED_LOGIN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
        .is_some_and(|followed| Arc::ptr_eq(&followed, account))
}

/// Follows the MCP server processes of `account`. The first call of a login starts the follower, later
/// calls do nothing, and the follower ends with that login.
pub fn follow_mcp_server_processes(
    runtime: &tokio::runtime::Handle,
    account: &Arc<AuthenticatedContext>,
    base_url: &str,
) {
    if !account.is_active() || is_followed(account) {
        return;
    }
    *FOLLOWED_LOGIN
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(account);
    let account = Arc::clone(account);
    let url = format!("{base_url}/mcp/status");
    runtime.spawn(async move {
        let mut watched = HashSet::new();
        while account.is_active() && is_followed(&account) {
            // An unanswered or refused read changes nothing: it is no evidence that a server ended.
            if let Some(servers) = read_servers(&account, &url).await {
                apply(&mut watched, servers);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    });
}

fn watch_id(process_uuid: &serde_json::Value) -> Option<u64> {
    let record = uuid::Uuid::parse_str(process_uuid.as_str()?).ok()?;
    Some(record.as_u128() as u64)
}

async fn read_servers(account: &AuthenticatedContext, url: &str) -> Option<Servers> {
    let client = handshake_backend_connection::shared_client();
    let request = account
        .authorize(client.get(url).timeout(REQUEST_TIMEOUT))
        .ok()?;
    let response = client.execute(request).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let status: serde_json::Value = response.json().await.ok()?;
    let servers = status.get("servers")?.as_array()?;
    let processes = servers.iter().map(|server| &server["process"]);
    Some(Servers {
        running: processes
            .clone()
            .filter(|process| process["state"] == "running")
            .filter_map(|process| {
                Some((
                    u32::try_from(process["pid"].as_u64()?).ok()?,
                    watch_id(&process["process_uuid"])?,
                    process["creation_time_100ns"].as_u64(),
                ))
            })
            .collect(),
        ended_unexpectedly: processes
            .filter_map(|process| watch_id(&process["ended_unexpectedly"]))
            .collect(),
    })
}

fn apply(watched: &mut HashSet<ServerProcess>, servers: Servers) {
    let running = servers.running;
    for &(pid, watch_id, created) in running.difference(watched) {
        let never_written =
            std::env::temp_dir().join(format!("handshake-mcp-no-counter-{watch_id:x}"));
        enqueue_palmistry_mcp_server(pid, watch_id, created, never_written, NO_COUNTER_NOTE_AFTER);
    }
    for &(pid, watch_id, _) in watched.difference(&running) {
        let unexpected = servers.ended_unexpectedly.contains(&watch_id);
        enqueue_palmistry_mcp_server_deregister(pid, watch_id, unexpected);
    }
    *watched = running;
}
