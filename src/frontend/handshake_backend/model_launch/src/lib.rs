//! Creates the job of a model session.

use std::time::Duration;

use handshake_app_state_model_launch::{Answer, Ask, Form, Job};
use handshake_backend_loom::LoomBackend;
use reqwest::Method;
use serde_json::{json, Value};

/// Longer than the 120 s the job itself may take, so that no job stays behind whose answer nobody heard.
const TIMEOUT: Duration = Duration::from_secs(130);

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let result = create(backend, &ask.session, &ask.form).await;
    Answer { session: ask.session, result }
}

async fn create(backend: &LoomBackend, session: &str, form: &Form) -> Result<Job, String> {
    let body = request(session, form);
    let (status, answer) = backend.reach(Method::POST, "jobs", TIMEOUT, |request| request.json(&body)).await?;
    if !status.is_success() {
        return Err(format!("the backend answered {status}"));
    }
    let answer: Value = serde_json::from_slice(&answer).map_err(|error| error.to_string())?;
    let field = |name: &str| answer[name].as_str().map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
    Ok(Job { id: field("job_id").ok_or("the answer names no job")?, workflow: field("id"), state: field("status") })
}

/// The launch is made by a person, so it names no work packet, and it has no first message: messages come later.
fn request(session: &str, form: &Form) -> Value {
    let (provider, folder) = (form.provider.as_str(), form.folder.trim());
    json!({
        "job_kind": "model_run",
        "protocol_id": "protocol-default",
        "job_inputs": {
            "launch_surface": "handshake_native",
            "launch_mode": "workspace_model_session",
            "session_id": session,
            "workspace_id": form.workspace.trim(),
            "workspace_folder": folder,
            "working_dir": folder,
            "model_provider": provider,
            "model_id": form.model.trim(),
            "backend": provider,
            "wrapper": form.wrapper.trim(),
            "role": "assistant",
            "lane": "PRIMARY",
            "priority": 50,
            "retry_backoff": "exponential",
            "timeout_ms": 120000,
            "max_tokens_budget": 4096,
            "max_retries": 3,
            "parameter_class": "default",
            "execution_mode": "STANDARD",
            "memory_policy": "EPHEMERAL",
            "capability_grants": [],
            "capability_token_ids": [],
            "session_messages": [],
        },
    })
}
