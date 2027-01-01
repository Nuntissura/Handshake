//! MT-068 DCC Run Detail.
//!
//! Acceptance (MT-068.json): "detail view has no hidden dependency on
//! terminal scrollback."
//!
//! Combines the authoritative sandbox projection (MT-010), the blocked
//! reason overlay (MT-060), the lane wake timeline (MT-065), and the
//! per-MT summary handles (MT-063) into a single detail view that a
//! no-context model or operator can read without opening any terminal,
//! chat, or log scrollback.
//!
//! Frontend renders via existing dcc-* IPC surface; no app/** edits.

use serde::{Deserialize, Serialize};

use crate::kernel::dcc_kb003_blocked_reasons::DccKb003BlockedReasonOverlayV1;
use crate::kernel::dcc_kb003_lane_wake::DccKb003LaneWakeRowV1;
use crate::kernel::sandbox::dcc_projection::DccSandboxProjectionV1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DccKb003RunDetailV1 {
    pub projection_family_id: String,
    pub projection: DccSandboxProjectionV1,
    pub blocked_overlay: DccKb003BlockedReasonOverlayV1,
    pub lane_wake_timeline: Vec<DccKb003LaneWakeRowV1>,
    pub mt_summary_handles: Vec<String>,
}

impl DccKb003RunDetailV1 {
    pub const FAMILY_ID: &'static str = "hsk.dcc.kb003.run_detail@1";

    pub fn new(
        projection: DccSandboxProjectionV1,
        blocked_overlay: DccKb003BlockedReasonOverlayV1,
        lane_wake_timeline: Vec<DccKb003LaneWakeRowV1>,
        mt_summary_handles: Vec<String>,
    ) -> Self {
        Self {
            projection_family_id: Self::FAMILY_ID.to_string(),
            projection,
            blocked_overlay,
            lane_wake_timeline,
            mt_summary_handles,
        }
    }

    /// Acceptance helper: the detail view stands on its own when:
    /// 1. The embedded projection is self-describing (MT-010 acceptance).
    /// 2. Every blocked overlay row that exists has a short rationale that
    ///    a reader can act on.
    /// 3. The timeline has well-formed rows.
    pub fn is_self_describing(&self) -> bool {
        if !self.projection.is_self_describing() {
            return false;
        }
        for row in &self.blocked_overlay.rows {
            if row.rationale_short.is_empty() {
                return false;
            }
        }
        for row in &self.lane_wake_timeline {
            if row.rationale_short.is_empty() {
                return false;
            }
        }
        true
    }
}
