//! Carries out the questions of `handshake_app_state_sidebar`.

use std::collections::HashSet;

use handshake_app_state_sidebar::{Answer, Ask, Backlink, Bookmark, Failure, Found, Mention, Question};
use handshake_backend_loom::{block, filled, part, rows, text, LoomBackend};
use reqwest::Method;
use serde_json::{json, Value};

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let workspace = ask.workspace.as_str();
    let result = match &ask.question {
        Question::Pins => bookmarks(backend, workspace, "pins").await.map_err(Failure::from),
        Question::Favorites => bookmarks(backend, workspace, "favorites").await.map_err(Failure::from),
        Question::Backlinks(id) => backlinks(backend, workspace, id).await.map_err(Failure::from),
        Question::Mentions(id) => mentions(backend, workspace, id).await.map_err(Failure::from),
        Question::RemovePin(id) => remove_pin(backend, workspace, id).await,
        Question::RemoveFavorite(id) => remove_favorite(backend, workspace, id).await.map_err(Failure::from),
    };
    Answer { number: ask.number, result }
}

/// Two rows of one block would get the same name for programs, so a repeat is an error.
fn distinct<T>(rows: Vec<T>, id: impl Fn(&T) -> &str) -> Result<Vec<T>, String> {
    let mut seen = HashSet::new();
    match rows.iter().map(&id).find(|id| !seen.insert(*id)) {
        Some(id) => Err(format!("the backend sent the block {id} twice")),
        None => Ok(rows),
    }
}

async fn bookmarks(backend: &LoomBackend, workspace: &str, view: &str) -> Result<Found, String> {
    let answer = backend.get(workspace, &format!("views/{view}"), &[("limit", "100")]).await?;
    let sent = text(&answer, "view_type")?;
    if sent != view {
        return Err(format!("the backend sent the view {sent} for {view}"));
    }
    let found = rows(answer.get("blocks").unwrap_or(&Value::Null), "blocks")?
        .iter()
        .map(|row| block(row).map(|row| Bookmark { id: row.id, title: row.title, content_type: row.content_type }))
        .collect::<Result<_, _>>()?;
    distinct(found, |row: &Bookmark| &row.id).map(Found::Bookmarks)
}

async fn backlinks(backend: &LoomBackend, workspace: &str, id: &str) -> Result<Found, String> {
    let answer = backend.get(workspace, &format!("blocks/{}/backlinks", part(id)), &[]).await?;
    let row = |row: &Value| {
        let source = block(row.get("source_block").ok_or("a backlink has no source_block")?)?;
        let edge = row.get("edge").ok_or("a backlink has no edge")?;
        if text(edge, "source_block_id")? != source.id {
            return Err(format!("the edge of the backlink {} comes from another block", source.id));
        }
        let snippet = filled(row, "context_snippet")?.map(str::to_owned);
        Ok(Backlink { id: source.id, title: source.title, edge_type: text(edge, "edge_type")?.to_owned(), snippet })
    };
    let found = rows(&answer, "the backlinks")?.iter().map(row).collect::<Result<_, String>>()?;
    distinct(found, |row: &Backlink| &row.id).map(Found::Backlinks)
}

async fn mentions(backend: &LoomBackend, workspace: &str, id: &str) -> Result<Found, String> {
    let answer = backend.get(workspace, &format!("blocks/{}/unlinked-mentions", part(id)), &[]).await?;
    let row = |row: &Value| {
        let source = block(row.get("source_block").ok_or("a mention has no source_block")?)?;
        let (term, snippet) = (text(row, "matched_term")?.to_owned(), text(row, "snippet")?.to_owned());
        Ok(Mention { id: source.id, title: source.title, term, snippet })
    };
    let found = rows(&answer, "the mentions")?.iter().map(row).collect::<Result<_, String>>()?;
    distinct(found, |row: &Mention| &row.id).map(Found::Mentions)
}

async fn changed(
    backend: &LoomBackend,
    method: Method,
    workspace: &str,
    route: &str,
    body: &Value,
) -> (Option<u16>, Result<Value, String>) {
    match backend.call(method, workspace, route, body).await {
        Err(error) => (None, Err(error)),
        Ok((status, text)) if !status.is_success() => {
            (Some(status.as_u16()), Err(format!("non-success status {status}: {text}")))
        }
        Ok((status, text)) => {
            (Some(status.as_u16()), serde_json::from_str(&text).map_err(|error| format!("unreadable answer: {error}")))
        }
    }
}

async fn remove_favorite(backend: &LoomBackend, workspace: &str, id: &str) -> Result<Found, String> {
    let route = format!("blocks/{}", part(id));
    let (_, answer) = changed(backend, Method::PATCH, workspace, &route, &json!({ "favorite": false })).await;
    let sent = answer.map_err(|error| format!("The favorite was not removed: {error}"))?;
    if text(&sent, "block_id")? != id || sent.get("favorite").and_then(Value::as_bool) != Some(false) {
        return Err("the backend answered without removing the favorite".to_owned());
    }
    Ok(Found::Removed(Value::Null))
}

/// One call takes the pin and its place in the order away and writes the event, or does nothing at all.
async fn remove_pin(backend: &LoomBackend, workspace: &str, id: &str) -> Result<Found, Failure> {
    let route = format!("blocks/{}/remove-pin", part(id));
    let (status, answer) = changed(backend, Method::POST, workspace, &route, &json!({})).await;
    let mut receipt = json!({
        "schema_id": "hsk.wp_kernel_012.mt_024.sidebar_mutation_receipt@1",
        "operation": "sidebar.remove-pin",
        "workspace_id": workspace,
        "block_id": id,
        "outcome": "failed",
        "http_status": status,
        "event_ledger_lookup": "not_attempted",
    });
    let checked = answer.and_then(|sent| check_pin(workspace, id, &sent, &mut receipt));
    match checked {
        Ok(()) => Ok(Found::Removed(receipt)),
        Err(error) => {
            let message = format!("The pin was not removed: {error}");
            receipt["failure"] = json!(message);
            Err(Failure { message, receipt })
        }
    }
}

fn check_pin(workspace: &str, id: &str, sent: &Value, receipt: &mut Value) -> Result<(), String> {
    let block = sent.get("block").ok_or("the answer has no block")?;
    let event = sent.get("event").ok_or("the answer has no event")?;
    if (text(block, "workspace_id")?, text(block, "block_id")?) != (workspace, id) {
        return Err("the answer is about another block".to_owned());
    }
    let order = block.get("pin_order").filter(|order| !order.is_null());
    receipt["mutation_revision"] = json!(text(block, "updated_at")?);
    receipt["persisted_pinned"] = json!(block.get("pinned"));
    receipt["persisted_favorite"] = json!(block.get("favorite"));
    receipt["persisted_pin_order"] = json!(order);
    receipt["pin_order_cleared"] = json!(order.is_none());
    if block.get("pinned").and_then(Value::as_bool) != Some(false) || order.is_some() {
        return Err("the backend answered, but the block is still pinned".to_owned());
    }
    let sequence = event.get("event_sequence").and_then(Value::as_i64).filter(|number| *number > 0);
    receipt["event_ledger_event_id"] = json!(text(event, "event_id")?);
    receipt["event_ledger_event_sequence"] = json!(sequence.ok_or("the event has no number")?);
    receipt["event_ledger_operation"] = json!("pin_removed");
    receipt["event_ledger_recorded_at"] = json!(text(event, "created_at")?);
    receipt["event_ledger_lookup"] = json!("response_exact");
    receipt["outcome"] = json!("persisted");
    Ok(())
}
