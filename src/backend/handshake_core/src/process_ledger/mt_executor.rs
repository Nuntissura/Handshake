//! MT-189 contract-path MicroTaskExecutor orchestrator.
//!
//! This module wires the X.2 executor to the X.1 mailbox primitives through
//! explicit queue, lease, router, backpressure, checkpoint, and outcome side
//! effects. The older `crate::mt_executor::executor::run_job` surface remains
//! a single-job in-memory loop for compatibility; this module is the durable
//! orchestration entrypoint required by MT-189.

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use thiserror::Error;
use uuid::Uuid;

use crate::flight_recorder::fr_event_registry::FrEventId;
use crate::flight_recorder::{
    FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use crate::mt_executor::{
    CompletionSignal, EscalationTier, FairScheduler, MicroTaskExecutor, MicroTaskJob,
    MicroTaskClaim, MicroTaskJobState, MicroTaskQueue, MtCancellationReason, MtCoderHandle,
    MtExecutionContext, MtIterationOutcome, MtLoopControl, MtLoopState, MtOutcome, MtOutcomeError,
    MtOutcomeKind, MtOutcomeRecorder, QueueError, SchedulerError, Transition,
};
use crate::process_ledger::mt_loop_control::{MtLoopCheckpoint, MtLoopCheckpointRepo};
use crate::role_mailbox::RoleId;
use crate::role_mailbox_v1::{
    ArtifactPointer, BackpressureDecision, BackpressureGuard, CompletionState, DecisionOption,
    DecisionRequestBody, ExecutorIdentity, ExecutorRouter as MailboxExecutorRouter,
    FamilyEscalationTier, LeaseRequest, MessageFamily, MessageType, MicroTaskCompletionReportBody,
    MicroTaskEscalationBody, MicroTaskExecutorContractRef, MicroTaskRef,
    MicroTaskVerificationNeededBody, PriorAttemptRef, RoleMailboxClaimLeaseV1,
    RoleMailboxRepository, RoleMailboxThreadId, RouteDecision,
};
use crate::storage::surreal::SurrealStorage;

#[derive(Clone)]
pub struct CoderAuthorizationToken {
    executor_identity: ExecutorIdentity,
    issued_at_utc: chrono::DateTime<Utc>,
}

impl CoderAuthorizationToken {
    pub fn for_executor_identity(executor_identity: &ExecutorIdentity) -> Self {
        Self {
            executor_identity: executor_identity.clone(),
            issued_at_utc: Utc::now(),
        }
    }

    pub fn executor_identity(&self) -> &ExecutorIdentity {
        &self.executor_identity
    }

    pub fn issued_at_utc(&self) -> chrono::DateTime<Utc> {
        self.issued_at_utc
    }
}

#[derive(Clone)]
pub struct AuthorizedMtCoder {
    inner: Arc<dyn MtCoderHandle>,
    token: CoderAuthorizationToken,
}

impl AuthorizedMtCoder {
    pub fn new(inner: Arc<dyn MtCoderHandle>, token: CoderAuthorizationToken) -> Self {
        Self { inner, token }
    }

    pub fn token(&self) -> &CoderAuthorizationToken {
        &self.token
    }

    async fn execute(
        &self,
        ctx: MtExecutionContext,
    ) -> Result<crate::mt_executor::MtIterationResult, crate::mt_executor::MtCoderError> {
        self.inner.execute(ctx).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MtExecutorRunOutcome {
    NoWork,
    Completed {
        job_id: Uuid,
        signal: CompletionSignal,
    },
    AwaitingVerification {
        job_id: Uuid,
        message_id: Uuid,
    },
    Escalated {
        job_id: Uuid,
        new_tier: EscalationTier,
    },
    HardGated {
        job_id: Uuid,
        reason: String,
    },
    Cancelled {
        job_id: Uuid,
        reason: MtCancellationReason,
    },
    Deferred {
        job_id: Option<Uuid>,
        reason: String,
        retry_after_secs: u32,
        backpressure_receipt_id: Option<Uuid>,
    },
    Failed {
        job_id: Option<Uuid>,
        reason: String,
    },
    /// The store refused the executor's write: another claim holds the job, it was stopped, its lease ran out or
    /// the login ended. Nothing was recorded against the task.
    Refused {
        job_id: Option<Uuid>,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MtExecutorRunError {
    #[error("deferred: {reason}")]
    Deferred {
        reason: String,
        retry_after_secs: u32,
        backpressure_receipt_id: Option<Uuid>,
    },
    #[error("queue error: {0}")]
    Queue(String),
    #[error("mailbox error: {0}")]
    Mailbox(String),
    #[error("lease error: {0}")]
    Lease(String),
    #[error("routing denied: {0}")]
    RoutingDenied(String),
    #[error("checkpoint error: {0}")]
    Checkpoint(String),
    #[error("outcome error: {0}")]
    Outcome(String),
    #[error("coder error: {0}")]
    Coder(String),
    #[error("flight recorder error: {0}")]
    FlightRecorder(String),
    #[error("missing mailbox thread for job {0}")]
    MissingMailboxThread(Uuid),
    #[error("refused: {0}")]
    Refused(String),
}

impl MtExecutorRunError {
    fn into_outcome(self, job_id: Option<Uuid>) -> MtExecutorRunOutcome {
        match self {
            MtExecutorRunError::Deferred {
                reason,
                retry_after_secs,
                backpressure_receipt_id,
            } => MtExecutorRunOutcome::Deferred {
                job_id,
                reason,
                retry_after_secs,
                backpressure_receipt_id,
            },
            MtExecutorRunError::Refused(reason) => MtExecutorRunOutcome::Refused { job_id, reason },
            other => MtExecutorRunOutcome::Failed {
                job_id,
                reason: other.to_string(),
            },
        }
    }
}

pub struct MtExecutorRunConfig<'a, IO: MtExecutorIo + ?Sized> {
    pub io: &'a IO,
    pub coder: AuthorizedMtCoder,
    pub lease_duration_secs: u32,
    pub max_jobs: u32,
}

impl<'a, IO: MtExecutorIo + ?Sized> MtExecutorRunConfig<'a, IO> {
    pub fn new(io: &'a IO, coder: AuthorizedMtCoder) -> Self {
        Self {
            io,
            coder,
            lease_duration_secs: 300,
            max_jobs: 1,
        }
    }
}

#[async_trait]
pub trait MtExecutorIo: Send + Sync {
    async fn claim_next(
        &self,
        executor_identity: &ExecutorIdentity,
    ) -> Result<Option<MicroTaskJob>, MtExecutorRunError>;

    async fn mark_running(&self, claim: &MicroTaskClaim) -> Result<(), MtExecutorRunError>;

    async fn acquire_mailbox_lease(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        lease_duration_secs: u32,
    ) -> Result<RoleMailboxClaimLeaseV1, MtExecutorRunError>;

    async fn persist_checkpoint(
        &self,
        checkpoint: &MtLoopCheckpoint,
    ) -> Result<(), MtExecutorRunError>;

    async fn persist_outcome(
        &self,
        job: &MicroTaskJob,
        outcome: MtOutcome,
        session_id: Uuid,
    ) -> Result<(), MtExecutorRunError>;

    async fn post_completion_report(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        summary: String,
        evidence_pointers: Vec<String>,
    ) -> Result<Uuid, MtExecutorRunError>;

    async fn post_verification_needed(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        reason: String,
    ) -> Result<Uuid, MtExecutorRunError>;

    async fn post_escalation(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        from_tier: EscalationTier,
        to_tier: EscalationTier,
        reason: String,
    ) -> Result<Uuid, MtExecutorRunError>;

    async fn post_hardgate_decision(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        reason: String,
    ) -> Result<Uuid, MtExecutorRunError>;

    async fn update_state(
        &self,
        claim: &MicroTaskClaim,
        new_state: MicroTaskJobState,
        reason: Option<String>,
    ) -> Result<(), MtExecutorRunError>;

    async fn escalate_job(
        &self,
        claim: &MicroTaskClaim,
        new_tier: EscalationTier,
        reason: String,
        lora_id: Option<String>,
    ) -> Result<(), MtExecutorRunError>;

    async fn hard_gate_job(
        &self,
        claim: &MicroTaskClaim,
        reason: String,
        decision_request_message_id: Uuid,
    ) -> Result<(), MtExecutorRunError>;

    async fn release_mailbox_lease(&self, lease_id: Uuid) -> Result<(), MtExecutorRunError>;

    /// Keeps the lease of `claim` alive while its work runs, as long as the claim still runs the job.
    async fn extend_mailbox_lease(
        &self,
        claim: &MicroTaskClaim,
        extra_secs: u32,
    ) -> Result<(), MtExecutorRunError>;

    async fn record_exec_error(
        &self,
        job: Option<&MicroTaskJob>,
        executor_identity: &ExecutorIdentity,
        error: &str,
    ) -> Result<(), MtExecutorRunError>;
}

impl MicroTaskExecutor {
    pub async fn run<IO: MtExecutorIo + ?Sized>(
        &self,
        executor_identity: ExecutorIdentity,
        config: MtExecutorRunConfig<'_, IO>,
    ) -> MtExecutorRunOutcome {
        if config.coder.token().executor_identity().session_id != executor_identity.session_id {
            let err = MtExecutorRunError::RoutingDenied(
                "authorized coder token does not match executor session".to_string(),
            );
            let _ = config
                .io
                .record_exec_error(None, &executor_identity, &err.to_string())
                .await;
            return err.into_outcome(None);
        }

        let max_jobs = config.max_jobs.max(1);
        for _ in 0..max_jobs {
            let job = match config.io.claim_next(&executor_identity).await {
                Ok(Some(job)) => job,
                Ok(None) => return MtExecutorRunOutcome::NoWork,
                Err(err) => {
                    let _ = config
                        .io
                        .record_exec_error(None, &executor_identity, &err.to_string())
                        .await;
                    return err.into_outcome(None);
                }
            };

            return self
                .run_claimed_job(executor_identity.clone(), &config, job)
                .await;
        }
        MtExecutorRunOutcome::NoWork
    }

    async fn run_claimed_job<IO: MtExecutorIo + ?Sized>(
        &self,
        executor_identity: ExecutorIdentity,
        config: &MtExecutorRunConfig<'_, IO>,
        mut job: MicroTaskJob,
    ) -> MtExecutorRunOutcome {
        let job_uuid = job.job_id.as_uuid();
        let Some(mut claim) = job
            .claim()
            .filter(|claim| claim.session_id == executor_identity.session_id)
        else {
            let err = MtExecutorRunError::RoutingDenied(
                "the job is not claimed by this executor session".to_string(),
            );
            let _ = config
                .io
                .record_exec_error(Some(&job), &executor_identity, &err.to_string())
                .await;
            return err.into_outcome(Some(job_uuid));
        };
        let lease = match config
            .io
            .acquire_mailbox_lease(&job, &executor_identity, config.lease_duration_secs)
            .await
        {
            Ok(lease) => lease,
            Err(err) => {
                let _ = config
                    .io
                    .update_state(
                        &claim,
                        MicroTaskJobState::Queued,
                        Some(format!("executor deferred before lease: {err}")),
                    )
                    .await;
                let _ = config
                    .io
                    .record_exec_error(Some(&job), &executor_identity, &err.to_string())
                    .await;
                return err.into_outcome(Some(job_uuid));
            }
        };

        claim.lease_id = Some(lease.lease_id);
        if let Err(err) = config.io.mark_running(&claim).await {
            let _ = config.io.release_mailbox_lease(lease.lease_id).await;
            let _ = config
                .io
                .record_exec_error(Some(&job), &executor_identity, &err.to_string())
                .await;
            return err.into_outcome(Some(job_uuid));
        }

        let token = self.canceller.register(job.job_id);
        let mut consecutive_failures = 0u32;

        loop {
            if token.is_cancelled() {
                return self
                    .cancel_job(config.io, &job, &executor_identity, &lease, token.reason())
                    .await;
            }
            if job.iteration_n >= self.budget.max_iterations {
                return self
                    .fail_job(
                        config.io,
                        &job,
                        &executor_identity,
                        &lease,
                        format!("max iterations ({}) reached", self.budget.max_iterations),
                    )
                    .await;
            }

            let checkpoint = match MtLoopControl::record_checkpoint(
                &job,
                MtLoopState::WaitingForVerifier,
                "mt executor iteration boundary".to_string(),
                vec![],
                &self.budget,
                vec![],
                executor_identity.session_id,
            ) {
                Ok(checkpoint) => checkpoint,
                Err(err) => {
                    return self
                        .fail_job(
                            config.io,
                            &job,
                            &executor_identity,
                            &lease,
                            format!("checkpoint build failed: {err}"),
                        )
                        .await;
                }
            };
            if let Err(err) = config.io.persist_checkpoint(&checkpoint).await {
                return self
                    .fail_job(config.io, &job, &executor_identity, &lease, err.to_string())
                    .await;
            }

            let ctx = MtExecutionContext {
                iteration_n: job.iteration_n,
                job_id: job.job_id.as_uuid(),
                wp_id: job.wp_id.clone(),
                mt_id: job.mt_id.clone(),
                session_id: executor_identity.session_id,
                compact_summary_from_checkpoint: Some(checkpoint.compact_summary.clone()),
            };

            // Model work can outlast the lease, and a result returned to a dead lease is refused. So the lease is
            // extended every third of its length while the work runs.
            let heartbeat = std::time::Duration::from_millis(
                (u64::from(config.lease_duration_secs) * 1000 / 3).max(1),
            );
            let extension_secs = config.lease_duration_secs.div_ceil(3).max(1);
            let execution = config.coder.execute(ctx);
            tokio::pin!(execution);
            let executed = loop {
                tokio::select! {
                    executed = &mut execution => break executed,
                    () = tokio::time::sleep(heartbeat) => {
                        if !token.is_cancelled() {
                            if let Err(err) = config.io.extend_mailbox_lease(&claim, extension_secs).await {
                                let _ = config
                                    .io
                                    .record_exec_error(Some(&job), &executor_identity, &err.to_string())
                                    .await;
                            }
                        }
                    }
                }
            };

            let iter_res = match executed {
                Ok(result) => result,
                Err(err) => {
                    return self
                        .fail_job(
                            config.io,
                            &job,
                            &executor_identity,
                            &lease,
                            format!("coder error: {err}"),
                        )
                        .await;
                }
            };

            if token.is_cancelled() {
                return self
                    .cancel_job(config.io, &job, &executor_identity, &lease, token.reason())
                    .await;
            }

            match iter_res.outcome {
                MtIterationOutcome::Success { summary } => {
                    let outcome = MtOutcome {
                        outcome_kind: MtOutcomeKind::Success,
                        completion_signal: Some(CompletionSignal::Success {
                            summary: summary.clone(),
                        }),
                        run_ledger_ref: None,
                        evidence_pointers: iter_res.evidence_pointers.clone(),
                    };
                    if let Err(err) = config
                        .io
                        .persist_outcome(&job, outcome, executor_identity.session_id)
                        .await
                    {
                        return self
                            .fail_job(config.io, &job, &executor_identity, &lease, err.to_string())
                            .await;
                    }
                    if let Err(err) = config
                        .io
                        .post_completion_report(
                            &job,
                            &executor_identity,
                            summary.clone(),
                            iter_res.evidence_pointers,
                        )
                        .await
                    {
                        if matches!(err, MtExecutorRunError::Deferred { .. }) {
                            return self
                                .defer_job(config.io, &job, &executor_identity, &lease, err)
                                .await;
                        }
                        return self
                            .fail_job(config.io, &job, &executor_identity, &lease, err.to_string())
                            .await;
                    }
                    if let Err(err) = config
                        .io
                        .update_state(
                            &claim,
                            MicroTaskJobState::Completed,
                            Some(summary.clone()),
                        )
                        .await
                    {
                        return self
                            .fail_job(config.io, &job, &executor_identity, &lease, err.to_string())
                            .await;
                    }
                    if let Err(err) = config.io.release_mailbox_lease(lease.lease_id).await {
                        let _ = config
                            .io
                            .record_exec_error(Some(&job), &executor_identity, &err.to_string())
                            .await;
                        return err.into_outcome(Some(job_uuid));
                    }
                    return MtExecutorRunOutcome::Completed {
                        job_id: job_uuid,
                        signal: CompletionSignal::Success { summary },
                    };
                }
                MtIterationOutcome::NeedsVerification { reason } => {
                    let outcome = MtOutcome {
                        outcome_kind: MtOutcomeKind::Verification,
                        completion_signal: Some(CompletionSignal::NeedsVerification {
                            reason: reason.clone(),
                        }),
                        run_ledger_ref: None,
                        evidence_pointers: iter_res.evidence_pointers,
                    };
                    if let Err(err) = config
                        .io
                        .persist_outcome(&job, outcome, executor_identity.session_id)
                        .await
                    {
                        return self
                            .fail_job(config.io, &job, &executor_identity, &lease, err.to_string())
                            .await;
                    }
                    let message_id = match config
                        .io
                        .post_verification_needed(&job, &executor_identity, reason.clone())
                        .await
                    {
                        Ok(message_id) => message_id,
                        Err(err) => {
                            if matches!(err, MtExecutorRunError::Deferred { .. }) {
                                return self
                                    .defer_job(config.io, &job, &executor_identity, &lease, err)
                                    .await;
                            }
                            return self
                                .fail_job(
                                    config.io,
                                    &job,
                                    &executor_identity,
                                    &lease,
                                    err.to_string(),
                                )
                                .await;
                        }
                    };
                    if let Err(err) = config
                        .io
                        .update_state(
                            &claim,
                            MicroTaskJobState::AwaitingVerification,
                            Some(reason),
                        )
                        .await
                    {
                        return self
                            .fail_job(config.io, &job, &executor_identity, &lease, err.to_string())
                            .await;
                    }
                    let _ = config.io.release_mailbox_lease(lease.lease_id).await;
                    return MtExecutorRunOutcome::AwaitingVerification {
                        job_id: job_uuid,
                        message_id,
                    };
                }
                MtIterationOutcome::Failure { reason } => {
                    consecutive_failures += 1;
                    let outcome = MtOutcome {
                        outcome_kind: MtOutcomeKind::Failure,
                        completion_signal: Some(CompletionSignal::Failure {
                            reason: reason.clone(),
                        }),
                        run_ledger_ref: None,
                        evidence_pointers: iter_res.evidence_pointers,
                    };
                    if let Err(err) = config
                        .io
                        .persist_outcome(&job, outcome, executor_identity.session_id)
                        .await
                    {
                        return self
                            .fail_job(config.io, &job, &executor_identity, &lease, err.to_string())
                            .await;
                    }

                    let decision = self.escalation_router.route_with_budget(
                        &job,
                        consecutive_failures,
                        &self.budget,
                    );
                    match decision {
                        crate::mt_executor::outcome::EscalationDecision::Retry { .. } => {
                            job.iteration_n += 1;
                            continue;
                        }
                        crate::mt_executor::outcome::EscalationDecision::EscalateTo {
                            next_tier,
                            lora_id,
                        } => {
                            let from_tier = job.escalation_tier;
                            if let Err(err) = config
                                .io
                                .post_escalation(
                                    &job,
                                    &executor_identity,
                                    from_tier,
                                    next_tier,
                                    reason.clone(),
                                )
                                .await
                            {
                                if matches!(err, MtExecutorRunError::Deferred { .. }) {
                                    return self
                                        .defer_job(config.io, &job, &executor_identity, &lease, err)
                                        .await;
                                }
                                return self
                                    .fail_job(
                                        config.io,
                                        &job,
                                        &executor_identity,
                                        &lease,
                                        err.to_string(),
                                    )
                                    .await;
                            }
                            if let Err(err) = config
                                .io
                                .escalate_job(
                                    &claim,
                                    next_tier,
                                    reason.clone(),
                                    lora_id.clone(),
                                )
                                .await
                            {
                                return self
                                    .fail_job(
                                        config.io,
                                        &job,
                                        &executor_identity,
                                        &lease,
                                        err.to_string(),
                                    )
                                    .await;
                            }
                            let _ = config.io.release_mailbox_lease(lease.lease_id).await;
                            return MtExecutorRunOutcome::Escalated {
                                job_id: job_uuid,
                                new_tier: next_tier,
                            };
                        }
                        crate::mt_executor::outcome::EscalationDecision::HardGate { reason } => {
                            let message_id = match config
                                .io
                                .post_hardgate_decision(&job, &executor_identity, reason.clone())
                                .await
                            {
                                Ok(message_id) => message_id,
                                Err(err) => {
                                    if matches!(err, MtExecutorRunError::Deferred { .. }) {
                                        return self
                                            .defer_job(
                                                config.io,
                                                &job,
                                                &executor_identity,
                                                &lease,
                                                err,
                                            )
                                            .await;
                                    }
                                    return self
                                        .fail_job(
                                            config.io,
                                            &job,
                                            &executor_identity,
                                            &lease,
                                            err.to_string(),
                                        )
                                        .await;
                                }
                            };
                            if let Err(err) = config
                                .io
                                .hard_gate_job(&claim, reason.clone(), message_id)
                                .await
                            {
                                return self
                                    .fail_job(
                                        config.io,
                                        &job,
                                        &executor_identity,
                                        &lease,
                                        err.to_string(),
                                    )
                                    .await;
                            }
                            let _ = config.io.release_mailbox_lease(lease.lease_id).await;
                            return MtExecutorRunOutcome::HardGated {
                                job_id: job_uuid,
                                reason,
                            };
                        }
                        crate::mt_executor::outcome::EscalationDecision::Abandon { reason } => {
                            return self
                                .fail_job(config.io, &job, &executor_identity, &lease, reason)
                                .await;
                        }
                    }
                }
            }
        }
    }

    async fn cancel_job<IO: MtExecutorIo + ?Sized>(
        &self,
        io: &IO,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        lease: &RoleMailboxClaimLeaseV1,
        reason: Option<MtCancellationReason>,
    ) -> MtExecutorRunOutcome {
        let reason = reason.unwrap_or(MtCancellationReason::SessionShutdown);
        let outcome = MtOutcome {
            outcome_kind: MtOutcomeKind::Cancellation,
            completion_signal: None,
            run_ledger_ref: None,
            evidence_pointers: vec![],
        };
        let _ = io
            .persist_outcome(job, outcome, executor_identity.session_id)
            .await;
        let _ = io
            .update_state(
                &held_claim(job, executor_identity, lease),
                MicroTaskJobState::Cancelled,
                Some(format!("cancelled: {reason:?}")),
            )
            .await;
        let _ = io.release_mailbox_lease(lease.lease_id).await;
        MtExecutorRunOutcome::Cancelled {
            job_id: job.job_id.as_uuid(),
            reason,
        }
    }

    async fn defer_job<IO: MtExecutorIo + ?Sized>(
        &self,
        io: &IO,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        lease: &RoleMailboxClaimLeaseV1,
        err: MtExecutorRunError,
    ) -> MtExecutorRunOutcome {
        let _ = io
            .update_state(
                &held_claim(job, executor_identity, lease),
                MicroTaskJobState::Queued,
                Some(format!("MT-189 soft defer: {err}")),
            )
            .await;
        let _ = io
            .record_exec_error(Some(job), executor_identity, &err.to_string())
            .await;
        let _ = io.release_mailbox_lease(lease.lease_id).await;
        err.into_outcome(Some(job.job_id.as_uuid()))
    }

    async fn fail_job<IO: MtExecutorIo + ?Sized>(
        &self,
        io: &IO,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        lease: &RoleMailboxClaimLeaseV1,
        reason: String,
    ) -> MtExecutorRunOutcome {
        let outcome = MtOutcome {
            outcome_kind: MtOutcomeKind::Failure,
            completion_signal: Some(CompletionSignal::Failure {
                reason: reason.clone(),
            }),
            run_ledger_ref: None,
            evidence_pointers: vec![],
        };
        // A worker that lost its claim, or whose task was stopped, has not failed the task.
        let written = match io
            .persist_outcome(job, outcome, executor_identity.session_id)
            .await
        {
            Err(refused @ MtExecutorRunError::Refused(_)) => Err(refused),
            _ => {
                io.update_state(
                    &held_claim(job, executor_identity, lease),
                    MicroTaskJobState::Failed,
                    Some(reason.clone()),
                )
                .await
            }
        };
        if let Err(refused @ MtExecutorRunError::Refused(_)) = written {
            let _ = io.release_mailbox_lease(lease.lease_id).await;
            return refused.into_outcome(Some(job.job_id.as_uuid()));
        }
        let _ = io
            .record_exec_error(Some(job), executor_identity, &reason)
            .await;
        let _ = io.release_mailbox_lease(lease.lease_id).await;
        MtExecutorRunOutcome::Failed {
            job_id: Some(job.job_id.as_uuid()),
            reason,
        }
    }
}

/// The claim that the executor holds on `job`, with its mailbox lease.
fn held_claim(
    job: &MicroTaskJob,
    executor_identity: &ExecutorIdentity,
    lease: &RoleMailboxClaimLeaseV1,
) -> MicroTaskClaim {
    MicroTaskClaim {
        job_id: job.job_id,
        session_id: executor_identity.session_id,
        generation: job.claim_generation,
        lease_id: Some(lease.lease_id),
    }
}

/// A business event of the queue in the Flight Recorder: its type, id and name.
type MtEvent = (FlightRecorderEventType, &'static str, &'static str);

const MT_STARTED: MtEvent = (
    FlightRecorderEventType::MicroTaskIterationStarted,
    "FR-EVT-MT-002",
    "micro_task_iteration_started",
);
const MT_COMPLETE: MtEvent = (
    FlightRecorderEventType::MicroTaskComplete,
    "FR-EVT-MT-004",
    "micro_task_complete",
);
const MT_HARD_GATE: MtEvent = (
    FlightRecorderEventType::MicroTaskHardGate,
    "FR-EVT-MT-006",
    "micro_task_hard_gate",
);
const MT_FAILED: MtEvent = (
    FlightRecorderEventType::MicroTaskLoopFailed,
    "FR-EVT-MT-010",
    "micro_task_loop_failed",
);
const MT_CANCELLED: MtEvent = (
    FlightRecorderEventType::MicroTaskLoopCancelled,
    "FR-EVT-MT-011",
    "micro_task_loop_cancelled",
);
const MT_BLOCKED: MtEvent = (
    FlightRecorderEventType::MicroTaskBlocked,
    "FR-EVT-MT-017",
    "micro_task_blocked",
);

/// The payload that the recorder accepts for `kind`. The executor's session stands for the run.
fn mt_event(
    kind: MtEvent,
    session_id: Uuid,
    job_id: &str,
    payload: serde_json::Value,
) -> FlightRecorderEvent {
    let (event_type, id, name) = kind;
    let body = json!({
        "event_type": id,
        "event_name": name,
        "timestamp": Utc::now().to_rfc3339(),
        "trace_id": session_id.to_string(),
        "job_id": job_id,
        "workflow_run_id": session_id.to_string(),
        "payload": payload,
    });
    FlightRecorderEvent::new(event_type, FlightRecorderActor::Agent, session_id, body)
        .with_job_id(job_id.to_string())
}

/// A queue error that means "this claim may no longer write" is told apart from a fault.
fn queue_error(err: QueueError) -> MtExecutorRunError {
    match err {
        QueueError::StaleClaim
        | QueueError::IllegalTransition { .. }
        | QueueError::HardGated
        | QueueError::LeaseNotLive
        | QueueError::AccessEnded => MtExecutorRunError::Refused(err.to_string()),
        other => MtExecutorRunError::Queue(other.to_string()),
    }
}

fn outcome_error(err: MtOutcomeError) -> MtExecutorRunError {
    match err {
        MtOutcomeError::StaleClaim { .. }
        | MtOutcomeError::ForgedSession { .. }
        | MtOutcomeError::NotRunning { .. }
        | MtOutcomeError::LeaseNotLive { .. }
        | MtOutcomeError::AccessEnded => MtExecutorRunError::Refused(err.to_string()),
        other => MtExecutorRunError::Outcome(other.to_string()),
    }
}

pub struct SurrealMtExecutorIo<'a> {
    queue: &'a MicroTaskQueue,
    scheduler: &'a FairScheduler,
    mailbox_repo: &'a RoleMailboxRepository,
    checkpoint_repo: &'a MtLoopCheckpointRepo,
    backpressure: &'a BackpressureGuard,
    flight_recorder: Option<&'a dyn FlightRecorder>,
}

impl<'a> SurrealMtExecutorIo<'a> {
    pub fn new(
        queue: &'a MicroTaskQueue,
        scheduler: &'a FairScheduler,
        mailbox_repo: &'a RoleMailboxRepository,
        checkpoint_repo: &'a MtLoopCheckpointRepo,
        backpressure: &'a BackpressureGuard,
    ) -> Self {
        Self {
            queue,
            scheduler,
            mailbox_repo,
            checkpoint_repo,
            backpressure,
            flight_recorder: None,
        }
    }

    pub fn with_flight_recorder(mut self, recorder: &'a dyn FlightRecorder) -> Self {
        self.flight_recorder = Some(recorder);
        self
    }

    pub fn storage(&self) -> &SurrealStorage {
        self.queue.storage()
    }

    async fn append_checked_message(
        &self,
        thread_id: Uuid,
        message_type: MessageType,
        from_role: RoleId,
        to_roles: Vec<RoleId>,
        body: MessageFamily,
    ) -> Result<Uuid, MtExecutorRunError> {
        let _ = body
            .encode_bounded()
            .map_err(|err| MtExecutorRunError::Mailbox(err.to_string()))?;
        for role in &to_roles {
            self.check_outgoing(role).await?;
        }
        let message = self
            .mailbox_repo
            .append_message(
                RoleMailboxThreadId(thread_id),
                message_type,
                from_role,
                to_roles,
                serde_json::to_value(body).map_err(|err| {
                    MtExecutorRunError::Mailbox(format!("encode message family: {err}"))
                })?,
            )
            .await
            .map_err(|err| MtExecutorRunError::Mailbox(err.to_string()))?;
        Ok(message.message_id.as_uuid())
    }

    async fn check_outgoing(&self, role: &RoleId) -> Result<(), MtExecutorRunError> {
        let (decision, receipt) = self
            .backpressure
            .check_via_repo(self.mailbox_repo, role)
            .await
            .map_err(|err| MtExecutorRunError::Mailbox(err.to_string()))?;
        match decision {
            BackpressureDecision::Allow => Ok(()),
            BackpressureDecision::Deny {
                reason,
                retry_after_secs,
                observed_pending,
            } => Err(MtExecutorRunError::Deferred {
                reason: format!(
                    "backpressure deferred for role {role}: {reason:?}; pending={observed_pending}"
                ),
                retry_after_secs,
                backpressure_receipt_id: receipt.map(|r| r.receipt_id),
            }),
        }
    }
}

impl SurrealMtExecutorIo<'_> {
    /// One event for an accepted change of state, or for a write that the store refused to this claim. A recorder
    /// that does not take it changes nothing in the queue.
    async fn record_transition(
        &self,
        claim: &MicroTaskClaim,
        change: Result<Option<MtEvent>, &QueueError>,
    ) {
        let Some(recorder) = self.flight_recorder else {
            return;
        };
        let (kind, reason) = match change {
            Ok(Some(kind)) => {
                let reason = kind.2.to_string();
                (kind, reason)
            }
            Ok(None) => return,
            Err(
                err @ (QueueError::StaleClaim
                | QueueError::IllegalTransition { .. }
                | QueueError::HardGated
                | QueueError::LeaseNotLive
                | QueueError::AccessEnded),
            ) => (MT_BLOCKED, format!("write refused: {err}")),
            Err(_) => return,
        };
        // A claim whose access ended may no longer read the job: the event then names the job and nothing else of it.
        let job = self.queue.get_job(claim.job_id).await.ok().flatten();
        let job = job.as_ref();
        let event = mt_event(
            kind,
            claim.session_id,
            &claim.job_id.to_string(),
            json!({
                "wp_id": job.map_or("none", |job| job.wp_id.as_str()),
                "mt_id": job.map_or("none", |job| job.mt_id.as_str()),
                "iteration": job.map(|job| job.iteration_n),
                "claim_generation": claim.generation,
                "reason": reason,
            }),
        );
        if let Err(error) = recorder.record_event(event).await {
            tracing::warn!(target: "handshake_core::mt_executor", %error, "a queue event was not recorded");
        }
    }
}

#[async_trait]
impl MtExecutorIo for SurrealMtExecutorIo<'_> {
    async fn claim_next(
        &self,
        executor_identity: &ExecutorIdentity,
    ) -> Result<Option<MicroTaskJob>, MtExecutorRunError> {
        let Some(job_id) = self
            .scheduler
            .claim_next_priority(self.queue, executor_identity.session_id)
            .await
            .map_err(|err| match err {
                SchedulerError::Queue(err) => queue_error(err),
                other => MtExecutorRunError::Queue(other.to_string()),
            })?
        else {
            return Ok(None);
        };
        self.queue
            .get_job(job_id)
            .await
            .map_err(queue_error)?
            .ok_or_else(|| MtExecutorRunError::Queue(format!("claimed job {job_id} not found")))
            .map(Some)
    }

    async fn mark_running(&self, claim: &MicroTaskClaim) -> Result<(), MtExecutorRunError> {
        self.update_state(
            claim,
            MicroTaskJobState::Running,
            Some("MT-189 executor started job".to_string()),
        )
        .await
    }

    async fn acquire_mailbox_lease(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        lease_duration_secs: u32,
    ) -> Result<RoleMailboxClaimLeaseV1, MtExecutorRunError> {
        let thread_uuid = job
            .mailbox_thread_id
            .ok_or_else(|| MtExecutorRunError::MissingMailboxThread(job.job_id.as_uuid()))?;
        let thread_id = RoleMailboxThreadId(thread_uuid);
        let thread = self
            .mailbox_repo
            .get_thread(thread_id)
            .await
            .map_err(|err| MtExecutorRunError::Mailbox(err.to_string()))?
            .ok_or_else(|| {
                MtExecutorRunError::Mailbox(format!("thread {thread_uuid} not found"))
            })?;
        let active = self
            .mailbox_repo
            .get_active_lease_for_thread(thread_id)
            .await
            .map_err(|err| MtExecutorRunError::Mailbox(err.to_string()))?;
        let decision =
            MailboxExecutorRouter::decide(&thread, active.as_ref(), executor_identity, Utc::now());
        let request = LeaseRequest {
            executor_kind: executor_identity.executor_kind,
            role_id: executor_identity.role_id.clone(),
            session_id: executor_identity.session_id,
            lease_duration_secs,
        };
        match decision {
            RouteDecision::MayClaim { .. } => self
                .mailbox_repo
                .acquire_lease(thread_id, request)
                .await
                .map_err(|err| MtExecutorRunError::Lease(err.to_string())),
            RouteDecision::MayRespondInExistingLease { .. } => match active {
                Some(lease) => Ok(lease),
                None => self
                    .mailbox_repo
                    .acquire_lease(thread_id, request)
                    .await
                    .map_err(|err| MtExecutorRunError::Lease(err.to_string())),
            },
            RouteDecision::MayTakeover {
                predecessor_lease_id,
                ..
            } => self
                .mailbox_repo
                .takeover_lease(
                    thread_id,
                    request,
                    predecessor_lease_id,
                    "MT-189 executor router-approved takeover".to_string(),
                )
                .await
                .map_err(|err| MtExecutorRunError::Lease(err.to_string())),
            RouteDecision::MustWait { reason } => Err(MtExecutorRunError::Deferred {
                reason: format!("mailbox route must wait: {reason:?}"),
                retry_after_secs: 5,
                backpressure_receipt_id: None,
            }),
            RouteDecision::Denied { reason, detail } => Err(MtExecutorRunError::RoutingDenied(
                format!("{reason:?}: {detail}"),
            )),
        }
    }

    async fn persist_checkpoint(
        &self,
        checkpoint: &MtLoopCheckpoint,
    ) -> Result<(), MtExecutorRunError> {
        self.checkpoint_repo
            .persist(checkpoint)
            .await
            .map_err(|err| {
                let err = err.to_string();
                if err.contains("mt-loop-checkpoint-stale-claim") {
                    MtExecutorRunError::Refused(err)
                } else {
                    MtExecutorRunError::Checkpoint(err)
                }
            })
    }

    async fn persist_outcome(
        &self,
        job: &MicroTaskJob,
        outcome: MtOutcome,
        session_id: Uuid,
    ) -> Result<(), MtExecutorRunError> {
        MtOutcomeRecorder::persist(self.queue, job, outcome, session_id)
            .await
            .map(|_| ())
            .map_err(outcome_error)
    }

    async fn post_completion_report(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        summary: String,
        evidence_pointers: Vec<String>,
    ) -> Result<Uuid, MtExecutorRunError> {
        let thread_id = job
            .mailbox_thread_id
            .ok_or_else(|| MtExecutorRunError::MissingMailboxThread(job.job_id.as_uuid()))?;
        let body = MessageFamily::MicroTaskCompletionReport(MicroTaskCompletionReportBody {
            mt_ref: mt_ref(job),
            micro_task_executor_contract_ref: contract_ref(job),
            outcome_summary: summary,
            artifacts: artifacts_from_evidence(&job.mt_id, evidence_pointers),
            completion_state: CompletionState::Completed,
        });
        self.append_checked_message(
            thread_id,
            MessageType::MicroTaskCompletionReport,
            executor_identity.role_id.clone(),
            vec![RoleId::Orchestrator],
            body,
        )
        .await
    }

    async fn post_verification_needed(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        reason: String,
    ) -> Result<Uuid, MtExecutorRunError> {
        let thread_id = job
            .mailbox_thread_id
            .ok_or_else(|| MtExecutorRunError::MissingMailboxThread(job.job_id.as_uuid()))?;
        let body = MessageFamily::MicroTaskVerificationNeeded(MicroTaskVerificationNeededBody {
            mt_ref: mt_ref(job),
            micro_task_executor_contract_ref: contract_ref(job),
            reason,
            verifier_target_role: RoleId::Validator,
        });
        self.append_checked_message(
            thread_id,
            MessageType::MicroTaskVerificationNeeded,
            executor_identity.role_id.clone(),
            vec![RoleId::Validator],
            body,
        )
        .await
    }

    async fn post_escalation(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        from_tier: EscalationTier,
        to_tier: EscalationTier,
        reason: String,
    ) -> Result<Uuid, MtExecutorRunError> {
        let thread_id = job
            .mailbox_thread_id
            .ok_or_else(|| MtExecutorRunError::MissingMailboxThread(job.job_id.as_uuid()))?;
        let body = MessageFamily::MicroTaskEscalation(MicroTaskEscalationBody {
            mt_ref: mt_ref(job),
            micro_task_executor_contract_ref: contract_ref(job),
            escalation_target: to_mailbox_tier(to_tier),
            reason,
            prior_attempts: vec![PriorAttemptRef {
                attempt_id: Uuid::now_v7(),
                tier: to_mailbox_tier(from_tier),
                outcome_summary: format!("failed at {}", from_tier.as_str()),
            }],
        });
        self.append_checked_message(
            thread_id,
            MessageType::MicroTaskEscalation,
            executor_identity.role_id.clone(),
            vec![RoleId::Orchestrator],
            body,
        )
        .await
    }

    async fn post_hardgate_decision(
        &self,
        job: &MicroTaskJob,
        executor_identity: &ExecutorIdentity,
        reason: String,
    ) -> Result<Uuid, MtExecutorRunError> {
        let thread_id = job
            .mailbox_thread_id
            .ok_or_else(|| MtExecutorRunError::MissingMailboxThread(job.job_id.as_uuid()))?;
        let body = MessageFamily::DecisionRequest(DecisionRequestBody {
            question: format!(
                "HardGate requested for {} {} after escalation exhaustion: {}",
                job.wp_id, job.mt_id, reason
            ),
            options: vec![
                DecisionOption {
                    option_id: "approve_hardgate".to_string(),
                    label: "Approve HardGate".to_string(),
                    detail: Some("Commit the MT to HardGated.".to_string()),
                },
                DecisionOption {
                    option_id: "retry_same_tier".to_string(),
                    label: "Retry Same Tier".to_string(),
                    detail: Some("Return the MT to the current tier.".to_string()),
                },
                DecisionOption {
                    option_id: "abandon_failed".to_string(),
                    label: "Mark Failed".to_string(),
                    detail: Some("Stop the MT and preserve the outcome trail.".to_string()),
                },
            ],
            decision_authority_role: RoleId::Operator,
            deadline_utc: None,
        });
        self.append_checked_message(
            thread_id,
            MessageType::DecisionRequest,
            executor_identity.role_id.clone(),
            vec![RoleId::Operator],
            body,
        )
        .await
    }

    async fn update_state(
        &self,
        claim: &MicroTaskClaim,
        new_state: MicroTaskJobState,
        reason: Option<String>,
    ) -> Result<(), MtExecutorRunError> {
        let accepted = match new_state {
            MicroTaskJobState::Running => Some(MT_STARTED),
            MicroTaskJobState::Completed => Some(MT_COMPLETE),
            MicroTaskJobState::Failed => Some(MT_FAILED),
            MicroTaskJobState::Cancelled => Some(MT_CANCELLED),
            _ => None,
        };
        let result = self.queue.update_state(claim, new_state, reason).await;
        match &result {
            Ok(Transition::Applied) => self.record_transition(claim, Ok(accepted)).await,
            Ok(Transition::AlreadyApplied) => {}
            Err(err) => self.record_transition(claim, Err(err)).await,
        }
        result.map(|_| ()).map_err(queue_error)
    }

    async fn escalate_job(
        &self,
        claim: &MicroTaskClaim,
        new_tier: EscalationTier,
        reason: String,
        lora_id: Option<String>,
    ) -> Result<(), MtExecutorRunError> {
        let result = self
            .queue
            .escalate_with_lora(claim, new_tier, reason, lora_id)
            .await;
        if let Err(err) = &result {
            self.record_transition(claim, Err(err)).await;
        }
        result.map(|_| ()).map_err(queue_error)
    }

    async fn hard_gate_job(
        &self,
        claim: &MicroTaskClaim,
        reason: String,
        decision_request_message_id: Uuid,
    ) -> Result<(), MtExecutorRunError> {
        let result = self
            .queue
            .hard_gate_after_mailbox_post(claim, reason, decision_request_message_id)
            .await;
        match &result {
            Ok(_) => self.record_transition(claim, Ok(Some(MT_HARD_GATE))).await,
            Err(err) => self.record_transition(claim, Err(err)).await,
        }
        result.map(|_| ()).map_err(queue_error)
    }

    async fn release_mailbox_lease(&self, lease_id: Uuid) -> Result<(), MtExecutorRunError> {
        self.mailbox_repo
            .release_lease(lease_id)
            .await
            .map_err(|err| MtExecutorRunError::Lease(err.to_string()))
    }

    async fn extend_mailbox_lease(
        &self,
        claim: &MicroTaskClaim,
        extra_secs: u32,
    ) -> Result<(), MtExecutorRunError> {
        let Some(lease_id) = claim.lease_id else {
            return Ok(());
        };
        // A job that was stopped or taken over gets no more time.
        let still_runs = self
            .queue
            .get_job(claim.job_id)
            .await
            .map_err(queue_error)?
            .is_some_and(|job| {
                job.state == MicroTaskJobState::Running
                    && job.claimed_by_session == Some(claim.session_id)
                    && job.claim_generation == claim.generation
            });
        if still_runs {
            self.mailbox_repo
                .extend_lease(lease_id, extra_secs)
                .await
                .map_err(|err| MtExecutorRunError::Lease(err.to_string()))?;
        }
        Ok(())
    }

    async fn record_exec_error(
        &self,
        job: Option<&MicroTaskJob>,
        executor_identity: &ExecutorIdentity,
        error: &str,
    ) -> Result<(), MtExecutorRunError> {
        let Some(recorder) = self.flight_recorder else {
            return Ok(());
        };
        let job_id = job.map_or_else(|| "none".to_string(), |job| job.job_id.to_string());
        let mut event = mt_event(
            MT_FAILED,
            executor_identity.session_id,
            &job_id,
            json!({
                "event_id": FrEventId::MtExecError.as_str(),
                "wp_id": job.map_or("none", |job| job.wp_id.as_str()),
                "mt_id": job.map(|job| job.mt_id.clone()).unwrap_or_default(),
                "error": error,
            }),
        );
        event = event.with_actor_id(executor_identity.role_id.to_string());
        recorder
            .record_event(event)
            .await
            .map_err(|err| MtExecutorRunError::FlightRecorder(err.to_string()))
    }
}

fn mt_ref(job: &MicroTaskJob) -> MicroTaskRef {
    MicroTaskRef {
        wp_id: job.wp_id.clone(),
        mt_id: job.mt_id.clone(),
        iteration_n: job.iteration_n,
    }
}

fn contract_ref(job: &MicroTaskJob) -> MicroTaskExecutorContractRef {
    MicroTaskExecutorContractRef {
        job_id: job.job_id.as_uuid(),
        mt_id: job.mt_id.clone(),
        wp_id: job.wp_id.clone(),
    }
}

fn artifacts_from_evidence(mt_id: &str, evidence_pointers: Vec<String>) -> Vec<ArtifactPointer> {
    evidence_pointers
        .into_iter()
        .enumerate()
        .map(|(idx, uri)| ArtifactPointer {
            artifact_id: format!("{mt_id}-artifact-{idx}"),
            uri,
            content_hash: None,
        })
        .collect()
}

fn to_mailbox_tier(tier: EscalationTier) -> FamilyEscalationTier {
    match tier {
        EscalationTier::T7B => FamilyEscalationTier::T7B,
        EscalationTier::T7BAlt => FamilyEscalationTier::T7BAlt,
        EscalationTier::T13B => FamilyEscalationTier::T13B,
        EscalationTier::T13BAlt => FamilyEscalationTier::T13BAlt,
        EscalationTier::T32B => FamilyEscalationTier::T32B,
        EscalationTier::HardGate => FamilyEscalationTier::HardGate,
    }
}
