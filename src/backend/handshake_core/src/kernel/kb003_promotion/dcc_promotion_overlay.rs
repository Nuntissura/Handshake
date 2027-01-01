//! MT-049: DCC promotion overlay — populates the `promotion`,
//! `artifact_refs`, and `outcome` fields of `DccSandboxProjectionV1` from a
//! `PromotionGateOutput`.
//!
//! Acceptance composite:
//! - MT-049 "Validation Replay: re-run descriptor set against same candidate.
//!   Replay records new run ID linked to original." — the overlay reads
//!   *only* from durable receipt + decision rows, so a replay that issues a
//!   new validation_run_id but reuses the same sandbox_run_id projects
//!   correctly when the same overlay is reapplied.
//! - Operator surface acceptance: the projection's `outcome` becomes
//!   `Promoted` exactly when the gate accepted; otherwise the projection
//!   shows the rejection rationale via `DccPromotionSummaryV1.rationale_short`.

use crate::kernel::kb003_promotion::artifact_bundle::Kb003ArtifactBundleV1;
use crate::kernel::kb003_promotion::decision::{PromotionDecisionV1, PromotionOutcome};
use crate::kernel::kb003_promotion::receipt::PromotionReceiptV1;
use crate::kernel::sandbox::dcc_projection::{
    DccPromotionSummaryV1, DccSandboxOutcome, DccSandboxProjectionV1,
};

pub struct DccPromotionOverlay;

impl DccPromotionOverlay {
    /// Mutate `projection` in place so it reflects `decision` + `receipt`.
    /// Both inputs are durable rows the caller already persisted.
    pub fn apply(
        projection: &mut DccSandboxProjectionV1,
        decision: &PromotionDecisionV1,
        receipt: &PromotionReceiptV1,
        bundle: Option<&Kb003ArtifactBundleV1>,
    ) {
        let summary = DccPromotionSummaryV1 {
            decision_id: decision.decision_id.clone(),
            decision: decision.outcome.tag().to_string(),
            receipt_id: Some(receipt.receipt_id.clone()),
            receipt_artifact_ref: Some(format!("kb003://promotion_receipt/{}", receipt.receipt_id)),
            rationale_short: match &decision.outcome {
                PromotionOutcome::Accepted => "accepted".to_string(),
                PromotionOutcome::Rejected { reason } => reason.rationale_short(),
            },
        };
        projection.promotion = Some(summary);

        // Re-derive outcome with the new promotion evidence.
        let has_denial = projection.denial.is_some();
        let has_accepted = matches!(decision.outcome, PromotionOutcome::Accepted);
        projection.outcome =
            DccSandboxOutcome::derive(projection.run_status, has_denial, has_accepted);

        // Surface receipt + bundle handles in the projection's artifact list so
        // operators can open them from DCC without a second join.
        if let Some(b) = bundle {
            for h in &b.handles {
                if !projection.artifact_refs.contains(&h.handle) {
                    projection.artifact_refs.push(h.handle.clone());
                }
                if !projection.artifact_classes_in_view.contains(&h.class) {
                    projection.artifact_classes_in_view.push(h.class);
                }
            }
        }
        let receipt_handle = format!("kb003://promotion_receipt/{}", receipt.receipt_id);
        if !projection.artifact_refs.contains(&receipt_handle) {
            projection.artifact_refs.push(receipt_handle);
        }
        if !projection
            .artifact_classes_in_view
            .contains(&crate::kernel::kb003_artifact_classes::Kb003ArtifactClass::PromotionReceipt)
        {
            projection
                .artifact_classes_in_view
                .push(crate::kernel::kb003_artifact_classes::Kb003ArtifactClass::PromotionReceipt);
        }
    }
}
