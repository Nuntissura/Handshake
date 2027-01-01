use std::sync::Arc;

use handshake_app_state_session::AuthenticatedContext;
use handshake_backend_connection::{shared_client, AuthenticatedRequest, AuthenticatedRequestError};
use reqwest::{Method, Url};
use serde_json::Value;

/// The backend as one signed-in person reaches it.
#[derive(Clone)]
pub struct Backend {
    address: String,
    account: Arc<AuthenticatedContext>,
}

pub(crate) struct Failure {
    /// The backend answered; asking again gives the same answer.
    pub refused: bool,
    pub text: String,
}

impl Failure {
    fn refused(text: impl Into<String>) -> Self {
        Self { refused: true, text: text.into() }
    }
}

impl Backend {
    pub fn new(address: impl Into<String>, account: Arc<AuthenticatedContext>) -> Self {
        Self { address: address.into(), account }
    }

    /// An address made of these parts, each taken as it is.
    pub(crate) fn url(&self, parts: &[&str]) -> Result<Url, String> {
        let mut url = Url::parse(&self.address).map_err(|_| "the address of the backend is not valid")?;
        url.path_segments_mut().map_err(|()| "the address of the backend is not valid")?.pop_if_empty().extend(parts);
        Ok(url)
    }

    pub(crate) async fn send(&self, method: Method, url: Url, body: Option<Value>) -> Result<Option<Value>, Failure> {
        let mut request = shared_client().request(method, url);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let sent =
            AuthenticatedRequest::new(shared_client(), Some(self.account.clone()), request).send_classified().await;
        let response = sent.map_err(|error| match error {
            AuthenticatedRequestError::Rejected(text) => Failure::refused(text),
            AuthenticatedRequestError::Transport(_) => {
                Failure { refused: false, text: "the Handshake backend does not answer".to_owned() }
            }
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let body = response.json::<Value>().await;
        if status.is_success() {
            let unreadable =
                |_| Failure { refused: false, text: "the answer of the backend cannot be read".to_owned() };
            return body.map(Some).map_err(unreadable);
        }
        let body = body.unwrap_or(Value::Null);
        // Only the kind of the error: its details can hold what was typed.
        Err(match body["error"].as_str() {
            Some("start_folder_missing") => Failure::refused("the folder does not exist"),
            Some("too_many_terminals") => Failure::refused("too many terminals are open"),
            Some("unknown_terminal") => Failure::refused("the terminal was closed"),
            Some("input_too_large") => Failure::refused("the text is too long for one time"),
            Some("shell_not_allowed") => Failure::refused("this shell cannot be started"),
            Some("not_your_turn") => Failure::refused("the terminal has changed hands"),
            _ if matches!(status.as_u16(), 401 | 403) => Failure::refused("this account may not do this here"),
            _ if matches!(status.as_u16(), 404 | 405) => Failure::refused("this backend does not offer this yet"),
            _ => Failure { refused: false, text: format!("the terminal request failed ({status})") },
        })
    }
}
