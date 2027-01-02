//! MT-180 RoleMailboxClaimLeaseV1, its request and its errors. The leases themselves are in
//! `crate::role_mailbox_v1::repo::RoleMailboxRepository`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use super::router::ExecutorKind;
use crate::role_mailbox::RoleId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakeoverPolicy {
    Never,
    OnLeaseExpiry,
    AlwaysWithReason,
    OperatorOnly,
}

impl TakeoverPolicy {
    pub fn permits_takeover_with_reason(self) -> bool {
        matches!(self, Self::AlwaysWithReason)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleMailboxClaimLeaseV1 {
    pub lease_id: Uuid,
    pub thread_id: Uuid,
    pub holder_executor_kind: ExecutorKind,
    pub holder_role_id: RoleId,
    pub holder_session_id: Uuid,
    pub acquired_at_utc: DateTime<Utc>,
    pub expires_at_utc: DateTime<Utc>,
    pub released_at_utc: Option<DateTime<Utc>>,
    pub takeover_of: Option<Uuid>,
    pub takeover_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRequest {
    pub executor_kind: ExecutorKind,
    pub role_id: RoleId,
    pub session_id: Uuid,
    pub lease_duration_secs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LeaseError {
    #[error("lease held by other holder")]
    LeaseHeldByOther { current_holder: Uuid },
    #[error("executor kind not allowed")]
    ExecutorKindNotAllowed,
    #[error("thread in terminal state")]
    ThreadInTerminalState,
    #[error("conflict — concurrent acquire")]
    Conflict,
    #[error("takeover not permitted by policy")]
    TakeoverNotPermitted,
    #[error("lease not found")]
    NotFound,
    #[error("lease already released")]
    AlreadyReleased,
    #[error("lease expired")]
    Expired,
}
