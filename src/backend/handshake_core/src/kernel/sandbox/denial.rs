//! Typed denial evidence emitted whenever a sandbox capability check fails.
//!
//! Every denial record carries the policy version that denied it, the
//! capability name, the requested action description, and a short reason. The
//! denial id (`DEN-<uuid>`) is also stored on the originating `SandboxRunV1`
//! so the DCC projection (MT-010) can surface the denial without scraping
//! terminal logs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::policy::SandboxCapability;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DenialKind {
    PolicyDenied,
    WorkspaceBoundaryViolation,
    AdapterUnavailable,
    AuthorityModeRefused,
}

impl DenialKind {
    /// Stable SCREAMING_SNAKE_CASE label that matches the serde representation.
    /// Replay projections MUST use this instead of `format!("{:?}", kind)`,
    /// which would otherwise produce drift-prone `"POLICYDENIED"` strings and
    /// break MT-016 byte-equal rollup against the live projection.
    pub const fn as_str(self) -> &'static str {
        match self {
            DenialKind::PolicyDenied => "POLICY_DENIED",
            DenialKind::WorkspaceBoundaryViolation => "WORKSPACE_BOUNDARY_VIOLATION",
            DenialKind::AdapterUnavailable => "ADAPTER_UNAVAILABLE",
            DenialKind::AuthorityModeRefused => "AUTHORITY_MODE_REFUSED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxDenialRecordV1 {
    pub denial_id: String,
    pub run_id: String,
    pub policy_version_id: String,
    pub capability: Option<SandboxCapability>,
    pub kind: DenialKind,
    pub action_description: String,
    pub reason: String,
    pub recorded_at_utc: DateTime<Utc>,
}

impl SandboxDenialRecordV1 {
    pub fn new(
        run_id: impl Into<String>,
        policy_version_id: impl Into<String>,
        kind: DenialKind,
        capability: Option<SandboxCapability>,
        action_description: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            denial_id: format!("DEN-{}", Uuid::now_v7()),
            run_id: run_id.into(),
            policy_version_id: policy_version_id.into(),
            capability,
            kind,
            action_description: action_description.into(),
            reason: reason.into(),
            recorded_at_utc: Utc::now(),
        }
    }
}
