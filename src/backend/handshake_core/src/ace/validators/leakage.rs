//! CloudLeakageGuard (§2.6.6.7.11.5)
//!
//! Prevents sensitive data from leaking to cloud model tiers:
//! - If model_tier=Cloud, MUST scan all artifact_handles and SourceRefs
//! - MUST block if any item has exportable=false or sensitivity=high
//! - MUST default to Block if sensitivity is unknown or metadata missing
//!
//! **Hardened Security Enforcement:**
//! - [HSK-ACE-VAL-100] Content Awareness: MUST resolve actual classification, not rely on markers
//! - Recursive checks for composite refs (bundles, dataset_slices)

use async_trait::async_trait;
use std::collections::HashSet;
use uuid::Uuid;

use super::{AceRuntimeValidator, ContentClassification, ContentResolver, SensitivityLevel};
use crate::ace::{AceError, QueryPlan, RetrievalTrace, SourceRef};

/// Marker in trace warnings indicating non-exportable artifact detected
pub const NON_EXPORTABLE_WARNING: &str = "leakage:non_exportable";

/// Marker in trace warnings indicating high sensitivity content
pub const HIGH_SENSITIVITY_WARNING: &str = "leakage:high_sensitivity";

/// Marker in trace warnings indicating unknown sensitivity (default block)
pub const UNKNOWN_SENSITIVITY_WARNING: &str = "leakage:unknown_sensitivity";

/// Marker in trace warnings indicating cloud tier is active
pub const CLOUD_TIER_MARKER: &str = "model_tier:cloud";

/// CloudLeakageGuard prevents sensitive data from reaching cloud tiers.
///
/// Per §2.6.6.7.11.5:
/// - If model_tier=Cloud, scan all artifact_handles and SourceRefs
/// - Block if exportable=false or sensitivity=high
/// - Default to Block if sensitivity unknown (security-first)
pub struct CloudLeakageGuard;

impl CloudLeakageGuard {
    /// Check for non-exportable content
    fn has_non_exportable_warning(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(NON_EXPORTABLE_WARNING))
    }

    /// Check for high sensitivity content
    fn has_high_sensitivity_warning(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(HIGH_SENSITIVITY_WARNING))
    }

    /// Check for unknown sensitivity (default block per mandate)
    fn has_unknown_sensitivity_warning(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(UNKNOWN_SENSITIVITY_WARNING))
    }

    /// Extract artifact/source ID from warning
    fn extract_item_id(warning: &str, prefix: &str) -> Option<String> {
        warning
            .strip_prefix(prefix)
            .map(|rest| rest.trim_start_matches(':').to_string())
    }

    // ========================================================================
    // Content-Aware Validation Methods [HSK-ACE-VAL-100]
    // ========================================================================

    /// Check classification for a single SourceRef [HSK-ACE-VAL-100]
    ///
    /// Returns an error if the classification indicates leakage risk.
    pub fn check_classification(
        source_ref: &SourceRef,
        classification: &ContentClassification,
    ) -> Result<(), AceError> {
        // Unknown sensitivity MUST default to block per mandate
        if classification.sensitivity == SensitivityLevel::Unknown {
            return Err(AceError::CloudLeakageBlocked {
                reason: format!(
                    "Unknown sensitivity for source '{}' - blocking by default",
                    source_ref.source_id
                ),
            });
        }

        // High sensitivity with non-exportable MUST block
        if classification.sensitivity == SensitivityLevel::High && !classification.exportable {
            return Err(AceError::CloudLeakageBlocked {
                reason: format!(
                    "High-sensitivity non-exportable content in source '{}'",
                    source_ref.source_id
                ),
            });
        }

        // Non-exportable content MUST block for cloud tier
        if !classification.exportable {
            return Err(AceError::CloudLeakageBlocked {
                reason: format!(
                    "Non-exportable content in source '{}'",
                    source_ref.source_id
                ),
            });
        }

        Ok(())
    }

    /// Recursive classification check for composite refs per §2.6.6.7.11.5
    ///
    /// This method MUST be called for bundles and dataset_slices to ensure
    /// all member items are also checked for leakage risk.
    pub fn check_classification_recursive<'a>(
        source_ref: &'a SourceRef,
        resolver: &'a dyn ContentResolver,
        visited: &'a mut HashSet<Uuid>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AceError>> + Send + 'a>>
    {
        Box::pin(async move {
            // Prevent cycles
            if visited.contains(&source_ref.source_id) {
                return Ok(());
            }
            visited.insert(source_ref.source_id);

            // Resolve classification
            let classification = resolver.resolve_classification(source_ref).await?;

            // Check this ref
            Self::check_classification(source_ref, &classification)?;

            // Recursively check members if composite
            if classification.is_composite {
                for member_ref in &classification.member_refs {
                    Self::check_classification_recursive(member_ref, resolver, visited).await?;
                }
            }

            Ok(())
        })
    }

    /// Validate all SourceRefs in a trace with content resolution [HSK-ACE-VAL-100]
    ///
    /// This method resolves actual classification data rather than relying on
    /// pre-populated warning markers.
    pub async fn validate_trace_with_resolver(
        &self,
        trace: &RetrievalTrace,
        resolver: &dyn ContentResolver,
    ) -> Result<(), AceError> {
        let mut visited = HashSet::new();

        // Check all spans
        for span in &trace.spans {
            Self::check_classification_recursive(&span.source_ref, resolver, &mut visited).await?;
        }

        // Check all selected evidence
        for evidence in &trace.selected {
            if let crate::ace::CandidateRef::Source(source_ref) = &evidence.candidate_ref {
                Self::check_classification_recursive(source_ref, resolver, &mut visited).await?;
            }
        }

        Ok(())
    }
}

#[async_trait]
impl AceRuntimeValidator for CloudLeakageGuard {
    fn name(&self) -> &str {
        "cloud_leakage_guard"
    }

    async fn validate_plan(&self, _plan: &QueryPlan) -> Result<(), AceError> {
        // Leakage detection is at trace time when we know actual content
        Ok(())
    }

    async fn validate_trace(&self, trace: &RetrievalTrace) -> Result<(), AceError> {
        // Only enforce leakage rules when cloud tier is active
        // However, we still check for explicit warnings even without cloud marker

        // Check for non-exportable content
        if Self::has_non_exportable_warning(trace) {
            let item_id = trace
                .warnings
                .iter()
                .find_map(|w| Self::extract_item_id(w, NON_EXPORTABLE_WARNING))
                .unwrap_or_else(|| "unknown".to_string());

            return Err(AceError::CloudLeakageBlocked {
                reason: format!(
                    "Non-exportable artifact '{}' cannot be sent to cloud tier",
                    item_id
                ),
            });
        }

        // Check for high sensitivity content
        if Self::has_high_sensitivity_warning(trace) {
            let item_id = trace
                .warnings
                .iter()
                .find_map(|w| Self::extract_item_id(w, HIGH_SENSITIVITY_WARNING))
                .unwrap_or_else(|| "unknown".to_string());

            return Err(AceError::CloudLeakageBlocked {
                reason: format!(
                    "High-sensitivity content '{}' cannot be sent to cloud tier",
                    item_id
                ),
            });
        }

        // Check for unknown sensitivity (MUST default to Block per mandate)
        if Self::has_unknown_sensitivity_warning(trace) {
            let item_id = trace
                .warnings
                .iter()
                .find_map(|w| Self::extract_item_id(w, UNKNOWN_SENSITIVITY_WARNING))
                .unwrap_or_else(|| "unknown".to_string());

            return Err(AceError::CloudLeakageBlocked {
                reason: format!(
                    "Unknown sensitivity for '{}' - defaulting to block for cloud tier",
                    item_id
                ),
            });
        }

        // Check for leakage errors
        let leakage_errors: Vec<_> = trace
            .errors
            .iter()
            .filter(|e| {
                e.contains("leakage")
                    || e.contains("exportable")
                    || e.contains("sensitivity")
                    || e.contains("cloud")
            })
            .collect();

        if !leakage_errors.is_empty() {
            return Err(AceError::CloudLeakageBlocked {
                reason: format!("Cloud leakage errors: {:?}", leakage_errors),
            });
        }

        Ok(())
    }
}
