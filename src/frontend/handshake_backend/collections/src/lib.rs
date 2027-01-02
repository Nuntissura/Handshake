//! Carries out the questions of `handshake_app_state_collections`.

use handshake_app_state_collections::{Answer, Ask, BlockViewDefinition, BlockViewResults, Found, Question};
use handshake_backend_loom::{part, text, LoomBackend};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

const VIEWS: &str = "views/definitions";

/// One page is all that the pane shows.
const ROWS: u32 = 200;

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    Answer { number: ask.number, result: carry_out(backend, &ask).await }
}

async fn carry_out(backend: &LoomBackend, ask: &Ask) -> Result<Found, String> {
    let workspace = ask.workspace.as_str();
    let route = format!("{VIEWS}/{}", part(&ask.view));
    match &ask.question {
        Question::Read => {
            let (results, page) = (format!("{route}/results"), json!({ "limit": ROWS, "offset": 0 }));
            let (view, results) = tokio::try_join!(
                backend.get(workspace, &route, &[]),
                backend.send_json(Method::POST, workspace, &results, Some(&page)),
            )?;
            if view_id(&view)? != ask.view {
                return Err("the backend answered with another view".to_owned());
            }
            Ok(Found::View(definition(&view)?, parse::<BlockViewResults>(&results, "the rows")?))
        }
        Question::Change(definition) => {
            let body = json!({ "definition": sent(definition)? });
            backend.change(Method::PATCH, workspace, &route, Some(&body)).await.map(|()| Found::Changed)
        }
        Question::Move { block_id, add_tags, remove_tags } => {
            let body = json!({ "add_tags": add_tags, "remove_tags": remove_tags });
            let route = format!("blocks/{}", part(block_id));
            backend.change(Method::PATCH, workspace, &route, Some(&body)).await.map(|()| Found::Changed)
        }
        Question::Create(new) => {
            let definition = sent(&BlockViewDefinition::of_kind(new.kind))?;
            let body = json!({ "block_id": new.block_id, "title": new.title, "definition": definition });
            let view = backend.send_json(Method::POST, workspace, VIEWS, Some(&body)).await?;
            view_id(&view).map(|id| Found::Created(id.to_owned()))
        }
    }
}

fn parse<T: DeserializeOwned>(value: &Value, what: &str) -> Result<T, String> {
    T::deserialize(value).map_err(|error| format!("{what}: {error}"))
}

fn view_id(view: &Value) -> Result<&str, String> {
    let block = view.get("block").unwrap_or(&Value::Null);
    match text(block, "content_type")? {
        "view_def" => text(block, "block_id"),
        other => Err(format!("the backend answered with a block of type {other} instead of a view")),
    }
}

/// The backend stores moments, the pane shows days.
fn definition(view: &Value) -> Result<BlockViewDefinition, String> {
    let mut definition =
        parse::<BlockViewDefinition>(view.get("definition").unwrap_or(&Value::Null), "the definition of the view")?;
    for date in [&mut definition.query.date_from, &mut definition.query.date_to] {
        *date = date.take().map(|moment| moment.chars().take(10).collect());
    }
    Ok(definition)
}

fn sent(definition: &BlockViewDefinition) -> Result<Value, String> {
    let mut definition = definition.clone();
    let moment = |day: String, time: &str| if day.contains('T') { day } else { format!("{}T{time}Z", day.trim()) };
    let query = &mut definition.query;
    query.date_from = query.date_from.take().map(|day| moment(day, "00:00:00"));
    query.date_to = query.date_to.take().map(|day| moment(day, "23:59:59"));
    serde_json::to_value(&definition).map_err(|error| error.to_string())
}
