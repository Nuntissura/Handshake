//! Changes the title of a note or a block.

use std::time::Duration;

use handshake_app_state_rename::{Answer, Ask, Kind, Target};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// `run` names this start of the app in the records of the backend.
pub async fn ask(backend: &LoomBackend, workspace: &str, run: &str, ask: Ask) -> Answer {
    let Ask { number, target, title } = ask;
    let key = target.key();
    let result = send(backend, workspace, run, target, &title).await;
    Answer { number, key, result }
}

async fn send(backend: &LoomBackend, workspace: &str, run: &str, target: Target, title: &str) -> Result<(), String> {
    let Target { kind, id, expected_updated_at } = target;
    let mut body = json!({ "title": title });
    if let Some(moment) = expected_updated_at {
        body["expected_updated_at"] = json!(moment);
    }
    let route = part(&id);
    if kind == Kind::Block {
        return backend.change(Method::PATCH, workspace, &format!("blocks/{route}"), Some(&body)).await;
    }
    let (status, answer) = backend
        .reach(Method::POST, &format!("knowledge/documents/{route}/rename"), REQUEST_TIMEOUT, |request| {
            request
                .header("x-hsk-actor-id", "handshake-native-editor")
                .header("x-hsk-actor-kind", "operator")
                .header("x-hsk-kernel-task-run-id", format!("native-editor-doc-{id}"))
                .header("x-hsk-session-run-id", run)
                .header("x-hsk-correlation-id", format!("native-editor-save-{id}-{}", uuid::Uuid::new_v4()))
                .json(&body)
        })
        .await?;
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::CONFLICT {
        return Err("it was changed in the meantime; its title is being read again".to_owned());
    }
    let answer: Value = serde_json::from_slice(&answer).unwrap_or_default();
    let reason = answer["detail"].as_str().or(answer["error"].as_str()).unwrap_or_default();
    Err(format!("{status} {reason}").trim_end().to_owned())
}
