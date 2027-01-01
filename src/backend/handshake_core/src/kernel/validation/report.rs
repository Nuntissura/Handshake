//! `ValidationReport` — the per-descriptor outcome bundle stored from a run.
//!
//! Each evaluated descriptor produces one `DescriptorOutcome` carrying its
//! typed `ValidationStatus`, the evidence the descriptor reported, and any
//! artifact_refs that back the evidence (logs, diffs, screenshots).
//!
//! Hand-off note for Batch E (promotion + artifact bundle):
//! - `ValidationReport.aggregate_blocks_promotion()` is the single source of
//!   truth for whether any descriptor outcome blocks promotion under default
//!   policy.
//! - `artifact_class` for the canonical export is
//!   `Kb003ArtifactClass::ValidationReport` (hash policy
//!   `CanonicalJsonSha256`, exportable by default).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::kernel::kb003_artifact_classes::Kb003ArtifactClass;
use crate::kernel::kb003_schemas::{
    EVENT_KB003_VALIDATION_RUN_COMPLETED, SCHEMA_KERNEL_VALIDATION_RUN_V1,
};

use super::descriptor::{DescriptorKind, ValidationDescriptor};
use super::status::ValidationStatus;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub key: String,
    pub value: String,
}

impl EvidenceItem {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptorOutcome {
    pub descriptor_name: String,
    /// Classification of the descriptor that produced this outcome. Defaults
    /// to `Gating` for the `new(name, status)` constructor (conservative —
    /// unknown descriptors are treated as gating so an `Unsupported` outcome
    /// blocks promotion under `aggregate_blocks_promotion_for_kind`). Use
    /// `from_descriptor` to capture the descriptor's real kind.
    #[serde(default = "default_descriptor_kind")]
    pub descriptor_kind: DescriptorKind,
    pub status: ValidationStatus,
    pub evidence: Vec<EvidenceItem>,
    pub artifact_refs: Vec<String>,
}

fn default_descriptor_kind() -> DescriptorKind {
    DescriptorKind::Gating
}

impl DescriptorOutcome {
    pub fn new(descriptor_name: impl Into<String>, status: ValidationStatus) -> Self {
        Self {
            descriptor_name: descriptor_name.into(),
            descriptor_kind: DescriptorKind::Gating,
            status,
            evidence: Vec::new(),
            artifact_refs: Vec::new(),
        }
    }

    /// Construct an outcome capturing the descriptor's real kind. Preferred
    /// over `new` for adapter dispatch so `Unsupported` on a gating descriptor
    /// can be aggregated as blocking (see
    /// `ValidationReport::aggregate_blocks_promotion_for_kind`).
    pub fn from_descriptor(
        descriptor: &dyn ValidationDescriptor,
        status: ValidationStatus,
    ) -> Self {
        Self {
            descriptor_name: descriptor.name().to_string(),
            descriptor_kind: descriptor.kind(),
            status,
            evidence: Vec::new(),
            artifact_refs: Vec::new(),
        }
    }

    pub fn with_evidence(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.evidence.push(EvidenceItem::new(key, value));
        self
    }

    pub fn with_artifact(mut self, artifact_ref: impl Into<String>) -> Self {
        self.artifact_refs.push(artifact_ref.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub schema_version: String,
    pub event_type: String,
    pub artifact_class: Kb003ArtifactClass,
    pub run_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub outcomes: Vec<DescriptorOutcome>,
    /// MT-049: present when the originating `ValidationRun` is a replay.
    /// Mirrors `ValidationRun.original_run_id` so the event-side projection
    /// carries the replay linkage even when the report is exchanged
    /// out-of-band from the run record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_run_id: Option<Uuid>,
}

impl ValidationReport {
    pub fn new(run_id: Uuid) -> Self {
        Self {
            schema_version: SCHEMA_KERNEL_VALIDATION_RUN_V1.to_string(),
            event_type: EVENT_KB003_VALIDATION_RUN_COMPLETED.to_string(),
            artifact_class: Kb003ArtifactClass::ValidationReport,
            run_id,
            created_at: Utc::now(),
            outcomes: Vec::new(),
            original_run_id: None,
        }
    }

    /// MT-049: construct a report from a `ValidationRun`, propagating the
    /// replay linkage (`original_run_id`) when the run is a replay so the
    /// event-side projection captures the source-run reference.
    pub fn for_run(run: &crate::kernel::validation::run::ValidationRun) -> Self {
        Self {
            schema_version: SCHEMA_KERNEL_VALIDATION_RUN_V1.to_string(),
            event_type: EVENT_KB003_VALIDATION_RUN_COMPLETED.to_string(),
            artifact_class: Kb003ArtifactClass::ValidationReport,
            run_id: run.run_id,
            created_at: Utc::now(),
            outcomes: Vec::new(),
            original_run_id: run.original_run_id,
        }
    }

    /// MT-049: explicit setter for callers constructing a report via
    /// `ValidationReport::new(run_id)` who later resolve the source run.
    pub fn with_original_run_id(mut self, original: Uuid) -> Self {
        self.original_run_id = Some(original);
        self
    }

    pub fn push(&mut self, outcome: DescriptorOutcome) {
        self.outcomes.push(outcome);
    }

    /// Default-policy promotion-gate projection: blocks if any descriptor
    /// outcome is FAIL/BLOCKED/ERROR. Advisory/Unsupported/Skipped do not
    /// block by default.
    pub fn aggregate_blocks_promotion(&self) -> bool {
        self.outcomes.iter().any(|o| o.status.blocks_promotion())
    }

    /// Kind-aware promotion-gate projection (KB003 remediation H3):
    /// blocks when ANY outcome satisfies:
    ///   - `status.blocks_promotion()` (FAIL / BLOCKED / ERROR), OR
    ///   - `descriptor_kind == Gating && status == Unsupported`
    ///
    /// This closes the silent-skip mode forbidden by MT-044: a gating
    /// descriptor that returns `Unsupported` (declared adapter not available)
    /// must NOT silently pass.
    pub fn aggregate_blocks_promotion_for_kind(&self) -> bool {
        self.aggregate_blocks_promotion_for_kind_with_flag(false)
    }

    /// Strict-mode variant of `aggregate_blocks_promotion_for_kind`. When
    /// `treat_unsupported_as_blocking_for_advisory` is true, advisory
    /// descriptors returning `Unsupported` also block.
    pub fn aggregate_blocks_promotion_for_kind_with_flag(
        &self,
        treat_unsupported_as_blocking_for_advisory: bool,
    ) -> bool {
        self.outcomes.iter().any(|o| {
            o.status.blocks_promotion()
                || (matches!(o.status, ValidationStatus::Unsupported { .. })
                    && (o.descriptor_kind == DescriptorKind::Gating
                        || treat_unsupported_as_blocking_for_advisory))
        })
    }

    /// Count by status tag for fast surface rendering.
    pub fn counts_by_tag(&self) -> std::collections::BTreeMap<&'static str, usize> {
        let mut acc = std::collections::BTreeMap::new();
        for o in &self.outcomes {
            *acc.entry(o.status.tag()).or_insert(0) += 1;
        }
        acc
    }
}
