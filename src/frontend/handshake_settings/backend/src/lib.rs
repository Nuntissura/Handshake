//! Carries out the requests of `handshake_settings_saving` at the person's own backend, for one sign-in.
//!
//! `GET /account/settings` answers `{"document", "revision"}`; `PUT` takes the same with the revision that was read, and
//! refuses with 409 when another device saved in between. Models hand in proposals at `/account/settings/proposals`;
//! the person uses or declines them.

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_session::{context::ENDED, AuthenticatedContext};
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use handshake_settings_saving::{Answer, Failure, Request};
use handshake_settings_values::Proposal;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

/// A slow backend must show as a failure, not hold the settings up.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// Make a new one after every sign-in.
#[derive(Clone)]
pub struct SettingsBackend {
    url: String,
    account: Arc<AuthenticatedContext>,
}

impl SettingsBackend {
    pub fn new(address: &str, account: Arc<AuthenticatedContext>) -> Self {
        Self { url: format!("{address}/account/settings"), account }
    }

    pub async fn run(&self, request: Request) -> Answer {
        match request {
            Request::Load { session } => {
                let result = self.send(Method::GET, "", None).await.and_then(|mut body| {
                    let revision = revision(&body)?;
                    Ok((body["document"].take(), revision))
                });
                Answer::Loaded { session, result }
            }
            Request::Save { session, document, revision: read } => {
                let body = json!({ "document": document, "revision": read });
                let result = self.send(Method::PUT, "", Some(body)).await.and_then(|body| revision(&body));
                Answer::Saved { session, result }
            }
        }
    }

    /// What models want changed, oldest first.
    pub async fn proposals(&self) -> Result<Vec<Proposal>, Failure> {
        let mut body = self.send(Method::GET, "/proposals", None).await?;
        serde_json::from_value(body["proposals"].take()).map_err(|error| Failure::Unavailable(error.to_string()))
    }

    /// After the person declined it, or accepted it and the change is saved.
    pub async fn take_away(&self, proposal: &Proposal) -> Result<(), Failure> {
        self.send(Method::DELETE, &format!("/proposals/{}", proposal.id), None).await.map(drop)
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, Failure> {
        let mut request = shared_client().request(method, format!("{}{path}", self.url)).timeout(LONGEST_WAIT);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let request = AuthenticatedRequest::new(shared_client(), Some(self.account.clone()), request);
        let response = request.send().await.map_err(Failure::Unavailable)?;
        match response.status() {
            StatusCode::CONFLICT => return Err(Failure::Changed),
            StatusCode::PAYLOAD_TOO_LARGE => return Err(Failure::Refused("Your settings are too large to save.".to_owned())),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(Failure::Refused("This sign-in may not read or change these settings.".to_owned()));
            }
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND => {
                return Err(Failure::Refused(format!("The backend refused the settings ({}).", response.status())));
            }
            status if !status.is_success() => {
                return Err(Failure::Unavailable(format!("The backend cannot keep the settings now ({status}).")));
            }
            _ => {}
        }
        let body = match response.status() {
            StatusCode::NO_CONTENT => Value::Null,
            _ => response.json().await.map_err(|error| Failure::Unavailable(error.to_string()))?,
        };
        // The body came in parts; the person can have signed out in the meantime.
        if self.account.is_active() { Ok(body) } else { Err(Failure::Refused(ENDED.to_owned())) }
    }
}

fn revision(body: &Value) -> Result<u64, Failure> {
    body["revision"].as_u64().ok_or_else(|| Failure::Unavailable("The backend answered without a revision.".to_owned()))
}
