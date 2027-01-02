//! Carries out the questions of `handshake_app_state_graph`.

use std::collections::HashSet;

use handshake_app_state_graph::{Answer, Ask, Found, GraphEdge, GraphNode, Picture, Question};
use handshake_backend_loom::{filled, links, rows, text, LoomBackend};
use serde_json::Value;

/// All blocks; without the threshold of 0 the backend leaves out blocks with many links.
const GLOBAL: &[(&str, &str)] = &[("node_limit", "5000"), ("hub_degree_threshold", "0")];

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let workspace = ask.workspace.as_str();
    let result = match &ask.question {
        Question::Global => load(backend, workspace, "graph/global", GLOBAL).await,
        Question::Local { block, depth } => {
            let depth = depth.to_string();
            let query = [("start_block_id", block.as_str()), ("max_depth", depth.as_str()), ("node_limit", "200")];
            load(backend, workspace, "graph/local", &query).await
        }
        Question::Link { source, target } => links::add(backend, workspace, source, target).await.map(Found::Linked),
        Question::Unlink(edge) => links::remove(backend, workspace, edge).await.map(|()| Found::Unlinked),
    };
    Answer { number: ask.number, result }
}

async fn load(backend: &LoomBackend, workspace: &str, route: &str, query: &[(&str, &str)]) -> Result<Found, String> {
    picture(&backend.get(workspace, route, query).await?).map(Found::Picture)
}

fn picture(sent: &Value) -> Result<Picture, String> {
    let list = |field: &str| rows(sent.get(field).unwrap_or(&Value::Null), field);
    let nodes = list("nodes")?.iter().map(node).collect::<Result<Vec<_>, _>>()?;
    let edges = list("edges")?.iter().map(edge).collect::<Result<Vec<_>, _>>()?;
    let known = nodes.iter().map(|node| node.block_id.as_str()).collect::<HashSet<_>>();
    if let Some(edge) = edges.iter().find(|edge| !known.contains(&*edge.source) || !known.contains(&*edge.target)) {
        return Err(format!("the link {} leads to a block outside the graph", edge.edge_id));
    }
    Ok(Picture {
        truncated: sent.get("truncated").and_then(Value::as_bool).ok_or("truncated must be a bool")?,
        suppressed_hubs: match sent.get("suppressed_hub_ids") {
            Some(ids) => rows(ids, "suppressed_hub_ids")?.len(),
            None => 0,
        },
        nodes,
        edges,
    })
}

fn node(row: &Value) -> Result<GraphNode, String> {
    let block = row.get("block").unwrap_or(&Value::Null);
    let id = text(block, "block_id")?;
    let title = filled(block, "title")?.unwrap_or(id);
    Ok(GraphNode::new(id, title, filled(block, "content_type")?.unwrap_or("other")))
}

fn edge(row: &Value) -> Result<GraphEdge, String> {
    let edge = row.get("edge").unwrap_or(&Value::Null);
    Ok(GraphEdge {
        edge_id: text(edge, "edge_id")?.to_owned(),
        source: text(edge, "source_block_id")?.to_owned(),
        target: text(edge, "target_block_id")?.to_owned(),
        edge_type: text(edge, "edge_type")?.to_owned(),
    })
}
