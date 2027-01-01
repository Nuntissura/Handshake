//! Opening one workspace: the request itself, and the later question what became of it.

use std::fmt;
use std::sync::Arc;

use handshake_account_activation::{
    parse_workspace_activation_ack, parse_workspace_activation_observation,
    WorkspaceActivationAcknowledgementError as AckError, WorkspaceActivationExpected, WorkspaceActivationObservation,
    WorkspaceActivationOutcome, WorkspaceActivationReadiness,
};
use handshake_app_state_session::AuthenticatedContext;
use handshake_app_state_workspace::{Answer, Ask, Binding, Seen, Unseen};
use handshake_backend_account::{sign_in_send_error, SIGN_IN_REQUEST_TIMEOUT};
use handshake_backend_connection::{send_error_detail, shared_client, Authorize};
use handshake_runtime_instance::EmbeddedRuntimeInstanceDescriptor;
use reqwest::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

pub type Observation = WorkspaceActivationObservation<EmbeddedRuntimeInstanceDescriptor>;

/// Carries out one question of the opening.
pub async fn open(backend: &str, ask: Ask) -> Answer {
    if !ask.after.is_zero() {
        tokio::time::sleep(ask.after).await;
    }
    let opening_answered = ask.open && activate(backend, &ask.account, &ask.workspace, ask.operation).await.is_ok();
    let seen = match observe(backend, &ask.account, &ask.workspace, ask.operation).await {
        Ok(observation) => Ok(seen(&observation)),
        Err(error) => Err(Unseen { unknown: error.is_unknown(), why: error.to_string() }),
    };
    Answer { operation: ask.operation, generation: ask.generation, opening_answered, seen }
}

fn seen(observation: &Observation) -> Seen {
    match (&observation.outcome, &observation.readiness) {
        (
            WorkspaceActivationOutcome::Applied { publication_witness, .. },
            WorkspaceActivationReadiness::Current { descriptor },
        ) if *descriptor == publication_witness.actual_runtime => Seen::Ready,
        (WorkspaceActivationOutcome::Applied { .. }, _) => Seen::NotReady,
        (WorkspaceActivationOutcome::Unresolved, _) => Seen::Unresolved,
    }
}

fn expected<'a>(account: &'a AuthenticatedContext, workspace: &'a str, operation: Uuid) -> WorkspaceActivationExpected<'a> {
    WorkspaceActivationExpected {
        operation_id: operation,
        owner_account_id: &account.account_id,
        actor_principal_id: &account.principal_id,
        authenticated_session_id: &account.session_id,
        access_space_id: &account.access_space_id,
        workspace_id: workspace,
    }
}

/// Asks the backend to open the workspace. `Err`: it is not clear whether it did.
async fn activate(
    backend: &str,
    account: &Arc<AuthenticatedContext>,
    workspace: &str,
    operation: Uuid,
) -> Result<(), String> {
    let client = shared_client();
    let request = client
        .post(format!("{backend}/authority/session"))
        .json(&json!({ "workspace_id": workspace, "operation_id": operation }))
        .timeout(SIGN_IN_REQUEST_TIMEOUT);
    // Without a key nothing leaves, so nothing can open.
    let Ok(request) = account.authorize(request) else { return Ok(()) };
    let response = client.execute(request).await.map_err(|error| send_error_detail(&error))?;
    let status = response.status();
    account.observe_status(status);
    match status.as_u16() {
        401 | 403 => {
            account.invalidate();
            return Ok(());
        }
        400 | 404 => return Ok(()),
        _ if !status.is_success() => return Err(format!("no acknowledgement ({status})")),
        _ => {}
    }
    let value: Value = response.json().await.map_err(|error| error.to_string())?;
    parse_workspace_activation_ack(value, &expected(account, workspace, operation)).map_err(|error| {
        match error {
            AckError::InvalidSchema => "another schema",
            AckError::InvalidAcknowledgement => "not an acknowledgement",
            AckError::Mismatch => "an acknowledgement of something else",
        }
    })?;
    if account.is_active() { Ok(()) } else { Err("the account session ended meanwhile".into()) }
}

/// Asks what became of an opening. It changes nothing.
pub async fn observe(
    backend: &str,
    account: &Arc<AuthenticatedContext>,
    workspace: &str,
    operation: Uuid,
) -> Result<Observation, ObserveError> {
    if !account.is_active() || workspace.trim().is_empty() || operation.is_nil() {
        return Err(ObserveError::ContextChanged);
    }
    let client = shared_client();
    let mut url = reqwest::Url::parse(backend).map_err(|error| ObserveError::Request(error.to_string()))?;
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .map_err(|()| ObserveError::Request("Invalid backend URL".to_owned()))?
        .pop_if_empty()
        .extend(["authority", "workspaces", workspace, "activation", &operation.to_string()]);
    let request = account.authorize(client.get(url).timeout(SIGN_IN_REQUEST_TIMEOUT)).map_err(ObserveError::Request)?;
    let response = client.execute(request).await.map_err(|error| {
        ObserveError::Transport(if error.is_timeout() { sign_in_send_error(error).to_owned() } else { error.to_string() })
    })?;
    let status = response.status();
    account.observe_status(status);
    if !account.is_active() {
        return Err(ObserveError::ContextChanged);
    }
    if !status.is_success() {
        return Err(ObserveError::Status(status));
    }
    let value = response.json().await.map_err(|_| ObserveError::InvalidObservation)?;
    let observation = parse_workspace_activation_observation(value, &expected(account, workspace, operation))
        .map_err(|_| ObserveError::InvalidObservation)?;
    if account.is_active() { Ok(observation) } else { Err(ObserveError::ContextChanged) }
}

/// Whether two bindings are the same opening, and its sign-in still holds.
pub(crate) fn same_opening(left: &Binding, right: &Binding) -> bool {
    left.account.is_active()
        && Arc::ptr_eq(&left.account, &right.account)
        && left.workspace == right.workspace
        && left.operation == right.operation
        && left.generation == right.generation
}

#[derive(Debug)]
pub enum ObserveError {
    ContextChanged,
    Request(String),
    Transport(String),
    Status(StatusCode),
    InvalidObservation,
}

impl ObserveError {
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Status(StatusCode::NOT_FOUND))
    }
}

impl fmt::Display for ObserveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContextChanged => f.write_str("Workspace activation context changed"),
            Self::Request(message) | Self::Transport(message) => f.write_str(message),
            Self::Status(status) => write!(f, "Workspace activation observation unavailable ({status})"),
            Self::InvalidObservation => f.write_str("Invalid workspace activation observation"),
        }
    }
}
