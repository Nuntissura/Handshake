//! MT-058: MTE Promotion Closeout Bundle.
//!
//! Acceptance (MT-058.json): "Promotion Closeout Bundle: implement canonical
//! closeout bundle. Acceptance: Integration Validator can review one bundle
//! for promotion."
//!
//! The closeout bundle is the *single artifact* the Integration Validator
//! reviews when deciding whether to merge a WP. It folds together:
//!
//! - The MTE aggregate summary (MT-053) — high-level WP status.
//! - The lane settlement record (MT-056) — verdict + approval evidence.
//! - The list of per-MT summaries (MT-051) — per-MT detail.
//! - References to all promotion receipts and key artifact bundles.
//!
//! Validation: a closeout bundle for a passing lane refuses to build if the
//! aggregate disagrees with the lane settlement (e.g. settlement says PASS
//! but aggregate has rejected promotions). This is the "one bundle" guarantee
//! the validator depends on.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::kernel::mte_aggregate_summary::MteAggregateSummaryV1;
use crate::kernel::mte_lane_settlement::{MteLaneSettlementV1, MteLaneVerdict};
use crate::kernel::mte_per_mt_summary::MtePerMtSummaryV1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseoutBundleBuildError {
    EmptyWpId,
    AggregateLaneSettlementWpMismatch,
    PassSettlementButAggregateHasRejections,
    PassSettlementWithoutApproval,
    PerMtCountDisagreesWithAggregate {
        per_mt_count: u32,
        aggregate_count: u32,
    },
}

impl std::fmt::Display for CloseoutBundleBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyWpId => write!(f, "wp_id must not be empty"),
            Self::AggregateLaneSettlementWpMismatch => {
                write!(f, "aggregate and lane settlement disagree on wp_id")
            }
            Self::PassSettlementButAggregateHasRejections => write!(
                f,
                "PASS lane settlement requires no rejected promotions in aggregate"
            ),
            Self::PassSettlementWithoutApproval => {
                write!(f, "PASS lane settlement must carry approval evidence")
            }
            Self::PerMtCountDisagreesWithAggregate {
                per_mt_count,
                aggregate_count,
            } => write!(
                f,
                "per-MT summary count {per_mt_count} disagrees with aggregate.total_mts {aggregate_count}"
            ),
        }
    }
}

impl std::error::Error for CloseoutBundleBuildError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MteCloseoutBundleV1 {
    pub schema_version: String,
    pub wp_id: String,
    pub lane_settlement: MteLaneSettlementV1,
    pub aggregate: MteAggregateSummaryV1,
    pub per_mt_summaries: Vec<MtePerMtSummaryV1>,
    pub promotion_receipt_refs: Vec<String>,
    pub artifact_bundle_refs: Vec<String>,
    pub built_at_utc: DateTime<Utc>,
}

impl MteCloseoutBundleV1 {
    pub const SCHEMA_VERSION: &'static str = "hsk.kernel.mte.closeout_bundle@1";

    #[allow(clippy::too_many_arguments)]
    pub fn build(
        wp_id: impl Into<String>,
        lane_settlement: MteLaneSettlementV1,
        aggregate: MteAggregateSummaryV1,
        per_mt_summaries: Vec<MtePerMtSummaryV1>,
        promotion_receipt_refs: Vec<String>,
        artifact_bundle_refs: Vec<String>,
    ) -> Result<Self, CloseoutBundleBuildError> {
        let wp_id = wp_id.into();
        if wp_id.trim().is_empty() {
            return Err(CloseoutBundleBuildError::EmptyWpId);
        }
        if lane_settlement.wp_id != wp_id || aggregate.wp_id != wp_id {
            return Err(CloseoutBundleBuildError::AggregateLaneSettlementWpMismatch);
        }
        if matches!(lane_settlement.verdict, MteLaneVerdict::Pass) {
            if aggregate.promotion_counts.rejected > 0 {
                return Err(CloseoutBundleBuildError::PassSettlementButAggregateHasRejections);
            }
            if lane_settlement.approval.is_none() {
                return Err(CloseoutBundleBuildError::PassSettlementWithoutApproval);
            }
        }
        let per_mt_count = per_mt_summaries.len() as u32;
        if per_mt_count != aggregate.total_mts {
            return Err(CloseoutBundleBuildError::PerMtCountDisagreesWithAggregate {
                per_mt_count,
                aggregate_count: aggregate.total_mts,
            });
        }
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION.to_string(),
            wp_id,
            lane_settlement,
            aggregate,
            per_mt_summaries,
            promotion_receipt_refs,
            artifact_bundle_refs,
            built_at_utc: Utc::now(),
        })
    }

    /// Helper for the Integration Validator: returns true when the bundle is
    /// safe to merge.
    ///
    /// H-C1 fix: also asserts zero rejected promotions and zero failed MTs.
    /// `build()` already enforces this for `Pass` settlement, but a bundle
    /// whose `aggregate` field is patched in place could otherwise bypass the
    /// invariant at read time. Defence in depth keeps the merge gate tight.
    pub fn ready_to_merge(&self) -> bool {
        matches!(self.lane_settlement.verdict, MteLaneVerdict::Pass)
            && self.aggregate.all_terminal()
            && self.aggregate.promotion_counts.rejected == 0
            && self.aggregate.status_counts.failed == 0
            && self.lane_settlement.approval.is_some()
    }
}
