//! MT-045/046/047/048: `PromotionGate` — the single `evaluate(...)` entry
//! point that produces a typed `PromotionDecisionV1` and persists the
//! corresponding `PromotionReceiptV1` through `Kb003Storage`.
//!
//! Acceptance composite:
//! - MT-045 "Deterministic Check Batch: blocking check failure prevents
//!   promotion" — `ValidationReport::aggregate_blocks_promotion()` short-
//!   circuits to `PromotionRejectionReason::ValidationFailure` before any
//!   approval or artifact check runs.
//! - MT-046 "Validation Evidence Bundle: validation report can be inspected
//!   offline" — the gate carries `report_artifact_ref` into the rejection
//!   reason and into the receipt's `artifact_refs`, so the bundle is the
//!   single offline-inspectable source for failed promotions.
//! - MT-047 "Finding Normalization: raw logs are not the only finding source"
//!   — the gate records each blocking descriptor name verbatim into the
//!   rejection reason, normalised from `ValidationReport::counts_by_tag`.
//! - MT-048 "Advisory vs Blocking Rules: advisory failure is visible but does
//!   not block unless configured" — the gate uses
//!   `ValidationReport::aggregate_blocks_promotion()` (which already
//!   classifies advisory as non-blocking by default) but also exposes
//!   `PromotionGateInputs::treat_advisory_as_blocking` so an operator can opt
//!   into strict mode without changing the descriptor classification.
//!
//! Idempotency mechanism (MT-014 / packet acceptance):
//! - The caller supplies `idempotency_key`. The gate computes the receipt
//!   payload hash via `PromotionReceiptV1::compute_payload_hash`. The storage
//!   layer keys on `(idempotency_key, payload_hash)`. Retrying with the same
//!   payload returns the original receipt id; retrying with a different
//!   payload surfaces as `PromotionRejectionReason::DuplicateIdempotencyKey`
//!   (mapped from `Kb003StorageError::IdempotencyConflict`).

use crate::kernel::kb003_promotion::artifact_bundle::Kb003ArtifactBundleV1;
use crate::kernel::kb003_promotion::decision::{
    PromotionDecisionV1, PromotionOutcome, PromotionRejectionReason,
};
use crate::kernel::kb003_promotion::receipt::PromotionReceiptV1;
use crate::kernel::mte_authority_mutation_boundary::AuthorityMutationActor;
use crate::kernel::sandbox::denial::SandboxDenialRecordV1;
use crate::kernel::sandbox::run::{SandboxRunStatus, SandboxRunV1};
use crate::kernel::validation::report::ValidationReport;
use crate::kernel::validation::status::ValidationStatus;
use crate::storage::kb003_storage::{
    Kb003Storage, Kb003StorageError, PromotionDecisionRowV1, PromotionReceiptRowV1,
};

/// Operator approval evidence the gate requires before issuing an Accepted
/// decision. Constructed from an operator-review receipt; the gate refuses
/// fixture-looking evidence so the proof surface cannot be spoofed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorApprovalEvidence {
    pub operator_id: String,
    pub review_receipt_id: String,
    pub approval_source: String,
    pub reason: String,
}

impl OperatorApprovalEvidence {
    /// Build operator evidence. Returns `MissingApproval` rejection-eligible
    /// values via `validate_field_present` so the gate can route them through
    /// the typed rejection-reason taxonomy instead of panicking.
    pub fn new(
        operator_id: impl Into<String>,
        review_receipt_id: impl Into<String>,
        approval_source: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            operator_id: operator_id.into(),
            review_receipt_id: review_receipt_id.into(),
            approval_source: approval_source.into(),
            reason: reason.into(),
        }
    }

    /// Returns the first missing field name, if any.
    pub fn missing_field(&self) -> Option<&'static str> {
        if self.operator_id.trim().is_empty() {
            return Some("operator_id");
        }
        if self.review_receipt_id.trim().is_empty() {
            return Some("review_receipt_id");
        }
        if self.approval_source.trim().is_empty() {
            return Some("approval_source");
        }
        if self.reason.trim().is_empty() {
            return Some("reason");
        }
        None
    }

    /// Approval source must be `operator_review_receipt` and the
    /// review_receipt_id must not look fixture-like.
    ///
    /// H-C3 fix (same as mte_lane_settlement.rs): the free-form `reason`
    /// field MUST NOT be scanned. A legitimate operator describing what they
    /// validated (e.g. `reason: "kernel-proof passing"`) was being flagged
    /// as fake evidence. Identifying fields only.
    pub fn looks_fixture(&self) -> bool {
        let needle = |s: &str| {
            let lower = s.to_ascii_lowercase();
            lower.contains("fixture") || lower.contains("kernel-proof")
        };
        needle(&self.operator_id)
            || needle(&self.review_receipt_id)
            || needle(&self.approval_source)
    }
}

/// All inputs the promotion gate inspects in one call. Bundled into a struct
/// so the signature stays stable when new evidence fields are added.
pub struct PromotionGateInputs<'a> {
    pub sandbox_run: &'a SandboxRunV1,
    pub validation_report: &'a ValidationReport,
    pub validation_run_id: String,
    pub artifact_bundle: &'a Kb003ArtifactBundleV1,
    pub approval: OperatorApprovalEvidence,
    pub idempotency_key: String,
    pub required_artifact_refs: Vec<String>,
    pub latest_known_run_id: Option<String>,
    pub denial: Option<&'a SandboxDenialRecordV1>,
    pub policy_version_id: String,
    pub report_artifact_ref: Option<String>,
    pub treat_advisory_as_blocking: bool,
    /// KB003 remediation H3: when true, the aggregator ALSO blocks on
    /// Advisory descriptors returning `Unsupported`. Default false — gating
    /// descriptors returning `Unsupported` are always blocked via
    /// `aggregate_blocks_promotion_for_kind`.
    pub treat_unsupported_as_blocking_for_advisory: bool,
}

/// Persisted output of `PromotionGate::evaluate`.
#[derive(Debug, Clone)]
// M-B1 fix: stored_receipt_id is Option<String>. `None` means the rejection
// receipt was not persisted (e.g. StorageFailure where storage refused
// both the decision row AND the receipt row). Callers MUST treat `None` as
// a signal that the rejection only exists in the returned value and they
// own logging it elsewhere (out-of-band event ledger, monitoring, etc.).
pub struct PromotionGateOutput {
    pub decision: PromotionDecisionV1,
    pub receipt: PromotionReceiptV1,
    pub stored_receipt_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PromotionGateError {
    #[error("decision recorded but storage rejected the row: {0}")]
    DecisionStorage(Kb003StorageError),
}

pub struct PromotionGate;

impl PromotionGate {
    /// Evaluate inputs and persist the resulting receipt. The returned
    /// `PromotionGateOutput.decision.outcome` tells the caller whether the
    /// candidate was Accepted or Rejected (with a typed reason). The receipt
    /// is always issued — even for rejections — so the operator surface can
    /// show what was decided and why.
    pub fn evaluate<S: Kb003Storage>(
        inputs: PromotionGateInputs<'_>,
        storage: &mut S,
    ) -> Result<PromotionGateOutput, PromotionGateError> {
        let decision = Self::decide(&inputs);
        let receipt = PromotionReceiptV1::new(
            decision.clone(),
            inputs.idempotency_key.clone(),
            Some(inputs.artifact_bundle.bundle_id),
            Some(inputs.artifact_bundle.bundle_sha256.clone()),
            Self::receipt_artifact_refs(&inputs),
        );

        // Persist the decision row first; the receipt insert is what enforces
        // idempotency.
        let decision_row = PromotionDecisionRowV1 {
            decision_id: decision.decision_id.clone(),
            validation_run_id: inputs.validation_run_id.clone(),
            decision: decision.outcome.tag().to_string(),
            rationale_short: match &decision.outcome {
                PromotionOutcome::Accepted => "accepted".to_string(),
                PromotionOutcome::Rejected { reason } => reason.rationale_short(),
            },
            decided_at_utc: decision.decided_at_utc.to_rfc3339(),
        };
        if let Err(e) =
            storage.insert_promotion_decision(&decision_row, AuthorityMutationActor::PromotionGate)
        {
            // Storage failure folds into a typed rejection so callers still get
            // a receipt explaining what happened. H4 fix: the rejection-reason
            // body still carries the raw error string (for rationale_short and
            // any on-disk surface that reads the body), but the receipt's
            // `payload_hash` is computed from a bucketed
            // `NormalisedStorageErrorKind` via
            // `PromotionRejectionReason::canonical_hash_projection`, so two
            // retries of the same logical storage failure (worded differently)
            // produce IDENTICAL payload_hash values and the idempotency dedup
            // fires correctly. The raw string is preserved on the receipt's
            // `storage_error_detail` for observability.
            let raw_error = e.to_string();
            let fallback = PromotionDecisionV1::rejected(
                decision.sandbox_run_id.clone(),
                inputs.validation_run_id.clone(),
                PromotionRejectionReason::StorageFailure {
                    storage_error: raw_error.clone(),
                },
            );
            let fallback_receipt = PromotionReceiptV1::new_with_storage_error_detail(
                fallback.clone(),
                inputs.idempotency_key.clone(),
                Some(inputs.artifact_bundle.bundle_id),
                Some(inputs.artifact_bundle.bundle_sha256.clone()),
                Self::receipt_artifact_refs(&inputs),
                Some(raw_error),
            );
            // H-B2 fix: try to persist the rejection receipt anyway. The
            // decision-row insert failed, but the receipt row table may still
            // be writable (e.g. a partial storage outage scoped to one table).
            // If the receipt insert also fails, we surface `None` for
            // `stored_receipt_id` so the caller knows the rejection only exists
            // in-memory and owns out-of-band logging.
            let fallback_row = PromotionReceiptRowV1 {
                receipt_id: fallback_receipt.receipt_id.clone(),
                decision_id: fallback.decision_id.clone(),
                idempotency_key: fallback_receipt.idempotency_key.clone(),
                payload_hash: fallback_receipt.payload_hash.clone(),
                artifact_ref: inputs.report_artifact_ref.clone(),
                issued_at_utc: fallback_receipt.issued_at_utc.to_rfc3339(),
            };
            let stored_receipt_id = storage
                .insert_promotion_receipt(&fallback_row, AuthorityMutationActor::PromotionGate)
                .ok();
            return Ok(PromotionGateOutput {
                decision: fallback,
                receipt: fallback_receipt,
                stored_receipt_id,
            });
        }

        let row = PromotionReceiptRowV1 {
            receipt_id: receipt.receipt_id.clone(),
            decision_id: decision.decision_id.clone(),
            idempotency_key: receipt.idempotency_key.clone(),
            payload_hash: receipt.payload_hash.clone(),
            artifact_ref: inputs.report_artifact_ref.clone(),
            issued_at_utc: receipt.issued_at_utc.to_rfc3339(),
        };

        match storage.insert_promotion_receipt(&row, AuthorityMutationActor::PromotionGate) {
            Ok(stored_receipt_id) => Ok(PromotionGateOutput {
                decision,
                receipt,
                stored_receipt_id: Some(stored_receipt_id),
            }),
            Err(Kb003StorageError::IdempotencyConflict {
                key,
                existing_hash,
                new_hash,
            }) => {
                let dup_reason = PromotionRejectionReason::DuplicateIdempotencyKey {
                    idempotency_key: key,
                    existing_payload_hash: existing_hash,
                    new_payload_hash: new_hash,
                };
                let dup_decision = PromotionDecisionV1::rejected(
                    decision.sandbox_run_id.clone(),
                    inputs.validation_run_id.clone(),
                    dup_reason,
                );
                let dup_receipt = PromotionReceiptV1::new(
                    dup_decision.clone(),
                    inputs.idempotency_key.clone(),
                    Some(inputs.artifact_bundle.bundle_id),
                    Some(inputs.artifact_bundle.bundle_sha256.clone()),
                    Self::receipt_artifact_refs(&inputs),
                );
                Ok(PromotionGateOutput {
                    decision: dup_decision,
                    receipt: dup_receipt,
                    stored_receipt_id: None,
                })
            }
            Err(other) => Err(PromotionGateError::DecisionStorage(other)),
        }
    }

    /// Pure decision logic separated from storage so unit tests can exercise
    /// the rejection taxonomy without a backend.
    pub fn decide(inputs: &PromotionGateInputs<'_>) -> PromotionDecisionV1 {
        // 1. Stale candidate: caller knows a newer run id.
        if let Some(latest) = &inputs.latest_known_run_id {
            if latest != &inputs.sandbox_run.run_id.0 {
                return PromotionDecisionV1::rejected(
                    inputs.sandbox_run.run_id.0.clone(),
                    inputs.validation_run_id.clone(),
                    PromotionRejectionReason::StaleCandidate {
                        candidate_run_id: inputs.sandbox_run.run_id.0.clone(),
                        latest_run_id: latest.clone(),
                    },
                );
            }
        }

        // 2. Policy denial: sandbox produced a denial record.
        if let Some(denial) = inputs.denial {
            return PromotionDecisionV1::rejected(
                inputs.sandbox_run.run_id.0.clone(),
                inputs.validation_run_id.clone(),
                PromotionRejectionReason::PolicyDenial {
                    denial_id: denial.denial_id.clone(),
                    policy_version_id: inputs.policy_version_id.clone(),
                    capability: denial.capability.map(|c| c.as_str().to_string()),
                },
            );
        }

        // 3. Candidate must be in Completed state. Rejected sandbox runs go to
        // PolicyDenial above when a denial exists; otherwise treat as stale.
        if !matches!(inputs.sandbox_run.status, SandboxRunStatus::Completed) {
            return PromotionDecisionV1::rejected(
                inputs.sandbox_run.run_id.0.clone(),
                inputs.validation_run_id.clone(),
                PromotionRejectionReason::StaleCandidate {
                    candidate_run_id: inputs.sandbox_run.run_id.0.clone(),
                    latest_run_id: format!(
                        "{} (status {})",
                        inputs.sandbox_run.run_id.0,
                        inputs.sandbox_run.status.as_str()
                    ),
                },
            );
        }

        // 4. Validation gate: aggregate first (KB003 H3 kind-aware: gating +
        // Unsupported blocks; optionally advisory + Unsupported under strict
        // flag), then promote advisory-only if strict mode opted in.
        let blocking = inputs
            .validation_report
            .aggregate_blocks_promotion_for_kind_with_flag(
                inputs.treat_unsupported_as_blocking_for_advisory,
            )
            || (inputs.treat_advisory_as_blocking
                && inputs
                    .validation_report
                    .outcomes
                    .iter()
                    .any(|o| matches!(o.status, ValidationStatus::AdvisoryOnly { .. })));
        if blocking {
            let blocking_outcomes: Vec<String> = inputs
                .validation_report
                .outcomes
                .iter()
                .filter(|o| {
                    o.status.blocks_promotion()
                        || (matches!(o.status, ValidationStatus::Unsupported { .. })
                            && (o.descriptor_kind
                                == crate::kernel::validation::descriptor::DescriptorKind::Gating
                                || inputs.treat_unsupported_as_blocking_for_advisory))
                        || (inputs.treat_advisory_as_blocking
                            && matches!(o.status, ValidationStatus::AdvisoryOnly { .. }))
                })
                .map(|o| o.descriptor_name.clone())
                .collect();
            return PromotionDecisionV1::rejected(
                inputs.sandbox_run.run_id.0.clone(),
                inputs.validation_run_id.clone(),
                PromotionRejectionReason::ValidationFailure {
                    validation_run_id: inputs.validation_run_id.clone(),
                    blocking_outcomes,
                    report_artifact_ref: inputs.report_artifact_ref.clone(),
                },
            );
        }

        // 5. Approval evidence present + well-formed + not fixture-like.
        if let Some(missing) = inputs.approval.missing_field() {
            return PromotionDecisionV1::rejected(
                inputs.sandbox_run.run_id.0.clone(),
                inputs.validation_run_id.clone(),
                PromotionRejectionReason::MissingApproval {
                    missing_field: missing.to_string(),
                },
            );
        }
        if inputs.approval.looks_fixture()
            || inputs.approval.approval_source != "operator_review_receipt"
        {
            return PromotionDecisionV1::rejected(
                inputs.sandbox_run.run_id.0.clone(),
                inputs.validation_run_id.clone(),
                PromotionRejectionReason::MissingApproval {
                    missing_field: "approval_source".to_string(),
                },
            );
        }

        // 6. Required artifacts present in the bundle.
        for required in &inputs.required_artifact_refs {
            let present = inputs
                .artifact_bundle
                .handles
                .iter()
                .any(|h| &h.handle == required);
            if !present {
                return PromotionDecisionV1::rejected(
                    inputs.sandbox_run.run_id.0.clone(),
                    inputs.validation_run_id.clone(),
                    PromotionRejectionReason::MissingArtifact {
                        expected_artifact_ref: required.clone(),
                        bundle_id: Some(inputs.artifact_bundle.bundle_id),
                    },
                );
            }
        }

        // All gates passed.
        PromotionDecisionV1::accepted(
            inputs.sandbox_run.run_id.0.clone(),
            inputs.validation_run_id.clone(),
        )
    }

    fn receipt_artifact_refs(inputs: &PromotionGateInputs<'_>) -> Vec<String> {
        let mut refs: Vec<String> = inputs
            .artifact_bundle
            .handles
            .iter()
            .map(|h| h.handle.clone())
            .collect();
        if let Some(r) = &inputs.report_artifact_ref {
            if !refs.contains(r) {
                refs.push(r.clone());
            }
        }
        refs
    }
}
