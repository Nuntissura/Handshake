//! Carries out the questions of `handshake_app_state_folders`.

use std::collections::HashSet;

use handshake_app_state_folders::{color, Answer, Ask, Block, Found, Listed, Question};
use handshake_backend_loom::{block, filled, part, rows, text, LoomBackend};
use reqwest::Method;
use serde_json::{json, Value};

const PAGE: usize = 500;
/// A folder with more blocks is an error and not a list without an end.
const MOST_BLOCKS: usize = 100_000;

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let workspace = ask.workspace.as_str();
    let result = match &ask.question {
        Question::Folders => folders(backend, workspace).await,
        Question::Blocks(folder) => blocks(backend, workspace, folder).await,
        Question::Create { parent, name } => {
            let body = json!({ "name": name, "parent_folder_id": parent, "sort_order": null });
            change(backend, Method::POST, workspace, "folders", Some(&body)).await
        }
        Question::Rename { folder, name } => edit(backend, workspace, folder, json!({ "name": name })).await,
        Question::Move { folder, parent } => {
            edit(backend, workspace, folder, json!({ "parent_folder_id": parent, "sort_order": null })).await
        }
        Question::Color { folder, color } => {
            edit(backend, workspace, folder, json!({ "color": color::text(*color) })).await
        }
        Question::Delete(folder) => change(backend, Method::DELETE, workspace, &route(folder), None).await,
    };
    Answer { number: ask.number, result }
}

fn route(folder: &str) -> String {
    format!("folders/{}", part(folder))
}

async fn change(
    backend: &LoomBackend,
    method: Method,
    workspace: &str,
    route: &str,
    body: Option<&Value>,
) -> Result<Found, String> {
    backend.change(method, workspace, route, body).await.map(|()| Found::Changed)
}

/// Only what is named changes.
async fn edit(backend: &LoomBackend, workspace: &str, folder: &str, body: Value) -> Result<Found, String> {
    change(backend, Method::PATCH, workspace, &route(folder), Some(&body)).await
}

async fn folders(backend: &LoomBackend, workspace: &str) -> Result<Found, String> {
    let answer = backend.get(workspace, "folders", &[]).await?;
    let folder = |row: &Value| {
        Ok(Listed {
            id: text(row, "folder_id")?.to_owned(),
            parent: filled(row, "parent_folder_id")?.map(str::to_owned),
            name: text(row, "name")?.to_owned(),
            color: filled(row, "color")?.map(str::to_owned),
        })
    };
    rows(&answer, "the folders")?.iter().map(folder).collect::<Result<_, String>>().map(Found::Folders)
}

async fn blocks(backend: &LoomBackend, workspace: &str, folder: &str) -> Result<Found, String> {
    let route = format!("{}/blocks", route(folder));
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    loop {
        let (limit, offset) = (PAGE.to_string(), found.len().to_string());
        let answer = backend.get(workspace, &route, &[("limit", &limit), ("offset", &offset)]).await?;
        let page = rows(&answer, "the blocks of a folder")?;
        for row in page {
            let row = block(row)?;
            if !seen.insert(row.id.clone()) {
                return Err(format!("the backend sent the block {} twice", row.id));
            }
            found.push(Block { id: row.id, title: row.title, content_type: row.content_type });
        }
        if page.len() < PAGE {
            return Ok(Found::Blocks(found));
        }
        if found.len() >= MOST_BLOCKS {
            return Err(format!("The folder holds {MOST_BLOCKS} blocks or more, too many to show"));
        }
    }
}
