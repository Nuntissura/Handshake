//! One signed-in account at one backend. When it ends, every request made with it ends too.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Deserialize;

use crate::lifetime::SessionClock;

pub const SESSION_HEADER: &str = "x-hsk-session-token";
pub const CHANNEL_HEADER: &str = "x-hsk-channel-binding-token";
pub const ENDED: &str = "Account session is no longer active";

#[derive(Clone, Deserialize)]
pub struct AuthenticatedContext {
    pub account_id: String,
    pub principal_id: String,
    pub session_id: String,
    pub access_space_id: String,
    session_token: String,
    #[serde(skip)]
    channel_token: String,
    #[serde(skip)]
    backend_origin: String,
    #[serde(skip)]
    invalidated: Arc<AtomicBool>,
    #[serde(skip)]
    rejected: Arc<AtomicBool>,
    #[serde(skip)]
    pub(crate) clock: SessionClock,
}

impl std::fmt::Debug for AuthenticatedContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthenticatedContext")
            .field("account_id", &self.account_id)
            .field("principal_id", &self.principal_id)
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl AuthenticatedContext {
    /// Ties the identity to the address of the backend that issued it and to this app's channel.
    pub(crate) fn bind(mut self, origin: String, channel_token: String) -> Result<Self, String> {
        if !valid_token(&self.session_token) || !valid_token(&channel_token) {
            return Err("Invalid authentication response".into());
        }
        self.backend_origin = origin;
        self.channel_token = channel_token;
        Ok(self)
    }

    pub fn invalidate(&self) {
        self.invalidated.store(true, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        if self.clock.expired() {
            self.invalidate();
        }
        !self.invalidated.load(Ordering::Acquire)
    }

    pub(crate) fn was_invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
    }

    /// A refused request may mean that the session is gone; the next step of the sign-in asks the server.
    pub fn observe_status(&self, status: impl Into<u16>) {
        if matches!(status.into(), 401 | 403) {
            self.rejected.store(true, Ordering::Release);
        }
    }

    pub(crate) fn take_rejected(&self) -> bool {
        self.rejected.swap(false, Ordering::AcqRel)
    }

    /// The keys for a request to `origin`. Refused once the session is over, and for any other address than the
    /// backend that issued them.
    pub fn credentials_for(&self, origin: &str) -> Result<Credentials<'_>, String> {
        if !self.is_active() {
            return Err(ENDED.into());
        }
        self.logout_credentials_for(origin)
    }

    /// Only for the logout, which still has to reach the backend after the app has stopped using the session.
    pub fn logout_credentials_for(&self, origin: &str) -> Result<Credentials<'_>, String> {
        if origin != self.backend_origin {
            return Err("Authenticated backend origin mismatch".into());
        }
        Ok(Credentials { session: &self.session_token, channel: &self.channel_token })
    }

    /// Whether the backend's description of the current account is this session.
    pub fn is_described_by(&self, answer: &serde_json::Value) -> bool {
        answer["schema_version"].as_str() == Some("hsk.current_account@1")
            && answer["session_id"].as_str() == Some(self.session_id.as_str())
            && answer["account_id"].as_str() == Some(self.account_id.as_str())
            && answer["principal_id"].as_str() == Some(self.principal_id.as_str())
            && answer["access_space_id"].as_str() == Some(self.access_space_id.as_str())
    }
}

impl handshake_rich_editor_account::AccountSession for AuthenticatedContext {
    fn is_active(&self) -> bool {
        AuthenticatedContext::is_active(self)
    }
}

/// The two keys of a request. Only what adds them to that request sees them.
pub struct Credentials<'a> {
    session: &'a str,
    channel: &'a str,
}

impl<'a> Credentials<'a> {
    pub fn session(&self) -> &'a str {
        self.session
    }

    pub fn channel(&self) -> &'a str {
        self.channel
    }
}

pub fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}
