//! MT-193 process-ledger-facing restart-resume exports.
//!
//! The orchestration implementation lives in `session_checkpoint::restart`
//! because replay, checkpoint state, and restart reporting share that type
//! boundary. This module gives process-ledger callers the contract-owned
//! import path requested by MT-193 without duplicating orchestration logic.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
#[cfg(feature = "test-utils")]
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use surrealdb::types::SurrealValue;
use thiserror::Error;
use uuid::Uuid;

use crate::{
    flight_recorder::fr_event_registry::FrEventId,
    process_ledger::{
        reclaim::ran_inside_its_runtime, LedgerEvent, ProcessLedgerStore, ReclaimProcessStore,
        ReclaimResourceScope, ReclaimableProcess, SurrealProcessLedgerStore,
        EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID, EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL,
    },
    role_mailbox::RoleId,
    role_mailbox_v1::{
        ClaimMode, DecisionOption, DecisionRequestBody, ExecutorKind, LinkedRecordKind,
        MessageFamily, MessageType, ResponseAuthorityScope, RoleMailboxRepository,
        RoleMailboxThread, RoleMailboxThreadId, TakeoverPolicy, ThreadLifecycleState,
    },
    sandbox::{AdapterId, ProcessHandle, SandboxAdapterRegistry},
    session_checkpoint::{
        ApplyOutcome, CheckpointStateKind, EventLedgerRow, IdempotencyKey, IdempotencyLedger,
        IdempotencyLedgerError, ReplayError, SessionCheckpoint, SessionCheckpointId,
        SideEffectKind,
    },
    storage::surreal::{SurrealStorage, SurrealStorageError},
};

pub use crate::session_checkpoint::{
    OperatorDecisionRequest, OrphanReclaimInfo, RestartResumeOrchestrator, ResumableSession,
    ResumeError, ResumeReport, ResumedSessionInfo,
};

pub const RESTART_RESUME_BOOT_TIMEOUT_DEFAULT: Duration = Duration::from_secs(30);
const RESTART_RESUME_REPORT_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum BoundedRestartResumeOutcome {
    Completed(ResumeReport),
    TimedOut {
        timeout: Duration,
        report: ResumeReport,
        evidence_persisted: bool,
    },
}

impl BoundedRestartResumeOutcome {
    pub fn report(&self) -> &ResumeReport {
        match self {
            Self::Completed(report) | Self::TimedOut { report, .. } => report,
        }
    }

    pub fn timed_out(&self) -> bool {
        matches!(self, Self::TimedOut { .. })
    }
}

const RESUMABLE_STATES: &[&str] = &[
    "CLAIMED",
    "RUNNING",
    "AWAITING_VERIFICATION",
    "PAUSED",
    "CANCELLATION_REQUESTED",
];

fn resumable_states() -> Vec<String> {
    RESUMABLE_STATES
        .iter()
        .map(|state| (*state).to_owned())
        .collect()
}

#[derive(Debug, Error)]
pub enum RestartResumeRuntimeError {
    #[error("restart-resume store error: {0}")]
    Store(String),
    #[error("restart-resume storage error: {0}")]
    Storage(#[from] SurrealStorageError),
    #[error("restart-resume serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("restart-resume mailbox error: {0}")]
    Mailbox(#[from] crate::role_mailbox_v1::MailboxError),
    #[error("restart-resume idempotency error: {0}")]
    Idempotency(#[from] IdempotencyLedgerError),
    #[error("restart-resume side effect {table} failed: {error}")]
    SideEffectFailed { table: String, error: String },
    #[error("restart-resume invalid state kind: {0}")]
    InvalidStateKind(String),
    #[error("restart-resume invalid session_run_id {session_run_id}: {reason}")]
    InvalidSessionRunId {
        session_run_id: String,
        reason: String,
    },
}

#[async_trait]
pub trait StartupProcessCleanup: Send + Sync + 'static {
    async fn cleanup(&self, process: &ReclaimableProcess) -> Result<(), String>;
}

/// Production startup bridge from durable process-ledger identity to a
/// restart-aware cleanup contract. Synthetic in-process model rows are already
/// gone with the prior backend boot. Sandboxed rows use the adapter's durable
/// external identity/containment path; ordinary live-handle `kill` is never
/// called, and a PID-only kill that could hit a reused PID is never substituted.
pub struct RegistryStartupProcessCleanup {
    registry: Arc<SandboxAdapterRegistry>,
}

impl RegistryStartupProcessCleanup {
    pub fn new(registry: Arc<SandboxAdapterRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl StartupProcessCleanup for RegistryStartupProcessCleanup {
    async fn cleanup(&self, process: &ReclaimableProcess) -> Result<(), String> {
        let (adapter_id, sandbox_internal_id) = match (
            process.sandbox_adapter_id.as_deref(),
            process.sandbox_internal_id.as_deref(),
        ) {
            // These two engines are recorded with synthetic PIDs by
            // ProductionModelSessionFactory. Their runtime lives inside the old
            // backend process (or is a remote cloud request), so that prior boot
            // ending is itself the authoritative cleanup event.
            (None, None)
                if matches!(
                    process.engine_kind,
                    crate::process_ledger::ProcessEngineKind::LlamaCpp
                        | crate::process_ledger::ProcessEngineKind::Candle
                ) =>
            {
                return Ok(())
            }
            (Some(adapter_id), Some(sandbox_internal_id)) => {
                (adapter_id.to_owned(), sandbox_internal_id.to_owned())
            }
            (None, None) => {
                return Err(format!(
                    "process {} ({}) has no restart-safe external identity",
                    process.process_uuid,
                    process.engine_kind.as_str()
                ))
            }
            _ => {
                return Err(format!(
                    "process {} has partial durable sandbox identity; refusing unsafe cleanup",
                    process.process_uuid
                ))
            }
        };
        let adapter_id = AdapterId::new(adapter_id);
        let adapter = self.registry.get_after_check(&adapter_id).await.ok_or_else(|| {
            format!(
                "sandbox adapter {adapter_id} for process {} is unavailable during startup recovery",
                process.process_uuid
            )
        })?;
        let handle = ProcessHandle {
            id: process.process_uuid,
            adapter_id,
            pid: process.os_pid,
            sandbox_internal_id,
            spawned_at_utc: process.started_at,
        };
        adapter
            .cleanup_after_restart(&handle)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

#[async_trait]
pub trait RestartOrphanReclaimer: Send + Sync + 'static {
    async fn reclaim_session(&self, session_run_id: &str)
        -> Result<u32, RestartResumeRuntimeError>;
}

#[async_trait]
pub trait RestartReclaimStore: Send + Sync + 'static {
    async fn claim_active(
        &self,
        session_run_id: &str,
    ) -> Result<Vec<ReclaimableProcess>, crate::process_ledger::ProcessLedgerError>;
    async fn mark_cleanup_completed(
        &self,
        process: &ReclaimableProcess,
    ) -> Result<(), crate::process_ledger::ProcessLedgerError>;
    async fn write_reclaim_stop(
        &self,
        process: &ReclaimableProcess,
    ) -> Result<(), crate::process_ledger::ProcessLedgerError>;
    async fn abandon(
        &self,
        processes: &[ReclaimableProcess],
    ) -> Result<(), crate::process_ledger::ProcessLedgerError>;
}

#[async_trait]
impl RestartReclaimStore for SurrealProcessLedgerStore {
    async fn claim_active(
        &self,
        session_run_id: &str,
    ) -> Result<Vec<ReclaimableProcess>, crate::process_ledger::ProcessLedgerError> {
        self.active_processes_for_session(session_run_id).await
    }

    async fn mark_cleanup_completed(
        &self,
        process: &ReclaimableProcess,
    ) -> Result<(), crate::process_ledger::ProcessLedgerError> {
        self.mark_reclaim_cleanup_completed(process).await
    }

    async fn write_reclaim_stop(
        &self,
        process: &ReclaimableProcess,
    ) -> Result<(), crate::process_ledger::ProcessLedgerError> {
        self.write_batch(vec![LedgerEvent::Stop(process.reclaim_stop(-1))])
            .await
    }

    async fn abandon(
        &self,
        processes: &[ReclaimableProcess],
    ) -> Result<(), crate::process_ledger::ProcessLedgerError> {
        self.abandon_reclaim_claims(processes).await
    }
}

/// Adapter-aware startup reclaim implementation. Restart-safe cleanup is the
/// predecessor of a durable `reclaim_killed` marker and the timestamp-guarded
/// terminal STOP. Once the marker commits, a STOP failure leaves it in place so
/// a later pass finalizes the row without repeating external cleanup.
pub struct SurrealRestartOrphanReclaimer {
    store: Arc<dyn RestartReclaimStore>,
    process_cleanup: Arc<dyn StartupProcessCleanup>,
}

impl SurrealRestartOrphanReclaimer {
    pub fn new<S>(store: Arc<S>, process_cleanup: Arc<dyn StartupProcessCleanup>) -> Self
    where
        S: RestartReclaimStore,
    {
        Self {
            store,
            process_cleanup,
        }
    }

    async fn release_after_failure(
        &self,
        claimed: &[ReclaimableProcess],
        cause: String,
    ) -> RestartResumeRuntimeError {
        let detail = match self.store.abandon(claimed).await {
            Ok(()) => cause,
            Err(release_error) => {
                format!("{cause}; exact reclaim-claim release also failed: {release_error}")
            }
        };
        RestartResumeRuntimeError::SideEffectFailed {
            table: "kernel_process_lifecycle".to_owned(),
            error: detail,
        }
    }
}

#[async_trait]
impl RestartOrphanReclaimer for SurrealRestartOrphanReclaimer {
    async fn reclaim_session(
        &self,
        session_run_id: &str,
    ) -> Result<u32, RestartResumeRuntimeError> {
        let claimed = self
            .store
            .claim_active(session_run_id)
            .await
            .map_err(|error| RestartResumeRuntimeError::SideEffectFailed {
                table: "kernel_process_lifecycle".to_owned(),
                error: error.to_string(),
            })?;
        let mut reclaimed = 0_u32;
        for (index, process) in claimed.iter().enumerate() {
            if !process.reclaim_cleanup_completed {
                if let Err(error) = self.process_cleanup.cleanup(process).await {
                    return Err(self
                        .release_after_failure(
                            &claimed[index..],
                            format!(
                                "restart cleanup failed for process {}: {error}",
                                process.process_uuid
                            ),
                        )
                        .await);
                }
                if let Err(error) = self.store.mark_cleanup_completed(process).await {
                    return Err(self
                        .release_after_failure(
                            &claimed[index..],
                            format!(
                                "durable post-cleanup marker failed for process {}: {error}",
                                process.process_uuid
                            ),
                        )
                        .await);
                }
            }
            if let Err(error) = self.store.write_reclaim_stop(process).await {
                return Err(self
                    .release_after_failure(
                        &claimed[index.saturating_add(1)..],
                        format!(
                            "durable reclaim STOP failed after cleanup marker for process {}: {error}",
                            process.process_uuid
                        ),
                    )
                    .await);
            }
            reclaimed = reclaimed.saturating_add(1);
        }
        Ok(reclaimed)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RestartResumeDbBackoffPolicy {
    pub max_attempts: u32,
    pub delay: Duration,
}

impl RestartResumeDbBackoffPolicy {
    pub fn new(max_attempts: u32, delay: Duration) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            delay,
        }
    }
}

#[derive(Debug)]
pub struct RestartResumeDbBackoffEvidence {
    pub db_unavailable_attempts: u32,
    pub backoff_observed: bool,
    pub backoff_delay_ms: Vec<u64>,
    pub report: ResumeReport,
}

#[cfg(feature = "test-utils")]
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum AbortReportFault {
    Block = 1,
    PersistenceFailure = 2,
    AcknowledgementMismatch = 3,
    /// Performs the real write, acknowledged only after
    /// [`DELAYED_REPORT_ACKNOWLEDGEMENT`].
    DelayedAcknowledgement = 4,
}

/// How long [`AbortReportFault::DelayedAcknowledgement`] holds the report write
/// before performing it: longer than the 1 s report grace.
#[cfg(feature = "test-utils")]
pub const DELAYED_REPORT_ACKNOWLEDGEMENT: Duration = Duration::from_secs(2);

/// Unfinished sessions that the last pass did not finish and that its report does not explain.
/// `ResumeReport` has no field and no error kind that says this truthfully, so startup logs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionsLeftOpen {
    /// Examined, but records that a replay needs have no complete scope: a checkpoint not older than
    /// the usable one, or an event after it. The session is neither resumed nor failed.
    pub(crate) incomplete_records: Vec<IncompleteSessionRecords>,
    /// Same account, principal, access space and workspace, but another sign-in; not touched.
    pub(crate) other_sign_in: Vec<String>,
    /// Rows without a complete scope that name no other account, principal, access space or
    /// workspace. They belong to no provable account, so only their number is kept.
    pub(crate) without_scope: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IncompleteSessionRecords {
    pub(crate) session_run_id: String,
    pub(crate) checkpoints: usize,
    pub(crate) events: usize,
}

#[derive(Clone)]
pub struct SurrealRestartResumeRunner {
    storage: SurrealStorage,
    resource_scope: ReclaimResourceScope,
    left_open: Arc<Mutex<SessionsLeftOpen>>,
    idempotency: Arc<IdempotencyLedger>,
    orphan_reclaimer: Arc<dyn RestartOrphanReclaimer>,
    #[cfg(feature = "test-utils")]
    cancel_before_resume: Arc<AtomicBool>,
    #[cfg(feature = "test-utils")]
    abort_report_fault: Arc<AtomicU8>,
    #[cfg(feature = "test-utils")]
    completed_report_fault: Arc<AtomicU8>,
}

const PERSIST_RESUME_REPORT: &str = r#"
LET $existing = SELECT * FROM ONLY $report_record
WHERE owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND report_id = <uuid>$report.report_id
    AND sessions_examined = $report.sessions_examined
    AND total_replay_events = $report.total_replay_events;
IF $existing = NONE {
    IF record::exists($report_record) {
        THROW 'RESTART_RESUME_REPORT_IDEMPOTENCY_CONFLICT';
    };
    CREATE $report_record CONTENT {
        report_id: <uuid>$report.report_id,
        sessions_examined: $report.sessions_examined,
        sessions_resumed: $report.sessions_resumed,
        sessions_recovery_failed: $report.sessions_recovery_failed,
        total_replay_events: $report.total_replay_events,
        total_duration_ms: $report.total_duration_ms,
        started_at_utc: <datetime>$report.started_at_utc,
        completed_at_utc: <datetime>$report.completed_at_utc,
        orphan_reclaims: $report.orphan_reclaims,
        operator_decision_requests: $report.operator_decision_requests,
        fr_events_emitted: $report.fr_events_emitted,
        schema_version: $report.schema_version,
        owner_account_id: $owner_account_id,
        actor_principal_id: $actor_principal_id,
        authenticated_session_id: $authenticated_session_id,
        access_space_id: $access_space_id,
        workspace_id: $workspace_id
    };
};
-- `FROM $report_record`, not `FROM ONLY`: `ONLY` yields the bare record (or
-- NONE), so `array::len` would receive a record/NONE instead of an array and the
-- acknowledgement could never be read back as an int.
RETURN array::len(SELECT VALUE id FROM $report_record
    WHERE owner_account_id = $owner_account_id
        AND actor_principal_id = $actor_principal_id
        AND authenticated_session_id = $authenticated_session_id
        AND access_space_id = $access_space_id
        AND workspace_id = $workspace_id);
"#;

impl SurrealRestartResumeRunner {
    pub fn new(
        storage: SurrealStorage,
        resource_scope: ReclaimResourceScope,
        orphan_reclaimer: Arc<dyn RestartOrphanReclaimer>,
    ) -> Self {
        Self {
            resource_scope,
            left_open: Arc::default(),
            idempotency: Arc::new(IdempotencyLedger::new(storage.clone())),
            storage,
            orphan_reclaimer,
            #[cfg(feature = "test-utils")]
            cancel_before_resume: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "test-utils")]
            abort_report_fault: Arc::new(AtomicU8::new(0)),
            #[cfg(feature = "test-utils")]
            completed_report_fault: Arc::new(AtomicU8::new(0)),
        }
    }

    pub async fn open(
        storage: SurrealStorage,
        resource_scope: ReclaimResourceScope,
        orphan_reclaimer: Arc<dyn RestartOrphanReclaimer>,
    ) -> Result<Self, RestartResumeRuntimeError> {
        // The caller supplies the actual cleanup owner; opening never substitutes a no-op.
        Ok(Self::new(storage, resource_scope, orphan_reclaimer))
    }

    /// What the last pass left open; after a pass that did not end, what it had found by then.
    pub(crate) fn sessions_left_open(&self) -> SessionsLeftOpen {
        self.left_open_guard().clone()
    }

    fn left_open_guard(&self) -> std::sync::MutexGuard<'_, SessionsLeftOpen> {
        self.left_open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(feature = "test-utils")]
    pub fn arm_abort_report_fault_for_test(&self, fault: AbortReportFault) {
        self.abort_report_fault
            .store(fault as u8, Ordering::Release);
    }

    /// Arms the same report-write faults for the bounded pass's COMPLETED report
    /// write instead of the incomplete report write.
    #[cfg(feature = "test-utils")]
    pub fn arm_completed_report_fault_for_test(&self, fault: AbortReportFault) {
        self.completed_report_fault
            .store(fault as u8, Ordering::Release);
    }

    #[cfg(feature = "test-utils")]
    pub fn arm_operator_cancel_before_resume(&self) {
        self.cancel_before_resume.store(true, Ordering::Release);
    }

    #[cfg(feature = "test-utils")]
    pub async fn consume_event_sequence_for_test(&self) -> Result<i64, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct EmptyBindings {}

        self.storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_first::<i64, _>(
                            "RETURN sequence::nextval('kernel_event_sequence');",
                            EmptyBindings {},
                        )
                        .await
                })
            })
            .await?
            .ok_or_else(|| RestartResumeRuntimeError::SideEffectFailed {
                table: "kernel_event_ledger".to_owned(),
                error: "test event-sequence reservation returned no value".to_owned(),
            })
    }

    pub async fn run(&self) -> Result<ResumeReport, RestartResumeRuntimeError> {
        self.run_with_preface_events(&[]).await
    }

    /// Runs one pass under `timeout`. The bound cancels only the pass body, which
    /// never writes the COMPLETED report: a report write already handed to the
    /// embedded engine can still commit after its caller future is dropped. A pass
    /// is inside the bound when it finished at or before the deadline, read at the
    /// moment the pass returned; such a pass keeps its real report, and only it
    /// writes COMPLETED. That write is part of the primary run, so it is awaited
    /// until the bound's deadline and, only if the deadline passes first, for the
    /// report grace (the routed budget: primary run deadline, then only on timeout
    /// the 1 s report grace). An unconfirmed COMPLETED write is an error, never
    /// `TimedOut`. So a pass the bound cancels never commits COMPLETED, and
    /// `TimedOut` never coexists with a COMPLETED report of the same pass.
    pub async fn run_with_bound(
        &self,
        timeout: Duration,
    ) -> Result<BoundedRestartResumeOutcome, RestartResumeRuntimeError> {
        let started_at_utc = Utc::now();
        let started = std::time::Instant::now();
        let now = tokio::time::Instant::now();
        // An unrepresentable bound saturates to the far future, as in `tokio::time::timeout`.
        let deadline = now
            .checked_add(timeout)
            .unwrap_or_else(|| now + Duration::from_secs(86_400 * 365 * 30));
        // The finish instant is read inside the bounded future, so the boundary is
        // judged when the pass returned, not when this caller next runs.
        let pass = async {
            let result = self.resume_pass(&[]).await;
            (result, tokio::time::Instant::now())
        };
        match tokio::time::timeout_at(deadline, pass).await {
            Ok((Ok(report), finished_at)) if finished_at <= deadline => {
                self.write_completed_report_within(report, timeout, deadline)
                    .await
            }
            Ok((Err(error), _)) => Err(error),
            // The pass finished after the deadline (a zero bound admits no pass that
            // takes any time), or the bound cancelled it; its COMPLETED report was
            // never written.
            Ok((Ok(_), _)) | Err(_) => {
                let mut report = empty_report(started_at_utc, started.elapsed());
                emit_report_event(&mut report, FrEventId::RestartResumeStarted);
                let evidence_persisted = match tokio::time::timeout(
                    RESTART_RESUME_REPORT_GRACE,
                    self.persist_abort_report(&report),
                )
                .await
                {
                    Ok(Ok(())) => true,
                    Ok(Err(error)) => {
                        tracing::error!(report_id = %report.report_id,
                            grace_ms = RESTART_RESUME_REPORT_GRACE.as_millis() as u64,
                            error = %error, "incomplete restart report persistence unconfirmed");
                        false
                    }
                    Err(_) => {
                        tracing::error!(report_id = %report.report_id,
                            grace_ms = RESTART_RESUME_REPORT_GRACE.as_millis() as u64,
                            "incomplete restart report write deadline elapsed; acknowledgement unconfirmed");
                        false
                    }
                };
                Ok(BoundedRestartResumeOutcome::TimedOut {
                    timeout,
                    report,
                    evidence_persisted,
                })
            }
        }
    }

    /// Writes the COMPLETED report of a pass that finished inside the bound. The
    /// write gets the remaining time to `deadline`; only if that deadline passes
    /// first does it get the report grace on top. The same write future is awaited
    /// throughout, never dropped and re-issued, and nothing is detached. A failed
    /// or unacknowledged write is an error, never `TimedOut`, because the write
    /// may still commit.
    async fn write_completed_report_within(
        &self,
        report: ResumeReport,
        timeout: Duration,
        deadline: tokio::time::Instant,
    ) -> Result<BoundedRestartResumeOutcome, RestartResumeRuntimeError> {
        let acknowledged = {
            let mut write = std::pin::pin!(self.persist_completed_report(&report));
            match tokio::time::timeout_at(deadline, write.as_mut()).await {
                Ok(result) => Some(result),
                Err(_) => tokio::time::timeout(RESTART_RESUME_REPORT_GRACE, write.as_mut())
                    .await
                    .ok(),
            }
        };
        match acknowledged {
            Some(Ok(())) => Ok(BoundedRestartResumeOutcome::Completed(report)),
            Some(Err(error)) => Err(error),
            None => Err(RestartResumeRuntimeError::Store(format!(
                "restart-resume pass {} finished inside the {} ms bound, but its COMPLETED \
                 report write was not acknowledged by the bound's deadline nor within the \
                 {} ms grace after it",
                report.report_id,
                timeout.as_millis(),
                RESTART_RESUME_REPORT_GRACE.as_millis()
            ))),
        }
    }

    pub async fn run_with_db_backoff<F, Fut>(
        mut storage_factory: F,
        policy: RestartResumeDbBackoffPolicy,
        resource_scope: ReclaimResourceScope,
        orphan_reclaimer: Arc<dyn RestartOrphanReclaimer>,
    ) -> Result<RestartResumeDbBackoffEvidence, RestartResumeRuntimeError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<SurrealStorage, RestartResumeRuntimeError>>,
    {
        let mut db_unavailable_attempts = 0;
        let mut backoff_delay_ms = Vec::new();
        let mut preface_events = Vec::new();

        for attempt in 1..=policy.max_attempts {
            let storage = match storage_factory().await {
                Ok(storage) => storage,
                Err(error)
                    if attempt < policy.max_attempts
                        && is_transient_db_unavailable_error(&error) =>
                {
                    record_db_unavailable_backoff(
                        policy.delay,
                        &mut db_unavailable_attempts,
                        &mut backoff_delay_ms,
                        &mut preface_events,
                    )
                    .await;
                    continue;
                }
                Err(error) => return Err(error),
            };

            let runner = Self::new(
                storage,
                resource_scope.clone(),
                Arc::clone(&orphan_reclaimer),
            );
            match runner.run_with_preface_events(&preface_events).await {
                Ok(report) => {
                    return Ok(RestartResumeDbBackoffEvidence {
                        db_unavailable_attempts,
                        backoff_observed: !backoff_delay_ms.is_empty(),
                        backoff_delay_ms,
                        report,
                    });
                }
                Err(error)
                    if attempt < policy.max_attempts
                        && is_transient_db_unavailable_error(&error) =>
                {
                    record_db_unavailable_backoff(
                        policy.delay,
                        &mut db_unavailable_attempts,
                        &mut backoff_delay_ms,
                        &mut preface_events,
                    )
                    .await;
                }
                Err(error) => return Err(error),
            }
        }

        unreachable!("RestartResumeDbBackoffPolicy always has at least one attempt")
    }

    async fn run_with_preface_events(
        &self,
        preface_events: &[FrEventId],
    ) -> Result<ResumeReport, RestartResumeRuntimeError> {
        let report = self.resume_pass(preface_events).await?;
        self.persist_report(&report).await?;
        Ok(report)
    }

    /// One restart-resume pass, ending with the COMPLETED event in the returned
    /// report; the caller writes that report.
    async fn resume_pass(
        &self,
        preface_events: &[FrEventId],
    ) -> Result<ResumeReport, RestartResumeRuntimeError> {
        let started_at_utc = Utc::now();
        let started = std::time::Instant::now();
        *self.left_open_guard() = SessionsLeftOpen::default();
        let left_open = self.load_sessions_left_open().await?;
        *self.left_open_guard() = left_open;
        let candidates = self.load_candidates().await?;
        let mut report = ResumeReport {
            report_id: Uuid::now_v7(),
            sessions_examined: candidates.len() as u32,
            sessions_resumed: Vec::new(),
            sessions_recovery_failed: Vec::new(),
            orphan_reclaims: Vec::new(),
            operator_decision_requests: Vec::new(),
            fr_events_emitted: Vec::new(),
            total_replay_events: 0,
            total_duration_ms: 0,
            started_at_utc,
            completed_at_utc: Utc::now(),
        };

        for event_id in preface_events {
            emit_report_event(&mut report, *event_id);
        }
        emit_report_event(&mut report, FrEventId::RestartResumeStarted);

        for candidate in candidates {
            let processes_reclaimed = self.reclaim_orphans(&candidate).await?;
            if processes_reclaimed > 0 {
                report.orphan_reclaims.push(OrphanReclaimInfo {
                    session_id: candidate.session_id,
                    processes_reclaimed,
                    reclaimed_at_utc: Utc::now(),
                });
            }

            if let Some(hold) = self.open_process_hold(&candidate).await? {
                self.record_hold(&mut report, &candidate, hold).await;
                continue;
            }

            if let Some(incomplete) = self.incomplete_records(&candidate).await? {
                self.left_open_guard().incomplete_records.push(incomplete);
                continue;
            }

            let Some(checkpoint) = candidate.checkpoint.clone() else {
                self.record_failure(&mut report, &candidate, ResumeError::NoCheckpoint)
                    .await?;
                continue;
            };

            let events = self
                .load_events_after_checkpoint(
                    &candidate.session_run_id,
                    candidate.session_id,
                    checkpoint.last_event_ledger_seq,
                )
                .await?;
            let global_sequences = self
                .load_global_sequences_through(
                    checkpoint.last_event_ledger_seq,
                    events
                        .last()
                        .map(|event| event.event_sequence)
                        .unwrap_or(checkpoint.last_event_ledger_seq),
                )
                .await?;
            let replay_result = execute_global_replay(&checkpoint, &events, &global_sequences);
            match replay_result {
                Ok(result) => {
                    #[cfg(feature = "test-utils")]
                    if self.cancel_before_resume.swap(false, Ordering::AcqRel) {
                        self.record_failure(
                            &mut report,
                            &candidate,
                            ResumeError::SessionApplyError {
                                reason: "operator_cancel_during_recovery".to_owned(),
                            },
                        )
                        .await?;
                        continue;
                    }
                    let outcome = self
                        .resume_candidate(
                            &candidate,
                            &checkpoint,
                            &result.final_state,
                            result.final_seq,
                        )
                        .await?;
                    match outcome {
                        ResumeCandidateOutcome::Resumed => {
                            report.sessions_resumed.push(ResumedSessionInfo {
                                session_id: candidate.session_id,
                                events_applied: result.applied_count,
                                final_seq: result.final_seq,
                            });
                            report.total_replay_events += result.applied_count as u64;
                            emit_report_event(&mut report, FrEventId::RestartResumeSessionResumed);
                        }
                        ResumeCandidateOutcome::AlreadyApplied => {}
                        ResumeCandidateOutcome::Held => {
                            // The row may be closed again by now; the session then waits for
                            // the next start with a count of zero.
                            let hold = self.open_process_hold(&candidate).await?.unwrap_or(
                                OpenProcessHold {
                                    open_rows: 0,
                                    reason: HoldReason::WaitingForReclaim,
                                },
                            );
                            self.record_hold(&mut report, &candidate, hold).await;
                        }
                    }
                }
                Err(error) => {
                    self.record_failure(&mut report, &candidate, ResumeError::ReplayError(error))
                        .await?;
                }
            }
        }

        report.total_duration_ms = started.elapsed().as_millis() as u64;
        report.completed_at_utc = Utc::now();
        emit_report_event(&mut report, FrEventId::RestartResumeCompleted);
        Ok(report)
    }

    async fn load_candidates(&self) -> Result<Vec<ResumeCandidate>, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct CandidatesBindings {
            states: Vec<String>,
            owner_account_id: String,
            actor_principal_id: String,
            authenticated_session_id: String,
            access_space_id: String,
            workspace_id: String,
        }

        let scope = self.resource_scope.clone();
        let rows: Vec<CandidateRow> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT session_run_id, kernel_task_run_id, adapter_id, state, attempt_count, created_at \
                             FROM kernel_session_queue WHERE state IN $states \
                             AND owner_account_id = $owner_account_id \
                             AND actor_principal_id = $actor_principal_id \
                             AND authenticated_session_id = $authenticated_session_id \
                             AND access_space_id = $access_space_id \
                             AND workspace_id = $workspace_id \
                             ORDER BY created_at, session_run_id;",
                            CandidatesBindings {
                                states: resumable_states(),
                                owner_account_id: scope.account_uuid.to_string(),
                                actor_principal_id: scope.actor_uuid.to_string(),
                                authenticated_session_id: scope.session_uuid.to_string(),
                                access_space_id: scope.access_space_uuid.to_string(),
                                workspace_id: scope.workspace_id,

                            },
                        )
                        .await
                })
            })
            .await?;

        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let session_id = parse_session_uuid(&row.session_run_id)?;
            let checkpoint = self.load_latest_checkpoint(session_id).await?;
            candidates.push(ResumeCandidate {
                session_id,
                session_run_id: row.session_run_id,
                kernel_task_run_id: row.kernel_task_run_id,
                adapter_id: row.adapter_id,
                state: row.state,
                attempt_count: row.attempt_count,
                checkpoint,
            });
        }
        Ok(candidates)
    }

    /// The unfinished rows that `load_candidates` leaves out: those of another sign-in of the same
    /// person in the same place, and the number of those without a complete scope. Rows of another
    /// account, principal, access space or workspace are neither read out nor counted.
    async fn load_sessions_left_open(&self) -> Result<SessionsLeftOpen, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct OtherSignInBindings {
            states: Vec<String>,
            owner_account_id: String,
            actor_principal_id: String,
            authenticated_session_id: String,
            access_space_id: String,
            workspace_id: String,
        }
        #[derive(SurrealValue)]
        struct WithoutScopeBindings {
            states: Vec<String>,
            owner_account_id: String,
            actor_principal_id: String,
            access_space_id: String,
            workspace_id: String,
        }

        let scope = self.resource_scope.clone();
        let (mut other_sign_in, without_scope): (Vec<String>, Vec<String>) = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    let without_scope_bindings = WithoutScopeBindings {
                        states: resumable_states(),
                        owner_account_id: scope.account_uuid.to_string(),
                        actor_principal_id: scope.actor_uuid.to_string(),
                        access_space_id: scope.access_space_uuid.to_string(),
                        workspace_id: scope.workspace_id.clone(),
                    };
                    // `>= ''` and not `!= NONE`: the session is not the last field of the index that this read uses,
                    // and SurrealDB 3.2.0 would then name a row without a session too. See `OWNER_DESCRIPTORS_BEFORE`.
                    let other_sign_in = database
                        .query_values::<String, _>(
                            "SELECT VALUE session_run_id FROM kernel_session_queue \
                             WHERE state IN $states \
                             AND owner_account_id = $owner_account_id \
                             AND actor_principal_id = $actor_principal_id \
                             AND access_space_id = $access_space_id \
                             AND workspace_id = $workspace_id \
                             AND authenticated_session_id >= '' \
                             AND authenticated_session_id != $authenticated_session_id;",
                            OtherSignInBindings {
                                states: resumable_states(),
                                owner_account_id: scope.account_uuid.to_string(),
                                actor_principal_id: scope.actor_uuid.to_string(),
                                authenticated_session_id: scope.session_uuid.to_string(),
                                access_space_id: scope.access_space_uuid.to_string(),
                                workspace_id: scope.workspace_id,
                            },
                        )
                        .await?;
                    let without_scope = database
                        .query_values::<String, _>(
                            "SELECT VALUE session_run_id FROM kernel_session_queue \
                             WHERE state IN $states \
                             AND (owner_account_id = NONE OR actor_principal_id = NONE \
                             OR authenticated_session_id = NONE OR access_space_id = NONE \
                             OR workspace_id = NONE) \
                             AND owner_account_id IN [NONE, $owner_account_id] \
                             AND actor_principal_id IN [NONE, $actor_principal_id] \
                             AND access_space_id IN [NONE, $access_space_id] \
                             AND workspace_id IN [NONE, $workspace_id];",
                            without_scope_bindings,
                        )
                        .await?;
                    Ok((other_sign_in, without_scope))
                })
            })
            .await?;
        other_sign_in.sort();
        Ok(SessionsLeftOpen {
            incomplete_records: Vec::new(),
            other_sign_in,
            without_scope: without_scope.len(),
        })
    }

    /// The records of a candidate that recovery would have to use but cannot attribute: checkpoints
    /// not older than its usable one (all of them if it has none), and events after that one, without
    /// a complete scope. Without them the replay would end in an old state and report success, or the
    /// session would fail for a checkpoint that exists. An older checkpoint changes no replay.
    async fn incomplete_records(
        &self,
        candidate: &ResumeCandidate,
    ) -> Result<Option<IncompleteSessionRecords>, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct CheckpointsBinding {
            session_id: Uuid,
            usable_since: Option<DateTime<Utc>>,
        }
        #[derive(SurrealValue)]
        struct EventsBindings {
            session_run_id: String,
            after_seq: i64,
        }

        let checkpoints_of = CheckpointsBinding {
            session_id: candidate.session_id,
            usable_since: candidate
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.created_at_utc),
        };
        let events_of = candidate
            .checkpoint
            .as_ref()
            .map(|checkpoint| EventsBindings {
                session_run_id: candidate.session_run_id.clone(),
                after_seq: checkpoint.last_event_ledger_seq,
            });
        let (checkpoints, events): (Vec<Uuid>, Vec<i64>) = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    let checkpoints = database
                        .query_values::<Uuid, _>(
                            "SELECT VALUE checkpoint_id FROM kernel_session_checkpoint \
                             WHERE session_id = $session_id AND state_kind != 'recovery_failed' \
                             AND (owner_account_id = NONE OR actor_principal_id = NONE \
                             OR authenticated_session_id = NONE OR access_space_id = NONE \
                             OR workspace_id = NONE) \
                             AND ($usable_since = NONE OR created_at_utc >= $usable_since);",
                            checkpoints_of,
                        )
                        .await?;
                    let events = match events_of {
                        Some(events_of) => {
                            database
                                .query_values::<i64, _>(
                                    "SELECT VALUE event_sequence FROM kernel_event_ledger \
                                     WHERE session_run_id = $session_run_id \
                                     AND event_sequence > $after_seq \
                                     AND (owner_account_id = NONE OR actor_principal_id = NONE \
                                     OR authenticated_session_id = NONE OR access_space_id = NONE \
                                     OR workspace_id = NONE);",
                                    events_of,
                                )
                                .await?
                        }
                        None => Vec::new(),
                    };
                    Ok((checkpoints, events))
                })
            })
            .await?;
        if checkpoints.is_empty() && events.is_empty() {
            return Ok(None);
        }
        Ok(Some(IncompleteSessionRecords {
            session_run_id: candidate.session_run_id.clone(),
            checkpoints: checkpoints.len(),
            events: events.len(),
        }))
    }

    /// The latest checkpoint that a recovery may start from.
    ///
    /// A `recovery_failed` row is only the record of a failed recovery: `record_failure` copies
    /// into it the checkpoint which that pass had read. It is skipped, so a retry starts from the
    /// last good checkpoint. Any other unknown kind is still refused.
    async fn load_latest_checkpoint(
        &self,
        session_id: Uuid,
    ) -> Result<Option<SessionCheckpoint>, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct LatestCheckpointBindings {
            session_id: Uuid,
            owner_account_id: String,
            actor_principal_id: String,
            authenticated_session_id: String,
            access_space_id: String,
            workspace_id: String,
        }

        let scope = self.resource_scope.clone();
        let row: Option<CheckpointRow> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_first(
                            "SELECT checkpoint_id, session_id, model_session_id, \
                             last_event_ledger_seq, compact_state, state_kind, \
                             pending_artifacts, created_at_utc, created_by_process, \
                             schema_version \
                             FROM kernel_session_checkpoint WHERE session_id = $session_id \
                             AND state_kind != 'recovery_failed' \
                             AND owner_account_id = $owner_account_id \
                             AND actor_principal_id = $actor_principal_id \
                             AND authenticated_session_id = $authenticated_session_id \
                             AND access_space_id = $access_space_id \
                             AND workspace_id = $workspace_id \
                             ORDER BY created_at_utc DESC LIMIT 1;",
                            LatestCheckpointBindings {
                                session_id,
                                owner_account_id: scope.account_uuid.to_string(),
                                actor_principal_id: scope.actor_uuid.to_string(),
                                authenticated_session_id: scope.session_uuid.to_string(),
                                access_space_id: scope.access_space_uuid.to_string(),
                                workspace_id: scope.workspace_id,
                            },
                        )
                        .await
                })
            })
            .await?;

        row.map(CheckpointRow::into_checkpoint).transpose()
    }

    async fn load_events_after_checkpoint(
        &self,
        session_run_id: &str,
        session_id: Uuid,
        last_event_ledger_seq: i64,
    ) -> Result<Vec<EventLedgerRow>, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct EventsBindings {
            session_run_id: String,
            after_seq: i64,
            owner_account_id: String,
            actor_principal_id: String,
            authenticated_session_id: String,
            access_space_id: String,
            workspace_id: String,
        }

        let scope = self.resource_scope.clone();
        let bindings = EventsBindings {
            session_run_id: session_run_id.to_owned(),
            after_seq: last_event_ledger_seq,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id,
        };
        let rows: Vec<LedgerEventRow> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT event_id, event_sequence, event_type, payload, created_at \
                             FROM kernel_event_ledger WHERE session_run_id = $session_run_id \
                             AND event_sequence > $after_seq AND owner_account_id = $owner_account_id \
 AND actor_principal_id = $actor_principal_id \
 AND authenticated_session_id = $authenticated_session_id \
 AND access_space_id = $access_space_id \
 AND workspace_id = $workspace_id \
 ORDER BY event_sequence;",
                            bindings,
                        )
                        .await
                })
            })
            .await?;

        Ok(rows
            .into_iter()
            .map(|row| EventLedgerRow {
                event_id: row.event_id,
                event_sequence: row.event_sequence,
                session_id,
                event_type: row.event_type,
                payload: row.payload,
                created_at: row.created_at,
            })
            .collect())
    }

    async fn load_global_sequences_through(
        &self,
        after_seq: i64,
        through_seq: i64,
    ) -> Result<Vec<i64>, RestartResumeRuntimeError> {
        if through_seq <= after_seq {
            return Ok(Vec::new());
        }

        #[derive(SurrealValue)]
        struct GlobalSequenceBindings {
            after_seq: i64,
            through_seq: i64,
        }

        Ok(self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT VALUE event_sequence FROM kernel_event_ledger \
                             WHERE event_sequence > $after_seq \
                             AND event_sequence <= $through_seq ORDER BY event_sequence;",
                            GlobalSequenceBindings {
                                after_seq,
                                through_seq,
                            },
                        )
                        .await
                })
            })
            .await?)
    }

    /// Runs the adapter-aware external kill seam before the exact durable STOP.
    /// The process-ledger claim itself supplies replay exclusion; terminal rows
    /// simply yield zero on a repeated recovery pass.
    async fn reclaim_orphans(
        &self,
        candidate: &ResumeCandidate,
    ) -> Result<u32, RestartResumeRuntimeError> {
        self.orphan_reclaimer
            .reclaim_session(&candidate.session_run_id)
            .await
    }

    /// Why this session may not be recovered yet: a process row of the session is
    /// still open. The read covers every scope, because a row with a foreign or
    /// partial scope is an open process of this session too. Only the count and the
    /// fixed reason leave this function.
    async fn open_process_hold(
        &self,
        candidate: &ResumeCandidate,
    ) -> Result<Option<OpenProcessHold>, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct OpenProcessBindings {
            session_run_id: String,
        }

        let bindings = OpenProcessBindings {
            session_run_id: candidate.session_run_id.clone(),
        };
        let rows: Vec<OpenProcessRow> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT os_pid, metadata, stop_reason, sandbox_adapter_id, \
                             owner_account_id, actor_principal_id, \
                             authenticated_session_id, access_space_id, workspace_id, \
                             owner_runtime_instance_id, owner_host_scope_id, \
                             owner_lease_schema_id, owner_lease_protocol, \
                             owner_lease_address, owner_lease_port \
                             FROM kernel_process_lifecycle \
                             WHERE parent_session_id = $session_run_id AND stopped_at = NONE;",
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        Ok(OpenProcessHold::from_open_rows(&rows))
    }

    /// Reports a held session. Nothing of the session itself is written, so every
    /// later start examines it again. A hold is never an error of the pass: startup
    /// continues, also when the operator request cannot be stored.
    async fn record_hold(
        &self,
        report: &mut ResumeReport,
        candidate: &ResumeCandidate,
        hold: OpenProcessHold,
    ) {
        tracing::warn!(
            target: "handshake_core::restart_resume",
            session_id = %candidate.session_id,
            reason = hold.reason.as_str(),
            open_process_rows = hold.open_rows,
            "restart recovery holds a session because its process is still recorded as open; this run does not resume the session, a later start in the same signed-in session does after the STOP of its open process rows"
        );
        let error = ResumeError::OrphanProcessReclaim {
            details: hold.details(),
        };
        report
            .sessions_recovery_failed
            .push((candidate.session_id, error.clone()));
        if hold.reason != HoldReason::CannotBeClosedAutomatically {
            return;
        }
        match self
            .post_operator_decision(candidate, &error, Some(&hold))
            .await
        {
            Ok(true) => report
                .operator_decision_requests
                .push(OperatorDecisionRequest {
                    session_id: candidate.session_id,
                    reason: error,
                    options: hold_decision_options()
                        .into_iter()
                        .map(|option| option.option_id)
                        .collect(),
                    requested_at_utc: Utc::now(),
                }),
            Ok(false) => {}
            Err(error) => tracing::warn!(
                target: "handshake_core::restart_resume",
                session_id = %candidate.session_id,
                error = %error,
                "the operator request for a held session could not be stored; the next start tries again"
            ),
        }
    }

    /// Requeues the session and appends the post-failure checkpoint.
    ///
    /// All writes and both idempotency claims run inside one atomic Surreal
    /// statement: the resume applies atomically, a replayed resume that finds
    /// both claims present is a no-op, and any schema rejection rolls back the
    /// statement including its claims.
    ///
    /// The queue row must still be in a resumable state inside the exact
    /// five-field scope. Otherwise the statement THROWs
    /// `RESTART_RESUME_QUEUE_SCOPE_OR_STATE_MISMATCH` before any claim or
    /// checkpoint is written, so a row another path already FAILED (or moved
    /// out of scope) is never rescheduled (WP-1 98efa4d0
    /// process_ledger/restart_resume.rs:232-295). The new checkpoint is read
    /// back in scope before the statement commits.
    ///
    /// A process row of the session that is open when the statement runs, in any
    /// scope, yields `Held` before the queue row is touched. It does not THROW: a
    /// hold must not stop startup. The store detects only write-write conflicts, so
    /// a START that commits during this statement is not seen.
    async fn resume_candidate(
        &self,
        candidate: &ResumeCandidate,
        checkpoint: &SessionCheckpoint,
        final_state: &Value,
        final_seq: i64,
    ) -> Result<ResumeCandidateOutcome, RestartResumeRuntimeError> {
        let queue_claim = recovery_store_write_key(candidate, final_seq, "kernel_session_queue");
        let checkpoint_claim =
            recovery_store_write_key(candidate, final_seq, "kernel_session_checkpoint");
        let new_checkpoint_id = Uuid::now_v7();
        let bindings = ResumeCandidateBindings {
            owner_account_id: self.resource_scope.account_uuid.to_string(),
            actor_principal_id: self.resource_scope.actor_uuid.to_string(),
            authenticated_session_id: self.resource_scope.session_uuid.to_string(),
            access_space_id: self.resource_scope.access_space_uuid.to_string(),
            workspace_id: self.resource_scope.workspace_id.clone(),
            queue_claim_id: queue_claim.ledger_record_id(),
            queue_side_effect_kind: queue_claim.side_effect_storage_key(),
            checkpoint_claim_id: checkpoint_claim.ledger_record_id(),
            checkpoint_side_effect_kind: checkpoint_claim.side_effect_storage_key(),
            session_id: candidate.session_id,
            session_run_id: candidate.session_run_id.clone(),
            states: resumable_states(),
            event_seq: final_seq,
            new_checkpoint_id: new_checkpoint_id.to_string(),
            new_checkpoint_uuid: new_checkpoint_id,
            model_session_id: checkpoint.model_session_id,
            compact_state: final_state.clone(),
            pending_artifacts: checkpoint.pending_artifacts.clone(),
            created_by_process: i64::from(std::process::id()),
            schema_version: i64::from(checkpoint.schema_version),
        };

        let outcome: Option<String> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_first(
                            "RETURN { \
                             LET $queue_claim = type::record('kernel_idempotency_ledger', $queue_claim_id); \
                             LET $checkpoint_claim = type::record('kernel_idempotency_ledger', $checkpoint_claim_id); \
                             IF record::exists($queue_claim) \
                                AND record::exists($checkpoint_claim) { RETURN 'already_applied'; }; \
                             LET $open_process = (SELECT VALUE id FROM kernel_process_lifecycle \
                                 WHERE parent_session_id = $session_run_id AND stopped_at = NONE LIMIT 1); \
                             IF array::len($open_process) != 0 { RETURN 'held'; }; \
                                 LET $resumed_queue = (UPDATE kernel_session_queue SET \
                                     state = 'RETRY_SCHEDULED', claimed_by = NONE, \
                                     lease_expires_at = NONE, available_at = time::now(), \
                                     updated_at = time::now() \
                                 WHERE session_run_id = $session_run_id AND state IN $states AND owner_account_id = $owner_account_id \
 AND actor_principal_id = $actor_principal_id \
 AND authenticated_session_id = $authenticated_session_id \
 AND access_space_id = $access_space_id \
 AND workspace_id = $workspace_id \
 RETURN AFTER); \
                                 IF array::len($resumed_queue) != 1 { \
                                     THROW 'RESTART_RESUME_QUEUE_SCOPE_OR_STATE_MISMATCH'; \
                                 }; \
                                 IF !record::exists($queue_claim) { \
                                     CREATE $queue_claim CONTENT { \
                                         session_id: $session_id, \
                                         event_seq: $event_seq, \
                                         side_effect_kind: $queue_side_effect_kind, \
                                         applied_at_utc: time::now() \
                                     }; \
                                 }; \
                                 IF !record::exists($checkpoint_claim) { \
                                     CREATE $checkpoint_claim CONTENT { \
                                         session_id: $session_id, \
                                         event_seq: $event_seq, \
                                         side_effect_kind: $checkpoint_side_effect_kind, \
                                         applied_at_utc: time::now() \
                                     }; \
                                 }; \
                                 CREATE type::record('kernel_session_checkpoint', $new_checkpoint_id) CONTENT { \
                                     checkpoint_id: $new_checkpoint_uuid, \
                                     owner_account_id: $owner_account_id, \
                                     actor_principal_id: $actor_principal_id, \
                                     authenticated_session_id: $authenticated_session_id, \
                                     access_space_id: $access_space_id, \
                                     workspace_id: $workspace_id, \
                                     session_id: $session_id, \
                                     model_session_id: $model_session_id, \
                                     last_event_ledger_seq: $event_seq, \
                                     compact_state: $compact_state, \
                                     state_kind: 'post_failure', \
                                     pending_artifacts: $pending_artifacts, \
                                     created_at_utc: time::now(), \
                                     created_by_process: $created_by_process, \
                                     schema_version: $schema_version \
                                 } RETURN NONE; \
                                 LET $verified_checkpoint = (SELECT VALUE id \
                                     FROM type::record('kernel_session_checkpoint', $new_checkpoint_id) \
                                     WHERE checkpoint_id = $new_checkpoint_uuid AND session_id = $session_id \
                                     AND last_event_ledger_seq = $event_seq AND state_kind = 'post_failure' \
                                     AND owner_account_id = $owner_account_id \
                                     AND actor_principal_id = $actor_principal_id \
                                     AND authenticated_session_id = $authenticated_session_id \
                                     AND access_space_id = $access_space_id \
                                     AND workspace_id = $workspace_id); \
                                 IF array::len($verified_checkpoint) != 1 { \
                                     THROW 'RESTART_RESUME_CHECKPOINT_VERIFICATION_MISMATCH'; \
                                 }; \
                             RETURN 'resumed'; \
                             };",
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        match outcome.as_deref() {
            Some("resumed") => Ok(ResumeCandidateOutcome::Resumed),
            Some("already_applied") => Ok(ResumeCandidateOutcome::AlreadyApplied),
            Some("held") => Ok(ResumeCandidateOutcome::Held),
            _ => Err(RestartResumeRuntimeError::Store(
                "restart-resume transaction returned no known outcome".to_owned(),
            )),
        }
    }

    /// Records a failed recovery: the operator request, the `recovery_failed` checkpoint and the
    /// FAILED queue row with its `recovery_error`, each behind its own idempotency claim.
    ///
    /// The queue update must change exactly one row of the exact scope. Otherwise it is an error,
    /// its claim is released and the next pass tries again (WP-1 98efa4d0
    /// process_ledger/restart_resume.rs:297-309, 809-841).
    async fn record_failure(
        &self,
        report: &mut ResumeReport,
        candidate: &ResumeCandidate,
        error: ResumeError,
    ) -> Result<(), RestartResumeRuntimeError> {
        report
            .sessions_recovery_failed
            .push((candidate.session_id, error.clone()));

        let failure_seq = failure_idempotency_seq(candidate, &error);
        let recovery_error = serde_json::to_value(&error)?;
        self.apply_idempotent_store_write(
            candidate,
            failure_seq,
            "role_mailbox_message",
            || async {
                self.post_operator_decision(candidate, &error, None)
                    .await
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            },
        )
        .await?;
        self.apply_idempotent_store_write(
            candidate,
            failure_seq,
            "kernel_session_checkpoint_recovery_failed",
            || async {
                let Some(checkpoint) = candidate.checkpoint.as_ref() else {
                    return Ok(());
                };
                let checkpoint_id = Uuid::now_v7();
                let bindings = RecoveryFailedCheckpointBindings {
                    owner_account_id: self.resource_scope.account_uuid.to_string(),
                    actor_principal_id: self.resource_scope.actor_uuid.to_string(),
                    authenticated_session_id: self.resource_scope.session_uuid.to_string(),
                    access_space_id: self.resource_scope.access_space_uuid.to_string(),
                    workspace_id: self.resource_scope.workspace_id.clone(),
                    record: surrealdb::types::RecordId::new(
                        "kernel_session_checkpoint",
                        checkpoint_id.to_string(),
                    ),
                    checkpoint_id,
                    session_id: candidate.session_id,
                    model_session_id: checkpoint.model_session_id,
                    last_event_ledger_seq: checkpoint.last_event_ledger_seq,
                    compact_state: checkpoint.compact_state.clone(),
                    pending_artifacts: checkpoint.pending_artifacts.clone(),
                    created_by_process: i64::from(std::process::id()),
                    schema_version: i64::from(checkpoint.schema_version),
                };
                self.storage
                    .with_data_operation(move |database| {
                        Box::pin(async move {
                            database
                                .execute_returning(
                                    "CREATE $record CONTENT { \
                                     checkpoint_id: $checkpoint_id, session_id: $session_id, \
                                     owner_account_id: $owner_account_id, \
                                     actor_principal_id: $actor_principal_id, \
                                     authenticated_session_id: $authenticated_session_id, \
                                     access_space_id: $access_space_id, \
                                     workspace_id: $workspace_id, \
                                     model_session_id: $model_session_id, \
                                     last_event_ledger_seq: $last_event_ledger_seq, \
                                     compact_state: $compact_state, \
                                     state_kind: 'recovery_failed', \
                                     pending_artifacts: $pending_artifacts, \
                                     created_at_utc: time::now(), \
                                     created_by_process: $created_by_process, \
                                     schema_version: $schema_version \
                                 };",
                                    bindings,
                                )
                                .await
                        })
                    })
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(())
            },
        )
        .await?;
        self.apply_idempotent_store_write(
            candidate,
            failure_seq,
            "kernel_session_queue",
            || async {
                #[derive(SurrealValue)]
                struct FailSessionBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
                    session_run_id: String,
                    recovery_error: Value,
                }

                let bindings = FailSessionBindings {
            owner_account_id: self.resource_scope.account_uuid.to_string(),
            actor_principal_id: self.resource_scope.actor_uuid.to_string(),
            authenticated_session_id: self.resource_scope.session_uuid.to_string(),
            access_space_id: self.resource_scope.access_space_uuid.to_string(),
            workspace_id: self.resource_scope.workspace_id.clone(),
                    session_run_id: candidate.session_run_id.clone(),
                    recovery_error,
                };
                let changed = self
                    .storage
                    .with_data_operation(move |database| {
                        Box::pin(async move {
                            database
                                .execute_returning(
                                    "UPDATE kernel_session_queue SET \
                                     state = 'FAILED', claimed_by = NONE, \
                                     lease_expires_at = NONE, recovery_error = $recovery_error, \
                                     updated_at = time::now() \
                                     WHERE session_run_id = $session_run_id AND owner_account_id = $owner_account_id \
 AND actor_principal_id = $actor_principal_id \
 AND authenticated_session_id = $authenticated_session_id \
 AND access_space_id = $access_space_id \
 AND workspace_id = $workspace_id \
 RETURN AFTER;",
                                    bindings,
                                )
                                .await
                        })
                    })
                    .await
                    .map_err(|err| err.to_string())?;
                if changed != 1 {
                    return Err(format!(
                        "RESTART_RESUME_FAILURE_ROW_COUNT_MISMATCH: {changed} queue rows changed in the exact scope for {}",
                        candidate.session_run_id
                    ));
                }
                Ok(())
            },
        )
        .await?;
        report
            .operator_decision_requests
            .push(OperatorDecisionRequest {
                session_id: candidate.session_id,
                reason: error,
                options: vec![
                    "cancel_session".to_string(),
                    "manual_repair_then_retry".to_string(),
                    "retry_recovery".to_string(),
                ],
                requested_at_utc: Utc::now(),
            });
        emit_report_event(report, FrEventId::RestartResumeSessionRecoveryFailed);
        Ok(())
    }

    /// Stores the operator request of a failed recovery, or of a hold when `hold` is
    /// given; `false` means that this session already has one of that kind. The two
    /// kinds are looked up apart, so a hold never suppresses a later real failure.
    async fn post_operator_decision(
        &self,
        candidate: &ResumeCandidate,
        error: &ResumeError,
        hold: Option<&OpenProcessHold>,
    ) -> Result<bool, RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct ExistingDecisionBindings {
            linked_record_id: String,
            session_run_id: String,
            hold_reason: Option<String>,
        }

        let bindings = ExistingDecisionBindings {
            hold_reason: hold.map(|hold| hold.reason.as_str().to_owned()),
            linked_record_id: candidate.session_id.to_string(),
            session_run_id: candidate.session_run_id.clone(),
        };
        // The previous SQL join walked message -> thread; the record link on
        // `thread_id` expresses the same constraint as a field traversal.
        let existing: Option<Uuid> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_first(
                            "SELECT VALUE message_id FROM role_mailbox_message \
                             WHERE message_type = 'decision_request' \
                             AND body.session_run_id = $session_run_id \
                             AND body.hold_reason = $hold_reason \
                             AND thread_id.linked_record_id = $linked_record_id \
                             ORDER BY created_at_utc LIMIT 1;",
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        if existing.is_some() {
            return Ok(false);
        }

        let repo = RoleMailboxRepository::new(self.storage.clone());
        let title = format!("Restart recovery decision for {}", candidate.session_run_id);
        #[derive(SurrealValue)]
        struct EmptyThreadBindings {
            title: String,
            linked_record_id: String,
            open: String,
        }
        let bindings = EmptyThreadBindings {
            title: title.clone(),
            linked_record_id: candidate.session_id.to_string(),
            open: ThreadLifecycleState::Open.as_str().to_owned(),
        };
        // The thread and its message are stored one after the other. A thread without a message is left from a
        // request that stopped in between; this request uses it instead of opening a second one.
        let empty: Option<Uuid> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_first(
                            "SELECT VALUE thread_id FROM role_mailbox_thread \
                             WHERE linked_record_id = $linked_record_id AND title = $title \
                             AND lifecycle_state = $open \
                             AND array::len((SELECT VALUE id FROM role_mailbox_message \
                                WHERE thread_id = $parent.id LIMIT 1)) = 0 LIMIT 1;",
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        let thread = RoleMailboxThread::open(
            title,
            LinkedRecordKind::Freeform,
            Some(candidate.session_id.to_string()),
            vec![ExecutorKind::Operator],
            ClaimMode::Open,
            TakeoverPolicy::Never,
            ResponseAuthorityScope::OperatorOnly,
        );
        let thread_id = match empty {
            Some(thread_id) => RoleMailboxThreadId(thread_id),
            None => repo.create_thread(thread).await?.thread_id,
        };

        let family = MessageFamily::DecisionRequest(DecisionRequestBody {
            question: match hold {
                Some(_) => format!(
                    "Restart recovery of {} is waiting: a process of this session is still recorded as open and cannot be closed automatically. Choose how to continue.",
                    candidate.session_run_id
                ),
                None => format!(
                    "Restart recovery failed for {}; choose recovery handling.",
                    candidate.session_run_id
                ),
            },
            options: if hold.is_some() {
                hold_decision_options()
            } else {
                vec![
                    DecisionOption {
                        option_id: "cancel_session".to_string(),
                        label: "Cancel session".to_string(),
                        detail: Some(
                            "Mark the session cancelled and do not replay further.".to_string(),
                        ),
                    },
                    DecisionOption {
                        option_id: "manual_repair_then_retry".to_string(),
                        label: "Repair then retry".to_string(),
                        detail: Some(
                            "Repair the authoritative rows, then retry restart recovery."
                                .to_string(),
                        ),
                    },
                    DecisionOption {
                        option_id: "retry_recovery".to_string(),
                        label: "Retry recovery".to_string(),
                        detail: Some("Retry with the current authoritative rows.".to_string()),
                    },
                ]
            },
            decision_authority_role: RoleId::Operator,
            deadline_utc: None,
        });
        let mut body = serde_json::to_value(family)?;
        if let Some(map) = body.as_object_mut() {
            match hold {
                Some(hold) => {
                    map.insert("hold_reason".to_string(), json!(hold.reason.as_str()));
                    map.insert("open_process_rows".to_string(), json!(hold.open_rows));
                }
                None => {
                    map.insert("resume_error".to_string(), serde_json::to_value(error)?);
                }
            }
            map.insert(
                "session_run_id".to_string(),
                Value::String(candidate.session_run_id.clone()),
            );
            map.insert(
                "previous_state".to_string(),
                Value::String(candidate.state.clone()),
            );
            map.insert(
                "adapter_id".to_string(),
                Value::String(candidate.adapter_id.clone()),
            );
            map.insert(
                "kernel_task_run_id".to_string(),
                Value::String(candidate.kernel_task_run_id.clone()),
            );
        }

        repo.append_message(
            thread_id,
            MessageType::DecisionRequest,
            RoleId::Orchestrator,
            vec![RoleId::Operator],
            body,
        )
        .await?;
        Ok(true)
    }

    async fn apply_idempotent_store_write<F, Fut>(
        &self,
        candidate: &ResumeCandidate,
        event_seq: i64,
        table: &'static str,
        op: F,
    ) -> Result<ApplyOutcome, RestartResumeRuntimeError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        let outcome = self
            .idempotency
            .try_apply(recovery_store_write_key(candidate, event_seq, table), op)
            .await?;
        if let ApplyOutcome::Failed { error } = outcome {
            return Err(RestartResumeRuntimeError::SideEffectFailed {
                table: table.to_string(),
                error,
            });
        }
        Ok(outcome)
    }

    /// Writes the bounded abort path's incomplete report. The test-only abort-report
    /// fault is consumed here and nowhere else, so a main pass that reaches its own
    /// report write before the bound elapses cannot use it up.
    async fn persist_abort_report(
        &self,
        report: &ResumeReport,
    ) -> Result<(), RestartResumeRuntimeError> {
        #[cfg(feature = "test-utils")]
        apply_report_fault(&self.abort_report_fault).await?;
        self.persist_report(report).await
    }

    /// Writes the bounded pass's COMPLETED report. The test-only COMPLETED-report
    /// fault is consumed here and nowhere else.
    async fn persist_completed_report(
        &self,
        report: &ResumeReport,
    ) -> Result<(), RestartResumeRuntimeError> {
        #[cfg(feature = "test-utils")]
        apply_report_fault(&self.completed_report_fault).await?;
        self.persist_report(report).await
    }

    async fn persist_report(&self, report: &ResumeReport) -> Result<(), RestartResumeRuntimeError> {
        #[derive(SurrealValue)]
        struct ReportBindings {
            report_record: surrealdb::types::RecordId,
            owner_account_id: String,
            actor_principal_id: String,
            authenticated_session_id: String,
            access_space_id: String,
            workspace_id: String,
            report: Value,
        }
        let scope = &self.resource_scope;
        let mut report_value = serde_json::to_value(report)?;
        let object = report_value.as_object_mut().ok_or_else(|| {
            RestartResumeRuntimeError::Store("typed report must serialize as an object".to_owned())
        })?;
        object.insert("schema_version".to_owned(), Value::from(2));
        for (key, value) in [
            ("owner_account_id", scope.account_uuid.to_string()),
            ("actor_principal_id", scope.actor_uuid.to_string()),
            ("authenticated_session_id", scope.session_uuid.to_string()),
            ("access_space_id", scope.access_space_uuid.to_string()),
            ("workspace_id", scope.workspace_id.clone()),
        ] {
            object.insert(key.to_owned(), Value::String(value));
        }
        let bindings = ReportBindings {
            report_record: surrealdb::types::RecordId::new(
                "kernel_restart_resume_report",
                report.report_id.to_string(),
            ),
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
            report: report_value,
        };
        let acknowledgements = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values_at::<i64, _>(PERSIST_RESUME_REPORT, bindings, 2)
                        .await
                })
            })
            .await
            .map_err(|error| RestartResumeRuntimeError::Store(error.to_string()))?;
        if acknowledgements.as_slice() != [1] {
            return Err(RestartResumeRuntimeError::Store(format!(
                "restart-resume report acknowledgement mismatch: {acknowledgements:?}"
            )));
        }
        Ok(())
    }
}

#[derive(SurrealValue)]
struct ResumeCandidateBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    queue_claim_id: String,
    queue_side_effect_kind: String,
    checkpoint_claim_id: String,
    checkpoint_side_effect_kind: String,
    session_id: Uuid,
    session_run_id: String,
    states: Vec<String>,
    event_seq: i64,
    new_checkpoint_id: String,
    new_checkpoint_uuid: Uuid,
    model_session_id: Uuid,
    compact_state: Value,
    pending_artifacts: Vec<String>,
    created_by_process: i64,
    schema_version: i64,
}

#[derive(SurrealValue)]
struct RecoveryFailedCheckpointBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    record: surrealdb::types::RecordId,
    checkpoint_id: Uuid,
    session_id: Uuid,
    model_session_id: Uuid,
    last_event_ledger_seq: i64,
    compact_state: Value,
    pending_artifacts: Vec<String>,
    created_by_process: i64,
    schema_version: i64,
}

/// One `kernel_session_queue` projection used to seed resume candidates.
#[derive(SurrealValue)]
struct CandidateRow {
    session_run_id: String,
    kernel_task_run_id: String,
    adapter_id: String,
    state: String,
    attempt_count: i64,
    created_at: DateTime<Utc>,
}

/// One `kernel_session_checkpoint` projection; field types mirror the
/// `SCHEMAFULL` table definition, so the hand conversions the retired server-database
/// version needed are gone.
#[derive(SurrealValue)]
struct CheckpointRow {
    checkpoint_id: Uuid,
    session_id: Uuid,
    model_session_id: Uuid,
    last_event_ledger_seq: i64,
    compact_state: Value,
    state_kind: String,
    pending_artifacts: Vec<String>,
    created_at_utc: DateTime<Utc>,
    created_by_process: i64,
    schema_version: i64,
}

impl CheckpointRow {
    /// A process number or a schema version out of range is refused, never cut to the maximum
    /// (WP-1 98efa4d0 process_ledger/restart_resume.rs:517-526).
    fn into_checkpoint(self) -> Result<SessionCheckpoint, RestartResumeRuntimeError> {
        let created_by_process = i32::try_from(self.created_by_process).map_err(|_| {
            RestartResumeRuntimeError::Store(
                "restart-resume checkpoint created_by_process is outside i32".to_owned(),
            )
        })?;
        let schema_version = u16::try_from(self.schema_version).map_err(|_| {
            RestartResumeRuntimeError::Store(
                "restart-resume checkpoint schema_version is outside u16".to_owned(),
            )
        })?;
        Ok(SessionCheckpoint {
            checkpoint_id: SessionCheckpointId(self.checkpoint_id),
            session_id: self.session_id,
            model_session_id: self.model_session_id,
            last_event_ledger_seq: self.last_event_ledger_seq,
            compact_state: self.compact_state,
            state_kind: parse_checkpoint_state_kind(&self.state_kind)?,
            pending_artifacts: self.pending_artifacts,
            created_at_utc: self.created_at_utc,
            created_by_process,
            schema_version,
        })
    }
}

/// One `kernel_event_ledger` projection for replay.
#[derive(SurrealValue)]
struct LedgerEventRow {
    event_id: String,
    event_sequence: i64,
    event_type: String,
    payload: Value,
    created_at: DateTime<Utc>,
}

/// One `kernel_restart_resume_report` record; mirrors the `SCHEMAFULL` table.
#[derive(Clone, PartialEq, SurrealValue)]
struct RestartResumeReportRow {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,

    report_id: Uuid,
    sessions_examined: i64,
    sessions_resumed: Value,
    sessions_recovery_failed: Value,
    orphan_reclaims: Value,
    operator_decision_requests: Value,
    fr_events_emitted: Vec<String>,
    total_replay_events: i64,
    total_duration_ms: i64,
    started_at_utc: DateTime<Utc>,
    completed_at_utc: DateTime<Utc>,
    schema_version: i64,
}

#[derive(Clone)]
struct ResumeCandidate {
    session_id: Uuid,
    session_run_id: String,
    kernel_task_run_id: String,
    adapter_id: String,
    state: String,
    attempt_count: i64,
    checkpoint: Option<SessionCheckpoint>,
}

/// What the atomic resume statement did with one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeCandidateOutcome {
    Resumed,
    AlreadyApplied,
    Held,
}

/// Why an open process row keeps a session from being recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldReason {
    /// Every open row carries what the scoped reclaim, or the closing of rows that
    /// ended with their runtime, needs to close it.
    WaitingForReclaim,
    /// At least one open row lacks that, so no automatic path can close it.
    CannotBeClosedAutomatically,
}

impl HoldReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForReclaim => "waiting_for_reclaim",
            Self::CannotBeClosedAutomatically => "cannot_be_closed_automatically",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpenProcessHold {
    open_rows: usize,
    reason: HoldReason,
}

impl OpenProcessHold {
    fn from_open_rows(rows: &[OpenProcessRow]) -> Option<Self> {
        if rows.is_empty() {
            return None;
        }
        // The restart reclaim takes a session only when all its rows with an adapter name
        // one scope. A row that ended with its runtime is closed on its own, in any scope.
        let mut adapter_scopes = rows
            .iter()
            .filter(|row| row.sandbox_adapter_id.is_some())
            .map(OpenProcessRow::complete_scope);
        let adapter_scope = adapter_scopes.next();
        let reclaimable = rows
            .iter()
            .all(|row| row.complete_scope().is_some() && row.is_reclaimable())
            && adapter_scopes.all(|scope| Some(scope) == adapter_scope);
        Some(Self {
            open_rows: rows.len(),
            reason: if reclaimable {
                HoldReason::WaitingForReclaim
            } else {
                HoldReason::CannotBeClosedAutomatically
            },
        })
    }

    /// Fixed text and a count: it is shown in the report and must name no record.
    fn details(&self) -> String {
        format!(
            "{}: {} open process rows; this run does not resume the session, a later start in the same signed-in session does after their STOP",
            self.reason.as_str(),
            self.open_rows
        )
    }
}

/// One open `kernel_process_lifecycle` row of a candidate session, in any scope.
#[derive(SurrealValue)]
struct OpenProcessRow {
    os_pid: Option<i64>,
    metadata: Value,
    stop_reason: Option<String>,
    sandbox_adapter_id: Option<String>,
    owner_account_id: Option<String>,
    actor_principal_id: Option<String>,
    authenticated_session_id: Option<String>,
    access_space_id: Option<String>,
    workspace_id: Option<String>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    owner_lease_schema_id: Option<String>,
    owner_lease_protocol: Option<String>,
    owner_lease_address: Option<String>,
    owner_lease_port: Option<i64>,
}

impl OpenProcessRow {
    fn complete_scope(&self) -> Option<[&str; 5]> {
        Some([
            self.owner_account_id.as_deref()?,
            self.actor_principal_id.as_deref()?,
            self.authenticated_session_id.as_deref()?,
            self.access_space_id.as_deref()?,
            self.workspace_id.as_deref()?,
        ])
    }

    fn has_runtime_owner(&self) -> bool {
        self.owner_runtime_instance_id.is_some()
            && self.owner_host_scope_id.is_some()
            && self.owner_lease_schema_id.as_deref() == Some(EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID)
            && self.owner_lease_protocol.as_deref() == Some(EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL)
            && self.owner_lease_address.is_some()
            && self.owner_lease_port.is_some()
    }

    fn is_reclaimable(&self) -> bool {
        // Any other stop reason on an open row matches no claim statement.
        self.has_runtime_owner()
            && match self.stop_reason.as_deref() {
                None => {
                    self.sandbox_adapter_id.is_some()
                        || ran_inside_its_runtime(self.os_pid, &self.metadata)
                }
                Some(
                    "reclaim_claimed" | "reclaim_kill_in_progress" | "kill_succeeded_pending_stop",
                ) => self.sandbox_adapter_id.is_some(),
                Some(_) => false,
            }
    }
}

/// The reasons of the sessions that a pass held back. They stand in
/// `sessions_recovery_failed` of the report, but a held session has not failed, so
/// log and report file count them apart.
pub(crate) fn held_session_reasons(report: &ResumeReport) -> Vec<&str> {
    report
        .sessions_recovery_failed
        .iter()
        .filter_map(|(_, error)| match error {
            ResumeError::OrphanProcessReclaim { details } => Some(details.as_str()),
            _ => None,
        })
        .collect()
}

fn hold_decision_options() -> Vec<DecisionOption> {
    vec![
        DecisionOption {
            option_id: "cancel_session".to_string(),
            label: "Cancel session".to_string(),
            detail: Some("Mark the session cancelled and do not replay it.".to_string()),
        },
        DecisionOption {
            option_id: "manual_repair_then_retry".to_string(),
            label: "Repair then retry".to_string(),
            detail: Some(
                "Make sure that the process has ended, repair its record, then start again."
                    .to_string(),
            ),
        },
        DecisionOption {
            option_id: "retry_recovery".to_string(),
            label: "Keep waiting".to_string(),
            detail: Some("Change nothing; every start checks the session again.".to_string()),
        },
    ]
}

struct GlobalReplayResult {
    final_state: Value,
    final_seq: i64,
    applied_count: u32,
}

fn execute_global_replay(
    checkpoint: &SessionCheckpoint,
    events: &[EventLedgerRow],
    global_sequences: &[i64],
) -> Result<GlobalReplayResult, ReplayError> {
    if let Some(max_seq) = events.last().map(|event| event.event_sequence) {
        if let Some(missing) = first_missing_global_sequence(
            checkpoint.last_event_ledger_seq,
            max_seq,
            global_sequences,
        ) {
            return Err(ReplayError::MissingEvent {
                gap_at_seq: missing,
            });
        }
    }

    let mut state = checkpoint.compact_state.clone();
    let mut final_seq = checkpoint.last_event_ledger_seq;
    let mut applied_count = 0;
    for event in events {
        apply_json_replay_event(&mut state, event)?;
        final_seq = event.event_sequence;
        applied_count += 1;
    }
    Ok(GlobalReplayResult {
        final_state: state,
        final_seq,
        applied_count,
    })
}

fn first_missing_global_sequence(
    after_seq: i64,
    through_seq: i64,
    global_sequences: &[i64],
) -> Option<i64> {
    let mut expected = after_seq + 1;
    for seq in global_sequences {
        if *seq < expected {
            continue;
        }
        if *seq > through_seq {
            break;
        }
        if *seq > expected {
            return Some(expected);
        }
        expected += 1;
    }
    (expected <= through_seq).then_some(expected)
}

fn failure_idempotency_seq(candidate: &ResumeCandidate, error: &ResumeError) -> i64 {
    match error {
        ResumeError::ReplayError(ReplayError::EventNotApplicable { seq, .. })
        | ResumeError::ReplayError(ReplayError::StateInvariantViolated { seq, .. }) => *seq,
        ResumeError::ReplayError(ReplayError::MissingEvent { gap_at_seq }) => *gap_at_seq,
        _ => candidate
            .checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.last_event_ledger_seq)
            .unwrap_or(0),
    }
}

fn store_write_key(session_id: Uuid, event_seq: i64, table: &str) -> IdempotencyKey {
    IdempotencyKey {
        session_id,
        event_seq,
        side_effect_kind: SideEffectKind::store_write_table(table),
    }
}

/// Builds a restart side-effect key for one durable queue claim generation.
///
/// `kernel_session_queue.attempt_count` is incremented atomically whenever the
/// broker claims or reclaims the queue row. It therefore stays stable while one
/// crashed attempt is replayed, but changes before the same session is retried.
/// Including it in the side-effect target prevents a committed claim for an
/// earlier crash from suppressing orphan reclamation, requeue, checkpoint, or
/// failure handling for a later crash whose event sequence is unchanged.
fn recovery_store_write_key(
    candidate: &ResumeCandidate,
    event_seq: i64,
    table: &str,
) -> IdempotencyKey {
    let target = format!("{table}@recovery-attempt:{}", candidate.attempt_count);
    store_write_key(candidate.session_id, event_seq, &target)
}

/// Consumes one armed test-only report-write fault: `Block` never acknowledges,
/// `PersistenceFailure` and `AcknowledgementMismatch` fail before any write
/// reaches the store, and `DelayedAcknowledgement` waits, then lets the real
/// write run.
#[cfg(feature = "test-utils")]
async fn apply_report_fault(fault: &AtomicU8) -> Result<(), RestartResumeRuntimeError> {
    match fault.swap(0, Ordering::AcqRel) {
        1 => std::future::pending::<()>().await,
        4 => tokio::time::sleep(DELAYED_REPORT_ACKNOWLEDGEMENT).await,
        2 => {
            return Err(RestartResumeRuntimeError::Store(
                "injected report persistence failure".to_owned(),
            ))
        }
        3 => {
            return Err(RestartResumeRuntimeError::Store(
                "injected report acknowledgement mismatch: []".to_owned(),
            ))
        }
        _ => {}
    }
    Ok(())
}

fn empty_report(started_at_utc: DateTime<Utc>, elapsed: Duration) -> ResumeReport {
    ResumeReport {
        report_id: Uuid::now_v7(),
        sessions_examined: 0,
        sessions_resumed: Vec::new(),
        sessions_recovery_failed: Vec::new(),
        orphan_reclaims: Vec::new(),
        operator_decision_requests: Vec::new(),
        fr_events_emitted: Vec::new(),
        total_replay_events: 0,
        total_duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        started_at_utc,
        completed_at_utc: Utc::now(),
    }
}

fn parse_session_uuid(session_run_id: &str) -> Result<Uuid, RestartResumeRuntimeError> {
    let raw = session_run_id
        .strip_prefix("SR-")
        .unwrap_or(session_run_id)
        .trim();
    Uuid::parse_str(raw).map_err(|error| RestartResumeRuntimeError::InvalidSessionRunId {
        session_run_id: session_run_id.to_string(),
        reason: error.to_string(),
    })
}

fn parse_checkpoint_state_kind(
    value: &str,
) -> Result<CheckpointStateKind, RestartResumeRuntimeError> {
    match value {
        "periodic" => Ok(CheckpointStateKind::Periodic),
        "event_triggered" => Ok(CheckpointStateKind::EventTriggered),
        "pre_shutdown" => Ok(CheckpointStateKind::PreShutdown),
        "post_failure" => Ok(CheckpointStateKind::PostFailure),
        other => Err(RestartResumeRuntimeError::InvalidStateKind(
            other.to_string(),
        )),
    }
}

fn apply_json_replay_event(state: &mut Value, event: &EventLedgerRow) -> Result<(), ReplayError> {
    if let Some(by) = event.payload.get("by").and_then(Value::as_i64) {
        let counter = state.get("counter").and_then(Value::as_i64).unwrap_or(0);
        *state = json!({ "counter": counter + by });
        return Ok(());
    }

    if let Some(patch) = event.payload.get("state_patch").and_then(Value::as_object) {
        let Some(state_object) = state.as_object_mut() else {
            return Err(ReplayError::StateInvariantViolated {
                seq: event.event_sequence,
                invariant: "state_patch requires object compact_state".to_string(),
            });
        };
        for (key, value) in patch {
            state_object.insert(key.clone(), value.clone());
        }
    }

    Ok(())
}

fn emit_report_event(report: &mut ResumeReport, event_id: FrEventId) {
    report.fr_events_emitted.push(event_id.as_str().to_string());
}

async fn record_db_unavailable_backoff(
    delay: Duration,
    db_unavailable_attempts: &mut u32,
    backoff_delay_ms: &mut Vec<u64>,
    preface_events: &mut Vec<FrEventId>,
) {
    *db_unavailable_attempts += 1;
    backoff_delay_ms.push(delay.as_millis() as u64);
    if !preface_events.contains(&FrEventId::RestartResumeDbUnavailable) {
        preface_events.push(FrEventId::RestartResumeDbUnavailable);
    }
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
}

fn is_transient_db_unavailable_error(error: &RestartResumeRuntimeError) -> bool {
    matches!(
        error,
        RestartResumeRuntimeError::Storage(
            SurrealStorageError::Closed
                | SurrealStorageError::Io { .. }
                | SurrealStorageError::ShutdownStillInProgress { .. }
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::surreal::{bootstrap_schema, SurrealStorageConfig};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    };

    #[derive(Default)]
    struct RecordingStartupKill {
        killed: Mutex<Vec<Uuid>>,
    }

    impl RecordingStartupKill {
        fn killed(&self) -> Vec<Uuid> {
            self.killed.lock().expect("kill spy lock").clone()
        }
    }

    #[async_trait]
    impl StartupProcessCleanup for RecordingStartupKill {
        async fn cleanup(&self, process: &ReclaimableProcess) -> Result<(), String> {
            self.killed
                .lock()
                .expect("kill spy lock")
                .push(process.process_uuid);
            Ok(())
        }
    }

    struct FailingStartupKill;

    #[async_trait]
    impl StartupProcessCleanup for FailingStartupKill {
        async fn cleanup(&self, process: &ReclaimableProcess) -> Result<(), String> {
            Err(format!(
                "injected kill failure for {}",
                process.process_uuid
            ))
        }
    }

    struct FailStopOnceStore {
        inner: Arc<SurrealProcessLedgerStore>,
        fail_next_stop: AtomicBool,
    }

    impl FailStopOnceStore {
        fn new(inner: Arc<SurrealProcessLedgerStore>) -> Self {
            Self {
                inner,
                fail_next_stop: AtomicBool::new(true),
            }
        }
    }

    #[async_trait]
    impl RestartReclaimStore for FailStopOnceStore {
        async fn claim_active(
            &self,
            session_run_id: &str,
        ) -> Result<Vec<ReclaimableProcess>, crate::process_ledger::ProcessLedgerError> {
            self.inner
                .active_processes_for_session(session_run_id)
                .await
        }

        async fn mark_cleanup_completed(
            &self,
            process: &ReclaimableProcess,
        ) -> Result<(), crate::process_ledger::ProcessLedgerError> {
            self.inner.mark_reclaim_cleanup_completed(process).await
        }

        async fn write_reclaim_stop(
            &self,
            process: &ReclaimableProcess,
        ) -> Result<(), crate::process_ledger::ProcessLedgerError> {
            if self.fail_next_stop.swap(false, Ordering::SeqCst) {
                return Err(crate::process_ledger::ProcessLedgerError::Store(
                    "injected STOP persistence failure after cleanup marker".to_string(),
                ));
            }
            self.inner
                .write_batch(vec![LedgerEvent::Stop(process.reclaim_stop(-1))])
                .await
        }

        async fn abandon(
            &self,
            processes: &[ReclaimableProcess],
        ) -> Result<(), crate::process_ledger::ProcessLedgerError> {
            self.inner.abandon_reclaim_claims(processes).await
        }
    }

    fn cleanup_process(
        engine_kind: crate::process_ledger::ProcessEngineKind,
        sandbox_adapter_id: Option<&str>,
        sandbox_internal_id: Option<&str>,
    ) -> ReclaimableProcess {
        ReclaimableProcess {
            process_uuid: Uuid::now_v7(),
            os_pid: Some(77_777),
            parent_session_id: "SR-mt137-cleanup-contract".to_string(),
            parent_process_id: None,
            sandbox_adapter_id: sandbox_adapter_id.map(str::to_string),
            sandbox_internal_id: sandbox_internal_id.map(str::to_string),
            engine_kind,
            started_at: Utc::now(),
            model_artifact_sha256: None,
            work_profile_id: None,
            owner_role: "mt137-restart-proof".to_string(),
            owner_wp: Some("WP-KERNEL-012".to_string()),
            role_id: None,
            wp_id: Some("WP-KERNEL-012".to_string()),
            mt_id: Some("MT-137".to_string()),
            sandbox_capabilities_snapshot: json!({}),
            metadata_jsonb: json!({}),
            reclaim_claimed_at: Utc::now(),
            reclaim_expected_reason: "reclaim_claimed:mt137-fixture".to_owned(),
            reclaim_expected_killed_reason: "reclaim_killed:mt137-fixture".to_owned(),
            reclaim_cleanup_completed: false,
        }
    }

    #[tokio::test]
    async fn mt137_registry_cleanup_uses_fresh_adapter_restart_contract() {
        use crate::sandbox::{
            SandboxAdapter, Signal, WindowsNativeJailAdapter, WINDOWS_NATIVE_JAIL_ADAPTER_ID,
        };

        let adapter_id = AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID);
        let adapter = Arc::new(WindowsNativeJailAdapter::unavailable(
            "fresh restart-proof adapter",
        ));
        let handle = ProcessHandle {
            id: Uuid::now_v7(),
            adapter_id: adapter_id.clone(),
            pid: Some(44_444),
            sandbox_internal_id: "handshake.mt046.restartproof".to_string(),
            spawned_at_utc: Utc::now(),
        };
        assert!(
            adapter.kill(&handle, Signal::Kill).await.is_err(),
            "ordinary kill on a fresh adapter has no live-handle authority"
        );

        let mut registry = SandboxAdapterRegistry::new(adapter_id);
        registry.register(adapter as Arc<dyn SandboxAdapter>);
        let cleanup = RegistryStartupProcessCleanup::new(Arc::new(registry));
        let mut persisted = cleanup_process(
            crate::process_ledger::ProcessEngineKind::SandboxContainer,
            Some(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
            Some("handshake.mt046.restartproof"),
        );
        persisted.process_uuid = handle.id;
        cleanup
            .cleanup(&persisted)
            .await
            .expect("restart contract does not consult the empty live-handle map");

        cleanup
            .cleanup(&cleanup_process(
                crate::process_ledger::ProcessEngineKind::Candle,
                None,
                None,
            ))
            .await
            .expect("in-process model state conclusively ended with the prior boot");
        assert!(cleanup
            .cleanup(&cleanup_process(
                crate::process_ledger::ProcessEngineKind::HelperSubprocess,
                Some(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
                None,
            ))
            .await
            .is_err());
    }

    fn test_scope() -> ReclaimResourceScope {
        ReclaimResourceScope {
            account_uuid: Uuid::from_u128(13701),
            actor_uuid: Uuid::from_u128(13702),
            session_uuid: Uuid::from_u128(13703),
            access_space_uuid: Uuid::from_u128(13704),
            workspace_id: "mt137-restart-proof".to_owned(),
        }
    }

    fn test_runner(
        storage: SurrealStorage,
        kill: Arc<RecordingStartupKill>,
    ) -> SurrealRestartResumeRunner {
        let store = Arc::new(SurrealProcessLedgerStore::new(storage.clone()));
        let reclaimer = Arc::new(SurrealRestartOrphanReclaimer::new(store, kill));
        SurrealRestartResumeRunner::new(storage, test_scope(), reclaimer)
    }

    #[derive(Clone, SurrealValue)]
    struct TestQueueRow {
        session_run_id: String,
        kernel_task_run_id: String,
        adapter_id: String,
        state: String,
        claimed_by: Option<String>,
        lease_expires_at: Option<DateTime<Utc>>,
        attempt_count: i64,
        available_at: DateTime<Utc>,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
    }

    #[derive(Clone, SurrealValue)]
    struct TestProcessRow {
        process_uuid: Uuid,
        os_pid: Option<i64>,
        parent_session_id: Option<String>,
        engine_kind: String,
        started_at: DateTime<Utc>,
        stopped_at: Option<DateTime<Utc>>,
        exit_code: Option<i64>,
        owner_role: String,
        stop_reason: Option<String>,
    }

    #[derive(SurrealValue)]
    struct TestCheckpointEffect {
        checkpoint_id: Uuid,
        last_event_ledger_seq: i64,
        state_kind: String,
    }

    #[derive(SurrealValue)]
    struct TestProcessEffect {
        process_uuid: Uuid,
        stopped_at: Option<DateTime<Utc>>,
        exit_code: Option<i64>,
        stop_reason: Option<String>,
    }

    #[derive(SurrealValue)]
    struct RetryBindings {
        session_run_id: String,
    }

    #[derive(SurrealValue)]
    struct TestSessionBindings {
        session_id: Uuid,
    }

    #[derive(SurrealValue)]
    struct EmptyBindings {}

    async fn open(path: &std::path::Path) -> SurrealStorage {
        let storage = SurrealStorage::open(
            SurrealStorageConfig::with_path(path).expect("valid restart-resume test path"),
        )
        .await
        .expect("open embedded restart-resume store");
        crate::storage::surreal::bootstrap_production_schemas(&storage)
            .await
            .expect("bootstrap restart-resume production schema bindings");
        storage
    }

    fn active_process(process_uuid: Uuid, session_run_id: &str, os_pid: i64) -> TestProcessRow {
        TestProcessRow {
            process_uuid,
            os_pid: Some(os_pid),
            parent_session_id: Some(session_run_id.to_owned()),
            engine_kind: "helper_subprocess".to_owned(),
            started_at: Utc::now(),
            stopped_at: None,
            exit_code: None,
            owner_role: "mt137-restart-proof".to_owned(),
            stop_reason: None,
        }
    }

    async fn seed_initial_crash(
        storage: &SurrealStorage,
        session_id: Uuid,
        model_session_id: Uuid,
        process_uuid: Uuid,
    ) {
        seed_running_session(storage, test_scope(), session_id, model_session_id).await;
        let process_record_id = process_uuid.to_string();
        let process = active_process(process_uuid, &format!("SR-{session_id}"), 13_701);
        storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    let _: Option<TestProcessRow> = database
                        .upsert_one("kernel_process_lifecycle", &process_record_id, process)
                        .await?;
                    Ok(())
                })
            })
            .await
            .expect("seed the process of the first crashed attempt");
    }

    /// The queue row and the checkpoint of a running session, without a process row.
    async fn seed_running_session(
        storage: &SurrealStorage,
        scope: ReclaimResourceScope,
        session_id: Uuid,
        model_session_id: Uuid,
    ) {
        let session_run_id = format!("SR-{session_id}");
        let queue_record_id = session_run_id.clone();
        let checkpoint_id = Uuid::now_v7();
        let checkpoint_record_id = checkpoint_id.to_string();
        let now = Utc::now();
        let queue = TestQueueRow {
            session_run_id: session_run_id.clone(),
            kernel_task_run_id: "KTR-MT137-RESTART".to_owned(),
            adapter_id: "mt137-test-adapter".to_owned(),
            state: "RUNNING".to_owned(),
            claimed_by: Some("mt137-first-attempt".to_owned()),
            lease_expires_at: Some(now),
            attempt_count: 1,
            available_at: now,
            created_at: now,
            updated_at: now,
        };
        let checkpoint = CheckpointRow {
            checkpoint_id,
            session_id,
            model_session_id,
            last_event_ledger_seq: 0,
            compact_state: json!({"attempt": 1, "counter": 0}),
            state_kind: "periodic".to_owned(),
            pending_artifacts: vec!["artifact-A".to_owned()],
            created_at_utc: now,
            created_by_process: 137,
            schema_version: 1,
        };

        storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    let _: Option<TestQueueRow> = database
                        .upsert_one("kernel_session_queue", &queue_record_id, queue)
                        .await?;
                    let _: Option<CheckpointRow> = database
                        .upsert_one(
                            "kernel_session_checkpoint",
                            &checkpoint_record_id,
                            checkpoint,
                        )
                        .await?;
                    #[derive(SurrealValue)]
                    struct FixtureScopeBindings {
                        session_run_id: String, session_id: Uuid,
                        owner_account_id: String, actor_principal_id: String,
                        authenticated_session_id: String, access_space_id: String, workspace_id: String,
                    }
                    database.execute_returning(
                        "UPDATE kernel_session_queue SET owner_account_id=$owner_account_id, actor_principal_id=$actor_principal_id, authenticated_session_id=$authenticated_session_id, access_space_id=$access_space_id, workspace_id=$workspace_id WHERE session_run_id=$session_run_id; UPDATE kernel_session_checkpoint SET owner_account_id=$owner_account_id, actor_principal_id=$actor_principal_id, authenticated_session_id=$authenticated_session_id, access_space_id=$access_space_id, workspace_id=$workspace_id WHERE session_id=$session_id;",
                        FixtureScopeBindings { session_run_id, session_id,
                            owner_account_id: scope.account_uuid.to_string(), actor_principal_id: scope.actor_uuid.to_string(),
                            authenticated_session_id: scope.session_uuid.to_string(), access_space_id: scope.access_space_uuid.to_string(), workspace_id: scope.workspace_id },
                    ).await?;
                    Ok(())
                })
            })
            .await
            .expect("seed first crashed attempt");
    }

    async fn seed_retry_crash(storage: &SurrealStorage, session_run_id: &str, process_uuid: Uuid) {
        let process_record_id = process_uuid.to_string();
        let process = active_process(process_uuid, session_run_id, 13_702);
        let session_run_id = session_run_id.to_owned();
        storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .execute_returning(
                            "UPDATE kernel_session_queue SET state = 'RUNNING', \
                             claimed_by = 'mt137-second-attempt', \
                             lease_expires_at = time::now(), attempt_count += 1, \
                             updated_at = time::now() \
                             WHERE session_run_id = $session_run_id RETURN AFTER;",
                            RetryBindings { session_run_id },
                        )
                        .await?;
                    let _: Option<TestProcessRow> = database
                        .upsert_one("kernel_process_lifecycle", &process_record_id, process)
                        .await?;
                    Ok(())
                })
            })
            .await
            .expect("seed retried crashed attempt");
    }

    #[tokio::test]
    async fn mt137_startup_kill_failure_releases_claim_without_false_terminal() {
        let directory = tempfile::tempdir().expect("temporary failed-kill root");
        let storage = open(&directory.path().join("store")).await;
        let session_run_id = "SR-mt137-failed-kill";
        let process_uuid = Uuid::now_v7();
        let process_record_id = process_uuid.to_string();
        let process = active_process(process_uuid, session_run_id, 13_703);
        storage
            .with_data_operation({
                let process_record_id = process_record_id.clone();
                move |database| {
                    Box::pin(async move {
                        let _: Option<TestProcessRow> = database
                            .upsert_one("kernel_process_lifecycle", &process_record_id, process)
                            .await?;
                        Ok(())
                    })
                }
            })
            .await
            .expect("seed failed-kill process");

        let store = Arc::new(SurrealProcessLedgerStore::new(storage.clone()));
        let reclaimer = SurrealRestartOrphanReclaimer::new(store, Arc::new(FailingStartupKill));
        let error = reclaimer
            .reclaim_session(session_run_id)
            .await
            .expect_err("kill failure must fail startup orphan recovery");
        assert!(error.to_string().contains("injected kill failure"));

        let row: TestProcessEffect = storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .select_one("kernel_process_lifecycle", &process_record_id)
                        .await
                })
            })
            .await
            .expect("read process after failed kill")
            .expect("failed-kill process still exists");
        assert_eq!(row.process_uuid, process_uuid);
        assert!(row.stopped_at.is_none());
        assert!(row.exit_code.is_none());
        assert!(row.stop_reason.is_none());

        storage.shutdown().await.expect("close failed-kill store");
    }

    #[tokio::test]
    async fn mt137_same_boot_sentinel_is_an_error_until_exact_abandon_converges() {
        let directory = tempfile::tempdir().expect("temporary same-boot convergence root");
        let storage = open(&directory.path().join("store")).await;
        let session_run_id = "SR-mt137-same-boot-convergence";
        let process_uuid = Uuid::now_v7();
        let process_record_id = process_uuid.to_string();
        storage
            .with_data_operation({
                let process_record_id = process_record_id.clone();
                let process = active_process(process_uuid, session_run_id, 13_705);
                move |database| {
                    Box::pin(async move {
                        let _: Option<TestProcessRow> = database
                            .upsert_one("kernel_process_lifecycle", &process_record_id, process)
                            .await?;
                        Ok(())
                    })
                }
            })
            .await
            .expect("seed same-boot process");

        let store = SurrealProcessLedgerStore::new(storage.clone());
        let first_claim = store
            .active_processes_for_session(session_run_id)
            .await
            .expect("first same-boot claim");
        assert_eq!(first_claim.len(), 1);
        let error = store
            .active_processes_for_session(session_run_id)
            .await
            .expect_err("an outstanding same-boot sentinel must not look like zero work");
        assert!(error
            .to_string()
            .contains("same-boot reclaim claims have not converged"));

        store
            .abandon_reclaim_claims(&first_claim)
            .await
            .expect("exact abandon restores the first claim");
        store
            .abandon_reclaim_claims(&first_claim)
            .await
            .expect("zero-row repeat abandon proves canonical convergence");
        let reclaimed = store
            .active_processes_for_session(session_run_id)
            .await
            .expect("same-boot process is reclaimable after convergence");
        assert_eq!(reclaimed.len(), 1);
        store
            .abandon_reclaim_claims(&reclaimed)
            .await
            .expect("release final proof claim");
        drop(store);
        storage
            .shutdown()
            .await
            .expect("close same-boot convergence store");
    }

    #[tokio::test]
    async fn mt137_mixed_abandon_restores_active_and_exact_prior_cleanup_marker() {
        let directory = tempfile::tempdir().expect("temporary mixed abandon root");
        let storage = open(&directory.path().join("store")).await;
        let session_run_id = "SR-mt137-mixed-abandon";
        let active_uuid = Uuid::now_v7();
        let marked_uuid = Uuid::now_v7();
        let active_record_id = active_uuid.to_string();
        let marked_record_id = marked_uuid.to_string();
        let prior_owner = Uuid::now_v7();
        let prior_marker = format!("reclaim_killed:{prior_owner}");
        let prior_stopped_at = Utc::now();
        let active = active_process(active_uuid, session_run_id, 13_706);
        let mut marked = active_process(marked_uuid, session_run_id, 13_707);
        marked.stopped_at = Some(prior_stopped_at);
        marked.stop_reason = Some(prior_marker.clone());
        storage
            .with_data_operation({
                let active_record_id = active_record_id.clone();
                let marked_record_id = marked_record_id.clone();
                move |database| {
                    Box::pin(async move {
                        let _: Option<TestProcessRow> = database
                            .upsert_one("kernel_process_lifecycle", &active_record_id, active)
                            .await?;
                        let _: Option<TestProcessRow> = database
                            .upsert_one("kernel_process_lifecycle", &marked_record_id, marked)
                            .await?;
                        Ok(())
                    })
                }
            })
            .await
            .expect("seed mixed active and cleanup-marker rows");

        let store = Arc::new(SurrealProcessLedgerStore::new(storage.clone()));
        let reclaimer =
            SurrealRestartOrphanReclaimer::new(Arc::clone(&store), Arc::new(FailingStartupKill));
        reclaimer
            .reclaim_session(session_run_id)
            .await
            .expect_err("injected cleanup failure abandons the complete mixed claim");

        let (active_after, marked_after): (TestProcessEffect, TestProcessEffect) = storage
            .with_data_operation({
                let active_record_id = active_record_id.clone();
                let marked_record_id = marked_record_id.clone();
                move |database| {
                    Box::pin(async move {
                        let active_after = database
                            .select_one("kernel_process_lifecycle", &active_record_id)
                            .await?
                            .expect("active row survives abandon");
                        let marked_after = database
                            .select_one("kernel_process_lifecycle", &marked_record_id)
                            .await?
                            .expect("marked row survives abandon");
                        Ok((active_after, marked_after))
                    })
                }
            })
            .await
            .expect("read exact mixed abandon state");
        assert!(active_after.stopped_at.is_none());
        assert!(active_after.stop_reason.is_none());
        assert_eq!(marked_after.stopped_at, Some(prior_stopped_at));
        assert_eq!(
            marked_after.stop_reason.as_deref(),
            Some(prior_marker.as_str())
        );
        assert!(marked_after.exit_code.is_none());

        let proof_claim = store
            .active_processes_for_session(session_run_id)
            .await
            .expect("both exact prior states remain reclaimable");
        assert_eq!(proof_claim.len(), 2);
        assert_eq!(
            proof_claim
                .iter()
                .filter(|process| process.reclaim_cleanup_completed)
                .count(),
            1
        );
        store
            .abandon_reclaim_claims(&proof_claim)
            .await
            .expect("release mixed proof claim");
        drop(reclaimer);
        drop(store);
        storage.shutdown().await.expect("close mixed abandon store");
    }

    #[tokio::test]
    async fn mt137_cleanup_success_stop_failure_reopens_without_second_cleanup() {
        let directory = tempfile::tempdir().expect("temporary post-cleanup failure root");
        let path = directory.path().join("store");
        let storage = open(&path).await;
        let session_run_id = "SR-mt137-post-cleanup-stop-failure";
        let process_uuid = Uuid::now_v7();
        let process_record_id = process_uuid.to_string();
        let process = active_process(process_uuid, session_run_id, 13_704);
        storage
            .with_data_operation({
                let process_record_id = process_record_id.clone();
                move |database| {
                    Box::pin(async move {
                        let _: Option<TestProcessRow> = database
                            .upsert_one("kernel_process_lifecycle", &process_record_id, process)
                            .await?;
                        Ok(())
                    })
                }
            })
            .await
            .expect("seed post-cleanup STOP failure process");

        let cleanup = Arc::new(RecordingStartupKill::default());
        let real_store = Arc::new(SurrealProcessLedgerStore::new(storage.clone()));
        let failing_store = Arc::new(FailStopOnceStore::new(Arc::clone(&real_store)));
        let first_reclaimer = SurrealRestartOrphanReclaimer::new(
            Arc::clone(&failing_store),
            Arc::clone(&cleanup) as Arc<dyn StartupProcessCleanup>,
        );
        let error = first_reclaimer
            .reclaim_session(session_run_id)
            .await
            .expect_err("injected STOP failure must fail the first recovery pass");
        assert!(error
            .to_string()
            .contains("injected STOP persistence failure after cleanup marker"));
        assert_eq!(cleanup.killed(), vec![process_uuid]);

        let marker: TestProcessEffect = storage
            .with_data_operation({
                let process_record_id = process_record_id.clone();
                move |database| {
                    Box::pin(async move {
                        database
                            .select_one("kernel_process_lifecycle", &process_record_id)
                            .await
                    })
                }
            })
            .await
            .expect("read durable post-cleanup marker")
            .expect("marked process exists");
        assert!(marker.exit_code.is_none());
        assert!(marker
            .stop_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("reclaim_killed:")));

        drop(first_reclaimer);
        drop(failing_store);
        drop(real_store);
        storage
            .shutdown()
            .await
            .expect("close post-cleanup failure store");
        drop(storage);

        let reopened = open(&path).await;
        let reopened_store = Arc::new(SurrealProcessLedgerStore::new(reopened.clone()));
        let second_reclaimer = SurrealRestartOrphanReclaimer::new(
            reopened_store,
            Arc::clone(&cleanup) as Arc<dyn StartupProcessCleanup>,
        );
        assert_eq!(
            second_reclaimer
                .reclaim_session(session_run_id)
                .await
                .expect("reopened recovery finalizes durable marker"),
            1
        );
        assert_eq!(
            cleanup.killed(),
            vec![process_uuid],
            "durable cleanup marker must suppress a second external cleanup"
        );

        let terminal: TestProcessEffect = reopened
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .select_one("kernel_process_lifecycle", &process_record_id)
                        .await
                })
            })
            .await
            .expect("read terminal process after reopen")
            .expect("terminal process exists");
        assert_eq!(terminal.process_uuid, process_uuid);
        assert_eq!(terminal.exit_code, Some(-1));
        assert_eq!(terminal.stop_reason.as_deref(), Some("reclaim"));
        assert!(terminal.stopped_at.is_some());
        reopened
            .shutdown()
            .await
            .expect("close reopened post-cleanup store");
    }

    #[derive(SurrealValue)]
    struct QueueMutationBindings {
        session_run_id: String,
        value: String,
    }

    async fn mutate_queue_row(storage: &SurrealStorage, statement: &'static str, session_run_id: &str, value: &str) {
        let bindings = QueueMutationBindings {
            session_run_id: session_run_id.to_owned(),
            value: value.to_owned(),
        };
        storage
            .with_data_operation(move |database| {
                Box::pin(async move { database.execute_returning(statement, bindings).await })
            })
            .await
            .expect("mutate fixture queue row");
    }

    /// (queue state, post-failure checkpoint count, idempotency-claim count) for one session.
    async fn resume_effects(storage: &SurrealStorage, session_id: Uuid, session_run_id: &str) -> (String, usize, usize) {
        let session_run_id = session_run_id.to_owned();
        storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    let states: Vec<String> = database
                        .query_values(
                            "SELECT VALUE state FROM kernel_session_queue WHERE session_run_id = $session_run_id;",
                            RetryBindings { session_run_id },
                        )
                        .await?;
                    let checkpoints: Vec<surrealdb::types::Value> = database
                        .query_values(
                            "SELECT VALUE id FROM kernel_session_checkpoint WHERE session_id = $session_id AND state_kind = 'post_failure';",
                            TestSessionBindings { session_id },
                        )
                        .await?;
                    let claims: Vec<surrealdb::types::Value> = database
                        .query_values(
                            "SELECT VALUE id FROM kernel_idempotency_ledger WHERE session_id = $session_id;",
                            TestSessionBindings { session_id },
                        )
                        .await?;
                    Ok((states.into_iter().next().unwrap_or_default(), checkpoints.len(), claims.len()))
                })
            })
            .await
            .expect("read restart-resume effects")
    }

    /// MT-172 batch-11 item 3: resume_candidate refuses, in its own statement and without
    /// writing claims or checkpoints, a queue row that another path FAILED or that moved out
    /// of the exact five-field scope; a FAILED row is never moved to RETRY_SCHEDULED.
    #[tokio::test]
    async fn mt172_resume_candidate_refuses_failed_or_out_of_scope_queue_row_without_writes() {
        for (case, statement, value) in [
            (
                "failed-row",
                "UPDATE kernel_session_queue SET state = $value WHERE session_run_id = $session_run_id;",
                "FAILED",
            ),
            (
                "foreign-workspace",
                "UPDATE kernel_session_queue SET workspace_id = $value WHERE session_run_id = $session_run_id;",
                "mt172-foreign-workspace",
            ),
        ] {
            let directory = tempfile::tempdir().expect("temporary restart-resume root");
            let storage = open(&directory.path().join("store")).await;
            let session_id = Uuid::now_v7();
            let session_run_id = format!("SR-{session_id}");
            seed_initial_crash(&storage, session_id, Uuid::now_v7(), Uuid::now_v7()).await;
            let runner = test_runner(storage.clone(), Arc::new(RecordingStartupKill::default()));
            let candidate = runner
                .load_candidates()
                .await
                .expect("load crash candidate")
                .pop()
                .expect("crash candidate exists");
            let checkpoint = candidate.checkpoint.clone().expect("candidate checkpoint");
            // The seeded process row is open and would hold the session before the refusal.
            assert_eq!(
                runner.reclaim_orphans(&candidate).await.expect("close the seeded process"),
                1
            );
            mutate_queue_row(&storage, statement, &session_run_id, value).await;
            let (state_before, _, _) = resume_effects(&storage, session_id, &session_run_id).await;

            let error = runner
                .resume_candidate(
                    &candidate,
                    &checkpoint,
                    &checkpoint.compact_state,
                    checkpoint.last_event_ledger_seq,
                )
                .await
                .expect_err("out-of-state or out-of-scope queue row must be refused");
            assert!(
                error.to_string().contains("RESTART_RESUME_QUEUE_SCOPE_OR_STATE_MISMATCH"),
                "{case}: unexpected refusal: {error}"
            );
            let (state_after, post_failure_checkpoints, claims) =
                resume_effects(&storage, session_id, &session_run_id).await;
            assert_eq!(state_after, state_before, "{case}: queue row must not change");
            assert_ne!(state_after, "RETRY_SCHEDULED", "{case}: row must not be rescheduled");
            assert_eq!(post_failure_checkpoints, 0, "{case}: no checkpoint may be written");
            assert_eq!(claims, 0, "{case}: no idempotency claim may be written");
            drop(runner);
            storage.shutdown().await.expect("close refusal store");
        }

        // Positive control on the same statement: the unchanged scoped RUNNING row resumes.
        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let storage = open(&directory.path().join("store")).await;
        let session_id = Uuid::now_v7();
        let session_run_id = format!("SR-{session_id}");
        seed_initial_crash(&storage, session_id, Uuid::now_v7(), Uuid::now_v7()).await;
        let runner = test_runner(storage.clone(), Arc::new(RecordingStartupKill::default()));
        let candidate = runner
            .load_candidates()
            .await
            .expect("load crash candidate")
            .pop()
            .expect("crash candidate exists");
        let checkpoint = candidate.checkpoint.clone().expect("candidate checkpoint");
        assert_eq!(
            runner.reclaim_orphans(&candidate).await.expect("close the seeded process"),
            1
        );
        assert_eq!(
            runner
                .resume_candidate(&candidate, &checkpoint, &checkpoint.compact_state, checkpoint.last_event_ledger_seq)
                .await
                .expect("scoped resumable row resumes"),
            ResumeCandidateOutcome::Resumed
        );
        let (state, post_failure_checkpoints, claims) =
            resume_effects(&storage, session_id, &session_run_id).await;
        assert_eq!(state, "RETRY_SCHEDULED");
        assert_eq!(post_failure_checkpoints, 1);
        assert_eq!(claims, 2);
        drop(runner);
        storage.shutdown().await.expect("close positive-control store");
    }

    /// WP-1 98efa4d0 restart_resume.rs:517-526: numbers out of range are refused, not cut.
    #[test]
    fn mt172_checkpoint_numbers_out_of_range_are_refused() {
        let read = |created_by_process: i64, schema_version: i64| {
            CheckpointRow {
                checkpoint_id: Uuid::now_v7(),
                session_id: Uuid::now_v7(),
                model_session_id: Uuid::now_v7(),
                last_event_ledger_seq: 0,
                compact_state: json!({}),
                state_kind: "periodic".to_owned(),
                pending_artifacts: Vec::new(),
                created_at_utc: Utc::now(),
                created_by_process,
                schema_version,
            }
            .into_checkpoint()
        };
        let (max_process, max_schema) = (i64::from(i32::MAX), i64::from(u16::MAX));

        let largest = read(max_process, max_schema).expect("the largest numbers are read");
        assert_eq!((largest.created_by_process, largest.schema_version), (i32::MAX, u16::MAX));
        for (created_by_process, schema_version, field) in [
            (max_process + 1, 1, "created_by_process"),
            (i64::from(i32::MIN) - 1, 1, "created_by_process"),
            (1, max_schema + 1, "schema_version"),
            (1, -1, "schema_version"),
        ] {
            assert!(
                matches!(
                    read(created_by_process, schema_version),
                    Err(RestartResumeRuntimeError::Store(message)) if message.contains(field)
                ),
                "{field} out of range must be refused"
            );
        }
    }

    /// WP-1 98efa4d0 restart_resume.rs:297-309 and 834-841. A failure that changes no queue row is
    /// an error and is not claimed as done; the next pass reads the last good checkpoint instead of
    /// the `recovery_failed` one, completes the failure without a second request or checkpoint, and
    /// still recovers the other sessions. A retry starts from the last good checkpoint.
    #[tokio::test]
    async fn mt172_failed_recovery_is_completed_and_retried_from_the_last_good_checkpoint() {
        #[derive(SurrealValue)]
        struct EventBindings {
            record: surrealdb::types::RecordId,
            event_id: String,
            event_sequence: i64,
            session_run_id: String,
            owner_account_id: String,
            actor_principal_id: String,
            authenticated_session_id: String,
            access_space_id: String,
            workspace_id: String,
        }

        async fn seed_event(storage: &SurrealStorage, session_run_id: &str, event_sequence: i64) {
            let event_id = format!("KE-{}", Uuid::now_v7());
            let scope = test_scope();
            let bindings = EventBindings {
                record: surrealdb::types::RecordId::new("kernel_event_ledger", event_id.clone()),
                event_id,
                event_sequence,
                session_run_id: session_run_id.to_owned(),
                owner_account_id: scope.account_uuid.to_string(),
                actor_principal_id: scope.actor_uuid.to_string(),
                authenticated_session_id: scope.session_uuid.to_string(),
                access_space_id: scope.access_space_uuid.to_string(),
                workspace_id: scope.workspace_id,
            };
            storage
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .execute_returning(
                                "CREATE $record CONTENT { \
                                 event_id: $event_id, event_sequence: $event_sequence, \
                                 event_version: 'kernel_event_v1', \
                                 kernel_task_run_id: 'KTR-MT137-RESTART', \
                                 session_run_id: $session_run_id, aggregate_type: 'session_run', \
                                 aggregate_id: $session_run_id, idempotency_key: $event_id, \
                                 event_type: 'MODEL_RESPONSE_RECORDED', actor_kind: 'session_broker', \
                                 actor_id: 'mt172-restart-proof', payload_hash: string::repeat('0', 64), \
                                 source_component: 'restart_resume_tests', payload: { by: 5 }, \
                                 wsids: [$workspace_id], owner_account_id: $owner_account_id, \
                                 actor_principal_id: $actor_principal_id, \
                                 authenticated_session_id: $authenticated_session_id, \
                                 access_space_id: $access_space_id, workspace_id: $workspace_id, \
                                 created_at: time::now() };",
                                bindings,
                            )
                            .await
                    })
                })
                .await
                .expect("seed a ledger event");
        }

        async fn recovery_errors(storage: &SurrealStorage, session_run_id: &str) -> Vec<Value> {
            let session_run_id = session_run_id.to_owned();
            storage
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .query_values(
                                "SELECT VALUE recovery_error FROM kernel_session_queue \
                                 WHERE session_run_id = $session_run_id AND recovery_error != NONE;",
                                RetryBindings { session_run_id },
                            )
                            .await
                    })
                })
                .await
                .expect("read the stored recovery error")
        }

        async fn checkpoints(storage: &SurrealStorage, session_id: Uuid) -> Vec<CheckpointRow> {
            storage
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .query_values(
                                "SELECT checkpoint_id, session_id, model_session_id, \
                                 last_event_ledger_seq, compact_state, state_kind, \
                                 pending_artifacts, created_at_utc, created_by_process, \
                                 schema_version FROM kernel_session_checkpoint \
                                 WHERE session_id = $session_id ORDER BY created_at_utc;",
                                TestSessionBindings { session_id },
                            )
                            .await
                    })
                })
                .await
                .expect("read the checkpoints of a session")
        }

        const MOVE_ROW: &str =
            "UPDATE kernel_session_queue SET workspace_id = $value WHERE session_run_id = $session_run_id;";
        const CRASH_AGAIN: &str =
            "UPDATE kernel_session_queue SET state = $value, attempt_count += 1 WHERE session_run_id = $session_run_id;";

        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let storage = open(&directory.path().join("store")).await;
        let runner = test_runner(storage.clone(), Arc::new(RecordingStartupKill::default()));
        let session_id = Uuid::now_v7();
        let session_run_id = format!("SR-{session_id}");
        seed_running_session(&storage, test_scope(), session_id, Uuid::now_v7()).await;
        let gap_at_seq = 1 + runner
            .load_global_sequences_through(0, i64::MAX)
            .await
            .expect("read the stored event numbers")
            .last()
            .copied()
            .unwrap_or(0);
        seed_event(&storage, &session_run_id, gap_at_seq + 1).await;
        let failure = ResumeError::ReplayError(ReplayError::MissingEvent { gap_at_seq });

        // The first pass cannot write the queue row, which left the scope after it was read.
        let candidate = runner
            .load_candidates()
            .await
            .expect("load crash candidate")
            .pop()
            .expect("crash candidate exists");
        mutate_queue_row(&storage, MOVE_ROW, &session_run_id, "mt172-foreign-workspace").await;
        let mut report = empty_report(Utc::now(), Duration::ZERO);
        let error = runner
            .record_failure(&mut report, &candidate, failure.clone())
            .await
            .expect_err("a failure that changes no queue row is an error");
        assert!(
            error.to_string().contains("RESTART_RESUME_FAILURE_ROW_COUNT_MISMATCH"),
            "unexpected error: {error}"
        );
        assert!(recovery_errors(&storage, &session_run_id).await.is_empty());
        let (state, _, claims) = resume_effects(&storage, session_id, &session_run_id).await;
        assert_eq!(state, "RUNNING", "the row outside the scope is unchanged");
        assert_eq!(claims, 2, "operator request and checkpoint are done, the queue write is not");
        mutate_queue_row(&storage, MOVE_ROW, &session_run_id, &test_scope().workspace_id).await;
        // Other content in the failed row shows which checkpoint a later pass reads.
        mutate_queue_row(
            &storage,
            "UPDATE kernel_session_checkpoint SET compact_state = { counter: 90 } \
             WHERE session_id = <uuid>$value AND state_kind = 'recovery_failed';",
            &session_run_id,
            &session_id.to_string(),
        )
        .await;

        // Two more sessions of the next pass: one has only a failed checkpoint, one is healthy.
        let marker_only = Uuid::now_v7();
        let marker_only_run_id = format!("SR-{marker_only}");
        seed_running_session(&storage, test_scope(), marker_only, Uuid::now_v7()).await;
        mutate_queue_row(
            &storage,
            "UPDATE kernel_session_checkpoint SET state_kind = 'recovery_failed' WHERE session_id = <uuid>$value;",
            &marker_only_run_id,
            &marker_only.to_string(),
        )
        .await;
        let healthy = Uuid::now_v7();
        let healthy_run_id = format!("SR-{healthy}");
        seed_running_session(&storage, test_scope(), healthy, Uuid::now_v7()).await;

        let report = runner.run().await.expect("the next pass completes");
        assert_eq!(report.sessions_examined, 3);
        assert_eq!(report.sessions_recovery_failed.len(), 2);
        for expected in [
            (session_id, failure.clone()),
            (marker_only, ResumeError::NoCheckpoint),
        ] {
            assert!(report.sessions_recovery_failed.contains(&expected), "{report:?}");
        }
        assert_eq!(report.sessions_resumed.len(), 1);
        assert_eq!(report.sessions_resumed[0].session_id, healthy);
        let (state, _, claims) = resume_effects(&storage, session_id, &session_run_id).await;
        assert_eq!((state.as_str(), claims), ("FAILED", 3));
        assert_eq!(
            recovery_errors(&storage, &session_run_id).await,
            [serde_json::to_value(&failure).expect("serialize the failure")],
        );
        assert_eq!(
            resume_effects(&storage, marker_only, &marker_only_run_id).await.0,
            "FAILED"
        );
        let kinds: Vec<String> = checkpoints(&storage, session_id)
            .await
            .into_iter()
            .map(|row| row.state_kind)
            .collect();
        assert_eq!(kinds, ["periodic", "recovery_failed"], "one failed checkpoint, still stored");

        // The gap is repaired, the session runs again and crashes again.
        seed_event(&storage, "SR-mt172-other-session", gap_at_seq).await;
        mutate_queue_row(&storage, CRASH_AGAIN, &session_run_id, "RUNNING").await;
        let report = runner.run().await.expect("the retry is recovered");
        assert!(report.sessions_recovery_failed.is_empty(), "{report:?}");
        assert_eq!(report.sessions_resumed.len(), 1);
        assert_eq!(report.sessions_resumed[0].events_applied, 1);
        let resumed = checkpoints(&storage, session_id).await.pop().expect("resumed checkpoint");
        assert_eq!(resumed.state_kind, "post_failure");
        assert_eq!(resumed.compact_state, json!({ "counter": 5 }), "0 + 5, not 90 + 5");

        // Any other unknown kind is refused and ends the pass, as at 98efa4d0.
        mutate_queue_row(&storage, CRASH_AGAIN, &healthy_run_id, "RUNNING").await;
        mutate_queue_row(
            &storage,
            "UPDATE kernel_session_checkpoint SET state_kind = 'mt172_unknown' WHERE session_id = <uuid>$value;",
            &healthy_run_id,
            &healthy.to_string(),
        )
        .await;
        assert!(matches!(
            runner.run().await,
            Err(RestartResumeRuntimeError::InvalidStateKind(kind)) if kind == "mt172_unknown"
        ));
        drop(runner);
        storage.shutdown().await.expect("close retry store");
    }

    /// MT-172 startup reclaim order: the resume statement itself refuses to reschedule a
    /// session while one of its process rows is open, writes nothing, and resumes it once
    /// the row is closed.
    #[tokio::test]
    async fn mt172_resume_candidate_holds_when_a_process_row_is_open() {
        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let storage = open(&directory.path().join("store")).await;
        let session_id = Uuid::now_v7();
        let session_run_id = format!("SR-{session_id}");
        seed_initial_crash(&storage, session_id, Uuid::now_v7(), Uuid::now_v7()).await;
        let runner = test_runner(storage.clone(), Arc::new(RecordingStartupKill::default()));
        let candidate = runner
            .load_candidates()
            .await
            .expect("load crash candidate")
            .pop()
            .expect("crash candidate exists");
        let checkpoint = candidate.checkpoint.clone().expect("candidate checkpoint");
        for (process, expected, effects) in [
            ("open", ResumeCandidateOutcome::Held, ("RUNNING", 0, 0)),
            ("closed", ResumeCandidateOutcome::Resumed, ("RETRY_SCHEDULED", 1, 2)),
        ] {
            if process == "closed" {
                assert_eq!(
                    runner.reclaim_orphans(&candidate).await.expect("close the seeded process"),
                    1
                );
            }
            let outcome = runner
                .resume_candidate(
                    &candidate,
                    &checkpoint,
                    &checkpoint.compact_state,
                    checkpoint.last_event_ledger_seq,
                )
                .await
                .expect("a hold is an outcome, not an error");
            assert_eq!(outcome, expected, "{process} process row");
            let (state, checkpoints, claims) =
                resume_effects(&storage, session_id, &session_run_id).await;
            assert_eq!((state.as_str(), checkpoints, claims), effects, "{process} process row");
        }
        drop(runner);
        storage.shutdown().await.expect("close hold store");
    }

    /// The row that the real local factory writes, after a crash: it holds the session, the
    /// next start closes it without a kill, and the session is resumed.
    #[cfg(feature = "candle-runtime-engine")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_crashed_local_launch_is_closed_and_resumed_at_the_next_start() {
        use crate::model_runtime::{cloud::official_cli_bridge::LiveCliSpawner, RuntimeBinding};
        use crate::process_ledger::{
            acquire_embedded_runtime_instance_lease, drain_and_join_ledger_writer,
            reconcile_restart_orphans_at_boot, LedgerBatcher, LedgerBatcherConfig,
            LedgerDrainJoinOutcome, NoopOverflowSink, ProductionSandboxKill, ScopedReclaim,
            SurrealModelLaneStaleSessionSource,
        };
        use crate::swarm_orchestration::{
            production_factory::{
                tests::{instance, scoped_test_model_lane_store, write_tiny_candle_model},
                ProductionModelSessionFactory,
            },
            ModelSessionFactory, SpawnRequest,
        };

        const HOST: &str = "mt172-local-launch-host";
        let lanes = scoped_test_model_lane_store().await;
        let storage = lanes.surreal_storage().clone();
        crate::storage::surreal::bootstrap_production_schemas(&storage)
            .await
            .expect("production schemas");
        let scope = ReclaimResourceScope::from_exact(
            lanes.access().exact_read_scope().expect("complete scope"),
        )
        .expect("scope in ledger form");
        // Two stores, as in production: scoped rows go through the storage one, and startup
        // recovery reclaims old rows without a scope through the one of this module.
        let store = Arc::new(
            crate::storage::surreal::SurrealProcessLedgerStore::open(storage.clone())
                .await
                .expect("scoped process ledger store"),
        );
        let unscoped_store = Arc::new(SurrealProcessLedgerStore::new(storage.clone()));
        let ledger_of = |lease: &crate::process_ledger::EmbeddedRuntimeInstanceLease| {
            let (ledger, writer) = LedgerBatcher::spawn(
                store.clone(),
                Arc::new(NoopOverflowSink),
                LedgerBatcherConfig::default(),
            );
            let owner = lease.descriptor().process_runtime_owner();
            (ledger.with_runtime_owner(owner), writer)
        };

        let session_id = Uuid::now_v7();
        let session_run_id = format!("SR-{session_id}");
        seed_running_session(&storage, scope.clone(), session_id, Uuid::now_v7()).await;
        let crashed = acquire_embedded_runtime_instance_lease(Uuid::now_v7(), HOST)
            .expect("lease of the runtime that crashes");
        let (ledger, writer) = ledger_of(&crashed);
        let directory = tempfile::tempdir().expect("model directory");
        let (artifact, sha256) = write_tiny_candle_model(directory.path());
        let live = ProductionModelSessionFactory::local_only(ledger.clone())
            .with_durable_worktree_vm_store(&lanes)
            .create(
                &SpawnRequest::new(
                    instance(0),
                    RuntimeBinding::Candle,
                    "mt172-local-launch",
                    session_run_id.clone(),
                )
                .with_local_artifact(&artifact, sha256.clone()),
            )
            .await
            .expect("local launch");
        assert!(matches!(
            drain_and_join_ledger_writer(&ledger, writer, Duration::from_secs(10)).await,
            LedgerDrainJoinOutcome::Flushed
        ));
        // The crash: no teardown, no STOP, and the lease of the runtime is free.
        drop(live);
        drop(crashed);

        let kill_spy = Arc::new(RecordingStartupKill::default());
        let runner = SurrealRestartResumeRunner::new(
            storage.clone(),
            scope.clone(),
            Arc::new(SurrealRestartOrphanReclaimer::new(unscoped_store, kill_spy.clone())),
        );
        let candidate = runner
            .load_candidates()
            .await
            .expect("load the crashed session")
            .pop()
            .expect("the crashed session is a candidate");
        let checkpoint = candidate.checkpoint.clone().expect("candidate checkpoint");
        assert_eq!(
            runner
                .resume_candidate(
                    &candidate,
                    &checkpoint,
                    &checkpoint.compact_state,
                    checkpoint.last_event_ledger_seq,
                )
                .await
                .expect("a hold is an outcome, not an error"),
            ResumeCandidateOutcome::Held,
            "the open row holds the session"
        );

        let next = acquire_embedded_runtime_instance_lease(Uuid::now_v7(), HOST)
            .expect("lease of the next start");
        let (ledger, writer) = ledger_of(&next);
        let reclaim = ScopedReclaim::new(
            store.clone(),
            Arc::new(ProductionSandboxKill::with_registry(
                storage.clone(),
                LiveCliSpawner::native_cli_registry(),
            )),
            Arc::new(ledger.clone()),
        );
        let source =
            SurrealModelLaneStaleSessionSource::new(storage.clone(), next.descriptor().clone())
                .with_dead_owner_confirmation_gap(Duration::ZERO);
        reconcile_restart_orphans_at_boot(&reclaim, &source)
            .await
            .expect("the start closes the row");
        let row = store
            .inspect_latest_ownership_by_artifact(&scope, &sha256)
            .await
            .expect("read the row")
            .expect("the row stays in the store");
        assert_eq!(row.stop_reason.as_deref(), Some("in_process_runtime_ended"));

        let report = runner.run().await.expect("startup recovery");
        assert_eq!(report.sessions_resumed.len(), 1, "{report:?}");
        assert_eq!(
            resume_effects(&storage, session_id, &session_run_id).await.0,
            "RETRY_SCHEDULED"
        );
        assert!(kill_spy.killed().is_empty(), "there is no process to kill");
        assert!(matches!(
            drain_and_join_ledger_writer(&ledger, writer, Duration::from_secs(10)).await,
            LedgerDrainJoinOutcome::Flushed
        ));
        drop(next);
    }

    /// The statements of this module are inline, so its source is read: a statement that is
    /// added without the exact scope fails here until it is judged and named below.
    #[test]
    fn every_restart_resume_statement_binds_all_five_scope_fields() {
        const FIELDS: [&str; 5] = [
            "owner_account_id",
            "actor_principal_id",
            "authenticated_session_id",
            "access_space_id",
            "workspace_id",
        ];
        // Reads without the exact scope, each deliberate: the ledger sequence is global, an open
        // process of any scope must hold its session, and a decision request has no scope fields.
        // Neither has the thread of a decision request. The title of the one that is read holds the
        // session run id of a candidate, which was read with the exact scope and is unique in the
        // queue, and only this module opens such a thread; the subquery looks at that thread alone.
        // The last four look for what the exact scope leaves out: unfinished rows of another sign-in
        // of the same person, and queue rows, checkpoints and events without a complete scope.
        const UNSCOPED: [(&str, usize); 9] = [
            ("FROM kernel_event_ledger WHERE event_sequence > $after_seq", 1),
            ("FROM kernel_process_lifecycle WHERE parent_session_id = $session_run_id", 2),
            ("FROM role_mailbox_message WHERE message_type = 'decision_request'", 1),
            ("FROM role_mailbox_thread WHERE linked_record_id = $linked_record_id AND title = $title", 1),
            ("FROM role_mailbox_message WHERE thread_id = $parent.id", 1),
            ("FROM kernel_session_queue WHERE state IN $states AND owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id AND access_space_id = $access_space_id AND workspace_id = $workspace_id AND authenticated_session_id >= '' AND authenticated_session_id != $authenticated_session_id", 1),
            ("FROM kernel_session_queue WHERE state IN $states AND (owner_account_id = NONE OR actor_principal_id = NONE OR authenticated_session_id = NONE OR access_space_id = NONE OR workspace_id = NONE) AND owner_account_id IN [NONE, $owner_account_id] AND actor_principal_id IN [NONE, $actor_principal_id] AND access_space_id IN [NONE, $access_space_id] AND workspace_id IN [NONE, $workspace_id]", 1),
            ("FROM kernel_session_checkpoint WHERE session_id = $session_id AND state_kind != 'recovery_failed' AND (owner_account_id = NONE OR actor_principal_id = NONE OR authenticated_session_id = NONE OR access_space_id = NONE OR workspace_id = NONE) AND ($usable_since = NONE OR created_at_utc >= $usable_since)", 1),
            ("FROM kernel_event_ledger WHERE session_run_id = $session_run_id AND event_sequence > $after_seq AND (owner_account_id = NONE OR actor_principal_id = NONE OR authenticated_session_id = NONE OR access_space_id = NONE OR workspace_id = NONE)", 1),
        ];
        // Claims of the idempotency ledger, whose rows are keyed by session and event.
        const UNSCOPED_CLAIMS: [&str; 2] = ["CREATE $queue_claim", "CREATE $checkpoint_claim"];

        let source = include_str!("restart_resume.rs").replace("\r\n", "\n");
        let production = source
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("production source section")
            .0
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .filter(|line| !line.trim_start().starts_with("--"))
            .map(|line| line.trim_end_matches('\\'))
            .collect::<Vec<_>>()
            .join(" ");
        let production = production.split_whitespace().collect::<Vec<_>>().join(" ");
        let predicate = FIELDS.map(|field| format!("{field} = ${field}")).join(" AND ");

        let mut scoped = 0;
        let mut unscoped = [0; UNSCOPED.len()];
        for keyword in ["FROM ", "UPDATE ", "DELETE ", "UPSERT ", "INSERT ", "RELATE "] {
            for (start, _) in production.match_indices(keyword) {
                let statement = production[start..].split(';').next().unwrap_or_default();
                if statement.contains(&predicate) {
                    scoped += 1;
                    continue;
                }
                let known = UNSCOPED
                    .iter()
                    .position(|(known, _)| statement.starts_with(*known))
                    .unwrap_or_else(|| panic!("statement without the exact scope: {statement}"));
                unscoped[known] += 1;
            }
        }
        assert_eq!(scoped, 8, "every scoped read and update keeps its five predicates");
        assert_eq!(unscoped, UNSCOPED.map(|(_, count)| count));

        let mut stamped = 0;
        for (start, _) in production.match_indices("CREATE ") {
            let content = production[start..].split('}').next().unwrap_or_default();
            if UNSCOPED_CLAIMS.iter().any(|claim| content.starts_with(*claim)) {
                continue;
            }
            for field in FIELDS {
                assert!(
                    content.contains(&format!("{field}: ${field}")),
                    "record without {field}: {content}"
                );
            }
            stamped += 1;
        }
        assert_eq!(stamped, 3, "the report and both checkpoints carry their scope");
    }

    /// MT-172 startup reclaim order: the shown reason follows what the automatic paths can
    /// close; one row that they cannot close decides for the whole session.
    #[test]
    fn mt172_hold_reason_follows_what_can_be_closed() {
        let row = |stop_reason: Option<&str>, adapter: Option<&str>, workspace: &str| {
            OpenProcessRow {
                os_pid: None,
                metadata: json!({}),
                stop_reason: stop_reason.map(str::to_owned),
                sandbox_adapter_id: adapter.map(str::to_owned),
                owner_account_id: Some("account".to_owned()),
                actor_principal_id: Some("actor".to_owned()),
                authenticated_session_id: Some("session".to_owned()),
                access_space_id: Some("space".to_owned()),
                workspace_id: Some(workspace.to_owned()),
                owner_runtime_instance_id: Some(Uuid::now_v7()),
                owner_host_scope_id: Some("host".to_owned()),
                owner_lease_schema_id: Some(EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned()),
                owner_lease_protocol: Some(EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned()),
                owner_lease_address: Some("127.0.0.1".to_owned()),
                owner_lease_port: Some(1),
            }
        };
        let adapter = |stop_reason| row(stop_reason, Some("adapter"), "one");
        let in_process = |stop_reason| {
            let mut row = row(stop_reason, None, "one");
            row.metadata = json!({ "lifecycle_kind": "in_process_cloud_session" });
            row
        };
        let mut other_scope = in_process(None);
        other_scope.workspace_id = Some("two".to_owned());
        let mut unscoped_in_process = in_process(None);
        unscoped_in_process.workspace_id = None;
        let mut ownerless = adapter(None);
        ownerless.owner_runtime_instance_id = None;
        let mut unscoped = adapter(None);
        unscoped.owner_account_id = None;
        let waiting = HoldReason::WaitingForReclaim;
        let unclosable = HoldReason::CannotBeClosedAutomatically;

        assert_eq!(OpenProcessHold::from_open_rows(&[]), None);
        for (case, second, reason) in [
            ("unclaimed", adapter(None), waiting),
            ("claimed", adapter(Some("reclaim_claimed")), waiting),
            ("unknown stop reason", adapter(Some("other")), unclosable),
            ("in-process", in_process(None), waiting),
            ("in-process, second scope", other_scope, waiting),
            ("in-process, partial scope", unscoped_in_process, unclosable),
            ("in-process, unknown stop reason", in_process(Some("other")), unclosable),
            ("no adapter", row(None, None, "one"), unclosable),
            ("second scope", row(None, Some("adapter"), "two"), unclosable),
            ("no owner", ownerless, unclosable),
            ("partial scope", unscoped, unclosable),
        ] {
            assert_eq!(
                OpenProcessHold::from_open_rows(&[adapter(None), second]),
                Some(OpenProcessHold {
                    open_rows: 2,
                    reason
                }),
                "{case}"
            );
        }
    }

    /// MT-172 startup reclaim order: a row that no automatic path can close holds the
    /// session at every start, asks the operator once, and does not hide a later real failure.
    #[tokio::test]
    async fn mt172_unclosable_process_row_holds_session_and_asks_the_operator_once() {
        async fn decision_bodies(storage: &SurrealStorage, session_run_id: &str) -> Vec<Value> {
            let session_run_id = session_run_id.to_owned();
            storage
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .query_values(
                                "SELECT VALUE body FROM role_mailbox_message \
                                 WHERE message_type = 'decision_request' \
                                 AND body.session_run_id = $session_run_id;",
                                RetryBindings { session_run_id },
                            )
                            .await
                    })
                })
                .await
                .expect("read operator requests")
        }

        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let storage = open(&directory.path().join("store")).await;
        let session_id = Uuid::now_v7();
        let session_run_id = format!("SR-{session_id}");
        seed_initial_crash(&storage, session_id, Uuid::now_v7(), Uuid::now_v7()).await;
        // A partial scope: neither the unscoped nor the scoped claim may take this row.
        let foreign_account = Uuid::now_v7().to_string();
        mutate_queue_row(
            &storage,
            "UPDATE kernel_process_lifecycle SET owner_account_id = $value WHERE parent_session_id = $session_run_id;",
            &session_run_id,
            &foreign_account,
        )
        .await;
        let kill = Arc::new(RecordingStartupKill::default());
        let runner = test_runner(storage.clone(), Arc::clone(&kill));
        for requests_in_report in [1, 0] {
            let report = runner.run().await.expect("a hold does not stop startup");
            assert_eq!(report.sessions_examined, 1);
            assert!(report.sessions_resumed.is_empty());
            assert_eq!(
                held_session_reasons(&report),
                ["cannot_be_closed_automatically: 1 open process rows; this run does not resume the session, a later start in the same signed-in session does after their STOP"]
            );
            assert_eq!(report.operator_decision_requests.len(), requests_in_report);
            let (state, checkpoints, claims) =
                resume_effects(&storage, session_id, &session_run_id).await;
            assert_eq!((state.as_str(), checkpoints, claims), ("RUNNING", 0, 0));
            let bodies = decision_bodies(&storage, &session_run_id).await;
            assert_eq!(bodies.len(), 1, "one request, however often the program starts");
            assert_eq!(bodies[0]["hold_reason"], "cannot_be_closed_automatically");
            let text = bodies[0].to_string();
            assert!(!text.contains("failed"), "a hold is not a failed recovery: {text}");
            assert!(!text.contains(&foreign_account), "no id of another scope");
        }
        assert!(kill.killed().is_empty());

        // The row is closed and the checkpoint is gone: a real failure has its own request.
        mutate_queue_row(
            &storage,
            "UPDATE kernel_process_lifecycle SET stopped_at = time::now(), stop_reason = $value WHERE parent_session_id = $session_run_id;",
            &session_run_id,
            "fixture-closed",
        )
        .await;
        mutate_queue_row(
            &storage,
            "DELETE kernel_session_checkpoint RETURN BEFORE;",
            &session_run_id,
            "",
        )
        .await;
        let report = runner.run().await.expect("record the real failure");
        assert!(held_session_reasons(&report).is_empty());
        assert_eq!(report.sessions_recovery_failed[0].1, ResumeError::NoCheckpoint);
        let bodies = decision_bodies(&storage, &session_run_id).await;
        assert_eq!(bodies.len(), 2);
        assert_eq!(
            bodies.iter().filter(|body| body.get("resume_error").is_some()).count(),
            1
        );
        drop(runner);
        storage.shutdown().await.expect("close unclosable-row store");
    }

    /// MT-172 patch 193: a checkpoint or a later event without a complete scope is left out by the
    /// scoped reads. The session is then held, not resumed from an old state and not failed.
    #[tokio::test]
    async fn mt172_session_with_records_without_scope_is_held_and_named() {
        #[derive(SurrealValue)]
        struct EventBindings {
            record: surrealdb::types::RecordId,
            event_id: String,
            event_sequence: i64,
            session_run_id: String,
            owner_account_id: Option<String>,
            actor_principal_id: Option<String>,
            authenticated_session_id: Option<String>,
            access_space_id: Option<String>,
            workspace_id: Option<String>,
        }

        async fn seed_event(
            storage: &SurrealStorage,
            session_run_id: &str,
            event_sequence: i64,
            scope: Option<ReclaimResourceScope>,
        ) {
            let event_id = format!("KE-{}", Uuid::now_v7());
            let field = |read: fn(&ReclaimResourceScope) -> String| scope.as_ref().map(read);
            let bindings = EventBindings {
                record: surrealdb::types::RecordId::new("kernel_event_ledger", event_id.clone()),
                event_id,
                event_sequence,
                session_run_id: session_run_id.to_owned(),
                owner_account_id: field(|scope| scope.account_uuid.to_string()),
                actor_principal_id: field(|scope| scope.actor_uuid.to_string()),
                authenticated_session_id: field(|scope| scope.session_uuid.to_string()),
                access_space_id: field(|scope| scope.access_space_uuid.to_string()),
                workspace_id: field(|scope| scope.workspace_id.clone()),
            };
            storage
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .execute_returning(
                                "CREATE $record CONTENT { \
                                 event_id: $event_id, event_sequence: $event_sequence, \
                                 event_version: 'kernel_event_v1', \
                                 kernel_task_run_id: 'KTR-MT137-RESTART', \
                                 session_run_id: $session_run_id, aggregate_type: 'session_run', \
                                 aggregate_id: $session_run_id, idempotency_key: $event_id, \
                                 event_type: 'MODEL_RESPONSE_RECORDED', actor_kind: 'session_broker', \
                                 actor_id: 'mt172-restart-proof', payload_hash: string::repeat('0', 64), \
                                 source_component: 'restart_resume_tests', payload: { by: 5 }, \
                                 wsids: [], owner_account_id: $owner_account_id, \
                                 actor_principal_id: $actor_principal_id, \
                                 authenticated_session_id: $authenticated_session_id, \
                                 access_space_id: $access_space_id, workspace_id: $workspace_id, \
                                 created_at: time::now() };",
                                bindings,
                            )
                            .await
                    })
                })
                .await
                .expect("seed a ledger event");
        }

        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let storage = open(&directory.path().join("store")).await;
        let runner = test_runner(storage.clone(), Arc::new(RecordingStartupKill::default()));
        let sessions: [Uuid; 5] = std::array::from_fn(|_| Uuid::now_v7());
        for session_id in sessions {
            seed_running_session(&storage, test_scope(), session_id, Uuid::now_v7()).await;
        }
        let run_ids = sessions.map(|session_id| format!("SR-{session_id}"));
        let [later_event, only_checkpoint, second_checkpoint, healthy, no_checkpoint] = &run_ids;

        let next = 1 + runner
            .load_global_sequences_through(0, i64::MAX)
            .await
            .expect("read the stored event numbers")
            .last()
            .copied()
            .unwrap_or(0);
        seed_event(&storage, later_event, next, None).await;
        seed_event(&storage, healthy, next + 1, Some(test_scope())).await;
        for (statement, run_id, session_id) in [
            (
                "UPDATE kernel_session_checkpoint SET workspace_id = NONE WHERE session_id = <uuid>$value;",
                only_checkpoint,
                sessions[1],
            ),
            (
                "DELETE kernel_session_checkpoint WHERE session_id = <uuid>$value RETURN BEFORE;",
                no_checkpoint,
                sessions[4],
            ),
        ] {
            mutate_queue_row(&storage, statement, run_id, &session_id.to_string()).await;
        }
        mutate_queue_row(
            &storage,
            "CREATE type::record('kernel_session_checkpoint', $value) CONTENT { \
             checkpoint_id: <uuid>$value, model_session_id: <uuid>$value, \
             session_id: <uuid>string::replace($session_run_id, 'SR-', ''), \
             last_event_ledger_seq: 0, compact_state: { counter: 9 }, state_kind: 'periodic', \
             pending_artifacts: [], created_at_utc: time::now(), created_by_process: 137, \
             schema_version: 1 };",
            second_checkpoint,
            &Uuid::now_v7().to_string(),
        )
        .await;

        let held = |run_id: &String, checkpoints, events| IncompleteSessionRecords {
            session_run_id: run_id.clone(),
            checkpoints,
            events,
        };
        let expected = [
            held(later_event, 0, 1),
            held(only_checkpoint, 1, 0),
            held(second_checkpoint, 1, 0),
        ];
        // The held sessions are examined again at every start; the other two are finished by the first.
        for (examined, finished) in [(5, 1), (3, 0)] {
            let report = runner.run().await.expect("a hold does not stop startup");
            assert_eq!(report.sessions_examined, examined);
            assert_eq!(report.sessions_resumed.len(), finished, "{report:?}");
            assert_eq!(
                report.sessions_recovery_failed.len(),
                finished,
                "{report:?}"
            );
            if finished == 1 {
                assert_eq!(report.sessions_resumed[0].session_id, sessions[3]);
                assert_eq!(report.sessions_resumed[0].events_applied, 1);
                assert_eq!(
                    report.sessions_recovery_failed[0],
                    (sessions[4], ResumeError::NoCheckpoint)
                );
            }
            let left_open = runner.sessions_left_open();
            assert_eq!(
                left_open.incomplete_records.len(),
                expected.len(),
                "{left_open:?}"
            );
            for expected in &expected {
                assert!(
                    left_open.incomplete_records.contains(expected),
                    "{left_open:?}"
                );
            }
            for index in 0..3 {
                assert_eq!(
                    resume_effects(&storage, sessions[index], &run_ids[index]).await,
                    ("RUNNING".to_owned(), 0, 0),
                    "nothing of a held session is written"
                );
            }
        }
        drop(runner);
        storage
            .shutdown()
            .await
            .expect("close incomplete-records store");
    }

    /// MT-172 patch 193: an unattributed checkpoint that is older than the usable one changes no
    /// replay, so it does not hold the session. The newer one is in the test above.
    #[tokio::test]
    async fn mt172_an_older_checkpoint_without_scope_does_not_hold_the_session() {
        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let storage = open(&directory.path().join("store")).await;
        let runner = test_runner(storage.clone(), Arc::new(RecordingStartupKill::default()));
        let session_id = Uuid::now_v7();
        let session_run_id = format!("SR-{session_id}");
        seed_running_session(&storage, test_scope(), session_id, Uuid::now_v7()).await;
        mutate_queue_row(
            &storage,
            "CREATE type::record('kernel_session_checkpoint', $value) CONTENT { \
             checkpoint_id: <uuid>$value, model_session_id: <uuid>$value, \
             session_id: <uuid>string::replace($session_run_id, 'SR-', ''), \
             last_event_ledger_seq: 0, compact_state: { counter: 9 }, state_kind: 'periodic', \
             pending_artifacts: [], created_at_utc: time::now() - 1h, created_by_process: 137, \
             schema_version: 1 };",
            &session_run_id,
            &Uuid::now_v7().to_string(),
        )
        .await;

        let report = runner.run().await.expect("startup recovery");
        assert_eq!(report.sessions_resumed.len(), 1, "{report:?}");
        assert_eq!(report.sessions_resumed[0].session_id, session_id);
        assert_eq!(runner.sessions_left_open(), SessionsLeftOpen::default());
        assert_eq!(
            resume_effects(&storage, session_id, &session_run_id)
                .await
                .0,
            "RETRY_SCHEDULED"
        );
        drop(runner);
        storage
            .shutdown()
            .await
            .expect("close older-checkpoint store");
    }

    /// MT-172 patch 193: unfinished sessions of another sign-in of the same person are named and
    /// not touched; those of anybody or anywhere else are not even counted.
    #[tokio::test]
    async fn mt172_sessions_of_another_sign_in_are_named_and_not_touched() {
        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let storage = open(&directory.path().join("store")).await;
        let runner = test_runner(storage.clone(), Arc::new(RecordingStartupKill::default()));
        let own = Uuid::now_v7();
        seed_running_session(&storage, test_scope(), own, Uuid::now_v7()).await;

        let other = Uuid::from_u128(13799);
        let changes: [fn(&mut ReclaimResourceScope, Uuid); 5] = [
            |scope, other| scope.session_uuid = other,
            |scope, other| scope.account_uuid = other,
            |scope, other| scope.actor_uuid = other,
            |scope, other| scope.access_space_uuid = other,
            |scope, other| scope.workspace_id = other.to_string(),
        ];
        let mut foreign = Vec::new();
        for change in changes {
            let mut scope = test_scope();
            // Every foreign row also has another sign-in, as a real one would.
            scope.session_uuid = other;
            change(&mut scope, other);
            let session_id = Uuid::now_v7();
            seed_running_session(&storage, scope, session_id, Uuid::now_v7()).await;
            foreign.push((session_id, format!("SR-{session_id}")));
        }
        let mut other_sign_in = test_scope();
        other_sign_in.session_uuid = other;
        let finished = Uuid::now_v7();
        let finished_run_id = format!("SR-{finished}");
        seed_running_session(&storage, other_sign_in, finished, Uuid::now_v7()).await;
        mutate_queue_row(
            &storage,
            "UPDATE kernel_session_queue SET state = $value WHERE session_run_id = $session_run_id;",
            &finished_run_id,
            "FAILED",
        )
        .await;
        let unscoped = Uuid::now_v7();
        let unscoped_run_id = format!("SR-{unscoped}");
        seed_running_session(&storage, test_scope(), unscoped, Uuid::now_v7()).await;
        mutate_queue_row(
            &storage,
            "UPDATE kernel_session_queue SET authenticated_session_id = NONE WHERE session_run_id = $session_run_id;",
            &unscoped_run_id,
            "",
        )
        .await;
        foreign.push((unscoped, unscoped_run_id));
        // Incomplete as well: another sign-in is no contradiction and counts, another account,
        // principal, access space or workspace does.
        let changes: [fn(&mut ReclaimResourceScope, Uuid); 5] = [
            |scope, other| scope.session_uuid = other,
            |scope, other| scope.account_uuid = other,
            |scope, other| scope.actor_uuid = other,
            |scope, other| scope.access_space_uuid = other,
            |scope, other| scope.workspace_id = other.to_string(),
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut scope = test_scope();
            change(&mut scope, other);
            let session_id = Uuid::now_v7();
            let session_run_id = format!("SR-{session_id}");
            seed_running_session(&storage, scope, session_id, Uuid::now_v7()).await;
            let clear = if index == 0 {
                "UPDATE kernel_session_queue SET workspace_id = NONE WHERE session_run_id = $session_run_id;"
            } else {
                "UPDATE kernel_session_queue SET authenticated_session_id = NONE WHERE session_run_id = $session_run_id;"
            };
            mutate_queue_row(&storage, clear, &session_run_id, "").await;
            foreign.push((session_id, session_run_id));
        }

        let report = runner.run().await.expect("startup recovery");
        assert_eq!(report.sessions_examined, 1);
        assert_eq!(report.sessions_resumed.len(), 1, "{report:?}");
        assert_eq!(report.sessions_resumed[0].session_id, own);
        assert_eq!(
            runner.sessions_left_open(),
            SessionsLeftOpen {
                incomplete_records: Vec::new(),
                other_sign_in: vec![foreign[0].1.clone()],
                without_scope: 2,
            }
        );
        for (session_id, session_run_id) in &foreign {
            assert_eq!(
                resume_effects(&storage, *session_id, session_run_id).await,
                ("RUNNING".to_owned(), 0, 0)
            );
        }
        drop(runner);
        storage.shutdown().await.expect("close other-sign-in store");
    }

    #[tokio::test]
    async fn mt137_same_session_second_crash_is_recovered_after_store_reopen() {
        let directory = tempfile::tempdir().expect("temporary restart-resume root");
        let path = directory.path().join("store");
        let session_id = Uuid::now_v7();
        let model_session_id = Uuid::now_v7();
        let session_run_id = format!("SR-{session_id}");
        let first_process_id = Uuid::now_v7();
        let second_process_id = Uuid::now_v7();

        let seeded = open(&path).await;
        seed_initial_crash(&seeded, session_id, model_session_id, first_process_id).await;
        let precrash_store = SurrealProcessLedgerStore::new(seeded.clone());
        let precrash_claim = precrash_store
            .active_processes_for_session_at_with_owner(&session_run_id, Utc::now(), Uuid::nil())
            .await
            .expect("persist first reclaim claim before simulated crash");
        assert_eq!(precrash_claim.len(), 1);
        seeded.shutdown().await.expect("close seeded store");
        drop(precrash_store);
        drop(seeded);

        let first_reopen = open(&path).await;
        let kill_spy = Arc::new(RecordingStartupKill::default());
        let first_runner = test_runner(first_reopen.clone(), Arc::clone(&kill_spy));
        let first_attempt = first_runner
            .load_candidates()
            .await
            .expect("load first crash candidate")
            .pop()
            .expect("first crash candidate exists");
        let first_checkpoint = first_attempt
            .checkpoint
            .clone()
            .expect("first attempt has checkpoint");
        let first_report = first_runner.run().await.expect("recover first crash");
        assert_eq!(first_report.sessions_examined, 1);
        assert_eq!(first_report.sessions_resumed.len(), 1);
        assert_eq!(first_report.orphan_reclaims[0].processes_reclaimed, 1);
        assert_eq!(
            kill_spy.killed(),
            vec![first_process_id],
            "startup must invoke the real kill seam before terminal STOP"
        );
        assert_eq!(
            first_runner
                .reclaim_orphans(&first_attempt)
                .await
                .expect("replay first orphan reclaim"),
            0,
            "the same crash-attempt claim must deduplicate"
        );
        assert_eq!(
            first_runner
                .resume_candidate(
                    &first_attempt,
                    &first_checkpoint,
                    &first_checkpoint.compact_state,
                    first_checkpoint.last_event_ledger_seq,
                )
                .await
                .expect("replay first resume transaction"),
            ResumeCandidateOutcome::AlreadyApplied,
            "the same crash-attempt resume must be a no-op"
        );
        drop(first_runner);
        first_reopen
            .shutdown()
            .await
            .expect("close first recovery store");
        drop(first_reopen);

        let retry_store = open(&path).await;
        seed_retry_crash(&retry_store, &session_run_id, second_process_id).await;
        let retry_process_store = SurrealProcessLedgerStore::new(retry_store.clone());
        let retry_precrash_claim = retry_process_store
            .active_processes_for_session_at_with_owner(&session_run_id, Utc::now(), Uuid::nil())
            .await
            .expect("persist retry reclaim claim before simulated crash");
        assert_eq!(retry_precrash_claim.len(), 1);
        retry_store
            .shutdown()
            .await
            .expect("close retried crashed store");
        drop(retry_process_store);
        drop(retry_store);

        let second_reopen = open(&path).await;
        let second_runner = test_runner(second_reopen.clone(), Arc::clone(&kill_spy));
        let second_report = second_runner.run().await.expect("recover second crash");
        assert_eq!(second_report.sessions_examined, 1);
        assert_eq!(second_report.sessions_resumed.len(), 1);
        assert_eq!(second_report.sessions_resumed[0].final_seq, 0);
        assert_eq!(second_report.orphan_reclaims[0].processes_reclaimed, 1);
        assert_eq!(
            kill_spy.killed(),
            vec![first_process_id, second_process_id],
            "each crashed attempt must be killed exactly once before terminalization"
        );

        let session_run_id_for_read = session_run_id.clone();
        let (queue, checkpoints, processes, reports): (
            TestQueueRow,
            Vec<TestCheckpointEffect>,
            Vec<TestProcessEffect>,
            Vec<Uuid>,
        ) = second_reopen
            .with_data_operation(move |database| {
                Box::pin(async move {
                    let queue = database
                        .query_first(
                            "SELECT session_run_id, kernel_task_run_id, adapter_id, state, \
                             claimed_by, lease_expires_at, attempt_count, available_at, \
                             created_at, updated_at FROM kernel_session_queue \
                             WHERE session_run_id = $session_run_id LIMIT 1;",
                            RetryBindings {
                                session_run_id: session_run_id_for_read.clone(),
                            },
                        )
                        .await?
                        .expect("queue row survives recovery");
                    let checkpoints = database
                        .query_values(
                            "SELECT checkpoint_id, last_event_ledger_seq, state_kind \
                             FROM kernel_session_checkpoint WHERE session_id = $session_id;",
                            TestSessionBindings { session_id },
                        )
                        .await?;
                    let processes = database
                        .query_values(
                            "SELECT process_uuid, stopped_at, exit_code, stop_reason \
                             FROM kernel_process_lifecycle \
                             WHERE parent_session_id = $session_run_id;",
                            RetryBindings {
                                session_run_id: session_run_id_for_read,
                            },
                        )
                        .await?;
                    let reports = database
                        .query_values(
                            "SELECT VALUE report_id FROM kernel_restart_resume_report;",
                            EmptyBindings {},
                        )
                        .await?;
                    Ok((queue, checkpoints, processes, reports))
                })
            })
            .await
            .expect("read durable restart effects");

        assert_eq!(queue.state, "RETRY_SCHEDULED");
        assert_eq!(queue.attempt_count, 2);
        assert!(queue.claimed_by.is_none());
        assert!(queue.lease_expires_at.is_none());
        assert_eq!(checkpoints.len(), 3);
        assert_eq!(
            checkpoints
                .iter()
                .map(|checkpoint| checkpoint.checkpoint_id)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
        assert_eq!(
            checkpoints
                .iter()
                .filter(|checkpoint| checkpoint.state_kind == "post_failure")
                .count(),
            2
        );
        assert!(checkpoints
            .iter()
            .all(|checkpoint| checkpoint.last_event_ledger_seq == 0));
        assert_eq!(processes.len(), 2);
        assert!(processes.iter().any(|process| {
            process.process_uuid == first_process_id
                && process.stopped_at.is_some()
                && process.exit_code == Some(-1)
                && process.stop_reason.as_deref() == Some("reclaim")
        }));
        assert!(processes.iter().any(|process| {
            process.process_uuid == second_process_id
                && process.stopped_at.is_some()
                && process.exit_code == Some(-1)
                && process.stop_reason.as_deref() == Some("reclaim")
        }));
        assert_eq!(reports.len(), 2);
        assert!(reports.contains(&first_report.report_id));
        assert!(reports.contains(&second_report.report_id));

        drop(second_runner);
        second_reopen
            .shutdown()
            .await
            .expect("close second recovery store");
    }
}
