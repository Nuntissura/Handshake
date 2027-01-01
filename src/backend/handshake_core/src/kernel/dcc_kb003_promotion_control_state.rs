//! MT-069 DCC Promotion Control State.
//!
//! Acceptance (MT-069.json): "UI/API cannot promote when eligibility is
//! false."
//!
//! Surfaces typed eligibility + approval state for the promotion control on
//! the DCC sandbox lane. Any UI or API that triggers promotion must consult
//! this projection first; the [`PromotionEligibility::can_promote`] helper
//! is the single source-of-truth for the operator-side action.
//!
//! The eligibility computation is intentionally conservative: any missing
//! input (validation, sandbox completion, approval gate) yields
//! [`PromotionEligibility::Ineligible`] with a typed reason. The frontend
//! renders this projection through the existing dcc-* IPC surface; no
//! app/** edits required.

use serde::{Deserialize, Serialize};

use crate::kernel::sandbox::dcc_projection::{DccSandboxOutcome, DccSandboxProjectionV1};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PromotionIneligibilityReason {
    SandboxNotCompleted { current_outcome: String },
    ValidationMissing,
    ValidationBlocked { verdict: String },
    AlreadyPromoted { decision_id: String },
    OperatorApprovalRequired { missing_field: String },
}

impl PromotionIneligibilityReason {
    pub fn tag(&self) -> &'static str {
        match self {
            Self::SandboxNotCompleted { .. } => "INELIGIBLE_SANDBOX_NOT_COMPLETED",
            Self::ValidationMissing => "INELIGIBLE_VALIDATION_MISSING",
            Self::ValidationBlocked { .. } => "INELIGIBLE_VALIDATION_BLOCKED",
            Self::AlreadyPromoted { .. } => "INELIGIBLE_ALREADY_PROMOTED",
            Self::OperatorApprovalRequired { .. } => "INELIGIBLE_OPERATOR_APPROVAL_REQUIRED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PromotionEligibility {
    Eligible,
    Ineligible {
        reasons: Vec<PromotionIneligibilityReason>,
    },
}

impl PromotionEligibility {
    /// Authoritative gate: returns true iff the operator's UI/API path may
    /// trigger promotion. Callers must consult this before exposing the
    /// promote button.
    pub fn can_promote(&self) -> bool {
        matches!(self, Self::Eligible)
    }

    pub fn add(&mut self, reason: PromotionIneligibilityReason) {
        match self {
            Self::Eligible => {
                *self = Self::Ineligible {
                    reasons: vec![reason],
                }
            }
            Self::Ineligible { reasons } => reasons.push(reason),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DccKb003PromotionControlStateV1 {
    pub projection_family_id: String,
    pub sandbox_run_id: String,
    pub eligibility: PromotionEligibility,
    pub approval_received: bool,
    pub operator_approval_field_required: Option<String>,
}

impl DccKb003PromotionControlStateV1 {
    pub const FAMILY_ID: &'static str = "hsk.dcc.kb003.promotion_control_state@1";

    /// Derive control state from the sandbox projection + a boolean
    /// indicating whether the operator's approval evidence is present.
    pub fn derive(
        projection: &DccSandboxProjectionV1,
        approval_received: bool,
        approval_field_required: Option<&str>,
    ) -> Self {
        let mut eligibility = PromotionEligibility::Eligible;

        // Sandbox must be in a completed-style state.
        match projection.outcome {
            DccSandboxOutcome::Promoted => {
                if let Some(p) = &projection.promotion {
                    eligibility.add(PromotionIneligibilityReason::AlreadyPromoted {
                        decision_id: p.decision_id.clone(),
                    });
                }
            }
            DccSandboxOutcome::AwaitingPromotion => {}
            other => {
                eligibility.add(PromotionIneligibilityReason::SandboxNotCompleted {
                    current_outcome: format!("{other:?}"),
                });
            }
        }

        // Validation must be present and non-blocking.
        match &projection.validation {
            None => {
                eligibility.add(PromotionIneligibilityReason::ValidationMissing);
            }
            Some(v) if v.failed_check_count > 0 || v.verdict.eq_ignore_ascii_case("FAIL") => {
                eligibility.add(PromotionIneligibilityReason::ValidationBlocked {
                    verdict: v.verdict.clone(),
                });
            }
            Some(_) => {}
        }

        // Operator approval gate.
        if !approval_received {
            if let Some(field) = approval_field_required {
                eligibility.add(PromotionIneligibilityReason::OperatorApprovalRequired {
                    missing_field: field.to_string(),
                });
            }
        }

        Self {
            projection_family_id: Self::FAMILY_ID.to_string(),
            sandbox_run_id: projection.run_id.clone(),
            eligibility,
            approval_received,
            operator_approval_field_required: approval_field_required.map(str::to_string),
        }
    }

    pub fn can_promote(&self) -> bool {
        self.eligibility.can_promote()
    }
}
