//! The account calls to the backend: it carries out the requests of the sign-in and opens workspaces.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use handshake_app_state_session::context::{valid_token, AuthenticatedContext, CHANNEL_HEADER};
use handshake_app_state_session::lifetime::{self, ChangeError, Confirmed, SignInLifetime};
use handshake_app_state_session::sign_in::{Answer, Job, Request};
use handshake_backend_connection::authorized::authorize_logout;
use handshake_backend_connection::{origin, send_error_detail, shared_client, AuthenticatedRequest, Authorize};

pub use handshake_account_activation::WorkspaceActivationAcknowledgement;

/// The first requests after a cold start of the backend take longer than an ordinary one.
pub const SIGN_IN_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Why a sign-in request got no answer: a backend that is only slow is not called unavailable.
pub fn sign_in_send_error(error: reqwest::Error) -> &'static str {
    if error.is_timeout() && !error.is_connect() {
        "The backend is running but did not answer in time. Try again in a moment."
    } else {
        "Backend unavailable"
    }
}

async fn on_channel(request: reqwest::RequestBuilder, channel: &str) -> Result<Value, String> {
    if !valid_token(channel) {
        return Err("Native channel unavailable".into());
    }
    let request = request.header(CHANNEL_HEADER, channel).timeout(SIGN_IN_REQUEST_TIMEOUT);
    checked_json(request.send().await.map_err(sign_in_send_error)?).await
}

async fn checked_json(response: reqwest::Response) -> Result<Value, String> {
    if !response.status().is_success() {
        return Err("Account authentication denied".into());
    }
    response.json().await.map_err(|_| "Invalid authentication response".into())
}

async fn setup_required(backend: &str, channel: &str) -> Result<bool, String> {
    let value = on_channel(shared_client().get(format!("{backend}/authority/setup")), channel).await?;
    value.get("setup_required").and_then(Value::as_bool).ok_or_else(|| "Invalid setup response".into())
}

async fn setup_owner(backend: &str, channel: &str, account_name: &str, password: &str) -> Result<(), String> {
    let body = json!({"account_name": account_name, "password": password});
    on_channel(shared_client().post(format!("{backend}/authority/setup")).json(&body), channel).await.map(|_| ())
}

async fn login(
    backend: &str,
    channel: String,
    account_name: &str,
    password: &str,
) -> Result<AuthenticatedContext, String> {
    let client = shared_client();
    let body = json!({"account_name": account_name, "password": password});
    let credential = on_channel(client.post(format!("{backend}/authority/login")).json(&body), &channel).await?;
    let body = json!({
        "account_id": credential.get("account_id"),
        "principal_id": credential.get("principal_id"),
        "access_space_id": credential.get("access_space_id"),
        "authentication_token": credential.get("token"),
    });
    let session = on_channel(client.post(format!("{backend}/authority/session")).json(&body), &channel).await?;
    lifetime::exchange(session, origin(backend)?, channel)
}

/// The app stops using the session before the server is asked, so it ends here even when the server is gone.
async fn logout(backend: &str, context: &AuthenticatedContext) -> Result<(), String> {
    let client = shared_client();
    let request = authorize_logout(context, client.post(format!("{backend}/authority/logout")));
    context.invalidate();
    let response = client.execute(request?).await.map_err(|_| "Backend unavailable")?;
    checked_json(response).await.map(|_| ())
}

/// The logout when the app closes. `false`: the server did not confirm it in time.
pub async fn logout_before(deadline: Instant, backend: &str, context: &AuthenticatedContext) -> bool {
    context.invalidate();
    let remaining = deadline.saturating_duration_since(Instant::now());
    !remaining.is_zero() && matches!(tokio::time::timeout(remaining, logout(backend, context)).await, Ok(Ok(())))
}

pub async fn current_session(backend: &str, context: &AuthenticatedContext) -> Result<bool, String> {
    let client = shared_client();
    let request = context.authorize(client.get(format!("{backend}/authority/session")))?;
    let response = client.execute(request).await.map_err(|_| "Backend unavailable")?;
    if matches!(response.status().as_u16(), 401 | 403) {
        context.invalidate();
        return Ok(false);
    }
    let value = checked_json(response).await?;
    let same = context.is_described_by(&value);
    if !same {
        context.invalidate();
    }
    Ok(same)
}

async fn create_workspace(backend: &str, context: Arc<AuthenticatedContext>, name: &str) -> Result<(), String> {
    let client = shared_client();
    let request = client.post(format!("{backend}/workspaces")).json(&json!({ "name": name }));
    checked_json(AuthenticatedRequest::new(client, Some(context), request).send().await?).await.map(|_| ())
}

async fn change_lifetime(
    backend: &str,
    context: &Arc<AuthenticatedContext>,
    choice: SignInLifetime,
) -> Result<Confirmed, ChangeError> {
    let unconfirmed = ChangeError::Unconfirmed(choice);
    let client = shared_client();
    let request = client
        .put(format!("{backend}/authority/session/lifetime"))
        .json(&choice)
        .timeout(SIGN_IN_REQUEST_TIMEOUT);
    let response = AuthenticatedRequest::new(client, Some(context.clone()), request).send().await;
    let response = response.map_err(|_| unconfirmed)?;
    if response.status().is_client_error() {
        return Err(ChangeError::Refused);
    }
    if !response.status().is_success() {
        return Err(unconfirmed);
    }
    Confirmed::read(response.json().await.map_err(|_| unconfirmed)?, context, choice)
}

/// Carries out one request of the sign-in and gives it the answer.
pub async fn run(mut job: Job) {
    let Some(request) = job.take_request() else { return };
    let backend = job.backend.clone();
    let backend = backend.as_str();
    let answer = match request {
        Request::SetupRequired { channel } => setup_required(backend, &channel).await.map(Answer::SetupRequired),
        Request::CreateFirstAccount { channel, account_name, password } => {
            setup_owner(backend, &channel, &account_name, &password).await.map(|()| Answer::AccountCreated)
        }
        Request::LogIn { channel, account_name, password } => {
            login(backend, channel, &account_name, &password).await.map(Answer::LoggedIn)
        }
        Request::LogOut { context } => logout(backend, &context).await.map(|()| Answer::LoggedOut),
        Request::CurrentSession { context } => current_session(backend, &context).await.map(Answer::SessionHolds),
        Request::CreateWorkspace { context, name } => {
            create_workspace(backend, context, &name).await.map(|()| Answer::WorkspaceCreated)
        }
        Request::ChangeLifetime { context, choice } => {
            let result = change_lifetime(backend, &context, choice).await;
            Ok(Answer::Lifetime(context, result))
        }
    };
    job.answer(answer);
}

#[derive(Debug)]
pub enum WorkspaceActivationError {
    Denied(String),
    /// No clear answer: the workspace may still open.
    Uncertain(String),
}

impl WorkspaceActivationError {
    pub fn is_uncertain(&self) -> bool {
        matches!(self, Self::Uncertain(_))
    }
}

impl std::fmt::Display for WorkspaceActivationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Denied(message) | Self::Uncertain(message)) = self;
        f.write_str(message)
    }
}

pub async fn activate_workspace(
    backend: &str,
    context: Arc<AuthenticatedContext>,
    workspace_id: &str,
    operation_id: uuid::Uuid,
) -> Result<WorkspaceActivationAcknowledgement, WorkspaceActivationError> {
    use handshake_account_activation::{
        parse_workspace_activation_ack, WorkspaceActivationAcknowledgementError as AckError,
        WorkspaceActivationExpected,
    };
    use WorkspaceActivationError::{Denied, Uncertain};

    let client = shared_client();
    let request = client
        .post(format!("{backend}/authority/session"))
        .json(&json!({ "workspace_id": workspace_id, "operation_id": operation_id }))
        .timeout(SIGN_IN_REQUEST_TIMEOUT);
    let request = context.authorize(request).map_err(Denied)?;
    let response = client.execute(request).await.map_err(|error| Uncertain(send_error_detail(&error)))?;
    let status = response.status();
    context.observe_status(status);
    if matches!(status.as_u16(), 400 | 401 | 403 | 404) {
        if matches!(status.as_u16(), 401 | 403) {
            context.invalidate();
        }
        return Err(Denied(format!("Workspace activation denied ({status})")));
    }
    if !status.is_success() {
        return Err(Uncertain(format!("Workspace activation acknowledgement unavailable ({status})")));
    }
    let value: Value =
        response.json().await.map_err(|_| Uncertain("Invalid workspace activation acknowledgement".into()))?;
    let expected = WorkspaceActivationExpected {
        operation_id,
        owner_account_id: &context.account_id,
        actor_principal_id: &context.principal_id,
        authenticated_session_id: &context.session_id,
        access_space_id: &context.access_space_id,
        workspace_id,
    };
    let acknowledgement = parse_workspace_activation_ack(value, &expected).map_err(|error| {
        let message = match error {
            AckError::InvalidSchema => "Invalid workspace activation acknowledgement schema",
            AckError::InvalidAcknowledgement => "Invalid workspace activation acknowledgement",
            AckError::Mismatch => "Workspace activation acknowledgement mismatch",
        };
        Uncertain(message.into())
    })?;
    if !context.is_active() {
        return Err(Uncertain("Account session changed during workspace activation".into()));
    }
    Ok(acknowledgement)
}
