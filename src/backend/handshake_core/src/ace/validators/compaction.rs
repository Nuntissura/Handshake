//! CompactionSchemaGuard (§2.6.6.7.11.3)
//!
//! Validates compaction block schemas:
//! - Every Decision block MUST contain at least one SourceRef in evidence_refs
//! - Every Constraint block MUST map to a LAW or RID anchor

use async_trait::async_trait;

use super::AceRuntimeValidator;
use crate::ace::{AceError, QueryPlan, RetrievalTrace};

/// Marker in trace warnings indicating Decision block missing evidence
pub const DECISION_MISSING_EVIDENCE_WARNING: &str = "compaction:decision_missing_evidence";

/// Marker in trace warnings indicating Constraint block missing anchor
pub const CONSTRAINT_MISSING_ANCHOR_WARNING: &str = "compaction:constraint_missing_anchor";

/// CompactionSchemaGuard enforces schema correctness for compaction blocks.
///
/// Per §2.6.6.7.11.3:
/// - Every Decision block MUST have >= 1 SourceRef in evidence_refs
/// - Every Constraint block MUST map to LAW or RID anchor
pub struct CompactionSchemaGuard;

impl CompactionSchemaGuard {
    /// Check if trace has Decision blocks missing evidence
    fn has_decision_missing_evidence(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(DECISION_MISSING_EVIDENCE_WARNING))
    }

    /// Check if trace has Constraint blocks missing anchor
    fn has_constraint_missing_anchor(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(CONSTRAINT_MISSING_ANCHOR_WARNING))
    }

    /// Extract block ID from warning if present
    fn extract_block_id(warning: &str, prefix: &str) -> Option<String> {
        warning
            .strip_prefix(prefix)
            .map(|rest| rest.trim_start_matches(':').to_string())
    }
}

#[async_trait]
impl AceRuntimeValidator for CompactionSchemaGuard {
    fn name(&self) -> &str {
        "compaction_schema_guard"
    }

    async fn validate_plan(&self, _plan: &QueryPlan) -> Result<(), AceError> {
        // Compaction schema is validated at trace time, not plan time
        Ok(())
    }

    async fn validate_trace(&self, trace: &RetrievalTrace) -> Result<(), AceError> {
        // Check for Decision blocks missing evidence
        if Self::has_decision_missing_evidence(trace) {
            let block_id = trace
                .warnings
                .iter()
                .find_map(|w| Self::extract_block_id(w, DECISION_MISSING_EVIDENCE_WARNING))
                .unwrap_or_else(|| "unknown".to_string());

            return Err(AceError::CompactionSchemaViolation {
                reason: format!(
                    "Decision block '{}' missing required SourceRef in evidence_refs",
                    block_id
                ),
            });
        }

        // Check for Constraint blocks missing anchor
        if Self::has_constraint_missing_anchor(trace) {
            let block_id = trace
                .warnings
                .iter()
                .find_map(|w| Self::extract_block_id(w, CONSTRAINT_MISSING_ANCHOR_WARNING))
                .unwrap_or_else(|| "unknown".to_string());

            return Err(AceError::CompactionSchemaViolation {
                reason: format!(
                    "Constraint block '{}' missing required LAW or RID anchor mapping",
                    block_id
                ),
            });
        }

        // Check for compaction errors
        let compaction_errors: Vec<_> = trace
            .errors
            .iter()
            .filter(|e| {
                e.contains("compaction")
                    || e.contains("Decision")
                    || e.contains("Constraint")
                    || e.contains("evidence_refs")
            })
            .collect();

        if !compaction_errors.is_empty() {
            return Err(AceError::CompactionSchemaViolation {
                reason: format!("Compaction errors: {:?}", compaction_errors),
            });
        }

        Ok(())
    }
}
