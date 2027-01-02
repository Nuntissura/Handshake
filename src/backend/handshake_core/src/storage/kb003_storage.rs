//! NOTE: `do_insert_promotion_receipt` enforces two-layer idempotency.
//! Historical revisions M-A5 et al. narrowed the conflict-vs-match
//! distinction; see commit history for full rationale.
//!
//! KB003 storage glue.
//!
//! MT-011..MT-014 acceptance: provide durable authority rows + schema
//! for sandbox runs, sandbox policies, validation runs, and promotion
//! receipts. MT-016 acceptance: replay a run from durable rows alone.
//!
//! Why one file:
//!
//! - The trait is intentionally narrow: `Kb003Storage` exposes the minimum
//!   verbs MT-011..MT-014 demand (`insert_sandbox_run`,
//!   `update_sandbox_run_status`, `insert_sandbox_policy_version`,
//!   `insert_validation_run`, `insert_promotion_decision`,
//!   `insert_promotion_receipt`). Replay is an inherent adapter method.
//! - The production binding is [`crate::storage::surreal::SurrealKb003Storage`].
//! - MT-015's authority-mode gate names the embedded SurrealDB branch
//!   `SurrealPrimary`. No relational or volatile authority branch is accepted.
//!
//! Idempotency (MT-014): the promotion receipt insert is keyed by
//! `idempotency_key`. Re-inserting the same key with the same payload returns
//! the original row id; re-inserting with a different payload returns
//! `Kb003StorageError::IdempotencyConflict`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::kernel::mte_authority_mutation_boundary::{
    AuthorityBoundaryCheck, AuthorityBoundaryDenialV1, AuthorityBoundaryVerdict,
    AuthorityMutationActor, AuthorityRowClass,
};
use crate::kernel::sandbox::no_sqlite_tripwire::{
    guard_authority_write, AuthorityMode, NoSqliteTripwireError,
};
use crate::kernel::sandbox::policy::SandboxPolicyV1;
use crate::kernel::sandbox::run::{SandboxRunStatus, SandboxRunV1};

// ---------------------------------------------------------------------------
// Durable row types shared by the KB003 domain and SurrealDB adapter.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationRunRowV1 {
    pub validation_run_id: String,
    pub sandbox_run_id: String,
    pub descriptor_id: String,
    pub verdict: String,
    pub check_count: u32,
    pub failed_check_count: u32,
    pub report_artifact_ref: Option<String>,
    pub started_at_utc: String,
    pub finished_at_utc: String,
    pub summary_json: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionDecisionRowV1 {
    pub decision_id: String,
    pub validation_run_id: String,
    pub decision: String,
    pub rationale_short: String,
    pub decided_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionReceiptRowV1 {
    pub receipt_id: String,
    pub decision_id: String,
    pub idempotency_key: String,
    pub payload_hash: String,
    pub artifact_ref: Option<String>,
    pub issued_at_utc: String,
}

// ---------------------------------------------------------------------------
// Error + storage trait.
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum Kb003StorageError {
    #[error("authority guard failed: {0}")]
    Authority(#[from] NoSqliteTripwireError),
    #[error(
        "idempotency conflict on key `{key}`: existing payload hash `{existing_hash}` != new `{new_hash}`"
    )]
    IdempotencyConflict {
        key: String,
        existing_hash: String,
        new_hash: String,
    },
    #[error("row not found: {0}")]
    NotFound(String),
    #[error("backend error: {0}")]
    Backend(String),
    /// H2 fix (KB003 remediation): an actor other than `PromotionGate`
    /// attempted to write a gate-only authority row (PromotionDecision or
    /// PromotionReceipt). The typed denial record is preserved on the
    /// variant so the boundary breach can be replayed.
    #[error(
        "authority boundary denied: actor {} cannot mutate {}",
        .0.actor.as_str(),
        .0.row_class.as_str()
    )]
    AuthorityBoundaryDenied(AuthorityBoundaryDenialV1),
}

pub type Kb003StorageResult<T> = Result<T, Kb003StorageError>;

/// Narrow storage trait covering only what KB003 MTs need. Implementations
/// MUST call `guard_authority_write(self.authority_mode())` on every write.
pub trait Kb003Storage {
    fn authority_mode(&self) -> AuthorityMode;

    fn insert_sandbox_run(&mut self, run: &SandboxRunV1) -> Kb003StorageResult<()> {
        guard_authority_write(self.authority_mode())?;
        self.do_insert_sandbox_run(run)
    }
    fn update_sandbox_run_status(
        &mut self,
        run_id: &str,
        new_status: SandboxRunStatus,
    ) -> Kb003StorageResult<()> {
        guard_authority_write(self.authority_mode())?;
        self.do_update_sandbox_run_status(run_id, new_status)
    }
    fn insert_sandbox_policy_version(
        &mut self,
        policy: &SandboxPolicyV1,
    ) -> Kb003StorageResult<()> {
        guard_authority_write(self.authority_mode())?;
        self.do_insert_sandbox_policy_version(policy)
    }
    fn insert_validation_run(&mut self, row: &ValidationRunRowV1) -> Kb003StorageResult<()> {
        guard_authority_write(self.authority_mode())?;
        self.do_insert_validation_run(row)
    }
    /// H2 fix (KB003 remediation): the actor must be `PromotionGate`.
    /// Any other actor is refused at the authority boundary BEFORE the
    /// no-sqlite tripwire guard runs, so the boundary breach is recorded
    /// as a typed `AuthorityBoundaryDenialV1` rather than collapsing into
    /// a generic authority-guard error.
    fn insert_promotion_decision(
        &mut self,
        row: &PromotionDecisionRowV1,
        actor: AuthorityMutationActor,
    ) -> Kb003StorageResult<()> {
        if let AuthorityBoundaryVerdict::Deny { denial } = AuthorityBoundaryCheck::evaluate(
            actor,
            AuthorityRowClass::PromotionDecision,
            "insert_promotion_decision",
        ) {
            return Err(Kb003StorageError::AuthorityBoundaryDenied(denial));
        }
        guard_authority_write(self.authority_mode())?;
        self.do_insert_promotion_decision(row)
    }
    /// H2 fix (KB003 remediation): see `insert_promotion_decision`.
    fn insert_promotion_receipt(
        &mut self,
        row: &PromotionReceiptRowV1,
        actor: AuthorityMutationActor,
    ) -> Kb003StorageResult<String> {
        if let AuthorityBoundaryVerdict::Deny { denial } = AuthorityBoundaryCheck::evaluate(
            actor,
            AuthorityRowClass::PromotionReceipt,
            "insert_promotion_receipt",
        ) {
            return Err(Kb003StorageError::AuthorityBoundaryDenied(denial));
        }
        guard_authority_write(self.authority_mode())?;
        self.do_insert_promotion_receipt(row)
    }

    // Backend-specific work.
    fn do_insert_sandbox_run(&mut self, run: &SandboxRunV1) -> Kb003StorageResult<()>;
    fn do_update_sandbox_run_status(
        &mut self,
        run_id: &str,
        new_status: SandboxRunStatus,
    ) -> Kb003StorageResult<()>;
    fn do_insert_sandbox_policy_version(
        &mut self,
        policy: &SandboxPolicyV1,
    ) -> Kb003StorageResult<()>;
    fn do_insert_validation_run(&mut self, row: &ValidationRunRowV1) -> Kb003StorageResult<()>;
    fn do_insert_promotion_decision(
        &mut self,
        row: &PromotionDecisionRowV1,
    ) -> Kb003StorageResult<()>;
    fn do_insert_promotion_receipt(
        &mut self,
        row: &PromotionReceiptRowV1,
    ) -> Kb003StorageResult<String>;
}

// ---------------------------------------------------------------------------
// MT-016 helper: load durable inputs for replay.
// ---------------------------------------------------------------------------

/// Bag of durable rows the replay reconstructor needs. Lookups happen by
/// `run_id`; the bag is the only thing the replay layer is allowed to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayDurableBag {
    pub run: SandboxRunV1,
    pub policy: SandboxPolicyV1,
    pub validation: Option<ValidationRunRowV1>,
    pub decision: Option<PromotionDecisionRowV1>,
    pub receipt: Option<PromotionReceiptRowV1>,
}

// ---------------------------------------------------------------------------
// Tests covering MT-011..MT-014 acceptance.
// ---------------------------------------------------------------------------
