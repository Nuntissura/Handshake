//! MT-184 MicroTaskQueue — SurrealDB-backed atomic claim.
//!
//! # Porting notes (PostgreSQL -> embedded SurrealDB)
//!
//! `SELECT ... FOR UPDATE SKIP LOCKED` and `SELECT ... FOR UPDATE` are replaced
//! by guarded single statements. SurrealDB reports affected rows by returning
//! them, so `RETURN AFTER` plus an affected count of zero is the "someone else
//! won" signal the row lock used to give. Each guard below re-states, inside the
//! write, the exact condition the locked read had verified:
//!
//! * `claim_next` re-checks `state = 'queued'` in the claiming UPDATE, so two
//!   claimers racing for the same row cannot both win. `SKIP LOCKED` let the
//!   loser move straight to the next row; the retry loop here reproduces that
//!   by re-selecting, and it terminates because every iteration either claims a
//!   row or observes that no queued row remains.
//! * Every change of state after the claim names a [`MicroTaskClaim`] and states
//!   in the write itself: the claimant, the claim generation, the states it may
//!   come from and, to move the work of a job with a mailbox thread forward or
//!   to fail it, a live lease of the claimant on that thread. Only `cancel_queued` needs no
//!   claim, because nobody holds a queued job.
//! * A queue belongs to one authenticated owner. `enqueue` stores the account,
//!   principal, AccessSpace and workspace on the job, and every statement
//!   requires them, so another owner's queue neither sees nor changes the job.
//! * Each write to a job of that owner also requires, in its own transaction, that the login of the queue is
//!   still live and may still write in the workspace ([`authorized`]).
//! * A claim sets `iteration_n` past every stored outcome of the job, so a job given up and taken again
//!   records new outcomes instead of colliding with old ones.
//! * `escalate_inner` also compare-and-swaps on `escalation_tier`, and appends to
//!   `escalation_history` server-side with `array::append` so a concurrent
//!   escalation cannot clobber a step by writing back a stale array.

use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::PathBuf;
use surrealdb::types::{RecordId, SurrealValue};
use thiserror::Error;
use uuid::Uuid;

use super::job::{
    EscalationStep, EscalationTier, MicroTaskClaim, MicroTaskJob, MicroTaskJobId, MicroTaskJobState,
};
use crate::process_ledger::ReclaimResourceScope;
use crate::storage::surreal::retry::{
    classify_surreal_storage_error, retry_transaction_conflicts, RetryClass,
};
use crate::storage::surreal::{SurrealStorage, SurrealStorageError};

pub(crate) const JOB_TABLE: &str = "kernel_micro_task_job";

/// A claim attempt is retried at most this many times before the queue reports
/// "nothing claimable". Each retry means a different claimer won a specific row,
/// so the bound only matters under extreme contention; it exists so a pathological
/// interleaving cannot spin forever.
const CLAIM_ATTEMPTS: usize = 16;

#[derive(Debug, Error)]
pub enum QueueError {
    #[error("storage error: {0}")]
    Storage(#[from] SurrealStorageError),
    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("invalid escalation transition")]
    InvalidEscalation,
    #[error("job not found")]
    NotFound,
    /// Other writes kept winning, so nothing of this job was stored. Enqueue it again.
    #[error("the job was not stored because of writes at the same time; try again")]
    NotStored,
    /// The login of the queue ended, or it may no longer write in the workspace.
    #[error("the login or its access to the workspace has ended")]
    AccessEnded,
    #[error("hardgated job rejects further claims")]
    HardGated,
    #[error("HardGate transition requires a decision_request mailbox receipt")]
    HardGateMailboxRequired,
    #[error("the claim is not the present claim of this job")]
    StaleClaim,
    #[error("a job in state '{state}' does not allow this transition")]
    IllegalTransition { state: String },
    #[error("the claimant holds no live mailbox lease for this job")]
    LeaseNotLive,
    #[error("a job needs a signed-in account, principal, AccessSpace and workspace")]
    NoOwner,
    /// A worker claimed the job first. Stop it with this claim.
    #[error("the job is already claimed")]
    AlreadyClaimed(MicroTaskClaim),
}

/// What a permitted change of state did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Applied,
    /// The same change had already been made; nothing was written.
    AlreadyApplied,
}

/// One `kernel_micro_task_job` record.
#[derive(Debug, Clone, SurrealValue)]
pub(crate) struct JobRow {
    pub job_id: Uuid,
    pub wp_id: String,
    pub mt_id: String,
    pub mt_contract_path: String,
    pub iteration_n: i64,
    pub max_iterations: i64,
    pub escalation_tier: String,
    pub escalation_history: Vec<Value>,
    pub task_tags: Vec<String>,
    pub lora_id: Option<String>,
    pub mailbox_thread_id: Option<Uuid>,
    pub state: String,
    pub claimed_by_session: Option<Uuid>,
    pub claimed_at_utc: Option<DateTime<Utc>>,
    pub claim_generation: i64,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
    pub starvation_watermark_at_utc: Option<DateTime<Utc>>,
    /// The four owner fields: written at enqueue, filtered on by every
    /// statement, never part of a [`MicroTaskJob`]. Absent from a row read by
    /// a statement that selects explicit fields.
    pub owner_account_id: Option<String>,
    pub actor_principal_id: Option<String>,
    pub access_space_id: Option<String>,
    pub workspace_id: Option<String>,
}

impl TryFrom<JobRow> for MicroTaskJob {
    type Error = QueueError;

    fn try_from(row: JobRow) -> Result<Self, Self::Error> {
        let escalation_tier: EscalationTier =
            serde_json::from_value(Value::String(row.escalation_tier))?;
        let escalation_history: Vec<EscalationStep> =
            serde_json::from_value(Value::Array(row.escalation_history))?;
        let state: MicroTaskJobState = serde_json::from_value(Value::String(row.state))?;
        Ok(Self {
            job_id: MicroTaskJobId(row.job_id),
            wp_id: row.wp_id,
            mt_id: row.mt_id,
            mt_contract_path: PathBuf::from(row.mt_contract_path),
            iteration_n: row.iteration_n as u32,
            max_iterations: row.max_iterations as u32,
            escalation_tier,
            escalation_history,
            task_tags: row.task_tags,
            lora_id: row.lora_id,
            mailbox_thread_id: row.mailbox_thread_id,
            state,
            claimed_by_session: row.claimed_by_session,
            claimed_at_utc: row.claimed_at_utc,
            claim_generation: row.claim_generation as u32,
            created_at_utc: row.created_at_utc,
            updated_at_utc: row.updated_at_utc,
            completion_signal: None,
            progress_artifact_ref: None,
            run_ledger_ref: None,
            starvation_watermark_at_utc: row.starvation_watermark_at_utc,
        })
    }
}

// ── owner ───────────────────────────────────────────────────────────────────

/// Binds as `$owner`. Every statement on `kernel_micro_task_job` requires it.
#[derive(Debug, Clone, SurrealValue)]
pub(crate) struct OwnerFields {
    owner_account_id: String,
    actor_principal_id: String,
    access_space_id: String,
    workspace_id: String,
    /// The `authenticated_sessions` record of the login that the queue acts under.
    login: RecordId,
}

macro_rules! owned {
    () => {
        " owner_account_id = $owner.owner_account_id \
         AND actor_principal_id = $owner.actor_principal_id \
         AND access_space_id = $owner.access_space_id \
         AND workspace_id = $owner.workspace_id "
    };
}
pub(crate) use owned;

/// The message of the refusal that [`authorized`] throws.
pub(crate) const ACCESS_ENDED: &str = "mt-job-access-ended";

/// Statements that refuse unless the login of `$owner` is live and still holds the right `$capability` with the
/// action `$action` in the workspace.
macro_rules! login_checked {
    ($capability:literal, $action:literal) => {
        concat!(" LET $login = $owner.login; \
         IF !fn::mt109_session_lineage_live($login) \
             OR record::id($login.account_id) != $owner.owner_account_id \
             OR record::id($login.principal_id) != $owner.actor_principal_id \
             OR record::id($login.access_space_id) != $owner.access_space_id \
             OR !($login.delegated_capabilities CONTAINS '*' OR $login.delegated_capabilities CONTAINS '", $capability, "') \
             OR !($login.principal_id.delegated_capabilities CONTAINS '*' \
                 OR $login.principal_id.delegated_capabilities CONTAINS '", $capability, "') \
         { THROW 'mt-job-access-ended'; }; \
         LET $workspace = (SELECT VALUE id FROM protected_resources WHERE resource_kind = 'workspace' \
             AND external_resource_id = $owner.workspace_id LIMIT 1)[0]; \
         LET $account = $login.account_id; LET $principal = $login.principal_id; \
         LET $space = $login.access_space_id; \
         LET $grants = (SELECT VALUE id FROM resource_grants WHERE account_id = $account \
             AND principal_id = $principal AND access_space_id = $space AND resource_id = $workspace \
             AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) \
             AND $workspace.policy_version <= policy_version AND policy_version <= $login.policy_version \
             AND actions CONTAINS '", $action, "' AND capability_ids CONTAINS '", $capability, "' \
             AND delegation_chain = $login.delegation_chain); \
         IF $workspace = NONE OR $workspace.lifecycle_state != 'active' \
             OR $workspace.created_by_principal_id.status != 'enabled' \
             OR $workspace.owner_account_id != $account OR $workspace.access_space_id != $space \
             OR array::len($grants) = 0 \
         { THROW 'mt-job-access-ended'; }; ")
    };
}
pub(crate) use login_checked;

/// [`login_checked`] for a write. It touches the login and the grant, so a revocation that commits at the same time
/// makes one fail.
macro_rules! authorized {
    () => {
        concat!(
            $crate::mt_executor::queue::login_checked!("fs.write", "update"),
            "UPDATE $login SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN NONE; \
             UPDATE $grants SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN NONE; "
        )
    };
}
pub(crate) use authorized;

/// Opens a write on the job `$job_id`: nothing for a job that is not of `$owner`, then [`authorized`], then the
/// write, which [`fenced_end`] closes and returns.
macro_rules! fenced {
    () => {
        concat!(
            "RETURN { IF count((SELECT VALUE id FROM kernel_micro_task_job WHERE",
            owned!(),
            "AND job_id = $job_id)) = 0 { RETURN []; }; ",
            authorized!(),
            "LET $written = ("
        )
    };
}
pub(crate) use fenced;

/// As [`fenced`], for a read: the login needs the right to read, and nothing is written.
macro_rules! readable {
    () => {
        concat!(
            "RETURN { IF count((SELECT VALUE id FROM kernel_micro_task_job WHERE",
            owned!(),
            "AND job_id = $job_id)) = 0 { RETURN []; }; ",
            login_checked!("fs.read", "read"),
            "LET $written = ("
        )
    };
}

macro_rules! fenced_end {
    () => {
        "); RETURN $written; };"
    };
}
pub(crate) use fenced_end;

/// The next iteration of the job `$job`: after every outcome stored for it.
macro_rules! next_iteration {
    () => {
        " iteration_n = math::max(array::concat([iteration_n ?? 0], \
         (SELECT VALUE iteration_n + 1 FROM kernel_mt_outcome WHERE job_id = $job))), "
    };
}
pub(crate) use next_iteration;

// ── bindings ────────────────────────────────────────────────────────────────

#[derive(Clone, SurrealValue)]
struct CreateJobBindings {
    owner: OwnerFields,
    record: RecordId,
    content: surrealdb::types::Value,
}

#[derive(SurrealValue)]
struct JobIdBinding {
    job_id: Uuid,
    owner: OwnerFields,
}

#[derive(SurrealValue)]
struct OwnerBinding {
    owner: OwnerFields,
}

#[derive(Clone, SurrealValue)]
struct ClaimBindings {
    owner: OwnerFields,
    job: RecordId,
    job_id: Uuid,
    session_id: Uuid,
    now: DateTime<Utc>,
}

#[derive(Clone, SurrealValue)]
struct UpdateStateBindings {
    owner: OwnerFields,
    job_id: Uuid,
    session_id: Uuid,
    generation: i64,
    needs_lease: bool,
    lease_id: Option<Uuid>,
    from_states: Vec<String>,
    state: String,
    transition_reason: Option<String>,
    now: DateTime<Utc>,
}

#[derive(Clone, SurrealValue)]
struct CancelQueuedBindings {
    owner: OwnerFields,
    job_id: Uuid,
    generation: i64,
    transition_reason: String,
    now: DateTime<Utc>,
}

#[derive(Clone, SurrealValue)]
struct EscalateBindings {
    owner: OwnerFields,
    job_id: Uuid,
    session_id: Uuid,
    generation: i64,
    needs_lease: bool,
    lease_id: Option<Uuid>,
    from_states: Vec<String>,
    current_tier: String,
    tier: String,
    step: Value,
    state: String,
    lora_id: Option<String>,
    transition_reason: String,
    now: DateTime<Utc>,
}

// ── statements ──────────────────────────────────────────────────────────────

const ENQUEUE_QUERY: &str = concat!(
    "RETURN { ",
    authorized!(),
    "LET $written = (CREATE $record CONTENT $content RETURN AFTER); RETURN $written; };"
);

const NEXT_QUEUED_QUERY: &str = concat!(
    "SELECT VALUE job_id FROM kernel_micro_task_job WHERE",
    owned!(),
    "AND state = 'queued' ORDER BY created_at_utc ASC LIMIT 1;"
);

/// The `AND state = 'queued'` is the whole claim. It re-states inside the write
/// what the `FOR UPDATE` read had verified, so a row already claimed by another
/// session matches zero rows here.
const CLAIM_QUERY: &str = concat!(
    fenced!(),
    "UPDATE kernel_micro_task_job SET",
    next_iteration!(),
    "state = 'claimed', claimed_by_session = $session_id, claimed_at_utc = $now, \
     claim_generation = (claim_generation ?? 0) + 1, updated_at_utc = $now WHERE",
    owned!(),
    "AND job_id = $job_id AND state = 'queued' RETURN AFTER",
    fenced_end!()
);

/// The owner, claimant, generation, prior state and lease are all stated inside the write, so no other writer can
/// slip between the check and the change. The lease counts only on the job's own thread.
const UPDATE_STATE_QUERY: &str = concat!(
    fenced!(),
    "UPDATE kernel_micro_task_job SET \
     state = $state, updated_at_utc = $now, \
     transition_reason = IF $transition_reason = NONE { transition_reason } \
       ELSE { $transition_reason } WHERE",
    owned!(),
    "AND job_id = $job_id AND claimed_by_session = $session_id \
     AND claim_generation = $generation AND state INSIDE $from_states \
     AND ($needs_lease = false OR mailbox_thread_id = NONE \
       OR count((SELECT VALUE lease_id FROM role_mailbox_claim_lease \
       WHERE record::id(thread_id) = $parent.mailbox_thread_id AND holder_session_id = $session_id \
       AND ($lease_id = NONE OR lease_id = $lease_id) \
       AND released_at_utc = NONE AND expires_at_utc > time::now())) > 0) \
     RETURN AFTER",
    fenced_end!()
);

/// Cancels a job that no worker holds. A claim made meanwhile changes both the state and the generation.
const CANCEL_QUEUED_QUERY: &str = concat!(
    fenced!(),
    "UPDATE kernel_micro_task_job SET \
     state = 'cancelled', transition_reason = $transition_reason, updated_at_utc = $now WHERE",
    owned!(),
    "AND job_id = $job_id AND state = 'queued' AND claim_generation = $generation RETURN AFTER",
    fenced_end!()
);

const ESCALATE_QUERY: &str = concat!(
    fenced!(),
    "UPDATE kernel_micro_task_job SET \
     escalation_tier = $tier, \
     escalation_history = array::append(escalation_history, $step), \
     state = $state, \
     lora_id = IF $lora_id = NONE { lora_id } ELSE { $lora_id }, \
     transition_reason = $transition_reason, \
     updated_at_utc = $now WHERE",
    owned!(),
    "AND job_id = $job_id AND claimed_by_session = $session_id \
     AND claim_generation = $generation AND state INSIDE $from_states \
     AND ($needs_lease = false OR mailbox_thread_id = NONE \
       OR count((SELECT VALUE lease_id FROM role_mailbox_claim_lease \
       WHERE record::id(thread_id) = $parent.mailbox_thread_id AND holder_session_id = $session_id \
       AND ($lease_id = NONE OR lease_id = $lease_id) \
       AND released_at_utc = NONE AND expires_at_utc > time::now())) > 0) \
     AND escalation_tier = $current_tier RETURN AFTER",
    fenced_end!()
);

const GET_JOB_QUERY: &str = concat!(
    readable!(),
    "SELECT job_id, wp_id, mt_id, mt_contract_path, iteration_n, \
     max_iterations, escalation_tier, escalation_history, task_tags, lora_id, mailbox_thread_id, \
     state, claimed_by_session, claimed_at_utc, claim_generation, created_at_utc, updated_at_utc, \
     starvation_watermark_at_utc \
     FROM kernel_micro_task_job WHERE",
    owned!(),
    "AND job_id = $job_id",
    fenced_end!()
);

const GET_STATE_QUERY: &str = concat!(
    readable!(),
    "SELECT VALUE state FROM kernel_micro_task_job WHERE",
    owned!(),
    "AND job_id = $job_id",
    fenced_end!()
);

/// What a refused change reads to say why it was refused.
const GET_CLAIM_QUERY: &str = concat!(
    "SELECT state, mailbox_thread_id, claimed_by_session, claim_generation, transition_reason \
     FROM kernel_micro_task_job WHERE",
    owned!(),
    "AND job_id = $job_id;"
);

#[derive(SurrealValue)]
struct ClaimRow {
    state: String,
    mailbox_thread_id: Option<Uuid>,
    claimed_by_session: Option<Uuid>,
    claim_generation: i64,
    transition_reason: Option<String>,
}

const GET_TIER_QUERY: &str = concat!(
    "SELECT VALUE escalation_tier FROM kernel_micro_task_job WHERE",
    owned!(),
    "AND job_id = $job_id;"
);

impl ClaimRow {
    fn is_of(&self, claim: &MicroTaskClaim) -> bool {
        self.claimed_by_session == Some(claim.session_id)
            && self.claim_generation == i64::from(claim.generation)
    }

    /// The row already shows this state, with this reason when the caller gave one.
    fn already_is(&self, state: MicroTaskJobState, reason: Option<&str>) -> bool {
        self.state == state.as_str()
            && reason.is_none_or(|reason| self.transition_reason.as_deref() == Some(reason))
    }
}

/// The states from which the claimant may escalate.
const ESCALATE_FROM: [MicroTaskJobState; 3] = [
    MicroTaskJobState::Claimed,
    MicroTaskJobState::Running,
    MicroTaskJobState::Escalated,
];

// ── queue ───────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct MicroTaskQueue {
    storage: SurrealStorage,
    owner: OwnerFields,
}

impl MicroTaskQueue {
    /// The queue of one owner. `scope` is the caller's authenticated context,
    /// never a value taken from a job or a request payload.
    pub fn new(storage: SurrealStorage, scope: &ReclaimResourceScope) -> Self {
        let id = |id: Uuid| {
            if id.is_nil() {
                String::new()
            } else {
                id.to_string()
            }
        };
        Self {
            storage,
            owner: OwnerFields {
                owner_account_id: id(scope.account_uuid),
                actor_principal_id: id(scope.actor_uuid),
                access_space_id: id(scope.access_space_uuid),
                workspace_id: Some(scope.workspace_id.clone())
                    .filter(|workspace| !workspace.trim().is_empty())
                    .unwrap_or_default(),
                login: RecordId::new("authenticated_sessions", scope.session_uuid.to_string()),
            },
        }
    }

    pub(crate) fn owner(&self) -> OwnerFields {
        self.owner.clone()
    }

    pub fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    pub(crate) async fn query<R, B>(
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

    /// A read of a job. A login that ended, or may no longer read the workspace, gets no field of it.
    async fn read_query<R, B>(&self, statement: &'static str, bindings: B) -> Result<Vec<R>, QueueError>
    where
        R: SurrealValue + Send + 'static,
        B: SurrealValue + Send + 'static,
    {
        self.query(statement, bindings).await.map_err(|error| {
            if error.to_string().contains(ACCESS_ENDED) { QueueError::AccessEnded } else { error.into() }
        })
    }

    /// A write to a job. Writes under one login touch the same rows, so a commit conflict is replayed; a conflict
    /// that outlasts the replays wrote nothing and is reported as the empty result of a lost race (MT-141 V2-R3).
    pub(crate) async fn claim_query<R, B>(
        &self,
        statement: &'static str,
        bindings: B,
    ) -> Result<Vec<R>, QueueError>
    where
        R: SurrealValue + Send + 'static,
        B: SurrealValue + Clone + Send + Sync + 'static,
    {
        let replay_key = format!("mt-job-write:{}", Uuid::now_v7());
        match retry_transaction_conflicts(&self.storage, replay_key, || {
            self.query(statement, bindings.clone())
        })
        .await
        {
            Ok(rows) => Ok(rows),
            Err(error)
                if classify_surreal_storage_error(&error) == RetryClass::RetryableTransient =>
            {
                Ok(Vec::new())
            }
            Err(error) if error.to_string().contains(ACCESS_ENDED) => Err(QueueError::AccessEnded),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn enqueue(&self, job: &MicroTaskJob) -> Result<(), QueueError> {
        let owner = self.owner();
        if [
            &owner.owner_account_id,
            &owner.actor_principal_id,
            &owner.access_space_id,
            &owner.workspace_id,
        ]
        .iter()
        .any(|field| field.is_empty())
        {
            return Err(QueueError::NoOwner);
        }
        let content = JobRow {
            job_id: job.job_id.as_uuid(),
            wp_id: job.wp_id.clone(),
            mt_id: job.mt_id.clone(),
            mt_contract_path: job.mt_contract_path.to_string_lossy().to_string(),
            iteration_n: job.iteration_n as i64,
            max_iterations: job.max_iterations as i64,
            escalation_tier: job.escalation_tier.as_str().to_string(),
            escalation_history: json_array(&job.escalation_history)?,
            task_tags: job.task_tags.clone(),
            lora_id: job.lora_id.clone(),
            mailbox_thread_id: job.mailbox_thread_id,
            state: job.state.as_str().to_string(),
            claimed_by_session: job.claimed_by_session,
            claimed_at_utc: job.claimed_at_utc,
            claim_generation: i64::from(job.claim_generation),
            created_at_utc: job.created_at_utc,
            updated_at_utc: job.updated_at_utc,
            // A newly enqueued job has never been emitted as starved, so the
            // MT-187 watermark starts unset and is written later by the
            // scheduler's WATERMARK_CLAIM_QUERY.
            starvation_watermark_at_utc: job.starvation_watermark_at_utc,
            owner_account_id: Some(owner.owner_account_id),
            actor_principal_id: Some(owner.actor_principal_id),
            access_space_id: Some(owner.access_space_id),
            workspace_id: Some(owner.workspace_id),
        };
        // CREATE, not UPSERT: a duplicate job id must fail exactly as the
        // original INSERT did rather than silently replacing a live job.
        let rows: Vec<JobRow> = self
            .claim_query(
                ENQUEUE_QUERY,
                CreateJobBindings {
                    owner: self.owner(),
                    record: job_record(job.job_id.as_uuid()),
                    content: content.into_value(),
                },
            )
            .await?;
        stored(rows)
    }

    /// Atomically claim the next queued job, oldest first.
    ///
    /// Returns `None` only when no queued job remains (or when contention
    /// exhausted [`CLAIM_ATTEMPTS`], which is indistinguishable to the caller
    /// from "another claimer took it" and is safe to retry).
    pub async fn claim_next(&self, session_id: Uuid) -> Result<Option<MicroTaskJobId>, QueueError> {
        for _ in 0..CLAIM_ATTEMPTS {
            let candidates: Vec<Uuid> = self
                .query(
                    NEXT_QUEUED_QUERY,
                    OwnerBinding {
                        owner: self.owner(),
                    },
                )
                .await?;
            let Some(job_id) = candidates.into_iter().next() else {
                return Ok(None);
            };
            let claimed: Vec<JobRow> = self
                .claim_query(
                    CLAIM_QUERY,
                    ClaimBindings {
                        owner: self.owner(),
                        job: job_record(job_id),
                        job_id,
                        session_id,
                        now: Utc::now(),
                    },
                )
                .await?;
            if !claimed.is_empty() {
                return Ok(Some(MicroTaskJobId(job_id)));
            }
            // Another claimer won this row. Loop: this is the `SKIP LOCKED`
            // behaviour of moving on to the next candidate.
        }
        Ok(None)
    }

    /// Moves the job of `claim` to `new_state`.
    ///
    /// Refused without any write when the claim is not the present one, the job is in a state that does not lead
    /// to `new_state`, or the move needs a lease (see the module notes) that the claimant does not hold. Giving the
    /// work up (queued, cancellation) needs none, so that a person can always stop a task whose worker hangs
    /// and an expired lease strands no job.
    pub async fn update_state(
        &self,
        claim: &MicroTaskClaim,
        new_state: MicroTaskJobState,
        transition_reason: Option<String>,
    ) -> Result<Transition, QueueError> {
        use MicroTaskJobState as S;
        let (from, needs_lease): (&[S], bool) = match new_state {
            S::Running => (&[S::Claimed], true),
            S::AwaitingVerification => (&[S::Running], true),
            S::Completed => (&[S::Running, S::AwaitingVerification], true),
            S::HardGated => (&[S::Claimed, S::Running, S::Escalated], true),
            // Also from awaiting verification: the executor gives its lease up there, so without this way back
            // nobody could finish a job whose verification never comes.
            S::Queued => (
                &[S::Claimed, S::Running, S::AwaitingVerification, S::Escalated],
                false,
            ),
            // An expired lease is not a failure, so a worker that lost its lease cannot declare one.
            S::Failed => (
                &[S::Claimed, S::Running, S::AwaitingVerification, S::Escalated],
                true,
            ),
            S::CancellationRequested => {
                (&[S::Claimed, S::Running, S::AwaitingVerification], false)
            }
            S::Cancelled => (
                &[
                    S::Claimed,
                    S::Running,
                    S::AwaitingVerification,
                    S::Escalated,
                    S::CancellationRequested,
                ],
                false,
            ),
            // Only a claim makes a job claimed, and only `escalate` makes it escalated.
            S::Claimed | S::Escalated => (&[], false),
        };
        let from_states: Vec<String> = from.iter().map(|s| s.as_str().to_string()).collect();
        // An empty result is a refusal or a lost commit race; only the second is worth another attempt.
        let mut refusal = QueueError::NotFound;
        for _ in 0..CLAIM_ATTEMPTS {
            let updated: Vec<JobRow> = self
                .claim_query(
                    UPDATE_STATE_QUERY,
                    UpdateStateBindings {
                        owner: self.owner(),
                        job_id: claim.job_id.as_uuid(),
                        session_id: claim.session_id,
                        generation: i64::from(claim.generation),
                        needs_lease,
                        lease_id: claim.lease_id,
                        from_states: from_states.clone(),
                        state: new_state.as_str().to_string(),
                        transition_reason: transition_reason.clone(),
                        now: Utc::now(),
                    },
                )
                .await?;
            if !updated.is_empty() {
                return Ok(Transition::Applied);
            }
            let row = self.claim_row(claim.job_id).await?;
            if row.state == S::HardGated.as_str() && new_state != S::HardGated {
                return Err(QueueError::HardGated);
            }
            if !row.is_of(claim) {
                return Err(QueueError::StaleClaim);
            }
            if row.already_is(new_state, transition_reason.as_deref()) {
                return Ok(Transition::AlreadyApplied);
            }
            if !from_states.contains(&row.state) {
                return Err(QueueError::IllegalTransition { state: row.state });
            }
            refusal = if needs_lease && row.mailbox_thread_id.is_some() {
                QueueError::LeaseNotLive
            } else {
                QueueError::IllegalTransition { state: row.state }
            };
        }
        Err(refusal)
    }

    /// Cancels a queued job: the way to drop a task that no worker holds. `read_generation` is the claim
    /// generation of the snapshot that the caller decided on. A worker that claims first wins, and the caller gets
    /// [`QueueError::AlreadyClaimed`] with that claim, to stop it through [`Self::update_state`].
    pub async fn cancel_queued(
        &self,
        job_id: MicroTaskJobId,
        read_generation: u32,
        reason: String,
    ) -> Result<Transition, QueueError> {
        use MicroTaskJobState as S;
        let mut refusal = QueueError::NotFound;
        for _ in 0..CLAIM_ATTEMPTS {
            let updated: Vec<JobRow> = self
                .claim_query(
                    CANCEL_QUEUED_QUERY,
                    CancelQueuedBindings {
                        owner: self.owner(),
                        job_id: job_id.as_uuid(),
                        generation: i64::from(read_generation),
                        transition_reason: reason.clone(),
                        now: Utc::now(),
                    },
                )
                .await?;
            if !updated.is_empty() {
                return Ok(Transition::Applied);
            }
            let row = self.claim_row(job_id).await?;
            let same_generation = row.claim_generation == i64::from(read_generation);
            if same_generation && row.already_is(S::Cancelled, Some(&reason)) {
                return Ok(Transition::AlreadyApplied);
            }
            if row.state == S::Queued.as_str() {
                if !same_generation {
                    return Err(QueueError::StaleClaim);
                }
                refusal = QueueError::IllegalTransition { state: row.state };
                continue;
            }
            let held = [
                S::Claimed,
                S::Running,
                S::AwaitingVerification,
                S::Escalated,
                S::CancellationRequested,
            ]
            .iter()
            .any(|state| state.as_str() == row.state);
            return Err(match row.claimed_by_session {
                Some(session_id) if held => QueueError::AlreadyClaimed(MicroTaskClaim {
                    job_id,
                    session_id,
                    generation: row.claim_generation as u32,
                    lease_id: None,
                }),
                _ => QueueError::IllegalTransition { state: row.state },
            });
        }
        Err(refusal)
    }

    async fn claim_row(&self, job_id: MicroTaskJobId) -> Result<ClaimRow, QueueError> {
        let rows: Vec<ClaimRow> = self
            .query(
                GET_CLAIM_QUERY,
                JobIdBinding {
                    job_id: job_id.as_uuid(),
                    owner: self.owner(),
                },
            )
            .await?;
        rows.into_iter().next().ok_or(QueueError::NotFound)
    }

    pub async fn escalate(
        &self,
        claim: &MicroTaskClaim,
        new_tier: EscalationTier,
        reason: String,
    ) -> Result<EscalationStep, QueueError> {
        self.escalate_inner(claim, new_tier, reason, None, None)
            .await
    }

    pub async fn escalate_with_lora(
        &self,
        claim: &MicroTaskClaim,
        new_tier: EscalationTier,
        reason: String,
        lora_id: Option<String>,
    ) -> Result<EscalationStep, QueueError> {
        self.escalate_inner(claim, new_tier, reason, lora_id, None)
            .await
    }

    pub async fn hard_gate_after_mailbox_post(
        &self,
        claim: &MicroTaskClaim,
        reason: String,
        decision_request_message_id: Uuid,
    ) -> Result<EscalationStep, QueueError> {
        self.escalate_inner(
            claim,
            EscalationTier::HardGate,
            reason,
            None,
            Some(decision_request_message_id),
        )
        .await
    }

    async fn escalate_inner(
        &self,
        claim: &MicroTaskClaim,
        new_tier: EscalationTier,
        reason: String,
        lora_id: Option<String>,
        hardgate_decision_request_message_id: Option<Uuid>,
    ) -> Result<EscalationStep, QueueError> {
        let tiers: Vec<String> = self
            .query(
                GET_TIER_QUERY,
                JobIdBinding {
                    job_id: claim.job_id.as_uuid(),
                    owner: self.owner(),
                },
            )
            .await?;
        let Some(current_tier_s) = tiers.into_iter().next() else {
            return Err(QueueError::NotFound);
        };
        let current_tier: EscalationTier =
            serde_json::from_value(Value::String(current_tier_s.clone()))?;
        // Monotonic: new tier must equal current.next() unless re-issuing same.
        let allowed = match current_tier.next() {
            Some(next) => next == new_tier,
            None => false,
        };
        if !allowed {
            return Err(QueueError::InvalidEscalation);
        }
        if matches!(new_tier, EscalationTier::HardGate)
            && hardgate_decision_request_message_id.is_none()
        {
            return Err(QueueError::HardGateMailboxRequired);
        }
        let step = EscalationStep {
            from_tier: current_tier,
            to_tier: new_tier,
            reason: reason.clone(),
            recorded_at_utc: Utc::now(),
        };
        let new_state = if matches!(new_tier, EscalationTier::HardGate) {
            "hard_gated"
        } else {
            "escalated"
        };
        let transition_reason = hardgate_decision_request_message_id
            .map(|message_id| format!("{reason}; decision_request_message_id={message_id}"))
            .unwrap_or_else(|| reason.clone());
        // Compare-and-swap on the tier read above: a concurrent escalation that
        // already moved the tier makes this affect zero rows, so the monotonic
        // ladder cannot be skipped or double-stepped.
        let updated: Vec<JobRow> = self
            .claim_query(
                ESCALATE_QUERY,
                EscalateBindings {
                    owner: self.owner(),
                    job_id: claim.job_id.as_uuid(),
                    session_id: claim.session_id,
                    generation: i64::from(claim.generation),
                    needs_lease: true,
                    lease_id: claim.lease_id,
                    from_states: ESCALATE_FROM.map(|s| s.as_str().to_string()).to_vec(),
                    current_tier: current_tier_s,
                    tier: new_tier.as_str().to_string(),
                    step: serde_json::to_value(&step)?,
                    state: new_state.to_string(),
                    lora_id,
                    transition_reason,
                    now: Utc::now(),
                },
            )
            .await?;
        if updated.is_empty() {
            let row = self.claim_row(claim.job_id).await?;
            return Err(if !row.is_of(claim) {
                QueueError::StaleClaim
            } else if !ESCALATE_FROM.iter().any(|s| s.as_str() == row.state) {
                QueueError::IllegalTransition { state: row.state }
            } else if row.mailbox_thread_id.is_some() {
                QueueError::LeaseNotLive
            } else {
                QueueError::InvalidEscalation
            });
        }
        Ok(step)
    }

    pub async fn get_state(
        &self,
        job_id: MicroTaskJobId,
    ) -> Result<Option<MicroTaskJobState>, QueueError> {
        let states: Vec<String> = self
            .read_query(
                GET_STATE_QUERY,
                JobIdBinding {
                    job_id: job_id.as_uuid(),
                    owner: self.owner(),
                },
            )
            .await?;
        let Some(state) = states.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_value(Value::String(state))?))
    }

    pub async fn get_job(
        &self,
        job_id: MicroTaskJobId,
    ) -> Result<Option<MicroTaskJob>, QueueError> {
        let rows: Vec<JobRow> = self
            .read_query(
                GET_JOB_QUERY,
                JobIdBinding {
                    job_id: job_id.as_uuid(),
                    owner: self.owner(),
                },
            )
            .await?;
        rows.into_iter().next().map(TryInto::try_into).transpose()
    }
}

pub(crate) fn job_record(id: Uuid) -> RecordId {
    RecordId::new(JOB_TABLE, surrealdb::types::Uuid::from(id))
}

fn json_array<T: serde::Serialize>(values: &[T]) -> Result<Vec<Value>, QueueError> {
    values
        .iter()
        .map(|value| serde_json::to_value(value).map_err(QueueError::from))
        .collect()
}

/// An enqueue must not answer "done" for the empty result that [`MicroTaskQueue::claim_query`] gives a conflict.
fn stored<R>(rows: Vec<R>) -> Result<(), QueueError> {
    if rows.is_empty() {
        return Err(QueueError::NotStored);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mt207_a_conflict_that_outlasts_the_replays_is_not_a_stored_job() {
        assert!(matches!(stored::<()>(Vec::new()), Err(QueueError::NotStored)));
        assert!(stored(vec![()]).is_ok());
    }
}
