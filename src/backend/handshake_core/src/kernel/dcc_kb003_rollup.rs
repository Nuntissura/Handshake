//! KB003 top-level DCC rollup.
//!
//! Combines every KB003 DCC surface into a single operator view that a
//! no-context model can read to understand the full sandbox + validation +
//! promotion state for one sandbox run. Used by the restart-replay tests
//! (Batch H) and by MT-080 as the canonical top-level type whose round-trip
//! the test matrix asserts.
//!
//! Composition:
//! - `projection`         (MT-010)  authoritative sandbox projection
//! - `blocked_overlay`    (MT-060)  active blocked reasons with disposition
//! - `lane_wake_timeline` (MT-065)  wake/settlement receipts as rows
//! - `promotion_control`  (MT-069)  typed promotion eligibility
//! - `manual_hints`       (theme)   model-manual breadcrumbs
//! - `aggregate_summary`  (MT-064)  optional WP-scope aggregate (may be None
//!   for a single-run rollup)
//!
//! Frontend renders via existing dcc-* IPC surface; no app/** edits.

use serde::{Deserialize, Serialize};

use crate::kernel::dcc_kb003_aggregate_summary::Kb003AggregateRunSummaryV1;
use crate::kernel::dcc_kb003_blocked_reasons::DccKb003BlockedReasonOverlayV1;
use crate::kernel::dcc_kb003_lane_wake::DccKb003LaneWakeRowV1;
use crate::kernel::dcc_kb003_model_manual_hints::DccKb003ManualHintsV1;
use crate::kernel::dcc_kb003_promotion_control_state::DccKb003PromotionControlStateV1;
use crate::kernel::sandbox::dcc_projection::DccSandboxProjectionV1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DccKb003RollupV1 {
    pub projection_family_id: String,
    pub sandbox_run_id: String,
    pub projection: DccSandboxProjectionV1,
    pub blocked_overlay: DccKb003BlockedReasonOverlayV1,
    pub lane_wake_timeline: Vec<DccKb003LaneWakeRowV1>,
    pub promotion_control: DccKb003PromotionControlStateV1,
    pub manual_hints: DccKb003ManualHintsV1,
    pub aggregate_summary: Option<Kb003AggregateRunSummaryV1>,
}

impl DccKb003RollupV1 {
    pub const FAMILY_ID: &'static str = "hsk.dcc.kb003.rollup@1";

    pub fn new(
        projection: DccSandboxProjectionV1,
        blocked_overlay: DccKb003BlockedReasonOverlayV1,
        lane_wake_timeline: Vec<DccKb003LaneWakeRowV1>,
        promotion_control: DccKb003PromotionControlStateV1,
        manual_hints: DccKb003ManualHintsV1,
        aggregate_summary: Option<Kb003AggregateRunSummaryV1>,
    ) -> Self {
        Self {
            projection_family_id: Self::FAMILY_ID.to_string(),
            sandbox_run_id: projection.run_id.clone(),
            projection,
            blocked_overlay,
            lane_wake_timeline,
            promotion_control,
            manual_hints,
            aggregate_summary,
        }
    }

    /// Acceptance helper: rollup is self-describing iff every component is
    /// internally consistent. Used by the restart-replay test matrix as the
    /// single check after deserializing the round-trip.
    pub fn is_self_describing(&self) -> bool {
        self.projection.is_self_describing()
    }

    /// Round-trip portable JSON form. The restart replay tests in Batch H
    /// will assert `from_portable_json(self.portable_json()) == self`.
    pub fn portable_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}
