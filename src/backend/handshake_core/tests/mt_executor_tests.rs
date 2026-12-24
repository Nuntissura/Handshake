//! WP-KERNEL-004 cluster X.2 (MT-184..MT-189) integration tests.

use async_trait::async_trait;
use handshake_core::mt_executor::{
    cancellation::{MtCancellationReason, MtCanceller},
    executor::{
        MicroTaskExecutor, MtCoderError, MtCoderHandle, MtExecutionContext,
        MtExecutorTerminalOutcome, MtIterationOutcome, MtIterationResult,
    },
    job::{EscalationTier, MicroTaskJob, MicroTaskJobState},
    loop_control::{MtLoopControl, MtLoopControlBudget, MtLoopState},
    outcome::{
        EscalationDecision, EscalationMailboxPoster, EscalationRouter, MtOutcome, MtOutcomeError,
        MtOutcomeKind, MtOutcomeRecorder,
    },
    scheduler::{FairScheduler, StarvationConfig, StarvationGuard},
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// The one owner of every job in this file.
fn queue_owner() -> handshake_core::process_ledger::ReclaimResourceScope {
    handshake_core::process_ledger::ReclaimResourceScope {
        account_uuid: Uuid::from_u128(0x0172_0001),
        actor_uuid: Uuid::from_u128(0x0172_0002),
        session_uuid: Uuid::from_u128(0x0172_0003),
        workspace_id: "workspace-mt-queue-tests".to_string(),
        access_space_uuid: Uuid::from_u128(0x0172_0004),
    }
}

#[test]
fn mt_184_escalation_chain_monotonic() {
    let mut t = EscalationTier::T7B;
    let mut steps = 0;
    while let Some(n) = t.next() {
        t = n;
        steps += 1;
    }
    assert_eq!(steps, 5);
    assert!(EscalationTier::HardGate.next().is_none());
}

#[test]
fn mt_185_loop_budget_enforced() {
    let mut job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    job.iteration_n = 6;
    let res = MtLoopControl::record_checkpoint(
        &job,
        MtLoopState::WaitingForVerifier,
        "ok".to_string(),
        vec![],
        &MtLoopControlBudget::default(),
        vec![],
        Uuid::now_v7(),
    );
    assert!(res.is_err());
}

#[test]
fn mt_186_cooperative_cancellation_idempotent() {
    let c = MtCanceller::new();
    let id = handshake_core::mt_executor::job::MicroTaskJobId::new_v7();
    let token = c.register(id);
    assert!(!token.is_cancelled());
    let r1 = c.request_cooperative(id, MtCancellationReason::SessionShutdown);
    let r2 = c.request_cooperative(id, MtCancellationReason::SessionShutdown);
    assert!(r1);
    assert!(!r2);
    assert!(token.is_cancelled());
}

#[test]
fn mt_187_starvation_guard_emits_once() {
    let g = StarvationGuard::new(StarvationConfig {
        starvation_threshold_secs: 60,
        ..StarvationConfig::default()
    });
    let mut job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    job.created_at_utc = chrono::Utc::now() - chrono::Duration::seconds(120);
    let s1 = g.check(&job, chrono::Utc::now());
    let s2 = g.check(&job, chrono::Utc::now());
    assert!(s1.is_some());
    assert!(s2.is_none());
}

#[test]
fn mt_187_fair_scheduler_picks_old_high_tier() {
    let s = FairScheduler::new(StarvationConfig::default());
    let mut fresh = MicroTaskJob::queue("W-fresh", "M", PathBuf::from("a.json"), 6, vec![]);
    fresh.escalation_tier = EscalationTier::T7B;
    let mut old = MicroTaskJob::queue("W-old", "M", PathBuf::from("a.json"), 6, vec![]);
    old.escalation_tier = EscalationTier::T32B;
    old.created_at_utc = chrono::Utc::now() - chrono::Duration::minutes(5);
    let cands = vec![fresh, old];
    let pick = s
        .pick_next(&cands, chrono::Utc::now(), &HashMap::new())
        .unwrap();
    assert_eq!(pick.wp_id, "W-old");
}

#[test]
fn mt_188_success_emits_distillation_candidate() {
    let job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    let (rec, cand) = MtOutcomeRecorder::record(
        &job,
        MtOutcome {
            outcome_kind: MtOutcomeKind::Success,
            completion_signal: None,
            run_ledger_ref: None,
            evidence_pointers: vec![],
        },
        Uuid::now_v7(),
    );
    assert!(cand.is_some());
    assert_eq!(rec.outcome_kind, MtOutcomeKind::Success);
}

#[test]
fn mt_188_escalation_router_hardgates_at_t32b_exhaustion() {
    let mut job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    job.escalation_tier = EscalationTier::T32B;
    let r = EscalationRouter::default();
    let d = r.route(&job, 3);
    assert!(matches!(d, EscalationDecision::HardGate { .. }));
}

struct StubSuccessCoder;
#[async_trait]
impl MtCoderHandle for StubSuccessCoder {
    async fn execute(&self, _ctx: MtExecutionContext) -> Result<MtIterationResult, MtCoderError> {
        Ok(MtIterationResult {
            outcome: MtIterationOutcome::Success {
                summary: "done".to_string(),
            },
            evidence_pointers: vec![],
        })
    }
}

struct StubAlwaysFailCoder;
#[async_trait]
impl MtCoderHandle for StubAlwaysFailCoder {
    async fn execute(&self, _ctx: MtExecutionContext) -> Result<MtIterationResult, MtCoderError> {
        Ok(MtIterationResult {
            outcome: MtIterationOutcome::Failure {
                reason: "repeatable failure".to_string(),
            },
            evidence_pointers: vec![],
        })
    }
}

#[derive(Default)]
struct CapturingMailboxPoster {
    posts: Mutex<Vec<String>>,
}

#[async_trait]
impl EscalationMailboxPoster for CapturingMailboxPoster {
    async fn post_micro_task_escalation(
        &self,
        _thread_id: Uuid,
        job: &MicroTaskJob,
        from_tier: EscalationTier,
        to_tier: EscalationTier,
        reason: String,
    ) -> Result<Uuid, MtOutcomeError> {
        self.posts.lock().unwrap().push(format!(
            "micro_task_escalation:{}:{}:{:?}->{:?}:{}",
            job.wp_id, job.mt_id, from_tier, to_tier, reason
        ));
        Ok(Uuid::now_v7())
    }

    async fn post_hardgate_decision_request(
        &self,
        _thread_id: Uuid,
        job: &MicroTaskJob,
        reason: String,
    ) -> Result<Uuid, MtOutcomeError> {
        self.posts.lock().unwrap().push(format!(
            "decision_request:{}:{}:{}",
            job.wp_id, job.mt_id, reason
        ));
        Ok(Uuid::now_v7())
    }
}

#[tokio::test]
async fn mt_189_happy_path_executor() {
    let exec = MicroTaskExecutor::new(
        Arc::new(MtCanceller::new()),
        MtLoopControlBudget::default(),
        EscalationRouter::default(),
    );
    let job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    let outcome = exec
        .run_job(job, Arc::new(StubSuccessCoder), Uuid::now_v7())
        .await;
    assert!(matches!(
        outcome,
        handshake_core::mt_executor::executor::MtExecutorTerminalOutcome::Completed { .. }
    ));
}

#[tokio::test]
async fn mt_188_executor_uses_mt185_failure_budget_for_escalation() {
    let exec = MicroTaskExecutor::new(
        Arc::new(MtCanceller::new()),
        MtLoopControlBudget {
            max_consecutive_failures: 1,
            max_iterations: 6,
            ..MtLoopControlBudget::default()
        },
        EscalationRouter {
            max_failures_per_tier: 99,
            ..EscalationRouter::default()
        },
    );
    let job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    let outcome = exec
        .run_job(job, Arc::new(StubAlwaysFailCoder), Uuid::now_v7())
        .await;
    match outcome {
        MtExecutorTerminalOutcome::Escalated { new_tier } => {
            assert_eq!(new_tier, EscalationTier::T7BAlt);
        }
        other => panic!("expected budget-driven Escalated, got {:?}", other),
    }
}

#[tokio::test]
async fn mt_188_executor_hardgate_without_mailbox_fails_closed() {
    let exec = MicroTaskExecutor::new(
        Arc::new(MtCanceller::new()),
        MtLoopControlBudget {
            max_consecutive_failures: 1,
            max_iterations: 6,
            ..MtLoopControlBudget::default()
        },
        EscalationRouter::default(),
    );
    let mut job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    job.escalation_tier = EscalationTier::T32B;
    let outcome = exec
        .run_job(job, Arc::new(StubAlwaysFailCoder), Uuid::now_v7())
        .await;
    match outcome {
        MtExecutorTerminalOutcome::Failed { reason } => {
            assert!(
                reason.contains("requires a mailbox_thread_id"),
                "HardGate without mailbox must fail closed with actionable reason, got {reason}"
            );
        }
        other => panic!(
            "expected Failed when HardGate has no mailbox, got {:?}",
            other
        ),
    }
}

#[tokio::test]
async fn mt_188_executor_hardgate_with_mailbox_posts_decision_request() {
    let exec = MicroTaskExecutor::new(
        Arc::new(MtCanceller::new()),
        MtLoopControlBudget {
            max_consecutive_failures: 1,
            max_iterations: 6,
            ..MtLoopControlBudget::default()
        },
        EscalationRouter::default(),
    );
    let mut job = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    job.escalation_tier = EscalationTier::T32B;
    job.mailbox_thread_id = Some(Uuid::now_v7());
    let poster = CapturingMailboxPoster::default();

    let outcome = exec
        .run_job_with_mailbox(job, Arc::new(StubAlwaysFailCoder), Uuid::now_v7(), &poster)
        .await;

    assert!(matches!(
        outcome,
        MtExecutorTerminalOutcome::HardGated { .. }
    ));
    let posts = poster.posts.lock().unwrap();
    assert_eq!(posts.len(), 1);
    assert!(
        posts[0].starts_with("decision_request:W:M:"),
        "HardGate transition must post decision_request before terminal return, got {:?}",
        *posts
    );
}

#[test]
fn mt_184_job_state_default_is_queued() {
    let j = MicroTaskJob::queue("W", "M", PathBuf::from("a.json"), 6, vec![]);
    assert_eq!(j.state, MicroTaskJobState::Queued);
}

// Embedded-store queue proof.

#[tokio::test]
async fn mt_184_queue_atomic_claim() {
    use handshake_core::mt_executor::queue::MicroTaskQueue;
    let backend = handshake_core::storage::tests::embedded_test_backend()
        .await
        .expect("open isolated queue backend");
    handshake_core::storage::tests::seed_signed_in_owner(&backend.storage, &queue_owner()).await;
    let q = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
    let job = MicroTaskJob::queue("W-A", "MT-1", PathBuf::from("a.json"), 6, vec![]);
    q.enqueue(&job).await.unwrap();
    let claimed = q.claim_next(Uuid::now_v7()).await.unwrap();
    assert!(claimed.is_some());
    let again = q.claim_next(Uuid::now_v7()).await.unwrap();
    assert!(again.is_none(), "second claim must find queue empty");
}

// MT-207: who may change the state of a microtask.

async fn mt207_backend() -> handshake_core::storage::tests::EmbeddedTestBackend {
    let backend = handshake_core::storage::tests::embedded_test_backend()
        .await
        .expect("open isolated claim backend");
    handshake_core::storage::tests::seed_signed_in_owner(&backend.storage, &queue_owner()).await;
    backend
}

fn mt207_job() -> MicroTaskJob {
    MicroTaskJob::queue("W-207", "MT-207", PathBuf::from("a.json"), 6, vec![])
}

fn mt207_success() -> MtOutcome {
    MtOutcome {
        outcome_kind: MtOutcomeKind::Success,
        completion_signal: None,
        run_ledger_ref: None,
        evidence_pointers: vec![],
    }
}

#[tokio::test]
async fn mt207_only_the_present_claim_changes_a_job() {
    use handshake_core::mt_executor::{MicroTaskQueue, QueueError, Transition};
    use MicroTaskJobState as S;
    let backend = mt207_backend().await;
    // Two independent clients of one store.
    let a = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
    let b = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
    let job = mt207_job();
    let id = job.job_id;
    a.enqueue(&job).await.unwrap();

    let (session_a, session_b) = (Uuid::now_v7(), Uuid::now_v7());
    assert_eq!(a.claim_next(session_a).await.unwrap(), Some(id));
    let first = a.get_job(id).await.unwrap().unwrap();
    let stale = first.claim().unwrap();

    // The explicit takeover: whoever reads the present claim may put the job back.
    b.update_state(&stale, S::Queued, Some("taken over".to_string()))
        .await
        .unwrap();
    assert_eq!(b.claim_next(session_b).await.unwrap(), Some(id));
    let held = b.get_job(id).await.unwrap().unwrap();
    let current = held.claim().unwrap();

    for target in [S::Running, S::Completed, S::Failed, S::Queued, S::Cancelled] {
        let refused = a.update_state(&stale, target, None).await;
        assert!(
            matches!(refused, Err(QueueError::StaleClaim)),
            "{target:?}: {refused:?}"
        );
    }
    assert!(matches!(
        a.escalate(&stale, EscalationTier::T7BAlt, "late".to_string()).await,
        Err(QueueError::StaleClaim)
    ));
    assert!(matches!(
        MtOutcomeRecorder::persist(&a, &first, mt207_success(), session_a).await,
        Err(MtOutcomeError::ForgedSession { .. })
    ));
    // An earlier attempt of the present session is as stale as another session.
    let mut earlier = current;
    earlier.generation -= 1;
    assert!(matches!(
        b.update_state(&earlier, S::Running, None).await,
        Err(QueueError::StaleClaim)
    ));
    assert_eq!(
        b.get_job(id).await.unwrap().unwrap(),
        held,
        "a refused change writes nothing"
    );

    assert_eq!(
        b.update_state(&current, S::Running, None).await.unwrap(),
        Transition::Applied
    );
    let done = Some("done".to_string());
    assert_eq!(
        b.update_state(&current, S::Completed, done.clone()).await.unwrap(),
        Transition::Applied
    );
    assert_eq!(
        b.update_state(&current, S::Completed, done).await.unwrap(),
        Transition::AlreadyApplied
    );
    assert!(matches!(
        b.update_state(&current, S::Failed, Some("late".to_string())).await,
        Err(QueueError::IllegalTransition { .. })
    ));
    assert_eq!(b.get_state(id).await.unwrap(), Some(S::Completed));
}

#[tokio::test]
async fn mt207_a_dead_lease_moves_nothing_and_the_task_can_still_be_stopped() {
    use handshake_core::mt_executor::{MicroTaskQueue, QueueError, Transition};
    use handshake_core::role_mailbox::RoleId;
    use handshake_core::role_mailbox_v1::{
        ClaimMode, ExecutorKind, LeaseRequest, LinkedRecordKind, ResponseAuthorityScope,
        RoleMailboxRepository, RoleMailboxThread, TakeoverPolicy,
    };
    use MicroTaskJobState as S;
    let backend = mt207_backend().await;
    let queue = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
    let mailbox = RoleMailboxRepository::new(backend.storage.clone());
    let thread = RoleMailboxThread::open(
        "mt-207-lease".to_string(),
        LinkedRecordKind::Mt,
        Some("MT-207".to_string()),
        vec![ExecutorKind::LocalSmallModel],
        ClaimMode::Exclusive,
        TakeoverPolicy::Never,
        ResponseAuthorityScope::LeaseHolder,
    );
    let thread_id = thread.thread_id;
    mailbox.create_thread(thread).await.expect("create thread");

    let mut job = mt207_job();
    job.mailbox_thread_id = Some(thread_id.as_uuid());
    let id = job.job_id;
    queue.enqueue(&job).await.unwrap();
    let session = Uuid::now_v7();
    assert_eq!(queue.claim_next(session).await.unwrap(), Some(id));
    let mut claim = queue.get_job(id).await.unwrap().unwrap().claim().unwrap();

    // No lease yet, named or not.
    assert!(matches!(
        queue.update_state(&claim, S::Running, None).await,
        Err(QueueError::LeaseNotLive)
    ));
    let lease = mailbox
        .acquire_lease(
            thread_id,
            LeaseRequest {
                executor_kind: ExecutorKind::LocalSmallModel,
                role_id: RoleId::Coder,
                session_id: session,
                lease_duration_secs: 60,
            },
        )
        .await
        .expect("acquire lease");
    claim.lease_id = Some(lease.lease_id);
    assert_eq!(
        queue.update_state(&claim, S::Running, None).await.unwrap(),
        Transition::Applied
    );

    mailbox
        .release_lease(lease.lease_id)
        .await
        .expect("release lease");
    for target in [S::Completed, S::Failed] {
        let refused = queue.update_state(&claim, target, None).await;
        assert!(
            matches!(refused, Err(QueueError::LeaseNotLive)),
            "{target:?}: {refused:?}"
        );
    }
    let held = queue.get_job(id).await.unwrap().unwrap();
    assert_eq!(held.state, S::Running, "a dead lease is not a failure");
    assert!(matches!(
        MtOutcomeRecorder::persist(&queue, &held, mt207_success(), session).await,
        Err(MtOutcomeError::LeaseNotLive { .. })
    ));

    // A stop needs no lease, so it works although the worker no longer answers.
    assert_eq!(
        queue
            .update_state(
                &held.claim().unwrap(),
                S::Cancelled,
                Some("stopped".to_string())
            )
            .await
            .unwrap(),
        Transition::Applied
    );
    assert!(matches!(
        queue.update_state(&claim, S::Completed, None).await,
        Err(QueueError::IllegalTransition { .. })
    ));
}

#[tokio::test]
async fn mt207_another_owner_changes_nothing() {
    use handshake_core::mt_executor::{MicroTaskQueue, QueueError};
    let backend = mt207_backend().await;
    let mine = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
    let job = mt207_job();
    let id = job.job_id;
    mine.enqueue(&job).await.unwrap();
    let session = Uuid::now_v7();
    assert_eq!(mine.claim_next(session).await.unwrap(), Some(id));
    let held = mine.get_job(id).await.unwrap().unwrap();
    let claim = held.claim().unwrap();
    let waiting = mt207_job();
    mine.enqueue(&waiting).await.unwrap();

    let mut others = [queue_owner(), queue_owner(), queue_owner(), queue_owner()];
    others[0].account_uuid = Uuid::now_v7();
    others[1].actor_uuid = Uuid::now_v7();
    others[2].access_space_uuid = Uuid::now_v7();
    others[3].workspace_id = "another-workspace".to_string();
    for other in &others {
        // The right claim and attempt, the wrong owner.
        let theirs = MicroTaskQueue::new(backend.storage.clone(), other);
        assert_eq!(theirs.get_job(id).await.unwrap(), None);
        assert_eq!(theirs.claim_next(Uuid::now_v7()).await.unwrap(), None);
        assert!(matches!(
            theirs
                .update_state(&claim, MicroTaskJobState::Running, None)
                .await,
            Err(QueueError::NotFound)
        ));
        assert!(matches!(
            theirs
                .escalate(&claim, EscalationTier::T7BAlt, "other".to_string())
                .await,
            Err(QueueError::NotFound)
        ));
        assert!(matches!(
            theirs
                .cancel_queued(waiting.job_id, 0, "other".to_string())
                .await,
            Err(QueueError::NotFound)
        ));
        assert!(matches!(
            MtOutcomeRecorder::persist(&theirs, &held, mt207_success(), session).await,
            Err(MtOutcomeError::JobNotFound(_))
        ));
    }
    assert_eq!(mine.get_job(id).await.unwrap(), Some(held));
    assert_eq!(
        mine.get_state(waiting.job_id).await.unwrap(),
        Some(MicroTaskJobState::Queued)
    );

    let mut nobody = queue_owner();
    nobody.account_uuid = Uuid::nil();
    assert!(matches!(
        MicroTaskQueue::new(backend.storage.clone(), &nobody)
            .enqueue(&mt207_job())
            .await,
        Err(QueueError::NoOwner)
    ));
}

#[tokio::test]
async fn mt207_a_task_taken_again_records_its_new_outcome() {
    use handshake_core::mt_executor::{MicroTaskQueue, Transition};
    use MicroTaskJobState as S;
    let backend = mt207_backend().await;
    let queue = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
    let job = mt207_job();
    let id = job.job_id;
    queue.enqueue(&job).await.unwrap();

    // The first worker stores its outcome and then has to give the task back.
    for (round, last) in [(0, S::Queued), (1, S::Completed)] {
        let session = Uuid::now_v7();
        assert_eq!(queue.claim_next(session).await.unwrap(), Some(id));
        let held = queue.get_job(id).await.unwrap().unwrap();
        assert_eq!(held.iteration_n, round);
        let claim = held.claim().unwrap();
        queue.update_state(&claim, S::Running, None).await.unwrap();
        MtOutcomeRecorder::persist(&queue, &held, mt207_success(), session)
            .await
            .expect("each attempt records its outcome");
        assert_eq!(
            queue.update_state(&claim, last, None).await.unwrap(),
            Transition::Applied
        );
    }
}

#[tokio::test]
async fn mt207_an_ended_login_or_grant_changes_nothing() {
    use handshake_core::mt_executor::{MicroTaskQueue, QueueError};
    use handshake_core::storage::tests::{restore_seeded_access, revoke_seeded_grant, revoke_seeded_login};
    use MicroTaskJobState as S;
    for login_ends in [true, false] {
        let backend = mt207_backend().await;
        let queue = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
        let (job, waiting) = (mt207_job(), mt207_job());
        let id = job.job_id;
        queue.enqueue(&job).await.unwrap();
        let session = Uuid::now_v7();
        assert_eq!(queue.claim_next(session).await.unwrap(), Some(id));
        let claim = queue.get_job(id).await.unwrap().unwrap().claim().unwrap();
        queue.update_state(&claim, S::Running, None).await.unwrap();
        let held = queue.get_job(id).await.unwrap().unwrap();
        queue.enqueue(&waiting).await.unwrap();

        if login_ends {
            revoke_seeded_login(&backend.storage, &queue_owner()).await;
        } else {
            revoke_seeded_grant(&backend.storage, &queue_owner()).await;
        }

        for target in [S::Completed, S::Cancelled] {
            let refused = queue.update_state(&claim, target, None).await;
            assert!(
                matches!(refused, Err(QueueError::AccessEnded)),
                "{target:?}: {refused:?}"
            );
        }
        assert!(matches!(
            queue.claim_next(Uuid::now_v7()).await,
            Err(QueueError::AccessEnded)
        ));
        assert!(matches!(
            queue.cancel_queued(waiting.job_id, 0, "late".to_string()).await,
            Err(QueueError::AccessEnded)
        ));
        assert!(matches!(
            queue.enqueue(&mt207_job()).await,
            Err(QueueError::AccessEnded)
        ));
        assert!(matches!(
            MtOutcomeRecorder::persist(&queue, &held, mt207_success(), session).await,
            Err(MtOutcomeError::AccessEnded)
        ));
        // Nor does it read: the refusal carries no field of the job.
        assert!(matches!(queue.get_job(id).await, Err(QueueError::AccessEnded)));
        assert!(matches!(queue.get_state(waiting.job_id).await, Err(QueueError::AccessEnded)));
        restore_seeded_access(&backend.storage, &queue_owner()).await;
        assert_eq!(queue.get_job(id).await.unwrap(), Some(held), "nothing was written");
        assert_eq!(
            queue.get_state(waiting.job_id).await.unwrap(),
            Some(S::Queued)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt207_cancel_against_a_simultaneous_claim_has_one_winner() {
    use handshake_core::mt_executor::{MicroTaskQueue, QueueError, Transition};
    let backend = mt207_backend().await;
    let queue = MicroTaskQueue::new(backend.storage.clone(), &queue_owner());
    for _ in 0..8 {
        let job = mt207_job();
        let id = job.job_id;
        queue.enqueue(&job).await.unwrap();
        let session = Uuid::now_v7();
        let (claimer, canceller) = (queue.clone(), queue.clone());
        let (claimed, cancelled) = tokio::join!(
            tokio::spawn(async move { claimer.claim_next(session).await.unwrap() }),
            tokio::spawn(async move {
                canceller
                    .cancel_queued(id, 0, "no longer wanted".to_string())
                    .await
            })
        );
        match (claimed.unwrap(), cancelled.unwrap()) {
            (None, Ok(Transition::Applied)) => {}
            (Some(won), Err(QueueError::AlreadyClaimed(claim))) => {
                assert_eq!((won, claim.session_id), (id, session));
                // The claim in the refusal is enough to stop the task.
                assert_eq!(
                    queue
                        .update_state(
                            &claim,
                            MicroTaskJobState::Cancelled,
                            Some("stopped".to_string())
                        )
                        .await
                        .unwrap(),
                    Transition::Applied
                );
            }
            other => panic!("exactly one of claim and cancel must win: {other:?}"),
        }
        assert_eq!(
            queue.get_state(id).await.unwrap(),
            Some(MicroTaskJobState::Cancelled)
        );
    }
}
