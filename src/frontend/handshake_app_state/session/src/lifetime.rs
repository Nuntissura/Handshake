//! How long a sign-in lasts. The server issues the deadline; this app can only end earlier, never later.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::context::AuthenticatedContext;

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

/// All clients of one sign-in share this clock.
#[derive(Clone, Default)]
pub(crate) struct SessionClock(Arc<Mutex<Option<Timing>>>);

impl SessionClock {
    fn set(&self, timing: Timing) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(timing);
    }

    fn timing(&self) -> Option<Timing> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn issued(&self) -> Option<DateTime<Utc>> {
        self.timing().and_then(|timing| timing.issued_at)
    }

    pub(crate) fn expired(&self) -> bool {
        self.timing().is_some_and(|timing| Utc::now() >= timing.expires_at)
    }

    /// The time left, for the wake-up that locks the app.
    pub(crate) fn remaining(&self) -> Option<Duration> {
        self.timing().map(|timing| (timing.expires_at - Utc::now()).to_std().unwrap_or_default())
    }

    pub(crate) fn allows(&self, choice: SignInLifetime) -> bool {
        self.issued().is_some_and(|issued| choice.limit(issued).is_some())
    }

    /// The server can finish a change after its reply was lost. A possible shorter deadline counts already; a longer
    /// one does not.
    pub(crate) fn shorten_to(&self, choice: SignInLifetime) {
        if let Some(mut timing) = self.timing() {
            if let Some(limit) = timing.issued_at.and_then(|issued| choice.limit(issued)) {
                timing.expires_at = timing.expires_at.min(limit);
            }
            self.set(timing);
        }
    }

    pub(crate) fn settings(&self) -> SignInSettings {
        let timing = self.timing();
        let max_minutes = self.issued().map_or(0, |issued| {
            let span = DateTime::from_timestamp_nanos(i64::MAX) - issued;
            u32::try_from(span.num_minutes()).unwrap_or_default().min(MAX_SIGN_IN_MINUTES)
        });
        SignInSettings { lifetime: timing.and_then(|t| t.lifetime), status: SignInStatus::default(), max_minutes }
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

/// The server's answer to a login, accepted only while it is still valid. `origin` is the backend that gave it.
pub fn exchange(value: serde_json::Value, origin: String, channel: String) -> Result<AuthenticatedContext, String> {
    let response: Exchange = serde_json::from_value(value).map_err(|_| "Invalid session response")?;
    let timing = response.timing;
    // A backend that reports only the deadline: it counts, but it cannot be changed.
    let only_deadline = timing.lifetime.is_none() && timing.issued_at.is_none();
    if response.schema_version != "hsk.authenticated_session@1"
        || response.ended
        || timing.expires_at <= Utc::now()
        || (!only_deadline && !timing.valid())
    {
        return Err("Invalid or expired session response".into());
    }
    let context = response.context.bind(origin, channel)?;
    context.clock.set(timing);
    Ok(context)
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
            && self.timing.issued_at == context.clock.issued()
            && self.timing.valid()
    }
}

/// Why a change of the sign-in time was not saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeError {
    Refused,
    /// No clear answer; the server may still have saved it.
    Unconfirmed(SignInLifetime),
}

/// A change that the server confirmed for exactly this session.
pub struct Confirmed {
    timing: Timing,
    pub(crate) ended: bool,
}

impl Confirmed {
    pub fn read(
        answer: serde_json::Value,
        context: &AuthenticatedContext,
        choice: SignInLifetime,
    ) -> Result<Self, ChangeError> {
        serde_json::from_value::<Confirmation>(answer)
            .ok()
            .filter(|confirmation| confirmation.matches(context, choice))
            .map(|confirmation| Self { timing: confirmation.timing, ended: confirmation.ended })
            .ok_or(ChangeError::Unconfirmed(choice))
    }

    pub(crate) fn apply(&self, context: &AuthenticatedContext) {
        context.clock.set(self.timing);
    }
}
