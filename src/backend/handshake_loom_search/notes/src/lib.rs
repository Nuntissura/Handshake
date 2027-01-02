//! Finding notes: `POST /workspaces/:workspace/loom/notes/search`, with the `Ask` and `Answer` of
//! `handshake_loom_search_query::wire`.
//!
//! Loom keeps no notes: `handshake_note_server` gives them, see its `House::held`. The right of the login is checked for
//! every request.

mod excerpt;
mod look;

use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use handshake_loom_search_query::wire::{Answer, Ask};
use handshake_loom_search_query::{Excluded, Query};
use handshake_note_interface::NoteError;
use handshake_note_server::Host;
use serde_json::json;

/// So long a search waits for notes that are still being read; then it looks in those that are there.
const PATIENCE: Duration = Duration::from_millis(250);

pub fn routes<H: Host>(host: H) -> Router {
    Router::new().route("/workspaces/:workspace/loom/notes/search", post(search::<H>)).with_state(host)
}

fn refused(status: StatusCode, error: &str, reason: &str) -> Response {
    (status, Json(json!({"error": error, "reason": reason}))).into_response()
}

fn unavailable(why: &str) -> Response {
    refused(StatusCode::SERVICE_UNAVAILABLE, "notes_unavailable", why)
}

async fn search<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(ask): Json<Ask>,
) -> Result<Json<Answer>, Response> {
    host.login(&headers, &workspace, false).await?;
    let wrong = |why: String| refused(StatusCode::UNPROCESSABLE_ENTITY, "note_search_unreadable", &why);
    let query = Query::read(&ask.typed, ask.match_case).map_err(wrong)?;
    let excluded = Excluded::read(&ask.excluded).map_err(wrong)?;
    let patience = if query.is_empty() { Duration::ZERO } else { PATIENCE };
    let held = host.house().await?.held(&workspace, patience).await;
    let (notes, loading) = held.map_err(|error| match error {
        NoteError::Unavailable(why) => unavailable(&why),
        NoteError::NotFound | NoteError::NotAllowed => unavailable("The notes of this workspace cannot be read."),
    })?;
    if query.is_empty() {
        return Ok(Json(Answer { loading, ..Answer::default() }));
    }
    let look = tokio::task::spawn_blocking(move || look::look(&notes, &query, &excluded, &ask));
    let answer = look.await.map_err(|error| unavailable(&error.to_string()))?;
    Ok(Json(Answer { loading, ..answer }))
}
