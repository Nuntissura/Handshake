//! The earlier versions of files and the person's own spelling words, at the person's own backend, for one sign-in.

mod versions;
mod words;

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_session::{context::ENDED, AuthenticatedContext};
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use handshake_code_editor_file_history::Fault;
use serde_json::Value;

pub use versions::VersionStore;
pub use words::Words;

/// Long enough for the largest version on a slow disk. Only threads that may wait use it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Backend {
    address: String,
    account: Option<Arc<AuthenticatedContext>>,
}

impl Backend {
    async fn get(&self, path: &str) -> Result<Vec<u8>, Fault> {
        self.send(shared_client().get(format!("{}/account/{path}", self.address))).await
    }

    async fn post(&self, path: &str, body: Value) -> Result<Vec<u8>, Fault> {
        self.send(shared_client().post(format!("{}/account/{path}", self.address)).json(&body)).await
    }

    /// The body of a good answer, if the account is still signed in when it is complete.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Vec<u8>, Fault> {
        let request = request.timeout(REQUEST_TIMEOUT);
        let answer = AuthenticatedRequest::new(shared_client(), self.account.clone(), request).send().await;
        let answer = answer.map_err(Fault::NotReached)?;
        let status = answer.status();
        let body = answer.bytes().await.map_err(|error| Fault::NotReached(error.to_string()))?;
        if !self.account.as_ref().is_some_and(|account| account.is_active()) {
            return Err(Fault::NotReached(ENDED.to_owned()));
        }
        if status.is_success() {
            return Ok(body.into());
        }
        let why = serde_json::from_slice::<Value>(&body).ok().and_then(|body| Some(body["reason"].as_str()?.to_owned()));
        let why = why.unwrap_or_else(|| match status.as_u16() {
            404 => "This version is not in the history any more.".to_owned(),
            _ => format!("The backend answered with {status}."),
        });
        // Without these three the request itself was wrong, and stays wrong.
        let is_final = status.is_client_error() && !matches!(status.as_u16(), 401 | 403 | 429);
        Err(if is_final { Fault::Refused(why) } else { Fault::NotReached(why) })
    }
}

fn read<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Fault> {
    serde_json::from_slice(body).map_err(|error| Fault::NotReached(format!("The backend answered something else: {error}")))
}
