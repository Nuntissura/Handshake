//! WP-KERNEL-004 cluster X.2 MT-185 — MT loop-control checkpoint contract.
//!
//! Canonical implementation owned by this module per the MT-185 contract
//! `owned_files`. The sibling `crate::mt_executor::loop_control` module
//! re-exports the public surface defined here so executor.rs (MT-189) and any
//! other in-cluster consumer can keep importing
//! `crate::mt_executor::loop_control::{MtLoopControl, ...}` without source
//! churn while the authority lives where the contract says it lives.
//!
//! Per spec line 6147 + folded WP-1-Role-Mailbox-Micro-Task-Loop-Control-v1
//! intent (refinement.json line 987): "durable loop-control contract so small
//! local models, cloud models, reviewers, and operators can resume or inspect
//! Micro-Task loops from compact state rather than chat chronology."
//!
//! Surfaces:
//!   * `MtLoopState`         — typed checkpoint state machine
//!   * `MtLoopCheckpoint`    — compact resumable state (<= 2048-byte summary)
//!   * `MtLoopControlBudget` — bounded retry / verifier-feedback / pause
//!   * `MtLoopControl`       — orchestration helpers (record + resume)
//!   * `LoopControlError`    — typed budget / size violations (no silent
//!                              continuation; spec line 6147 invariant)
//!   * `MtLoopCheckpointRepo` — embedded-store persistence (`job_id` is a
//!                              `record<kernel_micro_task_job>` REFERENCE with
//!                              ON DELETE CASCADE; a schema ASSERT enforces the
//!                              summary bound at the store level too).
//!
//! Wire-form note for `evidence_pointers`:
//!   The on-disk JSONB column stores `Vec<EvidencePointer>` per the contract
//!   (`kind`, `uri`, optional `label`). For backward source compatibility
//!   with the early MT-185 skeleton (and existing call sites in
//!   `mt_executor::executor`) the typed pointer alias re-exports the
//!   `crate::role_mailbox_v1::families::EvidencePointer` already used by the
//!   MT-179 mailbox families; the two surfaces share one wire form, so
//!   MT-188 outcome recording bridges role-mailbox events and loop-control
//!   checkpoints without translation.
//!
//! Concurrency invariants:
//!   * Verifier-feedback history is append-only inside a single
//!     `record_checkpoint` call (callers pass `prior_history` and the new
//!     checkpoint carries a strictly longer chain when feedback is appended).
//!     The store repo enforces the same shape at write time by binding
//!     `verifier_feedback_history` as the full array on an append-only row;
//!     checkpoints are immutable records, so concurrent writers cannot
//!     blind-drop earlier entries.
//!   * `record_checkpoint` is a pure function on `MicroTaskJob` + budget +
//!     prior history. Persistence is a separate concern (the
//!     `MtLoopCheckpointRepo::persist` step) so a fresh executor can rebuild
//!     a checkpoint in memory and store it later without changing the
//!     budget-enforcement semantics.
//!   * Resume is fully deterministic: `MtLoopControl::resume_from` reads
//!     only fields already on the checkpoint, so two different executors
//!     calling `resume_from` on the same checkpoint produce byte-identical
//!     `ResumeContext` values regardless of session_id.

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use surrealdb::types::{RecordId, SurrealValue};
use thiserror::Error;
use uuid::Uuid;

use crate::mt_executor::job::{CompletionSignal, EscalationTier, MicroTaskJob, MicroTaskJobId};
use crate::mt_executor::queue::job_record;
use crate::process_ledger::ReclaimResourceScope;
use crate::storage::surreal::{SurrealStorage, SurrealStorageError};

/// Evidence pointer reused from the MT-179 mailbox-family surface so loop
/// checkpoints and mailbox `micro_task_*` payloads share the same wire form.
pub use crate::role_mailbox_v1::families::EvidencePointer;

/// Bound on the `compact_summary` field. Mirrored as a schema ASSERT in
/// `storage/surreal/schema.surql`
/// (`ASSERT bytes::len(<bytes>$value) <= 2048` on `compact_summary`).
pub const COMPACT_SUMMARY_MAX_BYTES: usize = 2048;

/// Microsecond-truncated now. The wire form predates the embedded store (the
/// previous backend stored microsecond timestamps) and is kept so checkpoint
/// ordering and equality comparisons stay stable across the port.
fn now_utc_micros_precision() -> DateTime<Utc> {
    let now = Utc::now();
    let nanos = now.timestamp_subsec_nanos();
    now.with_nanosecond(nanos - (nanos % 1_000)).unwrap_or(now)
}

/// Loop-control state machine. Every variant is a terminal checkpoint within
/// the MT iteration loop — `Completed` carries the final
/// `CompletionSignal` so MT-188 outcome recording can read it directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MtLoopState {
    WaitingForVerifier,
    IteratingOnFeedback { feedback_id: Uuid },
    VerificationNeeded { reason: String },
    EscalationProposed { target_tier: EscalationTier },
    Completed { signal: CompletionSignal },
}

/// Verifier-feedback history entry. Append-only per checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifierFeedbackRef {
    pub feedback_id: Uuid,
    pub at_utc: DateTime<Utc>,
    pub summary: String,
}

/// Bounded loop budget. Loaded from MT contract or default.
///
/// Defaults are conservative enough that a runaway loop fails closed within
/// a small number of iterations (max_iterations=6 matches the cluster X.2
/// integration tests, max_verifier_feedback_loops=4 keeps verifier ping-pong
/// from monopolising the mailbox).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MtLoopControlBudget {
    pub max_iterations: u32,
    pub max_consecutive_failures: u32,
    pub max_hardgate_pause_secs: u32,
    pub max_verifier_feedback_loops: u32,
}

impl Default for MtLoopControlBudget {
    fn default() -> Self {
        Self {
            max_iterations: 6,
            max_consecutive_failures: 3,
            max_hardgate_pause_secs: 3600,
            max_verifier_feedback_loops: 4,
        }
    }
}

/// Compact, resumable loop checkpoint. <=2048-byte `compact_summary` keeps
/// the row small enough for cheap fan-out to local models and bounded enough
/// to survive a JSONB index without blowing the row out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MtLoopCheckpoint {
    pub checkpoint_id: Uuid,
    pub job_id: MicroTaskJobId,
    pub iteration_n: u32,
    pub state_at_checkpoint: MtLoopState,
    pub retry_budget_remaining: u32,
    pub verifier_feedback_history: Vec<VerifierFeedbackRef>,
    pub compact_summary: String,
    pub evidence_pointers: Vec<EvidencePointer>,
    pub created_at_utc: DateTime<Utc>,
    pub created_by_session: Uuid,
}

/// Typed loop-control failure modes. None of these carry silent
/// continuation — `LoopBudgetExceeded` forces escalation per spec line 6147.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LoopControlError {
    #[error("loop budget exceeded: {0}")]
    LoopBudgetExceeded(String),
    #[error("compact summary exceeds {COMPACT_SUMMARY_MAX_BYTES} bytes ({0})")]
    SummaryTooLarge(usize),
    #[error("verifier feedback history must be append-only; prior len {prior}, new len {new}")]
    NonAppendOnlyHistory { prior: usize, new: usize },
}

/// Resume context returned by `MtLoopControl::resume_from`. Contains the
/// compact summary + evidence + state needed by a fresh executor to
/// continue without transcript replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeContext {
    pub iteration_n: u32,
    pub compact_summary: String,
    pub evidence_pointers: Vec<EvidencePointer>,
    pub state: MtLoopState,
    pub retry_budget_remaining: u32,
}

/// Orchestration helper. Pure-function surface — does no I/O. Persistence is
/// the `MtLoopCheckpointRepo` concern.
pub struct MtLoopControl;

impl MtLoopControl {
    /// Build a checkpoint from a job + state + summary + evidence. Enforces
    /// the bounded-retry contract and the compact-summary size bound.
    ///
    /// Returns `LoopBudgetExceeded` if the job's iteration counter has
    /// already reached the budget (forcing escalation per spec line 6147),
    /// `SummaryTooLarge` if the summary exceeds `COMPACT_SUMMARY_MAX_BYTES`.
    pub fn record_checkpoint(
        job: &MicroTaskJob,
        state: MtLoopState,
        compact_summary: String,
        evidence_pointers: Vec<EvidencePointer>,
        budget: &MtLoopControlBudget,
        prior_history: Vec<VerifierFeedbackRef>,
        session_id: Uuid,
    ) -> Result<MtLoopCheckpoint, LoopControlError> {
        if compact_summary.as_bytes().len() > COMPACT_SUMMARY_MAX_BYTES {
            return Err(LoopControlError::SummaryTooLarge(
                compact_summary.as_bytes().len(),
            ));
        }
        if job.iteration_n >= budget.max_iterations {
            return Err(LoopControlError::LoopBudgetExceeded(format!(
                "iteration {} >= max {}",
                job.iteration_n, budget.max_iterations
            )));
        }
        if prior_history.len() as u32 >= budget.max_verifier_feedback_loops {
            return Err(LoopControlError::LoopBudgetExceeded(format!(
                "verifier feedback loops {} >= max {}",
                prior_history.len(),
                budget.max_verifier_feedback_loops
            )));
        }
        let retry_budget_remaining = budget
            .max_iterations
            .saturating_sub(job.iteration_n)
            .saturating_sub(1);
        Ok(MtLoopCheckpoint {
            checkpoint_id: Uuid::now_v7(),
            job_id: job.job_id,
            iteration_n: job.iteration_n,
            state_at_checkpoint: state,
            retry_budget_remaining,
            verifier_feedback_history: prior_history,
            compact_summary,
            evidence_pointers,
            created_at_utc: now_utc_micros_precision(),
            created_by_session: session_id,
        })
    }

    /// Variant of `record_checkpoint` that appends one new verifier-feedback
    /// entry on top of the prior history. Enforces append-only semantics
    /// (the new history must be strictly longer than the prior and the
    /// prefix must match).
    pub fn record_checkpoint_with_feedback(
        job: &MicroTaskJob,
        state: MtLoopState,
        compact_summary: String,
        evidence_pointers: Vec<EvidencePointer>,
        budget: &MtLoopControlBudget,
        prior_history: Vec<VerifierFeedbackRef>,
        new_feedback: VerifierFeedbackRef,
        session_id: Uuid,
    ) -> Result<MtLoopCheckpoint, LoopControlError> {
        // Append-only invariant: budget is enforced on the new total.
        let total = prior_history.len() as u32 + 1;
        if total > budget.max_verifier_feedback_loops {
            return Err(LoopControlError::LoopBudgetExceeded(format!(
                "verifier feedback loops {} > max {}",
                total, budget.max_verifier_feedback_loops
            )));
        }
        let mut history = prior_history;
        history.push(new_feedback);
        // Reuse the main path so size/iteration bounds keep one
        // enforcement point. We pre-cleared the verifier-loop bound above
        // so the inner check (`>=`) does not double-fault on append.
        // To avoid the inner `>=` tripping on the freshly-pushed entry,
        // we synthesise a budget with bumped feedback-loop room.
        let inner_budget = MtLoopControlBudget {
            max_verifier_feedback_loops: budget
                .max_verifier_feedback_loops
                .max(history.len() as u32 + 1),
            ..*budget
        };
        let cp = Self::record_checkpoint(
            job,
            state,
            compact_summary,
            evidence_pointers,
            &inner_budget,
            history,
            session_id,
        )?;
        Ok(cp)
    }

    /// Compact resume context. Pure function: identical input ->
    /// byte-identical output, regardless of which session_id is calling.
    pub fn resume_from(checkpoint: &MtLoopCheckpoint) -> ResumeContext {
        ResumeContext {
            iteration_n: checkpoint.iteration_n,
            compact_summary: checkpoint.compact_summary.clone(),
            evidence_pointers: checkpoint.evidence_pointers.clone(),
            state: checkpoint.state_at_checkpoint.clone(),
            retry_budget_remaining: checkpoint.retry_budget_remaining,
        }
    }

    /// True if the job has hit its bounded-retry ceiling. Forces escalation
    /// per spec line 6147.
    pub fn budget_exhausted(job: &MicroTaskJob, budget: &MtLoopControlBudget) -> bool {
        job.iteration_n >= budget.max_iterations
    }
}

// ---------------------------- store-backed repo ------------------------------

/// Exact-scope embedded-store checkpoint repository. Writes to
/// `kernel_mt_loop_checkpoint` declared in `storage/surreal/schema.surql`;
/// `job_id` is a `record<kernel_micro_task_job>` REFERENCE with ON DELETE
/// CASCADE and the compact-summary byte bound is a schema ASSERT. Every row is
/// written with the five-field ResourceScope (owner account, actor principal,
/// authenticated session, AccessSpace, workspace; the optional fields declared
/// in `process_ledger_schema.surql`), and every read is bound to that exact
/// scope. A write refuses a duplicate checkpoint id and reads the stored row
/// back inside the same statement (WP-1 98efa4d0
/// process_ledger/mt_loop_control.rs:286-700).
#[derive(Clone)]
pub struct MtLoopCheckpointRepo {
    storage: SurrealStorage,
    resource_scope: ReclaimResourceScope,
}

#[derive(Debug, Error)]
pub enum CheckpointRepoError {
    #[error("storage error: {0}")]
    Storage(#[from] SurrealStorageError),
    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("loop control: {0}")]
    LoopControl(#[from] LoopControlError),
    #[error("checkpoint parse: {0}")]
    Parse(String),
    #[error("checkpoint schema bootstrap failed: {0}")]
    Bootstrap(String),
    #[error("checkpoint row has invalid durable identity: {0}")]
    InvalidIdentity(String),
}

/// One `kernel_mt_loop_checkpoint` record; mirrors the `SCHEMAFULL` table.
#[derive(Debug, Clone, SurrealValue)]
struct LoopCheckpointRow {
    checkpoint_id: Uuid,
    job_id: RecordId,
    iteration_n: i64,
    state_at_checkpoint: serde_json::Value,
    retry_budget_remaining: i64,
    verifier_feedback_history: Vec<serde_json::Value>,
    compact_summary: String,
    evidence_pointers: Vec<serde_json::Value>,
    created_at_utc: DateTime<Utc>,
    created_by_session: Uuid,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Clone)]
struct CheckpointScopeFields {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

impl CheckpointScopeFields {
    fn from_scope(scope: &ReclaimResourceScope) -> Self {
        Self {
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

impl LoopCheckpointRow {
    fn from_checkpoint(
        checkpoint: &MtLoopCheckpoint,
        scope: CheckpointScopeFields,
    ) -> Result<Self, CheckpointRepoError> {
        Ok(Self {
            checkpoint_id: checkpoint.checkpoint_id,
            job_id: job_record(checkpoint.job_id.as_uuid()),
            iteration_n: i64::from(checkpoint.iteration_n),
            state_at_checkpoint: serde_json::to_value(&checkpoint.state_at_checkpoint)?,
            retry_budget_remaining: i64::from(checkpoint.retry_budget_remaining),
            verifier_feedback_history: checkpoint
                .verifier_feedback_history
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()?,
            compact_summary: checkpoint.compact_summary.clone(),
            evidence_pointers: checkpoint
                .evidence_pointers
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()?,
            created_at_utc: checkpoint.created_at_utc,
            created_by_session: checkpoint.created_by_session,
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
        })
    }

    fn into_checkpoint(self) -> Result<MtLoopCheckpoint, CheckpointRepoError> {
        let state: MtLoopState = serde_json::from_value(self.state_at_checkpoint)?;
        let history: Vec<VerifierFeedbackRef> =
            serde_json::from_value(serde_json::Value::Array(self.verifier_feedback_history))?;
        let pointers: Vec<EvidencePointer> =
            serde_json::from_value(serde_json::Value::Array(self.evidence_pointers))?;
        let job_uuid = match &self.job_id.key {
            surrealdb::types::RecordIdKey::Uuid(value) => value.into_inner(),
            other => {
                return Err(CheckpointRepoError::Parse(format!(
                    "job record id key is not a uuid: {other:?}"
                )))
            }
        };
        Ok(MtLoopCheckpoint {
            checkpoint_id: self.checkpoint_id,
            job_id: MicroTaskJobId(job_uuid),
            iteration_n: u32::try_from(self.iteration_n).map_err(|_| {
                CheckpointRepoError::InvalidIdentity("negative or oversized iteration_n".to_owned())
            })?,
            state_at_checkpoint: state,
            retry_budget_remaining: u32::try_from(self.retry_budget_remaining).map_err(|_| {
                CheckpointRepoError::InvalidIdentity("negative or oversized retry budget".to_owned())
            })?,
            verifier_feedback_history: history,
            compact_summary: self.compact_summary,
            evidence_pointers: pointers,
            created_at_utc: self.created_at_utc,
            created_by_session: self.created_by_session,
        })
    }
}

#[derive(SurrealValue)]
struct PersistCheckpointBindings {
    record: RecordId,
    job: RecordId,
    created_by_session: Uuid,
    checkpoint_id: Uuid,
    content: surrealdb::types::Value,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(SurrealValue)]
struct CheckpointIdBindings {
    checkpoint_id: Uuid,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(SurrealValue)]
struct JobRecordBindings {
    job: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

const CHECKPOINT_TABLE: &str = "kernel_mt_loop_checkpoint";

/// Scoped duplicate-id refusal, claim check, CREATE and in-statement read-back. The THROWs
/// abort the whole statement, so a conflicting or unverifiable write commits nothing.
/// Only the session that holds the job while it works on it may add to its loop record.
const PERSIST_CHECKPOINT: &str = "RETURN { \
    LET $existing = (SELECT VALUE id FROM $record \
        WHERE owner_account_id = $owner_account_id \
          AND actor_principal_id = $actor_principal_id \
          AND authenticated_session_id = $authenticated_session_id \
          AND access_space_id = $access_space_id \
          AND workspace_id = $workspace_id); \
    IF array::len($existing) != 0 { THROW 'mt-loop-checkpoint-id-conflict'; }; \
    IF count((SELECT VALUE id FROM $job \
        WHERE owner_account_id = $owner_account_id \
          AND actor_principal_id = $actor_principal_id \
          AND access_space_id = $access_space_id \
          AND workspace_id = $workspace_id \
          AND claimed_by_session = $created_by_session \
          AND state INSIDE ['claimed', 'running'])) = 0 \
        { THROW 'mt-loop-checkpoint-stale-claim'; }; \
    CREATE $record CONTENT $content RETURN NONE; \
    LET $stored = (SELECT checkpoint_id, job_id, iteration_n, state_at_checkpoint, \
        retry_budget_remaining, verifier_feedback_history, compact_summary, \
        evidence_pointers, created_at_utc, created_by_session, owner_account_id, \
        actor_principal_id, authenticated_session_id, access_space_id, workspace_id \
        FROM $record \
        WHERE checkpoint_id = $checkpoint_id \
          AND job_id = $job \
          AND owner_account_id = $owner_account_id \
          AND actor_principal_id = $actor_principal_id \
          AND authenticated_session_id = $authenticated_session_id \
          AND access_space_id = $access_space_id \
          AND workspace_id = $workspace_id); \
    IF array::len($stored) != 1 { THROW 'mt-loop-checkpoint-verification-mismatch'; }; \
    RETURN $stored; \
};";

const GET_CHECKPOINT: &str = "SELECT checkpoint_id, job_id, iteration_n, state_at_checkpoint, \
     retry_budget_remaining, verifier_feedback_history, compact_summary, \
     evidence_pointers, created_at_utc, created_by_session, owner_account_id, \
     actor_principal_id, authenticated_session_id, access_space_id, workspace_id \
     FROM kernel_mt_loop_checkpoint WHERE checkpoint_id = $checkpoint_id \
     AND owner_account_id = $owner_account_id \
     AND actor_principal_id = $actor_principal_id \
     AND authenticated_session_id = $authenticated_session_id \
     AND access_space_id = $access_space_id \
     AND workspace_id = $workspace_id;";

const LATEST_CHECKPOINT: &str = "SELECT checkpoint_id, job_id, iteration_n, state_at_checkpoint, \
     retry_budget_remaining, verifier_feedback_history, compact_summary, \
     evidence_pointers, created_at_utc, created_by_session, owner_account_id, \
     actor_principal_id, authenticated_session_id, access_space_id, workspace_id \
     FROM kernel_mt_loop_checkpoint WHERE job_id = $job \
     AND owner_account_id = $owner_account_id \
     AND actor_principal_id = $actor_principal_id \
     AND authenticated_session_id = $authenticated_session_id \
     AND access_space_id = $access_space_id \
     AND workspace_id = $workspace_id \
     ORDER BY created_at_utc DESC, checkpoint_id DESC LIMIT 1;";

const CHECKPOINT_CHAIN: &str = "SELECT checkpoint_id, job_id, iteration_n, state_at_checkpoint, \
     retry_budget_remaining, verifier_feedback_history, compact_summary, \
     evidence_pointers, created_at_utc, created_by_session, owner_account_id, \
     actor_principal_id, authenticated_session_id, access_space_id, workspace_id \
     FROM kernel_mt_loop_checkpoint WHERE job_id = $job \
     AND owner_account_id = $owner_account_id \
     AND actor_principal_id = $actor_principal_id \
     AND authenticated_session_id = $authenticated_session_id \
     AND access_space_id = $access_space_id \
     AND workspace_id = $workspace_id \
     ORDER BY created_at_utc ASC, checkpoint_id ASC;";

const COUNT_CHECKPOINTS: &str = "SELECT VALUE count() FROM kernel_mt_loop_checkpoint \
     WHERE job_id = $job \
     AND owner_account_id = $owner_account_id \
     AND actor_principal_id = $actor_principal_id \
     AND authenticated_session_id = $authenticated_session_id \
     AND access_space_id = $access_space_id \
     AND workspace_id = $workspace_id GROUP ALL;";

impl MtLoopCheckpointRepo {
    pub fn new(storage: SurrealStorage, resource_scope: ReclaimResourceScope) -> Self {
        Self {
            storage,
            resource_scope,
        }
    }

    /// Bootstraps the process-ledger schema (which declares the five scope
    /// fields on `kernel_mt_loop_checkpoint`) before returning the repo.
    pub async fn open(
        storage: SurrealStorage,
        resource_scope: ReclaimResourceScope,
    ) -> Result<Self, CheckpointRepoError> {
        crate::storage::surreal::SurrealProcessLedgerStore::open(storage.clone())
            .await
            .map_err(|error| CheckpointRepoError::Bootstrap(error.to_string()))?;
        Ok(Self::new(storage, resource_scope))
    }

    pub fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    pub fn resource_scope(&self) -> &ReclaimResourceScope {
        &self.resource_scope
    }

    async fn query<R, B>(
        &self,
        statement: &'static str,
        bindings: B,
    ) -> Result<Vec<R>, SurrealStorageError>
    where
        R: SurrealValue + Send + 'static,
        B: SurrealValue + Send + 'static,
    {
        self.storage
            .with_data_operation(move |database| {
                Box::pin(async move { database.query_values(statement, bindings).await })
            })
            .await
    }

    fn scope_fields(&self) -> CheckpointScopeFields {
        CheckpointScopeFields::from_scope(&self.resource_scope)
    }

    fn job_bindings(&self, job_id: MicroTaskJobId) -> JobRecordBindings {
        let scope = self.scope_fields();
        JobRecordBindings {
            job: job_record(job_id.as_uuid()),
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
        }
    }

    fn validate_row_scope(&self, row: &LoopCheckpointRow) -> Result<(), CheckpointRepoError> {
        let scope = self.scope_fields();
        if row.owner_account_id != scope.owner_account_id
            || row.actor_principal_id != scope.actor_principal_id
            || row.authenticated_session_id != scope.authenticated_session_id
            || row.access_space_id != scope.access_space_id
            || row.workspace_id != scope.workspace_id
        {
            return Err(CheckpointRepoError::InvalidIdentity(
                "checkpoint resource scope mismatch".to_owned(),
            ));
        }
        Ok(())
    }

    fn row_to_checkpoint(
        &self,
        row: LoopCheckpointRow,
    ) -> Result<MtLoopCheckpoint, CheckpointRepoError> {
        self.validate_row_scope(&row)?;
        row.into_checkpoint()
    }

    /// Insert one checkpoint. Pre-validates against the budget so a runaway
    /// loop fails before we round-trip to the store. `CREATE` (not `UPSERT`)
    /// keeps the append-only contract; a duplicate checkpoint id is refused
    /// with `mt-loop-checkpoint-id-conflict`, and the stored row is read back
    /// in scope in the same statement (`mt-loop-checkpoint-verification-mismatch`).
    pub async fn persist(&self, checkpoint: &MtLoopCheckpoint) -> Result<(), CheckpointRepoError> {
        if checkpoint.compact_summary.as_bytes().len() > COMPACT_SUMMARY_MAX_BYTES {
            return Err(CheckpointRepoError::LoopControl(
                LoopControlError::SummaryTooLarge(checkpoint.compact_summary.as_bytes().len()),
            ));
        }
        let scope = self.scope_fields();
        let row = LoopCheckpointRow::from_checkpoint(checkpoint, scope.clone())?;
        let rows: Vec<LoopCheckpointRow> = self
            .query(
                PERSIST_CHECKPOINT,
                PersistCheckpointBindings {
                    record: RecordId::new(
                        CHECKPOINT_TABLE,
                        surrealdb::types::Uuid::from(checkpoint.checkpoint_id),
                    ),
                    job: job_record(checkpoint.job_id.as_uuid()),
                    created_by_session: checkpoint.created_by_session,
                    checkpoint_id: checkpoint.checkpoint_id,
                    content: row.into_value(),
                    owner_account_id: scope.owner_account_id,
                    actor_principal_id: scope.actor_principal_id,
                    authenticated_session_id: scope.authenticated_session_id,
                    access_space_id: scope.access_space_id,
                    workspace_id: scope.workspace_id,
                },
            )
            .await?;
        if rows.len() != 1 {
            return Err(CheckpointRepoError::InvalidIdentity(
                "checkpoint write did not return exactly one scoped row".to_owned(),
            ));
        }
        self.validate_row_scope(&rows[0])?;
        Ok(())
    }

    /// Fetch one checkpoint by id, inside the repo's exact scope.
    pub async fn get(
        &self,
        checkpoint_id: Uuid,
    ) -> Result<Option<MtLoopCheckpoint>, CheckpointRepoError> {
        let scope = self.scope_fields();
        let rows: Vec<LoopCheckpointRow> = self
            .query(
                GET_CHECKPOINT,
                CheckpointIdBindings {
                    checkpoint_id,
                    owner_account_id: scope.owner_account_id,
                    actor_principal_id: scope.actor_principal_id,
                    authenticated_session_id: scope.authenticated_session_id,
                    access_space_id: scope.access_space_id,
                    workspace_id: scope.workspace_id,
                },
            )
            .await?;
        rows.into_iter()
            .next()
            .map(|row| self.row_to_checkpoint(row))
            .transpose()
    }

    /// Latest checkpoint for a job, by `created_at_utc DESC, checkpoint_id DESC`,
    /// the reverse of `chain_for_job`. Returns None if the job has no checkpoints in this scope yet.
    pub async fn latest_for_job(
        &self,
        job_id: MicroTaskJobId,
    ) -> Result<Option<MtLoopCheckpoint>, CheckpointRepoError> {
        let rows: Vec<LoopCheckpointRow> =
            self.query(LATEST_CHECKPOINT, self.job_bindings(job_id)).await?;
        rows.into_iter()
            .next()
            .map(|row| self.row_to_checkpoint(row))
            .transpose()
    }

    /// Full ordered chain of checkpoints for a job in this scope. Useful for
    /// audit / debugger views.
    pub async fn chain_for_job(
        &self,
        job_id: MicroTaskJobId,
    ) -> Result<Vec<MtLoopCheckpoint>, CheckpointRepoError> {
        let rows: Vec<LoopCheckpointRow> =
            self.query(CHECKPOINT_CHAIN, self.job_bindings(job_id)).await?;
        rows.into_iter()
            .map(|row| self.row_to_checkpoint(row))
            .collect()
    }

    /// Atomic count of recorded retry-driving checkpoints for a job in this
    /// scope. Useful for the cross-executor "concurrent checkpoints don't
    /// double-count retries" invariant: the counter is computed from the store
    /// rows directly so two executors racing on the same job can't both think
    /// they hold the last retry slot.
    pub async fn count_iterations(
        &self,
        job_id: MicroTaskJobId,
    ) -> Result<i64, CheckpointRepoError> {
        let counts: Vec<i64> = self
            .query(COUNT_CHECKPOINTS, self.job_bindings(job_id))
            .await?;
        Ok(counts.into_iter().next().unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn durable_checkpoint_queries_bind_all_five_scope_fields() {
        for statement in [
            PERSIST_CHECKPOINT,
            GET_CHECKPOINT,
            LATEST_CHECKPOINT,
            CHECKPOINT_CHAIN,
            COUNT_CHECKPOINTS,
        ] {
            for predicate in [
                "owner_account_id = $owner_account_id",
                "actor_principal_id = $actor_principal_id",
                "authenticated_session_id = $authenticated_session_id",
                "access_space_id = $access_space_id",
                "workspace_id = $workspace_id",
            ] {
                assert!(statement.contains(predicate), "missing {predicate}");
            }
        }
        assert!(PERSIST_CHECKPOINT.contains("THROW 'mt-loop-checkpoint-id-conflict'"));
        assert!(PERSIST_CHECKPOINT.contains("THROW 'mt-loop-checkpoint-verification-mismatch'"));
    }

    fn sample_job(iter_n: u32) -> MicroTaskJob {
        let mut j = MicroTaskJob::queue("WP-A", "MT-1", PathBuf::from("a.json"), 6, vec![]);
        j.iteration_n = iter_n;
        j
    }

    #[test]
    fn record_within_budget_yields_decrementing_remaining() {
        let cp = MtLoopControl::record_checkpoint(
            &sample_job(2),
            MtLoopState::WaitingForVerifier,
            "ok".to_string(),
            vec![],
            &MtLoopControlBudget::default(),
            vec![],
            Uuid::now_v7(),
        )
        .unwrap();
        assert_eq!(cp.iteration_n, 2);
        // default max_iterations = 6, iter_n = 2, remaining = 6 - 2 - 1 = 3
        assert_eq!(cp.retry_budget_remaining, 3);
    }

    #[test]
    fn iteration_budget_returns_loop_budget_exceeded() {
        let res = MtLoopControl::record_checkpoint(
            &sample_job(6),
            MtLoopState::WaitingForVerifier,
            "ok".to_string(),
            vec![],
            &MtLoopControlBudget::default(),
            vec![],
            Uuid::now_v7(),
        );
        assert!(matches!(res, Err(LoopControlError::LoopBudgetExceeded(_))));
    }

    #[test]
    fn summary_size_bound_enforced_at_record_time() {
        let big = "x".repeat(COMPACT_SUMMARY_MAX_BYTES + 1);
        let res = MtLoopControl::record_checkpoint(
            &sample_job(0),
            MtLoopState::WaitingForVerifier,
            big,
            vec![],
            &MtLoopControlBudget::default(),
            vec![],
            Uuid::now_v7(),
        );
        assert!(matches!(res, Err(LoopControlError::SummaryTooLarge(_))));
    }

    #[test]
    fn resume_is_byte_identical_across_calls() {
        let cp = MtLoopControl::record_checkpoint(
            &sample_job(1),
            MtLoopState::EscalationProposed {
                target_tier: EscalationTier::T7BAlt,
            },
            "ctx".to_string(),
            vec![EvidencePointer {
                kind: "log".to_string(),
                uri: "file://x".to_string(),
                label: Some("first".to_string()),
            }],
            &MtLoopControlBudget::default(),
            vec![],
            Uuid::now_v7(),
        )
        .unwrap();
        let a = MtLoopControl::resume_from(&cp);
        let b = MtLoopControl::resume_from(&cp);
        assert_eq!(a, b);
        // And serialization is byte-identical
        let sa = serde_json::to_string(&a).unwrap();
        let sb = serde_json::to_string(&b).unwrap();
        assert_eq!(sa, sb);
    }

    #[test]
    fn budget_exhausted_at_ceiling() {
        let budget = MtLoopControlBudget::default();
        assert!(!MtLoopControl::budget_exhausted(&sample_job(5), &budget));
        assert!(MtLoopControl::budget_exhausted(&sample_job(6), &budget));
        assert!(MtLoopControl::budget_exhausted(&sample_job(7), &budget));
    }

    #[test]
    fn verifier_feedback_loop_budget_enforced() {
        let mut budget = MtLoopControlBudget::default();
        budget.max_verifier_feedback_loops = 2;
        let history: Vec<VerifierFeedbackRef> = (0..2)
            .map(|i| VerifierFeedbackRef {
                feedback_id: Uuid::now_v7(),
                at_utc: Utc::now(),
                summary: format!("f{i}"),
            })
            .collect();
        let res = MtLoopControl::record_checkpoint(
            &sample_job(0),
            MtLoopState::IteratingOnFeedback {
                feedback_id: Uuid::now_v7(),
            },
            "ok".to_string(),
            vec![],
            &budget,
            history,
            Uuid::now_v7(),
        );
        assert!(matches!(res, Err(LoopControlError::LoopBudgetExceeded(_))));
    }

    #[test]
    fn record_with_feedback_appends_one_entry() {
        let prior = vec![VerifierFeedbackRef {
            feedback_id: Uuid::now_v7(),
            at_utc: Utc::now(),
            summary: "first".to_string(),
        }];
        let new = VerifierFeedbackRef {
            feedback_id: Uuid::now_v7(),
            at_utc: Utc::now(),
            summary: "second".to_string(),
        };
        let cp = MtLoopControl::record_checkpoint_with_feedback(
            &sample_job(1),
            MtLoopState::IteratingOnFeedback {
                feedback_id: new.feedback_id,
            },
            "ok".to_string(),
            vec![],
            &MtLoopControlBudget::default(),
            prior.clone(),
            new.clone(),
            Uuid::now_v7(),
        )
        .unwrap();
        assert_eq!(cp.verifier_feedback_history.len(), 2);
        assert_eq!(cp.verifier_feedback_history[0], prior[0]);
        assert_eq!(cp.verifier_feedback_history[1], new);
    }

    /// WP-1 98efa4d0 process_ledger/mt_loop_control.rs:433: of two checkpoints at the same instant
    /// the one with the higher id is the latest, in whichever order they were stored.
    #[tokio::test]
    async fn mt172_latest_for_job_at_one_instant_is_the_last_of_the_chain() {
        let directory = tempfile::tempdir().expect("temporary checkpoint root");
        let storage = SurrealStorage::open(
            crate::storage::surreal::SurrealStorageConfig::with_path(&directory.path().join("store"))
                .expect("valid checkpoint store path"),
        )
        .await
        .expect("open checkpoint store");
        crate::storage::surreal::bootstrap_production_schemas(&storage)
            .await
            .expect("bootstrap checkpoint schema");
        let scope = ReclaimResourceScope {
            account_uuid: Uuid::now_v7(),
            actor_uuid: Uuid::now_v7(),
            session_uuid: Uuid::now_v7(),
            workspace_id: "workspace-mt172-same-instant".to_owned(),
            access_space_uuid: Uuid::now_v7(),
        };
        let repo = MtLoopCheckpointRepo::open(storage.clone(), scope)
            .await
            .expect("open exact-scope checkpoint repo");
        let queue = crate::mt_executor::queue::MicroTaskQueue::new(storage.clone(), repo.resource_scope());

        crate::storage::tests::seed_signed_in_owner(&storage, repo.resource_scope()).await;

        for (lower_id, higher_id, higher_first) in [(1, 2, false), (3, 4, true)] {
            let wp = format!("WP-MT172-SAME-INSTANT-{lower_id}");
            let job = MicroTaskJob::queue(&wp, "MT-185", PathBuf::from("a.json"), 6, vec![]);
            queue.enqueue(&job).await.expect("enqueue parent job");
            let writer = Uuid::now_v7();
            claim_for(&queue, writer).await;
            let mut lower = MtLoopControl::record_checkpoint(
                &job,
                MtLoopState::WaitingForVerifier,
                "compact summary".to_string(),
                vec![],
                &MtLoopControlBudget::default(),
                vec![],
                writer,
            )
            .expect("record a checkpoint within the budget");
            let mut higher = lower.clone();
            lower.checkpoint_id = Uuid::from_u128(lower_id);
            higher.checkpoint_id = Uuid::from_u128(higher_id);
            let stored = if higher_first { [&higher, &lower] } else { [&lower, &higher] };
            for checkpoint in stored {
                repo.persist(checkpoint).await.expect("persist");
            }

            let latest = repo
                .latest_for_job(job.job_id)
                .await
                .expect("fetch latest")
                .expect("two checkpoints");
            assert_eq!(latest.checkpoint_id, higher.checkpoint_id, "higher id stored first: {higher_first}");
            let chain = repo.chain_for_job(job.job_id).await.expect("chain");
            assert_eq!(chain.last(), Some(&latest));
        }
        drop((repo, queue));
        storage.shutdown().await.expect("close checkpoint store");
    }

    async fn open_checkpoint_store(
        directory: &std::path::Path,
    ) -> (SurrealStorage, MtLoopCheckpointRepo) {
        let storage = SurrealStorage::open(
            crate::storage::surreal::SurrealStorageConfig::with_path(&directory.join("store"))
                .expect("valid checkpoint store path"),
        )
        .await
        .expect("open checkpoint store");
        crate::storage::surreal::bootstrap_production_schemas(&storage)
            .await
            .expect("bootstrap checkpoint schema");
        let scope = ReclaimResourceScope {
            account_uuid: Uuid::now_v7(),
            actor_uuid: Uuid::now_v7(),
            session_uuid: Uuid::now_v7(),
            workspace_id: "workspace-mt172-schema-rules".to_owned(),
            access_space_uuid: Uuid::now_v7(),
        };
        let repo = MtLoopCheckpointRepo::open(storage.clone(), scope)
            .await
            .expect("open exact-scope checkpoint repo");
        (storage, repo)
    }

    async fn claim_for(queue: &crate::mt_executor::queue::MicroTaskQueue, writer: Uuid) {
        queue
            .claim_next(writer)
            .await
            .expect("claim the parent job")
            .expect("a queued job");
    }

    fn checkpoint_of(job: &MicroTaskJob, writer: Uuid, summary: String) -> MtLoopCheckpoint {
        MtLoopControl::record_checkpoint(
            job,
            MtLoopState::WaitingForVerifier,
            summary,
            vec![],
            &MtLoopControlBudget::default(),
            vec![],
            writer,
        )
        .expect("record a checkpoint within the budget")
    }

    /// WP-1 98efa4d0 tests/micro_task_job_tests.rs:874 and tests/mt_loop_control_tests.rs:641:
    /// a deleted job takes all its checkpoints along, and only its own.
    #[tokio::test]
    async fn mt172_a_deleted_job_takes_its_checkpoints_along() {
        let directory = tempfile::tempdir().expect("temporary checkpoint root");
        let (storage, repo) = open_checkpoint_store(directory.path()).await;
        let queue = crate::mt_executor::queue::MicroTaskQueue::new(storage.clone(), repo.resource_scope());

        let mut deleted = sample_job(0);
        let kept = sample_job(0);
        crate::storage::tests::seed_signed_in_owner(&storage, repo.resource_scope()).await;
        queue.enqueue(&deleted).await.expect("enqueue the job to delete");
        queue.enqueue(&kept).await.expect("enqueue the job to keep");
        let writer = Uuid::now_v7();
        claim_for(&queue, writer).await;
        claim_for(&queue, writer).await;
        for iteration_n in 0..3 {
            deleted.iteration_n = iteration_n;
            repo.persist(&checkpoint_of(&deleted, writer, "ok".to_owned()))
                .await
                .expect("persist a checkpoint of the job to delete");
        }
        repo.persist(&checkpoint_of(&kept, writer, "ok".to_owned()))
            .await
            .expect("persist a checkpoint of the job to keep");
        assert_eq!(repo.chain_for_job(deleted.job_id).await.expect("chain").len(), 3);

        let removed: Vec<surrealdb::types::Value> = repo
            .query("DELETE $job RETURN BEFORE;", repo.job_bindings(deleted.job_id))
            .await
            .expect("delete the job");
        assert_eq!(removed.len(), 1, "the job itself was there and is deleted");

        assert!(
            repo.chain_for_job(deleted.job_id).await.expect("chain after delete").is_empty(),
            "no checkpoint may outlive its job"
        );
        assert_eq!(
            repo.chain_for_job(kept.job_id).await.expect("chain of the other job").len(),
            1,
            "the checkpoint of another job stays"
        );
        drop((repo, queue));
        storage.shutdown().await.expect("close checkpoint store");
    }

    #[derive(SurrealValue)]
    struct SummaryBindings {
        record: RecordId,
        summary: String,
    }

    /// WP-1 98efa4d0 tests/mt_loop_control_tests.rs:683: the store itself refuses a summary above
    /// the limit, also for a writer that goes past the check in `persist`.
    #[tokio::test]
    async fn mt172_the_store_refuses_an_oversized_checkpoint_summary() {
        let directory = tempfile::tempdir().expect("temporary checkpoint root");
        let (storage, repo) = open_checkpoint_store(directory.path()).await;
        let queue = crate::mt_executor::queue::MicroTaskQueue::new(storage.clone(), repo.resource_scope());
        let job = sample_job(0);
        crate::storage::tests::seed_signed_in_owner(&storage, repo.resource_scope()).await;
        queue.enqueue(&job).await.expect("enqueue parent job");
        let writer = Uuid::now_v7();
        claim_for(&queue, writer).await;
        let checkpoint = checkpoint_of(&job, writer, "ok".to_owned());
        repo.persist(&checkpoint).await.expect("persist");

        let write = |length: usize| {
            repo.query::<surrealdb::types::Value, _>(
                "UPDATE $record SET compact_summary = $summary RETURN AFTER;",
                SummaryBindings {
                    record: RecordId::new(
                        CHECKPOINT_TABLE,
                        surrealdb::types::Uuid::from(checkpoint.checkpoint_id),
                    ),
                    summary: "z".repeat(length),
                },
            )
        };
        let accepted = write(COMPACT_SUMMARY_MAX_BYTES).await.expect("the limit itself is allowed");
        assert_eq!(accepted.len(), 1, "the direct write reaches the stored checkpoint");
        let refused = write(COMPACT_SUMMARY_MAX_BYTES + 1)
            .await
            .expect_err("one byte above the limit must be refused by the store")
            .to_string();
        assert!(
            refused.contains("compact_summary") && refused.contains("must conform to"),
            "refused for another reason: {refused}"
        );
        let stored = repo
            .get(checkpoint.checkpoint_id)
            .await
            .expect("read back")
            .expect("the checkpoint is still there");
        assert_eq!(stored.compact_summary.len(), COMPACT_SUMMARY_MAX_BYTES);
        drop((repo, queue));
        storage.shutdown().await.expect("close checkpoint store");
    }
}
