#![cfg(all(feature = "surreal-test-support", feature = "test-utils"))]
//! WP-KERNEL-012 MT-150: coverage restored from the suite deleted by 4f92cc25.
//!
//! Recovered from (pre-deletion):
//! `git show 4f92cc25^:src/backend/handshake_core/tests/kernel_postgres_event_ledger_tests.rs`
//!
//! `kernel_event_ledger_migration` is not restored: the tests of this file append
//! events and claim leases on a real store and fail if the schema lacks those
//! tables or fields.
//! `kernel_event_ledger_replays_by_aggregate_id_in_sequence_order` and
//! `kernel_event_ledger_idempotency_rejects_divergent_duplicate` stand at the end
//! of this file (MT-172). Other tests show the order of two events of one aggregate
//! and the refusal of another payload under a used key. These two add that a replay
//! leaves out a neighbour that shares only the id or only the type, and that a used
//! key is refused for a difference in each single compared field.
//!
//! Four further tests are restored onto a real embedded SurrealDB store
//! (`storage::tests::embedded_test_backend` — scoped per-run directory,
//! `SurrealDatabase::new(storage)` under the hood, same harness
//! `kernel_end_to_end_tests.rs` already uses for kernel proofs):
//!
//!   * `durable_claim_and_lease` — GENUINELY UNCOVERED. A prior lane found
//!     the kernel session-run claim/lease/retry/backpressure/deadletter
//!     state machine has no real-store coverage anywhere; all five
//!     `Database` methods it exercises
//!     (`enqueue_kernel_session_run`/`claim_kernel_session_run`/
//!     `update_kernel_session_run_state`) are live with Surreal impls
//!     (`src/storage/surreal/kernel_queue_store.rs`). Ported in full.
//!   * `kernel_event_ledger_contract_metadata_idempotency_and_sequence` —
//!     ported in full, including the duplicate-append idempotency re-check.
//!     tests/knowledge_code_index_tests.rs:91
//!     `event_ledger_idempotency_uses_payload_hash_not_jsonb_shape` also
//!     covers idempotent-duplicate-append dedup, but that test opens its own
//!     store with `open_embedded_store()` and `eprintln!`s `"SKIP ...:
//!     embedded store unavailable"` then returns early if that open fails —
//!     it is not a hard failure, so it can silently not execute. Per MT-150
//!     AC-150-1 a citation with a skip branch is not equivalent-strength
//!     coverage, so the dedup assertion (append the identical event twice,
//!     assert the second append returns the identical event_id/event_sequence
//!     as the first) is kept here rather than relied upon elsewhere, on top
//!     of the contract-metadata-shape and causation-linked-sequencing
//!     assertions the citation never covers regardless.
//!   * `kernel_event_ledger_api_appends_and_lists_kernel_events_for_session` —
//!     PARTIAL. tests/kernel_end_to_end_tests.rs:298
//!     `restart_reconstruction_proof` covers `list_kernel_events_for_session`
//!     generically through `KernelProofRunner`, but not direct multi-actor
//!     causation/correlation/payload assertions or cross-session isolation
//!     (a second session's events must not leak into the first session's
//!     list). Both are restored here.
//!   * `durable_claim_matches_retry_backpressure_and_deadletter_state_table` —
//!     PARTIAL. tests/kernel_runtime_tests.rs:49
//!     `broker_cancellation_backpressure_deadletter_states` only proves the
//!     abstract `SessionBroker::can_transition` legality graph in memory; it
//!     never calls `claim_kernel_session_run` /
//!     `update_kernel_session_run_state` against a real store. The durable
//!     retry/backpressure/deadletter claim behaviour is restored in full.

use handshake_core::kernel::{
    KernelActor, KernelEventType, KernelSessionLease, KernelTaskRun, NewKernelEvent, SessionRun, SessionRunState,
};
use handshake_core::memory::outcome_feedback::{
    CapsuleOutcome, MemoryPackItemRef, OutcomeFeedbackLoop, TuningParams, OUTCOME_ATTACH_ACTION_ID,
};
use handshake_core::memory::persistence::MEMORY_CAPSULE_AGGREGATE_TYPE;
use handshake_core::memory::pinned_core::MEMORY_PIN_AGGREGATE_TYPE;
use handshake_core::memory::{
    PinIpcService, PinSubmitter, SetPinRequest, SurrealKernelActionSubmitter, TaskType,
    PIN_MEMORY_ACTION_ID, UNPIN_MEMORY_ACTION_ID,
};
use handshake_core::self_improve::{
    EditableSurfaceError, EditableSurfaceProvider, EditableSurfaceSnapshot, EvalResult,
    EventLedgerPromotionGate, GateError, LoopPromotionGate, LoopTarget, MetricDelta, OperatorId,
    PolicyParameter, PromotionApproval, PromotionDecision, PromotionRejection, PromotionRequest,
    PromotionTicket, RetrievalPolicySurface, SentinelDecision, SplitMetrics, SurfaceProposal,
    PROMOTION_TICKET_AGGREGATE_TYPE,
};
use handshake_core::storage::tests::{embedded_test_backend, EmbeddedTestBackend};
use handshake_core::storage::{Database, StorageError, StorageResult};
use chrono::Utc;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

async fn embedded_or_environment_blocked() -> EmbeddedTestBackend {
    embedded_test_backend()
        .await
        .expect("failed to init embedded SurrealDB backend")
}

#[tokio::test]
async fn durable_claim_and_lease() {
    let backend = embedded_or_environment_blocked().await;
    let db = backend.database.clone();

    let task = KernelTaskRun::new("claim-lease-test", json!({"intent": "claim once"}));
    let session = SessionRun::queued(&task.kernel_task_run_id, "dummy-echo-claim");
    let queued = db
        .enqueue_kernel_session_run(session.clone())
        .await
        .expect("enqueue kernel session run");
    assert_eq!(queued.state, SessionRunState::Queued);

    let first_claim = db
        .claim_kernel_session_run(&session.session_run_id, "worker-a", 1)
        .await
        .expect("first claim")
        .expect("first worker should claim queued session");
    assert_eq!(first_claim.state, SessionRunState::Claimed);
    assert_eq!(first_claim.claimed_by.as_deref(), Some("worker-a"));
    assert_eq!(first_claim.attempt_count, 1);
    assert!(first_claim.lease_expires_at.is_some());

    let blocked_claim = db
        .claim_kernel_session_run(&session.session_run_id, "worker-b", 30)
        .await
        .expect("second claim should be a clean miss");
    assert!(
        blocked_claim.is_none(),
        "an unexpired lease must block duplicate claims"
    );

    tokio::time::sleep(Duration::from_millis(1200)).await;

    let reclaimed = db
        .claim_kernel_session_run(&session.session_run_id, "worker-b", 30)
        .await
        .expect("reclaim after lease expiry")
        .expect("expired lease should be reclaimable");
    assert_eq!(reclaimed.claimed_by.as_deref(), Some("worker-b"));
    assert_eq!(reclaimed.attempt_count, 2);

    let running = db
        .update_kernel_session_run_state(&session.session_run_id, Some(&reclaimed), SessionRunState::Running)
        .await
        .expect("transition claimed session to running");
    assert_eq!(running.state, SessionRunState::Running);
    assert_eq!(running.claimed_by.as_deref(), Some("worker-b"));

    let completed = db
        .update_kernel_session_run_state(&session.session_run_id, Some(&running), SessionRunState::Completed)
        .await
        .expect("transition running session to completed");
    assert_eq!(completed.state, SessionRunState::Completed);
    assert!(completed.claimed_by.is_none());
    assert!(completed.lease_expires_at.is_none());

    let invalid = db
        .update_kernel_session_run_state(&session.session_run_id, Some(&completed), SessionRunState::Running)
        .await
        .expect_err("completed sessions must not move back to running");
    assert!(
        invalid
            .to_string()
            .contains("invalid kernel session transition"),
        "unexpected invalid-transition error: {invalid}"
    );
    // MT-150: close through the harness's explicit async teardown (the pattern every sibling
    // suite uses) instead of the Drop path, which shuts the store down from a blocking thread
    // while the current-thread test runtime is parked and cannot drain the engine lease.
    drop(db);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

/// One state change, with or without its event.
async fn change_state(
    db: &dyn Database,
    with_event: bool,
    session_run_id: &str,
    claim: Option<&KernelSessionLease>,
    state: SessionRunState,
) -> StorageResult<KernelSessionLease> {
    if with_event {
        db.update_kernel_session_run_state_and_record_event(
            session_run_id,
            claim,
            state,
            None,
            format!("corr-{session_run_id}"),
        )
        .await
        .map(|(lease, _)| lease)
    } else {
        db.update_kernel_session_run_state(session_run_id, claim, state)
            .await
    }
}

/// A worker whose expired lease was taken over can neither start nor end the run, also when the same worker name
/// took it over, and neither can a caller without a claim. The new holder goes on. A worker whose expired lease
/// nobody took over may still finish. Each with and without the event of the change.
#[tokio::test]
async fn only_the_holder_of_the_current_claim_starts_and_ends_a_run() {
    let backend = embedded_or_environment_blocked().await;
    let db = backend.database.clone();
    let task = KernelTaskRun::new("claim-holder-test", json!({"intent": "hold once"}));

    let mut first_claims = Vec::new();
    for with_event in [false, true] {
        for next_worker in [Some("worker-b"), Some("worker-a"), None] {
            let session = SessionRun::queued(&task.kernel_task_run_id, "dummy-echo-holder");
            db.enqueue_kernel_session_run(session.clone())
                .await
                .expect("enqueue");
            let claim = db
                .claim_kernel_session_run(&session.session_run_id, "worker-a", 1)
                .await
                .expect("first claim")
                .expect("the queued run is claimable");
            first_claims.push((with_event, next_worker, claim));
        }
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;

    for (with_event, next_worker, old) in first_claims {
        let id = old.session_run_id.clone();
        let case = format!("event {with_event}, next {next_worker:?}");
        let change = |claim: Option<KernelSessionLease>, state| {
            let (db, id) = (db.clone(), id.clone());
            async move { change_state(db.as_ref(), with_event, &id, claim.as_ref(), state).await }
        };
        let holder = match next_worker {
            Some(worker) => db
                .claim_kernel_session_run(&id, worker, 30)
                .await
                .expect("take the run over")
                .expect("the lease has expired"),
            None => old.clone(),
        };
        let taken_over = next_worker.is_some();
        let mut held = holder;
        for state in [SessionRunState::Running, SessionRunState::Completed] {
            let mut strangers = vec![None];
            if taken_over {
                strangers.push(Some(old.clone()));
            }
            for stranger in strangers {
                let refused = change(stranger, state)
                    .await
                    .expect_err("only the holder changes the run");
                assert!(
                    matches!(refused, StorageError::Conflict(_)),
                    "{case}, {state:?}: {refused}"
                );
            }
            held = change(Some(held), state)
                .await
                .unwrap_or_else(|error| panic!("{case}, {state:?}: {error}"));
            assert_eq!(held.state, state, "{case}");
        }
        assert_eq!(held.attempt_count, if taken_over { 2 } else { 1 }, "{case}");

        let events: Vec<_> = db
            .list_kernel_events_for_session(&id)
            .await
            .expect("list the events of the run")
            .into_iter()
            .map(|event| event.event_type)
            .collect();
        let expected = if with_event {
            vec![KernelEventType::SessionStarted, KernelEventType::SessionCompleted]
        } else {
            Vec::new()
        };
        assert_eq!(events, expected, "{case}: a refused change leaves no event");
    }

    drop(db);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

/// Full restore — see the module-level doc comment. Kept the original
/// duplicate-append idempotency re-check (tests/knowledge_code_index_tests.rs
/// :91 covers the same dedup behaviour but has its own skip branch, so it is
/// not equivalent-strength coverage under MT-150 AC-150-1) alongside the
/// contract-metadata shape and causation-linked sequencing that citation
/// never asserts regardless.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kernel_event_ledger_contract_metadata_idempotency_and_sequence() {
    let backend = embedded_or_environment_blocked().await;
    let db = backend.database.clone();

    let suffix = Uuid::now_v7();
    let task_id = format!("KTR-CONTRACT-{suffix}");
    let session_id = format!("SR-CONTRACT-{suffix}");
    let idempotency_key = format!("idem-contract-{suffix}");

    let first = NewKernelEvent::builder(
        task_id.clone(),
        session_id.clone(),
        KernelEventType::SessionQueued,
        KernelActor::SessionBroker("broker-contract-test".to_string()),
    )
    .aggregate("session_run", session_id.clone())
    .idempotency_key(idempotency_key.clone())
    .event_version("kernel_event_v1")
    .source_component("session_broker")
    .correlation_id(format!("corr-contract-{suffix}"))
    .payload(json!({"queue": "primary", "ordinal": 1}))
    .build()
    .expect("valid first event");

    let stored_first = db
        .append_kernel_event(first.clone())
        .await
        .expect("append first event");
    let duplicate_first = db
        .append_kernel_event(first)
        .await
        .expect("idempotent duplicate append");

    assert_eq!(stored_first.event_id, duplicate_first.event_id);
    assert_eq!(stored_first.event_sequence, duplicate_first.event_sequence);
    assert_eq!(stored_first.aggregate_type, "session_run");
    assert_eq!(stored_first.aggregate_id, session_id);
    assert_eq!(stored_first.idempotency_key, idempotency_key);
    assert_eq!(stored_first.event_version, "kernel_event_v1");
    assert_eq!(stored_first.source_component, "session_broker");
    assert_eq!(stored_first.payload_hash.len(), 64);
    assert!(stored_first
        .payload_hash
        .chars()
        .all(|character| character.is_ascii_hexdigit()));

    let second = NewKernelEvent::builder(
        task_id,
        session_id.clone(),
        KernelEventType::SessionClaimed,
        KernelActor::ModelAdapter("adapter-contract-test".to_string()),
    )
    .aggregate("session_run", session_id.clone())
    .idempotency_key(format!("idem-contract-second-{suffix}"))
    .event_version("kernel_event_v1")
    .source_component("model_adapter")
    .causation_id(stored_first.event_id.clone())
    .payload(json!({"claim": {"worker": "contract-test"}, "ordinal": 2}))
    .build()
    .expect("valid second event");
    let stored_second = db
        .append_kernel_event(second)
        .await
        .expect("append second event");

    let events = db
        .list_kernel_events_for_session(&session_id)
        .await
        .expect("list contract events");

    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event_id, stored_first.event_id);
    assert_eq!(events[1].event_id, stored_second.event_id);
    assert!(events[0].event_sequence < events[1].event_sequence);
    assert_eq!(events[0].payload_hash, stored_first.payload_hash);
    assert_eq!(
        events[1].causation_id.as_deref(),
        Some(events[0].event_id.as_str())
    );
    // MT-150: close through the harness's explicit async teardown (the pattern every sibling
    // suite uses) instead of the Drop path, which shuts the store down from a blocking thread
    // while the current-thread test runtime is parked and cannot drain the engine lease.
    drop(db);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

/// PARTIAL restore — see the module-level doc comment. Adds the
/// cross-session isolation and direct multi-actor causation/correlation
/// assertions that `restart_reconstruction_proof` does not make.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kernel_event_ledger_api_appends_and_lists_kernel_events_for_session() {
    let backend = embedded_or_environment_blocked().await;
    let db = backend.database.clone();

    let suffix = Uuid::now_v7();
    let task_id = format!("KTR-KERNEL-LEDGER-{suffix}");
    let target_session = format!("SR-KERNEL-LEDGER-{suffix}");
    let other_session_id = format!("SR-OTHER-{suffix}");
    let correlation_id = format!("corr-kernel-ledger-{suffix}");

    let first = NewKernelEvent::builder(
        task_id.clone(),
        target_session.clone(),
        KernelEventType::SessionQueued,
        KernelActor::SessionBroker("broker-ledger-test".to_string()),
    )
    .correlation_id(correlation_id.clone())
    .payload(json!({"queue": "primary"}))
    .build()
    .expect("valid first event");

    let stored_first = db
        .append_kernel_event(first)
        .await
        .expect("append first event");

    let second = NewKernelEvent::builder(
        task_id.clone(),
        target_session.clone(),
        KernelEventType::SessionClaimed,
        KernelActor::ModelAdapter("adapter-ledger-test".to_string()),
    )
    .causation_id(stored_first.event_id.clone())
    .correlation_id(correlation_id.clone())
    .payload(json!({"claim": {"lane": "codex"}}))
    .build()
    .expect("valid second event");

    let stored_second = db
        .append_kernel_event(second)
        .await
        .expect("append second event");

    // Cross-session isolation: an event for a DIFFERENT session under the
    // same task must not leak into the target session's list.
    let other_session = NewKernelEvent::builder(
        task_id,
        other_session_id,
        KernelEventType::SessionQueued,
        KernelActor::SessionBroker("broker-ledger-test".to_string()),
    )
    .payload(json!({}))
    .build()
    .expect("valid other-session event");
    db.append_kernel_event(other_session)
        .await
        .expect("append other-session event");

    let events = db
        .list_kernel_events_for_session(&target_session)
        .await
        .expect("list events for session");

    assert_eq!(
        events.len(),
        2,
        "the other session's event must not appear in this session's list"
    );
    assert_eq!(events[0].event_id, stored_first.event_id);
    assert_eq!(events[1].event_id, stored_second.event_id);
    assert_eq!(events[0].event_type, KernelEventType::SessionQueued);
    assert_eq!(events[1].event_type, KernelEventType::SessionClaimed);
    assert_eq!(
        events[0].actor,
        KernelActor::SessionBroker("broker-ledger-test".to_string())
    );
    assert_eq!(
        events[1].actor,
        KernelActor::ModelAdapter("adapter-ledger-test".to_string())
    );
    assert_eq!(
        events[1].causation_id.as_deref(),
        Some(events[0].event_id.as_str())
    );
    assert_eq!(
        events[0].correlation_id.as_deref(),
        Some(correlation_id.as_str())
    );
    assert_eq!(events[1].payload["claim"]["lane"], "codex");
    assert!(events[0].created_at <= events[1].created_at);
    // MT-150: close through the harness's explicit async teardown (the pattern every sibling
    // suite uses) instead of the Drop path, which shuts the store down from a blocking thread
    // while the current-thread test runtime is parked and cannot drain the engine lease.
    drop(db);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

/// PARTIAL restore — see the module-level doc comment. The cited coverage
/// only proves the abstract transition-legality graph in memory; this
/// restores the durable retry/backpressure/deadletter claim behaviour
/// against a real store in full.
#[tokio::test]
async fn durable_claim_matches_retry_backpressure_and_deadletter_state_table() {
    let backend = embedded_or_environment_blocked().await;
    let db = backend.database.clone();

    let retry_task = KernelTaskRun::new("retry-claim-test", json!({"intent": "retry claim"}));
    let retry_session = SessionRun::queued(&retry_task.kernel_task_run_id, "dummy-echo-retry");
    db.enqueue_kernel_session_run(retry_session.clone())
        .await
        .expect("enqueue retry session");
    let retry_claim = db
        .claim_kernel_session_run(&retry_session.session_run_id, "worker-a", 30)
        .await
        .expect("claim retry session")
        .expect("retry session claim");
    db.update_kernel_session_run_state(&retry_session.session_run_id, Some(&retry_claim), SessionRunState::Running)
        .await
        .expect("retry session running");
    db.update_kernel_session_run_state(&retry_session.session_run_id, Some(&retry_claim), SessionRunState::Failed)
        .await
        .expect("retry session failed");
    db.update_kernel_session_run_state(
        &retry_session.session_run_id,
        None,
        SessionRunState::RetryScheduled,
    )
    .await
    .expect("retry scheduled");
    let retried = db
        .claim_kernel_session_run(&retry_session.session_run_id, "worker-b", 30)
        .await
        .expect("claim retry scheduled")
        .expect("retry scheduled session should be directly claimable");
    assert_eq!(retried.state, SessionRunState::Claimed);
    assert_eq!(retried.claimed_by.as_deref(), Some("worker-b"));
    assert_eq!(retried.attempt_count, 2);

    let backpressure_task =
        KernelTaskRun::new("backpressure-test", json!({"intent": "backpressure"}));
    let backpressure_session = SessionRun::queued(
        &backpressure_task.kernel_task_run_id,
        "dummy-echo-backpressure",
    );
    db.enqueue_kernel_session_run(backpressure_session.clone())
        .await
        .expect("enqueue backpressure session");
    db.update_kernel_session_run_state(
        &backpressure_session.session_run_id,
        None,
        SessionRunState::BackpressureDelayed,
    )
    .await
    .expect("backpressure delay");
    let blocked = db
        .claim_kernel_session_run(&backpressure_session.session_run_id, "worker-c", 30)
        .await
        .expect("backpressure claim miss");
    assert!(
        blocked.is_none(),
        "backpressure-delayed work must not claim directly"
    );
    db.update_kernel_session_run_state(
        &backpressure_session.session_run_id,
        None,
        SessionRunState::Queued,
    )
    .await
    .expect("release backpressure to queue");
    let released = db
        .claim_kernel_session_run(&backpressure_session.session_run_id, "worker-c", 30)
        .await
        .expect("claim released backpressure")
        .expect("released backpressure session should claim");
    assert_eq!(released.state, SessionRunState::Claimed);

    let dead_task = KernelTaskRun::new("deadletter-test", json!({"intent": "deadletter"}));
    let dead_session = SessionRun::queued(&dead_task.kernel_task_run_id, "dummy-echo-deadletter");
    db.enqueue_kernel_session_run(dead_session.clone())
        .await
        .expect("enqueue deadletter session");
    let dead_claim = db
        .claim_kernel_session_run(&dead_session.session_run_id, "worker-d", 30)
        .await
        .expect("claim deadletter session")
        .expect("deadletter session claim");
    db.update_kernel_session_run_state(&dead_session.session_run_id, Some(&dead_claim), SessionRunState::Running)
        .await
        .expect("deadletter session running");
    db.update_kernel_session_run_state(&dead_session.session_run_id, Some(&dead_claim), SessionRunState::Failed)
        .await
        .expect("deadletter session failed");
    db.update_kernel_session_run_state(&dead_session.session_run_id, None, SessionRunState::DeadLettered)
        .await
        .expect("deadletter terminal state");
    let dead_claim = db
        .claim_kernel_session_run(&dead_session.session_run_id, "worker-e", 30)
        .await
        .expect("deadletter claim miss");
    assert!(dead_claim.is_none(), "dead-lettered work must be terminal");
    // MT-150: close through the harness's explicit async teardown (the pattern every sibling
    // suite uses) instead of the Drop path, which shuts the store down from a blocking thread
    // while the current-thread test runtime is parked and cannot drain the engine lease.
    drop(db);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

/// The replay of an aggregate holds its own events in the order of the appends, and
/// no event of a neighbour that shares only the id or only the type.
///
/// Not covered: that the order comes from the `ORDER BY` of the query. The index on
/// type, id and sequence can deliver the same order without it.
#[tokio::test]
async fn kernel_event_ledger_replays_by_aggregate_id_in_sequence_order() {
    let backend = embedded_or_environment_blocked().await;
    let db = backend.database.clone();

    let suffix = Uuid::now_v7();
    let target_id = format!("aggregate-session-{suffix}");
    let other_id = format!("aggregate-session-other-{suffix}");
    let mut target_events = Vec::new();
    for (ordinal, aggregate_type, aggregate_id) in [
        (1, "session_run", &target_id),
        (2, "session_run", &other_id),
        (3, "kernel_task_run", &target_id),
        (4, "session_run", &target_id),
        (5, "session_run", &other_id),
        (6, "session_run", &target_id),
    ] {
        let stored = db
            .append_kernel_event(
                NewKernelEvent::builder(
                    format!("KTR-AGGREGATE-{suffix}"),
                    format!("SR-AGGREGATE-{suffix}"),
                    KernelEventType::SessionQueued,
                    KernelActor::SessionBroker("broker-aggregate-test".to_string()),
                )
                .aggregate(aggregate_type, aggregate_id.clone())
                .idempotency_key(format!("idem-aggregate-{ordinal}-{suffix}"))
                .payload(json!({"ordinal": ordinal}))
                .build()
                .expect("valid aggregate event"),
            )
            .await
            .expect("append aggregate event");
        if aggregate_type == "session_run" && *aggregate_id == target_id {
            target_events.push(stored.event_id);
        }
    }

    let events = db
        .list_kernel_events_for_aggregate("session_run", &target_id)
        .await
        .expect("aggregate replay");
    let replayed: Vec<String> = events.iter().map(|event| event.event_id.clone()).collect();
    assert_eq!(replayed, target_events);
    assert!(events
        .windows(2)
        .all(|pair| pair[0].event_sequence < pair[1].event_sequence));

    drop(db);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

/// A used idempotency key is refused when one single field of the event differs. The
/// first event stays the only stored one.
#[tokio::test]
async fn kernel_event_ledger_idempotency_rejects_divergent_duplicate() {
    let backend = embedded_or_environment_blocked().await;
    let db = backend.database.clone();

    let suffix = Uuid::now_v7();
    let session_id = format!("SR-IDEMPOTENCY-{suffix}");
    let other_id = format!("SR-IDEMPOTENCY-OTHER-{suffix}");
    let event = |ordinal: i64| {
        NewKernelEvent::builder(
            format!("KTR-IDEMPOTENCY-{suffix}"),
            session_id.clone(),
            KernelEventType::SessionQueued,
            KernelActor::SessionBroker("broker-a".to_string()),
        )
        .aggregate("session_run", session_id.clone())
        .idempotency_key(format!("idem-divergent-{suffix}"))
        .payload(json!({"ordinal": ordinal}))
        .build()
        .expect("valid event")
    };
    let first = event(1);
    let changed = |change: &dyn Fn(&mut NewKernelEvent)| {
        let mut event = first.clone();
        change(&mut event);
        event
    };

    let original = db
        .append_kernel_event(first.clone())
        .await
        .expect("append original event");
    let repeated = db
        .append_kernel_event(first.clone())
        .await
        .expect("the same event again is a replay");
    assert_eq!(repeated.event_id, original.event_id);

    for (field, divergent) in [
        ("payload", event(2)),
        (
            "event version",
            changed(&|event| event.event_version.push_str("-other")),
        ),
        (
            "task",
            changed(&|event| event.kernel_task_run_id.push_str("-other")),
        ),
        (
            "session",
            changed(&|event| event.session_run_id = other_id.clone()),
        ),
        (
            "aggregate type",
            changed(&|event| event.aggregate_type = "kernel_task_run".to_string()),
        ),
        (
            "aggregate id",
            changed(&|event| event.aggregate_id = other_id.clone()),
        ),
        (
            "event type",
            changed(&|event| event.event_type = KernelEventType::SessionClaimed),
        ),
        (
            "actor",
            changed(&|event| event.actor = KernelActor::SessionBroker("broker-b".to_string())),
        ),
        (
            "causation",
            changed(&|event| event.causation_id = Some("KE-other".to_string())),
        ),
        (
            "correlation",
            changed(&|event| event.correlation_id = Some("other".to_string())),
        ),
        (
            "source component",
            changed(&|event| event.source_component.push_str("-other")),
        ),
    ] {
        let refused = db.append_kernel_event(divergent).await;
        assert!(
            matches!(
                refused,
                Err(StorageError::Conflict(_) | StorageError::ConflictDetails { .. })
            ),
            "a used key with another {field} must be a conflict, got {refused:?}"
        );
    }

    let stored = db
        .list_kernel_events_for_aggregate("session_run", &session_id)
        .await
        .expect("list events after the refusals");
    assert_eq!(stored.len(), 1, "a refused event must not be stored");
    assert_eq!(stored[0].event_id, original.event_id);
    assert_eq!(stored[0].event_type, KernelEventType::SessionQueued);
    assert_eq!(stored[0].payload, json!({"ordinal": 1}));
    for (aggregate_type, aggregate_id) in
        [("session_run", &other_id), ("kernel_task_run", &session_id)]
    {
        let stored = db
            .list_kernel_events_for_aggregate(aggregate_type, aggregate_id)
            .await
            .expect("list events of the refused aggregate");
        assert!(stored.is_empty(), "a refused event must not be stored");
    }

    drop(db);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

// ---------------------------------------------------------------------------
// WP-KERNEL-012 MT-172: decisions and memory actions that are kept in the
// ledger. Restored from 98efa4d0 tests/atelier_promotion_pause_postgres_tests.rs
// and stages 4 and 5 of tests/atelier_fems_postgres_e2e_tests.rs.
// ---------------------------------------------------------------------------

fn split(pass_rate: f64) -> SplitMetrics {
    SplitMetrics {
        pass_rate,
        pass_count: (pass_rate * 100.0).round() as u32,
        total_count: 100,
        latency_p95_ms: 100,
        capsule_bytes_p95: 10_000,
        per_item_results: Vec::new(),
    }
}

fn sample_request(
    iteration_id: Uuid,
    proposed_snapshot: EditableSurfaceSnapshot,
) -> PromotionRequest {
    PromotionRequest {
        iteration_id,
        target: LoopTarget::RetrievalPolicyParams {
            task_type: TaskType::ValidatorHbrTestPacket,
            parameter: PolicyParameter::TopK,
        },
        baseline_snapshot: EditableSurfaceSnapshot::RetrievalPolicy {
            task_type: TaskType::ValidatorHbrTestPacket,
            parameter: PolicyParameter::TopK,
            before_value: 6,
            after_value: 6,
        },
        proposed_snapshot,
        eval_result: EvalResult {
            train: SplitMetrics::empty(),
            dev: split(0.70),
            holdout: split(0.60),
            evaluated_at_utc: Utc::now(),
            snapshot_hash: "0".repeat(64),
        },
        floor_decision: PromotionDecision::Approved {
            delta: MetricDelta {
                dev_pass_delta_pp: 0.10,
                latency_p95_delta_ms: 0,
                capsule_bytes_p95_delta_bytes: 0,
                holdout_pass_delta_pp: 0.0,
            },
        },
        sentinel_decision: SentinelDecision::Continue,
        justification_text: "raise top_k from 6 to 8 to improve recall".to_owned(),
    }
}

/// Live retrieval-policy authority + mutation observer: `promote_count`
/// counts authority writes, `live_value` is the live top_k.
struct LiveAuthority {
    live_value: Arc<Mutex<u64>>,
    promote_count: Arc<AtomicUsize>,
}

impl LiveAuthority {
    fn new(initial: u64) -> Self {
        Self {
            live_value: Arc::new(Mutex::new(initial)),
            promote_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Production-shape RetrievalPolicySurface over the live authority cell.
    fn surface(
        &self,
    ) -> RetrievalPolicySurface<
        impl Fn(TaskType, PolicyParameter) -> Result<u64, EditableSurfaceError>,
        impl Fn(TaskType, PolicyParameter, u64) -> Result<(), EditableSurfaceError>,
    > {
        let read_cell = Arc::clone(&self.live_value);
        let write_cell = Arc::clone(&self.live_value);
        let counter = Arc::clone(&self.promote_count);
        RetrievalPolicySurface::new(
            move |_task, _param| Ok(*read_cell.lock().unwrap()),
            move |_task, _param, value| {
                counter.fetch_add(1, Ordering::SeqCst);
                *write_cell.lock().unwrap() = value;
                Ok(())
            },
        )
    }

    fn value(&self) -> u64 {
        *self.live_value.lock().unwrap()
    }

    fn promotions(&self) -> usize {
        self.promote_count.load(Ordering::SeqCst)
    }
}

/// The order that `LoopPromotionGate::require_approved` documents for its callers: read the stored
/// decision first, write only after it. No caller in the product does this yet; the loop core asks
/// an injected `OperatorGate`.
fn try_progress(
    adapter: &LoopPromotionGate<'_>,
    ticket: &PromotionTicket,
    surface: &dyn EditableSurfaceProvider,
    snapshot: &EditableSurfaceSnapshot,
) -> Result<PromotionApproval, GateError> {
    let approval = adapter.require_approved(ticket)?;
    surface
        .promote(snapshot)
        .map_err(|error| GateError::Io {
            message: format!("promotion write failed: {error}"),
        })?;
    Ok(approval)
}

/// Build the proposed snapshot through the production surface (snapshot +
/// sandbox-scoped apply_proposal), proving apply_proposal itself never
/// mutates the live authority either.
fn proposed_snapshot(
    surface: &dyn EditableSurfaceProvider,
    new_value: u64,
) -> EditableSurfaceSnapshot {
    let target = LoopTarget::RetrievalPolicyParams {
        task_type: TaskType::ValidatorHbrTestPacket,
        parameter: PolicyParameter::TopK,
    };
    let baseline = surface.snapshot(&target).expect("snapshot live authority");
    surface
        .apply_proposal(&baseline, SurfaceProposal::RetrievalPolicyValue { new_value })
        .expect("sandbox-scoped apply_proposal")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_stored_pending_review_blocks_promotion() {
    let backend = embedded_or_environment_blocked().await;
    let database = Arc::clone(&backend.database);

    let authority = LiveAuthority::new(6);
    let surface = authority.surface();
    let proposal = proposed_snapshot(&surface, 8);
    assert_eq!(
        authority.promotions(),
        0,
        "apply_proposal is sandbox-scoped and must not write live authority"
    );

    let gate = EventLedgerPromotionGate::with_db(Arc::clone(&database));
    let adapter = LoopPromotionGate::new(&gate);
    let iteration_id = Uuid::now_v7();
    let ticket = adapter
        .submit(sample_request(iteration_id, proposal.clone()))
        .expect("submit promotion request to the durable gate");

    // The pause must hold no matter which gate instance polls: re-read the
    // persisted Pending state through FRESH gates, repeatedly.
    for attempt in 0..3 {
        let fresh_gate = EventLedgerPromotionGate::with_db(Arc::clone(&database));
        let fresh_adapter = LoopPromotionGate::new(&fresh_gate);
        let err = try_progress(&fresh_adapter, &ticket, &surface, &proposal).unwrap_err();
        assert!(
            matches!(err, GateError::ReviewPending),
            "attempt {attempt}: persisted Pending review must block with typed \
             ReviewPending; got {err:?}"
        );
    }
    assert_eq!(
        authority.promotions(),
        0,
        "promote must never be reached while the persisted review is Pending"
    );
    assert_eq!(authority.value(), 6, "live top_k must stay at the baseline");

    // EventLedger proof: the pending ticket is a durable PROMOTION_REQUESTED
    // row carrying the reviewer evidence bundle.
    let events = database
        .list_kernel_events_for_aggregate(
            PROMOTION_TICKET_AGGREGATE_TYPE,
            &ticket.ticket_id.to_string(),
        )
        .await
        .expect("list promotion ticket ledger events");
    let requested = events
        .iter()
        .find(|event| event.event_type == KernelEventType::PromotionRequested)
        .expect("PROMOTION_REQUESTED event must persist in kernel_event_ledger");
    assert_eq!(requested.payload["status"], json!("pending"));
    assert_eq!(
        requested.correlation_id.as_deref(),
        Some(iteration_id.to_string().as_str())
    );

    drop(database);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_stored_rejection_keeps_promotion_blocked_across_gate_instances() {
    let backend = embedded_or_environment_blocked().await;
    let database = Arc::clone(&backend.database);

    let authority = LiveAuthority::new(6);
    let surface = authority.surface();
    let proposal = proposed_snapshot(&surface, 8);

    let gate = EventLedgerPromotionGate::with_db(Arc::clone(&database));
    let adapter = LoopPromotionGate::new(&gate);
    let ticket = adapter
        .submit(sample_request(Uuid::now_v7(), proposal.clone()))
        .expect("submit");

    let rationale = "latency regression unacceptable for MT-170";
    gate.record_rejection(
        &ticket,
        PromotionRejection {
            rejected_by: OperatorId::new("operator-strict"),
            rejected_at_utc: Utc::now(),
            rejection_reason: rationale.to_string(),
        },
    )
    .expect("record operator rejection");

    // FRESH gate: the rejection is re-read from the store with the
    // rationale preserved, and progression stays blocked.
    let fresh_gate = EventLedgerPromotionGate::with_db(Arc::clone(&database));
    let fresh_adapter = LoopPromotionGate::new(&fresh_gate);
    match try_progress(&fresh_adapter, &ticket, &surface, &proposal).unwrap_err() {
        GateError::ReviewRejected { rationale: r } => assert_eq!(r, rationale),
        other => panic!("expected ReviewRejected from the re-read; got {other:?}"),
    }
    assert_eq!(
        authority.promotions(),
        0,
        "promote must never be reached for a persisted Rejected ticket"
    );
    assert_eq!(authority.value(), 6);

    // EventLedger proof: PROMOTION_REJECTED with the rationale.
    let events = database
        .list_kernel_events_for_aggregate(
            PROMOTION_TICKET_AGGREGATE_TYPE,
            &ticket.ticket_id.to_string(),
        )
        .await
        .expect("list promotion ticket ledger events");
    let rejected = events
        .iter()
        .find(|event| event.event_type == KernelEventType::PromotionRejected)
        .expect("PROMOTION_REJECTED event must persist in kernel_event_ledger");
    assert_eq!(rejected.payload["status"], json!("rejected"));
    assert_eq!(
        rejected.payload["rejection"]["rejection_reason"],
        json!(rationale)
    );

    drop(database);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_stored_approval_unblocks_exactly_one_promotion() {
    let backend = embedded_or_environment_blocked().await;
    let database = Arc::clone(&backend.database);

    let authority = LiveAuthority::new(6);
    let surface = authority.surface();
    let proposal = proposed_snapshot(&surface, 8);

    let gate = EventLedgerPromotionGate::with_db(Arc::clone(&database));
    let adapter = LoopPromotionGate::new(&gate);
    let ticket = adapter
        .submit(sample_request(Uuid::now_v7(), proposal.clone()))
        .expect("submit");

    // Before the operator decides, progression is blocked (same invariant).
    let err = try_progress(&adapter, &ticket, &surface, &proposal).unwrap_err();
    assert!(matches!(err, GateError::ReviewPending));
    assert_eq!(authority.promotions(), 0);

    let approval = PromotionApproval {
        approved_by: OperatorId::new("operator-prime"),
        approved_at_utc: Utc::now(),
        signoff_evidence_id: Uuid::now_v7(),
    };
    gate.record_approval(&ticket, approval.clone())
        .expect("record operator approval");

    // FRESH gate: the persisted approval unblocks promotion exactly once and
    // the live authority value advances.
    let fresh_gate = EventLedgerPromotionGate::with_db(Arc::clone(&database));
    let fresh_adapter = LoopPromotionGate::new(&fresh_gate);
    let reloaded = try_progress(&fresh_adapter, &ticket, &surface, &proposal)
        .expect("persisted approval must unblock promotion");
    assert_eq!(
        reloaded, approval,
        "approval audit metadata (who/when/signoff) must round-trip via the store"
    );
    assert_eq!(
        authority.promotions(),
        1,
        "exactly one authority write after approval (no double-mutation)"
    );
    assert_eq!(authority.value(), 8, "live top_k must carry the approved value");

    // EventLedger proof: PROMOTION_ACCEPTED persisted alongside the request
    // (append-only audit history).
    let events = database
        .list_kernel_events_for_aggregate(
            PROMOTION_TICKET_AGGREGATE_TYPE,
            &ticket.ticket_id.to_string(),
        )
        .await
        .expect("list promotion ticket ledger events");
    assert!(events
        .iter()
        .any(|event| event.event_type == KernelEventType::PromotionRequested));
    let accepted = events
        .iter()
        .find(|event| event.event_type == KernelEventType::PromotionAccepted)
        .expect("PROMOTION_ACCEPTED event must persist in kernel_event_ledger");
    assert_eq!(accepted.payload["status"], json!("approved"));
    assert_eq!(
        accepted.payload["approval"]["approved_by"],
        json!("operator-prime")
    );

    drop(database);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}

/// The outcome of a capsule and the pin of a memory go through the real submitter into the store,
/// and a new submitter reads the pin back. An unpin takes it away again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_capsule_outcome_and_memory_pin_are_stored_and_read_back() {
    let backend = embedded_or_environment_blocked().await;
    let database = Arc::clone(&backend.database);
    let submitter = SurrealKernelActionSubmitter::with_db(Arc::clone(&database));
    let (capsule_id, memory_id) = (Uuid::now_v7(), Uuid::now_v7());

    let pack = [MemoryPackItemRef {
        memory_id,
        pinned: false,
    }];
    let mut scores = HashMap::from([(memory_id, 0.5)]);
    let outcome_receipt = OutcomeFeedbackLoop::new(&submitter)
        .record_outcome(
            capsule_id,
            CapsuleOutcome::Pass {
                mt_id: "MT-168".to_string(),
                validator_verdict_id: Uuid::now_v7(),
            },
            &mut scores,
            &pack,
            &TuningParams {
                per_item_decay_per_use: 0.0,
                ..TuningParams::default()
            },
        )
        .expect("attach the outcome");
    assert!(scores[&memory_id] > 0.5);
    let events = database
        .list_kernel_events_for_aggregate(MEMORY_CAPSULE_AGGREGATE_TYPE, &capsule_id.to_string())
        .await
        .expect("read the events of the capsule");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["catalog_action_id"], json!(OUTCOME_ATTACH_ACTION_ID));
    let stored = &events[0].payload["write_box_envelope"]["payload"];
    assert_eq!(stored["outcome_receipt_id"], json!(outcome_receipt.receipt_id));
    assert_eq!(stored["attribution"]["outcome"]["outcome"], json!("pass"));

    for pinned in [true, false] {
        let receipt = PinIpcService::new(&submitter)
            .set(SetPinRequest {
                item_id: memory_id,
                pinned,
                reason: "core memory".to_string(),
                actor_id: "KERNEL_BUILDER".to_string(),
                session_id: "mt-172-pin-session".to_string(),
            })
            .expect("store the pin state");
        assert_eq!(receipt.pinned, pinned);
        let fresh = SurrealKernelActionSubmitter::with_db(Arc::clone(&database));
        let listed: Vec<Uuid> = fresh
            .list_pinned()
            .expect("read the pins with a new submitter")
            .iter()
            .map(|item| item.memory_id)
            .collect();
        assert_eq!(listed, if pinned { vec![memory_id] } else { vec![] });
    }
    let events = database
        .list_kernel_events_for_aggregate(MEMORY_PIN_AGGREGATE_TYPE, &memory_id.to_string())
        .await
        .expect("read the events of the memory");
    let actions: Vec<_> = events
        .iter()
        .map(|event| event.payload["catalog_action_id"].clone())
        .collect();
    assert_eq!(actions, [json!(PIN_MEMORY_ACTION_ID), json!(UNPIN_MEMORY_ACTION_ID)]);

    drop(submitter);
    drop(database);
    backend
        .close_and_remove()
        .await
        .expect("close and remove the embedded test store");
}
