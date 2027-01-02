//! The requests to the backend.

use std::rc::Rc;
use std::time::Duration;

use handshake_loom_search_query::wire::{Answer, Ask};
use handshake_shell_backend::{Backend, Running};
use reqwest::Method;

const PATIENCE: Duration = Duration::from_secs(30);

pub type Asked = Running<Result<Answer, String>>;

pub fn ask(backend: &Rc<Backend>, workspace: &str, ask: &Ask) -> Asked {
    let path = format!("/workspaces/{workspace}/loom/notes/search");
    let request = backend.request_with(Method::POST, &path, |request| request.json(ask).timeout(PATIENCE));
    backend.run(async move {
        let answer = request.send().await?;
        let status = answer.status();
        let body = answer.bytes().await.map_err(|error| error.to_string())?;
        if status.is_success() {
            let odd = |error| format!("The backend answered something else: {error}");
            return serde_json::from_slice(&body).map_err(odd);
        }
        let reason = serde_json::from_slice::<serde_json::Value>(&body).ok();
        let reason = reason.and_then(|body| Some(body["reason"].as_str()?.to_owned()));
        Err(reason.unwrap_or_else(|| format!("The backend answered with {status}.")))
    })
}
