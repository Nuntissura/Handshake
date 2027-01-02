//! The settings of a person, kept with the account.
//!
//! - `GET /account/settings` answers `{"document", "revision"}`; the document is `{}` until something is saved.
//! - `PUT` replaces it; `revision` is the one that was read, otherwise the answer is 409.
//! - `POST /account/settings/proposals` hands in `{"change": {"key", "language", "value"}, "reason"}`. It changes nothing.
//! - `GET /account/settings/proposals` answers `{"proposals"}`: all of them to a person, to a model only its own.
//! - `DELETE /account/settings/proposals/:id` takes one away, after the person used or declined it.
//!
//! Only the login of a person reads, changes and takes away: the settings name programs that the app starts, and can
//! hold private text. The form of the document is that of `handshake_settings_values`.

use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::authority;
use super::opened_folders::person;
use crate::kernel::KernelActor;
use crate::preferences::{
    account_settings_entry, account_settings_scope, settings_proposals_entry, PreferenceRecord, PreferenceSource,
    SETTINGS_DOCUMENT_MAX,
};
use crate::storage::surreal::local_accounts::LocalSessionContext;
use crate::storage::surreal::resource_authority::ResourceAction;
use crate::storage::StorageError;
use crate::AppState;

const PROPOSALS_OF_ONE: usize = 16;
const PROPOSAL_MAX: usize = 16 * 1024;
/// How often a list that changed in between is read again.
const TRIES: usize = 5;

type Refusal = (StatusCode, Json<Value>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    document: Value,
    revision: i64,
}

impl From<PreferenceRecord> for Settings {
    fn from(record: PreferenceRecord) -> Self {
        Self { document: record.value, revision: record.revision }
    }
}

/// One setting. Without a value it goes back to its start value.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    key: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    value: Option<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wish {
    change: Change,
    reason: String,
}

#[derive(Serialize, Deserialize)]
struct Proposal {
    id: Uuid,
    /// Who handed it in, from the login.
    by: String,
    principal_id: String,
    at: DateTime<Utc>,
    change: Change,
    reason: String,
}

#[derive(Serialize, Deserialize)]
struct Proposals {
    #[serde(default)]
    proposals: Vec<Proposal>,
}

pub fn routes(state: AppState) -> Router {
    let settings = get(read).put(replace).layer(DefaultBodyLimit::max(SETTINGS_DOCUMENT_MAX + 1024));
    let all_proposals = get(proposals).post(propose).layer(DefaultBodyLimit::max(PROPOSAL_MAX));
    Router::new()
        .route("/account/settings", settings)
        .route("/account/settings/proposals", all_proposals)
        .route("/account/settings/proposals/:id", delete(settle))
        .with_state(state)
}

fn refusal(error: StorageError) -> Refusal {
    match error {
        StorageError::Guard(_) => authority::constant_denial(),
        StorageError::Conflict(_) | StorageError::ConflictDetails { .. } => {
            (StatusCode::CONFLICT, Json(json!({"error": "settings_changed"})))
        }
        error => {
            let cause = authority::storage_error_cause(&error);
            tracing::error!(target: "handshake_core::account_settings", cause, "account settings failed");
            authority::internal_error()
        }
    }
}

fn invalid(reason: &str) -> Refusal {
    (StatusCode::BAD_REQUEST, Json(json!({"error": "settings_invalid", "reason": reason})))
}

async fn read(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Settings>, Refusal> {
    let person = person(&state, &headers).await?;
    let account = authority::authorize_account_session(&state, &headers, "fs.read", ResourceAction::Read).await?;
    let (scope, entry) = (account_settings_scope(&person.identity.account_id), account_settings_entry());
    let record = account.run(&state, state.surreal.preference_get(&scope, &entry)).await.map_err(refusal)?;
    Ok(Json(record.into()))
}

async fn replace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(wanted): Json<Settings>,
) -> Result<Json<Settings>, Refusal> {
    let person = person(&state, &headers).await?;
    let entry = account_settings_entry();
    entry.validate(&wanted.document).map_err(|error| invalid(&error.message))?;
    let account = authority::authorize_account_session(&state, &headers, "fs.write", ResourceAction::Update).await?;
    let scope = account_settings_scope(&person.identity.account_id);
    let (record, _) = account
        .run(&state, state.surreal.preference_set_expected(
            &scope, &entry, wanted.document, PreferenceSource::Operator, &person.actor_id, Some(wanted.revision),
        ))
        .await
        .map_err(refusal)?;
    Ok(Json(record.into()))
}

/// The login of any caller that holds the right. The list of proposals is kept by the backend itself, so this and the
/// account id of the login are its boundary.
async fn caller(state: &AppState, headers: &HeaderMap, action: ResourceAction) -> Result<LocalSessionContext, Refusal> {
    let caller = authority::authenticated_session(state, headers).await?;
    let capability = if action == ResourceAction::Read { "fs.read" } else { "fs.write" };
    match authority::session_holds_capability(&caller, capability) {
        true => Ok(caller),
        false => Err(authority::constant_denial()),
    }
}

async fn stored(state: &AppState, account_id: &str) -> Result<(Vec<Proposal>, i64), Refusal> {
    let (scope, entry) = (account_settings_scope(account_id), settings_proposals_entry());
    let record = state.surreal.preference_get(&scope, &entry).await.map_err(refusal)?;
    let list: Proposals = serde_json::from_value(record.value).map_err(|error| {
        tracing::error!(target: "handshake_core::account_settings", %error, "stored proposals cannot be read");
        authority::internal_error()
    })?;
    Ok((list.proposals, record.revision))
}

/// Changes the list as it is now.
async fn change_list(
    state: &AppState,
    account_id: &str,
    asked_by: KernelActor,
    change: impl Fn(&mut Vec<Proposal>) -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    let scope = account_settings_scope(account_id);
    for _ in 0..TRIES {
        let (mut proposals, revision) = stored(state, account_id).await?;
        change(&mut proposals)?;
        let list = json!(Proposals { proposals });
        match state.surreal.settings_proposals_set(&scope, list, asked_by.clone(), revision).await {
            Err(StorageError::Conflict(_)) => {}
            saved => return saved.map_err(refusal),
        }
    }
    Err(refusal(StorageError::Conflict("settings proposals")))
}

async fn proposals(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Proposals>, Refusal> {
    let caller = caller(&state, &headers, ResourceAction::Read).await?;
    let all = match person(&state, &headers).await {
        Ok(_) => true,
        Err((StatusCode::FORBIDDEN, _)) => false,
        Err(fault) => return Err(fault),
    };
    let (mut proposals, _) = stored(&state, &caller.identity.account_id).await?;
    proposals.retain(|proposal| all || proposal.principal_id == caller.identity.principal_id);
    Ok(Json(Proposals { proposals }))
}

async fn propose(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(wish): Json<Wish>,
) -> Result<(StatusCode, Json<Value>), Refusal> {
    let caller = caller(&state, &headers, ResourceAction::Update).await?;
    if wish.change.key.trim().is_empty() || wish.reason.trim().is_empty() {
        return Err(invalid("A proposal names a setting and gives a reason."));
    }
    let asked_by = match caller.actor_kind.as_str() {
        "operator" => KernelActor::Operator(caller.actor_id.clone()),
        "system" => KernelActor::System(caller.actor_id.clone()),
        _ => KernelActor::ModelAdapter(caller.actor_id.clone()),
    };
    let (id, at) = (Uuid::now_v7(), Utc::now());
    let principal_id = &caller.identity.principal_id;
    change_list(&state, &caller.identity.account_id, asked_by, |list| {
        if list.iter().filter(|proposal| proposal.principal_id == *principal_id).count() >= PROPOSALS_OF_ONE {
            return Err((StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "too_many_proposals"}))));
        }
        let Wish { change, reason } = wish.clone();
        list.push(Proposal { id, by: caller.actor_id.clone(), principal_id: principal_id.clone(), at, change, reason });
        Ok(())
    })
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id }))))
}

async fn settle(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, Refusal> {
    person(&state, &headers).await?;
    let caller = caller(&state, &headers, ResourceAction::Update).await?;
    let asked_by = KernelActor::Operator(caller.actor_id);
    change_list(&state, &caller.identity.account_id, asked_by, |list| {
        list.retain(|proposal| proposal.id != id);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
