//! Reads and sets how many model sessions may run at the same time.

use std::time::Duration;

use handshake_app_state_session_limit::{Answer, Ask, Limit};
use handshake_backend_loom::LoomBackend;
use reqwest::Method;
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(5);

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    Answer { turn: ask.turn, result: limit(backend, ask.set).await }
}

async fn limit(backend: &LoomBackend, set: Option<usize>) -> Result<Limit, String> {
    let method = if set.is_some() { Method::PUT } else { Method::GET };
    let fill = |request: reqwest::RequestBuilder| match set {
        Some(limit) => request.json(&json!({ "max_concurrent": limit })),
        None => request,
    };
    let (status, body) = backend.reach(method, "operator-chat/swarm/max-concurrent", TIMEOUT, fill).await?;
    if !status.is_success() {
        return Err(format!("the backend answered {status}"));
    }
    let answer: Value = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
    let number = |field: &str| {
        let number = answer[field].as_u64().and_then(|number| usize::try_from(number).ok());
        number.ok_or_else(|| format!("{field} must be a number"))
    };
    Ok(Limit {
        requested: number("requested")?,
        max_concurrent: number("max_concurrent")?,
        fully_applied: answer["fully_applied"].as_bool().ok_or("fully_applied must be true or false")?,
        live_sessions: number("live_sessions")?,
    })
}
