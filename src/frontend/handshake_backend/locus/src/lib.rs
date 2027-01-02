//! Whether a work packet or a microtask exists, and which notes link to it.

use std::collections::BTreeSet;
use std::time::Duration;

use handshake_app_state_locus::{LocusRef, LocusRefKind};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};

const LIMIT: Duration = Duration::from_secs(8);
const PAGE: usize = 25;
const MOST: usize = 10_000;
/// The kinds of blocks that are notes.
const NOTES: [&str; 2] = ["note", "journal"];

#[derive(Deserialize)]
struct Found {
    hits: Vec<Hit>,
    total: usize,
}

#[derive(Deserialize)]
struct Hit {
    block: Block,
}

#[derive(Deserialize)]
struct Block {
    block_id: String,
    document_id: Option<String>,
}

#[derive(Deserialize)]
struct Source {
    resolved: bool,
    source_document_id: Option<String>,
    content_json: Option<Value>,
}

/// Succeeds when the record exists.
pub async fn find(backend: &LoomBackend, workspace: &str, reference: &LocusRef) -> Result<(), String> {
    let records = match reference.kind {
        LocusRefKind::WorkPacket => "work-packets",
        LocusRefKind::Microtask => "microtasks",
    };
    let path = format!("workspaces/{}/locus/{records}/{}", part(workspace), part(&reference.id));
    let (status, answer) = backend.reach(Method::GET, &path, LIMIT, |request| request).await?;
    match status.is_success() {
        true => serde_json::from_slice::<Value>(&answer).map(drop).map_err(|error| error.to_string()),
        false => Err(format!("the backend answered {status}: {}", String::from_utf8_lossy(&answer))),
    }
}

/// The ids of all notes that link to the record. It fails rather than leaving one out.
pub async fn notes(backend: &LoomBackend, workspace: &str, reference: &LocusRef) -> Result<Vec<String>, String> {
    let mut notes = BTreeSet::new();
    // The search also finds the words in plain text, so each note is read.
    for id in candidates(backend, workspace, &reference.key()).await? {
        let route = format!("blocks/{}/transclusion", part(&id));
        let source: Source = read(backend.get(&part(workspace), &route, &[]).await?)?;
        let content = source.content_json.filter(|content| source.resolved && content.is_object());
        let content = content.ok_or_else(|| format!("the content of note {id} did not come along"))?;
        if source.source_document_id.as_deref() == Some(id.as_str()) && reference.is_linked_in(&content) {
            notes.insert(id);
        }
    }
    Ok(notes.into_iter().collect())
}

async fn candidates(backend: &LoomBackend, workspace: &str, words: &str) -> Result<BTreeSet<String>, String> {
    let mut ids = BTreeSet::new();
    for kind in NOTES {
        let (mut seen, mut total) = (0, None);
        loop {
            let body = json!({ "query": words, "content_type": kind, "graph_boost": 1.0, "limit": PAGE, "offset": seen });
            let answer = backend.send_json(Method::POST, &part(workspace), "search-v2", Some(&body)).await?;
            let found: Found = read(answer)?;
            if found.total > MOST {
                return Err(format!("{} notes have these words; at most {MOST} are read", found.total));
            }
            if *total.get_or_insert(found.total) != found.total {
                return Err("the notes changed during the search".to_owned());
            }
            seen += found.hits.len();
            if seen < found.total && found.hits.is_empty() {
                return Err("the search ended before its last page".to_owned());
            }
            // A block with another id than its note is a part of it or an old name for it.
            let own = |block: Block| block.document_id.as_ref().is_none_or(|id| *id == block.block_id).then_some(block.block_id);
            ids.extend(found.hits.into_iter().filter_map(|hit| own(hit.block)));
            if seen >= found.total {
                break;
            }
        }
    }
    Ok(ids)
}

fn read<T: serde::de::DeserializeOwned>(answer: Value) -> Result<T, String> {
    serde_json::from_value(answer).map_err(|error| format!("the answer could not be read: {error}"))
}
