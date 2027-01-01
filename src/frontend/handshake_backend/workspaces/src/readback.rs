//! For a program that inspects the app: what the backend says now about the open workspace. It tells no key.

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_session::AuthenticatedContext;
use handshake_app_state_workspace::Binding;
use serde_json::{json, Value};

use crate::opening::{observe, same_opening, ObserveError};

const ANSWER_WITHIN: Duration = Duration::from_secs(5);

pub struct Readback {
    binding: Binding,
    backend: String,
    in_flight: tokio::sync::Mutex<()>,
}

impl Readback {
    /// `None` when the sign-in does not hold or nothing is named.
    pub fn new(binding: Binding, backend: String) -> Option<Self> {
        let named = !binding.workspace.trim().is_empty() && !binding.operation.is_nil();
        (named && binding.account.is_active()).then(|| Self { binding, backend, in_flight: Default::default() })
    }

    pub fn belongs_to(&self, account: &Arc<AuthenticatedContext>, workspace: &str) -> bool {
        let own = &self.binding;
        own.account.is_active() && Arc::ptr_eq(&own.account, account) && own.workspace == workspace
    }

    pub fn is_for(&self, binding: &Binding, backend: &str) -> bool {
        same_opening(&self.binding, binding) && self.backend == backend
    }

    /// One question at a time; a second one while the first is on its way gets `busy`.
    pub async fn fetch(&self) -> Value {
        let Ok(_in_flight) = self.in_flight.try_lock() else {
            return json!({"status":"busy"});
        };
        let Binding { account, workspace, operation, generation } = &self.binding;
        let result = tokio::time::timeout(ANSWER_WITHIN, observe(&self.backend, account, workspace, *operation)).await;
        let observation = match result {
            Err(_) => return json!({"status":"error","reason":"timeout"}),
            Ok(Err(error)) => {
                let (reason, status) = match error {
                    ObserveError::ContextChanged => ("context_changed", None),
                    ObserveError::Request(_) => ("request_unavailable", None),
                    ObserveError::Transport(_) => ("transport", None),
                    ObserveError::Status(status) => ("http_status", Some(status.as_u16())),
                    ObserveError::InvalidObservation => ("invalid_observation", None),
                };
                return json!({"status":"error","reason":reason,"http_status":status});
            }
            Ok(Ok(observation)) => observation,
        };
        let Ok(observation) = observation.to_value() else {
            return json!({"status":"error","reason":"encoding"});
        };
        json!({
            "status":"observed", "source":"fresh_canonical_get", "cached":false,
            "host_generation":generation,
            "expected":{
                "operation_id":operation,
                "owner_account_id":account.account_id,
                "actor_principal_id":account.principal_id,
                "authenticated_session_id":account.session_id,
                "access_space_id":account.access_space_id,
                "workspace_id":workspace,
            },
            "observation":observation,
        })
    }
}
