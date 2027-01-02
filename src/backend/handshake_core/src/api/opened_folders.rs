//! The folders on disk that a person opened in a workspace, and which of them the person trusts.
//!
//! - `GET /workspaces/:workspace_id/opened-folders` answers `{"folders": [{"path", "trusted"}], "revision"}`.
//! - `PUT` replaces the list; `revision` is the one that was read. Only the login of a person can do this.
//!
//! Every route that gets a path from outside asks [`reach`] whether it lies in one of these folders. The list belongs
//! to the account; its models see it too, and cannot widen it.

use std::path::{Component, Path, PathBuf};

use axum::{
    extract::{Path as RoutePath, State},
    http::{HeaderMap, StatusCode},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::authority::{self, AuthorizedResourceContext};
use crate::preferences::{opened_folders_entry, opened_folders_scope, PreferenceSource, OPENED_FOLDERS_MAX};
use crate::storage::surreal::local_accounts::LocalSessionContext;
use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
use crate::storage::StorageError;
use crate::AppState;

type Refusal = (StatusCode, Json<Value>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Folder {
    path: PathBuf,
    /// Git and other programs may run what this folder names: hooks, filters, build scripts.
    trusted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Opened {
    folders: Vec<Folder>,
    revision: i64,
}

pub fn routes(state: AppState) -> Router {
    Router::new().route("/workspaces/:workspace_id/opened-folders", get(read).put(replace)).with_state(state)
}

/// The login of a person. Every other caller gets the constant denial, whatever its headers say.
pub(crate) async fn person(state: &AppState, headers: &HeaderMap) -> Result<LocalSessionContext, Refusal> {
    let context = authority::authenticated_session(state, headers).await?;
    if context.principal_kind != "human_account" || context.actor_kind != "operator" {
        return Err(authority::constant_denial());
    }
    Ok(context)
}

/// The right of the caller to the workspace: `fs.read` to look, `fs.write` to change.
pub(crate) async fn workspace_right(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: &str,
    action: ResourceAction,
) -> Result<AuthorizedResourceContext, Refusal> {
    let capability = if action == ResourceAction::Read { "fs.read" } else { "fs.write" };
    authority::authorize_request_or_fault(
        "opened_folders", state, headers, capability, ResourceKind::Workspace, workspace_id, action,
    )
    .await
}

/// The folders that the caller may use. Call it after [`workspace_right`].
pub(crate) async fn reach(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: &str,
    right: &AuthorizedResourceContext,
) -> Result<Reach, Refusal> {
    Ok(Reach(stored(state, headers, workspace_id, right).await?.folders))
}

async fn stored(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: &str,
    right: &AuthorizedResourceContext,
) -> Result<Opened, Refusal> {
    let account = authority::authorize_account_session(state, headers, "fs.read", ResourceAction::Read).await?;
    let (scope, entry) = (opened_folders_scope(workspace_id, &right.account_id), opened_folders_entry());
    let record = account.run(state, state.surreal.preference_get(&scope, &entry)).await.map_err(refusal)?;
    opened(record)
}

fn opened(record: crate::preferences::PreferenceRecord) -> Result<Opened, Refusal> {
    let folders = serde_json::from_value(record.value["folders"].clone()).map_err(|error| {
        tracing::error!(target: "handshake_core::opened_folders", %error, "stored folders cannot be read");
        authority::internal_error()
    })?;
    Ok(Opened { folders, revision: record.revision })
}

fn refusal(error: StorageError) -> Refusal {
    match error {
        StorageError::Guard(_) => authority::constant_denial(),
        StorageError::Conflict(_) | StorageError::ConflictDetails { .. } => {
            (StatusCode::CONFLICT, Json(json!({"error": "folders_changed"})))
        }
        error => {
            let cause = authority::storage_error_cause(&error);
            tracing::error!(target: "handshake_core::opened_folders", cause, "opened folders failed");
            authority::internal_error()
        }
    }
}

async fn read(
    State(state): State<AppState>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
) -> Result<Json<Opened>, Refusal> {
    let right = workspace_right(&state, &headers, &workspace_id, ResourceAction::Read).await?;
    stored(&state, &headers, &workspace_id, &right).await.map(Json)
}

async fn replace(
    State(state): State<AppState>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(wanted): Json<Opened>,
) -> Result<Json<Opened>, Refusal> {
    let person = person(&state, &headers).await?;
    let right = workspace_right(&state, &headers, &workspace_id, ResourceAction::Update).await?;
    let invalid = |reason: String| (StatusCode::BAD_REQUEST, Json(json!({"error": "folder_invalid", "reason": reason})));
    if wanted.folders.len() > OPENED_FOLDERS_MAX {
        return Err(invalid(format!("At most {OPENED_FOLDERS_MAX} folders.")));
    }
    let folders = tokio::task::spawn_blocking(move || {
        let mut folders: Vec<Folder> = Vec::new();
        for folder in wanted.folders {
            let path = folder.path.is_absolute().then(|| folder.path.canonicalize().ok()).flatten();
            let path = path.filter(|path| path.is_dir()).map(|path| plain(&path));
            let path = path.ok_or_else(|| format!("{} is not a folder.", folder.path.display()))?;
            match folders.iter_mut().find(|known| known.path == path) {
                Some(known) => known.trusted &= folder.trusted,
                None => folders.push(Folder { path, trusted: folder.trusted }),
            }
        }
        Ok(folders)
    })
    .await
    .map_err(|_| authority::internal_error())?
    .map_err(invalid)?;
    let account = authority::authorize_account_session(&state, &headers, "fs.write", ResourceAction::Update).await?;
    let (scope, entry) = (opened_folders_scope(&workspace_id, &right.account_id), opened_folders_entry());
    let (record, _) = account
        .run(&state, state.surreal.preference_set_expected(
            &scope, &entry, json!({ "folders": folders }), PreferenceSource::Operator, &person.actor_id, Some(wanted.revision),
        ))
        .await
        .map_err(refusal)?;
    opened(record).map(Json)
}

/// The folders of one workspace. Its questions read the disk, so ask them on a blocking thread.
#[derive(Clone)]
pub(crate) struct Reach(Vec<Folder>);

impl Reach {
    pub(crate) fn folders(&self) -> impl Iterator<Item = &Path> {
        self.0.iter().map(|folder| folder.path.as_path())
    }

    /// Whether the existing `path` lies in an opened folder after every link on the way is followed. The answer says
    /// whether the person trusts it; of two folders around it the inner one decides.
    pub(crate) fn holds(&self, path: &Path) -> Option<bool> {
        let path = path.is_absolute().then(|| path.canonicalize().ok()).flatten()?;
        let around = self.0.iter().filter(|folder| {
            // A folder that was replaced by a link since it was opened is not the one that the person chose.
            folder.path.canonicalize().is_ok_and(|now| plain(&now) == folder.path && path.starts_with(&now))
        });
        around.max_by_key(|folder| folder.path.components().count()).map(|folder| folder.trusted)
    }

    /// The same for a `path` that is still to be made.
    pub(crate) fn can_make(&self, path: &Path) -> bool {
        if path.components().any(|part| matches!(part, Component::ParentDir | Component::CurDir)) {
            return false;
        }
        path.ancestors().find(|above| above.symlink_metadata().is_ok()).is_some_and(|above| self.holds(above).is_some())
    }
}

/// Windows writes a resolved path as `\\?\D:\folder`, which people and some programs do not understand.
pub(crate) fn plain(path: &Path) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(text) if text.as_bytes().get(1) == Some(&b':') => PathBuf::from(text),
        _ => path.to_path_buf(),
    }
}
