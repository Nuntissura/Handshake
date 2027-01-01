//! Requests that carry the sign-in key. The key is added here, at the last moment, for the backend that issued it only.

use std::sync::Arc;

use handshake_app_state_session::context::{
    AuthenticatedContext, Credentials, CHANNEL_HEADER, ENDED, SESSION_HEADER,
};

use crate::http::shared_client;

/// Puts the sign-in of an account on a request.
pub trait Authorize {
    fn authorize(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Request, String>;

    /// The same, for a caller that sets more on the request. It goes through the client that follows no redirect.
    fn authorize_builder(&self, request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder, String> {
        Ok(reqwest::RequestBuilder::from_parts(shared_client(), self.authorize(request)?))
    }
}

impl Authorize for AuthenticatedContext {
    fn authorize(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Request, String> {
        with_keys(request, |origin| self.credentials_for(origin))
    }
}

/// The request that ends a session, also one that the app itself no longer uses.
pub fn authorize_logout(
    context: &AuthenticatedContext,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Request, String> {
    with_keys(request, |origin| context.logout_credentials_for(origin))
}

fn with_keys<'a>(
    request: reqwest::RequestBuilder,
    keys: impl FnOnce(&str) -> Result<Credentials<'a>, String>,
) -> Result<reqwest::Request, String> {
    let mut request = request.build().map_err(|_| "Invalid backend request")?;
    let keys = keys(&request.url().origin().ascii_serialization())?;
    let session = keys.session().parse().map_err(|_| "Invalid session credential")?;
    let channel = keys.channel().parse().map_err(|_| "Invalid channel credential")?;
    request.headers_mut().insert(SESSION_HEADER, session);
    request.headers_mut().insert(CHANNEL_HEADER, channel);
    Ok(request)
}

/// The address of a backend as the sign-in remembers it: scheme, host and port.
pub fn origin(backend: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(backend).map_err(|_| "Invalid backend URL")?;
    Ok(url.origin().ascii_serialization())
}

#[derive(Debug)]
pub enum AuthenticatedRequestError {
    Rejected(String),
    Transport(String),
}

/// A request that is sent for one account, and whose answer counts only while that account is still signed in.
pub struct AuthenticatedRequest {
    context: Option<Arc<AuthenticatedContext>>,
    request: reqwest::RequestBuilder,
}

impl AuthenticatedRequest {
    /// The client argument is not used: the request always goes through the client that follows no redirect.
    pub fn new(
        _client: reqwest::Client,
        context: Option<Arc<AuthenticatedContext>>,
        request: reqwest::RequestBuilder,
    ) -> Self {
        Self { context, request }
    }

    pub async fn json(self) -> Result<serde_json::Value, String> {
        let context = self.context.clone();
        let response = self.send().await?;
        if !response.status().is_success() {
            return Err(format!("Protected request denied ({})", response.status()));
        }
        let value = response.json().await.map_err(|_| "Invalid backend response".to_owned())?;
        if !context.is_some_and(|context| context.is_active()) {
            return Err(ENDED.into());
        }
        Ok(value)
    }

    pub async fn send(self) -> Result<reqwest::Response, String> {
        self.send_classified().await.map_err(|error| match error {
            AuthenticatedRequestError::Rejected(message) | AuthenticatedRequestError::Transport(message) => message,
        })
    }

    pub async fn send_classified(self) -> Result<reqwest::Response, AuthenticatedRequestError> {
        use AuthenticatedRequestError::{Rejected, Transport};
        let context = self.context.ok_or_else(|| Rejected("Account login required".to_owned()))?;
        let request = context.authorize(self.request).map_err(Rejected)?;
        let response =
            shared_client().execute(request).await.map_err(|error| Transport(send_error_detail(&error)))?;
        context.observe_status(response.status());
        if !context.is_active() {
            return Err(Rejected(ENDED.to_owned()));
        }
        Ok(response)
    }
}

/// Keeps the kind of failure and its causes, so that a timeout can be told from a refused connection.
pub fn send_error_detail(error: &reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_body() {
        "body"
    } else if error.is_request() {
        "request"
    } else {
        "other"
    };
    format!("{error} [kind={kind}; {error:?}]")
}
