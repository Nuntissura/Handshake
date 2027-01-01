//! MT-044: Typed `Kb003EventEnvelope` emission for promotion lifecycle.
//!
//! Acceptance (MT-044): "Validation Preflight: preflight descriptors, tools,
//! capabilities, policy mode, paths, and budget. Missing tools produce
//! BLOCKED/UNSUPPORTED, not silent skip."
//!
//! The Batch D validation runner already encodes BLOCKED/UNSUPPORTED via
//! `ValidationStatus`. This module is the promotion-side mirror: every
//! promotion lifecycle event is *typed* and travels through the
//! `Kb003EventEnvelope`, so a downstream consumer (EventLedger, projection
//! rebuilder, audit replay) never has to guess the event shape or origin.
//!
//! Style template: `kernel::validation::report.rs` uses const-string event
//! types from `kb003_schemas`. We do the same here so the EventLedger sees a
//! consistent KB003 event vocabulary.

use uuid::Uuid;

use crate::kernel::kb003_schemas::{
    EVENT_KB003_PROMOTION_DECIDED, EVENT_KB003_PROMOTION_RECEIPT_ISSUED,
    EVENT_KB003_PROMOTION_REJECTED, Kb003EventEnvelope,
};

use super::decision::PromotionDecisionV1;
use super::receipt::PromotionReceiptV1;

/// Typed errors returned by the promotion event builders. Replaces the prior
/// silent `Uuid::nil()` fallback in `parse_run_id`: a malformed
/// `sandbox_run_id` is now an upstream-visible error instead of being papered
/// over with a zero-UUID that would still write a "valid-looking" envelope.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventBuildError {
    #[error("sandbox run id `{raw}` is malformed: {parse_error}")]
    MalformedRunId { raw: String, parse_error: String },
}

/// Build the `Kb003EventEnvelope` for an accepted decision.
pub fn build_promotion_decided_event(
    decision: &PromotionDecisionV1,
    actor: &str,
    session: &str,
    task: &str,
    artifact_refs: Vec<String>,
) -> Result<Kb003EventEnvelope, EventBuildError> {
    let run_id = parse_run_id(&decision.sandbox_run_id)?;
    let mut env = Kb003EventEnvelope::new(
        EVENT_KB003_PROMOTION_DECIDED,
        run_id,
        actor,
        session,
        task,
        &decision.decided_at_utc.to_rfc3339(),
    );
    env.artifact_refs = artifact_refs;
    Ok(env)
}

/// Build the `Kb003EventEnvelope` for a rejected decision.
pub fn build_promotion_rejected_event(
    decision: &PromotionDecisionV1,
    actor: &str,
    session: &str,
    task: &str,
    artifact_refs: Vec<String>,
) -> Result<Kb003EventEnvelope, EventBuildError> {
    let run_id = parse_run_id(&decision.sandbox_run_id)?;
    let mut env = Kb003EventEnvelope::new(
        EVENT_KB003_PROMOTION_REJECTED,
        run_id,
        actor,
        session,
        task,
        &decision.decided_at_utc.to_rfc3339(),
    );
    env.artifact_refs = artifact_refs;
    Ok(env)
}

/// Build the `Kb003EventEnvelope` for a receipt issuance. The receipt id is
/// added to the envelope's `artifact_refs` so downstream consumers can locate
/// the durable receipt without joining tables.
pub fn build_promotion_receipt_issued_event(
    receipt: &PromotionReceiptV1,
    actor: &str,
    session: &str,
    task: &str,
) -> Result<Kb003EventEnvelope, EventBuildError> {
    let run_id = parse_run_id(&receipt.decision.sandbox_run_id)?;
    let mut env = Kb003EventEnvelope::new(
        EVENT_KB003_PROMOTION_RECEIPT_ISSUED,
        run_id,
        actor,
        session,
        task,
        &receipt.issued_at_utc.to_rfc3339(),
    );
    let mut refs = vec![format!("kb003://promotion_receipt/{}", receipt.receipt_id)];
    refs.extend(receipt.artifact_refs.clone());
    env.artifact_refs = refs;
    Ok(env)
}

/// Sandbox run ids carry the `SBX-<uuid>` prefix; the envelope's `run_id` is a
/// raw `Uuid`. Strip the prefix and return a typed `EventBuildError` if the
/// remainder is not a valid UUID. Callers that already hold a typed `Uuid`
/// should construct the envelope directly without round-tripping through a
/// string.
fn parse_run_id(sandbox_run_id: &str) -> Result<Uuid, EventBuildError> {
    let trimmed = sandbox_run_id.trim().trim_start_matches("SBX-");
    Uuid::parse_str(trimmed).map_err(|e| EventBuildError::MalformedRunId {
        raw: sandbox_run_id.to_string(),
        parse_error: e.to_string(),
    })
}
