//! Carries out the questions of `handshake_app_state_canvas`.

mod atelier;
pub mod stage;
pub mod undo;
mod wire;

use std::time::Duration;

use handshake_app_state_canvas::card::{BlockError, LiveBlock};
use handshake_app_state_canvas::{Answer, Ask, Board, Change, Created, Done, Found, Frame, Loaded, Question, Section};
use handshake_backend_loom::{filled, links, part, text, LoomBackend};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

pub(crate) const QUICK: Duration = Duration::from_secs(5);
/// A new card runs through authorization, a new note with its index, the card itself and a read of the block.
pub(crate) const CREATE: Duration = Duration::from_secs(30);

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let found = match &ask.question {
        Question::Board => Found::Board(load(backend, &ask.board).await),
        Question::Block(id) => Found::Block(block(backend, &ask.board.workspace, id).await),
        Question::Change(change) => Found::Change(carry_out(backend, &ask.board, change).await),
    };
    Answer { number: ask.number, found }
}

pub(crate) fn route(board: &Board) -> String {
    format!("canvas-boards/{}", part(&board.canvas))
}

pub(crate) fn card_route(placement: &str) -> String {
    format!("canvas-placements/{}", part(placement))
}

pub(crate) async fn load(backend: &LoomBackend, board: &Board) -> Result<Loaded, String> {
    wire::loaded(&backend.get(&board.workspace, &route(board), &[]).await?)
}

async fn block(backend: &LoomBackend, workspace: &str, id: &str) -> Result<LiveBlock, BlockError> {
    let unavailable = BlockError::Unavailable;
    let path = format!("workspaces/{workspace}/loom/blocks/{}", part(id));
    let (status, body) = backend.reach(Method::GET, &path, QUICK, |request| request).await.map_err(unavailable)?;
    if status == StatusCode::NOT_FOUND {
        return Err(BlockError::Missing);
    }
    let read = || -> Result<LiveBlock, String> {
        let block = accepted(&Method::GET, status, &body)?;
        if (text(&block, "workspace_id")?, text(&block, "block_id")?) != (workspace, id) {
            return Err("the backend answered with another block".to_owned());
        }
        Ok(LiveBlock {
            title: filled(&block, "title")?.map(str::to_owned),
            content_type: text(&block, "content_type")?.to_owned(),
            content_hash: filled(&block, "content_hash")?.map(str::to_owned),
        })
    };
    read().map_err(unavailable)
}

/// The JSON of an answer that is not a refusal.
pub(crate) fn accepted(method: &Method, status: StatusCode, body: &[u8]) -> Result<Value, String> {
    match status.is_success() {
        true => serde_json::from_slice(body).map_err(|error| error.to_string()),
        false => Err(format!("{method} non-success status {status}")),
    }
}

async fn carry_out(backend: &LoomBackend, board: &Board, change: &Change) -> Result<Done, String> {
    let workspace = board.workspace.as_str();
    match change {
        Change::Resize { placement, w, h } => patch(backend, workspace, placement, json!({ "w": w, "h": h })).await,
        Change::Move { placement, x, y, section } => {
            let mut body = group(section);
            body["x"] = json!(x);
            body["y"] = json!(y);
            patch(backend, workspace, placement, body).await
        }
        Change::Assign { placement, section } => patch(backend, workspace, placement, group(section)).await,
        Change::Place { block, frame } => place(backend, board, block, *frame, &[]).await.map(Done::Created),
        Change::PlaceAtelier { item, frame } => match atelier::place(backend, board, item, *frame).await {
            Ok(created) => Ok(Done::Created(created)),
            Err(reason) => Err(format!("\"{}\" was not put on the canvas: {reason}.", item.label)),
        },
        Change::AddCard { title, frame } => {
            let body = with_frame(json!({ "title": title, "body": "" }), *frame);
            create(backend, board, "cards", body).await.map(Done::Created).map_err(|error| error.to_string())
        }
        Change::Remove { placement } => {
            let receipt = backend.send_json(Method::DELETE, workspace, &card_route(placement), None).await?;
            wire::removed(&receipt, board, placement).map(Done::Removed)
        }
        Change::Link { source, target } => links::add(backend, workspace, source, target).await.map(|_| Done::Changed),
        Change::Unlink(edge) => links::remove(backend, workspace, edge).await.map(|()| Done::Changed),
        Change::Connect { from, to } => {
            let body = json!({ "from_placement_id": from, "to_placement_id": to });
            let line = format!("{}/visual-edges", route(board));
            backend.change(Method::POST, workspace, &line, Some(&body)).await.map(|()| Done::Changed)
        }
        Change::Disconnect(edge) => {
            let line = format!("canvas-visual-edges/{}", part(edge));
            backend.change(Method::DELETE, workspace, &line, None).await.map(|()| Done::Changed)
        }
        Change::Viewport { pan_x, pan_y, zoom, last_event } => {
            let body = json!({
                "board_state": { "schema_id": wire::SCHEMA, "pan_x": pan_x, "pan_y": pan_y, "zoom": zoom },
                "expected_event_ledger_event_id": last_event,
            });
            let view = format!("{}/viewport", route(board));
            let receipt = backend.send_json(Method::PUT, workspace, &view, Some(&body)).await?;
            wire::viewport(&receipt, board, (*pan_x, *pan_y, *zoom), last_event).map(Done::Viewport)
        }
    }
}

fn group(section: &Section) -> Value {
    match section {
        Section::In(section) => json!({ "group_id": section }),
        Section::Out => json!({ "clear_group": true }),
    }
}

async fn patch(backend: &LoomBackend, workspace: &str, placement: &str, body: Value) -> Result<Done, String> {
    backend.change(Method::PATCH, workspace, &card_route(placement), Some(&body)).await.map(|()| Done::Changed)
}

pub(crate) fn with_frame(mut body: Value, frame: Frame) -> Value {
    for (name, value) in [("x", frame.x), ("y", frame.y), ("w", frame.w), ("h", frame.h)] {
        body[name] = json!(f64::from(value));
    }
    body
}

pub(crate) async fn place(
    backend: &LoomBackend,
    board: &Board,
    block: &str,
    frame: Frame,
    atelier: &[String],
) -> Result<Created, String> {
    let mut body = with_frame(json!({ "placed_block_id": block }), frame);
    if !atelier.is_empty() {
        body["atelier_refs"] = json!(atelier);
    }
    create(backend, board, "placements", body).await.map_err(|error| error.to_string())
}

/// Why it is not known that a new card was made.
#[derive(Debug)]
pub(crate) enum NotCreated {
    /// No answer came, so the card may be there.
    Unknown(String),
    Refused(StatusCode),
    /// The card was made, but the answer does not fit the question.
    Unclear(String),
}

impl std::fmt::Display for NotCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(error) => write!(f, "the answer did not arrive: {error}"),
            Self::Refused(status) => write!(f, "POST non-success status {status}"),
            Self::Unclear(error) => write!(f, "the card was made, but the answer does not fit: {error}"),
        }
    }
}

pub(crate) async fn create(backend: &LoomBackend, board: &Board, what: &str, body: Value) -> Result<Created, NotCreated> {
    let path = format!("workspaces/{}/loom/{}/{what}", board.workspace, route(board));
    let sent = backend.reach(Method::POST, &path, CREATE, |request| request.json(&body)).await;
    let (status, answer) = sent.map_err(NotCreated::Unknown)?;
    if !status.is_success() {
        return Err(NotCreated::Refused(status));
    }
    accepted(&Method::POST, status, &answer)
        .and_then(|answer| wire::created_for(&answer, board, &body))
        .map_err(NotCreated::Unclear)
}
