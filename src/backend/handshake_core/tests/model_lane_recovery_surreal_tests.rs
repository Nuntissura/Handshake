//! MT-007 embedded-Surreal recovery, lease, diagnostic, and MT-status proof.

mod account_session_support;
mod surreal_test_store_support;
#[allow(dead_code)]
mod user_manual_support;
#[path = "model_lane_recovery_scope_api_surreal_tests.rs"]
mod recovery_scope_api;
// Both runtime crash files run here, not in an executable of their own. The parent starts this executable
// again with `--exact runtime_child::...`, so the two module names stay at the crate root.
#[cfg(all(feature = "app-runtime", feature = "surreal-test-support", feature = "test-utils"))]
#[path = "crash_recovery_e2e/runtime_chaos.rs"]
mod runtime_chaos;
#[cfg(all(feature = "app-runtime", feature = "surreal-test-support", feature = "test-utils"))]
#[path = "crash_recovery_e2e/runtime_child.rs"]
mod runtime_child;
#[path = "candle_runtime_adapter_tests.rs"]
mod candle_runtime_adapter_tests;

use chrono::{DateTime, Utc};
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind;
use handshake_core::model_runtime::ModelId;
use handshake_core::storage::surreal::SurrealStorage;
use handshake_core::storage::surreal::local_accounts::LocalSessionContext;
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationRequest, ResourceAction, ResourceKind,
};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneAuthority, ModelLaneAuthorityTestCorruption, ModelLaneCrdtLeaseClaimOutcome, ModelLaneCrdtLeaseRecord,
    ModelLaneDiagnosticTier,
    ModelLaneDiagnosticTierPosture, ModelLaneScopedAuthorityReceipt,
    ModelLaneDiagnosticTierState, ModelLaneMessageKind, ModelLaneNavigationScalar, ModelLaneRecoveryEventRecord,
    ModelLaneLeaseScope, ModelLaneLeaseState, ModelLaneMtRuntimeStatus, ModelLaneRecoveryEventKind,
    ModelLaneRecord, ModelLaneRecoveryFailureKind, ModelLaneRecoveryState, ModelLaneRecoveryStatus, ModelLaneResult,
    ModelLaneStatus, ModelLaneStore, ModelLaneTarget, NewModelLane, NewModelLaneCrdtLease, NewModelLaneRun, NewModelLaneContextBundleArtifactBinding, NewModelLaneDiagnosticTierStatus,
    NewModelLaneLease, NewModelLaneMessage, NewModelLaneMtRuntimeStatus,
    NewModelLaneRecoveryCheckpoint, NewModelLaneRecoveryEvent,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId, ResourceScope,
    WorkspaceScopeRef, ExactResourceScopeAttribution, ResourceAccessLifecycleRegistry,
};
use handshake_core::test_harness::crdt_workspace::{
    build_surreal_admissible_crdt_posture_authenticated, diagnostics_owner, AuthenticatedModelLaneFixture,
    AuthenticatedModelLaneTestOperation,
    SurrealAdmissibleCrdtPosture,
};
use serde_json::json;
use surreal_test_store_support::IsolatedSurrealTestStore;

struct Harness<I = IsolatedSurrealTestStore> {
    isolated: I,
    storage: SurrealStorage,
    scope: ResourceScope,
    lifecycle: ResourceAccessLifecycleRegistry,
    session_token: String,
    channel_hash: String,
    document_id: String,
    capabilities: std::sync::Arc<CapabilityRegistry>,
    store: ModelLaneStore,
    /// The shared fixture; released (`take`) before a same-scope reopen so no storage clone outlives it.
    fixture: Option<AuthenticatedModelLaneFixture>,
}

impl Harness {
    /// MT-172 batch-13, CX-VERIFY-004: authority (real Owner session, real workspace and
    /// document producers, module schemas, active lifecycle) comes from the canonical shared
    /// fixture `test_harness::crdt_workspace::AuthenticatedModelLaneFixture`. The principal is
    /// additionally delegated the navigation and recovery capabilities these cases exercise.
    async fn create(label: &str) -> Self {
        let isolated = IsolatedSurrealTestStore::create()
            .await
            .expect("allocate recovery scope");
        let storage = isolated.storage().clone();
        let fixture = AuthenticatedModelLaneFixture::create(
            &storage, &format!("recovery-{label}"),
            &["model_lane.navigation.read", "model_lane.recovery.execute"],
        ).await.expect("canonical authenticated ModelLane fixture");
        Self::from_fixture(label, isolated, fixture).await
    }

    async fn cleanup(mut self) {
        drop(self.fixture.take());
        drop(self.store);
        drop(self.storage);
        self.isolated.cleanup().await.expect("cleanup recovery scope");
    }
}

impl<I> Harness<I> {
    async fn from_fixture(label: &str, isolated: I, fixture: AuthenticatedModelLaneFixture) -> Self {
        let storage = fixture.storage.clone();
        let document_id = fixture.create_document(&format!("Recovery {label}"))
            .await.expect("canonical rich document and creator grant");
        Self { isolated, storage, scope: fixture.identity.scope.clone(), lifecycle: fixture.lifecycle.clone(),
            session_token: fixture.identity.session_token.clone(),
            channel_hash: fixture.identity.channel_binding_hash.clone(), document_id,
            capabilities: fixture.capabilities.clone(), store: fixture.store(), fixture: Some(fixture) }
    }

    async fn operation(&self, capability: &str, kind: ResourceKind, external: &str,
        action: ResourceAction) -> ModelLaneResult<AuthenticatedModelLaneTestOperation> {
        AuthenticatedModelLaneTestOperation::authorize(self.storage.clone(), AuthorizationRequest {
            session_token: self.session_token.clone(), channel_binding_hash: Some(self.channel_hash.clone()),
            capability_id: capability.into(), resource_kind: kind,
            external_resource_id: external.into(), action,
        }, ExactResourceScopeAttribution::try_from_resource_scope(&self.scope)
            .expect("canonical five-field scope")).await
    }

    async fn create_record<T>(&self, future: impl std::future::Future<Output = ModelLaneResult<T>>)
        -> ModelLaneResult<T> {
        self.operation("fs.write", ResourceKind::Workspace,
            self.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Create)
            .await?.run_with_configured_registry(self.capabilities.clone(), future).await
    }

    async fn read<T>(&self, future: impl std::future::Future<Output = ModelLaneResult<T>>)
        -> ModelLaneResult<T> {
        self.operation("fs.read", ResourceKind::Workspace,
            self.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Read)
            .await?.run_with_configured_registry(self.capabilities.clone(), future).await
    }

    async fn recover<T>(&self, future: impl std::future::Future<Output = ModelLaneResult<T>>)
        -> ModelLaneResult<T> {
        self.operation("model_lane.recovery.execute", ResourceKind::Workspace,
            self.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Update)
            .await?.run_with_configured_registry(self.capabilities.clone(), future).await
    }

    async fn head(&self, run_id: &str) -> i64 {
        self.create_record(self.store.test_recovery_run_high_watermark(run_id))
            .await.expect("actual exact run-stream EventLedger head")
    }

    /// The receipts of the run, then the stored rows and ledger receipts of both recovery kinds. The
    /// signed-in `read` returns only what its own login recorded, so it cannot show that no other row was
    /// written. Here the store owner reads: no operation is open, so no row is hidden.
    async fn recovery_state(&self, run_id: &str) -> (Vec<ModelLaneScopedAuthorityReceipt>, [(u64, u64); 2]) {
        let receipts = self.store.test_scoped_authority_receipts(run_id, 256)
            .await.expect("receipts as the store owner");
        (receipts, [stored_counts(&self.storage, "recovery_event").await,
            stored_counts(&self.storage, "recovery_checkpoint").await])
    }

    async fn navigation<T>(&self, future: impl std::future::Future<Output = ModelLaneResult<T>>)
        -> ModelLaneResult<T> {
        self.operation("model_lane.navigation.read", ResourceKind::Workspace,
            self.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Read)
            .await?.run_with_configured_registry(self.capabilities.clone(), future).await
    }

    async fn diagnostics<T>(&self, future: impl std::future::Future<Output = ModelLaneResult<T>>)
        -> ModelLaneResult<T> {
        self.fixture.as_ref().expect("live owner fixture").workspace_diagnostics_read()
            .await?.run_with_configured_registry(self.capabilities.clone(), future).await
    }

    async fn posture(&self, label: &str) -> SurrealAdmissibleCrdtPosture {
        let workspace = self.scope.workspace.as_ref().expect("workspace").as_str();
        let workspace_create = self.operation("fs.write", ResourceKind::Workspace,
            workspace, ResourceAction::Create).await.expect("original workspace Create");
        let document_update = self.operation("fs.write", ResourceKind::RichDocument,
            &self.document_id, ResourceAction::Update).await.expect("original Document Update");
        build_surreal_admissible_crdt_posture_authenticated(
            &self.store, workspace, label, "model://local/mt018", &self.document_id,
            &workspace_create, &document_update,
        ).await.expect("seed authenticated production posture")
    }
}

async fn with_diagnostics_owner(
    label: &str,
    check: impl std::ops::AsyncFnOnce(Harness<&mut IsolatedSurrealTestStore>),
) {
    let _lock = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    diagnostics_owner::with_owner_sessions(
        label,
        binding.token(),
        async |storage: &SurrealStorage| {
            let db = handshake_core::storage::surreal::SurrealDatabase::new(storage.clone());
            user_manual_support::app_state_for(&db).await
        },
        async move |fixture, isolated, _, _| {
            let harness = Box::pin(Harness::from_fixture(label, isolated, fixture)).await;
            Box::pin(check(harness)).await;
        },
    )
    .await;
}

impl Harness<&mut IsolatedSurrealTestStore> {
    async fn validate_posture(
        &self,
        run_id: &str,
    ) -> ModelLaneResult<ModelLaneDiagnosticTierPosture> {
        self.fixture
            .as_ref()
            .expect("live owner fixture")
            .workspace_diagnostics_read()
            .await?
            .run_with_configured_registry(
                self.capabilities.clone(),
                self.store
                    .validate_diagnostic_tier_posture(run_id, "HBR-INT-009"),
            )
            .await
    }

    async fn joined_receipts(
        &self,
        run_id: &str,
        max_rows: usize,
    ) -> Vec<ModelLaneScopedAuthorityReceipt> {
        let fixture = self.fixture.as_ref().expect("live owner fixture");
        let rows = fixture
            .workspace_diagnostics_read()
            .await
            .expect("authorize receipt read")
            .run_with_configured_registry(
                self.capabilities.clone(),
                self.store.test_scoped_authority_receipts(run_id, max_rows),
            )
            .await
            .expect("inspect joined authority and EventLedger receipts");
        let exact = &fixture.identity.exact;
        assert!(!rows.is_empty());
        for row in &rows {
            assert!(row.run_id == run_id && row.workspace_id == exact.workspace_id.as_str());
            assert!(row.owner_account_id == exact.owner_account_id.as_uuid().to_string());
            assert!(row.actor_principal_id == exact.actor_principal_id.as_uuid().to_string());
            assert!(
                row.authenticated_session_id
                    == exact.authenticated_session_id.as_uuid().to_string()
            );
            assert!(row.access_space_id == exact.access_space_id.as_uuid().to_string());
        }
        rows
    }
}

fn assert_single_receipt(
    joined: &[ModelLaneScopedAuthorityReceipt],
    kind: &str,
    rows: &[ModelLaneNavigationScalar],
    run_id: &str,
    aggregate_id: &str,
    event_id: &str,
    sequence: i64,
) {
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(row.run_id == run_id && row.aggregate_id == aggregate_id);
    assert!(!event_id.is_empty() && row.event_ledger_event_id == event_id);
    assert!(sequence > 0 && row.event_ledger_seq == sequence);
    let mut matching = joined.iter().filter(|receipt| receipt.record_kind == kind);
    let receipt = matching.next().expect("matching joined receipt");
    assert!(matching.next().is_none(), "ambiguous joined receipt");
    assert!(receipt.aggregate_id == aggregate_id && receipt.event_id == event_id);
    assert!(receipt.event_ledger_seq == sequence && !receipt.payload_hash.is_empty());
}

#[tokio::test]
async fn recovery_replays_checkpoint_events_leases_diagnostics_and_mt_status_after_restart() {
    with_diagnostics_owner("replay", check_restart).await;
}

async fn check_restart(mut harness: Harness<&mut IsolatedSurrealTestStore>) {
    let posture = harness.posture("replay").await;
    let message = harness.create_record(harness
        .store
        .record_message(posture.message.clone()))
        .await
        .expect("record source message");
    let event = recovery_event(&posture, &message, "event-replay");
    let stored_event = harness.recover(harness
        .store
        .record_recovery_event(event.clone()))
        .await
        .expect("record ordered recovery event");
    assert_eq!(
        harness.recover(harness
            .store
            .record_recovery_event(event))
            .await
            .expect("event retry"),
        stored_event
    );
    harness.create_record(harness
        .store
        .record_lane_lease(lease(&posture, "lease-replay", "2099-01-01T00:00:00Z")))
        .await
        .expect("record active lease");
    for tier in [
        ModelLaneDiagnosticTier::FlightRecorder,
        ModelLaneDiagnosticTier::InternalDiagnostics,
        ModelLaneDiagnosticTier::Palmistry,
    ] {
        harness.create_record(harness
            .store
            .record_diagnostic_tier_status(diagnostic(&posture, tier)))
            .await
            .expect("record diagnostic tier");
    }
    let status_input = mt_status(&posture);
    let stored_status = harness.create_record(harness
        .store
        .record_mt_runtime_status(status_input.clone()))
        .await
        .expect("record MT status");
    let visible = harness
        .recover(harness.store.test_recovery_receipt_visible(
            &stored_status.event_ledger_event_id,
            &posture.run_id,
            &posture.run_id,
            true,
        ))
        .await
        .map_err(|_| "query-failed")
        .expect("held MT status receipt query");
    assert_eq!(visible, 0, "a bare MT status event ID must stay hidden");

    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-replay");
    checkpoint.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(checkpoint.last_event_ledger_seq, stored_status.event_ledger_seq,
        "all intended positive inputs precede the true checkpoint cutoff");
    let stored_checkpoint = harness.create_record(harness
        .store
        .record_recovery_checkpoint(checkpoint.clone()))
        .await
        .expect("record checkpoint atomically");
    assert_eq!(
        harness.create_record(harness
            .store
            .record_recovery_checkpoint(checkpoint))
            .await
            .expect("checkpoint retry"),
        stored_checkpoint
    );


    let now = DateTime::parse_from_rfc3339("2026-09-02T01:00:00Z")
        .expect("timestamp")
        .with_timezone(&Utc);
    let before = harness.recover(harness
        .store
        .test_recover_run_after_restart_at(&posture.run_id, now))
        .await
        .expect("recover exact run");
    assert_eq!(before.checkpoint.checkpoint_id, "checkpoint-replay");
    assert_eq!(before.recovery_events, vec![stored_event.clone()]);
    assert_eq!(before.active_leases.len(), 1);
    assert!(before.reclaimable_lease_ids.is_empty());
    assert_eq!(before.mt_runtime_statuses.len(), 1);
    assert_eq!(before.mt_runtime_statuses[0].inner, status_input);
    assert_eq!(before.mt_runtime_statuses[0].claimed_by_ref, stored_status.claimed_by_ref);
    assert_eq!(before.mt_runtime_statuses[0].proof_status_ref, stored_status.proof_status_ref);
    assert_eq!(before.mt_runtime_statuses[0].hbr_status_ref, stored_status.hbr_status_ref);
    assert_eq!(before.mt_runtime_statuses[0].last_runtime_status_ref, stored_status.last_runtime_status_ref);
    let tiers = harness.validate_posture(&posture.run_id).await.expect("three-tier diagnostic posture");
    assert_eq!(tiers.tiers.len(), 3);
    let receipts = harness
        .read(
            harness
                .store
                .test_scoped_authority_receipts(&posture.run_id, 64),
        )
        .await
        .expect("inspect bounded canonical receipts");
    for kind in ["recovery_checkpoint", "recovery_event"] {
        assert!(receipts.iter().any(|row| row.record_kind == kind), "the login reads its own {kind}");
    }
    let receipts = harness.joined_receipts(&posture.run_id, 64).await;
    assert!(receipts
        .iter()
        .any(|row| row.record_kind == "recovery_checkpoint"));
    assert!(receipts
        .iter()
        .any(|row| row.record_kind == "recovery_event"));
    assert_eq!(
        stored_checkpoint.transaction_seq,
        stored_checkpoint.event_ledger_seq
    );
    assert_eq!(stored_event.transaction_seq, stored_event.event_ledger_seq);
    let recovery = harness
        .navigation(harness.store.navigation_by_recovery(&posture.run_id))
        .await
        .expect("read authorized recovery receipts");
    assert_single_receipt(
        &receipts,
        "recovery_checkpoint",
        &recovery.recovery_checkpoints,
        &posture.run_id,
        &stored_checkpoint.checkpoint_id,
        &stored_checkpoint.event_ledger_event_id,
        stored_checkpoint.event_ledger_seq,
    );
    assert_single_receipt(
        &receipts,
        "recovery_event",
        &recovery.recovery_events,
        &posture.run_id,
        &stored_event.recovery_event_id,
        &stored_event.event_ledger_event_id,
        stored_event.event_ledger_seq,
    );

    drop(harness.fixture.take());
    drop(harness.store);
    drop(harness.storage);
    harness.isolated.reopen().await.expect("reopen same scope");
    let storage = harness.isolated.storage().clone();
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
        .expect("retained canonical five-field scope");
    harness.lifecycle.authorize(&exact).expect("original context remains active");
    let context = storage.authenticate_local_session(&harness.session_token, &harness.channel_hash)
        .await.expect("same authenticated session remains live after reopen");
    assert_eq!(ExactResourceScopeAttribution::try_from_resource_scope(&exact_scope(
        &context, exact.workspace_id.as_str(),
    )).expect("reauthenticated five-field scope"), exact);
    AuthenticatedModelLaneTestOperation::authorize(storage.clone(), AuthorizationRequest {
        session_token: harness.session_token.clone(),
        channel_binding_hash: Some(harness.channel_hash.clone()),
        capability_id: "model_lane.recovery.execute".into(), resource_kind: ResourceKind::Workspace,
        external_resource_id: exact.workspace_id.as_str().to_owned(), action: ResourceAction::Update,
    }, exact.clone()).await.expect("reauthorize original recovery operation after reopen");
    let lifecycle = storage.resource_access_lifecycle();
    lifecycle.register_active(exact).expect("activate reauthorized context on reopened storage");
    let reopened = ModelLaneStore::new_scoped_with_lifecycle(
        storage.clone(), harness.scope.clone(), lifecycle.clone(),
    );
    harness.lifecycle = lifecycle;
    harness.store = reopened;
    harness.storage = storage;
    assert_eq!(
        harness.recover(harness.store
            .test_recover_run_after_restart_at(&posture.run_id, now))
            .await
            .expect("recover after restart"),
        before
    );
    assert_eq!(
        harness.recover(harness.store
            .recover_restartable_runs_at_boot())
            .await
            .expect("boot recovery")
            .len(),
        1
    );
}

#[tokio::test]
async fn recovery_lease_expiry_is_deterministic_and_does_not_widen_scope() {
    let harness = Harness::create("lease-expiry").await;
    let posture = harness.posture("lease-expiry").await;
    let message = harness.create_record(harness
        .store
        .record_message(posture.message.clone()))
        .await
        .expect("record source message");
    harness.create_record(harness
        .store
        .record_recovery_checkpoint(checkpoint(&posture, &message, "checkpoint-expiry")))
        .await
        .expect("record checkpoint");
    let stored_lease = harness
        .create_record(harness.store.record_lane_lease(lease(
            &posture,
            "lease-expired",
            "2026-09-02T00:00:00Z",
        )))
        .await
        .expect("record lease");
    let visible = harness
        .recover(harness.store.test_recovery_receipt_visible(
            &stored_lease.event_ledger_event_id,
            &posture.run_id,
            &posture.run_id,
            true,
        ))
        .await
        .map_err(|_| "query-failed")
        .expect("held lease receipt query");
    assert_eq!(visible, 0, "a bare lease event ID must stay hidden");
    let now = DateTime::parse_from_rfc3339("2026-09-02T01:00:00Z")
        .expect("timestamp")
        .with_timezone(&Utc);
    let recovered = harness
        .recover(
            harness
                .store
                .test_recover_run_after_restart_at(&posture.run_id, now),
        )
        .await
        .map_err(|error| {
            use handshake_core::storage::surreal::SurrealStorageError as Embedded;
            use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
            match error {
                ModelLaneError::Surreal(Embedded::InvalidModelLaneRecord { reason }) => {
                    match reason {
                        "model-lane authority row lacks one exact-scope EventLedger envelope" => {
                            ("event-link", "cardinality")
                        }
                        "model-lane authority/EventLedger envelope mismatch" => {
                            ("event-link", "mismatch")
                        }
                        _ => ("recovery", "invalid-record"),
                    }
                }
                ModelLaneError::Surreal(Embedded::Database(error)) => {
                    let detail = error.to_string();
                    if detail.contains("model-lane orphan requires its lease receipt") {
                        ("orphan", "source")
                    } else if detail.contains("model-lane recovery event authority changed") {
                        ("orphan", "authority")
                    } else if detail.contains("membership") {
                        ("membership", "database")
                    } else if detail.contains("model-lane recovery head") {
                        ("head", "database")
                    } else {
                        ("recovery", "database")
                    }
                }
                ModelLaneError::Surreal(Embedded::TransactionAuthorityRequired) => {
                    ("transaction", "authority")
                }
                ModelLaneError::AuthorityDenied(_) | ModelLaneError::ScopeDenied(_) => {
                    ("recovery", "denied")
                }
                ModelLaneError::NotFound(_) => ("recovery", "absent"),
                ModelLaneError::IntegrityViolation(_) => ("recovery", "integrity"),
                ModelLaneError::Json(_) => ("recovery", "decode"),
                ModelLaneError::Surreal(_) => ("recovery", "embedded"),
                _ => ("recovery", "other"),
            }
        })
        .expect("recover expired lease");
    assert!(recovered.active_leases.is_empty());
    assert_eq!(recovered.reclaimable_lease_ids, vec!["lease-expired"]);
    harness.cleanup().await;
}

/// A lease on the whole run names no lane. Red when the recovery refuses the orphan event of such a lease,
/// because it carries no lane, or when a second recovery stores that event again.
#[tokio::test]
async fn recovery_reclaims_an_expired_run_lease_that_names_no_lane() {
    let harness = Harness::create("run-lease").await;
    let posture = harness.posture("run-lease").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("record source message");
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint(&posture, &message, "checkpoint-run-lease")))
        .await.expect("record checkpoint");
    let mut run_lease = lease(&posture, "lease-whole-run", "2026-09-02T00:00:00Z");
    run_lease.lane_id = None;
    run_lease.scope = ModelLaneLeaseScope::Run;
    run_lease.scope_ref = format!("model-lane://{}", posture.run_id);
    let stored = harness.create_record(harness.store.record_lane_lease(run_lease)).await.expect("lease on the run");
    assert_eq!(stored.lane_id, None);
    assert_eq!(stored_counts(&harness.storage, "recovery_event").await, (0, 0));

    let now = DateTime::parse_from_rfc3339("2026-09-02T01:00:00Z").expect("timestamp").with_timezone(&Utc);
    let recovered = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, now))
        .await.expect("recover the run with the expired run lease");
    assert!(recovered.active_leases.is_empty());
    assert_eq!(recovered.reclaimable_lease_ids, vec![stored.lease_id.clone()]);
    let [orphan] = recovered.recovery_events.as_slice() else {
        panic!("one orphan event: {:?}", recovered.recovery_events);
    };
    assert_eq!(orphan.event_kind, ModelLaneRecoveryEventKind::OrphanDetected);
    assert_eq!(orphan.lane_id, None);
    assert_eq!(orphan.lease_id.as_deref(), Some(stored.lease_id.as_str()));
    assert_eq!(orphan.artifact_refs, vec![stored.scope_ref.clone()]);
    let state = harness.recovery_state(&posture.run_id).await;
    assert_eq!(state.1[0], (1, 1), "one row and one receipt");

    let repeated = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, now))
        .await.expect("repeat the recovery");
    assert_eq!(repeated.reclaimable_lease_ids, vec![stored.lease_id.clone()]);
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the repeat stores nothing");
    harness.cleanup().await;
}

#[tokio::test]
async fn recovery_rejects_checkpoint_projection_and_receipt_corruption_at_boot_and_direct_read() {
    for (index, corruption) in [
        ModelLaneAuthorityTestCorruption::ProjectionScope,
        ModelLaneAuthorityTestCorruption::ReceiptPayloadHash,
        ModelLaneAuthorityTestCorruption::ReceiptScope,
    ]
    .into_iter()
    .enumerate()
    {
        let label = format!("corrupt-{index}");
        let harness = Harness::create(&label).await;
        let posture = harness.posture(&label).await;
        let message = harness.create_record(harness
            .store
            .record_message(posture.message.clone()))
            .await
            .expect("record source message");
        let checkpoint_id = format!("checkpoint-corrupt-{index}");
        let recorded_checkpoint = harness.create_record(harness
            .store
            .record_recovery_checkpoint(checkpoint(&posture, &message, &checkpoint_id)))
            .await
            .expect("record canonical checkpoint");
        let observation = if corruption == ModelLaneAuthorityTestCorruption::ProjectionScope {
            Some(harness.store.test_capture_projection_scope_observation(
                &harness.isolated, &posture.run_id, &checkpoint_id,
            ).await.expect("bind admitted physical checkpoint and immutable receipt before corruption"))
        } else {
            None
        };
        // Only the store owner may rewrite a stored checkpoint or its receipt.
        harness
            .store
            .test_corrupt_scoped_authority("recovery_checkpoint", &checkpoint_id, corruption)
            .await
            .expect("apply enumerated checkpoint corruption");
        let post_corruption = if let Some((token, baseline)) = observation.as_ref() {
            let observed = harness.store.test_observe_projection_scope_corruption(
                &harness.isolated, token,
            ).await.expect("observe fixed physical checkpoint after actor-only corruption");
            assert_eq!(observed["projection_actor_principal_id"], "counterfactual-projection-principal");
            let mut normalized = observed.clone();
            normalized["projection_actor_principal_id"] = baseline["projection_actor_principal_id"].clone();
            assert_eq!(&normalized, baseline,
                "only the fixed projection actor changes; raw11, physical key, attribution and receipt pointer remain identical");
            Some(observed)
        } else {
            None
        };
        let head_after_corruption = harness.head(&posture.run_id).await;
        if corruption == ModelLaneAuthorityTestCorruption::ProjectionScope {
            assert_eq!(head_after_corruption, recorded_checkpoint.event_ledger_seq,
                "the exact-run checkpoint receipt survives the projection-scope omission");
        }
        let direct = harness.recover(harness
            .store
            .recover_run_after_restart(&posture.run_id))
            .await;
        assert!(direct.is_err());
        if let (Some((token, _)), Some(expected)) = (observation.as_ref(), post_corruption.as_ref()) {
            assert_eq!(&harness.store.test_observe_projection_scope_corruption(
                &harness.isolated, token,
            ).await.expect("observe same physical checkpoint immediately after direct denial"), expected);
        }
        let boot = harness.recover(harness
            .store
            .recover_restartable_runs_at_boot())
            .await;
        assert!(boot.is_err());
        if let (Some((token, _)), Some(expected)) = (observation.as_ref(), post_corruption.as_ref()) {
            assert_eq!(&harness.store.test_observe_projection_scope_corruption(
                &harness.isolated, token,
            ).await.expect("observe same physical checkpoint immediately after boot denial"), expected);
        }
        if corruption == ModelLaneAuthorityTestCorruption::ProjectionScope {
            let direct = direct.expect_err("projection counterpart omission must deny").to_string();
            let boot = boot.expect_err("boot counterpart omission must deny").to_string();
            assert_eq!(direct, boot);
            assert!(!direct.contains(checkpoint_id.as_str()));
            assert!(!direct.contains(posture.run_id.as_str()));
        }
        assert_eq!(harness.head(&posture.run_id).await, head_after_corruption,
            "direct and boot denial cannot append ledger receipts after the actual corruption");
        drop(observation);
        harness.cleanup().await;
    }
}

#[tokio::test]
async fn recovery_rejects_cross_stream_checkpoint_and_event_sequence_gap_without_mutation() {
    let harness = Harness::create("stream-gap").await;
    let posture = harness.posture("stream-gap").await;
    let message = harness.create_record(harness
        .store
        .record_message(posture.message.clone()))
        .await
        .expect("record source message");
    let before = harness.read(harness
        .store
        .test_scoped_authority_receipts(&posture.run_id, 64))
        .await
        .expect("baseline authority receipts");
    let state = harness.recovery_state(&posture.run_id).await;

    let mut foreign_stream = checkpoint(&posture, &message, "checkpoint-foreign-stream");
    foreign_stream.event_ledger_stream_id = "model-lane://foreign/stream".into();
    assert!(harness.create_record(harness
        .store
        .record_recovery_checkpoint(foreign_stream))
        .await
        .is_err());
    assert_eq!(
        harness.read(harness
            .store
            .test_scoped_authority_receipts(&posture.run_id, 64))
            .await
            .expect("cross-stream denial receipt watermark"),
        before
    );
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "no checkpoint was written");

    harness.create_record(harness
        .store
        .record_recovery_checkpoint(checkpoint(&posture, &message, "checkpoint-stream-gap")))
        .await
        .expect("record canonical checkpoint");
    let before_gap = harness.recovery_state(&posture.run_id).await;
    let mut gap = recovery_event(&posture, &message, "event-sequence-gap");
    gap.source_event_ledger_seq = Some(message.event_ledger_seq + 10_000);
    let gap_result = harness.recover(harness.store.record_recovery_event(gap)).await;
    let after = harness.recovery_state(&posture.run_id).await;
    match gap_result {
        Err(_) => assert_eq!(after, before_gap),
        Ok(_) => {
            assert!(harness.recover(harness
                .store
                .recover_run_after_restart(&posture.run_id))
                .await
                .is_err());
            assert_eq!(after.0.len(), before_gap.0.len() + 1);
            assert_eq!(harness.recovery_state(&posture.run_id).await, after, "the denied recovery writes nothing");
        }
    }
    harness.cleanup().await;
}

#[tokio::test]
async fn concurrent_recovery_child_events_receive_unique_canonical_order() {
    let harness = Harness::create("concurrent-children").await;
    let posture = harness.posture("concurrent-children").await;
    let message = harness.create_record(harness
        .store
        .record_message(posture.message.clone()))
        .await
        .expect("record source message");

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(3));
    // Recovery events are written only under the Workspace/Update model_lane.recovery.execute
    // operation (Master Spec 11.1.6.1 [WP012-P2-AUTH-R2-002]; model_lane_schema.surql ~2061-2081
    // admits recovery_event writes only for recovery_execute). Host-lead decision 2026-12-16.
    let first_operation = harness.operation("model_lane.recovery.execute", ResourceKind::Workspace,
        harness.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Update)
        .await.expect("authorize concurrent recovery child");
    let second_operation = first_operation.clone();
    let first_registry = harness.capabilities.clone();
    let second_registry = harness.capabilities.clone();
    let first_store = harness.store.clone();
    let first_barrier = barrier.clone();
    let first_event = recovery_event(&posture, &message, "event-child-a");
    let first = tokio::spawn(async move {
        first_barrier.wait().await;
        first_operation.run_with_configured_registry(first_registry, first_store.record_recovery_event(first_event)).await
    });
    let second_store = harness.store.clone();
    let second_barrier = barrier.clone();
    let second_event = recovery_event(&posture, &message, "event-child-b");
    let second = tokio::spawn(async move {
        second_barrier.wait().await;
        second_operation.run_with_configured_registry(second_registry, second_store.record_recovery_event(second_event)).await
    });
    barrier.wait().await;
    let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(first, second)
    })
    .await
    .expect("concurrent recovery children must not deadlock");
    let first = first
        .expect("first child joins")
        .expect("first child persists");
    let second = second
        .expect("second child joins")
        .expect("second child persists");
    assert_ne!(first.replay_order_seq, second.replay_order_seq);
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-concurrent-children");
    checkpoint.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(checkpoint.last_event_ledger_seq, first.event_ledger_seq.max(second.event_ledger_seq));
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("checkpoint covers both actual committed child events");

    let recovered = harness.recover(harness
        .store
        .recover_run_after_restart(&posture.run_id))
        .await
        .expect("recover both children");
    assert_eq!(recovered.recovery_events.len(), 2);
    assert!(
        recovered.recovery_events[0].replay_order_seq
            < recovered.recovery_events[1].replay_order_seq
    );
    harness.cleanup().await;
}

fn checkpoint(
    posture: &SurrealAdmissibleCrdtPosture,
    message: &handshake_core::swarm_orchestration::model_lane::ModelLaneMessageRecord,
    checkpoint_id: &str,
) -> NewModelLaneRecoveryCheckpoint {
    NewModelLaneRecoveryCheckpoint {
        checkpoint_id: checkpoint_id.into(),
        run_id: posture.run_id.clone(),
        lane_id: Some(posture.lane_id.clone()),
        session_id: posture.session_id.clone(),
        model_session_id: posture.model_session_id.clone(),
        lane_status: ModelLaneStatus::Ready,
        checkpoint_status: ModelLaneRecoveryStatus::Checkpointed,
        last_event_ledger_seq: message.event_ledger_seq,
        last_message_id: Some(message.message_id.clone()),
        open_payload_refs: vec![message.payload_ref.clone()],
        lease_id: None,
        idempotency_scope: format!("recovery:{}:{checkpoint_id}", posture.run_id),
        recovery_state: ModelLaneRecoveryState::Restartable,
        recovery_event_ref: Some(format!("recovery-event://{checkpoint_id}")),
        event_ledger_stream_id: message.event_ledger_stream_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-007".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: message.owner_session.clone(),
        idempotency_key: format!("idem-{checkpoint_id}"),
        created_at_utc: "2026-09-02T00:10:00Z".into(),
        recovery_hint_ref: Some("usermanual://model-lane/recovery".into()),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

fn recovery_event(
    posture: &SurrealAdmissibleCrdtPosture,
    message: &handshake_core::swarm_orchestration::model_lane::ModelLaneMessageRecord,
    event_id: &str,
) -> NewModelLaneRecoveryEvent {
    NewModelLaneRecoveryEvent {
        recovery_event_id: event_id.into(),
        run_id: posture.run_id.clone(),
        lane_id: Some(posture.lane_id.clone()),
        trace_id: posture.trace_id.clone(),
        span_id: format!("span-{event_id}"),
        parent_span_id: Some(message.message_span_id.clone()),
        linked_span_contexts: vec![posture.trace_id.clone()],
        session_id: Some(posture.session_id.clone()),
        model_session_id: Some(posture.model_session_id.clone()),
        event_kind: ModelLaneRecoveryEventKind::MessageRecorded,
        recovery_status: ModelLaneRecoveryStatus::Observed,
        replay_order_seq: 1,
        source_event_ledger_seq: Some(message.event_ledger_seq),
        payload_refs: vec![message.payload_ref.clone()],
        artifact_refs: Vec::new(),
        crdt_base_snapshot_ref: None,
        crdt_state_vector: None,
        crdt_stale_base_ref: None,
        lease_id: None,
        failure_kind: None,
        error_code: None,
        replay_hint: "replay the exact scoped canonical event stream".into(),
        event_ledger_stream_id: message.event_ledger_stream_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-007".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: message.owner_session.clone(),
        idempotency_key: format!("idem-{event_id}"),
        recovery_hint_ref: Some("usermanual://model-lane/recovery".into()),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

fn lease(
    posture: &SurrealAdmissibleCrdtPosture,
    lease_id: &str,
    expires: &str,
) -> NewModelLaneLease {
    NewModelLaneLease {
        lease_id: lease_id.into(),
        run_id: posture.run_id.clone(),
        lane_id: Some(posture.lane_id.clone()),
        scope: ModelLaneLeaseScope::Lane,
        scope_ref: format!("model-lane://{}/{}", posture.run_id, posture.lane_id),
        holder_actor_id: posture.actor_id.clone(),
        holder_session_id: posture.session_id.clone(),
        lease_expires_at_utc: expires.into(),
        takeover_policy_ref: "lease-policy://mt007/recover-or-reclaim".into(),
        state: ModelLaneLeaseState::Active,
        event_ledger_stream_id: posture.message.event_ledger_stream_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-007".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: posture.message.owner_session.clone(),
        idempotency_key: format!("idem-{lease_id}"),
        recovery_hint_ref: Some("usermanual://model-lane/recovery#lease".into()),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

fn diagnostic(
    posture: &SurrealAdmissibleCrdtPosture,
    tier: ModelLaneDiagnosticTier,
) -> NewModelLaneDiagnosticTierStatus {
    NewModelLaneDiagnosticTierStatus {
        diagnostic_status_id: format!("diag-{}-{}", posture.run_id, tier.as_str()),
        behavior_id: "HBR-INT-009".into(),
        run_id: posture.run_id.clone(),
        tier,
        state: ModelLaneDiagnosticTierState::Wired,
        reason: "embedded recovery evidence is available".into(),
        evidence_ref: format!("eventledger://{}/diagnostics", posture.run_id),
        follow_up_ref: Some("usermanual://model-lane/recovery".into()),
        event_ledger_stream_id: posture.message.event_ledger_stream_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-007".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: posture.message.owner_session.clone(),
        idempotency_key: format!("diag-{}-{}", posture.run_id, tier.as_str()),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

fn mt_status(posture: &SurrealAdmissibleCrdtPosture) -> NewModelLaneMtRuntimeStatus {
    NewModelLaneMtRuntimeStatus {
        mt_status_id: format!("mt-status-{}", posture.run_id),
        run_id: posture.run_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-007".into(),
        task_board_id: "task-board://wp-1".into(),
        status: ModelLaneMtRuntimeStatus::ReadyForValidation,
        claimed_by_ref: Some(format!("session://{}", posture.session_id)),
        blocker_ref: None,
        missing_resource_ref: None,
        proof_status_ref: Some("proof://mt007/embedded-surreal".into()),
        hbr_status_ref: Some("hbr-int-009://model-lane/recovery".into()),
        last_recovery_event_ref: Some("recovery-event://event-replay".into()),
        last_runtime_status_ref: Some("runtime-status://mt007/ready".into()),
        event_ledger_stream_id: posture.message.event_ledger_stream_id.clone(),
        owner_session: posture.message.owner_session.clone(),
        idempotency_key: format!("idem-mt-status-{}", posture.run_id),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

fn exact_scope(context: &LocalSessionContext, workspace: &str) -> ResourceScope {
    let parse = |id: &str| uuid::Uuid::parse_str(id).expect("canonical identity UUID");
    ResourceScope {
        owner_account_id: OwnerAccountId::from_uuid(parse(&context.identity.account_id)),
        actor_principal_id: ActorPrincipalId::from_uuid(parse(&context.identity.principal_id)),
        authenticated_session: Some(AuthenticatedSessionRef::from_uuid(parse(&context.session_id))),
        access_space: Some(AccessSpaceRef::from_uuid(parse(&context.identity.access_space_id))),
        workspace: Some(WorkspaceScopeRef::new(workspace.to_owned()).expect("canonical workspace")),
    }
}
#[tokio::test]
async fn recovery_rejects_ordinary_message_without_payload_authority_even_with_empty_checkpoint_refs() {
    let harness = Harness::create("ordinary-missing-payload").await;
    let posture = harness.posture("ordinary-missing-payload").await;
    let mut ordinary = posture.message.clone();
    ordinary.message_id = "message-ordinary-without-payload-authority".into();
    ordinary.message_span_id = "span-ordinary-without-payload-authority".into();
    ordinary.idempotency_key = "idem-ordinary-without-payload-authority".into();
    ordinary.replay_order_key = "ordinary-without-payload-authority".into();
    ordinary.kind = ModelLaneMessageKind::Status;
    ordinary.authority = ModelLaneAuthority::Advisory;
    ordinary.payload_ref = "artifact://recovery/ordinary-without-payload-authority".into();
    ordinary.payload_sha256 = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(
        b"ordinary status payload without a persisted artifact binding",
    ));
    ordinary.proposal_ref = None;
    ordinary.crdt_update_ref = None;
    ordinary.crdt_base_snapshot_ref = None;
    ordinary.crdt_state_vector = None;
    ordinary.crdt_proposal_ref = None;
    ordinary.crdt_stale_base_ref = None;
    ordinary.diagnostic_payload = json!({"case": "ordinary payload witness deliberately absent"});
    let message = harness.create_record(harness.store.record_message(ordinary))
        .await.expect("ordinary source message is admitted through original Create authority");
    assert!(message.crdt_authority_binding.is_none());
    let mut empty_refs = checkpoint(&posture, &message, "checkpoint-empty-payload-refs");
    empty_refs.open_payload_refs.clear();
    let stored_checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(empty_refs))
        .await.expect("persist canonical checkpoint with empty payload-ref list");
    assert!(stored_checkpoint.open_payload_refs.is_empty());
    let before = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 64))
        .await.expect("canonical receipts before rejected recovery");
    let state = harness.recovery_state(&posture.run_id).await;
    let error = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect_err("empty refs cannot waive ordinary message payload authority");
    assert!(error.to_string().contains("CX-MM-006"), "canonical missing-payload code: {error}");
    assert_eq!(
        harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 64))
            .await.expect("canonical receipts after rejected recovery"),
        before,
        "missing payload authority must fail before recovery mutations"
    );
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the denied recovery writes nothing");
    harness.cleanup().await;
}

#[tokio::test]
async fn recovery_bounds_returned_replay_but_reconciles_current_leases_and_forward_messages() {
    let harness = Harness::create("bounded-replay").await;
    let posture = harness.posture("bounded-replay").await;
    let first = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("record genuine CRDT-backed checkpoint message");
    let checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(
        checkpoint(&posture, &first, "checkpoint-bounded-replay"),
    )).await.expect("record checkpoint before later lane");
    let source = harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("read canonical source lane");
    let mut later_lane = source.lanes.iter().find(|lane| lane.lane_id == posture.lane_id)
        .expect("original lane is canonical").inner.clone();
    later_lane.lane_id = "lane-after-checkpoint-without-message".into();
    later_lane.lane_span_id = "span-lane-after-checkpoint-without-message".into();
    let later_lane = harness.create_record(harness.store.record_lane(later_lane))
        .await.expect("create genuine later lane under original Create authority");
    assert!(later_lane.event_ledger_seq > checkpoint.last_event_ledger_seq);
    let mut active = lease(&posture, "lease-later-active", "2099-01-01T00:00:00Z");
    active.lane_id = Some(later_lane.lane_id.clone());
    active.scope_ref = format!("model-lane://{}/{}", posture.run_id, later_lane.lane_id);
    let active = harness.create_record(harness.store.record_lane_lease(active))
        .await.expect("record current active lease beyond checkpoint");
    let mut expired = lease(&posture, "lease-later-expired", "2026-09-02T00:00:00Z");
    expired.lane_id = Some(later_lane.lane_id.clone());
    expired.scope_ref = format!("model-lane://{}/{}", posture.run_id, later_lane.lane_id);
    let expired = harness.create_record(harness.store.record_lane_lease(expired))
        .await.expect("record current expired lease beyond checkpoint");
    let now = DateTime::parse_from_rfc3339("2026-09-02T01:00:00Z")
        .expect("deterministic recovery time").with_timezone(&Utc);
    let bounded = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, now))
        .await.expect("recover bounded replay and current leases");
    assert_eq!(bounded.replay.messages, vec![first.clone()]);
    assert!(!bounded.replay.lanes.iter().any(|lane| lane.lane_id == later_lane.lane_id),
        "a later lane without a forward message must not escape checkpoint replay bounds");
    assert!(bounded.replay.lanes.iter().all(|lane|
        lane.event_ledger_seq <= checkpoint.last_event_ledger_seq));
    assert_eq!(bounded.active_leases, vec![active.clone()]);
    assert_eq!(bounded.reclaimable_lease_ids, vec![expired.lease_id.clone()]);
    let orphan = bounded.recovery_events.iter().find(|event|
        event.event_kind == ModelLaneRecoveryEventKind::OrphanDetected
            && event.lease_id.as_deref() == Some(expired.lease_id.as_str()))
        .expect("expired current lease emits canonical orphan event");
    assert_eq!(orphan.lane_id.as_deref(), Some(later_lane.lane_id.as_str()));
    assert_eq!(orphan.parent_span_id.as_deref(), Some(later_lane.lane_span_id.as_str()),
        "orphan attribution must use the current canonical lane outside returned replay bounds");
    let after_orphan = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 64))
        .await.expect("receipts after first orphan reconciliation");
    let state = harness.recovery_state(&posture.run_id).await;
    assert_eq!(harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, now))
        .await.expect("repeat bounded recovery"), bounded);
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 64))
        .await.expect("receipts after idempotent recovery"), after_orphan);
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the repeat writes no second orphan");

    let mut forward = posture.message.clone();
    forward.message_id = "message-forward-after-checkpoint".into();
    forward.message_span_id = "span-message-forward-after-checkpoint".into();
    forward.idempotency_key = "idem-message-forward-after-checkpoint".into();
    forward.replay_order_key = "forward-after-checkpoint".into();
    let forward = harness.create_record(harness.store.record_message(forward))
        .await.expect("record later message with genuine canonical CRDT authority");
    assert!(forward.event_ledger_seq > checkpoint.last_event_ledger_seq);
    assert!(forward.crdt_authority_binding.is_some());
    let extended = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, now))
        .await.expect("forward message legitimately extends recovery replay");
    assert_eq!(extended.replay.messages.len(), 2);
    assert!(extended.replay.messages.iter().any(|message| message == &first));
    assert!(extended.replay.messages.iter().any(|message| message == &forward));
    assert!(extended.replay.lanes.iter().any(|lane| lane == &later_lane));
    assert_eq!(extended.active_leases, vec![active]);
    assert_eq!(extended.reclaimable_lease_ids, vec![expired.lease_id.clone()]);
    assert_eq!(extended.recovery_events.iter().filter(|event|
        event.event_kind == ModelLaneRecoveryEventKind::OrphanDetected
            && event.lease_id.as_deref() == Some(expired.lease_id.as_str())).count(), 1);
    harness.cleanup().await;
}
fn ordinary_payload_case(
    posture: &SurrealAdmissibleCrdtPosture,
    label: &str,
) -> (NewModelLaneMessage, NewModelLaneContextBundleArtifactBinding) {
    let payload_json = json!({"text": format!("ordinary recovery payload {label}")});
    let bytes = serde_json::to_vec(&payload_json).expect("serialize one-key canonical payload");
    let hash = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&bytes));
    let mut message = posture.message.clone();
    message.message_id = format!("message-ordinary-{label}");
    message.message_span_id = format!("span-ordinary-{label}");
    message.idempotency_key = format!("idem-ordinary-{label}");
    message.replay_order_key = format!("ordinary-{label}");
    message.kind = ModelLaneMessageKind::Status;
    message.authority = ModelLaneAuthority::Advisory;
    message.payload_ref = format!("artifact://recovery/ordinary/{label}");
    message.payload_sha256 = hash.clone();
    message.proposal_ref = None;
    message.crdt_update_ref = None;
    message.crdt_base_snapshot_ref = None;
    message.crdt_state_vector = None;
    message.crdt_proposal_ref = None;
    message.crdt_stale_base_ref = None;
    message.diagnostic_payload = json!({"case": label});
    let binding = NewModelLaneContextBundleArtifactBinding {
        artifact_binding_id: format!("artifact-binding-ordinary-{label}"),
        run_id: message.run_id.clone(),
        trace_id: message.trace_id.clone(),
        artifact_ref: message.payload_ref.clone(),
        artifact_sha256: hash.clone(),
        content_hash: hash,
        artifact_kind: "model_lane_message_payload".into(),
        artifact_manifest_ref: format!("artifact-manifest://recovery/ordinary/{label}"),
        artifact_payload_ref: message.payload_ref.clone(),
        payload_json,
        event_ledger_stream_id: message.event_ledger_stream_id.clone(),
        work_packet_id: message.work_packet_id.clone().expect("actual producer WP"),
        micro_task_id: message.micro_task_id.clone().expect("actual producer MT"),
        task_board_id: message.task_board_id.clone().expect("actual producer task board"),
        owner_session: message.owner_session.clone(),
        idempotency_key: format!("idem-artifact-binding-ordinary-{label}"),
        created_at_utc: message.created_at_utc.clone(),
        diagnostic_payload: json!({"message_id": message.message_id}),
    };
    (message, binding)
}

#[tokio::test]
async fn recovery_accepts_canonical_ordinary_payload_witness_with_empty_checkpoint_refs() {
    let harness = Harness::create("ordinary-payload-positive").await;
    let posture = harness.posture("ordinary-payload-positive").await;
    let (message, binding) = ordinary_payload_case(&posture, "positive");
    let binding = harness.create_record(harness.store.record_context_bundle_artifact_binding(binding))
        .await.expect("persist real payload bytes through canonical artifact producer");
    let message = harness.create_record(harness.store.record_message(message))
        .await.expect("persist ordinary message after canonical payload witness");
    assert!(message.crdt_authority_binding.is_none());
    assert!(binding.event_ledger_seq < message.event_ledger_seq);
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-ordinary-positive");
    checkpoint.open_payload_refs.clear();
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("canonical empty-ref checkpoint");
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("ordinary message with exact bounded payload witness recovers");
    assert_eq!(recovered.replay.messages, vec![message]);
    harness.cleanup().await;
}

#[tokio::test]
async fn recovery_rejects_late_payload_repair_until_new_checkpoint_covers_actual_witness() {
    let harness = Harness::create("ordinary-late-payload").await;
    let posture = harness.posture("ordinary-late-payload").await;
    let (message, binding) = ordinary_payload_case(&posture, "late");
    let message = harness.create_record(harness.store.record_message(message))
        .await.expect("ordinary source without payload witness is admitted");
    let mut original_checkpoint = checkpoint(&posture, &message, "checkpoint-before-payload");
    original_checkpoint.open_payload_refs.clear();
    harness.create_record(harness.store.record_recovery_checkpoint(original_checkpoint))
        .await.expect("persist checkpoint before payload witness");
    let binding = harness.create_record(harness.store.record_context_bundle_artifact_binding(binding))
        .await.expect("persist genuine payload witness after original checkpoint");
    assert!(binding.event_ledger_seq > message.event_ledger_seq);
    let receipts = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 64))
        .await.expect("canonical receipts before late-repair denial");
    let state = harness.recovery_state(&posture.run_id).await;
    let head = harness.head(&posture.run_id).await;
    let error = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect_err("late payload witness cannot retroactively satisfy checkpoint authority");
    assert!(error.to_string().contains("CX-MM-006"), "late witness code: {error}");
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 64))
        .await.expect("receipts after late-repair denial"), receipts);
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the denied recovery writes nothing");
    assert_eq!(harness.head(&posture.run_id).await, head);

    let mut repaired_checkpoint = checkpoint(&posture, &message, "checkpoint-after-payload");
    repaired_checkpoint.open_payload_refs.clear();
    repaired_checkpoint.last_event_ledger_seq = binding.event_ledger_seq;
    harness.create_record(harness.store.record_recovery_checkpoint(repaired_checkpoint))
        .await.expect("new checkpoint explicitly covers actual canonical payload witness");
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("new checkpoint admits matching ordinary payload witness");
    assert_eq!(recovered.checkpoint.checkpoint_id, "checkpoint-after-payload");
    assert_eq!(recovered.replay.messages, vec![message]);
    harness.cleanup().await;
}

async fn assert_recovery_failure_without_mutation(
    harness: &Harness, run_id: &str, failure: ModelLaneRecoveryFailureKind,
) {
    let before = harness.read(harness.store.test_scoped_authority_receipts(run_id, 256))
        .await.expect("canonical receipts before failed recovery");
    let state = harness.recovery_state(run_id).await;
    let head = harness.head(run_id).await;
    let error = harness.recover(harness.store.recover_run_after_restart(run_id))
        .await.expect_err("recovery must fail closed");
    assert!(error.to_string().contains(failure.code()), "expected {}, got {error}", failure.code());
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(run_id, 256))
        .await.expect("canonical receipts after failed recovery"), before);
    assert_eq!(harness.recovery_state(run_id).await, state, "the denied recovery writes nothing");
    assert_eq!(harness.head(run_id).await, head);
}

#[tokio::test]
async fn recovery_checkpoint_rejects_stale_true_head_and_event_idempotency_conflict_without_mutation() {
    let harness = Harness::create("watermark-idempotency").await;
    let posture = harness.posture("watermark-idempotency").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source message");
    let event = recovery_event(&posture, &message, "event-watermark");
    let stored = harness.recover(harness.store.record_recovery_event(event.clone()))
        .await.expect("canonical ordered event");
    let mut conflict = event;
    conflict.recovery_event_id.push_str("-conflicting");
    let before = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("canonical conflict baseline");
    let state = harness.recovery_state(&posture.run_id).await;
    let error = harness.recover(harness.store.record_recovery_event(conflict))
        .await.expect_err("divergent same-idempotency event must fail");
    assert!(error.to_string().contains("idempotency_key"));
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("unchanged conflict receipts"), before);
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the conflicting event is not stored");
    assert!(harness.head(&posture.run_id).await > message.event_ledger_seq);
    let error = harness.create_record(harness.store.record_recovery_checkpoint(
        checkpoint(&posture, &message, "checkpoint-stale-watermark")))
        .await.expect_err("older valid in-stream sequence is not an exact checkpoint head");
    assert!(error.to_string().contains(ModelLaneRecoveryFailureKind::CorruptCheckpoint.code()));
    assert!(error.to_string().contains("exact pre-write stream high-watermark"));
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("stale watermark must not create row or ledger receipt"), before);
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the stale checkpoint is not stored");
    let mut valid = checkpoint(&posture, &message, "checkpoint-exact-watermark");
    valid.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(valid.last_event_ledger_seq, stored.event_ledger_seq);
    harness.create_record(harness.store.record_recovery_checkpoint(valid))
        .await.expect("actual exact-head positive after denials");
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("canonical positive survives conflicting/stale writes");
    assert_eq!(recovered.recovery_events, vec![stored]);
    harness.cleanup().await;
}

#[tokio::test]
async fn checkpoint_producer_head_denies_read_foreign_stale_and_revoked_authority() {
    let harness = Harness::create("producer-head-authority").await;
    let posture = harness.posture("producer-head-authority").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical checkpoint source");
    let baseline = harness.head(&posture.run_id).await;
    assert_eq!(baseline, message.event_ledger_seq);
    assert!(harness.read(harness.store.test_recovery_run_high_watermark(&posture.run_id))
        .await.is_err(), "Read authority cannot inspect producer head");
    assert!(harness.recover(harness.store.test_recovery_run_high_watermark(&posture.run_id))
        .await.is_err(), "recovery Update cannot become checkpoint Create");
    for scope in one_field_recovery_scopes(&harness.scope) {
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        lifecycle.register_active(ExactResourceScopeAttribution::try_from_resource_scope(&scope)
            .expect("complete foreign tuple")).expect("component lifecycle");
        let foreign = ModelLaneStore::new_scoped_with_lifecycle(harness.storage.clone(), scope, lifecycle);
        assert!(harness.create_record(foreign.test_recovery_run_high_watermark(&posture.run_id))
            .await.is_err(), "each foreign field denies producer observation");
    }
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
        .expect("actual exact tuple");
    for revoked in [false, true] {
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        lifecycle.register_active(exact.clone()).expect("component lifecycle");
        let restricted = ModelLaneStore::new_scoped_with_lifecycle(
            harness.storage.clone(), harness.scope.clone(), lifecycle.clone());
        if revoked {
            lifecycle.revoke(&exact).expect("revoke exact tuple");
        } else {
            lifecycle.mark_stale(&exact).expect("stale exact tuple");
        }
        assert!(harness.create_record(restricted.test_recovery_run_high_watermark(&posture.run_id))
            .await.is_err(), "inactive lifecycle denies producer observation");
    }
    assert_eq!(harness.head(&posture.run_id).await, baseline);
    let foreign = harness.posture("producer-head-other-run").await;
    harness.create_record(harness.store.record_message(foreign.message.clone()))
        .await.expect("genuine other-run stream commit");
    assert_eq!(harness.head(&posture.run_id).await, baseline,
        "another run and stream do not change this producer head");
    let lease = harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "lease-producer-head", "2099-01-01T00:00:00Z")))
        .await.expect("non-message lease commit");
    assert_eq!(harness.head(&posture.run_id).await, lease.event_ledger_seq);
    let diagnostic = harness.create_record(harness.store.record_diagnostic_tier_status(
        diagnostic(&posture, ModelLaneDiagnosticTier::FlightRecorder)))
        .await.expect("non-message diagnostic commit");
    assert_eq!(harness.head(&posture.run_id).await, diagnostic.event_ledger_seq);
    let status = harness.create_record(harness.store.record_mt_runtime_status(mt_status(&posture)))
        .await.expect("non-message status commit");
    assert_eq!(harness.head(&posture.run_id).await, status.event_ledger_seq);
    let before = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("canonical pre-denial receipts");
    let mut stale = checkpoint(&posture, &message, "checkpoint-producer-stale-head");
    stale.last_event_ledger_seq = diagnostic.event_ledger_seq;
    assert!(harness.create_record(harness.store.record_recovery_checkpoint(stale)).await.is_err());
    assert_eq!(harness.head(&posture.run_id).await, status.event_ledger_seq,
        "stale checkpoint cannot append a ledger event");
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("canonical post-denial receipts"), before);
    let mut input = checkpoint(&posture, &message, "checkpoint-producer-exact-head");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    let captured = harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("authenticated exact-head checkpoint capture");
    assert_eq!(harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("separate authenticated recovery Update").checkpoint, captured);
    harness.cleanup().await;
}

#[tokio::test]
async fn recovery_rejects_missing_open_payload_and_late_repair_at_the_original_checkpoint() {
    let harness = Harness::create("missing-open-ref").await;
    let posture = harness.posture("missing-open-ref").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical CRDT source");
    let (_, binding) = ordinary_payload_case(&posture, "open-ref-late");
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-open-ref");
    checkpoint.open_payload_refs.push(binding.artifact_ref.clone());
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("checkpoint records its unresolved open payload ref");
    assert_recovery_failure_without_mutation(&harness, &posture.run_id,
        ModelLaneRecoveryFailureKind::MissingPayloadAuthority).await;
    harness.create_record(harness.store.record_context_bundle_artifact_binding(binding))
        .await.expect("real payload bytes bound only after original checkpoint");
    assert_recovery_failure_without_mutation(&harness, &posture.run_id,
        ModelLaneRecoveryFailureKind::MissingPayloadAuthority).await;
    harness.cleanup().await;
}

#[tokio::test]
async fn recovery_rejects_stale_crdt_admission_and_in_bound_recovery_event() {
    let harness = Harness::create("stale-crdt").await;
    let posture = harness.posture("stale-crdt").await;
    let mut stale = posture.message.clone();
    stale.crdt_update_ref = None;
    stale.crdt_stale_base_ref = Some("crdt-stale-base://recovery/admission".into());
    let before = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("before stale admission");
    let error = harness.create_record(harness.store.record_message(stale))
        .await.expect_err("partial/stale CRDT authority must not be admitted");
    assert!(error.to_string().contains("partial CRDT metadata cannot be admitted without crdt_update_ref"));
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("stale admission leaves no authority receipt"), before);
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("real CRDT positive after denied admission");
    let mut event = recovery_event(&posture, &message, "event-stale-crdt");
    event.event_kind = ModelLaneRecoveryEventKind::CrdtUpdateObserved;
    event.crdt_stale_base_ref = Some("crdt-stale-base://recovery/event".into());
    let event = harness.recover(harness.store.record_recovery_event(event))
        .await.expect("canonical event records observed stale-base failure");
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-stale-crdt");
    checkpoint.last_event_ledger_seq = event.event_ledger_seq;
    assert_eq!(checkpoint.last_event_ledger_seq, harness.head(&posture.run_id).await);
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("checkpoint includes actual stale-base event");
    assert_recovery_failure_without_mutation(&harness, &posture.run_id,
        ModelLaneRecoveryFailureKind::StaleCrdtBase).await;
    harness.cleanup().await;
}

#[tokio::test]
async fn recovery_diagnostic_posture_rejects_missing_and_fr_only_but_preserves_reason_states() {
    with_diagnostics_owner("diagnostic-reasons", check_diagnostic_reasons).await;
}

async fn check_diagnostic_reasons(harness: Harness<&mut IsolatedSurrealTestStore>) {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;

    let posture = harness.posture("diagnostic-reasons").await;
    let error = harness
        .validate_posture(&posture.run_id)
        .await
        .expect_err("absence of FlightRecorder/EventLedger must fail");
    assert!(error.to_string().contains("FlightRecorder"));
    let flight = harness
        .create_record(harness.store.record_diagnostic_tier_status(diagnostic(
            &posture,
            ModelLaneDiagnosticTier::FlightRecorder,
        )))
        .await
        .expect("real canonical first tier");
    let error = harness
        .validate_posture(&posture.run_id)
        .await
        .expect_err("FlightRecorder-only posture must fail");
    let category = match &error {
        ModelLaneError::InvalidInput(reason) if reason.contains("requires FlightRecorder/EventLedger") => "no flight tier",
        ModelLaneError::InvalidInput(_) => "invalid posture",
        ModelLaneError::Surreal(_) => "embedded storage",
        ModelLaneError::Json(_) => "decoding",
        ModelLaneError::AuthorityDenied(_) | ModelLaneError::ScopeDenied(_) => "denied",
        _ => "other",
    };
    assert!(error.to_string().contains("FlightRecorder-only"), "single tier failure category: {category}");
    let mut internal = diagnostic(&posture, ModelLaneDiagnosticTier::InternalDiagnostics);
    internal.state = ModelLaneDiagnosticTierState::DeferredWithReason;
    internal.reason = "original integration proof remains pending".into();
    let mut invalid = internal.clone();
    invalid.follow_up_ref = None;
    let navigation = harness
        .navigation(harness.store.navigation_by_diagnostics(
            &posture.run_id,
            Some("HBR-INT-009"),
            None,
            None,
        ))
        .await
        .expect("read scoped diagnostic receipts");
    let joined = harness.joined_receipts(&posture.run_id, 256).await;
    assert_eq!(flight.transaction_seq, flight.event_ledger_seq);
    assert_single_receipt(
        &joined, "diagnostic_tier", &navigation.diagnostic_tiers,
        &posture.run_id, &flight.diagnostic_status_id,
        &flight.event_ledger_event_id, flight.event_ledger_seq,
    );
    assert!(matches!(
        harness.navigation(harness.store.diagnostic_tier_posture(&posture.run_id, "HBR-INT-009")).await,
        Err(ModelLaneError::AuthorityDenied(reason)) if reason == "navigation cannot read private diagnostic records"
    ), "navigation must not return full tier records");
    let before = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("before malformed deferred posture");
    assert!(harness.create_record(harness.store.record_diagnostic_tier_status(invalid)).await.is_err());
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("malformed reason posture is nonmutating"), before);
    assert!(harness.joined_receipts(&posture.run_id, 256).await == joined,
        "invalid input changed joined diagnostic receipts");
    harness.create_record(harness.store.record_diagnostic_tier_status(internal.clone()))
        .await.expect("honest deferred tier with followup");
    let mut palmistry = diagnostic(&posture, ModelLaneDiagnosticTier::Palmistry);
    palmistry.state = ModelLaneDiagnosticTierState::NotApplicableWithReason;
    palmistry.reason = "this isolated storage component does not launch a native watcher".into();
    harness.create_record(harness.store.record_diagnostic_tier_status(palmistry.clone()))
        .await.expect("honest not-applicable tier with reason");
    let observed = harness.validate_posture(&posture.run_id)
        .await.expect("all three real reason states are represented");
    assert_eq!(observed.run_id, posture.run_id);
    assert_eq!(observed.behavior_id, "HBR-INT-009");
    assert_eq!(observed.tiers.len(), 3);
    assert!(observed.tiers.iter().any(|tier| tier.tier == internal.tier
        && tier.state == internal.state && tier.reason == internal.reason
        && tier.follow_up_ref == internal.follow_up_ref));
    assert!(observed.tiers.iter().any(|tier| tier.tier == palmistry.tier
        && tier.state == palmistry.state && tier.reason == palmistry.reason));

    // The two other tiers are there and only the Flight Recorder is missing.
    let without_flight = harness.posture("diagnostic-reasons-no-flight").await;
    for tier in [ModelLaneDiagnosticTier::InternalDiagnostics, ModelLaneDiagnosticTier::Palmistry] {
        harness.create_record(harness.store.record_diagnostic_tier_status(diagnostic(&without_flight, tier)))
            .await.expect("tier of the run without a Flight Recorder");
    }
    let refused = harness.validate_posture(&without_flight.run_id).await.expect_err("the Flight Recorder is missing");
    assert!(matches!(&refused, ModelLaneError::InvalidInput(reason) if reason
        == "HBR-INT-009 diagnostic posture for HBR-INT-009 requires FlightRecorder/EventLedger tier"), "{refused:?}");
}

#[tokio::test]
async fn recovery_reconciles_all_current_leases_without_advancing_checkpoint_or_status_bound() {
    let harness = Harness::create("current-lease-matrix").await;
    let posture = harness.posture("current-lease-matrix").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source");
    let checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(
        checkpoint(&posture, &message, "checkpoint-current-leases")))
        .await.expect("checkpoint before current adjuncts");
    for (id, expiry, state) in [
        ("current-active", "2099-01-01T00:00:00Z", ModelLaneLeaseState::Active),
        ("current-expired-a", "2020-01-01T00:00:00Z", ModelLaneLeaseState::Active),
        ("current-expired-b", "2020-01-02T00:00:00Z", ModelLaneLeaseState::Active),
        ("current-cancelled", "2020-01-01T00:00:00Z", ModelLaneLeaseState::Cancelled),
        ("current-released", "2020-01-01T00:00:00Z", ModelLaneLeaseState::Released),
        ("current-reclaimed", "2020-01-01T00:00:00Z", ModelLaneLeaseState::Reclaimed),
    ] {
        let mut input = lease(&posture, id, expiry);
        input.state = state;
        harness.create_record(harness.store.record_lane_lease(input)).await.expect("canonical current lease");
    }
    harness.create_record(harness.store.record_mt_runtime_status(mt_status(&posture)))
        .await.expect("status created beyond checkpoint must remain outside bounded output");
    let first = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("all current leases reconciled despite old checkpoint");
    assert_eq!(first.checkpoint, checkpoint);
    assert_eq!(first.active_leases.iter().map(|v| v.lease_id.as_str()).collect::<Vec<_>>(), vec!["current-active"]);
    assert_eq!(first.reclaimable_lease_ids, vec!["current-expired-a", "current-expired-b"]);
    assert!(first.mt_runtime_statuses.is_empty());
    assert_eq!(first.recovery_events.len(), 2);
    for (index, event) in first.recovery_events.iter().enumerate() {
        assert_eq!(event.replay_order_seq, index as i64 + 1);
        assert_eq!(event.event_kind, ModelLaneRecoveryEventKind::OrphanDetected);
        assert_eq!(event.session_id.as_deref(), Some(posture.session_id.as_str()));
        assert_eq!(event.model_session_id.as_deref(), Some(posture.model_session_id.as_str()));
        assert_eq!(event.failure_kind, Some(ModelLaneRecoveryFailureKind::OrphanedSubagent));
        assert_eq!(event.error_code.as_deref(), Some(ModelLaneRecoveryFailureKind::OrphanedSubagent.code()));
    }
    let state = harness.recovery_state(&posture.run_id).await;
    assert_eq!(state.0.iter().filter(|r| r.record_kind == "recovery_event").count(), 2);
    assert_eq!(harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("repeat recovery reuses canonical decisions"), first);
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the repeat writes nothing");
    harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "current-expired-later", "2020-01-03T00:00:00Z")))
        .await.expect("later current expired lease");
    let later = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("later lease gets exactly one new orphan");
    assert_eq!(later.checkpoint, checkpoint);
    assert_eq!(later.reclaimable_lease_ids, vec!["current-expired-a", "current-expired-b", "current-expired-later"]);
    assert!(later.mt_runtime_statuses.is_empty());
    assert_eq!(later.recovery_events.iter().map(|v| v.replay_order_seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    let later_state = harness.recovery_state(&posture.run_id).await;
    assert_eq!(later_state.0.iter().filter(|r| r.record_kind == "recovery_event").count(), 3);
    assert_eq!(harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect("boot resumes actual scoped checkpoint"), vec![later]);
    assert_eq!(harness.recovery_state(&posture.run_id).await, later_state, "the boot recovery writes nothing");
    harness.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_concurrent_mt_status_children_serialize_and_recover_with_exact_references() {
    let harness = Harness::create("eight-status-writers").await;
    let posture = harness.posture("eight-status-writers").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source");
    let operation = harness.operation("fs.write", ResourceKind::Workspace,
        harness.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Create)
        .await.expect("genuine child Create authority");
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(8));
    let mut writes = Vec::new();
    let mut inputs = Vec::new();
    for index in 0..8 {
        let mut input = mt_status(&posture);
        input.mt_status_id = format!("mt-status-concurrent-{index}");
        input.idempotency_key = format!("idem-mt-status-concurrent-{index}");
        inputs.push(input.clone());
        let (store, operation, registry, barrier) =
            (harness.store.clone(), operation.clone(), harness.capabilities.clone(), barrier.clone());
        writes.push(tokio::spawn(async move {
            barrier.wait().await;
            operation.run_with_configured_registry(registry, store.record_mt_runtime_status(input)).await
        }));
    }
    let mut child_errors = Vec::new();
    for (index, mut write) in writes.into_iter().enumerate() {
        let observed = match tokio::time::timeout(std::time::Duration::from_secs(15), &mut write).await {
            Ok(result) => result,
            Err(_) => {
                child_errors.push(format!("status child {index} exceeded its join deadline; custody retained"));
                eprintln!("status child observation failed before storage drain/retained join: {child_errors:?}");
                if let Err(error) = harness.storage.shutdown().await {
                    child_errors.push(format!("owned storage shutdown remains unresolved: {error}"));
                }
                eprintln!("status child diagnostics before unresolved retained join: {child_errors:?}");
                // A timed-out observation is not completion. Retain the handle
                // through the real storage cancellation/drain and actual join.
                (&mut write).await
            }
        };
        match observed {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                let message = format!("status child {index}: {error}");
                eprintln!("{message}");
                child_errors.push(message);
            }
            Err(error) => {
                let message = format!("status child {index} join: {error}");
                eprintln!("{message}");
                child_errors.push(message);
            }
        }
    }
    if !child_errors.is_empty() {
        eprintln!("child failures before potentially unresolved storage close/cleanup: {child_errors:?}");
        while !harness.storage.is_closed().await {
            if let Err(error) = harness.storage.shutdown().await {
                let message = format!("owned storage close not yet acknowledged: {error}");
                if !child_errors.contains(&message) {
                    eprintln!("{message}; original child failures: {child_errors:?}");
                    child_errors.push(message);
                }
            }
        }
        eprintln!("all child outcomes observed; diagnostics retained before fallible fixture cleanup: {child_errors:?}");
        harness.cleanup().await;
        panic!("all status children settled before cleanup: {child_errors:?}");
    }
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-eight-statuses");
    checkpoint.last_event_ledger_seq = harness.head(&posture.run_id).await;
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("actual head covers all committed child statuses");
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("all status references recover without chat or UI state");
    assert_eq!(recovered.mt_runtime_statuses.len(), 8);
    for input in inputs {
        assert!(recovered.mt_runtime_statuses.iter().any(|record| record.inner == input));
    }
    harness.cleanup().await;
}

/// Runs under the real Owner opt-in: only the diagnostics grant reads recovery children, a source read does not.
#[tokio::test]
async fn recovery_children_and_ledger_receipts_preserve_all_five_scope_fields_and_navigation() {
    with_diagnostics_owner("five-child-scopes", check_child_scopes).await;
}

/// The diagnostics read refuses a run with a stored record that differs from its receipt and names the kind and the run
/// to the owner, but not the content. The table permission hides such a row, so without the comparison with the receipts
/// in `require_readable_diagnostics` a changed tier answers that it is missing, and a changed lane, message, lease or MT
/// status is left out of a projection that looks complete.
///
/// The run itself differs: a run whose row is not readable answers exactly like a run that does not exist, because the
/// answer must not tell a caller that there is a run which it cannot read. That holds with another damaged record of the
/// run too. Only a log line tells the two apart, which this test does not read.
///
/// Every row is changed by the store owner without the table events, which no product path does. Not proven here: the
/// comparison of a row that is returned (the lib test `a_stored_record_must_be_the_record_of_its_receipt` does that),
/// a changed receipt, a row that is hidden for a lost document right, and the kinds that this read does not return.
#[tokio::test]
async fn diagnostics_name_the_run_and_kind_of_a_record_that_differs_from_its_receipt() {
    with_diagnostics_owner("changed-records", check_changed_records).await;
}

/// A lane that has ended, a lane that was started again and a run that a later launch extended are no false alarm: each
/// keeps its first receipt and has one readable row. With the record of its previous event each is refused, the run
/// like an absent run.
#[tokio::test]
async fn ended_and_restarted_lanes_and_an_extended_run_are_compared_with_their_latest_receipt() {
    with_diagnostics_owner("latest-receipts", check_latest_receipts).await;
}

/// A lane whose receipt was damaged disappears with its receipt, so the comparison with the receipts cannot notice it.
/// Both diagnostics reads still refuse and name the kind if a message or a lease names the lane. Lanes with both that
/// ended or were started again are no false alarm. Two checks refuse here, the one of the stored rows and
/// `require_named_lanes`, so the test turns red only without both.
///
/// The store owner changes the hash of the receipt, which the ledger grants to no signed-in user. This test replaces no
/// old one. Not proven here: `require_named_lanes` alone.
#[tokio::test]
async fn diagnostics_refuse_a_run_whose_message_or_lease_names_a_lane_with_a_damaged_receipt() {
    with_diagnostics_owner("damaged-lane-receipt", check_damaged_lane_receipts).await;
}

/// A record whose receipt was damaged is hidden together with the receipt. Its row still shows that it exists: both
/// diagnostics reads refuse the run and name the kind, for each of the kinds that they show, also for a lane that no
/// message or lease names. The run itself answers like an absent run. A receipt that left the scope of the reader is
/// refused in the same way. Red without the `stored` rows in `has_unreadable_record`, or if the table permission of
/// `model_lane_authority` shows only the run to that query.
///
/// The store owner damages each receipt, which the ledger grants to no signed-in user. This test replaces the refusal
/// that the diagnostics read had while the store read as the owner of the database. Not proven here: a record whose row
/// was removed or lost its scope too, which nothing notices, and what the query shows to other readers.
#[tokio::test]
async fn diagnostics_name_the_kind_of_a_record_whose_receipt_was_damaged() {
    with_diagnostics_owner("damaged-receipts", check_damaged_receipts).await;
}

/// A message whose document the reader may no longer read is left out without a word, as before: a refusal would tell the
/// reader that the message exists. Red if the table permission shows such a message to the query of the stored rows.
#[tokio::test]
async fn diagnostics_do_not_report_a_message_whose_document_the_reader_may_not_read() {
    with_diagnostics_owner("unreadable-document", check_unreadable_document).await;
}

/// A stored record that is no JSON refuses its own run and no other: a healthy run of the same owner and login is still
/// read, by its id and as the latest one. Red if the query of the stored rows reaches the lanes of other runs, as with
/// `record_kind IN [...]`, because the table permission fails for such a record.
///
/// The damaged run, also one whose own run record is no JSON, answers that the authority is unavailable, which the route
/// sends as 503. That answer has no text of its own, so it names neither the kind nor the run.
///
/// The store owner changes the row with `OPTION IMPORT`, which runs no event and no field rule; no signed-in user can.
/// This test replaces no old one. Not proven here: what another run and the latest read answer while a run record is no
/// JSON.
#[tokio::test]
async fn an_undecodable_record_refuses_its_own_run_and_no_other() {
    with_diagnostics_owner("undecodable-record", check_undecodable_record_of_another_run).await;
}

/// A message or lane whose receipt left the scope of the reader is hidden together with the receipt. Its stored row still
/// shows that it exists, so the replay refuses the run and does not return a shorter transcript. Red without `stored` in
/// `replay_complete_run`, or if the table permission of `model_lane_authority` shows no such row under `source_read`.
///
/// The store owner changes the receipt, which the ledger grants to no signed-in user. This test replaces no old one; two
/// tests in `model_lane_promotion_surreal_tests` recorded the gap for messages. Not proven here: a row that was removed
/// or lost its scope too, which nothing notices, and recovery, which does not notice such a lane.
#[tokio::test]
async fn replay_refuses_a_run_whose_message_or_lane_has_a_receipt_outside_the_scope() {
    with_diagnostics_owner("receipt-outside-scope", check_receipt_outside_scope).await;
}

const TIERS: [ModelLaneDiagnosticTier; 3] = [ModelLaneDiagnosticTier::FlightRecorder,
    ModelLaneDiagnosticTier::InternalDiagnostics, ModelLaneDiagnosticTier::Palmistry];

impl Harness<&mut IsolatedSurrealTestStore> {
    async fn record_tiers(&self, posture: &SurrealAdmissibleCrdtPosture) {
        for tier in TIERS {
            self.create_record(self.store.record_diagnostic_tier_status(diagnostic(posture, tier)))
                .await.expect("record diagnostic tier");
        }
    }

    /// Stores another record in one row, but not in its receipt, and returns the former one.
    async fn swap_record(&self, kind: &str, id: &str, record: &str) -> String {
        self.storage.test_swap_model_lane_field(handshake_core::storage::surreal::TestModelLaneField::RecordJson,
            kind, id, record).await.unwrap_or_else(|error| panic!("change the {kind} {id}: {error}"))
    }

    async fn stored_record(&self, kind: &str, id: &str) -> String {
        let stored = self.swap_record(kind, id, "{}").await;
        self.swap_record(kind, id, &stored).await;
        stored
    }

    /// Both diagnostics reads refuse the run while the row holds `record`, and answer again when it is restored.
    /// A changed run is not named: its answer equals the one for an absent run except for the requested id.
    async fn assert_record_refused(&self, run_id: &str, kind: &str, id: &str, record: &str, name: &str) {
        let stored = self.swap_record(kind, id, record).await;
        assert_ne!(stored, record, "{kind} {id}: the record is changed");
        let named = self.diagnostics(self.store.diagnostics_projection(run_id)).await.map(|_| ());
        let latest = self.diagnostics(self.store.latest_diagnostics_projection()).await.map(|_| ());
        self.swap_record(kind, id, &stored).await;
        use handshake_core::swarm_orchestration::model_lane::ModelLaneError::{IntegrityViolation, NotFound};
        let expected = format!("a recorded {name} of this run is not readable or damaged (run {run_id})");
        let absent_id = format!("absent-{run_id}");
        let absent = match self.diagnostics(self.store.diagnostics_projection(&absent_id)).await.map(|_| ()) {
            Err(NotFound(detail)) => detail.replace(&absent_id, run_id),
            other => panic!("an absent run is not found: {other:?}"),
        };
        for (read, answer) in [("by run", named), ("latest", latest)] {
            assert!(match &answer {
                Err(NotFound(detail)) => kind == "run" && *detail == absent,
                Err(IntegrityViolation(reason)) => kind != "run" && *reason == expected,
                _ => false,
            }, "{kind} {id}, {read}: {answer:?}");
        }
        self.diagnostics(self.store.diagnostics_projection(run_id)).await
            .unwrap_or_else(|error| panic!("{kind} {id}: the restored run is read again: {error}"));
    }
}

async fn check_changed_records(harness: Harness<&mut IsolatedSurrealTestStore>) {
    let posture = harness.posture("changed-records").await;
    let run_id = posture.run_id.as_str();
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let held = harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "lease-changed-records", "2099-01-01T00:00:00Z"))).await.expect("lease");
    harness.record_tiers(&posture).await;
    let status = harness.create_record(harness.store.record_mt_runtime_status(mt_status(&posture))).await.expect("MT status");
    harness.diagnostics(harness.store.diagnostics_projection(run_id)).await.expect("the unchanged run");

    let tier = diagnostic(&posture, ModelLaneDiagnosticTier::Palmistry).diagnostic_status_id;
    for (kind, id, field, name) in [
        ("run", run_id, "artifact_namespace", "run"),
        ("lane", posture.lane_id.as_str(), "role", "lane"),
        ("message", message.message_id.as_str(), "summary", "message"),
        ("lease", held.lease_id.as_str(), "takeover_policy_ref", "lease"),
        ("diagnostic_tier", tier.as_str(), "reason", "diagnostic tier"),
        ("mt_runtime_status", status.mt_status_id.as_str(), "proof_status_ref", "MT runtime status"),
    ] {
        let mut record: serde_json::Value = serde_json::from_str(&harness.stored_record(kind, id).await).expect("record");
        let body = if record["inner"].is_object() { &mut record["inner"] } else { &mut record };
        assert!(body[field].is_string(), "{kind}: {field} is stored");
        body[field] = json!("changed-after-the-receipt");
        harness.assert_record_refused(run_id, kind, id, &record.to_string(), name).await;
    }

    // With a changed lane the changed run still answers like an absent one.
    let lane = harness.swap_record("lane", &posture.lane_id, "{}").await;
    let run = harness.swap_record("run", run_id, "{}").await;
    let answer = harness.diagnostics(harness.store.diagnostics_projection(run_id)).await.map(|_| ());
    harness.swap_record("run", run_id, &run).await;
    harness.swap_record("lane", &posture.lane_id, &lane).await;
    assert!(matches!(&answer, Err(handshake_core::swarm_orchestration::model_lane::ModelLaneError::NotFound(_))),
        "a changed run with a changed lane: {answer:?}");
}

async fn check_damaged_lane_receipts(harness: Harness<&mut IsolatedSurrealTestStore>) {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError::IntegrityViolation;
    let posture = harness.posture("damaged-lane-receipt").await;
    let run_id = posture.run_id.as_str();
    harness.record_tiers(&posture).await;
    let (run, source) = harness.posture_run(&posture).await;
    let send = async |lane: &ModelLaneRecord| {
        harness.create_record(harness.store.record_message(message_between(&posture, &lane.lane_id, None, &lane.lane_id)))
            .await.unwrap_or_else(|error| panic!("a message of {}: {error}", lane.lane_id));
    };
    let hold = async |lane: &ModelLaneRecord| {
        harness.create_record(harness.store.record_lane_lease(lease_of(&posture, lane, &format!("lease-{}", lane.lane_id))))
            .await.unwrap_or_else(|error| panic!("a lease of {}: {error}", lane.lane_id));
    };

    let sender = harness.launch(&run, &source, "lane-sender", &ModelId::new_v7()).await;
    send(&sender).await;
    let holder = harness.launch(&run, &source, "lane-holder", &ModelId::new_v7()).await;
    hold(&holder).await;
    let live = harness.launch(&run, &source, "lane-ended", &ModelId::new_v7()).await;
    send(&live).await;
    hold(&live).await;
    let ended = harness.end_lane("lane-ended", ModelLaneStatus::Failed).await;
    let planned = ModelId::new_v7();
    let first = harness.launch(&run, &source, "lane-restarted", &planned).await;
    send(&first).await;
    harness.end_lane("lane-restarted", ModelLaneStatus::Failed).await;
    let restarted = harness.restart(&first, &planned).await;
    hold(&restarted).await;

    let assert_complete = async |case: &str| {
        let shown = harness.diagnostics(harness.store.diagnostics_projection(run_id)).await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!((shown.lanes.len(), shown.messages.len(), shown.active_lease_count), (5, 3, 3), "{case}");
        for stored in [&sender, &holder, &ended, &restarted] {
            assert!(shown.lanes.iter().any(|lane| lane.lane_id == stored.lane_id
                && lane.event_ledger_event_id == stored.event_ledger_event_id && lane.status == stored.status.as_str()),
                "{case}, {}: {:?}", stored.lane_id, shown.lanes);
        }
    };
    assert_complete("an ended and a restarted lane").await;

    let expected = format!("a recorded lane of this run is not readable or damaged (run {run_id})");
    for lane in [&sender, &holder] {
        let hash = harness.set_payload_hash(&lane.event_ledger_event_id, &"0".repeat(64)).await;
        assert_ne!(hash, "0".repeat(64), "{}: the receipt is changed", lane.lane_id);
        let named = harness.diagnostics(harness.store.diagnostics_projection(run_id)).await.map(|_| ());
        let latest = harness.diagnostics(harness.store.latest_diagnostics_projection()).await.map(|_| ());
        harness.set_payload_hash(&lane.event_ledger_event_id, &hash).await;
        for (read, answer) in [("by run", named), ("latest", latest)] {
            assert!(matches!(&answer, Err(IntegrityViolation(reason)) if *reason == expected),
                "{}, {read}: {answer:?}", lane.lane_id);
        }
        assert_complete(&format!("{}: the restored receipt", lane.lane_id)).await;
    }
}

async fn check_damaged_receipts(harness: Harness<&mut IsolatedSurrealTestStore>) {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError::{IntegrityViolation, NotFound};
    let posture = harness.posture("damaged-receipts").await;
    let run_id = posture.run_id.as_str();
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let held = harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "lease-damaged-receipts", "2099-01-01T00:00:00Z"))).await.expect("lease");
    harness.record_tiers(&posture).await;
    let status = harness.create_record(harness.store.record_mt_runtime_status(mt_status(&posture))).await.expect("MT status");
    let (run, source) = harness.posture_run(&posture).await;
    harness.launch(&run, &source, "lane-unnamed", &ModelId::new_v7()).await;
    let intact = harness.diagnostics(harness.store.diagnostics_projection(run_id)).await.expect("the undamaged run");
    let receipts = harness.store.test_scoped_authority_receipts(run_id, 256).await.expect("receipts as the store owner");

    let absent_id = format!("absent-{run_id}");
    let absent = match harness.diagnostics(harness.store.diagnostics_projection(&absent_id)).await.map(|_| ()) {
        Err(NotFound(detail)) => detail.replace(&absent_id, run_id),
        other => panic!("an absent run is not found: {other:?}"),
    };
    let assert_refused = async |kind: &str, name: &str| {
        let expected = format!("a recorded {name} of this run is not readable or damaged (run {run_id})");
        for (read, answer) in [
            ("by run", harness.diagnostics(harness.store.diagnostics_projection(run_id)).await.map(|_| ())),
            ("latest", harness.diagnostics(harness.store.latest_diagnostics_projection()).await.map(|_| ())),
        ] {
            assert!(match &answer {
                Err(NotFound(detail)) => kind == "run" && *detail == absent,
                Err(IntegrityViolation(reason)) => kind != "run" && *reason == expected,
                _ => false,
            }, "{kind}, {read}: {answer:?}");
        }
    };
    let tier = diagnostic(&posture, ModelLaneDiagnosticTier::Palmistry).diagnostic_status_id;
    for (kind, id, name) in [
        ("run", run_id, "run"),
        ("lane", posture.lane_id.as_str(), "lane"),
        ("lane", "lane-unnamed", "lane"),
        ("message", message.message_id.as_str(), "message"),
        ("lease", held.lease_id.as_str(), "lease"),
        ("diagnostic_tier", tier.as_str(), "diagnostic tier"),
        ("mt_runtime_status", status.mt_status_id.as_str(), "MT runtime status"),
    ] {
        let receipt = receipts.iter().find(|receipt| receipt.record_kind == kind && receipt.aggregate_id == id)
            .unwrap_or_else(|| panic!("the receipt of the {kind} {id}"));
        let hash = harness.set_payload_hash(&receipt.event_id, &"0".repeat(64)).await;
        assert_ne!(hash, "0".repeat(64), "{kind} {id}: the receipt is changed");
        assert_refused(kind, name).await;
        harness.set_payload_hash(&receipt.event_id, &hash).await;
        assert_eq!(harness.diagnostics(harness.store.diagnostics_projection(run_id)).await
            .unwrap_or_else(|error| panic!("{kind} {id}: the restored run is read again: {error}")), intact);
    }

    harness.store.test_corrupt_scoped_authority("lease", &held.lease_id, ModelLaneAuthorityTestCorruption::ReceiptScope)
        .await.expect("the store owner moves the receipt of the lease out of the scope of the reader");
    assert_refused("lease", "lease").await;
}

async fn check_undecodable_record_of_another_run(harness: Harness<&mut IsolatedSurrealTestStore>) {
    use handshake_core::storage::surreal::SurrealStorageError;
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    let broken = harness.posture("undecodable-broken").await;
    harness.record_tiers(&broken).await;
    let healthy = harness.posture("undecodable-healthy").await;
    harness.record_tiers(&healthy).await;
    assert_ne!(broken.run_id, healthy.run_id);
    assert_ne!(broken.lane_id, healthy.lane_id);
    harness.diagnostics(harness.store.diagnostics_projection(&broken.run_id)).await.expect("the other run before the damage");
    let intact = harness.diagnostics(harness.store.diagnostics_projection(&healthy.run_id)).await.expect("the healthy run");

    let stored = harness.swap_record("lane", &broken.lane_id, "no JSON").await;
    assert_ne!(stored, "no JSON", "the record is changed");
    let assert_unavailable = async |what: &str| {
        let refused = harness.diagnostics(harness.store.diagnostics_projection(&broken.run_id)).await.map(|_| ());
        assert!(matches!(&refused, Err(ModelLaneError::Surreal(SurrealStorageError::ResourceAuthorityUnavailable))),
            "{what}: {refused:?}");
    };
    assert_unavailable("a lane that is no JSON").await;
    assert_eq!(harness.diagnostics(harness.store.diagnostics_projection(&healthy.run_id)).await
        .expect("the healthy run by its id"), intact);
    assert_eq!(harness.diagnostics(harness.store.latest_diagnostics_projection()).await
        .expect("the healthy run as the latest one"), intact);

    harness.swap_record("lane", &broken.lane_id, &stored).await;
    harness.diagnostics(harness.store.diagnostics_projection(&broken.run_id)).await.expect("the restored run");
    harness.swap_record("run", &broken.run_id, "no JSON").await;
    assert_unavailable("a run that is no JSON").await;
}

async fn check_receipt_outside_scope(harness: Harness<&mut IsolatedSurrealTestStore>) {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError::IntegrityViolation;
    for kind in ["message", "lane"] {
        let posture = harness.posture(&format!("outside-scope-{kind}")).await;
        let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
        let (run, source) = harness.posture_run(&posture).await;
        // No message or lease names this lane.
        let lane = harness.launch(&run, &source, &format!("lane-outside-scope-{kind}"), &ModelId::new_v7()).await;
        let replay = harness.read(harness.store.replay_run(&posture.run_id)).await.expect("the intact run");
        assert_eq!((replay.lanes.len(), replay.messages.len()), (2, 1), "{kind}");
        let id = if kind == "message" { &message.message_id } else { &lane.lane_id };
        harness.store.test_corrupt_scoped_authority(kind, id, ModelLaneAuthorityTestCorruption::ReceiptScope)
            .await.expect("the store owner moves the receipt out of the scope of the reader");
        let answer = harness.read(harness.store.replay_run(&posture.run_id)).await.map(|_| ());
        let expected = format!("a recorded {kind} of this run is missing or differs from its receipt");
        assert!(matches!(&answer, Err(IntegrityViolation(reason)) if *reason == expected), "{kind}: {answer:?}");
    }
}

async fn check_unreadable_document(harness: Harness<&mut IsolatedSurrealTestStore>) {
    let posture = harness.posture("unreadable-document").await;
    let run_id = posture.run_id.as_str();
    let bound = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("bound message");
    assert!(bound.crdt_authority_binding.is_some());
    let plain = harness.create_record(harness.store.record_message(
        message_between(&posture, &posture.lane_id, None, "unbound"))).await.expect("message without a document");
    harness.record_tiers(&posture).await;
    let shown = async || {
        let projection = harness.diagnostics(harness.store.diagnostics_projection(run_id)).await.expect("diagnose the run");
        let mut ids: Vec<_> = projection.messages.into_iter().map(|message| message.message_id).collect();
        ids.sort();
        ids
    };
    let mut both = vec![bound.message_id.clone(), plain.message_id.clone()];
    both.sort();
    assert_eq!(shown().await, both);

    harness.revoke_document_read().await;
    assert_eq!(shown().await, vec![plain.message_id.clone()]);
}

async fn check_latest_receipts(harness: Harness<&mut IsolatedSurrealTestStore>) {
    let posture = harness.posture("latest-receipts").await;
    let run_id = posture.run_id.as_str();
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    harness.record_tiers(&posture).await;
    let (run, source) = harness.posture_run(&posture).await;

    let live = harness.launch(&run, &source, "lane-ended", &ModelId::new_v7()).await;
    let before_ending = harness.stored_record("lane", "lane-ended").await;
    let ended = harness.end_lane("lane-ended", ModelLaneStatus::Failed).await;
    assert_ne!(ended.event_ledger_event_id, live.event_ledger_event_id);

    let planned = ModelId::new_v7();
    let first = harness.launch(&run, &source, "lane-restarted", &planned).await;
    let stopped = harness.end_lane("lane-restarted", ModelLaneStatus::Failed).await;
    let before_restart = harness.stored_record("lane", "lane-restarted").await;
    let restarted = harness.restart(&first, &planned).await;
    assert_ne!(restarted.event_ledger_event_id, stopped.event_ledger_event_id);

    let before_extension = harness.stored_record("run", run_id).await;
    let mut joining_run = run.clone();
    joining_run.lane_ids = vec!["lane-joined".into()];
    let mut joining = source.clone();
    joining.lane_id = "lane-joined".into();
    joining.lane_span_id = "span-lane-joined".into();
    start_worker(&mut joining, &ModelId::new_v7(), 1);
    let (extended, joined) = harness.create_record(harness.store.record_prepared_launch((joining_run, joining)))
        .await.expect("a later launch extends the run");
    assert!(extended.lane_ids.contains(&"lane-joined".to_owned()) && extended.lane_ids.contains(&posture.lane_id));

    let replay = harness.read(harness.store.replay_run(run_id)).await.expect("read the run");
    assert_eq!(replay.run, extended);
    let lane = |id: &str| replay.lanes.iter().find(|lane| lane.lane_id == id).expect("a lane of the run");
    assert_eq!((lane("lane-ended"), lane("lane-restarted"), lane("lane-joined")), (&ended, &restarted, &joined));
    let shown = harness.diagnostics(harness.store.diagnostics_projection(run_id)).await.expect("diagnose the run");
    assert_eq!(shown.run.event_ledger_event_id, extended.event_ledger_event_id);
    for stored in [&ended, &restarted, &joined] {
        assert!(shown.lanes.iter().any(|lane| lane.lane_id == stored.lane_id
            && lane.event_ledger_event_id == stored.event_ledger_event_id && lane.status == stored.status.as_str()),
            "{}: {:?}", stored.lane_id, shown.lanes);
    }

    harness.assert_record_refused(run_id, "lane", "lane-ended", &before_ending, "lane").await;
    harness.assert_record_refused(run_id, "lane", "lane-restarted", &before_restart, "lane").await;
    harness.assert_record_refused(run_id, "run", run_id, &before_extension, "run").await;

    let mut input = checkpoint(&posture, &message, "checkpoint-latest-receipts");
    input.last_event_ledger_seq = harness.head(run_id).await;
    harness.create_record(harness.store.record_recovery_checkpoint(input)).await.expect("checkpoint");
    let recovered = harness.recover(harness.store.recover_run_after_restart(run_id)).await.expect("recover the run");
    assert_eq!(recovered.replay.run, replay.run);
    assert_eq!(in_lane_order(recovered.replay.lanes), in_lane_order(replay.lanes));
    assert_eq!(harness.recover(harness.store.recover_restartable_runs_at_boot()).await.expect("search the runs").len(), 1);
}

/// `error_codes` lists the error code of a recovery event and the code of its failure kind; `error_code` finds only the
/// first. An empty behavior id, tier or microtask id on the diagnostics route leaves the rows out that it narrows, and
/// the run answers. Red without the change: only `recovery-code` is listed, and each empty value is invalid input.
#[tokio::test]
async fn navigation_shows_the_failure_kind_of_a_recovery_event_and_answers_an_empty_diagnostics_filter() {
    with_diagnostics_owner("failure-kind", check_failure_kind_and_empty_filter).await;
}

async fn check_failure_kind_and_empty_filter(harness: Harness<&mut IsolatedSurrealTestStore>) {
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneError, ModelLaneNavigationLookup};
    let posture = harness.posture("failure-kind").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source");
    let (both, kind_only) = (ModelLaneRecoveryFailureKind::CrashedProcess, ModelLaneRecoveryFailureKind::MissingCheckpoint);
    for (id, failure_kind, error_code) in [
        ("event-both-codes", both, Some("recovery-code".to_owned())), ("event-kind-only", kind_only, None),
    ] {
        harness.recover(harness.store.record_recovery_event(NewModelLaneRecoveryEvent {
            failure_kind: Some(failure_kind), error_code, ..recovery_event(&posture, &message, id)
        })).await.expect("a recovery event with a failure kind");
    }
    harness.create_record(harness.store.record_diagnostic_tier_status(
        diagnostic(&posture, ModelLaneDiagnosticTier::FlightRecorder))).await.expect("a diagnostic tier");
    harness.create_record(harness.store.record_mt_runtime_status(mt_status(&posture))).await.expect("a microtask status");

    let found = harness.navigation(harness.store.navigation_by_recovery(&posture.run_id)).await.expect("navigate by recovery");
    assert_eq!(found.recovery_events.len(), 2);
    assert_eq!(found.error_codes, [kind_only.code(), both.code(), "recovery-code"]);
    let lookup = async |code: &str| harness.navigation(harness.store.navigation_by_lookup(ModelLaneNavigationLookup {
        lookup_kind: Some("error_code".into()), lookup_ref: Some(code.into()), ..Default::default()
    })).await;
    let by_code = lookup("recovery-code").await.expect("the run by the error code");
    assert_eq!((by_code.run.expect("run").run_id, by_code.error_codes), (posture.run_id.clone(), found.error_codes));
    for code in [both.code(), kind_only.code()] {
        let refused = lookup(code).await.expect_err("the code of a failure kind is shown, not searched");
        assert!(matches!(refused, ModelLaneError::NotFound(_)), "{code}: {refused}");
    }

    for (behavior_id, tier, mt_id, rows) in [
        (None, None, None, (1, 1)), (Some(""), None, None, (0, 1)), (None, Some(""), None, (0, 1)),
        (None, None, Some(""), (1, 0)), (None, None, Some("  "), (1, 0)),
    ] {
        let case = format!("{behavior_id:?} {tier:?} {mt_id:?}");
        let found = harness.navigation(harness.store.navigation_by_diagnostics(&posture.run_id, behavior_id, tier, mt_id))
            .await.unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(found.run.expect("the run").run_id, posture.run_id, "{case}");
        assert_eq!((found.diagnostic_tiers.len(), found.mt_runtime_statuses.len()), rows, "{case}");
        assert_eq!(found.lookup_ref, behavior_id.or(tier).or(mt_id).unwrap_or(&posture.run_id), "{case}");
    }
}

async fn check_child_scopes(harness: Harness<&mut IsolatedSurrealTestStore>) {
    let posture = harness.posture("five-child-scopes").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source");
    let event = harness.recover(harness.store.record_recovery_event(
        recovery_event(&posture, &message, "event-five-child-scopes")))
        .await.expect("canonical recovery event");
    harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "lease-five-child-scopes", "2099-01-01T00:00:00Z")))
        .await.expect("canonical lease");
    for tier in [ModelLaneDiagnosticTier::FlightRecorder, ModelLaneDiagnosticTier::InternalDiagnostics, ModelLaneDiagnosticTier::Palmistry] {
        harness.create_record(harness.store.record_diagnostic_tier_status(diagnostic(&posture, tier)))
            .await.expect("canonical diagnostic child");
    }
    let status = harness.create_record(harness.store.record_mt_runtime_status(mt_status(&posture)))
        .await.expect("canonical status child");
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-five-child-scopes");
    checkpoint.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(checkpoint.last_event_ledger_seq, status.event_ledger_seq);
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("canonical checkpoint child");
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope).expect("actual exact scope");
    let receipts = harness.joined_receipts(&posture.run_id, 256).await;
    for kind in ["recovery_checkpoint", "recovery_event", "lease", "diagnostic_tier", "mt_runtime_status"] {
        let matching = receipts.iter().filter(|r| r.record_kind == kind).collect::<Vec<_>>();
        assert!(!matching.is_empty(), "{kind} exact-scope proof must be nonzero");
        for row in matching {
            assert_eq!(row.owner_account_id, exact.owner_account_id.as_uuid().to_string());
            assert_eq!(row.actor_principal_id, exact.actor_principal_id.as_uuid().to_string());
            assert_eq!(row.authenticated_session_id, exact.authenticated_session_id.as_uuid().to_string());
            assert_eq!(row.access_space_id, exact.access_space_id.as_uuid().to_string());
            assert_eq!(row.workspace_id, exact.workspace_id.as_str());
        }
    }
    let replay = harness.read(harness.store.replay_run(&posture.run_id)).await.expect("owner replay");
    assert_eq!(replay.run.run_id, posture.run_id);
    let projection = harness.diagnostics(harness.store.diagnostics_projection(&posture.run_id))
        .await.expect("separately authorized diagnostics positive");
    assert_eq!(projection.run.run_id, posture.run_id);
    assert_eq!(projection.mt_runtime_statuses.len(), 1);
    let navigation = harness.navigation(harness.store.navigation_by_recovery(&posture.run_id))
        .await.expect("separately authorized navigation positive");
    assert_eq!(navigation.recovery_events.len(), 1);
    assert_eq!(navigation.recovery_events[0].aggregate_id, event.recovery_event_id);
    assert_eq!(navigation.recovery_events[0].run_id, event.run_id);
    assert_eq!(navigation.recovery_events[0].event_ledger_event_id, event.event_ledger_event_id);
    assert_eq!(navigation.recovery_events[0].event_ledger_seq, event.event_ledger_seq);
    assert_eq!(navigation.recovery_events[0].ordering_seq, Some(event.replay_order_seq));
    assert_eq!(harness.joined_receipts(&posture.run_id, 256).await, receipts,
        "passive diagnostics/navigation do not mutate");
    for (index, foreign_scope) in one_field_recovery_scopes(&harness.scope).into_iter().enumerate() {
        let foreign_exact = ExactResourceScopeAttribution::try_from_resource_scope(&foreign_scope).expect("complete counterfactual tuple");
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        lifecycle.register_active(foreign_exact).expect("isolated component lifecycle only");
        let foreign = ModelLaneStore::new_scoped_with_lifecycle(harness.storage.clone(), foreign_scope, lifecycle);
        let attempted = recovery_event(&posture, &message, &format!("event-foreign-attach-{index}"));
        assert!(harness.recover(foreign.record_recovery_event(attempted)).await.is_err());
        assert!(harness.read(foreign.replay_run(&posture.run_id)).await.is_err());
        assert!(harness.diagnostics(foreign.diagnostics_projection(&posture.run_id)).await.is_err());
        assert!(harness.navigation(foreign.navigation_by_recovery(&posture.run_id)).await.is_err());
        assert!(harness.read(foreign.test_scoped_authority_receipts(&posture.run_id, 256))
            .await.expect("foreign component receipt scan").is_empty());
    }
    assert_eq!(harness.joined_receipts(&posture.run_id, 256).await, receipts,
        "foreign child attach/read attempts do not mutate");
    harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await.expect("owner still recovers after denials");
    // The store owner corrupts and reads back: the receipt join holds the checkpoint before and drops it after.
    let checkpoint_receipts = || async {
        harness.store.test_scoped_authority_receipts(&posture.run_id, 256).await.expect("receipts as the store owner")
            .iter().filter(|receipt| receipt.aggregate_id == "checkpoint-five-child-scopes").count()
    };
    assert_eq!(checkpoint_receipts().await, 1);
    harness.store.test_corrupt_scoped_authority("recovery_checkpoint", "checkpoint-five-child-scopes",
        ModelLaneAuthorityTestCorruption::ProjectionEventSequence).await.expect("exact owned corruption counterfactual");
    assert_eq!(checkpoint_receipts().await, 0, "the checkpoint sequence differs from its receipt");
    for foreign_scope in one_field_recovery_scopes(&harness.scope) {
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&foreign_scope).expect("complete counterfactual");
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        lifecycle.register_active(exact).expect("isolated component lifecycle");
        let foreign = ModelLaneStore::new_scoped_with_lifecycle(harness.storage.clone(), foreign_scope, lifecycle);
        let error = harness.recover(foreign.recover_run_after_restart(&posture.run_id)).await.expect_err("foreign corruption remains undiscoverable");
        assert!(matches!(error, handshake_core::swarm_orchestration::model_lane::ModelLaneError::NotFound(_)
            | handshake_core::swarm_orchestration::model_lane::ModelLaneError::ScopeDenied(_)
            | handshake_core::swarm_orchestration::model_lane::ModelLaneError::AuthorityDenied(_)),
            "authority must deny before foreign integrity inspection");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_serializes_public_append_and_two_recoveries_with_current_orphans_and_later_boot() {
    let harness = Harness::create("mixed-recovery-race").await;
    let posture = harness.posture("mixed-recovery-race").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source message");
    let baseline = harness.recover(harness.store.record_recovery_event(
        recovery_event(&posture, &message, "event-before-mixed-race")))
        .await.expect("canonical in-bound recovery event");
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-mixed-race");
    checkpoint.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(checkpoint.last_event_ledger_seq, baseline.event_ledger_seq);
    let checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("checkpoint covers baseline before current lane");
    let replay = harness.read(harness.store.replay_run(&posture.run_id)).await.expect("canonical lane source");
    let mut lane = replay.lanes.iter().find(|lane| lane.lane_id == posture.lane_id)
        .expect("actual canonical source lane").inner.clone();
    lane.lane_id = "lane-current-mixed-race".into();
    lane.lane_span_id = "span-current-mixed-race".into();
    let lane = harness.create_record(harness.store.record_lane(lane)).await.expect("canonical current lane");
    for (id, expiry) in [("race-active", "2099-01-01T00:00:00Z"),
        ("race-expired-a", "2020-01-01T00:00:00Z"), ("race-expired-b", "2020-01-02T00:00:00Z")] {
        let mut input = lease(&posture, id, expiry);
        input.lane_id = Some(lane.lane_id.clone());
        input.scope_ref = format!("model-lane://{}/{}", posture.run_id, lane.lane_id);
        harness.create_record(harness.store.record_lane_lease(input)).await.expect("current canonical lease");
    }
    let workspace = harness.scope.workspace.as_ref().expect("workspace").as_str();
    // The recovery-event append runs under the Workspace/Update model_lane.recovery.execute
    // operation (Master Spec 11.1.6.1 [WP012-P2-AUTH-R2-002]; model_lane_schema.surql ~2061-2081).
    let append = harness.operation("model_lane.recovery.execute", ResourceKind::Workspace, workspace, ResourceAction::Update)
        .await.expect("genuine recovery-event append authority");
    let recover_a = harness.operation("model_lane.recovery.execute", ResourceKind::Workspace, workspace, ResourceAction::Update)
        .await.expect("genuine recovery authority");
    let recover_b = recover_a.clone();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(3));
    let ordinary_input = recovery_event(&posture, &message, "event-during-mixed-race");
    let (store, registry, gate) = (harness.store.clone(), harness.capabilities.clone(), barrier.clone());
    let mut ordinary = tokio::spawn(async move {
        gate.wait().await;
        append.run_with_configured_registry(registry, store.record_recovery_event(ordinary_input)).await
    });
    let (store, registry, gate, run_id) = (harness.store.clone(), harness.capabilities.clone(), barrier.clone(), posture.run_id.clone());
    let mut first = tokio::spawn(async move {
        gate.wait().await;
        recover_a.run_with_configured_registry(registry, store.recover_run_after_restart(&run_id)).await
    });
    let (store, registry, gate, run_id) = (harness.store.clone(), harness.capabilities.clone(), barrier.clone(), posture.run_id.clone());
    let mut second = tokio::spawn(async move {
        gate.wait().await;
        recover_b.run_with_configured_registry(registry, store.recover_run_after_restart(&run_id)).await
    });
    let (mut ordinary_result, mut first_result, mut second_result) = (None, None, None);
    let mut child_errors = Vec::new();
    if tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(
            async {
                let result = (&mut ordinary).await;
                match &result {
                    Ok(Err(error)) => eprintln!("append failed while other child custody remains held: {error}"),
                    Err(error) => eprintln!("append join failed while other child custody remains held: {error}"),
                    Ok(Ok(_)) => {}
                }
                ordinary_result = Some(result);
            },
            async {
                let result = (&mut first).await;
                match &result {
                    Ok(Err(error)) => eprintln!("first recovery failed while other child custody remains held: {error}"),
                    Err(error) => eprintln!("first recovery join failed while other child custody remains held: {error}"),
                    Ok(Ok(_)) => {}
                }
                first_result = Some(result);
            },
            async {
                let result = (&mut second).await;
                match &result {
                    Ok(Err(error)) => eprintln!("second recovery failed while other child custody remains held: {error}"),
                    Err(error) => eprintln!("second recovery join failed while other child custody remains held: {error}"),
                    Ok(Ok(_)) => {}
                }
                second_result = Some(result);
            },
        );
    }).await.is_err() {
        child_errors.push("mixed recovery join deadline exceeded; all handles and observed results retained".to_owned());
        eprintln!("mixed recovery observation failed before storage drain: {child_errors:?}");
        if let Err(error) = harness.storage.shutdown().await {
            child_errors.push(format!("owned storage shutdown remains unresolved: {error}"));
        }
    }
    if !child_errors.is_empty() {
        eprintln!("mixed recovery diagnostics before unresolved retained joins: {child_errors:?}");
    }
    // Results live outside the timed future, so completed handles are never
    // polled twice and unresolved handles are not detached or called settled.
    if ordinary_result.is_none() {
        let result = (&mut ordinary).await;
        match &result {
            Ok(Err(error)) => eprintln!("append failed before remaining retained joins: {error}"),
            Err(error) => eprintln!("append join failed before remaining retained joins: {error}"),
            Ok(Ok(_)) => {}
        }
        ordinary_result = Some(result);
    }
    if first_result.is_none() {
        let result = (&mut first).await;
        match &result {
            Ok(Err(error)) => eprintln!("first recovery failed before remaining retained joins: {error}"),
            Err(error) => eprintln!("first recovery join failed before remaining retained joins: {error}"),
            Ok(Ok(_)) => {}
        }
        first_result = Some(result);
    }
    if second_result.is_none() {
        let result = (&mut second).await;
        match &result {
            Ok(Err(error)) => eprintln!("second recovery failed before remaining retained joins: {error}"),
            Err(error) => eprintln!("second recovery join failed before remaining retained joins: {error}"),
            Ok(Ok(_)) => {}
        }
        second_result = Some(result);
    }
    let ordinary = match ordinary_result {
        Some(Ok(Ok(record))) => Some(record),
        Some(Ok(Err(error))) => { child_errors.push(format!("append failed: {error}")); None }
        Some(Err(error)) => { child_errors.push(format!("append join failed: {error}")); None }
        None => unreachable!("retained append join was observed"),
    };
    let mut recovered_runs = Vec::new();
    for (name, result) in [("first", first_result), ("second", second_result)] {
        match result {
            Some(Ok(Ok(record))) => recovered_runs.push(record),
            Some(Ok(Err(error))) => child_errors.push(format!("{name} recovery failed: {error}")),
            Some(Err(error)) => child_errors.push(format!("{name} recovery join failed: {error}")),
            None => unreachable!("retained recovery join was observed"),
        }
    }
    if !child_errors.is_empty() {
        eprintln!("child failures before potentially unresolved storage close/cleanup: {child_errors:?}");
        while !harness.storage.is_closed().await {
            if let Err(error) = harness.storage.shutdown().await {
                let message = format!("owned storage close not yet acknowledged: {error}");
                if !child_errors.contains(&message) {
                    eprintln!("{message}; original child failures: {child_errors:?}");
                    child_errors.push(message);
                }
            }
        }
        eprintln!("all child outcomes observed; diagnostics retained before fallible fixture cleanup: {child_errors:?}");
        harness.cleanup().await;
        panic!("all mixed recovery children settled before cleanup: {child_errors:?}");
    }
    let ordinary = ordinary.expect("successful append observed after every child settled");
    assert!((2..=4).contains(&ordinary.replay_order_seq));
    assert_eq!(recovered_runs.len(), 2);
    for recovered in &recovered_runs {
        assert_eq!(recovered.checkpoint, checkpoint);
        assert_eq!(recovered.active_leases.iter().map(|v| v.lease_id.as_str()).collect::<Vec<_>>(), vec!["race-active"]);
        assert_eq!(recovered.reclaimable_lease_ids, vec!["race-expired-a", "race-expired-b"]);
        assert!(!recovered.replay.lanes.iter().any(|v| v.lane_id == lane.lane_id));
        assert!(!recovered.recovery_events.iter().any(|v| v.recovery_event_id == ordinary.recovery_event_id));
        for orphan in recovered.recovery_events.iter().filter(|v| v.event_kind == ModelLaneRecoveryEventKind::OrphanDetected) {
            assert_eq!(orphan.session_id.as_deref(), Some(lane.session_id.as_str()));
            assert_eq!(orphan.model_session_id.as_deref(), Some(lane.model_session_id.as_str()));
            assert_eq!(orphan.parent_span_id.as_deref(), Some(lane.lane_span_id.as_str()));
        }
    }
    let canonical = harness.navigation(harness.store.navigation_by_recovery(&posture.run_id))
        .await.expect("full canonical tail read under separate original navigation grant");
    let canonical_events = recovered_runs[0].recovery_events.iter()
        .chain(std::iter::once(&ordinary)).collect::<Vec<_>>();
    assert_recovery_navigation(&canonical.recovery_events, &canonical_events, &[1, 2, 3, 4], 2);
    let mut later = lease(&posture, "race-expired-later", "2020-01-03T00:00:00Z");
    later.lane_id = Some(lane.lane_id.clone());
    later.scope_ref = format!("model-lane://{}/{}", posture.run_id, lane.lane_id);
    harness.create_record(harness.store.record_lane_lease(later)).await.expect("later current lease");
    let boot = harness.recover(harness.store.recover_restartable_runs_at_boot()).await.expect("later boot recovery");
    assert_eq!(boot.len(), 1);
    assert_eq!(boot[0].checkpoint, checkpoint);
    assert_eq!(boot[0].reclaimable_lease_ids, vec!["race-expired-a", "race-expired-b", "race-expired-later"]);
    let receipts = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256)).await.expect("later boot receipts");
    assert_eq!(harness.recover(harness.store.recover_restartable_runs_at_boot()).await.expect("repeat boot"), boot);
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256)).await.expect("repeat boot receipts"), receipts);
    let canonical = harness.navigation(harness.store.navigation_by_recovery(&posture.run_id)).await.expect("complete durable canonical tail");
    let canonical_events = boot[0].recovery_events.iter()
        .chain(std::iter::once(&ordinary)).collect::<Vec<_>>();
    assert_recovery_navigation(&canonical.recovery_events, &canonical_events, &[1, 2, 3, 4, 5], 3);
    harness.cleanup().await;
}

fn assert_recovery_navigation(
    navigation: &[ModelLaneNavigationScalar],
    canonical_events: &[&ModelLaneRecoveryEventRecord],
    expected_order: &[i64],
    expected_orphans: usize,
) {
    let mut events = canonical_events.to_vec();
    events.sort_by_key(|event| event.replay_order_seq);
    assert_eq!(events.iter().map(|event| event.recovery_event_id.as_str())
        .collect::<std::collections::BTreeSet<_>>().len(), events.len());
    assert_eq!(navigation.iter().map(|event| event.aggregate_id.as_str())
        .collect::<std::collections::BTreeSet<_>>().len(), navigation.len());
    assert_eq!(events.iter().map(|event| event.replay_order_seq).collect::<Vec<_>>(), expected_order);
    assert_eq!(navigation.iter().map(|event| event.ordering_seq).collect::<Vec<_>>(),
        expected_order.iter().copied().map(Some).collect::<Vec<_>>());
    assert_eq!(navigation.len(), events.len());
    for (scalar, event) in navigation.iter().zip(&events) {
        assert_eq!(scalar.aggregate_id, event.recovery_event_id);
        assert_eq!(scalar.run_id, event.run_id);
        assert_eq!(scalar.event_ledger_event_id, event.event_ledger_event_id);
        assert_eq!(scalar.event_ledger_seq, event.event_ledger_seq);
        assert_eq!(scalar.ordering_seq, Some(event.replay_order_seq));
    }
    assert_eq!(events.iter().filter(|event|
        event.event_kind == ModelLaneRecoveryEventKind::OrphanDetected).count(), expected_orphans);
}

fn one_field_recovery_scopes(scope: &ResourceScope) -> Vec<ResourceScope> {
    let mut owner = scope.clone(); owner.owner_account_id = OwnerAccountId::mint();
    let mut actor = scope.clone(); actor.actor_principal_id = ActorPrincipalId::mint();
    let mut session = scope.clone(); session.authenticated_session = Some(AuthenticatedSessionRef::mint());
    let mut access = scope.clone(); access.access_space = Some(AccessSpaceRef::mint());
    let mut workspace = scope.clone(); workspace.workspace = Some(WorkspaceScopeRef::new("workspace-foreign-recovery").expect("workspace"));
    vec![owner, actor, session, access, workspace]
}

#[tokio::test]
async fn recovery_rejects_post_checkpoint_crdt_message_as_repair_for_in_bound_missing_base() {
    let harness = Harness::create("late-crdt-repair").await;
    let posture = harness.posture("late-crdt-repair").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("real canonical initial message");
    let mut event = recovery_event(&posture, &message, "event-missing-crdt-base");
    event.event_kind = ModelLaneRecoveryEventKind::CrdtUpdateObserved;
    let event = harness.recover(harness.store.record_recovery_event(event))
        .await.expect("canonical observed recovery event missing CRDT base");
    let mut checkpoint = checkpoint(&posture, &message, "checkpoint-before-crdt-repair");
    checkpoint.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(checkpoint.last_event_ledger_seq, event.event_ledger_seq);
    harness.create_record(harness.store.record_recovery_checkpoint(checkpoint))
        .await.expect("actual head includes unresolved recovery event");
    assert_recovery_failure_without_mutation(&harness, &posture.run_id,
        ModelLaneRecoveryFailureKind::StaleCrdtBase).await;
    let mut repair = posture.message.clone();
    repair.message_id = "message-late-crdt-repair".into();
    repair.message_span_id = "span-message-late-crdt-repair".into();
    repair.idempotency_key = "idem-message-late-crdt-repair".into();
    repair.replay_order_key = "late-crdt-repair".into();
    let repair = harness.create_record(harness.store.record_message(repair))
        .await.expect("later actual CRDT-backed message");
    assert!(repair.crdt_authority_binding.is_some());
    assert!(repair.event_ledger_seq > event.event_ledger_seq);
    assert_recovery_failure_without_mutation(&harness, &posture.run_id,
        ModelLaneRecoveryFailureKind::StaleCrdtBase).await;
    harness.cleanup().await;
}

#[cfg(feature = "runtime-full")]
#[tokio::test]
async fn recovery_reconstructs_projection_drift_from_canonical_checkpoint_then_denies_corrupt_receipt() {
    let harness = Harness::create("canonical-checkpoint-drift").await;
    let posture = harness.posture("canonical-checkpoint-drift").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("genuine checkpoint source");
    let id = "checkpoint-canonical-drift";
    let mut input = checkpoint(&posture, &message, id);
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    let checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("genuine admitted checkpoint");
    let canonical = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("owner-only component baseline");
    harness.store.test_corrupt_owned_recovery_authority(&harness.isolated, "recovery_checkpoint", id,
        ModelLaneAuthorityTestCorruption::RecoveryCheckpointProjectionDrift)
        .await.expect("finite projection-only id and sequence drift");
    let drift = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component observation of actual projection drift");
    let record: serde_json::Value = serde_json::from_str(&drift.record_json).expect("projection JSON");
    assert_eq!(record["checkpoint_id"], "checkpoint-row-drift-mutated");
    let canonical_record: serde_json::Value = serde_json::from_str(&canonical.record_json).expect("canonical projection JSON");
    let mut normalized_record = record.clone();
    normalized_record["checkpoint_id"] = canonical_record["checkpoint_id"].clone();
    assert_eq!(normalized_record, canonical_record);
    assert_eq!(drift.event_seq, 999999);
    let mut unchanged_receipt = drift.clone();
    unchanged_receipt.record_json = canonical.record_json.clone();
    unchanged_receipt.event_seq = canonical.event_seq;
    assert_eq!(unchanged_receipt, canonical, "every canonical receipt field remains unchanged");
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("canonical ledger reconstructs projection-only drift");
    assert_eq!(recovered.checkpoint, checkpoint);
    let boot = harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect("boot also reconstructs canonical checkpoint");
    assert_eq!(boot.len(), 1);
    assert_eq!(boot[0].checkpoint, checkpoint);
    assert_eq!(harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component observation after successful native recovery"), drift);
    harness.store.test_corrupt_owned_recovery_authority(&harness.isolated, "recovery_checkpoint", id,
        ModelLaneAuthorityTestCorruption::RecoveryCheckpointReceiptIdentity)
        .await.expect("finite independent ledger identity corruption after projection drift");
    let corrupt = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component observation of actual corrupt ledger");
    let payload: serde_json::Value = serde_json::from_str(&corrupt.receipt_payload_json).expect("receipt JSON");
    assert_eq!(payload["record"]["checkpoint_id"], "checkpoint-row-drift-mutated-ledger");
    let prior_payload: serde_json::Value = serde_json::from_str(&drift.receipt_payload_json).expect("prior canonical receipt JSON");
    let mut normalized_payload = payload.clone();
    normalized_payload["record"]["checkpoint_id"] = prior_payload["record"]["checkpoint_id"].clone();
    assert_eq!(normalized_payload, prior_payload);
    assert_ne!(corrupt.receipt_payload_json, drift.receipt_payload_json);
    let mut unchanged = corrupt.clone();
    unchanged.receipt_payload_json = drift.receipt_payload_json.clone();
    assert_eq!(unchanged, drift, "ledger corruption preserves the projection and stored hash");
    assert_ne!(format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(
        corrupt.receipt_payload_json.as_bytes())), corrupt.receipt_payload_hash);
    let state = harness.recovery_state(&posture.run_id).await;
    assert!(harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await.is_err());
    assert!(harness.recover(harness.store.recover_restartable_runs_at_boot()).await.is_err());
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the denied recoveries write nothing");
    assert_eq!(harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component nonmutation observation after native denials"), corrupt);
    harness.cleanup().await;
}

#[cfg(feature = "runtime-full")]
#[tokio::test]
async fn recovery_denies_revoked_crdt_descendant_read_with_current_parent_recovery_grant() {
    let harness = Harness::create("recovery-child-read-revoked").await;
    let posture = harness.posture("recovery-child-read-revoked").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("genuine authenticated CRDT-backed message");
    assert!(message.crdt_authority_binding.is_some());
    let id = "checkpoint-recovery-child-read-revoked";
    let mut input = checkpoint(&posture, &message, id);
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    input.last_message_id = None;
    input.open_payload_refs.clear();
    let checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("checkpoint with no optional message or open-payload references");
    let before_revoke = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("genuine complete recovery before child Read revocation");
    assert_eq!(before_revoke.checkpoint, checkpoint);
    assert!(before_revoke.replay.messages.iter().any(|row| row == &message));
    let boot_before_revoke = harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect("genuine boot recovery before child Read revocation");
    assert_eq!(boot_before_revoke.len(), 1);
    assert_eq!(boot_before_revoke[0], before_revoke);
    let document_read = AuthorizationRequest {
        session_token: harness.session_token.clone(),
        channel_binding_hash: Some(harness.channel_hash.clone()),
        capability_id: "fs.read".into(), resource_kind: ResourceKind::RichDocument,
        external_resource_id: harness.document_id.clone(), action: ResourceAction::Read,
    };
    let parent_recovery = AuthorizationRequest {
        session_token: harness.session_token.clone(),
        channel_binding_hash: Some(harness.channel_hash.clone()),
        capability_id: "model_lane.recovery.execute".into(), resource_kind: ResourceKind::Workspace,
        external_resource_id: harness.scope.workspace.as_ref().expect("workspace").as_str().into(),
        action: ResourceAction::Update,
    };
    let child_before = harness.storage.authorize_protected_resource(document_read.clone())
        .await.expect("actual current child Read grant");
    let parent_before = harness.storage.authorize_protected_resource(parent_recovery.clone())
        .await.expect("actual current parent recovery grant");
    assert_ne!(child_before.grant_id, parent_before.grant_id);
    let checkpoint_before = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component-only owned checkpoint baseline");
    let head_before = harness.head(&posture.run_id).await;
    harness.storage.revoke_grant(&child_before.grant_id)
        .await.expect("revoke the actual child grant after genuine message admission");
    assert!(harness.storage.authorize_protected_resource(document_read).await.is_err());
    let parent_after = harness.storage.authorize_protected_resource(parent_recovery)
        .await.expect("parent Workspace recovery Update stays genuinely authorized");
    assert_eq!(parent_after.grant_id, parent_before.grant_id);
    assert_eq!(parent_after.resource_id, parent_before.resource_id);
    let direct = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect_err("filtered required CRDT message cannot become incomplete recovery success");
    let boot = harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect_err("boot must deny the same required descendant omission");
    assert_eq!(direct.to_string(), boot.to_string());
    for private in [&harness.document_id, &message.message_id, &message.payload_ref, &posture.run_id] {
        assert!(!direct.to_string().contains(private.as_str()), "membership denial cannot disclose a child or candidate identity");
    }
    assert_eq!(harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component-only checkpoint after both native denials"), checkpoint_before);
    assert_eq!(harness.head(&posture.run_id).await, head_before);
    assert_eq!(harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect_err("repeated direct recovery remains denied").to_string(), direct.to_string());
    assert_eq!(harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect_err("repeated boot recovery remains denied").to_string(), direct.to_string());
    assert_eq!(harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component-only checkpoint after repeated denials"), checkpoint_before);
    assert_eq!(harness.head(&posture.run_id).await, head_before);
    harness.cleanup().await;
}

#[tokio::test]
async fn boot_recovery_discovers_complete_scope_and_repeats_with_uncheckpointed_run() {
    let harness = Harness::create("boot-complete-scope").await;
    let posture = harness.posture("boot-complete-scope").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("genuine checkpoint source");
    let mut input = checkpoint(&posture, &message, "checkpoint-boot-complete-scope");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    let checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("genuine checkpointed run");
    let mut uncheckpointed = harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("genuine run input lineage").run.inner;
    uncheckpointed.run_id = "run-boot-complete-uncheckpointed".into();
    uncheckpointed.trace_id = "trace-boot-complete-uncheckpointed".into();
    uncheckpointed.run_span_id = "span-boot-complete-uncheckpointed".into();
    uncheckpointed.lane_ids = vec!["lane-boot-complete-never-created".into()];
    uncheckpointed.event_ledger_stream_id = "model-lane://boot-complete-uncheckpointed".into();
    uncheckpointed.idempotency_key = "idem-boot-complete-uncheckpointed".into();
    uncheckpointed.replay_order_key = "boot-complete-uncheckpointed".into();
    let uncheckpointed = harness.create_record(harness.store.record_run(uncheckpointed))
        .await.expect("genuine run creation without checkpoint or prior coordination");
    #[cfg(all(feature = "surreal-test-support", feature = "test-utils"))]
    {
        assert!(harness.read(harness.store.test_recovery_discovery_read_proof()).await.is_err());
        assert!(harness.create_record(harness.store.test_recovery_discovery_read_proof()).await.is_err());
        let proof = harness.recover(harness.store.test_recovery_discovery_read_proof())
            .await.expect("actual native same-mode finite field proof with scalar controls");
        let actual_keys = proof.as_object().expect("finite proof object").keys()
            .map(String::as_str).collect::<std::collections::BTreeSet<_>>();
        let expected_keys = ["candidate_count", "projection_control_count", "receipt_control_count",
            "star_denied", "alias_expression_wrap_denied", "pointers_denied", "virtual_ids_denied"]
            .into_iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(actual_keys, expected_keys, "finite proof cannot return any row or child data");
        assert_eq!(proof["candidate_count"].as_u64(), Some(2),
            "complete native discovery includes the genuine uncheckpointed run without prior coordination");
        assert!(proof["projection_control_count"].as_u64().expect("actual projection count") >= 2);
        assert!(proof["receipt_control_count"].as_u64().expect("actual receipt count") >= 2);
        for name in ["star_denied", "alias_expression_wrap_denied", "pointers_denied", "virtual_ids_denied"] {
            assert_eq!(proof[name].as_bool(), Some(true), "actual native field restriction {name}");
        }
    }
    let boot = harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect("complete same-scope native boot discovery");
    assert_eq!(boot.len(), 1);
    assert_eq!(boot[0].checkpoint, checkpoint);
    assert_eq!(harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect("repeated complete native boot recovery"), boot);
    assert!(harness.read(harness.store.test_scoped_authority_receipts(&uncheckpointed.run_id, 64))
        .await.expect("uncheckpointed run remains durably visible").iter()
        .all(|row| row.record_kind != "recovery_checkpoint"));
    let (receipts, _) = harness.recovery_state(&uncheckpointed.run_id).await;
    assert!(receipts.iter().any(|row| row.record_kind == "run")
        && receipts.iter().all(|row| row.record_kind != "recovery_checkpoint"), "boot wrote no checkpoint for this run");
    harness.cleanup().await;
}

/// Another signed-in account with the same recovery right in its own workspace neither finds nor recovers a
/// restartable run of the owner, and its refusal is the one for a run that does not exist.
#[tokio::test]
async fn restart_recovery_of_another_account_neither_lists_nor_recovers_the_run_of_the_owner() {
    let harness = Harness::create("restart-foreign-owner").await;
    let posture = harness.posture("restart-foreign-owner").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("source message of the owner");
    let mut input = checkpoint(&posture, &message, "checkpoint-restart-foreign-owner");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    let owned = harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("restartable run of the owner");
    let mut own_run = harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("run of the owner as a template").run.inner;
    let state = harness.recovery_state(&posture.run_id).await;
    let head = harness.head(&posture.run_id).await;
    assert!(state.0.iter().any(|row| row.aggregate_id == owned.checkpoint_id));

    let other = AuthenticatedModelLaneFixture::create(&harness.storage, "restart-foreign-other",
        &["model_lane.navigation.read", "model_lane.recovery.execute"])
        .await.expect("second signed-in account");
    let owner = &harness.fixture.as_ref().expect("live owner fixture").identity;
    assert_ne!(other.identity.account_id, owner.account_id);
    assert_ne!(other.identity.session_id, owner.session_id);
    assert_ne!(other.identity.workspace_id, owner.workspace_id);
    let other_store = other.store();
    own_run.run_id = "run-restart-other-account".into();
    own_run.trace_id = "trace-restart-other-account".into();
    own_run.run_span_id = "span-restart-other-account".into();
    own_run.lane_ids = vec!["lane-restart-other-account".into()];
    own_run.event_ledger_stream_id = "model-lane://restart-other-account".into();
    own_run.idempotency_key = "idem-restart-other-account".into();
    own_run.replay_order_key = "restart-other-account".into();
    let own_run = other.workspace_create().await.expect("Workspace Create of the second account")
        .run_with_configured_registry(other.capabilities.clone(), other_store.record_run(own_run))
        .await.expect("run without checkpoint of the second account");
    let update = other.operation(ResourceKind::Workspace, &other.identity.workspace_id,
        ResourceAction::Update, "model_lane.recovery.execute").await.expect("recovery right of the second account");

    let listed = update.run_with_configured_registry(other.capabilities.clone(),
        other_store.recover_restartable_runs_at_boot()).await.expect("the second account may ask");
    assert!(listed.is_empty(), "the restartable run of the owner is not listed");

    // Its own run gets past the authority checks and lacks only a checkpoint. So the refusals below are
    // about the run they name, not about the right of the second account.
    let own = update.run_with_configured_registry(other.capabilities.clone(),
        other_store.recover_run_after_restart(&own_run.run_id)).await.expect_err("no checkpoint");
    assert!(own.to_string().contains(ModelLaneRecoveryFailureKind::MissingCheckpoint.as_str()), "{own}");

    let unknown = "run-restart-never-recorded";
    let denied = update.run_with_configured_registry(other.capabilities.clone(),
        other_store.recover_run_after_restart(&posture.run_id)).await.expect_err("run of the owner");
    let absent = update.run_with_configured_registry(other.capabilities.clone(),
        other_store.recover_run_after_restart(unknown)).await.expect_err("run that does not exist");
    assert_eq!(std::mem::discriminant(&denied), std::mem::discriminant(&absent), "{denied} against {absent}");
    // The caller sent the run id itself. Everything else has to be the same text.
    let texts = |error: &handshake_core::swarm_orchestration::model_lane::ModelLaneError, run_id: &str|
        [error.to_string(), format!("{error:?}")].map(|text| text.replace(run_id, "RUN"));
    let shown = texts(&denied, &posture.run_id);
    assert_eq!(shown, texts(&absent, unknown));
    for value in [&posture.lane_id, &posture.session_id, &posture.model_session_id, &message.message_id,
        &message.payload_ref, &owned.checkpoint_id, &owned.event_ledger_stream_id, &harness.document_id,
        &owner.account_id, &owner.principal_id, &owner.session_id, &owner.access_space_id, &owner.workspace_id] {
        assert!(shown.iter().all(|text| !text.contains(value.as_str())), "the refusal names {value} of the owner");
    }
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "nothing was written for the owner");
    assert_eq!(harness.head(&posture.run_id).await, head);

    let recovered = harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect("recovery by the owner");
    assert_eq!(recovered.len(), 1, "the owner has exactly one restartable run");
    assert_eq!(recovered[0].checkpoint, owned);
    drop(update); drop(other_store); drop(other);
    harness.cleanup().await;
}

/// Another session of the same person in the same workspace, and the same session in another workspace, each
/// have the recovery right of their own. Neither finds nor recovers the restartable run of the owner.
#[tokio::test]
async fn restart_recovery_keeps_runs_of_another_session_and_another_workspace_apart() {
    let harness = Harness::create("restart-apart").await;
    let posture = harness.posture("restart-apart").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("source message of the owner");
    let mut input = checkpoint(&posture, &message, "checkpoint-restart-apart");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    let owned = harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("restartable run of the owner");
    let template = harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("run of the owner as a template").run.inner;
    let state = harness.recovery_state(&posture.run_id).await;
    let owner = &harness.fixture.as_ref().expect("live owner fixture").identity;

    let session = harness.storage.issue_authenticated_session(&owner.account_id, &owner.principal_id,
        &owner.access_space_id, Some(&owner.channel_binding_hash), std::time::Duration::from_secs(3600))
        .await.expect("second session of the owner");
    let mut other_session = owner.clone();
    other_session.scope = owner.scope.clone().with_session(AuthenticatedSessionRef::from_uuid(
        uuid::Uuid::parse_str(&session.session_id).expect("session UUID")));
    other_session.session_id = session.session_id;
    other_session.session_token = session.token;

    let workspace = AuthenticatedModelLaneTestOperation::create_workspace(&harness.storage, &owner.session_token,
        &owner.channel_binding_hash, handshake_core::storage::NewWorkspace { name: "restart-apart-second".into() })
        .await.expect("second workspace of the owner");
    let mut other_workspace = owner.clone();
    other_workspace.scope = owner.scope.clone()
        .with_workspace(WorkspaceScopeRef::new(workspace.id.clone()).expect("workspace id"));
    other_workspace.workspace_id = workspace.id;

    // Both contexts record their run first, so each looks for its own while the runs of the others are stored.
    let mut contexts = Vec::new();
    for (field, mut identity) in [("session", other_session), ("workspace", other_workspace)] {
        identity.exact = ExactResourceScopeAttribution::try_from_resource_scope(&identity.scope)
            .expect("complete scope");
        let (exact, owner_exact) = (&identity.exact, &owner.exact);
        let different = [
            ("account", exact.owner_account_id != owner_exact.owner_account_id),
            ("principal", exact.actor_principal_id != owner_exact.actor_principal_id),
            ("session", exact.authenticated_session_id != owner_exact.authenticated_session_id),
            ("access space", exact.access_space_id != owner_exact.access_space_id),
            ("workspace", exact.workspace_id != owner_exact.workspace_id),
        ].into_iter().filter_map(|(name, differs)| differs.then_some(name)).collect::<Vec<_>>();
        assert_eq!(different, [field], "exactly this field differs from the owner");
        let context = AuthenticatedModelLaneFixture::attach(identity, &harness.storage)
            .await.expect("attach the other context");
        let mut run = template.clone();
        run.run_id = format!("run-restart-other-{field}");
        run.trace_id = format!("trace-restart-other-{field}");
        run.run_span_id = format!("span-restart-other-{field}");
        run.lane_ids = vec![format!("lane-restart-other-{field}")];
        run.event_ledger_stream_id = format!("model-lane://restart-other-{field}");
        run.idempotency_key = format!("idem-restart-other-{field}");
        run.replay_order_key = format!("restart-other-{field}");
        let create = context.workspace_create().await
            .unwrap_or_else(|error| panic!("{field}: Workspace Create: {error}"));
        create.run_with_configured_registry(context.capabilities.clone(), context.store().record_run(run))
            .await.unwrap_or_else(|error| panic!("{field}: its own run without a checkpoint: {error}"));
        contexts.push((field, context));
    }

    for (field, context) in &contexts {
        let store = context.store();
        // The grant from the creation of the workspace has to cover this; the test issues none.
        let update = context.operation(ResourceKind::Workspace, &context.identity.workspace_id,
            ResourceAction::Update, "model_lane.recovery.execute").await
            .unwrap_or_else(|error| panic!("{field}: recovery right: {error}"));
        let proof = update.run_with_configured_registry(context.capabilities.clone(),
            store.test_recovery_discovery_read_proof()).await
            .unwrap_or_else(|error| panic!("{field}: discovery of its own run: {error}"));
        assert_eq!(proof["candidate_count"].as_u64(), Some(1), "{field}: only its own run is found");
        let listed = update.run_with_configured_registry(context.capabilities.clone(),
            store.recover_restartable_runs_at_boot()).await
            .unwrap_or_else(|error| panic!("{field}: recovery at start: {error}"));
        assert!(listed.is_empty(), "{field}: the restartable run of the owner is not listed");

        let unknown = "run-restart-never-recorded";
        let denied = update.run_with_configured_registry(context.capabilities.clone(),
            store.recover_run_after_restart(&posture.run_id)).await.expect_err("run of the owner");
        let absent = update.run_with_configured_registry(context.capabilities.clone(),
            store.recover_run_after_restart(unknown)).await.expect_err("run that does not exist");
        // The caller sent the run id itself. Everything else has to be the same text.
        assert_eq!(format!("{denied:?}").replace(posture.run_id.as_str(), "RUN"),
            format!("{absent:?}").replace(unknown, "RUN"), "{field}");
        assert_eq!(denied.to_string().replace(posture.run_id.as_str(), "RUN"),
            absent.to_string().replace(unknown, "RUN"), "{field}");
        assert_eq!(harness.recovery_state(&posture.run_id).await, state, "{field}: nothing was written for the owner");
    }

    let proof = harness.recover(harness.store.test_recovery_discovery_read_proof())
        .await.expect("discovery by the owner");
    assert_eq!(proof["candidate_count"].as_u64(), Some(1), "the owner finds only its own run");
    let recovered = harness.recover(harness.store.recover_restartable_runs_at_boot())
        .await.expect("recovery by the owner");
    assert_eq!(recovered.len(), 1, "the owner has exactly one restartable run");
    assert_eq!(recovered[0].checkpoint, owned);
    drop(contexts);
    harness.cleanup().await;
}

#[cfg(feature = "runtime-full")]
#[tokio::test]
async fn recovery_denies_persisted_receipt_stream_counterfactual_with_valid_payload_hash() {
    let harness = Harness::create("persisted-receipt-stream").await;
    let posture = harness.posture("persisted-receipt-stream").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("genuine checkpoint source");
    let id = "checkpoint-persisted-receipt-stream";
    let mut input = checkpoint(&posture, &message, id);
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("genuine admitted checkpoint");
    let before = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("owner-only component baseline");
    harness.store.test_corrupt_owned_recovery_authority(&harness.isolated, "recovery_checkpoint", id,
        ModelLaneAuthorityTestCorruption::RecoveryCheckpointStream)
        .await.expect("finite receipt-only stream counterfactual");
    let changed = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component observation of actual receipt stream");
    let payload: serde_json::Value = serde_json::from_str(&changed.receipt_payload_json).expect("receipt JSON");
    assert_ne!(changed.receipt_session_run_id, before.receipt_session_run_id);
    assert_eq!(payload["record"]["event_ledger_stream_id"], changed.receipt_session_run_id);
    let original_payload: serde_json::Value = serde_json::from_str(&before.receipt_payload_json).expect("original receipt JSON");
    let mut normalized_payload = payload.clone();
    normalized_payload["record"]["event_ledger_stream_id"] = original_payload["record"]["event_ledger_stream_id"].clone();
    assert_eq!(normalized_payload, original_payload);
    assert_eq!(changed.receipt_payload_hash, format!("{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(changed.receipt_payload_json.as_bytes())));
    let mut unchanged = changed.clone();
    unchanged.receipt_session_run_id = before.receipt_session_run_id.clone();
    unchanged.receipt_payload_json = before.receipt_payload_json.clone();
    unchanged.receipt_payload_hash = before.receipt_payload_hash.clone();
    assert_eq!(unchanged, before, "the projection and every other receipt field stay unchanged");
    let state = harness.recovery_state(&posture.run_id).await;
    assert!(harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await.is_err());
    assert!(harness.recover(harness.store.recover_restartable_runs_at_boot()).await.is_err());
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the denied recoveries write nothing");
    assert_eq!(harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_checkpoint", &posture.run_id, id)
        .await.expect("component nonmutation observation after native denials"), changed);
    harness.cleanup().await;
}

#[cfg(feature = "runtime-full")]
#[tokio::test]
async fn recovery_denies_persisted_gap_in_complete_canonical_recovery_order_without_mutation() {
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneError, ModelLaneRecoveryFailureKind};

    let harness = Harness::create("persisted-order-gap").await;
    let posture = harness.posture("persisted-order-gap").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("genuine recovery source");
    let first = harness.recover(harness.store.record_recovery_event(
        recovery_event(&posture, &message, "event-persisted-gap-first")))
        .await.expect("first admitted recovery event");
    let second = harness.recover(harness.store.record_recovery_event(
        recovery_event(&posture, &message, "event-persisted-gap-second")))
        .await.expect("second admitted recovery event");
    assert_eq!(first.replay_order_seq, 1);
    assert_eq!(second.replay_order_seq, 2);
    let mut input = checkpoint(&posture, &message, "checkpoint-persisted-gap");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("checkpoint covers actual admitted second event");
    let before = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_event", &posture.run_id, &second.recovery_event_id)
        .await.expect("owner-only component baseline");
    harness.store.test_corrupt_owned_recovery_authority(&harness.isolated, "recovery_event",
        &second.recovery_event_id, ModelLaneAuthorityTestCorruption::RecoveryReplayOrderGap)
        .await.expect("finite admitted second event becomes persisted order three");
    let changed = harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_event", &posture.run_id, &second.recovery_event_id)
        .await.expect("component observation of actual persisted order gap");
    let record: serde_json::Value = serde_json::from_str(&changed.record_json).expect("projection JSON");
    let payload: serde_json::Value = serde_json::from_str(&changed.receipt_payload_json).expect("receipt JSON");
    assert_eq!(record["replay_order_seq"], 3);
    assert_eq!(payload["record"]["replay_order_seq"], 3);
    let original_record: serde_json::Value = serde_json::from_str(&before.record_json).expect("original projection JSON");
    let original_payload: serde_json::Value = serde_json::from_str(&before.receipt_payload_json).expect("original receipt JSON");
    let mut normalized_record = record.clone();
    let mut normalized_payload = payload.clone();
    normalized_record["replay_order_seq"] = original_record["replay_order_seq"].clone();
    normalized_payload["record"]["replay_order_seq"] = original_payload["record"]["replay_order_seq"].clone();
    assert_eq!(normalized_record, original_record);
    assert_eq!(normalized_payload, original_payload);
    assert_eq!(changed.receipt_payload_hash, format!("{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(changed.receipt_payload_json.as_bytes())));
    let mut unchanged = changed.clone();
    unchanged.record_json = before.record_json.clone();
    unchanged.receipt_payload_json = before.receipt_payload_json.clone();
    unchanged.receipt_payload_hash = before.receipt_payload_hash.clone();
    assert_eq!(unchanged, before, "only persisted order and its explicit hash adaptation change");
    let state = harness.recovery_state(&posture.run_id).await;
    let gap = format!("{} {} fenced recovery ordering gap for run_id {}: expected replay_order_seq 2, got 3",
        ModelLaneRecoveryFailureKind::EventLedgerSequenceGap.code(),
        ModelLaneRecoveryFailureKind::EventLedgerSequenceGap.as_str(), posture.run_id);
    let named = harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await
        .expect_err("a run with a gap in its order is not recovered");
    assert!(matches!(&named, ModelLaneError::InvalidInput(reason) if *reason == gap), "{named:?}");
    let at_boot = harness.recover(harness.store.recover_restartable_runs_at_boot()).await
        .expect_err("nor is it at the start of the program");
    assert!(matches!(&at_boot, ModelLaneError::InvalidInput(reason) if *reason == gap), "{at_boot:?}");
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "the denied recoveries write nothing");
    assert_eq!(harness.store.test_recovery_authority_snapshot(
        &harness.isolated, "recovery_event", &posture.run_id, &second.recovery_event_id)
        .await.expect("component nonmutation observation after native denials"), changed);
    harness.cleanup().await;
}

#[tokio::test]
async fn prepared_cloud_launch_denies_unbacked_projection_and_consent_without_lane_publication() {
    use handshake_core::swarm_orchestration::model_lane::{
        LaunchAuthority, ModelLaneError, ModelLaneKind, ModelLaneProviderKind, RuntimeBinding,
    };

    let harness = Harness::create("cloud-unbacked-authority").await;
    let posture = harness.posture("cloud-unbacked-authority").await;
    let before = harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("read genuine authenticated source run and lane");
    let before_receipts = harness.read(harness.store.test_scoped_authority_receipts(
        &posture.run_id, 256,
    )).await.expect("read genuine source ModelLane receipts");
    assert!(!before_receipts.is_empty());

    let run_id = format!("cloud-denied-run-{}", uuid::Uuid::now_v7());
    let lane_id = format!("cloud-denied-lane-{}", uuid::Uuid::now_v7());
    let stream_id = format!("model-lane://{run_id}/events");
    let projection_ref = format!("cloud-projection-plan://{run_id}/{lane_id}");
    let consent_ref = format!("cloud-consent-receipt://{run_id}/{lane_id}");
    let mut run = before.run.inner.clone();
    run.run_id = run_id.clone();
    run.lane_ids = vec![lane_id.clone()];
    run.event_ledger_stream_id = stream_id.clone();
    run.projection_plan_ref = Some(projection_ref.clone());
    run.consent_receipt_ref = Some(consent_ref.clone());
    run.idempotency_key = format!("prepared-cloud-denial-{run_id}");
    run.replay_order_key = format!("0001-{run_id}");
    run.selected_model_id = Some("model://dexterity/byok_cloud/gpt-4o-mini".into());
    run.candidate_model_ids = vec!["model://dexterity/byok_cloud/gpt-4o-mini".into()];
    let mut lane = before.lanes.iter().find(|lane| lane.lane_id == posture.lane_id)
        .expect("genuine source lane").inner.clone();
    lane.run_id = run_id.clone();
    lane.lane_id = lane_id.clone();
    lane.lane_span_id = format!("span-{lane_id}");
    lane.event_ledger_stream_id = stream_id;
    lane.kind = ModelLaneKind::CloudModel;
    lane.runtime_binding = RuntimeBinding::Cloud;
    lane.launch_authority = LaunchAuthority::CloudLane;
    lane.provider_kind = ModelLaneProviderKind::OpenAi;
    lane.model_id = run.selected_model_id.clone();
    lane.adapter_id = "openai_byok".into();
    lane.backend = "cloud_lane_openai".into();
    lane.projection_plan_ref = run.projection_plan_ref.clone();
    lane.consent_receipt_ref = run.consent_receipt_ref.clone();
    assert!(run.engine_profile.is_none() && lane.engine_profile.is_none());

    let denied = harness.create_record(harness.store.record_prepared_launch((run, lane)))
        .await.expect_err("unbacked durable cloud authority must deny prepared launch");
    let expected = format!(
        "CX-MM-007 cloud lane launch denied for run_id {run_id} lane_id {lane_id}: final cloud launch insertion fence denied: invalid model lane input: ProjectionPlan {projection_ref} is not durable"
    );
    match denied {
        ModelLaneError::InvalidInput(reason) => assert_eq!(reason, expected),
        other => panic!("expected exact CX-MM-007 durable projection denial, got {other}"),
    }
    assert!(matches!(
        harness.read(harness.store.replay_run(&run_id)).await,
        Err(ModelLaneError::NotFound(reason)) if reason == format!("run_id {run_id}")
    ), "denied prepared cloud run must not be published");
    assert!(harness.read(harness.store.test_scoped_authority_receipts(&run_id, 256))
        .await.expect("inspect denied run ModelLane authority receipts").is_empty(),
        "denial must not publish ModelLane run/lane authority or linked receipts");
    assert_eq!(harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("read original run after cloud denial"), before);
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(
        &posture.run_id, 256,
    )).await.expect("read original ModelLane receipts after cloud denial"), before_receipts);
    harness.cleanup().await;
}
impl Harness {
    /// A cloud lane for `run` that names a projection plan and a consent which are not stored.
    async fn unbacked_cloud_lane(&self, posture: &SurrealAdmissibleCrdtPosture, run_id: &str, lane_id: &str) -> NewModelLane {
        use handshake_core::swarm_orchestration::model_lane::{
            LaunchAuthority, ModelLaneKind, ModelLaneProviderKind, RuntimeBinding,
        };
        let (_, mut lane) = self.posture_run(posture).await;
        lane.run_id = run_id.into();
        lane.lane_id = lane_id.into();
        lane.lane_span_id = format!("span-{lane_id}");
        lane.kind = ModelLaneKind::CloudModel;
        lane.runtime_binding = RuntimeBinding::Cloud;
        lane.launch_authority = LaunchAuthority::CloudLane;
        lane.provider_kind = ModelLaneProviderKind::OpenAi;
        lane.model_id = Some("model://dexterity/byok_cloud/gpt-4o-mini".into());
        lane.adapter_id = "openai_byok".into();
        lane.backend = "cloud_lane_openai".into();
        lane.projection_plan_ref = Some(format!("cloud-projection-plan://{run_id}/{lane_id}"));
        lane.consent_receipt_ref = Some(format!("cloud-consent-receipt://{run_id}/{lane_id}"));
        assert!(lane.engine_profile.is_none());
        lane
    }

    /// Launches the lane of [`Self::unbacked_cloud_lane`] and checks the complete answer.
    async fn refuse_cloud_lane(&self, lane: &NewModelLane) {
        let refused = self.create_record(self.store.record_lane(lane.clone())).await
            .expect_err("a cloud lane without a stored plan is refused");
        let expected = format!(
            "CX-MM-007 cloud lane launch denied for run_id {} lane_id {}: final cloud lane insertion fence denied: invalid model lane input: ProjectionPlan {} is not durable",
            lane.run_id, lane.lane_id, lane.projection_plan_ref.as_deref().expect("named plan"));
        match refused {
            handshake_core::swarm_orchestration::model_lane::ModelLaneError::InvalidInput(reason) => assert_eq!(reason, expected),
            other => panic!("expected the cloud launch denial, got {other}"),
        }
    }

    /// The stored denials of a run, read as the store owner.
    async fn cloud_denials(&self, run_id: &str) -> Vec<serde_json::Map<String, serde_json::Value>> {
        use handshake_core::storage::surreal::RowFilter;
        let inspector = self.storage.test_inspector();
        let table = inspector.table_selector("model_lane_cloud_authority").await.expect("cloud catalog");
        let fields = ["kind", "aggregate_id", "event_id", "event_seq", "record_json", "event_payload_json"]
            .map(|field| table.field(field).expect("cloud field"));
        inspector.project(&table, &fields, RowFilter::FieldEquals {
            field: table.field("run_id").expect("run_id"), value: run_id.to_owned().into(),
        }).await.expect("read the cloud rows").into_iter()
            .map(|row| row.values.into_iter().collect::<serde_json::Map<_, _>>())
            .filter(|row| row["kind"] == "consent_denial").collect()
    }
}

impl Harness {
    /// A checkpoint at the present end of the run.
    async fn checkpoint_now(&self, posture: &SurrealAdmissibleCrdtPosture,
        message: &handshake_core::swarm_orchestration::model_lane::ModelLaneMessageRecord, checkpoint_id: &str)
        -> ModelLaneResult<handshake_core::swarm_orchestration::model_lane::ModelLaneRecoveryCheckpointRecord> {
        let mut input = checkpoint(posture, message, checkpoint_id);
        input.last_event_ledger_seq = self.head(&posture.run_id).await;
        self.create_record(self.store.record_recovery_checkpoint(input)).await
    }

    /// The lanes of the refused cloud launches that recovery returns, in their order.
    async fn recovered_denials(&self, run_id: &str) -> ModelLaneResult<Vec<String>> {
        let recovered = self.recover(self.store.recover_run_after_restart(run_id)).await?;
        let denials = recovered.cloud_consent_denials;
        assert!(denials.iter().all(|denial| denial.run_id == run_id && denial.reason_code == "CX-MM-007"));
        assert!(denials.windows(2).all(|pair| pair[0].event_ledger_seq < pair[1].event_ledger_seq));
        Ok(denials.into_iter().map(|denial| denial.lane_id).collect())
    }
}

/// Red when the checkpoint demands a workspace fence or a stored lane for a refused launch, when it leaves out the
/// refusal that came last or the one with another stream, or when a refusal of another run disturbs it.
#[tokio::test]
async fn recovery_returns_the_cloud_launches_refused_before_the_checkpoint() {
    let harness = Harness::create("refused-before-checkpoint").await;
    let posture = harness.posture("refused-before-checkpoint").await;
    let run = posture.run_id.clone();
    let first = harness.unbacked_cloud_lane(&posture, &run, "lane-refused-first").await;
    harness.refuse_cloud_lane(&first).await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("an event of the run after the refusal");
    let foreign = harness.unbacked_cloud_lane(&posture, "run-elsewhere", "lane-refused-elsewhere").await;
    harness.refuse_cloud_lane(&foreign).await;
    let mut last = harness.unbacked_cloud_lane(&posture, &run, "lane-refused-last").await;
    last.event_ledger_stream_id = "model-lane://another-stream".into();
    harness.refuse_cloud_lane(&last).await;
    let refused = harness.cloud_denials(&run).await;
    assert_eq!(refused.len(), 2);
    let head = harness.head(&run).await;
    assert!(refused.iter().any(|row| row["event_seq"].as_i64().is_some_and(|sequence| sequence > head)),
        "the last refusal follows the last event of the run stream");

    let stored = harness.checkpoint_now(&posture, &message, "checkpoint-refused").await.expect("checkpoint after two refusals");
    let mut repeated = checkpoint(&posture, &message, "checkpoint-refused");
    repeated.last_event_ledger_seq = stored.last_event_ledger_seq;
    assert_eq!(harness.create_record(harness.store.record_recovery_checkpoint(repeated)).await.expect("the same checkpoint"), stored);
    let later = harness.unbacked_cloud_lane(&posture, &run, "lane-refused-later").await;
    harness.refuse_cloud_lane(&later).await;
    assert_eq!(harness.recovered_denials(&run).await.expect("recover the run"), ["lane-refused-first", "lane-refused-last"]);

    // The next try of a refused lane succeeds. The refusal stays true, and now the lane and its fence stand for it.
    let (planned, source) = harness.posture_run(&posture).await;
    harness.launch(&planned, &source, "lane-refused-first", &ModelId::new_v7()).await;
    harness.checkpoint_now(&posture, &message, "checkpoint-refused-then-stored").await.expect("checkpoint with the stored lane");
    assert_eq!(harness.recovered_denials(&run).await.expect("recover the run again"),
        ["lane-refused-first", "lane-refused-last", "lane-refused-later"]);
    harness.cleanup().await;
}

/// Another login may use the same run and lane names. Red when its stored lane counts for the refused launch of this login.
#[tokio::test]
async fn the_lane_of_another_login_with_the_same_names_does_not_block_a_run_with_a_refused_launch() {
    let harness = Harness::create("same-names").await;
    let posture = harness.posture("same-names").await;
    let run = posture.run_id.clone();
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let refused = harness.unbacked_cloud_lane(&posture, &run, "lane-refused").await;
    harness.refuse_cloud_lane(&refused).await;

    let (planned, mut lane) = harness.posture_run(&posture).await;
    let other = AuthenticatedModelLaneFixture::create(&harness.storage, "same-names-other", &[])
        .await.expect("second signed-in account");
    assert_ne!(other.identity.session_id, harness.fixture.as_ref().expect("live owner fixture").identity.session_id);
    lane.lane_id = refused.lane_id.clone();
    lane.lane_span_id = format!("span-{}", lane.lane_id);
    start_worker(&mut lane, &ModelId::new_v7(), 1);
    let store = other.store();
    let stored = other.workspace_create().await.expect("Workspace Create of the second account")
        .run_with_configured_registry(other.capabilities.clone(), async {
            store.record_run(planned).await?;
            store.record_lane(lane).await
        }).await.expect("the second account stores the run and the lane under the same names");
    assert_eq!((stored.run_id.as_str(), stored.lane_id.as_str()), (run.as_str(), "lane-refused"));

    harness.checkpoint_now(&posture, &message, "checkpoint-same-names").await.expect("checkpoint of the first account");
    assert_eq!(harness.recovered_denials(&run).await.expect("recover the run"), ["lane-refused"]);
    drop(store); drop(other);
    harness.cleanup().await;
}

/// A refused launch and then a stored lane under the same name. The database refuses to move the stored lane to another
/// workspace or run, also for its owner, so no checkpoint can meet such a row here. Red when the event
/// `wp012_run_attachment_update` lets the change through, or when the stored lane loses its proof afterwards.
#[tokio::test]
async fn a_stored_lane_cannot_be_moved_to_another_workspace_or_run() {
    use handshake_core::storage::surreal::{RowFilter, TestFieldMutation, TestMutationValue};
    let harness = Harness::create("moved-lane").await;
    let posture = harness.posture("moved-lane").await;
    let run = posture.run_id.clone();
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let refused = harness.unbacked_cloud_lane(&posture, &run, "lane-refused").await;
    harness.refuse_cloud_lane(&refused).await;
    let (planned, source) = harness.posture_run(&posture).await;
    harness.launch(&planned, &source, "lane-refused", &ModelId::new_v7()).await;
    harness.checkpoint_now(&posture, &message, "checkpoint-moved").await.expect("checkpoint with the stored lane");

    let inspector = harness.storage.test_inspector();
    let table = inspector.table_selector("model_lane_authority").await.expect("lane catalog");
    let moved = [("workspace_id", "workspace-other"), ("run_id", "run-other")];
    let fields = moved.map(|(field, _)| table.field(field).expect("lane field"));
    let stored = async || inspector.project(&table, &fields, RowFilter::FieldEquals {
        field: table.field("aggregate_id").expect("aggregate_id"), value: "lane-refused".to_owned().into(),
    }).await.expect("read the lane");
    let lane = stored().await;
    assert_eq!(lane.len(), 1);
    let id = lane[0].record_id.key_string().expect("text key").to_owned();
    for (field, value) in moved {
        let refusal = harness.storage.test_mutator().update_row(&table, id.as_str(),
            &[TestFieldMutation::new(table.field(field).expect("lane field"), TestMutationValue::string(value))])
            .await.expect_err("a stored lane does not move").to_string();
        assert!(refusal.contains("HSK-403-LANE-TRANSITION"), "{field}: {refusal}");
        assert_eq!(stored().await[0].values, lane[0].values, "{field}: the refused change changes nothing");
    }
    harness.checkpoint_now(&posture, &message, "checkpoint-not-moved").await.expect("checkpoint after the refused changes");
    assert_eq!(harness.recovered_denials(&run).await.expect("recover the run"), ["lane-refused"]);
    harness.cleanup().await;
}

/// Each case refuses the next checkpoint, and each altered row also the recovery from the stored one, and neither writes
/// anything. Red when the denial is believed without its receipt, when an altered one is hidden instead of refused, or
/// when a checkpoint without the run fence is stored without the refusal.
#[tokio::test]
async fn an_altered_cloud_denial_or_a_lost_run_fence_refuses_checkpoint_and_recovery() {
    use handshake_core::storage::surreal::{RowFilter, TestFieldMutation, TestMutationValue};
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    let harness = Harness::create("altered-denial").await;
    let posture = harness.posture("altered-denial").await;
    let run = posture.run_id.clone();
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let refused = harness.unbacked_cloud_lane(&posture, &run, "lane-refused").await;
    harness.refuse_cloud_lane(&refused).await;
    harness.checkpoint_now(&posture, &message, "checkpoint-altered").await.expect("checkpoint after the refusal");
    assert_eq!(harness.recovered_denials(&run).await.expect("recover the run"), ["lane-refused"]);

    for tamper in ["drop_run_proof", "wrong_token", "stale_revision"] {
        let id = format!("checkpoint-altered-{tamper}");
        let before = harness.recovery_state(&run).await;
        harness.store.test_install_checkpoint_fence_tamper(&id, Some(tamper)).await.expect("install the fence defect");
        let answer = harness.checkpoint_now(&posture, &message, &id).await;
        harness.store.test_install_checkpoint_fence_tamper(&id, None).await.expect("clear the fence defect");
        assert!(answer.is_err(), "{tamper}");
        assert_eq!(harness.recovery_state(&run).await, before, "{tamper}: nothing is stored");
    }

    let inspector = harness.storage.test_inspector();
    let table = inspector.table_selector("model_lane_cloud_authority").await.expect("cloud catalog");
    let altered = [
        ("aggregate_id", "lane-other"), ("run_id", "run-other"), ("idempotency_key", "another-key"),
        ("event_id", "another-event"), ("event_payload_json", "{}"), ("authority_action", "read"),
        ("authority_purpose", "cloud_consent_receipt"),
    ];
    let fields = altered.map(|(field, _)| table.field(field).expect("cloud field"));
    let denial = inspector.project(&table, &fields, RowFilter::FieldEquals {
        field: table.field("aggregate_id").expect("aggregate_id"), value: "lane-refused".to_owned().into(),
    }).await.expect("read the denial");
    assert_eq!(denial.len(), 1);
    let id = denial[0].record_id.key_string().expect("text key").to_owned();
    let set = async |field: &str, value: &str| harness.storage.test_mutator().update_row(&table, id.as_str(),
        &[TestFieldMutation::new(table.field(field).expect("cloud field"), TestMutationValue::string(value))])
        .await.expect("write the denial as root");
    for (field, value) in altered {
        let before = harness.recovery_state(&run).await;
        set(field, value).await;
        let written = harness.checkpoint_now(&posture, &message, &format!("checkpoint-altered-{field}")).await.map(|_| ());
        let recovered = harness.recovered_denials(&run).await.map(|_| ());
        set(field, denial[0].values[field].as_str().expect("text field")).await;
        for (operation, answer) in [("checkpoint", written), ("recovery", recovered)] {
            assert!(matches!(answer, Err(ModelLaneError::RecoveryProvenanceUnverifiable)), "{field}, {operation}: {answer:?}");
        }
        assert_eq!(harness.recovery_state(&run).await, before, "{field}: nothing is stored");
    }
    harness.checkpoint_now(&posture, &message, "checkpoint-restored").await.expect("checkpoint with the restored denial");
    assert_eq!(harness.recovered_denials(&run).await.expect("recover with the restored denial"), ["lane-refused"]);
    harness.cleanup().await;
}

/// Red when a later refusal of the same run and lane ends in the storage error of the first stored denial. Red as well
/// when the text that `put_immutable` throws changes, because `STORED_CLOUD_DENIAL_CONFLICT` must name it.
#[tokio::test]
async fn a_later_refusal_of_the_same_cloud_lane_gives_its_own_reason_and_keeps_the_first_denial() {
    use handshake_core::storage::surreal::{RowFilter, TestFieldMutation, TestMutationValue};
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    let harness = Harness::create("cloud-second-refusal").await;
    let posture = harness.posture("cloud-second-refusal").await;
    let first = harness.unbacked_cloud_lane(&posture, &posture.run_id, "lane-refused-twice").await;
    harness.refuse_cloud_lane(&first).await;
    let stored = harness.cloud_denials(&posture.run_id).await;
    assert_eq!(stored.len(), 1);

    // The identical attempt, another reason, and the same reason for another model session.
    let mut other_reason = first.clone();
    other_reason.projection_plan_ref = Some("cloud-projection-plan://another-plan".into());
    let mut other_session = first.clone();
    other_session.model_session_id = format!("{}-again", first.model_session_id);
    if let Some(locus) = other_session.locus_binding.as_mut() {
        locus.model_session_id = other_session.model_session_id.clone();
    }
    for attempt in [&first, &other_reason, &other_session] {
        harness.refuse_cloud_lane(attempt).await;
        assert_eq!(harness.cloud_denials(&posture.run_id).await, stored);
    }

    // Any other storage error stays that error: here the stored row no longer agrees with its own receipt.
    let inspector = harness.storage.test_inspector();
    let table = inspector.table_selector("model_lane_cloud_authority").await.expect("cloud catalog");
    let ids = inspector.project(&table, &[table.field("event_payload_json").expect("payload field")], RowFilter::All)
        .await.expect("read the cloud rows").into_iter()
        .filter(|row| row.values["event_payload_json"] == stored[0]["event_payload_json"])
        .map(|row| row.record_id.key_string().expect("text key").to_owned()).collect::<Vec<_>>();
    assert_eq!(ids.len(), 1);
    harness.storage.test_mutator().update_row(&table, ids[0].as_str(), &[TestFieldMutation::new(
        table.field("event_payload_json").expect("payload field"), TestMutationValue::string("{}"))])
        .await.expect("change the stored denial as root");
    match harness.create_record(harness.store.record_lane(other_reason)).await {
        Err(ModelLaneError::Surreal(_)) => {}
        other => panic!("another storage error must stay one, got {other:?}"),
    }
    harness.cleanup().await;
}

/// Red without the match on `CLOUD_LANE_NAME_INDEX` in `deny_cloud_launch`: the second run then gets the error of the
/// unique index and not its denial. The missing row of the second run is a known limit.
#[tokio::test]
async fn a_refused_cloud_lane_name_is_refused_for_another_run_with_its_own_answer() {
    let harness = Harness::create("cloud-name-refused-twice").await;
    let posture = harness.posture("cloud-name-refused-twice").await;
    let first = harness.unbacked_cloud_lane(&posture, &posture.run_id, "lane-refused-in-two-runs").await;
    harness.refuse_cloud_lane(&first).await;
    let stored = harness.cloud_denials(&posture.run_id).await;
    assert_eq!(stored.len(), 1);

    let second = harness.unbacked_cloud_lane(&posture, "run-elsewhere", "lane-refused-in-two-runs").await;
    for _ in 0..2 {
        harness.refuse_cloud_lane(&second).await;
        assert_eq!(harness.cloud_denials(&posture.run_id).await, stored, "the first denial is unchanged");
        assert!(harness.cloud_denials("run-elsewhere").await.is_empty(), "the second run has no denial row");
    }
    let (_, lane) = harness.posture_run(&posture).await;
    assert_ne!(lane.lane_id, first.lane_id, "the run has only the lane of the posture");
    harness.cleanup().await;
}

#[tokio::test]
async fn prepared_cloud_launch_denies_missing_consent_after_genuine_durable_projection() {
    use handshake_core::swarm_orchestration::model_lane::{
        LaunchAuthority, ModelLaneError, ModelLaneKind, ModelLaneProviderKind, RuntimeBinding,
        CloudExportDelegation, ModelLaneCloudConsentScope, ModelLaneCloudExportPosture,
        ModelLaneCloudProjectionPlanStatus, ModelLaneCloudRetentionPolicy, NewModelLaneCloudProjectionPlan,
    };

    let harness = Harness::create("cloud-missing-consent").await;
    let posture = harness.posture("cloud-missing-consent").await;
    let (_, payload) = ordinary_payload_case(&posture, "cloud-missing-consent");
    let payload_ref = payload.artifact_ref.clone();
    let payload_hash = payload.artifact_sha256.clone();
    harness.create_record(harness.store.record_context_bundle_artifact_binding(payload))
        .await.expect("persist genuine projection payload bytes and hash through canonical producer");
    let before = harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("read genuine authenticated source run and lane");
    let before_receipts = harness.read(harness.store.test_scoped_authority_receipts(
        &posture.run_id, 256,
    )).await.expect("read genuine source ModelLane receipts");
    assert!(!before_receipts.is_empty());

    let run_id = format!("cloud-denied-run-{}", uuid::Uuid::now_v7());
    let lane_id = format!("cloud-denied-lane-{}", uuid::Uuid::now_v7());
    let stream_id = format!("model-lane://{run_id}/events");
    let projection_ref = format!("cloud-projection-plan://{run_id}/{lane_id}");
    let consent_ref = format!("cloud-consent-receipt://{run_id}/{lane_id}");
    let mut run = before.run.inner.clone();
    run.run_id = run_id.clone();
    run.lane_ids = vec![lane_id.clone()];
    run.event_ledger_stream_id = stream_id.clone();
    run.projection_plan_ref = Some(projection_ref.clone());
    run.consent_receipt_ref = Some(consent_ref.clone());
    run.idempotency_key = format!("prepared-cloud-denial-{run_id}");
    run.replay_order_key = format!("0001-{run_id}");
    run.selected_model_id = Some("model://dexterity/byok_cloud/gpt-4o-mini".into());
    run.candidate_model_ids = vec!["model://dexterity/byok_cloud/gpt-4o-mini".into()];
    let mut lane = before.lanes.iter().find(|lane| lane.lane_id == posture.lane_id)
        .expect("genuine source lane").inner.clone();
    lane.run_id = run_id.clone();
    lane.lane_id = lane_id.clone();
    lane.lane_span_id = format!("span-{lane_id}");
    lane.event_ledger_stream_id = stream_id;
    lane.kind = ModelLaneKind::CloudModel;
    lane.runtime_binding = RuntimeBinding::Cloud;
    lane.launch_authority = LaunchAuthority::CloudLane;
    lane.provider_kind = ModelLaneProviderKind::OpenAi;
    lane.model_id = run.selected_model_id.clone();
    lane.adapter_id = "openai_byok".into();
    lane.backend = "cloud_lane_openai".into();
    lane.projection_plan_ref = run.projection_plan_ref.clone();
    lane.consent_receipt_ref = run.consent_receipt_ref.clone();
    assert!(run.engine_profile.is_none() && lane.engine_profile.is_none());

    let scope_basis = json!({
        "run_id": &run_id,
        "lane_id": &lane_id,
        "model_session_id": &lane.model_session_id,
        "provider_kind": "openai",
        "requested_model_id": lane.model_id.as_ref().expect("cloud model fixture identity"),
        "projection_plan_id": &projection_ref,
    });
    let scope_hash = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(
        serde_json::to_vec(&scope_basis).expect("serialize actual projection scope basis"),
    ));
    let plan = harness.create_record(harness.store.record_cloud_projection_plan(
        NewModelLaneCloudProjectionPlan {
            projection_plan_id: projection_ref.clone(), run_id: run_id.clone(),
            trace_id: run.trace_id.clone(), lane_id: Some(lane_id.clone()),
            model_session_id: Some(lane.model_session_id.clone()), provider_kind: Some("openai".into()),
            requested_model_id: lane.model_id.clone(), scope_hash,
            source_artifact_refs: vec![payload_ref.clone()], payload_artifact_ref: payload_ref,
            payload_sha256: payload_hash,
            redaction_policy_ref: "redaction-policy://operator-chat/cloud-byok".into(),
            redaction_summary: "component payload contains only its explicitly authored ordinary text".into(),
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            provider_profile_ref: "provider-profile://operator-chat/openai".into(),
            fan_out_targets: vec!["provider://openai/byok".into()],
            export_delegation: CloudExportDelegation {
                audience_refs: vec!["provider://openai/byok".into()],
                source_scope: handshake_core::swarm_orchestration::resource_scope::AccountBoundAuthority::from_access(harness.store.access()),
                authorization_receipt_ref: None,
            },
            consent_scope: ModelLaneCloudConsentScope::SingleLane, target_bindings: vec![],
            status: ModelLaneCloudProjectionPlanStatus::Active,
            event_ledger_stream_id: run.event_ledger_stream_id.clone(),
            work_packet_id: run.work_packet_id.clone().expect("actual producer work packet"),
            micro_task_id: run.micro_task_id.clone().expect("actual producer microtask"),
            task_board_id: run.task_board_id.clone().expect("actual producer taskboard"),
            owner_session: run.owner_session.clone(), idempotency_key: format!("projection-{run_id}"),
            created_at_utc: Utc::now().to_rfc3339(),
            user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch".into(),
            diagnostic_payload: json!({"case": "genuine-projection-without-consent"}),
        },
    )).await.expect("issue durable projection under genuine scoped Workspace Create");
    assert!(!plan.event_ledger_event_id.is_empty());
    assert!(plan.event_ledger_seq > 0);
    assert_eq!(plan.projection_plan_hash.len(), 64);
    let authority_before = harness.read(harness.store.replay_cloud_consent_authority(&run_id))
        .await.expect("independently reread native projection and absent consent");
    assert_eq!(authority_before.projection_plans, vec![plan]);
    assert!(authority_before.consent_receipts.is_empty());
    let denied = harness.create_record(harness.store.record_prepared_launch((run, lane)))
        .await.expect_err("genuine projection without durable consent must deny prepared launch");
    let expected = format!(
        "CX-MM-007 cloud lane launch denied for run_id {run_id} lane_id {lane_id}: final cloud launch insertion fence denied: invalid model lane input: ConsentReceipt {consent_ref} is not durable"
    );
    match denied {
        ModelLaneError::InvalidInput(reason) => assert_eq!(reason, expected),
        other => panic!("expected exact CX-MM-007 missing durable consent denial, got {other}"),
    }
    assert!(matches!(
        harness.read(harness.store.replay_run(&run_id)).await,
        Err(ModelLaneError::NotFound(reason)) if reason == format!("run_id {run_id}")
    ), "denied prepared cloud run must not be published");
    assert!(harness.read(harness.store.test_scoped_authority_receipts(&run_id, 256))
        .await.expect("inspect denied run ModelLane authority receipts").is_empty(),
        "denial must not publish ModelLane run/lane authority or linked receipts");
    assert_eq!(harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("read original run after cloud denial"), before);
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(
        &posture.run_id, 256,
    )).await.expect("read original ModelLane receipts after cloud denial"), before_receipts);
    assert_eq!(harness.read(harness.store.replay_cloud_consent_authority(&run_id))
        .await.expect("reread native projection and absent consent after denial"), authority_before);
    harness.cleanup().await;
}

/// MT-172 batch-14 (host-lead record MT-172.json#host_lead_decision_20261216_recovery_event_ledger_branch):
/// the kernel_event_ledger recovery_event receipt is admitted only for Workspace/Update
/// model_lane.recovery.execute with the held run fence and the exact receipt identity
/// (Master Spec 11.1.6.1 [WP012-P2-AUTH-R2-002]). Every counterfactual write is denied and
/// leaves no ledger row and no authority row.
#[tokio::test]
async fn recovery_event_receipt_counterfactuals_are_denied_without_rows() {
    use handshake_core::swarm_orchestration::model_lane::RecoveryReceiptCounterfactual as Case;
    let harness = Harness::create("receipt-negatives").await;
    let posture = harness.posture("receipt-negatives").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source message");
    let stream = message.event_ledger_stream_id.clone();
    // Positive control first (same harness): the exact receipt under Workspace/Update
    // model_lane.recovery.execute with the held run fence is admitted, exactly one row.
    let control_before = recovery_receipt_rows(&harness.storage).await;
    let (admitted, control_event) = harness.recover(harness.store.test_recovery_receipt_counterfactual(
        &posture.run_id, &stream, Case::Held)).await.expect("held recovery_execute receipt control");
    let control_after = recovery_receipt_rows(&harness.storage).await;
    assert_eq!(admitted, 1, "the authorized recovery_event receipt branch admits the exact held receipt");
    assert_eq!(control_after, control_before + 1,
        "positive control persisted exactly one recovery_event receipt");
    // Read admission (amendment read_admission): the writer reads its receipt back only under its own
    // held recovery execution; another run binding, no held fence, or another account/session sees 0.
    assert_eq!(harness.recover(harness.store.test_recovery_receipt_visible(
        &control_event, &posture.run_id, &posture.run_id, true)).await.expect("held read-back"), 1,
        "the recovery execution reads back its own receipt");
    assert_eq!(harness.recover(harness.store.test_recovery_receipt_visible(
        &control_event, &posture.run_id, "run-receipt-foreign", true)).await.unwrap_or(0), 0,
        "another run binding sees no receipt");
    assert_eq!(harness.recover(harness.store.test_recovery_receipt_visible(
        &control_event, &posture.run_id, &posture.run_id, false)).await.unwrap_or(0), 0,
        "no held run fence sees no receipt");
    {
        let other = AuthenticatedModelLaneFixture::create(&harness.storage, "receipt-foreign-account",
            &["model_lane.navigation.read", "model_lane.recovery.execute"]).await
            .expect("second authenticated account and session");
        let other_workspace = other.identity.workspace_id.clone();
        let other_recover = other.operation(ResourceKind::Workspace, &other_workspace, ResourceAction::Update,
            "model_lane.recovery.execute").await.expect("other account recovery operation");
        let other_store = other.store();
        assert_eq!(other_recover.run_with_configured_registry(other.capabilities.clone(),
            other_store.test_recovery_receipt_visible(&control_event, &posture.run_id, &posture.run_id, false))
            .await.unwrap_or(0), 0, "another account and session see no receipt");
    }
    let receipts = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("authority baseline");
    let state = harness.recovery_state(&posture.run_id).await;
    let ledger_before = recovery_receipt_rows(&harness.storage).await;
    let denied = |result: ModelLaneResult<(usize, String)>, case: &str| match result.map(|(admitted, _)| admitted) {
        Ok(admitted) => assert_eq!(admitted, 0, "{case}: the deployed permission admitted a receipt"),
        Err(_) => {}
    };
    // (a) the ordinary Create operation with the GuardedMessage purpose.
    denied(harness.create_record(harness.store.test_recovery_receipt_counterfactual(
        &posture.run_id, &stream, Case::OrdinaryPurpose)).await, "ordinary purpose");
    // (b) recovery_execute without the supervised, held run fence.
    denied(harness.recover(harness.store.test_recovery_receipt_counterfactual(
        &posture.run_id, &stream, Case::NoRunFence)).await, "no run fence");
    // (c) a foreign five-field scope (each single field foreign).
    for (index, foreign_scope) in one_field_recovery_scopes(&harness.scope).into_iter().enumerate() {
        let foreign_exact = ExactResourceScopeAttribution::try_from_resource_scope(&foreign_scope).expect("complete counterfactual tuple");
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        lifecycle.register_active(foreign_exact).expect("isolated component lifecycle only");
        let foreign = ModelLaneStore::new_scoped_with_lifecycle(harness.storage.clone(), foreign_scope, lifecycle);
        denied(harness.recover(foreign.test_recovery_receipt_counterfactual(
            &posture.run_id, &stream, Case::Held)).await, &format!("foreign scope {index}"));
    }
    // (d) the wrong receipt identity under the held recovery_execute fence.
    denied(harness.recover(harness.store.test_recovery_receipt_counterfactual(
        &posture.run_id, &stream, Case::AuthorityEventType)).await, "authority event type");
    denied(harness.recover(harness.store.test_recovery_receipt_counterfactual(
        &posture.run_id, &stream, Case::WrongSchema)).await, "wrong schema");
    assert_eq!(recovery_receipt_rows(&harness.storage).await, ledger_before, "no recovery_event receipt row was admitted");
    assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
        .await.expect("authority after counterfactuals"), receipts, "no authority row was admitted");
    assert_eq!(harness.recovery_state(&posture.run_id).await, state, "no recovery row was admitted");
    harness.cleanup().await;
}

async fn recovery_receipt_rows(storage: &SurrealStorage) -> u64 {
    let inspector = storage.test_inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger catalog");
    inspector.row_count(&ledger, handshake_core::storage::surreal::RowFilter::FieldEquals {
        field: ledger.field("aggregate_type").expect("aggregate_type"),
        value: "recovery_event".to_owned().into(),
    }).await.expect("count recovery_event receipts")
}

/// MT-172 batch-14 (MT-172.json#host_lead_decision_20261216_statement_context_fence, amendment
/// checkpoint_fence_relocation): the recovery checkpoint write itself requires the held run fence and,
/// for a lane-named checkpoint, the held lane fence. With the fence proof dropped, a wrong token or a
/// stale revision, the write is denied and leaves no checkpoint row and no ledger receipt.
#[tokio::test]
async fn recovery_checkpoint_write_requires_the_held_run_and_lane_fences() {
    let harness = Harness::create("checkpoint-fence").await;
    let posture = harness.posture("checkpoint-fence").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source message");
    // Positive control first: the untampered lane-named checkpoint persists with its receipt.
    let receipts_before_control = ledger_rows_of(&harness.storage, "recovery_checkpoint").await;
    let mut control = checkpoint(&posture, &message, "checkpoint-fence-control");
    assert!(control.lane_id.is_some(), "the fixture checkpoint names a lane");
    control.last_event_ledger_seq = harness.head(&posture.run_id).await;
    let control = harness.create_record(harness.store.record_recovery_checkpoint(control))
        .await.expect("held run and lane fences admit the checkpoint");
    assert_eq!(ledger_rows_of(&harness.storage, "recovery_checkpoint").await, receipts_before_control + 1);
    // Receipt read at create (amendment checkpoint_receipt_read_admission): the checkpoint operation
    // reads its receipt back, and another account/session sees 0. Run-binding and no-fence read
    // negatives do not apply to checkpoint receipts: the pre-existing generic receipt read path admits
    // the owner's own checkpoint receipts without a run binding or fence (host-lead decision 2026-12-16,
    // Integration Validator follow-up).
    let receipt = control.event_ledger_event_id.clone();
    assert_eq!(harness.create_record(harness.store.test_checkpoint_receipt_visible(
        &receipt, &posture.run_id, &posture.run_id, true)).await.expect("held checkpoint read-back"), 1,
        "the checkpoint operation reads back its own receipt");
    {
        let other = AuthenticatedModelLaneFixture::create(&harness.storage, "checkpoint-foreign-account",
            &["model_lane.navigation.read", "model_lane.recovery.execute"]).await
            .expect("second authenticated account and session");
        let other_create = other.workspace_create().await.expect("other account workspace Create");
        let other_store = other.store();
        assert_eq!(other_create.run_with_configured_registry(other.capabilities.clone(),
            other_store.test_checkpoint_receipt_visible(&receipt, &posture.run_id, &posture.run_id, false))
            .await.expect("the read itself succeeds"), 0, "another account and session see no checkpoint receipt");
    }
    for tamper in ["drop_run_proof", "wrong_token", "stale_revision", "drop_lane_proofs"] {
        let mut attempt = checkpoint(&posture, &message, &format!("checkpoint-fence-{tamper}"));
        attempt.last_event_ledger_seq = harness.head(&posture.run_id).await;
        let authority_before = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
            .await.expect("authority baseline");
        let state = harness.recovery_state(&posture.run_id).await;
        let ledger_before = ledger_rows_of(&harness.storage, "recovery_checkpoint").await;
        harness.store.test_install_checkpoint_fence_tamper(&attempt.checkpoint_id, Some(tamper))
            .await.expect("install checkpoint fence defect");
        let result = harness.create_record(harness.store.record_recovery_checkpoint(attempt.clone())).await;
        harness.store.test_install_checkpoint_fence_tamper(&attempt.checkpoint_id, None)
            .await.expect("clear checkpoint fence defect");
        assert!(result.is_err(), "{tamper}: the checkpoint write must be denied");
        assert_eq!(ledger_rows_of(&harness.storage, "recovery_checkpoint").await, ledger_before,
            "{tamper}: no checkpoint ledger receipt");
        assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
            .await.expect("authority after denial"), authority_before, "{tamper}: no checkpoint row");
        assert_eq!(harness.recovery_state(&posture.run_id).await, state, "{tamper}: no checkpoint row");
    }
    harness.cleanup().await;
}

#[tokio::test]
async fn recovery_membership_reads_fail_closed_without_the_held_run_fence_or_for_foreign_rows() {
    // MT-172.json#host_lead_decision_20261216_statement_context_fence, amendment
    // membership_fence_relocation: the recovery membership reads lost their statement-context run
    // fence; the held run fence now gates their rows in permission context. A read the permission
    // filters, or one pointed at another account's or run's rows, must be denied, never read as
    // an empty membership, and recovery must write nothing.
    let harness = Harness::create("membership-fence").await;
    let posture = harness.posture("membership-fence").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical source message");
    let mut stored = checkpoint(&posture, &message, "checkpoint-membership-fence");
    stored.last_event_ledger_seq = harness.head(&posture.run_id).await;
    harness.create_record(harness.store.record_recovery_checkpoint(stored))
        .await.expect("canonical checkpoint");
    for tamper in ["drop_run_proof", "foreign_account", "other_run"] {
        let authority_before = harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
            .await.expect("authority baseline");
        let state = harness.recovery_state(&posture.run_id).await;
        let events_before = ledger_rows_of(&harness.storage, "recovery_event").await;
        harness.store.test_install_membership_read_tamper(&posture.run_id, Some(tamper))
            .await.expect("install membership read defect");
        let result = harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await;
        harness.store.test_install_membership_read_tamper(&posture.run_id, None)
            .await.expect("clear membership read defect");
        let error = result.expect_err(&format!("{tamper}: recovery must be denied"));
        // Exactly the membership-query denials (head guard, run-receipt fail-closed check, or the
        // membership completeness checks), not any later recovery failure.
        let text = error.to_string();
        assert!(["model-lane recovery membership authority denied", "model-lane recovery membership denied",
            "model-lane recovery required message membership denied"].iter().any(|denial| text.contains(denial)),
            "{tamper}: membership-query denial expected: {error}");
        assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, events_before,
            "{tamper}: no recovery event receipt");
        assert_eq!(harness.read(harness.store.test_scoped_authority_receipts(&posture.run_id, 256))
            .await.expect("authority after denial"), authority_before, "{tamper}: no recovery write");
        assert_eq!(harness.recovery_state(&posture.run_id).await, state, "{tamper}: no recovery write");
    }
    // Positive control: the same run recovers with the held run fence and its own rows.
    harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("held run fence admits recovery membership");
    harness.cleanup().await;
}

#[tokio::test]
async fn replay_records_require_original_create_scope_fences_and_paired_receipts() {
    use handshake_core::storage::surreal::SurrealStorageError;
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;

    /// The table permission of the EventLedger refuses the receipt, so the write stops before the record.
    fn assert_receipt_refused<T: std::fmt::Debug>(result: ModelLaneResult<T>, case: &str) {
        assert!(matches!(&result, Err(ModelLaneError::Surreal(SurrealStorageError::Database(error)))
            if error.to_string().contains("context final event allocation is not canonical")), "{case}: {result:?}");
    }

    let harness = Harness::create("replay-records").await;
    let posture = harness.posture("replay-records").await;
    let lease = lease(&posture, "lease-fence", "2099-01-01T00:00:00Z");
    let status = mt_status(&posture);
    let lease_before = stored_counts(&harness.storage, "lease").await;
    let status_before = stored_counts(&harness.storage, "mt_runtime_status").await;

    let mut scope = harness.scope.clone();
    scope.owner_account_id = OwnerAccountId::mint();
    let lifecycle = ResourceAccessLifecycleRegistry::new();
    lifecycle.register_active(ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("complete foreign scope")).expect("component lifecycle");
    let foreign = ModelLaneStore::new_scoped_with_lifecycle(harness.storage.clone(), scope, lifecycle);
    // Refused before a record is written: another account, or the recovery capability in place of `fs.write`.
    for (case, refused) in [
        ("lease of a foreign account",
            harness.create_record(foreign.record_lane_lease(lease.clone())).await.map(|_| ())),
        ("status of a foreign account",
            harness.create_record(foreign.record_mt_runtime_status(status.clone())).await.map(|_| ())),
        ("lease under recovery",
            harness.recover(harness.store.record_lane_lease(lease.clone())).await.map(|_| ())),
        ("status under recovery",
            harness.recover(harness.store.record_mt_runtime_status(status.clone())).await.map(|_| ())),
    ] {
        assert!(matches!(&refused, Err(ModelLaneError::Surreal(SurrealStorageError::TransactionAuthorityRequired))),
            "{case}: {refused:?}");
    }
    drop(foreign);
    assert_eq!(stored_counts(&harness.storage, "lease").await, lease_before);
    assert_eq!(stored_counts(&harness.storage, "mt_runtime_status").await, status_before);

    for tamper in ["drop_run_proof", "drop_lane_proofs", "wrong_replay_schema", "wrong_replay_purpose"] {
        harness.store.test_install_checkpoint_fence_tamper(&lease.lease_id, Some(tamper)).await.unwrap();
        let result = harness.create_record(harness.store.record_lane_lease(lease.clone())).await;
        harness.store.test_install_checkpoint_fence_tamper(&lease.lease_id, None).await.unwrap();
        assert_receipt_refused(result, &format!("lease with {tamper}"));
        assert_eq!(stored_counts(&harness.storage, "lease").await, lease_before);

        if tamper != "drop_lane_proofs" {
            harness.store.test_install_checkpoint_fence_tamper(&status.mt_status_id, Some(tamper)).await.unwrap();
            let result = harness.create_record(harness.store.record_mt_runtime_status(status.clone())).await;
            harness.store.test_install_checkpoint_fence_tamper(&status.mt_status_id, None).await.unwrap();
            assert_receipt_refused(result, &format!("status with {tamper}"));
            assert_eq!(stored_counts(&harness.storage, "mt_runtime_status").await, status_before);
        }
    }

    let stored = harness.create_record(harness.store.record_lane_lease(lease.clone())).await.expect("held lease");
    assert_eq!(harness.create_record(harness.store.record_lane_lease(lease)).await.expect("lease retry"), stored);
    let stored = harness.create_record(harness.store.record_mt_runtime_status(status.clone())).await.expect("held status");
    assert_eq!(harness.create_record(harness.store.record_mt_runtime_status(status)).await.expect("status retry"), stored);
    assert_eq!(stored_counts(&harness.storage, "lease").await, (lease_before.0 + 1, lease_before.1 + 1));
    assert_eq!(stored_counts(&harness.storage, "mt_runtime_status").await, (status_before.0 + 1, status_before.1 + 1));
    harness.cleanup().await;
}

/// Authority rows and ledger receipts of one record kind, counted by the inspector.
async fn stored_counts(storage: &SurrealStorage, kind: &str) -> (u64, u64) {
    let inspector = storage.test_inspector();
    let authority = inspector.table_selector("model_lane_authority").await.expect("authority catalog");
    let rows = inspector.row_count(&authority, handshake_core::storage::surreal::RowFilter::FieldEquals {
        field: authority.field("record_kind").expect("record_kind"),
        value: kind.to_owned().into(),
    }).await.expect("count authority rows");
    (rows, ledger_rows_of(storage, kind).await)
}

async fn ledger_rows_of(storage: &SurrealStorage, aggregate_type: &str) -> u64 {
    let inspector = storage.test_inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger catalog");
    inspector.row_count(&ledger, handshake_core::storage::surreal::RowFilter::FieldEquals {
        field: ledger.field("aggregate_type").expect("aggregate_type"),
        value: aggregate_type.to_owned().into(),
    }).await.expect("count ledger receipts")
}

const FINAL_AUTHORITY_DENIED: &str = "CX-MM-006 ModelLane CRDT authority resolution failed: recovered run or message authority is no longer available";
const WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// How long authority stays live when the step that must finish before its expiry took `measured`: three
/// times that, at least `floor` seconds. The cap keeps the expiry inside WAIT_LIMIT and the five-minute
/// fences; a step that needs more than the cap fails with its measured time.
fn expiry_margin(measured: std::time::Duration, floor: i64) -> chrono::Duration {
    let tripled = i64::try_from(measured.as_millis() * 3).unwrap_or(i64::MAX);
    chrono::Duration::milliseconds(tripled.clamp(floor * 1000, 100_000))
}

impl Harness {
    fn request(&self, capability: &str, kind: ResourceKind, external: &str, action: ResourceAction) -> AuthorizationRequest {
        AuthorizationRequest {
            session_token: self.session_token.clone(), channel_binding_hash: Some(self.channel_hash.clone()),
            capability_id: capability.into(), resource_kind: kind, external_resource_id: external.into(), action,
        }
    }

    fn document_read(&self) -> AuthorizationRequest {
        self.request("fs.read", ResourceKind::RichDocument, &self.document_id, ResourceAction::Read)
    }

    fn workspace_recovery(&self) -> AuthorizationRequest {
        self.request("model_lane.recovery.execute", ResourceKind::Workspace,
            self.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Update)
    }

    async fn authorized(&self, request: &AuthorizationRequest) -> bool {
        self.storage.authorize_protected_resource(request.clone()).await.is_ok()
    }

    /// Waits for the condition itself: the authority producer refuses `request`.
    async fn wait_until_refused(&self, request: &AuthorizationRequest, what: &str) {
        tokio::time::timeout(WAIT_LIMIT, async {
            while self.authorized(request).await {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }).await.unwrap_or_else(|_| panic!("{what} was not refused within the wait limit"));
    }

    /// One CRDT-bound message and a checkpoint that names no message or payload reference.
    async fn minimal_run(&self, label: &str, lease_expiry: Option<&str>) -> SurrealAdmissibleCrdtPosture {
        let posture = self.posture(label).await;
        let message = self.create_record(self.store.record_message(posture.message.clone()))
            .await.expect("canonical CRDT-bound message");
        assert!(message.crdt_authority_binding.is_some());
        if let Some(expiry) = lease_expiry {
            self.create_record(self.store.record_lane_lease(lease(&posture, &format!("lease-{label}"), expiry)))
                .await.expect("canonical lane lease");
        }
        let mut input = checkpoint(&posture, &message, &format!("checkpoint-{label}"));
        input.last_event_ledger_seq = self.head(&posture.run_id).await;
        input.last_message_id = None;
        input.open_payload_refs.clear();
        self.create_record(self.store.record_recovery_checkpoint(input)).await.expect("minimal checkpoint");
        posture
    }

    /// Positive control and timing: the run recovers at `now` with live authority and its stream stays
    /// unchanged. Returns the duration of the whole recovery.
    async fn measured_recovery(&self, run_id: &str, now: DateTime<Utc>, case: &str) -> std::time::Duration {
        let head = self.head(run_id).await;
        let started = std::time::Instant::now();
        let recovered = self.recover(self.store.test_recover_run_after_restart_at(run_id, now))
            .await.unwrap_or_else(|error| panic!("{case}: the run recovers with live authority: {error:?}"));
        let measured = started.elapsed();
        assert_eq!(recovered.replay.messages.len(), 1, "{case}");
        assert_eq!(self.head(run_id).await, head, "{case}: the positive control writes nothing");
        measured
    }

    /// The pause must be reached while `request` is still live; prints how close it was.
    async fn assert_live_at_pause(&self, request: &AuthorizationRequest, expires: DateTime<Utc>,
        measured: std::time::Duration, case: &str) {
        let live = self.authorized(request).await;
        let left = (expires - Utc::now()).num_milliseconds();
        let timing = format!("{case}: a full recovery took {} ms; at the pause {left} ms of authority were left", measured.as_millis());
        eprintln!("{timing}");
        assert!(live && left > 0, "fixture: authority must still be live at the pause; {timing}");
    }

    /// Starts one recovery and returns once its body stopped directly after replay validation. A recovery
    /// that ends first is reported at once with its own result. A failure here drops both ends of the
    /// pause, which leaves it inert.
    async fn recovery_paused_after_replay(&self, run_id: &str) -> (
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<ModelLaneResult<handshake_core::swarm_orchestration::model_lane::ModelLaneRecoveredRun>>,
    ) {
        let (reached, resume) = self.store.test_arm_recovery_body_pause(run_id).await.expect("arm the recovery pause");
        let operation = AuthenticatedModelLaneTestOperation::authorize(self.storage.clone(), self.workspace_recovery(),
            ExactResourceScopeAttribution::try_from_resource_scope(&self.scope).expect("canonical five-field scope"))
            .await.expect("live recovery authority");
        let (store, registry, run) = (self.store.clone(), self.capabilities.clone(), run_id.to_owned());
        let mut recovery = tokio::spawn(async move {
            operation.run_with_configured_registry(registry, store.recover_run_after_restart(&run)).await
        });
        tokio::time::timeout(WAIT_LIMIT, async {
            tokio::select! {
                biased;
                Ok(()) = reached => {}
                ended = &mut recovery => panic!("recovery ended before the pause: {:?}",
                    ended.map(|result| result.map(|_| "recovered"))),
            }
        }).await.expect("recovery did not reach the pause within the wait limit");
        (resume, recovery)
    }
}

/// Releases the paused recovery and returns its result.
async fn finish_recovery(
    resume: tokio::sync::oneshot::Sender<()>,
    recovery: tokio::task::JoinHandle<ModelLaneResult<handshake_core::swarm_orchestration::model_lane::ModelLaneRecoveredRun>>,
) -> ModelLaneResult<handshake_core::swarm_orchestration::model_lane::ModelLaneRecoveredRun> {
    resume.send(()).expect("the recovery is still waiting at the pause");
    tokio::time::timeout(WAIT_LIMIT, recovery).await.expect("resumed recovery finishes").expect("recovery task")
}

fn assert_final_authority_denied(
    result: ModelLaneResult<handshake_core::swarm_orchestration::model_lane::ModelLaneRecoveredRun>, case: &str,
) {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    match result {
        Err(ModelLaneError::AuthorityDenied(detail)) => assert_eq!(detail, FINAL_AUTHORITY_DENIED, "{case}"),
        Err(other) => panic!("{case}: expected the closing authority denial, got {other:?}"),
        Ok(_) => panic!("{case}: recovery returned a replay whose authority had expired"),
    }
}

/// MT-172 F1: a document Read grant that expires after replay validation. The run has no expired lease,
/// so nothing else in the body reads or writes afterwards, and the final fences do not evaluate document
/// access: only the closing run and message read can refuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_denies_a_document_grant_that_expires_after_replay_validation() {
    let harness = Harness::create("document-expiry").await;
    let posture = harness.minimal_run("document-expiry", None).await;
    let head = harness.head(&posture.run_id).await;
    let document_read = harness.document_read();
    let grant = harness.storage.authorize_protected_resource(document_read.clone())
        .await.expect("live document Read grant").grant_id;
    let measured = harness.measured_recovery(&posture.run_id, Utc::now(), "document grant expiry").await;
    // Stored before the recovery opens its snapshot, so only the clock changes while it is paused.
    let soon = Utc::now() + expiry_margin(measured, 45);
    harness.storage.test_set_grant_expiry(&grant, Some(soon))
        .await.expect("store a finite document grant expiry");

    let (resume, recovery) = harness.recovery_paused_after_replay(&posture.run_id).await;
    harness.assert_live_at_pause(&document_read, soon, measured, "document grant expiry").await;
    harness.wait_until_refused(&document_read, "the expired document grant").await;
    assert!(harness.authorized(&harness.workspace_recovery()).await, "the recovery grant itself stays live");
    assert_final_authority_denied(finish_recovery(resume, recovery).await, "document grant expiry");

    assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 0, "a denied recovery writes no recovery event");
    assert_eq!(harness.head(&posture.run_id).await, head, "a denied recovery leaves the run stream unchanged");
    harness.storage.test_set_grant_expiry(&grant, None).await.expect("restore the document grant");
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("the same run recovers once the document grant is live again");
    assert_eq!(recovered.replay.messages.len(), 1);
    assert_eq!(harness.head(&posture.run_id).await, head);
    harness.cleanup().await;
}

/// MT-172 N2: the recovery grant, then the session, expires at the same point on a run with one expired
/// lane lease, so an orphan write would be due if the body still had authority. The positive control comes
/// first, at a time before the lease expiry: same run, checkpoint, grant and session, no orphan due.
/// Limit: the denied recovery cannot release its fences, so no control on the same run follows it here;
/// that would mean waiting out the five-minute fence deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_denies_grant_or_session_expiry_after_replay_validation_without_an_orphan_write() {
    for (label, expire_session) in [("grant-expiry", false), ("session-expiry", true)] {
        let harness = Harness::create(label).await;
        let posture = harness.minimal_run(label, Some("2020-01-01T00:00:00Z")).await;
        let request = harness.workspace_recovery();
        let decision = harness.storage.authorize_protected_resource(request.clone())
            .await.expect("live recovery grant");
        let session_expiry = harness.storage.test_session_expiry(&decision.session_id).await.expect("stored session expiry");
        let before_lease_expiry = DateTime::parse_from_rfc3339("2019-12-31T23:00:00Z").expect("timestamp").with_timezone(&Utc);
        let measured = harness.measured_recovery(&posture.run_id, before_lease_expiry, label).await;
        let soon = Utc::now() + expiry_margin(measured, 45);
        if expire_session {
            harness.storage.test_set_session_liveness(&decision.session_id, &soon.to_rfc3339(), false)
                .await.expect("store a near session expiry");
        } else {
            harness.storage.test_set_grant_expiry(&decision.grant_id, Some(soon))
                .await.expect("store a finite recovery grant expiry");
        }

        let (resume, recovery) = harness.recovery_paused_after_replay(&posture.run_id).await;
        harness.assert_live_at_pause(&request, soon, measured, label).await;
        harness.wait_until_refused(&request, label).await;
        assert_final_authority_denied(finish_recovery(resume, recovery).await, label);
        assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 0, "{label}: no orphan row");

        if expire_session {
            harness.storage.test_set_session_liveness(&decision.session_id, &session_expiry, false)
                .await.expect("restore the session");
        } else {
            harness.storage.test_set_grant_expiry(&decision.grant_id, None).await.expect("restore the recovery grant");
        }
        harness.cleanup().await;
    }
}

/// MT-187 AC4: another connection revokes the recovery grant, or ends the login, during the pause. The recovery's own
/// snapshot does not show it, so the authority is read again before the commit and nothing is written. Until this
/// change the orphan write of the older snapshot was committed (MT-172 N3).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_writes_nothing_when_its_grant_or_login_is_revoked_after_replay_validation() {
    use handshake_core::storage::surreal::SurrealStorageError;
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    for (label, revoke_login) in [("grant-revoked-mid-body", false), ("login-revoked-mid-body", true)] {
        let harness = Harness::create(label).await;
        let posture = harness.minimal_run(label, Some("2020-01-01T00:00:00Z")).await;
        let request = harness.workspace_recovery();
        let decision = harness.storage.authorize_protected_resource(request.clone())
            .await.expect("live recovery grant");
        let session_expiry = harness.storage.test_session_expiry(&decision.session_id).await.expect("stored session expiry");
        assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 0);

        let (resume, recovery) = harness.recovery_paused_after_replay(&posture.run_id).await;
        if revoke_login {
            tokio::time::timeout(WAIT_LIMIT, harness.storage.test_set_session_liveness(&decision.session_id, &session_expiry, true))
                .await.expect("revocation is not blocked by the paused recovery").expect("revoke the login");
        } else {
            tokio::time::timeout(WAIT_LIMIT, harness.storage.revoke_grant(&decision.grant_id))
                .await.expect("revocation is not blocked by the paused recovery").expect("revoke the recovery grant");
        }
        assert!(!harness.authorized(&request).await, "{label}: the revocation is committed before the body resumes");
        match finish_recovery(resume, recovery).await {
            Err(ModelLaneError::Surreal(SurrealStorageError::TransactionAuthorityRequired)) => {}
            Err(other) => panic!("{label}: expected the authority denial, got {other:?}"),
            Ok(_) => panic!("{label}: a recovery whose authority was revoked must not return a value"),
        }
        assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 0, "{label}: the write is rolled back");
        if revoke_login {
            harness.storage.test_set_session_liveness(&decision.session_id, &session_expiry, false)
                .await.expect("restore the login");
        }
        harness.cleanup().await;
    }
}

/// MT-187 AC4: the caller of a recovery disappears before the commit. The body is dropped, nothing is written, and the
/// next recovery of the same run reads the stored state and writes what is due.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_recovery_writes_nothing_and_the_next_one_writes_once() {
    let harness = Harness::create("recovery-caller-gone").await;
    let posture = harness.minimal_run("recovery-caller-gone", Some("2020-01-01T00:00:00Z")).await;

    let (mut resume, recovery) = harness.recovery_paused_after_replay(&posture.run_id).await;
    recovery.abort();
    assert!(recovery.await.expect_err("the caller is gone").is_cancelled());
    tokio::time::timeout(WAIT_LIMIT, resume.closed()).await.expect("the recovery body is dropped, not resumed");

    harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("the next recovery of the same run");
    assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 1, "the orphan is written by one recovery only");
    harness.cleanup().await;
}

/// MT-187 AC4: the recovery commits and its answer never reaches the caller. The next call reads the stored receipts
/// and writes nothing a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recovery_whose_answer_is_lost_is_read_again_and_not_written_twice() {
    let harness = Harness::create("recovery-answer-lost").await;
    let posture = harness.minimal_run("recovery-answer-lost", Some("2020-01-01T00:00:00Z")).await;
    let operation = AuthenticatedModelLaneTestOperation::authorize(harness.storage.clone(), harness.workspace_recovery(),
        ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope).expect("canonical five-field scope"))
        .await.expect("live recovery authority");
    let (committed, release) = harness.store.context_completion_test_control().await
        .expect("completion control").pause_next().expect("pause after the commit");
    let (store, registry, run) = (harness.store.clone(), harness.capabilities.clone(), posture.run_id.clone());
    let lost = tokio::spawn(async move {
        operation.run_with_configured_registry(registry, store.recover_run_after_restart(&run)).await
    });
    tokio::time::timeout(WAIT_LIMIT, committed).await.expect("commit within the wait limit").expect("committed operation");
    lost.abort();
    assert!(lost.await.expect_err("the caller never gets the answer").is_cancelled());
    release.send(()).expect("the committed operation still releases its fences");
    assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 1, "committed before the answer was lost");

    let first = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("the run is read again");
    let second = harness.recover(harness.store.recover_run_after_restart(&posture.run_id))
        .await.expect("and again");
    assert_eq!(first, second);
    assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 1, "nothing is written twice");
    harness.cleanup().await;
}

/// MT-172 N4: every ledger link that recovery fetches once must refuse a receipt with a foreign owner
/// field and a link to another valid receipt of the same owner. One orphan write is due in every denied
/// recovery; each row is restored and the same run then recovers.
#[tokio::test]
async fn recovery_refuses_each_foreign_or_relinked_receipt_and_recovers_after_restoration() {
    use handshake_core::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind;
    use handshake_core::storage::surreal::{SurrealStorageError, TestReceiptLink as Link};
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    let harness = Harness::create("receipt-links").await;
    let posture = harness.posture("receipt-links").await;
    // A renewal gives the CRDT lease a transition receipt that differs from its claim receipt.
    let renewed = harness.operation("fs.write", ResourceKind::RichDocument, &harness.document_id, ResourceAction::Update)
        .await.expect("document Update")
        .run_with_configured_registry(harness.capabilities.clone(), harness.store.renew_crdt_lease(
            &posture.lease.lease_id, KnowledgeLeaseScopeKind::Document, &harness.document_id, 7200, "receipt-links-renew"))
        .await.expect("renew the CRDT lease").expect("the lease exists");
    assert_ne!(renewed.recorded_event_id, renewed.last_transition_event_id);
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical CRDT-bound message");
    let lane_lease = harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "lease-receipt-links", "2026-09-02T00:00:00Z"))).await.expect("lane lease");
    let mut input = checkpoint(&posture, &message, "checkpoint-receipt-links");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    input.last_message_id = None;
    input.open_payload_refs.clear();
    let stored_checkpoint = harness.create_record(harness.store.record_recovery_checkpoint(input))
        .await.expect("checkpoint");
    let run_receipt = harness.read(harness.store.replay_run(&posture.run_id))
        .await.expect("canonical replay").run.event_ledger_event_id;
    let at = |text: &str| DateTime::parse_from_rfc3339(text).expect("timestamp").with_timezone(&Utc);
    // Before its expiry the lane lease is active and recovery writes nothing; after it one orphan is due.
    let (lease_active, lease_expired) = (at("2026-09-01T23:00:00Z"), at("2026-09-02T01:00:00Z"));
    let head = harness.head(&posture.run_id).await;
    let baseline = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_active))
        .await.expect("the uncorrupted run recovers");

    let proposal = &posture.proposal;
    assert_ne!(proposal.recorded_event_id, proposal.last_transition_event_id);
    let update = "stored CRDT update authority is unavailable";
    let snapshot = "stored CRDT snapshot authority is unavailable";
    let crdt_lease = "stored CRDT lease authority is unavailable";
    let stored_proposal = "stored CRDT proposal is unavailable";
    // (link, row, another valid receipt of the same owner, CRDT denial or None for the checkpoint)
    let cases = [
        (Link::CrdtUpdate, posture.update.update_id.as_str(), lane_lease.event_ledger_event_id.as_str(), Some(update)),
        (Link::CrdtSnapshot, posture.snapshot.snapshot_id.as_str(), posture.update.event_ledger_event_id.as_str(), Some(snapshot)),
        (Link::LeaseClaim, renewed.lease_id.as_str(), renewed.last_transition_event_id.as_str(), Some(crdt_lease)),
        (Link::LeaseTransition, renewed.lease_id.as_str(), posture.snapshot.event_ledger_event_id.as_str(), Some(crdt_lease)),
        (Link::ProposalRecord, proposal.proposal_id.as_str(), proposal.last_transition_event_id.as_str(), Some(stored_proposal)),
        (Link::ProposalTransition, proposal.proposal_id.as_str(), proposal.recorded_event_id.as_str(), Some(stored_proposal)),
        (Link::RecoveryCheckpoint, stored_checkpoint.checkpoint_id.as_str(), run_receipt.as_str(), None),
    ];
    for (link, row, other_receipt, crdt_denial) in cases {
        for foreign_owner in [true, false] {
            let case = format!("{link:?} {}", if foreign_owner { "foreign owner" } else { "relinked" });
            let receipt = harness.storage.test_receipt_link(link, row).await.expect("stored receipt link");
            let principal = harness.storage.test_receipt_principal(&receipt).await.expect("stored receipt principal");
            let corrupted = if foreign_owner {
                harness.storage.test_set_receipt_principal(&receipt, "00000000-0000-4000-8000-000000000172").await
            } else {
                assert_ne!(receipt, other_receipt, "{case}: the replacement must be another receipt");
                harness.storage.test_relink_receipt(link, row, other_receipt).await
            };
            corrupted.unwrap_or_else(|error| panic!("{case}: corrupt one receipt: {error}"));

            let error = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_expired))
                .await.map(|_| ()).expect_err(&case);
            match (crdt_denial, foreign_owner, &error) {
                (Some(reason), _, ModelLaneError::AuthorityDenied(detail)) => assert_eq!(detail,
                    &format!("CX-MM-006 ModelLane CRDT authority resolution failed: {reason}"), "{case}"),
                // The hidden receipt has no authority session to project.
                (None, true, ModelLaneError::Surreal(SurrealStorageError::Database(detail))) => assert!(
                    detail.to_string().contains("Incorrect arguments for function record::id()"), "{case}: {detail}"),
                (None, false, ModelLaneError::Surreal(SurrealStorageError::InvalidModelLaneRecord { reason })) => assert_eq!(
                    *reason, "canonical recovery checkpoint envelope is incomplete or inconsistent", "{case}"),
                _ => panic!("{case}: unexpected denial {error:?}"),
            }
            assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 0, "{case}: no orphan is written");

            let restored = if foreign_owner {
                harness.storage.test_set_receipt_principal(&receipt, &principal).await
            } else {
                harness.storage.test_relink_receipt(link, row, &receipt).await
            };
            restored.unwrap_or_else(|error| panic!("{case}: restore the receipt: {error}"));
            assert_eq!(harness.head(&posture.run_id).await, head, "{case}: the run stream is unchanged");
            assert_eq!(harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_active))
                .await.unwrap_or_else(|error| panic!("{case}: the restored run recovers: {error}")), baseline, "{case}");
        }
    }
    harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_expired))
        .await.expect("the restored run recovers with its expired lease");
    assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 1,
        "the orphan that every denied recovery had to withhold is written once");
    harness.cleanup().await;
}

/// What the links of the test above leave out: the receipt of a message, of its payload artifact and of its lane, and
/// the stored payload itself. Each value is changed as the owner of the database and put back. One orphan write is due
/// in every denied recovery.
#[tokio::test]
async fn recovery_refuses_a_relinked_message_or_artifact_a_changed_payload_and_a_foreign_lane_receipt() {
    use handshake_core::storage::surreal::{RowFilter, TableSelector, TestFieldMutation, TestMutationValue};
    let harness = Harness::create("source-receipts").await;
    let posture = harness.posture("source-receipts").await;
    harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("canonical CRDT-bound message");
    let (ordinary, binding) = ordinary_payload_case(&posture, "source-receipts");
    let artifact = harness.create_record(harness.store.record_context_bundle_artifact_binding(binding))
        .await.expect("the payload of the ordinary message");
    let message = harness.create_record(harness.store.record_message(ordinary)).await.expect("ordinary message");
    let lane_lease = harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "lease-source-receipts", "2026-09-02T00:00:00Z"))).await.expect("lane lease");
    let mut input = checkpoint(&posture, &message, "checkpoint-source-receipts");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    input.last_message_id = None;
    input.open_payload_refs.clear();
    harness.create_record(harness.store.record_recovery_checkpoint(input)).await.expect("checkpoint");
    let at = |text: &str| DateTime::parse_from_rfc3339(text).expect("timestamp").with_timezone(&Utc);
    // Before its expiry the lane lease is active and recovery writes nothing; after it one orphan is due.
    let (lease_active, lease_expired) = (at("2026-09-01T23:00:00Z"), at("2026-09-02T01:00:00Z"));
    let baseline = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_active))
        .await.expect("the unchanged run recovers");
    assert_eq!((baseline.replay.messages.len(), baseline.replay.lanes.len()), (2, 1));
    let lane_receipt = baseline.replay.lanes[0].event_ledger_event_id.clone();

    let inspector = harness.storage.test_inspector();
    let mutator = harness.storage.test_mutator();
    let authority = inspector.table_selector("model_lane_authority").await.expect("authority catalog");
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger catalog");
    let one_row = |table: TableSelector, field: &str, value: &str, read: &str| {
        let (selector, read) = (table.field(field).expect("cataloged field"), table.field(read).expect("cataloged field"));
        let (inspector, value) = (&inspector, value.to_owned());
        async move {
            let rows = inspector.project(&table, &[read.clone()], RowFilter::FieldEquals { field: selector, value: value.into() })
                .await.expect("read one row as root");
            assert_eq!(rows.len(), 1);
            (rows[0].record_id.key_string().expect("row key").to_owned(), rows[0].values[read.name()].clone())
        }
    };
    let (message_key, _) = one_row(authority.clone(), "event_id", &message.event_ledger_event_id, "event_id").await;
    let (artifact_key, artifact_record) = one_row(authority.clone(), "event_id", &artifact.event_ledger_event_id, "record_json").await;
    let artifact_record = artifact_record.as_str().expect("record text").to_owned();
    let (_, lane_aggregate) = one_row(ledger.clone(), "event_id", &lane_receipt, "aggregate_id").await;
    assert_eq!(lane_aggregate, json!(posture.lane_id));
    let mut changed: serde_json::Value = serde_json::from_str(&artifact_record).expect("record JSON");
    assert!(changed["payload_json"]["text"].is_string());
    changed["payload_json"]["text"] = json!("another payload");
    let changed = serde_json::to_string(&changed).expect("record text");

    // Every replacement receipt is a valid one of the same owner and run.
    let link = |event: &str| TestMutationValue::record(&ledger, event);
    let no_payload = format!("message {} has no recovery-bounded exact-scope payload authority", message.message_id);
    let cases = [
        ("relinked message", &authority, message_key, "event_ledger_event_id", link(&lane_lease.event_ledger_event_id),
            link(&message.event_ledger_event_id), "model-lane recovery required message membership denied"),
        ("relinked artifact", &authority, artifact_key.clone(), "event_ledger_event_id", link(&lane_lease.event_ledger_event_id),
            link(&artifact.event_ledger_event_id), no_payload.as_str()),
        ("changed payload", &authority, artifact_key, "record_json", TestMutationValue::string(changed),
            TestMutationValue::string(artifact_record), no_payload.as_str()),
        ("lane receipt of another lane", &ledger, lane_receipt, "aggregate_id", TestMutationValue::string("lane-other"),
            TestMutationValue::string(posture.lane_id.clone()), "stored CRDT source lane is unavailable"),
    ];
    for (case, table, key, field, damaged, original, reason) in cases {
        let field = table.field(field).expect("cataloged field");
        mutator.update_row(table, key.as_str(), &[TestFieldMutation::new(field.clone(), damaged)]).await
            .unwrap_or_else(|error| panic!("{case}: change one value: {error}"));
        let refused = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_expired))
            .await.map(|_| ());
        let orphans = ledger_rows_of(&harness.storage, "recovery_event").await;
        mutator.update_row(table, key.as_str(), &[TestFieldMutation::new(field, original)]).await
            .unwrap_or_else(|error| panic!("{case}: restore the value: {error}"));
        let error = refused.expect_err(case).to_string();
        assert!(error.contains(reason), "{case}: {error}");
        assert_eq!(orphans, 0, "{case}: no orphan is written");
        assert_eq!(harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_active))
            .await.unwrap_or_else(|error| panic!("{case}: the restored run recovers: {error}")), baseline, "{case}");
    }
    harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, lease_expired))
        .await.expect("the restored run recovers with its expired lease");
    assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, 1,
        "the orphan that every denied recovery had to withhold is written once");
    drop((mutator, inspector));
    harness.cleanup().await;
}

/// MT-172 correction 3 (3A and 3B). A second record-user connection carries the bindings and the held run
/// and lane fences of one RecoveryExecute operation. 3A: it reads one receipt of each component. 3B: it
/// reads one row whose select permission is fn::wp012_validator_association_snapshot, which has no
/// live-session check of its own before fn::wp012_model_lane_original_grant.
///
/// The fences are committed and never rotated while the probe runs, so connection, bindings and proofs are
/// the same in every round. Every row changes one stored value, is accepted directly before the change and
/// again after that value is restored; the changed value is therefore the only cause of its refusal. The
/// fences live five minutes: past that the control after a row fails, never a refusal passes unnoticed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_ledger_reads_and_original_grant_refuse_foreign_revoked_and_expired_authority() {
    use handshake_core::storage::surreal::{SurrealStorageError, TestRecoveryGrantObservation, TestRecoveryGrantRound};
    use handshake_core::swarm_orchestration::model_lane::ModelLaneCrdtProposalDecision;
    #[derive(Clone, Copy, Debug)]
    enum Row { ForeignReceipt(usize), RevokedSession, ExpiredSession, ExpiredGrant }
    const COMPONENTS: [&str; 3] = ["model_lane", "model_lane_crdt", "knowledge_crdt_ai_edit_proposal"];

    async fn round(rounds: &tokio::sync::mpsc::Sender<TestRecoveryGrantRound>, snapshot: &surrealdb::types::Value)
        -> Result<TestRecoveryGrantObservation, String> {
        let (reply, observed): (_, tokio::sync::oneshot::Receiver<Result<TestRecoveryGrantObservation, SurrealStorageError>>) =
            tokio::sync::oneshot::channel();
        rounds.send(TestRecoveryGrantRound { snapshot: snapshot.clone(), reply }).await.map_err(|_| "the probe ended".to_owned())?;
        observed.await.map_err(|_| "the probe ended".to_owned())?.map_err(|error| error.to_string())
    }
    fn control(observed: Result<TestRecoveryGrantObservation, String>) -> Result<(), String> {
        let live = TestRecoveryGrantObservation { ledger_rows: vec![1; COMPONENTS.len()], association_snapshot: true };
        match observed {
            Ok(observed) if observed == live => Ok(()),
            other => Err(format!("live authority must read every receipt and match the snapshot, got {other:?}")),
        }
    }

    let harness = Harness::create("grant-probe").await;
    let posture = harness.posture("grant-probe").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("canonical message");
    let document_update = harness.operation("fs.write", ResourceKind::RichDocument, &harness.document_id,
        ResourceAction::Update).await.expect("document Update");
    let (reviewer, reviewer_session) = document_update.run(harness.store.authenticated_crdt_proposal_reviewer())
        .await.expect("eligible reviewer");
    let promoted = document_update.run(harness.store.decide_crdt_proposal(&posture.proposal.proposal_id,
        ModelLaneCrdtProposalDecision::Promoted, &reviewer, Some("grant probe".into()), &posture.run_id,
        &reviewer_session, "grant-probe-promotion")).await.expect("promote the proposal").expect("the proposal exists");
    let receipts = [message.event_ledger_event_id.clone(), posture.update.event_ledger_event_id.clone(),
        promoted.promotion_requested_event_id.expect("promotion request receipt")];
    let request = harness.workspace_recovery();
    let decision = harness.storage.authorize_protected_resource(request.clone()).await.expect("live recovery grant");
    let session_expiry = harness.storage.test_session_expiry(&decision.session_id).await.expect("stored session expiry");

    harness.storage.test_define_association_probe().await.expect("define the association probe row");
    let operation = harness.operation("model_lane.recovery.execute", ResourceKind::Workspace,
        harness.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Update)
        .await.expect("recovery operation");
    let (rounds, served) = tokio::sync::mpsc::channel(1);
    let (store, registry, run_id, lane_ids, event_ids) = (harness.store.clone(), harness.capabilities.clone(),
        posture.run_id.clone(), vec![posture.lane_id.clone()], receipts.to_vec());
    let probe = tokio::spawn(async move {
        let ended = operation.run_with_configured_registry(registry,
            store.test_serve_recovery_grant_probe(&run_id, lane_ids, event_ids, served)).await;
        if let Err(error) = &ended { eprintln!("recovery grant probe ended: {error}"); }
        ended
    });

    let mut snapshot = harness.storage.test_association_snapshot(&decision.grant_id, &decision.session_id)
        .await.expect("live association snapshot");
    let mut failures = Vec::new();
    // The first round also waits for the fences and the sign-in, so the second one is timed.
    let mut live = control(round(&rounds, &snapshot).await);
    let started = std::time::Instant::now();
    if live.is_ok() { live = control(round(&rounds, &snapshot).await); }
    let measured = started.elapsed();
    if let Err(error) = &live { failures.push(format!("first control: {error}")); }
    for row in [Row::ForeignReceipt(0), Row::ForeignReceipt(1), Row::ForeignReceipt(2),
        Row::RevokedSession, Row::ExpiredSession, Row::ExpiredGrant] {
        // A row proves nothing unless live authority was accepted directly before it.
        if live.is_err() { break; }
        let mut principal = String::new();
        match row {
            Row::ForeignReceipt(index) => {
                principal = harness.storage.test_receipt_principal(&receipts[index]).await.expect("receipt principal");
                harness.storage.test_set_receipt_principal(&receipts[index], "00000000-0000-4000-8000-000000000172")
                    .await.expect("store a foreign receipt principal");
            }
            Row::RevokedSession => harness.storage.test_set_session_liveness(&decision.session_id, &session_expiry, true)
                .await.expect("revoke the session"),
            Row::ExpiredSession => {
                // The snapshot compares the stored expiry too. Capture it with the near expiry in place, so
                // that only the clock differs when the function refuses.
                let soon = Utc::now() + expiry_margin(measured, 20);
                harness.storage.test_set_session_liveness(&decision.session_id, &soon.to_rfc3339(), false)
                    .await.expect("store a near session expiry");
                snapshot = harness.storage.test_association_snapshot(&decision.grant_id, &decision.session_id)
                    .await.expect("association snapshot with the near expiry");
                let before = control(round(&rounds, &snapshot).await);
                let left = (soon - Utc::now()).num_milliseconds();
                eprintln!("grant probe: one round took {} ms; the near-expiry round ended with {left} ms left", measured.as_millis());
                if left <= 0 { failures.push(format!("{row:?} fixture: the round was too slow, it ended {} ms after the expiry", -left)); }
                if let Err(error) = before { failures.push(format!("{row:?} before expiry: {error}")); }
                harness.wait_until_refused(&request, "the expired session").await;
            }
            Row::ExpiredGrant => harness.storage.test_set_grant_expiry(&decision.grant_id,
                Some(Utc::now() - chrono::Duration::seconds(60))).await.expect("expire the original grant"),
        }
        match round(&rounds, &snapshot).await {
            Err(error) => failures.push(format!("{row:?}: {error}")),
            Ok(observed) => {
                for (index, component) in COMPONENTS.iter().enumerate() {
                    let refused = !matches!(row, Row::ForeignReceipt(target) if target != index);
                    if refused && observed.ledger_rows[index] != 0 {
                        failures.push(format!("3A {row:?}: the {component} receipt was readable"));
                    }
                }
                if matches!(row, Row::RevokedSession | Row::ExpiredSession) && observed.association_snapshot {
                    failures.push(format!("3B {row:?}: the association snapshot was accepted"));
                }
            }
        }
        match row {
            Row::ForeignReceipt(index) => harness.storage.test_set_receipt_principal(&receipts[index], &principal)
                .await.expect("restore the receipt principal"),
            Row::RevokedSession | Row::ExpiredSession => harness.storage
                .test_set_session_liveness(&decision.session_id, &session_expiry, false).await.expect("restore the session"),
            Row::ExpiredGrant => harness.storage.test_set_grant_expiry(&decision.grant_id, None)
                .await.expect("restore the original grant"),
        }
        snapshot = harness.storage.test_association_snapshot(&decision.grant_id, &decision.session_id)
            .await.expect("restored association snapshot");
        live = control(round(&rounds, &snapshot).await);
        if let Err(error) = &live { failures.push(format!("{row:?} after restoration: {error}")); }
    }
    drop(rounds);
    let ended = tokio::time::timeout(WAIT_LIMIT, probe).await.expect("the probe finishes").expect("probe task");
    assert!(failures.is_empty(), "{failures:#?}");
    ended.expect("the held fences are released with the authority restored");
    harness.cleanup().await;
}

/// Gives a lane the values of a launched worker. The lane of a posture has none, and a restart needs them.
fn start_worker(lane: &mut NewModelLane, planned_model: &ModelId, instance: u32) {
    let session = format!("swarm-session:{planned_model}#{instance}");
    let locus = lane.locus_binding.as_mut().expect("lane locus");
    locus.session_id = session.clone();
    locus.model_session_id = session.clone();
    lane.session_id = session.clone();
    lane.model_session_id = session;
    lane.model_id = Some(ModelId::new_v7().to_string());
    let process = format!("process-ledger://{}", uuid::Uuid::now_v7());
    lane.process_ownership_ref = Some(process.clone());
    lane.last_runtime_status_ref = Some(process);
    let now = Utc::now();
    lane.heartbeat_at_utc = Some(now.to_rfc3339());
    lane.lease_expires_at_utc = Some((now + chrono::Duration::minutes(5)).to_rfc3339());
    lane.reclaim_after_utc = Some((now + chrono::Duration::minutes(6)).to_rfc3339());
}

impl<I> Harness<I> {
    /// The run and the one live lane that the posture stored.
    async fn posture_run(&self, posture: &SurrealAdmissibleCrdtPosture) -> (NewModelLaneRun, NewModelLane) {
        let replay = self.read(self.store.replay_run(&posture.run_id)).await.expect("read the run of the posture");
        assert_eq!(replay.lanes.len(), 1);
        (replay.run.inner, replay.lanes[0].inner.clone())
    }

    /// Stores another run that plans `lane_ids`.
    async fn second_run(&self, source: &NewModelLaneRun, name: &str, lane_ids: &[&str]) -> NewModelLaneRun {
        let mut run = source.clone();
        run.run_id = format!("run-{name}");
        run.trace_id = format!("trace-{name}");
        run.run_span_id = format!("span-run-{name}");
        run.lane_ids = lane_ids.iter().map(|lane_id| lane_id.to_string()).collect();
        run.event_ledger_stream_id = format!("model-lane://{name}");
        run.idempotency_key = format!("idem-run-{name}");
        run.replay_order_key = name.into();
        self.create_record(self.store.record_run(run)).await.expect("store another run").inner
    }

    /// Stores the first launch of `lane_id` in `run`.
    async fn launch(&self, run: &NewModelLaneRun, source: &NewModelLane, lane_id: &str, planned_model: &ModelId)
        -> ModelLaneRecord {
        let mut lane = source.clone();
        lane.lane_id = lane_id.into();
        lane.lane_span_id = format!("span-{lane_id}");
        lane.run_id = run.run_id.clone();
        lane.trace_id = run.trace_id.clone();
        lane.event_ledger_stream_id = run.event_ledger_stream_id.clone();
        start_worker(&mut lane, planned_model, 1);
        self.create_record(self.store.record_lane(lane)).await
            .unwrap_or_else(|error| panic!("{lane_id} is launched: {error}"))
    }

    /// Takes the reader's right to the document of the postures away.
    async fn revoke_document_read(&self) {
        let document_read = AuthorizationRequest {
            session_token: self.session_token.clone(),
            channel_binding_hash: Some(self.channel_hash.clone()),
            capability_id: "fs.read".into(), resource_kind: ResourceKind::RichDocument,
            external_resource_id: self.document_id.clone(), action: ResourceAction::Read,
        };
        let grant = self.storage.authorize_protected_resource(document_read.clone()).await.expect("the reader may read the document");
        self.storage.revoke_grant(&grant.grant_id).await.expect("revoke the right to read the document");
        assert!(self.storage.authorize_protected_resource(document_read).await.is_err(), "no other grant is left");
    }

    async fn capture(&self, run_id: &str, lane_id: &str)
        -> ModelLaneResult<handshake_core::swarm_orchestration::model_lane::ModelLaneRecoveryCheckpointRecord> {
        self.create_record(self.store.capture_lane_checkpoint(run_id, lane_id)).await
    }

    async fn end_lane(&self, lane_id: &str, status: ModelLaneStatus) -> ModelLaneRecord {
        self.create_record(self.store.record_lane_terminal_status(lane_id, status, "the worker stopped")).await
            .unwrap_or_else(|error| panic!("{lane_id} ends: {error}"))
    }

    /// Changes the payload hash of one receipt as the owner of the database. Returns the hash it had.
    async fn set_payload_hash(&self, event_id: &str, hash: &str) -> String {
        use handshake_core::storage::surreal::{RowFilter, TestFieldMutation, TestMutationValue};
        let inspector = self.storage.test_inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger catalog");
        let field = || ledger.field("payload_hash").expect("cataloged field");
        let rows = inspector.project(&ledger, &[field()], RowFilter::IdEquals(event_id.to_owned()))
            .await.expect("read the receipt as root");
        assert_eq!(rows.len(), 1, "{event_id}");
        self.storage.test_mutator().update_row(&ledger, event_id,
            &[TestFieldMutation::new(field(), TestMutationValue::string(hash))]).await.expect("write the receipt as root");
        rows[0].values["payload_hash"].as_str().expect("payload hash").to_owned()
    }
}

fn in_lane_order(mut lanes: Vec<ModelLaneRecord>) -> Vec<ModelLaneRecord> {
    lanes.sort_by(|left, right| left.lane_id.cmp(&right.lane_id));
    lanes
}

/// Every lane of the run is returned in its current state: one live, one cancelled, one failed, one restarted, and the
/// completed lane that sent the message and holds the expired lease. The checkpoint names the last ending.
#[tokio::test]
async fn recovery_and_replay_return_ended_and_restarted_lanes_with_their_message_and_expired_lease() {
    let harness = Harness::create("ended-lanes").await;
    let posture = harness.posture("ended-lanes").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone()))
        .await.expect("CRDT-bound message of the lane that ends");
    assert!(message.crdt_authority_binding.is_some());
    let expired = harness.create_record(harness.store.record_lane_lease(
        lease(&posture, "lease-ended-lane", "2026-09-02T00:00:00Z"))).await.expect("lease of the lane that ends");
    let (run, source) = harness.posture_run(&posture).await;
    let mut lanes = vec![harness.launch(&run, &source, "lane-live", &ModelId::new_v7()).await];
    for (lane_id, status) in [("lane-cancelled", ModelLaneStatus::Cancelled), ("lane-failed", ModelLaneStatus::Failed)] {
        harness.launch(&run, &source, lane_id, &ModelId::new_v7()).await;
        lanes.push(harness.end_lane(lane_id, status).await);
    }
    let planned = ModelId::new_v7();
    let mut restart = harness.launch(&run, &source, "lane-restarted", &planned).await.inner;
    harness.end_lane("lane-restarted", ModelLaneStatus::Failed).await;
    restart.restart_generation += 1;
    start_worker(&mut restart, &planned, 2);
    let generation = restart.restart_generation;
    let restarted = harness.create_record(harness.store.record_lane(restart)).await.expect("restart the failed lane");
    assert_eq!(restarted.restart_generation, generation);
    lanes.push(restarted.clone());
    let completed = harness.end_lane(&posture.lane_id, ModelLaneStatus::Completed).await;
    lanes.push(completed.clone());
    let lanes = in_lane_order(lanes);

    let mut input = checkpoint(&posture, &message, "checkpoint-ended-lanes");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(input.last_event_ledger_seq, completed.event_ledger_seq, "the ending is the last number of the run");
    harness.create_record(harness.store.record_recovery_checkpoint(input)).await.expect("checkpoint of an ended lane");

    let now = DateTime::parse_from_rfc3339("2026-09-02T01:00:00Z").expect("timestamp").with_timezone(&Utc);
    let recovered = harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, now))
        .await.expect("recover the run");
    assert_eq!(in_lane_order(recovered.replay.lanes.clone()), lanes);
    assert_eq!(recovered.replay.messages, vec![message.clone()]);
    assert_eq!(recovered.reclaimable_lease_ids, vec![expired.lease_id.clone()]);
    let orphans: Vec<_> = recovered.recovery_events.iter()
        .filter(|event| event.event_kind == ModelLaneRecoveryEventKind::OrphanDetected).collect();
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].lane_id.as_deref(), Some(posture.lane_id.as_str()));
    let events = ledger_rows_of(&harness.storage, "recovery_event").await;
    harness.recover(harness.store.test_recover_run_after_restart_at(&posture.run_id, now)).await.expect("repeat the recovery");
    assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, events, "the repeat stores nothing");

    let replay = harness.read(harness.store.replay_run(&posture.run_id)).await.expect("read the run");
    assert_eq!((in_lane_order(replay.lanes), replay.messages), (lanes, vec![message.clone()]));

    // Navigation shows the restarted lane with the receipt of its restart, and the ended lane and its message, which
    // is bound to a shared document, with the receipt of the ending.
    let found = harness.navigation(harness.store.navigation_by_lane("lane-restarted")).await
        .expect("navigate by the restarted lane");
    assert_eq!(found.lanes.iter().filter(|lane| lane.lane_id == "lane-restarted")
        .map(|lane| lane.source.event_ledger_event_id.clone()).collect::<Vec<_>>(),
        [restarted.event_ledger_event_id.clone()]);
    let by_lane = harness.navigation(harness.store.navigation_by_lane(&posture.lane_id)).await
        .expect("navigate by the ended lane of the message");
    let by_message = harness.navigation(harness.store.navigation_by_message(&message.message_id)).await
        .expect("navigate by the bound message of an ended lane");
    for (what, found) in [("by lane", &by_lane), ("by message", &by_message)] {
        assert_eq!(found.lanes.iter().filter(|lane| lane.lane_id == posture.lane_id)
            .map(|lane| lane.source.event_ledger_event_id.clone()).collect::<Vec<_>>(),
            [completed.event_ledger_event_id.clone()], "{what}");
    }
    assert!(by_message.messages.iter().any(|found| found.message_id == message.message_id));
    harness.cleanup().await;
}

/// Red when a checkpoint names another end of the run than its own moment, lists a payload that no live lane still
/// waits for, is stored twice for one version of a lane, or calls a run ended while one of its lanes still runs.
#[tokio::test]
async fn a_captured_checkpoint_says_where_the_run_stands_once_per_lane_version() {
    let harness = Harness::create("captured").await;
    let posture = harness.posture("captured").await;
    let run_id = posture.run_id.as_str();
    let (run, source) = harness.posture_run(&posture).await;
    harness.launch(&run, &source, "lane-second", &ModelId::new_v7()).await;
    let first_lane = posture.lane_id.as_str();
    let mut messages = Vec::new();
    for (label, from, to) in [
        ("to-second", first_lane, ModelLaneTarget::Lane("lane-second".into())),
        ("to-all", first_lane, ModelLaneTarget::Broadcast),
        ("to-first", "lane-second", ModelLaneTarget::Lane(first_lane.into())),
        ("to-coordinator", first_lane, ModelLaneTarget::Coordinator),
    ] {
        let (mut message, payload) = ordinary_payload_case(&posture, label);
        message.from_lane_id = from.into();
        message.to_lane = to;
        harness.create_record(harness.store.record_context_bundle_artifact_binding(payload)).await.expect(label);
        messages.push(harness.create_record(harness.store.record_message(message)).await.expect(label));
    }
    let payload = |index: usize| messages[index].payload_ref.clone();

    let running = harness.capture(run_id, first_lane).await.expect("checkpoint of a running lane");
    assert_eq!(running.lane_id.as_deref(), Some(first_lane));
    assert_eq!((&running.lane_status, &running.recovery_state), (&source.status, &ModelLaneRecoveryState::Restartable));
    assert_eq!(running.last_event_ledger_seq, messages[3].event_ledger_seq);
    assert_eq!(running.last_message_id.as_ref(), Some(&messages[3].message_id));
    assert_eq!(running.open_payload_refs, [payload(0), payload(1), payload(2)]);
    assert_eq!(running.lease_id, None);
    assert_eq!(harness.capture(run_id, first_lane).await.expect("repeat"), running);
    assert_eq!(stored_counts(&harness.storage, "recovery_checkpoint").await, (1, 1));
    let recovered = harness.recover(harness.store.recover_run_after_restart(run_id)).await.expect("recover the run");
    assert_eq!((recovered.checkpoint, recovered.replay.messages), (running.clone(), messages.clone()));

    // The last event of the run is now the checkpoint of the other lane.
    let second = harness.capture(run_id, "lane-second").await.expect("checkpoint of the second lane");
    assert_eq!(second.last_event_ledger_seq, running.event_ledger_seq);
    let recovered = harness.recover(harness.store.recover_run_after_restart(run_id)).await.expect("recover the run again");
    assert_eq!(recovered.checkpoint, second);

    let ended = harness.end_lane("lane-second", ModelLaneStatus::Completed).await;
    let one_left = harness.capture(run_id, "lane-second").await.expect("checkpoint of the first end");
    assert_eq!(one_left.last_event_ledger_seq, ended.event_ledger_seq);
    assert_eq!((&one_left.lane_status, &one_left.recovery_state),
        (&ModelLaneStatus::Completed, &ModelLaneRecoveryState::Restartable), "the first lane still runs");
    assert_eq!(one_left.open_payload_refs, [payload(2)]);
    assert_eq!(harness.recover(harness.store.recover_restartable_runs_at_boot()).await.expect("search the runs").len(), 1);
    harness.end_lane(first_lane, ModelLaneStatus::Completed).await;
    let none_left = harness.capture(run_id, first_lane).await.expect("checkpoint of the last end");
    assert_eq!(none_left.recovery_state, ModelLaneRecoveryState::Terminal);
    assert_eq!(none_left.open_payload_refs, Vec::<String>::new());
    assert_eq!(harness.recover(harness.store.recover_restartable_runs_at_boot()).await.expect("search the runs"), vec![]);
    harness.cleanup().await;
}

/// Red when a damaged run hides another run or is left out itself, or when a run without a checkpoint is not named.
#[tokio::test]
async fn the_start_answers_for_every_run_on_its_own() {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneBootOutcome;
    let harness = Harness::create("boot-each-run").await;
    let posture = harness.posture("boot-each-run").await;
    let (source_run, source) = harness.posture_run(&posture).await;
    harness.capture(&posture.run_id, &posture.lane_id).await.expect("checkpoint of the healthy run");
    let second = async |name: &str| {
        let lane_id = format!("lane-{name}");
        let run = harness.second_run(&source_run, name, &[lane_id.as_str()]).await;
        let lane = harness.launch(&run, &source, &lane_id, &ModelId::new_v7()).await;
        (run.run_id, lane)
    };
    let (damaged_lane, lane) = second("boot-damaged-lane").await;
    harness.capture(&damaged_lane, &lane.lane_id).await.expect("checkpoint before the damage");
    harness.set_payload_hash(&lane.event_ledger_event_id, &"0".repeat(64)).await;
    let (damaged_run, lane) = second("boot-damaged-run").await;
    harness.capture(&damaged_run, &lane.lane_id).await.expect("checkpoint before the damage");
    let stored = harness.read(harness.store.replay_run(&damaged_run)).await.expect("the run before the damage").run;
    harness.storage.test_set_receipt_principal(&stored.event_ledger_event_id, &uuid::Uuid::now_v7().to_string())
        .await.expect("take the receipt of the run away from its owner");
    let (ended, lane) = second("boot-ended").await;
    harness.end_lane(&lane.lane_id, ModelLaneStatus::Completed).await;
    harness.capture(&ended, &lane.lane_id).await.expect("checkpoint of the end");
    let (without, _) = second("boot-without-checkpoint").await;

    let results = harness.recover(harness.store.recover_runs_at_boot()).await.expect("answer for every run");
    let mut expected = vec![&posture.run_id, &damaged_lane, &damaged_run, &ended, &without];
    expected.sort();
    assert_eq!(results.iter().map(|result| &result.run_id).collect::<Vec<_>>(), expected);
    let outcome = |run_id: &str| &results.iter().find(|result| result.run_id == run_id).expect("its result").outcome;
    assert!(matches!(outcome(&posture.run_id), ModelLaneBootOutcome::Recovered(run) if run.replay.run.run_id == posture.run_id),
        "{:?}", outcome(&posture.run_id));
    for run_id in [&damaged_lane, &damaged_run] {
        assert!(matches!(outcome(run_id), ModelLaneBootOutcome::Failed(_)), "{run_id}: {:?}", outcome(run_id));
    }
    assert!(matches!(outcome(&ended), ModelLaneBootOutcome::NothingToRestart), "{:?}", outcome(&ended));
    assert!(matches!(outcome(&without), ModelLaneBootOutcome::WithoutCheckpoint), "{:?}", outcome(&without));
    assert!(harness.recover(harness.store.recover_restartable_runs_at_boot()).await.is_err());
    harness.cleanup().await;
}

/// Red when a run is refused because a message has a number up to the end that the checkpoint names and its payload,
/// stored in the same transaction, a number above it. A payload that is added later is refused in
/// `recovery_rejects_late_payload_repair_until_new_checkpoint_covers_actual_witness`.
#[tokio::test]
async fn a_payload_stored_with_its_message_is_accepted_above_the_checkpoint() {
    let harness = Harness::create("payload-above-checkpoint").await;
    let posture = harness.posture("payload-above-checkpoint").await;
    let (message, payload) = ordinary_payload_case(&posture, "above");
    let message = harness.create_record(harness.store.record_message_with_payload_binding(message, payload))
        .await.expect("message and payload in one transaction");
    assert!(harness.head(&posture.run_id).await > message.event_ledger_seq, "the payload has the later number");
    let captured = harness.capture(&posture.run_id, &posture.lane_id).await.expect("checkpoint");
    // Only two writers at the same moment can leave such a checkpoint, so the store owner sets its number.
    harness.storage.test_rewrite_model_lane_record("recovery_checkpoint", &captured.checkpoint_id, |record| {
        record["last_event_ledger_seq"] = json!(message.event_ledger_seq);
        record["cloud_consent_denial_membership"]["last_event_ledger_seq"] = json!(message.event_ledger_seq);
    }).await.expect("move the end that the checkpoint names");
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await.expect("recover the run");
    assert_eq!(recovered.checkpoint.last_event_ledger_seq, message.event_ledger_seq);
    assert_eq!(recovered.replay.messages, vec![message]);
    harness.cleanup().await;
}

/// Red when one checkpoint of a run with 300 messages takes as long as the coordinator waits for it (`CHECKPOINT_LIMIT`
/// in coordinator.rs). It would then give up every checkpoint of such a run, and the last stored one would stay old.
#[tokio::test]
async fn a_checkpoint_of_a_run_with_300_messages_is_ready_within_its_limit() {
    const MESSAGES: usize = 300;
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
    let harness = Harness::create("captured-many").await;
    let posture = harness.posture("captured-many").await;
    let run_id = posture.run_id.as_str();
    let (run, source) = harness.posture_run(&posture).await;
    harness.launch(&run, &source, "lane-second", &ModelId::new_v7()).await;
    let record = async |index: usize| {
        let (message, payload) = ordinary_payload_case(&posture, &format!("many-{index:03}"));
        harness.create_record(harness.store.record_message_with_payload_binding(message, payload))
            .await.unwrap_or_else(|error| panic!("message {index}: {error}"))
    };
    // `run_with_configured_registry` asks for the right again before it starts the work. The coordinator does not ask at
    // the end of a lane, so the clock runs inside the work.
    let timed_capture = async |lane_id: &str| {
        let operation = harness.operation("fs.write", ResourceKind::Workspace,
            harness.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Create)
            .await.expect("workspace Create");
        operation.run_with_configured_registry(harness.capabilities.clone(), async {
            let started = std::time::Instant::now();
            let captured = harness.store.capture_lane_checkpoint(run_id, lane_id).await?;
            Ok((captured, started.elapsed()))
        }).await.expect("checkpoint")
    };

    record(0).await;
    let (_, with_one) = timed_capture(&posture.lane_id).await;
    let started = std::time::Instant::now();
    let mut last = None;
    for index in 1..MESSAGES {
        last = Some(record(index).await);
    }
    let stored_in = started.elapsed();
    let (captured, with_all) = timed_capture("lane-second").await;
    println!("checkpoint with 1 message: {with_one:?}; with {MESSAGES}: {with_all:?}; limit {LIMIT:?}; \
        {} messages with their payloads stored in {stored_in:?}", MESSAGES - 1);
    assert_eq!(captured.last_message_id, last.map(|message| message.inner.message_id), "it saw every message");
    assert!(with_all < LIMIT, "{MESSAGES} messages: {with_all:?}, 1 message: {with_one:?}, limit {LIMIT:?}");
    harness.cleanup().await;
}

/// Eight lanes of one run end at the same time while the coordinator is not shutting down. Every checkpoint holds the
/// whole run, so each lane waits for the checkpoints of the others. Red when one of them then takes as long as the
/// coordinator waits for a checkpoint (`CHECKPOINT_LIMIT` in coordinator.rs), so that it would give it up, or when an
/// end with its checkpoint takes as long as the time of a teardown (`teardown_timeout`).
#[tokio::test]
async fn eight_lanes_of_one_run_that_end_together_get_their_checkpoints_within_the_limits() {
    const LANES: usize = 8;
    const CHECKPOINT: std::time::Duration = std::time::Duration::from_secs(2);
    const LANE_END: std::time::Duration = std::time::Duration::from_secs(5);
    let harness = Harness::create("ended-together").await;
    let posture = harness.posture("ended-together").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let (run, source) = harness.posture_run(&posture).await;
    // `run_with_configured_registry` asks for the right again before it starts the work. The coordinator does not ask at
    // the end of a lane, so both clocks run inside the work.
    let operation = harness.operation("fs.write", ResourceKind::Workspace,
        harness.scope.workspace.as_ref().expect("workspace").as_str(), ResourceAction::Create)
        .await.expect("workspace Create");
    // One end with its checkpoint, as a session does it.
    let end_with_checkpoint = |lane_id: String, together: std::sync::Arc<tokio::sync::Barrier>| {
        let (store, operation, registry, run_id) = (harness.store.clone(), operation.clone(),
            harness.capabilities.clone(), posture.run_id.clone());
        async move {
            operation.run_with_configured_registry(registry, async {
                // A lane whose question for the right fails never arrives; the others must not wait for it for ever.
                tokio::time::timeout(std::time::Duration::from_secs(60), together.wait()).await
                    .unwrap_or_else(|_| panic!("{lane_id} waited 60 s for the other lanes: one of them did not get the right"));
                let started = std::time::Instant::now();
                let end = store.record_lane_terminal_status(&lane_id, ModelLaneStatus::Completed, "the worker stopped").await;
                let end_took = started.elapsed();
                let checkpoint = store.capture_lane_checkpoint(&run_id, &lane_id).await;
                Ok((lane_id.clone(), end, end_took, checkpoint, started.elapsed()))
            }).await.unwrap_or_else(|error| panic!("the operation of {lane_id}: {error}"))
        }
    };
    harness.launch(&run, &source, "lane-alone", &ModelId::new_v7()).await;
    let mut results = vec![end_with_checkpoint("lane-alone".to_owned(),
        std::sync::Arc::new(tokio::sync::Barrier::new(1))).await];

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(LANES));
    let mut ends = Vec::new();
    for index in 0..LANES {
        let lane_id = format!("lane-together-{index}");
        harness.launch(&run, &source, &lane_id, &ModelId::new_v7()).await;
        ends.push((lane_id.clone(), end_with_checkpoint(lane_id, barrier.clone())));
    }
    let ends: Vec<_> = ends.into_iter().map(|(lane_id, end)| (lane_id, tokio::spawn(end))).collect();
    // Every lane is waited for and printed before anything is judged.
    for (lane_id, end) in ends {
        results.push(end.await.unwrap_or_else(|error| panic!("the task of {lane_id}: {error}")));
    }
    println!("limits: checkpoint {CHECKPOINT:?}, lane end {LANE_END:?}");
    for (lane_id, end, end_took, checkpoint, took) in &results {
        println!("{lane_id}: end {end_took:?} ({}), checkpoint {:?} ({}), together {took:?}",
            if end.is_ok() { "stored" } else { "failed" }, *took - *end_took,
            if checkpoint.is_ok() { "stored" } else { "failed" });
    }

    let (mut ended, mut times) = (Vec::new(), Vec::new());
    for (lane_id, end, end_took, checkpoint, took) in results {
        ended.push(end.unwrap_or_else(|error| panic!("{lane_id} ends: {error}")));
        checkpoint.unwrap_or_else(|error| panic!("{lane_id} gets its checkpoint: {error}"));
        times.push((lane_id, took - end_took, took));
    }
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await.expect("recover the run");
    assert_eq!(recovered.replay.messages, vec![message]);
    let lanes = recovered.replay.lanes.into_iter().filter(|lane| lane.inner.lane_id != posture.lane_id).collect();
    assert_eq!(in_lane_order(lanes), in_lane_order(ended), "every end is stored and read again");
    for (lane_id, checkpoint_took, took) in times {
        assert!(checkpoint_took < CHECKPOINT, "{lane_id}: checkpoint {checkpoint_took:?}, limit {CHECKPOINT:?}");
        assert!(took < LANE_END, "{lane_id}: end and checkpoint {took:?}, limit {LANE_END:?}");
    }
    harness.cleanup().await;
}

/// Red when a checkpoint is stored although a message of the run is no JSON or may not be read, so that an older
/// message would stand as the last one, or although the lane names no task board.
#[tokio::test]
async fn a_run_with_an_unreadable_message_gets_no_new_checkpoint_and_keeps_the_older_one() {
    use handshake_core::storage::surreal::TestModelLaneField::RecordJson;
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    let harness = Harness::create("captured-unreadable").await;
    let posture = harness.posture("captured-unreadable").await;
    let run_id = posture.run_id.as_str();
    let (run, source) = harness.posture_run(&posture).await;
    harness.create_record(harness.store.record_message(message_between(&posture, &posture.lane_id, None, "readable")))
        .await.expect("message without a document");
    let bound = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("bound message");
    assert!(bound.crdt_authority_binding.is_some());
    let older = harness.capture(run_id, &posture.lane_id).await.expect("checkpoint while every message is readable");
    assert_eq!(older.last_message_id.as_ref(), Some(&bound.message_id));
    harness.launch(&run, &source, "lane-second", &ModelId::new_v7()).await;
    let assert_refused = async |case: &str| {
        let refused = harness.capture(run_id, "lane-second").await.expect_err(case);
        assert_eq!(stored_counts(&harness.storage, "recovery_checkpoint").await, (1, 1), "{case}");
        assert_eq!(harness.capture(run_id, &posture.lane_id).await.expect("the older checkpoint"), older, "{case}");
        refused
    };

    let record = harness.storage.test_swap_model_lane_field(RecordJson, "message", &bound.message_id, "no JSON")
        .await.expect("damage the message as the store owner");
    let refused = assert_refused("a message that is no JSON").await;
    assert!(matches!(&refused, ModelLaneError::IntegrityViolation(reason) if reason.contains(run_id)), "{refused:?}");
    harness.storage.test_swap_model_lane_field(RecordJson, "message", &bound.message_id, &record)
        .await.expect("restore the message");

    let lane = harness.storage.test_rewrite_model_lane_record("lane", "lane-second",
        |lane| lane["task_board_id"] = serde_json::Value::Null).await.expect("take the task board off the lane");
    let refused = assert_refused("a lane without a task board").await;
    assert!(matches!(&refused, ModelLaneError::InvalidInput(reason) if reason.contains("task_board_id")), "{refused:?}");
    harness.storage.test_rewrite_model_lane_record("lane", "lane-second", |changed| *changed = lane)
        .await.expect("restore the lane");

    harness.revoke_document_read().await;
    let refused = assert_refused("a message that the caller may not read").await;
    assert!(matches!(&refused, ModelLaneError::AuthorityDenied(reason) if reason.contains(run_id)), "{refused:?}");
    harness.cleanup().await;
}

/// The checkpoint names the first receipt of a lane as its last number. Then both lanes end and a third is stored. The
/// two lanes stay, with their endings, and the third is no part of the checkpointed run.
#[tokio::test]
async fn a_lane_that_ends_after_the_checkpoint_stays_and_a_later_lane_does_not_join() {
    let harness = Harness::create("ended-after-checkpoint").await;
    let posture = harness.posture("ended-after-checkpoint").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let (run, source) = harness.posture_run(&posture).await;
    let last = harness.launch(&run, &source, "lane-last", &ModelId::new_v7()).await;
    let mut input = checkpoint(&posture, &message, "checkpoint-before-endings");
    input.last_event_ledger_seq = harness.head(&posture.run_id).await;
    assert_eq!(input.last_event_ledger_seq, last.event_ledger_seq);
    harness.create_record(harness.store.record_recovery_checkpoint(input)).await.expect("checkpoint of two live lanes");

    let ended = in_lane_order(vec![harness.end_lane("lane-last", ModelLaneStatus::Failed).await,
        harness.end_lane(&posture.lane_id, ModelLaneStatus::Cancelled).await]);
    harness.launch(&run, &source, "lane-later", &ModelId::new_v7()).await;
    let recovered = harness.recover(harness.store.recover_run_after_restart(&posture.run_id)).await.expect("recover the run");
    assert_eq!(in_lane_order(recovered.replay.lanes), ended);
    assert_eq!(recovered.replay.messages, vec![message]);
    harness.cleanup().await;
}

/// The run plans two lanes and stores one, which sends no message. The lane that was never stored refuses nothing. A
/// changed first receipt, a changed ending and a changed predecessor of the ending each refuse both reads.
#[tokio::test]
async fn a_lane_that_differs_from_its_receipt_refuses_recovery_and_replay_and_a_planned_lane_does_not() {
    let harness = Harness::create("lane-differs").await;
    let posture = harness.posture("lane-differs").await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    let (source_run, source) = harness.posture_run(&posture).await;
    let run = harness.second_run(&source_run, "lane-differs-silent", &["lane-silent", "lane-never-stored"]).await;
    let first = harness.launch(&run, &source, "lane-silent", &ModelId::new_v7()).await;
    let mut input = checkpoint(&posture, &message, "checkpoint-lane-differs");
    input.run_id = run.run_id.clone();
    input.lane_id = None;
    input.event_ledger_stream_id = run.event_ledger_stream_id.clone();
    input.idempotency_scope = format!("recovery:{}:checkpoint-lane-differs", run.run_id);
    input.last_event_ledger_seq = harness.head(&run.run_id).await;
    input.last_message_id = None;
    input.open_payload_refs.clear();
    harness.create_record(harness.store.record_recovery_checkpoint(input)).await.expect("checkpoint");

    let assert_returned = async |lane: &ModelLaneRecord| {
        let recovered = harness.recover(harness.store.recover_run_after_restart(&run.run_id)).await.expect("recover the run");
        assert_eq!(recovered.replay.lanes, vec![lane.clone()]);
        let replay = harness.read(harness.store.replay_run(&run.run_id)).await.expect("read the run");
        assert_eq!(replay.lanes, vec![lane.clone()]);
    };
    let assert_refused = async |case: &str, event_id: &str| {
        let events = ledger_rows_of(&harness.storage, "recovery_event").await;
        let hash = harness.set_payload_hash(event_id, &"0".repeat(64)).await;
        let recovery = harness.recover(harness.store.recover_run_after_restart(&run.run_id)).await.map(|_| ());
        let replay = harness.read(harness.store.replay_run(&run.run_id)).await.map(|_| ());
        harness.set_payload_hash(event_id, &hash).await;
        for (reader, answer) in [("recovery", recovery), ("replay", replay)] {
            let error = answer.expect_err(case).to_string();
            assert!(error.contains("a recorded lane of this run is missing or differs from its receipt"),
                "{case}, {reader}: {error}");
        }
        assert_eq!(ledger_rows_of(&harness.storage, "recovery_event").await, events, "{case}: nothing is stored");
    };
    assert_returned(&first).await;
    assert_refused("a changed first receipt", &first.event_ledger_event_id).await;
    assert_returned(&first).await;
    let ended = harness.end_lane("lane-silent", ModelLaneStatus::Failed).await;
    assert_returned(&ended).await;
    assert_refused("a changed ending", &ended.event_ledger_event_id).await;
    assert_refused("a changed predecessor", &first.event_ledger_event_id).await;
    assert_returned(&ended).await;
    harness.cleanup().await;
}

/// The comparison sees that a receipt exists, also a replaced or changed one, but never its body. The same statement
/// without the flags shows the body, also of a replaced or changed receipt, so it is the flags that hide it.
#[tokio::test]
async fn the_lane_comparison_reads_every_lane_receipt_without_its_body() {
    let harness = Harness::create("lane-receipt-bodies").await;
    let posture = harness.posture("lane-receipt-bodies").await;
    let (run, source) = harness.posture_run(&posture).await;
    let first = harness.launch(&run, &source, "lane-bodies", &ModelId::new_v7()).await;
    let ended = harness.end_lane("lane-bodies", ModelLaneStatus::Completed).await;
    let read = async |masked: bool, event_id: &str| {
        let rows = harness.read(harness.store.test_lane_receipt_bodies(&run.run_id, masked)).await.expect("read lane receipts");
        rows.into_iter().find(|row| row["event_id"].as_str() == Some(event_id))
    };
    let assert_masked = async |event_id: &str, case: &str| {
        let row = read(true, event_id).await.unwrap_or_else(|| panic!("{case}: the receipt is seen"));
        for field in ["payload_hash", "payload", "event_payload_json"] {
            assert!(row[field].is_null(), "{case}: {field} is hidden");
        }
    };
    let assert_body = async |event_id: &str| {
        let row = read(false, event_id).await.expect("the receipt is readable without the flags");
        assert_eq!(row["payload_hash"].as_str().map(str::len), Some(64));
        assert!(row["payload"].is_object());
        assert!(row["event_payload_json"].as_str().is_some_and(|body| body.contains("lane-bodies")));
    };

    assert_body(&ended.event_ledger_event_id).await;
    assert_body(&first.event_ledger_event_id).await;
    assert_masked(&ended.event_ledger_event_id, "the ending").await;
    assert_masked(&first.event_ledger_event_id, "the replaced receipt").await;
    let hash = harness.set_payload_hash(&ended.event_ledger_event_id, &"0".repeat(64)).await;
    let changed = read(false, &ended.event_ledger_event_id).await.expect("the changed receipt is readable without the flags");
    assert_eq!(changed["payload_hash"], "0".repeat(64), "the reader sees the changed hash");
    assert_masked(&ended.event_ledger_event_id, "the changed ending").await;
    harness.set_payload_hash(&ended.event_ledger_event_id, &hash).await;
    assert_body(&ended.event_ledger_event_id).await;

    for masked in [true, false] {
        assert!(harness.create_record(harness.store.test_lane_receipt_bodies(&run.run_id, masked)).await.is_err(),
            "a write operation holds no fs.read");
        assert!(harness.recover(harness.store.test_lane_receipt_bodies(&run.run_id, masked)).await.is_err(),
            "a recovery operation holds no fs.read");
    }
    harness.cleanup().await;
}

/// Recovery and the checkpoint writer read the receipt of an ended lane only while they hold the fence of its own run,
/// and only while it is unchanged.
#[tokio::test]
async fn the_receipt_of_an_ended_lane_opens_only_under_the_fence_of_its_own_run() {
    let harness = Harness::create("ended-lane-fence").await;
    let posture = harness.posture("ended-lane-fence").await;
    let (run, source) = harness.posture_run(&posture).await;
    let other = harness.second_run(&run, "ended-lane-fence-other", &["lane-of-other-run"]).await;
    harness.launch(&run, &source, "lane-of-run", &ModelId::new_v7()).await;
    harness.launch(&other, &source, "lane-of-other-run", &ModelId::new_v7()).await;
    let ended = harness.end_lane("lane-of-run", ModelLaneStatus::Failed).await.event_ledger_event_id;
    let other_ended = harness.end_lane("lane-of-other-run", ModelLaneStatus::Failed).await.event_ledger_event_id;
    let visible = async |event_id: &str, run_id: &str, held: bool| [
        harness.recover(harness.store.test_recovery_receipt_visible(event_id, run_id, run_id, held))
            .await.expect("read under recovery"),
        harness.create_record(harness.store.test_checkpoint_receipt_visible(event_id, run_id, run_id, held))
            .await.expect("read as the checkpoint writer"),
    ];
    for (event_id, own, foreign) in [(&ended, &run.run_id, &other.run_id), (&other_ended, &other.run_id, &run.run_id)] {
        assert_eq!(visible(event_id, own, true).await, [1, 1], "{own}: its own run");
        assert_eq!(visible(event_id, foreign, true).await, [0, 0], "{own}: under the fence of {foreign}");
        assert_eq!(visible(event_id, own, false).await, [0, 0], "{own}: without a fence");
    }
    let hash = harness.set_payload_hash(&ended, &"0".repeat(64)).await;
    assert_eq!(visible(&ended, &run.run_id, true).await, [0, 0], "a changed ending");
    harness.set_payload_hash(&ended, &hash).await;
    assert_eq!(visible(&ended, &run.run_id, true).await, [1, 1]);
    harness.cleanup().await;
}

/// What one lane of the run of a posture writes: messages, a lease on itself and claims.
impl<I> Harness<I> {
    /// Starts the ended lane again: a new worker, the same launch, the next generation.
    async fn restart(&self, first: &ModelLaneRecord, planned_model: &ModelId) -> ModelLaneRecord {
        let mut lane = first.inner.clone();
        lane.restart_generation += 1;
        start_worker(&mut lane, planned_model, 2);
        let restarted = self.create_record(self.store.record_lane(lane)).await.expect("the lane is started again");
        assert_eq!(restarted.restart_generation, first.restart_generation + 1);
        assert_ne!(restarted.session_id, first.session_id);
        restarted
    }

    /// Stores a launch that failed before it had a process. Its first receipt already says that the lane has ended.
    async fn failed_start(&self, run: &NewModelLaneRun, source: &NewModelLane, lane_id: &str) -> ModelLaneRecord {
        let planned = ModelId::new_v7();
        let mut lane = source.clone();
        lane.lane_id = lane_id.into();
        lane.lane_span_id = format!("span-{lane_id}");
        start_worker(&mut lane, &planned, 1);
        lane.model_session_id = format!("failed-model-session:{planned}#1");
        lane.locus_binding.as_mut().expect("lane locus").model_session_id = lane.model_session_id.clone();
        let failure = format!("startup-failure://dexterity/{}/{lane_id}/factory_failed", run.run_id);
        lane.status = ModelLaneStatus::Failed;
        lane.recovery_state = ModelLaneRecoveryState::Reclaimable;
        lane.process_ownership_ref = None;
        lane.no_os_process_reason_ref = Some(format!("no-os-process://factory-create-failed/{lane_id}"));
        lane.reclaim_policy_ref = Some("reclaim-policy://failed-startup".into());
        lane.failstate_code = Some("factory_failed".into());
        lane.startup_failure_ref = Some(failure.clone());
        lane.last_runtime_status_ref = Some(failure);
        lane.reason_ref = Some(format!("reason://dexterity/{}/{lane_id}/factory_failed", run.run_id));
        self.create_record(self.store.record_lane(lane)).await.expect("store the failed start")
    }

    async fn on_document<T>(&self, future: impl std::future::Future<Output = ModelLaneResult<T>>)
        -> ModelLaneResult<T> {
        self.operation("fs.write", ResourceKind::RichDocument, &self.document_id, ResourceAction::Update)
            .await?.run_with_configured_registry(self.capabilities.clone(), future).await
    }

    async fn claim(&self, claim: NewModelLaneCrdtLease, kind: KnowledgeLeaseScopeKind)
        -> ModelLaneResult<ModelLaneCrdtLeaseClaimOutcome> {
        let workspace = self.scope.workspace.as_ref().expect("workspace").as_str().to_owned();
        match kind {
            KnowledgeLeaseScopeKind::Document => self.on_document(self.store.claim_crdt_lease(claim)).await,
            KnowledgeLeaseScopeKind::Workspace =>
                self.create_record(self.store.claim_crdt_lease_for_scope(claim, kind, workspace)).await,
            _ => self.create_record(
                self.store.claim_crdt_lease_for_scope(claim, kind, "index-run-of-a-lane".into())).await,
        }
    }

    async fn renew(&self, lease_id: &str, key: &str) -> ModelLaneResult<Option<ModelLaneCrdtLeaseRecord>> {
        self.on_document(self.store.renew_crdt_lease(
            lease_id, KnowledgeLeaseScopeKind::Document, &self.document_id, 3600, key)).await
    }

    async fn release(&self, lease_id: &str) -> ModelLaneCrdtLeaseRecord {
        let released = self.on_document(self.store.release_crdt_lease(
            lease_id, KnowledgeLeaseScopeKind::Document, &self.document_id, &format!("release-{lease_id}")))
            .await.unwrap_or_else(|error| panic!("{lease_id} is given up: {error}")).expect("a stored lease");
        assert!(released.released_at_utc.is_some(), "{lease_id}");
        released
    }

    /// The numbers of stored lane records, leases on documents, proposals and receipts.
    async fn written(&self) -> [u64; 4] {
        let inspector = self.storage.test_inspector();
        let mut counts = [0; 4];
        for (count, table) in counts.iter_mut().zip(["model_lane_authority", "knowledge_crdt_agent_lane_leases",
            "knowledge_crdt_ai_edit_proposals", "kernel_event_ledger"]) {
            let table = inspector.table_selector(table).await.expect("cataloged table");
            *count = inspector.row_count(&table, handshake_core::storage::surreal::RowFilter::All)
                .await.expect("count the rows");
        }
        counts
    }
}

fn message_between(posture: &SurrealAdmissibleCrdtPosture, from: &str, to: Option<&str>, label: &str)
    -> NewModelLaneMessage {
    let (mut message, _) = ordinary_payload_case(posture, label);
    message.from_lane_id = from.into();
    if let Some(to) = to {
        message.to_lane = ModelLaneTarget::Lane(to.into());
    }
    message
}

fn lease_of(posture: &SurrealAdmissibleCrdtPosture, lane: &ModelLaneRecord, lease_id: &str) -> NewModelLaneLease {
    let mut input = lease(posture, lease_id, "2099-09-01T00:00:00Z");
    input.lane_id = Some(lane.lane_id.clone());
    input.scope_ref = format!("model-lane://{}/{}", lane.run_id, lane.lane_id);
    input.holder_session_id = lane.session_id.clone();
    input
}

fn claim_of(posture: &SurrealAdmissibleCrdtPosture, lane: &ModelLaneRecord, lease_id: &str, ttl_seconds: i64)
    -> NewModelLaneCrdtLease {
    NewModelLaneCrdtLease {
        lease_id: lease_id.into(),
        lane_id: lane.lane_id.clone(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: lane.session_id.clone(),
        correlation_id: posture.trace_id.clone(),
        ttl_seconds,
        kernel_task_run_id: lane.run_id.clone(),
        idempotency_key: format!("claim-{lease_id}"),
    }
}

#[track_caller]
fn claimed(outcome: ModelLaneResult<ModelLaneCrdtLeaseClaimOutcome>) -> ModelLaneCrdtLeaseRecord {
    match outcome {
        Ok(ModelLaneCrdtLeaseClaimOutcome::Claimed(lease)) => lease,
        other => panic!("a new claim: {other:?}"),
    }
}

#[track_caller]
fn assert_refused<T: std::fmt::Debug>(outcome: ModelLaneResult<T>, reason: &str, case: &str) {
    let error = outcome.expect_err(case).to_string();
    assert!(error.contains(reason), "{case}: {error}");
}

/// A lane fails and is started again. Its new generation sends and gets messages, takes a lease on itself, claims the
/// document and renews that claim, writes a message that changes the document, and claims the workspace and an index run.
#[tokio::test]
async fn a_restarted_lane_sends_messages_and_takes_leases_and_claims_again() {
    use handshake_core::kernel::crdt::actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1};
    use handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID;
    use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneCrdtUpdateAppendOutcome, NewModelLaneCrdtUpdate};
    let harness = Harness::create("lane-runs-again").await;
    let posture = harness.posture("lane-runs-again").await;
    harness.release(&posture.lease.lease_id).await;
    let (run, source) = harness.posture_run(&posture).await;
    let planned = ModelId::new_v7();
    let first = harness.launch(&run, &source, "lane-again", &planned).await;
    harness.end_lane("lane-again", ModelLaneStatus::Failed).await;
    let lane = harness.restart(&first, &planned).await;

    for message in [
        message_between(&posture, &lane.lane_id, None, "from-the-restarted-lane"),
        message_between(&posture, &posture.lane_id, Some(&lane.lane_id), "to-the-restarted-lane"),
    ] {
        let case = message.message_id.clone();
        let stored = harness.create_record(harness.store.record_message(message.clone())).await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(stored.inner, message);
        let repeated = harness.create_record(harness.store.record_message(message)).await;
        assert_eq!(repeated.unwrap_or_else(|error| panic!("{case}, repeated: {error}")), stored);
    }

    let on_itself = lease_of(&posture, &lane, "lease-again");
    let stored = harness.create_record(harness.store.record_lane_lease(on_itself.clone())).await.expect("lease on itself");
    let repeated = harness.create_record(harness.store.record_lane_lease(on_itself)).await;
    assert_eq!(repeated.expect("the repeated lease on itself"), stored);

    let document = claim_of(&posture, &lane, "claim-again", 3600);
    let lease = claimed(harness.claim(document.clone(), KnowledgeLeaseScopeKind::Document).await);
    assert_eq!((&lease.lane_id, &lease.session_id), (&lane.lane_id, &lane.session_id));
    let renewed = harness.renew("claim-again", "renew-claim-again").await.expect("renew the claim").expect("a stored lease");
    assert_eq!(renewed.renewal_count, 1);
    match harness.claim(document, KnowledgeLeaseScopeKind::Document).await {
        Ok(ModelLaneCrdtLeaseClaimOutcome::AlreadyClaimed(repeated)) => assert_eq!(repeated, renewed),
        other => panic!("the repeated claim returns the stored lease: {other:?}"),
    }

    // A change of the document by the new worker, and the message that names it.
    let workspace = harness.scope.workspace.as_ref().expect("workspace").as_str();
    let actor = KnowledgeActorIdV1::parse(&posture.actor_id).expect("canonical CRDT actor");
    let site = derive_knowledge_site_id(workspace, &posture.crdt_document_id, &actor);
    let mut vector = KnowledgeStateVectorV1::parse(&posture.update.state_vector_after).expect("state vector");
    let before = vector.encode();
    vector.increment(&site.site_id);
    let update = match harness.on_document(harness.store.append_crdt_update(NewModelLaneCrdtUpdate {
        schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        update_id: "update-again".into(),
        update_seq: 3,
        update_bytes: posture.next_yjs_update_bytes("[again]").expect("the next Yjs update"),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: lane.session_id.clone(),
        trace_id: posture.trace_id.clone(),
        state_vector_before: before,
        state_vector_after: vector.encode(),
        replay_order_key: "0003-again".into(),
        dependency_update_ids: vec![posture.update.update_id.clone()],
        site_id: site.site_id,
        kernel_task_run_id: run.run_id.clone(),
        idempotency_key: "update-again".into(),
    })).await.expect("append the update of the restarted lane") {
        ModelLaneCrdtUpdateAppendOutcome::Stored(update) => update,
        other => panic!("a new update: {other:?}"),
    };
    let mut change = message_between(&posture, &lane.lane_id, None, "change-again");
    change.crdt_base_snapshot_ref = posture.message.crdt_base_snapshot_ref.clone();
    change.crdt_update_ref = Some(update.update_bytes_ref.clone());
    change.crdt_state_vector = Some(update.state_vector_after.clone());
    let stored = harness.create_record(harness.store.record_message(change.clone())).await
        .expect("the message with the change of the document");
    let binding = stored.crdt_authority_binding.as_ref().expect("the message is bound to the change");
    assert_eq!((&binding.lane_id, &binding.lane_session_id, &binding.lease_id),
        (&lane.lane_id, &lane.session_id, &lease.lease_id));
    let repeated = harness.create_record(harness.store.record_message(change)).await;
    assert_eq!(repeated.expect("the repeated change"), stored);

    // Last, because a claim on the workspace covers the document as well, and a change needs exactly one lease.
    for (kind, lease_id) in [(KnowledgeLeaseScopeKind::Workspace, "claim-workspace"),
        (KnowledgeLeaseScopeKind::IndexRun, "claim-index-run")] {
        let lease = claimed(harness.claim(claim_of(&posture, &lane, lease_id, 3600), kind).await);
        assert_eq!((&lease.session_id, lease.scope_kind.as_str()), (&lane.session_id, kind.as_str()));
    }
    harness.cleanup().await;
}

/// Lanes that completed, failed, were cancelled or never started take no new message, lease or claim, and nothing is
/// stored. What a lane stored before its end is still the answer to the same request.
#[tokio::test]
async fn an_ended_lane_takes_no_message_lease_or_claim_and_answers_its_earlier_requests() {
    let harness = Harness::create("lane-has-ended").await;
    let posture = harness.posture("lane-has-ended").await;
    let (run, source) = harness.posture_run(&posture).await;
    let message = harness.create_record(harness.store.record_message(posture.message.clone())).await.expect("message");
    assert!(message.crdt_authority_binding.is_some());
    let live = harness.launch(&run, &source, "lane-live", &ModelId::new_v7()).await;
    let first = harness.read(harness.store.replay_run(&run.run_id)).await.expect("read the run").lanes.into_iter()
        .find(|lane| lane.lane_id == posture.lane_id).expect("the lane of the posture");
    let on_itself = lease_of(&posture, &first, "lease-before-the-end");
    let lane_lease = harness.create_record(harness.store.record_lane_lease(on_itself.clone())).await.expect("lane lease");

    let mut ended = vec![harness.end_lane(&posture.lane_id, ModelLaneStatus::Completed).await];
    for (lane_id, status) in [("lane-failed", ModelLaneStatus::Failed), ("lane-cancelled", ModelLaneStatus::Cancelled)] {
        harness.launch(&run, &source, lane_id, &ModelId::new_v7()).await;
        ended.push(harness.end_lane(lane_id, status).await);
    }
    ended.push(harness.failed_start(&run, &source, "lane-never-started").await);
    let written = harness.written().await;

    let repeated = harness.create_record(harness.store.record_message(posture.message.clone())).await;
    assert_eq!(repeated.expect("the repeated message of the completed lane"), message);
    let repeated = harness.create_record(harness.store.record_lane_lease(on_itself)).await;
    assert_eq!(repeated.expect("the repeated lane lease of the completed lane"), lane_lease);
    match harness.claim(claim_of(&posture, &first, &posture.lease.lease_id, 3600), KnowledgeLeaseScopeKind::Document).await {
        Ok(ModelLaneCrdtLeaseClaimOutcome::AlreadyClaimed(lease)) => assert_eq!(lease, posture.lease),
        other => panic!("the repeated claim of the completed lane: {other:?}"),
    }

    for lane in &ended {
        let (id, status) = (lane.lane_id.as_str(), lane.status.as_str());
        for (from, to, direction) in [(id, None, "source"), (live.lane_id.as_str(), Some(id), "target")] {
            let late = message_between(&posture, from, to, &format!("late-{direction}-{id}"));
            assert_refused(harness.create_record(harness.store.record_message(late)).await,
                &format!("cannot append ModelLaneMessage for terminal {direction} lane {id} ({status})"),
                &format!("{id}: message, {direction}"));
        }
        assert_refused(
            harness.create_record(harness.store.record_lane_lease(lease_of(&posture, lane, &format!("late-{id}")))).await,
            &format!("lane {id} has ended and takes no new lease"), &format!("{id}: lane lease"));
        for kind in [KnowledgeLeaseScopeKind::Document, KnowledgeLeaseScopeKind::Workspace,
            KnowledgeLeaseScopeKind::IndexRun] {
            let late = claim_of(&posture, lane, &format!("late-{}-{id}", kind.as_str()), 3600);
            assert_refused(harness.claim(late, kind).await, "CRDT lease source lane has ended",
                &format!("{id}: claim of {}", kind.as_str()));
        }
    }
    assert_refused(harness.renew(&posture.lease.lease_id, "late-renewal").await,
        "lease transition source lane has ended", "renewal by the completed lane");
    assert_eq!(harness.written().await, written, "nothing is stored after the ends");
    harness.cleanup().await;
}

/// A lease from before the end is not renewed, neither by the ended lane nor by its next generation, and holds the
/// document until the login that claimed it gives it up. Another login of the same person cannot do that. The next
/// generation claims its own lease, and that one ends by its time.
#[tokio::test]
async fn a_lease_from_before_the_end_is_only_given_up_or_expires_and_only_by_its_own_login() {
    let harness = Harness::create("lease-before-end").await;
    let posture = harness.posture("lease-before-end").await;
    harness.release(&posture.lease.lease_id).await;
    let (run, source) = harness.posture_run(&posture).await;
    let planned = ModelId::new_v7();
    let first = harness.launch(&run, &source, "lane-again", &planned).await;
    let old_claim = claim_of(&posture, &first, "lease-old", 3600);
    let old = claimed(harness.claim(old_claim.clone(), KnowledgeLeaseScopeKind::Document).await);
    harness.end_lane("lane-again", ModelLaneStatus::Failed).await;
    assert_refused(harness.renew("lease-old", "renew-after-end").await,
        "lease transition source lane has ended", "renewal by the ended lane");
    let again = harness.restart(&first, &planned).await;
    assert_refused(harness.renew("lease-old", "renew-after-restart").await,
        "lease transition source lane/session identity differs", "renewal after the restart");
    let new_claim = claim_of(&posture, &again, "lease-new", 3);
    match harness.claim(new_claim.clone(), KnowledgeLeaseScopeKind::Document).await {
        Ok(ModelLaneCrdtLeaseClaimOutcome::ScopeHeld(holder)) => assert_eq!(holder, old),
        other => panic!("the old lease still holds the document: {other:?}"),
    }

    let owner = &harness.fixture.as_ref().expect("live owner fixture").identity;
    let session = harness.storage.issue_authenticated_session(&owner.account_id, &owner.principal_id,
        &owner.access_space_id, Some(&owner.channel_binding_hash), std::time::Duration::from_secs(3600))
        .await.expect("second login of the owner");
    let mut identity = owner.clone();
    identity.scope = owner.scope.clone().with_session(AuthenticatedSessionRef::from_uuid(
        uuid::Uuid::parse_str(&session.session_id).expect("session UUID")));
    identity.exact = ExactResourceScopeAttribution::try_from_resource_scope(&identity.scope).expect("complete scope");
    identity.session_id = session.session_id;
    identity.session_token = session.token;
    let other = AuthenticatedModelLaneFixture::attach(identity, &harness.storage).await.expect("attach the second login");
    let on_document = other.document_update(&harness.document_id).await.expect("the second login may change the document");
    let (store, document) = (other.store(), KnowledgeLeaseScopeKind::Document);
    let written = harness.written().await;
    assert_refused(on_document.run_with_configured_registry(other.capabilities.clone(),
        store.release_crdt_lease("lease-old", document, &harness.document_id, "foreign-release")).await,
        "lease transition source is unavailable in exact scope", "release by another login");
    assert_refused(on_document.run_with_configured_registry(other.capabilities.clone(),
        store.expire_crdt_lease("lease-old", document, &harness.document_id, "foreign-expiry")).await,
        "lease transition source is unavailable in exact scope", "expiry by another login");
    assert_eq!(harness.written().await, written, "the other login stores nothing");
    match harness.claim(old_claim, document).await {
        Ok(ModelLaneCrdtLeaseClaimOutcome::AlreadyClaimed(lease)) => assert_eq!(lease, old, "the lease is unchanged"),
        outcome => panic!("the repeated claim from before the end: {outcome:?}"),
    }

    harness.release("lease-old").await;
    let new = claimed(harness.claim(new_claim, document).await);
    assert_eq!(new.session_id, again.session_id);
    harness.end_lane("lane-again", ModelLaneStatus::Cancelled).await;
    if let Ok(remaining) = (new.expires_at_utc - Utc::now()).to_std() {
        tokio::time::sleep(remaining + std::time::Duration::from_millis(50)).await;
    }
    let expired = harness.on_document(harness.store.expire_crdt_lease(
        "lease-new", document, &harness.document_id, "expire-lease-new")).await
        .expect("the lease of an ended lane expires").expect("a stored lease");
    assert_ne!(expired.last_transition_event_id, new.last_transition_event_id);
    assert_eq!(expired.released_at_utc, None);
    let next = harness.launch(&run, &source, "lane-next", &ModelId::new_v7()).await;
    claimed(harness.claim(claim_of(&posture, &next, "lease-next", 3600), document).await);
    drop((store, on_document, other));
    harness.cleanup().await;
}

/// A lane that has ended records no proposal for a change of the document, also not with a lease that it still holds. Its
/// next generation does, with its own lease. The reviewer approves that proposal, its change is applied, a message of the
/// lane names it, and it is promoted.
#[tokio::test]
async fn a_restarted_lane_records_a_proposal_that_is_approved_applied_sent_and_promoted() {
    use handshake_core::kernel::crdt::actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1};
    use handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID;
    use handshake_core::kernel::crdt::snapshot::CRDT_SNAPSHOT_RECORD_SCHEMA_ID;
    use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneCrdtProposalDecision, ModelLaneCrdtUpdateAppendOutcome, NewModelLaneCrdtProposal,
        NewModelLaneCrdtSnapshot, NewModelLaneCrdtUpdate,
    };
    use yrs::updates::decoder::Decode;
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Update};
    let harness = Harness::create("proposal-again").await;
    let posture = harness.posture("proposal-again").await;
    harness.release(&posture.lease.lease_id).await;
    let (run, source) = harness.posture_run(&posture).await;
    let workspace = harness.scope.workspace.as_ref().expect("workspace").as_str();
    let actor = KnowledgeActorIdV1::parse(&posture.actor_id).expect("canonical CRDT actor");
    let site = derive_knowledge_site_id(workspace, &posture.crdt_document_id, &actor);

    // A proposal needs one snapshot of the document at its base: the base text of the posture and its one change.
    let state = Doc::with_client_id(u64::from(site.yjs_client_id));
    let text = state.get_or_insert_text("mt018-shared-document");
    text.insert(&mut state.transact_mut(), 0, "[proposal-again-base]");
    let change = Update::decode_v1(&posture.yjs_update_bytes).expect("stored Yjs update");
    state.transact_mut().apply_update(change).expect("apply the stored Yjs update");
    let snapshot_bytes = state.transact().encode_state_as_update_v1(&StateVector::default());
    let snapshot = harness.on_document(harness.store.append_crdt_snapshot(NewModelLaneCrdtSnapshot {
        schema_id: CRDT_SNAPSHOT_RECORD_SCHEMA_ID.into(),
        snapshot_id: "snapshot-of-the-base".into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        covered_update_seq: 2,
        state_vector: posture.update.state_vector_after.clone(),
        snapshot_bytes,
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        promotion_evidence_update_ids: vec![posture.update.update_id.clone()],
        session_id: posture.session_id.clone(),
        kernel_task_run_id: run.run_id.clone(),
        idempotency_key: "snapshot-of-the-base".into(),
    })).await.expect("snapshot at the base of the proposals");
    let proposal_of = |lane: &ModelLaneRecord, lease_id: &str, proposal_id: &str| NewModelLaneCrdtProposal {
        proposal_id: proposal_id.into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        base_update_seq: 2,
        base_state_vector: posture.update.state_vector_after.clone(),
        proposed_diff: json!({"op": "append_text", "path": ["mt018-shared-document"], "value": "[again]"}),
        source_span_citations: vec![format!("span://{proposal_id}/source")],
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: lane.session_id.clone(),
        correlation_id: posture.trace_id.clone(),
        lease_id: lease_id.into(),
        kernel_task_run_id: run.run_id.clone(),
        idempotency_key: format!("record-{proposal_id}"),
    };

    let planned = ModelId::new_v7();
    let first = harness.launch(&run, &source, "lane-again", &planned).await;
    claimed(harness.claim(claim_of(&posture, &first, "lease-old", 3600), KnowledgeLeaseScopeKind::Document).await);
    harness.end_lane("lane-again", ModelLaneStatus::Failed).await;
    let written = harness.written().await;
    let late = harness.on_document(harness.store.record_crdt_proposal(proposal_of(&first, "lease-old", "late"))).await;
    assert!(late.is_err(), "an ended lane records no proposal: {late:?}");
    assert_eq!(harness.written().await, written, "nothing is stored for the ended lane");
    let lane = harness.restart(&first, &planned).await;
    let written = harness.written().await;
    let late = harness.on_document(harness.store.record_crdt_proposal(proposal_of(&first, "lease-old", "late"))).await;
    assert!(late.is_err(), "the lease from before the restart carries no proposal: {late:?}");
    assert_eq!(harness.written().await, written, "nothing is stored for the earlier generation");

    harness.release("lease-old").await;
    claimed(harness.claim(claim_of(&posture, &lane, "lease-again", 3600), KnowledgeLeaseScopeKind::Document).await);
    let input = proposal_of(&lane, "lease-again", "proposal-again");
    let recorded = harness.on_document(harness.store.record_crdt_proposal(input.clone())).await
        .expect("the restarted lane records a proposal");
    assert_eq!((recorded.review_state.as_str(), &recorded.session_id), ("proposed", &lane.session_id));
    let written = harness.written().await;
    let repeated = harness.on_document(harness.store.record_crdt_proposal(input)).await;
    assert_eq!(repeated.expect("the repeated proposal"), recorded);
    assert_eq!(harness.written().await, written, "the repeated proposal stores nothing");

    let (reviewer, review_session) = harness.on_document(harness.store.authenticated_crdt_proposal_reviewer()).await
        .expect("authenticated reviewer");
    let approved = harness.on_document(harness.store.decide_crdt_proposal("proposal-again",
        ModelLaneCrdtProposalDecision::Approved, &reviewer, Some("reviewed".into()), &run.run_id, &review_session,
        "approve-again")).await.expect("approve the proposal").expect("a stored proposal");
    assert_eq!(approved.review_state, "approved");

    let mut vector = KnowledgeStateVectorV1::parse(&posture.update.state_vector_after).expect("state vector");
    let before = vector.encode();
    vector.increment(&site.site_id);
    let update = match harness.on_document(harness.store.append_crdt_update(NewModelLaneCrdtUpdate {
        schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        update_id: "update-again".into(),
        update_seq: 3,
        update_bytes: posture.next_yjs_update_bytes("[again]").expect("the approved Yjs update"),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: lane.session_id.clone(),
        trace_id: posture.trace_id.clone(),
        state_vector_before: before,
        state_vector_after: vector.encode(),
        replay_order_key: "0003-again".into(),
        dependency_update_ids: vec![posture.update.update_id.clone()],
        site_id: site.site_id.clone(),
        kernel_task_run_id: run.run_id.clone(),
        idempotency_key: "update-again".into(),
    })).await.expect("append the approved change") {
        ModelLaneCrdtUpdateAppendOutcome::Stored(update) => update,
        other => panic!("a new update: {other:?}"),
    };
    let applied = harness.on_document(harness.store.bind_crdt_proposal_update(
        "proposal-again", &update.update_id, &run.run_id, "apply-again")).await
        .expect("apply the proposal").expect("a stored proposal");
    assert_eq!(applied.applied_update_id.as_deref(), Some("update-again"));

    let mut message = posture.message.clone();
    message.message_id = "message-of-the-proposal".into();
    message.message_span_id = "span-message-of-the-proposal".into();
    message.idempotency_key = "message-of-the-proposal".into();
    message.replay_order_key = "0004-again".into();
    message.promotion_gate_ref = Some("promotion-gate://model-lane-message/message-of-the-proposal".into());
    message.from_lane_id = lane.lane_id.clone();
    message.crdt_base_snapshot_ref = Some(snapshot.snapshot_bytes_ref.clone());
    message.crdt_update_ref = Some(update.update_bytes_ref.clone());
    message.crdt_state_vector = Some(update.state_vector_after.clone());
    message.crdt_proposal_ref = Some("crdt-proposal://proposal-again".into());
    let stored = harness.create_record(harness.store.record_message(message)).await
        .expect("the message names the proposal");
    let binding = stored.crdt_authority_binding.as_ref().expect("the message is bound to the change");
    assert_eq!((binding.lane_id.as_str(), &binding.lane_session_id, binding.lease_id.as_str()),
        ("lane-again", &lane.session_id, "lease-again"));

    // The document moves on before the promotion: one more change, written by the same client on top of the approved one.
    let approved_change = posture.next_yjs_update_bytes("[again]").expect("the approved Yjs update");
    state.transact_mut().apply_update(Update::decode_v1(&approved_change).expect("the approved Yjs update"))
        .expect("apply the approved Yjs update");
    let known = state.transact().state_vector();
    text.insert(&mut state.transact_mut(), 0, "[later]");
    let later_change = state.transact().encode_state_as_update_v1(&known);
    let before = vector.encode();
    vector.increment(&site.site_id);
    let later = harness.on_document(harness.store.append_crdt_update(NewModelLaneCrdtUpdate {
        schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        update_id: "update-later".into(),
        update_seq: 4,
        update_bytes: later_change,
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: lane.session_id.clone(),
        trace_id: posture.trace_id.clone(),
        state_vector_before: before,
        state_vector_after: vector.encode(),
        replay_order_key: "0004-later".into(),
        dependency_update_ids: vec![update.update_id.clone()],
        site_id: site.site_id.clone(),
        kernel_task_run_id: run.run_id.clone(),
        idempotency_key: "update-later".into(),
    })).await.expect("append the later change");
    assert!(matches!(later, ModelLaneCrdtUpdateAppendOutcome::Stored(_)), "a new update: {later:?}");
    let promote = || harness.on_document(harness.store.decide_crdt_proposal("proposal-again",
        ModelLaneCrdtProposalDecision::Promoted, &reviewer, Some("reviewed".into()), &run.run_id, &review_session,
        "promote-again"));
    let written = harness.written().await;
    let stale = promote().await.expect_err("the document has moved on").to_string();
    assert!(stale.contains("model-lane CRDT promotion applied head is stale"), "refused for another reason: {stale}");
    assert_eq!(harness.written().await, written, "the stale promotion stores nothing");

    // Without the later change the same request is stored. Only the database owner can take a change away.
    {
        let inspector = harness.storage.test_inspector();
        let updates = inspector.table_selector("kernel_crdt_updates").await.expect("cataloged table");
        let update_id = updates.field("update_id").expect("cataloged field");
        let rows = inspector.project(&updates, &[update_id.clone()], handshake_core::storage::surreal::RowFilter::FieldEquals {
            field: update_id, value: "update-later".into(),
        }).await.expect("find the later change");
        assert_eq!(rows.len(), 1);
        harness.storage.test_mutator().delete_row(&updates, rows[0].record_id.key_string().expect("string record key")).await
            .expect("take the later change away");
    }
    let promoted = promote().await.expect("promote the proposal").expect("a stored proposal");
    assert_eq!(promoted.review_state, "promoted");
    harness.cleanup().await;
}

/// The lane row says that the lane runs again. The receipt of that restart is changed as the owner of the database. As
/// long as it does not match, the lane takes no message, lease or claim.
#[tokio::test]
async fn a_changed_restart_receipt_does_not_make_a_lane_run_again() {
    let harness = Harness::create("restart-changed").await;
    let posture = harness.posture("restart-changed").await;
    harness.release(&posture.lease.lease_id).await;
    let (run, source) = harness.posture_run(&posture).await;
    let planned = ModelId::new_v7();
    let first = harness.launch(&run, &source, "lane-again", &planned).await;
    harness.end_lane("lane-again", ModelLaneStatus::Failed).await;
    let lane = harness.restart(&first, &planned).await;
    let work = async || {
        let message = message_between(&posture, &lane.lane_id, None, "of-the-restart");
        [
            ("message", harness.create_record(harness.store.record_message(message)).await.map(|_| ())),
            ("lane lease", harness.create_record(
                harness.store.record_lane_lease(lease_of(&posture, &lane, "lease-of-the-restart"))).await.map(|_| ())),
            ("claim", harness.claim(claim_of(&posture, &lane, "claim-of-the-restart", 3600),
                KnowledgeLeaseScopeKind::Document).await.map(|_| ())),
        ]
    };

    let written = harness.written().await;
    let hash = harness.set_payload_hash(&lane.event_ledger_event_id, &"0".repeat(64)).await;
    let refused = work().await;
    let after = harness.written().await;
    harness.set_payload_hash(&lane.event_ledger_event_id, &hash).await;
    for (write, outcome) in refused {
        assert!(outcome.is_err(), "{write} on a changed restart");
    }
    assert_eq!(after, written, "nothing is stored on a changed restart");
    for (write, outcome) in work().await {
        outcome.unwrap_or_else(|error| panic!("{write} on the restored restart: {error}"));
    }
    harness.cleanup().await;
}
