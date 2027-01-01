//! Carries out the requests of `handshake_app_state_settings` at the person's own backend, for one sign-in.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use handshake_app_state_session::{context::ENDED, AuthenticatedContext};
use handshake_app_state_settings::model::WorkspaceSettingsState;
use handshake_app_state_settings::preferences::{
    PreferenceError, PreferenceProjectionRow, PreferenceRecord, PreferenceValidationError, PreferenceWriteKind,
};
use handshake_app_state_settings::{Answer, NotStored, Request, SaveError, Waiting};
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use serde_json::{json, Value};

/// A slow backend must show as a failure, not hold the settings up.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Who made the change, for the receipt of the backend.
const ACTOR_HEADER: &str = "x-hsk-actor-id";
const ACTOR: &str = "operator";

#[derive(Clone)]
pub struct SettingsBackend {
    address: String,
    account: Option<Arc<AuthenticatedContext>>,
    /// Per workspace: the document as it was read. A save names it, so that it never goes over a change of another.
    revisions: Arc<Mutex<BTreeMap<String, Revision>>>,
}

struct Revision {
    generation: i64,
    /// A save without an answer. Repeating it has the same key, so the backend does it once.
    pending: Option<Save>,
}

#[derive(Clone)]
struct Save {
    document: Value,
    expected_generation: i64,
    key: String,
}

impl SettingsBackend {
    pub fn new(address: impl Into<String>, account: Option<Arc<AuthenticatedContext>>) -> Self {
        Self { address: address.into(), account, revisions: Arc::default() }
    }

    pub async fn run(&self, request: Request) -> Answer {
        match request {
            Request::Load { workspace, generation } => {
                Answer::Loaded { result: self.load(&workspace).await, workspace, generation }
            }
            Request::Save { workspace, settings } => {
                Answer::Saved { result: self.save(&workspace, &settings).await, workspace, settings }
            }
            Request::Preference(write) => match write.kind {
                PreferenceWriteKind::Hydrate => Answer::PreferencesRead {
                    result: self.preferences(&write.workspace_id).await,
                    workspace: write.workspace_id,
                },
                kind => {
                    let (id, result) = self.write(&write.workspace_id, kind).await;
                    Answer::PreferenceWritten { id, result }
                }
            },
        }
    }

    /// Store what waits, one after the other, and say what was not taken.
    pub async fn store(&self, waiting: Waiting) -> NotStored {
        let mut not_stored = NotStored::default();
        let mut stored = true;
        for settings in &waiting.documents {
            stored = self.save(&waiting.workspace, settings).await.is_ok();
        }
        if !stored {
            not_stored.workspaces.push(waiting.workspace);
        }
        for write in waiting.preferences {
            let (_, result) = self.write(&write.workspace_id, write.kind.clone()).await;
            if result.is_err() {
                not_stored.preferences.push(write);
            }
        }
        not_stored
    }

    fn url(&self, workspace: &str, path: &str) -> String {
        format!("{}/workspaces/{}/{path}", self.address, encoded(workspace))
    }

    fn revisions(&self) -> MutexGuard<'_, BTreeMap<String, Revision>> {
        self.revisions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
        let request = request.timeout(REQUEST_TIMEOUT);
        AuthenticatedRequest::new(shared_client(), self.account.clone(), request).send().await
    }

    /// The body, if the account is still signed in when it is complete.
    async fn body(&self, response: reqwest::Response) -> Result<Value, String> {
        let body = response.json().await.map_err(|error| error.to_string())?;
        if self.account.as_ref().is_some_and(|account| account.is_active()) {
            Ok(body)
        } else {
            Err(ENDED.to_owned())
        }
    }

    async fn load(&self, workspace: &str) -> Result<Option<Value>, String> {
        let response = self.send(shared_client().get(self.url(workspace, "settings"))).await?;
        if !response.status().is_success() {
            return Err(format!("GET settings non-success status {}", response.status()));
        }
        let mut body = self.body(response).await?;
        let generation = body["generation"].as_i64().filter(|generation| *generation >= 0)
            .ok_or("Settings response has no durable generation")?;
        if body["workspace_id"] != workspace {
            return Err("Settings response workspace mismatch".to_owned());
        }
        self.revisions().insert(workspace.to_owned(), Revision { generation, pending: None });
        Ok(Some(body["settings_state"].take()).filter(|document| !document.is_null()))
    }

    async fn save(&self, workspace: &str, settings: &WorkspaceSettingsState) -> Result<(), SaveError> {
        let save = self.start_save(workspace, settings.to_settings_state())?;
        let request = shared_client().put(self.url(workspace, "settings")).json(&json!({
            "settings_state": save.document,
            "expected_generation": save.expected_generation,
            "idempotency_key": save.key,
        }));
        let response = self.send(request).await.map_err(SaveError::Unreached)?;
        match response.status().as_u16() {
            409 => {
                self.revisions().remove(workspace);
                let why = "Settings changed remotely; reload and merge before saving";
                return Err(SaveError::ReloadRequired(why.to_owned()));
            }
            400 => {
                if let Some(revision) = self.revisions().get_mut(workspace) {
                    revision.pending = None;
                }
                return Err(SaveError::Rejected("Settings save was rejected as invalid".to_owned()));
            }
            200..=299 => {}
            _ => return Err(SaveError::Unreached(format!("PUT settings non-success status {}", response.status()))),
        }
        let body = self.body(response).await.map_err(SaveError::Unreached)?;
        let generation = body["generation"].as_i64().filter(|generation| {
            *generation > save.expected_generation
                && body["workspace_id"] == workspace
                && body["settings_state"] == save.document
                && body["event_ledger_event_id"].as_str().is_some_and(|id| !id.is_empty())
        });
        let mut revisions = self.revisions();
        let Some(generation) = generation else {
            revisions.remove(workspace);
            let why = "Settings save readback changed; reload before retrying";
            return Err(SaveError::ReloadRequired(why.to_owned()));
        };
        if let Some(revision) = revisions.get_mut(workspace) {
            if revision.pending.as_ref().is_some_and(|pending| pending.key == save.key) {
                *revision = Revision { generation, pending: None };
            }
        }
        Ok(())
    }

    fn start_save(&self, workspace: &str, document: Value) -> Result<Save, SaveError> {
        let reload = |why: &str| SaveError::ReloadRequired(why.to_owned());
        let mut revisions = self.revisions();
        let revision = revisions.get_mut(workspace).ok_or_else(|| reload("Load the current settings before saving"))?;
        match &revision.pending {
            Some(pending) if pending.document == document => Ok(pending.clone()),
            Some(_) => Err(reload("Resolve the previous settings save before saving newer edits")),
            None => {
                let save = Save {
                    document,
                    expected_generation: revision.generation,
                    key: uuid::Uuid::new_v4().to_string(),
                };
                revision.pending = Some(save.clone());
                Ok(save)
            }
        }
    }

    async fn preferences(&self, workspace: &str) -> Result<Vec<PreferenceProjectionRow>, PreferenceError> {
        let request = shared_client().get(self.url(workspace, "preferences"));
        let response = self.send(request).await.map_err(PreferenceError::Unavailable)?;
        if !response.status().is_success() {
            let why = format!("GET preferences non-success status {}", response.status());
            return Err(PreferenceError::Unavailable(why));
        }
        let mut body = self.body(response).await.map_err(PreferenceError::Unavailable)?;
        read(body["preferences"].take())
    }

    /// The id of the preference, and the record as it is now.
    async fn write(
        &self,
        workspace: &str,
        kind: PreferenceWriteKind,
    ) -> (String, Result<PreferenceRecord, PreferenceError>) {
        let client = shared_client();
        let (id, request) = match kind {
            PreferenceWriteKind::Set { preference_id, value } => {
                let url = self.url(workspace, &format!("preferences/{}", encoded(&preference_id)));
                (preference_id, client.put(url).json(&json!({ "value": value })))
            }
            PreferenceWriteKind::Reset { preference_id } => {
                let url = self.url(workspace, &format!("preferences/{}/reset", encoded(&preference_id)));
                (preference_id, client.post(url).json(&json!({})))
            }
            PreferenceWriteKind::Hydrate => {
                let why = "Reading the preferences writes nothing".to_owned();
                return (String::new(), Err(PreferenceError::Unavailable(why)));
            }
        };
        let result = match self.send(request.header(ACTOR_HEADER, ACTOR)).await {
            Ok(response) => self.record(response).await,
            Err(error) => Err(PreferenceError::Unavailable(error)),
        };
        (id, result)
    }

    async fn record(&self, response: reqwest::Response) -> Result<PreferenceRecord, PreferenceError> {
        let status = response.status();
        if status.is_success() {
            let mut body = self.body(response).await.map_err(PreferenceError::Unavailable)?;
            return read(body["record"].take());
        }
        let mut body: Value = response.json().await.unwrap_or_default();
        if status.as_u16() == 400 {
            if let Ok(error) = read::<PreferenceValidationError>(body["validation"].take()) {
                return Err(PreferenceError::Validation(error));
            }
        }
        if status.as_u16() == 404 {
            let why = body["message"].as_str().unwrap_or("preference not found");
            return Err(PreferenceError::UnknownPreference(why.to_owned()));
        }
        Err(PreferenceError::Unavailable(format!("PUT/reset non-success status {status}: {body}")))
    }
}

fn read<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, PreferenceError> {
    serde_json::from_value(value).map_err(|error| PreferenceError::Unavailable(error.to_string()))
}

/// A part of a path. A space or slash in it cannot change the address.
fn encoded(part: &str) -> String {
    part.bytes().fold(String::new(), |mut encoded, byte| {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
        encoded
    })
}
