//! The limit: what a signed-in person with the right for it reads and changes.

use surrealdb::types::{RecordId, SurrealValue};
use surrealdb::{Connection, Surreal};
use uuid::Uuid;

use crate::{again_on_conflict, signed, unsigned, QuotaError};

/// The part of the limit that is the window's, and the most the window may use before a policy can be read.
pub const WINDOW_SHARE_BYTES: u64 = 1 << 30;

const POLICY: &str = "gpu_quota_policy";

/// The numbers a person may change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Graphics memory Handshake may use, over all its processes: [`WINDOW_SHARE_BYTES`] to 1 PiB.
    pub limit_bytes: u64,
    /// Claims that hold memory at once: 1 to 4096.
    pub max_claims: u32,
    /// Submissions one claim may have under way at once: 1 to 1024.
    pub max_in_flight: u32,
}

impl Limits {
    /// The proposal at installation: a card with its own memory keeps the larger of 2 GiB and 10 percent free; of
    /// memory shared with the computer Handshake may use half. `None` when that is less than the window needs: then the
    /// owner chooses.
    pub fn proposed(device_bytes: u64, own_memory: bool) -> Option<Self> {
        let limit_bytes = if own_memory {
            device_bytes.saturating_sub((2 << 30).max(device_bytes / 10))
        } else {
            device_bytes / 2
        };
        (limit_bytes >= WINDOW_SHARE_BYTES).then_some(Self { limit_bytes, max_claims: 256, max_in_flight: 16 })
    }

    fn valid(self) -> Result<Self, QuotaError> {
        let valid = (WINDOW_SHARE_BYTES..=1 << 50).contains(&self.limit_bytes)
            && (1..=4096).contains(&self.max_claims)
            && (1..=1024).contains(&self.max_in_flight);
        valid.then_some(self).ok_or(QuotaError::InvalidLimit)
    }
}

/// A policy and what is counted against it. The totals say nothing about who holds what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyView {
    pub policy: Uuid,
    pub revision: u64,
    pub limits: Limits,
    pub claims: u64,
    /// Promised and not in use yet.
    pub reserved_bytes: u64,
    pub in_use_bytes: u64,
    /// Held after the work ended, or because its end is not known.
    pub kept_back_bytes: u64,
}

#[derive(SurrealValue)]
struct ViewRow {
    revision: i64,
    limit_bytes: i64,
    max_claims: i64,
    max_in_flight: i64,
    claims: Option<i64>,
    reserved_bytes: Option<i64>,
    in_use_bytes: Option<i64>,
    kept_back_bytes: Option<i64>,
}

/// Register the one policy of an installation and its graphics device. `person` is signed in and has the right
/// `register`. `device` is the stable identity of the device, never its generation.
///
/// # Errors
///
/// [`QuotaError::HostQuotaUnavailable`] without the right, [`QuotaError::InvalidLimit`], [`QuotaError::Store`] (also
/// when the installation has a policy for the device already).
pub async fn register<C: Connection>(
    person: &Surreal<C>,
    policy: Uuid,
    installation: &str,
    device: &str,
    limits: Limits,
) -> Result<(), QuotaError> {
    let limits = limits.valid()?;
    let made: Vec<RecordId> = person
        .query(
            "CREATE $policy SET installation = $installation, device = $device, revision = 1, limit_bytes = $limit_bytes, \
             max_claims = $max_claims, max_in_flight = $max_in_flight, state = 'active' RETURN VALUE $policy;",
        )
        .bind(("policy", id(policy)))
        .bind(("installation", installation.to_owned()))
        .bind(("device", device.to_owned()))
        .bind(("limit_bytes", signed(limits.limit_bytes)?))
        .bind(("max_claims", i64::from(limits.max_claims)))
        .bind(("max_in_flight", i64::from(limits.max_in_flight)))
        .await?
        .check()?
        .take(0)?;
    if made.is_empty() {
        return Err(QuotaError::HostQuotaUnavailable);
    }
    Ok(())
}

/// Read a policy. `person` is signed in and has the right `read` for it.
///
/// # Errors
///
/// [`QuotaError::HostQuotaUnavailable`] without the right or the policy: which of the two is not said.
pub async fn read<C: Connection>(person: &Surreal<C>, policy: Uuid) -> Result<PolicyView, QuotaError> {
    let rows: Vec<ViewRow> = person
        .query(
            "LET $sum = (SELECT * FROM $ledger)[0]; \
             SELECT revision, limit_bytes, max_claims, max_in_flight, $sum.claims AS claims, \
             $sum.reserved_bytes AS reserved_bytes, $sum.in_use_bytes AS in_use_bytes, \
             $sum.kept_back_bytes AS kept_back_bytes FROM $policy WHERE state = 'active';",
        )
        .bind(("policy", id(policy)))
        .bind(("ledger", RecordId::new("gpu_quota_ledger", policy.to_string())))
        .await?
        .check()?
        .take(1)?;
    let row = rows.into_iter().next().ok_or(QuotaError::HostQuotaUnavailable)?;
    let small = |value: i64| u32::try_from(value).map_err(|_| QuotaError::InvalidLimit);
    Ok(PolicyView {
        policy,
        revision: unsigned(row.revision),
        limits: Limits {
            limit_bytes: unsigned(row.limit_bytes),
            max_claims: small(row.max_claims)?,
            max_in_flight: small(row.max_in_flight)?,
        },
        claims: unsigned(row.claims.unwrap_or(0)),
        reserved_bytes: unsigned(row.reserved_bytes.unwrap_or(0)),
        in_use_bytes: unsigned(row.in_use_bytes.unwrap_or(0)),
        kept_back_bytes: unsigned(row.kept_back_bytes.unwrap_or(0)),
    })
}

/// Change the limits. `person` is signed in and has the rights `read` and `configure`; `seen_revision` is the revision
/// the change was made on. Memory in use is never taken away: a lower limit refuses new work until there is room.
/// Returns the new revision.
///
/// # Errors
///
/// [`QuotaError::HostQuotaUnavailable`] without the right, [`QuotaError::Changed`] when another change came first,
/// [`QuotaError::InvalidLimit`].
pub async fn configure<C: Connection>(
    person: &Surreal<C>,
    policy: Uuid,
    seen_revision: u64,
    limits: Limits,
) -> Result<u64, QuotaError> {
    let limits = limits.valid()?;
    let seen = signed(seen_revision)?;
    let limit_bytes = signed(limits.limit_bytes)?;
    let changed: Vec<i64> = again_on_conflict(|| async {
        person
            .query(
                "UPDATE $policy SET revision += 1, limit_bytes = $limit_bytes, max_claims = $max_claims, \
                 max_in_flight = $max_in_flight WHERE revision = $seen AND state = 'active' RETURN VALUE revision;",
            )
            .bind(("policy", id(policy)))
            .bind(("seen", seen))
            .bind(("limit_bytes", limit_bytes))
            .bind(("max_claims", i64::from(limits.max_claims)))
            .bind(("max_in_flight", i64::from(limits.max_in_flight)))
            .await?
            .check()?
            .take(0)
    })
    .await?;
    if let Some(revision) = changed.first() {
        return Ok(unsigned(*revision));
    }
    let now = read(person, policy).await?.revision;
    Err(if now == seen_revision { QuotaError::HostQuotaUnavailable } else { QuotaError::Changed { revision: now } })
}

pub(crate) fn id(policy: Uuid) -> RecordId {
    RecordId::new(POLICY, policy.to_string())
}
