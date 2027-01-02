//! A link between two blocks that a person adds by hand.

use reqwest::Method;
use serde_json::json;

use crate::{part, text, LoomBackend};

/// Returns the id of the new link.
pub async fn add(backend: &LoomBackend, workspace: &str, source: &str, target: &str) -> Result<String, String> {
    let link = json!({
        "source_block_id": source,
        "target_block_id": target,
        "edge_type": "mention",
        "created_by": "user",
    });
    let made = backend.send_json(Method::POST, workspace, "edges", Some(&link)).await?;
    let about = (text(&made, "workspace_id")?, text(&made, "source_block_id")?, text(&made, "target_block_id")?);
    match about == (workspace, source, target) {
        true => text(&made, "edge_id").map(str::to_owned),
        false => Err("the backend answered with another link".to_owned()),
    }
}

pub async fn remove(backend: &LoomBackend, workspace: &str, link: &str) -> Result<(), String> {
    backend.change(Method::DELETE, workspace, &format!("edges/{}", part(link)), None).await
}
