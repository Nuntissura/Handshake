//! The recorder answers with every kind of event. This keeps the ones of the editors and of the memory.

use serde_json::Value;

/// The form of an editor event, written by the event emitter of the window.
pub const EDITOR_SCHEMA: &str = "hsk.native_editor@0.1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: String,
    pub action: String,
    /// Only a memory event has one.
    pub code: Option<&'static str>,
    pub actor: String,
    pub time: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Events {
    pub shown: Vec<Event>,
    /// Damaged events, each with its id and what is wrong. They are named, so the list never looks complete.
    pub damaged: Vec<String>,
}

impl Events {
    pub fn read(answer: &Value) -> Result<Self, String> {
        let rows = answer.as_array().ok_or("the flight recorder did not answer with a list")?;
        let mut events = Self::default();
        for row in rows {
            let read = match memory_code(row) {
                Some(code) => memory_event(row, code),
                None if is_editor_event(row) => editor_event(row),
                None => continue,
            };
            match read {
                Ok(event) => events.shown.push(event),
                Err(problem) => {
                    events.damaged.push(format!("{}: {problem}", row["event_id"].as_str().unwrap_or("unknown-event")));
                }
            }
        }
        Ok(events)
    }
}

fn memory_code(row: &Value) -> Option<&'static str> {
    Some(match row["event_type"].as_str()? {
        "memory_write_proposed" => "FR-EVT-MEM-001",
        "memory_write_reviewed" => "FR-EVT-MEM-002",
        "memory_write_committed" => "FR-EVT-MEM-003",
        "memory_pack_built" => "FR-EVT-MEM-004",
        "memory_item_status_changed" => "FR-EVT-MEM-005",
        _ => return None,
    })
}

fn is_editor_event(row: &Value) -> bool {
    let payload = &row["payload"];
    payload["event_family"] == "native_editor" || payload["schema"] == EDITOR_SCHEMA
}

fn memory_event(row: &Value, code: &'static str) -> Result<Event, String> {
    if row["payload"]["event_code"] != code {
        return Err("the event code does not belong to the type".to_owned());
    }
    event(row, text(row, "event_type")?, Some(code))
}

fn editor_event(row: &Value) -> Result<Event, String> {
    let payload = &row["payload"];
    if payload["event_family"] != "native_editor" || payload["schema"] != EDITOR_SCHEMA {
        return Err("another form of event".to_owned());
    }
    let action = text(payload, "action")?;
    if payload["kind"] != action {
        return Err("action and kind differ".to_owned());
    }
    if payload["actor_id"] != row["actor_id"] {
        return Err("two different actors".to_owned());
    }
    let workspace = &payload["workspace_id"];
    if !row["wsids"].as_array().is_some_and(|ids| ids.contains(workspace)) {
        return Err("it belongs to another workspace".to_owned());
    }
    event(row, action, None)
}

fn event(row: &Value, action: &str, code: Option<&'static str>) -> Result<Event, String> {
    Ok(Event {
        id: text(row, "event_id")?.to_owned(),
        action: action.to_owned(),
        code,
        actor: text(row, "actor_id")?.to_owned(),
        time: text(row, "timestamp")?.to_owned(),
    })
}

fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value[field].as_str().filter(|text| !text.trim().is_empty()).ok_or_else(|| format!("{field} is missing"))
}
