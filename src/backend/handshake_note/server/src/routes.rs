//! The routes. Each checks the right of the login to the workspace first. What goes over them is in
//! `handshake_note_sync::wire`; titles and texts are in the body, because addresses end up in logs.
//!
//! - `GET /workspaces/:workspace/notes`: the list; `POST` makes notes;
//! - `GET .../notes/folders` and `/deleted`; `GET .../notes/revision`: another number after every change;
//! - `POST .../notes/arrange`: one action on notes and folders;
//! - `POST .../notes/rebuild`: search, links, tags and properties again from the texts;
//! - `POST .../notes/actions/:action/take-back`;
//! - `POST .../notes/:note/rename`, `/history`, `/check`, and `GET .../notes/:note/text` (as it is now) and
//!   `/text/:entry`;
//! - `POST .../notes/:note/windows` and `.../windows/:window/send`, `/wait` and `/close`.

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use handshake_note_interface::{Actor, Arrange, NoteError};
use handshake_note_sync::wire::{may_say, Made, Make, Open, Page, Rename, Send as Requests, Sent, Wait};
use serde::Serialize;
use serde_json::json;

use crate::house::House;
use crate::note::No;

/// Text comes in groups of this size at most.
const LARGEST_BODY: usize = 64 << 20;

/// What the host gives. A refusal is the answer that the caller gets.
#[async_trait::async_trait]
pub trait Host: Clone + Send + Sync + 'static {
    /// A checked login that may read this workspace now, and with `write` also change it.
    async fn login(&self, headers: &HeaderMap, workspace: &str, write: bool) -> Result<Actor, Response>;
    /// Whether this login, which may read the workspace, may also change it.
    async fn may_write(&self, headers: &HeaderMap, workspace: &str) -> bool;
    /// The notes, once they are open.
    async fn house(&self) -> Result<House, Response>;
}

pub fn routes<H: Host>(host: H) -> Router {
    Router::new()
        .route("/workspaces/:workspace/notes", get(list::<H>).post(make::<H>))
        .route("/workspaces/:workspace/notes/folders", get(folders::<H>))
        .route("/workspaces/:workspace/notes/deleted", get(deleted::<H>))
        .route("/workspaces/:workspace/notes/revision", get(revision::<H>))
        .route("/workspaces/:workspace/notes/arrange", post(arrange::<H>))
        .route("/workspaces/:workspace/notes/rebuild", post(rebuild::<H>))
        .route("/workspaces/:workspace/notes/actions/:action/take-back", post(take_back::<H>))
        .route("/workspaces/:workspace/notes/:note/rename", post(rename::<H>))
        .route("/workspaces/:workspace/notes/:note/history", post(history::<H>))
        .route("/workspaces/:workspace/notes/:note/check", post(check::<H>))
        .route("/workspaces/:workspace/notes/:note/text", get(text::<H>))
        .route("/workspaces/:workspace/notes/:note/text/:entry", get(text_at::<H>))
        .route("/workspaces/:workspace/notes/:note/windows", post(open::<H>))
        .route("/workspaces/:workspace/notes/:note/windows/:window/send", post(send::<H>))
        .route("/workspaces/:workspace/notes/:note/windows/:window/wait", post(wait::<H>))
        .route("/workspaces/:workspace/notes/:note/windows/:window/close", post(close::<H>))
        .layer(DefaultBodyLimit::max(LARGEST_BODY))
        .with_state(host)
}

pub(crate) type Answer = Result<Response, Response>;

fn refused(status: StatusCode, error: &str, reason: &str) -> Response {
    (status, Json(json!({"error": error, "reason": reason}))).into_response()
}

fn gone() -> Response {
    refused(StatusCode::GONE, "note_window_gone", "The window has to open again.")
}

fn failed(error: NoteError) -> Response {
    match error {
        NoteError::NotFound => refused(StatusCode::NOT_FOUND, "note_not_found", "This note is not there."),
        NoteError::NotAllowed => refused(StatusCode::FORBIDDEN, "note_not_allowed", "This login may not do that."),
        NoteError::Unavailable(why) => refused(StatusCode::SERVICE_UNAVAILABLE, "notes_unavailable", &why),
    }
}

pub(crate) fn answer(value: Result<impl Serialize, NoteError>) -> Answer {
    value.map(|value| Json(value).into_response()).map_err(failed)
}

async fn list<H: Host>(State(host): State<H>, Path(workspace): Path<String>, headers: HeaderMap) -> Answer {
    host.login(&headers, &workspace, false).await?;
    answer(host.house().await?.store.list(&workspace).await)
}

async fn make<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(make): Json<Make>,
) -> Answer {
    let login = host.login(&headers, &workspace, true).await?;
    if !may_say(&login, &make.by) {
        return Err(failed(NoteError::NotAllowed));
    }
    let made = host.house().await?.create(&workspace, make.notes, &make.by, &make.what).await;
    answer(made.map(|(notes, left)| Made { notes, left }))
}

async fn folders<H: Host>(State(host): State<H>, Path(workspace): Path<String>, headers: HeaderMap) -> Answer {
    host.login(&headers, &workspace, false).await?;
    answer(host.house().await?.folders(&workspace).await)
}

async fn deleted<H: Host>(State(host): State<H>, Path(workspace): Path<String>, headers: HeaderMap) -> Answer {
    host.login(&headers, &workspace, false).await?;
    answer(host.house().await?.store.deleted(&workspace).await)
}

async fn revision<H: Host>(State(host): State<H>, Path(workspace): Path<String>, headers: HeaderMap) -> Answer {
    host.login(&headers, &workspace, false).await?;
    Ok(Json(host.house().await?.revision()).into_response())
}

async fn arrange<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(what): Json<Arrange>,
) -> Answer {
    let login = host.login(&headers, &workspace, true).await?;
    answer(host.house().await?.arrange(&workspace, what, &login).await)
}

async fn rebuild<H: Host>(State(host): State<H>, Path(workspace): Path<String>, headers: HeaderMap) -> Answer {
    host.login(&headers, &workspace, true).await?;
    answer(host.house().await?.rebuild(&workspace).await)
}

async fn take_back<H: Host>(
    State(host): State<H>,
    Path((workspace, action)): Path<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    let login = host.login(&headers, &workspace, true).await?;
    answer(host.house().await?.take_back(&workspace, &action, &login).await)
}

/// The notes, after the login and that the note is in the workspace.
pub(crate) async fn at<H: Host>(
    host: &H,
    headers: &HeaderMap,
    (workspace, note): (&str, &str),
    write: bool,
) -> Result<(Actor, House, crate::store::Head), Response> {
    let login = host.login(headers, workspace, write).await?;
    let house = host.house().await?;
    let head = house.head(workspace, note).await.map_err(failed)?;
    Ok((login, house, head))
}

async fn rename<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
    Json(rename): Json<Rename>,
) -> Answer {
    let (login, house, head) = at(&host, &headers, (&workspace, &note), true).await?;
    answer(house.rename(head, &rename.title, &login).await)
}

async fn history<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
    Json(page): Json<Page>,
) -> Answer {
    let (_, house, _) = at(&host, &headers, (&workspace, &note), false).await?;
    answer(house.history(&note, page.before, page.limit.min(1000)).await)
}

async fn check<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    let (_, house, _) = at(&host, &headers, (&workspace, &note), false).await?;
    answer(house.check(&note).await)
}

async fn text<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    let (_, house, _) = at(&host, &headers, (&workspace, &note), false).await?;
    answer(house.text(&note).await)
}

async fn text_at<H: Host>(
    State(host): State<H>,
    Path((workspace, note, entry)): Path<(String, String, u64)>,
    headers: HeaderMap,
) -> Answer {
    let (_, house, _) = at(&host, &headers, (&workspace, &note), false).await?;
    answer(house.text_at(&note, entry).await)
}

async fn open<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
    Json(open): Json<Open>,
) -> Answer {
    let (login, house, _) = at(&host, &headers, (&workspace, &note), false).await?;
    let may_write = host.may_write(&headers, &workspace).await;
    answer(house.open_window(&note, &login, may_write, open.again).await)
}

async fn send<H: Host>(
    State(host): State<H>,
    Path((workspace, note, window)): Path<(String, String, u64)>,
    headers: HeaderMap,
    Json(Requests { requests }): Json<Requests>,
) -> Answer {
    let login = host.login(&headers, &workspace, true).await?;
    let house = host.house().await?;
    house.window((&workspace, &note), window, &login).ok_or_else(gone)?;
    let safe = house.requests(&note, window, requests).await.map_err(|no| match no {
        No::Gone => gone(),
        No::Wrong(why) => refused(StatusCode::UNPROCESSABLE_ENTITY, "note_change_refused", why),
    })?;
    match safe.wait().await {
        Ok(saved) => Ok(Json(Sent { saved }).into_response()),
        Err(()) => Err(failed(NoteError::Unavailable("The change could not be saved.".to_owned()))),
    }
}

async fn wait<H: Host>(
    State(host): State<H>,
    Path((workspace, note, window)): Path<(String, String, u64)>,
    headers: HeaderMap,
    Json(wait): Json<Wait>,
) -> Answer {
    let login = host.login(&headers, &workspace, false).await?;
    let window = host.house().await?.window((&workspace, &note), window, &login).ok_or_else(gone)?;
    window.news(wait.after).await.map(|news| Json(news).into_response()).ok_or_else(gone)
}

async fn close<H: Host>(
    State(host): State<H>,
    Path((workspace, note, window)): Path<(String, String, u64)>,
    headers: HeaderMap,
) -> Answer {
    let login = host.login(&headers, &workspace, false).await?;
    if let Some(window) = host.house().await?.window((&workspace, &note), window, &login) {
        window.leave();
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
