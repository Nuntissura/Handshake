//! Carries out the requests of `handshake_app_state_layout` at the person's own backend, for one sign-in.

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_layout::{Answer, Request, SaveError};
use handshake_app_state_session::{context::ENDED, AuthenticatedContext};
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use serde_json::{json, Value};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Names the form of the layout that this app reads.
const SCHEMA_HEADER: &str = "x-hsk-layout-schema";

#[derive(Clone)]
pub struct LayoutBackend {
    address: String,
    schema: &'static str,
    account: Option<Arc<AuthenticatedContext>>,
}

impl LayoutBackend {
    pub fn new(address: impl Into<String>, schema: &'static str, account: Option<Arc<AuthenticatedContext>>) -> Self {
        Self { address: address.into(), schema, account }
    }

    pub async fn run(&self, request: Request) -> Answer {
        match request {
            Request::Load { workspace, generation } => Answer::Loaded { generation, result: self.load(&workspace).await },
            Request::Save { workspace, layout } => {
                Answer::Saved { result: self.save(&workspace, &layout).await, workspace, layout }
            }
        }
    }

    fn url(&self, workspace: &str) -> String {
        format!("{}/workspaces/{workspace}/workbench/layout", self.address)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
        let request = request.timeout(REQUEST_TIMEOUT);
        AuthenticatedRequest::new(shared_client(), self.account.clone(), request).send().await
    }

    async fn load(&self, workspace: &str) -> Result<Option<Value>, String> {
        let request = shared_client().get(self.url(workspace)).header(SCHEMA_HEADER, self.schema);
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(format!("GET layout non-success status {}", response.status()));
        }
        let mut body: Value = response.json().await.map_err(|error| error.to_string())?;
        if !self.account.as_ref().is_some_and(|account| account.is_active()) {
            return Err(ENDED.to_owned());
        }
        // Only an explicit null means that nothing is stored.
        let layout = body.get_mut("layout_state").ok_or("GET layout response has no layout_state")?.take();
        Ok(Some(layout).filter(|layout| !layout.is_null()))
    }

    async fn save(&self, workspace: &str, layout: &Value) -> Result<(), SaveError> {
        let request = shared_client().put(self.url(workspace)).json(&json!({ "layout_state": layout }));
        let status = self.send(request).await.map_err(SaveError::Unreached)?.status();
        let message = format!("PUT layout non-success status {status}");
        match status.as_u16() {
            200..=299 => Ok(()),
            400 | 401 | 403 | 404 | 413 | 422 => Err(SaveError::Refused(message)),
            _ => Err(SaveError::Unreached(message)),
        }
    }
}
