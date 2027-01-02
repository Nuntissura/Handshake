//! What the calls about blocks of a workspace share: one JSON call for an account, and the form of a block.

pub mod links;

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_session::{context::ENDED, AuthenticatedContext};
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use reqwest::Method;
use serde_json::Value;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The workspace routes of the person's own backend, for one sign-in.
#[derive(Clone)]
pub struct LoomBackend {
    address: String,
    account: Option<Arc<AuthenticatedContext>>,
}

impl LoomBackend {
    pub fn new(address: impl Into<String>, account: Option<Arc<AuthenticatedContext>>) -> Self {
        Self { address: address.into(), account }
    }

    fn request(&self, method: Method, workspace: &str, route: &str) -> reqwest::RequestBuilder {
        shared_client().request(method, format!("{}/workspaces/{workspace}/loom/{route}", self.address))
    }

    async fn deliver(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
        self.deliver_within(REQUEST_TIMEOUT, request).await
    }

    async fn deliver_within(
        &self,
        limit: Duration,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, String> {
        AuthenticatedRequest::new(shared_client(), self.account.clone(), request.timeout(limit)).send().await
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account.as_ref().map(|account| account.account_id.as_str())
    }

    pub fn is_signed_in(&self) -> bool {
        self.account.as_ref().is_some_and(|account| account.is_active())
    }

    /// Any route of the same backend, with its own time limit.
    pub async fn open(
        &self,
        method: Method,
        path: &str,
        limit: Duration,
        fill: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, String> {
        let request = fill(shared_client().request(method, format!("{}/{path}", self.address)));
        self.deliver_within(limit, request).await
    }

    /// The same, with the whole answer. It also comes back when the backend refuses.
    pub async fn reach(
        &self,
        method: Method,
        path: &str,
        limit: Duration,
        fill: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
        let response = self.open(method, path, limit, fill).await?;
        let status = response.status();
        let body = response.bytes().await.map_err(|error| error.to_string())?;
        match self.is_signed_in() {
            true => Ok((status, body.to_vec())),
            false => Err(ENDED.to_owned()),
        }
    }

    async fn send(&self, verb: &Method, request: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
        let response = self.deliver(request).await?;
        match response.status().is_success() {
            true => Ok(response),
            false => Err(format!("{verb} non-success status {}", response.status())),
        }
    }

    async fn body(&self, response: reqwest::Response) -> Result<Value, String> {
        let body = response.json().await.map_err(|error| error.to_string())?;
        match self.is_signed_in() {
            true => Ok(body),
            false => Err(ENDED.to_owned()),
        }
    }

    pub async fn get(&self, workspace: &str, route: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let request = self.request(Method::GET, workspace, route).query(query);
        let response = self.send(&Method::GET, request).await?;
        self.body(response).await
    }

    /// The status and the text of the answer, also when the backend refuses.
    pub async fn call(
        &self,
        method: Method,
        workspace: &str,
        route: &str,
        body: &Value,
    ) -> Result<(reqwest::StatusCode, String), String> {
        let response = self.deliver(self.request(method, workspace, route).json(body)).await?;
        let status = response.status();
        response.text().await.map(|text| (status, text)).map_err(|error| error.to_string())
    }

    async fn sent(
        &self,
        method: Method,
        workspace: &str,
        route: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response, String> {
        let mut request = self.request(method.clone(), workspace, route);
        if let Some(body) = body {
            request = request.json(body);
        }
        self.send(&method, request).await
    }

    /// For a call whose answer says nothing more than that it is done.
    pub async fn change(&self, method: Method, workspace: &str, route: &str, body: Option<&Value>) -> Result<(), String> {
        self.sent(method, workspace, route, body).await.map(drop)
    }

    pub async fn send_json(
        &self,
        method: Method,
        workspace: &str,
        route: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let response = self.sent(method, workspace, route, body).await?;
        self.body(response).await
    }
}

/// One piece of a path. An id may hold any character.
pub fn part(id: &str) -> String {
    let mut text = String::with_capacity(id.len());
    for byte in id.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b':' => text.push(char::from(byte)),
            _ => text.push_str(&format!("%{byte:02X}")),
        }
    }
    text
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: String,
    /// The name of the file or the id when the block has no title.
    pub title: String,
    pub content_type: String,
}

pub fn rows<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>, String> {
    value.as_array().ok_or_else(|| format!("{what} must be an array"))
}

pub fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("{field} must be a non-empty string"))
}

/// `None` when the field is missing or blank.
pub fn filled<'a>(value: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim()).filter(|text| !text.is_empty())),
        Some(_) => Err(format!("{field} must be a string or null")),
    }
}

/// A damaged block makes the whole answer fail. Left out, it would look as if it did not exist.
pub fn block(value: &Value) -> Result<Block, String> {
    let id = text(value, "block_id")?;
    let title = filled(value, "title")?.or(filled(value, "original_filename")?).unwrap_or(id);
    Ok(Block { id: id.to_owned(), title: title.to_owned(), content_type: text(value, "content_type")?.to_owned() })
}
