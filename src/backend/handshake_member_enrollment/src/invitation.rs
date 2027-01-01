//! Pure invitation comparisons and transition data. None of these results grants authority.
//! Hosts own authentication, purpose-bound hashing, atomic persistence and settlement.

use crate::command_plan::{
    encode_enrollment, EnrollmentDescriptor, RevocationRequest, StagedIdentity, Timestamp,
};
use std::fmt;
use uuid::Uuid;

/// A missing canonical observation remains unknown, never evidence of no commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorComparison {
    Exact,
    Different,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeadlineError {
    Overflow,
    NoValidity,
    InvalidExpiry,
}

/// Recompute every captured bound. The sixty seconds is a maximum, never a floor.
pub fn maximum_deadline(descriptor: &EnrollmentDescriptor) -> Result<Timestamp, DeadlineError> {
    let issued = descriptor.issued_at();
    let mut limit = issued
        .checked_add_seconds(60)
        .map_err(|_| DeadlineError::Overflow)?;
    limit = limit.min(descriptor.session_expires_at());
    for source in [descriptor.enroll_source(), descriptor.assignment_source()] {
        if let Some(expiry) = source.grant_expires_at() {
            limit = limit.min(expiry);
        }
    }
    if let Some(expiry) = descriptor.policy_expires_at() {
        limit = limit.min(expiry);
    }
    if limit <= issued {
        return Err(DeadlineError::NoValidity);
    }
    Ok(limit)
}

/// Shorter expiries are valid; a descriptor cannot extend any captured bound.
pub fn validate_expiry(descriptor: &EnrollmentDescriptor) -> Result<(), DeadlineError> {
    let limit = maximum_deadline(descriptor)?;
    if descriptor.expires_at() <= descriptor.issued_at() || descriptor.expires_at() > limit {
        return Err(DeadlineError::InvalidExpiry);
    }
    Ok(())
}

/// Equality uses B's single encoding, with no second serialization or normalization.
pub fn compare_descriptor(
    expected: &EnrollmentDescriptor,
    observed_bytes: Option<&[u8]>,
) -> Result<DescriptorComparison, crate::command_plan::PlanError> {
    let Some(observed) = observed_bytes else {
        return Ok(DescriptorComparison::Unknown);
    };
    let expected_bytes = encode_enrollment(expected)?;
    Ok(if expected_bytes == observed {
        DescriptorComparison::Exact
    } else {
        DescriptorComparison::Different
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvitationStatus {
    Active,
    Consumed,
    Revoked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityStatus {
    Disabled,
    Enabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceStatus {
    Disabled,
    Active,
}

/// Raw supplied state, not a canonical-read or authorization witness.
pub struct InvitationSnapshot<'a> {
    pub descriptor: &'a EnrollmentDescriptor,
    pub observed_descriptor_bytes: Option<&'a [u8]>,
    pub status: InvitationStatus,
    pub account_status: IdentityStatus,
    pub principal_status: IdentityStatus,
    pub space_status: SpaceStatus,
}

/// Supplied comparison data only. Digest equality is not cryptographic verification.
/// Recipient/password/current-authorizer checks remain separate host responsibilities.
pub struct RedemptionAttempt<'a> {
    pub enrollment_operation_id: Uuid,
    pub staged: &'a StagedIdentity,
    pub purpose: &'a str,
    pub token_digest: &'a [u8; 32],
    pub descriptor_digest: &'a [u8; 32],
}

/// All invalid/expired/replayed/disabled cases have one public failure classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvitationDenied;

impl fmt::Display for InvitationDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invitation denied")
    }
}

impl std::error::Error for InvitationDenied {}

/// Proposed state data, not proof that these effects occurred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedemptionTransition {
    pub invitation_status: InvitationStatus,
    pub account_status: IdentityStatus,
    pub principal_status: IdentityStatus,
    pub space_status: SpaceStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevocationTransition {
    pub invitation_status: InvitationStatus,
}

fn require_active_staged(
    snapshot: &InvitationSnapshot<'_>,
    now: Timestamp,
) -> Result<(), InvitationDenied> {
    let descriptor = snapshot.descriptor;
    validate_expiry(descriptor).map_err(|_| InvitationDenied)?;
    if now < descriptor.issued_at()
        || now >= descriptor.expires_at()
        || snapshot.status != InvitationStatus::Active
        || snapshot.account_status != IdentityStatus::Disabled
        || snapshot.principal_status != IdentityStatus::Disabled
        || snapshot.space_status != SpaceStatus::Disabled
        || compare_descriptor(descriptor, snapshot.observed_descriptor_bytes)
            .map_err(|_| InvitationDenied)?
            != DescriptorComparison::Exact
    {
        return Err(InvitationDenied);
    }
    Ok(())
}

pub fn evaluate_redemption(
    snapshot: &InvitationSnapshot<'_>,
    attempt: &RedemptionAttempt<'_>,
    expected_descriptor_digest: &[u8; 32],
    now: Timestamp,
) -> Result<RedemptionTransition, InvitationDenied> {
    require_active_staged(snapshot, now)?;
    let descriptor = snapshot.descriptor;
    if attempt.enrollment_operation_id != descriptor.operation_id()
        || attempt.staged != descriptor.staged()
        || attempt.purpose != "identity_enrollment"
        || attempt.token_digest != descriptor.token_digest()
        || attempt.descriptor_digest != expected_descriptor_digest
    {
        return Err(InvitationDenied);
    }
    Ok(RedemptionTransition {
        invitation_status: InvitationStatus::Consumed,
        account_status: IdentityStatus::Enabled,
        principal_status: IdentityStatus::Enabled,
        space_status: SpaceStatus::Active,
    })
}

/// A distinct revocation request links to the immutable original enrollment.
/// Its current revoker need not be the original enroller; host authorization is mandatory.
pub fn evaluate_revocation(
    snapshot: &InvitationSnapshot<'_>,
    request: &RevocationRequest,
    expected_descriptor_digest: &[u8; 32],
    now: Timestamp,
) -> Result<RevocationTransition, InvitationDenied> {
    require_active_staged(snapshot, now)?;
    let descriptor = snapshot.descriptor;
    if request.request_id().is_nil()
        || request.request_id() == descriptor.operation_id()
        || request.enrollment_operation_id() != descriptor.operation_id()
        || request.staged() != descriptor.staged()
        || request.administrator_resource() != descriptor.administrator_resource()
        || request.original_descriptor_digest() != expected_descriptor_digest
    {
        return Err(InvitationDenied);
    }
    Ok(RevocationTransition {
        invitation_status: InvitationStatus::Revoked,
    })
}
