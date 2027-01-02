//! Finding notes: `POST /workspaces/:workspace/notes/search`, with the `Ask` and `Answer` of
//! `handshake_loom_search_query::wire`.
//!
//! A search word may be any part of a word, for which the index of the database cannot be used. So the texts of a
//! workspace stay in memory while somebody searches it, see `shelf`. The right of the login is checked for every request.

mod excerpt;
mod look;
mod shelf;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use handshake_loom_search_query::wire::{Answer, Ask};
use handshake_loom_search_query::{Excluded, Query};
use handshake_note_server::Host;
use serde_json::json;

use shelf::Shelves;

/// So long a search waits for notes that are still being read; then it looks in those that are there.
const PATIENCE: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct Mounted<H> {
    host: H,
    shelves: Arc<Shelves>,
}

pub fn routes<H: Host>(host: H) -> Router {
    Router::new()
        .route("/workspaces/:workspace/notes/search", post(search::<H>))
        .with_state(Mounted { host, shelves: Arc::default() })
}

fn refused(status: StatusCode, error: &str, reason: &str) -> Response {
    (status, Json(json!({"error": error, "reason": reason}))).into_response()
}

async fn search<H: Host>(
    State(Mounted { host, shelves }): State<Mounted<H>>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(ask): Json<Ask>,
) -> Result<Json<Answer>, Response> {
    host.login(&headers, &workspace, false).await?;
    let wrong = |why: String| refused(StatusCode::UNPROCESSABLE_ENTITY, "note_search_unreadable", &why);
    let query = Query::read(&ask.typed, ask.match_case).map_err(wrong)?;
    let excluded = Excluded::read(&ask.excluded).map_err(wrong)?;
    let unavailable = |why: String| refused(StatusCode::SERVICE_UNAVAILABLE, "notes_unavailable", &why);
    let patience = if query.is_empty() { Duration::ZERO } else { PATIENCE };
    let house = host.house().await?;
    let (notes, loading) = shelves.notes(house, &workspace, patience).await.map_err(unavailable)?;
    if query.is_empty() {
        return Ok(Json(Answer { loading, ..Answer::default() }));
    }
    let look = tokio::task::spawn_blocking(move || look::look(&notes, &query, &excluded, &ask));
    let answer = look.await.map_err(|error| unavailable(error.to_string()))?;
    Ok(Json(Answer { loading, ..answer }))
}
