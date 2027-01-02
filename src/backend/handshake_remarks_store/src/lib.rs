//! Remarks of persons and models on lines of files and notes, kept in the database with the workspace.
//!
//! Every login that may use the file or the note uses these, each with `{"on": {"kind", "computer", "name"}, ..}`. All
//! answer `{"threads"}`: what is on that file or note now.
//! - `POST /workspaces/:workspace_id/remarks/list`;
//! - `.../begin` with `{"place": {"first", "last", "quote"}, "text"}`;
//! - `.../answer` with `{"thread", "text"}`;
//! - `.../change` with `{"remark", "text"}`, for who wrote it;
//! - `.../take-away` with `{"remark"}`, for who wrote it and for a person; with its last remark the thread goes;
//! - `.../resolve` with `{"thread", "resolved"}`;
//! - `.../place` with `{"places": [{"thread", "place"}]}`, after the text was saved.
//!
//! For a person alone:
//! - `POST /workspaces/:workspace_id/remarks/all`: every thread of the workspace, each with what it is `on`;
//! - `.../move` with `{"to"}`: the file or folder got another name.
//!
//! Who wrote a remark is the login, never something in the request. Names of files are in the body and never in the
//! address, because addresses end up in logs.

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use surrealdb_types::{SurrealValue, Value};
use uuid::Uuid;

/// The tables. The host applies them after the tables of its accounts and workspaces.
pub const SCHEMA: &str = include_str!("schema.surql");

const LONGEST_TEXT: usize = 16 * 1024;
const LONGEST_QUOTE: usize = 8 * 1024;
const LONGEST_NAME: usize = 4096;
const LARGEST_BODY: usize = 1024 * 1024;
/// On one file or note.
const MOST_THREADS: i64 = 1000;
/// In the list of a whole workspace.
const MOST_OF_ALL: i64 = 2000;

pub type Binds = Vec<(String, Value)>;

/// What a remark is on.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, SurrealValue)]
#[surreal(crate = "surrealdb_types")]
#[serde(deny_unknown_fields)]
pub struct On {
    /// `file` or `note`.
    pub kind: String,
    /// The computer that the file is on; empty for a note.
    pub computer: String,
    /// The full path of the file, or the id of the note.
    pub name: String,
}

/// What a request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Right {
    Read,
    Write,
    /// With the login of a person, and for the whole workspace.
    Person { write: bool },
}

/// What the host gives: logins and the database. A refusal is the answer that the caller gets.
#[async_trait::async_trait]
pub trait Host: Clone + Send + Sync + 'static {
    /// A checked login. Its statements run with the rights of that login and never with more.
    type Caller: Send + Sync;

    /// Any login that has this right in the workspace. A model only when it may use what `on` names now; a person
    /// also when that is gone.
    async fn caller(
        &self,
        headers: &HeaderMap,
        workspace: &str,
        on: Option<&On>,
        right: Right,
    ) -> Result<Self::Caller, Response>;

    /// Runs one statement and gives its rows. A statement that throws has changed nothing.
    async fn rows<R: SurrealValue + Send + 'static>(
        &self,
        caller: &Self::Caller,
        statement: String,
        binds: Binds,
    ) -> Result<Vec<R>, Response>;
}

/// The first and the last line, from 0, with their text.
#[derive(Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb_types")]
#[serde(deny_unknown_fields)]
struct Place {
    first: i64,
    last: i64,
    quote: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    on: On,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Begin {
    on: On,
    place: Place,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    on: On,
    thread: Uuid,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    on: On,
    remark: Uuid,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeAway {
    on: On,
    remark: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resolve {
    on: On,
    thread: Uuid,
    resolved: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Placed {
    thread: Uuid,
    place: Place,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Places {
    on: On,
    places: Vec<Placed>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    on: On,
    to: String,
}

#[derive(Serialize, SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Remark {
    id: String,
    author: String,
    /// A model wrote it, and not a person.
    is_model: bool,
    /// This login wrote it.
    own: bool,
    /// Milliseconds since 1970, in UTC.
    at: i64,
    changed: Option<i64>,
    text: String,
}

#[derive(Serialize, SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Thread {
    id: String,
    #[serde(rename = "on")]
    target: On,
    first: i64,
    last: i64,
    quote: String,
    /// Who resolved it.
    resolved: Option<String>,
    remarks: Vec<Remark>,
}

#[derive(Serialize)]
struct Threads {
    threads: Vec<Thread>,
}

type Answered = Result<Json<Threads>, Response>;

const THREAD: &str = "record::id(id) AS id, { kind: kind, computer: computer, name: name } AS target, first, last, quote,
    resolved_by AS resolved,
    (SELECT record::id(id) AS id, author, is_model, principal = $auth.principal_id AS own, time::millis(at) AS at,
        IF changed = NONE { NONE } ELSE { time::millis(changed) } AS changed, text
     FROM remarks WHERE thread = $parent.id ORDER BY at) AS remarks";

const ON: &str = "workspace_id = type::record('workspaces', $workspace) AND kind = $kind AND computer = $computer AND name = $name";

/// The thread of `$thread`, when it is on what the request names.
const THE_THREAD: &str = "LET $row = (SELECT VALUE id FROM type::record('remark_threads', $thread) WHERE ";

const NOT_THERE: &str = "HSK-404-REMARK";
const FULL: &str = "HSK-409-REMARKS-FULL";

pub fn routes<H: Host>(host: H) -> Router {
    Router::new()
        .route("/workspaces/:workspace_id/remarks/list", post(list::<H>))
        .route("/workspaces/:workspace_id/remarks/begin", post(begin::<H>))
        .route("/workspaces/:workspace_id/remarks/answer", post(answer::<H>))
        .route("/workspaces/:workspace_id/remarks/change", post(change::<H>))
        .route("/workspaces/:workspace_id/remarks/take-away", post(take_away::<H>))
        .route("/workspaces/:workspace_id/remarks/resolve", post(resolve::<H>))
        .route("/workspaces/:workspace_id/remarks/place", post(place::<H>))
        .route("/workspaces/:workspace_id/remarks/all", post(all::<H>))
        .route("/workspaces/:workspace_id/remarks/move", post(moved::<H>))
        .layer(DefaultBodyLimit::max(LARGEST_BODY))
        .with_state(host)
}

fn bind(name: &str, value: impl SurrealValue) -> (String, Value) {
    (name.to_owned(), value.into_value())
}

/// A request that cannot be right. The reason is a sentence for the person.
fn invalid(reason: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": "remark_invalid", "reason": reason}))).into_response()
}

/// The answer to a statement that failed with this error, when that says something to the caller.
pub fn refusal(error: &str) -> Option<Response> {
    if error.contains(FULL) {
        return Some(invalid("There are too many remarks here. Take some away first."));
    }
    // It is gone, or not one that this login may change.
    let not_there = || (StatusCode::NOT_FOUND, Json(json!({"error": "remark_not_found"}))).into_response();
    error.contains(NOT_THERE).then(not_there)
}

fn checked_text(text: &str) -> Result<String, Response> {
    let text = text.trim();
    if text.is_empty() || text.len() > LONGEST_TEXT {
        return Err(invalid("A remark has some text, and at most 16 KB."));
    }
    Ok(text.to_owned())
}

fn check_name(name: &str) -> Result<(), Response> {
    if name.is_empty() || name.len() > LONGEST_NAME || name.contains('\0') {
        return Err(invalid("This is not the name of a file or note."));
    }
    Ok(())
}

impl On {
    fn check(&self) -> Result<(), Response> {
        check_name(&self.name)?;
        let fits = match self.kind.as_str() {
            "file" => !self.computer.is_empty() && self.computer.len() <= 256 && !self.computer.contains('\0'),
            "note" => self.computer.is_empty(),
            _ => false,
        };
        if fits { Ok(()) } else { Err(invalid("A remark is on a file or on a note.")) }
    }

    fn binds(self, workspace: &str) -> Binds {
        vec![
            bind("workspace", workspace.to_owned()),
            bind("kind", self.kind),
            bind("computer", self.computer),
            bind("name", self.name),
        ]
    }
}

impl Place {
    fn check(&self) -> Result<(), Response> {
        if self.first < 0 || self.last < self.first || self.quote.len() > LONGEST_QUOTE {
            return Err(invalid("These are not lines of a text."));
        }
        Ok(())
    }
}

/// Does `work` and answers with what is on the file or note then.
async fn run<H: Host>(
    host: &H,
    headers: &HeaderMap,
    workspace: &str,
    on: On,
    right: Right,
    work: String,
    binds: Binds,
) -> Answered {
    on.check()?;
    let caller = host.caller(headers, workspace, Some(&on), right).await?;
    let statement = format!(
        "{{ {work} RETURN (SELECT {THREAD} FROM remark_threads WHERE {ON} ORDER BY first LIMIT {MOST_THREADS}); }};"
    );
    let mut all = on.binds(workspace);
    all.extend(binds);
    Ok(Json(Threads { threads: host.rows(&caller, statement, all).await? }))
}

const REMARK: &str = "workspace_id = type::record('workspaces', $workspace), principal = $auth.principal_id,
    author = $auth.principal_id.actor_id, is_model = $auth.principal_id.principal_kind != 'human_account', text = $text";

async fn list<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<List>,
) -> Answered {
    run(&host, &headers, &workspace, asked.on, Right::Read, String::new(), Vec::new()).await
}

async fn begin<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<Begin>,
) -> Answered {
    asked.place.check()?;
    let text = checked_text(&asked.text)?;
    let work = format!(
        "IF array::len((SELECT VALUE id FROM remark_threads WHERE {ON})) >= {MOST_THREADS} {{ THROW '{FULL}'; }};
         LET $row = type::record('remark_threads', $thread);
         CREATE $row SET workspace_id = type::record('workspaces', $workspace), kind = $kind, computer = $computer,
             name = $name, first = $place.first, last = $place.last, quote = $place.quote RETURN NONE;
         CREATE type::record('remarks', $remark) SET thread = $row, {REMARK} RETURN NONE;"
    );
    let binds = vec![
        bind("thread", Uuid::new_v4().to_string()),
        bind("remark", Uuid::new_v4().to_string()),
        bind("place", asked.place),
        bind("text", text),
    ];
    run(&host, &headers, &workspace, asked.on, Right::Write, work, binds).await
}

async fn answer<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<Answer>,
) -> Answered {
    let text = checked_text(&asked.text)?;
    let work = format!(
        "{THE_THREAD} {ON})[0];
         IF $row = NONE {{ THROW '{NOT_THERE}'; }};
         CREATE type::record('remarks', $remark) SET thread = $row, {REMARK} RETURN NONE;"
    );
    let binds = vec![
        bind("thread", asked.thread.to_string()),
        bind("remark", Uuid::new_v4().to_string()),
        bind("text", text),
    ];
    run(&host, &headers, &workspace, asked.on, Right::Write, work, binds).await
}

async fn change<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<Change>,
) -> Answered {
    let text = checked_text(&asked.text)?;
    let work = format!(
        "LET $row = type::record('remarks', $remark);
         LET $on = (SELECT VALUE id FROM remark_threads WHERE {ON} AND id = $row.thread)[0];
         IF $on = NONE OR array::len((UPDATE $row SET text = $text, changed = time::now() RETURN VALUE text)) != 1 {{
             THROW '{NOT_THERE}';
         }};"
    );
    let binds = vec![bind("remark", asked.remark.to_string()), bind("text", text)];
    run(&host, &headers, &workspace, asked.on, Right::Write, work, binds).await
}

async fn take_away<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<TakeAway>,
) -> Answered {
    let work = format!(
        "LET $row = type::record('remarks', $remark);
         LET $on = (SELECT VALUE id FROM remark_threads WHERE {ON} AND id = $row.thread)[0];
         IF $on = NONE OR array::len((DELETE $row RETURN BEFORE)) != 1 {{ THROW '{NOT_THERE}'; }};
         IF array::len((SELECT VALUE id FROM remarks WHERE thread = $on)) = 0 {{ DELETE $on RETURN NONE; }};"
    );
    let binds = vec![bind("remark", asked.remark.to_string())];
    run(&host, &headers, &workspace, asked.on, Right::Write, work, binds).await
}

async fn resolve<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<Resolve>,
) -> Answered {
    let work = format!(
        "{THE_THREAD} {ON})[0];
         IF $row = NONE {{ THROW '{NOT_THERE}'; }};
         UPDATE $row SET resolved_by = IF $resolved {{ $auth.principal_id.actor_id }} ELSE {{ NONE }} RETURN NONE;"
    );
    let binds = vec![bind("thread", asked.thread.to_string()), bind("resolved", asked.resolved)];
    run(&host, &headers, &workspace, asked.on, Right::Write, work, binds).await
}

/// A thread that is gone meanwhile is left out.
async fn place<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<Places>,
) -> Answered {
    asked.places.iter().try_for_each(|placed| placed.place.check())?;
    let work = format!(
        "FOR $placed IN $places {{
             UPDATE remark_threads SET first = $placed.place.first, last = $placed.place.last, quote = $placed.place.quote
                 WHERE {ON} AND id = type::record('remark_threads', $placed.thread) RETURN NONE;
         }};"
    );
    #[derive(SurrealValue)]
    #[surreal(crate = "surrealdb_types")]
    struct Row {
        thread: String,
        place: Place,
    }
    let places = asked.places.into_iter().map(|placed| Row { thread: placed.thread.to_string(), place: placed.place });
    let binds = vec![bind("places", places.collect::<Vec<_>>())];
    run(&host, &headers, &workspace, asked.on, Right::Write, work, binds).await
}

async fn all<H: Host>(State(host): State<H>, Path(workspace): Path<String>, headers: HeaderMap) -> Answered {
    let caller = host.caller(&headers, &workspace, None, Right::Person { write: false }).await?;
    let statement = format!(
        "SELECT {THREAD} FROM remark_threads WHERE workspace_id = type::record('workspaces', $workspace)
         ORDER BY target, first LIMIT {MOST_OF_ALL};"
    );
    Ok(Json(Threads { threads: host.rows(&caller, statement, vec![bind("workspace", workspace)]).await? }))
}

/// Of a folder, everything in it moves along.
async fn moved<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<Move>,
) -> Result<StatusCode, Response> {
    asked.on.check()?;
    check_name(&asked.to)?;
    let caller = host.caller(&headers, &workspace, None, Right::Person { write: true }).await?;
    let statement = "{
        UPDATE remark_threads SET name = string::concat($to, string::slice(name, string::len($name)))
            WHERE workspace_id = type::record('workspaces', $workspace) AND kind = $kind AND computer = $computer
            AND (name = $name OR string::starts_with(name, $name + '\\\\') OR string::starts_with(name, $name + '/'))
            RETURN NONE;
        RETURN [true];
    };";
    let mut binds = asked.on.binds(&workspace);
    binds.push(bind("to", asked.to));
    host.rows::<bool>(&caller, statement.to_owned(), binds).await?;
    Ok(StatusCode::NO_CONTENT)
}
