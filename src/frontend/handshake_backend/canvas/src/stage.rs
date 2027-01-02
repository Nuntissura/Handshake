//! A capture from Stage as a card on a canvas.

use handshake_app_state_canvas::{Board, Created, Frame};
use handshake_backend_loom::{filled, part, text, LoomBackend};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const SCHEMA: &str = "handshake.canvas-stage-capture-ref.v1";

/// Which capture a card shows. It is stored in the text of the card, and the card is found by it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capture {
    schema_id: String,
    pub artifact_id: String,
    pub sha256: String,
    pub manifest_ref: String,
    pub causal_action_id: String,
}

impl Capture {
    pub fn new(artifact_id: String, sha256: String, manifest_ref: String, causal_action_id: String) -> Self {
        Self { schema_id: SCHEMA.to_owned(), artifact_id, sha256, manifest_ref, causal_action_id }
    }

    fn title(&self) -> String {
        format!("Stage capture {}", self.artifact_id)
    }
}

/// The card of this capture: the one that is there, or a new one.
pub async fn ensure_card(
    backend: &LoomBackend,
    board: &Board,
    capture: &Capture,
    frame: Frame,
) -> Result<Created, String> {
    if let Some(card) = find(backend, board, capture).await? {
        return Ok(card);
    }
    let body = serde_json::to_string(capture).map_err(|error| error.to_string())?;
    let card = json!({ "title": capture.title(), "body": body, "stage_provenance": capture });
    let error = match crate::create(backend, board, "cards", crate::with_frame(card, frame)).await {
        Ok(created) => return Ok(created),
        Err(error) => error,
    };
    // The answer may be lost while the card is there.
    match find(backend, board, capture).await {
        Ok(Some(card)) => Ok(card),
        Ok(None) => Err(error.to_string()),
        Err(again) => Err(format!("{error}; whether the card is there could not be read: {again}")),
    }
}

async fn find(backend: &LoomBackend, board: &Board, capture: &Capture) -> Result<Option<Created>, String> {
    for card in crate::load(backend, board).await?.placements {
        let block = backend.get(&board.workspace, &format!("blocks/{}", part(&card.placed_block_id)), &[]).await?;
        if block.get("title").and_then(Value::as_str) != Some(capture.title().as_str()) {
            continue;
        }
        let document = match filled(&block, "document_id")? {
            Some(document) => document,
            None => text(&block, "block_id")?,
        };
        let path = format!("knowledge/documents/{}", part(document));
        let (run, session) = (format!("native-editor-doc-{document}"), format!("stage-canvas-reconcile-{}", board.canvas));
        let (status, body) = backend
            .reach(Method::GET, &path, crate::QUICK, |request| {
                request
                    .header("x-hsk-actor-id", "handshake-native-editor")
                    .header("x-hsk-kernel-task-run-id", run)
                    .header("x-hsk-session-run-id", session)
            })
            .await?;
        let answer = crate::accepted(&Method::GET, status, &body)?;
        if named(answer.get("document").unwrap_or(&Value::Null)).as_ref() == Some(capture) {
            return Ok(Some(Created {
                placement: card.placement_id,
                block: card.placed_block_id,
                frame: Frame { x: card.x, y: card.y, w: card.w, h: card.h },
                by_request: false,
            }));
        }
    }
    Ok(None)
}

/// The capture that is named anywhere in a document.
fn named(value: &Value) -> Option<Capture> {
    match value {
        Value::String(text) => serde_json::from_str(text).ok(),
        Value::Array(values) => values.iter().find_map(named),
        Value::Object(values) => values.values().find_map(named),
        _ => None,
    }
}

/// Takes the card away that [`ensure_card`] made, when its target is gone. A lost answer is asked for once more: the
/// backend removes the card only once.
pub async fn take_back(
    backend: &LoomBackend,
    board: &Board,
    created: &Created,
    capture: &Capture,
) -> Result<(), String> {
    if !created.by_request {
        return Err("the card was there before this capture, so it stays".to_owned());
    }
    let path = format!(
        "workspaces/{}/loom/{}/stage-cards/{}/compensate",
        board.workspace, crate::route(board), part(&created.placement)
    );
    let body = json!({ "placed_block_id": created.block, "stage_provenance": capture });
    let mut error = String::new();
    for _ in 0..2 {
        match backend.reach(Method::POST, &path, crate::QUICK, |request| request.json(&body)).await {
            Ok((status, _)) if !status.is_success() => return Err(format!("POST non-success status {status}")),
            Ok((status, answer)) => match crate::accepted(&Method::POST, status, &answer) {
                Ok(answer) if answer.get("removed_by_request").is_some_and(Value::is_boolean) => return Ok(()),
                Ok(_) => error = "removed_by_request must be a bool".to_owned(),
                Err(unreadable) => error = unreadable,
            },
            Err(lost) => error = lost,
        }
    }
    Err(format!("the card was asked away twice without a clear answer: {error}"))
}
