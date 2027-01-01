//! Deterministic evidence integrity only; no authentication or live authority.

use crate::canonical::{
    body_content_hash, canonical_event_payload_hash, canonical_receipt_bytes, validate_body,
    validate_event_key,
};
use crate::domain::{
    CanonicalEventPayload, PurePreparedRoleIntent,
    PureVerifiedRoleEvidence, Purpose, ResolutionExpectation, RetryDisposition, RoleError,
    RoleEvidenceRef, RoleReceipt, StageAckKey,
};

pub fn verify_receipt(
    receipt: &RoleReceipt,
    payload: &CanonicalEventPayload,
    expected: &ResolutionExpectation,
) -> Result<PureVerifiedRoleEvidence, RoleError> {
    validate_body(&receipt.body)?;
    validate_event_key(&receipt.event)?;
    validate_event_key(&payload.key)?;
    if body_content_hash(&receipt.body)? != receipt.content_hash {
        return Err(RoleError::ContentHashMismatch);
    }
    if receipt.event != payload.key {
        return Err(RoleError::EventIdentityMismatch);
    }
    if payload.payload_json.as_bytes() != canonical_receipt_bytes(receipt)?.as_slice() {
        return Err(RoleError::PayloadMismatch);
    }
    if canonical_event_payload_hash(&payload.payload_json)? != payload.payload_hash {
        return Err(RoleError::EventHashMismatch);
    }
    let body = &receipt.body;
    for (field, matches) in [
        ("receipt_scope", body.scope == expected.receipt_scope),
        ("role", body.role == expected.role),
        ("run", body.run == expected.run),
        ("subject", body.subject == expected.subject),
        ("purpose", body.purpose == expected.purpose),
        ("expected", body.expected == expected.expected),
    ] {
        if !matches {
            return Err(RoleError::BindingMismatch { field });
        }
    }
    let reference = RoleEvidenceRef::parse(&format!(
        "eventledger://role-authority/{}",
        receipt.event.event_id
    ))?;
    PureVerifiedRoleEvidence::new_checked(receipt.clone(), reference)
}

pub fn compare_retry(
    existing: &RoleReceipt,
    incoming: &PurePreparedRoleIntent,
) -> Result<RetryDisposition, RoleError> {
    validate_body(&existing.body)?;
    if body_content_hash(&existing.body)? != existing.content_hash {
        return Err(RoleError::ContentHashMismatch);
    }
    if &existing.body != incoming.body() {
        return Err(RoleError::RetryConflict);
    }
    Ok(RetryDisposition::ExactExisting)
}

pub fn verify_ack(
    prior: &PureVerifiedRoleEvidence,
    acknowledgement: &PureVerifiedRoleEvidence,
    requested: &StageAckKey,
) -> Result<(), RoleError> {
    let prior_body = &prior.receipt().body;
    let ack_body = &acknowledgement.receipt().body;
    if prior_body.purpose != Purpose::PriorSelection {
        return Err(RoleError::AckMismatch { field: "prior_purpose" });
    }
    if ack_body.purpose != Purpose::StageAcknowledgement(requested.clone()) {
        return Err(RoleError::AckMismatch { field: "stage" });
    }
    if prior.reference() != &requested.prior_receipt_ref {
        return Err(RoleError::AckMismatch { field: "prior_receipt_ref" });
    }
    // Each session/version was checked against its own receipt expectation.
    // Their equality or ordering is not a live authorization rule here.
    for (field, matches) in [
        ("role", prior_body.role == ack_body.role),
        ("issuer", prior_body.issuer == ack_body.issuer),
        ("subject", prior_body.subject == ack_body.subject),
        ("run", prior_body.run == ack_body.run),
        ("owner_account_id", prior_body.scope.owner_account_id == ack_body.scope.owner_account_id),
        ("access_space_id", prior_body.scope.access_space_id == ack_body.scope.access_space_id),
        ("workspace_id", prior_body.scope.workspace_id == ack_body.scope.workspace_id),
        ("aggregate_id", prior_body.expected.aggregate_id == ack_body.expected.aggregate_id),
        ("base_ref", prior_body.expected.base_ref == ack_body.expected.base_ref),
        ("base_vector_ref", prior_body.expected.base_vector_ref == ack_body.expected.base_vector_ref),
        ("schema_id", prior_body.expected.schema_id == ack_body.expected.schema_id),
        ("designation", prior_body.designation == ack_body.designation),
        ("validator_execution", prior_body.validator_execution == ack_body.validator_execution),
    ] {
        if !matches {
            return Err(RoleError::AckMismatch { field });
        }
    }
    Ok(())
}
