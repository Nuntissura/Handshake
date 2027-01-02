//! Reads the events of one workspace. Without a workspace the backend refuses: nobody may read all events.

use std::time::Duration;

use handshake_app_state_flight_recorder::{Answer, Ask, Events};
use handshake_backend_loom::LoomBackend;
use reqwest::Method;

const LIMIT: Duration = Duration::from_secs(30);

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    Answer { turn: ask.turn, result: read(backend, &ask.workspace).await }
}

async fn read(backend: &LoomBackend, workspace: &str) -> Result<Events, String> {
    let fill = |request: reqwest::RequestBuilder| request.query(&[("wsid", workspace)]);
    let (status, body) = backend.reach(Method::GET, "api/flight_recorder", LIMIT, fill).await?;
    if !status.is_success() {
        return Err(format!("the backend answered {status}"));
    }
    Events::read(&serde_json::from_slice(&body).map_err(|error| error.to_string())?)
}
