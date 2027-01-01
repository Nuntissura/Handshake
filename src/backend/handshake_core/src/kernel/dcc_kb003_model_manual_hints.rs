//! Model-manual-style DCC hints.
//!
//! Acceptance theme repeated across MT-060..MT-074 (worker prompt + packet
//! acceptance text): "no-context model can read the projection without
//! terminal logs / scrollback / raw log access."
//!
//! This module emits short, breadcrumb-style hints a no-context model can
//! read from the DCC projection alone to know what the next useful action
//! is. Hints are derived from a [`DccSandboxProjectionV1`] and the
//! [`DccKb003PromotionControlStateV1`]; they are intentionally short,
//! actionable, and stable.
//!
//! Frontend renders via existing dcc-* IPC surface.

use serde::{Deserialize, Serialize};

use crate::kernel::dcc_kb003_promotion_control_state::{
    DccKb003PromotionControlStateV1, PromotionEligibility, PromotionIneligibilityReason,
};
use crate::kernel::sandbox::dcc_projection::{DccSandboxOutcome, DccSandboxProjectionV1};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HintCategory {
    Inspect,
    Retry,
    Approve,
    Escalate,
    Promote,
    NoOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DccKb003ManualHintV1 {
    pub category: HintCategory,
    pub message: String,
}

impl DccKb003ManualHintV1 {
    pub fn new(category: HintCategory, message: impl Into<String>) -> Self {
        Self {
            category,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DccKb003ManualHintsV1 {
    pub projection_family_id: String,
    pub sandbox_run_id: String,
    pub hints: Vec<DccKb003ManualHintV1>,
}

impl DccKb003ManualHintsV1 {
    pub const FAMILY_ID: &'static str = "hsk.dcc.kb003.manual_hints@1";

    pub fn derive(
        projection: &DccSandboxProjectionV1,
        control_state: &DccKb003PromotionControlStateV1,
    ) -> Self {
        let mut hints = Vec::new();
        match projection.outcome {
            DccSandboxOutcome::Pending => {
                hints.push(DccKb003ManualHintV1::new(
                    HintCategory::NoOp,
                    "sandbox queued; wait for adapter to start the run",
                ));
            }
            DccSandboxOutcome::Running => {
                hints.push(DccKb003ManualHintV1::new(
                    HintCategory::Inspect,
                    "sandbox running; open the run detail view to follow progress",
                ));
            }
            DccSandboxOutcome::DeniedByPolicy => {
                if let Some(d) = &projection.denial {
                    hints.push(DccKb003ManualHintV1::new(
                        HintCategory::Escalate,
                        format!(
                            "policy {} denied capability {}; grant or narrow the policy",
                            d.policy_version_id,
                            d.capability
                                .clone()
                                .unwrap_or_else(|| "<unspecified>".into())
                        ),
                    ));
                }
            }
            DccSandboxOutcome::FailedValidation => {
                hints.push(DccKb003ManualHintV1::new(
                    HintCategory::Inspect,
                    "validation failed; open validation report to read the failing descriptor",
                ));
            }
            DccSandboxOutcome::AwaitingPromotion => {
                if control_state.can_promote() {
                    hints.push(DccKb003ManualHintV1::new(
                        HintCategory::Promote,
                        "validation passed; promotion is eligible",
                    ));
                } else {
                    Self::derive_ineligibility_hints(&control_state.eligibility, &mut hints);
                }
            }
            DccSandboxOutcome::Promoted => {
                hints.push(DccKb003ManualHintV1::new(
                    HintCategory::NoOp,
                    "run promoted; no further action required",
                ));
            }
            DccSandboxOutcome::Rejected => {
                hints.push(DccKb003ManualHintV1::new(
                    HintCategory::Retry,
                    "run rejected before policy check; retry from the run list",
                ));
            }
        }
        Self {
            projection_family_id: Self::FAMILY_ID.to_string(),
            sandbox_run_id: projection.run_id.clone(),
            hints,
        }
    }

    fn derive_ineligibility_hints(
        eligibility: &PromotionEligibility,
        hints: &mut Vec<DccKb003ManualHintV1>,
    ) {
        if let PromotionEligibility::Ineligible { reasons } = eligibility {
            for r in reasons {
                match r {
                    PromotionIneligibilityReason::OperatorApprovalRequired { missing_field } => {
                        hints.push(DccKb003ManualHintV1::new(
                            HintCategory::Approve,
                            format!("operator approval missing '{missing_field}'; record approval"),
                        ));
                    }
                    PromotionIneligibilityReason::ValidationMissing => {
                        hints.push(DccKb003ManualHintV1::new(
                            HintCategory::Inspect,
                            "validation has not run yet; trigger validator",
                        ));
                    }
                    PromotionIneligibilityReason::ValidationBlocked { verdict } => {
                        hints.push(DccKb003ManualHintV1::new(
                            HintCategory::Escalate,
                            format!("validation verdict={verdict} blocks promotion; remediate then re-run"),
                        ));
                    }
                    PromotionIneligibilityReason::AlreadyPromoted { decision_id } => {
                        hints.push(DccKb003ManualHintV1::new(
                            HintCategory::NoOp,
                            format!("already promoted (decision {decision_id}); no further action"),
                        ));
                    }
                    PromotionIneligibilityReason::SandboxNotCompleted { .. } => {
                        hints.push(DccKb003ManualHintV1::new(
                            HintCategory::Inspect,
                            "sandbox not in completed state; wait or inspect run detail",
                        ));
                    }
                }
            }
        }
    }
}
