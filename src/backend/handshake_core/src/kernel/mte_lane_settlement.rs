//! MT-056: MTE Lane Settlement (Approval Ref Binding support).
//!
//! Acceptance (MT-056.json): "Approval Ref Binding: bind approval evidence to
//! promotion decisions. Acceptance: promotion cannot accept without required
//! approval posture."
//!
//! The MTE lane settlement record is the WP-level "this lane is closed" event:
//! it binds the aggregate summary (MT-053) to the operator approval evidence
//! required to settle the lane as `Pass`. A lane cannot reach `Pass` without
//! an attached `LaneApprovalEvidenceV1`; attempting to build a `Pass`
//! settlement without it returns a typed `LaneSettlementBuildError`.
//!
//! Settlement verdicts are PASS / FAIL / BLOCKED / CANCELLED. The verdict
//! determines whether downstream integration validation may run.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::kernel::mte_aggregate_summary::MteAggregateSummaryV1;

/// Approval evidence the lane settlement needs to attach for a PASS verdict.
/// Mirrors `kb003_promotion::gate::OperatorApprovalEvidence` shape so the same
/// evidence can be reused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneApprovalEvidenceV1 {
    pub operator_id: String,
    pub review_receipt_id: String,
    pub approval_source: String,
    pub reason: String,
}

impl LaneApprovalEvidenceV1 {
    pub fn missing_field(&self) -> Option<&'static str> {
        if self.operator_id.trim().is_empty() {
            return Some("operator_id");
        }
        if self.review_receipt_id.trim().is_empty() {
            return Some("review_receipt_id");
        }
        if self.approval_source.trim().is_empty() {
            return Some("approval_source");
        }
        if self.reason.trim().is_empty() {
            return Some("reason");
        }
        None
    }

    pub fn looks_fixture(&self) -> bool {
        // H-C3 fix: only scan identifying fields, not the free-form `reason`.
        // A legitimate operator describing what they validated (e.g.
        // `reason: "kernel-proof passing"`) was being rejected as fake.
        // Identifiers (operator_id, review_receipt_id, approval_source) are
        // the load-bearing fields for "is this real evidence"; reason is
        // narrative.
        let needle = |s: &str| {
            let lower = s.to_ascii_lowercase();
            lower.contains("fixture") || lower.contains("kernel-proof")
        };
        needle(&self.operator_id)
            || needle(&self.review_receipt_id)
            || needle(&self.approval_source)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MteLaneVerdict {
    Pass,
    Fail,
    Blocked,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneSettlementBuildError {
    /// Pass requires attached approval evidence.
    PassWithoutApproval,
    /// Pass requires every MT to be Completed + Accepted.
    PassWithUnclosedMts {
        unclosed_count: u32,
    },
    /// Approval is malformed (missing field).
    ApprovalMissingField {
        field: &'static str,
    },
    /// Approval looks fixture-like (mirrors gate-level guard).
    ApprovalLooksFixture,
    EmptyWpId,
}

impl std::fmt::Display for LaneSettlementBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PassWithoutApproval => write!(
                f,
                "MTE lane settlement refuses Pass without LaneApprovalEvidenceV1"
            ),
            Self::PassWithUnclosedMts { unclosed_count } => write!(
                f,
                "MTE lane settlement refuses Pass with {unclosed_count} unclosed MTs"
            ),
            Self::ApprovalMissingField { field } => {
                write!(f, "approval missing field {field}")
            }
            Self::ApprovalLooksFixture => write!(f, "approval looks fixture-like"),
            Self::EmptyWpId => write!(f, "wp_id must not be empty"),
        }
    }
}

impl std::error::Error for LaneSettlementBuildError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MteLaneSettlementV1 {
    pub schema_version: String,
    pub wp_id: String,
    pub verdict: MteLaneVerdict,
    pub aggregate_summary: MteAggregateSummaryV1,
    pub approval: Option<LaneApprovalEvidenceV1>,
    pub receipt_refs: Vec<String>,
    pub rationale: String,
    pub settled_at_utc: DateTime<Utc>,
}

impl MteLaneSettlementV1 {
    pub const SCHEMA_VERSION: &'static str = "hsk.kernel.mte.lane_settlement@1";

    pub fn settle_pass(
        wp_id: impl Into<String>,
        aggregate: MteAggregateSummaryV1,
        approval: LaneApprovalEvidenceV1,
        receipt_refs: Vec<String>,
        rationale: impl Into<String>,
    ) -> Result<Self, LaneSettlementBuildError> {
        let wp_id = wp_id.into();
        if wp_id.trim().is_empty() {
            return Err(LaneSettlementBuildError::EmptyWpId);
        }
        if let Some(field) = approval.missing_field() {
            return Err(LaneSettlementBuildError::ApprovalMissingField { field });
        }
        if approval.looks_fixture() {
            return Err(LaneSettlementBuildError::ApprovalLooksFixture);
        }
        // Pass requires every MT to be Completed and Accepted (or the lane has
        // no MTs at all — an empty lane is trivially passed).
        let total = aggregate.total_mts;
        let accepted = aggregate.promotion_counts.accepted;
        let completed = aggregate.status_counts.completed;
        if total != accepted || total != completed {
            return Err(LaneSettlementBuildError::PassWithUnclosedMts {
                unclosed_count: total.saturating_sub(accepted.min(completed)),
            });
        }
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION.to_string(),
            wp_id,
            verdict: MteLaneVerdict::Pass,
            aggregate_summary: aggregate,
            approval: Some(approval),
            receipt_refs,
            rationale: rationale.into(),
            settled_at_utc: Utc::now(),
        })
    }

    /// Non-Pass settlement variants do not require approval evidence; they
    /// record why the lane closed without merging.
    pub fn settle_non_pass(
        wp_id: impl Into<String>,
        verdict: MteLaneVerdict,
        aggregate: MteAggregateSummaryV1,
        receipt_refs: Vec<String>,
        rationale: impl Into<String>,
    ) -> Result<Self, LaneSettlementBuildError> {
        let wp_id = wp_id.into();
        if wp_id.trim().is_empty() {
            return Err(LaneSettlementBuildError::EmptyWpId);
        }
        if matches!(verdict, MteLaneVerdict::Pass) {
            return Err(LaneSettlementBuildError::PassWithoutApproval);
        }
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION.to_string(),
            wp_id,
            verdict,
            aggregate_summary: aggregate,
            approval: None,
            receipt_refs,
            rationale: rationale.into(),
            settled_at_utc: Utc::now(),
        })
    }
}
