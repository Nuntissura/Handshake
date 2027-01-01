//! CacheKeyGuard (§2.6.6.7.14.11)
//!
//! Ensures cache keys are computed and logged for all cacheable stages.
//! Rejects missing keys in strict mode.

use async_trait::async_trait;

use super::AceRuntimeValidator;
use crate::ace::{AceError, DeterminismMode, QueryPlan, RetrievalTrace};

/// Marker string in route_taken indicating cache was checked
pub const CACHE_CHECKED_MARKER: &str = "cache_checked";

/// CacheKeyGuard validates cache key handling.
///
/// This guard ensures that:
/// 1. In strict mode, cache keys are computable (policy_id present, etc.)
/// 2. Cache hit/miss is logged for each route step
/// 3. No cache stages are skipped without documentation
pub struct CacheKeyGuard;

impl CacheKeyGuard {
    /// Check if a query plan has all required fields for cache key computation
    fn can_compute_cache_key(plan: &QueryPlan) -> Result<(), AceError> {
        // Required fields for cache key
        if plan.policy_id.is_empty() {
            return Err(AceError::CacheKeyMissing {
                stage: "query_plan: policy_id is empty".to_string(),
            });
        }

        if plan.query_text.is_empty() {
            return Err(AceError::CacheKeyMissing {
                stage: "query_plan: query_text is empty".to_string(),
            });
        }

        // Route must be non-empty for meaningful caching
        if plan.route.is_empty() {
            return Err(AceError::CacheKeyMissing {
                stage: "query_plan: route is empty".to_string(),
            });
        }

        Ok(())
    }

    /// Check if all route steps have cache_hit field populated
    fn all_routes_have_cache_status(trace: &RetrievalTrace) -> bool {
        trace.route_taken.iter().all(|r| r.cache_hit.is_some())
    }

    /// Get route steps missing cache status
    fn routes_missing_cache_status(trace: &RetrievalTrace) -> Vec<String> {
        trace
            .route_taken
            .iter()
            .filter(|r| r.cache_hit.is_none())
            .map(|r| format!("{:?}", r.store))
            .collect()
    }
}

#[async_trait]
impl AceRuntimeValidator for CacheKeyGuard {
    fn name(&self) -> &str {
        "cache_key_guard"
    }

    async fn validate_plan(&self, plan: &QueryPlan) -> Result<(), AceError> {
        // In strict mode, we require all cache key fields to be present
        if plan.determinism_mode == DeterminismMode::Strict {
            Self::can_compute_cache_key(plan)?;
        }

        // In replay mode, we're more lenient but still want basic validation
        if plan.policy_id.is_empty() && plan.determinism_mode == DeterminismMode::Replay {
            // Just a warning in replay mode, not an error
            // In real implementation: tracing::warn!("policy_id empty in replay mode");
        }

        Ok(())
    }

    async fn validate_trace(&self, trace: &RetrievalTrace) -> Result<(), AceError> {
        // For traces with routes taken, verify cache status was logged
        if !trace.route_taken.is_empty() && !Self::all_routes_have_cache_status(trace) {
            let missing = Self::routes_missing_cache_status(trace);

            // In strict mode (determined by budgets presence), this is an error
            // We check if normalized_query_hash is present as a proxy for strict mode
            if !trace.normalized_query_hash.is_empty() {
                // Check if any route was actually executed (not just planned)
                let executed_routes = trace
                    .route_taken
                    .iter()
                    .filter(|r| r.cache_hit.is_some() || !r.reason.is_empty())
                    .count();

                // If routes were executed but cache status missing, that's a problem
                if executed_routes > 0 && !missing.is_empty() {
                    return Err(AceError::CacheKeyMissing {
                        stage: format!("route_taken: missing cache_hit for {:?}", missing),
                    });
                }
            }
        }

        // Verify rerank cache info if reranking was used
        if trace.rerank.used
            && (trace.rerank.inputs_hash.is_empty() || trace.rerank.outputs_hash.is_empty())
        {
            return Err(AceError::CacheKeyMissing {
                stage: "rerank: inputs_hash or outputs_hash empty".to_string(),
            });
        }

        Ok(())
    }
}
