//! Mounts `handshake_note_server`: the text of notes, its history and its index.
//!
//! The tables of the notes give no login any right, so the log stays whole. The right to the workspace is checked here,
//! for every request; the statements then run as the system, outside the scope of the login.

use std::sync::Arc;

use axum::{
    http::HeaderMap,
    response::{IntoResponse, Response},
    Router,
};
use handshake_document_surreal::DocumentQuery;
use handshake_note_interface::Actor;
use handshake_note_server::{Binds, Database, Host, House};
use surrealdb::types::Value;
use tokio::sync::OnceCell;

use super::authority;
use super::opened_folders::workspace_right;
use crate::storage::surreal::resource_authority::ResourceAction;
use crate::storage::surreal::SurrealStorage;
use crate::AppState;

/// Beside the database and not in it: the journal, and the newest hashes that show a history that was cut off.
const FOLDER: &str = "note-history";

#[derive(Clone)]
struct Mounted {
    state: AppState,
    house: Arc<OnceCell<House>>,
}

pub fn routes(state: AppState) -> Router {
    let host = Mounted { state, house: Arc::default() };
    handshake_note_server::routes(host.clone())
        .merge(handshake_note_server::loom_routes(host.clone()))
        .merge(handshake_loom_search_notes::routes(host))
}

struct Notes(SurrealStorage);

#[async_trait::async_trait]
impl Database for Notes {
    async fn rows(&self, statement: String, binds: Binds) -> Result<Vec<Value>, String> {
        DocumentQuery::rows(&self.0, statement, binds, 0, None).await.map_err(|error| error.to_string())
    }

    async fn run(&self, statements: String, binds: Binds) -> Result<(), String> {
        DocumentQuery::execute(&self.0, statements, binds).await.map_err(|error| error.to_string())
    }
}

#[async_trait::async_trait]
impl Host for Mounted {
    async fn login(&self, headers: &HeaderMap, workspace: &str, write: bool) -> Result<Actor, Response> {
        let login = authority::authenticated_session(&self.state, headers).await.map_err(IntoResponse::into_response)?;
        let action = if write { ResourceAction::Update } else { ResourceAction::Read };
        workspace_right(&self.state, headers, workspace, action).await.map_err(IntoResponse::into_response)?;
        let is_person = login.principal_kind == "human_account" && login.actor_kind == "operator";
        Ok(if is_person {
            Actor::Person(login.identity.account_id)
        } else {
            Actor::Model(login.identity.principal_id)
        })
    }

    async fn may_write(&self, headers: &HeaderMap, workspace: &str) -> bool {
        workspace_right(&self.state, headers, workspace, ResourceAction::Update).await.is_ok()
    }

    async fn house(&self) -> Result<House, Response> {
        let open = || async {
            let store = self.state.surreal.config().path();
            let folder = store.parent().unwrap_or(store).join(FOLDER);
            House::open(Arc::new(Notes(self.state.surreal.clone())), &folder).await
        };
        self.house.get_or_try_init(open).await.cloned().map_err(|error| {
            tracing::error!(target: "handshake_core::notes", ?error, "the notes cannot be opened");
            authority::internal_error().into_response()
        })
    }
}
