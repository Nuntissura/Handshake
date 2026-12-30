//! The server issues the deadline. All of this login's clients share the same clock.

use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{AccountResult, AccountUi, AuthenticatedContext};

pub const DEFAULT_SIGN_IN_MINUTES: u32 = 12 * 60;
const MAX_SIGN_IN_MINUTES: u32 = 365 * 24 * 60;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", content = "minutes", rename_all = "snake_case", deny_unknown_fields)]
pub enum SignInLifetime {
    #[serde(rename = "fixed")]
    Minutes(u32),
    UntilClose,
}

impl SignInLifetime {
    fn limit(self, issued: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let ceiling = DateTime::from_timestamp_nanos(i64::MAX);
        match self {
            Self::Minutes(minutes) if !(1..=MAX_SIGN_IN_MINUTES).contains(&minutes) => None,
            Self::Minutes(minutes) => issued
                .checked_add_signed(chrono::Duration::minutes(i64::from(minutes)))
                .filter(|limit| *limit <= ceiling),
            Self::UntilClose => Some(ceiling),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SignInStatus {
    #[default]
    Unavailable,
    Ready,
    Pending,
    Failed,
    Expired,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SignInSettings {
    pub lifetime: Option<SignInLifetime>,
    pub status: SignInStatus,
    pub max_minutes: u32,
}

#[derive(Clone, Copy, Deserialize)]
struct Timing {
    lifetime: Option<SignInLifetime>,
    issued_at: Option<DateTime<Utc>>,
    expires_at: DateTime<Utc>,
}

impl Timing {
    fn valid(self) -> bool {
        let (Some(lifetime), Some(issued)) = (self.lifetime, self.issued_at) else {
            return false;
        };
        issued.timestamp_nanos_opt().is_some()
            && self.expires_at > issued
            && lifetime.limit(issued).is_some_and(|limit| self.expires_at <= limit)
    }
}

#[derive(Deserialize)]
struct Exchange {
    schema_version: String,
    #[serde(flatten)]
    context: AuthenticatedContext,
    #[serde(flatten)]
    timing: Timing,
    #[serde(default)]
    ended: bool,
}

pub(super) fn exchange(
    value: serde_json::Value,
    backend: &str,
    channel: String,
) -> Result<AuthenticatedContext, String> {
    let response: Exchange = serde_json::from_value(value).map_err(|_| "Invalid session response")?;
    let timing = response.timing;
    // Older Core exchanges only report expiry. Honor it without offering unsupported edits.
    let legacy = timing.lifetime.is_none() && timing.issued_at.is_none();
    if response.schema_version != "hsk.authenticated_session@1"
        || response.ended
        || timing.expires_at <= Utc::now()
        || (!legacy && !timing.valid())
    {
        return Err("Invalid or expired session response".into());
    }
    let context = response.context.bind(backend, channel)?;
    context.clock.set(timing);
    Ok(context)
}

#[derive(Clone, Default)]
pub(super) struct SessionClock(Arc<Mutex<Option<Timing>>>);

impl SessionClock {
    fn set(&self, timing: Timing) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(timing);
    }

    fn timing(&self) -> Option<Timing> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn expired(&self) -> bool {
        self.timing().is_some_and(|timing| Utc::now() >= timing.expires_at)
    }
}

#[derive(Default)]
pub(super) struct SessionUi {
    // An externally bound session has its own lifecycle owner.
    owner: Weak<AuthenticatedContext>,
    failed: Weak<AuthenticatedContext>,
    pub(super) changing_login: bool,
}

impl SessionUi {
    pub(super) fn owned(context: &Arc<AuthenticatedContext>) -> Self {
        Self {
            owner: Arc::downgrade(context),
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
struct Confirmation {
    schema_version: String,
    session_id: String,
    account_id: String,
    principal_id: String,
    access_space_id: String,
    #[serde(flatten)]
    timing: Timing,
    ended: bool,
}

impl Confirmation {
    fn matches(&self, context: &AuthenticatedContext, choice: SignInLifetime) -> bool {
        self.schema_version == "hsk.session_lifetime@1"
            && self.session_id == context.session_id
            && self.account_id == context.account_id
            && self.principal_id == context.principal_id
            && self.access_space_id == context.access_space_id
            && self.timing.lifetime == Some(choice)
            && self.timing.issued_at == context.clock.timing().and_then(|t| t.issued_at)
            && self.timing.valid()
    }
}

pub(super) struct Update {
    owner: Arc<AuthenticatedContext>,
    result: Result<Confirmation, ChangeError>,
}

enum ChangeError {
    Refused,
    Unconfirmed(SignInLifetime),
}

async fn update(
    context: &Arc<AuthenticatedContext>,
    backend: &str,
    choice: SignInLifetime,
) -> Result<Confirmation, ChangeError> {
    let client = crate::backend_client::shared_http_client();
    let request = client
        .put(format!("{backend}/authority/session/lifetime"))
        .json(&choice)
        .timeout(super::SIGN_IN_REQUEST_TIMEOUT);
    let response = super::AuthenticatedRequest::new(client, Some(context.clone()), request)
        .send()
        .await
        .map_err(|_| ChangeError::Unconfirmed(choice))?;
    if response.status().is_client_error() {
        return Err(ChangeError::Refused);
    }
    if !response.status().is_success() {
        return Err(ChangeError::Unconfirmed(choice));
    }
    let confirmation: Confirmation = response.json().await.map_err(|_| ChangeError::Unconfirmed(choice))?;
    if !confirmation.matches(context, choice) {
        return Err(ChangeError::Unconfirmed(choice));
    }
    Ok(confirmation)
}

impl AccountUi {
    pub(crate) fn set_sign_in_lifetime(
        &mut self,
        choice: SignInLifetime,
        backend: &str,
        runtime: Option<&tokio::runtime::Handle>,
        ctx: &egui::Context,
    ) -> bool {
        let Some(owner) = self.context.clone() else { return false };
        let Some(issued) = owner.clock.timing().and_then(|timing| timing.issued_at) else {
            return false;
        };
        if self.pending.is_some() || !owner.is_active() || choice.limit(issued).is_none() {
            return false;
        }
        let Some(runtime) = runtime else {
            self.session.failed = Arc::downgrade(&owner);
            self.error = Some("Backend runtime unavailable".into());
            return false;
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        self.pending = Some(receiver);
        self.error = None;
        let backend = backend.to_owned();
        let repaint = ctx.clone();
        runtime.spawn(async move {
            let result = update(&owner, &backend, choice).await;
            let _ = sender.send(Ok(AccountResult::Lifetime(Update { owner, result })));
            repaint.request_repaint();
        });
        true
    }

    pub(super) fn finish_lifetime_update(&mut self, update: Update) {
        let Some(current) = self.context.as_ref() else { return };
        if !Arc::ptr_eq(current, &update.owner) || !current.is_active() {
            return;
        }
        match update.result {
            Ok(ack) => {
                self.session.failed = Weak::new();
                current.clock.set(ack.timing);
                if ack.ended {
                    current.invalidate();
                    self.lock_ended_session();
                    self.error = Some("Sign-in time saved. This session ended. Log in again.".into());
                }
            }
            Err(error) => {
                self.session.failed = Arc::downgrade(current);
                self.error = Some(match error {
                    ChangeError::Refused => "The account service refused the sign-in change.",
                    ChangeError::Unconfirmed(choice) => {
                        // The server can finish a write after losing its reply. Respect a possible
                        // shorter deadline without showing that choice as saved or extending access.
                        if let Some(mut timing) = current.clock.timing() {
                            let limit = timing.issued_at.and_then(|issued| choice.limit(issued));
                            timing.expires_at = timing.expires_at.min(limit.unwrap_or(timing.expires_at));
                            current.clock.set(timing);
                        }
                        "Could not confirm the sign-in change."
                    }
                }.into());
            }
        }
    }

    pub fn sign_in_settings(&self) -> SignInSettings {
        let Some(context) = self.context.as_ref() else {
            return SignInSettings::default();
        };
        let timing = context.clock.timing();
        let lifetime = timing.and_then(|t| t.lifetime);
        let max_minutes = timing.and_then(|t| t.issued_at).map_or(0, |issued| {
            let span = DateTime::from_timestamp_nanos(i64::MAX) - issued;
            u32::try_from(span.num_minutes()).unwrap_or_default().min(MAX_SIGN_IN_MINUTES)
        });
        let status = if context.invalidated.load(std::sync::atomic::Ordering::Acquire)
            || timing.is_some_and(|t| t.expires_at <= Utc::now())
        {
            SignInStatus::Expired
        } else if lifetime.is_none() {
            SignInStatus::Unavailable
        } else if self.pending.is_some() {
            SignInStatus::Pending
        } else if self.session.failed.ptr_eq(&Arc::downgrade(context)) {
            SignInStatus::Failed
        } else {
            SignInStatus::Ready
        };
        SignInSettings { lifetime, status, max_minutes }
    }

    pub(crate) fn schedule_expiry(&self, ctx: &egui::Context) {
        if let Some(timing) = self.context.as_ref().and_then(|c| c.clock.timing()) {
            let remaining = (timing.expires_at - Utc::now()).to_std().unwrap_or_default();
            ctx.request_repaint_after(remaining);
        }
    }

    pub(super) fn lock_ended_session(&mut self) {
        if self.context.as_ref().is_some_and(|context| !context.is_active()) {
            self.context = None;
            self.workspace_created = false;
            self.first_workspace_requested = false;
            self.confirm_discard = false;
            self.reset_requested = false;
            self.session = SessionUi::default();
            self.error = Some("Your session has ended. Log in again.".into());
        }
    }

    /// Run once after pending saves, while the app still owns its channel and runtime.
    pub(crate) fn end_owned_session(
        &mut self,
        backend: &str,
        runtime: &tokio::runtime::Runtime,
        deadline: Instant,
    ) {
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let mut owned = self.session.owner.upgrade().filter(|owner| {
            self.context.as_ref().is_some_and(|current| Arc::ptr_eq(current, owner))
        });
        if owned.is_some() || self.session.changing_login {
            if let Some(pending) = self.pending.take() {
                if let Ok(Ok(AccountResult::Login(login))) = pending.recv_timeout(remaining()) {
                    owned = Some(Arc::new(login));
                }
            }
        }
        self.session = SessionUi::default();
        let Some(context) = owned else { return };
        context.invalidate();
        if remaining().is_zero() {
            return;
        }
        let client = crate::backend_client::shared_http_client();
        let revoked = runtime.block_on(async {
            tokio::time::timeout(remaining(), super::logout(&client, backend, &context)).await
        });
        if !matches!(revoked, Ok(Ok(()))) {
            tracing::warn!("Could not confirm account logout before closing");
        }
    }
}

#[cfg(test)]
mod tests;
