//! What the backend answers about a canvas. An answer that does not fit its question counts as a refusal.

use handshake_app_state_canvas::card::{CanvasPlacementCard, VisualEdge};
use handshake_app_state_canvas::{Board, Created, Frame, Loaded, RemovalReceipt, ViewportReceipt};
use handshake_backend_loom::{filled, rows, text};
use serde_json::Value;

pub const SCHEMA: &str = "hsk.loom_canvas_board@1";

fn number(value: &Value, field: &str) -> Result<f64, String> {
    let number = value.get(field).and_then(Value::as_f64).filter(|number| number.is_finite());
    number.ok_or_else(|| format!("{field} must be a finite number"))
}

fn same(field: &str, expected: &str, actual: &str) -> Result<(), String> {
    match expected == actual {
        true => Ok(()),
        false => Err(format!("{field} mismatch: expected {expected}, got {actual}")),
    }
}

/// Pan and zoom.
fn view(board: &Value) -> Result<(f32, f32, f32), String> {
    let state = board.get("board_state").unwrap_or(&Value::Null);
    same("board_state.schema_id", SCHEMA, text(state, "schema_id")?)?;
    Ok((number(state, "pan_x")? as f32, number(state, "pan_y")? as f32, number(state, "zoom")? as f32))
}

pub fn loaded(answer: &Value) -> Result<Loaded, String> {
    let list = |field: &str| rows(answer.get(field).unwrap_or(&Value::Null), field);
    let board = answer.get("board").unwrap_or(&Value::Null);
    let (pan_x, pan_y, zoom) = view(board)?;
    Ok(Loaded {
        placements: list("placements")?.iter().map(card).collect::<Result<_, _>>()?,
        visual_edges: list("visual_edges")?.iter().map(line).collect::<Result<_, _>>()?,
        pan_x,
        pan_y,
        zoom,
        updated_at: text(board, "updated_at")?.to_owned(),
        event_ledger_event_id: text(board, "event_ledger_event_id")?.to_owned(),
    })
}

fn frame(row: &Value) -> Result<Frame, String> {
    Ok(Frame {
        x: number(row, "x")? as f32,
        y: number(row, "y")? as f32,
        w: number(row, "w")? as f32,
        h: number(row, "h")? as f32,
    })
}

fn card(row: &Value) -> Result<CanvasPlacementCard, String> {
    let Frame { x, y, w, h } = frame(row)?;
    let mut card = CanvasPlacementCard::new(text(row, "placement_id")?, text(row, "placed_block_id")?, x, y, w, h);
    card.z_index = row.get("z_index").and_then(Value::as_i64).ok_or("z_index must be an integer")? as i32;
    card.group_id = filled(row, "group_id")?.map(str::to_owned);
    card.atelier_refs = atelier_refs(row);
    if row.get("is_text_card").and_then(Value::as_bool) == Some(true) {
        card.mark_text_card();
    }
    Ok(card)
}

pub fn atelier_refs(row: &Value) -> Vec<String> {
    let entries = row.get("atelier_refs").and_then(Value::as_array).into_iter().flatten();
    entries.filter_map(|entry| entry.as_str().map(str::to_owned)).collect()
}

fn line(row: &Value) -> Result<VisualEdge, String> {
    Ok(VisualEdge {
        visual_edge_id: text(row, "visual_edge_id")?.to_owned(),
        from_placement_id: text(row, "from_placement_id")?.to_owned(),
        to_placement_id: text(row, "to_placement_id")?.to_owned(),
    })
}

/// A card as the backend names it, on its own or inside a larger answer.
pub fn created(answer: &Value) -> Result<Created, String> {
    let card = answer.get("placement").unwrap_or(answer);
    Ok(Created {
        placement: text(card, "placement_id")?.to_owned(),
        block: text(card, "placed_block_id")?.to_owned(),
        frame: frame(card)?,
        by_request: answer.get("created_by_request").and_then(Value::as_bool).unwrap_or(true),
    })
}

pub fn created_for(answer: &Value, board: &Board, asked: &Value) -> Result<Created, String> {
    let created = created(answer)?;
    let card = answer.get("placement").unwrap_or(answer);
    same("workspace_id", &board.workspace, text(card, "workspace_id")?)?;
    same("canvas_block_id", &board.canvas, text(card, "canvas_block_id")?)?;
    let block = match asked.get("placed_block_id").and_then(Value::as_str) {
        Some(block) => block,
        None => text(answer.get("block").unwrap_or(&Value::Null), "block_id")?,
    };
    same("placed_block_id", block, &created.block)?;
    if created.by_request && frame(asked)? != created.frame {
        return Err("the card lies somewhere else than asked".to_owned());
    }
    Ok(created)
}

pub fn removed(answer: &Value, board: &Board, placement: &str) -> Result<RemovalReceipt, String> {
    let event = answer.get("event").unwrap_or(&Value::Null);
    let sequence = event.get("event_sequence").and_then(Value::as_i64).filter(|sequence| *sequence > 0);
    same("workspace_id", &board.workspace, text(answer, "workspace_id")?)?;
    same("canvas_block_id", &board.canvas, text(answer, "canvas_block_id")?)?;
    same("placement_id", placement, text(answer, "placement_id")?)?;
    Ok(RemovalReceipt {
        workspace_id: board.workspace.clone(),
        canvas_block_id: board.canvas.clone(),
        placement_id: placement.to_owned(),
        placed_block_id: text(answer, "placed_block_id")?.to_owned(),
        event_id: text(event, "event_id")?.to_owned(),
        event_sequence: sequence.ok_or("event_sequence must be positive")?,
        created_at: text(event, "created_at")?.to_owned(),
    })
}

pub fn viewport(
    answer: &Value,
    board: &Board,
    asked: (f32, f32, f32),
    last_event: &str,
) -> Result<ViewportReceipt, String> {
    same("workspace_id", &board.workspace, text(answer, "workspace_id")?)?;
    same("block_id", &board.canvas, text(answer, "block_id")?)?;
    let (pan_x, pan_y, zoom) = view(answer)?;
    let away = |asked: f32, stored: f32| (asked - stored).abs() > f32::EPSILON;
    if away(asked.0, pan_x) || away(asked.1, pan_y) || away(asked.2, zoom) {
        return Err("the backend stored another view than asked".to_owned());
    }
    let event = text(answer, "event_ledger_event_id")?;
    if event == last_event {
        return Err("the backend did not record the new view".to_owned());
    }
    Ok(ViewportReceipt {
        workspace_id: board.workspace.clone(),
        block_id: board.canvas.clone(),
        pan_x,
        pan_y,
        zoom,
        updated_at: text(answer, "updated_at")?.to_owned(),
        event_ledger_event_id: event.to_owned(),
    })
}
