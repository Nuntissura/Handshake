//! The calls that search a workspace, and the list of what was opened before.

use std::time::Duration;

use handshake_app_state_quick_switcher::{Answer, Ask, Found};
use handshake_app_state_search_hits::{Hit, SOURCE_KINDS};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, RequestBuilder};
use serde_json::{json, Value};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The backend wants another sign-in, or nobody is signed in.
    Refused,
    /// What was sent did not succeed. The text does not hold the words that were searched for.
    Failed(String),
}

/// One page of a search.
pub async fn search(backend: &LoomBackend, workspace: &str, query: &[(&str, &str)]) -> Result<Found, Failure> {
    let path = format!("workspaces/{}/loom/graph-search", part(workspace));
    let response = answer(backend, Method::GET, &path, |request| request.query(query)).await?;
    let unreadable = response
        .headers()
        .get("x-hsk-unreadable-entries")
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .unwrap_or(0);
    let hits = response.json::<Vec<Hit>>().await.map_err(unreadable_answer)?;
    Ok(Found { hits, unreadable })
}

async fn answer(
    backend: &LoomBackend,
    method: Method,
    path: &str,
    fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
) -> Result<reqwest::Response, Failure> {
    let sent = backend.open(method, path, REQUEST_TIMEOUT, fill).await;
    if !backend.is_signed_in() {
        return Err(Failure::Refused);
    }
    // The reason of a failed connection holds the address with the words.
    let response = sent.map_err(|_| Failure::Failed("no answer".to_owned()))?;
    match response.status() {
        status if status.is_success() => Ok(response),
        status if matches!(status.as_u16(), 401 | 403) => Err(Failure::Refused),
        status => Err(Failure::Failed(format!("HTTP {}", status.as_u16()))),
    }
}

fn unreadable_answer(error: reqwest::Error) -> Failure {
    Failure::Failed(format!("the answer is not readable: {}", error.without_url()))
}

fn plain(what: &'static str, failure: Failure, refused: &str, failed: &str) -> String {
    tracing::warn!(request = what, ?failure, "quick switcher request without result");
    if failure == Failure::Refused { refused } else { failed }.to_owned()
}

fn plain_recent(failure: Failure) -> String {
    plain(
        "recents",
        failure,
        "Recently opened items need your account. Log in again to see them.",
        "Recently opened items are not available right now.",
    )
}

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    match ask {
        Ask::Search { workspace, number, words } => {
            let kinds = SOURCE_KINDS.join(",");
            let query = [("q", words.as_str()), ("source_kinds", kinds.as_str()), ("limit", "25")];
            let found = search(backend, &workspace, &query).await.map_err(|failure| {
                plain(
                    "search",
                    failure,
                    "Search needs your account. Log in again, then repeat the search.",
                    "Search did not work. Repeat it in a moment.",
                )
            });
            Answer::Search { number, found }
        }
        Ask::Recent { workspace } => {
            let keys = recent(backend, &workspace).await.map_err(plain_recent);
            Answer::Recent { workspace, keys }
        }
        Ask::Opened { workspace, hit } => {
            let key = opened(backend, &workspace, hit).await.map_err(plain_recent);
            Answer::Opened { workspace, key }
        }
    }
}

fn recent_path(workspace: &str) -> String {
    format!("workspaces/{}/loom/quick-switcher/recents", part(workspace))
}

async fn recent(backend: &LoomBackend, workspace: &str) -> Result<Vec<String>, Failure> {
    let path = recent_path(workspace);
    let request = answer(backend, Method::GET, &path, |request| request.query(&[("limit", "20")]));
    let rows = request.await?.json::<Vec<Value>>().await.map_err(unreadable_answer)?;
    Ok(rows.iter().filter_map(|row| row["hit_key"].as_str().map(str::to_owned)).collect())
}

async fn opened(backend: &LoomBackend, workspace: &str, hit: Hit) -> Result<String, Failure> {
    let metadata = if hit.metadata.is_null() { json!({}) } else { hit.metadata };
    let body = json!({
        "result_kind": hit.result_kind,
        "source_kind": hit.source_kind,
        "ref_id": hit.ref_id,
        "title": hit.title,
        "excerpt": hit.excerpt,
        "metadata": metadata,
    });
    let path = recent_path(workspace);
    let request = answer(backend, Method::POST, &path, |request| request.json(&body));
    let recorded: Value = request.await?.json().await.map_err(unreadable_answer)?;
    let key = recorded["hit_key"].as_str().map(str::to_owned);
    key.ok_or_else(|| Failure::Failed("the answer has no hit_key".to_owned()))
}
