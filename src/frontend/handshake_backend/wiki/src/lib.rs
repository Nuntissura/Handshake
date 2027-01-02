//! Carries out the questions of `handshake_app_state_wiki`.

use handshake_app_state_wiki::{Answer, Ask, Content, Found, Note, Question};
use handshake_backend_loom::{filled, part, rows, text, LoomBackend};
use reqwest::Method;
use serde_json::{json, Value};

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let workspace = ask.workspace.as_str();
    let result = match &ask.question {
        Question::Read(id) => match backend.get(workspace, &route(id), &[]).await {
            Ok(sent) => content(backend, workspace, id, &sent).await,
            Err(error) => Err(error),
        },
        Question::Rebuild(id) => match backend.send_json(Method::POST, workspace, &format!("{}/regenerate", route(id)), None).await {
            Ok(sent) => content(backend, workspace, id, &sent).await,
            Err(error) => Err(error),
        },
        Question::Save { page, text } => save(backend, workspace, page, text).await,
    };
    Answer { number: ask.number, result }
}

fn route(id: &str) -> String {
    format!("wiki/{}", part(id))
}

fn is_about(sent: &Value, workspace: &str, id: &str) -> Result<(), String> {
    match (text(sent, "workspace_id")?, text(sent, "projection_id")?) == (workspace, id) {
        true => Ok(()),
        false => Err("the backend answered with another wiki page".to_owned()),
    }
}

/// Any text, also an empty one.
fn string<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value.get(field).and_then(Value::as_str).ok_or_else(|| format!("{field} must be a string"))
}

async fn content(backend: &LoomBackend, workspace: &str, id: &str, sent: &Value) -> Result<Found, String> {
    is_about(sent, workspace, id)?;
    let notes = backend.get(workspace, &format!("{}/overlays", route(id)), &[]).await?;
    let notes = rows(&notes, "the notes")?.iter().map(|row| note(row, workspace, id)).collect::<Result<_, _>>()?;
    let verdict = sent.get("staleness_verdict").and_then(|verdict| verdict.get("state")).and_then(Value::as_str);
    Ok(Found::Content(Content {
        title: string(sent, "title")?.to_owned(),
        page_type: filled(sent, "page_type")?.map(str::to_owned),
        rebuild_status: string(sent, "rebuild_status")?.to_owned(),
        sources: rows(sent.get("source_block_ids").unwrap_or(&Value::Null), "source_block_ids")?.len(),
        text: string(sent, "rendered_content")?.to_owned(),
        // Without a verdict nobody knows whether the page is up to date.
        is_stale: verdict != Some("fresh"),
        notes,
    }))
}

fn note(row: &Value, workspace: &str, id: &str) -> Result<Note, String> {
    is_about(row, workspace, id)?;
    Ok(Note { id: text(row, "overlay_id")?.to_owned(), text: string(row, "annotation")?.to_owned() })
}

async fn save(backend: &LoomBackend, workspace: &str, id: &str, text: &str) -> Result<Found, String> {
    let body = json!({ "annotation": text });
    let sent = backend.send_json(Method::POST, workspace, &format!("{}/overlays", route(id)), Some(&body)).await?;
    note(&sent, workspace, id).map(Found::Note)
}
