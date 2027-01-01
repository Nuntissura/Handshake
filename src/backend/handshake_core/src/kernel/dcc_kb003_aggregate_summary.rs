//! MT-064 Aggregate Run Summary.
//!
//! Acceptance (MT-064.json): "no-context reviewer can inspect aggregate
//! before raw artifacts."
//!
//! Combines a sequence of [`Kb003PerMtSummaryV1`] records into a single
//! aggregate that summarizes the whole run: counts per status, ordered
//! blocked-reason taxonomy, and the artifact handles for follow-up.
//!
//! Frontend renders via existing dcc-* IPC surface.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::kernel::dcc_kb003_blocked_reasons::{BlockedDisposition, BlockedLane};
use crate::kernel::dcc_kb003_mt_summary::{Kb003PerMtSummaryV1, MtTerminalStatus};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kb003BlockedTagCountV1 {
    pub tag: String,
    pub lane: BlockedLane,
    pub disposition: BlockedDisposition,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kb003AggregateRunSummaryV1 {
    pub schema_version: String,
    pub aggregate_id: String,
    pub wp_id: String,
    pub completed_count: u32,
    pub blocked_count: u32,
    pub failed_count: u32,
    pub cancelled_count: u32,
    pub total_attempts: u32,
    pub blocked_tag_counts: Vec<Kb003BlockedTagCountV1>,
    pub summary_handles: Vec<String>,
    pub recorded_at_utc: DateTime<Utc>,
}

impl Kb003AggregateRunSummaryV1 {
    pub const SCHEMA_VERSION: &'static str = "hsk.kernel.kb003_aggregate_summary@1";

    pub fn from_per_mt(wp_id: impl Into<String>, summaries: &[Kb003PerMtSummaryV1]) -> Self {
        let mut completed = 0u32;
        let mut blocked = 0u32;
        let mut failed = 0u32;
        let mut cancelled = 0u32;
        let mut tag_buckets: Vec<Kb003BlockedTagCountV1> = Vec::new();
        let mut handles: Vec<String> = Vec::with_capacity(summaries.len());

        for s in summaries {
            handles.push(s.artifact_handle());
            match s.status {
                MtTerminalStatus::Completed => completed += 1,
                MtTerminalStatus::Blocked => blocked += 1,
                MtTerminalStatus::Failed => failed += 1,
                MtTerminalStatus::Cancelled => cancelled += 1,
            }
            if let Some(r) = &s.blocked_reason {
                let tag = r.tag().to_string();
                if let Some(entry) = tag_buckets.iter_mut().find(|b| b.tag == tag) {
                    entry.count += 1;
                } else {
                    tag_buckets.push(Kb003BlockedTagCountV1 {
                        tag,
                        lane: r.lane(),
                        disposition: r.disposition(),
                        count: 1,
                    });
                }
            }
        }

        // Stable order: by tag string ascending.
        tag_buckets.sort_by(|a, b| a.tag.cmp(&b.tag));

        // M-C4 fix: aggregate_id is content-derived (SHA-256 over the stable
        // input set) so two reconstructions from identical inputs produce
        // identical ids. The previous random-v4 per-call mint broke any future
        // determinism/content-hash check on the aggregate (e.g. replay tests
        // that include aggregate_summary).
        let wp_owned = wp_id.into();
        let mut hasher = Sha256::new();
        hasher.update(wp_owned.as_bytes());
        hasher.update(b"\x00");
        for h in &handles {
            hasher.update(h.as_bytes());
            hasher.update(b"\x00");
        }
        let digest = format!("{:x}", hasher.finalize());
        Self {
            schema_version: Self::SCHEMA_VERSION.to_string(),
            aggregate_id: format!("AGGSUM-sha256-{}", &digest[..32]),
            wp_id: wp_owned,
            completed_count: completed,
            blocked_count: blocked,
            failed_count: failed,
            cancelled_count: cancelled,
            total_attempts: summaries.len() as u32,
            blocked_tag_counts: tag_buckets,
            summary_handles: handles,
            recorded_at_utc: Utc::now(),
        }
    }

    /// Acceptance helper: the aggregate is self-describing if a no-context
    /// reviewer can decide whether the WP is healthy from this struct alone.
    pub fn is_self_describing(&self) -> bool {
        if self.wp_id.is_empty() {
            return false;
        }
        if self.total_attempts == 0 {
            return true; // empty run is trivially complete to inspect.
        }
        // Counts add up.
        self.completed_count + self.blocked_count + self.failed_count + self.cancelled_count
            == self.total_attempts
            // Handles enumerated for follow-up inspection.
            && self.summary_handles.len() as u32 == self.total_attempts
    }
}
