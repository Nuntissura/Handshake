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
//!   The explicitly constructible in-memory adapter supports tests; production
//!   wiring continues to use embedded persistence.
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
// Explicit in-memory test support. Production has no volatile fallback.
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct InMemoryKb003Storage {
    pub mode: AuthorityModeOverride,
    pub sandbox_runs: Vec<SandboxRunV1>,
    pub policies: Vec<SandboxPolicyV1>,
    pub validation_runs: Vec<ValidationRunRowV1>,
    pub promotion_decisions: Vec<PromotionDecisionRowV1>,
    pub promotion_receipts: Vec<PromotionReceiptRowV1>,
}

/// Wrapper so we can construct test instances that pretend to be either
/// SurrealPrimary or a degraded mode (the latter must be refused by the
/// tripwire — see MT-015).
#[derive(Debug, Clone, Copy, Default)]
pub struct AuthorityModeOverride {
    pub mode: Option<AuthorityMode>,
}

impl InMemoryKb003Storage {
    pub fn new_surreal_primary() -> Self {
        Self {
            mode: AuthorityModeOverride {
                mode: Some(AuthorityMode::SurrealPrimary),
            },
            ..Default::default()
        }
    }
    pub fn new_with_mode(mode: AuthorityMode) -> Self {
        Self {
            mode: AuthorityModeOverride { mode: Some(mode) },
            ..Default::default()
        }
    }
}

impl Kb003Storage for InMemoryKb003Storage {
    fn authority_mode(&self) -> AuthorityMode {
        self.mode.mode.unwrap_or(AuthorityMode::SurrealPrimary)
    }

    fn do_insert_sandbox_run(&mut self, run: &SandboxRunV1) -> Kb003StorageResult<()> {
        if self.sandbox_runs.iter().any(|r| r.run_id == run.run_id) {
            return Err(Kb003StorageError::Backend(format!(
                "duplicate run_id {}",
                run.run_id.0
            )));
        }
        self.sandbox_runs.push(run.clone());
        Ok(())
    }

    fn do_update_sandbox_run_status(
        &mut self,
        run_id: &str,
        new_status: SandboxRunStatus,
    ) -> Kb003StorageResult<()> {
        let row = self
            .sandbox_runs
            .iter_mut()
            .find(|r| r.run_id.0 == run_id)
            .ok_or_else(|| Kb003StorageError::NotFound(run_id.to_string()))?;
        if !row.status.can_transition_to(new_status) {
            return Err(Kb003StorageError::Backend(format!(
                "invalid transition {} -> {}",
                row.status.as_str(),
                new_status.as_str()
            )));
        }
        row.status = new_status;
        Ok(())
    }

    fn do_insert_sandbox_policy_version(
        &mut self,
        policy: &SandboxPolicyV1,
    ) -> Kb003StorageResult<()> {
        if self
            .policies
            .iter()
            .any(|p| p.policy_id == policy.policy_id && p.policy_version == policy.policy_version)
        {
            return Err(Kb003StorageError::Backend(format!(
                "duplicate policy version {}@{}",
                policy.policy_id, policy.policy_version
            )));
        }
        self.policies.push(policy.clone());
        Ok(())
    }

    fn do_insert_validation_run(&mut self, row: &ValidationRunRowV1) -> Kb003StorageResult<()> {
        self.validation_runs.push(row.clone());
        Ok(())
    }

    fn do_insert_promotion_decision(
        &mut self,
        row: &PromotionDecisionRowV1,
    ) -> Kb003StorageResult<()> {
        self.promotion_decisions.push(row.clone());
        Ok(())
    }

    fn do_insert_promotion_receipt(
        &mut self,
        row: &PromotionReceiptRowV1,
    ) -> Kb003StorageResult<String> {
        if let Some(existing) = self
            .promotion_receipts
            .iter()
            .find(|r| r.idempotency_key == row.idempotency_key)
        {
            if existing.payload_hash == row.payload_hash {
                // MT-055 + M-A5: idempotency check; see top-of-file NOTE.
                return Ok(existing.receipt_id.clone());
            }
            return Err(Kb003StorageError::IdempotencyConflict {
                key: row.idempotency_key.clone(),
                existing_hash: existing.payload_hash.clone(),
                new_hash: row.payload_hash.clone(),
            });
        }
        self.promotion_receipts.push(row.clone());
        Ok(row.receipt_id.clone())
    }
}

impl InMemoryKb003Storage {
    /// Reconstruct every durable KB003 row required by replay. The returned
    /// bag owns its rows so an embedded query lease never escapes the store.
    /// Inherent rather than a trait method: no caller reaches it through a
    /// `Kb003Storage` bound, and keeping it off the trait avoids forcing a
    /// defaulted body onto write-only implementations.
    pub fn load_run_for_replay(
        &self,
        run_id: &str,
        policy_version_id: &str,
    ) -> Kb003StorageResult<ReplayDurableBag> {
        let borrowed = self.load_replay_bag(run_id, policy_version_id)?;
        Ok(ReplayDurableBag {
            run: borrowed.run.clone(),
            policy: borrowed.policy.clone(),
            validation: borrowed.validation.cloned(),
            decision: borrowed.decision.cloned(),
            receipt: borrowed.receipt.cloned(),
        })
    }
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

#[derive(Debug, Clone)]
pub struct BorrowedReplayDurableBag<'a> {
    pub run: &'a SandboxRunV1,
    pub policy: &'a SandboxPolicyV1,
    pub validation: Option<&'a ValidationRunRowV1>,
    pub decision: Option<&'a PromotionDecisionRowV1>,
    pub receipt: Option<&'a PromotionReceiptRowV1>,
}

impl InMemoryKb003Storage {
    /// Build a replay bag for the given run id by walking durable rows only.
    pub fn load_replay_bag<'a>(
        &'a self,
        run_id: &str,
        policy_version_id: &str,
    ) -> Kb003StorageResult<BorrowedReplayDurableBag<'a>> {
        let run = self
            .sandbox_runs
            .iter()
            .find(|r| r.run_id.0 == run_id)
            .ok_or_else(|| Kb003StorageError::NotFound(format!("run {run_id}")))?;
        if run.policy_version_id != policy_version_id {
            return Err(Kb003StorageError::Backend(format!(
                "run {run_id} links policy {}, not requested policy {policy_version_id}",
                run.policy_version_id
            )));
        }
        let policy = self
            .policies
            .iter()
            .find(|p| p.version_id() == policy_version_id)
            .ok_or_else(|| Kb003StorageError::NotFound(format!("policy {policy_version_id}")))?;
        let validation = self
            .validation_runs
            .iter()
            .find(|v| v.sandbox_run_id == run_id);
        let decision = validation.and_then(|v| {
            self.promotion_decisions
                .iter()
                .find(|d| d.validation_run_id == v.validation_run_id)
        });
        let receipt = decision.and_then(|d| {
            self.promotion_receipts
                .iter()
                .find(|r| r.decision_id == d.decision_id)
        });
        Ok(BorrowedReplayDurableBag {
            run,
            policy,
            validation,
            decision,
            receipt,
        })
    }
}

// ---------------------------------------------------------------------------
// Tests covering MT-011..MT-014 acceptance.
// ---------------------------------------------------------------------------
