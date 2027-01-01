//! The one question `GET /health` of `handshake_app_state_background::BackendReach`. It carries no sign-in.

use std::time::Duration;

use handshake_app_state_background::HealthInfo;
use handshake_backend_connection::{build_client, http::REQUEST_TIMEOUT};
use serde_json::Value;

/// A backend that accepts the connection and then says nothing counts as gone after this time.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Whether the backend at this address runs. Anything but a complete, consistent answer is an error.
pub async fn ask(backend: &str) -> Result<HealthInfo, String> {
    // A client of its own: the kept connections of the shared one would hide that the backend is gone.
    let url = format!("{}/health", backend.trim_end_matches('/'));
    let response = build_client(REQUEST_TIMEOUT).get(url).timeout(ANSWER_WITHIN).send().await;
    let response = response.map_err(|error| format!("http: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("http: non-success status {}", response.status()));
    }
    let answer = response.json().await.map_err(|error| format!("parse: {error}"))?;
    read(&answer).map_err(|why| format!("parse: {why}"))
}

fn read(answer: &Value) -> Result<HealthInfo, String> {
    let status = one_of(answer, "status", &["ok", "error"])?;
    let database = one_of(answer, "db_status", &["ok", "error"])?;
    if status != database {
        return Err(format!(
            "health response fields are inconsistent: `status` is `{status}` while `db_status` is `{database}`"
        ));
    }
    let migration = match answer.get("migration_version") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value.as_i64().ok_or("health response field `migration_version` must be an integer or null")?,
        ),
    };
    Ok(HealthInfo { status, database, migration })
}

fn one_of(answer: &Value, field: &str, allowed: &[&str]) -> Result<String, String> {
    answer
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| allowed.contains(value))
        .map(str::to_owned)
        .ok_or_else(|| format!("health response field `{field}` must be one of {allowed:?}"))
}
