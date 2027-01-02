//! Reads what is remembered about a place. The backend checks the checksum of what it has stored.

use std::time::Duration;

use handshake_app_state_relevant_memory::{Answer, Ask, Failure, Item, Kind, Pack, Place, Source};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::Value;

const SCHEMA: &str = "hsk.memory_pack@0.1";
const LIMIT: Duration = Duration::from_secs(8);

#[derive(Deserialize)]
struct Stored {
    schema_version: String,
    #[serde(default)]
    items: Vec<StoredItem>,
    token_estimate: Option<u32>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
struct StoredItem {
    memory_id: String,
    memory_class: String,
    summary: String,
    #[serde(default)]
    source: StoredSource,
    #[serde(default)]
    source_refs: Vec<Reference>,
    score: Option<f32>,
}

#[derive(Deserialize, Default)]
struct StoredSource {
    uri: Option<String>,
    document_id: Option<String>,
    byte_range: Option<(usize, usize)>,
    event_id: Option<String>,
}

#[derive(Deserialize)]
struct Reference {
    #[serde(default)]
    id: String,
}

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    Answer { turn: ask.turn, result: pack(backend, &ask.place).await }
}

async fn pack(backend: &LoomBackend, place: &Place) -> Result<Pack, Failure> {
    let path = format!("workspaces/{}/memory/pack", part(&place.workspace));
    let mut query = vec![("context", place.key())];
    query.extend(place.document.clone().map(|id| ("document_id", id)));
    query.extend(place.selection.clone().map(|text| ("selection_text", text)));
    query.extend(place.cursor.map(|cursor| ("cursor_byte", cursor.to_string())));
    let reached = backend.reach(Method::GET, &path, LIMIT, |request| request.query(&query)).await;
    let (status, answer) = reached.map_err(Failure::Other)?;
    if !status.is_success() {
        // The route itself says "not_found" about a workspace that is not there.
        let is_about_record = serde_json::from_slice::<Value>(&answer).is_ok_and(|answer| answer["error"] == "not_found");
        return Err(match status == StatusCode::NOT_FOUND && !is_about_record {
            true => Failure::NoRoute,
            false => Failure::Other(format!("the backend answered {status}: {}", String::from_utf8_lossy(&answer))),
        });
    }
    let stored: Stored = serde_json::from_slice(&answer)
        .map_err(|error| Failure::Other(format!("the answer could not be read: {error}")))?;
    if stored.schema_version != SCHEMA {
        return Err(Failure::Other(format!("the answer has version {}, not {SCHEMA}", stored.schema_version)));
    }
    let items = stored.items.into_iter().filter_map(item).collect();
    Ok(Pack::new(items, stored.token_estimate, stored.truncated))
}

fn item(stored: StoredItem) -> Option<Item> {
    let Some(kind) = Kind::read(&stored.memory_class) else {
        tracing::warn!(id = %stored.memory_id, kind = %stored.memory_class, "a memory of an unknown kind is left out");
        return None;
    };
    let source = match stored.source {
        StoredSource { uri: Some(uri), .. } => Some(Source::Address(uri)),
        StoredSource { document_id: Some(id), byte_range, .. } => Some(Source::Document { id, range: byte_range }),
        StoredSource { event_id: Some(id), .. } => Some(Source::Event(id)),
        _ => {
            let mut ids = stored.source_refs.into_iter().map(|reference| reference.id.trim().to_owned());
            ids.find(|id| !id.is_empty()).map(Source::Address)
        }
    };
    Some(Item { id: stored.memory_id, kind, summary: stored.summary, source, score: stored.score })
}
