//! The load-bearing [`SwarmCoordinator`].
//!
//! Owns the single spawn path, the session registry, the two-level fan-out
//! bound (concurrency semaphore + monotonic lifetime ceiling), the
//! claim-lease/TTL/reaper machinery, the failure-fingerprint circuit breaker,
//! and the budget-as-data ledger. It is generic over an injected
//! [`ModelSessionFactory`] and a [`SwarmEventSink`] so it carries no
//! candle/llama specifics and is fully exercisable with a real controllable
//! worker adapter in tests.

use std::collections::{hash_map::Entry, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::llm::{LlmClient, LlmInvocationContext, LlmInvocationEvidenceOwner};
use crate::model_runtime::{
    CancellationToken, GenerateRequest, ModelId, ProviderKind, TokenStream,
};
use crate::process_ledger::{
    ActiveProcessLifecycle, ScopedKillOutcome, LedgerBatcher, LedgerEventKind, ProcessEngineKind,
    ProcessOwnershipRecordId, ProcessStart, ProcessStop, ScopedReclaim, ScopedReclaimTrigger,
    StopRecordOutcome,
};
use crate::storage::surreal::{
    CapturedModelLaneOperation, SurrealStorage, SurrealWorkspaceSettingsStore,
};

use super::breaker::{AdmitDecision, BreakerConfig, FailureFingerprint, FailureFingerprintBreaker};
use super::checkout_lease::{CheckoutLeaseGuard, CloudBatchCheckout};
use super::error::{SwarmError, SwarmResult};
use super::events::{SwarmEvent, SwarmEventSink};
use super::factory::{LiveSession, ModelSessionFactory, SessionReadyHook, SessionTeardown};
use super::ids::{
    BudgetRemaining, ModelInstanceId, PersonRunLimits, RoutingAttemptIdentity, RunBudget,
    SpawnRequest,
};
use super::model_lane::{
    build_failed_launch_records, build_successful_launch_records, DexterityLaunchAdapterKind,
    CloudRevocationCleanupIdentity, CloudRevocationCleanupPhase, CloudRevocationCleanupProgress,
    CloudRevocationCleanupTarget,
    DexterityLaunchAdapterRegistry, DexterityLaunchAdapterRequest, LaunchAuthority,
    ModelLaneDownstreamContextBundle, ModelLaneKind, ModelLaneMessageRecord, ModelLaneRecord,
    ModelLaneRunRecord, ModelLaneStatus, ModelLaneStore, NewModelLane,
    NewModelLaneContextBundleArtifactBinding, NewModelLaneMessage, RuntimeBinding as ModelLaneRuntimeBinding,
};
use super::resource_scope::{ExactResourceScopeAttribution, ResourceScope, ScopeDenied};
use super::state::ModelSessionState;
use crate::kernel::{KernelActor, ModelAdapter, ModelAdapterOutput, ModelAdapterRequest};

/// Static error classes of the first orderly-drain pass, which the retry otherwise replaces.
/// Prints nothing from the error itself; opt-in through the shared diagnostics probe.
#[cfg(feature = "test-utils")]
fn report_first_drain_pass_fault(error: &SwarmError) {
    use crate::storage::surreal::resource_authority::diagnostics_projection_probe;

    const CLASSES: [(&str, &str); 13] = [
        (
            "Dexterity terminal lane state record exceeded",
            "terminal_exceeded",
        ),
        (
            "Dexterity terminal lane state record failed: model lane authority denied",
            "terminal_authority",
        ),
        (
            "Dexterity terminal lane state record failed: model lane resource scope denied",
            "terminal_scope",
        ),
        (
            "Dexterity terminal lane state record failed: invalid model lane input",
            "terminal_input",
        ),
        (
            "Dexterity terminal lane state record failed: model lane idempotency conflict",
            "terminal_conflict",
        ),
        (
            "Dexterity terminal lane state record failed: model lane not found",
            "terminal_not_found",
        ),
        (
            "Dexterity terminal lane state record failed: model lane integrity violation",
            "terminal_integrity",
        ),
        (
            "Dexterity terminal lane state record failed: model lane storage error",
            "terminal_storage",
        ),
        (
            "Dexterity terminal lane state record failed: model lane embedded SurrealDB error",
            "terminal_surreal",
        ),
        ("This transaction can be retried", "transaction_retryable"),
        ("SWARM_EVENT_SINK_FAILED", "event_sink"),
        ("cleanup-pending receipt also failed", "pending_receipt"),
        ("teardown failed", "teardown"),
    ];
    let text = error.to_string();
    let mut known = false;
    for (fragment, class) in CLASSES {
        if text.contains(fragment) {
            known = true;
            diagnostics_projection_probe("drain_first_pass", class);
        }
    }
    if !known {
        diagnostics_projection_probe("drain_first_pass", "other");
    }
}

fn expected_no_os_capability_receipt_ref(
    authority_instance_id: ModelInstanceId,
    caller_session: &str,
    adapter_kind: &DexterityLaunchAdapterKind,
    run_id: &str,
    lane_id: &str,
) -> String {
    format!(
        "dexterity-no-os-launch://{}/{}/{}/{}/{}",
        authority_instance_id,
        caller_session,
        adapter_kind.as_str(),
        run_id,
        lane_id
    )
}

fn validate_no_os_launch_caller(
    request: &DexterityLaunchAdapterRequest,
    caller: &DexterityNoOsLaunchCaller,
) -> SwarmResult<()> {
    if caller.caller_session.trim().is_empty() {
        return Err(SwarmError::LedgerFailed(
            "Dexterity no-OS launch requires caller_session".into(),
        ));
    }
    if caller.caller_session != request.owner_session {
        return Err(SwarmError::LedgerFailed(format!(
            "Dexterity no-OS caller_session {} does not match owner_session {}",
            caller.caller_session, request.owner_session
        )));
    }
    if caller.adapter_kind != request.adapter_kind {
        return Err(SwarmError::LedgerFailed(format!(
            "Dexterity no-OS caller adapter {} does not match request adapter {}",
            caller.adapter_kind.as_str(),
            request.adapter_kind.as_str()
        )));
    }
    if caller.run_id != request.run_id || caller.lane_id != request.lane_id {
        return Err(SwarmError::LedgerFailed(format!(
            "Dexterity no-OS caller receipt is bound to run_id {} lane_id {}, not run_id {} lane_id {}",
            caller.run_id, caller.lane_id, request.run_id, request.lane_id
        )));
    }
    let expected = expected_no_os_capability_receipt_ref(
        caller.authority_instance_id,
        &caller.caller_session,
        &caller.adapter_kind,
        &caller.run_id,
        &caller.lane_id,
    );
    if caller.capability_receipt_ref != expected {
        return Err(SwarmError::LedgerFailed(format!(
            "Dexterity no-OS launch requires capability receipt {expected}"
        )));
    }
    Ok(())
}

pub(super) fn parse_routing_model_instance_id(value: &str) -> SwarmResult<ModelInstanceId> {
    let (model_id, instance) = value.rsplit_once('#').ok_or_else(|| {
        SwarmError::LedgerFailed(format!("invalid routing model instance id {value}"))
    })?;
    let model_id = uuid::Uuid::parse_str(model_id)
        .map(ModelId::from)
        .map_err(|err| {
            SwarmError::LedgerFailed(format!("invalid routing model id in {value}: {err}"))
        })?;
    let instance = instance.parse::<u32>().map_err(|err| {
        SwarmError::LedgerFailed(format!(
            "invalid routing instance ordinal in {value}: {err}"
        ))
    })?;
    Ok(ModelInstanceId::new(model_id, instance))
}

/// Reconcile a worker-side stale claim only when cancellation is the canonical
/// terminal authority for this exact stage attempt and runtime instance.
async fn canonical_cancelled_routing_dispatch(
    store: &super::routing_execution::ModelLaneRoutingExecutionStore,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
    expected_instance_id: Option<&str>,
) -> Result<Option<super::routing_execution::ModelLaneRoutingStageDispatch>, String> {
    let Some(execution) = store.transition_snapshot(&claim.execution_id).await? else {
        return Ok(None);
    };
    let Some(stage) = execution.stages.get(&claim.stage_id) else {
        return Ok(None);
    };
    if stage.state != super::routing_execution::ModelLaneRoutingStageStateKind::Cancelled
        || stage.attempt != claim.attempt
        || expected_instance_id
            .is_some_and(|expected| stage.instance_id.as_deref() != Some(expected))
    {
        return Ok(None);
    }
    Ok(Some(
        super::routing_execution::ModelLaneRoutingStageDispatch {
            stage_id: claim.stage_id.clone(),
            dispatch_target: claim.dispatch_target,
            state: super::routing_execution::ModelLaneRoutingStageStateKind::Cancelled,
            instance_id: stage.instance_id.clone(),
            detail: stage.detail.clone(),
        },
    ))
}

/// Longest wait for the routing sources of one heartbeat. The stream of a generating stage is not polled
/// meanwhile, and the stage lease lasts 30 s. The write that follows the capture is not covered: it has
/// only the statement timeout of the store.
const ROUTING_HEARTBEAT_CAPTURE_LIMIT: Duration = Duration::from_secs(5);

/// Pause before a heartbeat that could not be stored is tried again.
const ROUTING_HEARTBEAT_RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
enum RoutingHeartbeatError {
    /// The authority could not be read in time, or the failure does not show why. That says nothing
    /// about the caller's own authority.
    #[error("the routing authority gave no clear answer: {0}")]
    Unknown(String),
    /// The caller's own Update was refused.
    #[error("the routing authority was refused: {0}")]
    Refused(String),
    /// The authority holds, but the heartbeat was not stored.
    #[error("{0}")]
    Rejected(String),
}

/// A capture reports every failure of its run check with this text, a storage delay included.
const ROUTING_CAPTURE_AMBIGUOUS: &str = "routing captured scope differs";

/// Whether a failed capture was delayed or does not show why it failed. Every other failure counts as a
/// refusal. So does a `Denied` that comes from a failed sign-in, because it carries nothing else.
fn routing_capture_is_unknown(
    error: &crate::storage::surreal::resource_authority::ResourceAuthorityError,
) -> bool {
    use crate::storage::surreal::resource_authority::ResourceAuthorityError;

    match error {
        ResourceAuthorityError::Storage(error) => surreal_failure_was_delayed(error),
        ResourceAuthorityError::InvalidInput(reason) => *reason == ROUTING_CAPTURE_AMBIGUOUS,
        _ => false,
    }
}

fn surreal_failure_was_delayed(error: &crate::storage::surreal::SurrealStorageError) -> bool {
    use crate::storage::surreal::{
        retry::{classify_surreal_storage_error, RetryClass},
        SurrealStorageError,
    };

    matches!(
        error,
        SurrealStorageError::TransactionSettlementPending { .. }
            | SurrealStorageError::ResourceAuthorityUnavailable
            | SurrealStorageError::StatementTimeout { .. }
            | SurrealStorageError::StatementBudgetExhausted { .. }
    ) || classify_surreal_storage_error(error) == RetryClass::RetryableTransient
}

/// What a failed store call says about the stage that needed it. Only a definite failure may store the
/// stage as `Failed`, because that starts the cloud stage of a local-first execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoutingStoreFailure {
    /// The records or the contract are wrong, so another attempt gives the same result.
    Definite,
    /// The store was busy.
    Delayed,
    /// Neither can be shown.
    Unknown,
}

fn classify_routing_store_failure(
    error: &super::model_lane::ModelLaneError,
) -> RoutingStoreFailure {
    use super::model_lane::ModelLaneError;
    use crate::storage::surreal::{
        retry::{classify_storage_error, RetryClass},
        SurrealStorageError,
    };

    match error {
        ModelLaneError::Surreal(error) if surreal_failure_was_delayed(error) => {
            RoutingStoreFailure::Delayed
        }
        ModelLaneError::Storage(error)
            if classify_storage_error(error) == RetryClass::RetryableTransient =>
        {
            RoutingStoreFailure::Delayed
        }
        error if routing_error_text_is_inconclusive(&error.to_string()) => {
            RoutingStoreFailure::Unknown
        }
        ModelLaneError::InvalidInput(_)
        | ModelLaneError::AuthorityDenied(_)
        | ModelLaneError::ScopeDenied(_)
        | ModelLaneError::IdempotencyConflict(_)
        | ModelLaneError::AmbiguousLookup(_)
        | ModelLaneError::NotFound(_)
        | ModelLaneError::RecoveryProvenanceUnverifiable
        | ModelLaneError::IntegrityViolation(_)
        | ModelLaneError::Json(_)
        | ModelLaneError::Surreal(
            SurrealStorageError::InvalidModelLaneRecord { .. }
            | SurrealStorageError::InvalidCloudModelLaneRecord { .. },
        ) => RoutingStoreFailure::Definite,
        ModelLaneError::Surreal(_) | ModelLaneError::Storage(_) => RoutingStoreFailure::Unknown,
    }
}

/// Whether the text of an error names a delay, or a refusal that can hide one. The execution store
/// reports only text. After a real refusal nothing can be stored for the stage anyway.
fn routing_error_text_is_inconclusive(text: &str) -> bool {
    crate::storage::surreal::retry::message_marks_transaction_conflict(text)
        || [
            ROUTING_CAPTURE_AMBIGUOUS,
            "has an unresolved settlement; retry is forbidden",
            "resource authority infrastructure is unavailable",
            "embedded statement attempt exceeded the",
            "embedded statement was not dispatched",
            // A lost or busy fence, reported as an invalid record.
            "ContextBundle coordination",
            "resource authority denied",
            "protected transaction requires an authenticated record-user envelope",
        ]
        .iter()
        .any(|marker| text.contains(marker))
}

/// Whether the text of a failed execution read names a damaged or missing record. Any other text does
/// not prove a definite failure.
fn routing_read_text_is_definite(text: &str) -> bool {
    !routing_error_text_is_inconclusive(text)
        && [
            "invalid model-lane authority record: ",
            "model lane integrity violation: ",
            "model lane not found: ",
        ]
        .iter()
        .any(|marker| text.contains(marker))
}

/// Starts the error of a generation whose terminal event could not be stored.
const TERMINAL_EVENT_REJECTED: &str = "terminal event persistence rejected: ";

/// Whether a generation ended only because the store of its terminal event was delayed. The message of a
/// provider never counts, whatever it says.
fn routing_generation_ended_on_store_delay(
    error: &crate::model_runtime::ModelRuntimeError,
) -> bool {
    let crate::model_runtime::ModelRuntimeError::GenerateError(message) = error else {
        return false;
    };
    message
        .strip_prefix(TERMINAL_EVENT_REJECTED)
        .is_some_and(|stored| {
            !stored.contains("; provider result: ") && routing_error_text_is_inconclusive(stored)
        })
}

/// What a snapshot says about the claim of a stage whose dispatch ended with an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoutingOriginClaim {
    /// Ours, and its lease still runs.
    Current,
    /// Ours, but its lease has ended: nothing can be stored for it, and a recover can schedule it.
    Expired,
    /// Stored as ended, or claimed by another attempt.
    Gone,
}

fn routing_origin_claim(
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
    stored_attempt: u32,
    stored_fencing_token: Option<&str>,
    stored_lease_owner: Option<&str>,
    stored_lease_end_unix_ms: Option<u64>,
    now_unix_ms: i64,
) -> RoutingOriginClaim {
    if stored_attempt != claim.attempt
        || stored_fencing_token != Some(claim.fencing_token.as_str())
        || stored_lease_owner != Some(claim.lease_owner.as_str())
    {
        return RoutingOriginClaim::Gone;
    }
    let now = u64::try_from(now_unix_ms).unwrap_or(0);
    if stored_lease_end_unix_ms.is_none_or(|end| end < now) {
        RoutingOriginClaim::Expired
    } else {
        RoutingOriginClaim::Current
    }
}

/// Why a stage did not get the stored records that its launch needs.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RoutingRunFailure {
    Definite(String),
    /// Delayed or unknown: the stage must be stored neither as `Failed` nor as `Cancelled`.
    Unsettled(String),
    /// The authority of this lane is gone for good. Not a `Failed` stage: that would start the cloud
    /// stage of a local-first execution.
    Refused(String),
}

/// Reads a stored record that a launch needs. A delayed read is tried again while the lease leaves room.
async fn read_before_routing_launch<T, F, Fut>(
    record: &str,
    lease_ends_at_unix_ms: Option<u64>,
    mut read: F,
) -> Result<T, RoutingRunFailure>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, super::model_lane::ModelLaneError>>,
{
    loop {
        let limit = routing_run_read_limit(lease_ends_at_unix_ms, Utc::now().timestamp_millis());
        let error = match tokio::time::timeout(limit, Box::pin(read())).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => error,
            Err(_) => {
                return Err(RoutingRunFailure::Unsettled(format!(
                    "routing launch {record} read did not end within the stage lease"
                )));
            }
        };
        let detail = format!("routing launch {record} read failed: {error}");
        if classify_routing_store_failure(&error) == RoutingStoreFailure::Definite {
            return Err(RoutingRunFailure::Definite(detail));
        }
        if !routing_lease_allows_retry(lease_ends_at_unix_ms, Utc::now().timestamp_millis()) {
            return Err(RoutingRunFailure::Unsettled(detail));
        }
        tokio::time::sleep(ROUTING_HEARTBEAT_RETRY).await;
    }
}

/// The restart generation for the launch of a stage, from its stored lane: status, whether it is a
/// cloud lane, and generation. The attempt does not give it: an attempt can end before its lane is stored.
pub(super) fn routing_launch_generation(
    stored: Option<(&ModelLaneStatus, bool, i64)>,
) -> Result<i64, RoutingRunFailure> {
    let Some((status, cloud, generation)) = stored else {
        return Ok(0);
    };
    if cloud {
        return Err(RoutingRunFailure::Definite(format!(
            "routing stage cannot launch its cloud lane again: one consent covers one launch, and generation {generation} is stored as {}",
            status.as_str()
        )));
    }
    match status {
        ModelLaneStatus::Failed | ModelLaneStatus::Cancelled => {
            generation.checked_add(1).ok_or_else(|| {
                RoutingRunFailure::Definite("routing stage lane generation overflowed".to_owned())
            })
        }
        // The output of a stage is stored together with its success and before its lane completes, so
        // this lane was completed by something else and there is no output left to record.
        ModelLaneStatus::Completed => Err(RoutingRunFailure::Definite(format!(
            "routing stage cannot launch its lane again: generation {generation} is already completed"
        ))),
        ModelLaneStatus::Planned
        | ModelLaneStatus::Ready
        | ModelLaneStatus::Running
        | ModelLaneStatus::Waiting
        | ModelLaneStatus::Reclaimable => Err(RoutingRunFailure::Unsettled(format!(
            "generation {generation} of the stage lane has not ended yet: it is stored as {}",
            status.as_str()
        ))),
    }
}

/// Reads the caller's own Update for one step of a stage. The returned sources hold the authority
/// publication lock, so they must not outlive that step.
async fn capture_routing_step_sources(
    store: &super::model_lane::ModelLaneStore,
    execution_id: &str,
) -> Result<
    Arc<crate::storage::surreal::resource_authority::RoutingOriginalSources>,
    RoutingHeartbeatError,
> {
    let capture = store.surreal_storage().capture_routing_original_sources(
        store,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
        "fs.write",
        String::new(),
        execution_id.to_owned(),
        None,
        None,
        false,
    );
    match tokio::time::timeout(ROUTING_HEARTBEAT_CAPTURE_LIMIT, Box::pin(capture)).await {
        Ok(Ok(sources)) => Ok(sources),
        Ok(Err(error)) if routing_capture_is_unknown(&error) => {
            Err(RoutingHeartbeatError::Unknown(error.to_string()))
        }
        Ok(Err(error)) => Err(RoutingHeartbeatError::Refused(error.to_string())),
        Err(_) => Err(RoutingHeartbeatError::Unknown(format!(
            "its capture exceeded {ROUTING_HEARTBEAT_CAPTURE_LIMIT:?}"
        ))),
    }
}

/// Like `capture_routing_step_sources`, but asks again after an unclear answer while the lease leaves room.
async fn capture_routing_step_sources_within_lease(
    store: &super::model_lane::ModelLaneStore,
    execution_id: &str,
    lease_ends_at_unix_ms: Option<u64>,
) -> Result<
    Arc<crate::storage::surreal::resource_authority::RoutingOriginalSources>,
    RoutingHeartbeatError,
> {
    loop {
        match capture_routing_step_sources(store, execution_id).await {
            Err(RoutingHeartbeatError::Unknown(_))
                if routing_lease_allows_retry(
                    lease_ends_at_unix_ms,
                    Utc::now().timestamp_millis(),
                ) =>
            {
                tokio::time::sleep(ROUTING_HEARTBEAT_RETRY).await;
            }
            outcome => return outcome,
        }
    }
}

/// The input of a claimed stage. A delayed read is tried again while the lease leaves room.
async fn routing_stage_input(
    execution_store: &super::routing_execution::ModelLaneRoutingExecutionStore,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
) -> Result<String, String> {
    loop {
        let read = execution_store.stage_input_envelope(&claim.execution_id, &claim.stage_id);
        match Box::pin(read).await {
            Err(error)
                if routing_error_text_is_inconclusive(&error)
                    && routing_lease_allows_retry(
                        Some(claim.lease_expires_at_unix_ms),
                        Utc::now().timestamp_millis(),
                    ) =>
            {
                tokio::time::sleep(ROUTING_HEARTBEAT_RETRY).await;
            }
            outcome => return outcome,
        }
    }
}

/// Renews the lease of `claim` once and returns when the new lease ends.
async fn heartbeat_routing_stage(
    store: &super::model_lane::ModelLaneStore,
    execution_store: &super::routing_execution::ModelLaneRoutingExecutionStore,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
    state: super::routing_execution::ModelLaneRoutingStageStateKind,
    instance_id: Option<String>,
    lane_id: Option<String>,
    request_message_ref: Option<String>,
) -> Result<Option<u64>, RoutingHeartbeatError> {
    let sources = capture_routing_step_sources(store, &claim.execution_id).await?;
    crate::storage::surreal::resource_authority::with_routing_original_sources(
        sources,
        execution_store.heartbeat_claim(claim, state, instance_id, lane_id, request_message_ref),
    )
    .await
    .map(|execution| routing_lease_end(&execution, claim))
    .map_err(RoutingHeartbeatError::Rejected)
}

/// Renews the lease of `claim` right before its launch, so that the start of the session has a whole
/// lease. The store refuses a renewal that comes after the present lease.
async fn renew_routing_lease_before_launch(
    store: &super::model_lane::ModelLaneStore,
    execution_store: &super::routing_execution::ModelLaneRoutingExecutionStore,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
    instance_id: &str,
    lease_ends_at_unix_ms: Option<u64>,
) -> Result<(), String> {
    use super::routing_execution::ModelLaneRoutingStageStateKind::InFlight;
    loop {
        let renewal = heartbeat_routing_stage(
            store,
            execution_store,
            claim,
            InFlight,
            Some(instance_id.to_owned()),
            None,
            None,
        );
        let Err(error) = Box::pin(renewal).await else {
            return Ok(());
        };
        let delayed = match &error {
            RoutingHeartbeatError::Unknown(_) => true,
            RoutingHeartbeatError::Refused(_) => false,
            RoutingHeartbeatError::Rejected(detail) => routing_error_text_is_inconclusive(detail),
        };
        if !delayed
            || !routing_lease_allows_retry(lease_ends_at_unix_ms, Utc::now().timestamp_millis())
        {
            return Err(error.to_string());
        }
        tokio::time::sleep(ROUTING_HEARTBEAT_RETRY).await;
    }
}

/// After a failed heartbeat: the stored cancellation of this attempt, or `None` when its claim is still
/// current. Both reads run under the same sources, so a withdrawal cannot come between them.
async fn reconcile_failed_routing_heartbeat(
    store: &super::model_lane::ModelLaneStore,
    execution_store: &super::routing_execution::ModelLaneRoutingExecutionStore,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
    instance_id: Option<&str>,
) -> Result<Option<super::routing_execution::ModelLaneRoutingStageDispatch>, RoutingHeartbeatError>
{
    let sources = capture_routing_step_sources(store, &claim.execution_id).await?;
    crate::storage::surreal::resource_authority::with_routing_original_sources(sources, async {
        let cancelled =
            canonical_cancelled_routing_dispatch(execution_store, claim, instance_id).await?;
        if cancelled.is_none() {
            execution_store.validate_active_claim(claim).await?;
        }
        Ok::<_, String>(cancelled)
    })
    .await
    .map_err(RoutingHeartbeatError::Rejected)
}

/// Notes why the launch of a stage was refused for good and returns that as its error.
fn refuse_routing_launch(
    refused_launches: &Mutex<std::collections::HashMap<String, String>>,
    stage_id: &str,
    detail: &str,
) -> SwarmError {
    let reason = format!("routing stage {stage_id} was not launched: {detail}");
    refused_launches
        .lock()
        .expect("refused routing launches poisoned")
        .insert(stage_id.to_owned(), reason.clone());
    SwarmError::LedgerFailed(reason)
}

fn mark_routing_stage_unsettled(
    unsettled_stages: &Mutex<std::collections::HashSet<String>>,
    stage_id: &str,
) {
    unsettled_stages
        .lock()
        .expect("unsettled routing stages poisoned")
        .insert(stage_id.to_owned());
}

/// Ends the dispatch of a stage with an error and leaves the stage in flight. `Failed` would start the
/// cloud stage, and `Cancelled` would keep a recover from scheduling the stage again. A cancellation that
/// was stored first wins.
async fn leave_routing_stage_unsettled(
    unsettled_stages: &Mutex<std::collections::HashSet<String>>,
    store: &super::model_lane::ModelLaneStore,
    execution_store: &super::routing_execution::ModelLaneRoutingExecutionStore,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
    instance_id: Option<&str>,
    detail: &str,
) -> SwarmResult<super::routing_execution::ModelLaneRoutingStageDispatch> {
    if let Ok(Some(cancelled)) =
        reconcile_failed_routing_heartbeat(store, execution_store, claim, instance_id).await
    {
        return Ok(cancelled);
    }
    mark_routing_stage_unsettled(unsettled_stages, &claim.stage_id);
    Err(SwarmError::LedgerFailed(format!(
        "routing stage {} is not settled and stays in flight until its lease ends: {detail}",
        claim.stage_id
    )))
}

/// Awaits `work` while the running stages keep being polled, so that their streams and heartbeats go on.
/// Stages that end meanwhile are queued. `work` is boxed, so that its nesting does not add to this one.
async fn drive_routing_stages_during<S, T>(
    pending: &mut S,
    queued: &mut std::collections::VecDeque<S::Item>,
    mut work: futures::future::BoxFuture<'_, T>,
) -> T
where
    S: futures::Stream + Unpin,
{
    use futures::StreamExt as _;
    loop {
        tokio::select! {
            // Biased so that finished work wins instead of waiting on another stage poll.
            biased;
            outcome = &mut work => return outcome,
            item = pending.next() => match item {
                Some(item) => queued.push_back(item),
                // Nothing left to drive; a plain await cannot deadlock now.
                None => return work.await,
            },
        }
    }
}

/// Whether the stored stage still belongs to `claim`.
async fn routing_claim_is_held(
    store: &super::model_lane::ModelLaneStore,
    execution_store: &super::routing_execution::ModelLaneRoutingExecutionStore,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
) -> Result<bool, RoutingHeartbeatError> {
    let sources = capture_routing_step_sources(store, &claim.execution_id).await?;
    let execution = crate::storage::surreal::resource_authority::with_routing_original_sources(
        sources,
        execution_store.transition_snapshot(&claim.execution_id),
    )
    .await
    .map_err(RoutingHeartbeatError::Rejected)?;
    Ok(execution.is_some_and(|execution| {
        execution.stages.get(&claim.stage_id).is_some_and(|stage| {
            stage.attempt == claim.attempt
                && stage.fencing_token.as_deref() == Some(claim.fencing_token.as_str())
        })
    }))
}

fn routing_lease_end(
    execution: &super::routing_execution::ModelLaneRoutingExecutionState,
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
) -> Option<u64> {
    execution
        .stages
        .get(&claim.stage_id)?
        .lease_expires_at_unix_ms
}

/// How long the run read before a launch may take: until the lease has only room left for the check
/// that follows a failed read.
fn routing_run_read_limit(lease_ends_at_unix_ms: Option<u64>, now_unix_ms: i64) -> Duration {
    let now = u64::try_from(now_unix_ms).unwrap_or(u64::MAX);
    Duration::from_millis(lease_ends_at_unix_ms.unwrap_or(0).saturating_sub(now))
        .saturating_sub(ROUTING_HEARTBEAT_CAPTURE_LIMIT)
}

/// Whether a heartbeat that starts after the pause can still be captured before the lease ends.
fn routing_lease_allows_retry(lease_ends_at_unix_ms: Option<u64>, now_unix_ms: i64) -> bool {
    let needed = ROUTING_HEARTBEAT_RETRY + ROUTING_HEARTBEAT_CAPTURE_LIMIT;
    let Ok(now) = u64::try_from(now_unix_ms) else {
        return false;
    };
    lease_ends_at_unix_ms
        .is_some_and(|end| u128::from(end.saturating_sub(now)) > needed.as_millis())
}

/// Max number of times a single instance may be respawned by the reaper before
/// it is given up on, so a flapping session cannot storm respawns.
pub const DEFAULT_MAX_RESPAWNS_PER_INSTANCE: u32 = 3;

/// Configuration for a coordinator run.
#[derive(Clone, Debug)]
pub struct SwarmConfig {
    pub budget: RunBudget,
    /// Default claim-lease TTL. The reaper reclaims sessions whose lease has
    /// expired past this without a renewal.
    pub lease_ttl: Duration,
    /// How often the reaper scans for expired leases.
    pub reaper_scan_interval: Duration,
    /// How often an operator-chat launch asks whether its login and its right still hold.
    pub launch_access_check: Duration,
    pub breaker: BreakerConfig,
    pub max_respawns_per_instance: u32,
    /// owner_role stamped on process-ledger rows the coordinator writes.
    pub owner_role: String,
    pub provider_invocation_timeout: Duration,
    /// How long a provider may pause between two items. Until its first item, and for an official CLI, only the
    /// invocation timeout counts.
    pub provider_idle_timeout: Duration,
    pub teardown_timeout: Duration,
}

impl SwarmConfig {
    pub fn new(budget: RunBudget) -> Self {
        Self {
            budget,
            lease_ttl: Duration::from_secs(300),
            reaper_scan_interval: Duration::from_secs(5),
            launch_access_check: Duration::from_secs(5),
            breaker: BreakerConfig::default(),
            max_respawns_per_instance: DEFAULT_MAX_RESPAWNS_PER_INSTANCE,
            owner_role: "swarm_coordinator".to_string(),
            provider_invocation_timeout: Duration::from_secs(300),
            provider_idle_timeout: Duration::from_secs(30),
            teardown_timeout: Duration::from_secs(5),
        }
    }

    pub fn with_lease_ttl(mut self, ttl: Duration) -> Self {
        self.lease_ttl = ttl;
        self
    }

    pub fn with_reaper_scan_interval(mut self, interval: Duration) -> Self {
        self.reaper_scan_interval = interval;
        self
    }

    pub fn with_launch_access_check(mut self, interval: Duration) -> Self {
        self.launch_access_check = interval;
        self
    }

    pub fn with_breaker(mut self, breaker: BreakerConfig) -> Self {
        self.breaker = breaker;
        self
    }

    pub fn with_max_respawns(mut self, max: u32) -> Self {
        self.max_respawns_per_instance = max;
        self
    }
    pub fn with_provider_deadlines(mut self, invocation: Duration, idle: Duration) -> Self {
        self.provider_invocation_timeout = invocation;
        self.provider_idle_timeout = idle;
        self
    }

    pub fn with_teardown_timeout(mut self, timeout: Duration) -> Self {
        self.teardown_timeout = timeout;
        self
    }
}

/// A claim lease held by a live session. The reaper reclaims a session whose
/// `expires_at` is in the past.
#[derive(Clone, Debug)]
pub struct ClaimLease {
    pub instance_id: ModelInstanceId,
    pub owner: String,
    pub expires_at: DateTime<Utc>,
}

impl ClaimLease {
    fn is_expired(&self, now: DateTime<Utc>) -> bool {
        now >= self.expires_at
    }
}

pub(crate) struct BoundOperatorChatLaunch {
    original: Arc<super::operator_chat::CapturedOperatorChatLaunch>,
    committed_request: SpawnRequest,
    spawn_generation: u64,
}

impl BoundOperatorChatLaunch {
    pub(crate) fn selection_json(&self) -> &serde_json::Value {
        self.original.selection_json()
    }

    pub(crate) fn original_request_json(&self) -> &serde_json::Value {
        self.original.original_request_json()
    }

    pub(crate) fn committed_launch_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(&self.committed_request)
    }

    pub(crate) fn instance_id(&self) -> ModelInstanceId {
        self.committed_request.instance_id
    }

    pub(crate) fn spawn_generation(&self) -> u64 { self.spawn_generation }

    pub(crate) fn committed_request(&self) -> &SpawnRequest { &self.committed_request }

    pub(crate) fn launch_contract(&self) -> Option<&super::model_lane::DexterityLaunchContract> {
        self.committed_request.dexterity_launch.as_ref()
    }
}

/// One entry in the session registry. Holds everything needed to drive,
/// observe, cancel, and ledger-stop a live session.
pub struct SessionHandle {
    original_operator_chat_launch: Option<Arc<BoundOperatorChatLaunch>>,
    validator_producer: Option<Arc<ValidatorProducerKey>>,
    pub instance_id: ModelInstanceId,
    /// Monotonic registry incarnation. A stale generation future may retain the
    /// same stable ModelInstanceId after recovery respawns it, so terminal
    /// cleanup must match this incarnation before touching the current handle.
    spawn_generation: u64,
    routing_attempt: Option<super::ids::RoutingAttemptIdentity>,
    pub state: ModelSessionState,
    pub lease: ClaimLease,
    pub cancel: CancellationToken,
    /// The `ModelId` the factory's load returned. Retained so teardown can free
    /// exactly this model from a shared runtime (D1).
    pub model_id: ModelId,
    pub process_record_id: ProcessOwnershipRecordId,
    pub os_pid: u32,
    pub ledger_os_pid: Option<u32>,
    pub ledger_engine_kind_override: Option<ProcessEngineKind>,
    pub ledger_start_override: Option<ProcessStart>,
    pub ledger_lifecycle: Option<Arc<ActiveProcessLifecycle>>,
    pub process_engine_kind: ProcessEngineKind,
    /// A cloud model that the person's own key pays for.
    paid_cloud: bool,
    pub parent_session_id: String,
    pub runtime: Arc<dyn crate::model_runtime::ModelRuntime>,
    /// Application generation authority. The runtime field above is retained
    /// only for lifecycle/control operations such as cancel, score, and teardown.
    pub llm_client: Arc<dyn LlmClient>,
    /// Retryable async teardown that frees the engine resource. Retained until
    /// teardown and the matching process-ledger STOP have both succeeded.
    teardown: Option<SessionTeardown>,
    /// Secondary publication committed only after all launch persistence and
    /// the Ready transition succeed.
    ready_hook: Option<SessionReadyHook>,
    /// Cross-process checkout locks retained through teardown + durable STOP.
    _checkout_lease: Option<CheckoutLeaseGuard>,
    cleanup: Option<PendingSessionCleanup>,
    /// Held for the lifetime of the slot; dropping it returns the permit.
    permit: Option<RunSlot>,
    started_at: DateTime<Utc>,
    profile_deadline: Option<tokio::time::Instant>,
    /// Board/lineage grouping (rank-2): the swarm + VM/sandbox worktree this
    /// session belongs to, copied from the SpawnRequest. Lets the operator board
    /// group sessions into swimlanes, the ledger STOP metadata record the
    /// grouping, and the Flight Recorder drill down by swarm/worktree. `None`
    /// when the session is ungrouped/ad-hoc.
    swarm_id: Option<String>,
    worktree_id: Option<String>,
    /// Rank-6 committed-memory bytes reserved for this live session. Released
    /// only after terminal teardown, so new sessions are not admitted while a
    /// cancelling VM/model still owns memory.
    committed_memory_bytes: u64,
    /// Dexterity sessions may become Ready only after ModelLane + EventLedger
    /// persistence commits. Non-Dexterity sessions do not use this gate.
    dexterity_model_lane_persisted: bool,
    /// Outcome of this launch's lane save. Unlike the gate above, cloud revocation never clears it.
    dexterity_lane_save: watch::Sender<DexterityLaneSave>,
    /// Grant of the workspace Create under which this launch saves its lane, set when that save is
    /// started. The lane stays bound to it. Empty when no save was started for this handle.
    dexterity_launch_grant: Arc<OnceLock<String>>,
    launch_operation: Option<LaunchOperation>,
    dexterity_run_id: Option<String>,
    dexterity_lane_id: Option<String>,
    dexterity_consent_receipt_id: Option<String>,
}

impl SessionHandle {
    pub fn state(&self) -> ModelSessionState {
        self.state
    }

    /// The swarm this session is grouped under (board swimlane / per-swarm scope).
    pub fn swarm_id(&self) -> Option<&str> {
        self.swarm_id.as_deref()
    }

    /// The VM/sandbox worktree this session runs inside (per-worktree recovery).
    pub fn worktree_id(&self) -> Option<&str> {
        self.worktree_id.as_deref()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RoutingAuthorityCompletionError {
    #[error("routing acknowledgement committed; execution receipt {event_id} for operation {operation_id}; continuation failed: {error}")]
    AcknowledgementCommitted { event_id: String, operation_id: uuid::Uuid, error: SwarmError },
    #[error(transparent)]
    ModelLane(#[from] super::model_lane::ModelLaneError),
    #[error(transparent)]
    Swarm(#[from] SwarmError),
}

/// The execution after its acknowledgement was driven on. Test builds also keep the identity of the
/// observed ACK transaction, for the injected failure after it. That receipt identifies routing
/// execution completion, not the separate RoleEvidence ACK record.
pub(crate) struct RoutingAuthorityCompletion {
    pub batch: super::routing_execution::ModelLaneRoutingDispatchBatch,
    #[cfg(any(test, feature = "test-utils"))]
    pub committed_execution_event_id: String,
    #[cfg(any(test, feature = "test-utils"))]
    pub operation_id: uuid::Uuid,
}

/// A committed routing acknowledgement whose execution has not been driven on yet. A later failure
/// names its receipt.
pub(crate) struct RoutingAuthorityAcknowledgement {
    execution_id: String,
    stage_id: String,
    message_id: String,
    pub committed_execution_event_id: String,
    pub operation_id: uuid::Uuid,
}

#[derive(Clone)]
pub(crate) struct RegisteredValidatorInstance {
    owner: std::sync::Weak<Inner>,
    instance_id: ModelInstanceId,
    spawn_generation: u64,
    model_id: ModelId,
    parent_session_id: String,
}

impl RegisteredValidatorInstance {
    pub(crate) fn instance_id(&self) -> &ModelInstanceId { &self.instance_id }
    pub(crate) fn spawn_generation(&self) -> u64 { self.spawn_generation }
    pub(crate) fn model_id(&self) -> &ModelId { &self.model_id }
    pub(crate) fn parent_session_id(&self) -> &str { &self.parent_session_id }
}

pub(crate) struct ValidatorProducerKey {
    registration_ref: String,
    registered: RegisteredValidatorInstance,
    authorization: Arc<crate::storage::surreal::resource_authority::AuthenticatedValidatorLaunchSeal>,
}

impl ValidatorProducerKey {
    pub(crate) fn authorization_seal(&self) -> &crate::storage::surreal::resource_authority::AuthenticatedValidatorLaunchSeal {
        &self.authorization
    }
    pub(crate) fn registration_ref(&self) -> &str { &self.registration_ref }
    pub(crate) fn instance_id(&self) -> &ModelInstanceId { self.registered.instance_id() }
    pub(crate) fn spawn_generation(&self) -> u64 { self.registered.spawn_generation() }
    pub(crate) fn registered_principal(&self) -> &super::resource_scope::ActorPrincipalId { self.authorization.principal_id() }
    pub(crate) fn account_id(&self) -> &str { self.authorization.account_id() }
    pub(crate) fn authenticated_session_id(&self) -> &str { self.authorization.authenticated_session_id() }
    pub(crate) fn exact_scope(&self) -> &super::resource_scope::ExactResourceScopeAttribution { self.authorization.exact_scope() }
    pub(crate) fn delegating_scope(&self) -> &super::resource_scope::ExactResourceScopeAttribution { self.authorization.delegating_scope() }
    pub(crate) async fn revalidate(&self, storage: &crate::storage::surreal::SurrealStorage)
        -> Result<(), crate::storage::surreal::resource_authority::ResourceAuthorityError>
    { self.authorization.revalidate(storage).await }
}
pub(crate) struct RegisteredValidatorTerminalWitness {
    producer_registration_ref: Option<String>,
    owner: std::sync::Weak<Inner>,
    instance_id: ModelInstanceId,
    spawn_generation: u64,
    model_id: ModelId,
    trace_id: Uuid,
    run_id: String,
    session_id: String,
    generated_tokens: u64,
}

impl RegisteredValidatorTerminalWitness {
    pub(crate) fn instance_id(&self) -> &ModelInstanceId { &self.instance_id }
    pub(crate) fn spawn_generation(&self) -> u64 { self.spawn_generation }
    pub(crate) fn model_id(&self) -> &ModelId { &self.model_id }
    pub(crate) fn trace_id(&self) -> Uuid { self.trace_id }
    pub(crate) fn run_id(&self) -> &str { &self.run_id }
    pub(crate) fn session_id(&self) -> &str { &self.session_id }
    pub(crate) fn generated_tokens(&self) -> u64 { self.generated_tokens }
}

pub(crate) struct RegisteredValidatorReviewOutput {
    output: String,
    terminal: RegisteredValidatorTerminalWitness,
}

impl RegisteredValidatorReviewOutput {
    pub(crate) fn output(&self) -> &str { &self.output }
    pub(crate) fn terminal(&self) -> &RegisteredValidatorTerminalWitness { &self.terminal }
}

struct ValidatorInvocationCapture {
    producer_registration_ref: Option<String>,
    max_output_bytes: usize,
    output: String,
    terminal: Option<RegisteredValidatorTerminalWitness>,
}

pub(crate) struct RegisteredValidatorInvocationObservation {
    trace_id: Uuid,
    capture: Arc<Mutex<ValidatorInvocationCapture>>,
}

impl RegisteredValidatorInvocationObservation {
    pub(crate) fn trace_id(&self) -> Uuid { self.trace_id }
    pub(crate) fn take_output(&mut self) -> SwarmResult<RegisteredValidatorReviewOutput> {
        let mut capture = self.capture.lock().expect("validator capture poisoned");
        let terminal = capture.terminal.take().ok_or_else(|| SwarmError::LedgerFailed(format!(
            "validator invocation {} has no observed completed terminal; retain its operation for settlement",
            self.trace_id,
        )))?;
        Ok(RegisteredValidatorReviewOutput { output: std::mem::take(&mut capture.output), terminal })
    }
}

/// Shared, lock-guarded inner state. Split out so the reaper task can hold an
/// `Arc` to exactly this without owning the whole coordinator.
struct Inner {
    registry: Mutex<HashMap<ModelInstanceId, SessionHandle>>,
    orphan_cleanups: Mutex<HashMap<uuid::Uuid, PendingOrphanCleanup>>,
    breaker: Mutex<FailureFingerprintBreaker>,
    /// Per-instance respawn counters (anti-storm) + budget accounting.
    accounting: Mutex<Accounting>,
    semaphore: Arc<Semaphore>,
    /// rank-6 admission: bounds SIMULTANEOUS cold starts (factory.create / boot)
    /// separately from `semaphore` (run-concurrency). Held only during boot, so a
    /// burst of admitted spawns does not stampede the boot/networking layer.
    cold_start_semaphore: Arc<Semaphore>,
    /// The budget in force: `config.budget` with the limits that the person set.
    budget: Mutex<RunBudget>,
    /// Where the set limits are stored. `None` for a coordinator that no person owns.
    person_limits_source: OnceLock<PersonLimitsSource>,
    person_limits: Mutex<PersonRunLimits>,
    /// Launches and sessions per work unit.
    work_units: WorkUnits,
    cold_starts_in_flight: Arc<AtomicUsize>,
    /// Monotonic lifetime spawn counter — never decremented. The hard ceiling
    /// is `budget.max_lifetime_spawns` (HBR-SWARM-002 loop-cap semantics).
    lifetime_spawns: AtomicU64,
    config: SwarmConfig,
    factory: Arc<dyn ModelSessionFactory>,
    sink: Arc<dyn SwarmEventSink>,
    ledger: LedgerBatcher,
    model_lane_store: Option<ModelLaneStore>,
    spawn_admission_closed: AtomicBool,
    checkpoints: CheckpointLimits,
    spawn_pre_registration: AtomicUsize,
    pending_spawns: Mutex<HashMap<ModelInstanceId, PendingSpawn>>,
    routing_spawn_admissions: Mutex<HashMap<RoutingSpawnAdmissionKey, RoutingSpawnAdmission>>,
    managed_generations: Mutex<HashMap<(ModelInstanceId, u64), ManagedGenerationInvocation>>,
    effective_max_concurrent: AtomicUsize,
    desired_max_concurrent: AtomicUsize,
    checkout_lease_generation: AtomicU64,
    routing_execution_store: Option<super::routing_execution::ModelLaneRoutingExecutionStore>,
    process_reclaimer: Mutex<Option<Arc<ScopedReclaim>>>,
    dexterity_launch_required: bool,
    #[cfg(any(test, feature = "test-utils"))]
    terminate_trace_enabled: AtomicBool,
    #[cfg(any(test, feature = "test-utils"))]
    terminate_trace: Mutex<Vec<TerminateTraceEvent>>,
    #[cfg(any(test, feature = "test-utils"))]
    routing_after_launch_intent_pause:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(any(test, feature = "test-utils"))]
    routing_before_pending_registration_pause:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(any(test, feature = "test-utils"))]
    routing_before_dispatch_error_cleanup_pause:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(any(test, feature = "test-utils"))]
    routing_before_authority_request_commit_pause:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(any(test, feature = "test-utils"))]
    routing_before_acknowledgement_pause:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(any(test, feature = "test-utils"))]
    reaper_after_snapshot_pause:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(any(test, feature = "test-utils"))]
    cleanup_retry_after_snapshot_pause:
        Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    #[cfg(any(test, feature = "test-utils"))]
    lane_save_fault: Mutex<Option<LaneSaveFaultForTest>>,
    #[cfg(any(test, feature = "test-utils"))]
    stall_checkpoints: AtomicBool,
    #[cfg(any(test, feature = "test-utils"))]
    terminal_commit_uncertain: AtomicBool,
    #[cfg(any(test, feature = "test-utils"))]
    fail_next_routing_output_persistence: AtomicBool,
    #[cfg(any(test, feature = "test-utils"))]
    routing_ack_continuation_failure: Mutex<Option<(String, String, String)>>,
    #[cfg(any(test, feature = "test-utils"))]
    routing_ack_service_validation_failure: Mutex<Option<(String, String, String)>>,
    #[cfg(any(test, feature = "test-utils"))]
    fail_next_sibling_cancellation_persistence: AtomicBool,
    #[cfg(any(test, feature = "test-utils"))]
    fail_next_routing_cancellation_persistence: AtomicBool,
}

#[derive(Default)]
struct Accounting {
    respawns: HashMap<ModelInstanceId, u32>,
    /// Last failure signature observed for an instance. Drives the breaker
    /// ADMISSION gate (D3): before paying the factory cost on a respawn we ask
    /// the breaker whether this instance's most recent signature is suppressed.
    /// Also the key the success path heals on (C4). Pruned on terminal eviction
    /// so it cannot grow unbounded (C5).
    last_failure_signature: HashMap<ModelInstanceId, FailureFingerprint>,
    tokens_used: u64,
    /// The most that the generations now running may still write.
    tokens_reserved: u64,
    cost_micros_used: u64,
    committed_memory_bytes_used: u64,
}

/// Tokens set aside while a generation runs, so that generations side by side cannot pass the limit together.
pub(crate) struct TokenReservation {
    inner: Arc<Inner>,
    tokens: u64,
}

impl Drop for TokenReservation {
    fn drop(&mut self) {
        let mut accounting = self.inner.accounting.lock().expect("accounting poisoned");
        accounting.tokens_reserved = accounting.tokens_reserved.saturating_sub(self.tokens);
    }
}

/// Cancellation-safe committed-memory reservation. Async spawn admission crosses
/// `await` points before a `SessionHandle` exists; dropping this guard releases
/// the reservation unless ownership was transferred into the registry.
struct CommittedMemoryReservation {
    inner: Arc<Inner>,
    bytes: u64,
    armed: bool,
}

impl CommittedMemoryReservation {
    fn reserve(inner: Arc<Inner>, bytes: u64) -> Result<Self, String> {
        inner.try_reserve_committed_memory(bytes)?;
        Ok(Self {
            inner,
            bytes,
            armed: true,
        })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CommittedMemoryReservation {
    fn drop(&mut self) {
        if self.armed {
            self.inner.release_committed_memory(self.bytes);
            self.armed = false;
        }
    }
}

/// Where the limits that the person set are stored: the settings of the workspace of this coordinator.
struct PersonLimitsSource {
    settings: SurrealWorkspaceSettingsStore,
    scope: ResourceScope,
    workspace_id: String,
}

type WorkUnitKey = (Option<String>, Option<String>);
type WorkUnits = Arc<Mutex<HashMap<WorkUnitKey, usize>>>;

/// What a launch and then its session holds: its place under the concurrency cap and under the work-unit cap.
/// It is dropped where the concurrency permit is released, so both stay charged until the teardown is proven.
struct RunSlot {
    _permit: OwnedSemaphorePermit,
    _work_unit: Option<WorkUnitHold>,
}

struct WorkUnitHold {
    units: WorkUnits,
    key: WorkUnitKey,
}

impl Drop for WorkUnitHold {
    fn drop(&mut self) {
        let mut units = self.units.lock().expect("work units poisoned");
        if let Some(held) = units.get_mut(&self.key) {
            *held -= 1;
            if *held == 0 {
                units.remove(&self.key);
            }
        }
    }
}

/// One boot in progress.
struct ColdStartHold(Arc<AtomicUsize>);

impl Drop for ColdStartHold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Cancellation-safe lifetime-spawn reservation. Successful registry insertion
/// consumes the lifetime budget; every rollback path, including task abort,
/// returns it.
struct LifetimeSpawnReservation {
    inner: Arc<Inner>,
    reserved: u64,
    armed: bool,
}

struct SpawnPreRegistrationGuard {
    inner: Arc<Inner>,
}

impl Drop for SpawnPreRegistrationGuard {
    fn drop(&mut self) {
        self.inner
            .spawn_pre_registration
            .fetch_sub(1, Ordering::SeqCst);
    }
}

struct PendingSpawnRegistration {
    inner: Arc<Inner>,
    instance_id: ModelInstanceId,
}

impl Drop for PendingSpawnRegistration {
    fn drop(&mut self) {
        self.inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned")
            .remove(&self.instance_id);
    }
}

impl LifetimeSpawnReservation {
    fn reserve(inner: Arc<Inner>) -> Self {
        let reserved = inner.lifetime_spawns.fetch_add(1, Ordering::SeqCst) + 1;
        Self {
            inner,
            reserved,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LifetimeSpawnReservation {
    fn drop(&mut self) {
        if self.armed {
            self.inner.lifetime_spawns.fetch_sub(1, Ordering::SeqCst);
            self.armed = false;
        }
    }
}

/// The coordinator handle the operator/scheduler holds.
#[derive(Clone)]
pub struct SwarmCoordinator {
    inner: Arc<Inner>,
    reaper: Arc<ReaperHandle>,
}

struct ReaperHandle {
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ReaperHandle {
    fn new() -> Self {
        Self {
            task: Mutex::new(None),
        }
    }
}

impl Drop for ReaperHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.task.get_mut().ok().and_then(|task| task.take()) {
            handle.abort();
        }
    }
}

struct ManagedGenerationFinalizer {
    coordinator: Arc<SwarmCoordinator>,
    validator_capture: Option<Arc<Mutex<ValidatorInvocationCapture>>>,
    instance_id: ModelInstanceId,
    spawn_generation: u64,
    /// The token of the session.
    cancel: crate::model_runtime::CancellationToken,
    cancel_grace_ends: Option<tokio::time::Instant>,
    /// The provider has sent its first item.
    answering: bool,
    finalized: bool,
}

#[derive(Clone, Copy)]
enum ManagedGenerationOutcome {
    Completed,
    Failed,
    Cancelled,
    Dropped,
}

#[derive(Clone)]
struct ManagedGenerationDisposition {
    outcome: ManagedGenerationOutcome,
    error: Option<String>,
}

impl ManagedGenerationDisposition {
    fn completed() -> Self {
        Self {
            outcome: ManagedGenerationOutcome::Completed,
            error: None,
        }
    }

    fn failed(error: String) -> Self {
        Self {
            outcome: ManagedGenerationOutcome::Failed,
            error: Some(error),
        }
    }

    fn cancelled(reason: String) -> Self {
        Self {
            outcome: ManagedGenerationOutcome::Cancelled,
            error: Some(reason),
        }
    }

    fn dropped(reason: String) -> Self {
        Self {
            outcome: ManagedGenerationOutcome::Dropped,
            error: Some(reason),
        }
    }

    fn from_session_terminal(terminal: ModelSessionState, reason: String) -> Self {
        match terminal {
            ModelSessionState::Completed => Self::completed(),
            ModelSessionState::Failed => Self::failed(reason),
            ModelSessionState::Cancelled => Self::cancelled(reason),
            unexpected => Self::cancelled(format!(
                "terminal cleanup held unexpected {unexpected:?} disposition: {reason}"
            )),
        }
    }

    fn outcome_str(&self) -> &'static str {
        match self.outcome {
            ManagedGenerationOutcome::Completed => "completed",
            ManagedGenerationOutcome::Failed => "failed",
            ManagedGenerationOutcome::Cancelled => "cancelled",
            ManagedGenerationOutcome::Dropped => "dropped",
        }
    }
}

struct ManagedGenerationInvocation {
    trace_id: Uuid,
    model_id: ModelId,
    run_id: String,
    session_id: String,
    generated_tokens: u64,
    disposition: Option<ManagedGenerationDisposition>,
    usage_committed: bool,
    /// Given back when the tokens that were written are booked.
    reservation: Option<TokenReservation>,
    /// Set by the first attempt to send the end, because the id also gives the event its time.
    terminal_event_id: Option<Uuid>,
    terminal_emitted: bool,
}

const MANAGED_GENERATION_CALLER_CLEANUP_DEADLINE: Duration = Duration::from_millis(750);
/// How long a provider may still send items and its end after its session was cancelled.
const MANAGED_GENERATION_CANCEL_GRACE: Duration = Duration::from_secs(2);
const MANAGED_GENERATION_RECONCILIATION_DEADLINE: Duration = Duration::from_secs(5);

impl ManagedGenerationFinalizer {
    fn finalize_terminal(
        &self,
        fallback: ManagedGenerationDisposition,
    ) -> (
        Option<ModelSessionState>,
        Result<Option<ManagedGenerationDisposition>, String>,
    ) {
        self.coordinator.emit_managed_generation_terminal(
            self.instance_id,
            self.spawn_generation,
            fallback,
        )
    }

    fn release_terminal_authority(&self) {
        self.coordinator
            .release_managed_generation_authority(self.instance_id, self.spawn_generation);
    }

    fn record_token(&mut self) {
        self.coordinator
            .record_managed_generation_token(self.instance_id, self.spawn_generation);
    }

    fn capture_validator_token(&self, text: &str) -> bool {
        let Some(capture) = self.validator_capture.as_ref() else { return true; };
        let mut capture = capture.lock().expect("validator capture poisoned");
        if capture.output.len().checked_add(text.len()).is_none_or(|length| length > capture.max_output_bytes) {
            return false;
        }
        capture.output.push_str(text);
        true
    }

    /// The review is the answer of the model and not the event log that an official CLI can stream.
    /// Without an answer there is no review, so the caller ends the generation as failed.
    fn keep_validator_answer(&self) -> Result<(), crate::model_runtime::ModelRuntimeError> {
        use crate::model_runtime::ModelRuntimeError;
        let Some(capture) = self.validator_capture.as_ref() else { return Ok(()); };
        let runtime = self
            .coordinator
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&self.instance_id)
            .filter(|handle| handle.spawn_generation == self.spawn_generation)
            .map(|handle| Arc::clone(&handle.runtime))
            .ok_or_else(|| {
                ModelRuntimeError::GenerateError("the validator session was gone before its review".into())
            })?;
        let output = std::mem::take(&mut capture.lock().expect("validator capture poisoned").output);
        let answer = runtime.answer_from_output(output)?;
        if answer.trim().is_empty() {
            return Err(ModelRuntimeError::GenerateError("the validator gave no review text".into()));
        }
        capture.lock().expect("validator capture poisoned").output = answer;
        Ok(())
    }

    fn capture_validator_terminal(&self) {
        let Some(capture) = self.validator_capture.as_ref() else { return; };
        let generations = self.coordinator.inner.managed_generations.lock()
            .expect("managed generations poisoned");
        let Some(invocation) = generations.get(&(self.instance_id, self.spawn_generation)) else { return; };
        if !invocation.terminal_emitted || !invocation.disposition.as_ref()
            .is_some_and(|disposition| matches!(disposition.outcome, ManagedGenerationOutcome::Completed)) {
            return;
        }
        let mut capture = capture.lock().expect("validator capture poisoned");
        capture.terminal = Some(RegisteredValidatorTerminalWitness {
            producer_registration_ref: capture.producer_registration_ref.clone(),
            owner: Arc::downgrade(&self.coordinator.inner),
            instance_id: self.instance_id,
            spawn_generation: self.spawn_generation,
            model_id: invocation.model_id,
            trace_id: invocation.trace_id,
            run_id: invocation.run_id.clone(),
            session_id: invocation.session_id.clone(),
            generated_tokens: invocation.generated_tokens,
        });
    }

    async fn finish_ready(&mut self) -> Result<(), String> {
        if self.finalized {
            return Ok(());
        }
        self.finalized = true;
        let (state, terminal_result) =
            self.finalize_terminal(ManagedGenerationDisposition::completed());
        if let Err(error) = terminal_result {
            let reason = format!("{TERMINAL_EVENT_REJECTED}{error}");
            if state == Some(ModelSessionState::Generating) {
                let _ = self
                    .coordinator
                    .fail_session_generation(
                        self.instance_id,
                        self.spawn_generation,
                        reason.clone(),
                    )
                    .await;
            }
            return Err(reason);
        }
        self.capture_validator_terminal();
        self.release_terminal_authority();
        if state == Some(ModelSessionState::Generating) {
            let _ = self.coordinator.transition_generation(
                self.instance_id,
                self.spawn_generation,
                ModelSessionState::Ready,
            );
        }
        Ok(())
    }

    async fn finish_failure(&mut self, error: String) -> Result<(), String> {
        if self.finalized {
            return Ok(());
        }
        self.finalized = true;
        let (state, terminal_result) =
            self.finalize_terminal(ManagedGenerationDisposition::failed(error.clone()));
        if terminal_result.is_ok() {
            self.release_terminal_authority();
        }
        if state == Some(ModelSessionState::Generating) {
            let cleanup = self.coordinator.fail_session_generation(
                self.instance_id,
                self.spawn_generation,
                error.clone(),
            );
            if !matches!(
                tokio::time::timeout(MANAGED_GENERATION_CALLER_CLEANUP_DEADLINE, cleanup).await,
                Ok(Ok(()))
            ) {
                self.spawn_reconciliation(ModelSessionState::Failed, error);
            }
        }
        terminal_result.map(|_| ())
    }

    /// Returns the end that is recorded. An end that was set earlier stays.
    async fn finish_cancelled(
        &mut self,
        reason: String,
    ) -> Result<Option<ManagedGenerationDisposition>, String> {
        if self.finalized {
            return Ok(None);
        }
        self.finalized = true;
        let (state, terminal_result) =
            self.finalize_terminal(ManagedGenerationDisposition::cancelled(reason.clone()));
        if terminal_result.is_ok() {
            self.release_terminal_authority();
        }
        if state == Some(ModelSessionState::Generating) {
            let cleanup = self.coordinator.cancel_session_generation(
                self.instance_id,
                self.spawn_generation,
                reason.clone(),
            );
            if !matches!(
                tokio::time::timeout(MANAGED_GENERATION_CALLER_CLEANUP_DEADLINE, cleanup).await,
                Ok(Ok(()))
            ) {
                self.spawn_reconciliation(ModelSessionState::Cancelled, reason);
            }
        }
        terminal_result
    }

    /// Resolves when the grace after a cancel is over. It counts once, from the first wait that sees the cancel.
    async fn cancel_grace_is_over(&mut self) {
        self.cancel.cancelled().await;
        let ends = *self
            .cancel_grace_ends
            .get_or_insert_with(|| tokio::time::Instant::now() + MANAGED_GENERATION_CANCEL_GRACE);
        tokio::time::sleep_until(ends).await;
    }

    /// Ends a generation that its provider did not end in time, and says what the caller learns: `Cancelled` when
    /// something else had ended it before, otherwise the reason.
    async fn finish_overdue(&mut self, reason: &str) -> crate::model_runtime::ModelRuntimeError {
        use crate::model_runtime::ModelRuntimeError;
        // Read first, because the clean-up cancels this token too.
        let cancelled = self.cancel.is_cancelled();
        match self.finish_cancelled(reason.to_owned()).await {
            Err(error) => ModelRuntimeError::GenerateError(format!(
                "{reason}; its end could not be recorded: {error}"
            )),
            Ok(Some(end)) if !cancelled && end.error.as_deref() == Some(reason) => {
                ModelRuntimeError::GenerateError(reason.to_owned())
            }
            Ok(_) => ModelRuntimeError::Cancelled,
        }
    }

    fn spawn_reconciliation(&self, terminal: ModelSessionState, reason: String) {
        let coordinator = Arc::clone(&self.coordinator);
        let instance_id = self.instance_id;
        let spawn_generation = self.spawn_generation;
        let reconcile = async move {
            let result = match terminal {
                ModelSessionState::Failed => {
                    coordinator
                        .fail_session_generation(instance_id, spawn_generation, reason)
                        .await
                }
                ModelSessionState::Cancelled => {
                    coordinator
                        .cancel_session_generation(instance_id, spawn_generation, reason)
                        .await
                }
                _ => unreachable!("managed generation reconciles only failure/cancellation"),
            };
            match result {
                Ok(()) | Err(SwarmError::UnknownInstance(_)) => {}
                Err(error) => tracing::warn!(
                    target: "handshake_core::swarm_orchestration",
                    %instance_id,
                    %error,
                    "managed-generation cleanup remains pending after bounded reconciliation"
                ),
            }
        };
        tokio::spawn(async move {
            if tokio::time::timeout(MANAGED_GENERATION_RECONCILIATION_DEADLINE, reconcile)
                .await
                .is_err()
            {
                tracing::warn!(
                    target: "handshake_core::swarm_orchestration",
                    %instance_id,
                    "managed-generation cleanup reconciliation deadline elapsed; durable/local cleanup_pending state is retained for retry or restart recovery"
                );
            }
        });
    }
}

impl Drop for ManagedGenerationFinalizer {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        let (state, terminal_result) = self.finalize_terminal(
            ManagedGenerationDisposition::dropped("managed generation stream dropped".to_string()),
        );
        if terminal_result.is_ok() {
            self.release_terminal_authority();
        }
        if let Err(error) = terminal_result {
            tracing::error!(
                target: "handshake_core::swarm_orchestration",
                %error,
                instance_id = %self.instance_id,
                "dropped generation terminal event was rejected; synchronous cancellation fence remains active"
            );
        }
        if state.is_none() {
            return;
        }
        let reason = "managed generation stream dropped";
        let fenced = {
            let mut registry = self
                .coordinator
                .inner
                .registry
                .lock()
                .expect("registry poisoned");
            let Some(handle) = registry.get_mut(&self.instance_id).filter(|handle| {
                handle.spawn_generation == self.spawn_generation
                    && handle.state == ModelSessionState::Generating
            }) else {
                return;
            };
            handle.state = ModelSessionState::Cancelling;
            // This drop chooses the terminal intent, so it is the first claimant. Tokio drops a
            // scoped future inside its task-local scope, so the caller's operation is still current.
            // A drop cannot wait, so an Update caller's Create has to come from a later caller.
            let terminal_authority = RetainedTerminalAuthority::capture(
                &self.coordinator,
                handle,
                ModelSessionState::Cancelled,
                None,
            );
            handle.cleanup = Some(PendingSessionCleanup {
                authoritative_start: None, retained_stop: None, lifecycle_attempted: false,
                stop_metadata: serde_json::Map::new(),
                terminal: ModelSessionState::Cancelled,
                reason: reason.to_string(),
                exit_code: -1,
                teardown_succeeded: false,
                stop_succeeded: false,
                owner_generation: 0,
                in_progress: false,
                owner_outcome_tx: watch::channel(CleanupOwnerOutcome::Idle).0,
                terminal_event_id: Uuid::now_v7(),
                resource_evicted_event_id: Uuid::now_v7(),
                cloud_revocation: None,
                terminal_authority,
                terminal_lane_committed: false,
                checkpoint_create: None,
                receipts_without_lane: false,
                superseded_by_revocation: false,
                lane_write_undecided: Arc::default(),
                process_exit: None,
            });
            (handle.cancel.clone(), Arc::clone(&handle.runtime))
        };
        let _ = self
            .coordinator
            .inner
            .sink
            .emit(SwarmEvent::SessionStateChanged {
                instance_id: self.instance_id,
                from: ModelSessionState::Generating,
                to: ModelSessionState::Cancelling,
            });
        let (cancel, runtime_adapter) = fenced;
        cancel.cancel();
        runtime_adapter.cancel(cancel.clone());
        let coordinator = Arc::clone(&self.coordinator);
        let instance_id = self.instance_id;
        let spawn_generation = self.spawn_generation;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if tokio::time::timeout(
                    MANAGED_GENERATION_RECONCILIATION_DEADLINE,
                    coordinator.cancel_session_generation(
                        instance_id,
                        spawn_generation,
                        reason,
                    ),
                )
                .await
                .is_err()
                {
                    tracing::warn!(
                        target: "handshake_core::swarm_orchestration",
                        %instance_id,
                        "managed-generation Drop cleanup deadline elapsed; cleanup_pending state is retained for restart recovery"
                    );
                }
            });
        } else {
            // A managed stream can be moved to and dropped on a plain worker
            // thread. The synchronous Cancelling + cleanup-intent fence above
            // prevents Ready resurrection immediately; this owned runtime
            // drives the existing durable terminate path without depending on
            // ambient Tokio state on the dropping thread.
            std::thread::spawn(move || {
                let cleanup_runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match cleanup_runtime {
                    Ok(cleanup_runtime) => {
                        // The timeout's Sleep needs the runtime's timer, so it is
                        // constructed inside block_on, not on this plain thread.
                        let result = cleanup_runtime.block_on(async move {
                            tokio::time::timeout(
                                MANAGED_GENERATION_RECONCILIATION_DEADLINE,
                                coordinator.cancel_session_generation(
                                    instance_id,
                                    spawn_generation,
                                    reason,
                                ),
                            )
                            .await
                        });
                        if result.is_err() {
                            tracing::warn!(
                                target: "handshake_core::swarm_orchestration",
                                %instance_id,
                                "no-Tokio managed-generation cleanup deadline elapsed; cleanup_pending state is retained for restart recovery"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::error!(
                            target: "handshake_core::swarm_orchestration",
                            %error,
                            %instance_id,
                            "failed to construct no-Tokio managed-generation cleanup runtime; synchronous Cancelling fence remains for reconciliation"
                        );
                    }
                }
            });
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DexterityNoOsLaunchCaller {
    caller_session: String,
    adapter_kind: DexterityLaunchAdapterKind,
    run_id: String,
    lane_id: String,
    authority_instance_id: ModelInstanceId,
    capability_receipt_ref: String,
}

/// Unforgeable in-process receipt for the manager-owned half of an
/// operator-requested subagent lane. The coordinator mints this only after the
/// no-OS lane has committed to ModelLaneStore, and requires it again when the
/// external SubagentManager submits a typed output payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorSubagentManagerLane {
    run_id: String,
    lane_id: String,
    owner_session: String,
    manager_receipt_ref: String,
}

/// Whether the SubagentManager owns `lane` and no process stands behind it.
pub(super) fn is_no_process_subagent_lane(lane: &NewModelLane) -> bool {
    lane.kind == ModelLaneKind::Subagent
        && lane.runtime_binding == ModelLaneRuntimeBinding::Subagent
        && lane.launch_authority == LaunchAuthority::SubagentManager
        && lane.process_ownership_ref.is_none()
        && lane.no_os_process_reason_ref.is_some()
}

struct PendingSpawn {
    cancel: CancellationToken,
    spawn_generation: u64,
    routing_attempt: Option<super::ids::RoutingAttemptIdentity>,
    dexterity_lane_id: Option<String>,
    dexterity_consent_receipt_id: Option<String>,
    checkout_lease: Option<CheckoutLeaseGuard>,
    /// Set by `revoke_cloud_consent_receipt` when this in-flight spawn is
    /// cancelled specifically because its lane-bound cloud consent was revoked
    /// (and durably fenced) mid-flight. The fence commit happens before this
    /// flag is set, so when it is observed the post-factory durable lane insert
    /// would fail closed under CX-MM-007. The spawn path reads it during
    /// factory-create compensation to surface the consent-revoked (CX-MM-007)
    /// error instead of the generic factory-cancellation error.
    revoke_fence: Arc<AtomicBool>,
}

/// Adds to the free text of `error` and keeps its class. Errors without free text stay as they are.
fn append_error_detail(error: &mut SwarmError, more: &str) {
    match error {
        SwarmError::FactoryFailed(detail)
        | SwarmError::CheckoutLeaseFailed(detail)
        | SwarmError::ReclaimFailed(detail)
        | SwarmError::LedgerFailed(detail)
        | SwarmError::EventSinkFailed(detail)
        | SwarmError::Internal(detail)
        | SwarmError::ProviderNotConfigured { detail, .. }
        | SwarmError::BreakerOpen { detail, .. } => detail.push_str(more),
        _ => {}
    }
}

type RoutingSpawnAdmissionKey = (RoutingAttemptIdentity, ModelInstanceId);

#[derive(Default)]
struct RoutingSpawnAdmission {
    cancelled: bool,
    /// The launch ended on a delayed or unknown store failure, so its stage must not become `Failed`.
    unsettled: bool,
    /// The lane could not be saved because the grant of its first launch does not hold any more.
    refused: Option<String>,
}

/// In-memory half of the durable routing-cancellation fence. A routing worker
/// registers this owner before its final canonical cancellation read and keeps
/// it for the rest of the stage. Its cancellation mark counts until `PendingSpawn`
/// is atomically published, its `unsettled` and `refused` marks after that. Cancellation marks any
/// registered owner before scanning pending/live maps, so it cannot return in
/// the post-read/pre-publication window and let a runtime appear behind it.
struct RoutingSpawnAdmissionGuard {
    inner: Arc<Inner>,
    key: RoutingSpawnAdmissionKey,
}

impl RoutingSpawnAdmissionGuard {
    fn is_unsettled(&self) -> bool {
        self.inner
            .routing_spawn_admissions
            .lock()
            .expect("routing spawn admissions poisoned")
            .get(&self.key)
            .is_some_and(|admission| admission.unsettled)
    }

    /// Why the grant check refused the lane of this launch.
    fn refusal(&self) -> Option<String> {
        self.inner
            .routing_spawn_admissions
            .lock()
            .expect("routing spawn admissions poisoned")
            .get(&self.key)
            .and_then(|admission| admission.refused.clone())
    }
}

impl Drop for RoutingSpawnAdmissionGuard {
    fn drop(&mut self) {
        self.inner
            .routing_spawn_admissions
            .lock()
            .expect("routing spawn admissions poisoned")
            .remove(&self.key);
    }
}

#[allow(clippy::result_large_err)]
enum TryInsertLoadingError {
    Duplicate {
        live: LiveSession,
        permit: RunSlot,
        checkout_lease: Option<CheckoutLeaseGuard>,
    },
    EventSink {
        live: LiveSession,
        permit: RunSlot,
        checkout_lease: Option<CheckoutLeaseGuard>,
        error: SwarmError,
    },
}

/// Why the reaper ends a session whose lease has run out.
const LEASE_EXPIRED_REASON: &str = "lease_expired_reclaim";

struct PendingSessionCleanup {
    authoritative_start: Option<ProcessStart>,
    retained_stop: Option<ProcessStop>,
    /// Entries that the STOP carries in addition to the metadata of its START.
    stop_metadata: serde_json::Map<String, serde_json::Value>,
    lifecycle_attempted: bool,
    terminal: ModelSessionState,
    reason: String,
    exit_code: i32,
    teardown_succeeded: bool,
    stop_succeeded: bool,
    owner_generation: u64,
    in_progress: bool,
    owner_outcome_tx: watch::Sender<CleanupOwnerOutcome>,
    terminal_event_id: Uuid,
    resource_evicted_event_id: Uuid,
    cloud_revocation: Option<CloudRevocationCleanupIntent>,
    /// The first claimant's operation, kept until the terminal lane commit succeeds. When the first
    /// claimant had no Create operation for this scope, the first later caller that has one supplies
    /// it.
    terminal_authority: Option<RetainedTerminalAuthority>,
    /// The terminal lane commit succeeded, so later retries skip it and need no authority for it.
    terminal_lane_committed: bool,
    /// The operation that committed the end of the lane, kept for the checkpoint of that end. It holds the
    /// caller's session token and is taken out when the checkpoint is made.
    checkpoint_create: Option<Box<CapturedModelLaneOperation>>,
    /// The store held no lane of this session, so its receipts name none. Never unset: a receipt's
    /// lane is immutable.
    receipts_without_lane: bool,
    /// The cloud consent was revoked after this ordinary cleanup began and before its terminal lane
    /// commit. The revocation writes the lane's end instead; everything else of this cleanup stays.
    superseded_by_revocation: bool,
    /// Set before every write of the lane's end and unset only when it is known whether that write is stored.
    /// While it is set, nobody can say whether the lane is open.
    lane_write_undecided: Arc<AtomicBool>,
    /// Exit code and reason of the process, when an expired consent changed the intent afterwards. Its
    /// STOP keeps them, because it may already be written.
    process_exit: Option<(i32, String)>,
}

impl PendingSessionCleanup {
    /// The terminal lane commit is still this cleanup's own and has no usable operation yet. An
    /// operation that is already retained is replaced only when it was captured before the launch
    /// grant was known and turns out to be under another grant.
    fn lacks_terminal_authority(&self, launch_grant: Option<&str>) -> bool {
        self.terminal_authority
            .as_ref()
            .is_none_or(|retained| !retained.create.is_of_launch(launch_grant))
            && !self.terminal_lane_committed
            && !self.superseded_by_revocation
            && self.cloud_revocation.is_none()
    }
}

/// Longest wait for one recovery checkpoint, and for all of them together during a shutdown.
const CHECKPOINT_LIMIT: Duration = Duration::from_secs(2);

/// The checkpoint of a launch goes on behind the launch after that wait, for at most this long.
const LAUNCH_CHECKPOINT_LIMIT: Duration = Duration::from_secs(30);

enum LimitedCheckpoint<T> {
    Finished(T),
    TimedOut(Duration),
    /// The shutdown had no time for it. `drain_all` reports how many there were.
    LeftOut,
}

/// The checkpoint of a launch while it is being stored.
struct LaunchCheckpoint {
    /// Cancelled when its lane ends: the checkpoint of the end takes its place.
    lane_ended: CancellationToken,
    /// Held by the task that stores it, until that task is over.
    running: Arc<tokio::sync::Mutex<()>>,
}

/// The time that checkpoints may take. A checkpoint repeats what the store already holds, so it never
/// delays a launch, an end or a shutdown beyond these limits, and its failure changes none of them.
struct CheckpointLimits {
    /// By run and lane.
    launches: Mutex<HashMap<(String, String), Arc<LaunchCheckpoint>>>,
    /// Cancelled when the shutdown begins: checkpoints that are still running stop there.
    stopping: CancellationToken,
    /// What the end checkpoints of the shutdown may still take together. They run one after the other.
    left_for_shutdown: tokio::sync::Mutex<Duration>,
    left_out: AtomicUsize,
}

impl CheckpointLimits {
    fn new(shutdown_budget: Duration) -> Self {
        Self {
            launches: Mutex::new(HashMap::new()),
            stopping: CancellationToken::new(),
            left_for_shutdown: tokio::sync::Mutex::new(shutdown_budget),
            left_out: AtomicUsize::new(0),
        }
    }

    /// Stops the checkpoint of this lane's launch if it is still being stored, and waits until it has stopped: it
    /// holds the run, and the end of the lane needs that. `true` if one was stopped.
    async fn end_launch(&self, run_id: &str, lane_id: &str) -> bool {
        let launch = self
            .launches
            .lock()
            .expect("launch checkpoints poisoned")
            .remove(&(run_id.to_owned(), lane_id.to_owned()));
        let Some(launch) = launch else {
            return false;
        };
        launch.lane_ended.cancel();
        let _ = tokio::time::timeout(CHECKPOINT_LIMIT, launch.running.lock()).await;
        true
    }

    fn leave_out<T>(&self) -> LimitedCheckpoint<T> {
        self.left_out.fetch_add(1, Ordering::SeqCst);
        LimitedCheckpoint::LeftOut
    }

    /// Runs one checkpoint for at most `limit`; `work` gets the moment at which its time is over. Once the
    /// shutdown has begun, only the end of a lane is still recorded, from the budget of all of them.
    async fn run<T, Fut>(
        &self,
        limit: Duration,
        at_end: bool,
        work: impl FnOnce(std::time::Instant) -> Fut,
    ) -> LimitedCheckpoint<T>
    where
        Fut: std::future::Future<Output = T>,
    {
        if !self.stopping.is_cancelled() {
            let limited = tokio::time::timeout(limit, work(std::time::Instant::now() + limit));
            return tokio::select! {
                finished = limited => match finished {
                    Ok(finished) => LimitedCheckpoint::Finished(finished),
                    Err(_) => LimitedCheckpoint::TimedOut(limit),
                },
                _ = self.stopping.cancelled() => self.leave_out(),
            };
        }
        if !at_end {
            return self.leave_out();
        }
        let mut left = self.left_for_shutdown.lock().await;
        let limit = limit.min(*left);
        if limit.is_zero() {
            return self.leave_out();
        }
        let started = std::time::Instant::now();
        let finished = tokio::time::timeout(limit, work(started + limit)).await;
        *left = left.saturating_sub(started.elapsed());
        match finished {
            Ok(finished) => LimitedCheckpoint::Finished(finished),
            Err(_) => self.leave_out(),
        }
    }
}

/// The reason of a launch checkpoint that was stopped for an end that could then not be stored.
const STOPPED_FOR_AN_UNSTORED_END: &str = "the checkpoint of the launch was stopped for its end, which is not stored yet";

fn warn_checkpoint_missing(run_id: &str, lane_id: &str, reason: &str) {
    tracing::warn!(
        target: "handshake_core::swarm_orchestration",
        %run_id,
        %lane_id,
        %reason,
        "a lane got no new recovery checkpoint; the earlier checkpoints of its run stay valid"
    );
}

/// Longest wait for the workspace Create of a caller that ends a session under an Update.
const TERMINAL_CREATE_CAPTURE_LIMIT: Duration = Duration::from_secs(5);

/// What this session knows about the durable lane of its own launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DexterityLaneSave {
    /// The launching task has not reported an outcome yet.
    Saving,
    /// The launching task ended without a successful save. A timed-out save may still have been
    /// applied, so only the store can tell.
    Unconfirmed,
    /// The store held no lane of this session when it was asked.
    Absent,
    Saved,
}

/// Held by the launching task while it saves the lane. Dropping it without a reported success, also
/// when the launch future itself is dropped, hands the question to the cleanup.
struct LaneSaveGuard<'a> {
    inner: &'a Inner,
    instance_id: ModelInstanceId,
    spawn_generation: u64,
}

impl Drop for LaneSaveGuard<'_> {
    fn drop(&mut self) {
        let registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = registry
            .get(&self.instance_id)
            .filter(|handle| handle.spawn_generation == self.spawn_generation)
        {
            handle.dexterity_lane_save.send_if_modified(|save| {
                let unreported = *save == DexterityLaneSave::Saving;
                if unreported {
                    *save = DexterityLaneSave::Unconfirmed;
                }
                unreported
            });
        }
    }
}

/// One-shot fault for the lane save of the next launch.
#[cfg(any(test, feature = "test-utils"))]
pub enum LaneSaveFaultForTest {
    /// The save fails and nothing is stored.
    NotApplied,
    /// The save is stored, but the launching task sees a timeout.
    AppliedButTimedOut,
    /// The save starts only after `release`.
    Pause {
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    },
    /// A save on a stored run stops after the check of the first launch grant, before it reads the run.
    PauseBeforeRunRead {
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    },
    /// A save on a stored run stops after it read the run, before it reads the lane.
    PauseBeforeLaneRead {
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    },
}

/// The lanes of one SingleRun consent that passed every check that needs no stored consent, with the locks of
/// their checkouts.
pub(crate) struct ReservedCloudBatch {
    requests: Vec<SpawnRequest>,
    checkout: CloudBatchCheckout,
}

/// Why a SingleRun batch failed, and which of its started lanes could not be cancelled.
pub(crate) struct CloudBatchFailure {
    pub(crate) error: SwarmError,
    pub(crate) uncancelled: Vec<(ModelInstanceId, SwarmError)>,
}

impl From<SwarmError> for CloudBatchFailure {
    fn from(error: SwarmError) -> Self {
        Self {
            error,
            uncancelled: Vec::new(),
        }
    }
}

impl CloudBatchFailure {
    fn into_swarm_error(self) -> SwarmError {
        if self.uncancelled.is_empty() {
            return self.error;
        }
        let mut detail = format!("{}; started lanes were not cancelled:", self.error);
        for (instance_id, cleanup) in &self.uncancelled {
            detail.push_str(&format!(" {instance_id}: {cleanup};"));
        }
        SwarmError::LedgerFailed(detail)
    }
}

/// For a caller that waited for the end of a session which was closed without storing that end.
fn access_ended_error(instance_id: ModelInstanceId) -> SwarmError {
    SwarmError::LedgerFailed(format!(
        "session {instance_id} was closed after the access of its launch had ended; the end of its lane or of its cleanup is not stored"
    ))
}

/// Added to the refusal of a terminal lane write that had no Create of the session's launch.
const LAUNCH_CREATE_REQUIRED: &str =
    "only a cancel under the workspace Create of this session's launch can end its lane";

/// A captured workspace Create and its grant. It holds the caller's session token, so it must never
/// implement `Debug`.
#[derive(Clone)]
struct CapturedWorkspaceCreate {
    /// Never carries routing sources: they hold the read side of the authority publication lock, so a
    /// cleanup that stays pending would block every grant and session change.
    operation: Box<CapturedModelLaneOperation>,
    grant_id: String,
}

impl CapturedWorkspaceCreate {
    /// Whether this Create can end a lane that was launched under `launch_grant`. While that grant is
    /// not known, only the database can tell.
    fn is_of_launch(&self, launch_grant: Option<&str>) -> bool {
        launch_grant.is_none_or(|launch| launch == self.grant_id)
    }
}

/// The operation that launched a session, kept so that a shutdown can end its lane when no caller with the right
/// Create is there. Only the shutdown uses it, and only to write that end: the store refuses a cleanup receipt
/// under a login. It holds the session token of the login, so it must never implement `Debug`.
struct LaunchOperation {
    /// Without routing sources, as in [`CapturedWorkspaceCreate`]: it holds up no logout and no revocation. Gone once
    /// the end of the lane is stored.
    operation: Option<Box<CapturedModelLaneOperation>>,
    /// The login and the workspace that the launch ran under.
    scope: ExactResourceScopeAttribution,
}

/// The captured workspace Create of the caller that chose the terminal intent or, when that caller had
/// none of the session's launch, of the first caller with one that asked to finish it. A caller that
/// holds an Update, as routing recovery and cancel do, supplies the Create of its own login. It is not
/// standing authority: it is released only for the session incarnation, process, lane and terminal
/// state it was captured for (a lane belongs to exactly one run), every use signs in to the database
/// again, and it is dropped once the terminal lane commit succeeds or the session handle goes. After
/// the commit only its operation stays, for the one checkpoint of that end. It holds the caller's
/// session token, so it must never implement `Debug`. When there is none, only a shutdown may fall back
/// to the [`LaunchOperation`] of the session.
struct RetainedTerminalAuthority {
    create: CapturedWorkspaceCreate,
    spawn_generation: u64,
    process_uuid: Uuid,
    lane_id: String,
    terminal: ModelSessionState,
}

/// The current task's operation without its routing sources.
fn capture_operation_without_routing() -> Option<CapturedModelLaneOperation> {
    use futures::FutureExt as _;

    // The captured fields are private to the storage module, so the sources are hidden while it
    // copies them. Nothing in here waits, so the first poll is always the last.
    crate::storage::surreal::resource_authority::with_captured_routing_original_sources(
        None,
        async { crate::storage::surreal::capture_model_lane_operation() },
    )
    .now_or_never()
}

impl RetainedTerminalAuthority {
    /// Captures the current task's operation for `handle` when it can commit the terminal lane
    /// status: a workspace Create in the store's exact scope. Otherwise takes `update_create`, the
    /// Create that an Update caller obtained for this ending. Either must be the Create of the
    /// launch, when that is known: the lane stays bound to it, so any other one of the same login
    /// could only block the right one. A session without a lane needs none.
    /// The lease reaper has none to give, and an Update or Read could only block a later Create.
    fn capture(
        coordinator: &SwarmCoordinator,
        handle: &SessionHandle,
        terminal: ModelSessionState,
        update_create: Option<&CapturedWorkspaceCreate>,
    ) -> Option<Self> {
        let lane_id = handle.dexterity_lane_id.clone()?;
        let create = coordinator
            .capture_workspace_create()
            .or_else(|| update_create.cloned())?;
        if !create.is_of_launch(handle.dexterity_launch_grant.get().map(String::as_str)) {
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                instance_id = %handle.instance_id,
                "a workspace Create other than that of the launch was not retained for the ending"
            );
            return None;
        }
        Some(Self {
            create,
            spawn_generation: handle.spawn_generation,
            process_uuid: handle.process_record_id.as_uuid(),
            lane_id,
            terminal,
        })
    }

    /// One use of the retained operation, for exactly the intent it was captured for.
    fn for_intent(
        &self,
        spawn_generation: u64,
        process_uuid: Uuid,
        lane_id: &str,
        terminal: ModelSessionState,
    ) -> Option<Box<CapturedModelLaneOperation>> {
        (self.spawn_generation == spawn_generation
            && self.process_uuid == process_uuid
            && self.lane_id == lane_id
            && self.terminal == terminal)
            .then(|| self.create.operation.clone())
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CloudRevocationCleanupAuthority {
    scope: ExactResourceScopeAttribution,
    resource_id: String,
    grant_id: String,
}

#[derive(Clone)]
struct CloudRevocationCleanupIntent {
    identity: CloudRevocationCleanupIdentity,
    authority: CloudRevocationCleanupAuthority,
    stop: Option<CloudRevocationStopAck>,
}

impl CloudRevocationCleanupIntent {
    fn matches(&self, identity: &CloudRevocationCleanupIdentity, authority: &CloudRevocationCleanupAuthority) -> bool {
        self.authority == *authority && self.identity.instance_id == identity.instance_id
            && self.identity.process_uuid == identity.process_uuid && self.identity.run_id == identity.run_id
            && self.identity.lane_id == identity.lane_id && self.identity.projection_plan_id == identity.projection_plan_id
            && self.identity.consent_receipt_id == identity.consent_receipt_id && self.identity.reason == identity.reason
    }
}

#[derive(Clone, Copy)]
struct CloudRevocationStopAck {
    process_uuid: Uuid,
    spawn_generation: u64,
}

pub(super) struct CloudRevocationCleanupCompletionProof {
    target: CloudRevocationCleanupTarget,
    stop: CloudRevocationStopAck,
    terminal_event_id: Uuid,
    resource_evicted_event_id: Uuid,
}

impl CloudRevocationCleanupCompletionProof {
    pub(super) fn into_parts(self) -> (CloudRevocationCleanupTarget, u64, Uuid, Uuid) {
        (self.target, self.stop.spawn_generation, self.terminal_event_id, self.resource_evicted_event_id)
    }
}

/// Store refusal of a cloud completion after its consent ran out. Returned for `Completed` only.
const CLOUD_CONSENT_EXPIRED_CODE: &str = "HSK-CLOUD-CONSENT-EXPIRED";

/// Reason of a cloud session whose completion was refused because its consent had run out.
const CLOUD_CONSENT_EXPIRED_BEFORE_COMPLETION: &str = "cloud_consent_expired_before_completion";

/// Added to the detail of a routing stage whose stored outcome stands while its session still has a
/// cleanup to finish.
const SESSION_CLEANUP_PENDING: &str = "session cleanup pending";

/// A session cleanup that a retry pass found unfinished.
struct UnfinishedSessionCleanup {
    instance_id: ModelInstanceId,
    spawn_generation: u64,
    routing_execution_id: Option<String>,
    terminal: ModelSessionState,
    reason: String,
    exit_code: i32,
}

/// How a cleanup that succeeded closed its session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionEnd {
    /// As its cleanup intent said.
    Closed,
    /// As failed, because the cloud consent ran out before the completion could be recorded.
    CompletionExpired,
    /// By a shutdown or by its launch, after the access of that launch had ended for good. The end of its lane or of
    /// its cleanup is not stored. Any other caller gets an error for it.
    AccessEnded,
}

/// Outcome of one attempt to commit the terminal lane status.
enum TerminalLaneCommit {
    /// Committed, or not due.
    Settled,
    Unsettled(SwarmError),
    /// The store refused the completion because the cloud consent had run out.
    ConsentExpired(SwarmError),
}

struct CleanupReceiptOwner<'a> {
    instance_id: ModelInstanceId,
    spawn_generation: u64,
    terminal: ModelSessionState,
    reason: &'a str,
    exit_code: i32,
    authority: Option<&'a CapturedModelLaneOperation>,
}

enum OwnedCleanupReceipt<'a> {
    Pending(Option<&'a str>),
    TeardownSucceeded(Option<&'a str>),
    ExactProcessReclaimSucceeded(&'a str),
    Completed { terminal_ack: Uuid, eviction_ack: Uuid },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CleanupOwnerOutcome {
    Idle,
    InProgress,
    Succeeded(SessionEnd),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupContentionPolicy {
    WaitForOwner,
    SkipIfOwned,
    /// The shutdown. Waits as well, and takes over when that owner fails. Only it may use the operation of the
    /// session's launch.
    Drain,
    /// The launch of an operator chat that ends its own session. Waits and takes over as the shutdown does.
    Launch,
}

impl CleanupContentionPolicy {
    /// Whether this caller may close a session whose access has ended for good without storing the end of its lane.
    fn may_leave_lane_open(self) -> bool {
        matches!(self, Self::Drain | Self::Launch)
    }
}

struct CleanupOwnerClaim {
    terminal: ModelSessionState,
    reason: String,
    exit_code: i32,
    spawn_generation: u64,
    generation: u64,
    outcome_tx: watch::Sender<CleanupOwnerOutcome>,
}

enum CleanupClaim {
    Owner(CleanupOwnerClaim),
    Wait(watch::Receiver<CleanupOwnerOutcome>),
    StaleGeneration,
}

struct CleanupOwnershipGuard {
    inner: Arc<Inner>,
    instance_id: ModelInstanceId,
    spawn_generation: u64,
    generation: u64,
}

impl CleanupOwnershipGuard {
    /// Gives the ownership up before its outcome is published. A waiter that saw the failure can then
    /// claim the cleanup at once instead of reading the same outcome again.
    fn release(&self) {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        if let Some(cleanup) = registry
            .get_mut(&self.instance_id)
            .filter(|handle| handle.spawn_generation == self.spawn_generation)
            .and_then(|handle| handle.cleanup.as_mut())
            .filter(|cleanup| cleanup.owner_generation == self.generation)
        {
            cleanup.in_progress = false;
        }
    }
}

impl Drop for CleanupOwnershipGuard {
    fn drop(&mut self) {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let Some(handle) = registry.get_mut(&self.instance_id) else {
            return;
        };
        if handle.spawn_generation != self.spawn_generation {
            return;
        }
        let Some(cleanup) = handle.cleanup.as_mut() else {
            return;
        };
        if cleanup.owner_generation == self.generation {
            cleanup.in_progress = false;
            if *cleanup.owner_outcome_tx.borrow() == CleanupOwnerOutcome::InProgress {
                cleanup
                    .owner_outcome_tx
                    .send_replace(CleanupOwnerOutcome::Idle);
            }
        }
    }
}

/// Diagnostic-only record of one decision point inside
/// [`SwarmCoordinator::terminate`]. Exists to make a missing session teardown
/// name its own branch instead of being reconstructed from code reading: the
/// teardowns==1 orphan defect (MT-009) survived three refuted hypotheses
/// precisely because the failure state could not say which exit path skipped
/// `run_teardown_bounded`. Compiled only for tests/test-utils; production
/// builds carry no trace state and pay no allocation.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone)]
pub struct TerminateTraceEvent {
    pub instance_id: ModelInstanceId,
    pub step: String,
}

struct PendingOrphanCleanup {
    instance_id: ModelInstanceId,
    live: LiveSession,
    permit: Option<RunSlot>,
    checkout_lease: Option<CheckoutLeaseGuard>,
    committed_memory_bytes: u64,
    /// Why the session was refused; its STOP carries this.
    reason: String,
    start: Option<crate::process_ledger::ProcessStart>,
    stop: Option<ProcessStop>,
    lifecycle_attempted: bool,
    last_stop_outcome: Option<String>,
    teardown_succeeded: bool,
    stop_succeeded: bool,
    owner_generation: u64,
    in_progress: bool,
    /// Failed attempts of the reaper. They space out its warnings.
    failed_retries: u32,
    eviction_event_id: uuid::Uuid,
}

struct OrphanCleanupOwnershipGuard {
    inner: Arc<Inner>,
    cleanup_id: uuid::Uuid,
    generation: u64,
}

impl Drop for OrphanCleanupOwnershipGuard {
    fn drop(&mut self) {
        let mut cleanups = self.inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
        if let Some(cleanup) = cleanups.get_mut(&self.cleanup_id) {
            if cleanup.owner_generation == self.generation { cleanup.in_progress = false; }
        }
    }
}

/// The bytes of the model files: the least memory that loading them commits. `None` when they cannot be read.
fn model_weight_bytes(artifact_path: &str) -> Option<u64> {
    let metadata = std::fs::metadata(artifact_path).ok()?;
    if metadata.is_file() {
        return Some(metadata.len());
    }
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(artifact_path).ok()? {
        let metadata = entry.ok()?.metadata().ok()?;
        if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    (bytes > 0).then_some(bytes)
}

fn reserves_host_committed_memory(request: &SpawnRequest) -> bool {
    matches!(request.provider, None | Some(ProviderKind::Local))
}


struct OperatorChatProfileAdmissionOwnerV1 {
    prepared: super::model_lane::PreparedOperatorChatProfileV1,
    original_request: SpawnRequest,
    selection: super::operator_chat::OperatorChatSelection,
    scope: super::resource_scope::ExactResourceScopeAttribution,
    original: Arc<super::operator_chat::CapturedOperatorChatLaunch>,
    deadline: std::time::Instant,
    cancellation: CancellationToken,
    operation_id: uuid::Uuid,
}
impl OperatorChatProfileAdmissionOwnerV1 {
    async fn transition(&mut self, store: &super::model_lane::ModelLaneStore,
        status: &'static str, lane_event_id: Option<&str>) -> SwarmResult<()> {
        let owner: Arc<dyn std::any::Any + Send + Sync> = self.original.clone();
        let operation = store.transition_operator_chat_profile(&mut self.prepared, &self.original_request,
            &self.selection, &self.scope, status, lane_event_id, self.operation_id, owner);
        let result = if matches!(status, "expired" | "cancelled" | "failed") {
            store.surreal_storage().with_profile_admission_finalization(operation).await
        } else {
            crate::storage::surreal::with_profile_admission_window(
                self.deadline, self.cancellation.clone(), operation,
            ).await
        };
        result.map_err(|error| SwarmError::LedgerFailed(format!("ordinary profile admission transition failed: {error}")))
    }
}

impl SwarmCoordinator {
    pub(crate) async fn spawn_session_with_original_operator_chat_launch(
        &self,
        request: SpawnRequest,
        existing_run: Option<ModelLaneRunRecord>,
        original: Option<Arc<super::operator_chat::CapturedOperatorChatLaunch>>,
    ) -> SwarmResult<ModelInstanceId> {
        if original.as_ref().is_some_and(|source| !source.matches_request(&request)) {
            return Err(SwarmError::LedgerFailed("original launch request differs".into()));
        }
        if original.is_some() && request.dexterity_launch.is_none() {
            return Err(SwarmError::LedgerFailed("original launch contract unavailable".into()));
        }
        self.spawn_session_with_run(request, existing_run, original, None, None)
            .await.map(|(instance, _)| instance)
    }

    pub(crate) fn original_operator_chat_launch(
        &self,
        registered: &RegisteredValidatorInstance,
        scope: &super::resource_scope::ExactResourceScopeAttribution,
    ) -> SwarmResult<Arc<BoundOperatorChatLaunch>> {
        let denied = || SwarmError::LedgerFailed("original launch source unavailable".into());
        if !std::sync::Weak::ptr_eq(&registered.owner, &Arc::downgrade(&self.inner)) {
            return Err(denied());
        }
        let registry = self.inner.registry.lock().map_err(|_| denied())?;
        let handle = registry.get(&registered.instance_id).ok_or_else(denied)?;
        if handle.spawn_generation != registered.spawn_generation
            || handle.model_id != registered.model_id
            || handle.parent_session_id != registered.parent_session_id
            || !handle.dexterity_model_lane_persisted
            || !matches!(handle.state, ModelSessionState::Ready | ModelSessionState::Generating)
            || handle.lease.is_expired(Utc::now())
            || handle.cleanup.is_some()
        {
            return Err(denied());
        }
        let source = handle.original_operator_chat_launch.as_ref().ok_or_else(denied)?;
        if source.original.scope() != scope
            || source.instance_id() != handle.instance_id
            || source.spawn_generation != handle.spawn_generation
            || source.launch_contract().map(|launch| launch.lane_id.as_str())
                != handle.dexterity_lane_id.as_deref()
        {
            return Err(denied());
        }
        Ok(Arc::clone(source))
    }

    /// The operator-chat launches of `scope` whose session runs now, in the order of their start. These are the
    /// sessions that [`Self::original_operator_chat_launch`] accepts.
    pub(crate) fn running_operator_chat_launches(
        &self,
        scope: &super::resource_scope::ExactResourceScopeAttribution,
    ) -> Vec<Arc<BoundOperatorChatLaunch>> {
        let now = Utc::now();
        let mut launches: Vec<_> = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|handle| {
                handle.dexterity_model_lane_persisted
                    && matches!(handle.state, ModelSessionState::Ready | ModelSessionState::Generating)
                    && !handle.lease.is_expired(now)
                    && handle.cleanup.is_none()
            })
            .filter_map(|handle| handle.original_operator_chat_launch.clone())
            .filter(|launch| launch.original.scope() == scope)
            .collect();
        launches.sort_by_key(|launch| launch.spawn_generation);
        launches
    }

    /// Build a fail-closed coordinator. `factory`, `sink`, and `ledger` are
    /// injected so the same coordinator code runs in production and tests, but
    /// runtime creation still requires a Dexterity launch contract. With no
    /// ModelLaneStore wired, any Dexterity launch also fails before factory
    /// creation; callers that need runnable model launches should use
    /// [`Self::new_with_model_lane_store`].
    pub fn new(
        config: SwarmConfig,
        factory: Arc<dyn ModelSessionFactory>,
        sink: Arc<dyn SwarmEventSink>,
        ledger: LedgerBatcher,
    ) -> Self {
        Self::new_with_dexterity_launch_requirement(config, factory, sink, ledger, None, true)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_legacy_without_dexterity_for_tests(
        config: SwarmConfig,
        factory: Arc<dyn ModelSessionFactory>,
        sink: Arc<dyn SwarmEventSink>,
        ledger: LedgerBatcher,
    ) -> Self {
        Self::new_with_dexterity_launch_requirement(config, factory, sink, ledger, None, false)
    }

    pub fn new_with_model_lane_store(
        config: SwarmConfig,
        factory: Arc<dyn ModelSessionFactory>,
        sink: Arc<dyn SwarmEventSink>,
        ledger: LedgerBatcher,
        model_lane_store: ModelLaneStore,
    ) -> Self {
        Self::new_with_dexterity_launch_requirement(
            config,
            factory,
            sink,
            ledger,
            Some(model_lane_store),
            true,
        )
    }

    fn new_with_dexterity_launch_requirement(
        config: SwarmConfig,
        factory: Arc<dyn ModelSessionFactory>,
        sink: Arc<dyn SwarmEventSink>,
        ledger: LedgerBatcher,
        model_lane_store: Option<ModelLaneStore>,
        dexterity_launch_required: bool,
    ) -> Self {
        let routing_execution_store = model_lane_store
            .as_ref()
            .cloned()
            .map(super::routing_execution::ModelLaneRoutingExecutionStore::new);
        let semaphore = Arc::new(Semaphore::new(config.budget.max_concurrent.max(1)));
        let cold_start_semaphore = Arc::new(Semaphore::new(
            config.budget.max_concurrent_cold_starts.max(1),
        ));
        let breaker = FailureFingerprintBreaker::new(config.breaker);
        let inner = Arc::new(Inner {
            registry: Mutex::new(HashMap::new()),
            orphan_cleanups: Mutex::new(HashMap::new()),
            breaker: Mutex::new(breaker),
            accounting: Mutex::new(Accounting::default()),
            semaphore,
            cold_start_semaphore,
            budget: Mutex::new(config.budget),
            person_limits_source: OnceLock::new(),
            person_limits: Mutex::new(PersonRunLimits::default()),
            work_units: WorkUnits::default(),
            cold_starts_in_flight: Arc::new(AtomicUsize::new(0)),
            lifetime_spawns: AtomicU64::new(0),
            spawn_admission_closed: AtomicBool::new(false),
            checkpoints: CheckpointLimits::new(CHECKPOINT_LIMIT.min(config.teardown_timeout)),
            spawn_pre_registration: AtomicUsize::new(0),
            pending_spawns: Mutex::new(HashMap::new()),
            routing_spawn_admissions: Mutex::new(HashMap::new()),
            managed_generations: Mutex::new(HashMap::new()),
            effective_max_concurrent: AtomicUsize::new(config.budget.max_concurrent.max(1)),
            desired_max_concurrent: AtomicUsize::new(config.budget.max_concurrent.max(1)),
            checkout_lease_generation: AtomicU64::new(0),
            routing_execution_store,
            process_reclaimer: Mutex::new(None),
            dexterity_launch_required,
            #[cfg(any(test, feature = "test-utils"))]
            terminate_trace_enabled: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-utils"))]
            terminate_trace: Mutex::new(Vec::new()),
            #[cfg(any(test, feature = "test-utils"))]
            routing_after_launch_intent_pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            routing_before_pending_registration_pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            routing_before_dispatch_error_cleanup_pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            routing_before_authority_request_commit_pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            routing_before_acknowledgement_pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            reaper_after_snapshot_pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            cleanup_retry_after_snapshot_pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            lane_save_fault: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            stall_checkpoints: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-utils"))]
            terminal_commit_uncertain: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-utils"))]
            fail_next_routing_output_persistence: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-utils"))]
            routing_ack_continuation_failure: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            routing_ack_service_validation_failure: Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            fail_next_sibling_cancellation_persistence: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-utils"))]
            fail_next_routing_cancellation_persistence: AtomicBool::new(false),
            config,
            factory,
            sink,
            ledger,
            model_lane_store,
        });
        Self {
            inner,
            reaper: Arc::new(ReaperHandle::new()),
        }
    }

    pub fn session_cancel_token(&self, instance_id: ModelInstanceId) -> Option<CancellationToken> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .map(|h| h.cancel.clone())
    }

    pub fn model_lane_store(&self) -> Option<ModelLaneStore> {
        self.inner.model_lane_store.clone()
    }

    pub(crate) fn registered_validator_instance(
        &self,
        instance_id: ModelInstanceId,
    ) -> SwarmResult<RegisteredValidatorInstance> {
        let registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry.get(&instance_id)
            .ok_or(SwarmError::UnknownInstance(instance_id))?;
        if !matches!(handle.state, ModelSessionState::Ready | ModelSessionState::Generating)
            || handle.lease.is_expired(Utc::now())
            || handle.cleanup.is_some()
        {
            return Err(SwarmError::LedgerFailed(format!(
                "validator producer {instance_id} has no current live registry incarnation"
            )));
        }
        Ok(RegisteredValidatorInstance {
            owner: Arc::downgrade(&self.inner),
            instance_id: handle.instance_id,
            spawn_generation: handle.spawn_generation,
            model_id: handle.model_id,
            parent_session_id: handle.parent_session_id.clone(),
        })
    }

    pub(crate) fn registered_validator_instance_by_ref(&self, selector: &str) -> SwarmResult<RegisteredValidatorInstance> {
        let instance = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            registry.keys().find(|instance| instance.to_string() == selector).copied()
        }.ok_or_else(|| SwarmError::LedgerFailed("selected runtime is unavailable".into()))?;
        self.registered_validator_instance(instance)
    }

    pub(crate) fn current_validator_producer(&self, registered: &RegisteredValidatorInstance)
        -> SwarmResult<Option<Arc<ValidatorProducerKey>>>
    {
        if !std::sync::Weak::ptr_eq(&registered.owner, &Arc::downgrade(&self.inner)) {
            return Err(SwarmError::LedgerFailed("runtime registration owner differs".into()));
        }
        let registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry.get(registered.instance_id()).ok_or(SwarmError::UnknownInstance(*registered.instance_id()))?;
        if handle.spawn_generation != registered.spawn_generation
            || !matches!(handle.state, ModelSessionState::Ready | ModelSessionState::Generating)
            || handle.lease.is_expired(Utc::now()) || handle.cleanup.is_some()
        { return Err(SwarmError::LedgerFailed("runtime registration is stale".into())); }
        Ok(handle.validator_producer.clone())
    }

    pub async fn launch_no_os_model_lane(
        &self,
        request: DexterityLaunchAdapterRequest,
        caller: DexterityNoOsLaunchCaller,
    ) -> SwarmResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        if !matches!(
            request.adapter_kind,
            DexterityLaunchAdapterKind::HumanOperator
                | DexterityLaunchAdapterKind::Subagent
                | DexterityLaunchAdapterKind::Validator
        ) {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS launch requires human/operator, subagent, or validator adapter; got {}",
                request.adapter_kind.as_str()
            )));
        }
        validate_no_os_launch_caller(&request, &caller)?;
        self.validate_no_os_authority_session(&caller)?;
        let registry = DexterityLaunchAdapterRegistry::standard();
        let descriptor = registry
            .descriptor(&request.adapter_kind)
            .map_err(|err| {
                SwarmError::LedgerFailed(format!("Dexterity no-OS descriptor failed: {err}"))
            })?
            .clone();
        let launch = registry.normalize(request).map_err(|err| {
            SwarmError::LedgerFailed(format!("Dexterity no-OS preflight failed: {err}"))
        })?;
        if !matches!(
            &descriptor.runtime_binding,
            ModelLaneRuntimeBinding::Human
                | ModelLaneRuntimeBinding::Subagent
                | ModelLaneRuntimeBinding::Validator
        ) || launch.process_ownership_ref.is_some()
            || launch.no_os_process_reason_ref.is_none()
        {
            return Err(SwarmError::LedgerFailed(
                "Dexterity no-OS launch normalized to an invalid runtime ownership contract".into(),
            ));
        }
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return Err(SwarmError::LedgerFailed(
                "Dexterity no-OS launch requires ModelLaneStore".into(),
            ));
        };
        let records = launch.to_records().map_err(|err| {
            SwarmError::LedgerFailed(format!("Dexterity no-OS record preparation failed: {err}"))
        })?;
        let (run, lane) = store.record_prepared_launch(records).await.map_err(|err| {
            SwarmError::LedgerFailed(format!("Dexterity no-OS launch record failed: {err}"))
        })?;
        Box::pin(self.checkpoint_no_os_lane(store, &lane)).await;
        Ok((run, lane))
    }

    pub fn authorize_no_os_model_lane(
        &self,
        request: &DexterityLaunchAdapterRequest,
        authority_instance_id: ModelInstanceId,
    ) -> SwarmResult<DexterityNoOsLaunchCaller> {
        if !matches!(
            request.adapter_kind,
            DexterityLaunchAdapterKind::HumanOperator
                | DexterityLaunchAdapterKind::Subagent
                | DexterityLaunchAdapterKind::Validator
        ) {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS authority can only authorize human/operator, subagent, or validator lanes; got {}",
                request.adapter_kind.as_str()
            )));
        }
        let registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry
            .get(&authority_instance_id)
            .ok_or(SwarmError::UnknownInstance(authority_instance_id))?;
        if !matches!(
            handle.state,
            ModelSessionState::Ready | ModelSessionState::Generating
        ) {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS authority session {authority_instance_id} must be Ready or Generating; got {:?}",
                handle.state
            )));
        }
        if handle.lease.is_expired(Utc::now()) {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS authority session {authority_instance_id} lease is expired"
            )));
        }
        if handle.lease.owner != request.owner_session {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS authority owner {} does not match lane owner {}",
                handle.lease.owner, request.owner_session
            )));
        }
        let capability_receipt_ref = expected_no_os_capability_receipt_ref(
            authority_instance_id,
            &request.owner_session,
            &request.adapter_kind,
            &request.run_id,
            &request.lane_id,
        );
        Ok(DexterityNoOsLaunchCaller {
            caller_session: request.owner_session.clone(),
            adapter_kind: request.adapter_kind.clone(),
            run_id: request.run_id.clone(),
            lane_id: request.lane_id.clone(),
            authority_instance_id,
            capability_receipt_ref,
        })
    }

    fn validate_no_os_authority_session(
        &self,
        caller: &DexterityNoOsLaunchCaller,
    ) -> SwarmResult<()> {
        let registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry
            .get(&caller.authority_instance_id)
            .ok_or(SwarmError::UnknownInstance(caller.authority_instance_id))?;
        if !matches!(
            handle.state,
            ModelSessionState::Ready | ModelSessionState::Generating
        ) {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS authority session {} must still be Ready or Generating; got {:?}",
                caller.authority_instance_id, handle.state
            )));
        }
        if handle.lease.is_expired(Utc::now()) {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS authority session {} lease is expired",
                caller.authority_instance_id
            )));
        }
        if handle.lease.owner != caller.caller_session {
            return Err(SwarmError::LedgerFailed(format!(
                "Dexterity no-OS authority owner {} no longer matches caller_session {}",
                handle.lease.owner, caller.caller_session
            )));
        }
        Ok(())
    }

    /// Launch an operator-requested subagent lane that is owned by a Handshake
    /// manager and has no OS process to spawn. This is intentionally narrower
    /// than [`Self::launch_no_os_model_lane`]: it only accepts the subagent
    /// adapter and still normalizes through the Dexterity registry before the
    /// atomic embedded-Surreal ModelLane/EventLedger authority write.
    pub async fn launch_operator_subagent_model_lane(
        &self,
        request: DexterityLaunchAdapterRequest,
    ) -> SwarmResult<(
        ModelLaneRunRecord,
        ModelLaneRecord,
        OperatorSubagentManagerLane,
    )> {
        if request.adapter_kind != DexterityLaunchAdapterKind::Subagent {
            return Err(SwarmError::LedgerFailed(format!(
                "operator subagent launch requires subagent adapter; got {}",
                request.adapter_kind.as_str()
            )));
        }
        let registry = DexterityLaunchAdapterRegistry::standard();
        let descriptor = registry
            .descriptor(&request.adapter_kind)
            .map_err(|err| {
                SwarmError::LedgerFailed(format!("Dexterity subagent descriptor failed: {err}"))
            })?
            .clone();
        let launch = registry.normalize(request).map_err(|err| {
            SwarmError::LedgerFailed(format!("Dexterity subagent preflight failed: {err}"))
        })?;
        if descriptor.runtime_binding != ModelLaneRuntimeBinding::Subagent
            || launch.process_ownership_ref.is_some()
            || launch.no_os_process_reason_ref.is_none()
        {
            return Err(SwarmError::LedgerFailed(
                "operator subagent launch normalized to an invalid no-OS contract".into(),
            ));
        }
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return Err(SwarmError::LedgerFailed(
                "operator subagent launch requires ModelLaneStore".into(),
            ));
        };
        let records = launch.to_records().map_err(|err| {
            SwarmError::LedgerFailed(format!(
                "Dexterity subagent record preparation failed: {err}"
            ))
        })?;
        let (run, lane) = store.record_prepared_launch(records).await.map_err(|err| {
            SwarmError::LedgerFailed(format!("Dexterity subagent launch record failed: {err}"))
        })?;
        Box::pin(self.checkpoint_no_os_lane(store, &lane)).await;
        let manager = OperatorSubagentManagerLane {
            run_id: run.run_id.clone(),
            lane_id: lane.lane_id.clone(),
            owner_session: lane.owner_session.clone(),
            manager_receipt_ref: format!(
                "subagent-manager-receipt://{}/{}/{}",
                run.run_id,
                lane.lane_id,
                uuid::Uuid::now_v7()
            ),
        };
        Ok((run, lane, manager))
    }

    /// Store one output of the SubagentManager and its payload binding together.
    /// This is the checked entry point for such output. Run, lane and owner must
    /// equal those of the receipt, the lane must exist in the scope of the login,
    /// and it must be a SubagentManager lane without a process. The store refuses
    /// the output of a lane that has ended.
    ///
    /// The methods of ModelLaneStore do not check the receipt, so a receipt
    /// reference in a stored message is no proof. After a restart of the lane
    /// under the same id the old receipt works again. The store refuses an output
    /// that calls itself an operator decision or a validator verdict, because the
    /// lane is neither the operator's nor a validator's.
    pub async fn record_operator_subagent_manager_output(
        &self,
        manager: &OperatorSubagentManagerLane,
        mut message: NewModelLaneMessage,
        binding: NewModelLaneContextBundleArtifactBinding,
    ) -> SwarmResult<ModelLaneMessageRecord> {
        if message.run_id != manager.run_id
            || message.from_lane_id != manager.lane_id
            || message.owner_session != manager.owner_session
            || binding.run_id != manager.run_id
            || binding.owner_session != manager.owner_session
        {
            return Err(SwarmError::LedgerFailed(
                "SubagentManager output does not match its coordinator-issued lane receipt".into(),
            ));
        }
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return Err(SwarmError::LedgerFailed(
                "SubagentManager output requires ModelLaneStore".into(),
            ));
        };
        let lane = store
            .message_source_lane(&manager.lane_id)
            .await
            .map_err(|err| {
                SwarmError::LedgerFailed(format!(
                    "SubagentManager lane {} lookup failed: {err}",
                    manager.lane_id
                ))
            })?
            .ok_or_else(|| {
                SwarmError::LedgerFailed(format!(
                    "SubagentManager lane {} is missing",
                    manager.lane_id
                ))
            })?;
        if lane.run_id != manager.run_id || !is_no_process_subagent_lane(&lane) {
            return Err(SwarmError::LedgerFailed(format!(
                "lane {} is not a coordinator-owned no-OS SubagentManager lane",
                manager.lane_id
            )));
        }
        let diagnostic = message.diagnostic_payload.as_object_mut().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "SubagentManager output diagnostic_payload must be an object".into(),
            )
        })?;
        diagnostic.insert(
            "subagent_manager_receipt_ref".into(),
            serde_json::Value::String(manager.manager_receipt_ref.clone()),
        );
        store
            .record_message_with_payload_binding(message, binding)
            .await
            .map_err(|err| {
                SwarmError::LedgerFailed(format!(
                    "SubagentManager output persistence failed: {err}"
                ))
            })
    }

    /// Start the single background reaper task. Idempotent: a second call is a
    /// no-op while a reaper is already running.
    pub fn start_reaper(&self) {
        let mut guard = self.reaper.task.lock().expect("reaper lock poisoned");
        if guard.is_some() {
            return;
        }
        let inner = self.inner.clone();
        let interval = inner.config.reaper_scan_interval;
        let handle = tokio::spawn(async move {
            let ticker = || {
                let mut ticker = tokio::time::interval(interval.max(Duration::from_millis(1)));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker
            };
            // Two loops, because a stuck orphan can use up its whole time limit in every pass and
            // an expired lease must not wait for that.
            let leases = async {
                let mut ticker = ticker();
                loop {
                    ticker.tick().await;
                    reap_expired(&inner).await;
                }
            };
            let orphans = async {
                let mut ticker = ticker();
                loop {
                    ticker.tick().await;
                    reap_orphans(&inner).await;
                }
            };
            tokio::join!(leases, orphans);
        });
        *guard = Some(handle);
    }

    /// Stop the reaper (used on shutdown / in tests).
    pub fn stop_reaper(&self) {
        if let Some(handle) = self
            .reaper
            .task
            .lock()
            .expect("reaper lock poisoned")
            .take()
        {
            handle.abort();
        }
    }

    /// THE single spawn entrypoint. Enforces, in order: breaker ADMISSION gate
    /// -> budget (token/cost) -> lifetime spawn ceiling -> concurrency permit ->
    /// factory create -> atomic dedup + registry insert + lease + events. Any
    /// bound failure returns a typed error and the partially-acquired resources
    /// are released.
    pub async fn spawn_session(&self, request: SpawnRequest) -> SwarmResult<ModelInstanceId> {
        self.spawn_session_with_generation(request)
            .await
            .map(|(instance_id, _)| instance_id)
    }

    /// Ask the breaker whether a spawn carrying `signature` would be admitted
    /// right now. Lets a caller pre-empt a doomed retry without paying the
    /// factory cost. `signature` is computed from a prior error via
    /// [`FailureFingerprint::compute`].
    pub fn breaker_admits(&self, fp: &FailureFingerprint) -> bool {
        let mut breaker = self.inner.breaker.lock().expect("breaker poisoned");
        matches!(
            breaker.admit(fp, std::time::Instant::now()),
            AdmitDecision::Admit
        )
    }

    /// Transition a live session's state, validating the transition centrally.
    pub fn transition(
        &self,
        instance_id: ModelInstanceId,
        to: ModelSessionState,
    ) -> SwarmResult<()> {
        let from = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get_mut(&instance_id)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            let from = handle.state;
            if !from.can_transition(to) {
                return Err(SwarmError::InvalidStateTransition { from, to });
            }
            if from == ModelSessionState::Loading
                && to == ModelSessionState::Ready
                && !handle.dexterity_model_lane_persisted
            {
                return Err(SwarmError::LedgerFailed(
                    "Dexterity session cannot become Ready before ModelLane persistence commits"
                        .into(),
                ));
            }
            handle.state = to;
            from
        };
        self.emit_event(SwarmEvent::SessionStateChanged {
            instance_id,
            from,
            to,
        })?;
        if to == ModelSessionState::Ready {
            self.emit_event(SwarmEvent::SessionReady { instance_id })?;
        }
        Ok(())
    }

    /// Renew a session's claim lease (extends `expires_at` by the configured
    /// TTL from now). A live session calls this to keep the reaper from
    /// reclaiming it.
    pub fn renew_lease(&self, instance_id: ModelInstanceId) -> SwarmResult<()> {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry
            .get_mut(&instance_id)
            .ok_or(SwarmError::UnknownInstance(instance_id))?;
        handle.lease.expires_at = Utc::now()
            + chrono::Duration::from_std(self.inner.config.lease_ttl)
                .unwrap_or_else(|_| chrono::Duration::seconds(300));
        Ok(())
    }

    /// Mark a session completed: drives it to a terminal Completed state,
    /// writes the ledger stop row, evicts it, and emits the events.
    ///
    /// When the cloud consent ran out first, the session is closed as failed instead and its slot is
    /// free. That is an error whose text contains `cloud_consent_expired_before_completion`.
    pub async fn complete_session(&self, instance_id: ModelInstanceId) -> SwarmResult<()> {
        let end = self
            .terminate_with_contention(
                instance_id,
                ModelSessionState::Completed,
                "completed",
                0,
                None,
                CleanupContentionPolicy::WaitForOwner,
                None,
            )
            .await?;
        match end {
            SessionEnd::Closed => Ok(()),
            SessionEnd::CompletionExpired => Err(SwarmError::LedgerFailed(format!(
                "{CLOUD_CONSENT_EXPIRED_BEFORE_COMPLETION}: session {instance_id} is closed as failed because its cloud consent ran out; the captured output is kept"
            ))),
            SessionEnd::AccessEnded => Err(access_ended_error(instance_id)),
        }
    }

    /// Cancel a session: cancels its token, tears down (frees) the runtime,
    /// writes the ledger stop, evicts it, emits the cancelled event.
    ///
    /// The `SessionCancelled` event is emitted ONLY after `terminate` actually
    /// removed a live handle (C6): cancelling an already-reaped / unknown
    /// instance returns `UnknownInstance` and emits NO spurious cancel event.
    pub async fn cancel_session(
        &self,
        instance_id: ModelInstanceId,
        reason: impl Into<String>,
    ) -> SwarmResult<()> {
        self.cancel_session_as(instance_id, reason.into(), CleanupContentionPolicy::WaitForOwner)
            .await
    }

    /// As [`Self::cancel_session`], for the operator-chat launch that runs this session. When the access of the launch
    /// has ended for good, nothing can store the end of its lane any more. The session is then closed as by the
    /// shutdown, after its teardown and its STOP, so that its slot and its folder are free.
    pub(crate) async fn end_session_of_launch(
        &self,
        instance_id: ModelInstanceId,
        reason: String,
    ) -> SwarmResult<()> {
        self.cancel_session_as(instance_id, reason, CleanupContentionPolicy::Launch)
            .await
    }

    async fn cancel_session_as(
        &self,
        instance_id: ModelInstanceId,
        reason: String,
        contention: CleanupContentionPolicy,
    ) -> SwarmResult<()> {
        let is_live = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .contains_key(&instance_id);
        if !is_live {
            if let Some(cancel) = self
                .inner
                .pending_spawns
                .lock()
                .expect("pending spawns poisoned")
                .get(&instance_id)
                .map(|pending| pending.cancel.clone())
            {
                cancel.cancel();
                return Ok(());
            }
        }
        self.terminate_with_contention(
            instance_id,
            ModelSessionState::Cancelled,
            &reason,
            -1,
            None,
            contention,
            None,
        )
        .await
        .map(|_| ())
    }

    /// Asks a starting or live session to stop, without choosing how it ends: the caller that runs it
    /// notices and ends it.
    pub(crate) fn request_session_stop(&self, instance_id: ModelInstanceId) {
        let live = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .map(|handle| (handle.cancel.clone(), Arc::clone(&handle.runtime)));
        if let Some((cancel, runtime)) = live {
            cancel.cancel();
            runtime.cancel(cancel);
            return;
        }
        if let Some(pending) = self
            .inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned")
            .get(&instance_id)
        {
            pending.cancel.cancel();
        }
    }

    /// How long the session of `request` may live: its own time box, otherwise the lease that every session gets.
    pub(crate) fn launch_lifetime(&self, request: &SpawnRequest) -> Duration {
        request.time_box.unwrap_or(self.inner.config.lease_ttl)
    }

    pub(crate) fn launch_access_check(&self) -> Duration {
        self.inner.config.launch_access_check
    }

    /// Record token/cost usage against the run budget.
    pub(crate) fn reserve_tokens(&self, tokens: u64) -> SwarmResult<TokenReservation> {
        let limit = self.inner.budget().max_total_tokens;
        let mut accounting = self.inner.accounting.lock().expect("accounting poisoned");
        let taken = accounting.tokens_used.saturating_add(accounting.tokens_reserved);
        if limit.is_some_and(|limit| taken.saturating_add(tokens) > limit) {
            return Err(SwarmError::BudgetExhausted {
                dimension: "tokens".to_string(),
            });
        }
        accounting.tokens_reserved = accounting.tokens_reserved.saturating_add(tokens);
        Ok(TokenReservation {
            inner: Arc::clone(&self.inner),
            tokens,
        })
    }

    pub fn record_usage(&self, tokens: u64, cost_micros: u64) {
        let mut acc = self.inner.accounting.lock().expect("accounting poisoned");
        acc.tokens_used = acc.tokens_used.saturating_add(tokens);
        acc.cost_micros_used = acc.cost_micros_used.saturating_add(cost_micros);
    }

    /// Tokens and cost reported since the program started. `None`: nothing was reported, so it is not known.
    pub fn reported_usage(&self) -> (Option<u64>, Option<u64>) {
        let acc = self.inner.accounting.lock().expect("accounting poisoned");
        let reported = |used: u64| (used > 0).then_some(used);
        (reported(acc.tokens_used), reported(acc.cost_micros_used))
    }

    /// Sessions and launches whose clean-up has not finished and is still to be tried again.
    pub fn pending_cleanup_count(&self) -> usize {
        let sessions = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|handle| handle.cleanup.is_some())
            .count();
        sessions + self.inner.orphan_cleanups.lock().expect("orphan cleanups poisoned").len()
    }

    /// Snapshot of remaining budget across every dimension.
    pub fn remaining(&self) -> BudgetRemaining {
        let budget = self.inner.budget();
        let lifetime = self.inner.lifetime_spawns.load(Ordering::SeqCst);
        let acc = self.inner.accounting.lock().expect("accounting poisoned");
        let tokens_remaining = budget
            .max_total_tokens
            .map(|max| max.saturating_sub(acc.tokens_used));
        let cost_remaining = budget
            .max_total_cost_micros
            .map(|max| max.saturating_sub(acc.cost_micros_used));
        let committed_memory_bytes_remaining = budget
            .max_committed_memory_bytes
            .map(|max| max.saturating_sub(acc.committed_memory_bytes_used));
        let lifetime_remaining = budget.max_lifetime_spawns.saturating_sub(lifetime);
        let exhausted = lifetime_remaining == 0
            || tokens_remaining == Some(0)
            || cost_remaining == Some(0)
            || committed_memory_bytes_remaining == Some(0);
        BudgetRemaining {
            concurrency_permits_available: self.inner.semaphore.available_permits(),
            lifetime_spawns_remaining: lifetime_remaining,
            tokens_remaining,
            cost_micros_remaining: cost_remaining,
            cost_usage_unknown: cost_remaining.is_some() && acc.cost_micros_used == 0,
            committed_memory_bytes_remaining,
            exhausted,
        }
    }

    /// Test-only: breaker state for a signature (C4 healing proof).
    #[cfg(test)]
    pub(crate) fn breaker_state_for_test(
        &self,
        fp: &FailureFingerprint,
    ) -> super::breaker::BreakerState {
        self.inner
            .breaker
            .lock()
            .expect("breaker poisoned")
            .state_of(fp)
    }

    /// Test-only: number of consecutive failures the breaker has recorded for a
    /// signature (C4 healing proof — a real success must reset this to 0).
    #[cfg(test)]
    pub(crate) fn breaker_consecutive_failures_for_test(&self, fp: &FailureFingerprint) -> u32 {
        self.inner
            .breaker
            .lock()
            .expect("breaker poisoned")
            .consecutive_failures(fp)
    }

    /// The live `Arc<dyn ModelRuntime>` registered for a spawned instance, or
    /// `None` unless the session is `Ready` or `Generating`: a session that still
    /// loads has no stored lane yet, and one that is being ended must not be used.
    ///
    /// Only for tests. Product code generates through [`Self::generate_session`] and
    /// its siblings, which bind the call to the session's cancellation and records.
    /// The returned `Arc` is a clone of the coordinator-owned handle; the
    /// coordinator retains ownership for teardown.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn session_runtime(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<Arc<dyn crate::model_runtime::ModelRuntime>> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .filter(|h| {
                matches!(
                    h.state,
                    ModelSessionState::Ready | ModelSessionState::Generating
                )
            })
            .map(|h| h.runtime.clone())
    }

    /// The runtime-minted `ModelId` registered for a spawned instance (the id the
    /// factory's load returned, which the generate/score path needs), or `None`
    /// unless the session is `Ready` or `Generating`.
    pub fn session_model_id(&self, instance_id: ModelInstanceId) -> Option<ModelId> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .filter(|h| {
                matches!(
                    h.state,
                    ModelSessionState::Ready | ModelSessionState::Generating
                )
            })
            .map(|h| h.model_id)
    }

    /// Board/lineage grouping for a live session: `(swarm_id, worktree_id)` as
    /// copied from its SpawnRequest. Drives the operator board swimlanes and the
    /// Flight-Recorder drill-down join. `None` if the instance is not live.
    pub fn session_grouping(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<(Option<String>, Option<String>)> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .map(|h| (h.swarm_id.clone(), h.worktree_id.clone()))
    }

    /// Read-only snapshot of every **live** (non-terminal) instance currently
    /// registered under `swarm_id`. This is the authoritative per-swarm
    /// enumeration the operator-board and the calendar teardown need to cancel
    /// ALL sessions in a swarm — including ones spawned manually, not just by a
    /// scheduler — without reaching into the private registry.
    ///
    /// Semantics + hardening:
    /// * **Exact-match, non-empty:** only handles whose `swarm_id == Some(q)` for
    ///   the queried `q` are returned. Sessions with no swarm (`None`) never
    ///   match, and a blank/whitespace query returns empty rather than matching
    ///   sessions that happen to carry an empty swarm id — a teardown must never
    ///   fan out to unrelated sessions.
    /// * **Terminal excluded:** already-stopped/failed/cancelled handles are
    ///   filtered out, so the caller never tries to re-cancel a dead id.
    /// * **Snapshot, not a live view:** the returned `Vec` is a point-in-time
    ///   copy taken under the registry lock and released before return — NO lock
    ///   is held across the caller's subsequent async `cancel_session` calls. The
    ///   caller MUST re-check `session_state` before cancelling each id, because
    ///   an instance can become terminal (reaped by its time-box, completed, or
    ///   cancelled concurrently) between this snapshot and the cancel; that
    ///   re-check makes the benign TOCTOU a no-op.
    pub fn live_instances_in_swarm(&self, swarm_id: &str) -> Vec<ModelInstanceId> {
        let swarm_id = swarm_id.trim();
        if swarm_id.is_empty() {
            return Vec::new();
        }
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|h| !h.state.is_terminal())
            .filter(|h| h.swarm_id.as_deref() == Some(swarm_id))
            .map(|h| h.instance_id)
            .collect()
    }

    /// Test-only: the live `Arc<dyn ModelRuntime>` registered for an instance,
    /// so the env-gated real parallel test can drive a genuine generate against
    /// exactly the session the coordinator spawned.
    #[cfg(test)]
    pub(crate) fn session_runtime_for_test(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<Arc<dyn crate::model_runtime::ModelRuntime>> {
        self.session_runtime(instance_id)
    }

    /// Test-only: the runtime-minted `ModelId` registered for an instance (the
    /// id the factory's load returned, which the candle generate path needs).
    #[cfg(test)]
    pub(crate) fn session_model_id_for_test(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<ModelId> {
        self.session_model_id(instance_id)
    }

    /// Number of breaker signatures currently tracked (observability + the
    /// unbounded-growth guard test, C5).
    pub fn breaker_signature_count(&self) -> usize {
        self.inner
            .breaker
            .lock()
            .expect("breaker poisoned")
            .tracked_signatures()
    }

    /// Sizes of the per-instance accounting maps `(respawns, signatures)`
    /// (observability + the unbounded-growth guard test, C5).
    pub fn accounting_map_sizes(&self) -> (usize, usize) {
        let acc = self.inner.accounting.lock().expect("accounting poisoned");
        (acc.respawns.len(), acc.last_failure_signature.len())
    }

    /// Number of live (non-terminal) sessions currently in the registry.
    pub fn live_session_count(&self) -> usize {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|h| !h.state.is_terminal())
            .count()
    }

    /// Current state of an instance, if present in the registry.
    pub fn session_state(&self, instance_id: ModelInstanceId) -> Option<ModelSessionState> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .map(|h| h.state)
    }

    /// Count of sessions currently occupying a concurrency slot (Loading..
    /// Cancelling). Used by the concurrency-cap invariant assertion.
    pub fn slot_occupancy(&self) -> usize {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|h| h.state.occupies_slot())
            .count()
    }

    /// Cancel + drain every live session (orderly shutdown). After this, no
    /// session remains live and every started process has a matching stop row.
    pub async fn drain_all(&self) -> SwarmResult<()> {
        // Close admission under the same synchronous fence every spawn holds
        // until its PendingSpawn is visible. Once this returns, no invisible
        // pre-registration spawn can materialize behind the drain.
        self.inner
            .spawn_admission_closed
            .store(true, Ordering::SeqCst);
        self.inner.checkpoints.stopping.cancel();
        while self.inner.spawn_pre_registration.load(Ordering::SeqCst) != 0 {
            tokio::task::yield_now().await;
        }

        let pending_tokens: Vec<CancellationToken> = self
            .inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned")
            .values()
            .map(|pending| pending.cancel.clone())
            .collect();
        for cancel in pending_tokens {
            cancel.cancel();
        }
        self.inner.factory.begin_shutdown();
        let mut errors = Vec::new();
        if let Err(error) = self.cancel_live_snapshot("drain_all").await {
            // The late-materialization pass below is also the bounded retry for
            // a transient first-pass cleanup failure. Do not report a recovered
            // failure as the final shutdown outcome.
            #[cfg(feature = "test-utils")]
            report_first_drain_pass_fault(&error);
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %error,
                "initial orderly-drain cleanup pass left retryable sessions"
            );
        }

        // A pending factory may finish its cancellation compensation and move
        // through the live registry after the first snapshot. Wait for every
        // published pending owner to retire, then drain the now-closed live set
        // one final time. The existing teardown budget bounds this wait.
        if tokio::time::timeout(self.inner.config.teardown_timeout, async {
            while !self
                .inner
                .pending_spawns
                .lock()
                .expect("pending spawns poisoned")
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_err()
        {
            errors.push(format!(
                "drain_all exceeded {:?} waiting for pending spawn compensation",
                self.inner.config.teardown_timeout
            ));
        }
        if let Err(error) = self.inner.factory.drain_pending_creates().await {
            errors.push(format!("pending factory create drain failed: {error}"));
        }
        if let Err(error) = self
            .cancel_live_snapshot("drain_all late materialization")
            .await
        {
            errors.push(error.to_string());
        }
        if let Err(error) = self.retry_pending_orphan_cleanups().await {
            errors.push(error.to_string());
        }
        if let Err(error) = self.emit_active_managed_generation_terminals("drain_all") {
            errors.push(error.to_string());
        }
        // Not an error of the shutdown: the lanes and their ends are stored without them.
        let left_out = self.inner.checkpoints.left_out.swap(0, Ordering::SeqCst);
        if left_out != 0 {
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                left_out,
                "the shutdown left out recovery checkpoints; the earlier checkpoints of these runs stay valid"
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(SwarmError::LedgerFailed(format!(
                "orderly coordinator drain left failures after attempting every cleanup class: {}",
                errors.join(" | ")
            )))
        }
    }

    // ---- internals ----

    /// Atomic check-and-insert (D2). Holds the registry lock across the
    /// duplicate check AND the insert so two concurrent same-instance spawns
    /// cannot both insert. On success the handle is registered and the spawned/
    /// ready events are emitted. On a duplicate (a live instance already
    /// present) the `live` session and `permit` are returned to the caller
    /// UNCONSUMED so the caller can roll them back without an orphan START.
    ///
    /// No `.await` is taken while the registry lock is held, preserving the
    /// no-lock-across-await property.
    #[allow(clippy::result_large_err)]
    fn try_insert_ready(
        &self,
        request: &SpawnRequest,
        live: LiveSession,
        permit: RunSlot,
        committed_memory_bytes: u64,
    ) -> Result<(), (LiveSession, RunSlot)> {
        let now = Utc::now();
        // rank-7: a per-spawn time_box overrides the configured lease_ttl, so a
        // time-boxed (e.g. calendar-scheduled) session expires after its box and
        // the existing reaper reclaims it -- no new teardown path.
        let lease_lifetime = request.time_box.unwrap_or(self.inner.config.lease_ttl);
        let expires_at = now
            + chrono::Duration::from_std(lease_lifetime)
                .unwrap_or_else(|_| chrono::Duration::seconds(300));
        let instance_id = request.instance_id;
        let process_uuid = live.process_record_id.as_uuid();

        {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            if let Some(existing) = registry.get(&instance_id) {
                if !existing.state.is_terminal() {
                    // Lost the race — hand the session + permit back untouched.
                    return Err((live, permit));
                }
            }
            let handle = SessionHandle {
                validator_producer: None,
                original_operator_chat_launch: None,
                instance_id,
                spawn_generation: self.inner.checkout_lease_generation.fetch_add(1, Ordering::SeqCst) + 1,
                routing_attempt: request.routing_attempt.clone(),
                process_engine_kind: live.ledger_engine_kind_override.unwrap_or_else(|| process_engine_kind_for_request(request)),
                paid_cloud: request.provider == Some(ProviderKind::ByokCloud),
                llm_client: live.llm_client,
                ready_hook: live.ready_hook,
                _checkout_lease: None,
                cleanup: None,
                dexterity_model_lane_persisted: request.dexterity_launch.is_none(),
                dexterity_lane_save: watch::channel(DexterityLaneSave::Unconfirmed).0,
                dexterity_launch_grant: Arc::default(),
                launch_operation: None,
                dexterity_run_id: request.dexterity_launch.as_ref().map(|l|l.run_id.clone()),
                dexterity_lane_id: request.dexterity_launch.as_ref().map(|l|l.lane_id.clone()),
                dexterity_consent_receipt_id: request.dexterity_launch.as_ref().and_then(|l|l.consent_receipt_ref.clone()),
                state: ModelSessionState::Ready,
                lease: ClaimLease {
                    instance_id,
                    owner: request.owner_role.clone(),
                    expires_at,
                },
                cancel: live.cancel,
                model_id: live.model_id,
                process_record_id: live.process_record_id,
                os_pid: live.os_pid,
                ledger_os_pid: live.ledger_os_pid,
                ledger_engine_kind_override: live.ledger_engine_kind_override,
                ledger_start_override: live.ledger_start_override,
                ledger_lifecycle: live.ledger_lifecycle,
                parent_session_id: request.parent_session_id.clone(),
                runtime: live.runtime,
                teardown: Some(live.teardown),
                permit: Some(permit),
                started_at: now,
                profile_deadline: None,
                swarm_id: request.swarm_id.clone(),
                worktree_id: request.worktree_id.clone(),
                committed_memory_bytes,
            };
            registry.insert(instance_id, handle);
        }

        self.inner.sink.emit(SwarmEvent::SessionSpawned {
            instance_id,
            parent_session_id: request.parent_session_id.clone(),
            process_uuid,
            swarm_id: request.swarm_id.clone(),
            worktree_id: request.worktree_id.clone(),
        });
        self.inner
            .sink
            .emit(SwarmEvent::SessionReady { instance_id });
        Ok(())
    }

    /// Tear down a session that never made it into the registry (D2 duplicate
    /// loser). Cancels the token, runs the engine teardown so the loaded model
    /// is freed, and writes the matching ledger STOP so the START the factory
    /// recorded for this losing session has no orphan.
    async fn teardown_orphan_with_capacity(
        &self,
        request: &SpawnRequest,
        live: LiveSession,
        checkout_lease: Option<CheckoutLeaseGuard>,
        permit: RunSlot,
        mut memory: CommittedMemoryReservation,
        cleanup_reason: &str,
    ) -> SwarmResult<()> {
        let cleanup_id = uuid::Uuid::now_v7();
        self.inner.orphan_cleanups.lock().expect("orphan cleanups poisoned").insert(cleanup_id,
            PendingOrphanCleanup {
                instance_id: request.instance_id, live, permit: Some(permit), checkout_lease, committed_memory_bytes: memory.bytes,
                reason: cleanup_reason.to_string(), start: None, stop: None, lifecycle_attempted: false, last_stop_outcome: None,
                teardown_succeeded: false, stop_succeeded: false, owner_generation: 0,
                in_progress: false, failed_retries: 0, eviction_event_id: cleanup_id,
            });
        memory.disarm();
        // A reaper pass may have finished the entry since the insert above.
        retry_orphan_if_pending(&self.inner, cleanup_id).await
    }

    pub async fn retry_pending_orphan_cleanups(&self) -> SwarmResult<()> {
        retry_pending_orphan_cleanups(&self.inner).await
    }

    #[cfg(test)]
    pub(crate) async fn retry_orphan_if_pending_for_test(&self, cleanup_id: Uuid) -> SwarmResult<()> {
        retry_orphan_if_pending(&self.inner, cleanup_id).await
    }

    /// Terminal teardown shared by complete/cancel/reap: cancel token, run the
    /// engine teardown (free the model — D1), write the ledger stop, evict,
    /// prune accounting maps (C5), emit terminal + evicted events.
    ///
    /// `SessionCancelled` for the Cancelled terminal is emitted here, AFTER the
    /// handle was actually removed, so an already-reaped instance produces NO
    /// spurious cancel event (C6).
    async fn terminate(
        &self,
        instance_id: ModelInstanceId,
        terminal: ModelSessionState,
        reason: &str,
        exit_code: i32,
    ) -> SwarmResult<()> {
        self.terminate_with_contention(
            instance_id,
            terminal,
            reason,
            exit_code,
            None,
            CleanupContentionPolicy::WaitForOwner,
            None,
        )
        .await
        .map(|_| ())
    }

    /// Build a process-ledger STOP row for a terminating session. Shared by
    /// `terminate`, `teardown_orphan`, and the reaper so START/STOP rows are
    /// symmetric in one place (C7).
    #[allow(clippy::too_many_arguments)]
    fn capture_session_stop(
        &self, instance_id: ModelInstanceId, spawn_generation: u64,
        exit_code: i32, reason: &str,
    ) -> SwarmResult<()> {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry.get_mut(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation)
            .ok_or(SwarmError::UnknownInstance(instance_id))?;
        let cleanup = handle.cleanup.as_mut().ok_or_else(||
            SwarmError::LedgerFailed("cleanup owner is unavailable".into()))?;
        let process_exit = cleanup.process_exit.clone();
        let (exit_code, reason) = process_exit
            .as_ref()
            .map_or((exit_code, reason), |(code, reason)| {
                (*code, reason.as_str())
            });
        if cleanup.authoritative_start.is_none() {
            let start = handle.ledger_lifecycle.as_ref().map(|l| l.start().clone())
                .or_else(|| self.inner.ledger.recorded_start(handle.process_record_id.as_uuid()))
                .ok_or_else(|| SwarmError::LedgerFailed("session cleanup requires authoritative START".into()))?;
            if start.process_uuid != handle.process_record_id.as_uuid()
                || start.os_pid != handle.ledger_os_pid
                || start.engine_kind != handle.process_engine_kind
            { return Err(SwarmError::LedgerFailed("session START identity mismatch".into())); }
            if let Some(supplied) = handle.ledger_start_override.as_ref() {
                if serde_json::to_value(supplied).map_err(|e| SwarmError::LedgerFailed(e.to_string()))?
                    != serde_json::to_value(&start).map_err(|e| SwarmError::LedgerFailed(e.to_string()))?
                { return Err(SwarmError::LedgerFailed("session supplied START identity mismatch".into())); }
            }
            if handle.ledger_lifecycle.is_none() {
                cleanup.retained_stop = Some(
                    ProcessStop::from_start(&start, Some(exit_code))
                        .with_stop_reason(reason)
                        .with_added_metadata(&cleanup.stop_metadata),
                );
            }
            cleanup.authoritative_start = Some(start);
        }
        if cleanup.retained_stop.is_none() && cleanup.lifecycle_attempted {
            cleanup.retained_stop = handle.ledger_lifecycle.as_ref().and_then(|l| l.queued_stop());
        }
        if let Some(stop) = cleanup.retained_stop.as_ref() {
            let start = cleanup.authoritative_start.as_ref().expect("original START retained");
            let mut expected = ProcessStop::from_start(start, Some(exit_code))
                .with_stop_reason(reason)
                .with_added_metadata(&cleanup.stop_metadata);
            expected.stopped_at = stop.stopped_at;
            if serde_json::to_value(stop).map_err(|e| SwarmError::LedgerFailed(e.to_string()))?
                != serde_json::to_value(&expected).map_err(|e| SwarmError::LedgerFailed(e.to_string()))?
            { return Err(SwarmError::LedgerFailed("session retained STOP identity mismatch".into())); }
        }
        Ok(())
    }

    async fn persist_session_stop(
        &self, instance_id: ModelInstanceId, spawn_generation: u64,
        lifecycle: Option<Arc<ActiveProcessLifecycle>>, stop: Option<ProcessStop>,
        exit_code: i32, reason: &str,
    ) -> SwarmResult<()> {
        let (first, process_exit, stop_metadata) = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let cleanup = registry.get_mut(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .and_then(|handle| handle.cleanup.as_mut())
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            let first = lifecycle.is_some() && !cleanup.lifecycle_attempted;
            if first { cleanup.lifecycle_attempted = true; }
            (first, cleanup.process_exit.clone(), cleanup.stop_metadata.clone())
        };
        let (exit_code, reason) = process_exit
            .as_ref()
            .map_or((exit_code, reason), |(code, reason)| {
                (*code, reason.as_str())
            });
        if first {
            let lifecycle = lifecycle.as_ref().expect("lifecycle present");
            let result = lifecycle.stop_with_metadata_and_durable_ack(
                Some(exit_code), reason, &stop_metadata, self.inner.config.teardown_timeout,
            ).await;
            {
                let mut registry = self.inner.registry.lock().expect("registry poisoned");
                let cleanup = registry.get_mut(&instance_id)
                    .filter(|handle| handle.spawn_generation == spawn_generation)
                    .and_then(|handle| handle.cleanup.as_mut())
                    .ok_or(SwarmError::UnknownInstance(instance_id))?;
                cleanup.retained_stop = lifecycle.queued_stop();
            }
            match result {
                Ok(StopRecordOutcome::Recorded) => Ok(()),
                Ok(outcome) => Err(SwarmError::LedgerFailed(format!("session STOP has no observed durable ACK: {outcome:?}"))),
                Err(error) => Err(SwarmError::LedgerFailed(error.to_string())),
            }
        } else {
            let stop = stop.or_else(|| lifecycle.as_ref().and_then(|l| l.queued_stop()))
                .ok_or_else(|| SwarmError::LedgerFailed("session original queued STOP is unavailable".into()))?;
            self.inner.ledger.try_reserve_reclaim_stop()
                .and_then(|reservation| reservation.commit_with_durable_ack(stop))
                .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?
                .wait(self.inner.config.teardown_timeout).await
                .map_err(|error| SwarmError::LedgerFailed(error.to_string()))
        }
    }

    /// Whether the store holds a durable STOP of exactly this process in the session's own scope.
    /// A failed or late read is only logged and counts as no, so the caller keeps its own error.
    async fn process_is_durably_closed(
        &self,
        instance_id: ModelInstanceId,
        process_uuid: Uuid,
    ) -> bool {
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return false;
        };
        let bound = self.inner.config.teardown_timeout;
        let error = match tokio::time::timeout(
            bound,
            store.cleanup_process_is_durably_closed(process_uuid),
        )
        .await
        {
            Ok(Ok(closed)) => return closed,
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("the read exceeded {bound:?}"),
        };
        tracing::warn!(
            target: "handshake_core::swarm_orchestration",
            %instance_id,
            %process_uuid,
            %error,
            "could not read whether the process of a pending cleanup is already closed"
        );
        false
    }

    fn emit_spawn_rejected(&self, instance_id: ModelInstanceId, reason: &str) -> SwarmResult<()> {
        self.emit_event(SwarmEvent::SpawnRejected {
            instance_id,
            reason: reason.to_string(),
        })
    }

    /// Records that a limit refused a generation of an admitted session, and returns the refusal. It is stored
    /// under the rejection event with a reason that starts with `generation:`.
    pub(crate) fn generation_refused(&self, instance_id: ModelInstanceId, dimension: &str) -> SwarmError {
        match self.emit_spawn_rejected(instance_id, &format!("generation:budget:{dimension}")) {
            Ok(()) => SwarmError::BudgetExhausted {
                dimension: dimension.to_string(),
            },
            Err(sink) => sink,
        }
    }

    fn emit_event(&self, event: SwarmEvent) -> SwarmResult<()> {
        self.inner
            .sink
            .emit(event)
            .map_err(SwarmError::EventSinkFailed)
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn trace_terminate(&self, instance_id: ModelInstanceId, step: impl FnOnce() -> String) {
        if !self.inner.terminate_trace_enabled.load(Ordering::Relaxed) {
            return;
        }
        self.inner
            .terminate_trace
            .lock()
            .expect("terminate trace poisoned")
            .push(TerminateTraceEvent {
                instance_id,
                step: step(),
            });
    }

    #[cfg(not(any(test, feature = "test-utils")))]
    #[inline(always)]
    fn trace_terminate(&self, _instance_id: ModelInstanceId, _step: impl FnOnce() -> String) {}

    /// Diagnostic accessor for the terminate() decision trace, in global
    /// interleaving order across all instances. Test-only.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn terminate_trace_events(&self) -> Vec<TerminateTraceEvent> {
        self.inner
            .terminate_trace
            .lock()
            .expect("terminate trace poisoned")
            .clone()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_terminate_trace_enabled_for_test(&self, enabled: bool) {
        if enabled {
            self.inner
                .terminate_trace
                .lock()
                .expect("terminate trace poisoned")
                .clear();
        }
        self.inner
            .terminate_trace_enabled
            .store(enabled, Ordering::SeqCst);
    }

    /// Applies the limits that the person stored in the settings of the workspace of `scope` before each launch.
    pub(crate) fn with_person_limits(self, storage: SurrealStorage, scope: ResourceScope) -> Self {
        if let Some(workspace_id) = scope.workspace.as_ref() {
            let source = PersonLimitsSource {
                settings: SurrealWorkspaceSettingsStore::new(storage),
                workspace_id: workspace_id.as_str().to_owned(),
                scope,
            };
            // A new coordinator has no source yet.
            let _ = self.inner.person_limits_source.set(source);
        }
        self
    }

    /// Reads the stored limits, puts them in force and returns the budget in force. Each launch calls this.
    /// Settings that cannot be read refuse the launch: a limit that the person set is never dropped silently.
    /// Without stored settings nothing changes.
    pub async fn effective_budget(&self) -> SwarmResult<RunBudget> {
        let inner = &self.inner;
        let Some(source) = inner.person_limits_source.get() else {
            return Ok(inner.budget());
        };
        let stored = source
            .settings
            .get(&source.scope, &source.workspace_id)
            .await
            .map_err(|error| {
                SwarmError::LedgerFailed(format!("cannot read the set resource limits: {error}"))
            })?;
        if let Some(stored) = stored {
            let limits = PersonRunLimits::from_settings_state(&stored.settings_state).map_err(|key| {
                SwarmError::LedgerFailed(format!(
                    "the set resource limit '{key}' is not a whole number of at least zero"
                ))
            })?;
            let previous = std::mem::replace(
                &mut *inner.person_limits.lock().expect("person limits poisoned"),
                limits,
            );
            let budget = limits.applied_to(inner.config.budget);
            *inner.budget.lock().expect("budget poisoned") = budget;
            // Only a changed setting moves the live cap, so a cap set through `set_max_concurrent` stays until then.
            if previous.max_concurrent != limits.max_concurrent {
                self.set_max_concurrent(budget.max_concurrent);
            }
        }
        Ok(inner.budget())
    }

    pub fn with_process_reclaimer(self, reclaimer: Arc<ScopedReclaim>) -> Self {
        *self
            .inner
            .process_reclaimer
            .lock()
            .expect("process reclaimer lock poisoned") = Some(reclaimer);
        self
    }

    async fn spawn_session_with_generation(
        &self,
        request: SpawnRequest,
    ) -> SwarmResult<(ModelInstanceId, u64)> {
        self.spawn_session_with_run(request, None, None, None, None).await
    }

    pub(crate) async fn spawn_session_for_existing_run(
        &self, request: SpawnRequest, run: ModelLaneRunRecord,
    ) -> SwarmResult<ModelInstanceId> {
        self.spawn_session_with_run(request, Some(run), None, None, None).await.map(|(instance, _)| instance)
    }

    /// `restart_grant` is the grant of the first launch of a lane that this launch restarts.
    /// `batch_checkout` is the checkout of the approved cloud batch that this launch belongs to.
    async fn spawn_session_with_run(
        &self, mut request: SpawnRequest, mut existing_run: Option<ModelLaneRunRecord>,
        original: Option<Arc<super::operator_chat::CapturedOperatorChatLaunch>>,
        restart_grant: Option<String>,
        batch_checkout: Option<&CloudBatchCheckout>,
    ) -> SwarmResult<(ModelInstanceId, u64)> {
        let inner = Arc::clone(&self.inner);
        let instance_id = request.instance_id;
        let is_profile_launch = request.dexterity_launch.as_ref().is_some_and(|contract| contract.engine_profile.is_some());
        let (profile_deadline, profile_wall_deadline) = if is_profile_launch {
            let lifetime = request.time_box.unwrap_or(inner.config.lease_ttl);
            let duration = chrono::Duration::from_std(lifetime).map_err(|_| SwarmError::LedgerFailed("ordinary profile lifetime is invalid".into()))?;
            let deadline = tokio::time::Instant::now().checked_add(lifetime)
                .ok_or_else(|| SwarmError::LedgerFailed("ordinary profile deadline overflow".into()))?;
            let wall = Utc::now().checked_add_signed(duration)
                .ok_or_else(|| SwarmError::LedgerFailed("ordinary profile wall deadline overflow".into()))?;
            if lifetime.is_zero() { return Err(SwarmError::LedgerFailed("ordinary profile lifetime is exhausted".into())); }
            (Some(deadline), Some(wall))
        } else { (None, None) };
        if inner.spawn_admission_closed.load(Ordering::SeqCst) {
            return Err(SwarmError::LedgerFailed(
                "spawn rejected: coordinator is draining".to_string(),
            ));
        }
        inner.spawn_pre_registration.fetch_add(1, Ordering::SeqCst);
        let pre_registration = SpawnPreRegistrationGuard {
            inner: Arc::clone(&inner),
        };
        // Close the read->increment race: if drain closed admission after the
        // first read, this spawn must retire its counter and never publish.
        if inner.spawn_admission_closed.load(Ordering::SeqCst) {
            return Err(SwarmError::LedgerFailed(
                "spawn rejected: coordinator is draining".to_string(),
            ));
        }

        // (0a) Duplicate pre-check (best-effort, fast path). The authoritative
        // dedup is the atomic check-and-insert under the registry lock after a
        // successful create (D2); this early check just avoids paying the
        // factory cost in the common, uncontended case.
        {
            let registry = inner.registry.lock().expect("registry poisoned");
            if let Some(existing) = registry.get(&instance_id) {
                if !existing.state.is_terminal() {
                    return Err(SwarmError::DuplicateInstance(instance_id));
                }
            }
        }

        // (0b) Breaker ADMISSION gate (D3). BEFORE any expensive work (permit +
        // factory load) we ask the breaker whether this instance's most recent
        // failure signature is currently suppressed. If so, return BreakerOpen
        // immediately — an Open breaker must not pay the full load every time.
        if let Some(fp) = inner.last_failure_signature_for(instance_id) {
            let admit = {
                let mut breaker = inner.breaker.lock().expect("breaker poisoned");
                breaker.admit(&fp, std::time::Instant::now())
            };
            if let AdmitDecision::Suppress {
                cooldown_remaining_ms,
            } = admit
            {
                self.emit_spawn_rejected(instance_id, "breaker_open")?;
                return Err(SwarmError::BreakerOpen {
                    signature: fp.to_string(),
                    cooldown_remaining_ms,
                    detail: String::new(),
                });
            }
        }

        // (1) Budget: token/cost ceilings exhausted? These are global run
        // ceilings. Committed memory is provider-aware and checked below so
        // cloud lanes can still escape saturated local host memory.
        Box::pin(self.effective_budget()).await?;
        if let Some(dimension) = inner
            .exhausted_global_budget_dimension()
            .or_else(|| inner.unmeasured_cost_dimension(&request))
        {
            self.emit_spawn_rejected(instance_id, &format!("budget:{dimension}"))?;
            return Err(SwarmError::BudgetExhausted { dimension });
        }
        let committed_memory_bytes = if !reserves_host_committed_memory(&request) {
            0
        } else {
            match request
                .committed_memory_bytes
                .or_else(|| model_weight_bytes(request.model_artifact_path.as_deref()?))
            {
                Some(bytes) => bytes,
                None if inner.budget().max_committed_memory_bytes.is_none() => 0,
                None => {
                    let dimension = "committed_memory_unestimated".to_string();
                    self.emit_spawn_rejected(instance_id, &format!("budget:{dimension}"))?;
                    return Err(SwarmError::BudgetExhausted { dimension });
                }
            }
        };
        let mut committed_memory_reservation =
            match CommittedMemoryReservation::reserve(Arc::clone(&inner), committed_memory_bytes) {
                Ok(reservation) => reservation,
                Err(dimension) => {
                    self.emit_spawn_rejected(instance_id, &format!("budget:{dimension}"))?;
                    return Err(SwarmError::BudgetExhausted { dimension });
                }
            };

        // (2) Lifetime spawn ceiling (monotonic, HBR-SWARM-002 semantics).
        // Reserve a slot atomically; roll back if anything downstream fails so
        // a rejected spawn does not permanently consume budget.
        let mut lifetime_reservation = LifetimeSpawnReservation::reserve(Arc::clone(&inner));
        let reserved = lifetime_reservation.reserved;
        let ceiling = inner.budget().max_lifetime_spawns;
        if reserved > ceiling {
            self.emit_spawn_rejected(instance_id, "lifetime_ceiling")?;
            return Err(SwarmError::LifetimeSpawnCeilingReached {
                spawned: reserved.saturating_sub(1),
                ceiling,
            });
        }

        // (3) Concurrency permit. try_acquire so an over-cap spawn returns a
        // typed error immediately rather than blocking forever.
        //
        // Reconcile FIRST: a pending lowering can only take permits that are
        // free, so permits released since the request must be retired here,
        // before this spawn could be admitted on one of them.
        // Reconcile FIRST: a pending lowering can only take permits that are
        // free, so permits released since the request must be retired here,
        // before this spawn could be admitted on one of them.
        inner.reconcile_concurrency_cap();
        let concurrency_permit = match inner.semaphore.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                let cap = inner.effective_max_concurrent.load(Ordering::SeqCst);
                self.emit_spawn_rejected(instance_id, "concurrency_cap")?;
                return Err(SwarmError::ConcurrencyCapReached {
                    in_flight: cap.saturating_sub(inner.semaphore.available_permits()),
                    cap,
                });
            }
        };

        let (work_unit, cold_start) = match inner
            .hold_work_unit(&request)
            .and_then(|work_unit| Ok((work_unit, inner.hold_cold_start()?)))
        {
            Ok(holds) => holds,
            Err(dimension) => {
                self.emit_spawn_rejected(instance_id, &format!("budget:{dimension}"))?;
                return Err(SwarmError::BudgetExhausted { dimension });
            }
        };
        let permit = RunSlot {
            _permit: concurrency_permit,
            _work_unit: work_unit,
        };

        // (3b) Cold-start admission: bound SIMULTANEOUS boots separately from
        // run-concurrency. A cold-start limit that the person set refused the
        // launch above. Without one an admitted spawn waits here for a boot slot,
        // then releases it the instant boot completes (the permit is scoped to
        // the create() call), so a RUNNING session never holds a boot slot. The
        // boot/networking layer (TAP/CNI) is the scale wall, not the running count.
        // (4) Factory create — the real (or controllable) load. The factory
        // records the process-ledger START (C7): it owns the START so that any
        // factory failure stops its own START before returning, leaving no
        // orphan. The coordinator owns the STOP symmetrically on every terminal
        // path. (See `terminate` / `reap_expired`.)
        match (
            inner.dexterity_launch_required,
            inner.model_lane_store.is_some(),
            request.dexterity_launch.is_some(),
        ) {
            (true, _, false) => {
                drop(permit);
                return Err(SwarmError::LedgerFailed(
                    "ModelLaneStore-backed coordinators require \
                     SpawnRequest::with_dexterity_launch before runtime creation"
                        .into(),
                ));
            }
            (_, false, true) => {
                drop(permit);
                return Err(SwarmError::LedgerFailed(
                    "Dexterity launch contract requires ModelLaneStore before runtime creation"
                        .into(),
                ));
            }
            _ => {}
        }

        // Register cancellation authority before the first await in this
        // spawn. Routing commits its durable launch intent immediately before
        // calling this function; publishing PendingSpawn synchronously here
        // closes the post-intent/pre-preflight window in which cancellation
        // previously had no local token to fence.
        let checkout_generation = inner
            .checkout_lease_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        let create_cancel = CancellationToken::new();
        let revoke_fence = Arc::new(AtomicBool::new(false));
        #[cfg(any(test, feature = "test-utils"))]
        let routing_pause = {
            inner
                .routing_before_pending_registration_pause
                .lock()
                .expect("routing pre-registration pause poisoned")
                .take()
        };
        #[cfg(any(test, feature = "test-utils"))]
        if let Some((arrived, release)) = routing_pause {
            arrived.notify_one();
            release.notified().await;
        }
        {
            // Lock order is routing admission -> pending spawn. Cancellation
            // marks admissions without taking the pending lock, releases it,
            // then scans pending/live. Therefore either it marks this owner
            // before publication (and this spawn fails closed), or publication
            // wins and its exact token is visible to the cancellation scan.
            let routing_key = request
                .routing_attempt
                .clone()
                .map(|identity| (identity, instance_id));
            let routing_admissions = inner
                .routing_spawn_admissions
                .lock()
                .expect("routing spawn admissions poisoned");
            if let Some(key) = routing_key.as_ref() {
                match routing_admissions
                    .get(key)
                    .map(|admission| admission.cancelled)
                {
                    Some(false) => {}
                    Some(true) => {
                        return Err(SwarmError::LedgerFailed(format!(
                            "routing attempt was cancelled before pending spawn registration for {instance_id}"
                        )));
                    }
                    None => {
                        return Err(SwarmError::LedgerFailed(format!(
                            "routing spawn admission disappeared before pending registration for {instance_id}"
                        )));
                    }
                }
            }
            let mut pending = inner
                .pending_spawns
                .lock()
                .expect("pending spawns poisoned");
            let dexterity_lane_id = request
                .dexterity_launch
                .as_ref()
                .map(|launch| launch.lane_id.clone());
            let dexterity_consent_receipt_id = request
                .dexterity_launch
                .as_ref()
                .and_then(|launch| launch.consent_receipt_ref.clone());
            match pending.entry(instance_id) {
                Entry::Occupied(_) => {
                    drop(permit);
                    return Err(SwarmError::DuplicateInstance(instance_id));
                }
                Entry::Vacant(entry) => {
                    entry.insert(PendingSpawn {
                        cancel: create_cancel.clone(),
                        spawn_generation: checkout_generation,
                        routing_attempt: request.routing_attempt.clone(),
                        dexterity_lane_id,
                        dexterity_consent_receipt_id,
                        checkout_lease: None,
                        revoke_fence: revoke_fence.clone(),
                    });
                }
            }
            // The admission stays until its guard is dropped: a failed launch notes on it whether the
            // stage is settled.
        }
        let _pending_registration = PendingSpawnRegistration {
            inner: Arc::clone(&inner),
            instance_id,
        };
        drop(pre_registration);

        if request.dexterity_launch.is_some() {
            if request.provider == Some(crate::model_runtime::ProviderKind::ByokCloud) {
                let Some(store) = inner.model_lane_store.as_ref() else {
                    drop(permit);
                    return Err(SwarmError::LedgerFailed(
                        "Dexterity cloud launch consent preflight requires ModelLaneStore".into(),
                    ));
                };
                if let Err(err) = store.preflight_cloud_spawn_request(&request).await {
                    drop(permit);
                    self.note_routing_launch_error(
                        request.routing_attempt.as_ref(),
                        instance_id,
                        &err,
                    );
                    return Err(SwarmError::LedgerFailed(format!(
                        "Dexterity cloud consent preflight failed: {err}"
                    )));
                }
            }
            // A retry, a recovery and a later wave send the prompt again, so each start reads the consent again. A
            // withdrawal after this read cancels the pending spawn that is registered above.
            if request.provider == Some(crate::model_runtime::ProviderKind::OfficialCli) {
                let consent = request
                    .dexterity_launch
                    .as_ref()
                    .and_then(|launch| launch.consent_receipt_ref.as_deref());
                if let (Some(store), Some(consent)) = (inner.model_lane_store.as_ref(), consent) {
                    if let Err(err) = store.preflight_cli_consent(consent).await {
                        drop(permit);
                        self.note_routing_launch_error(
                            request.routing_attempt.as_ref(),
                            instance_id,
                            &err,
                        );
                        return Err(SwarmError::LedgerFailed(format!(
                            "Dexterity cloud consent preflight failed: {err}"
                        )));
                    }
                }
            }
            if let Err(err) =
                DexterityLaunchAdapterRegistry::standard().preflight_spawn_request(&request)
            {
                drop(permit);
                return Err(SwarmError::LedgerFailed(format!(
                    "Dexterity launch preflight failed: {err}"
                )));
            }
        }
        let mut profile_admission: Option<OperatorChatProfileAdmissionOwnerV1> = None;
        let outcome = async {
        if is_profile_launch {
            if existing_run.is_some() { return Err(SwarmError::LedgerFailed("ordinary profile cannot substitute an existing run".into())); }
            let original = original.as_ref().filter(|original| original.matches_request(&request))
                .ok_or_else(|| SwarmError::LedgerFailed("ordinary profile requires its same original".into()))?.clone();
            let selection = original.original_selection().clone();
            let scope = original.scope().clone();
            let store = inner.model_lane_store.as_ref().ok_or_else(|| SwarmError::LedgerFailed("ordinary profile requires canonical storage".into()))?;
            let owner: Arc<dyn std::any::Any + Send + Sync> = original.clone();
            let admission_operation_id = uuid::Uuid::now_v7();
            let (prepared, stop) = {
                let prepare = crate::storage::surreal::with_profile_admission_window(
                    profile_deadline.expect("profile deadline assigned").into_std(), create_cancel.clone(),
                    store.prepare_operator_chat_profile(&request, &selection, &scope,
                        profile_wall_deadline.expect("profile deadline assigned"), admission_operation_id, owner));
                tokio::pin!(prepare);
                tokio::select! {
                    biased;
                    _ = create_cancel.cancelled() => (prepare.await, Some("cancelled")),
                    _ = tokio::time::sleep_until(profile_deadline.expect("profile deadline assigned")) => {
                        create_cancel.cancel(); (prepare.await, Some("expired"))
                    },
                    result = &mut prepare => (result, None),
                }
            };
            let prepared = prepared.map_err(|error| SwarmError::LedgerFailed(format!("ordinary profile prelaunch audit failed: {error}")))?;
            profile_admission = Some(OperatorChatProfileAdmissionOwnerV1 {
                prepared, original_request: request.clone(), selection, scope, original,
                deadline: profile_deadline.expect("profile deadline assigned").into_std(),
                cancellation: create_cancel.clone(), operation_id: admission_operation_id,
            });
            if let Some(status) = stop {
                profile_admission.as_mut().expect("profile owner installed").transition(store, status, None).await?;
                return Err(SwarmError::LedgerFailed("ordinary profile stopped before consumption".into()));
            }
            {
                let owner = profile_admission.as_mut().expect("profile owner installed");
                let consume = owner.transition(store, "consumed", None);
                tokio::pin!(consume);
                tokio::select! {
                    biased;
                    _ = create_cancel.cancelled() => { consume.await?; },
                    _ = tokio::time::sleep_until(profile_deadline.expect("profile deadline assigned")) => {
                        create_cancel.cancel(); consume.await?;
                    },
                    result = &mut consume => { result?; },
                }
            }
            if create_cancel.is_cancelled() || tokio::time::Instant::now() >= profile_deadline.expect("profile deadline assigned") {
                return Err(SwarmError::LedgerFailed("ordinary profile stopped before factory".into()));
            }
            existing_run = Some(profile_admission.as_ref().expect("profile owner installed").prepared.run().clone());
        }
        // Exclusive checkout ownership is acquired after every pure/durable
        // preflight but before factory.create crosses a runtime side-effect
        // boundary. The guard is first owned by pending-spawn state, then moves
        // into the live SessionHandle and survives until teardown + STOP.
        let checkout_lease = match batch_checkout {
            Some(batch) => batch.share_for(&request, checkout_generation)?,
            None => CheckoutLeaseGuard::acquire(&request, checkout_generation)?,
        };
        request.checkout_lease = checkout_lease
            .as_ref()
            .map(|guard| guard.lease_ref().clone());
        {
            let mut pending = inner
                .pending_spawns
                .lock()
                .expect("pending spawns poisoned");
            let spawn = pending
                .get_mut(&instance_id)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            spawn.checkout_lease = checkout_lease;
        }
        let (create_result, cancelled_during_create, create_abandoned) = {
            let _cold_start = cold_start;
            let boot = inner.cold_start_semaphore.clone().acquire_owned();
            tokio::pin!(boot);
            let _boot_permit = if let Some(deadline) = profile_deadline {
                tokio::select! {
                    biased;
                    _ = create_cancel.cancelled() => return Err(SwarmError::LedgerFailed("ordinary profile cancelled before factory admission".into())),
                    _ = tokio::time::sleep_until(deadline) => {
                        create_cancel.cancel(); return Err(SwarmError::LedgerFailed("ordinary profile expired before factory admission".into()));
                    },
                    permit = &mut boot => permit.expect("cold-start semaphore is never closed"),
                }
            } else { boot.await.expect("cold-start semaphore is never closed") };
            let create_entered = AtomicBool::new(false);
            let create = async {
                create_entered.store(true, Ordering::Release);
                inner.factory.create(&request).await
            };
            tokio::pin!(create);
            let cancelled_or_expired = async {
                if let Some(deadline) = profile_deadline {
                    tokio::select! { biased;
                        _ = create_cancel.cancelled() => {},
                        _ = tokio::time::sleep_until(deadline) => create_cancel.cancel(),
                    }
                } else { create_cancel.cancelled().await; }
            };
            tokio::pin!(cancelled_or_expired);
            tokio::select! {
                biased;
                _ = &mut cancelled_or_expired => {
                    if is_profile_launch && !create_entered.load(Ordering::Acquire) {
                        return Err(SwarmError::LedgerFailed("ordinary profile stopped before factory creation".into()));
                    }
                    // `create` may already have crossed an external side-effect
                    // boundary. Do not drop it IMMEDIATELY: give it a bounded
                    // grace period to resolve so any resulting live session can
                    // be compensated before we acknowledge cancellation.
                    //
                    // The grace is BOUNDED (teardown_timeout, the same budget
                    // that bounds every other unwind) because an unbounded
                    // `create.await` here means a factory that never returns
                    // hangs the cancellation itself - and cancel_routing_execution
                    // awaits cancel_session per live instance, so ONE stuck
                    // create wedges the operator's cancel forever. That is worse
                    // than a possible orphan: an orphan is recoverable through
                    // the process-ledger reclaim path, a hung cancel is not
                    // recoverable by the operator at all.
                    match tokio::time::timeout(inner.config.teardown_timeout, &mut create).await {
                        Ok(result) => (result, true, false),
                        Err(_) => (
                            Err(SwarmError::FactoryFailed(format!(
                                "factory create did not resolve within teardown_timeout after cancellation for {instance_id}; create abandoned, any external side effect is left to process-ledger reclaim"
                            ))),
                            true,
                            true,
                        ),
                    }
                },
                result = &mut create => (result, false, false),
            }
        };
        if create_abandoned {
            inner
                .factory
                .cancel_pending_create(&request)
                .await
                .map_err(|cleanup_error| {
                    SwarmError::FactoryFailed(format!(
                        "spawn cancelled while factory create was pending for {instance_id}; pending-create compensation failed: {cleanup_error}"
                    ))
                })?;
        }
        let create_result = match (cancelled_during_create
            || profile_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline), create_result) {
            (false, result) => result,
            (true, Err(_)) => {
                if !create_abandoned {
                    inner
                        .factory
                        .cancel_pending_create(&request)
                        .await
                        .map_err(|cleanup_error| {
                            SwarmError::FactoryFailed(format!(
                                "spawn cancelled while factory create was pending for {instance_id}; pending-create compensation failed: {cleanup_error}"
                            ))
                        })?;
                }
                if revoke_fence.load(Ordering::SeqCst) {
                    return Err(SwarmError::LedgerFailed(format!(
                        "CX-MM-007 cloud consent revoked mid-flight; durable lane insert fenced closed for {instance_id}"
                    )));
                }
                return Err(SwarmError::FactoryFailed(format!(
                    "spawn cancelled while factory create was pending for {instance_id}"
                )));
            }
            (true, Ok(live)) => {
                let checkout_lease = match self.take_pending_checkout_lease(instance_id) {
                    Ok(checkout_lease) => checkout_lease,
                    Err(transfer_error) => {
                        return self
                            .rollback_unregistered_after_factory_create(
                                &request,
                                live,
                                None,
                                permit,
                                committed_memory_reservation,
                                "spawn_cancelled_checkout_lease_transfer_failed",
                                transfer_error,
                            )
                            .await
                            .map(|instance_id| (instance_id, checkout_generation));
                    }
                };
                // If the cancellation was caused by a mid-flight cloud consent
                // revocation, the durable lane insert this spawn was about to
                // perform would fail closed under CX-MM-007 (the consent receipt
                // is durably fenced/revoked). Surface that consent-revoked error
                // rather than the generic factory-cancellation error, so callers
                // see the true lane-bound-consent-no-longer-valid cause. The
                // compensation itself (factory unload + token cancellation + no
                // lane row) is identical either way.
                let (cleanup_reason, primary_error) = if revoke_fence.load(Ordering::SeqCst) {
                    (
                        "spawn_cancelled_after_factory_create_consent_revoked",
                        SwarmError::LedgerFailed(format!(
                            "CX-MM-007 cloud consent revoked mid-flight; durable lane insert fenced closed for {instance_id}"
                        )),
                    )
                } else {
                    (
                        "spawn_cancelled_after_factory_create",
                        SwarmError::FactoryFailed(format!(
                            "spawn cancelled after factory create compensation for {instance_id}"
                        )),
                    )
                };
                return self
                    .rollback_unregistered_after_factory_create(
                        &request,
                        live,
                        checkout_lease,
                        permit,
                        committed_memory_reservation,
                        cleanup_reason,
                        primary_error,
                    )
                    .await
                    .map(|instance_id| (instance_id, checkout_generation));
            }
        };
        match create_result {
            Ok(live) => {
                let checkout_lease = match self.take_pending_checkout_lease(instance_id) {
                    Ok(checkout_lease) => checkout_lease,
                    Err(transfer_error) => {
                        return self
                            .rollback_unregistered_after_factory_create(
                                &request,
                                live,
                                None,
                                permit,
                                committed_memory_reservation,
                                "checkout_lease_transfer_failed_after_factory_create",
                                transfer_error,
                            )
                            .await
                            .map(|instance_id| (instance_id, checkout_generation));
                    }
                };
                let dexterity_launch_records = if request.dexterity_launch.is_some() {
                    match build_successful_launch_records(&request, &live) {
                        Ok(records) => Some(records),
                        Err(err) => {
                            return self
                                .rollback_unregistered_after_factory_create(
                                    &request,
                                    live,
                                    checkout_lease,
                                    permit,
                                    committed_memory_reservation,
                                    "dexterity_launch_record_preparation_failed",
                                    SwarmError::LedgerFailed(format!(
                                        "Dexterity launch record preparation failed: {err}"
                                    )),
                                )
                                .await
                                .map(|instance_id| (instance_id, checkout_generation));
                        }
                    }
                } else {
                    None
                };
                // (4a) ATOMIC dedup + insert (D2). Hold the registry lock across
                // BOTH the duplicate check and the insert so two concurrent
                // spawns of the same instance_id cannot both record a START and
                // silently drop the first handle. If a live instance already
                // exists, roll back this spawn's permit + committed-memory and
                // lifetime reservations
                // AND fully tear down the just-created session (cancel +
                // teardown + ledger STOP) so the loser leaves no orphan START.
                let inserted = self.try_insert_loading_with_memory_handoff(
                    &request,
                    live,
                    permit,
                    checkout_lease,
                    committed_memory_reservation,
                    checkout_generation,
                    original,
                    profile_wall_deadline, profile_deadline,
                );
                match inserted {
                    Ok(()) => {
                        if let Some(records) = dexterity_launch_records {
                            let Some(store) = inner.model_lane_store.as_ref() else {
                                if let Err(cleanup_err) = self
                                    .terminate(
                                        instance_id,
                                        ModelSessionState::Cancelled,
                                        "dexterity_model_lane_store_missing",
                                        -1,
                                    )
                                    .await
                                {
                                    return Err(SwarmError::LedgerFailed(format!(
                                        "Dexterity ModelLaneStore missing and spawned-session cleanup failed: {cleanup_err}"
                                    )));
                                }
                                return Err(SwarmError::LedgerFailed(
                                    "Dexterity launch contract requires ModelLaneStore".into(),
                                ));
                            };
                            // The outcome is reported before any cleanup can wait for it.
                            let lane_save = LaneSaveGuard {
                                inner: &self.inner,
                                instance_id,
                                spawn_generation: checkout_generation,
                            };
                            let launch_grant =
                                self.launch_grant_of(instance_id, checkout_generation);
                            if let Some(restart_grant) = restart_grant {
                                let _ = launch_grant.set(restart_grant);
                            }
                            self.keep_launch_operation(store, instance_id, checkout_generation);
                            let persisted = self
                                .save_launch_lane(
                                    store,
                                    &launch_grant,
                                    existing_run.as_ref(),
                                    is_profile_launch,
                                    records,
                                )
                                .await;
                            let marked = match &persisted {
                                Ok(_) => self.mark_dexterity_model_lane_persisted(instance_id),
                                Err(_) => Ok(()),
                            };
                            drop(lane_save);
                            let (_, lane) = match persisted {
                                Ok(records) => records,
                                Err(err) => {
                                    // An error of our own store. The caller only gets a general code.
                                    tracing::error!(
                                        target: "handshake_core::swarm_orchestration",
                                        %instance_id,
                                        error = %err,
                                        "the lane of a started session could not be stored"
                                    );
                                    self.note_routing_launch_error(
                                        request.routing_attempt.as_ref(),
                                        instance_id,
                                        &err,
                                    );
                                    if let Err(cleanup_err) = self
                                        .terminate(
                                            instance_id,
                                            ModelSessionState::Cancelled,
                                            "dexterity_model_lane_record_failed",
                                            -1,
                                        )
                                        .await
                                    {
                                        return Err(SwarmError::LedgerFailed(format!(
                                            "Dexterity launch persistence failed ({err}); spawned-session cleanup also failed: {cleanup_err}"
                                        )));
                                    }
                                    return Err(SwarmError::LedgerFailed(format!(
                                        "Dexterity launch record failed: {err}"
                                    )));
                                }
                            };
                            if let Err(err) = marked {
                                if let Err(cleanup_err) = self
                                    .terminate(
                                        instance_id,
                                        ModelSessionState::Cancelled,
                                        "dexterity_model_lane_persist_marker_failed",
                                        -1,
                                    )
                                    .await
                                {
                                    return Err(SwarmError::LedgerFailed(format!(
                                        "Dexterity persistence marker failed ({err}); spawned-session cleanup also failed: {cleanup_err}"
                                    )));
                                }
                                return Err(err);
                            }
                            if let Some(owner) = profile_admission.as_mut() {
                                if let Err(error) = owner.transition(store, "runtime_attached", Some(&lane.event_ledger_event_id)).await {
                                    return match self.terminate(instance_id, ModelSessionState::Cancelled, "profile_admission_attach_failed", -1).await {
                                        Ok(()) => Err(error),
                                        Err(cleanup) => Err(SwarmError::LedgerFailed(format!("{error}; owned cleanup failed: {cleanup}"))),
                                    };
                                }
                            }
                        }
                        if let Err(err) = self.transition(instance_id, ModelSessionState::Ready) {
                            if let Err(cleanup_err) = self
                                .terminate(
                                    instance_id,
                                    ModelSessionState::Cancelled,
                                    "dexterity_ready_transition_failed",
                                    -1,
                                )
                                .await
                            {
                                return Err(SwarmError::LedgerFailed(format!(
                                    "ready transition failed ({err}); spawned-session cleanup also failed: {cleanup_err}"
                                )));
                            }
                            return Err(err);
                        }
                        if let Err(err) = self.commit_ready_hook(instance_id) {
                            if let Err(cleanup_err) = self
                                .terminate(
                                    instance_id,
                                    ModelSessionState::Cancelled,
                                    "ready_hook_commit_failed",
                                    -1,
                                )
                                .await
                            {
                                return Err(SwarmError::LedgerFailed(format!(
                                    "ready hook failed ({err}); spawned-session cleanup also failed: {cleanup_err}"
                                )));
                            }
                            return Err(err);
                        }
                        lifetime_reservation.disarm();
                        // Heal the breaker for this instance's tracked signature
                        // on a real success (C4). A signature that tripped
                        // recovers after a genuine success, not only cooldown.
                        inner.heal_breaker_for_instance(instance_id);
                        let permits_cap = inner.effective_max_concurrent.load(Ordering::SeqCst);
                        let permits_in_use =
                            permits_cap.saturating_sub(inner.semaphore.available_permits());
                        if let Err(event_error) = inner.sink.emit(SwarmEvent::ResourceAllocated {
                            instance_id,
                            permits_in_use,
                            permits_cap,
                        }) {
                            let cleanup = self
                                .cancel_session_generation(
                                    instance_id,
                                    checkout_generation,
                                    "resource allocation event persistence failed",
                                )
                                .await;
                            return match cleanup {
                                Ok(()) => Err(SwarmError::EventSinkFailed(event_error)),
                                Err(cleanup_error) => Err(SwarmError::LedgerFailed(format!(
                                    "resource allocation event persistence failed ({event_error}); exact spawned-session cleanup also failed: {cleanup_error}"
                                ))),
                            };
                        }
                        Box::pin(self.checkpoint_launched_session(instance_id, checkout_generation))
                            .await;
                        Ok((instance_id, checkout_generation))
                    }
                    Err((
                        TryInsertLoadingError::Duplicate {
                            live,
                            permit,
                            checkout_lease,
                        },
                        committed_memory_reservation,
                    )) => self
                        .rollback_duplicate_after_factory_create(
                            &request,
                            live,
                            permit,
                            checkout_lease,
                            committed_memory_reservation,
                        )
                        .await
                        .map(|instance_id| (instance_id, checkout_generation)),
                    Err((
                        TryInsertLoadingError::EventSink {
                            live,
                            permit,
                            checkout_lease,
                            error,
                        },
                        committed_memory_reservation,
                    )) => self
                        .rollback_spawn_event_failure_after_factory_create(
                            &request,
                            live,
                            permit,
                            checkout_lease,
                            committed_memory_reservation,
                            error,
                        )
                        .await
                        .map(|instance_id| (instance_id, checkout_generation)),
                }
            }
            Err(err) => {
                let mut err = match inner.factory.cancel_pending_create(&request).await {
                    Ok(()) => err,
                    Err(cleanup_error) => SwarmError::FactoryFailed(format!(
                        "factory create failed for {instance_id} ({err}); pending-create compensation also failed: {cleanup_error}"
                    )),
                };
                // Release the permit + roll back the lifetime reservation: a
                // failed spawn must not leak a slot. The factory is contracted
                // (C7) to have stopped any START it recorded before failing, so
                // there is no orphan START to clean up here.
                drop(permit);

                // The launch failed whether or not its lane can be recorded, and nothing below needs
                // that record. The database refuses it for the restart of a lane that had started: that
                // lane keeps its previous ending.
                let mut unrecorded = None;
                let restart_grant = restart_grant.map(OnceLock::from);
                if request.dexterity_launch.is_some() {
                    if let Some(store) = inner.model_lane_store.as_ref() {
                        let persisted = match build_failed_launch_records(&request, &err) {
                            Ok(records) => if let Some(run) = existing_run.as_ref() {
                                if is_profile_launch {
                                    crate::storage::surreal::with_model_lane_operation(
                                        crate::storage::surreal::ContextCoordinationPurpose::ProfileAdmissionTransition,
                                        store.record_existing_run_launch(run, records, restart_grant.as_ref()),
                                    ).await
                                } else {
                                    store.record_existing_run_launch(run, records, restart_grant.as_ref()).await
                                }
                            } else {
                                store.record_prepared_launch(records).await
                            },
                            Err(record_err) => Err(record_err),
                        };
                        if let Err(record_err) = persisted {
                            tracing::warn!(
                                target: "handshake_core::swarm_orchestration",
                                %instance_id,
                                error = %err,
                                record_error = %record_err,
                                "the failed launch could not be recorded on its lane"
                            );
                            unrecorded = Some(record_err.to_string());
                        }
                    }
                }

                // Feed the failure-fingerprint breaker. Only genuine failures
                // (not capacity refusals) accrue. Track the signature per
                // instance so the ADMISSION gate (D3) can suppress the next
                // respawn before it pays the load.
                if !err.is_capacity_refusal() {
                    let fp = FailureFingerprint::compute(err.class(), err.detail());
                    inner.record_instance_signature(instance_id, fp.clone());
                    let now = std::time::Instant::now();
                    let (tripped, consecutive) = {
                        let mut breaker = inner.breaker.lock().expect("breaker poisoned");
                        let tripped = breaker.record_failure(&fp, now);
                        let consecutive = breaker.consecutive_failures(&fp);
                        (tripped, consecutive)
                    };
                    if tripped {
                        inner
                            .sink
                            .emit(SwarmEvent::BreakerTripped {
                                signature: fp.to_string(),
                                consecutive_failures: consecutive,
                            })
                            .map_err(SwarmError::EventSinkFailed)?;
                    }
                    inner
                        .sink
                        .emit(SwarmEvent::SessionFailed {
                            instance_id,
                            error: err.to_string(),
                            event_id: None,
                        })
                        .map_err(SwarmError::EventSinkFailed)?;
                    // If this failure pushed the breaker Open, surface the
                    // suppression so the caller stops retrying this signature.
                    let suppressed = {
                        let mut breaker = inner.breaker.lock().expect("breaker poisoned");
                        breaker.admit(&fp, now)
                    };
                    if let AdmitDecision::Suppress {
                        cooldown_remaining_ms,
                    } = suppressed
                    {
                        err = SwarmError::BreakerOpen {
                            signature: fp.to_string(),
                            cooldown_remaining_ms,
                            detail: String::new(),
                        };
                    }
                }
                // Only now, so that the store's text does not change the failure signature.
                if let Some(record_err) = unrecorded {
                    append_error_detail(
                        &mut err,
                        &format!("; its failed lane was not recorded: {record_err}"),
                    );
                }
                Err(err)
            }
        }
        }.await;
        if outcome.is_err() {
            if let Some(owner) = profile_admission.as_mut() {
                if matches!(owner.prepared.status(), "staged" | "consumed") {
                    let status = if profile_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) { "expired" }
                        else if create_cancel.is_cancelled() { "cancelled" }
                        else { "failed" };
                    if let Some(store) = inner.model_lane_store.as_ref() {
                        if let Err(close) = owner.transition(store, status, None).await {
                            return Err(SwarmError::LedgerFailed(format!("ordinary profile failed ({:?}); admission closure unconfirmed: {close}", outcome.err())));
                        }
                    }
                }
            }
        }
        outcome

    }

    /// Starts every lane of one approved SingleRun consent, or none: the lanes that already run when a later one
    /// fails are cancelled.
    pub async fn spawn_cloud_consent_batch(
        &self,
        requests: Vec<SpawnRequest>,
    ) -> SwarmResult<Vec<ModelInstanceId>> {
        let batch = self.reserve_cloud_consent_batch(requests).await?;
        self.spawn_reserved_cloud_consent_batch(batch)
            .await
            .map_err(CloudBatchFailure::into_swarm_error)
    }

    /// Everything that can refuse a SingleRun batch before its consent is stored: the shape of the requests, the
    /// limits of this coordinator, the checkout of every lane and the run that they join. Starts nothing. The
    /// limits are only read, so a launch that comes in between can still use them up.
    pub(crate) async fn reserve_cloud_consent_batch(
        &self,
        requests: Vec<SpawnRequest>,
    ) -> SwarmResult<ReservedCloudBatch> {
        if requests.len() < 2 {
            return Err(SwarmError::LedgerFailed(
                "CX-MM-007 SingleRun cloud batch requires at least two targets".into(),
            ));
        }
        let store = self.inner.model_lane_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "CX-MM-007 SingleRun cloud batch requires ModelLaneStore".into(),
            )
        })?;
        let first_contract = requests[0].dexterity_launch.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "CX-MM-007 SingleRun cloud batch request lacks Dexterity contract".into(),
            )
        })?;
        let consent_receipt_id = first_contract.consent_receipt_ref.as_deref().ok_or_else(|| {
            SwarmError::LedgerFailed("CX-MM-007 SingleRun cloud batch lacks consent receipt".into())
        })?;
        for request in &requests {
            if request.provider != Some(ProviderKind::ByokCloud) {
                return Err(SwarmError::LedgerFailed(
                    "CX-MM-007 SingleRun batch contains a non-cloud request".into(),
                ));
            }
            let contract = request.dexterity_launch.as_ref().ok_or_else(|| {
                SwarmError::LedgerFailed(
                    "CX-MM-007 SingleRun cloud batch request lacks Dexterity contract".into(),
                )
            })?;
            if contract.run_id != first_contract.run_id
                || contract.consent_receipt_ref.as_deref() != Some(consent_receipt_id)
            {
                return Err(SwarmError::LedgerFailed(
                    "CX-MM-007 SingleRun batch requests must share run and receipt authority"
                        .into(),
                ));
            }
            DexterityLaunchAdapterRegistry::standard()
                .preflight_spawn_request(request)
                .map_err(|error| {
                    SwarmError::LedgerFailed(format!(
                        "CX-MM-007 SingleRun batch adapter preflight failed: {error}"
                    ))
                })?;
        }
        Box::pin(self.effective_budget()).await?;
        self.require_room_for_batch(&requests)?;
        let checkout = CloudBatchCheckout::reserve(&requests)?;
        store
            .preflight_cloud_batch_run(&requests)
            .await
            .map_err(|error| {
                SwarmError::LedgerFailed(format!(
                    "CX-MM-007 SingleRun batch cannot join its run: {error}"
                ))
            })?;
        Ok(ReservedCloudBatch { requests, checkout })
    }

    /// Compares the limits of this coordinator with a whole batch, in the order in which a launch checks them.
    fn require_room_for_batch(&self, requests: &[SpawnRequest]) -> SwarmResult<()> {
        let inner = &self.inner;
        let refuse = |reason: &str, error: SwarmError| -> SwarmResult<()> {
            for request in requests {
                self.emit_spawn_rejected(request.instance_id, reason)?;
            }
            Err(error)
        };
        if inner.spawn_admission_closed.load(Ordering::SeqCst) {
            return Err(SwarmError::LedgerFailed(
                "spawn rejected: coordinator is draining".to_string(),
            ));
        }
        if let Some(dimension) = inner.exhausted_global_budget_dimension().or_else(|| {
            requests
                .iter()
                .find_map(|request| inner.unmeasured_cost_dimension(request))
        }) {
            return refuse(
                &format!("budget:{dimension}"),
                SwarmError::BudgetExhausted { dimension },
            );
        }
        let spawned = inner.lifetime_spawns.load(Ordering::SeqCst);
        let ceiling = inner.budget().max_lifetime_spawns;
        if spawned.saturating_add(requests.len() as u64) > ceiling {
            return refuse(
                "lifetime_ceiling",
                SwarmError::LifetimeSpawnCeilingReached { spawned, ceiling },
            );
        }
        let cap = inner.reconcile_concurrency_cap();
        // All lanes of a batch run together, so their new work units must fit at once.
        let new_work_units = {
            let units = inner.work_units.lock().expect("work units poisoned");
            let new = requests
                .iter()
                .map(|request| (request.wp_id.clone(), request.mt_id.clone()))
                .filter(|key| *key != (None, None) && !units.contains_key(key))
                .collect::<std::collections::HashSet<_>>();
            (!new.is_empty()).then(|| units.len() + new.len())
        };
        if inner
            .budget()
            .max_concurrent_work_units
            .zip(new_work_units)
            .is_some_and(|(ceiling, needed)| needed > ceiling)
        {
            let dimension = "work_units".to_string();
            return refuse(
                "budget:work_units",
                SwarmError::BudgetExhausted { dimension },
            );
        }
        let free = inner.semaphore.available_permits();
        if free < requests.len() {
            return refuse(
                "concurrency_cap",
                SwarmError::ConcurrencyCapReached {
                    in_flight: cap.saturating_sub(free),
                    cap,
                },
            );
        }
        Ok(())
    }

    /// Starts a reserved batch whose consent is stored. The reservation ends with this call, so it covers the
    /// cancelling of the started lanes too; each lane keeps its own share of the checkout.
    pub(crate) async fn spawn_reserved_cloud_consent_batch(
        &self,
        batch: ReservedCloudBatch,
    ) -> Result<Vec<ModelInstanceId>, CloudBatchFailure> {
        let ReservedCloudBatch { requests, checkout } = batch;
        let store = self.inner.model_lane_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "CX-MM-007 SingleRun cloud batch requires ModelLaneStore".into(),
            )
        })?;
        for request in &requests {
            store
                .preflight_cloud_spawn_request(request)
                .await
                .map_err(|error| {
                    SwarmError::LedgerFailed(format!(
                        "CX-MM-007 SingleRun batch cloud preflight failed: {error}"
                    ))
                })?;
        }
        let mut launched = Vec::with_capacity(requests.len());
        for request in requests {
            let failed_id = request.instance_id;
            let spawn = self.spawn_session_with_run(request, None, None, None, Some(&checkout));
            let error = match Box::pin(spawn).await {
                Ok((instance_id, _)) => {
                    launched.push(instance_id);
                    continue;
                }
                Err(error) => error,
            };
            // A lane whose own clean-up failed is still registered. It is cancelled again with the others.
            if !matches!(error, SwarmError::DuplicateInstance(_))
                && self
                    .inner
                    .registry
                    .lock()
                    .expect("registry poisoned")
                    .contains_key(&failed_id)
            {
                launched.push(failed_id);
            }
            let mut uncancelled = Vec::new();
            for instance_id in launched {
                match self
                    .cancel_session(instance_id, "SingleRun batch compensation")
                    .await
                {
                    Ok(()) | Err(SwarmError::UnknownInstance(_)) => {}
                    Err(cleanup) => {
                        tracing::error!(
                            target: "handshake_core::swarm_orchestration",
                            instance_id = %instance_id,
                            error = %cleanup,
                            "a started lane of a failed SingleRun batch was not cancelled"
                        );
                        uncancelled.push((instance_id, cleanup));
                    }
                }
            }
            return Err(CloudBatchFailure { error, uncancelled });
        }
        Ok(launched)
    }

    fn cloud_revocation_cleanup_authority(store: &ModelLaneStore) -> SwarmResult<CloudRevocationCleanupAuthority> {
        Self::current_workspace_operation(
            store,
            crate::storage::surreal::resource_authority::ResourceAction::Update,
        )
        .ok_or_else(|| {
            SwarmError::LedgerFailed(
                "CX-MM-007 cleanup requires the original scoped workspace update authority".into(),
            )
        })
    }

    /// The current task's operation, when it is an authorized workspace Create for this coordinator's
    /// own five scope fields. Another login of the same user has another session id and does not match.
    fn capture_workspace_create(&self) -> Option<CapturedWorkspaceCreate> {
        let current = Self::current_workspace_operation(
            self.inner.model_lane_store.as_ref()?,
            crate::storage::surreal::resource_authority::ResourceAction::Create,
        )?;
        Some(CapturedWorkspaceCreate {
            operation: Box::new(capture_operation_without_routing()?),
            grant_id: current.grant_id,
        })
    }

    /// The current task's workspace operation, when it is `action` with `fs.write` in exactly the
    /// scope of `store`.
    fn current_workspace_operation(
        store: &ModelLaneStore,
        action: crate::storage::surreal::resource_authority::ResourceAction,
    ) -> Option<CloudRevocationCleanupAuthority> {
        use crate::storage::surreal::{
            current_model_lane_subject, current_record_user_scope, resource_authority::ResourceKind,
        };

        let scope =
            ExactResourceScopeAttribution::try_from_resource_scope(store.write_scope()?).ok()?;
        let current = current_record_user_scope()?;
        let subject = current_model_lane_subject()?;
        let grant_id = current.grant_id.filter(|grant| !grant.trim().is_empty())?;
        if store.access().exact_read_scope() != Some(&scope) || subject.kind != ResourceKind::Workspace
            || subject.external_id != scope.workspace_id.as_str()
            || current.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || current.session_id != scope.authenticated_session_id.as_uuid().to_string()
            || current.action != action || current.capability_id != "fs.write" || current.resource_id.trim().is_empty()
        {
            return None;
        }
        Some(CloudRevocationCleanupAuthority { scope, resource_id: current.resource_id, grant_id })
    }

    pub async fn revoke_cloud_consent_receipt(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
    ) -> SwarmResult<Vec<ModelLaneRecord>> {
        let store = self.inner.model_lane_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "CX-MM-007 cloud consent revoke requires ModelLaneStore".into(),
            )
        })?;
        let authority = Self::cloud_revocation_cleanup_authority(store)?;
        // Fence under the same receipt advisory authority used by launch
        // persistence before taking an ephemeral runtime snapshot. A launch that
        // commits first is included; a launch that loses the fence re-preflights
        // as revoked. Identical retries rediscover the same canonical lane set.
        let covered_lanes = store
            .fence_cloud_consent_revocation(consent_receipt_id, revoked_by_ref, reason)
            .await
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
        let target_lane_ids = covered_lanes
            .iter()
            .map(|lane| lane.lane_id.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let cancel_reason = format!("CX-MM-007 cloud consent revoked: {reason}");
        let pending = {
            self.inner
                .pending_spawns
                .lock()
                .expect("pending spawns poisoned")
                .values()
                .filter(|pending| {
                    pending.dexterity_consent_receipt_id.as_deref() == Some(consent_receipt_id)
                        || pending
                            .dexterity_lane_id
                            .as_ref()
                            .is_some_and(|lane_id| target_lane_ids.contains(lane_id))
                })
                .map(|pending| (pending.cancel.clone(), pending.revoke_fence.clone()))
                .collect::<Vec<_>>()
        };
        for (cancel, revoke_fence) in pending {
            // Raise the fence before cancelling so the in-flight spawn observes
            // the consent-revoked cause during factory-create compensation and
            // surfaces CX-MM-007. The durable consent fence is already committed
            // above (fence_cloud_consent_revocation), so this flag truthfully
            // reflects that the post-factory durable lane insert would fail
            // closed under CX-MM-007.
            revoke_fence.store(true, Ordering::SeqCst);
            cancel.cancel();
        }
        // One bad lane must not keep the others running, so errors are collected and returned only
        // after every valid cleanup was driven.
        let mut errors = Vec::new();
        let mut identities = Vec::new();
        for lane in &covered_lanes {
            match Self::cloud_revocation_cleanup_identity(lane, consent_receipt_id, &cancel_reason)
            {
                Ok(identity) => identities.extend(identity),
                Err(error) => errors.push(error),
            }
        }
        let mut live = Vec::new();
        let mut superseded = Vec::new();
        // Sessions whose lane has ended, but whose ordinary cleanup failed and is not running.
        let mut unfinished = Vec::new();
        // Lanes that an ordinary cleanup ended or is ending. Its receipt has the same key as a
        // revocation receipt and keeps its own reason, so it proves no cancelled provider call.
        let mut ordinary_lane_ids = std::collections::BTreeSet::new();
        {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let covered = |handle: &SessionHandle| {
                !handle.state.is_terminal()
                    && (handle.dexterity_consent_receipt_id.as_deref() == Some(consent_receipt_id)
                        || handle
                            .dexterity_lane_id
                            .as_ref()
                            .is_some_and(|lane_id| target_lane_ids.contains(lane_id)))
            };
            // Provider calls stop first, also those of a lane that turns out not to match.
            for handle in registry.values().filter(|handle| covered(handle)) {
                handle.cancel.cancel();
                handle.runtime.cancel(handle.cancel.clone());
            }
            for handle in registry.values_mut() {
                if !covered(&*handle) {
                    continue;
                }
                let Some(identity) = identities.iter().find(|identity| {
                    identity.instance_id == handle.instance_id && identity.process_uuid == handle.process_record_id.as_uuid()
                        && handle.dexterity_lane_id.as_deref() == Some(identity.lane_id.as_str())
                        && handle.dexterity_consent_receipt_id.as_deref() == Some(identity.consent_receipt_id.as_str())
                }) else {
                    let lane_covered = handle
                        .dexterity_lane_id
                        .as_ref()
                        .is_some_and(|lane_id| target_lane_ids.contains(lane_id));
                    // Without a covered lane, a pending cleanup means that the lane ended before the fence.
                    let ended = !lane_covered && handle.cleanup.is_some();
                    let loading =
                        !handle.dexterity_model_lane_persisted && handle.cleanup.is_none();
                    // An official CLI or local session of a route names the consent too, but its lane is no cloud lane.
                    // It was cancelled above; its own worker ends it and stores its lane.
                    let without_cloud_lane = !lane_covered
                        && matches!(
                            handle.process_engine_kind,
                            ProcessEngineKind::OfficialCliBridge
                                | ProcessEngineKind::LlamaCpp
                                | ProcessEngineKind::Candle
                        );
                    if !ended && !loading && !without_cloud_lane {
                        errors.push(SwarmError::LedgerFailed(
                            "CX-MM-007 live cleanup does not match the committed lane and process"
                                .into(),
                        ));
                    }
                    // The store hides the ended lane from a revocation, not its waiting session.
                    if ended
                        && handle.cleanup.as_ref().is_some_and(|cleanup| {
                            !cleanup.in_progress && cleanup.cloud_revocation.is_none()
                        })
                    {
                        unfinished.push((handle.instance_id, handle.spawn_generation));
                    }
                    continue;
                };
                match handle.cleanup.as_mut() {
                    Some(cleanup) => {
                        match &cleanup.cloud_revocation {
                            Some(intent) if intent.matches(identity, &authority) => {}
                            Some(_) => {
                                errors.push(SwarmError::LedgerFailed("CX-MM-007 cleanup retry changed its original authority or target".into()));
                                continue;
                            }
                            None => {
                                ordinary_lane_ids.insert(identity.lane_id.clone());
                                if !cleanup.terminal_lane_committed {
                                    cleanup.superseded_by_revocation = true;
                                    cleanup.terminal_authority = None;
                                    if let Some(launch) = handle.launch_operation.as_mut() {
                                        launch.operation = None;
                                    }
                                    handle.dexterity_model_lane_persisted = false;
                                    superseded.push((handle.instance_id, handle.spawn_generation));
                                } else if !cleanup.in_progress {
                                    unfinished.push((handle.instance_id, handle.spawn_generation));
                                }
                                continue;
                            }
                        }
                    }
                    None if handle.state == ModelSessionState::Cancelling => {
                        errors.push(SwarmError::LedgerFailed(
                            "CX-MM-007 cancelling session has no cleanup intent".into(),
                        ));
                        continue;
                    }
                    None => {
                        handle.state = ModelSessionState::Cancelling;
                        handle.cleanup = Some(PendingSessionCleanup {
                            authoritative_start: None,
                            retained_stop: None,
                            stop_metadata: serde_json::Map::new(),
                            lifecycle_attempted: false,
                            terminal: ModelSessionState::Cancelled,
                            reason: cancel_reason.clone(),
                            exit_code: -1,
                            teardown_succeeded: false,
                            stop_succeeded: false,
                            owner_generation: 0,
                            in_progress: false,
                            owner_outcome_tx: watch::channel(CleanupOwnerOutcome::Idle).0,
                            terminal_event_id: Uuid::now_v7(),
                            resource_evicted_event_id: Uuid::now_v7(),
                            cloud_revocation: Some(CloudRevocationCleanupIntent {
                                identity: identity.clone(),
                                authority: authority.clone(),
                                stop: None,
                            }),
                            terminal_authority: None,
                            terminal_lane_committed: false,
                            checkpoint_create: None,
                            receipts_without_lane: false,
                            superseded_by_revocation: false,
                            lane_write_undecided: Arc::default(),
                            process_exit: None,
                        });
                    }
                }
                // The scoped finalizer owns the immutable cloud termination.
                handle.dexterity_model_lane_persisted = false;
                if let Some(launch) = handle.launch_operation.as_mut() {
                    launch.operation = None;
                }
                live.push((identity.clone(), handle.spawn_generation));
            }
        }
        let revoke = async {
            let mut errors = Vec::new();
            for (identity, generation) in &live {
                match self
                    .terminate_with_contention(
                        identity.instance_id,
                        ModelSessionState::Cancelled,
                        &cancel_reason,
                        -1,
                        Some(*generation),
                        CleanupContentionPolicy::WaitForOwner,
                        Some((identity, &authority)),
                    )
                    .await
                {
                    Ok(_) | Err(SwarmError::UnknownInstance(_)) => {}
                    Err(error) => errors.push(error),
                }
            }
            errors
        };
        let finish = |sessions: Vec<(ModelInstanceId, u64)>| {
            futures::future::join_all(sessions.into_iter().map(|(instance_id, spawn_generation)| {
                self.finish_superseded_cleanup(instance_id, spawn_generation)
            }))
        };
        let (revoked, finished, retried) =
            tokio::join!(revoke, finish(superseded), finish(unfinished));
        errors.extend(revoked);
        errors.extend(finished.into_iter().filter_map(Result::err));
        // The lane of such a session needs nothing from this revocation, so the other lanes get their
        // end first and its error is returned last.
        let mut unfinished: Vec<_> = retried.into_iter().filter_map(Result::err).collect();
        if !errors.is_empty() {
            errors.append(&mut unfinished);
        }
        if errors.len() > 1 {
            return Err(SwarmError::LedgerFailed(
                errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" | "),
            ));
        }
        if let Some(error) = errors.pop() {
            return Err(error);
        }

        let mut provider_cancelled_lane_ids = std::collections::BTreeSet::new();
        for identity in identities {
            if ordinary_lane_ids.contains(&identity.lane_id) {
                continue;
            }
            let lane_id = identity.lane_id.clone();
            if self.settle_cloud_revocation_cleanup(store, identity).await? {
                provider_cancelled_lane_ids.insert(lane_id);
            }
        }

        let cancelled = store
            .finalize_cloud_consent_revocation(
                consent_receipt_id,
                revoked_by_ref,
                reason,
                &provider_cancelled_lane_ids,
            )
            .await
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
        if unfinished.is_empty() {
            return Ok(cancelled);
        }
        Err(SwarmError::LedgerFailed(
            unfinished
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" | "),
        ))
    }

    /// Whether it is proven that this revocation ended the program of a covered lane. Its completed receipt proves it.
    /// When a cancel, the reaper or a shutdown ended the program instead, also before a restart, the receipt is still
    /// open. Then the stored STOP of exactly this process proves it, if it is the one that this cleanup intent writes,
    /// and the receipt is completed here. There is no receipt at all when the revocation broke off before the turn of
    /// this lane: only its own owner writes the first one. The same STOP proves the end then too. Without that proof
    /// nothing is claimed and nothing is written.
    async fn settle_cloud_revocation_cleanup(
        &self,
        store: &ModelLaneStore,
        identity: CloudRevocationCleanupIdentity,
    ) -> SwarmResult<bool> {
        let failed = |error: super::model_lane::ModelLaneError| SwarmError::LedgerFailed(error.to_string());
        let receipt = store
            .cloud_revocation_cleanup_receipt(identity.clone())
            .await
            .map_err(failed)?
            .map(|verified| verified.receipt);
        if receipt.as_ref().is_some_and(|receipt| receipt.status == "completed") {
            return Ok(true);
        }
        if !store
            .cloud_revocation_stop_is_stored(&identity)
            .await
            .map_err(failed)?
        {
            return Ok(false);
        }
        // The ids of the two session events are known only to the owner that ended the program, so no receipt is made up.
        let Some(receipt) = receipt else {
            return Ok(true);
        };
        // The owner that ended the program sends the two events with the ids of this receipt after its STOP; only a
        // crash between the two loses them. They are not sent again here: after a restart they would carry another trace
        // id, and the outbox refuses that as other content.
        store
            .complete_cloud_revocation_cleanup(
                identity,
                receipt.terminal_event_id,
                receipt.resource_evicted_event_id,
            )
            .await
            .map_err(failed)?;
        Ok(true)
    }

    /// The process that a covered cloud lane names. `None` when it names no coordinator process.
    fn cloud_revocation_cleanup_identity(
        lane: &ModelLaneRecord,
        consent_receipt_id: &str,
        reason: &str,
    ) -> SwarmResult<Option<CloudRevocationCleanupIdentity>> {
        let Some(instance) = lane.model_session_id.strip_prefix("swarm-session:") else {
            return Ok(None);
        };
        let Some(process) = lane
            .process_ownership_ref
            .as_deref()
            .and_then(|value| value.strip_prefix("process-ledger://"))
        else {
            return Ok(None);
        };
        let instance_id = parse_routing_model_instance_id(instance)?;
        let process_uuid = Uuid::parse_str(process).map_err(|_| {
            SwarmError::LedgerFailed("CX-MM-007 covered lane process identity is invalid".into())
        })?;
        let projection_plan_id = lane
            .projection_plan_ref
            .as_ref()
            .filter(|plan| !plan.trim().is_empty())
            .ok_or_else(|| {
                SwarmError::LedgerFailed("CX-MM-007 covered lane has no projection plan".into())
            })?;
        if instance_id.to_string() != instance
            || process_uuid.to_string() != process
            || lane.consent_receipt_ref.as_deref() != Some(consent_receipt_id)
        {
            return Err(SwarmError::LedgerFailed(
                "CX-MM-007 covered lane has a mismatched cleanup identity".into(),
            ));
        }
        Ok(Some(CloudRevocationCleanupIdentity {
            instance_id,
            process_uuid,
            run_id: lane.run_id.clone(),
            lane_id: lane.lane_id.clone(),
            projection_plan_id: projection_plan_id.clone(),
            consent_receipt_id: consent_receipt_id.to_owned(),
            reason: reason.to_owned(),
        }))
    }

    /// Drives an ordinary cleanup whose lane a revocation took over, or whose lane has ended while nobody
    /// runs the cleanup. The wait is bounded; the cleanup itself runs in its own task and stays pending for
    /// the background retry.
    async fn finish_superseded_cleanup(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) -> SwarmResult<()> {
        let bound = self.inner.config.teardown_timeout;
        let drive = async {
            // An owner that was running at the takeover may still report its refused lane write, so
            // its failure gets one more pass.
            let mut passes = 0;
            loop {
                let (terminal, reason, exit_code) =
                    self.cleanup_intent(instance_id, spawn_generation)?;
                let outcome = self
                    .terminate_with_contention(
                        instance_id,
                        terminal,
                        &reason,
                        exit_code,
                        Some(spawn_generation),
                        CleanupContentionPolicy::WaitForOwner,
                        None,
                    )
                    .await
                    .map(|_| ());
                passes += 1;
                if outcome.is_ok() || passes == 2 {
                    return outcome;
                }
            }
        };
        let error = match tokio::time::timeout(bound, drive).await {
            Ok(Ok(()) | Err(SwarmError::UnknownInstance(_))) => return Ok(()),
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("it is still running after {bound:?}"),
        };
        Err(SwarmError::LedgerFailed(format!(
            "CX-MM-007 the consent is revoked, but the earlier cleanup of session {instance_id} did not finish: {error}. Retry the revocation."
        )))
    }

    fn transition_generation(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        to: ModelSessionState,
    ) -> SwarmResult<()> {
        let from = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let Some(handle) = registry.get_mut(&instance_id) else {
                return Ok(());
            };
            if handle.spawn_generation != spawn_generation {
                return Ok(());
            }
            let from = handle.state;
            if !from.can_transition(to) {
                return Err(SwarmError::InvalidStateTransition { from, to });
            }
            handle.state = to;
            from
        };
        self.emit_event(SwarmEvent::SessionStateChanged {
            instance_id,
            from,
            to,
        })?;
        if to == ModelSessionState::Ready {
            self.emit_event(SwarmEvent::SessionReady { instance_id })?;
        }
        Ok(())
    }

    /// Completes the session of a routing stage whose output is stored. That outcome stands: when the
    /// cloud consent ran out, only the lane is `Failed`, and the difference is logged.
    async fn complete_session_generation(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) -> SwarmResult<()> {
        let end = self
            .terminate_with_contention(
                instance_id,
                ModelSessionState::Completed,
                "completed",
                0,
                Some(spawn_generation),
                CleanupContentionPolicy::WaitForOwner,
                None,
            )
            .await?;
        if end == SessionEnd::CompletionExpired {
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %instance_id,
                reason_code = CLOUD_CONSENT_EXPIRED_BEFORE_COMPLETION,
                "the lane is Failed although the stored output of its routing stage stays Succeeded"
            );
        }
        Ok(())
    }

    pub async fn fail_session(
        &self,
        instance_id: ModelInstanceId,
        error: impl Into<String>,
    ) -> SwarmResult<()> {
        let error = error.into();
        self.terminate(instance_id, ModelSessionState::Failed, &error, 1)
            .await
    }

    async fn fail_session_generation(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        error: impl Into<String>,
    ) -> SwarmResult<()> {
        let error = error.into();
        self.terminate_generation(
            instance_id,
            spawn_generation,
            ModelSessionState::Failed,
            &error,
            1,
        )
        .await
    }

    async fn cancel_session_generation(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        reason: impl Into<String>,
    ) -> SwarmResult<()> {
        let reason = reason.into();
        self.terminate_generation(
            instance_id,
            spawn_generation,
            ModelSessionState::Cancelled,
            &reason,
            -1,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) fn session_spawn_generation_for_test(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<u64> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .map(|handle| handle.spawn_generation)
    }

    #[cfg(test)]
    pub(crate) fn drop_cleanup_owner_guard_for_test(
        &self,
        instance_id: ModelInstanceId,
        stale_spawn_generation: u64,
        owner_generation: u64,
    ) {
        drop(CleanupOwnershipGuard {
            inner: Arc::clone(&self.inner),
            instance_id,
            spawn_generation: stale_spawn_generation,
            generation: owner_generation,
        });
    }

    #[cfg(test)]
    pub(crate) fn cleanup_owner_state_for_test(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<(bool, bool)> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .and_then(|handle| handle.cleanup.as_ref())
            .map(|cleanup| {
                (
                    cleanup.in_progress,
                    *cleanup.owner_outcome_tx.borrow() == CleanupOwnerOutcome::InProgress,
                )
            })
    }

    #[cfg(test)]
    pub(crate) async fn cancel_session_generation_for_test(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        reason: impl Into<String>,
    ) -> SwarmResult<()> {
        self.cancel_session_generation(instance_id, spawn_generation, reason)
            .await
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_routing_after_launch_intent_pause_for_test(
        &self,
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .inner
            .routing_after_launch_intent_pause
            .lock()
            .expect("routing launch-intent pause poisoned") = Some((arrived, release));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_routing_before_pending_registration_pause_for_test(
        &self,
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .inner
            .routing_before_pending_registration_pause
            .lock()
            .expect("routing pre-registration pause poisoned") = Some((arrived, release));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_routing_before_dispatch_error_cleanup_pause_for_test(
        &self,
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .inner
            .routing_before_dispatch_error_cleanup_pause
            .lock()
            .expect("routing dispatch-error pause poisoned") = Some((arrived, release));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_routing_before_authority_request_commit_pause_for_test(
        &self,
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .inner
            .routing_before_authority_request_commit_pause
            .lock()
            .expect("routing authority-request pause poisoned") = Some((arrived, release));
    }

    /// Holds the next acknowledgement after its capture and before its transaction.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_routing_before_acknowledgement_pause_for_test(
        &self,
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .inner
            .routing_before_acknowledgement_pause
            .lock()
            .expect("routing acknowledgement pause poisoned") = Some((arrived, release));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn pending_spawn_count_for_test(&self) -> usize {
        self.inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned")
            .len()
    }

    /// Whether a start is pending and every pending start has received its cancellation.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn pending_spawns_are_cancelled_for_test(&self) -> bool {
        let pending = self
            .inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned");
        !pending.is_empty() && pending.values().all(|spawn| spawn.cancel.is_cancelled())
    }

    fn begin_routing_spawn_admission(
        &self,
        identity: RoutingAttemptIdentity,
        instance_id: ModelInstanceId,
    ) -> SwarmResult<RoutingSpawnAdmissionGuard> {
        let key = (identity, instance_id);
        let mut admissions = self
            .inner
            .routing_spawn_admissions
            .lock()
            .expect("routing spawn admissions poisoned");
        match admissions.entry(key.clone()) {
            Entry::Occupied(_) => Err(SwarmError::LedgerFailed(format!(
                "routing attempt already owns spawn admission for {instance_id}"
            ))),
            Entry::Vacant(entry) => {
                entry.insert(RoutingSpawnAdmission::default());
                Ok(RoutingSpawnAdmissionGuard {
                    inner: Arc::clone(&self.inner),
                    key,
                })
            }
        }
    }

    /// Notes on the admission of a routing launch that `error` does not settle its stage, or that its lane
    /// was refused. The launch itself reports only text, and an open breaker replaces even that.
    fn note_routing_launch_error(
        &self,
        identity: Option<&RoutingAttemptIdentity>,
        instance_id: ModelInstanceId,
        error: &super::model_lane::ModelLaneError,
    ) {
        let Some(identity) = identity else {
            return;
        };
        let refused = error.is_launch_grant_refusal();
        if !refused && classify_routing_store_failure(error) == RoutingStoreFailure::Definite {
            return;
        }
        if let Some(admission) = self
            .inner
            .routing_spawn_admissions
            .lock()
            .expect("routing spawn admissions poisoned")
            .get_mut(&(identity.clone(), instance_id))
        {
            if refused {
                admission.refused = Some(error.to_string());
            } else {
                admission.unsettled = true;
            }
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_reaper_after_snapshot_pause_for_test(
        &self,
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .inner
            .reaper_after_snapshot_pause
            .lock()
            .expect("reaper snapshot pause poisoned") = Some((arrived, release));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_cleanup_retry_after_snapshot_pause_for_test(
        &self,
        arrived: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .inner
            .cleanup_retry_after_snapshot_pause
            .lock()
            .expect("cleanup retry snapshot pause poisoned") = Some((arrived, release));
    }

    /// While `stalled`, no checkpoint of this coordinator goes on.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn stall_checkpoints_for_test(&self, stalled: bool) {
        self.inner.stall_checkpoints.store(stalled, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_routing_output_persistence_for_test(&self) {
        self.inner
            .fail_next_routing_output_persistence
            .store(true, Ordering::SeqCst);
    }

    /// The next cancel of a routing execution fails before it stores anything.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_routing_cancellation_persistence_for_test(&self) {
        self.inner
            .fail_next_routing_cancellation_persistence
            .store(true, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_sibling_cancellation_persistence_for_test(&self) {
        self.inner
            .fail_next_sibling_cancellation_persistence
            .store(true, Ordering::SeqCst);
    }

    pub(crate) fn begin_profile_invocation(
        &self, instance_id: ModelInstanceId,
    ) -> SwarmResult<(Arc<dyn LlmClient>, ModelId, CancellationToken, tokio::time::Instant)> {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry.get_mut(&instance_id).ok_or(SwarmError::UnknownInstance(instance_id))?;
        let deadline = handle.profile_deadline
            .ok_or_else(|| SwarmError::LedgerFailed("profile invocation lacks its original deadline".into()))?;
        if handle.state != ModelSessionState::Ready || handle.cleanup.is_some()
            || handle.cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
            return Err(SwarmError::LedgerFailed("profile invocation is not currently admitted".into()));
        }
        self.emit_event(SwarmEvent::SessionStateChanged { instance_id,
            from: ModelSessionState::Ready, to: ModelSessionState::Generating })?;
        handle.state = ModelSessionState::Generating;
        Ok((handle.llm_client.clone(), handle.model_id, handle.cancel.clone(), deadline))
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn session_llm_client(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<Arc<dyn crate::llm::LlmClient>> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get(&instance_id)
            .filter(|h| {
                matches!(
                    h.state,
                    ModelSessionState::Ready | ModelSessionState::Generating
                )
            })
            .map(|h| h.llm_client.clone())
    }

    fn generate_session_raw(
        &self,
        instance_id: ModelInstanceId,
        request: GenerateRequest,
    ) -> SwarmResult<TokenStream> {
        self.generate_session_raw_with_context(instance_id, None, request, None, false)
    }

    fn generate_session_raw_with_context(
        &self,
        instance_id: ModelInstanceId,
        expected_spawn_generation: Option<u64>,
        mut request: GenerateRequest,
        invocation_context: Option<LlmInvocationContext>,
        requires_current_validator: bool,
    ) -> SwarmResult<TokenStream> {
        if self.remaining().cost_micros_remaining == Some(0) {
            return Err(self.generation_refused(instance_id, "cost"));
        }
        let mut reservation = Some(
            self.reserve_tokens(u64::from(request.max_tokens))
                .map_err(|_| self.generation_refused(instance_id, "tokens"))?,
        );
        // No provider reports a price, so a paid cloud session cannot be held to a cost limit. It may have
        // started before the limit was set.
        let cost_limited = self.inner.budget().max_total_cost_micros.is_some();
        let paid_cloud = cost_limited
            && self
                .inner
                .registry
                .lock()
                .expect("registry poisoned")
                .get(&instance_id)
                .is_some_and(|handle| handle.paid_cloud);
        if paid_cloud {
            return Err(self.generation_refused(instance_id, "cost_unmeasured"));
        }
        let (llm_client, model_id, cancel) = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get_mut(&instance_id)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            if expected_spawn_generation.is_some_and(|expected| handle.spawn_generation != expected)
            {
                return Err(SwarmError::LedgerFailed(format!(
                    "stale routing generation cannot start replacement session {instance_id}"
                )));
            }
            if requires_current_validator && (expected_spawn_generation.is_none()
                || handle.lease.is_expired(Utc::now()) || handle.cleanup.is_some()) {
                return Err(SwarmError::LedgerFailed(format!(
                    "validator producer {instance_id} lost its current live registry admission"
                )));
            }
            if handle.state != ModelSessionState::Ready {
                return Err(SwarmError::LedgerFailed(format!(
                    "session {instance_id} must be Ready before generation; got {:?}",
                    handle.state
                )));
            }
            let from = handle.state;
            if let Some(context) = invocation_context.as_ref() {
                let mut generations = self
                    .inner
                    .managed_generations
                    .lock()
                    .expect("managed generations poisoned");
                match generations.entry((instance_id, handle.spawn_generation)) {
                    Entry::Occupied(_) => {
                        return Err(SwarmError::InvalidStateTransition {
                            from: ModelSessionState::Generating,
                            to: ModelSessionState::Generating,
                        });
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(ManagedGenerationInvocation {
                            trace_id: context.trace_id,
                            model_id: handle.model_id,
                            run_id: context.run_id.clone(),
                            session_id: context.session_id.clone(),
                            generated_tokens: 0,
                            disposition: None,
                            usage_committed: false,
                            reservation: reservation.take(),
                            terminal_event_id: None,
                            terminal_emitted: false,
                        });
                    }
                }
            }
            handle.state = ModelSessionState::Generating;
            let event_result = self.emit_event(SwarmEvent::SessionStateChanged {
                instance_id,
                from,
                to: ModelSessionState::Generating,
            });
            let event_result = event_result.and_then(|()| {
                if let Some(context) = invocation_context.as_ref() {
                    self.emit_event(SwarmEvent::ModelInvocationStarted {
                        instance_id,
                        trace_id: context.trace_id,
                        run_id: context.run_id.clone(),
                        session_id: context.session_id.clone(),
                        max_tokens: request.max_tokens,
                    })
                } else {
                    Ok(())
                }
            });
            if let Err(error) = event_result {
                handle.state = from;
                if invocation_context.is_some() {
                    self.inner
                        .managed_generations
                        .lock()
                        .expect("managed generations poisoned")
                        .remove(&(instance_id, handle.spawn_generation));
                }
                return Err(error);
            }
            (
                handle.llm_client.clone(),
                handle.model_id,
                handle.cancel.clone(),
            )
        };
        request.id = model_id;
        request.cancel = cancel;
        if let Some(context) = invocation_context {
            Ok(llm_client.stream_completion_with_context(request, context))
        } else {
            Ok(llm_client.stream_completion(request))
        }
    }

    fn record_managed_generation_token(&self, instance_id: ModelInstanceId, spawn_generation: u64) {
        if let Some(invocation) = self
            .inner
            .managed_generations
            .lock()
            .expect("managed generations poisoned")
            .get_mut(&(instance_id, spawn_generation))
        {
            if invocation.disposition.is_none()
                && !invocation.usage_committed
                && !invocation.terminal_emitted
            {
                invocation.generated_tokens = invocation.generated_tokens.saturating_add(1);
            }
        }
    }

    fn emit_managed_generation_terminal(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        fallback: ManagedGenerationDisposition,
    ) -> (
        Option<ModelSessionState>,
        Result<Option<ManagedGenerationDisposition>, String>,
    ) {
        let registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry
            .get(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation);
        let state = handle.map(|handle| handle.state);
        let cleanup_disposition = handle.and_then(|handle| {
            handle.cleanup.as_ref().map(|cleanup| {
                ManagedGenerationDisposition::from_session_terminal(
                    cleanup.terminal,
                    cleanup.reason.clone(),
                )
            })
        });
        let mut generations = self
            .inner
            .managed_generations
            .lock()
            .expect("managed generations poisoned");
        let Some(invocation) = generations.get_mut(&(instance_id, spawn_generation)) else {
            // Only the caller-owned finalizer removes a record, and only after
            // successful emission. Missing authority therefore means another
            // path already emitted and released this invocation.
            return (state, Ok(None));
        };
        if invocation.disposition.is_none() {
            invocation.disposition = Some(cleanup_disposition.unwrap_or(fallback));
        }
        let disposition = invocation
            .disposition
            .clone()
            .expect("managed generation disposition just initialized");
        if !invocation.usage_committed {
            self.record_usage(invocation.generated_tokens, 0);
            invocation.usage_committed = true;
            invocation.reservation = None;
        }
        if invocation.terminal_emitted {
            return (state, Ok(Some(disposition)));
        }
        let event = SwarmEvent::ModelInvocationFinished {
            instance_id,
            trace_id: invocation.trace_id,
            run_id: invocation.run_id.clone(),
            session_id: invocation.session_id.clone(),
            outcome: disposition.outcome_str().to_string(),
            generated_tokens: invocation.generated_tokens,
            error: disposition.error.clone(),
            event_id: *invocation.terminal_event_id.get_or_insert_with(Uuid::now_v7),
        };
        match self.inner.sink.emit(event) {
            Ok(()) => {
                invocation.terminal_emitted = true;
                (state, Ok(Some(disposition)))
            }
            Err(error) => (state, Err(error)),
        }
    }

    fn release_managed_generation_authority(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) {
        let mut generations = self
            .inner
            .managed_generations
            .lock()
            .expect("managed generations poisoned");
        let may_release = generations
            .get(&(instance_id, spawn_generation))
            .is_some_and(|invocation| invocation.terminal_emitted);
        if may_release {
            generations.remove(&(instance_id, spawn_generation));
        }
    }

    fn emit_active_managed_generation_terminals(&self, reason: &str) -> SwarmResult<()> {
        let active = self
            .inner
            .managed_generations
            .lock()
            .expect("managed generations poisoned")
            .iter()
            .filter_map(|(key, invocation)| (!invocation.terminal_emitted).then_some(*key))
            .collect::<Vec<_>>();
        let mut errors = Vec::new();
        for (instance_id, spawn_generation) in active {
            let (_, result) = self.emit_managed_generation_terminal(
                instance_id,
                spawn_generation,
                ManagedGenerationDisposition::cancelled(reason.to_string()),
            );
            if let Err(error) = result {
                errors.push(format!("{instance_id}: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(SwarmError::EventSinkFailed(format!(
                "managed-generation terminal emission failed: {}",
                errors.join(" | ")
            )))
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn generate_session(
        &self,
        instance_id: ModelInstanceId,
        request: GenerateRequest,
    ) -> SwarmResult<TokenStream> {
        self.generate_session_raw(instance_id, request)
    }

    pub fn generate_session_managed(
        &self,
        instance_id: ModelInstanceId,
        request: GenerateRequest,
    ) -> SwarmResult<TokenStream> {
        let (run_id, session_id, spawn_generation) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get(&instance_id)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            (
                handle.parent_session_id.clone(),
                instance_id.to_string(),
                handle.spawn_generation,
            )
        };
        self.generate_session_managed_generation(
            instance_id,
            spawn_generation,
            request,
            run_id,
            session_id,
        )
    }

    fn generate_session_managed_generation(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        request: GenerateRequest,
        run_id: String,
        session_id: String,
    ) -> SwarmResult<TokenStream> {
        self.generate_session_managed_generation_observed(
            instance_id, spawn_generation, request, run_id, session_id, None,
        ).map(|(stream, _)| stream)
    }

    pub(crate) async fn register_authenticated_validator_producer(
        &self,
        authorization: crate::storage::surreal::resource_authority::AuthenticatedValidatorLaunchSeal,
    ) -> SwarmResult<Arc<ValidatorProducerKey>> {
        self.register_authenticated_validator_producer_arc(Arc::new(authorization)).await
            .map_err(|failure| match failure {
                ValidatorProducerRegistrationFailure::Runtime(error) => error,
                // Preserve old OWNED legacy ABI/public error behavior only.
                // The new Arc path below returns the actual raw Authority error.
                ValidatorProducerRegistrationFailure::Authority(_) => SwarmError::LedgerFailed(
                    "authenticated validator launch binding differs from live registry".into(),
                ),
            })
    }
    pub(crate) async fn register_authenticated_validator_producer_arc(
        &self,
        authorization: Arc<crate::storage::surreal::resource_authority::AuthenticatedValidatorLaunchSeal>,
    ) -> Result<Arc<ValidatorProducerKey>, ValidatorProducerRegistrationFailure> {
        let denied = || ValidatorProducerRegistrationFailure::Runtime(SwarmError::LedgerFailed(
            "authenticated validator launch binding differs from live registry".into(),
        ));
        let store = self.inner.model_lane_store.as_ref().ok_or_else(denied)?;
        if store.access().exact_read_scope() != Some(authorization.delegating_scope()) {
            return Err(denied());
        }
        authorization.revalidate(store.surreal_storage()).await
            .map_err(ValidatorProducerRegistrationFailure::Authority)?;
        let registered = authorization.registered_instance();
        if !std::sync::Weak::ptr_eq(&registered.owner, &Arc::downgrade(&self.inner)) {
            return Err(denied());
        }
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry.get_mut(registered.instance_id()).ok_or_else(denied)?;
        if handle.spawn_generation != registered.spawn_generation || handle.model_id != registered.model_id
            || handle.instance_id != authorization.instance_id()
            || handle.parent_session_id != authorization.parent_session_id()
            || !matches!(handle.state, ModelSessionState::Ready | ModelSessionState::Generating)
            || handle.lease.is_expired(Utc::now()) || handle.cleanup.is_some()
            || *authorization.expires_at() <= Utc::now()
        { return Err(denied()); }
        if let Some(existing) = &handle.validator_producer {
            if existing.registered_principal() != authorization.principal_id()
                || existing.account_id() != authorization.account_id()
                || existing.authenticated_session_id() != authorization.authenticated_session_id()
                || existing.exact_scope() != authorization.exact_scope()
            { return Err(denied()); }
            return Ok(existing.clone());
        }
        let producer = Arc::new(ValidatorProducerKey {
            registration_ref: Uuid::now_v7().to_string(), registered: registered.clone(),
            authorization,
        });
        handle.lease.expires_at = handle.lease.expires_at.min(*producer.authorization.expires_at());
        handle.validator_producer = Some(producer.clone());
        Ok(producer)
    }

    pub(crate) fn with_current_validator_producer<T>(
        &self,
        producer: &Arc<ValidatorProducerKey>,
        terminal: Option<&RegisteredValidatorTerminalWitness>,
        publish: impl FnOnce() -> SwarmResult<T>,
    ) -> SwarmResult<T> {
        let denied = || SwarmError::LedgerFailed("validator producer is no longer registered and current".into());
        if !std::sync::Weak::ptr_eq(&producer.registered.owner, &Arc::downgrade(&self.inner)) {
            return Err(denied());
        }
        let registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry.get(producer.instance_id()).ok_or_else(denied)?;
        if handle.spawn_generation != producer.spawn_generation()
            || handle.model_id != producer.registered.model_id
            || handle.validator_producer.as_ref().is_none_or(|current| !Arc::ptr_eq(current, producer))
            || !matches!(handle.state, ModelSessionState::Ready | ModelSessionState::Generating)
            || handle.lease.is_expired(Utc::now()) || handle.cleanup.is_some()
            || *producer.authorization.expires_at() <= Utc::now()
        { return Err(denied()); }
        if let Some(terminal) = terminal {
            if !std::sync::Weak::ptr_eq(&terminal.owner, &producer.registered.owner)
                || terminal.instance_id != *producer.instance_id()
                || terminal.spawn_generation != producer.spawn_generation()
                || terminal.model_id != producer.registered.model_id
                || terminal.producer_registration_ref.as_deref() != Some(producer.registration_ref())
                || terminal.session_id != handle.parent_session_id
            { return Err(denied()); }
        }
        publish()
    }
    pub(crate) fn with_current_validator_terminal<T>(
        &self,
        terminal: &RegisteredValidatorTerminalWitness,
        publish: impl FnOnce() -> SwarmResult<T>,
    ) -> SwarmResult<T> {
        if !std::sync::Weak::ptr_eq(&terminal.owner, &Arc::downgrade(&self.inner)) {
            return Err(SwarmError::LedgerFailed("validator terminal belongs to another registry".into()));
        }
        let registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry.get(&terminal.instance_id)
            .ok_or(SwarmError::UnknownInstance(terminal.instance_id))?;
        if handle.spawn_generation != terminal.spawn_generation || handle.model_id != terminal.model_id
            || !matches!(handle.state, ModelSessionState::Ready | ModelSessionState::Generating)
            || handle.lease.is_expired(Utc::now()) || handle.cleanup.is_some()
        {
            return Err(SwarmError::LedgerFailed("validator terminal registry incarnation is no longer current".into()));
        }
        publish()
    }
    pub(crate) fn run_registered_validator_review(
        &self,
        registered: &RegisteredValidatorInstance,
        request: GenerateRequest,
        run_id: String,
        session_id: String,
        max_output_bytes: usize,
    ) -> SwarmResult<(TokenStream, RegisteredValidatorInvocationObservation)> {
        if run_id.trim().is_empty() || session_id.trim().is_empty() || max_output_bytes == 0 {
            return Err(SwarmError::LedgerFailed("validator invocation requires run, session and output bound".into()));
        }
        if !std::sync::Weak::ptr_eq(&registered.owner, &Arc::downgrade(&self.inner)) {
            return Err(SwarmError::LedgerFailed("validator registration belongs to another registry".into()));
        }
        let current = self.registered_validator_instance(*registered.instance_id())?;
        if current.spawn_generation != registered.spawn_generation || current.model_id != registered.model_id {
            return Err(SwarmError::LedgerFailed("validator runtime incarnation changed before invocation".into()));
        }
        let producer_registration_ref = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            registry.get(registered.instance_id())
                .filter(|handle| handle.spawn_generation == registered.spawn_generation)
                .and_then(|handle| handle.validator_producer.as_ref())
                .map(|producer| producer.registration_ref().to_owned())
        };
        let capture = Arc::new(Mutex::new(ValidatorInvocationCapture {
            producer_registration_ref,
            max_output_bytes, output: String::new(), terminal: None,
        }));
        let (stream, trace_id) = self.generate_session_managed_generation_observed(
            registered.instance_id, registered.spawn_generation, request, run_id, session_id, Some(capture.clone()),
        )?;
        Ok((stream, RegisteredValidatorInvocationObservation { trace_id, capture }))
    }

    pub(crate) fn validator_producer_lane(&self, producer: &Arc<ValidatorProducerKey>) -> SwarmResult<String> {
        self.with_current_validator_producer(producer, None, || Ok(()))?;
        let registry = self.inner.registry.lock().expect("registry poisoned");
        registry.get(producer.instance_id()).and_then(|handle| handle.dexterity_lane_id.clone())
            .ok_or_else(|| SwarmError::LedgerFailed("validator runtime has no canonical model lane".into()))
    }

    fn generate_session_managed_generation_observed(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        request: GenerateRequest,
        run_id: String,
        session_id: String,
        validator_capture: Option<Arc<Mutex<ValidatorInvocationCapture>>>,
    ) -> SwarmResult<(TokenStream, Uuid)> {
        use futures::StreamExt as _;

        let (cancel, idle_timeout) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get(&instance_id)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            // An official CLI sends its first lines before its model thinks, and nothing while it runs a command.
            // Its process has its own time limit.
            let idle_timeout = (handle.process_engine_kind != ProcessEngineKind::OfficialCliBridge)
                .then_some(self.inner.config.provider_idle_timeout);
            (handle.cancel.clone(), idle_timeout)
        };
        let trace_id = Uuid::now_v7();
        let stream = self.generate_session_raw_with_context(
            instance_id,
            Some(spawn_generation),
            request,
            Some(LlmInvocationContext {
                trace_id,
                run_id: run_id.clone(),
                session_id: session_id.clone(),
                evidence_owner: LlmInvocationEvidenceOwner::Coordinator,
            }),
            validator_capture.is_some(),
        )?;
        let finalizer = ManagedGenerationFinalizer {
            coordinator: Arc::new(self.clone()),
            validator_capture,
            instance_id,
            spawn_generation,
            cancel,
            cancel_grace_ends: None,
            answering: false,
            finalized: false,
        };
        let invocation_deadline =
            tokio::time::Instant::now() + self.inner.config.provider_invocation_timeout;
        let stream: TokenStream = Box::pin(futures::stream::unfold(
            (stream, finalizer, invocation_deadline, false),
            move |(mut stream, mut finalizer, invocation_deadline, terminated)| async move {
                if terminated {
                    return None;
                }
                let now = tokio::time::Instant::now();
                let invocation_remaining = invocation_deadline.saturating_duration_since(now);
                // Before its first item the model may still be loading or thinking, or answer in one piece.
                let wait_budget = match idle_timeout {
                    Some(idle_timeout) if finalizer.answering => invocation_remaining.min(idle_timeout),
                    _ => invocation_remaining,
                };
                let next = tokio::select! {
                    biased;
                    () = finalizer.cancel_grace_is_over() => {
                        Err("provider generation did not end after it was cancelled")
                    }
                    next = tokio::time::timeout(wait_budget, stream.next()) => next.map_err(|_| {
                        if tokio::time::Instant::now() >= invocation_deadline {
                            "provider generation invocation deadline elapsed"
                        } else {
                            "provider generation idle deadline elapsed"
                        }
                    }),
                };
                match next {
                    Err(reason) => {
                        // `finish_cancelled` enters Cancelling, installs durable
                        // cleanup intent, and invokes both cancellation seams
                        // synchronously inside `terminate` before its first
                        // persistence await.
                        let error = finalizer.finish_overdue(reason).await;
                        Some((Err(error), (stream, finalizer, invocation_deadline, true)))
                    }
                    Ok(Some(Ok(token))) => {
                        if finalizer.validator_capture.is_some() && matches!(token.finish_reason,
                            Some(crate::model_runtime::FinishReason::Cancelled
                                | crate::model_runtime::FinishReason::Error
                                | crate::model_runtime::FinishReason::Length)) {
                            finalizer.record_token();
                            let _ = finalizer.capture_validator_token(&token.text);
                            let reason = format!("validator generation has no complete response: {:?}", token.finish_reason);
                            let terminal_result = if token.finish_reason == Some(crate::model_runtime::FinishReason::Cancelled) {
                                finalizer.finish_cancelled(reason.clone()).await.map(|_| ())
                            } else {
                                finalizer.finish_failure(reason.clone()).await
                            };
                            let detail = terminal_result.err().unwrap_or(reason);
                            return Some((Err(crate::model_runtime::ModelRuntimeError::GenerateError(detail)),
                                (stream, finalizer, invocation_deadline, true)));
                        }
                        finalizer.record_token();
                        if !finalizer.capture_validator_token(&token.text) {
                            let reason = "validator model output exceeded the admitted byte bound".to_string();
                            let terminal_result = finalizer.finish_cancelled(reason.clone()).await;
                            let detail = terminal_result.err().unwrap_or(reason);
                            return Some((Err(crate::model_runtime::ModelRuntimeError::GenerateError(detail)),
                                (stream, finalizer, invocation_deadline, true)));
                        }
                        finalizer.answering = true;
                        Some((Ok(token), (stream, finalizer, invocation_deadline, false)))
                    }
                    Ok(Some(Err(error))) => {
                        let reason = error.to_string();
                        let terminal_result =
                            if matches!(&error, crate::model_runtime::ModelRuntimeError::Cancelled)
                            {
                                finalizer.finish_cancelled(reason).await.map(|_| ())
                            } else {
                                finalizer.finish_failure(reason).await
                            };
                        let stream_error = terminal_result
                            .err()
                            .map(|terminal_error| {
                                crate::model_runtime::ModelRuntimeError::GenerateError(format!(
                                    "{TERMINAL_EVENT_REJECTED}{terminal_error}; provider result: {error}"
                                ))
                            })
                            .unwrap_or(error);
                        Some((
                            Err(stream_error),
                            (stream, finalizer, invocation_deadline, true),
                        ))
                    }
                    Ok(None) => {
                        let ended = match finalizer.keep_validator_answer() {
                            Ok(()) => finalizer
                                .finish_ready()
                                .await
                                .map_err(crate::model_runtime::ModelRuntimeError::GenerateError),
                            Err(error) => Err(match finalizer.finish_failure(error.to_string()).await {
                                Ok(()) => error,
                                Err(terminal_error) => {
                                    crate::model_runtime::ModelRuntimeError::GenerateError(format!(
                                        "{TERMINAL_EVENT_REJECTED}{terminal_error}; provider result: {error}"
                                    ))
                                }
                            }),
                        };
                        match ended {
                            Ok(()) => None,
                            Err(error) => {
                                Some((Err(error), (stream, finalizer, invocation_deadline, true)))
                            }
                        }
                    }
                }
            },
        ));
        Ok((stream, trace_id))
    }

    pub async fn score_session(
        &self,
        instance_id: ModelInstanceId,
        sequence: Vec<u32>,
    ) -> SwarmResult<crate::model_runtime::Score> {
        let token_cost = u64::try_from(sequence.len()).unwrap_or(u64::MAX);
        Box::pin(self.effective_budget()).await?;
        let _reservation = self
            .reserve_tokens(token_cost)
            .map_err(|_| self.generation_refused(instance_id, "tokens"))?;
        let (client, model_id, spawn_generation) = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get_mut(&instance_id)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            if handle.state != ModelSessionState::Ready {
                return Err(SwarmError::LedgerFailed(format!(
                    "session {instance_id} must be Ready before scoring; got {:?}",
                    handle.state
                )));
            }
            handle.state = ModelSessionState::Generating;
            if let Err(error) = self.emit_event(SwarmEvent::SessionStateChanged {
                instance_id,
                from: ModelSessionState::Ready,
                to: ModelSessionState::Generating,
            }) {
                if handle.state == ModelSessionState::Generating
                    && handle.cleanup.as_ref().is_none_or(|cleanup| !cleanup.in_progress) {
                    handle.state = ModelSessionState::Ready;
                }
                return Err(error);
            }
            (handle.llm_client.clone(), handle.model_id, handle.spawn_generation)
        };
        let result = client.score(model_id, sequence).await;
        self.record_usage(token_cost, 0);
        drop(_reservation);
        match result {
            Ok(score) => {
                if self.inner.registry.lock().expect("registry poisoned").get(&instance_id)
                    .is_some_and(|handle| handle.spawn_generation == spawn_generation && handle.state == ModelSessionState::Generating) {
                    self.transition_generation(instance_id, spawn_generation, ModelSessionState::Ready)?;
                }
                Ok(score)
            }
            Err(error) => {
                let detail = error.to_string();
                if self.inner.registry.lock().expect("registry poisoned").get(&instance_id)
                    .is_some_and(|handle| handle.spawn_generation == spawn_generation && handle.state == ModelSessionState::Generating) {
                    self.fail_session_generation(instance_id, spawn_generation, detail.clone()).await?;
                }
                Err(SwarmError::LedgerFailed(format!(
                    "session scoring failed: {detail}"
                )))
            }
        }
    }

    /// The longest time that one call of a model may take.
    pub(crate) fn provider_invocation_timeout(&self) -> Duration {
        self.inner.config.provider_invocation_timeout
    }

    /// When the lease of a session ends. `None` when the session is gone.
    pub(crate) fn session_lease_end(&self, instance_id: ModelInstanceId) -> Option<DateTime<Utc>> {
        self.inner.registry.lock().expect("registry poisoned").get(&instance_id).map(|handle| handle.lease.expires_at)
    }

    pub fn max_concurrent(&self) -> usize {
        // Reconciles first so a GET after sessions drained reports the cap that
        // is actually in force, not the stale value from request time.
        self.inner.reconcile_concurrency_cap()
    }

    pub fn requested_max_concurrent(&self) -> usize {
        self.inner.desired_max_concurrent.load(Ordering::SeqCst)
    }

    pub fn set_max_concurrent(&self, requested: usize) -> usize {
        let requested = requested.max(1);
        // Record the target FIRST. This is what makes a partially-applied
        // lowering converge instead of being abandoned at whatever value was
        // reachable at request time: every later admission and read drains the
        // remaining deficit through `reconcile_concurrency_cap`. Storing it also
        // cancels any earlier pending lowering when the operator raises again.
        self.inner
            .desired_max_concurrent
            .store(requested, Ordering::SeqCst);

        // Raising takes effect at once so waiting spawns are admitted now.
        loop {
            let effective = self.inner.effective_max_concurrent.load(Ordering::SeqCst);
            if requested <= effective {
                break;
            }
            if self
                .inner
                .effective_max_concurrent
                .compare_exchange(effective, requested, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                self.inner.semaphore.add_permits(requested - effective);
                break;
            }
        }

        self.inner.reconcile_concurrency_cap()
    }

    pub(crate) fn routing_execution_store(
        &self,
    ) -> Option<super::routing_execution::ModelLaneRoutingExecutionStore> {
        self.inner.routing_execution_store.clone()
    }

    pub async fn context_bundle_for_downstream_lane(
        &self,
        run_id: &str,
        context_bundle_id: &str,
        downstream_lane_id: &str,
    ) -> SwarmResult<ModelLaneDownstreamContextBundle> {
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return Err(SwarmError::LedgerFailed(
                "Dexterity ContextBundle consumption requires ModelLaneStore".into(),
            ));
        };
        store
            .consume_context_bundle_for_downstream(run_id, context_bundle_id, downstream_lane_id)
            .await
            .map_err(|err| {
                SwarmError::LedgerFailed(format!(
                    "Dexterity ContextBundle downstream consumption failed: {err}"
                ))
            })
    }

    pub async fn invoke_downstream_context_bundle(
        &self,
        run_id: &str,
        context_bundle_id: &str,
        downstream_lane_id: &str,
        adapter: &(dyn ModelAdapter + Send + Sync),
        actor: KernelActor,
    ) -> SwarmResult<ModelAdapterOutput> {
        let downstream = self
            .context_bundle_for_downstream_lane(run_id, context_bundle_id, downstream_lane_id)
            .await?;
        let context_bundle = downstream.to_kernel_context_bundle().map_err(|err| {
            SwarmError::LedgerFailed(format!(
                "Dexterity downstream ContextBundle kernel conversion failed: {err}"
            ))
        })?;
        adapter
            .invoke(ModelAdapterRequest::new(context_bundle, actor))
            .await
            .map_err(|err| {
                SwarmError::LedgerFailed(format!(
                    "Dexterity downstream ContextBundle adapter invocation failed: {err}"
                ))
            })
    }

    async fn cancel_live_snapshot(&self, reason: &str) -> SwarmResult<()> {
        let live: Vec<(
            ModelInstanceId,
            u64,
            CancellationToken,
            Arc<dyn crate::model_runtime::ModelRuntime>,
        )> = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|handle| !handle.state.is_terminal())
            .map(|handle| {
                (
                    handle.instance_id,
                    handle.spawn_generation,
                    handle.cancel.clone(),
                    Arc::clone(&handle.runtime),
                )
            })
            .collect();
        for (_, _, cancel, runtime) in &live {
            cancel.cancel();
            runtime.cancel(cancel.clone());
        }
        let mut errors = Vec::new();
        for (instance_id, generation, _, _) in live {
            match self
                .terminate_with_contention(
                    instance_id,
                    ModelSessionState::Cancelled,
                    reason,
                    -1,
                    Some(generation),
                    CleanupContentionPolicy::Drain,
                    None,
                )
                .await
            {
                Ok(_) | Err(SwarmError::UnknownInstance(_)) => {}
                Err(error) => errors.push(format!("{instance_id}: {error}")),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(SwarmError::LedgerFailed(format!(
                "live-session drain left cleanup failures: {}",
                errors.join(" | ")
            )))
        }
    }

    async fn dispatch_ready_routing_stages(
        &self,
        execution_id: &str,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
        use super::routing::ModelLaneRoutingDispatchTarget;
        use super::routing_execution::{
            ModelLaneRoutingStageDispatch, ModelLaneRoutingStageStateKind,
        };
        use futures::StreamExt as _;
        let execution_store = self.inner.routing_execution_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "production routing requires a scoped embedded-Surreal ModelLaneStore".into(),
            )
        })?;
        let execution = execution_store
            .transition_snapshot(execution_id)
            .await
            .map_err(|err| SwarmError::LedgerFailed(format!("routing snapshot failed: {err}")))?
            .ok_or_else(|| SwarmError::LedgerFailed(format!(
                "routing execution {execution_id} must be initialized from a persisted promotion decision"
            )))?;
        // During a drain every launch is refused, and that would end the execution for good. Nothing is claimed, so
        // the execution stays as it is stored and a later recovery goes on with it.
        if self.inner.spawn_admission_closed.load(Ordering::SeqCst) {
            return Ok(super::routing_execution::ModelLaneRoutingDispatchBatch {
                execution,
                dispatched: Vec::new(),
                cleanup_pending_instance_ids: self.pending_cleanup_instance_ids(execution_id),
            });
        }
        let authority = &execution.authority;
        let routing_lane_store = self.inner.model_lane_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed("routing dispatch requires ModelLaneStore".into())
        })?;

        for launch in &launches {
            let Some(request) = launch.request.as_ref() else {
                continue;
            };
            // Local stages too: their lane names the same receipt, and its save would refuse another
            // one only after the runtime has started.
            let contract = request.dexterity_launch.as_ref().ok_or_else(|| {
                SwarmError::LedgerFailed(format!(
                    "routing stage {} requires Dexterity consent authority",
                    launch.stage_id
                ))
            })?;
            if contract.consent_receipt_ref.as_deref()
                != authority.cloud_consent_receipt_ref.as_deref()
            {
                return Err(SwarmError::LedgerFailed(format!(
                    "routing stage {} consent receipt does not match graph authority",
                    launch.stage_id
                )));
            }
        }
        let (claims, plan_names_models) = execution_store
            .claim_ready(execution_id, &launches)
            .await
            .map_err(|err| SwarmError::LedgerFailed(format!("routing claim failed: {err}")))?;
        let wave: Vec<(String, u32)> = claims
            .iter()
            .map(|claim| (claim.stage_id.clone(), claim.attempt))
            .collect();
        let mut launches_by_stage: std::collections::HashMap<_, _> = launches
            .into_iter()
            .map(|launch| (launch.stage_id.clone(), launch))
            .collect();
        let jobs: Vec<_> = claims
            .into_iter()
            .map(|claim| {
                let launch = launches_by_stage.remove(&claim.stage_id);
                (claim, launch)
            })
            .collect();
        // Stages that ended on a delayed or unknown failure. They stay in flight until their lease
        // ends, so that a recover can schedule them again.
        let unsettled_stages = Mutex::new(std::collections::HashSet::<String>::new());
        let unsettled_stages = &unsettled_stages;
        // Why a launch was refused for good, by stage. Such a refusal ends the whole execution.
        let refused_launches = Mutex::new(std::collections::HashMap::<String, String>::new());
        let refused_launches = &refused_launches;
        let mut pending: futures::stream::FuturesUnordered<_> = jobs
            .into_iter()
            .map(|(claim, launch)| {
                let origin_claim = claim.clone();
                let execution_run_id = execution.run_id.clone();
                let selecting_decision_id = execution.selecting_decision_id.clone();
                let initial_input_ref = execution.initial_input_ref.clone();
                async move {
                    let result = async {
            if claim.dispatch_target == ModelLaneRoutingDispatchTarget::CoordinatorJoin {
                execution_store
                    .record_transition(
                        &claim,
                        ModelLaneRoutingStageStateKind::InFlight,
                        None,
                        Some("coordinator join materializing canonical predecessor outputs".into()),
                    )
                    .await
                    .map_err(|err| {
                        SwarmError::LedgerFailed(format!(
                            "routing join launch intent failed: {err}"
                        ))
                    })?;
                let input = routing_stage_input(execution_store, &claim)
                    .await
                    .map_err(|err| SwarmError::LedgerFailed(format!("routing join input failed: {err}")))?;
                execution_store
                    .record_generated_output(
                        &claim,
                        ModelLaneRoutingStageStateKind::Joined,
                        None,
                        None,
                        input,
                        None,
                    )
                    .await
                    .map_err(|err| SwarmError::LedgerFailed(format!("routing join failed: {err}")))?;
                return Ok(ModelLaneRoutingStageDispatch {
                    stage_id: claim.stage_id,
                    dispatch_target: claim.dispatch_target,
                    state: ModelLaneRoutingStageStateKind::Joined,
                    instance_id: None,
                    detail: None,
                });
            }

            if matches!(claim.dispatch_target, ModelLaneRoutingDispatchTarget::Validator | ModelLaneRoutingDispatchTarget::Operator) {
                let authority_lane_id = match launch
                    .as_ref()
                    .and_then(|launch| launch.authority_lane_id.clone())
                {
                    Some(lane_id) => lane_id,
                    None => {
                        let detail = format!("authority stage {} requires a durable ModelLane id", claim.stage_id);
                        execution_store
                            .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                            .await
                            .map_err(|err| SwarmError::LedgerFailed(format!("routing authority failure persistence failed: {err}")))?;
                        return Ok(ModelLaneRoutingStageDispatch {
                            stage_id: claim.stage_id,
                            dispatch_target: claim.dispatch_target,
                            state: ModelLaneRoutingStageStateKind::Failed,
                            instance_id: None,
                            detail: Some(detail),
                        });
                    }
                };
                let model_lane_store = self.inner.model_lane_store.as_ref().ok_or_else(|| {
                    SwarmError::LedgerFailed("routing authority dispatch requires ModelLaneStore".into())
                })?;
                // Captured apart from the read, because the read reports a busy authority only as text.
                let sources = match capture_routing_step_sources_within_lease(
                    routing_lane_store,
                    execution_id,
                    Some(claim.lease_expires_at_unix_ms),
                )
                .await
                {
                    Ok(sources) => sources,
                    Err(error) => {
                        return leave_routing_stage_unsettled(
                            unsettled_stages,
                            routing_lane_store,
                            execution_store,
                            &claim,
                            None,
                            &format!("routing authority lane lookup failed: {error}"),
                        )
                        .await;
                    }
                };
                // One read for the stage, its lanes and its source message, so they cannot differ.
                let read = crate::storage::surreal::resource_authority::with_routing_original_sources(
                    sources,
                    execution_store.transition_snapshot_with_replay(execution_id),
                );
                let (current_execution, projection) = match Box::pin(read).await {
                    Ok(Some(read)) => read,
                    Ok(None) => {
                        return Err(SwarmError::LedgerFailed(format!(
                            "routing execution {execution_id} disappeared"
                        )));
                    }
                    Err(err) => {
                        let detail = format!("routing authority lane lookup failed: {err}");
                        if !routing_read_text_is_definite(&err) {
                            return leave_routing_stage_unsettled(
                                unsettled_stages,
                                routing_lane_store,
                                execution_store,
                                &claim,
                                None,
                                &detail,
                            )
                            .await;
                        }
                        execution_store
                            .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                            .await
                            .map_err(|persist_err| SwarmError::LedgerFailed(format!("{detail}; persistence failed: {persist_err}")))?;
                        return Ok(ModelLaneRoutingStageDispatch {
                            stage_id: claim.stage_id,
                            dispatch_target: claim.dispatch_target,
                            state: ModelLaneRoutingStageStateKind::Failed,
                            instance_id: None,
                            detail: Some(detail),
                        });
                    }
                };
                let expected_kind = match claim.dispatch_target {
                    ModelLaneRoutingDispatchTarget::Validator => super::model_lane::ModelLaneKind::Validator,
                    ModelLaneRoutingDispatchTarget::Operator => super::model_lane::ModelLaneKind::HumanOperator,
                    _ => unreachable!(),
                };
                if projection.lanes.iter().find(|lane| lane.lane_id == authority_lane_id).map(|lane| &lane.kind) != Some(&expected_kind) {
                    let detail = format!("authority lane {authority_lane_id} does not match {:?}", claim.dispatch_target);
                    execution_store
                        .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                        .await
                        .map_err(|err| SwarmError::LedgerFailed(format!("routing authority-kind persistence failed: {err}")))?;
                    return Ok(ModelLaneRoutingStageDispatch {
                        stage_id: claim.stage_id,
                        dispatch_target: claim.dispatch_target,
                        state: ModelLaneRoutingStageStateKind::Failed,
                        instance_id: None,
                        detail: Some(detail),
                    });
                }
                let authority_stage = current_execution.stages.get(&claim.stage_id).ok_or_else(|| {
                    SwarmError::LedgerFailed(format!("authority stage {} disappeared", claim.stage_id))
                })?;
                let source_stage = current_execution
                    .stages
                    .values()
                    .find(|candidate| {
                        candidate.output_ref.as_ref().is_some_and(|output_ref| {
                            authority_stage.input_refs.iter().any(|input_ref| input_ref == output_ref)
                        }) && candidate.lane_id.is_some()
                    })
                    .ok_or_else(|| SwarmError::LedgerFailed(format!(
                        "authority stage {} has no causal predecessor ModelLane output",
                        claim.stage_id
                    )))?;
                let source_lane_id = source_stage.lane_id.clone().expect("checked source lane");
                let source_lane = projection.lanes.iter().find(|lane| lane.lane_id == source_lane_id).ok_or_else(|| {
                    SwarmError::LedgerFailed(format!("authority source lane {source_lane_id} missing"))
                })?;
                let source_message_ref = source_stage.output_message_ref.as_deref().ok_or_else(|| {
                    SwarmError::LedgerFailed(format!(
                        "authority source stage {} has no causal ModelLaneMessage ref",
                        source_stage.stage_id
                    ))
                })?;
                let source_message = projection.messages.iter().find(|message| message.message_id == source_message_ref).ok_or_else(|| {
                    SwarmError::LedgerFailed(format!(
                        "authority source message {source_message_ref} missing"
                    ))
                })?;
                let source_instance_id = parse_routing_model_instance_id(
                    source_stage.instance_id.as_deref().ok_or_else(|| {
                        SwarmError::LedgerFailed(format!(
                            "authority source stage {} has no runtime instance",
                            source_stage.stage_id
                        ))
                    })?,
                )?;
                let source_spawn_generation = self
                    .inner
                    .registry
                    .lock()
                    .expect("registry poisoned")
                    .get(&source_instance_id)
                    .filter(|handle| {
                        handle.routing_attempt.as_ref().is_some_and(|identity| {
                            identity.execution_id == execution_id
                                && identity.stage_id == source_stage.stage_id
                                && identity.attempt == source_stage.attempt
                        })
                    })
                    .map(|handle| handle.spawn_generation);
                let request_message_id = format!(
                    "routing-authority-request:{execution_id}:{}:{}",
                    claim.stage_id, claim.attempt
                );
                let request_message = super::model_lane::NewModelLaneMessage {
                        message_id: request_message_id.clone(),
                        run_id: current_execution.run_id.clone(),
                        trace_id: current_execution.trace_id.clone(),
                        message_span_id: uuid::Uuid::now_v7().to_string(),
                        parent_span_id: Some(current_execution.run_span_id.clone()),
                        linked_span_contexts: vec![source_message.message_span_id.clone()],
                        from_lane_id: source_lane_id,
                        to_lane: super::model_lane::ModelLaneTarget::Lane(authority_lane_id.clone()),
                        routing: Some(super::model_lane::ModelLaneRoutingMetadata {
                            target_role: format!("{:?}", claim.dispatch_target).to_ascii_lowercase(),
                            target_session: authority_lane_id.clone(),
                            correlation_id: format!("routing:{execution_id}:{}", claim.stage_id),
                            requires_ack: true,
                            ack_for: None,
                        }),
                        kind: super::model_lane::ModelLaneMessageKind::Status,
                        payload_ref: source_stage.output_ref.clone().expect("checked predecessor output"),
                        payload_sha256: source_stage.output_sha256.clone().ok_or_else(|| {
                            SwarmError::LedgerFailed("authority predecessor output has no hash".into())
                        })?,
                        event_ledger_stream_id: source_lane.event_ledger_stream_id.clone(),
                        summary: format!("authority request for routing stage {}", claim.stage_id),
                        authority: super::model_lane::ModelLaneAuthority::Advisory,
                        promotion_decision_id: Some(current_execution.selecting_decision_id.clone()),
                        promotion_gate_ref: None,
                        promotion_receipt_ref: None,
                        validator_verdict_ref: None,
                        operator_decision_ref: None,
                        promoted_artifact_ref: None,
                        promoted_artifact_sha256: None,
                        promoted_artifact_version: None,
                        tool_gate_decision_refs: Vec::new(),
                        coordinator_session_id: current_execution.coordinator_session_id.clone(),
                        work_packet_id: Some(current_execution.work_packet_id.clone()),
                        micro_task_id: current_execution.micro_task_id.clone(),
                        task_board_id: Some(current_execution.task_board_id.clone()),
                        owner_session: current_execution.owner_session.clone(),
                        locus_binding: Some(super::model_lane::ModelLaneLocusBinding {
                            work_packet_id: current_execution.work_packet_id.clone(),
                            micro_task_id: current_execution.micro_task_id.clone().ok_or_else(|| {
                                SwarmError::LedgerFailed("authority routing requires micro_task_id".into())
                            })?,
                            task_board_id: Some(current_execution.task_board_id.clone()),
                            coordinator_session_id: current_execution.coordinator_session_id.clone(),
                            session_id: source_lane.session_id.clone(),
                            model_session_id: source_lane.model_session_id.clone(),
                            owner_session: current_execution.owner_session.clone(),
                            locus_binding_ref: current_execution.locus_ref.clone(),
                        }),
                        idempotency_key: format!("routing-authority-request:{execution_id}:{}:{}", claim.stage_id, claim.attempt),
                        replay_order_key: format!("routing/{execution_id}/{}/authority-request/{:04}", claim.stage_id, claim.attempt),
                        replay_after_event_ledger_seq: Some(source_stage.event_ledger_seq),
                        proposal_ref: None,
                        crdt_update_ref: None,
                        crdt_base_snapshot_ref: None,
                        crdt_state_vector: None,
                        crdt_proposal_ref: None,
                        crdt_stale_base_ref: None,
                        failstate_code: None,
                        reason_ref: None,
                        recovery_hint_ref: None,
                        created_at_utc: chrono::Utc::now().to_rfc3339(),
                        diagnostic_payload: serde_json::json!({
                            "schema_id": "hsk.model_lane_routing_authority_request@1",
                            "execution_id": execution_id,
                            "stage_id": claim.stage_id,
                            "attempt": claim.attempt,
                            "fencing_token": claim.fencing_token,
                            "predecessor_message_ref": source_stage.output_message_ref,
                        }),
                    };
                #[cfg(any(test, feature = "test-utils"))]
                let authority_pause = {
                    self.inner
                        .routing_before_authority_request_commit_pause
                        .lock()
                        .expect("routing authority-request pause poisoned")
                        .take()
                };
                #[cfg(any(test, feature = "test-utils"))]
                if let Some((arrived, release)) = authority_pause {
                    arrived.notify_one();
                    release.notified().await;
                }
                let (requested_execution, request_message) = match execution_store
                    .record_authority_request(&claim, authority_lane_id.clone(), request_message)
                    .await
                {
                    Ok(stored) => stored,
                    Err(err) => {
                        if let Some(cancelled) = canonical_cancelled_routing_dispatch(
                            execution_store,
                            &claim,
                            None,
                        )
                        .await
                        .map_err(|snapshot_err| {
                            SwarmError::LedgerFailed(format!(
                                "authority request commit failed ({err}); canonical cancellation reconciliation also failed: {snapshot_err}"
                            ))
                        })? {
                            return Ok(cancelled);
                        }
                        let cleanup = match source_spawn_generation {
                            Some(generation) => {
                                self.cancel_session_generation(
                                    source_instance_id,
                                    generation,
                                    "authority request persistence failed",
                                )
                                .await
                            }
                            None => Ok(()),
                        };
                        return Err(SwarmError::LedgerFailed(match cleanup {
                            Ok(()) | Err(SwarmError::UnknownInstance(_)) => {
                                format!("authority request persistence failed: {err}")
                            }
                            Err(cleanup_err) => format!(
                                "authority request persistence failed: {err}; source cleanup failed: {cleanup_err}"
                            ),
                        }));
                    }
                };
                let completion = match source_spawn_generation {
                    Some(generation) => {
                        self.complete_session_generation(source_instance_id, generation)
                            .await
                    }
                    None => Ok(()),
                };
                // The request is stored, so the stage waits for its authority whatever this gives.
                let source_cleanup_pending = log_cleanup_after_stored_stage(
                    execution_id,
                    source_instance_id,
                    completion,
                )
                .is_some();
                let heartbeat_storage = model_lane_store.surreal_storage().clone();
                // Without the routing sources: they hold the read side of the authority publication
                // lock, which would block every grant and session change for as long as the stage
                // waits. Each heartbeat captures its own and releases them when it ends. One that could
                // not be stored is tried again while the lease lasts; a refused authority ends them.
                let heartbeat_authority = capture_operation_without_routing().ok_or_else(|| {
                    SwarmError::LedgerFailed(
                        "routing authority heartbeat could not capture its operation".into(),
                    )
                })?;
                let heartbeat_store = (*execution_store).clone();
                let heartbeat_lane_store = model_lane_store.clone();
                let mut lease_ends = routing_lease_end(&requested_execution, &claim);
                let heartbeat_claim = claim.clone();
                let heartbeat_lane_id = authority_lane_id.clone();
                let heartbeat_request_message_ref = request_message.message_id.clone();
                tokio::spawn(async move {
                    crate::storage::surreal::with_captured_model_lane_operation(
                        &heartbeat_storage, heartbeat_authority, async move {
                    let mut heartbeat =
                        tokio::time::interval(std::time::Duration::from_secs(10));
                    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        heartbeat.tick().await;
                        let error = match heartbeat_routing_stage(
                            &heartbeat_lane_store,
                            &heartbeat_store,
                            &heartbeat_claim,
                            ModelLaneRoutingStageStateKind::AwaitingAuthority,
                            None,
                            Some(heartbeat_lane_id.clone()),
                            Some(heartbeat_request_message_ref.clone()),
                        )
                        .await
                        {
                            Ok(ends) => {
                                lease_ends = ends;
                                continue;
                            }
                            Err(error) => error,
                        };
                        let ended = match &error {
                            RoutingHeartbeatError::Unknown(_) => false,
                            RoutingHeartbeatError::Refused(_) => true,
                            // The normal end: the stage was acknowledged, cancelled or recovered.
                            RoutingHeartbeatError::Rejected(_) => matches!(
                                routing_claim_is_held(
                                    &heartbeat_lane_store,
                                    &heartbeat_store,
                                    &heartbeat_claim,
                                )
                                .await,
                                Ok(false) | Err(RoutingHeartbeatError::Refused(_))
                            ),
                        };
                        if ended
                            || !routing_lease_allows_retry(lease_ends, Utc::now().timestamp_millis())
                        {
                            tracing::info!(
                                target: "handshake_core::swarm_orchestration",
                                execution_id = %heartbeat_claim.execution_id,
                                stage_id = %heartbeat_claim.stage_id,
                                %error,
                                "the authority heartbeat of a waiting routing stage ended"
                            );
                            break;
                        }
                        heartbeat.reset_after(ROUTING_HEARTBEAT_RETRY);
                    }
                    }).await;
                });
                return Ok(ModelLaneRoutingStageDispatch {
                    stage_id: claim.stage_id,
                    dispatch_target: claim.dispatch_target,
                    state: ModelLaneRoutingStageStateKind::AwaitingAuthority,
                    instance_id: None,
                    detail: Some(if source_cleanup_pending {
                        format!("awaiting typed authority ModelLaneMessage; source {SESSION_CLEANUP_PENDING}")
                    } else {
                        "awaiting typed authority ModelLaneMessage".into()
                    }),
                });
            }

            let launch = match launch {
                Some(launch) => launch,
                None => {
                    let detail = format!("ready model stage {} has no launch contract", claim.stage_id);
                    execution_store
                        .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                        .await
                        .map_err(|err| SwarmError::LedgerFailed(format!("routing missing-launch persistence failed: {err}")))?;
                    return Ok(ModelLaneRoutingStageDispatch {
                        stage_id: claim.stage_id,
                        dispatch_target: claim.dispatch_target,
                        state: ModelLaneRoutingStageStateKind::Failed,
                        instance_id: None,
                        detail: Some(detail),
                    });
                }
            };
            let mut request = match launch.request {
                Some(request) => request,
                None => {
                    let detail = format!("ready model stage {} has no SpawnRequest", claim.stage_id);
                    execution_store
                        .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                        .await
                        .map_err(|err| SwarmError::LedgerFailed(format!("routing missing-spawn persistence failed: {err}")))?;
                    return Ok(ModelLaneRoutingStageDispatch {
                        stage_id: claim.stage_id,
                        dispatch_target: claim.dispatch_target,
                        state: ModelLaneRoutingStageStateKind::Failed,
                        instance_id: None,
                        detail: Some(detail),
                    });
                }
            };
            let mut generate_request = match launch.generate_request {
                Some(request) => request,
                None => {
                    let detail = format!("ready model stage {} has no GenerateRequest", claim.stage_id);
                    execution_store
                        .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                        .await
                        .map_err(|err| SwarmError::LedgerFailed(format!("routing missing-generation persistence failed: {err}")))?;
                    return Ok(ModelLaneRoutingStageDispatch {
                        stage_id: claim.stage_id,
                        dispatch_target: claim.dispatch_target,
                        state: ModelLaneRoutingStageStateKind::Failed,
                        instance_id: None,
                        detail: Some(detail),
                    });
                }
            };
            let provider_matches = match claim.dispatch_target {
                ModelLaneRoutingDispatchTarget::LocalModel => {
                    request.provider.is_none() || request.provider == Some(ProviderKind::Local)
                }
                ModelLaneRoutingDispatchTarget::CloudModel => matches!(
                    request.provider,
                    Some(ProviderKind::ByokCloud | ProviderKind::OfficialCli)
                ),
                _ => false,
            };
            if !provider_matches {
                let detail = format!(
                    "routing stage {} target {:?} does not match provider {:?}",
                    claim.stage_id, claim.dispatch_target, request.provider
                );
                execution_store
                    .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                    .await
                    .map_err(|err| SwarmError::LedgerFailed(format!("routing provider-failure persistence failed: {err}")))?;
                return Ok(ModelLaneRoutingStageDispatch {
                    stage_id: claim.stage_id,
                    dispatch_target: claim.dispatch_target,
                    state: ModelLaneRoutingStageStateKind::Failed,
                    instance_id: None,
                    detail: Some(detail),
                });
            }
            let contract = request.dexterity_launch.as_ref().ok_or_else(|| {
                SwarmError::LedgerFailed(format!(
                    "routing stage {} requires a canonical Dexterity launch contract",
                    claim.stage_id
                ))
            })?;
            if contract.run_id != claim.expected_run_id
                || launch.expected_run_id != claim.expected_run_id
                || contract.lane_id != claim.expected_lane_id
                || launch.expected_lane_id != claim.expected_lane_id
                || launch.expected_provider != claim.expected_provider
                || request.provider != claim.expected_provider
                || launch.expected_model_id != claim.expected_model_id
                || request.instance_id.model_id.to_string() != claim.expected_model_id
                || generate_request.id != request.instance_id.model_id
            {
                let detail = format!(
                    "routing stage {} provider/model/run binding differs from its canonical launch contract",
                    claim.stage_id
                );
                execution_store
                    .record_transition(&claim, ModelLaneRoutingStageStateKind::Failed, None, Some(detail.clone()))
                    .await
                    .map_err(|err| SwarmError::LedgerFailed(format!("routing launch-binding persistence failed: {err}")))?;
                return Ok(ModelLaneRoutingStageDispatch {
                    stage_id: claim.stage_id,
                    dispatch_target: claim.dispatch_target,
                    state: ModelLaneRoutingStageStateKind::Failed,
                    instance_id: None,
                    detail: Some(detail),
                });
            }
            let lane_id = Some(contract.lane_id.clone());
            let contract_run_id = contract.run_id.clone();
            request.routing_attempt = Some(RoutingAttemptIdentity {
                execution_id: claim.execution_id.clone(),
                stage_id: claim.stage_id.clone(),
                attempt: claim.attempt,
            });
            let input_envelope = routing_stage_input(execution_store, &claim)
                .await
                .map_err(|err| SwarmError::LedgerFailed(format!("routing input materialization failed: {err}")))?;
            let output_contract = if claim.stage_id == "cloud-review" {
                "\n\noutput_contract:\nReturn JSON only with verdict set to accept, reject, or promotion_recommended and a review string."
            } else {
                ""
            };
            generate_request.prompt.text = format!(
                "{input_envelope}\n\ncanonical_stage_instruction:\nExecute routing stage {} using only the authoritative payloads above.{output_contract}",
                claim.stage_id
            );
            let launch_intent = execution_store
                .record_transition(
                    &claim,
                    ModelLaneRoutingStageStateKind::InFlight,
                    Some(request.instance_id.to_string()),
                    // `model` is the identity of the planned session, `uses` the model that this launch starts.
                    Some(format!(
                        "launch_intent provider={:?} model={} run={} uses={}; {}",
                        request.provider,
                        request.instance_id.model_id,
                        contract_run_id,
                        super::routing_execution::RoutingStageModel::describe(
                            super::routing_execution::RoutingStageModel::of_request(&request).as_ref()
                        ),
                        if plan_names_models {
                            "the plan names this model"
                        } else {
                            "the plan names no model"
                        }
                    )),
                )
                .await;
            if let Err(error) = &launch_intent {
                if let Some(cancelled) = canonical_cancelled_routing_dispatch(
                    execution_store,
                    &claim,
                    None,
                )
                .await
                .map_err(|snapshot_error| {
                    SwarmError::LedgerFailed(format!(
                        "routing launch intent failed ({error}); cancellation reconciliation also failed: {snapshot_error}"
                    ))
                })? {
                    return Ok(cancelled);
                }
                return Err(SwarmError::LedgerFailed(format!(
                    "routing launch intent failed: {error}"
                )));
            }
            #[cfg(any(test, feature = "test-utils"))]
            let routing_pause = {
                self.inner
                    .routing_after_launch_intent_pause
                    .lock()
                    .expect("routing launch-intent pause poisoned")
                    .take()
            };
            #[cfg(any(test, feature = "test-utils"))]
            if let Some((arrived, release)) = routing_pause {
                arrived.notify_one();
                release.notified().await;
            }
            let launch_lease_ends = launch_intent
                .ok()
                .and_then(|execution| routing_lease_end(&execution, &claim));
            let expected_instance_id = request.instance_id.to_string();
            let routing_parent_session_id = request.parent_session_id.clone();
            // The run exists already, so the stage attaches its lane to it instead of creating one.
            let launch_records = async {
                let run = self
                    .canonical_routing_run(
                        execution_id,
                        &execution_run_id,
                        &selecting_decision_id,
                        initial_input_ref.as_deref(),
                        launch_lease_ends,
                    )
                    .await?;
                let (run_id, lane_id) = (&claim.expected_run_id, &claim.expected_lane_id);
                let lane = read_before_routing_launch("lane", launch_lease_ends, move || {
                    routing_lane_store.routing_stage_lane(run_id, lane_id)
                })
                .await?;
                let generation = routing_launch_generation(lane.as_ref().map(|stored| {
                    (&stored.lane.status, stored.cloud, stored.lane.restart_generation)
                }))?;
                // A restart is saved under the grant of the first launch, so check it before the load.
                let restart_grant = lane.map(|stored| stored.launch_grant);
                if let Some(grant_id) = restart_grant.as_deref() {
                    read_before_routing_launch("lane grant", launch_lease_ends, move || {
                        routing_lane_store.require_lane_launch_grant(lane_id, grant_id)
                    })
                    .await
                    .map_err(|failure| match failure {
                        RoutingRunFailure::Definite(detail) => RoutingRunFailure::Refused(detail),
                        other => other,
                    })?;
                }
                Ok::<_, RoutingRunFailure>((run, generation, restart_grant))
            }
            .await;
            let (launch_run, restart_grant) = match launch_records {
                Ok((run, generation, restart_grant)) => {
                    request
                        .dexterity_launch
                        .as_mut()
                        .expect("routing launch contract validated above")
                        .restart_generation = generation;
                    (run, restart_grant)
                }
                Err(RoutingRunFailure::Refused(detail)) => {
                    return Err(refuse_routing_launch(refused_launches, &claim.stage_id, &detail));
                }
                Err(RoutingRunFailure::Unsettled(detail)) => {
                    return leave_routing_stage_unsettled(
                        unsettled_stages,
                        routing_lane_store,
                        execution_store,
                        &claim,
                        Some(&expected_instance_id),
                        &detail,
                    )
                    .await;
                }
                Err(RoutingRunFailure::Definite(detail)) => {
                    return self
                        .fail_unspawned_routing_stage(
                            execution_store,
                            claim,
                            &expected_instance_id,
                            detail,
                        )
                        .await;
                }
            };
            // Register the in-memory half of the cancellation fence BEFORE the
            // final canonical read. Cancellation marks this exact
            // execution/stage/attempt/instance owner before scanning
            // pending/live maps. The spawn publication below checks that mark
            // under the same mutex, closing the post-read/pre-publication gap.
            let routing_spawn_admission = self.begin_routing_spawn_admission(
                RoutingAttemptIdentity {
                    execution_id: claim.execution_id.clone(),
                    stage_id: claim.stage_id.clone(),
                    attempt: claim.attempt,
                },
                request.instance_id,
            )?;
            if let Some(cancelled) = canonical_cancelled_routing_dispatch(
                execution_store,
                &claim,
                Some(&expected_instance_id),
            )
            .await
            .map_err(|err| {
                SwarmError::LedgerFailed(format!(
                    "routing pre-spawn cancellation reconciliation failed: {err}"
                ))
            })? {
                return Ok(cancelled);
            }
            // Ambient routing sources hold the read side of the authority publication lock, so a launch
            // under them would block every grant and session change until its generation ends. An error
            // and not a `Failed` stage: a failed local attempt would escalate to the cloud stage. Nothing
            // was launched and the stage stays in flight, so a recover without the sources starts it.
            if crate::storage::surreal::resource_authority::current_routing_original_sources().is_some() {
                return Err(SwarmError::LedgerFailed(format!(
                    "routing stage {} was not launched: its caller still holds routing sources, which would block every grant and session change during generation; release them before driving the execution",
                    claim.stage_id
                )));
            }
            if let Err(error) = renew_routing_lease_before_launch(
                routing_lane_store,
                execution_store,
                &claim,
                &expected_instance_id,
                launch_lease_ends,
            )
            .await
            {
                return leave_routing_stage_unsettled(
                    unsettled_stages,
                    routing_lane_store,
                    execution_store,
                    &claim,
                    Some(&expected_instance_id),
                    &format!("routing lease was not renewed before the launch: {error}"),
                )
                .await;
            }
            let spawned = self
                .spawn_session_with_run(request, Some(launch_run), None, restart_grant, None)
                .await;
            // The grant went away during the load. Nothing was generated, and it is refused as above.
            if let (Err(error), Some(detail)) = (&spawned, routing_spawn_admission.refusal()) {
                tracing::warn!(
                    target: "handshake_core::swarm_orchestration",
                    execution_id = %claim.execution_id,
                    stage_id = %claim.stage_id,
                    %error,
                    "the lane of a launched routing stage was refused"
                );
                return Err(refuse_routing_launch(refused_launches, &claim.stage_id, &detail));
            }
            let (instance_id, spawn_generation) = match spawned {
                Ok(spawned) => spawned,
                // A drain refuses the start or cancels the load. The stage did not fail: `Failed` would end the
                // execution or start its cloud stage at the next request.
                Err(err)
                    if routing_spawn_admission.is_unsettled()
                        || self.inner.spawn_admission_closed.load(Ordering::SeqCst) =>
                {
                    return leave_routing_stage_unsettled(
                        unsettled_stages,
                        routing_lane_store,
                        execution_store,
                        &claim,
                        Some(&expected_instance_id),
                        &err.to_string(),
                    )
                    .await;
                }
                Err(err) => {
                    return self
                        .fail_unspawned_routing_stage(
                            execution_store,
                            claim,
                            &expected_instance_id,
                            err.to_string(),
                        )
                        .await;
                }
            };
            let persisted_instance_id = instance_id.to_string();
            let in_flight = execution_store
                .record_transition(
                    &claim,
                    ModelLaneRoutingStageStateKind::InFlight,
                    Some(persisted_instance_id.clone()),
                    None,
                )
                .await;
            if let Err(err) = &in_flight {
                let cleanup = self
                    .cancel_session_generation(
                        instance_id,
                        spawn_generation,
                        "routing in-flight persistence rejected after spawn",
                    )
                    .await;
                let cancelled = canonical_cancelled_routing_dispatch(
                    execution_store,
                    &claim,
                    Some(&persisted_instance_id),
                )
                .await
                .map_err(|snapshot_err| {
                    SwarmError::LedgerFailed(format!(
                        "routing in-flight transition failed after spawned session cleanup ({err}); canonical cancellation reconciliation also failed: {snapshot_err}"
                    ))
                })?;
                if let Some(cancelled) = cancelled {
                    log_cleanup_after_stored_stage(execution_id, instance_id, cleanup);
                    return Ok(cancelled);
                }
                return Err(SwarmError::LedgerFailed(match cleanup {
                    Ok(()) => format!(
                        "routing in-flight transition failed after spawned session cleanup: {err}"
                    ),
                    Err(cleanup_err) => format!(
                        "routing in-flight transition failed ({err}); spawned session cleanup also failed: {cleanup_err}"
                    ),
                }));
            }
            let mut lease_ends = in_flight
                .ok()
                .and_then(|execution| routing_lease_end(&execution, &claim));
            // Reads the answer at the end, when the session may already be gone.
            let runtime = self
                .inner
                .registry
                .lock()
                .expect("registry poisoned")
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .map(|handle| Arc::clone(&handle.runtime));
            // The limits may have changed since this session was launched.
            let limits = Box::pin(self.effective_budget()).await;
            let mut stream = match limits.and_then(|_| {
                self.generate_session_managed_generation(
                    instance_id,
                    spawn_generation,
                    generate_request,
                    routing_parent_session_id,
                    persisted_instance_id.clone(),
                )
            }) {
                Ok(stream) => stream,
                Err(error) => {
                    // Nothing else ends this session.
                    let cleanup = self
                        .cancel_session_generation(
                            instance_id,
                            spawn_generation,
                            "routing generation could not start",
                        )
                        .await;
                    log_cleanup_after_stored_stage(execution_id, instance_id, cleanup);
                    return Err(error);
                }
            };
            let mut output = String::new();
            // The first one counts: a cancel that comes after a finished output does not undo it.
            let mut finish_reason = None;
            let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(10));
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let token = tokio::select! {
                    _ = heartbeat.tick() => {
                        let error = match heartbeat_routing_stage(
                            routing_lane_store,
                            execution_store,
                            &claim,
                            ModelLaneRoutingStageStateKind::InFlight,
                            Some(persisted_instance_id.clone()),
                            None,
                            None,
                        )
                        .await
                        {
                            Ok(ends) => {
                                lease_ends = ends;
                                continue;
                            }
                            Err(RoutingHeartbeatError::Unknown(_))
                                if routing_lease_allows_retry(
                                    lease_ends,
                                    Utc::now().timestamp_millis(),
                                ) =>
                            {
                                heartbeat.reset_after(ROUTING_HEARTBEAT_RETRY);
                                continue;
                            }
                            Err(error) => error,
                        };
                        let reconciled = reconcile_failed_routing_heartbeat(
                            routing_lane_store,
                            execution_store,
                            &claim,
                            Some(&persisted_instance_id),
                        )
                        .await;
                        // The write failed, but nothing shows that the claim is lost.
                        if matches!(error, RoutingHeartbeatError::Rejected(_))
                            && matches!(
                                reconciled,
                                Ok(None) | Err(RoutingHeartbeatError::Unknown(_))
                            )
                            && routing_lease_allows_retry(lease_ends, Utc::now().timestamp_millis())
                        {
                            heartbeat.reset_after(ROUTING_HEARTBEAT_RETRY);
                            continue;
                        }
                        let mut detail = format!("routing heartbeat failed: {error}");
                        match reconciled {
                            Ok(Some(cancelled)) => return Ok(cancelled),
                            Ok(None) => {}
                            Err(error) => detail.push_str(&format!(
                                "; canonical reconciliation also failed: {error}"
                            )),
                        }
                        // The output of this worker can no longer be stored. The generation names its
                        // exact session, so a replacement under the same instance id is not touched.
                        let cleanup = self
                            .cancel_session_generation(
                                instance_id,
                                spawn_generation,
                                "routing claim heartbeat rejected for current worker",
                            )
                            .await;
                        if let Err(error) = cleanup {
                            detail.push_str(&format!("; session cleanup also failed: {error}"));
                        }
                        mark_routing_stage_unsettled(unsettled_stages, &claim.stage_id);
                        return Err(SwarmError::LedgerFailed(detail));
                    }
                    token = stream.next() => token,
                };
                let token = match token {
                    Some(token) => token,
                    // A runtime can report a cancel or its own failure with a last token and a normal end of its
                    // stream. The text before it is cut off, so it is no output, whoever cancelled.
                    None => {
                        let ended = |detail: &str| {
                            Err(crate::model_runtime::ModelRuntimeError::GenerateError(detail.into()))
                        };
                        let answer = match (finish_reason, &runtime) {
                            (Some(crate::model_runtime::FinishReason::Cancelled), _) => ended("generation was cancelled"),
                            (Some(crate::model_runtime::FinishReason::Error), _) => ended("generation ended with an error"),
                            // The stream of an official CLI can be its event log. Only the answer is stored.
                            (_, Some(runtime)) => runtime.answer_from_output(std::mem::take(&mut output)),
                            (_, None) => ended("the session was gone before its generation"),
                        };
                        match answer {
                            Ok(answer) => {
                                output = answer;
                                break;
                            }
                            Err(error) => Err(error),
                        }
                    }
                };
                match token {
                    Ok(token) => {
                        output.push_str(&token.text);
                        finish_reason = finish_reason.or(token.finish_reason);
                    }
                    Err(err) => {
                        let detail = err.to_string();
                        // The model may have finished: the store of its terminal event was delayed. Or a drain
                        // ended the generation, which is no failure of the stage either.
                        if routing_generation_ended_on_store_delay(&err)
                            || self.inner.spawn_admission_closed.load(Ordering::SeqCst)
                        {
                            let cleanup = self
                                .cancel_session_generation(instance_id, spawn_generation, &detail)
                                .await;
                            log_cleanup_after_stored_stage(execution_id, instance_id, cleanup);
                            return leave_routing_stage_unsettled(
                                unsettled_stages,
                                routing_lane_store,
                                execution_store,
                                &claim,
                                Some(&persisted_instance_id),
                                &detail,
                            )
                            .await;
                        }
                        let failed_transition = execution_store
                            .record_transition(
                                &claim,
                                ModelLaneRoutingStageStateKind::Failed,
                                Some(persisted_instance_id.clone()),
                                Some(detail.clone()),
                            )
                            .await;
                        if let Err(persist_err) = failed_transition {
                            // Authoritative cancellation clears the stage
                            // lease/fence before it signals the live stream. The
                            // resulting cancellation error reaches this worker
                            // with an intentionally stale claim. Accept only the
                            // exact cancelled stage attempt and instance; every
                            // other stale-claim or persistence error remains hard.
                            let cancelled = canonical_cancelled_routing_dispatch(
                                execution_store,
                                &claim,
                                Some(&persisted_instance_id),
                            )
                            .await;
                            let mut failure = format!(
                                "routing generation failed ({detail}) and persistence failed: {persist_err}"
                            );
                            match cancelled {
                                Ok(Some(cancelled)) => return Ok(cancelled),
                                Ok(None) => {}
                                Err(error) => failure.push_str(&format!(
                                    "; canonical cancellation reconciliation also failed: {error}"
                                )),
                            }
                            // Nothing else ends this session when the login was withdrawn.
                            let cleanup = self
                                .cancel_session_generation(instance_id, spawn_generation, &detail)
                                .await;
                            if let Err(error) = cleanup {
                                failure.push_str(&format!("; session cleanup also failed: {error}"));
                            }
                            return Err(SwarmError::LedgerFailed(failure));
                        }
                        let cleanup = self
                            .cancel_session_generation(instance_id, spawn_generation, &detail)
                            .await;
                        log_cleanup_after_stored_stage(execution_id, instance_id, cleanup);
                        return Ok(ModelLaneRoutingStageDispatch {
                            stage_id: claim.stage_id,
                            dispatch_target: claim.dispatch_target,
                            state: ModelLaneRoutingStageStateKind::Failed,
                            instance_id: Some(persisted_instance_id),
                            detail: Some(detail),
                        });
                    }
                }
            }
            #[cfg(any(test, feature = "test-utils"))]
            let inject_output_failure = self
                .inner
                .fail_next_routing_output_persistence
                .swap(false, Ordering::SeqCst);
            #[cfg(not(any(test, feature = "test-utils")))]
            let inject_output_failure = false;
            let output_persistence = if inject_output_failure {
                Err("injected routing output persistence failure".to_string())
            } else {
                execution_store
                    .record_generated_output(
                        &claim,
                        ModelLaneRoutingStageStateKind::Succeeded,
                        Some(persisted_instance_id.clone()),
                        lane_id,
                        output,
                        None,
                    )
                    .await
            };
            let completed_execution = match output_persistence {
                Ok(execution) => execution,
                Err(persist_err) => {
                    let cleanup = self
                        .cancel_session_generation(
                            instance_id,
                            spawn_generation,
                            "routing output persistence rejected",
                        )
                        .await;
                    let cancelled = canonical_cancelled_routing_dispatch(
                        execution_store,
                        &claim,
                        Some(&persisted_instance_id),
                    )
                    .await
                    .map_err(|snapshot_err| {
                        SwarmError::LedgerFailed(format!(
                            "routing output persistence failed ({persist_err}); canonical cancellation reconciliation also failed: {snapshot_err}"
                        ))
                    })?;
                    if let Some(cancelled) = cancelled {
                        log_cleanup_after_stored_stage(execution_id, instance_id, cleanup);
                        return Ok(cancelled);
                    }
                    cleanup.map_err(|cleanup_err| {
                        SwarmError::LedgerFailed(format!(
                            "routing output persistence failed ({persist_err}); exact spawned-session cleanup also failed: {cleanup_err}"
                        ))
                    })?;
                    return Err(SwarmError::LedgerFailed(format!(
                        "routing output persistence failed: {persist_err}"
                    )));
                }
            };
            let has_authority_successor = completed_execution
                .canonical_graph
                .get("stages")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|stages| {
                    stages.iter().any(|candidate| {
                        matches!(
                            candidate.get("target").and_then(serde_json::Value::as_str),
                            Some("validator" | "operator")
                        ) && candidate
                            .get("depends_on")
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|dependencies| {
                                dependencies.iter().any(|dependency| {
                                    dependency.as_str() == Some(claim.stage_id.as_str())
                                })
                            })
                    })
                });
            if !has_authority_successor {
                let completion = self
                    .complete_session_generation(instance_id, spawn_generation)
                    .await;
                log_cleanup_after_stored_stage(execution_id, instance_id, completion);
            }
            Ok(ModelLaneRoutingStageDispatch {
                stage_id: claim.stage_id,
                dispatch_target: claim.dispatch_target,
                state: ModelLaneRoutingStageStateKind::Succeeded,
                instance_id: Some(persisted_instance_id),
                detail: None,
            })
                    }
                    .await;
                    (origin_claim, result)
                }
            })
            .collect();

        let mut dispatched = Vec::new();
        // Results that completed WHILE we were awaiting sibling cancellation.
        // They must be queued rather than dropped: a completed dispatch is
        // durable state the caller still has to see.
        let mut queued: std::collections::VecDeque<(
            super::routing_execution::ModelLaneRoutingStageClaim,
            SwarmResult<super::routing_execution::ModelLaneRoutingStageDispatch>,
        )> = std::collections::VecDeque::new();
        // The first error of each kind. A refusal says why the execution ends, so it is returned first.
        let mut kept_error = None;
        let mut refused_error = None;
        let mut refusal_not_stored = false;
        loop {
            let (origin_claim, result) = match queued.pop_front() {
                Some(result) => result,
                None => match pending.next().await {
                    Some(result) => result,
                    None => break,
                },
            };
            let refused = refused_launches
                .lock()
                .expect("refused routing launches poisoned")
                .remove(&origin_claim.stage_id);
            let dispatch = match result {
                Ok(dispatch) => dispatch,
                // Neither `Failed` nor `Cancelled` is stored for an error that settles no stage: the stage
                // stays in flight, and a recover can schedule it again once its lease has ended. The other
                // stages of this wave run to their end, because a stopped one would store `Failed` itself.
                // Known limit: a new attempt of an authority stage sends a new request, which is refused
                // once the lane of its source stage has ended. Its last attempt then fails the execution.
                Err(err) => {
                    let delayed = routing_error_text_is_inconclusive(&err.to_string())
                        || unsettled_stages
                            .lock()
                            .expect("unsettled routing stages poisoned")
                            .contains(&origin_claim.stage_id);
                    #[cfg(any(test, feature = "test-utils"))]
                    if refused.is_some() || !delayed {
                        let routing_pause = self
                            .inner
                            .routing_before_dispatch_error_cleanup_pause
                            .lock()
                            .expect("routing dispatch-error pause poisoned")
                            .take();
                        if let Some((arrived, release)) = routing_pause {
                            arrived.notify_one();
                            release.notified().await;
                        }
                    }
                    if let Some(reason) = refused {
                        // No later attempt can launch this lane either, so the execution ends with that
                        // reason. A lease that ran out during the load does not change it, and the
                        // cancel needs no lease. When the end cannot be stored, the next recover meets
                        // the refusal again.
                        let end = async {
                            let snapshot = execution_store
                                .transition_snapshot(execution_id)
                                .await
                                .map_err(|error| {
                                    SwarmError::LedgerFailed(format!(
                                        "originating-claim verification failed: {error}"
                                    ))
                                })?;
                            let origin = snapshot
                                .as_ref()
                                .and_then(|execution| execution.stages.get(&origin_claim.stage_id))
                                .map_or(RoutingOriginClaim::Gone, |stage| {
                                    routing_origin_claim(
                                        &origin_claim,
                                        stage.attempt,
                                        stage.fencing_token.as_deref(),
                                        stage.lease_owner.as_deref(),
                                        stage.lease_expires_at_unix_ms,
                                        Utc::now().timestamp_millis(),
                                    )
                                });
                            if origin != RoutingOriginClaim::Gone {
                                // Only an end that is not stored is an error here. A cleanup that failed
                                // after it is logged.
                                self.cancel_stored_execution(execution_id, reason).await?;
                            }
                            Ok::<_, SwarmError>(())
                        };
                        let ended =
                            drive_routing_stages_during(&mut pending, &mut queued, Box::pin(end))
                                .await;
                        if let Err(error) = ended {
                            tracing::warn!(
                                target: "handshake_core::swarm_orchestration",
                                %execution_id,
                                stage_id = %origin_claim.stage_id,
                                %error,
                                "a refused routing launch could not end its execution"
                            );
                            refusal_not_stored = true;
                        }
                        refused_error.get_or_insert(err);
                        continue;
                    }
                    // A recover replaces the detail of the stage, so the reason is kept here.
                    tracing::warn!(
                        target: "handshake_core::swarm_orchestration",
                        %execution_id,
                        stage_id = %origin_claim.stage_id,
                        attempt = origin_claim.attempt,
                        error = %err,
                        "a routing stage ended with an error that does not settle it"
                    );
                    if !delayed
                        && matches!(
                            origin_claim.dispatch_target,
                            ModelLaneRoutingDispatchTarget::Validator
                                | ModelLaneRoutingDispatchTarget::Operator
                        )
                    {
                        // Only its source stage can still have a session: it has generated, and waited
                        // for the authority request.
                        self.end_routing_sessions_without_worker(
                            execution_id,
                            "the authority stage of this session ended with an error",
                            None,
                        )
                        .await;
                    }
                    kept_error.get_or_insert(err);
                    continue;
                }
            };
            if dispatch.state == ModelLaneRoutingStageStateKind::Failed {
                let cancelled = self
                    .cancel_siblings_while_driving(
                        &mut pending,
                        &mut queued,
                        execution_id,
                        Some(&dispatch.stage_id),
                        "routing sibling failed; immediate terminal cleanup",
                    )
                    .await;
                if let Err(error) = cancelled {
                    tracing::warn!(
                        target: "handshake_core::swarm_orchestration",
                        %execution_id,
                        stage_id = %dispatch.stage_id,
                        %error,
                        "the siblings of a failed routing stage were not all stored as cancelled"
                    );
                    kept_error.get_or_insert(error);
                }
            }
            dispatched.push(dispatch);
        }
        // The end can have been stored although it was reported as failed. A sibling that then finds
        // itself cancelled leaves its session to the cancel. No stage of this wave runs any more here.
        if refusal_not_stored {
            self.end_routing_sessions_without_worker(
                execution_id,
                "a refused routing launch could not end its execution",
                Some(&wave),
            )
            .await;
        }
        if let Some(err) = refused_error.or(kept_error) {
            return Err(err);
        }
        let execution = execution_store
            .transition_snapshot(execution_id)
            .await
            .map_err(|err| SwarmError::LedgerFailed(format!("routing snapshot failed: {err}")))?
            .ok_or_else(|| {
                SwarmError::LedgerFailed(format!(
                    "routing execution {execution_id} disappeared after dispatch"
                ))
            })?;
        self.mark_pending_stage_cleanups(execution_id, &mut dispatched);
        Ok(super::routing_execution::ModelLaneRoutingDispatchBatch {
            execution,
            dispatched,
            cleanup_pending_instance_ids: self.pending_cleanup_instance_ids(execution_id),
        })
    }

    /// The registered sessions of an execution whose cleanup is not finished, whether it waits for a retry or a
    /// caller is trying it at this moment.
    fn pending_cleanup_instance_ids(&self, execution_id: &str) -> Vec<String> {
        let mut pending: Vec<String> = self
            .open_routing_cleanups(execution_id)
            .into_iter()
            .map(|(instance_id, _, _)| instance_id.to_string())
            .collect();
        pending.sort();
        pending
    }

    /// Session, spawn generation, and whether a caller is trying the cleanup at this moment.
    fn open_routing_cleanups(&self, execution_id: &str) -> Vec<(ModelInstanceId, u64, bool)> {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|handle| {
                handle
                    .routing_attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.execution_id == execution_id)
            })
            .filter_map(|handle| {
                let cleanup = handle.cleanup.as_ref()?;
                Some((
                    handle.instance_id,
                    handle.spawn_generation,
                    cleanup.in_progress,
                ))
            })
            .collect()
    }

    /// Notes in the detail of every returned stage whose session has a cleanup that failed and waits
    /// for a retry. The stage outcome is stored and stays.
    fn mark_pending_stage_cleanups(
        &self,
        execution_id: &str,
        dispatched: &mut [super::routing_execution::ModelLaneRoutingStageDispatch],
    ) {
        let registry = self.inner.registry.lock().expect("registry poisoned");
        for dispatch in dispatched {
            let pending = registry.values().any(|handle| {
                handle.routing_attempt.as_ref().is_some_and(|attempt| {
                    attempt.execution_id == execution_id && attempt.stage_id == dispatch.stage_id
                }) && handle
                    .cleanup
                    .as_ref()
                    .is_some_and(|cleanup| !cleanup.in_progress)
            });
            if pending {
                dispatch.detail = Some(match dispatch.detail.take() {
                    Some(detail) => format!("{detail}; {SESSION_CLEANUP_PENDING}"),
                    None => SESSION_CLEANUP_PENDING.to_owned(),
                });
            }
        }
    }

    /// The run that `execution_id` was selected for, read under the caller's own operation. A delayed
    /// read is tried again while the lease leaves room.
    async fn canonical_routing_run(
        &self,
        execution_id: &str,
        run_id: &str,
        selecting_decision_id: &str,
        initial_input_ref: Option<&str>,
        lease_ends_at_unix_ms: Option<u64>,
    ) -> Result<ModelLaneRunRecord, RoutingRunFailure> {
        let definite = |detail: &str| RoutingRunFailure::Definite(detail.to_owned());
        let store = self
            .inner
            .model_lane_store
            .as_ref()
            .ok_or_else(|| definite("routing launch requires ModelLaneStore"))?;
        let input_ref = initial_input_ref
            .ok_or_else(|| definite("routing launch execution has no canonical initial input"))?;
        read_before_routing_launch("run", lease_ends_at_unix_ms, move || {
            store.routing_launch_run(run_id, execution_id, selecting_decision_id, input_ref)
        })
        .await
        .map(|(run, _launch_plan)| run)
    }

    /// Stores a stage as `Failed` that never got a session. A cancellation that was stored first wins.
    async fn fail_unspawned_routing_stage(
        &self,
        execution_store: &super::routing_execution::ModelLaneRoutingExecutionStore,
        claim: super::routing_execution::ModelLaneRoutingStageClaim,
        expected_instance_id: &str,
        detail: String,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingStageDispatch> {
        use super::routing_execution::{
            ModelLaneRoutingStageDispatch, ModelLaneRoutingStageStateKind,
        };
        let failed_transition = execution_store.record_transition(
            &claim,
            ModelLaneRoutingStageStateKind::Failed,
            None,
            Some(detail.clone()),
        );
        if let Err(persist_err) = Box::pin(failed_transition).await {
            let cancelled = canonical_cancelled_routing_dispatch(
                execution_store,
                &claim,
                Some(expected_instance_id),
            )
            .await
            .map_err(|snapshot_err| {
                SwarmError::LedgerFailed(format!(
                    "routing spawn failed ({detail}) and persistence failed: {persist_err}; canonical cancellation reconciliation also failed: {snapshot_err}"
                ))
            })?;
            if let Some(cancelled) = cancelled {
                return Ok(cancelled);
            }
            return Err(SwarmError::LedgerFailed(format!(
                "routing spawn failed ({detail}) and persistence failed: {persist_err}"
            )));
        }
        Ok(ModelLaneRoutingStageDispatch {
            stage_id: claim.stage_id,
            dispatch_target: claim.dispatch_target,
            state: ModelLaneRoutingStageStateKind::Failed,
            instance_id: None,
            detail: Some(detail),
        })
    }

    /// Ends the live sessions of an execution, or only those of the given stage attempts. Only for stages
    /// that no worker drives any more: a worker whose session is ended here would store its stage as
    /// `Failed`.
    async fn end_routing_sessions_without_worker(
        &self,
        execution_id: &str,
        reason: &str,
        attempts: Option<&[(String, u32)]>,
    ) {
        let sessions: Vec<(ModelInstanceId, u64)> = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|handle| {
                handle.routing_attempt.as_ref().is_some_and(|identity| {
                    identity.execution_id == execution_id
                        && attempts.is_none_or(|attempts| {
                            attempts.iter().any(|(stage_id, attempt)| {
                                *stage_id == identity.stage_id && *attempt == identity.attempt
                            })
                        })
                })
            })
            .map(|handle| (handle.instance_id, handle.spawn_generation))
            .collect();
        for (instance_id, generation) in sessions {
            let cleanup = self
                .cancel_session_generation(instance_id, generation, reason)
                .await;
            log_cleanup_after_stored_stage(execution_id, instance_id, cleanup);
        }
    }

    async fn cancel_siblings_while_driving<S>(
        &self,
        pending: &mut S,
        queued: &mut std::collections::VecDeque<(
            super::routing_execution::ModelLaneRoutingStageClaim,
            SwarmResult<super::routing_execution::ModelLaneRoutingStageDispatch>,
        )>,
        execution_id: &str,
        except_stage_id: Option<&str>,
        reason: &str,
    ) -> SwarmResult<()>
    where
        S: futures::Stream<
                Item = (
                    super::routing_execution::ModelLaneRoutingStageClaim,
                    SwarmResult<super::routing_execution::ModelLaneRoutingStageDispatch>,
                ),
            > + Unpin,
    {
        let cancel = self.cancel_active_routing_siblings(execution_id, except_stage_id, reason);
        drive_routing_stages_during(pending, queued, Box::pin(cancel)).await
    }

    async fn cancel_active_routing_siblings(
        &self,
        execution_id: &str,
        except_stage_id: Option<&str>,
        reason: &str,
    ) -> SwarmResult<()> {
        use super::routing_execution::{
            ModelLaneRoutingStageClaim, ModelLaneRoutingStageStateKind,
        };
        let store = self.inner.routing_execution_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "production routing requires a scoped ModelLane routing executor".into(),
            )
        })?;
        // Discover local authority independently of the durable Surreal path. If the
        // projection read or a stage transition fails, every exact routing
        // incarnation still has to receive its local cancellation fence.
        let live_targets: Vec<(
            ModelInstanceId,
            u64,
            CancellationToken,
            Arc<dyn crate::model_runtime::ModelRuntime>,
        )> = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|handle| {
                handle.routing_attempt.as_ref().is_some_and(|identity| {
                    identity.execution_id == execution_id
                        && except_stage_id != Some(identity.stage_id.as_str())
                })
            })
            .map(|handle| {
                (
                    handle.instance_id,
                    handle.spawn_generation,
                    handle.cancel.clone(),
                    Arc::clone(&handle.runtime),
                )
            })
            .collect();
        let pending_targets: Vec<CancellationToken> = self
            .inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned")
            .values()
            .filter(|pending| {
                pending.routing_attempt.as_ref().is_some_and(|identity| {
                    identity.execution_id == execution_id
                        && except_stage_id != Some(identity.stage_id.as_str())
                })
            })
            .map(|pending| pending.cancel.clone())
            .collect();

        let mut errors = Vec::new();
        let active: Vec<_> = match store.transition_snapshot(execution_id).await {
            Ok(Some(execution)) => execution
                .stages
                .values()
                .filter(|stage| except_stage_id != Some(stage.stage_id.as_str()))
                .filter(|stage| {
                    matches!(
                        stage.state,
                        ModelLaneRoutingStageStateKind::Claimed
                            | ModelLaneRoutingStageStateKind::InFlight
                            | ModelLaneRoutingStageStateKind::AwaitingAuthority
                    )
                })
                .cloned()
                .collect(),
            Ok(None) => {
                errors.push(format!(
                    "routing execution {execution_id} disappeared during sibling cancellation"
                ));
                Vec::new()
            }
            Err(error) => {
                errors.push(format!(
                    "routing sibling-cancellation snapshot failed: {error}"
                ));
                Vec::new()
            }
        };

        // Make the durable stage cancellation authoritative before its stream
        // observes a cancellation error. Otherwise the worker can win a
        // Cancelled-vs-Failed race with the same claim. No runtime teardown is
        // awaited until every target has crossed this durable fence.
        for stage in active {
            let (Some(fencing_token), Some(lease_owner), Some(lease_expires_at_unix_ms)) = (
                stage.fencing_token.clone(),
                stage.lease_owner.clone(),
                stage.lease_expires_at_unix_ms,
            ) else {
                errors.push(format!(
                    "active routing stage {} has incomplete claim authority",
                    stage.stage_id
                ));
                continue;
            };
            let claim = ModelLaneRoutingStageClaim {
                execution_id: execution_id.to_string(),
                stage_id: stage.stage_id.clone(),
                attempt: stage.attempt,
                fencing_token,
                lease_owner,
                lease_expires_at_unix_ms,
                dispatch_target: stage.dispatch_target,
                expected_run_id: stage.expected_run_id.clone(),
                expected_lane_id: stage.expected_lane_id.clone(),
                expected_model_id: stage.expected_model_id.clone(),
                expected_provider: stage.expected_provider,
            };
            #[cfg(any(test, feature = "test-utils"))]
            let inject_persistence_failure = self
                .inner
                .fail_next_sibling_cancellation_persistence
                .swap(false, Ordering::SeqCst);
            #[cfg(not(any(test, feature = "test-utils")))]
            let inject_persistence_failure = false;
            let transition = if inject_persistence_failure {
                Err("injected sibling cancellation persistence failure".to_string())
            } else {
                store
                    .record_transition(
                        &claim,
                        ModelLaneRoutingStageStateKind::Cancelled,
                        stage.instance_id.clone(),
                        Some(reason.to_string()),
                    )
                    .await
                    .map(|_| ())
            };
            if let Err(error) = transition {
                errors.push(format!(
                    "routing sibling cancellation persistence failed for {} attempt {}: {error}",
                    stage.stage_id, stage.attempt
                ));
            }
        }

        // Fence all live and pending siblings before awaiting the first one's
        // teardown, so a slow cleanup owner cannot leave later siblings running.
        for (_, _, cancel, runtime) in &live_targets {
            cancel.cancel();
            runtime.cancel(cancel.clone());
        }
        for cancel in pending_targets {
            cancel.cancel();
        }
        for (instance_id, generation, _, _) in live_targets {
            let cleanup = self
                .cancel_session_generation(instance_id, generation, reason)
                .await;
            log_cleanup_after_stored_stage(execution_id, instance_id, cleanup);
        }
        if !errors.is_empty() {
            return Err(SwarmError::LedgerFailed(errors.join(" | ")));
        }
        Ok(())
    }

    pub async fn execute_routing_wave(
        &self,
        execution_id: &str,
        selecting_decision_id: &str,
        authority: &super::routing::ModelLaneRoutingAuthority,
        context: super::routing_execution::ModelLaneRoutingExecutionContext,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
        let store = self.inner.routing_execution_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "production routing requires a scoped embedded-Surreal ModelLaneStore".into(),
            )
        })?;
        store
            .begin_execution(execution_id, selecting_decision_id, authority, context)
            .await
            .map_err(|err| SwarmError::LedgerFailed(format!("routing start failed: {err}")))?;
        self.dispatch_ready_routing_stages(execution_id, launches)
            .await
    }

    pub async fn execute_routing_lifecycle(
        &self,
        execution_id: &str,
        selecting_decision_id: &str,
        authority: &super::routing::ModelLaneRoutingAuthority,
        context: super::routing_execution::ModelLaneRoutingExecutionContext,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
        self.begin_routing_lifecycle(execution_id, selecting_decision_id, authority, context).await?;
        self.drive_routing_lifecycle(execution_id, launches).await
    }

    pub(crate) async fn begin_routing_lifecycle(
        &self, execution_id: &str, selecting_decision_id: &str,
        authority: &super::routing::ModelLaneRoutingAuthority,
        context: super::routing_execution::ModelLaneRoutingExecutionContext,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingExecutionState> {
        let store = self.inner.routing_execution_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "production routing requires a scoped embedded-Surreal ModelLaneStore".into(),
            )
        })?;
        let execution = store
            .begin_execution(execution_id, selecting_decision_id, authority, context)
            .await
            .map_err(|err| SwarmError::LedgerFailed(format!("routing start failed: {err}")))?;
        Ok(execution)
    }

    async fn drive_routing_lifecycle(
        &self,
        execution_id: &str,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
        self.retry_session_cleanups_for_routing(execution_id, &launches)
            .await?;
        let first =
            Box::pin(self.dispatch_ready_routing_stages(execution_id, launches.clone())).await?;
        self.drive_routing_waves(execution_id, launches, first).await
    }

    /// Recovers the execution and then runs every later wave of its graph. The answer names the stages of all
    /// waves in order. Every wave captures its authority anew.
    pub(crate) async fn recover_and_drive_routing_execution(
        &self,
        execution_id: &str,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
        let first =
            Box::pin(self.recover_routing_execution(execution_id, launches.clone())).await?;
        self.drive_routing_waves(execution_id, launches, first).await
    }

    /// Goes on after the wave `batch` until the execution waits for an authority or has ended, or until a wave
    /// claims no stage. A stage that another caller runs is not claimed, so it ends the loop as well.
    async fn drive_routing_waves(
        &self,
        execution_id: &str,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
        mut batch: super::routing_execution::ModelLaneRoutingDispatchBatch,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
        use super::routing_execution::ModelLaneRoutingExecutionStatus;
        let mut dispatched = Vec::new();
        loop {
            let made_progress = !batch.dispatched.is_empty();
            dispatched.append(&mut batch.dispatched);
            if matches!(
                batch.execution.status,
                ModelLaneRoutingExecutionStatus::AwaitingAuthority
                    | ModelLaneRoutingExecutionStatus::Succeeded
                    | ModelLaneRoutingExecutionStatus::Failed
                    | ModelLaneRoutingExecutionStatus::Cancelled
            ) || !made_progress
            {
                batch.dispatched = dispatched;
                return Ok(batch);
            }
            batch = Box::pin(self.dispatch_ready_routing_stages(execution_id, launches.clone()))
                .await?;
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_routing_ack_continuation_failure_for_test(&self, execution_id: &str, stage_id: &str, message_id: &str) {
        assert!(!execution_id.is_empty() && !stage_id.is_empty() && !message_id.is_empty());
        *self.inner.routing_ack_continuation_failure.lock().expect("routing ACK fault state poisoned") =
            Some((execution_id.to_owned(), stage_id.to_owned(), message_id.to_owned()));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn clear_routing_ack_continuation_failure_for_test(&self) {
        self.inner.routing_ack_continuation_failure.lock().expect("routing ACK fault state poisoned").take();
    }

    /// Inject a one-shot final service validation failure only after the real
    /// ACK commit and coordinator resume both succeeded. No authority is changed.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_routing_ack_service_validation_failure_for_test(&self, execution_id: &str, stage_id: &str, message_id: &str) {
        assert!(!execution_id.is_empty() && !stage_id.is_empty() && !message_id.is_empty());
        *self.inner.routing_ack_service_validation_failure.lock().expect("routing ACK service fault state poisoned") =
            Some((execution_id.to_owned(), stage_id.to_owned(), message_id.to_owned()));
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn clear_routing_ack_service_validation_failure_for_test(&self) {
        self.inner.routing_ack_service_validation_failure.lock().expect("routing ACK service fault state poisoned").take();
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn take_routing_ack_service_validation_failure_for_test(&self, execution_id: &str, stage_id: &str, message_id: &str) -> bool {
        let mut fault = self.inner.routing_ack_service_validation_failure.lock().expect("routing ACK service fault state poisoned");
        if fault.as_ref().is_some_and(|(execution, stage, message)|
            execution == execution_id && stage == stage_id && message == message_id) {
            fault.take();
            return true;
        }
        false
    }

    /// Commits the acknowledgement alone. It drives no stage.
    pub(crate) async fn acknowledge_routing_authority(
        &self,
        permit: crate::storage::surreal::resource_authority::RoleAuthorityConsumptionPermit,
        execution_id: &str,
        stage_id: &str,
        message_id: &str,
    ) -> Result<RoutingAuthorityAcknowledgement, RoutingAuthorityCompletionError> {
        let operation_id = permit.operation_id();
        #[cfg(any(test, feature = "test-utils"))]
        let acknowledgement_pause = {
            self.inner
                .routing_before_acknowledgement_pause
                .lock()
                .expect("routing acknowledgement pause poisoned")
                .take()
        };
        #[cfg(any(test, feature = "test-utils"))]
        if let Some((arrived, release)) = acknowledgement_pause {
            arrived.notify_one();
            release.notified().await;
        }
        let completion =
            self.complete_authority_routing_stage(permit, execution_id, stage_id, message_id);
        let execution = Box::pin(completion).await?;
        Ok(RoutingAuthorityAcknowledgement {
            execution_id: execution_id.to_owned(),
            stage_id: stage_id.to_owned(),
            message_id: message_id.to_owned(),
            committed_execution_event_id: execution.event_ledger_event_id,
            operation_id,
        })
    }

    /// Drives the execution on after its committed acknowledgement, under the caller's plain Update and
    /// without ambient routing sources.
    pub(crate) async fn resume_routing_lifecycle_after_acknowledgement(
        &self,
        acknowledged: RoutingAuthorityAcknowledgement,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
    ) -> Result<RoutingAuthorityCompletion, RoutingAuthorityCompletionError> {
        let RoutingAuthorityAcknowledgement {
            execution_id,
            stage_id,
            message_id,
            committed_execution_event_id,
            operation_id,
        } = acknowledged;
        #[cfg(not(any(test, feature = "test-utils")))]
        let _ = (stage_id, message_id);
        #[cfg(any(test, feature = "test-utils"))]
        {
            let mut fault = self.inner.routing_ack_continuation_failure.lock().expect("routing ACK fault state poisoned");
            if fault.as_ref().is_some_and(|(execution, stage, message)|
                execution == &execution_id && stage == &stage_id && message == &message_id) {
                fault.take();
                return Err(RoutingAuthorityCompletionError::AcknowledgementCommitted {
                    event_id: committed_execution_event_id, operation_id,
                    error: SwarmError::LedgerFailed("injected continuation failure".into()),
                });
            }
        }
        let batch = self.drive_routing_lifecycle(&execution_id, launches).await.map_err(|error|
            RoutingAuthorityCompletionError::AcknowledgementCommitted {
                event_id: committed_execution_event_id.clone(), operation_id, error,
            })?;
        Ok(RoutingAuthorityCompletion {
            batch,
            #[cfg(any(test, feature = "test-utils"))]
            committed_execution_event_id,
            #[cfg(any(test, feature = "test-utils"))]
            operation_id,
        })
    }

    pub(crate) async fn complete_authority_routing_stage(
        &self,
        permit: crate::storage::surreal::resource_authority::RoleAuthorityConsumptionPermit,
        execution_id: &str,
        stage_id: &str,
        message_id: &str,
    ) -> super::model_lane::ModelLaneResult<super::routing_execution::ModelLaneRoutingExecutionState> {
        let execution_store = self.inner.routing_execution_store.as_ref().ok_or_else(||
            super::model_lane::ModelLaneError::AuthorityDenied(
                "authority completion requires a scoped routing executor".into()))?;
        execution_store.complete_authority_stage(permit, execution_id, stage_id, message_id).await
    }

    pub async fn recover_routing_execution(
        &self,
        execution_id: &str,
        launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
        self.retry_session_cleanups_for_routing(execution_id, &launches)
            .await?;
        let store = self.inner.routing_execution_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "production routing requires a scoped ModelLane routing executor".into(),
            )
        })?;
        let expired = store
            .expired_stage_attempts(execution_id)
            .await
            .map_err(|err| {
                SwarmError::LedgerFailed(format!("routing recovery scan failed: {err}"))
            })?;
        let expired: Vec<(String, u32, ModelInstanceId)> = expired
            .into_iter()
            .map(|(stage_id, attempt, instance_id)| {
                parse_routing_model_instance_id(&instance_id)
                    .map(|instance_id| (stage_id, attempt, instance_id))
            })
            .collect::<SwarmResult<Vec<_>>>()?;
        let live_targets: Vec<(
            ModelInstanceId,
            u64,
            CancellationToken,
            Arc<dyn crate::model_runtime::ModelRuntime>,
        )> = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|handle| {
                handle.routing_attempt.as_ref().is_some_and(|identity| {
                    identity.execution_id == execution_id
                        && expired.iter().any(|(stage_id, attempt, instance_id)| {
                            stage_id == &identity.stage_id
                                && *attempt == identity.attempt
                                && instance_id == &handle.instance_id
                        })
                })
            })
            .map(|handle| {
                (
                    handle.instance_id,
                    handle.spawn_generation,
                    handle.cancel.clone(),
                    Arc::clone(&handle.runtime),
                )
            })
            .collect();
        let pending_targets: Vec<CancellationToken> = self
            .inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned")
            .iter()
            .filter(|(instance_id, pending)| {
                pending.routing_attempt.as_ref().is_some_and(|identity| {
                    identity.execution_id == execution_id
                        && expired.iter().any(|(stage_id, attempt, expected_id)| {
                            stage_id == &identity.stage_id
                                && *attempt == identity.attempt
                                && expected_id == *instance_id
                        })
                })
            })
            .map(|(_, pending)| pending.cancel.clone())
            .collect();
        for (_, _, cancel, runtime) in &live_targets {
            cancel.cancel();
            runtime.cancel(cancel.clone());
        }
        for cancel in pending_targets {
            cancel.cancel();
        }
        for (instance_id, generation, _, _) in live_targets {
            match self
                .cancel_session_generation(
                    instance_id,
                    generation,
                    "routing stage lease expired; compensate before retry",
                )
                .await
            {
                Ok(()) | Err(SwarmError::UnknownInstance(_)) => {}
                Err(error) => return Err(error),
            }
        }
        store
            .recover_expired_claims(execution_id)
            .await
            .map_err(|err| SwarmError::LedgerFailed(format!("routing recovery failed: {err}")))?;
        self.dispatch_ready_routing_stages(execution_id, launches)
            .await
    }

    /// How many times cancellation re-reads the execution projection looking for
    /// sessions that were spawned after the previous pass. Small on purpose: it
    /// exists to close a narrow spawn/transition race, not to poll indefinitely.
    const CANCELLATION_SETTLE_PASSES: usize = 3;

    /// Cancels a routing execution and ends its sessions. When the cancel is stored but the cleanup of a session
    /// failed, the answer is [`SwarmError::RoutingCancelCleanupIncomplete`]. The stored cancel stands, and a
    /// repeated call retries the cleanup.
    ///
    /// `Ok` does not prove that every session has ended. A start that was refused or cancelled before its session was
    /// registered is closed on its own, and no cancel names it when that fails. A session of an earlier attempt that
    /// still runs is left to its own worker, and one whose cleanup another caller is trying is left to that caller.
    pub async fn cancel_routing_execution(
        &self,
        execution_id: &str,
        reason: impl Into<String>,
    ) -> SwarmResult<super::routing_execution::ModelLaneRoutingExecutionState> {
        let (stored, failures) = self.cancel_stored_execution(execution_id, reason).await?;
        if failures.is_empty() {
            return Ok(stored);
        }
        Err(SwarmError::RoutingCancelCleanupIncomplete {
            cancelled: stored.status
                == super::routing_execution::ModelLaneRoutingExecutionStatus::Cancelled,
            instance_ids: failures.iter().map(|(instance_id, _)| *instance_id).collect(),
            detail: failures
                .iter()
                .map(|(instance_id, error)| {
                    format!("routing execution cancellation cleanup failed for {instance_id}: {error}")
                })
                .collect::<Vec<_>>()
                .join(" | "),
        })
    }

    /// The same cancel for a caller that asks only whether the end is stored: gives the stored state, and each
    /// session whose cleanup failed with its error.
    async fn cancel_stored_execution(
        &self,
        execution_id: &str,
        reason: impl Into<String>,
    ) -> SwarmResult<(
        super::routing_execution::ModelLaneRoutingExecutionState,
        Vec<(ModelInstanceId, SwarmError)>,
    )> {
        let store = self.inner.routing_execution_store.as_ref().ok_or_else(|| {
            SwarmError::LedgerFailed(
                "production routing requires a scoped ModelLane routing executor".into(),
            )
        })?;
        // Persist the cancellation BEFORE tearing down the runtime sessions.
        //
        // Tearing down first makes every in-flight stage fail, the worker then
        // terminalizes the execution as Failed, and cancel_execution keeps that
        // end without an error: it only ends stages that are still open - so the
        // operator's cancel never becomes the recorded outcome. AC-9 requires the
        // run to end Cancelled, which means the durable transition has to win
        // that race.
        //
        // Ordering the other way is not merely cosmetic: a teardown failure
        // after this point leaves a recoverable orphan that process-ledger
        // reclaim already owns, whereas a persistence failure after teardown
        // leaves a run whose recorded outcome contradicts the operator action
        // and cannot be repaired from state.
        #[cfg(any(test, feature = "test-utils"))]
        if self
            .inner
            .fail_next_routing_cancellation_persistence
            .swap(false, Ordering::SeqCst)
        {
            return Err(SwarmError::LedgerFailed(
                "injected routing cancellation persistence failure".into(),
            ));
        }
        let cancelled = store
            .cancel_execution(execution_id, reason)
            .await
            .map_err(|err| {
                SwarmError::LedgerFailed(format!("routing cancellation persistence failed: {err}"))
            })?;
        let cancelled_attempts: Vec<(String, u32, ModelInstanceId)> = cancelled
            .stages
            .values()
            .filter_map(|stage| {
                stage.instance_id.as_deref().map(|instance_id| {
                    parse_routing_model_instance_id(instance_id)
                        .map(|parsed| (stage.stage_id.clone(), stage.attempt, parsed))
                })
            })
            .collect::<SwarmResult<Vec<_>>>()?;

        // Atomically fence routing workers that have completed (or are about
        // to complete) their final canonical read but have not yet published a
        // PendingSpawn. If publication already won, the mark is no longer read
        // and the exact pending token is visible to the scans below.
        {
            let mut admissions = self
                .inner
                .routing_spawn_admissions
                .lock()
                .expect("routing spawn admissions poisoned");
            for (stage_id, attempt, instance_id) in &cancelled_attempts {
                let key = (
                    RoutingAttemptIdentity {
                        execution_id: execution_id.to_string(),
                        stage_id: stage_id.clone(),
                        attempt: *attempt,
                    },
                    *instance_id,
                );
                if let Some(admission) = admissions.get_mut(&key) {
                    admission.cancelled = true;
                }
            }
        }

        // Fence only the exact routing attempts terminalized above. Stable
        // ModelInstanceId values are reusable, so a stale worker must never
        // cancel a replacement incarnation. Pending registration occurs before
        // spawn's first await; fixed-attempt rescans catch a pending->live handoff
        // without relying on the now-terminal projection's "active" filter.
        let mut cleaned_live: std::collections::BTreeSet<(String, u64)> =
            std::collections::BTreeSet::new();
        let mut fenced_pending: std::collections::BTreeSet<(String, u64)> =
            std::collections::BTreeSet::new();
        let mut failures = Vec::new();
        for pass in 0..Self::CANCELLATION_SETTLE_PASSES {
            let live_targets: Vec<(
                ModelInstanceId,
                u64,
                CancellationToken,
                Arc<dyn crate::model_runtime::ModelRuntime>,
            )> = self
                .inner
                .registry
                .lock()
                .expect("registry poisoned")
                .values()
                .filter(|handle| {
                    handle.routing_attempt.as_ref().is_some_and(|identity| {
                        identity.execution_id == execution_id
                            && cancelled_attempts
                                .iter()
                                .any(|(stage_id, attempt, instance_id)| {
                                    stage_id == &identity.stage_id
                                        && *attempt == identity.attempt
                                        && instance_id == &handle.instance_id
                                })
                    })
                })
                .map(|handle| {
                    (
                        handle.instance_id,
                        handle.spawn_generation,
                        handle.cancel.clone(),
                        Arc::clone(&handle.runtime),
                    )
                })
                .collect();
            let pending_targets: Vec<(ModelInstanceId, u64, CancellationToken)> = self
                .inner
                .pending_spawns
                .lock()
                .expect("pending spawns poisoned")
                .iter()
                .filter(|(instance_id, pending)| {
                    pending.routing_attempt.as_ref().is_some_and(|identity| {
                        identity.execution_id == execution_id
                            && cancelled_attempts
                                .iter()
                                .any(|(stage_id, attempt, expected_id)| {
                                    stage_id == &identity.stage_id
                                        && *attempt == identity.attempt
                                        && expected_id == *instance_id
                                })
                    })
                })
                .map(|(instance_id, pending)| {
                    (
                        *instance_id,
                        pending.spawn_generation,
                        pending.cancel.clone(),
                    )
                })
                .collect();

            // Fence every discovered sibling before awaiting any one cleanup.
            for (_, _, cancel, runtime) in &live_targets {
                cancel.cancel();
                runtime.cancel(cancel.clone());
            }
            for (instance_id, generation, cancel) in pending_targets {
                if fenced_pending.insert((instance_id.to_string(), generation)) {
                    cancel.cancel();
                }
            }
            for (instance_id, generation, _, _) in live_targets {
                if !cleaned_live.insert((instance_id.to_string(), generation)) {
                    continue;
                }
                let cleanup = self
                    .cancel_session_generation(
                        instance_id,
                        generation,
                        "routing execution cancelled",
                    )
                    .await;
                failures.extend(
                    log_cleanup_after_stored_stage(execution_id, instance_id, cleanup)
                        .map(|error| (instance_id, error)),
                );
            }
            if pass + 1 < Self::CANCELLATION_SETTLE_PASSES {
                tokio::task::yield_now().await;
            }
        }

        // The stored attempts do not name a session of an earlier attempt. A recovery looks once at the live sessions
        // and then once at the starting ones, so one that changes over in between stays when the next attempt is
        // scheduled. Its worker ends it, but nobody may come back for a cleanup that failed. One that is being tried
        // now belongs to its caller.
        for (instance_id, generation, in_progress) in self.open_routing_cleanups(execution_id) {
            if in_progress || cleaned_live.contains(&(instance_id.to_string(), generation)) {
                continue;
            }
            let cleanup = self
                .cancel_session_generation(instance_id, generation, "routing execution cancelled")
                .await;
            failures.extend(
                log_cleanup_after_stored_stage(execution_id, instance_id, cleanup)
                    .map(|error| (instance_id, error)),
            );
        }
        Ok((cancelled, failures))
    }

    #[allow(clippy::result_large_err)]
    fn try_insert_loading(
        &self,
        request: &SpawnRequest,
        live: LiveSession,
        permit: RunSlot,
        committed_memory_bytes: u64,
        checkout_lease: Option<CheckoutLeaseGuard>,
        spawn_generation: u64,
        original: Option<Arc<super::operator_chat::CapturedOperatorChatLaunch>>,
        absolute_profile_expiry: Option<chrono::DateTime<Utc>>,
        profile_deadline: Option<tokio::time::Instant>,
    ) -> Result<(), TryInsertLoadingError> {
        let now = Utc::now();
        // rank-7: a per-spawn time_box overrides the configured lease_ttl, so a
        // time-boxed (e.g. calendar-scheduled) session expires after its box and
        // the existing reaper reclaims it -- no new teardown path.
        let lease_lifetime = request.time_box.unwrap_or(self.inner.config.lease_ttl);
        let expires_at = absolute_profile_expiry.unwrap_or_else(|| now
            + chrono::Duration::from_std(lease_lifetime)
                .unwrap_or_else(|_| chrono::Duration::seconds(300)));
        let instance_id = request.instance_id;
        let process_uuid = live.process_record_id.as_uuid();
        let process_engine_kind = live
            .ledger_engine_kind_override
            .unwrap_or_else(|| process_engine_kind_for_request(request));

        {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            if let Some(existing) = registry.get(&instance_id) {
                if !existing.state.is_terminal() {
                    // Lost the race — hand the session + permit back untouched.
                    return Err(TryInsertLoadingError::Duplicate {
                        live,
                        permit,
                        checkout_lease,
                    });
                }
            }
            if let Err(error) = self.emit_event(SwarmEvent::SessionSpawned {
                instance_id,
                parent_session_id: request.parent_session_id.clone(),
                process_uuid,
                swarm_id: request.swarm_id.clone(),
                worktree_id: request.worktree_id.clone(),
            }) {
                return Err(TryInsertLoadingError::EventSink {
                    live,
                    permit,
                    checkout_lease,
                    error,
                });
            }
            let handle = SessionHandle {
                validator_producer: None,
                original_operator_chat_launch: original.map(|original| Arc::new(BoundOperatorChatLaunch {
                    original, committed_request: request.clone(), spawn_generation,
                })),
                instance_id,
                spawn_generation,
                routing_attempt: request.routing_attempt.clone(),
                state: ModelSessionState::Loading,
                lease: ClaimLease {
                    instance_id,
                    owner: request.owner_role.clone(),
                    expires_at,
                },
                cancel: live.cancel,
                model_id: live.model_id,
                process_record_id: live.process_record_id,
                os_pid: live.os_pid,
                ledger_os_pid: live.ledger_os_pid,
                ledger_engine_kind_override: live.ledger_engine_kind_override,
                ledger_start_override: live.ledger_start_override,
                ledger_lifecycle: live.ledger_lifecycle,
                process_engine_kind,
                paid_cloud: request.provider == Some(ProviderKind::ByokCloud),
                parent_session_id: request.parent_session_id.clone(),
                runtime: live.runtime,
                llm_client: live.llm_client,
                teardown: Some(live.teardown),
                ready_hook: live.ready_hook,
                _checkout_lease: checkout_lease,
                cleanup: None,
                permit: Some(permit),
                started_at: now,
                profile_deadline,
                swarm_id: request.swarm_id.clone(),
                worktree_id: request.worktree_id.clone(),
                committed_memory_bytes,
                dexterity_model_lane_persisted: request.dexterity_launch.is_none(),
                dexterity_lane_save: watch::channel(DexterityLaneSave::Saving).0,
                dexterity_launch_grant: Arc::default(),
                launch_operation: None,
                dexterity_run_id: request
                    .dexterity_launch
                    .as_ref()
                    .map(|launch| launch.run_id.clone()),
                dexterity_lane_id: request
                    .dexterity_launch
                    .as_ref()
                    .map(|launch| launch.lane_id.clone()),
                dexterity_consent_receipt_id: request
                    .dexterity_launch
                    .as_ref()
                    .and_then(|launch| launch.consent_receipt_ref.clone()),
            };
            registry.insert(instance_id, handle);
        }
        Ok(())
    }

    #[allow(clippy::result_large_err)]
    fn try_insert_loading_with_memory_handoff(
        &self,
        request: &SpawnRequest,
        live: LiveSession,
        permit: RunSlot,
        checkout_lease: Option<CheckoutLeaseGuard>,
        mut committed_memory_reservation: CommittedMemoryReservation,
        spawn_generation: u64,
        original: Option<Arc<super::operator_chat::CapturedOperatorChatLaunch>>,
        absolute_profile_expiry: Option<chrono::DateTime<Utc>>,
        profile_deadline: Option<tokio::time::Instant>,
    ) -> Result<(), (TryInsertLoadingError, CommittedMemoryReservation)> {
        match self.try_insert_loading(
            request,
            live,
            permit,
            committed_memory_reservation.bytes,
            checkout_lease,
            spawn_generation,
            original,
            absolute_profile_expiry, profile_deadline,
        ) {
            Ok(()) => {
                // `SessionHandle::committed_memory_bytes` and its owned permit
                // are now the sole capacity owner. Disarm before any caller can
                // cross an await or be cancelled.
                committed_memory_reservation.disarm();
                Ok(())
            }
            Err(error) => Err((error, committed_memory_reservation)),
        }
    }

    async fn rollback_unregistered_after_factory_create(
        &self,
        request: &SpawnRequest,
        live: LiveSession,
        checkout_lease: Option<CheckoutLeaseGuard>,
        permit: RunSlot,
        committed_memory_reservation: CommittedMemoryReservation,
        cleanup_reason: &str,
        primary_error: SwarmError,
    ) -> SwarmResult<ModelInstanceId> {
        match self
            .teardown_orphan_with_capacity(
                request,
                live,
                checkout_lease,
                permit,
                committed_memory_reservation,
                cleanup_reason,
            )
            .await
        {
            Ok(()) => Err(primary_error),
            Err(cleanup_error) => Err(SwarmError::LedgerFailed(format!(
                "{primary_error}; live-session rollback also failed: {cleanup_error}"
            ))),
        }
    }

    async fn rollback_duplicate_after_factory_create(
        &self,
        request: &SpawnRequest,
        live: LiveSession,
        permit: RunSlot,
        checkout_lease: Option<CheckoutLeaseGuard>,
        committed_memory_reservation: CommittedMemoryReservation,
    ) -> SwarmResult<ModelInstanceId> {
        let instance_id = request.instance_id;
        self.teardown_orphan_with_capacity(
            request,
            live,
            checkout_lease,
            permit,
            committed_memory_reservation,
            "duplicate_instance_rollback",
        )
        .await?;
        Err(SwarmError::DuplicateInstance(instance_id))
    }

    async fn rollback_spawn_event_failure_after_factory_create(
        &self,
        request: &SpawnRequest,
        live: LiveSession,
        permit: RunSlot,
        checkout_lease: Option<CheckoutLeaseGuard>,
        committed_memory_reservation: CommittedMemoryReservation,
        event_error: SwarmError,
    ) -> SwarmResult<ModelInstanceId> {
        let teardown_result = self
            .teardown_orphan_with_capacity(
                request,
                live,
                checkout_lease,
                permit,
                committed_memory_reservation,
                "session_spawned_event_persistence_failed",
            )
            .await;
        match teardown_result {
            Ok(()) => Err(event_error),
            Err(cleanup_error) => Err(SwarmError::EventSinkFailed(format!(
                "{event_error}; live-session rollback also failed: {cleanup_error}"
            ))),
        }
    }

    #[cfg(test)]
    pub(crate) async fn duplicate_insert_after_factory_create_for_test(
        &self,
        request: SpawnRequest,
        live: LiveSession,
    ) -> SwarmResult<ModelInstanceId> {
        let committed_memory_bytes = request.committed_memory_bytes.unwrap_or(0);
        let committed_memory_reservation =
            CommittedMemoryReservation::reserve(Arc::clone(&self.inner), committed_memory_bytes)
                .map_err(|dimension| SwarmError::BudgetExhausted { dimension })?;
        let cap = self.inner.effective_max_concurrent.load(Ordering::SeqCst);
        let permit = self
            .inner
            .semaphore
            .clone()
            .try_acquire_owned()
            .map(|permit| RunSlot { _permit: permit, _work_unit: None })
            .map_err(|_| SwarmError::ConcurrencyCapReached {
                in_flight: cap.saturating_sub(self.inner.semaphore.available_permits()),
                cap,
            })?;
        let spawn_generation = self
            .inner
            .checkout_lease_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        match self.try_insert_loading_with_memory_handoff(
            &request,
            live,
            permit,
            None,
            committed_memory_reservation,
            spawn_generation,
            None,
            None,
            None,
        ) {
            Ok(()) => Err(SwarmError::Internal(format!(
                "duplicate insertion test seam expected a live winner for {}",
                request.instance_id
            ))),
            Err((
                TryInsertLoadingError::Duplicate {
                    live,
                    permit,
                    checkout_lease,
                },
                committed_memory_reservation,
            )) => {
                self.rollback_duplicate_after_factory_create(
                    &request,
                    live,
                    permit,
                    checkout_lease,
                    committed_memory_reservation,
                )
                .await
            }
            Err((
                TryInsertLoadingError::EventSink {
                    live,
                    permit,
                    checkout_lease,
                    error,
                },
                committed_memory_reservation,
            )) => {
                self.rollback_spawn_event_failure_after_factory_create(
                    &request,
                    live,
                    permit,
                    checkout_lease,
                    committed_memory_reservation,
                    error,
                )
                .await
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn successful_insert_ownership_handoff_for_test(
        &self,
        request: SpawnRequest,
        live: LiveSession,
    ) -> SwarmResult<ModelInstanceId> {
        let committed_memory_bytes = request.committed_memory_bytes.unwrap_or(0);
        let committed_memory_reservation =
            CommittedMemoryReservation::reserve(Arc::clone(&self.inner), committed_memory_bytes)
                .map_err(|dimension| SwarmError::BudgetExhausted { dimension })?;
        let cap = self.inner.effective_max_concurrent.load(Ordering::SeqCst);
        let permit = self
            .inner
            .semaphore
            .clone()
            .try_acquire_owned()
            .map(|permit| RunSlot { _permit: permit, _work_unit: None })
            .map_err(|_| SwarmError::ConcurrencyCapReached {
                in_flight: cap.saturating_sub(self.inner.semaphore.available_permits()),
                cap,
            })?;
        let spawn_generation = self
            .inner
            .checkout_lease_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        match self.try_insert_loading_with_memory_handoff(
            &request,
            live,
            permit,
            None,
            committed_memory_reservation,
            spawn_generation,
            None,
            None,
            None,
        ) {
            Ok(()) => {
                std::future::pending::<()>().await;
                Ok(request.instance_id)
            }
            Err((TryInsertLoadingError::Duplicate { .. }, _reservation)) => {
                Err(SwarmError::DuplicateInstance(request.instance_id))
            }
            Err((TryInsertLoadingError::EventSink { error, .. }, _reservation)) => Err(error),
        }
    }

    fn mark_dexterity_model_lane_persisted(&self, instance_id: ModelInstanceId) -> SwarmResult<()> {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry
            .get_mut(&instance_id)
            .ok_or(SwarmError::UnknownInstance(instance_id))?;
        handle.dexterity_model_lane_persisted = true;
        handle
            .dexterity_lane_save
            .send_replace(DexterityLaneSave::Saved);
        Ok(())
    }

    /// Where the launch grant of one session incarnation is kept.
    fn launch_grant_of(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) -> Arc<OnceLock<String>> {
        let registry = self.inner.registry.lock().expect("registry poisoned");
        registry
            .get(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation)
            .map(|handle| Arc::clone(&handle.dexterity_launch_grant))
            .unwrap_or_default()
    }

    /// Keeps the current task's operation as that of the session's launch, before the lane is saved, so it is also
    /// there for a save that times out or is dropped.
    fn keep_launch_operation(
        &self,
        store: &ModelLaneStore,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) {
        use crate::storage::surreal::resource_authority::ResourceAction;

        let current = Self::current_workspace_operation(store, ResourceAction::Create)
            .or_else(|| Self::current_workspace_operation(store, ResourceAction::Update));
        let Some((current, operation)) = current.zip(capture_operation_without_routing()) else {
            return;
        };
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        if let Some(handle) = registry
            .get_mut(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation)
        {
            handle.launch_operation = Some(LaunchOperation {
                operation: Some(Box::new(operation)),
                scope: current.scope,
            });
        }
    }

    /// Saves the lane of a created launch, attached to its admitted run when it has one. The grant
    /// that the save runs under goes to `launch_grant` before anything is written, so it is also known
    /// for a save that times out or is dropped.
    async fn save_launch_lane(
        &self,
        store: &ModelLaneStore,
        launch_grant: &OnceLock<String>,
        existing_run: Option<&ModelLaneRunRecord>,
        is_profile_launch: bool,
        records: (
            super::model_lane::NewModelLaneRun,
            super::model_lane::NewModelLane,
        ),
    ) -> super::model_lane::ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        #[cfg(any(test, feature = "test-utils"))]
        let fault = self
            .inner
            .lane_save_fault
            .lock()
            .expect("lane save fault poisoned")
            .take();
        #[cfg(any(test, feature = "test-utils"))]
        let timed_out = || {
            super::model_lane::ModelLaneError::Surreal(
                crate::storage::surreal::SurrealStorageError::StatementTimeout { waited_ms: 0 },
            )
        };
        #[cfg(any(test, feature = "test-utils"))]
        match &fault {
            Some(LaneSaveFaultForTest::NotApplied) => return Err(timed_out()),
            Some(LaneSaveFaultForTest::Pause { arrived, release }) => {
                arrived.notify_one();
                release.notified().await;
            }
            Some(
                LaneSaveFaultForTest::AppliedButTimedOut
                | LaneSaveFaultForTest::PauseBeforeRunRead { .. }
                | LaneSaveFaultForTest::PauseBeforeLaneRead { .. },
            )
            | None => {}
        }
        // Under an Update the save obtains the Create itself and reports its grant.
        if let Some(create) = Self::current_workspace_operation(
            store,
            crate::storage::surreal::resource_authority::ResourceAction::Create,
        ) {
            let _ = launch_grant.set(create.grant_id);
        }
        let save = async {
            match existing_run {
                Some(run) if is_profile_launch => {
                    crate::storage::surreal::with_model_lane_operation(
                        crate::storage::surreal::ContextCoordinationPurpose::ProfileAdmissionTransition,
                        store.record_existing_run_launch(run, records, Some(launch_grant)),
                    )
                    .await
                }
                Some(run) => {
                    store
                        .record_existing_run_launch(run, records, Some(launch_grant))
                        .await
                }
                None => store.record_prepared_launch(records).await,
            }
        };
        #[cfg(any(test, feature = "test-utils"))]
        let save = {
            use super::model_lane::{RunLaunchPauseForTest, PAUSED_RUN_LAUNCH};
            let pause = match &fault {
                Some(LaneSaveFaultForTest::PauseBeforeRunRead { arrived, release }) => Some((
                    RunLaunchPauseForTest::BeforeRunRead,
                    arrived.clone(),
                    release.clone(),
                )),
                Some(LaneSaveFaultForTest::PauseBeforeLaneRead { arrived, release }) => Some((
                    RunLaunchPauseForTest::BeforeLaneRead,
                    arrived.clone(),
                    release.clone(),
                )),
                _ => None,
            };
            let save = Box::pin(save);
            async move {
                match pause {
                    Some(pause) => PAUSED_RUN_LAUNCH.scope(pause, save).await,
                    None => save.await,
                }
            }
        };
        let saved = save.await;
        #[cfg(any(test, feature = "test-utils"))]
        if matches!(fault, Some(LaneSaveFaultForTest::AppliedButTimedOut)) {
            saved?;
            return Err(timed_out());
        }
        saved
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_lane_save_fault_for_test(&self, fault: LaneSaveFaultForTest) {
        *self
            .inner
            .lane_save_fault
            .lock()
            .expect("lane save fault poisoned") = Some(fault);
    }

    /// The next terminal lane write is made, but its result is reported as uncertain.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_terminal_commit_uncertain_for_test(&self) {
        self.inner
            .terminal_commit_uncertain
            .store(true, Ordering::SeqCst);
    }

    /// Makes a live session count as a stage of `execution_id`.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_session_routing_execution_for_test(
        &self,
        instance_id: ModelInstanceId,
        execution_id: &str,
    ) {
        self.set_session_routing_stage_for_test(instance_id, execution_id, "stage", 1);
    }

    /// Makes a live session count as this attempt of a stage of `execution_id`.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_session_routing_stage_for_test(
        &self,
        instance_id: ModelInstanceId,
        execution_id: &str,
        stage_id: &str,
        attempt: u32,
    ) {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get_mut(&instance_id)
            .expect("live session")
            .routing_attempt = Some(RoutingAttemptIdentity {
            execution_id: execution_id.to_owned(),
            stage_id: stage_id.to_owned(),
            attempt,
        });
    }

    /// Makes a live session name `consent_receipt_id`, as lanes under one consent do.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_session_consent_for_test(
        &self,
        instance_id: ModelInstanceId,
        consent_receipt_id: &str,
    ) {
        self.inner
            .registry
            .lock()
            .expect("registry poisoned")
            .get_mut(&instance_id)
            .expect("live session")
            .dexterity_consent_receipt_id = Some(consent_receipt_id.to_owned());
    }

    fn take_pending_checkout_lease(
        &self,
        instance_id: ModelInstanceId,
    ) -> SwarmResult<Option<CheckoutLeaseGuard>> {
        let mut pending = self
            .inner
            .pending_spawns
            .lock()
            .expect("pending spawns poisoned");
        let spawn = pending
            .get_mut(&instance_id)
            .ok_or(SwarmError::UnknownInstance(instance_id))?;
        Ok(spawn.checkout_lease.take())
    }

    fn commit_ready_hook(&self, instance_id: ModelInstanceId) -> SwarmResult<()> {
        // Publication and the Ready-state check share the registry fence. A
        // concurrent terminal path therefore cannot remove the handle between
        // hook selection and publication and then let the hook republish a dead
        // runtime. SessionReadyHook is synchronous and must not re-enter the
        // coordinator; it may only publish the already-prepared secondary handle.
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry
            .get_mut(&instance_id)
            .ok_or(SwarmError::UnknownInstance(instance_id))?;
        if handle.state != ModelSessionState::Ready {
            return Err(SwarmError::LedgerFailed(format!(
                "ready hook for {instance_id} requires Ready state; got {:?}",
                handle.state
            )));
        }
        if let Some(hook) = handle.ready_hook.clone() {
            hook()?;
            handle.ready_hook = None;
        }
        Ok(())
    }

    async fn terminate_generation(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        terminal: ModelSessionState,
        reason: &str,
        exit_code: i32,
    ) -> SwarmResult<()> {
        self.terminate_with_contention(
            instance_id,
            terminal,
            reason,
            exit_code,
            Some(spawn_generation),
            CleanupContentionPolicy::WaitForOwner,
            None,
        )
        .await
        .map(|_| ())
    }

    async fn terminate_with_contention(
        &self,
        instance_id: ModelInstanceId,
        terminal: ModelSessionState,
        reason: &str,
        exit_code: i32,
        expected_spawn_generation: Option<u64>,
        contention: CleanupContentionPolicy,
        revocation: Option<(&CloudRevocationCleanupIdentity, &CloudRevocationCleanupAuthority)>,
    ) -> SwarmResult<SessionEnd> {
        if let Some((identity, authority)) = revocation {
            let store = self.inner.model_lane_store.as_ref().ok_or_else(|| SwarmError::LedgerFailed("CX-MM-007 cleanup has no ModelLaneStore".into()))?;
            if identity.instance_id != instance_id || expected_spawn_generation.is_none()
                || terminal != ModelSessionState::Cancelled || exit_code != -1 || identity.reason != reason
                || Self::cloud_revocation_cleanup_authority(store)? != *authority
            {
                return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup requires its exact original authority and target".into()));
            }
        }
        self.trace_terminate(instance_id, || {
            format!("entered terminal={terminal:?} reason={reason:?} exit_code={exit_code}")
        });
        let update_create = if revocation.is_none() {
            Box::pin(self.create_of_update_caller(
                instance_id,
                expected_spawn_generation,
                "the session ends under an Update without a workspace Create; its terminal lane status stays pending",
            ))
            .await
        } else {
            None
        };
        loop {
            match self.claim_cleanup(
                instance_id,
                terminal,
                reason,
                exit_code,
                expected_spawn_generation,
                revocation,
                update_create.as_ref(),
            )? {
                CleanupClaim::Owner(claim) => {
                    // Only the single owner is detached from its caller. Dropping a
                    // JoinHandle is documented by Tokio to keep that task running;
                    // waiters remain ordinary caller-owned futures, so retries cannot
                    // accumulate detached tasks behind one slow owner.
                    let coordinator = self.clone();
                    let authority = revocation.map(|_| crate::storage::surreal::capture_model_lane_operation());
                    let outcome_tx = claim.outcome_tx.clone();
                    let cleanup_owner = CleanupOwnershipGuard {
                        inner: Arc::clone(&self.inner),
                        instance_id,
                        spawn_generation: claim.spawn_generation,
                        generation: claim.generation,
                    };
                    return tokio::spawn(async move {
                        let result = coordinator
                            .terminate_claimed(
                                instance_id,
                                claim.spawn_generation,
                                claim.terminal,
                                &claim.reason,
                                claim.exit_code,
                                authority,
                                contention,
                            )
                            .await;
                        let outcome = match &result {
                            Ok(end) => CleanupOwnerOutcome::Succeeded(*end),
                            Err(error) => CleanupOwnerOutcome::Failed(error.to_string()),
                        };
                        cleanup_owner.release();
                        outcome_tx.send_replace(outcome);
                        drop(cleanup_owner);
                        result
                    })
                    .await
                    .map_err(|join_error| {
                        SwarmError::LedgerFailed(format!(
                            "session {instance_id} owned terminal cleanup task failed to join: {join_error}"
                        ))
                    })?;
                }
                CleanupClaim::Wait(mut owner_outcome) => {
                    if contention == CleanupContentionPolicy::SkipIfOwned {
                        self.trace_terminate(instance_id, || "skip_owner_in_progress".to_string());
                        return Ok(SessionEnd::Closed);
                    }
                    self.trace_terminate(instance_id, || "wait_owner_in_progress".to_string());
                    // Each owner phase has its own product bound (durable writes,
                    // teardown, and reclaim). A single teardown_timeout here is
                    // shorter than the valid sum of those sequential phases and
                    // can make a healthy waiter report failure while its owner
                    // later succeeds. Wait for the owned task's actual published
                    // result; runtime shutdown closes the watch channel.
                    let observed = owner_outcome
                        .wait_for(|outcome| *outcome != CleanupOwnerOutcome::InProgress)
                        .await
                        .map_err(|_| {
                        SwarmError::LedgerFailed(format!(
                            "session {instance_id} cleanup owner ended without publishing an outcome"
                        ))
                        })?;
                    match (*observed).clone() {
                        CleanupOwnerOutcome::Succeeded(end) => {
                            self.trace_terminate(instance_id, || {
                                "completed_by_concurrent_owner".to_string()
                            });
                            if end == SessionEnd::AccessEnded
                                && !contention.may_leave_lane_open()
                            {
                                return Err(access_ended_error(instance_id));
                            }
                            return Ok(end);
                        }
                        CleanupOwnerOutcome::Failed(error) => {
                            self.trace_terminate(instance_id, || {
                                format!("concurrent_owner_failed {error}")
                            });
                            // That owner may have lacked what only the shutdown or the launch may do.
                            if contention.may_leave_lane_open() {
                                continue;
                            }
                            return Err(SwarmError::LedgerFailed(format!(
                                "session {instance_id} concurrent cleanup owner failed: {error}"
                            )));
                        }
                        CleanupOwnerOutcome::Idle => {
                            self.trace_terminate(instance_id, || {
                                "cleanup_owner_released_retrying".to_string()
                            });
                        }
                        CleanupOwnerOutcome::InProgress => unreachable!(
                            "wait_for only returns after terminal cleanup ownership changes"
                        ),
                    }
                }
                CleanupClaim::StaleGeneration => {
                    self.trace_terminate(instance_id, || {
                        format!("stale_spawn_generation expected={expected_spawn_generation:?}")
                    });
                    return Ok(SessionEnd::Closed);
                }
            }
        }
    }

    /// The workspace Create of the current task's own login, when that task holds an Update in the
    /// store's exact scope and the terminal lane write of `instance_id` has no operation yet. A login
    /// can hold several; the one of the session's launch is taken when that is known. The wait is
    /// bounded and a failure only means that there is none: `without_create` says in the log what that
    /// means for the caller, who goes on without it. The routing sources behind it, and with them the
    /// authority publication lock, are released here.
    async fn create_of_update_caller(
        &self,
        instance_id: ModelInstanceId,
        expected_spawn_generation: Option<u64>,
        without_create: &'static str,
    ) -> Option<CapturedWorkspaceCreate> {
        use crate::storage::surreal::{
            resource_authority::{
                current_routing_original_sources, ResourceAction, ResourceAuthorityError,
            },
            with_configured_capability_registry,
        };

        let store = self.inner.model_lane_store.as_ref()?;
        Self::current_workspace_operation(store, ResourceAction::Update)?;
        let (run_id, launch_grant) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            registry
                .get(&instance_id)
                .filter(|handle| {
                    let launch_grant = handle.dexterity_launch_grant.get().map(String::as_str);
                    expected_spawn_generation
                        .is_none_or(|expected| handle.spawn_generation == expected)
                        && !handle.state.is_terminal()
                        && handle.dexterity_lane_id.is_some()
                        && handle
                            .cleanup
                            .as_ref()
                            .is_none_or(|cleanup| cleanup.lacks_terminal_authority(launch_grant))
                })
                .and_then(|handle| {
                    let run_id = handle.dexterity_run_id.clone()?;
                    Some((run_id, Arc::clone(&handle.dexterity_launch_grant)))
                })?
        };
        let storage = store.surreal_storage();
        let capture = async {
            let ambient = current_routing_original_sources().filter(|sources| {
                sources.action() == ResourceAction::Update && sources.run_id() == run_id
            });
            let sources = match ambient {
                Some(sources) => {
                    // Revalidates them, and adds the login's own Create when they were captured
                    // without one, as routing recovery does.
                    sources.authorize_source_creation().await?;
                    sources
                }
                None => {
                    storage
                        .capture_routing_original_sources(
                            store,
                            ResourceAction::Update,
                            "fs.write",
                            run_id,
                            String::new(),
                            None,
                            None,
                            true,
                        )
                        .await?
                }
            };
            // The lookup gives any one Create of this login. The lane accepts only the one of its
            // launch, for the same workspace, capability and login session. The database checks on
            // every use that this grant is live and valid for this principal and login session.
            let mut scope = sources.create_scope()?;
            if let Some(launch) = launch_grant.get() {
                scope.grant_id = Some(launch.clone());
            }
            let captured = with_configured_capability_registry(
                sources.registry(),
                storage.with_record_user_scope(scope, async { self.capture_workspace_create() }),
            )
            .await;
            Ok::<_, ResourceAuthorityError>(captured)
        };
        let limit = TERMINAL_CREATE_CAPTURE_LIMIT.min(self.inner.config.teardown_timeout);
        let failure = match tokio::time::timeout(limit, capture).await {
            Ok(Ok(captured)) => return captured,
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("the capture exceeded {limit:?}"),
        };
        tracing::warn!(
            target: "handshake_core::swarm_orchestration",
            %instance_id,
            error = %failure,
            "{without_create}"
        );
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn claim_cleanup(
        &self,
        instance_id: ModelInstanceId,
        terminal: ModelSessionState,
        reason: &str,
        exit_code: i32,
        expected_spawn_generation: Option<u64>,
        revocation: Option<(&CloudRevocationCleanupIdentity, &CloudRevocationCleanupAuthority)>,
        update_create: Option<&CapturedWorkspaceCreate>,
    ) -> SwarmResult<CleanupClaim> {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let Some(handle) = registry.get_mut(&instance_id) else {
            self.trace_terminate(instance_id, || "err_unknown_instance_at_entry".to_string());
            return Err(SwarmError::UnknownInstance(instance_id));
        };
        if expected_spawn_generation.is_some_and(|expected| handle.spawn_generation != expected) {
            return Ok(CleanupClaim::StaleGeneration);
        }
        let cleanup_spawn_generation = handle.spawn_generation;
        if handle.state == ModelSessionState::Cancelling {
            // A session first ended without a Create operation cannot commit its terminal lane
            // status. The first later caller with the one of its launch supplies it, and the
            // intent stays.
            let supplied_authority = handle
                .cleanup
                .as_ref()
                .filter(|pending| {
                    pending.lacks_terminal_authority(
                        handle.dexterity_launch_grant.get().map(String::as_str),
                    )
                })
                .map(|pending| pending.terminal)
                .and_then(|terminal| {
                    RetainedTerminalAuthority::capture(self, handle, terminal, update_create)
                });
            let pending = handle.cleanup.as_mut().ok_or_else(|| {
                SwarmError::LedgerFailed(format!(
                    "session {instance_id} has a cancelling state without a cleanup receipt"
                ))
            })?;
            match (pending.cloud_revocation.as_ref(), revocation) {
                // A cancel, the reaper or a shutdown may end the program that a revocation left running. Such an
                // owner has no `authority`, and `record_cleanup_receipt` leaves the revocation's receipt to it.
                (_, None) => {}
                (Some(intent), Some((identity, authority))) if intent.matches(identity, authority)
                    && identity.process_uuid == handle.process_record_id.as_uuid()
                    && handle.dexterity_lane_id.as_deref() == Some(identity.lane_id.as_str())
                    && handle.dexterity_consent_receipt_id.as_deref() == Some(identity.consent_receipt_id.as_str()) => {}
                _ => return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup claimant does not own this intent".into())),
            }
            if supplied_authority.is_some() {
                pending.terminal_authority = supplied_authority;
            }
            if let Some(invocation) = self
                .inner
                .managed_generations
                .lock()
                .expect("managed generations poisoned")
                .get_mut(&(instance_id, cleanup_spawn_generation))
            {
                invocation.disposition.get_or_insert_with(|| {
                    ManagedGenerationDisposition::from_session_terminal(
                        pending.terminal,
                        pending.reason.clone(),
                    )
                });
            }
            // First writer wins the terminal intent. A second operator waits for
            // that owner's published result; a background retry rejects quickly.
            if pending.in_progress {
                let step = format!(
                    "owner_in_progress pending_terminal={:?} pending_reason={:?} pending_gen={} pending_teardown_succeeded={} pending_stop_succeeded={}",
                    pending.terminal,
                    pending.reason,
                    pending.owner_generation,
                    pending.teardown_succeeded,
                    pending.stop_succeeded
                );
                self.trace_terminate(instance_id, || step);
                return Ok(CleanupClaim::Wait(pending.owner_outcome_tx.subscribe()));
            }
            let step = format!(
                "adopt_pending_intent authoritative_terminal={:?} authoritative_reason={:?} requested_terminal={terminal:?} requested_reason={reason:?} prev_gen={} prev_teardown_succeeded={} prev_stop_succeeded={}",
                pending.terminal,
                pending.reason,
                pending.owner_generation,
                pending.teardown_succeeded,
                pending.stop_succeeded
            );
            self.trace_terminate(instance_id, || step);
            pending.owner_generation = pending.owner_generation.saturating_add(1);
            pending.in_progress = true;
            // Each ownership generation gets a distinct outcome channel. Reusing
            // one watch sender lets a newer retry overwrite the prior owner's
            // Failed/Succeeded value before a delayed waiter observes it.
            let (outcome_tx, _outcome_rx) = watch::channel(CleanupOwnerOutcome::InProgress);
            pending.owner_outcome_tx = outcome_tx.clone();
            let generation = pending.owner_generation;
            return Ok(CleanupClaim::Owner(CleanupOwnerClaim {
                terminal: pending.terminal,
                reason: pending.reason.clone(),
                exit_code: pending.exit_code,
                spawn_generation: cleanup_spawn_generation,
                generation,
                outcome_tx,
            }));
        }
        if handle.state.is_terminal() {
            let step = format!("err_already_terminal state={:?}", handle.state);
            self.trace_terminate(instance_id, || step);
            return Err(SwarmError::UnknownInstance(instance_id));
        }
        if revocation.is_some() {
            return Err(SwarmError::LedgerFailed("CX-MM-007 exact revocation cleanup intent is unavailable".into()));
        }
        let step = format!("fresh_cleanup from_state={:?}", handle.state);
        self.trace_terminate(instance_id, || step);
        if let Some(invocation) = self
            .inner
            .managed_generations
            .lock()
            .expect("managed generations poisoned")
            .get_mut(&(instance_id, cleanup_spawn_generation))
        {
            invocation.disposition.get_or_insert_with(|| {
                ManagedGenerationDisposition::from_session_terminal(terminal, reason.to_string())
            });
        }
        handle.state = ModelSessionState::Cancelling;
        let (outcome_tx, _outcome_rx) = watch::channel(CleanupOwnerOutcome::InProgress);
        // The first claimant's operation crosses the detach and stays with the pending cleanup, so a
        // retry after a transient failure still has it.
        handle.cleanup = Some(PendingSessionCleanup {
            authoritative_start: None, retained_stop: None, lifecycle_attempted: false,
            stop_metadata: if reason == LEASE_EXPIRED_REASON {
                self.inner.record_lease_expiry(instance_id)
            } else {
                serde_json::Map::new()
            },
            terminal,
            reason: reason.to_string(),
            exit_code,
            teardown_succeeded: false,
            stop_succeeded: false,
            owner_generation: 1,
            in_progress: true,
            owner_outcome_tx: outcome_tx.clone(),
            terminal_event_id: Uuid::now_v7(),
            resource_evicted_event_id: Uuid::now_v7(),
            cloud_revocation: None,
            terminal_authority: RetainedTerminalAuthority::capture(
                self,
                handle,
                terminal,
                update_create,
            ),
            terminal_lane_committed: false,
            checkpoint_create: None,
            receipts_without_lane: false,
            superseded_by_revocation: false,
            lane_write_undecided: Arc::default(),
            process_exit: None,
        });
        Ok(CleanupClaim::Owner(CleanupOwnerClaim {
            terminal,
            reason: reason.to_string(),
            exit_code,
            spawn_generation: cleanup_spawn_generation,
            generation: 1,
            outcome_tx,
        }))
    }

    /// The terminal lane commit succeeded: skip it in any later retry of the remaining cleanup steps, and
    /// keep of the retained authority only the operation, for the checkpoint of this end.
    fn settle_terminal_lane_commit(&self, instance_id: ModelInstanceId, spawn_generation: u64) {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let Some(handle) = registry
            .get_mut(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation)
        else {
            return;
        };
        if let Some(launch) = handle.launch_operation.as_mut() {
            launch.operation = None;
        }
        if let Some(cleanup) = handle.cleanup.as_mut() {
            cleanup.terminal_lane_committed = true;
            cleanup.lane_write_undecided.store(false, Ordering::SeqCst);
            if let Some(retained) = cleanup.terminal_authority.take() {
                cleanup.checkpoint_create = Some(retained.create.operation);
            }
        }
    }

    /// Decides whether this session has a durable lane, before anything is written about it. Waits
    /// for a save that is still running, so a cancel during loading cannot leave its lane open, and
    /// asks the store when the launching task could not tell. `Saved` also covers sessions that have
    /// no lane to decide on.
    async fn settle_lane_save(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) -> SwarmResult<DexterityLaneSave> {
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return Ok(DexterityLaneSave::Saved);
        };
        let (mut save, lane_id, process_uuid, launch_scope) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            let revoked = handle
                .cleanup
                .as_ref()
                .is_some_and(|cleanup| cleanup.cloud_revocation.is_some());
            match handle.dexterity_lane_id.clone().filter(|_| !revoked) {
                Some(lane_id) => (
                    handle.dexterity_lane_save.subscribe(),
                    lane_id,
                    handle.process_record_id.as_uuid(),
                    handle.launch_operation.as_ref().map(|launch| launch.scope.clone()),
                ),
                None => return Ok(DexterityLaneSave::Saved),
            }
        };
        let bound = self.inner.config.teardown_timeout;
        let reported = tokio::time::timeout(
            bound,
            save.wait_for(|save| *save != DexterityLaneSave::Saving),
        )
        .await
        .map_err(|_| {
            SwarmError::LedgerFailed(format!(
                "session {instance_id} lane save is still running after {bound:?}"
            ))
        })?
        .map(|save| *save)
        .map_err(|_| SwarmError::UnknownInstance(instance_id))?;
        if reported == DexterityLaneSave::Saved {
            return Ok(reported);
        }

        let unconfirmed = |error: String| {
            SwarmError::LedgerFailed(format!(
                "session {instance_id} lane save could not be confirmed: {error}"
            ))
        };
        // The read is that of the store owner. It is also made after the access of the launch has ended.
        let scope = store
            .access()
            .exact_read_scope()
            .cloned()
            .or(launch_scope)
            .ok_or_else(|| unconfirmed("the resource scope is not active".into()))?;
        let saved = self
            .stored_lane_of_process(store, &lane_id, &scope, process_uuid)
            .await
            .map_err(unconfirmed)?
            .is_some();

        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let handle = registry
            .get_mut(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation)
            .ok_or(SwarmError::UnknownInstance(instance_id))?;
        let settled = if saved {
            // After a revocation took the lane over, this cleanup has no terminal write left.
            handle.dexterity_model_lane_persisted = !handle
                .cleanup
                .as_ref()
                .is_some_and(|cleanup| cleanup.superseded_by_revocation);
            DexterityLaneSave::Saved
        } else {
            if let Some(cleanup) = handle.cleanup.as_mut() {
                cleanup.receipts_without_lane = true;
            }
            DexterityLaneSave::Absent
        };
        handle.dexterity_lane_save.send_replace(settled);
        drop(registry);
        self.trace_terminate(instance_id, || format!("lane_save_settled {settled:?}"));
        Ok(settled)
    }

    /// The stored lane as JSON, read as the owner of the store. A restarted routing stage keeps its lane id, so
    /// the row counts only when it names this process.
    async fn stored_lane_of_process(
        &self,
        store: &ModelLaneStore,
        lane_id: &str,
        scope: &ExactResourceScopeAttribution,
        process_uuid: Uuid,
    ) -> Result<Option<serde_json::Value>, String> {
        use crate::storage::surreal::{ModelLaneRecordKind, ModelLaneScope, SurrealModelLaneStore};

        let scope = ModelLaneScope {
            owner_account_id: scope.owner_account_id.as_uuid().to_string(),
            actor_principal_id: scope.actor_principal_id.as_uuid().to_string(),
            authenticated_session_id: scope.authenticated_session_id.as_uuid().to_string(),
            access_space_id: scope.access_space_id.as_uuid().to_string(),
            workspace_id: scope.workspace_id.as_str().to_owned(),
        };
        let bound = self.inner.config.teardown_timeout;
        let row = tokio::time::timeout(bound, async {
            SurrealModelLaneStore::initialize(store.surreal_storage().clone())
                .await?
                .get(ModelLaneRecordKind::Lane, lane_id, &scope)
                .await
        })
        .await
        .map_err(|_| format!("the read exceeded {bound:?}"))?
        .map_err(|error| error.to_string())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let lane: serde_json::Value =
            serde_json::from_str(&row.record_json).map_err(|error| error.to_string())?;
        let own = lane["process_ownership_ref"].as_str()
            == Some(format!("process-ledger://{process_uuid}").as_str());
        Ok(own.then_some(lane))
    }

    /// Whether the access under which the session was launched has ended for good, so that nothing can store the end
    /// of its lane any more, and what ended. Only a proof counts, and only while no write of that end is undecided.
    /// The end of a revoked cloud lane belongs to its revocation.
    async fn ended_launch_access(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) -> Option<&'static str> {
        let store = self.inner.model_lane_store.as_ref()?;
        let (scope, launch_grant) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)?;
            let cleanup = handle.cleanup.as_ref()?;
            let undecided = cleanup.lane_write_undecided.load(Ordering::SeqCst)
                && !cleanup.superseded_by_revocation;
            if undecided || cleanup.cloud_revocation.is_some() {
                return None;
            }
            (
                handle.launch_operation.as_ref()?.scope.clone(),
                handle.dexterity_launch_grant.get().cloned(),
            )
        };
        // The launch ran in the scope of this store.
        if let Some(ended) = Self::ended_lifecycle(store) {
            return Some(ended);
        }
        self.stored_end_of_access(store, instance_id, &scope, launch_grant.as_deref())
            .await
    }

    /// The same for a launch that runs in the current task. Its session may not be registered yet, so the login and
    /// the grant are those of the task.
    pub(crate) async fn ended_access_of_current_launch(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<&'static str> {
        use crate::storage::surreal::resource_authority::ResourceAction;

        let store = self.inner.model_lane_store.as_ref()?;
        if let Some(ended) = Self::ended_lifecycle(store) {
            return Some(ended);
        }
        let current = Self::current_workspace_operation(store, ResourceAction::Create)?;
        self.stored_end_of_access(store, instance_id, &current.scope, Some(&current.grant_id))
            .await
    }

    /// More than a logout ends the access of a store.
    fn ended_lifecycle(store: &ModelLaneStore) -> Option<&'static str> {
        matches!(
            store.access().require_lifecycle_active(),
            Err(ScopeDenied::LifecycleRevoked | ScopeDenied::LifecycleStale)
        )
        .then_some("the access of its login to this workspace has ended (logout, change of the access space, disabled account or deleted workspace)")
    }

    /// What the stored login and grant prove. A failed read proves nothing.
    async fn stored_end_of_access(
        &self,
        store: &ModelLaneStore,
        instance_id: ModelInstanceId,
        scope: &ExactResourceScopeAttribution,
        launch_grant: Option<&str>,
    ) -> Option<&'static str> {
        use crate::storage::surreal::resource_authority::EndedLaunchAccess;

        match store
            .surreal_storage()
            .ended_launch_access(scope, launch_grant, self.inner.config.teardown_timeout)
            .await
        {
            Ok(ended) => ended.map(|ended| match ended {
                EndedLaunchAccess::Session => "its login session was revoked or has expired",
                EndedLaunchAccess::GrantRevoked => "the grant of its launch was revoked",
                EndedLaunchAccess::GrantExpired => "the grant of its launch has expired",
            }),
            Err(error) => {
                tracing::warn!(
                    target: "handshake_core::swarm_orchestration",
                    %instance_id,
                    %error,
                    "could not read whether the access of this session's launch has ended"
                );
                None
            }
        }
    }

    /// For a caller that found the access of the launch ended: whether this session has a saved lane whose end it
    /// did not store. Logs what a fresh read says about that lane.
    async fn lane_without_stored_end(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        ended: &str,
    ) -> SwarmResult<bool> {
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return Ok(false);
        };
        let lane = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            let due = handle.dexterity_model_lane_persisted
                && handle.cleanup.as_ref().is_some_and(|cleanup| {
                    !cleanup.terminal_lane_committed && !cleanup.superseded_by_revocation
                });
            handle
                .dexterity_lane_id
                .clone()
                .filter(|_| due)
                .zip(handle.launch_operation.as_ref().map(|launch| launch.scope.clone()))
                .map(|(lane_id, scope)| (lane_id, scope, handle.process_record_id.as_uuid()))
        };
        let Some((lane_id, scope, process_uuid)) = lane else {
            return Ok(false);
        };
        let stored = self
            .stored_lane_of_process(store, &lane_id, &scope, process_uuid)
            .await;
        match stored {
            Ok(Some(lane)) => {
                let status = lane["status"].as_str().unwrap_or("unknown");
                if matches!(status, "completed" | "failed" | "cancelled") {
                    tracing::info!(
                        target: "handshake_core::swarm_orchestration",
                        %instance_id, %lane_id, status, ended,
                        "closed a session whose lane had already been ended by another caller"
                    );
                } else {
                    tracing::warn!(
                        target: "handshake_core::swarm_orchestration",
                        %instance_id, %lane_id, status, ended,
                        "stopped the process of a session and left its lane open, because nothing can store its end any more"
                    );
                }
            }
            Ok(None) => tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %instance_id, %lane_id, ended,
                "closed a session without storing the end of its lane; the store holds no lane of its process now"
            ),
            Err(error) => tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %instance_id, %lane_id, ended, %error,
                "closed a session without storing the end of its lane; whether that lane is open could not be read"
            ),
        }
        Ok(true)
    }

    /// A completion that its consent no longer covers can never be recorded. Changes the pending
    /// intent, once, from `Completed` to `Failed` and binds the operation it already holds to that. A
    /// shutdown needs none, because it writes under the operation of the launch.
    fn fail_expired_cloud_completion(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        drain: bool,
    ) -> bool {
        let mut registry = self.inner.registry.lock().expect("registry poisoned");
        let Some(cleanup) = registry
            .get_mut(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation)
            .and_then(|handle| handle.cleanup.as_mut())
            .filter(|cleanup| {
                cleanup.terminal == ModelSessionState::Completed
                    && !cleanup.superseded_by_revocation
            })
        else {
            return false;
        };
        match cleanup.terminal_authority.as_mut() {
            Some(authority) => authority.terminal = ModelSessionState::Failed,
            None if drain => {}
            None => return false,
        }
        cleanup.terminal = ModelSessionState::Failed;
        let completed_reason = std::mem::replace(
            &mut cleanup.reason,
            CLOUD_CONSENT_EXPIRED_BEFORE_COMPLETION.to_owned(),
        );
        cleanup.process_exit = Some((cleanup.exit_code, completed_reason));
        cleanup.exit_code = 1;
        true
    }

    /// The intent that the pending cleanup holds now.
    fn cleanup_intent(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) -> SwarmResult<(ModelSessionState, String, i32)> {
        let registry = self.inner.registry.lock().expect("registry poisoned");
        registry
            .get(&instance_id)
            .filter(|handle| handle.spawn_generation == spawn_generation)
            .and_then(|handle| handle.cleanup.as_ref())
            .map(|cleanup| (cleanup.terminal, cleanup.reason.clone(), cleanup.exit_code))
            .ok_or(SwarmError::UnknownInstance(instance_id))
    }

    /// Commits the terminal status of a saved lane. A retry runs under the retained operation, never
    /// under the adopting caller's own. The pending intent is `Failed` afterwards when a completion
    /// was refused because its cloud consent had run out. Without a retained operation, a `drain` uses
    /// that of the launch.
    async fn commit_terminal_lane(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        drain: bool,
    ) -> SwarmResult<()> {
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return Ok(());
        };
        loop {
            let (consent_expired, error) = match self
                .try_commit_terminal_lane(store, instance_id, spawn_generation, drain)
                .await?
            {
                TerminalLaneCommit::Settled => return Ok(()),
                TerminalLaneCommit::Unsettled(error) => (false, error),
                TerminalLaneCommit::ConsentExpired(error) => (true, error),
            };
            // A revocation that arrived meanwhile owns the lane's end, and its fence came first: the
            // write that just ended without success can no longer apply.
            let superseded = self
                .inner
                .registry
                .lock()
                .expect("registry poisoned")
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .and_then(|handle| handle.cleanup.as_ref())
                .is_some_and(|cleanup| cleanup.superseded_by_revocation);
            if superseded {
                return Ok(());
            }
            if !consent_expired
                || !self.fail_expired_cloud_completion(instance_id, spawn_generation, drain)
            {
                return Err(error);
            }
        }
    }

    async fn try_commit_terminal_lane(
        &self,
        store: &ModelLaneStore,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        drain: bool,
    ) -> SwarmResult<TerminalLaneCommit> {
        use crate::storage::surreal::{
            current_record_user_scope, resource_authority::ResourceAction,
            with_captured_model_lane_operation, SurrealStorageError,
        };
        use futures::future::Either;

        let (run_id, lane_id, status, reason, terminal_authority, launch, launch_known, undecided) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let Some((handle, cleanup)) = registry
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .and_then(|handle| Some((handle, handle.cleanup.as_ref()?)))
            else {
                return Err(SwarmError::UnknownInstance(instance_id));
            };
            let Some(lane_id) = handle.dexterity_lane_id.clone().filter(|_| {
                handle.dexterity_model_lane_persisted
                    && cleanup.cloud_revocation.is_none()
                    && !cleanup.terminal_lane_committed
                    && !cleanup.superseded_by_revocation
            }) else {
                return Ok(TerminalLaneCommit::Settled);
            };
            let Some(status) = model_lane_terminal_status(cleanup.terminal) else {
                return Ok(TerminalLaneCommit::Settled);
            };
            let launch_grant = handle.dexterity_launch_grant.get().map(String::as_str);
            let authority = cleanup
                .terminal_authority
                .as_ref()
                .filter(|retained| retained.create.is_of_launch(launch_grant))
                .and_then(|retained| {
                    retained.for_intent(
                        spawn_generation,
                        handle.process_record_id.as_uuid(),
                        &lane_id,
                        cleanup.terminal,
                    )
                });
            let launch = launch_grant
                .filter(|_| drain && authority.is_none())
                .zip(handle.launch_operation.as_ref())
                .and_then(|(grant, launch)| Some((launch.operation.clone()?, grant.to_owned())));
            (
                handle.dexterity_run_id.clone(),
                lane_id,
                status,
                cleanup.reason.clone(),
                authority,
                launch,
                launch_grant.is_some(),
                Arc::clone(&cleanup.lane_write_undecided),
            )
        };
        let stopped = match run_id.as_deref() {
            Some(run_id) => self.inner.checkpoints.end_launch(run_id, &lane_id).await,
            None => false,
        };
        let undecided_before = undecided.load(Ordering::SeqCst);
        let hint = if launch_known && terminal_authority.is_none() && launch.is_none() {
            format!("; {LAUNCH_CREATE_REQUIRED}")
        } else {
            String::new()
        };
        let write = store
            .record_lane_terminal_status_noting_write(&lane_id, status, &reason, &undecided);
        let write = match (terminal_authority, launch) {
            (Some(caller), _) => Either::Left(Either::Left(with_captured_model_lane_operation(
                store.surreal_storage(),
                *caller,
                write,
            ))),
            (None, Some((launch, grant))) => {
                // The launch may have run under an Update. The lane is bound to the Create that the launch reported,
                // of the same login and workspace; the database checks that it is live and belongs to them.
                let under_create = async move {
                    let mut create = current_record_user_scope()
                        .ok_or(SurrealStorageError::TransactionAuthorityRequired)?;
                    create.action = ResourceAction::Create;
                    create.grant_id = Some(grant);
                    store
                        .surreal_storage()
                        .with_record_user_scope(create, write)
                        .await
                };
                Either::Left(Either::Right(with_captured_model_lane_operation(
                    store.surreal_storage(),
                    *launch,
                    under_create,
                )))
            }
            (None, None) => Either::Right(write),
        };
        let written = tokio::time::timeout(self.inner.config.teardown_timeout, write).await;
        #[cfg(any(test, feature = "test-utils"))]
        let written = if self
            .inner
            .terminal_commit_uncertain
            .swap(false, Ordering::SeqCst)
        {
            Ok(Err(super::model_lane::ModelLaneError::Surreal(
                crate::storage::surreal::SurrealStorageError::TransactionSettlementPending {
                    operation_id: Uuid::now_v7(),
                },
            )))
        } else {
            written
        };
        if let Some(run_id) = run_id.filter(|_| stopped && !matches!(written, Ok(Ok(_)))) {
            warn_checkpoint_missing(&run_id, &lane_id, STOPPED_FOR_AN_UNSTORED_END);
        }
        Ok(match written {
            Ok(Ok(_record)) => {
                self.settle_terminal_lane_commit(instance_id, spawn_generation);
                TerminalLaneCommit::Settled
            }
            Ok(Err(error)) => {
                // Only this exact refusal proves that nothing was stored. After an uncertain result
                // the completion may exist, and a `Failed` write would then conflict for good.
                let consent_expired = matches!(
                    &error,
                    super::model_lane::ModelLaneError::AuthorityDenied(code)
                        if code == CLOUD_CONSENT_EXPIRED_CODE
                );
                let error = SwarmError::LedgerFailed(format!(
                    "Dexterity terminal lane state record failed: {error}{hint}"
                ));
                if consent_expired {
                    undecided.store(undecided_before, Ordering::SeqCst);
                    TerminalLaneCommit::ConsentExpired(error)
                } else {
                    TerminalLaneCommit::Unsettled(error)
                }
            }
            // The write may still apply, so nothing may be concluded from it.
            Err(_) => TerminalLaneCommit::Unsettled(SwarmError::LedgerFailed(format!(
                "Dexterity terminal lane state record exceeded {:?}",
                self.inner.config.teardown_timeout
            ))),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn terminate_claimed(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
        terminal: ModelSessionState,
        reason: &str,
        exit_code: i32,
        authority: Option<CapturedModelLaneOperation>,
        contention: CleanupContentionPolicy,
    ) -> SwarmResult<SessionEnd> {
        let drain = contention == CleanupContentionPolicy::Drain;
        let receipt_owner = CleanupReceiptOwner { instance_id, spawn_generation, terminal, reason, exit_code, authority: authority.as_ref() };
        if authority.is_some() {
            self.capture_session_stop(instance_id, spawn_generation, exit_code, reason)?;
        }
        // Fence provider work before any durable Surreal receipt can block. The
        // typed in-memory cleanup intent above survives a timed-out durable
        // write and is retried by the background/restart reconciliation path.
        {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let Some(handle) = registry
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
            else {
                self.trace_terminate(instance_id, || {
                    "err_unknown_or_stale_instance_at_cancel_fence".to_string()
                });
                return Err(SwarmError::UnknownInstance(instance_id));
            };
            if authority.is_some() {
                let valid_start = handle.cleanup.as_ref().is_some_and(|cleanup| {
                    cleanup.cloud_revocation.as_ref().is_some_and(|intent| {
                        cleanup.authoritative_start.as_ref().is_some_and(|start| {
                            start.process_uuid == intent.identity.process_uuid
                                && start.process_uuid == handle.process_record_id.as_uuid()
                        })
                    })
                });
                if !valid_start {
                    return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup no longer holds the covered process START".into()));
                }
            }
            handle.cancel.cancel();
            handle.runtime.cancel(handle.cancel.clone());
        }

        let captured_start = if authority.is_some() { Ok(()) } else { self.capture_session_stop(instance_id, spawn_generation, exit_code, reason) };
        if let Err(start_error) = captured_start {
            let (teardown, succeeded) = {
                let registry = self.inner.registry.lock().expect("registry poisoned");
                let handle = registry.get(&instance_id).filter(|handle| handle.spawn_generation == spawn_generation)
                    .ok_or(SwarmError::UnknownInstance(instance_id))?;
                (handle.teardown.clone(), handle.cleanup.as_ref().is_some_and(|cleanup| cleanup.teardown_succeeded))
            };
            if !succeeded {
                match teardown {
                    Some(teardown) => match self.run_teardown_bounded(instance_id, teardown).await {
                        Ok(()) => {
                            let mut registry = self.inner.registry.lock().expect("registry poisoned");
                            if let Some(handle) = registry.get_mut(&instance_id).filter(|handle| handle.spawn_generation == spawn_generation) {
                                if let Some(cleanup) = handle.cleanup.as_mut() { cleanup.teardown_succeeded = true; }
                            }
                        }
                        Err(error) => {
                            self.trace_terminate(instance_id, || format!("original_start_unavailable_teardown_failed: {error}"));
                            tracing::warn!(%instance_id, %spawn_generation, %error, "owned teardown remains pending without original START");
                        }
                    },
                    None => self.trace_terminate(instance_id, || "original_start_unavailable_no_teardown_handle".to_owned()),
                }
            }
            // No reclaim, STOP, terminal receipt, completed receipt, or ownership release without original authority.
            return Err(start_error);
        }

        // A failed DURABLE WRITE must not abort the RUNTIME TEARDOWN.
        //
        // The writes below precede the only step that actually tears the
        // session down (`run_teardown_bounded`). Returning early at any of them
        // can therefore orphan a live model session under a bookkeeping failure,
        // even though measurement showed that this was not the intermittent
        // teardowns==1 mechanism fixed by the single-flight owner path above.
        //
        // This coordinator already argues the same way for the bounded factory
        // create: an orphan is recoverable through process-ledger reclaim, an
        // unrecoverable state is not. So the error is DEFERRED, not dropped -
        // teardown proceeds, and the first durable-write failure is still
        // returned from the function's normal exit, so nothing is silenced.
        // The FIRST failure is kept: it is the one closest to the original cause, and later writes
        // may fail as a consequence.
        let mut deferred_durable_error: Option<SwarmError> = None;
        let lane_save = self.settle_lane_save(instance_id, spawn_generation).await;
        let lane_absent = matches!(lane_save, Ok(DexterityLaneSave::Absent));
        if let Err(err) = lane_save {
            deferred_durable_error = Some(err);
        }
        // A shutdown and the launch itself ask first. When the access of the launch has ended for good, no retry can
        // store the end of the lane, and a missing receipt no longer keeps the session. Teardown and STOP are still
        // required.
        let access_ended = if contention.may_leave_lane_open() && deferred_durable_error.is_none() {
            self.ended_launch_access(instance_id, spawn_generation).await
        } else {
            None
        };
        let mut receipt_missing = false;
        let mut receipt_failed = |deferred: &mut Option<SwarmError>, err: SwarmError| {
            if access_ended.is_some() {
                receipt_missing = true;
                self.trace_terminate(instance_id, || format!("receipt_left_out_access_ended {err}"));
            } else {
                deferred.get_or_insert(err);
            }
        };
        if let Err(err) = self
            .record_cleanup_receipt(&receipt_owner, OwnedCleanupReceipt::Pending(None))
            .await
        {
            receipt_failed(&mut deferred_durable_error, err);
        }
        if access_ended.is_none() {
            if let Err(err) = self
                .commit_terminal_lane(instance_id, spawn_generation, drain)
                .await
            {
                deferred_durable_error.get_or_insert(err);
            }
        }
        // The commit may have changed the intent. Everything below reports what the lane says.
        let (terminal, intent_reason, exit_code) =
            self.cleanup_intent(instance_id, spawn_generation)?;
        let reason = intent_reason.as_str();
        let receipt_owner = CleanupReceiptOwner {
            terminal,
            reason,
            exit_code,
            ..receipt_owner
        };

        let (
            cancel,
            runtime,
            teardown,
            teardown_succeeded,
            mut stop_succeeded,
            stop,
            ledger_lifecycle,
            process_record_id,
            parent_session_id,
        ) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let Some(handle) = registry
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
            else {
                self.trace_terminate(instance_id, || {
                    "err_unknown_or_stale_instance_at_cleanup_read".to_string()
                });
                return Err(SwarmError::UnknownInstance(instance_id));
            };
            let Some(cleanup) = handle.cleanup.as_ref() else {
                self.trace_terminate(instance_id, || {
                    "err_cleanup_metadata_disappeared".to_string()
                });
                return Err(SwarmError::LedgerFailed(format!(
                    "session {instance_id} cleanup metadata disappeared"
                )));
            };
            let step = format!(
                "cleanup_read teardown_succeeded={} stop_succeeded={} gen={} deferred_durable_err={:?}",
                cleanup.teardown_succeeded,
                cleanup.stop_succeeded,
                cleanup.owner_generation,
                deferred_durable_error.as_ref().map(|err| err.to_string())
            );
            self.trace_terminate(instance_id, || step);
            (
                handle.cancel.clone(),
                Arc::clone(&handle.runtime),
                handle.teardown.clone(),
                cleanup.teardown_succeeded,
                cleanup.stop_succeeded,
                cleanup.retained_stop.clone(),
                handle.ledger_lifecycle.clone(),
                handle.process_record_id,
                handle.parent_session_id.clone(),
            )
        };

        cancel.cancel();
        runtime.cancel(cancel.clone());

        if !teardown_succeeded {
            let Some(teardown) = teardown else {
                self.trace_terminate(instance_id, || "err_no_teardown_handle".to_string());
                return Err(SwarmError::LedgerFailed(format!(
                    "session {instance_id} cleanup has no teardown handle"
                )));
            };
            self.trace_terminate(instance_id, || "run_teardown_bounded_invoked".to_string());
            if let Err(err) = self.run_teardown_bounded(instance_id, teardown).await {
                let teardown_error = err.to_string();
                let step = format!("teardown_err {teardown_error}");
                self.trace_terminate(instance_id, || step);
                let pending_receipt_error = self
                    .record_cleanup_receipt(&receipt_owner, OwnedCleanupReceipt::Pending(Some(&teardown_error)))
                    .await
                    .err();
                let pending_receipt_context = pending_receipt_error
                    .as_ref()
                    .map(|receipt_error| {
                        format!(
                            "; cleanup_pending receipt also failed before reclaim: {receipt_error}"
                        )
                    })
                    .unwrap_or_default();
                let reclaimer = self
                    .inner
                    .process_reclaimer
                    .lock()
                    .expect("process reclaimer lock poisoned")
                    .clone();
                let Some(reclaimer) = reclaimer else {
                    self.trace_terminate(instance_id, || {
                        "err_teardown_failed_no_reclaimer".to_string()
                    });
                    return Err(match pending_receipt_error {
                        Some(receipt_error) => SwarmError::LedgerFailed(format!(
                            "{err}; cleanup_pending receipt also failed: {receipt_error}"
                        )),
                        None => err,
                    });
                };
                let trigger = if reason == LEASE_EXPIRED_REASON { ScopedReclaimTrigger::Stale } else { match terminal {
                    ModelSessionState::Cancelled => ScopedReclaimTrigger::OperatorCancel,
                    ModelSessionState::Failed => ScopedReclaimTrigger::Failure,
                    _ => ScopedReclaimTrigger::Close,
                }};
                let reclaim_scope = self
                    .inner
                    .model_lane_store
                    .as_ref()
                    .and_then(|store| store.access().exact_read_scope())
                    .map(crate::process_ledger::ReclaimResourceScope::from_exact)
                    .transpose()
                    .map_err(|scope_error| {
                        SwarmError::LedgerFailed(format!(
                            "session {instance_id} teardown failed ({teardown_error}); exact-process reclaim scope is invalid: {scope_error}{pending_receipt_context}"
                        ))
                    })?
                    .ok_or_else(|| {
                        SwarmError::LedgerFailed(format!(
                            "session {instance_id} teardown failed ({teardown_error}); exact-process reclaim requires an exact ModelLane resource scope{pending_receipt_context}"
                        ))
                    })?;
                let report = tokio::time::timeout(
                    self.inner.config.teardown_timeout,
                    reclaimer.run_process(
                        &reclaim_scope,
                        &parent_session_id,
                        process_record_id.as_uuid(),
                        trigger,
                    ),
                )
                .await
                .map_err(|_| {
                    SwarmError::LedgerFailed(format!(
                        "session {instance_id} teardown failed ({teardown_error}); exact-process reclaim exceeded {:?}{pending_receipt_context}",
                        self.inner.config.teardown_timeout,
                    ))
                })?
                .map_err(|reclaim_error| {
                        SwarmError::LedgerFailed(format!(
                            "session {instance_id} teardown failed ({teardown_error}); exact-process reclaim failed: {reclaim_error}{pending_receipt_context}"
                        ))
                    })?;
                let reclaimed = report.processes_reclaimed.as_slice();
                let reclaimed_durably = matches!(
                    reclaimed,
                    [process]
                        if process.process_uuid == process_record_id.as_uuid()
                            && process.kill_result == ScopedKillOutcome::Killed
                            && process.stop_event_kind == Some(LedgerEventKind::Stop)
                );
                if !reclaimed_durably {
                    self.trace_terminate(instance_id, || "err_reclaim_not_durable".to_string());
                    return Err(SwarmError::LedgerFailed(format!(
                        "session {instance_id} teardown failed ({teardown_error}); exact-process reclaim did not prove kill plus durable STOP: {reclaimed:?}{pending_receipt_context}"
                    )));
                }
                self.trace_terminate(instance_id, || "reclaim_ok_durable".to_string());
                {
                    let mut registry = self.inner.registry.lock().expect("registry poisoned");
                    let handle = registry
                        .get_mut(&instance_id)
                        .filter(|handle| handle.spawn_generation == spawn_generation)
                        .ok_or(SwarmError::UnknownInstance(instance_id))?;
                    let cleanup = handle.cleanup.as_mut().expect("cleanup initialized");
                    cleanup.teardown_succeeded = true;
                    cleanup.stop_succeeded = true;
                    if let Some(intent) = &mut cleanup.cloud_revocation {
                        intent.stop = Some(CloudRevocationStopAck { process_uuid: process_record_id.as_uuid(), spawn_generation });
                    }
                }
                stop_succeeded = true;
                if let Err(err) = self
                    .record_cleanup_receipt(
                        &receipt_owner,
                        OwnedCleanupReceipt::ExactProcessReclaimSucceeded(&teardown_error),
                    )
                    .await
                {
                    receipt_failed(&mut deferred_durable_error, err);
                }
            } else {
                self.trace_terminate(instance_id, || "teardown_ok".to_string());
                {
                    let mut registry = self.inner.registry.lock().expect("registry poisoned");
                    let handle = registry
                        .get_mut(&instance_id)
                        .filter(|handle| handle.spawn_generation == spawn_generation)
                        .ok_or(SwarmError::UnknownInstance(instance_id))?;
                    handle
                        .cleanup
                        .as_mut()
                        .expect("cleanup initialized")
                        .teardown_succeeded = true;
                }
                // The process is gone, so its STOP must follow whatever happens to this receipt.
                if let Err(err) = self
                    .record_cleanup_receipt(
                        &receipt_owner,
                        OwnedCleanupReceipt::TeardownSucceeded(None),
                    )
                    .await
                {
                    receipt_failed(&mut deferred_durable_error, err);
                }
            }
        } else {
            self.trace_terminate(instance_id, || {
                "teardown_skipped_already_succeeded".to_string()
            });
        }

        if !stop_succeeded {
            let stop_result = self.persist_session_stop(
                instance_id, spawn_generation, ledger_lifecycle, stop, exit_code, reason,
            ).await;
            let acknowledged = stop_result.is_ok();
            if let Err(err) = stop_result {
                let mut detail = err.to_string();
                // The store may hold a STOP of this process although none was acknowledged here: that
                // of a reclaimer whose answer was given up on, or this session's own STOP whose
                // acknowledgement was lost. A new attempt can then be refused every time, and only
                // the stored row can end the cleanup. A revocation needs the acknowledgement of its
                // own STOP.
                let process_uuid = process_record_id.as_uuid();
                let closed = receipt_owner.authority.is_none()
                    && Box::pin(self.process_is_durably_closed(instance_id, process_uuid)).await;
                if closed {
                    detail = format!(
                        "this session's own STOP was not acknowledged ({detail}); the store already holds a durable STOP of process {process_uuid}"
                    );
                }
                let receipt = self
                    .record_cleanup_receipt(
                        &receipt_owner,
                        OwnedCleanupReceipt::TeardownSucceeded(Some(&detail)),
                    )
                    .await;
                if let Err(receipt_err) = &receipt {
                    detail = format!("{detail}; its cleanup receipt also failed: {receipt_err}");
                }
                // The receipt records that a stored STOP without an acknowledgement ended the
                // process, and the cleanup does not go on when that write fails. While the lane save
                // is undecided no receipt is written; that is only logged and the cleanup goes on.
                if !closed || receipt.is_err() {
                    return Err(SwarmError::LedgerFailed(detail));
                }
                self.trace_terminate(instance_id, || "stop_already_durable".to_string());
            }
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry
                .get_mut(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .ok_or(SwarmError::UnknownInstance(instance_id))?;
            let cleanup = handle.cleanup.as_mut().expect("cleanup initialized");
            cleanup.stop_succeeded = true;
            // Without the acknowledgement, a revocation repeated while this session is still registered is refused until
            // an ordinary owner has finished the cleanup. After that the stored STOP proves the end.
            if let Some(intent) = cleanup.cloud_revocation.as_mut().filter(|_| acknowledged) {
                intent.stop = Some(CloudRevocationStopAck { process_uuid: process_record_id.as_uuid(), spawn_generation });
            }
        }

        // A save that timed out may be applied after the first look. Look again before the session
        // goes, so a lane that did appear is closed instead of staying open without an owner.
        if lane_absent {
            let closed = match self.settle_lane_save(instance_id, spawn_generation).await {
                Ok(_) if access_ended.is_some() => Ok(()),
                Ok(_) => {
                    self.commit_terminal_lane(instance_id, spawn_generation, drain)
                        .await
                }
                Err(err) => Err(err),
            };
            if let Err(err) = closed {
                deferred_durable_error.get_or_insert(err);
            }
        }
        let (terminal, intent_reason, exit_code) =
            self.cleanup_intent(instance_id, spawn_generation)?;
        let reason = intent_reason.as_str();
        let receipt_owner = CleanupReceiptOwner {
            terminal,
            reason,
            exit_code,
            ..receipt_owner
        };

        // Runtime teardown and the process-ledger STOP are complete, but a
        // failed durable cleanup/lane write means terminalization is not. Keep
        // the handle fenced in Cancelling with its original cleanup intent so
        // coordinator-owned retry can re-run only the missing persistence and
        // then commit completion/eviction. Removing the handle here destroys
        // the sole in-memory retry state while the durable lane can still be
        // Ready.
        if let Some(err) = deferred_durable_error {
            let detail = err.to_string();
            if let Err(receipt_err) = self
                .record_cleanup_receipt(&receipt_owner, OwnedCleanupReceipt::Pending(Some(&detail)))
                .await
            {
                self.trace_terminate(instance_id, || {
                    format!(
                        "retained_after_deferred_durable_err receipt_update_failed={receipt_err} original={detail}"
                    )
                });
                return Err(SwarmError::LedgerFailed(format!(
                    "{detail}; retaining cleanup-pending receipt also failed: {receipt_err}"
                )));
            }
            self.trace_terminate(instance_id, || {
                format!("retained_after_deferred_durable_err {detail}")
            });
            return Err(err);
        }
        let lane_without_end = match access_ended {
            Some(ended) => {
                self.lane_without_stored_end(instance_id, spawn_generation, ended)
                    .await?
            }
            None => false,
        };

        let (terminal_event_id, resource_evicted_event_id) = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            let cleanup = registry
                .get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .and_then(|handle| handle.cleanup.as_ref())
                .ok_or_else(|| {
                    SwarmError::LedgerFailed(format!(
                        "session {instance_id} lost cleanup event identity before terminal emission"
                    ))
                })?;
            (cleanup.terminal_event_id, cleanup.resource_evicted_event_id)
        };

        // Commit terminal + eviction events before removing the retryable
        // session handle. If the durable outbox rejects either event, the
        // producer observes EventSinkFailed and a later cleanup pass can retry.
        match terminal {
            ModelSessionState::Completed => self.emit_event(SwarmEvent::SessionCompleted {
                instance_id,
                event_id: Some(terminal_event_id),
            })?,
            ModelSessionState::Failed => self.emit_event(SwarmEvent::SessionFailed {
                instance_id,
                error: reason.to_string(),
                event_id: Some(terminal_event_id),
            })?,
            ModelSessionState::Cancelled => self.emit_event(SwarmEvent::SessionCancelled {
                instance_id,
                reason: reason.to_string(),
                event_id: Some(terminal_event_id),
            })?,
            _ => {}
        }
        self.emit_event(SwarmEvent::ResourceEvicted {
            instance_id,
            terminal_state: terminal,
            event_id: Some(resource_evicted_event_id),
        })?;

        // `completed` is the restart scan's exclusion boundary. Persist it only
        // after BOTH stable-ID terminal outbox rows have committed; otherwise a
        // crash or closed bridge between this receipt and event emission would
        // make restart reconciliation permanently skip missing telemetry.
        let producer = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            registry.get(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .and_then(|handle| handle.validator_producer.clone())
        };
        if let Some(producer) = producer {
            await_session_revocation(
                self.inner.config.teardown_timeout,
                producer.authorization.revoke(),
            )
            .await?;
        }
        // Without the end of its lane the cleanup is not complete, and its receipt stays pending.
        let last_receipt = if lane_without_end {
            OwnedCleanupReceipt::Pending(access_ended)
        } else {
            OwnedCleanupReceipt::Completed { terminal_ack: terminal_event_id, eviction_ack: resource_evicted_event_id }
        };
        let mut last_error = None;
        if let Err(err) = self.record_cleanup_receipt(&receipt_owner, last_receipt).await {
            receipt_failed(&mut last_error, err);
        }
        if let Some(err) = last_error {
            return Err(err);
        }
        // The session stays registered until here, so nothing writes any more once it is gone.
        Box::pin(self.checkpoint_ended_session(instance_id, spawn_generation)).await;

        // Only terminalize and release capacity after teardown, STOP, and the
        // durable completed receipt and terminal outbox commits have succeeded.
        let handle = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let Some(current) = registry.get(&instance_id) else {
                return Err(SwarmError::UnknownInstance(instance_id));
            };
            if current.spawn_generation != spawn_generation {
                return Err(SwarmError::UnknownInstance(instance_id));
            }
            registry
                .remove(&instance_id)
                .ok_or(SwarmError::UnknownInstance(instance_id))?
        };
        self.inner
            .release_committed_memory(handle.committed_memory_bytes);

        // Prune per-instance accounting now that the instance is terminal so the
        // respawn + signature maps cannot grow without bound (C5). Only the count of an
        // expired lease stays until the respawn limit is passed, or it could never be.
        let counts_on = handle.cleanup.as_ref().is_some_and(|cleanup| {
            cleanup.stop_metadata.get("respawn_storm_capped") == Some(&serde_json::Value::Bool(false))
        });
        {
            let mut acc = self.inner.accounting.lock().expect("accounting poisoned");
            if !counts_on {
                acc.respawns.remove(&instance_id);
            }
            acc.last_failure_signature.remove(&instance_id);
        }

        self.trace_terminate(instance_id, || "completed_ok".to_string());
        // Only the switch from an expired completion keeps the process exit apart from the ending.
        let expired = handle
            .cleanup
            .as_ref()
            .is_some_and(|cleanup| cleanup.process_exit.is_some());
        // The permit is released as `handle` drops at end of scope.
        Ok(if lane_without_end || receipt_missing {
            SessionEnd::AccessEnded
        } else if expired {
            SessionEnd::CompletionExpired
        } else {
            SessionEnd::Closed
        })
    }

    /// Records where a launched lane stands. The launch waits a short time for it; after that it goes on in a task
    /// of its own, until its limit, the end of the lane or the shutdown.
    async fn checkpoint_launch(
        &self,
        store: &ModelLaneStore,
        run_id: String,
        lane_id: String,
        create: impl std::future::Future<Output = Option<Box<CapturedModelLaneOperation>>>,
    ) {
        let checkpoints = &self.inner.checkpoints;
        let limit = CHECKPOINT_LIMIT.min(self.inner.config.teardown_timeout);
        let wait_until = tokio::time::Instant::now() + limit;
        // Only the task of the caller holds it.
        let create = match checkpoints.run(limit, false, |_| create).await {
            LimitedCheckpoint::Finished(create) => create,
            LimitedCheckpoint::LeftOut => return,
            LimitedCheckpoint::TimedOut(limit) => {
                let reason = format!("the workspace Create of the caller took longer than {limit:?}");
                return warn_checkpoint_missing(&run_id, &lane_id, &reason);
            }
        };
        let running = Arc::new(tokio::sync::Mutex::new(()));
        let guard = Arc::clone(&running)
            .try_lock_owned()
            .expect("nobody else knows this lock yet");
        let launch = Arc::new(LaunchCheckpoint {
            lane_ended: CancellationToken::new(),
            running: Arc::clone(&running),
        });
        let lane = (run_id, lane_id);
        checkpoints
            .launches
            .lock()
            .expect("launch checkpoints poisoned")
            .insert(lane.clone(), Arc::clone(&launch));
        tokio::spawn({
            let (coordinator, store, lane) = (self.clone(), store.clone(), lane.clone());
            async move {
                let _guard = guard;
                tokio::select! {
                    biased;
                    _ = launch.lane_ended.cancelled() => {}
                    _ = coordinator.checkpoint_lane(&store, &lane.0, &lane.1, false, LAUNCH_CHECKPOINT_LIMIT, create) => {}
                }
                let mut launches = coordinator
                    .inner
                    .checkpoints
                    .launches
                    .lock()
                    .expect("launch checkpoints poisoned");
                if launches.get(&lane).is_some_and(|known| Arc::ptr_eq(known, &launch)) {
                    launches.remove(&lane);
                }
            }
        });
        if tokio::time::timeout_at(wait_until, running.lock()).await.is_err() {
            tracing::info!(
                target: "handshake_core::swarm_orchestration",
                run_id = %lane.0,
                lane_id = %lane.1,
                "the recovery checkpoint of a launch takes longer than {limit:?}; it is stored behind the launch"
            );
        }
    }

    /// Records where a lane stands. The lane itself is already stored, so a failure is only logged.
    async fn checkpoint_lane(
        &self,
        store: &ModelLaneStore,
        run_id: &str,
        lane_id: &str,
        at_end: bool,
        limit: Duration,
        create: Option<Box<CapturedModelLaneOperation>>,
    ) {
        use crate::storage::surreal::{with_captured_model_lane_operation, SurrealStorage};

        let checkpoint = self.inner.checkpoints.run(limit, at_end, |deadline| {
            SurrealStorage::with_operation_deadline(deadline, async move {
                #[cfg(any(test, feature = "test-utils"))]
                while self.inner.stall_checkpoints.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let Some(create) = create else {
                    return Err("the caller has no workspace Create for it".to_owned());
                };
                with_captured_model_lane_operation(
                    store.surreal_storage(),
                    *create,
                    store.capture_lane_checkpoint(run_id, lane_id),
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
            })
        });
        let reason = match checkpoint.await {
            LimitedCheckpoint::Finished(Ok(())) | LimitedCheckpoint::LeftOut => return,
            LimitedCheckpoint::Finished(Err(reason)) => reason,
            LimitedCheckpoint::TimedOut(limit) => format!("it took longer than {limit:?}"),
        };
        warn_checkpoint_missing(run_id, lane_id, &reason);
    }

    /// The checkpoint of a lane without a process, after its launch. A failed start gets none.
    async fn checkpoint_no_os_lane(&self, store: &ModelLaneStore, lane: &ModelLaneRecord) {
        if matches!(
            lane.status,
            ModelLaneStatus::Completed | ModelLaneStatus::Failed | ModelLaneStatus::Cancelled
        ) {
            return;
        }
        let create = async {
            self.capture_workspace_create()
                .map(|create| create.operation)
        };
        self.checkpoint_launch(store, lane.run_id.clone(), lane.lane_id.clone(), create)
            .await;
    }

    /// The checkpoint of a session's lane, after everything of its launch is stored.
    async fn checkpoint_launched_session(
        &self,
        instance_id: ModelInstanceId,
        spawn_generation: u64,
    ) {
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return;
        };
        let lane = {
            let registry = self.inner.registry.lock().expect("registry poisoned");
            registry
                .get(&instance_id)
                .filter(|handle| {
                    handle.spawn_generation == spawn_generation
                        && handle.dexterity_model_lane_persisted
                        && handle.cleanup.is_none()
                })
                .and_then(|handle| {
                    handle
                        .dexterity_run_id
                        .clone()
                        .zip(handle.dexterity_lane_id.clone())
                })
        };
        let Some((run_id, lane_id)) = lane else {
            return;
        };
        let create = async {
            let create = match self.capture_workspace_create() {
                Some(create) => Some(create),
                None => {
                    self.create_of_update_caller(
                        instance_id,
                        Some(spawn_generation),
                        "the session was launched under an Update without a workspace Create; its lane gets no checkpoint",
                    )
                    .await
                }
            };
            create.map(|create| create.operation)
        };
        self.checkpoint_launch(store, run_id, lane_id, create).await;
    }

    /// The checkpoint of a lane whose end this session has stored, under the operation that stored it. The
    /// end of a revoked cloud lane is stored by the revocation and gets none.
    async fn checkpoint_ended_session(&self, instance_id: ModelInstanceId, spawn_generation: u64) {
        let Some(store) = self.inner.model_lane_store.as_ref() else {
            return;
        };
        let ended = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            registry
                .get_mut(&instance_id)
                .filter(|handle| handle.spawn_generation == spawn_generation)
                .and_then(|handle| {
                    let cleanup = handle
                        .cleanup
                        .as_mut()
                        .filter(|cleanup| cleanup.terminal_lane_committed)?;
                    let lane = handle
                        .dexterity_run_id
                        .clone()
                        .zip(handle.dexterity_lane_id.clone())?;
                    Some((lane, cleanup.checkpoint_create.take()))
                })
        };
        let Some(((run_id, lane_id), create)) = ended else {
            return;
        };
        let limit = CHECKPOINT_LIMIT.min(self.inner.config.teardown_timeout);
        self.checkpoint_lane(store, &run_id, &lane_id, true, limit, create)
            .await;
    }

    async fn run_teardown_bounded(
        &self,
        instance_id: ModelInstanceId,
        teardown: SessionTeardown,
    ) -> SwarmResult<()> {
        let mut owned = tokio::spawn(async move { teardown().await });
        match tokio::time::timeout(self.inner.config.teardown_timeout, &mut owned).await {
            Ok(Ok(result)) => result,
            Ok(Err(join_error)) => Err(SwarmError::LedgerFailed(format!(
                "session {instance_id} owned teardown task failed to join: {join_error}"
            ))),
            Err(_) => {
                owned.abort();
                let _ = owned.await;
                Err(SwarmError::LedgerFailed(format!(
                    "session {instance_id} teardown exceeded {:?}; owned task was aborted and joined, cleanup remains retryable",
                    self.inner.config.teardown_timeout
                )))
            }
        }
    }

    /// Writes one cleanup receipt. A receipt's lane is immutable, so while it is undecided whether
    /// this session's lane was saved, nothing is written: a restarted routing stage has an older row
    /// under the same lane id, and a receipt naming it would refuse every later one. The cleanup
    /// keeps the failed decision as its error, so it never reaches `Completed` in that state.
    ///
    /// The receipt of a revocation needs the operation of that revocation. For an owner without it nothing is written
    /// either: the receipt stays open and `settle_cloud_revocation_cleanup` completes it when the revocation is repeated.
    async fn record_cleanup_receipt(
        &self,
        owner: &CleanupReceiptOwner<'_>,
        phase: OwnedCleanupReceipt<'_>,
    ) -> SwarmResult<()> {
        if let Some(store) = self.inner.model_lane_store.as_ref() {
            let instance_id = owner.instance_id;
            let (
                lane_id,
                lane_undecided,
                process_uuid,
                terminal_event_id,
                resource_evicted_event_id,
                cloud,
            ) = {
                let registry = self.inner.registry.lock().expect("registry poisoned");
                let handle = registry
                    .get(&instance_id)
                    .filter(|handle| handle.spawn_generation == owner.spawn_generation)
                    .ok_or(SwarmError::UnknownInstance(instance_id))?;
                let cleanup = handle.cleanup.as_ref().ok_or_else(|| {
                    SwarmError::LedgerFailed(format!(
                        "session {instance_id} cleanup receipt requested without cleanup state"
                    ))
                })?;
                let lane_id = handle
                    .dexterity_lane_id
                    .clone()
                    .filter(|_| !cleanup.receipts_without_lane);
                let lane_undecided = lane_id.is_some()
                    && cleanup.cloud_revocation.is_none()
                    && !matches!(
                        *handle.dexterity_lane_save.borrow(),
                        DexterityLaneSave::Saved | DexterityLaneSave::Absent
                    );
                (
                    lane_id,
                    lane_undecided,
                    handle.process_record_id.as_uuid(),
                    cleanup.terminal_event_id,
                    cleanup.resource_evicted_event_id,
                    cleanup.cloud_revocation.as_ref().map(|intent| (intent.clone(), cleanup.authoritative_start.clone())),
                )
            };
            if lane_undecided {
                self.trace_terminate(instance_id, || {
                    "cleanup_receipt_withheld_lane_save_undecided".to_string()
                });
                // Only this phase carries a process ledger error. The others may quote the runtime.
                let ledger_error = match &phase {
                    OwnedCleanupReceipt::TeardownSucceeded(error) => *error,
                    _ => None,
                };
                tracing::warn!(
                    target: "handshake_core::swarm_orchestration",
                    %instance_id,
                    %process_uuid,
                    ledger_error,
                    "no cleanup receipt is written while the lane save of this session is undecided"
                );
                return Ok(());
            }
            if cloud.is_some() && owner.authority.is_none() {
                if let OwnedCleanupReceipt::TeardownSucceeded(Some(ledger_error)) = &phase {
                    tracing::warn!(
                        target: "handshake_core::swarm_orchestration",
                        %instance_id,
                        %process_uuid,
                        ledger_error,
                        "the STOP of a revoked cloud session was not acknowledged"
                    );
                }
                return Ok(());
            }
            let write = async {
                if let Some((intent, start)) = cloud {
                    let captured = owner.authority.cloned().ok_or_else(|| SwarmError::LedgerFailed("CX-MM-007 cleanup owner is missing its original request authority".into()))?;
                    let start = start.ok_or_else(|| SwarmError::LedgerFailed("CX-MM-007 cleanup receipt requires its retained START".into()))?;
                    if intent.identity.instance_id != instance_id || intent.identity.process_uuid != process_uuid
                        || start.process_uuid != process_uuid || lane_id.as_deref() != Some(intent.identity.lane_id.as_str())
                        || owner.terminal != ModelSessionState::Cancelled || owner.exit_code != -1 || owner.reason != intent.identity.reason
                    {
                        return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup receipt target or START changed".into()));
                    }
                    let target = CloudRevocationCleanupTarget { identity: intent.identity, start };
                    return crate::storage::surreal::with_captured_model_lane_operation(store.surreal_storage(), captured, async move {
                        if Self::cloud_revocation_cleanup_authority(store)? != intent.authority {
                            return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup owner authority no longer matches its intent".into()));
                        }
                        let phase = match phase {
                            OwnedCleanupReceipt::Pending(error) => CloudRevocationCleanupPhase::Pending(error.map(str::to_owned)),
                            OwnedCleanupReceipt::TeardownSucceeded(error) => CloudRevocationCleanupPhase::TeardownSucceeded(error.map(str::to_owned)),
                            OwnedCleanupReceipt::ExactProcessReclaimSucceeded(error) => CloudRevocationCleanupPhase::ExactProcessReclaimSucceeded(error.to_owned()),
                            OwnedCleanupReceipt::Completed { terminal_ack, eviction_ack } => {
                                let stop = intent.stop.filter(|stop| stop.process_uuid == process_uuid && stop.spawn_generation == owner.spawn_generation)
                                    .ok_or_else(|| SwarmError::LedgerFailed("CX-MM-007 cleanup completion requires its owned STOP acknowledgment".into()))?;
                                if terminal_ack != terminal_event_id || eviction_ack != resource_evicted_event_id || terminal_ack == eviction_ack {
                                    return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup completion outbox acknowledgments do not match its stable IDs".into()));
                                }
                                let proof = CloudRevocationCleanupCompletionProof { target, stop, terminal_event_id, resource_evicted_event_id };
                                return store.record_cloud_revocation_cleanup_completion(proof).await.map(|_| ())
                                    .map_err(|error| SwarmError::LedgerFailed(format!("session cleanup receipt persistence failed: {error}")));
                            }
                        };
                        store.record_cloud_revocation_cleanup_progress(CloudRevocationCleanupProgress {
                            target, terminal_event_id, resource_evicted_event_id, phase,
                        }).await.map(|_| ()).map_err(|error| SwarmError::LedgerFailed(format!("session cleanup receipt persistence failed: {error}")))
                    }).await;
                }
                if owner.authority.is_some() {
                    return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup owner lost its typed intent".into()));
                }
                let (status, last_error) = match phase {
                    OwnedCleanupReceipt::Pending(error) => ("cleanup_pending", error),
                    OwnedCleanupReceipt::TeardownSucceeded(error) => ("teardown_succeeded", error),
                    OwnedCleanupReceipt::ExactProcessReclaimSucceeded(error) => ("exact_process_reclaim_succeeded", Some(error)),
                    OwnedCleanupReceipt::Completed { .. } => ("completed", None),
                };
                store.record_session_cleanup_receipt(
                    &instance_id.to_string(), lane_id.as_deref(), process_uuid, terminal_event_id, resource_evicted_event_id,
                    status, &format!("{:?}", owner.terminal), owner.reason, owner.exit_code, last_error,
                ).await.map_err(|err| SwarmError::LedgerFailed(format!("session cleanup receipt persistence failed: {err}")))
            };
            tokio::time::timeout(
                self.inner.config.teardown_timeout,
                write,
            )
            .await
            .map_err(|_| {
                SwarmError::LedgerFailed(format!(
                    "session cleanup receipt persistence exceeded {:?}",
                    self.inner.config.teardown_timeout
                ))
            })??;
        } else if owner.authority.is_some() {
            return Err(SwarmError::LedgerFailed("CX-MM-007 cleanup owner has no ModelLaneStore".into()));
        }
        Ok(())
    }

    pub async fn retry_pending_session_cleanups(&self) -> SwarmResult<()> {
        let mut errors = Vec::new();
        if let Err(error) = self.retry_pending_orphan_cleanups().await {
            errors.push(format!("orphan cleanup class: {error}"));
        }
        for cleanup in self.unfinished_session_cleanups().await {
            if let Err(error) = self.retry_session_cleanup(&cleanup).await {
                errors.push(format!("{}: {error}", cleanup.instance_id));
            }
        }
        if !errors.is_empty() {
            return Err(SwarmError::LedgerFailed(format!(
                "session cleanup retry batch left failures: {}",
                errors.join(" | ")
            )));
        }
        Ok(())
    }

    /// The retry pass before a routing execution goes on. Only a cleanup of the same execution, or of
    /// an instance that a launch is about to reuse, can hold it up. Every other cleanup is offered the
    /// caller's operation as well, for a bounded time, and its failure is only logged.
    async fn retry_session_cleanups_for_routing(
        &self,
        execution_id: &str,
        launches: &[super::routing_execution::ModelLaneRoutingStageLaunch],
    ) -> SwarmResult<()> {
        let reused: std::collections::HashSet<ModelInstanceId> = launches
            .iter()
            .filter_map(|launch| launch.request.as_ref())
            .map(|request| request.instance_id)
            .collect();
        let (blocking_orphans, other_orphans): (Vec<_>, Vec<_>) = self
            .inner
            .orphan_cleanups
            .lock()
            .expect("orphan cleanups poisoned")
            .iter()
            .map(|(cleanup_id, cleanup)| (*cleanup_id, cleanup.instance_id))
            .partition(|(_, instance_id)| reused.contains(instance_id));
        let (blocking, other): (Vec<_>, Vec<_>) = self
            .unfinished_session_cleanups()
            .await
            .into_iter()
            .partition(|cleanup| {
                cleanup.routing_execution_id.as_deref() == Some(execution_id)
                    || reused.contains(&cleanup.instance_id)
            });

        let mut errors = Vec::new();
        for (cleanup_id, instance_id) in blocking_orphans {
            if let Err(error) = retry_orphan_if_pending(&self.inner, cleanup_id).await {
                errors.push(format!("orphan {instance_id}: {error}"));
            }
        }
        for cleanup in &blocking {
            if let Err(error) = self.retry_session_cleanup(cleanup).await {
                errors.push(format!("{}: {error}", cleanup.instance_id));
            }
        }
        if !errors.is_empty() {
            return Err(SwarmError::LedgerFailed(format!(
                "session cleanup retry batch left failures: {}",
                errors.join(" | ")
            )));
        }

        let log = |instance_id: ModelInstanceId, error: SwarmError| {
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %instance_id,
                %execution_id,
                %error,
                "a cleanup that does not belong to this routing execution remains pending"
            );
        };
        // Leaving the wait early loses nothing: a session cleanup runs in a task of its own, and an
        // orphan that is given up here is free for the next pass.
        let others = futures::future::join(
            futures::future::join_all(other_orphans.into_iter().map(
                |(cleanup_id, instance_id)| async move {
                    if let Err(error) = retry_orphan_if_pending(&self.inner, cleanup_id).await {
                        log(instance_id, error);
                    }
                },
            )),
            futures::future::join_all(other.into_iter().map(|cleanup| async move {
                if let Err(error) = self.retry_session_cleanup(&cleanup).await {
                    log(cleanup.instance_id, error);
                }
            })),
        );
        let bound = self.inner.config.teardown_timeout;
        if tokio::time::timeout(bound, others).await.is_err() {
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %execution_id,
                ?bound,
                "cleanups that do not belong to this routing execution are still running"
            );
        }
        Ok(())
    }

    /// The ordinary cleanups that have not finished yet. A revocation retries its own.
    async fn unfinished_session_cleanups(&self) -> Vec<UnfinishedSessionCleanup> {
        let unfinished = self
            .inner
            .registry
            .lock()
            .expect("registry poisoned")
            .iter()
            .filter_map(|(instance_id, handle)| {
                let cleanup = handle
                    .cleanup
                    .as_ref()
                    .filter(|cleanup| cleanup.cloud_revocation.is_none())?;
                Some(UnfinishedSessionCleanup {
                    instance_id: *instance_id,
                    spawn_generation: handle.spawn_generation,
                    routing_execution_id: handle
                        .routing_attempt
                        .as_ref()
                        .map(|attempt| attempt.execution_id.clone()),
                    terminal: cleanup.terminal,
                    reason: cleanup.reason.clone(),
                    exit_code: cleanup.exit_code,
                })
            })
            .collect();

        #[cfg(any(test, feature = "test-utils"))]
        let cleanup_retry_pause = {
            self.inner
                .cleanup_retry_after_snapshot_pause
                .lock()
                .expect("cleanup retry snapshot pause poisoned")
                .take()
        };
        #[cfg(any(test, feature = "test-utils"))]
        if let Some((arrived, release)) = cleanup_retry_pause {
            arrived.notify_one();
            release.notified().await;
        }
        unfinished
    }

    async fn retry_session_cleanup(&self, cleanup: &UnfinishedSessionCleanup) -> SwarmResult<()> {
        match self
            .terminate_with_contention(
                cleanup.instance_id,
                cleanup.terminal,
                &cleanup.reason,
                cleanup.exit_code,
                Some(cleanup.spawn_generation),
                CleanupContentionPolicy::SkipIfOwned,
                None,
            )
            .await
        {
            Ok(_) | Err(SwarmError::UnknownInstance(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }
}



/// A stored stage outcome stands whatever becomes of the session behind it. Logs a cleanup that failed
/// after it, which stays pending and retryable, and gives its error back.
fn log_cleanup_after_stored_stage(
    execution_id: &str,
    instance_id: ModelInstanceId,
    cleanup: SwarmResult<()>,
) -> Option<SwarmError> {
    match cleanup {
        Ok(()) | Err(SwarmError::UnknownInstance(_)) => None,
        Err(error) => {
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %execution_id,
                %instance_id,
                %error,
                "the routing stage outcome is stored; its session cleanup remains pending"
            );
            Some(error)
        }
    }
}

fn process_engine_kind_for_request(request: &SpawnRequest) -> ProcessEngineKind {
    match request.provider {
        Some(ProviderKind::OfficialCli) => ProcessEngineKind::OfficialCliBridge,
        Some(ProviderKind::ByokCloud) => ProcessEngineKind::HelperSubprocess,
        Some(ProviderKind::ExternalCompat) => ProcessEngineKind::ExternalCompat,
        Some(ProviderKind::Local) | None => match request.runtime_binding.adapter_id() {
            "candle" => ProcessEngineKind::Candle,
            _ => ProcessEngineKind::LlamaCpp,
        },
    }
}

fn model_lane_terminal_status(terminal: ModelSessionState) -> Option<ModelLaneStatus> {
    match terminal {
        ModelSessionState::Completed => Some(ModelLaneStatus::Completed),
        ModelSessionState::Failed => Some(ModelLaneStatus::Failed),
        ModelSessionState::Cancelled => Some(ModelLaneStatus::Cancelled),
        _ => None,
    }
}

impl Inner {
    fn budget(&self) -> RunBudget {
        *self.budget.lock().expect("budget poisoned")
    }

    /// Takes the work-unit share of a launch. A launch without a work packet and microtask has no work unit.
    fn hold_work_unit(&self, request: &SpawnRequest) -> Result<Option<WorkUnitHold>, String> {
        let key = (request.wp_id.clone(), request.mt_id.clone());
        if key == (None, None) {
            return Ok(None);
        }
        let ceiling = self.budget().max_concurrent_work_units;
        let mut units = self.work_units.lock().expect("work units poisoned");
        if !units.contains_key(&key) && ceiling.is_some_and(|ceiling| units.len() >= ceiling) {
            return Err("work_units".to_string());
        }
        *units.entry(key.clone()).or_insert(0) += 1;
        Ok(Some(WorkUnitHold {
            units: Arc::clone(&self.work_units),
            key,
        }))
    }

    fn hold_cold_start(&self) -> Result<ColdStartHold, String> {
        let budget = self.budget();
        let ceiling = budget
            .refuse_saturated_cold_start
            .then_some(budget.max_concurrent_cold_starts);
        self.cold_starts_in_flight
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |booting| {
                match ceiling {
                    Some(ceiling) if booting >= ceiling => None,
                    _ => Some(booting + 1),
                }
            })
            .map_err(|_| "cold_start".to_string())?;
        Ok(ColdStartHold(Arc::clone(&self.cold_starts_in_flight)))
    }

    /// No provider reports what a call costs, so under a cost limit a paid cloud launch cannot be checked and
    /// is refused, as an unestimated local launch is refused under a memory limit.
    fn unmeasured_cost_dimension(&self, request: &SpawnRequest) -> Option<String> {
        (self.budget().max_total_cost_micros.is_some()
            && request.provider == Some(ProviderKind::ByokCloud))
        .then(|| "cost_unmeasured".to_string())
    }

    fn exhausted_global_budget_dimension(&self) -> Option<String> {
        let budget = self.budget();
        let acc = self.accounting.lock().expect("accounting poisoned");
        if let Some(max) = budget.max_total_tokens {
            if acc.tokens_used >= max {
                return Some("tokens".to_string());
            }
        }
        if let Some(max) = budget.max_total_cost_micros {
            if acc.cost_micros_used >= max {
                return Some("cost".to_string());
            }
        }
        None
    }

    /// Reserve committed memory before factory/model/VM creation. The caller
    /// must release the same amount on every later rollback or teardown path.
    /// A zero reservation is a no-op so requests without estimates stay
    /// backward-compatible.
    fn try_reserve_committed_memory(&self, bytes: u64) -> Result<(), String> {
        if bytes == 0 {
            return Ok(());
        }
        // Charged also without a ceiling, so that a ceiling set later counts the sessions that already run.
        let max = self.budget().max_committed_memory_bytes;
        let mut acc = self.accounting.lock().expect("accounting poisoned");
        let next = acc.committed_memory_bytes_used.saturating_add(bytes);
        if max.is_some_and(|max| next > max) {
            return Err("committed_memory".to_string());
        }
        acc.committed_memory_bytes_used = next;
        Ok(())
    }

    /// Release a previous committed-memory reservation. Saturating subtraction
    /// keeps teardown idempotent under defensive double-release bugs while still
    /// preserving no-overcommit on the normal single-release path.
    fn release_committed_memory(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut acc = self.accounting.lock().expect("accounting poisoned");
        acc.committed_memory_bytes_used = acc.committed_memory_bytes_used.saturating_sub(bytes);
    }

    /// Counts one expired lease of `instance_id` and returns what its STOP says about it: the
    /// trigger, and whether the instance has now expired more often than it may be respawned.
    fn record_lease_expiry(
        &self,
        instance_id: ModelInstanceId,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut acc = self.accounting.lock().expect("accounting poisoned");
        let count = acc.respawns.entry(instance_id).or_insert(0);
        *count = count.saturating_add(1);
        let capped = *count > self.config.max_respawns_per_instance;
        serde_json::Map::from_iter([
            (
                "reclaim_trigger".to_string(),
                crate::process_ledger::ReclaimTrigger::Stale.as_str().into(),
            ),
            ("respawn_storm_capped".to_string(), capped.into()),
        ])
    }

    /// Heal the breaker for an instance's tracked failure signature after a
    /// real success (C4). If the instance previously failed, its signature is
    /// recorded; a genuine success closes that signature's breaker (resets the
    /// consecutive-failure count and forces Closed) so recovery does not depend
    /// on cooldown alone. The instance's signature record is cleared.
    fn heal_breaker_for_instance(&self, instance_id: ModelInstanceId) {
        let fp = {
            let mut acc = self.accounting.lock().expect("accounting poisoned");
            acc.last_failure_signature.remove(&instance_id)
        };
        if let Some(fp) = fp {
            let mut breaker = self.breaker.lock().expect("breaker poisoned");
            breaker.record_success(&fp);
        }
    }

    /// The most recent failure signature observed for `instance_id`, if any.
    /// Drives the breaker ADMISSION gate (D3).
    fn last_failure_signature_for(
        &self,
        instance_id: ModelInstanceId,
    ) -> Option<FailureFingerprint> {
        self.accounting
            .lock()
            .expect("accounting poisoned")
            .last_failure_signature
            .get(&instance_id)
            .cloned()
    }

    /// Record the failure signature observed for an instance so a later respawn
    /// can be gated by the breaker before paying the factory cost (D3) and so a
    /// later success knows which signature to heal (C4).
    fn record_instance_signature(&self, instance_id: ModelInstanceId, fp: FailureFingerprint) {
        self.accounting
            .lock()
            .expect("accounting poisoned")
            .last_failure_signature
            .insert(instance_id, fp);
    }
    fn reconcile_concurrency_cap(&self) -> usize {
        loop {
            let effective = self.effective_max_concurrent.load(Ordering::SeqCst);
            let desired = self.desired_max_concurrent.load(Ordering::SeqCst);
            if desired >= effective {
                return effective;
            }
            // Only permits that are free right now can be taken; the rest stay
            // with their running sessions and are retired on a later pass.
            let removed = self.semaphore.forget_permits(effective - desired);
            if removed == 0 {
                // Nothing was free. Re-load rather than returning the value read
                // at the top: a concurrent reconcile may have committed a lower
                // cap in between, and reporting the pre-read number would hand a
                // caller a cap the semaphore is no longer honouring.
                return self.effective_max_concurrent.load(Ordering::SeqCst);
            }
            let in_force = effective - removed;
            if self
                .effective_max_concurrent
                .compare_exchange(effective, in_force, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return in_force;
            }
            // Lost a race with a concurrent raise; give the permits back and
            // re-read rather than leaving the semaphore short.
            self.semaphore.add_permits(removed);
        }
    }
}

/// Waits at most `bound` for the withdrawal of a validator login. The storage runs the withdrawal in
/// a task of its own, so it may still land after the limit. The clean-up stays open until a repeat
/// succeeds, and withdrawing the same login again is not an error.
pub(super) async fn await_session_revocation<E>(
    bound: Duration,
    revocation: impl std::future::Future<Output = Result<(), E>>,
) -> SwarmResult<()> {
    tokio::time::timeout(bound, revocation)
        .await
        .map_err(|_| {
            SwarmError::LedgerFailed(format!(
                "delegated runtime session revocation exceeded {bound:?} and remains pending"
            ))
        })?
        .map_err(|_| {
            SwarmError::LedgerFailed("delegated runtime session revocation remains pending".into())
        })
}

/// One reaper pass over the orphans. They are tried side by side, so every orphan gets an attempt in
/// every pass, whatever the others do. A stuck orphan is reported on its 1st, 2nd, 4th, 8th ...
/// failure.
async fn reap_orphans(inner: &Arc<Inner>) {
    let pending: Vec<_> = inner
        .orphan_cleanups
        .lock()
        .expect("orphan cleanups poisoned")
        .iter()
        .filter(|(_, cleanup)| !cleanup.in_progress)
        .map(|(cleanup_id, cleanup)| (*cleanup_id, cleanup.instance_id))
        .collect();
    futures::future::join_all(pending.into_iter().map(
        |(cleanup_id, instance_id)| async move {
            let Err(error) = retry_orphan_cleanup(inner, cleanup_id).await else {
                return;
            };
            let failed_retries = {
                let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
                let Some(cleanup) = cleanups.get_mut(&cleanup_id) else {
                    return;
                };
                cleanup.failed_retries = cleanup.failed_retries.saturating_add(1);
                cleanup.failed_retries
            };
            if failed_retries.is_power_of_two() {
                tracing::warn!(
                    target: "handshake_core::swarm_orchestration",
                    %cleanup_id,
                    %instance_id,
                    failed_retries,
                    %error,
                    "reaper orphan cleanup retry remains pending"
                );
            }
        },
    ))
    .await;
}

async fn retry_pending_orphan_cleanups(inner: &Arc<Inner>) -> SwarmResult<()> {
    let pending: Vec<_> = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned").keys().copied().collect();
    let attempts = pending.into_iter().map(|cleanup_id| retry_orphan_if_pending(inner, cleanup_id));
    let errors: Vec<_> = futures::future::join_all(attempts).await.into_iter()
        .filter_map(|attempt| attempt.err().map(|error| error.to_string()))
        .collect();
    if errors.is_empty() { Ok(()) } else { Err(SwarmError::LedgerFailed(errors.join(" | "))) }
}

/// One more attempt. An orphan that another caller has finished meanwhile is no error.
async fn retry_orphan_if_pending(inner: &Arc<Inner>, cleanup_id: uuid::Uuid) -> SwarmResult<()> {
    let result = retry_orphan_cleanup(inner, cleanup_id).await;
    if result.is_err()
        && !inner.orphan_cleanups.lock().expect("orphan cleanups poisoned").contains_key(&cleanup_id)
    {
        return Ok(());
    }
    result
}

/// The START that the STOP of this orphan has to repeat.
fn orphan_start(
    inner: &Inner,
    live: &LiveSession,
) -> SwarmResult<crate::process_ledger::ProcessStart> {
    let start = live.ledger_lifecycle.as_ref().map(|l| l.start().clone())
        .or_else(|| inner.ledger.recorded_start(live.process_record_id.as_uuid()))
        .ok_or_else(|| SwarmError::LedgerFailed("orphan cleanup requires authoritative START".into()))?;
    if start.process_uuid != live.process_record_id.as_uuid()
        || start.os_pid != live.ledger_os_pid
        || live.ledger_engine_kind_override.is_some_and(|kind| kind != start.engine_kind)
    { return Err(SwarmError::LedgerFailed("orphan START identity mismatch".into())); }
    if let Some(supplied) = live.ledger_start_override.as_ref() {
        if serde_json::to_value(supplied).map_err(|error| SwarmError::LedgerFailed(error.to_string()))?
            != serde_json::to_value(&start).map_err(|error| SwarmError::LedgerFailed(error.to_string()))?
        { return Err(SwarmError::LedgerFailed("orphan supplied START identity mismatch".into())); }
    }
    Ok(start)
}

/// Cancels the refused session, tears it down and writes its STOP. The entry keeps the permit, the
/// memory and the checkout lock until both are proven. Without its START no STOP can be written and
/// none is made up: the proven teardown alone then ends the entry, and a START that the store may
/// hold after all stays open for the reclaim passes.
async fn retry_orphan_cleanup(inner: &Arc<Inner>, cleanup_id: uuid::Uuid) -> SwarmResult<()> {
    let (instance_id, cancel, runtime, teardown, lifecycle, generation, teardown_succeeded, stop_succeeded, reason) = {
        let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
        let cleanup = cleanups.get_mut(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing".into()))?;
        if cleanup.in_progress { return Err(SwarmError::LedgerFailed("orphan cleanup already in progress".into())); }
        cleanup.owner_generation = cleanup.owner_generation.checked_add(1).ok_or_else(|| SwarmError::LedgerFailed("orphan generation exhausted".into()))?;
        cleanup.in_progress = true;
        (cleanup.instance_id, cleanup.live.cancel.clone(), Arc::clone(&cleanup.live.runtime),
         cleanup.live.teardown.clone(), cleanup.live.ledger_lifecycle.clone(), cleanup.owner_generation,
         cleanup.teardown_succeeded, cleanup.stop_succeeded, cleanup.reason.clone())
    };
    let _owner = OrphanCleanupOwnershipGuard { inner: Arc::clone(inner), cleanup_id, generation };
    // Capture authoritative lineage before any STOP enqueue can remove the writer index.
    let missing_start = {
        let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
        let cleanup = cleanups.get_mut(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing".into()))?;
        if cleanup.start.is_some() {
            None
        } else {
            match orphan_start(inner, &cleanup.live) {
                Ok(start) => {
                    if lifecycle.is_none() {
                        cleanup.stop = Some(ProcessStop::from_start(&start, Some(-1)).with_stop_reason(reason.as_str()));
                    }
                    cleanup.start = Some(start);
                    None
                }
                Err(error) => Some(error),
            }
        }
    };
    cancel.cancel();
    runtime.cancel(cancel.clone());
    if !teardown_succeeded {
        tokio::time::timeout(Duration::from_secs(5), teardown()).await
            .map_err(|_| SwarmError::LedgerFailed(format!("orphan teardown timed out for {instance_id}")))??;
        inner.orphan_cleanups.lock().expect("orphan cleanups poisoned").get_mut(&cleanup_id)
            .ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing after teardown".into()))?.teardown_succeeded = true;
    }
    if let Some(error) = &missing_start {
        let (process_uuid, capacity, bytes) = {
            let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
            let cleanup = cleanups.get_mut(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing".into()))?;
            (cleanup.live.process_record_id.as_uuid(),
             (cleanup.permit.take(), cleanup.checkout_lease.take()),
             std::mem::take(&mut cleanup.committed_memory_bytes))
        };
        // This lifecycle belongs to another START or none. Dropped as it is, it would write a STOP.
        if let Some(lifecycle) = &lifecycle {
            lifecycle.leave_open_for_reconciliation();
        }
        // A repeat comes here again when the eviction event was refused; there is nothing left to release then.
        if capacity.0.is_some() {
            inner.release_committed_memory(bytes);
            tracing::warn!(
                target: "handshake_core::swarm_orchestration",
                %instance_id,
                %process_uuid,
                %error,
                "a refused session was torn down without a STOP"
            );
        }
    } else if !stop_succeeded {
        let first_lifecycle = {
            let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
            let cleanup = cleanups.get_mut(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing".into()))?;
            let first = lifecycle.is_some() && !cleanup.lifecycle_attempted;
            if first { cleanup.lifecycle_attempted = true; }
            first
        };
        if first_lifecycle {
            let result = lifecycle.as_ref().expect("lifecycle present").stop_with_durable_ack(Some(-1), &reason, Duration::from_secs(5)).await;
            let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
            let cleanup = cleanups.get_mut(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing after STOP".into()))?;
            cleanup.stop = lifecycle.as_ref().and_then(|l| l.queued_stop());
            cleanup.last_stop_outcome = Some(format!("{result:?}"));
            match result {
                Ok(crate::process_ledger::StopRecordOutcome::Recorded) => cleanup.stop_succeeded = true,
                Ok(outcome) => return Err(SwarmError::LedgerFailed(format!("orphan STOP has no observed durable ACK: {outcome:?}"))),
                Err(error) => return Err(SwarmError::LedgerFailed(error.to_string())),
            }
        } else {
            let stop = {
                let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
                let cleanup = cleanups.get_mut(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing".into()))?;
                if cleanup.stop.is_none() { cleanup.stop = lifecycle.as_ref().and_then(|l| l.queued_stop()); }
                let stop = cleanup.stop.clone().ok_or_else(|| SwarmError::LedgerFailed("orphan exact queued STOP is unavailable".into()))?;
                let start = cleanup.start.as_ref().ok_or_else(|| SwarmError::LedgerFailed("orphan authoritative START is unavailable".into()))?;
                let mut expected = ProcessStop::from_start(start, Some(-1)).with_stop_reason(reason.as_str());
                expected.stopped_at = stop.stopped_at;
                if serde_json::to_value(&stop).map_err(|error| SwarmError::LedgerFailed(error.to_string()))?
                    != serde_json::to_value(&expected).map_err(|error| SwarmError::LedgerFailed(error.to_string()))?
                { return Err(SwarmError::LedgerFailed("orphan retained STOP identity mismatch".into())); }
                stop
            };
            let result = match inner.ledger.try_reserve_reclaim_stop() {
                Ok(reservation) => match reservation.commit_with_durable_ack(stop) {
                    Ok(ack) => ack.wait(Duration::from_secs(5)).await,
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let mut cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
            let cleanup = cleanups.get_mut(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing after retry".into()))?;
            cleanup.last_stop_outcome = Some(format!("{result:?}"));
            result.map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
            cleanup.stop_succeeded = true;
        }
    }
    let event_id = {
        let cleanups = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned");
        let cleanup = cleanups.get(&cleanup_id).ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing".into()))?;
        if !cleanup.teardown_succeeded || !(cleanup.stop_succeeded || missing_start.is_some()) { return Err(SwarmError::LedgerFailed("orphan cleanup is unconfirmed".into())); }
        cleanup.eviction_event_id
    };
    inner.sink.emit(SwarmEvent::ResourceEvicted { instance_id, terminal_state: ModelSessionState::Cancelled, event_id: Some(event_id) })
        .map_err(SwarmError::EventSinkFailed)?;
    let cleanup = inner.orphan_cleanups.lock().expect("orphan cleanups poisoned").remove(&cleanup_id)
        .ok_or_else(|| SwarmError::LedgerFailed("orphan owner missing after eviction delivery".into()))?;
    inner.release_committed_memory(cleanup.committed_memory_bytes);
    drop(cleanup);
    Ok(())
}

/// One reaper pass: reclaim every session whose lease has expired. Reclamation
/// cancels + unloads the session, writes the ledger stop, evicts it, and emits
/// LeaseExpired. A per-instance respawn counter (anti-storm) is incremented so
/// a flapping session is eventually abandoned rather than respawned forever.
async fn reap_expired(inner: &Arc<Inner>) {
    let now = Utc::now();
    let expired: Vec<(ModelInstanceId, u64, String, ModelSessionState, String, i32)> = {
        let registry = inner.registry.lock().expect("registry poisoned");
        registry
            .values()
            .filter(|h| !h.state.is_terminal() && h.lease.is_expired(now))
            .map(|h| {
                let (terminal, reason, exit_code) = h
                    .cleanup
                    .as_ref()
                    .map(|cleanup| (cleanup.terminal, cleanup.reason.clone(), cleanup.exit_code))
                    .unwrap_or((
                        ModelSessionState::Cancelled,
                        LEASE_EXPIRED_REASON.to_string(),
                        -1,
                    ));
                (
                    h.instance_id,
                    h.spawn_generation,
                    h.lease.owner.clone(),
                    terminal,
                    reason,
                    exit_code,
                )
            })
            .collect()
    };

    #[cfg(any(test, feature = "test-utils"))]
    let reaper_pause = {
        inner
            .reaper_after_snapshot_pause
            .lock()
            .expect("reaper snapshot pause poisoned")
            .take()
    };
    #[cfg(any(test, feature = "test-utils"))]
    if let Some((arrived, release)) = reaper_pause {
        arrived.notify_one();
        release.notified().await;
    }

    for (instance_id, spawn_generation, owner, terminal, reason, exit_code) in expired {
        let _ = inner
            .sink
            .emit(SwarmEvent::LeaseExpired { instance_id, owner });

        // Lease expiry uses the same durable cleanup state machine as explicit
        // completion/cancellation. A teardown or STOP failure therefore keeps
        // the session fenced and retryable for the next reaper pass.
        let coordinator = SwarmCoordinator {
            inner: Arc::clone(inner),
            reaper: Arc::new(ReaperHandle::new()),
        };
        if let Err(err) = coordinator
            .terminate_generation(instance_id, spawn_generation, terminal, &reason, exit_code)
            .await
        {
            if let Err(event_error) = inner.sink.emit(SwarmEvent::SessionFailed {
                instance_id,
                error: format!("lease reaper cleanup remains pending: {err}"),
                event_id: None,
            }) {
                tracing::error!(
                    target: "handshake_core::swarm_orchestration",
                    %instance_id,
                    %event_error,
                    "lease reaper terminal failure event rejected; cleanup remains retryable"
                );
            }
        }
    }

    // C5: prune fully-settled breaker signatures (Closed-no-failures or
    // cooled-down Open) so the signature map cannot grow without bound across a
    // long run of heterogeneous failures.
    {
        let mut breaker = inner.breaker.lock().expect("breaker poisoned");
        breaker.prune_settled(std::time::Instant::now());
    }
}

pub(crate) enum ValidatorProducerRegistrationFailure {
    Runtime(SwarmError),
    Authority(crate::storage::surreal::resource_authority::ResourceAuthorityError),
}

#[cfg(test)]
mod routing_heartbeat_tests {
    use super::*;
    use crate::storage::surreal::{
        resource_authority::ResourceAuthorityError, SurrealStorageError,
    };

    #[test]
    fn heartbeat_retries_only_while_the_lease_leaves_room_for_a_capture() {
        let now = 1_000_000;
        assert!(routing_lease_allows_retry(Some(1_020_000), now));
        assert!(routing_lease_allows_retry(Some(1_006_001), now));
        assert!(!routing_lease_allows_retry(Some(1_006_000), now));
        assert!(!routing_lease_allows_retry(Some(999_999), now));
        assert!(!routing_lease_allows_retry(None, now));
    }

    #[test]
    fn only_a_delayed_or_ambiguous_capture_is_tried_again() {
        let operation_id = Uuid::now_v7();
        for delayed in [
            SurrealStorageError::TransactionSettlementPending { operation_id },
            SurrealStorageError::ResourceAuthorityUnavailable,
            SurrealStorageError::StatementTimeout { waited_ms: 1 },
            SurrealStorageError::StatementBudgetExhausted { budget_ms: 0 },
        ] {
            let error = ResourceAuthorityError::Storage(delayed);
            assert!(routing_capture_is_unknown(&error), "{error}");
        }
        // What a capture returns when its run check fails, for a delay as for a mismatch. The source
        // check fails when that text changes, because the capture would then count as refused.
        assert!(routing_capture_is_unknown(
            &ResourceAuthorityError::InvalidInput("routing captured scope differs")
        ));
        assert!(include_str!("../storage/surreal/resource_authority.rs").contains(
            "let absent = ResourceAuthorityError::InvalidInput(\"routing captured scope differs\");"
        ));
        let denied = || ResourceAuthorityError::Denied {
            decision_id: "decision".into(),
        };
        for refused in [
            denied(),
            ResourceAuthorityError::InvalidInput("authentication denied"),
            // How a denial arrives after it passed through the storage error.
            ResourceAuthorityError::Storage(denied().into()),
            ResourceAuthorityError::Storage(SurrealStorageError::TransactionAuthorityRequired),
            ResourceAuthorityError::Storage(SurrealStorageError::Closed),
        ] {
            assert!(!routing_capture_is_unknown(&refused), "{refused}");
        }
    }

    #[test]
    fn only_a_definite_store_failure_may_fail_a_stage() {
        use super::super::model_lane::ModelLaneError;
        use crate::storage::StorageError;
        use RoutingStoreFailure::{Definite, Delayed, Unknown};

        let conflict = "Transaction conflict: Resource busy. This transaction can be retried";
        let record = |reason| SurrealStorageError::InvalidModelLaneRecord { reason };
        let fence = "ContextBundle coordination fence is not current";
        let denied = ResourceAuthorityError::Denied {
            decision_id: "decision".into(),
        };
        let cases: Vec<(ModelLaneError, RoutingStoreFailure)> = vec![
            (ModelLaneStore::routing_stage_lane_changed("lane"), Unknown),
            (
                SurrealStorageError::TransactionSettlementPending {
                    operation_id: Uuid::now_v7(),
                }
                .into(),
                Delayed,
            ),
            (
                SurrealStorageError::ResourceAuthorityUnavailable.into(),
                Delayed,
            ),
            (
                SurrealStorageError::StatementTimeout { waited_ms: 1 }.into(),
                Delayed,
            ),
            (
                SurrealStorageError::StatementBudgetExhausted { budget_ms: 0 }.into(),
                Delayed,
            ),
            (
                SurrealStorageError::Database(surrealdb::Error::internal(conflict.into())).into(),
                Delayed,
            ),
            (StorageError::Database(conflict.into()).into(), Delayed),
            (ModelLaneError::NotFound("run".into()), Definite),
            (ModelLaneError::IntegrityViolation("run".into()), Definite),
            (ModelLaneError::InvalidInput("plan".into()), Definite),
            (ModelLaneError::AuthorityDenied("differs".into()), Definite),
            // What the damaged decision of the dispatch test gives.
            (
                record("model-lane authority/EventLedger envelope mismatch").into(),
                Definite,
            ),
            // These can hide a delay.
            (
                ResourceAuthorityError::InvalidInput(ROUTING_CAPTURE_AMBIGUOUS).into(),
                Unknown,
            ),
            (denied.into(), Unknown),
            (record(fence).into(), Unknown),
            (
                SurrealStorageError::TransactionAuthorityRequired.into(),
                Unknown,
            ),
            (SurrealStorageError::Closed.into(), Unknown),
            (StorageError::Database("other".into()).into(), Unknown),
        ];
        for (error, expected) in cases {
            assert_eq!(classify_routing_store_failure(&error), expected, "{error}");
            let text = format!("routing launch intent failed: {error}");
            // The dispatch loop sees only this text. It must recognise every delay, and no definite
            // failure may pass for one.
            match expected {
                Delayed => assert!(routing_error_text_is_inconclusive(&text), "{text}"),
                Definite => assert!(!routing_error_text_is_inconclusive(&text), "{text}"),
                Unknown => {}
            }
            if expected != Definite {
                assert!(!routing_read_text_is_definite(&text), "{text}");
            }
        }
        let damaged = ModelLaneError::from(record("damaged")).to_string();
        assert!(routing_read_text_is_definite(&damaged), "{damaged}");
    }

    #[test]
    fn a_failed_stage_with_an_expired_lease_is_still_ours() {
        use super::super::routing_execution::ModelLaneRoutingStageClaim;
        use RoutingOriginClaim::{Current, Expired, Gone};

        let claim = ModelLaneRoutingStageClaim {
            execution_id: "execution".into(),
            stage_id: "stage".into(),
            attempt: 2,
            fencing_token: "fence".into(),
            lease_owner: "owner".into(),
            lease_expires_at_unix_ms: 1_000,
            dispatch_target: super::super::routing::ModelLaneRoutingDispatchTarget::LocalModel,
            expected_run_id: "run".into(),
            expected_lane_id: "lane".into(),
            expected_model_id: "model".into(),
            expected_provider: None,
        };
        let origin = |attempt, fence, owner, lease| {
            routing_origin_claim(&claim, attempt, fence, owner, lease, 5_000)
        };
        let (fence, owner) = (Some("fence"), Some("owner"));
        // The stored lease counts, not the one the claim started with.
        assert_eq!(origin(2, fence, owner, Some(6_000)), Current);
        assert_eq!(origin(2, fence, owner, Some(5_000)), Current);
        assert_eq!(origin(2, fence, owner, Some(4_999)), Expired);
        // Taken over, with a lease that runs or has ended again.
        assert_eq!(origin(3, Some("other"), owner, Some(6_000)), Gone);
        assert_eq!(origin(2, Some("other"), owner, Some(4_999)), Gone);
        assert_eq!(origin(2, fence, Some("other"), Some(4_999)), Gone);
        // A stage that has ended holds no claim.
        assert_eq!(origin(2, None, None, None), Gone);
    }

    #[test]
    fn a_launch_follows_the_stored_lane_and_not_the_attempt() {
        use RoutingRunFailure::{Definite, Unsettled};

        assert_eq!(routing_launch_generation(None), Ok(0));
        let after =
            |status, generation| routing_launch_generation(Some((&status, false, generation)));
        assert_eq!(after(ModelLaneStatus::Failed, 0), Ok(1));
        assert_eq!(after(ModelLaneStatus::Cancelled, 1), Ok(2));
        for (status, generation) in [
            (ModelLaneStatus::Cancelled, i64::MAX),
            (ModelLaneStatus::Completed, 0),
        ] {
            assert!(matches!(after(status, generation), Err(Definite(_))));
        }
        for status in [
            ModelLaneStatus::Planned,
            ModelLaneStatus::Ready,
            ModelLaneStatus::Running,
            ModelLaneStatus::Waiting,
            ModelLaneStatus::Reclaimable,
        ] {
            assert!(matches!(after(status, 0), Err(Unsettled(_))));
        }
        for status in [
            ModelLaneStatus::Ready,
            ModelLaneStatus::Failed,
            ModelLaneStatus::Cancelled,
            ModelLaneStatus::Completed,
        ] {
            let refused = routing_launch_generation(Some((&status, true, 0)));
            assert!(matches!(refused, Err(Definite(_))));
        }
    }

    #[test]
    fn a_provider_message_never_counts_as_a_store_delay() {
        use crate::model_runtime::ModelRuntimeError;

        let delay = SurrealStorageError::StatementTimeout { waited_ms: 1 }.to_string();
        let ended = |message: String| {
            routing_generation_ended_on_store_delay(&ModelRuntimeError::GenerateError(message))
        };
        assert!(ended(format!("{TERMINAL_EVENT_REJECTED}{delay}")));
        assert!(!ended(format!("{TERMINAL_EVENT_REJECTED}damaged")));
        assert!(!ended(delay.clone()));
        assert!(!ended(format!(
            "{TERMINAL_EVENT_REJECTED}damaged; provider result: {delay}"
        )));
        assert!(!routing_generation_ended_on_store_delay(
            &ModelRuntimeError::Cancelled
        ));
    }

    #[test]
    fn the_run_read_ends_before_the_lease() {
        let now = 1_000_000;
        assert_eq!(
            routing_run_read_limit(Some(1_030_000), now),
            Duration::from_secs(25)
        );
        assert_eq!(routing_run_read_limit(Some(1_004_000), now), Duration::ZERO);
        assert_eq!(routing_run_read_limit(None, now), Duration::ZERO);
    }

    #[tokio::test]
    async fn running_stages_are_driven_while_the_dispatch_loop_reads() {
        // The read ends only after the stage has run, so a loop that does not drive it would hang.
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut pending = futures::stream::FuturesUnordered::new();
        pending.push(async move {
            sender.send(7).expect("the read waits");
            "stage"
        });
        let mut queued = std::collections::VecDeque::new();
        let read = drive_routing_stages_during(&mut pending, &mut queued, Box::pin(receiver));
        let read = tokio::time::timeout(Duration::from_secs(10), read).await;
        assert_eq!(read.expect("the stage was driven"), Ok(7));
        assert_eq!(queued, ["stage"]);
    }
}

#[cfg(test)]
mod routing_spawn_admission_tests {
    use super::super::{events::RecordingSwarmSink, model_lane::ModelLaneError};
    use super::*;
    use crate::model_runtime::registry::RuntimeBinding;
    use crate::process_ledger::{LedgerBatcherConfig, NoopOverflowSink};
    use crate::storage::surreal::SurrealStorageError;
    use tokio::sync::Notify;

    /// Fails a launch once it is released, so that the launch can be looked at while it is pending.
    #[derive(Default)]
    struct HeldFactory {
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl ModelSessionFactory for HeldFactory {
        async fn create(&self, _request: &SpawnRequest) -> SwarmResult<LiveSession> {
            self.entered.notify_one();
            self.release.notified().await;
            Err(SwarmError::FactoryFailed("injected".to_owned()))
        }
    }

    /// The stage reads the note only after the launch failed, long after the pending spawn was
    /// published.
    #[tokio::test]
    async fn a_note_on_a_published_launch_reaches_its_stage() {
        let refusal = ModelLaneError::launch_grant_refused();
        let refused = refusal.to_string();
        for (error, unsettled, refused) in [
            (
                ModelLaneError::Surreal(SurrealStorageError::StatementTimeout { waited_ms: 1 }),
                true,
                None,
            ),
            // A launch whose grant ended after the check cannot see its run or lane.
            (ModelLaneError::launch_records_hidden(), true, None),
            (
                ModelLaneError::NotFound("another record".to_owned()),
                false,
                None,
            ),
            (
                ModelLaneError::InvalidInput("definite".to_owned()),
                false,
                None,
            ),
            // The same text in another error, for example of a launch that failed for its own reason.
            (ModelLaneError::InvalidInput(refused.clone()), false, None),
            (refusal, false, Some(refused)),
        ] {
            let factory = Arc::new(HeldFactory::default());
            let (ledger, _drain) = LedgerBatcher::manual_for_tests(
                LedgerBatcherConfig::default(),
                Arc::new(NoopOverflowSink),
            )
            .expect("manual ledger");
            let coordinator = SwarmCoordinator::new_legacy_without_dexterity_for_tests(
                SwarmConfig::new(RunBudget::defaulted(1)),
                factory.clone(),
                Arc::new(RecordingSwarmSink::new()),
                ledger,
            );
            let identity = RoutingAttemptIdentity {
                execution_id: "execution".to_owned(),
                stage_id: "stage".to_owned(),
                attempt: 1,
            };
            let instance_id = ModelInstanceId::new(ModelId::new_v7(), 0);
            let request =
                SpawnRequest::new(instance_id, RuntimeBinding::LlamaCpp, "owner", "parent")
                    .with_routing_attempt(identity.clone());
            let admission = coordinator
                .begin_routing_spawn_admission(identity.clone(), instance_id)
                .expect("admit the stage");
            let spawn = Box::pin(coordinator.spawn_session_with_run(request, None, None, None, None));
            let note = async {
                factory.entered.notified().await;
                assert!(coordinator
                    .inner
                    .pending_spawns
                    .lock()
                    .expect("pending spawns poisoned")
                    .contains_key(&instance_id));
                coordinator.note_routing_launch_error(Some(&identity), instance_id, &error);
                factory.release.notify_one();
            };
            let (spawned, ()) =
                tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(spawn, note) })
                    .await
                    .expect("the launch reaches its factory");
            spawned.expect_err("the factory fails");
            assert_eq!(admission.is_unsettled(), unsettled, "{error}");
            assert_eq!(admission.refusal(), refused, "{error}");
            drop(admission);
            assert!(coordinator
                .inner
                .routing_spawn_admissions
                .lock()
                .expect("routing spawn admissions poisoned")
                .is_empty());
        }
    }
}

#[cfg(test)]
mod checkpoint_limit_tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    fn left_out(limits: &CheckpointLimits) -> usize {
        limits.left_out.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn a_checkpoint_stops_at_its_limit_and_at_the_shutdown() {
        let limits = CheckpointLimits::new(CHECKPOINT_LIMIT);
        assert!(matches!(
            limits.run(LONG, false, |_| async { 7 }).await,
            LimitedCheckpoint::Finished(7)
        ));
        let short = Duration::from_millis(20);
        let slow = limits
            .run(short, true, |_| std::future::pending::<()>())
            .await;
        assert!(matches!(slow, LimitedCheckpoint::TimedOut(limit) if limit == short));
        assert_eq!(
            left_out(&limits),
            0,
            "a slow checkpoint has its own warning"
        );

        let running = limits.run(LONG, true, |_| std::future::pending::<()>());
        let (stopped, ()) = tokio::join!(running, async { limits.stopping.cancel() });
        assert!(matches!(stopped, LimitedCheckpoint::LeftOut));
        // A launch is no longer recorded, not even started.
        let launch = limits.run(LONG, false, |_| async {
            panic!("started after the shutdown began")
        });
        assert!(matches!(launch.await, LimitedCheckpoint::LeftOut));
        assert_eq!(left_out(&limits), 2);
    }

    #[tokio::test]
    async fn all_ends_of_a_shutdown_share_one_budget() {
        let budget = Duration::from_millis(200);
        let limits = CheckpointLimits::new(budget);
        limits.stopping.cancel();
        assert!(matches!(
            limits.run(LONG, true, |_| async { 7 }).await,
            LimitedCheckpoint::Finished(7)
        ));
        let started = std::time::Instant::now();
        let ends = (0..20).map(|_| limits.run(LONG, true, |_| std::future::pending::<()>()));
        for end in futures::future::join_all(ends).await {
            assert!(matches!(end, LimitedCheckpoint::LeftOut));
        }
        // One of them used up the budget. With a budget for each, this would take four seconds.
        assert!(started.elapsed() < budget * 10, "{:?}", started.elapsed());
        assert_eq!(left_out(&limits), 20);
    }
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
impl SwarmCoordinator {
    /// Repeats for a running session the step of its launch that keeps the operation of the current task. Returns
    /// whether one was kept.
    pub(super) fn keep_launch_operation_again_for_test(&self, instance_id: ModelInstanceId) -> bool {
        let store = self.inner.model_lane_store.as_ref().expect("the coordinator has a store");
        let spawn_generation = {
            let mut registry = self.inner.registry.lock().expect("registry poisoned");
            let handle = registry.get_mut(&instance_id).expect("the session runs");
            handle.launch_operation = None;
            handle.spawn_generation
        };
        self.keep_launch_operation(store, instance_id, spawn_generation);
        let registry = self.inner.registry.lock().expect("registry poisoned");
        registry[&instance_id].launch_operation.is_some()
    }
}

#[cfg(test)]
mod retained_terminal_authority_tests {
    use super::*;

    // The retained operation holds a session token.
    static_assertions::assert_not_impl_any!(RetainedTerminalAuthority: std::fmt::Debug);
    static_assertions::assert_not_impl_any!(CapturedWorkspaceCreate: std::fmt::Debug);
    static_assertions::assert_not_impl_any!(LaunchOperation: std::fmt::Debug);
    static_assertions::assert_not_impl_any!(CapturedModelLaneOperation: std::fmt::Debug);

    #[test]
    fn a_create_fits_only_the_grant_of_a_known_launch() {
        let create = CapturedWorkspaceCreate {
            operation: Box::new(crate::storage::surreal::capture_model_lane_operation()),
            grant_id: "launch".to_owned(),
        };
        assert!(create.is_of_launch(Some("launch")));
        assert!(!create.is_of_launch(Some("other")));
        // Unknown: the database decides when the lane is written.
        assert!(create.is_of_launch(None));
    }

    #[test]
    fn retained_operation_serves_only_the_intent_it_was_captured_for() {
        let process_uuid = Uuid::now_v7();
        let retained = RetainedTerminalAuthority {
            create: CapturedWorkspaceCreate {
                operation: Box::new(crate::storage::surreal::capture_model_lane_operation()),
                grant_id: "launch".to_owned(),
            },
            spawn_generation: 7,
            process_uuid,
            lane_id: "lane-a".to_owned(),
            terminal: ModelSessionState::Failed,
        };
        let serves = |generation, process, lane, terminal| {
            retained
                .for_intent(generation, process, lane, terminal)
                .is_some()
        };
        let failed = ModelSessionState::Failed;
        // Repeatable until the commit settles, because the first use may fail.
        assert!(serves(7, process_uuid, "lane-a", failed));
        assert!(serves(7, process_uuid, "lane-a", failed));
        assert!(!serves(8, process_uuid, "lane-a", failed));
        assert!(!serves(7, Uuid::now_v7(), "lane-a", failed));
        assert!(!serves(7, process_uuid, "lane-b", failed));
        assert!(!serves(
            7,
            process_uuid,
            "lane-a",
            ModelSessionState::Cancelled
        ));
        assert!(!serves(
            7,
            process_uuid,
            "lane-a",
            ModelSessionState::Completed
        ));
    }
}
