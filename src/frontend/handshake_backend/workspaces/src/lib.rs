//! Carries out the questions of `handshake_app_state_workspace` at the person's own backend, for one sign-in.

pub mod opening;
pub mod readback;

pub use opening::open;
pub use readback::Readback;

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_session::{context::ENDED, AuthenticatedContext};
use handshake_app_state_workspace::ProjectItem;
use handshake_backend_connection::{shared_client, Authorize};
use serde_json::Value;

/// A slow backend must show as a failure, not as a list that never comes.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// The workspaces of this account, in the order of the backend. A row without an id is left out.
pub async fn list(backend: &str, account: Option<Arc<AuthenticatedContext>>) -> Result<Vec<ProjectItem>, String> {
    let account = account.ok_or("http: Account login required")?;
    let client = shared_client();
    let request = client.get(format!("{backend}/workspaces")).timeout(LIST_TIMEOUT);
    let request = account.authorize(request).map_err(|error| format!("http: {error}"))?;
    let response = client.execute(request).await.map_err(|error| format!("http: {error}"))?;
    account.observe_status(response.status());
    if !response.status().is_success() {
        return Err(format!("http: non-success status {}", response.status()));
    }
    let answer: Value = response.json().await.map_err(|error| format!("parse: {error}"))?;
    if !account.is_active() {
        return Err(format!("http: {ENDED}"));
    }
    let rows = answer.as_array().ok_or("parse: expected a JSON array of workspaces")?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let id = row.get("id")?.as_str()?;
            let name = row.get("name").and_then(Value::as_str).unwrap_or(id);
            Some(ProjectItem::new(id, name))
        })
        .collect())
}
