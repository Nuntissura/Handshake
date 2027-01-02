//! Mounts `handshake_editor_store`: earlier versions of files and a person's own spelling words.

use std::path::{Path, PathBuf};

use axum::{
    http::HeaderMap,
    response::{IntoResponse, Response},
    Router,
};
use handshake_document_surreal::DocumentQuery;
use handshake_editor_store::{Binds, Host, Place};
use surrealdb::types::SurrealValue;

use super::authority::{self, AccountSessionAuthority};
use super::opened_folders::{person, plain, reach, workspace_right};
use crate::storage::surreal::resource_authority::ResourceAction;
use crate::AppState;

#[derive(Clone)]
struct Mounted {
    state: AppState,
    computer: String,
}

pub fn routes(state: AppState) -> Router {
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    handshake_editor_store::routes(Mounted { state, computer })
}

struct Caller {
    account: String,
    authority: AccountSessionAuthority,
}

/// Where the file is in every opened folder around it. A link that leads out of them leads nowhere.
fn places(reach: &super::opened_folders::Reach, path: &Path) -> Vec<Place> {
    let Some(path) = reach.holds(path).and_then(|_| path.canonicalize().ok()).map(|path| plain(&path)) else {
        return Vec::new();
    };
    let inside = |folder: &Path| {
        let name = path.strip_prefix(folder).ok()?.to_str()?.replace('\\', "/");
        Some(Place { project: folder.to_str()?.to_owned(), name })
    };
    reach.folders().filter_map(inside).collect()
}

#[async_trait::async_trait]
impl Host for Mounted {
    type Caller = Caller;

    async fn person(&self, headers: &HeaderMap, write: bool) -> Result<Caller, Response> {
        let login = person(&self.state, headers).await.map_err(IntoResponse::into_response)?;
        let (capability, action) =
            if write { ("fs.write", ResourceAction::Update) } else { ("fs.read", ResourceAction::Read) };
        let authority = authority::authorize_account_session(&self.state, headers, capability, action)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(Caller { account: login.identity.account_id, authority })
    }

    async fn reader(&self, headers: &HeaderMap, workspace: &str, path: &str) -> Result<(Caller, Vec<Place>), Response> {
        let refused = IntoResponse::into_response;
        let right = workspace_right(&self.state, headers, workspace, ResourceAction::Read).await.map_err(refused)?;
        let reach = reach(&self.state, headers, workspace, &right).await.map_err(refused)?;
        let path = PathBuf::from(path);
        let places = tokio::task::spawn_blocking(move || places(&reach, &path)).await;
        let places = places.map_err(|_| authority::internal_error().into_response())?;
        if places.is_empty() {
            return Err(authority::constant_denial().into_response());
        }
        let authority = authority::authorize_account_session(&self.state, headers, "fs.read", ResourceAction::Read)
            .await
            .map_err(refused)?;
        Ok((Caller { account: right.account_id, authority }, places))
    }

    fn account(caller: &Caller) -> &str {
        &caller.account
    }

    fn computer(&self) -> &str {
        &self.computer
    }

    async fn rows<R: SurrealValue + Send + 'static>(
        &self,
        caller: &Caller,
        statement: String,
        binds: Binds,
    ) -> Result<Vec<R>, Response> {
        let rows = DocumentQuery::rows(&self.state.surreal, statement, binds, 0, None);
        caller.authority.run(&self.state, rows).await.map_err(|error| {
            if error.to_string().contains("HSK-403-PROTECTED-RESOURCE") {
                return authority::constant_denial().into_response();
            }
            let cause = authority::storage_error_cause(&error);
            tracing::error!(target: "handshake_core::editor_store", cause, "the editor store failed");
            authority::internal_error().into_response()
        })
    }
}
