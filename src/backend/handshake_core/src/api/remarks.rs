//! Mounts `handshake_remarks_store`: remarks of persons and models on lines of files and notes.

use std::path::PathBuf;

use axum::{
    http::HeaderMap,
    response::{IntoResponse, Response},
    Router,
};
use handshake_document_surreal::DocumentQuery;
use handshake_remarks_store::{refusal, Binds, Host, On, Right};
use surrealdb::types::SurrealValue;

use super::authority::{self, AccountSessionAuthority};
use super::opened_folders::{person, reach, workspace_right};
use crate::storage::surreal::resource_authority::ResourceAction;
use crate::AppState;

#[derive(Clone)]
struct Mounted {
    state: AppState,
    computer: String,
}

pub fn routes(state: AppState) -> Router {
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    handshake_remarks_store::routes(Mounted { state, computer })
}

#[async_trait::async_trait]
impl Host for Mounted {
    type Caller = AccountSessionAuthority;

    async fn caller(
        &self,
        headers: &HeaderMap,
        workspace: &str,
        on: Option<&On>,
        right: Right,
    ) -> Result<AccountSessionAuthority, Response> {
        let refused = IntoResponse::into_response;
        let write = matches!(right, Right::Write | Right::Person { write: true });
        let (capability, action) =
            if write { ("fs.write", ResourceAction::Update) } else { ("fs.read", ResourceAction::Read) };
        let granted = workspace_right(&self.state, headers, workspace, action).await.map_err(refused)?;
        let person = person(&self.state, headers).await;
        if matches!(right, Right::Person { .. }) {
            person.map_err(refused)?;
        } else if let (Err(_), Some(on)) = (person, on.filter(|on| on.kind == "file")) {
            // The notes of a workspace go with the workspace; of its files a model sees what is in an opened folder.
            let reach = reach(&self.state, headers, workspace, &granted).await.map_err(refused)?;
            let path = PathBuf::from(&on.name);
            let holds = tokio::task::spawn_blocking(move || reach.holds(&path).is_some()).await;
            if on.computer != self.computer || !holds.unwrap_or(false) {
                return Err(authority::constant_denial().into_response());
            }
        }
        authority::authorize_account_session(&self.state, headers, capability, action).await.map_err(refused)
    }

    async fn rows<R: SurrealValue + Send + 'static>(
        &self,
        caller: &AccountSessionAuthority,
        statement: String,
        binds: Binds,
    ) -> Result<Vec<R>, Response> {
        let rows = DocumentQuery::rows(&self.state.surreal, statement, binds, 0, None);
        caller.run(&self.state, rows).await.map_err(|error| {
            let text = error.to_string();
            if let Some(refusal) = refusal(&text) {
                return refusal;
            }
            if text.contains("HSK-403-PROTECTED-RESOURCE") {
                return authority::constant_denial().into_response();
            }
            let cause = authority::storage_error_cause(&error);
            tracing::error!(target: "handshake_core::remarks", cause, "the remarks failed");
            authority::internal_error().into_response()
        })
    }
}
