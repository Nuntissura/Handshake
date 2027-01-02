//! The routes. Each checks the right of the login to the workspace first. What goes over them is in
//! `handshake_note_sync::wire`; titles and texts are in the body, because addresses end up in logs.
//!
//! - `GET /workspaces/:workspace/notes`: the list; `POST` makes notes;
//! - `GET .../notes/folders` and `/deleted`; `GET .../notes/revision`: another number after every change;
//! - `POST .../notes/arrange`: one action on notes and folders;
//! - `POST .../notes/rebuild`: search, links, tags and properties again from the texts;
//! - `POST .../notes/actions/:action/take-back`;
//!   These mutation routes accept `Idempotency-Key` for `FilesMoved` and take-back.
//! - `GET .../notes/actions/requests/:request`: durable outcome for the same workspace and actor.
//!   A 404 means the outcome is unknown. The receipt follows the action's retention.
//! - `POST .../notes/:note/rename`, `/history`, `/check`, and `GET .../notes/:note/text` (as it is now) and
//!   `/text/:entry`;
//! - `POST .../notes/:note/windows` and `.../windows/:window/send`, `/wait` and `/close`.

use std::future::Future;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use handshake_note_interface::{Acted, Actor, Arrange, NoteError};
use handshake_note_sync::wire::{may_say, Made, Make, Open, Page, Rename, Send as Requests, Sent, Wait};
use serde::Serialize;
use serde_json::json;

use crate::action::{read_receipt, request_id, ActionRequest, Intent, Receipt};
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
        .route("/workspaces/:workspace/notes/actions/requests/:request", get(action_request::<H>))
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

fn valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn invalid_key() -> Response {
    refused(
        StatusCode::BAD_REQUEST,
        "invalid_note_request_key",
        "Use 32 lowercase hexadecimal characters for the request key.",
    )
}

fn request_key(headers: &HeaderMap) -> Result<Option<&str>, Response> {
    const HEADER: &str = "idempotency-key";
    let Some(key) = headers.get(HEADER) else { return Ok(None) };
    match key.to_str() {
        Ok(key) if valid_key(key) && headers.get_all(HEADER).iter().nth(1).is_none() => Ok(Some(key)),
        _ => Err(invalid_key()),
    }
}

fn replay(request: &ActionRequest, receipt: Receipt) -> Answer {
    if request.matches(&receipt) {
        Ok(Json(receipt.outcome).into_response())
    } else {
        Err(refused(
            StatusCode::CONFLICT,
            "note_request_conflict",
            "This request key is already used for a different action.",
        ))
    }
}

async fn requested(
    house: &House,
    workspace: &str,
    login: &Actor,
    request: &ActionRequest,
    apply: impl Future<Output = Result<Acted, NoteError>>,
) -> Answer {
    if let Some(receipt) = request.find(house, workspace, login).await.map_err(failed)? {
        return replay(request, receipt);
    }
    match apply.await {
        Ok(outcome) => Ok(Json(outcome).into_response()),
        Err(error) => {
            // A write may have committed even if the answer from the database was lost.
            if let Some(receipt) = request.find(house, workspace, login).await.map_err(failed)? {
                return replay(request, receipt);
            }
            Err(failed(error))
        }
    }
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
    let request = match (request_key(&headers)?, &what) {
        (None, _) => None,
        (Some(key), Arrange::FilesMoved { moved }) => {
            Some(ActionRequest::new(&workspace, &login, key, Intent::FilesMoved(moved)))
        }
        (Some(_), _) => {
            return Err(refused(
                StatusCode::BAD_REQUEST,
                "unsupported_note_request_key",
                "Only moved files accept a request key on this route.",
            ));
        }
    };
    let house = host.house().await?;
    let _one = house.arranging.lock().await;
    let apply = house.arrange(&workspace, what, &login, request.as_ref());
    match &request {
        Some(request) => requested(&house, &workspace, &login, request, apply).await,
        None => answer(apply.await),
    }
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
    let request = request_key(&headers)?
        .map(|key| ActionRequest::new(&workspace, &login, key, Intent::TakeBack(&action)));
    let house = host.house().await?;
    let _one = house.arranging.lock().await;
    let apply = house.take_back(&workspace, &action, &login, request.as_ref());
    match &request {
        Some(request) => requested(&house, &workspace, &login, request, apply).await,
        None => answer(apply.await),
    }
}

async fn action_request<H: Host>(
    State(host): State<H>,
    Path((workspace, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    let login = host.login(&headers, &workspace, true).await?;
    if !valid_key(&key) {
        return Err(invalid_key());
    }
    let house = host.house().await?;
    let id = request_id(&workspace, &login, &key);
    let response = match read_receipt(&house, &workspace, &login, &id).await.map_err(failed)? {
        Some(receipt) => Ok(Json(receipt.outcome).into_response()),
        None => Err(refused(
            StatusCode::NOT_FOUND,
            "note_request_unknown",
            "No outcome is known for this request yet.",
        )),
    };
    response.map(no_store).map_err(no_store)
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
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
