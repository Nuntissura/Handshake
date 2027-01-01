//! Deterministic declaration integrity; no invocation, authority, or settlement is attested.

use serde_json::Value;

use crate::domain::{
    DeclaredReviewTransition, PurePreparedReview, ReviewError, ReviewState, ReviewTask,
    UnsettledPhase, ValidatorArtifactReviewRequest,
};
use crate::report::{
    canonical_hash, canonical_request_bytes, canonical_task_bytes, preflight_value, task_hash,
    validate_request, validate_task,
};

const CONTEXT_LIMIT: usize = 8 * 1024 * 1024;
const TASK_LIMIT: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PureCheckedTransition {
    transition: DeclaredReviewTransition,
}

impl PureCheckedTransition {
    pub fn transition(&self) -> &DeclaredReviewTransition {
        &self.transition
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExactExisting;

pub fn prepare_review(
    request: &ValidatorArtifactReviewRequest,
    canonical_context_bundle: &Value,
) -> Result<PurePreparedReview, ReviewError> {
    validate_request(request)?;
    preflight_value(canonical_context_bundle, "context_bundle", CONTEXT_LIMIT)?;
    let context_bundle_hash = canonical_hash(canonical_context_bundle)?;
    if context_bundle_hash != request.context_bundle_sha256 {
        return Err(ReviewError::ContextHashMismatch);
    }

    let bound_value = canonical_context_bundle
        .pointer("/allowed_context/validator_artifact_review_task")
        .ok_or(ReviewError::TaskMismatch)?;
    preflight_value(bound_value, "task", TASK_LIMIT)?;
    let bound_task: ReviewTask =
        serde_json::from_value(bound_value.clone()).map_err(|_| ReviewError::TaskMismatch)?;
    validate_task(&bound_task)?;
    if bound_task != request.task
        || canonical_task_bytes(&bound_task)? != canonical_task_bytes(&request.task)?
    {
        return Err(ReviewError::TaskMismatch);
    }

    let request_value = serde_json::to_value(request).map_err(|e| ReviewError::Json(e.to_string()))?;
    PurePreparedReview::new_checked(
        request.clone(),
        canonical_hash(&request_value)?,
        task_hash(&request.task)?,
        context_bundle_hash,
    )
}

pub fn compare_retry(
    existing: &ValidatorArtifactReviewRequest,
    incoming: &ValidatorArtifactReviewRequest,
) -> Result<ExactExisting, ReviewError> {
    validate_request(existing)?;
    validate_request(incoming)?;
    if canonical_request_bytes(existing)? == canonical_request_bytes(incoming)? {
        Ok(ExactExisting)
    } else {
        Err(ReviewError::OperationConflict {
            operation_id: incoming.operation_id,
        })
    }
}

pub fn check_transition(
    transition: &DeclaredReviewTransition,
) -> Result<PureCheckedTransition, ReviewError> {
    use ReviewState::*;
    let valid = matches!(
        (&transition.from, &transition.to),
        (Prepared, Invoking | Cancelled | Failed)
            | (Invoking, OutputReady | Cancelled | Failed | Unsettled(UnsettledPhase::Invocation))
            | (OutputReady, PublicationPending | Cancelled | Failed)
            | (PublicationPending, Published | Cancelled | Failed | Unsettled(UnsettledPhase::Publication))
            | (Unsettled(UnsettledPhase::Invocation), OutputReady | Cancelled | Failed)
            | (Unsettled(UnsettledPhase::Publication), Published | Cancelled | Failed)
    );
    if !valid {
        return Err(ReviewError::InvalidTransition {
            from: transition.from.clone(),
            to: transition.to.clone(),
        });
    }
    Ok(PureCheckedTransition { transition: transition.clone() })
}
