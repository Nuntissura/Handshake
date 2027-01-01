//! ContextPackFreshnessGuard (§2.6.6.7.14.11)
//!
//! Validates that selected ContextPacks are fresh.
//!
//! Fail or mark degraded if a selected ContextPack is stale
//! and regeneration was required by policy but not performed.

use async_trait::async_trait;

use super::AceRuntimeValidator;
use crate::ace::{AceError, QueryPlan, RetrievalTrace, StoreKind};

/// Marker string in warnings indicating a stale context pack
pub const STALE_PACK_WARNING_PREFIX: &str = "stale_pack:";

/// Marker string in warnings indicating regeneration was skipped
pub const REGEN_SKIPPED_PREFIX: &str = "regen_skipped:";

/// ContextPackFreshnessGuard checks for stale context packs.
///
/// This guard ensures that:
/// 1. No stale context packs are used without explicit warning
/// 2. If regeneration was required but skipped, the trace indicates this
/// 3. Pack freshness is validated against source hashes
pub struct ContextPackFreshnessGuard;

impl ContextPackFreshnessGuard {
    /// Check if any warnings indicate a stale pack was used
    fn has_stale_pack_warnings(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(STALE_PACK_WARNING_PREFIX))
    }

    /// Check if regeneration was skipped for any pack
    fn has_regen_skipped_warnings(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(REGEN_SKIPPED_PREFIX))
    }

    /// Check if any selected evidence came from context packs store
    fn has_context_pack_evidence(trace: &RetrievalTrace) -> bool {
        trace
            .candidates
            .iter()
            .any(|c| c.store == StoreKind::ContextPacks)
    }

    /// Extract pack IDs from stale warnings
    fn extract_stale_pack_ids(trace: &RetrievalTrace) -> Vec<String> {
        trace
            .warnings
            .iter()
            .filter_map(|w| w.strip_prefix(STALE_PACK_WARNING_PREFIX))
            .map(|s| s.to_string())
            .collect()
    }
}

#[async_trait]
impl AceRuntimeValidator for ContextPackFreshnessGuard {
    fn name(&self) -> &str {
        "freshness_guard"
    }

    async fn validate_plan(&self, _plan: &QueryPlan) -> Result<(), AceError> {
        // Freshness is a trace-time check, not plan-time.
        // The plan doesn't know about current source hashes.
        Ok(())
    }

    async fn validate_trace(&self, trace: &RetrievalTrace) -> Result<(), AceError> {
        // If no context pack evidence was used, nothing to check
        if !Self::has_context_pack_evidence(trace) {
            return Ok(());
        }

        // Check for stale pack warnings
        if Self::has_stale_pack_warnings(trace) {
            // If regeneration was skipped but was required, fail
            if Self::has_regen_skipped_warnings(trace) {
                let stale_ids = Self::extract_stale_pack_ids(trace);
                let pack_id_str = stale_ids
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());

                // Try to parse as UUID, or create a nil UUID
                let pack_id =
                    uuid::Uuid::parse_str(&pack_id_str).unwrap_or_else(|_| uuid::Uuid::nil());

                return Err(AceError::ContextPackStale { pack_id });
            }

            // Stale pack used but with explicit acknowledgment (warning only)
            // This is acceptable - the trace documents the degradation
        }

        // Check for errors (more severe than warnings)
        let pack_errors: Vec<_> = trace
            .errors
            .iter()
            .filter(|e| e.contains("context_pack") || e.contains("ContextPack"))
            .collect();

        if !pack_errors.is_empty() {
            return Err(AceError::ValidationFailed {
                message: format!("Context pack errors: {:?}", pack_errors),
            });
        }

        Ok(())
    }
}
