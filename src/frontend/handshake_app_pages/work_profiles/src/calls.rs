//! Reads and stores the list and the choice.

use std::sync::Arc;
use std::time::Duration;

use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::kept::{Kept, Registry, Selection};

const LIMIT: Duration = Duration::from_secs(10);
const REGISTRY: &str = "work-profiles.registry";
const SELECTION: &str = "work-profiles.selection";

pub type Access = (Arc<LoomBackend>, String);

pub async fn read((backend, workspace): &Access) -> Result<Kept, String> {
    let (registry, registry_revision) = record::<Registry>(&get(backend, workspace, REGISTRY).await?)?;
    let (selection, selection_revision) = record::<Selection>(&get(backend, workspace, SELECTION).await?)?;
    let path = format!("workspaces/{}/engine-profiles", part(workspace));
    let models = backend.reach(Method::GET, &path, LIMIT, |request| request).await.ok();
    let models = models.and_then(|(status, body)| serde_json::from_slice::<Value>(&body).ok().filter(|_| status.is_success()));
    let models = models.as_ref().and_then(|answer| answer["profiles"].as_array()).into_iter().flatten();
    let models = models.filter(|profile| profile["tombstoned"] == false).filter_map(|profile| profile["profile_id"].as_str());
    let models = models.map(str::to_owned).collect();
    Ok(Kept { registry, registry_revision, selection, selection_revision, models })
}

/// Stores the list, and then the choice that belongs to exactly this state of it. The revisions are those that the
/// person saw: a change from elsewhere since then is not overwritten.
pub async fn store((backend, workspace): &Access, registry: &Registry, mut selection: Selection, seen: (i64, i64)) -> Result<(), String> {
    let stored = put(backend, workspace, REGISTRY, json!(registry), seen.0).await?;
    selection.registry_revision = stored["record"]["revision"].as_i64().ok_or("the answer of the backend holds no revision")?;
    put(backend, workspace, SELECTION, json!(selection), seen.1).await.map(drop)
}

fn path(workspace: &str, id: &str) -> String {
    format!("workspaces/{}/preferences/{id}", part(workspace))
}

async fn get(backend: &LoomBackend, workspace: &str, id: &str) -> Result<Value, String> {
    let (status, body) = backend.reach(Method::GET, &path(workspace, id), LIMIT, |request| request).await?;
    answer(status, &body)
}

async fn put(backend: &LoomBackend, workspace: &str, id: &str, value: Value, seen: i64) -> Result<Value, String> {
    let body = json!({ "value": value, "expected_revision": seen });
    let (status, body) = backend.reach(Method::PUT, &path(workspace, id), LIMIT, |request| request.json(&body)).await?;
    answer(status, &body)
}

fn answer(status: StatusCode, body: &[u8]) -> Result<Value, String> {
    let answer: Value = serde_json::from_slice(body).unwrap_or_default();
    match status {
        _ if status.is_success() => Ok(answer),
        StatusCode::CONFLICT => Err("It was changed elsewhere meanwhile. This is how it is now; try again.".to_owned()),
        StatusCode::FORBIDDEN => Err("This sign-in may not do that in this workspace.".to_owned()),
        _ => {
            let why = answer["message"].as_str().or(answer["validation"]["message"].as_str()).or(answer["error"].as_str());
            Err(format!("The backend answered {status}: {}", why.unwrap_or("no reason given")))
        }
    }
}

/// The value with its revision. What was never stored, or was reset, is an empty object.
fn record<T: DeserializeOwned>(answer: &Value) -> Result<(Option<T>, i64), String> {
    let record = &answer["record"];
    let revision = record["revision"].as_i64().ok_or("the answer of the backend holds no revision")?;
    if record["value"] == json!({}) {
        return Ok((None, revision));
    }
    let value = serde_json::from_value(record["value"].clone());
    value.map(|value| (Some(value), revision)).map_err(|error| format!("What is stored cannot be read: {error}"))
}
