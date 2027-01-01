//! MT-050: Validation Report Projection (kernel-side, MTE layer).
//!
//! Acceptance (MT-050.json): "expose validation summaries to DCC/projection
//! layer. Acceptance: operator/model can inspect validation without reading raw
//! files first."
//!
//! This module produces a compact, deterministic projection of a
//! `ValidationReport` that downstream surfaces (DCC, validator HUD, MTE
//! summary aggregator) can render directly. The DCC surface itself is owned
//! by Batch G; this file is the **kernel-side** producer only — Batch G
//! consumes via `MteValidationReportProjectionV1`.
//!
//! Hand-off note for Batch G: read this projection through
//! `MteValidationReportProjectionV1::from_report(&report, ...)` and treat
//! `blocking_descriptor_names` as the authoritative "why validation blocks
//! promotion" surface; do not re-derive it by inspecting outcome statuses.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

use crate::kernel::validation::report::ValidationReport;
use crate::kernel::validation::status::ValidationStatus;

/// Compact projection of a `ValidationReport`. Schema id
/// `hsk.kernel.mte.validation_report_projection@1`.
///
/// Field layout is intentionally narrow so the DCC surface stays cheap to
/// render and the bytes stay small enough for inclusion in MTE per-MT
/// summaries without inflating receipt payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MteValidationReportProjectionV1 {
    pub schema_version: String,
    pub validation_run_id: Uuid,
    pub total_outcomes: usize,
    pub counts_by_tag: BTreeMap<String, usize>,
    pub blocking_descriptor_names: Vec<String>,
    pub advisory_descriptor_names: Vec<String>,
    pub unsupported_descriptor_names: Vec<String>,
    pub blocks_promotion_default: bool,
    pub report_artifact_ref: Option<String>,
}

impl MteValidationReportProjectionV1 {
    pub const SCHEMA_VERSION: &'static str = "hsk.kernel.mte.validation_report_projection@1";

    /// Reduce a `ValidationReport` into the projection. `report_artifact_ref`
    /// is the bundle-relative handle that the DCC surface can use to fetch
    /// the raw report if the operator drills down.
    pub fn from_report(report: &ValidationReport, report_artifact_ref: Option<String>) -> Self {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut blocking = Vec::new();
        let mut advisory = Vec::new();
        let mut unsupported = Vec::new();
        for outcome in &report.outcomes {
            *counts.entry(outcome.status.tag().to_string()).or_insert(0) += 1;
            if outcome.status.blocks_promotion() {
                blocking.push(outcome.descriptor_name.clone());
            }
            match &outcome.status {
                ValidationStatus::AdvisoryOnly { .. } => {
                    advisory.push(outcome.descriptor_name.clone())
                }
                ValidationStatus::Unsupported { .. } => {
                    unsupported.push(outcome.descriptor_name.clone())
                }
                _ => {}
            }
        }
        // Determinism: sort blocking outcomes alphabetically so the projection
        // hash is stable when descriptor evaluation order changes.
        blocking.sort();
        advisory.sort();
        unsupported.sort();

        Self {
            schema_version: Self::SCHEMA_VERSION.to_string(),
            validation_run_id: report.run_id,
            total_outcomes: report.outcomes.len(),
            counts_by_tag: counts,
            blocking_descriptor_names: blocking,
            advisory_descriptor_names: advisory,
            unsupported_descriptor_names: unsupported,
            blocks_promotion_default: report.aggregate_blocks_promotion(),
            report_artifact_ref,
        }
    }

    /// True when there is at least one blocking descriptor under default
    /// policy. Mirrors `ValidationReport::aggregate_blocks_promotion` so the
    /// DCC surface does not have to load the full report.
    pub fn blocks_promotion(&self) -> bool {
        self.blocks_promotion_default
    }

    /// Convenience accessor for surfaces that want a single human line.
    pub fn one_line_summary(&self) -> String {
        let mut parts: Vec<String> = self
            .counts_by_tag
            .iter()
            .map(|(tag, n)| format!("{tag}:{n}"))
            .collect();
        parts.sort();
        format!(
            "total={} blocks={} ({})",
            self.total_outcomes,
            self.blocks_promotion_default,
            parts.join(",")
        )
    }
}
