//! Earlier versions of files and a person's own spelling words, kept in the database with the account.
//!
//! The login of a person uses:
//! - `POST /account/file-versions/list` with `{"file"}`: the versions, the newest first;
//! - `POST /account/file-versions/files` with `{"computer", "start"}`: the files that have versions, in pages;
//! - `GET /account/file-versions/:id/content`: the bytes, compressed with deflate;
//! - `POST /account/file-versions/keep` with `{"version", "packed", "replaces", "limits"}`;
//! - `POST /account/file-versions/forget` with `{"versions"}`, and `/forget-file` with `{"file"}`;
//! - `POST /account/file-versions/move` with `{"from", "to"}`: a file, a folder, or with an empty name a project;
//! - `POST /account/file-versions/clean` with `{"limits"}`: does a part, and says whether there is more;
//! - `GET /account/own-words`, `POST /account/own-words/add` and `/remove` with `{"word"}`.
//!
//! Every login that may read a file now reads its versions, and changes nothing:
//! - `POST /workspaces/:workspace_id/file-versions/list` with `{"path"}`;
//! - `POST /workspaces/:workspace_id/file-versions/text` with `{"path", "version"}`.
//!
//! The names of files are in the body and never in the address, because addresses end up in logs.

mod clean;
mod versions;
mod words;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;
use surrealdb_types::{SurrealValue, Value};

/// The tables. The host applies them after the tables of its accounts.
pub const SCHEMA: &str = include_str!("schema.surql");

pub type Binds = Vec<(String, Value)>;

/// A file as its versions know it: the folder that the person opened, as the host writes it, and the path inside it
/// with `/`.
pub struct Place {
    pub project: String,
    pub name: String,
}

/// What the host gives: logins and the database. A refusal is the answer that the caller gets.
#[async_trait::async_trait]
pub trait Host: Clone + Send + Sync + 'static {
    /// A checked login. Its statements run with the rights of that login and never with more.
    type Caller: Send + Sync;

    /// The login of a person, never that of a model.
    async fn person(&self, headers: &HeaderMap, write: bool) -> Result<Self::Caller, Response>;

    /// Any login that may read the file at this full path now, and where the file is: one place for every opened
    /// folder around it.
    async fn reader(&self, headers: &HeaderMap, workspace: &str, path: &str)
        -> Result<(Self::Caller, Vec<Place>), Response>;

    fn account(caller: &Self::Caller) -> &str;

    /// The name of the computer whose files [`reader`](Self::reader) looks at.
    fn computer(&self) -> &str;

    /// Runs one statement and gives its rows. A statement that throws has changed nothing.
    async fn rows<R: SurrealValue + Send + 'static>(
        &self,
        caller: &Self::Caller,
        statement: String,
        binds: Binds,
    ) -> Result<Vec<R>, Response>;
}

pub fn routes<H: Host>(host: H) -> Router {
    let store = Store { host, changing: Arc::default() };
    Router::new().merge(versions::routes()).merge(words::routes()).with_state(store)
}

#[derive(Clone)]
struct Store<H> {
    host: H,
    /// One change per account at a time, because the count of bytes and the shared content hang together.
    changing: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl<H: Host> Store<H> {
    async fn change(&self, caller: &H::Caller) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
            changing.entry(H::account(caller).to_owned()).or_default().clone()
        };
        lock.lock_owned().await
    }
}

fn bind(name: &str, value: impl SurrealValue) -> (String, Value) {
    (name.to_owned(), value.into_value())
}

/// A request that cannot be right. The reason is a sentence for the person.
fn invalid(reason: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": "editor_store_invalid", "reason": reason}))).into_response()
}

fn not_there() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": "version_not_found"}))).into_response()
}
