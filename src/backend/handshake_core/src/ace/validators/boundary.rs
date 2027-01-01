//! JobBoundaryRoutingGuard (§2.6.6.7.11.7)
//!
//! Ensures job routing invariants are maintained:
//! - policy_profile_id MUST NOT change mid-job
//! - model_tier MUST NOT change mid-job
//! - layer_scope MUST NOT change mid-job

use async_trait::async_trait;

use super::AceRuntimeValidator;
use crate::ace::{AceError, QueryPlan, RetrievalTrace};

/// Marker in trace warnings indicating policy changed mid-job
pub const POLICY_CHANGED_WARNING: &str = "boundary:policy_changed";

/// Marker in trace warnings indicating model tier changed mid-job
pub const MODEL_TIER_CHANGED_WARNING: &str = "boundary:model_tier_changed";

/// Marker in trace warnings indicating layer scope changed mid-job
pub const LAYER_SCOPE_CHANGED_WARNING: &str = "boundary:layer_scope_changed";

/// JobBoundaryRoutingGuard ensures routing invariants hold for job duration.
///
/// Per §2.6.6.7.11.7:
/// - policy_profile_id MUST NOT change since initial AIJob creation
/// - model_tier MUST NOT change since initial AIJob creation
/// - layer_scope MUST NOT change since initial AIJob creation
pub struct JobBoundaryRoutingGuard;

impl JobBoundaryRoutingGuard {
    /// Check if trace has policy changed warning
    fn has_policy_changed(trace: &RetrievalTrace) -> Option<(String, String)> {
        trace
            .warnings
            .iter()
            .find(|w| w.starts_with(POLICY_CHANGED_WARNING))
            .and_then(|w| Self::extract_change_info(w, POLICY_CHANGED_WARNING))
    }

    /// Check if trace has model tier changed warning
    fn has_model_tier_changed(trace: &RetrievalTrace) -> Option<(String, String)> {
        trace
            .warnings
            .iter()
            .find(|w| w.starts_with(MODEL_TIER_CHANGED_WARNING))
            .and_then(|w| Self::extract_change_info(w, MODEL_TIER_CHANGED_WARNING))
    }

    /// Check if trace has layer scope changed warning
    fn has_layer_scope_changed(trace: &RetrievalTrace) -> Option<(String, String)> {
        trace
            .warnings
            .iter()
            .find(|w| w.starts_with(LAYER_SCOPE_CHANGED_WARNING))
            .and_then(|w| Self::extract_change_info(w, LAYER_SCOPE_CHANGED_WARNING))
    }

    /// Extract change info (original, current) from warning
    /// Expected format: "prefix:original:current"
    fn extract_change_info(warning: &str, prefix: &str) -> Option<(String, String)> {
        let rest = warning.strip_prefix(prefix)?;
        let parts: Vec<&str> = rest.split(':').filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            Some((parts[0].to_string(), parts[1].to_string()))
        } else {
            Some(("unknown".to_string(), "unknown".to_string()))
        }
    }
}

#[async_trait]
impl AceRuntimeValidator for JobBoundaryRoutingGuard {
    fn name(&self) -> &str {
        "job_boundary_routing_guard"
    }

    async fn validate_plan(&self, _plan: &QueryPlan) -> Result<(), AceError> {
        // Boundary validation is at trace time when we can compare to initial state
        Ok(())
    }

    async fn validate_trace(&self, trace: &RetrievalTrace) -> Result<(), AceError> {
        // Check for policy change
        if let Some((original, current)) = Self::has_policy_changed(trace) {
            return Err(AceError::JobBoundaryViolation {
                field: "policy_profile_id".to_string(),
                original,
                current,
            });
        }

        // Check for model tier change
        if let Some((original, current)) = Self::has_model_tier_changed(trace) {
            return Err(AceError::JobBoundaryViolation {
                field: "model_tier".to_string(),
                original,
                current,
            });
        }

        // Check for layer scope change
        if let Some((original, current)) = Self::has_layer_scope_changed(trace) {
            return Err(AceError::JobBoundaryViolation {
                field: "layer_scope".to_string(),
                original,
                current,
            });
        }

        // Check for boundary errors
        let boundary_errors: Vec<_> = trace
            .errors
            .iter()
            .filter(|e| {
                e.contains("boundary")
                    || e.contains("policy_profile")
                    || e.contains("model_tier")
                    || e.contains("layer_scope")
            })
            .collect();

        if !boundary_errors.is_empty() {
            return Err(AceError::JobBoundaryViolation {
                field: "unknown".to_string(),
                original: "unknown".to_string(),
                current: format!("errors: {:?}", boundary_errors),
            });
        }

        Ok(())
    }
}
