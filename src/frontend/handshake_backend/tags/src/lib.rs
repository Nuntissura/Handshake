//! Carries out the questions of `handshake_app_state_tags`.

use std::collections::HashSet;

use handshake_app_state_tags::{Answer, Ask, Candidate, Found, Member, Named, Question, Tag};
use handshake_backend_loom::{block, part, rows, text, LoomBackend};
use serde_json::{json, Value};

/// The most that the backend gives at once.
const PAGE: usize = 500;
/// More than this is an error, never a list that silently stops.
const MOST: usize = 100_000;

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let workspace = ask.workspace.as_str();
    let result = match &ask.question {
        Question::List => list(backend, workspace).await.map(Found::List),
        Question::Hub(id) | Question::Count(id) => hub(backend, workspace, id).await,
        Question::Search(words) => search(backend, workspace, words).await,
        Question::Add { block, hub } => add(backend, workspace, block, hub).await,
        Question::Name(name) => named(backend, workspace, name).await,
    };
    Answer { number: ask.number, result }
}

pub async fn list(backend: &LoomBackend, workspace: &str) -> Result<Vec<Tag>, String> {
    let (mut tags, mut seen) = (Vec::new(), HashSet::new());
    loop {
        let (limit, offset) = (PAGE.to_string(), tags.len().to_string());
        let page = backend.get(workspace, "tags", &[("limit", &limit), ("offset", &offset)]).await?;
        let page = rows(&page, "the list of tags")?;
        for row in page {
            let tag = tag(row)?;
            if !seen.insert(tag.id.clone()) {
                return Err(format!("the list of tags repeats {}", tag.id));
            }
            tags.push(tag);
        }
        if page.len() < PAGE {
            return Ok(tags);
        }
        if tags.len() >= MOST {
            return Err(format!("the workspace has {MOST} tags or more; the list is not loaded"));
        }
    }
}

fn tag(value: &Value) -> Result<Tag, String> {
    let block = block(value)?;
    if block.content_type != "tag_hub" {
        return Err(format!("{} is a {}, not a tag", block.id, block.content_type));
    }
    let count = value.pointer("/derived/member_count").or_else(|| value.get("member_count"));
    let members = match count.filter(|count| !count.is_null()) {
        Some(count) => {
            let count = count.as_u64().and_then(|count| u32::try_from(count).ok());
            Some(count.ok_or("member_count must be a whole number")?)
        }
        None => value.get("tagged_blocks").and_then(Value::as_array).and_then(|all| u32::try_from(all.len()).ok()),
    };
    Ok(Tag { id: block.id, title: block.title, members })
}

async fn hub(backend: &LoomBackend, workspace: &str, id: &str) -> Result<Found, String> {
    let answer = backend.get(workspace, &format!("tags/{}", part(id)), &[]).await?;
    let hub = tag(answer.get("block").ok_or("the tag has no block")?)?;
    if hub.id != id {
        return Err(format!("the backend sent the tag {} for {id}", hub.id));
    }
    let members = rows(answer.get("tagged_blocks").unwrap_or(&Value::Null), "tagged_blocks")?
        .iter()
        .map(|row| block(row).map(|row| Member { id: row.id, title: row.title, content_type: row.content_type }))
        .collect::<Result<_, _>>()?;
    Ok(Found::Hub { title: hub.title, members })
}

async fn search(backend: &LoomBackend, workspace: &str, words: &str) -> Result<Found, String> {
    let answer = backend.get(workspace, "search", &[("q", words), ("limit", "20")]).await?;
    let found = rows(&answer, "the search result")?.iter().map(|row| {
        let block = row.get("block").ok_or("a search result has no block")?;
        let title = block.get("title").and_then(Value::as_str).ok_or("a search result has no title")?;
        Ok(Candidate { id: text(block, "block_id")?.to_owned(), title: title.to_owned() })
    });
    found.collect::<Result<_, String>>().map(Found::Candidates)
}

/// The tag is the target of the edge, the block its source.
async fn add(backend: &LoomBackend, workspace: &str, block: &str, hub: &str) -> Result<Found, String> {
    let edge =
        json!({ "source_block_id": block, "target_block_id": hub, "edge_type": "tag", "created_by": "user" });
    backend.change(reqwest::Method::POST, workspace, "edges", Some(&edge)).await.map(|()| Found::Added)
}

async fn named(backend: &LoomBackend, workspace: &str, name: &str) -> Result<Found, String> {
    let answer = backend.get(workspace, "tags/resolve-name", &[("canonical_name", name)]).await?;
    let named = match text(&answer, "status")? {
        "missing" => Named::Missing,
        "resolved" => Named::One(text(&answer, "block_id")?.to_owned()),
        "ambiguous" => Named::Several,
        other => return Err(format!("unknown answer {other} about the name of a tag")),
    };
    Ok(Found::Name(named))
}
