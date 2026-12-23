//! MT-018 production proposal lifecycle over one embedded SurrealDB scope.

mod surreal_test_store_support;
#[path = "model_lane_cloud_consent_scope_surreal_tests.rs"]
mod consent_scope;
#[path = "kernel_crdt_persistence_tests.rs"]
mod crdt_persistence;

use handshake_core::storage::surreal::{CrdtProposalLedgerTamper, SurrealStorage, SurrealStorageError};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneAuthority, ModelLaneCrdtLeaseClaimOutcome, ModelLaneCrdtLeaseRecord, ModelLaneCrdtProposalDecision,
    ModelLaneCrdtProposalRecord, ModelLaneCrdtTestCorruption, ModelLaneError,
    ModelLaneMessageKind, ModelLaneResult, ModelLaneStore, NewModelLaneContextBundleArtifactBinding,
    NewModelLaneCrdtLease, NewModelLaneCrdtProposal, NewModelLaneMessage,
};
use handshake_core::test_harness::crdt_workspace::{
    build_surreal_admissible_crdt_posture_authenticated, AuthenticatedModelLaneFixture,
    AuthenticatedModelLaneTestOperation, SurrealAdmissibleCrdtPosture,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use surreal_test_store_support::IsolatedSurrealTestStore;
use surrealdb::types::SurrealValue;

/// Every write runs signed in under its own current operation: a message under the Workspace Create, a
/// proposal and its decision under the Update of the document. A read without an operation runs as the
/// store owner, so it also sees a row that the table permissions hide.
struct Harness {
    isolated: IsolatedSurrealTestStore,
    storage: SurrealStorage,
    fixture: AuthenticatedModelLaneFixture,
    store: ModelLaneStore,
    create: AuthenticatedModelLaneTestOperation,
}

impl Harness {
    async fn create(label: &str) -> Self {
        let isolated = IsolatedSurrealTestStore::create()
            .await
            .expect("allocate exact MT-018 embedded scope");
        let storage = isolated.storage().clone();
        let fixture = AuthenticatedModelLaneFixture::create(&storage, label, &[])
            .await
            .expect("authenticated MT-018 fixture");
        let store = fixture.store();
        let create = fixture.workspace_create().await.expect("workspace Create");
        Self {
            isolated,
            storage,
            fixture,
            store,
            create,
        }
    }

    /// An admissible posture on a document of its own, with the Update operation of that document.
    async fn posture(&self, label: &str) -> (SurrealAdmissibleCrdtPosture, AuthenticatedModelLaneTestOperation) {
        let document = self.fixture.create_document(label).await.expect("canonical document");
        let update = self.fixture.document_update(&document).await.expect("document Update");
        let posture = build_surreal_admissible_crdt_posture_authenticated(
            &self.store,
            &self.fixture.identity.workspace_id,
            label,
            "model://local/mt018",
            &document,
            &self.create,
            &update,
        )
        .await
        .expect("build production-only admissible CRDT posture");
        (posture, update)
    }

    /// The signed-in reviewer decides under the document Update.
    async fn decide(
        &self,
        update: &AuthenticatedModelLaneTestOperation,
        proposal_id: &str,
        decision: ModelLaneCrdtProposalDecision,
        reason: &str,
        run_id: &str,
        idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        let (reviewer, session) = update
            .run(self.store.authenticated_crdt_proposal_reviewer())
            .await
            .expect("authenticated reviewer");
        update
            .run(self.store.decide_crdt_proposal(
                proposal_id,
                decision,
                &reviewer,
                Some(reason.into()),
                run_id,
                &session,
                idempotency_key,
            ))
            .await
    }

    /// `test_crdt_authority_counts` counts the CRDT receipts only. The requested and the accepted receipt
    /// of a promotion carry their own source component, so they are counted here.
    async fn promotion_receipts(&self) -> u64 {
        use handshake_core::storage::surreal::{RowFilter, ScalarValue};
        let inspector = self.storage.test_inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger table");
        inspector
            .row_count(&ledger, RowFilter::FieldEquals {
                field: ledger.field("aggregate_type").expect("ledger field"),
                value: ScalarValue::String("knowledge_ai_edit_promotion".into()),
            })
            .await
            .expect("count promotion receipts")
    }

    /// The stored message rows, their ledger receipts, the payload rows a message can bring with it and
    /// their ledger receipts. The inspector reads as the store owner, so no row is hidden.
    async fn message_state(&self) -> [Vec<String>; 4] {
        [
            self.stored_kind("model_lane_authority", "record_kind", "message", &["aggregate_id", "event_id", "record_json"]).await,
            self.stored_kind("kernel_event_ledger", "aggregate_type", "message", &["aggregate_id", "event_id", "payload_hash"]).await,
            self.stored_kind("model_lane_authority", "record_kind", "context_artifact", &["aggregate_id", "event_id", "record_json"]).await,
            self.stored_kind("kernel_event_ledger", "aggregate_type", "context_artifact", &["aggregate_id", "event_id", "payload_hash"]).await,
        ]
    }

    async fn stored_kind(&self, table: &str, selector: &str, kind: &str, fields: &[&str]) -> Vec<String> {
        use handshake_core::storage::surreal::{RowFilter, ScalarValue};
        let inspector = self.storage.test_inspector();
        let table = inspector.table_selector(table).await.expect("canonical table");
        let fields = fields.iter().map(|field| table.field(*field).expect("canonical field")).collect::<Vec<_>>();
        let filter = RowFilter::FieldEquals { field: table.field(selector).expect("canonical selector"),
            value: ScalarValue::String(kind.to_owned()) };
        let mut rows = inspector.project(&table, &fields, filter).await.expect("project the stored rows")
            .iter().map(|row| serde_json::to_string(row).expect("serialize the stored row")).collect::<Vec<_>>();
        rows.sort();
        rows
    }

    /// Closes every handle, opens the same store again and signs the same login in.
    async fn reopen(self) -> Self {
        let Self { mut isolated, storage, fixture, store, create } = self;
        let identity = fixture.identity.clone();
        drop((create, store, fixture, storage));
        isolated
            .reopen()
            .await
            .expect("reopen exact namespace/database");
        let storage = isolated.storage().clone();
        let fixture = AuthenticatedModelLaneFixture::attach(identity, &storage)
            .await
            .expect("attach the original login");
        let store = fixture.store();
        let create = fixture.workspace_create().await.expect("workspace Create after restart");
        Self { isolated, storage, fixture, store, create }
    }

    async fn cleanup(self) {
        let Self { mut isolated, storage, fixture, store, create } = self;
        drop((create, store, fixture, storage));
        isolated
            .cleanup()
            .await
            .expect("clean exact MT-018 embedded scope");
    }
}

#[tokio::test]
async fn mt018_proposal_kind_crdt_message_with_approved_applied_proposal_is_admitted() {
    let harness = Harness::create("positive-replay").await;
    let (posture, update) = harness.posture("positive-replay").await;

    assert_eq!(
        posture.approved_diff_sha256,
        sha256_hex(&posture.approved_diff_bytes)
    );
    assert_eq!(
        posture.yjs_update_sha256,
        sha256_hex(&posture.yjs_update_bytes)
    );
    assert_ne!(posture.approved_diff_sha256, posture.yjs_update_sha256);
    assert_eq!(
        posture.proposal.applied_update_id.as_deref(),
        Some(posture.update.update_id.as_str())
    );
    assert_eq!(
        posture.proposal.applied_update_sha256.as_deref(),
        Some(posture.approved_diff_sha256.as_str())
    );

    let stored = harness
        .create
        .run(harness.store.record_message(posture.message.clone()))
        .await
        .expect("admit Proposal-kind message through production authority path");
    assert!(stored.crdt_authority_binding.is_some());
    let replay = harness
        .create
        .run(harness.store.record_message(posture.message.clone()))
        .await
        .expect("identical message retry is stable");
    assert_eq!(stored, replay);

    let before_promotion = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("count exact authority before atomic promotion");
    assert_eq!(harness.promotion_receipts().await, 0);
    let promoted = harness
        .decide(
            &update,
            &posture.proposal.proposal_id,
            ModelLaneCrdtProposalDecision::Promoted,
            "accepted after approved Yjs binding",
            &posture.run_id,
            "mt018-positive-promotion",
        )
        .await
        .expect("promote applied proposal atomically")
        .expect("proposal remains present");
    assert_eq!(promoted.review_state, "promoted");
    assert_eq!(
        promoted.applied_update_sha256.as_deref(),
        Some(promoted.diff_sha256.as_str())
    );
    assert_ne!(
        promoted.promotion_requested_event_id,
        promoted.promotion_accepted_event_id
    );
    assert_eq!(
        promoted.last_transition_event_id,
        promoted
            .promotion_accepted_event_id
            .clone()
            .expect("promoted proposal carries accepted receipt")
    );
    let after_promotion = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("count exact authority after atomic promotion");
    assert_eq!(after_promotion, before_promotion, "a promotion adds no proposal, update or CRDT receipt");
    assert_eq!(harness.promotion_receipts().await, 2, "one requested and one accepted receipt");
    let promotion_retry = harness
        .decide(
            &update,
            &posture.proposal.proposal_id,
            ModelLaneCrdtProposalDecision::Promoted,
            "accepted after approved Yjs binding",
            &posture.run_id,
            "mt018-positive-promotion",
        )
        .await
        .expect("retry atomic promotion")
        .expect("promoted proposal remains present");
    assert_eq!(promotion_retry, promoted);
    assert_eq!(
        harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("count exact authority after promotion retry"),
        after_promotion
    );
    assert_eq!(harness.promotion_receipts().await, 2, "the retry adds no receipt");

    drop(update);
    let harness = harness.reopen().await;
    let replayed = harness
        .store
        .crdt_proposal(&posture.proposal.proposal_id)
        .await
        .expect("read proposal after restart")
        .expect("proposal survives restart");
    assert_eq!(replayed.review_state, "promoted");
    assert_eq!(
        replayed.promotion_requested_event_id,
        promoted.promotion_requested_event_id
    );
    assert_eq!(
        replayed.promotion_accepted_event_id,
        promoted.promotion_accepted_event_id
    );
    assert_eq!(
        harness
            .create
            .run(harness.store.record_message(posture.message))
            .await
            .expect("message idempotency survives restart"),
        stored
    );
    harness.cleanup().await;
}

#[tokio::test]
async fn mt172_message_names_an_approved_or_a_promoted_proposal_and_never_acts_on_it() {
    let harness = Harness::create("promoted-message").await;
    let (posture, update) = harness.posture("promoted-message").await;
    let message_named = |suffix: &str, proposal_id: &str| {
        let mut message = posture.message.clone();
        message.message_id.push_str(suffix);
        message.message_span_id.push_str(suffix);
        message.idempotency_key.push_str(suffix);
        message.replay_order_key.push_str(suffix);
        message.crdt_proposal_ref = Some(format!("crdt-proposal://{proposal_id}"));
        message
    };
    let applied = posture.proposal.proposal_id.as_str();

    // Approved and applied: admitted.
    let before = harness.message_state().await;
    let approved = message_named("-approved", applied);
    harness.create.run(harness.store.record_message(approved.clone())).await
        .expect("a message with an approved proposal is admitted");
    let with_approved = harness.message_state().await;
    assert_added(&before, &with_approved, [1, 1, 0, 0], &approved.message_id);

    // Promoted: a new message is admitted as well, and it changes nothing of the proposal, its update, its
    // lease or its receipts. The promotion itself has exactly one requested and one accepted receipt.
    let promoted = harness
        .decide(&update, applied, ModelLaneCrdtProposalDecision::Promoted, "accepted", &posture.run_id,
            "mt172-promoted-message")
        .await.expect("promote the applied proposal").expect("the proposal is present");
    assert_eq!(promoted.review_state, "promoted");
    let proposal = harness.store.crdt_proposal(applied).await.expect("read the proposal").expect("the proposal is present");
    let authority = harness.store.test_crdt_authority_counts().await.expect("count the CRDT authority");
    assert_eq!(harness.promotion_receipts().await, 2);
    let after_promotion = message_named("-promoted", applied);
    let stored = harness.create.run(harness.store.record_message(after_promotion.clone())).await
        .expect("a message with a promoted proposal is admitted");
    assert!(stored.crdt_authority_binding.is_some());
    let with_promoted = harness.message_state().await;
    assert_added(&with_approved, &with_promoted, [1, 1, 0, 0], &after_promotion.message_id);
    assert_eq!(harness.store.crdt_proposal(applied).await.expect("read the proposal").expect("the proposal is present"),
        proposal, "the message leaves the promoted proposal as it was");
    assert_eq!(harness.store.test_crdt_authority_counts().await.expect("count the CRDT authority"), authority);
    assert_eq!(harness.promotion_receipts().await, 2, "the message promotes nothing again");

    // Rejected: refused, and nothing is stored.
    let rejected = update
        .run(harness.store.record_crdt_proposal(NewModelLaneCrdtProposal {
            proposal_id: "proposal-mt172-rejected-message".into(),
            document_id: posture.document_id.clone(),
            crdt_document_id: posture.crdt_document_id.clone(),
            base_update_seq: 2,
            base_state_vector: posture.update.state_vector_after.clone(),
            proposed_diff: json!({"op": "append_text", "path": ["mt018-shared-document"], "value": "[rejected]"}),
            source_span_citations: vec!["span://mt172/rejected".into()],
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            session_id: posture.session_id.clone(),
            correlation_id: posture.trace_id.clone(),
            lease_id: posture.lease.lease_id.clone(),
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: "mt172-rejected-record".into(),
        }))
        .await
        .expect("record a second proposal");
    let decided = harness
        .decide(&update, &rejected.proposal_id, ModelLaneCrdtProposalDecision::Rejected, "not wanted",
            &posture.run_id, "mt172-rejected-decide")
        .await.expect("reject the second proposal").expect("the proposal is present");
    assert_eq!(decided.review_state, "rejected");
    assert_denied(&harness, message_named("-rejected", &rejected.proposal_id), "rejected proposal",
        "proposal application requires canonical approval").await;
    drop(update);
    harness.cleanup().await;
}

#[tokio::test]
async fn mt018_proposal_admission_denies_missing_fabricated_stale_foreign_and_rejected_authority() {
    let harness = Harness::create("admission-negatives").await;
    let (posture, update) = harness.posture("admission-negatives").await;
    let baseline = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("count exact authority before denials");

    let mut missing = posture.message.clone();
    missing.message_id.push_str("-missing");
    missing.idempotency_key.push_str("-missing");
    missing.crdt_proposal_ref = None;
    assert_denied(&harness, missing, "missing proposal binding",
        "requires a persisted crdt_proposal_ref").await;

    let mut fabricated = posture.message.clone();
    fabricated.message_id.push_str("-fabricated");
    fabricated.idempotency_key.push_str("-fabricated");
    fabricated.crdt_proposal_ref = Some("crdt-proposal://fabricated-mt018".into());
    assert_denied(&harness, fabricated, "fabricated proposal ref",
        "does not resolve to scoped embedded SurrealDB authority").await;

    let mut stale_vector = posture.message.clone();
    stale_vector.message_id.push_str("-stale-vector");
    stale_vector.idempotency_key.push_str("-stale-vector");
    stale_vector.crdt_state_vector = Some("hsk-sv1:stale-site=99".into());
    assert_denied(&harness, stale_vector, "stale state vector",
        "does not match persisted state_vector_after").await;

    let (foreign, foreign_operation) = harness.posture("admission-foreign").await;
    drop(foreign_operation);
    let mut unrelated_snapshot = posture.message.clone();
    unrelated_snapshot.message_id.push_str("-snapshot");
    unrelated_snapshot.idempotency_key.push_str("-snapshot");
    unrelated_snapshot.crdt_base_snapshot_ref = foreign.message.crdt_base_snapshot_ref.clone();
    assert_denied(&harness, unrelated_snapshot, "unrelated snapshot",
        "is not causally before update").await;

    let mut foreign_update = posture.message.clone();
    foreign_update.message_id.push_str("-foreign-update");
    foreign_update.idempotency_key.push_str("-foreign-update");
    foreign_update.crdt_update_ref = foreign.message.crdt_update_ref.clone();
    assert_denied(&harness, foreign_update.clone(), "update of another document",
        "does not match persisted state_vector_after").await;
    // With its own snapshot and state vector the other update is whole, so its owner decides.
    foreign_update.message_id.push_str("-whole");
    foreign_update.idempotency_key.push_str("-whole");
    foreign_update.crdt_base_snapshot_ref = foreign.message.crdt_base_snapshot_ref.clone();
    foreign_update.crdt_state_vector = foreign.message.crdt_state_vector.clone();
    assert_denied(&harness, foreign_update, "wrong actor/session/trace/document update",
        "is not uniquely owned by source lane").await;

    let mut wrong_trace = posture.message.clone();
    wrong_trace.message_id.push_str("-trace");
    wrong_trace.idempotency_key.push_str("-trace");
    wrong_trace.linked_span_contexts.clear();
    assert_denied(&harness, wrong_trace.clone(), "missing linked trace",
        "linked_span_contexts must include at least one span").await;
    // A span is linked, but not the trace of the CRDT update.
    wrong_trace.message_id.push_str("-other");
    wrong_trace.idempotency_key.push_str("-other");
    wrong_trace.linked_span_contexts = vec!["trace-mt018-not-the-crdt-trace".into()];
    assert_denied(&harness, wrong_trace, "wrong linked trace", "does not link the CRDT trace").await;

    let pending_id = "proposal-mt018-pending-negative";
    let pending = update
        .run(harness.store.record_crdt_proposal(NewModelLaneCrdtProposal {
            proposal_id: pending_id.into(),
            document_id: posture.document_id.clone(),
            crdt_document_id: posture.crdt_document_id.clone(),
            base_update_seq: 2,
            base_state_vector: posture.update.state_vector_after.clone(),
            proposed_diff: json!({"op": "append_text", "path": ["mt018-shared-document"], "value": "[pending]"}),
            source_span_citations: vec!["span://mt018/pending".into()],
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            session_id: posture.session_id.clone(),
            correlation_id: posture.trace_id.clone(),
            lease_id: posture.lease.lease_id.clone(),
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: "mt018-pending-record".into(),
        }))
        .await
        .expect("record pending proposal through production API");
    let mut pending_message = posture.message.clone();
    pending_message.message_id.push_str("-pending");
    pending_message.idempotency_key.push_str("-pending");
    pending_message.crdt_proposal_ref = Some(format!("crdt-proposal://{}", pending.proposal_id));
    assert_denied(&harness, pending_message.clone(), "unapproved proposal",
        "proposal application requires canonical approval").await;
    let rejected = harness
        .decide(
            &update,
            &pending.proposal_id,
            ModelLaneCrdtProposalDecision::Rejected,
            "counterfactual rejection",
            &posture.run_id,
            "mt018-pending-reject",
        )
        .await
        .expect("reject proposal through production API")
        .expect("rejected proposal remains present");
    assert_eq!(rejected.review_state, "rejected");
    pending_message.message_id.push_str("-rejected");
    pending_message.idempotency_key.push_str("-rejected");
    assert_denied(&harness, pending_message, "rejected proposal",
        "proposal application requires canonical approval").await;

    let after = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("count exact authority after denials");
    assert_eq!(after.update_rows, baseline.update_rows + 2);
    assert_eq!(after.snapshot_rows, baseline.snapshot_rows + 1);
    assert_eq!(after.lease_rows, baseline.lease_rows + 1);
    assert_eq!(after.proposal_rows, baseline.proposal_rows + 2);
    // Positive control: the message all denied ones were copied from is admitted under the same operation,
    // and the reader that saw no denied message sees this one.
    let before = harness.message_state().await;
    harness
        .create
        .run(harness.store.record_message(posture.message.clone()))
        .await
        .expect("the unchanged message is admitted");
    let admitted = harness.message_state().await;
    assert_added(&before, &admitted, [1, 1, 0, 0], &posture.message.message_id);
    // The same control for a message that brings its payload row.
    let (message, payload) = message_with_payload(&posture);
    harness
        .create
        .run(harness.store.record_message_with_payload_binding(message.clone(), payload.clone()))
        .await
        .expect("a message with its payload is admitted");
    let paired = harness.message_state().await;
    assert_added(&admitted, &paired, [1, 1, 1, 1], &message.message_id);
    assert!(paired[2..].iter().all(|rows| rows.iter().any(|row| row.contains(&payload.artifact_binding_id))));
    drop(update);
    harness.cleanup().await;
}

#[tokio::test]
async fn mt018_hash_and_receipt_tampering_fail_closed_without_denied_write() {
    // A stored proposal row cannot be changed at all, not even by the store owner: a field check or the
    // transition event refuses it, and the untouched message is then admitted, which is the positive control.
    // A receipt or an update row can be changed by the store owner; there admission itself must refuse.
    const EVENT: &str = "HSK-403-MODEL-LANE-PROPOSAL";
    for (suffix, corruption, row_refusal) in [
        (
            "recorded-receipt",
            ModelLaneCrdtTestCorruption::RecordedReceiptAggregate,
            None,
        ),
        (
            "applied-receipt",
            ModelLaneCrdtTestCorruption::AppliedReceiptPayloadHash,
            None,
        ),
        // The applied hash must equal the approved-diff hash of the same row.
        ("diff-hash", ModelLaneCrdtTestCorruption::ProposalDiffHash, Some("for field `applied_update_sha256`")),
        ("yjs-hash", ModelLaneCrdtTestCorruption::UpdateContentHash, None),
        // The row id is the hash of the proposal id and all five scope fields.
        (
            "incomplete",
            ModelLaneCrdtTestCorruption::ProposalIncompleteAttribution,
            Some("for field `proposal_id`"),
        ),
        (
            "mixed",
            ModelLaneCrdtTestCorruption::AppliedReceiptMixedScope,
            None,
        ),
        ("actor", ModelLaneCrdtTestCorruption::ProposalActorIdentity, Some(EVENT)),
        (
            "session",
            ModelLaneCrdtTestCorruption::ProposalSessionIdentity,
            Some(EVENT),
        ),
        ("trace", ModelLaneCrdtTestCorruption::ProposalTraceIdentity, Some(EVENT)),
        (
            "document",
            ModelLaneCrdtTestCorruption::ProposalDocumentIdentity,
            Some(EVENT),
        ),
    ] {
        let harness = Harness::create(suffix).await;
        let (posture, update) = harness.posture(suffix).await;
        let intact = harness
            .store
            .crdt_proposal(&posture.proposal.proposal_id)
            .await
            .expect("read the intact proposal");
        assert!(intact.is_some(), "{suffix}: the proposal is stored");
        let corrupted = harness
            .store
            .test_corrupt_crdt_proposal_authority(
                &posture.proposal.proposal_id,
                &posture.update.update_id,
                corruption,
            )
            .await;
        let before = harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("count rows after deliberate corruption");
        let messages = harness.message_state().await;
        let message_id = posture.message.message_id.clone();
        let admitted = harness.create.run(harness.store.record_message(posture.message)).await;
        let messages_after = harness.message_state().await;
        match row_refusal {
            Some(expected) => {
                let refused = corrupted.expect_err("a stored proposal row must not change");
                assert!(refused.to_string().contains(expected), "{suffix}: {refused}");
                assert_eq!(
                    harness
                        .store
                        .crdt_proposal(&posture.proposal.proposal_id)
                        .await
                        .expect("read the proposal after the refused change"),
                    intact,
                    "{suffix}: the refused change leaves the proposal as it was"
                );
                admitted.unwrap_or_else(|error| panic!("{suffix}: the untouched proposal still admits: {error}"));
                assert_added(&messages, &messages_after, [1, 1, 0, 0], &message_id);
            }
            None => {
                corrupted.expect("apply enumerated corruption through narrow test seam");
                assert_crdt_authority_refused(admitted, suffix);
                assert_eq!(messages_after, messages, "{suffix}: the denied message stores no row, payload or receipt");
            }
        }
        let after = harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("count rows after denied admission");
        assert_eq!(before, after, "{suffix} must not mutate CRDT authority");
        drop(update);
        harness.cleanup().await;
    }
}

/// The stored bytes of the one row with this id, read as the store owner.
async fn stored_bytes(storage: &SurrealStorage, statement: &'static str, id: &str) -> Vec<u8> {
    #[derive(surrealdb::types::SurrealValue)]
    struct Selector { id: String }
    let selector = Selector { id: id.to_owned() };
    let rows = storage.with_data_operation(|db| Box::pin(async move {
        db.query_values::<surrealdb::types::Bytes, _>(statement, selector).await
    })).await.expect("read the stored bytes");
    assert_eq!(rows.len(), 1, "exactly one row has this id");
    rows[0].to_vec()
}

/// Changes only the bytes of that row, as the store owner. Its hash and its receipt stay as they were.
async fn set_stored_bytes(storage: &SurrealStorage, statement: &'static str, id: &str, bytes: &[u8]) {
    #[derive(surrealdb::types::SurrealValue)]
    struct Change { id: String, bytes: surrealdb::types::Bytes }
    let change = Change { id: id.to_owned(), bytes: bytes.to_vec().into() };
    let changed = storage.with_data_operation(|db| Box::pin(async move {
        db.query_values::<String, _>(statement, change).await
    })).await.expect("change the stored bytes");
    assert_eq!(changed, [id], "exactly one row changes");
}

async fn snapshot_bytes(storage: &SurrealStorage, snapshot_id: &str) -> Vec<u8> {
    stored_bytes(storage, "SELECT VALUE snapshot_bytes FROM kernel_crdt_snapshots WHERE snapshot_id = $id;", snapshot_id).await
}

async fn set_snapshot_bytes(storage: &SurrealStorage, snapshot_id: &str, bytes: &[u8]) {
    set_stored_bytes(storage, "UPDATE kernel_crdt_snapshots SET snapshot_bytes = $bytes WHERE snapshot_id = $id RETURN VALUE snapshot_id;",
        snapshot_id, bytes).await;
}

async fn update_bytes(storage: &SurrealStorage, update_id: &str) -> Vec<u8> {
    stored_bytes(storage, "SELECT VALUE update_bytes FROM kernel_crdt_updates WHERE update_id = $id;", update_id).await
}

async fn set_update_bytes(storage: &SurrealStorage, update_id: &str, bytes: &[u8]) {
    set_stored_bytes(storage, "UPDATE kernel_crdt_updates SET update_bytes = $bytes WHERE update_id = $id RETURN VALUE update_id;",
        update_id, bytes).await;
}

/// The database rule compares the stored hash with the receipt, not with the bytes, so a snapshot whose
/// bytes alone changed is still found. Admission itself must notice that the bytes do not match the hash.
#[tokio::test]
async fn mt018_snapshot_bytes_that_do_not_match_their_hash_refuse_the_message() {
    let harness = Harness::create("snapshot-bytes").await;
    let (posture, update) = harness.posture("snapshot-bytes").await;
    let snapshot = &posture.snapshot;
    let intact = snapshot_bytes(&harness.storage, &snapshot.snapshot_id).await;
    assert_eq!(sha256_hex(&intact), snapshot.snapshot_sha256, "the stored snapshot starts intact");

    // Another valid Yjs update, so that decoding is not what refuses it.
    let other = posture.yjs_update_bytes.clone();
    assert_ne!(sha256_hex(&other), snapshot.snapshot_sha256);
    set_snapshot_bytes(&harness.storage, &snapshot.snapshot_id, &other).await;
    let expected = format!("{} stored bytes do not match its persisted sha256", snapshot.snapshot_bytes_ref);
    assert_denied(&harness, posture.message.clone(), "changed snapshot bytes", &expected).await;
    assert_eq!(snapshot_bytes(&harness.storage, &snapshot.snapshot_id).await, other, "the refusal repairs nothing");

    // Positive control: with the original bytes back, the same message is admitted.
    set_snapshot_bytes(&harness.storage, &snapshot.snapshot_id, &intact).await;
    let before = harness.message_state().await;
    harness
        .create
        .run(harness.store.record_message(posture.message.clone()))
        .await
        .expect("the same message is admitted over the restored snapshot");
    assert_added(&before, &harness.message_state().await, [1, 1, 0, 0], &posture.message.message_id);
    drop(update);
    harness.cleanup().await;
}

/// The same for the bytes of the update that the message names.
///
/// It replaces `mt009_crdt_update_bytes_hash_mismatch_fails_closed`. It does not prove the refusal of bytes that were
/// changed together with their hash.
#[tokio::test]
async fn mt018_update_bytes_that_do_not_match_their_hash_refuse_the_message() {
    let harness = Harness::create("update-bytes").await;
    let (posture, update) = harness.posture("update-bytes").await;
    let stored = &posture.update;
    let intact = update_bytes(&harness.storage, &stored.update_id).await;
    assert_eq!(sha256_hex(&intact), stored.update_sha256, "the stored update starts intact");

    // Another valid Yjs update, so that decoding is not what refuses it.
    let other = snapshot_bytes(&harness.storage, &posture.snapshot.snapshot_id).await;
    assert_ne!(sha256_hex(&other), stored.update_sha256);
    set_update_bytes(&harness.storage, &stored.update_id, &other).await;
    let expected = format!("{} stored bytes do not match its persisted sha256", stored.update_bytes_ref);
    assert_denied(&harness, posture.message.clone(), "changed update bytes", &expected).await;
    assert_eq!(update_bytes(&harness.storage, &stored.update_id).await, other, "the refusal repairs nothing");

    // Positive control: with the original bytes back, the same message is admitted.
    set_update_bytes(&harness.storage, &stored.update_id, &intact).await;
    let before = harness.message_state().await;
    harness
        .create
        .run(harness.store.record_message(posture.message.clone()))
        .await
        .expect("the same message is admitted over the restored update");
    assert_added(&before, &harness.message_state().await, [1, 1, 0, 0], &posture.message.message_id);
    drop(update);
    harness.cleanup().await;
}

#[tokio::test]
async fn mt018_promotion_receipt_pair_rejects_broken_causation_without_mutation() {
    let harness = Harness::create("promotion-causation").await;
    let (posture, update) = harness.posture("promotion-causation").await;
    harness
        .decide(
            &update,
            &posture.proposal.proposal_id,
            ModelLaneCrdtProposalDecision::Promoted,
            "counterfactual receipt proof",
            &posture.run_id,
            "mt018-promotion-causation",
        )
        .await
        .expect("promote proposal before receipt counterfactual")
        .expect("promoted proposal remains present");
    harness
        .store
        .crdt_proposal(&posture.proposal.proposal_id)
        .await
        .expect("the intact receipt pair is read")
        .expect("promoted proposal remains present");
    harness
        .store
        .test_corrupt_crdt_proposal_authority(
            &posture.proposal.proposal_id,
            &posture.update.update_id,
            ModelLaneCrdtTestCorruption::PromotionAcceptedCausation,
        )
        .await
        .expect("break accepted receipt causation through enumerated seam");
    let before = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("count authority after deliberate receipt corruption");
    let messages = harness.message_state().await;
    assert_crdt_authority_refused(
        harness.store.crdt_proposal(&posture.proposal.proposal_id).await,
        "broken promotion causation",
    );
    assert_crdt_authority_refused(
        harness.create.run(harness.store.record_message(posture.message)).await,
        "Proposal-kind admission over broken promotion causation",
    );
    assert_eq!(
        harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("count authority after denied corrupt receipt reads"),
        before
    );
    assert_eq!(harness.message_state().await, messages, "the denied message stores no row, payload or receipt");
    drop(update);
    harness.cleanup().await;
}

/// The message must be refused for exactly the reason of its case, under a current Workspace Create.
async fn assert_denied(
    harness: &Harness,
    message: handshake_core::swarm_orchestration::model_lane::NewModelLaneMessage,
    case: &str,
    reason: &str,
) {
    let before = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("count exact authority before denied admission");
    let messages = harness.message_state().await;
    match harness.create.run(harness.store.record_message(message)).await {
        Err(error) => assert!(error.to_string().contains(reason), "{case} refused for another reason: {error}"),
        Ok(_) => panic!("{case} must fail closed"),
    }
    let after = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("count exact authority after denied admission");
    assert_eq!(
        before, after,
        "{case} denial must not mutate CRDT authority"
    );
    assert_eq!(harness.message_state().await, messages, "{case} denial stores no message, payload or receipt");
}

/// `after` keeps every row of `before` and adds exactly `added` rows per set; the added message rows and
/// receipts name `message_id`.
fn assert_added(before: &[Vec<String>; 4], after: &[Vec<String>; 4], added: [usize; 4], message_id: &str) {
    for (index, count) in added.into_iter().enumerate() {
        assert!(before[index].iter().all(|row| after[index].contains(row)), "set {index}: a stored row changed");
        assert_eq!(after[index].len(), before[index].len() + count, "set {index}: added rows");
    }
    for index in [0, 1] {
        assert!(after[index].iter().any(|row| !before[index].contains(row) && row.contains(message_id)),
            "set {index}: the admitted message is not seen");
    }
}

/// An ordinary message on the lane of the posture, with the payload row it is stored with.
fn message_with_payload(posture: &SurrealAdmissibleCrdtPosture) -> (NewModelLaneMessage, NewModelLaneContextBundleArtifactBinding) {
    let payload_json = json!({"text": "ordinary mt018 payload"});
    let hash = sha256_hex(&serde_json::to_vec(&payload_json).expect("serialize one-key payload"));
    let mut message = posture.message.clone();
    message.message_id = "message-mt018-with-payload".into();
    message.message_span_id = "message-span-mt018-with-payload".into();
    message.idempotency_key = "mt018-message-with-payload".into();
    message.replay_order_key = "0004-with-payload".into();
    message.kind = ModelLaneMessageKind::Status;
    message.authority = ModelLaneAuthority::Advisory;
    message.payload_ref = "artifact://mt018/with-payload".into();
    message.payload_sha256 = hash.clone();
    message.proposal_ref = None;
    message.crdt_update_ref = None;
    message.crdt_base_snapshot_ref = None;
    message.crdt_state_vector = None;
    message.crdt_proposal_ref = None;
    message.diagnostic_payload = json!({});
    let payload = NewModelLaneContextBundleArtifactBinding {
        artifact_binding_id: "artifact-binding-mt018-with-payload".into(),
        run_id: message.run_id.clone(),
        trace_id: message.trace_id.clone(),
        artifact_ref: message.payload_ref.clone(),
        artifact_sha256: hash.clone(),
        content_hash: hash,
        artifact_kind: "model_lane_message_payload".into(),
        artifact_manifest_ref: "artifact-manifest://mt018/with-payload".into(),
        artifact_payload_ref: message.payload_ref.clone(),
        payload_json,
        event_ledger_stream_id: message.event_ledger_stream_id.clone(),
        work_packet_id: message.work_packet_id.clone().expect("posture work packet"),
        micro_task_id: message.micro_task_id.clone().expect("posture microtask"),
        task_board_id: message.task_board_id.clone().expect("posture task board"),
        owner_session: message.owner_session.clone(),
        idempotency_key: "mt018-artifact-binding-with-payload".into(),
        created_at_utc: message.created_at_utc.clone(),
        diagnostic_payload: json!({}),
    };
    (message, payload)
}

/// Only a refusal by the CRDT authority itself counts. The table permission may hide the corrupted row, so
/// that it does not resolve, or a check may refuse the row that is read. A missing operation is neither.
fn assert_crdt_authority_refused<T: std::fmt::Debug>(outcome: ModelLaneResult<T>, case: &str) {
    match outcome {
        Err(ModelLaneError::AuthorityDenied(detail)) => assert!(
            detail.starts_with("CX-MM-006 ModelLane CRDT authority resolution failed: "),
            "{case} refused for another reason: {detail}"
        ),
        Err(ModelLaneError::Surreal(SurrealStorageError::InvalidModelLaneRecord { .. })) => {}
        other => panic!("{case} must be refused by the CRDT authority, got {other:?}"),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// MT-172 N5: one foreign receipt inside a replay chain of two updates.
#[tokio::test]
async fn mt172_foreign_receipt_inside_a_replay_chain_is_non_contiguous_and_unseen() {
    use handshake_core::kernel::crdt::actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1};
    use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;
    use handshake_core::storage::surreal::TestReceiptLink;
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneCrdtUpdateAppendOutcome, NewModelLaneCrdtUpdate,
    };
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate replay chain scope");
    let storage = isolated.storage().clone();
    let fixture = AuthenticatedModelLaneFixture::create(&storage, "replay-chain", &[]).await.expect("authenticated fixture");
    let store = fixture.store();
    let workspace = fixture.identity.workspace_id.clone();
    let document = fixture.create_document("Replay chain").await.expect("canonical document");
    let create = fixture.workspace_create().await.expect("workspace Create");
    let update = fixture.document_update(&document).await.expect("document Update");
    let read = fixture.workspace_read().await.expect("workspace Read");
    let posture = build_surreal_admissible_crdt_posture_authenticated(
        &store, &workspace, "replay-chain", "model://local/mt018", &document, &create, &update,
    ).await.expect("snapshot at sequence 1 and update at sequence 2");
    // This message also binds the document, which the scoped source reads below require.
    create.run(store.record_message(posture.message.clone())).await.expect("canonical message over sequence 2");

    let actor = KnowledgeActorIdV1::parse(&posture.actor_id).expect("canonical CRDT actor");
    let site = derive_knowledge_site_id(&workspace, &posture.crdt_document_id, &actor);
    let mut vector = KnowledgeStateVectorV1::parse(&posture.update.state_vector_after).expect("state vector");
    let before = vector.encode();
    vector.increment(&site.site_id);
    let third = match update.run(store.append_crdt_update(NewModelLaneCrdtUpdate {
        schema_id: handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        update_id: "update-replay-chain-third".into(),
        update_seq: 3,
        update_bytes: posture.next_yjs_update_bytes("[replay-chain-third]").expect("causally new Yjs update"),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: posture.session_id.clone(),
        trace_id: posture.trace_id.clone(),
        state_vector_before: before,
        state_vector_after: vector.encode(),
        replay_order_key: "0003-replay-chain".into(),
        dependency_update_ids: vec![posture.update.update_id.clone()],
        site_id: site.site_id,
        kernel_task_run_id: posture.run_id.clone(),
        idempotency_key: "replay-chain-third".into(),
    })).await.expect("append the third update") {
        ModelLaneCrdtUpdateAppendOutcome::Stored(row) => row,
        other => panic!("expected a stored third update, got {other:?}"),
    };
    let mut message = posture.message.clone();
    message.message_id = "message-replay-chain-third".into();
    message.message_span_id = "message-span-replay-chain-third".into();
    message.idempotency_key = "message-replay-chain-third".into();
    message.replay_order_key = "0004-replay-chain".into();
    message.crdt_update_ref = Some(third.update_bytes_ref.clone());
    message.crdt_state_vector = Some(third.state_vector_after.clone());

    let ids = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect::<std::collections::BTreeSet<_>>();
    let pre = "update-mt018-replay-chain-pre";
    let chain = || async {
        let (sequences, seen) = read.run(store.test_crdt_chain_and_seen_ids(&document, &posture.crdt_document_id, 1, 3))
            .await.expect("scoped chain and seen reads");
        let unique = seen.iter().cloned().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(unique.len(), seen.len(), "seen ids are not repeated");
        (sequences, unique)
    };
    let valid = (vec![2, 3], ids(&[pre, &posture.update.update_id, &third.update_id]));
    assert_eq!(chain().await, valid, "valid rows come back in ascending order");

    let receipt = storage.test_receipt_link(TestReceiptLink::CrdtUpdate, &posture.update.update_id).await.expect("receipt link");
    let principal = storage.test_receipt_principal(&receipt).await.expect("receipt principal");
    storage.test_set_receipt_principal(&receipt, "00000000-0000-4000-8000-000000000172").await.expect("foreign receipt");
    assert_eq!(chain().await, (vec![3], ids(&[pre, &third.update_id])),
        "the update behind the foreign receipt is neither replayed nor seen");
    match create.run(store.record_message(message)).await {
        Err(ModelLaneError::AuthorityDenied(detail)) => assert_eq!(detail,
            "CX-MM-006 ModelLane CRDT authority resolution failed: CRDT replay chain is not contiguous from snapshot seq 1 through update seq 3"),
        other => panic!("a broken replay chain must be refused as non-contiguous, got {other:?}"),
    }
    storage.test_set_receipt_principal(&receipt, &principal).await.expect("restore the receipt");
    assert_eq!(chain().await, valid, "the restored chain is complete and ascending");

    drop((create, update, read, store, fixture, storage));
    isolated.cleanup().await.expect("clean the replay chain scope");
}

/// The projected CRDT rows of one id and the total EventLedger row count.
type StoredRows = (Vec<std::collections::BTreeMap<String, serde_json::Value>>, u64);

/// MT-172 N6 (5f5dd6c8): a real approved-and-applied posture plus one more proposal input whose base
/// is the applied head, so that proposal can be recorded, decided and applied.
struct ProposalLedgerCase {
    label: String,
    isolated: IsolatedSurrealTestStore,
    storage: SurrealStorage,
    fixture: AuthenticatedModelLaneFixture,
    store: ModelLaneStore,
    update: AuthenticatedModelLaneTestOperation,
    posture: SurrealAdmissibleCrdtPosture,
    input: NewModelLaneCrdtProposal,
}

impl ProposalLedgerCase {
    async fn create(label: &str) -> Self {
        let isolated = IsolatedSurrealTestStore::create().await.expect("allocate N6 scope");
        let storage = isolated.storage().clone();
        let fixture = AuthenticatedModelLaneFixture::create(&storage, label, &[]).await.expect("authenticated fixture");
        let store = fixture.store();
        let document = fixture.create_document("Proposal ledger link").await.expect("canonical document");
        let create = fixture.workspace_create().await.expect("workspace Create");
        let update = fixture.document_update(&document).await.expect("document Update");
        let posture = build_surreal_admissible_crdt_posture_authenticated(
            &store, &fixture.identity.workspace_id, label, "model://local/mt018", &document, &create, &update,
        ).await.expect("canonical lease and head at sequence 2");
        let input = NewModelLaneCrdtProposal {
            proposal_id: format!("proposal-{label}"),
            document_id: posture.document_id.clone(),
            crdt_document_id: posture.crdt_document_id.clone(),
            base_update_seq: 2,
            base_state_vector: posture.update.state_vector_after.clone(),
            proposed_diff: json!({"op": "append_text", "path": ["mt018-shared-document"], "value": format!("[{label}]")}),
            source_span_citations: vec![format!("span://{label}/source")],
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            session_id: posture.session_id.clone(),
            correlation_id: posture.trace_id.clone(),
            lease_id: posture.lease.lease_id.clone(),
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: format!("{label}-record"),
        };
        Self { label: label.into(), isolated, storage, fixture, store, update, posture, input }
    }

    async fn record(&self) -> ModelLaneResult<ModelLaneCrdtProposalRecord> {
        self.update.run(self.store.record_crdt_proposal(self.input.clone())).await
    }

    async fn approve(&self) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        self.decide(ModelLaneCrdtProposalDecision::Approved).await
    }

    async fn decide(
        &self, decision: ModelLaneCrdtProposalDecision,
    ) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        let (reviewer, session) = self.update.run(self.store.authenticated_crdt_proposal_reviewer()).await
            .expect("authenticated reviewer");
        self.update.run(self.store.decide_crdt_proposal(&self.input.proposal_id,
            decision, &reviewer, Some("N6 review".into()), &self.posture.run_id,
            &session, &format!("{}-{}", self.input.idempotency_key, decision.as_str()))).await
    }

    async fn apply(&self, update_id: &str) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        self.update.run(self.store.bind_crdt_proposal_update(&self.input.proposal_id, update_id,
            &self.posture.run_id, &format!("{}-apply", self.input.idempotency_key))).await
    }

    /// The Yjs state at sequence 2: the posture's base text, written by the same client, followed by
    /// its persisted update. The application check compares it with a replay of the stored updates.
    fn base_yjs_state(&self, client_id: u64) -> Vec<u8> {
        use yrs::updates::decoder::Decode;
        use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Update};
        let state = Doc::with_client_id(client_id);
        let text = state.get_or_insert_text("mt018-shared-document");
        text.insert(&mut state.transact_mut(), 0, &format!("[{}-base]", self.label));
        let update = Update::decode_v1(&self.posture.yjs_update_bytes).expect("persisted Yjs update");
        state.transact_mut().apply_update(update).expect("apply the persisted Yjs update");
        let bytes = state.transact().encode_state_as_update_v1(&StateVector::default());
        bytes
    }

    /// The same case with the first proposal of a second, still empty document as its input.
    async fn create_on_an_empty_document(label: &str) -> Self {
        let mut case = Self::create(label).await;
        case.lease_transition("release", &case.posture.lease.lease_id).await
            .expect("release the first lease").expect("open lease");
        let document = case.fixture.create_document("Empty proposal base").await.expect("second document");
        case.update = case.fixture.document_update(&document).await.expect("second document Update");
        case.input.document_id = document;
        case.input.crdt_document_id = format!("crdt-document-empty-{label}");
        case.input.base_update_seq = 0;
        case.input.base_state_vector = "hsk-sv1:".into();
        case.input.lease_id = format!("lease-empty-{label}");
        let posture = &case.posture;
        let claim = case.update.run(case.store.claim_crdt_lease(NewModelLaneCrdtLease {
            lease_id: case.input.lease_id.clone(),
            lane_id: posture.lane_id.clone(),
            document_id: case.input.document_id.clone(),
            crdt_document_id: case.input.crdt_document_id.clone(),
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            session_id: posture.session_id.clone(),
            correlation_id: posture.trace_id.clone(),
            ttl_seconds: 3600,
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: format!("{label}-empty-claim"),
        })).await.expect("claim the empty document");
        assert!(matches!(claim, ModelLaneCrdtLeaseClaimOutcome::Claimed(_)), "expected a new lease, got {claim:?}");
        case
    }

    fn site(&self) -> handshake_core::kernel::crdt::actor_site::KnowledgeSiteIdV1 {
        use handshake_core::kernel::crdt::actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1};
        let actor = KnowledgeActorIdV1::parse(&self.posture.actor_id).expect("canonical CRDT actor");
        derive_knowledge_site_id(&self.fixture.identity.workspace_id, &self.input.crdt_document_id, &actor)
    }

    /// The stored update at the proposal base; base 0 has none.
    fn base_update_ids(&self) -> Vec<String> {
        if self.input.base_update_seq == 0 { Vec::new() } else { vec![self.posture.update.update_id.clone()] }
    }

    /// A snapshot at the proposal base.
    async fn append_base_snapshot(&self, name: &str, state_vector: &str, snapshot_bytes: Vec<u8>) {
        use handshake_core::kernel::crdt::snapshot::CRDT_SNAPSHOT_RECORD_SCHEMA_ID;
        use handshake_core::swarm_orchestration::model_lane::NewModelLaneCrdtSnapshot;
        let posture = &self.posture;
        let label = &self.input.idempotency_key;
        self.update.run(self.store.append_crdt_snapshot(NewModelLaneCrdtSnapshot {
            schema_id: CRDT_SNAPSHOT_RECORD_SCHEMA_ID.into(),
            snapshot_id: format!("{name}-{label}"),
            document_id: self.input.document_id.clone(),
            crdt_document_id: self.input.crdt_document_id.clone(),
            covered_update_seq: self.input.base_update_seq,
            state_vector: state_vector.into(),
            snapshot_bytes,
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            promotion_evidence_update_ids: self.base_update_ids(),
            session_id: posture.session_id.clone(),
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: format!("{label}-{name}"),
        })).await.expect("snapshot at the proposal base");
    }

    /// The Yjs update that writes the approved text on the proposal base. It stores no snapshot.
    async fn append_realizing_update_alone(&self) -> String {
        use handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID;
        use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;
        use handshake_core::swarm_orchestration::model_lane::{ModelLaneCrdtUpdateAppendOutcome, NewModelLaneCrdtUpdate};
        let posture = &self.posture;
        let label = &self.input.idempotency_key;
        let site = self.site();
        let update_seq = self.input.base_update_seq + 1;
        let mut vector = KnowledgeStateVectorV1::parse(&self.input.base_state_vector).expect("state vector");
        let before = vector.encode();
        vector.increment(&site.site_id);
        let text = self.input.proposed_diff["value"].as_str().expect("approved text");
        let update_bytes = if self.input.base_update_seq == 0 {
            yjs_text_state(site.yjs_client_id.into(), text)
        } else {
            posture.next_yjs_update_bytes(text).expect("causally new Yjs update")
        };
        match self.update.run(self.store.append_crdt_update(NewModelLaneCrdtUpdate {
            schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
            document_id: self.input.document_id.clone(),
            crdt_document_id: self.input.crdt_document_id.clone(),
            update_id: format!("update-{label}"),
            update_seq,
            update_bytes,
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            session_id: posture.session_id.clone(),
            trace_id: posture.trace_id.clone(),
            state_vector_before: before,
            state_vector_after: vector.encode(),
            replay_order_key: format!("{update_seq:04}-{label}"),
            dependency_update_ids: self.base_update_ids(),
            site_id: site.site_id,
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: format!("{label}-update"),
        })).await.expect("append the realizing update") {
            ModelLaneCrdtUpdateAppendOutcome::Stored(row) => row.update_id,
            other => panic!("expected a stored update, got {other:?}"),
        }
    }

    /// The snapshot at the proposal base and the Yjs update that realizes the approved text.
    async fn append_realizing_update(&self) -> String {
        self.append_base_snapshot("snapshot", &self.input.base_state_vector,
            self.base_yjs_state(self.site().yjs_client_id.into())).await;
        self.append_realizing_update_alone().await
    }

    /// The parts of the base that the stored application receipt names: update, its event, snapshot, its event.
    async fn named_base(&self, applied: &ModelLaneCrdtProposalRecord) -> [String; 4] {
        use handshake_core::storage::surreal::RowFilter;
        let inspector = self.storage.test_inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger table");
        let event_id = applied.applied_event_id.clone().expect("application receipt");
        let rows = inspector.project(&ledger, &[ledger.field("payload").expect("payload field")],
            RowFilter::IdEquals(event_id)).await.expect("read the application receipt");
        assert_eq!(rows.len(), 1);
        let evidence = &rows[0].values["payload"]["application_evidence"];
        ["base_update_id", "base_update_event_id", "base_snapshot_id", "base_snapshot_event_id"]
            .map(|field| evidence[field].as_str().expect("evidence text").to_owned())
    }

    /// The stored rows of this proposal and the total EventLedger row count, read without the
    /// record user's row permissions, so a row that select permissions hide is still seen.
    async fn stored(&self) -> StoredRows {
        self.stored_rows("knowledge_crdt_ai_edit_proposals", "proposal_id", &self.input.proposal_id, &[
            "review_state", "decided_by", "decided_at_utc", "decision_reason", "recorded_event_id",
            "decided_event_id", "applied_event_id", "applied_update_id", "applied_update_sha256",
            "promotion_requested_event_id", "promotion_accepted_event_id", "last_transition_event_id",
        ]).await
    }

    /// The same for one lease.
    async fn stored_lease(&self, lease_id: &str) -> StoredRows {
        self.stored_rows("knowledge_crdt_agent_lane_leases", "lease_id", lease_id, &[
            "transition_revision", "renewal_count", "expires_at_utc", "released_at_utc", "expired_at_utc",
            "recorded_event_id", "last_transition_event_id",
        ]).await
    }

    async fn stored_rows(&self, table: &str, key: &str, value: &str, fields: &[&str]) -> StoredRows {
        use handshake_core::storage::surreal::{RowFilter, ScalarValue};
        let inspector = self.storage.test_inspector();
        let table = inspector.table_selector(table).await.expect("CRDT table");
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger table");
        let fields = fields.iter().map(|field| table.field(*field).expect("CRDT field")).collect::<Vec<_>>();
        let filter = RowFilter::FieldEquals { field: table.field(key).expect("CRDT id field"),
            value: ScalarValue::String(value.to_owned()) };
        let rows = inspector.project(&table, &fields, filter).await.expect("project the CRDT row");
        let events = inspector.row_count(&ledger, RowFilter::All).await.expect("count ledger rows");
        (rows.into_iter().map(|row| row.values).collect(), events)
    }

    /// One lease transition; repeating it repeats the identical request.
    async fn lease_transition(
        &self, transition: &str, lease_id: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtLeaseRecord>> {
        use handshake_core::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind::Document;
        let key = format!("{lease_id}-{transition}");
        let document = &self.posture.document_id;
        match transition {
            "renew" => self.update.run(self.store.renew_crdt_lease(lease_id, Document, document, 3600, &key)).await,
            "release" => self.update.run(self.store.release_crdt_lease(lease_id, Document, document, &key)).await,
            "expire" => self.update.run(self.store.expire_crdt_lease(lease_id, Document, document, &key)).await,
            other => panic!("unknown lease transition {other}"),
        }
    }

    /// Without either one of its two writes the transition is refused and leaves nothing behind; the
    /// same request then stores the lease and exactly one receipt.
    async fn lease_transition_is_all_or_nothing(&self, transition: &str, lease_id: &str) -> ModelLaneCrdtLeaseRecord {
        let before = self.stored_lease(lease_id).await;
        assert_eq!(before.0.len(), 1, "{transition}: one lease row");
        let omissions: [(&str, fn(&str) -> CrdtProposalLedgerTamper); 2] = [
            ("ledger row", CrdtProposalLedgerTamper::arm),
            ("lease UPDATE", CrdtProposalLedgerTamper::arm_without_lease_transition),
        ];
        for (omitted, arm) in omissions {
            let tamper = arm(lease_id);
            let refused = self.lease_transition(transition, lease_id).await;
            assert_eq!(tamper.applied(), 1, "the {transition} statement ran without its {omitted}");
            drop(tamper);
            match refused {
                Err(ModelLaneError::Surreal(SurrealStorageError::InvalidModelLaneRecord { reason })) => assert_eq!(
                    reason, "atomic CRDT lease transaction returned no row for the requested transition"),
                other => panic!("{transition} without its {omitted} must be refused, got {other:?}"),
            }
            assert_eq!(self.stored_lease(lease_id).await, before, "{transition} without its {omitted} stores nothing");
        }
        let stored = self.lease_transition(transition, lease_id).await
            .expect("positive control: the same transition").expect("open lease");
        let (rows, events) = self.stored_lease(lease_id).await;
        assert_eq!((rows.len(), events), (1, before.1 + 1), "{transition}: one lease row and one more ledger event");
        assert_ne!(rows, before.0, "{transition} is stored");
        stored
    }

    /// Deletes one ledger event as the store owner and answers how many rows went.
    async fn delete_event(&self, event_id: &str) -> Result<usize, SurrealStorageError> {
        #[derive(SurrealValue)]
        struct Selector { event_id: String }
        let selector = Selector { event_id: event_id.to_owned() };
        self.storage.with_data_operation(|database| Box::pin(async move {
            database.query_values::<surrealdb::types::Value, _>(
                "DELETE type::record('kernel_event_ledger', $event_id) RETURN BEFORE;", selector,
            ).await.map(|rows| rows.len())
        })).await
    }

    /// Writes the actor kind of one ledger event as the store owner and answers the kind it had.
    async fn set_ledger_actor_kind(&self, event_id: &str, kind: &str) -> String {
        use handshake_core::storage::surreal::{RowFilter, TestFieldMutation, TestMutationValue};
        let inspector = self.storage.test_inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger table");
        let field = || ledger.field("actor_kind").expect("ledger actor kind field");
        let rows = inspector.project(&ledger, &[field()], RowFilter::IdEquals(event_id.to_owned())).await
            .expect("read the ledger event");
        assert_eq!(rows.len(), 1, "{event_id}");
        self.storage.test_mutator().update_row(&ledger, event_id,
            &[TestFieldMutation::new(field(), TestMutationValue::string(kind))]).await.expect("write the ledger event");
        rows[0].values["actor_kind"].as_str().expect("actor kind").to_owned()
    }

    async fn event_rows(&self, event_id: &str) -> u64 {
        use handshake_core::storage::surreal::{RowFilter, ScalarValue};
        let inspector = self.storage.test_inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger table");
        let filter = RowFilter::FieldEquals { field: ledger.field("event_id").expect("ledger id field"),
            value: ScalarValue::String(event_id.to_owned()) };
        inspector.row_count(&ledger, filter).await.expect("count the ledger event")
    }

    /// The deletion is refused because a row of `table` refers to the event, and the event stays.
    async fn assert_event_is_held_by(&self, event_id: &str, table: &str) {
        let refused = self.delete_event(event_id).await.expect_err("a named event must stay").to_string();
        assert!(refused.contains("ON DELETE REJECT") && refused.contains(&format!("referenced by `{table}:")),
            "{event_id} must be held by {table}: {refused}");
        assert_eq!(self.event_rows(event_id).await, 1, "{event_id} is still stored");
    }

    async fn cleanup(self) {
        let Self { mut isolated, storage, fixture, store, update, .. } = self;
        drop((update, store, fixture, storage));
        isolated.cleanup().await.expect("clean N6 scope");
    }
}

/// The complete Yjs state of a document whose shared text holds only `text`.
fn yjs_text_state(client_id: u64, text: &str) -> Vec<u8> {
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact};
    let document = Doc::with_client_id(client_id);
    let shared = document.get_or_insert_text("mt018-shared-document");
    shared.insert(&mut document.transact_mut(), 0, text);
    let bytes = document.transact().encode_state_as_update_v1(&StateVector::default());
    bytes
}

/// The application of an approved proposal is refused because of its snapshot, and nothing is stored.
async fn assert_snapshot_refuses_the_application(case: &ProposalLedgerCase, name: &str) {
    case.approve().await.expect("approve").expect("proposal present");
    let update_id = case.append_realizing_update_alone().await;
    let before = case.stored().await;
    let refused = case.apply(&update_id).await.expect_err(name).to_string();
    let reason = if name == "two snapshots" { "proposal base snapshot is ambiguous" }
        else { "proposal snapshot differs from complete canonical base update history" };
    assert!(refused.contains(reason), "{name}: {refused}");
    assert_eq!(case.stored().await, before, "{name}: nothing is stored");
}

/// Only the refusal of the write itself counts. A stale row returned as a result, or any other
/// error, is a failure. The text keeps the words "returned no row", which the API maps to its denial.
fn assert_proposal_write_refused<T: std::fmt::Debug>(outcome: ModelLaneResult<T>, case: &str) {
    let expected = if case == "record" { "atomic CRDT proposal transaction returned no row" }
        else { "atomic CRDT proposal transaction returned no row for the requested transition" };
    match outcome {
        Err(ModelLaneError::Surreal(SurrealStorageError::InvalidModelLaneRecord { reason })) =>
            assert_eq!(reason, expected, "{case}"),
        other => panic!("{case} without its ledger row must be refused, got {other:?}"),
    }
}

/// The signed-in user reads the update and the snapshot, and holds the grants to change the document and to delete in
/// the workspace, but can neither change nor delete either row.
#[tokio::test]
async fn mt172_crdt_updates_and_snapshots_are_append_only_for_the_signed_in_user() {
    use handshake_core::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
    let case = ProposalLedgerCase::create("n6-append-only").await;
    let identity = &case.fixture.identity;
    case.fixture.grant_workspace(ResourceAction::Delete, "fs.write").await.expect("workspace Delete grant");
    case.fixture.storage.authorize_protected_resource(AuthorizationRequest {
        session_token: identity.session_token.clone(),
        channel_binding_hash: Some(identity.channel_binding_hash.clone()),
        capability_id: "fs.write".into(), resource_kind: ResourceKind::Workspace,
        external_resource_id: identity.workspace_id.clone(), action: ResourceAction::Delete,
    }).await.expect("the user may delete in the workspace");
    for (snapshot, table, key, id, fields) in [
        (false, "kernel_crdt_updates", "update_id", &case.posture.update.update_id, &["update_id", "document_id", "update_seq",
            "update_sha256", "update_bytes_ref", "actor_id", "trace_id", "state_vector_before", "state_vector_after"][..]),
        (true, "kernel_crdt_snapshots", "snapshot_id", &case.posture.snapshot.snapshot_id, &["snapshot_id", "document_id",
            "covered_update_seq", "snapshot_sha256", "snapshot_bytes_ref", "actor_id", "state_vector"][..]),
    ] {
        let before = case.stored_rows(table, key, id, fields).await;
        assert_eq!(before.0.len(), 1, "{table} holds the row");
        let returned = case.update.try_crdt_row_writes(snapshot, id).await.expect("the signed-in statements run");
        assert_eq!(returned, [1, 0, 0], "{table}: one row is read, none is changed and none is deleted");
        assert_eq!(case.stored_rows(table, key, id, fields).await, before, "{table} is unchanged");
    }
    case.cleanup().await;
}

#[tokio::test]
async fn mt172_proposal_record_without_its_ledger_row_is_refused() {
    let case = ProposalLedgerCase::create("n6-record").await;
    let (rows, events) = case.stored().await;
    assert!(rows.is_empty(), "the proposal does not exist yet");

    let tamper = CrdtProposalLedgerTamper::arm(&case.input.proposal_id);
    let refused = case.record().await;
    assert_eq!(tamper.applied(), 1, "the record statement ran without its ledger CREATE");
    drop(tamper);
    assert_eq!(case.stored().await, (Vec::new(), events), "no proposal row and no ledger row");

    let recorded = case.record().await.expect("positive control: the same input is recorded");
    assert_eq!(recorded.review_state, "proposed");
    let (rows, after) = case.stored().await;
    assert_eq!((rows.len(), after), (1, events + 1), "one proposal row and one ledger event");
    case.cleanup().await;
    assert_proposal_write_refused(refused, "record");
}

#[tokio::test]
async fn mt172_proposal_decision_without_its_ledger_row_is_refused() {
    let case = ProposalLedgerCase::create("n6-decide").await;
    case.record().await.expect("record the proposal");
    let before = case.stored().await;
    assert_eq!(before.0.len(), 1);

    let tamper = CrdtProposalLedgerTamper::arm(&case.input.proposal_id);
    let refused = case.approve().await;
    assert_eq!(tamper.applied(), 1, "the decide statement ran without its ledger CREATE");
    drop(tamper);
    assert_eq!(case.stored().await, before, "the stored proposal and the ledger are unchanged");

    let approved = case.approve().await.expect("positive control: the same decision").expect("proposal present");
    assert_eq!(approved.review_state, "approved");
    let (rows, after) = case.stored().await;
    assert_eq!((rows.len(), after), (1, before.1 + 1), "one proposal row and one more ledger event");
    assert_ne!(rows, before.0, "the decision is stored");
    case.cleanup().await;
    assert_proposal_write_refused(refused, "decide");
}

#[tokio::test]
async fn mt172_proposal_application_without_its_ledger_row_is_refused() {
    let case = ProposalLedgerCase::create("n6-apply").await;
    case.record().await.expect("record the proposal");
    case.approve().await.expect("approve the proposal").expect("proposal present");
    let update_id = case.append_realizing_update().await;
    let before = case.stored().await;
    assert_eq!(before.0.len(), 1);

    let tamper = CrdtProposalLedgerTamper::arm(&case.input.proposal_id);
    let refused = case.apply(&update_id).await;
    assert_eq!(tamper.applied(), 1, "the apply statement ran without its ledger CREATE");
    drop(tamper);
    assert_eq!(case.stored().await, before, "the stored proposal and the ledger are unchanged");

    let applied = case.apply(&update_id).await.expect("positive control: the same application").expect("proposal present");
    assert_eq!(applied.applied_update_id.as_deref(), Some(update_id.as_str()));
    let (rows, after) = case.stored().await;
    assert_eq!((rows.len(), after), (1, before.1 + 1), "one proposal row and one more ledger event");
    assert_ne!(rows, before.0, "the application is stored");
    case.cleanup().await;
    assert_proposal_write_refused(refused, "apply");
}

/// The update is the one that the approved proposal describes, but nobody has applied the proposal to it yet.
#[tokio::test]
async fn mt172_message_with_an_approved_but_unapplied_proposal_is_refused() {
    let case = ProposalLedgerCase::create("n6-unapplied").await;
    case.record().await.expect("record the proposal");
    let approved = case.approve().await.expect("approve the proposal").expect("proposal present");
    assert_eq!((approved.review_state.as_str(), approved.applied_update_id.as_deref()), ("approved", None));
    let update_id = case.append_realizing_update().await;
    let column = |rows: &StoredRows, name: &str| rows.0[0][name].as_str().expect("stored text").to_owned();
    let update = case.stored_rows("kernel_crdt_updates", "update_id", &update_id, &["update_bytes_ref", "state_vector_after"]).await;
    let snapshot = case.stored_rows("kernel_crdt_snapshots", "snapshot_id",
        &format!("snapshot-{}", case.input.idempotency_key), &["snapshot_bytes_ref"]).await;
    assert_eq!((update.0.len(), snapshot.0.len()), (1, 1));
    let mut message = case.posture.message.clone();
    message.message_id = "message-n6-unapplied".into();
    message.message_span_id = "message-span-n6-unapplied".into();
    message.promotion_gate_ref = Some("promotion-gate://model-lane-message/message-n6-unapplied".into());
    message.idempotency_key = "message-key-n6-unapplied".into();
    message.replay_order_key = "0004-n6-unapplied".into();
    message.crdt_update_ref = Some(column(&update, "update_bytes_ref"));
    message.crdt_state_vector = Some(column(&update, "state_vector_after"));
    message.crdt_base_snapshot_ref = Some(column(&snapshot, "snapshot_bytes_ref"));
    message.crdt_proposal_ref = Some(format!("crdt-proposal://{}", case.input.proposal_id));

    let create = case.fixture.workspace_create().await.expect("workspace Create");
    let stored_message = || case.stored_rows("model_lane_authority", "aggregate_id", "message-n6-unapplied", &["record_kind"]);
    let before = case.stored().await;
    match create.run(case.store.record_message(message.clone())).await {
        Err(ModelLaneError::AuthorityDenied(detail)) => assert_eq!(detail, format!(
            "CX-MM-006 ModelLane CRDT authority resolution failed: crdt_proposal_ref crdt-proposal://{} \
             is not an approved applied proposal for update {update_id}", case.input.proposal_id)),
        other => panic!("an unapplied proposal must be refused, got {other:?}"),
    }
    assert_eq!(case.stored().await, before, "the proposal and the ledger are unchanged");
    assert!(stored_message().await.0.is_empty(), "no message is stored");

    case.apply(&update_id).await.expect("apply the proposal").expect("proposal present");
    let admitted = create.run(case.store.record_message(message)).await.expect("positive control: the same message after the application");
    assert!(admitted.crdt_authority_binding.is_some());
    assert_eq!(stored_message().await.0.len(), 1);
    drop(create);
    case.cleanup().await;
}

/// The receipt is written and the proposal is not: the refusal must take the receipt back with it.
#[tokio::test]
async fn mt172_unstored_proposal_transition_is_refused_and_rolls_back_its_ledger_row() {
    let case = ProposalLedgerCase::create("n6-rollback").await;
    case.record().await.expect("record the proposal");

    let before = case.stored().await;
    let tamper = CrdtProposalLedgerTamper::arm_without_transition(&case.input.proposal_id);
    let decision = case.approve().await;
    assert_eq!(tamper.applied(), 1, "the decide statement ran without its proposal UPDATE");
    drop(tamper);
    assert_proposal_write_refused(decision, "decide");
    assert_eq!(case.stored().await, before, "the decision receipt was rolled back");
    case.approve().await.expect("positive control: the same decision").expect("proposal present");
    assert_eq!(case.stored().await.1, before.1 + 1, "the decision stores one receipt");

    let update_id = case.append_realizing_update().await;
    let before = case.stored().await;
    let tamper = CrdtProposalLedgerTamper::arm_without_transition(&case.input.proposal_id);
    let application = case.apply(&update_id).await;
    assert_eq!(tamper.applied(), 1, "the apply statement ran without its proposal UPDATE");
    drop(tamper);
    assert_proposal_write_refused(application, "apply");
    assert_eq!(case.stored().await, before, "the application receipt was rolled back");
    case.apply(&update_id).await.expect("positive control: the same application").expect("proposal present");
    assert_eq!(case.stored().await.1, before.1 + 1, "the application stores one receipt");

    let before = case.stored().await;
    let tamper = CrdtProposalLedgerTamper::arm_without_transition(&case.input.proposal_id);
    let promotion = case.decide(ModelLaneCrdtProposalDecision::Promoted).await;
    assert_eq!(tamper.applied(), 1, "the promotion statement ran without its proposal UPDATE");
    drop(tamper);
    assert_proposal_write_refused(promotion, "promote");
    assert_eq!(case.stored().await, before, "both promotion receipts were rolled back");
    case.decide(ModelLaneCrdtProposalDecision::Promoted).await
        .expect("positive control: the same promotion").expect("proposal present");
    assert_eq!(case.stored().await.1, before.1 + 2, "the promotion stores its receipt pair");
    case.cleanup().await;
}

/// Replays around later transitions. An identical retry of the latest transition returns the stored
/// row; a decision that a later transition has overtaken is refused; nothing is written by either.
#[tokio::test]
async fn mt172_proposal_replays_after_later_transitions_never_write() {
    let case = ProposalLedgerCase::create("n6-replay").await;
    let overtaken = |outcome: ModelLaneResult<Option<ModelLaneCrdtProposalRecord>>, after: &str| {
        let error = outcome.expect_err("an overtaken decision is not a stored transition");
        assert!(error.to_string().contains("model-lane CRDT proposal transition is not allowed"),
            "approval replayed after {after}: {error}");
    };
    case.record().await.expect("record the proposal");

    let approved = case.approve().await.expect("approve").expect("proposal present");
    let stored = case.stored().await;
    assert_eq!(case.approve().await.expect("identical approval").expect("proposal present"), approved);
    assert_eq!(case.stored().await, stored);

    let update_id = case.append_realizing_update().await;
    let applied = case.apply(&update_id).await.expect("apply").expect("proposal present");
    assert_ne!(applied.last_transition_event_id, approved.last_transition_event_id);
    let stored = case.stored().await;
    assert_eq!(case.apply(&update_id).await.expect("identical application").expect("proposal present"), applied);
    overtaken(case.approve().await, "application");
    assert_eq!(case.stored().await, stored);

    let promoted = case.decide(ModelLaneCrdtProposalDecision::Promoted).await.expect("promote").expect("proposal present");
    assert_eq!(Some(&promoted.last_transition_event_id), promoted.promotion_accepted_event_id.as_ref());
    let stored = case.stored().await;
    assert_eq!(case.decide(ModelLaneCrdtProposalDecision::Promoted).await.expect("identical promotion")
        .expect("proposal present"), promoted);
    assert_eq!(case.apply(&update_id).await.expect("application replayed after promotion")
        .expect("proposal present"), promoted);
    overtaken(case.approve().await, "promotion");
    assert_eq!(case.stored().await, stored);
    case.cleanup().await;
}

/// The database computes the payload hash of every CRDT receipt and the hash of the proposed diff itself, from a text
/// with escaped control characters. Red when one of these hashes is written, or checked before the write, with raw
/// control characters: the claim and each later change of a lease, the snapshot, the update, and the record,
/// decision, application and promotion of a proposal.
#[tokio::test]
async fn mt172_control_characters_pass_through_leases_updates_and_proposals() {
    use handshake_core::storage::surreal::RowFilter;
    use handshake_storage_support::canonical_json::canonical_json_bytes;
    const ESC: &str = "\u{1b}[32m";
    let mut case = ProposalLedgerCase::create("control-characters").await;
    let text = format!("{ESC}approved\u{1b}[0m \u{c}\u{8}text");
    let lease_id = format!("lease-{ESC}control");
    case.input.proposal_id = format!("proposal-{ESC}control");
    case.input.idempotency_key = format!("control-{ESC}record");
    case.input.proposed_diff["value"] = json!(text);
    case.input.lease_id = lease_id.clone();
    let posture = &case.posture;
    case.lease_transition("release", &posture.lease.lease_id).await
        .expect("release the first lease").expect("open lease");
    let claimed = match case.update.run(case.store.claim_crdt_lease(NewModelLaneCrdtLease {
        lease_id: lease_id.clone(),
        lane_id: posture.lane_id.clone(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: posture.session_id.clone(),
        correlation_id: posture.trace_id.clone(),
        ttl_seconds: 3600,
        kernel_task_run_id: posture.run_id.clone(),
        idempotency_key: format!("control-{ESC}claim"),
    })).await.expect("claim the lease") {
        ModelLaneCrdtLeaseClaimOutcome::Claimed(lease) => lease,
        other => panic!("expected a new lease, got {other:?}"),
    };
    let renewed = case.lease_transition("renew", &lease_id).await.expect("renew the lease").expect("open lease");

    let recorded = case.record().await.expect("record the proposal");
    assert_eq!(recorded.proposed_diff["value"], text);
    assert_ne!(recorded.diff_sha256, sha256_hex(&canonical_json_bytes(&case.input.proposed_diff)));
    let approved = case.approve().await.expect("approve").expect("proposal present");
    let update_id = case.append_realizing_update().await;
    assert!(update_id.contains(ESC));
    let applied = case.apply(&update_id).await.expect("apply").expect("proposal present");
    let promoted = case.decide(ModelLaneCrdtProposalDecision::Promoted).await.expect("promote").expect("proposal present");
    assert_eq!(promoted.review_state, "promoted");
    let released = case.lease_transition("release", &lease_id).await.expect("release the lease").expect("open lease");

    let update = case.stored_rows("kernel_crdt_updates", "update_id", &update_id, &["update_id"]).await;
    let snapshot = case.stored_rows("kernel_crdt_snapshots", "snapshot_id",
        &format!("snapshot-{}", case.input.idempotency_key), &["snapshot_id"]).await;
    assert_eq!((update.0.len(), snapshot.0.len()), (1, 1), "the update and the snapshot are stored");
    // Each of these receipts holds a control character, so its stored hash is not the one of the raw text.
    let inspector = case.storage.test_inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger table");
    let fields = ["payload", "payload_hash"].map(|field| ledger.field(field).expect("ledger field"));
    for (name, event_id) in [
        ("claim", &claimed.last_transition_event_id),
        ("renewal", &renewed.last_transition_event_id),
        ("release", &released.last_transition_event_id),
        ("record", &recorded.recorded_event_id),
        ("approval", &approved.last_transition_event_id),
        ("application", &applied.last_transition_event_id),
        ("promotion", &promoted.last_transition_event_id),
    ] {
        let rows = inspector.project(&ledger, &fields, RowFilter::IdEquals(event_id.clone())).await.expect("read the receipt");
        assert_eq!(rows.len(), 1, "{name}");
        let row = &rows[0].values;
        assert_ne!(row["payload_hash"], json!(sha256_hex(&canonical_json_bytes(&row["payload"]))), "{name}");
    }
    drop(inspector);
    case.cleanup().await;
}

/// Nothing in the product stores a snapshot, so a proposal needs none: the stored update at its base is the base.
/// The receipt then names no snapshot, and snapshots that are stored later change nothing about the application.
#[tokio::test]
async fn mt172_proposal_without_a_snapshot_is_recorded_applied_and_promoted() {
    let case = ProposalLedgerCase::create("n6-no-snapshot").await;
    case.record().await.expect("record without a snapshot at the base");
    case.approve().await.expect("approve").expect("proposal present");
    let update_id = case.append_realizing_update_alone().await;
    let applied = case.apply(&update_id).await.expect("apply without a snapshot at the base").expect("proposal present");
    assert_eq!(applied.applied_update_id.as_deref(), Some(update_id.as_str()));
    let base = &case.posture.update;
    assert_eq!(case.named_base(&applied).await,
        [base.update_id.clone(), base.event_ledger_event_id.clone(), String::new(), String::new()]);

    let state = case.base_yjs_state(case.site().yjs_client_id.into());
    for late in ["late-snapshot", "second-late-snapshot"] {
        case.append_base_snapshot(late, &case.input.base_state_vector, state.clone()).await;
        let before = case.stored().await;
        assert_eq!(case.apply(&update_id).await.expect(late).expect("proposal present"), applied, "{late}");
        assert_eq!(case.stored().await, before, "{late}: the replay writes nothing");
    }
    let promoted = case.decide(ModelLaneCrdtProposalDecision::Promoted).await.expect("promote").expect("proposal present");
    assert_eq!((promoted.review_state.as_str(), &promoted.applied_event_id), ("promoted", &applied.applied_event_id));
    case.cleanup().await;
}

/// The base must be a stored update with exactly this state vector. Base 0 is only the empty document.
#[tokio::test]
async fn mt172_proposal_on_a_base_that_is_not_stored_is_refused() {
    let mut case = ProposalLedgerCase::create("n6-wrong-base").await;
    let valid = case.input.clone();
    let earlier = case.posture.snapshot.state_vector.clone();
    assert_ne!(earlier, valid.base_state_vector);
    let before = case.stored().await;
    for (name, base_update_seq, base_state_vector) in [
        ("the vector of another base", 2, earlier.as_str()),
        ("the empty vector on a stored base", 2, "hsk-sv1:"),
        ("a base without an update", 3, valid.base_state_vector.as_str()),
        ("base 0 with a vector that is not empty", 0, valid.base_state_vector.as_str()),
    ] {
        case.input.base_update_seq = base_update_seq;
        case.input.base_state_vector = base_state_vector.into();
        println!("{name}");
        assert_proposal_write_refused(case.record().await, "record");
        assert_eq!(case.stored().await, before, "{name}: nothing is stored");
    }
    case.input = valid;
    case.record().await.expect("positive control: the same proposal on its stored base");
    case.cleanup().await;
}

/// A snapshot is optional, but one that stands at the base must be the base: by its state vector already when the
/// proposal is recorded, by its content when the proposal is applied. Two of them are ambiguous.
#[tokio::test]
async fn mt172_proposal_with_a_snapshot_that_is_not_its_base_is_refused() {
    let case = ProposalLedgerCase::create("n6-other-vector").await;
    let state = case.base_yjs_state(case.site().yjs_client_id.into());
    case.append_base_snapshot("other-vector", &case.posture.snapshot.state_vector, state).await;
    let before = case.stored().await;
    assert_proposal_write_refused(case.record().await, "record");
    assert_eq!(case.stored().await, before, "a snapshot with another vector: nothing is stored");
    case.cleanup().await;

    let case = ProposalLedgerCase::create("n6-other-content").await;
    let other = yjs_text_state(case.site().yjs_client_id.into(), "[another text]");
    case.append_base_snapshot("other-content", &case.input.base_state_vector, other).await;
    case.record().await.expect("record: the state vector is the one of the base");
    assert_snapshot_refuses_the_application(&case, "another content").await;
    case.cleanup().await;

    let case = ProposalLedgerCase::create("n6-two-snapshots").await;
    let state = case.base_yjs_state(case.site().yjs_client_id.into());
    case.append_base_snapshot("first", &case.input.base_state_vector, state.clone()).await;
    case.append_base_snapshot("second", &case.input.base_state_vector, state).await;
    case.record().await.expect("record: both state vectors are the one of the base");
    assert_snapshot_refuses_the_application(&case, "two snapshots").await;
    case.cleanup().await;
}

/// The first proposal of an empty document has base 0 and the empty state vector; no update and no snapshot exist.
#[tokio::test]
async fn mt172_first_proposal_of_an_empty_document_is_recorded_applied_and_promoted() {
    let case = ProposalLedgerCase::create_on_an_empty_document("n6-empty").await;
    let recorded = case.record().await.expect("record on the empty document");
    assert_eq!((recorded.base_update_seq, recorded.base_state_vector.as_str()), (0, "hsk-sv1:"));
    case.approve().await.expect("approve").expect("proposal present");
    let update_id = case.append_realizing_update_alone().await;
    let applied = case.apply(&update_id).await.expect("apply on the empty document").expect("proposal present");
    assert_eq!(applied.applied_update_id.as_deref(), Some(update_id.as_str()));
    assert_eq!(case.named_base(&applied).await, ["", "", "", ""], "base 0 has neither an update nor a snapshot");
    let promoted = case.decide(ModelLaneCrdtProposalDecision::Promoted).await.expect("promote").expect("proposal present");
    assert_eq!(promoted.review_state, "promoted");
    case.cleanup().await;
}

/// A snapshot at base 0 is compared as well: it must hold the empty document.
#[tokio::test]
async fn mt172_snapshot_of_an_empty_document_must_be_empty() {
    use yrs::{Doc, ReadTxn, StateVector, Transact};
    let empty = Doc::new().transact().encode_state_as_update_v1(&StateVector::default());
    let case = ProposalLedgerCase::create_on_an_empty_document("n6-empty-snapshot").await;
    case.append_base_snapshot("empty", &case.input.base_state_vector, empty).await;
    case.record().await.expect("record on the empty document");
    case.approve().await.expect("approve").expect("proposal present");
    let update_id = case.append_realizing_update_alone().await;
    let applied = case.apply(&update_id).await.expect("apply with the empty snapshot").expect("proposal present");
    let named = case.named_base(&applied).await;
    assert_eq!((named[0].as_str(), named[1].as_str()), ("", ""));
    assert_eq!(named[2], format!("empty-{}", case.input.idempotency_key));
    assert!(!named[3].is_empty(), "the receipt names the snapshot event");
    case.cleanup().await;

    let case = ProposalLedgerCase::create_on_an_empty_document("n6-filled-snapshot").await;
    let filled = yjs_text_state(case.site().yjs_client_id.into(), "[already here]");
    case.append_base_snapshot("filled", &case.input.base_state_vector, filled).await;
    case.record().await.expect("record: the state vector is the empty one");
    assert_snapshot_refuses_the_application(&case, "a filled snapshot at base 0").await;
    case.cleanup().await;
}

/// An Update on one document does not reach a proposal of another document of the same workspace and
/// owner: it gets the same answer as for a proposal that does not exist, and writes nothing.
#[tokio::test]
async fn mt172_proposal_of_another_document_is_answered_like_an_unknown_one() {
    let case = ProposalLedgerCase::create("n6-foreign").await;
    case.record().await.expect("record the proposal");
    let other = case.fixture.create_document("Another document").await.expect("second document");
    let other_update = case.fixture.document_update(&other).await.expect("second document Update");
    let (reviewer, session) = other_update.run(case.store.authenticated_crdt_proposal_reviewer()).await
        .expect("authenticated reviewer");
    let before = case.stored().await;
    for proposal_id in [case.input.proposal_id.as_str(), "proposal-that-does-not-exist"] {
        let decided = other_update.run(case.store.decide_crdt_proposal(proposal_id,
            ModelLaneCrdtProposalDecision::Approved, &reviewer, Some("N6 review".into()), &case.posture.run_id,
            &session, "n6-foreign-decide")).await.expect("decide answers without an error");
        assert_eq!(decided, None, "decide {proposal_id}");
        let applied = other_update.run(case.store.bind_crdt_proposal_update(proposal_id,
            &case.posture.update.update_id, &case.posture.run_id, "n6-foreign-apply")).await
            .expect("apply answers without an error");
        assert_eq!(applied, None, "apply {proposal_id}");
    }
    assert_eq!(case.stored().await, before, "the stored proposal and the ledger are unchanged");
    case.approve().await.expect("positive control: the proposal's own document").expect("proposal present");
    drop(other_update);
    case.cleanup().await;
}

/// A local model writes its ledger events as `model_adapter`. When the event of the record says `operator`, the signed-in
/// user no longer sees the proposal: a decision and an application get the answer for an unknown proposal and store nothing.
#[tokio::test]
async fn mt172_proposal_whose_ledger_event_has_another_actor_kind_is_neither_decided_nor_applied() {
    let case = ProposalLedgerCase::create("n7-proposal").await;
    let recorded = case.record().await.expect("record the proposal");
    assert_eq!(recorded.actor_kind, "local_model");
    let event_id = recorded.recorded_event_id.as_str();

    assert_eq!(case.set_ledger_actor_kind(event_id, "operator").await, "model_adapter");
    let before = case.stored().await;
    assert_eq!(before.0.len(), 1, "the store owner still sees the proposal");
    assert_eq!(case.approve().await.expect("the decision answers without an error"), None);
    assert_eq!(case.stored().await, before, "the refused decision stores nothing");
    assert_eq!(case.set_ledger_actor_kind(event_id, "model_adapter").await, "operator");
    let approved = case.approve().await.expect("positive control: the same decision").expect("proposal present");
    assert_eq!(approved.review_state, "approved");

    let update_id = case.append_realizing_update().await;
    assert_eq!(case.set_ledger_actor_kind(event_id, "operator").await, "model_adapter");
    let before = case.stored().await;
    assert_eq!(case.apply(&update_id).await.expect("the application answers without an error"), None);
    assert_eq!(case.stored().await, before, "the refused application stores nothing");
    assert_eq!(case.set_ledger_actor_kind(event_id, "model_adapter").await, "operator");
    let applied = case.apply(&update_id).await.expect("positive control: the same application").expect("proposal present");
    assert_eq!(applied.applied_update_id, Some(update_id));
    case.cleanup().await;
}

/// The same for a lease, separately for the event of its claim and the event of its last transition.
#[tokio::test]
async fn mt172_lease_whose_ledger_event_has_another_actor_kind_is_not_released() {
    let case = ProposalLedgerCase::create("n7-lease").await;
    let lease_id = case.posture.lease.lease_id.clone();
    assert_eq!(case.posture.lease.actor_kind, "local_model");
    let renewed = case.lease_transition("renew", &lease_id).await.expect("renew").expect("open lease");
    assert_ne!(renewed.recorded_event_id, renewed.last_transition_event_id);

    for event_id in [&renewed.recorded_event_id, &renewed.last_transition_event_id] {
        assert_eq!(case.set_ledger_actor_kind(event_id, "operator").await, "model_adapter");
        let before = case.stored_lease(&lease_id).await;
        assert_eq!(before.0.len(), 1, "the store owner still sees the lease");
        match case.lease_transition("release", &lease_id).await {
            Err(ModelLaneError::AuthorityDenied(detail)) => assert_eq!(detail,
                "CX-MM-006 ModelLane CRDT authority resolution failed: lease transition source is unavailable in exact scope"),
            other => panic!("a lease with a changed event must be refused, got {other:?}"),
        }
        assert_eq!(case.stored_lease(&lease_id).await, before, "the refused release stores nothing");
        assert_eq!(case.set_ledger_actor_kind(event_id, "model_adapter").await, "operator");
    }

    let released = case.lease_transition("release", &lease_id).await
        .expect("positive control: the same release").expect("open lease");
    assert!(released.released_at_utc.is_some());
    case.cleanup().await;
}

/// Renew, release and expire. A write that is not stored is refused and rolled back; a transition on
/// a lease that is no longer open to it answers None without a write, as before.
#[tokio::test]
async fn mt172_unstored_lease_transition_is_refused_and_rolls_back_its_ledger_row() {
    let case = ProposalLedgerCase::create("n6-lease").await;
    let lease_id = case.posture.lease.lease_id.clone();

    let renewed = case.lease_transition_is_all_or_nothing("renew", &lease_id).await;
    assert_eq!(renewed.renewal_count, case.posture.lease.renewal_count + 1);
    let stored = case.stored_lease(&lease_id).await;
    let retried = case.lease_transition("renew", &lease_id).await.expect("identical renewal").expect("open lease");
    assert_eq!(retried, renewed);
    assert_eq!(case.stored_lease(&lease_id).await, stored, "an identical renewal writes nothing");

    let released = case.lease_transition_is_all_or_nothing("release", &lease_id).await;
    assert!(released.released_at_utc.is_some());
    let stored = case.stored_lease(&lease_id).await;
    for transition in ["release", "renew", "expire"] {
        let ended = case.lease_transition(transition, &lease_id).await.expect("a released lease is not an error");
        assert_eq!(ended, None, "{transition} after release");
    }
    let unknown = case.lease_transition("release", "lease-that-does-not-exist").await
        .expect_err("an unknown lease is refused before the statement");
    assert!(unknown.to_string().contains("lease transition source is unavailable in exact scope"), "{unknown}");
    assert_eq!(case.stored_lease(&lease_id).await, stored, "nothing is written after the release");

    let posture = &case.posture;
    let short = match case.update.run(case.store.claim_crdt_lease(NewModelLaneCrdtLease {
        lease_id: "lease-n6-short".into(),
        lane_id: posture.lane_id.clone(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: posture.session_id.clone(),
        correlation_id: posture.trace_id.clone(),
        ttl_seconds: 3,
        kernel_task_run_id: posture.run_id.clone(),
        idempotency_key: "n6-lease-short-claim".into(),
    })).await.expect("claim a short lease") {
        ModelLaneCrdtLeaseClaimOutcome::Claimed(lease) => lease,
        other => panic!("expected a new lease, got {other:?}"),
    };
    let remaining = (short.expires_at_utc - chrono::Utc::now()).to_std().unwrap_or_default();
    tokio::time::sleep(remaining + std::time::Duration::from_millis(100)).await;
    let expired = case.lease_transition_is_all_or_nothing("expire", &short.lease_id).await;
    assert_ne!(expired.last_transition_event_id, short.last_transition_event_id);
    let stored = case.stored_lease(&short.lease_id).await;
    for transition in ["expire", "renew"] {
        let ended = case.lease_transition(transition, &short.lease_id).await.expect("an expired lease is not an error");
        assert_eq!(ended, None, "{transition} after expiry");
    }
    assert_eq!(case.stored_lease(&short.lease_id).await, stored, "nothing is written after the expiry");
    case.cleanup().await;
}

/// The ledger events a lease and a proposal name in `recorded_event_id` and `last_transition_event_id`
/// cannot be deleted, not even by the store owner. Each lease link is shown on its own: after a renewal
/// the claim event is named by `recorded_event_id` only and the renewal event by
/// `last_transition_event_id` only. The last transition of a proposal is always one of its other linked
/// events too, so a refused deletion cannot show that link; there the stored field definition is read.
#[tokio::test]
async fn mt172_ledger_events_named_by_a_lease_or_a_proposal_cannot_be_deleted() {
    let case = ProposalLedgerCase::create("event-links").await;
    let lease_id = case.posture.lease.lease_id.clone();

    let renewed = case.lease_transition("renew", &lease_id).await.expect("renew").expect("open lease");
    assert_ne!(renewed.recorded_event_id, renewed.last_transition_event_id);
    for event_id in [&renewed.recorded_event_id, &renewed.last_transition_event_id] {
        case.assert_event_is_held_by(event_id, "knowledge_crdt_agent_lane_leases").await;
    }

    let proposal = case.record().await.expect("record the proposal");
    case.assert_event_is_held_by(&proposal.last_transition_event_id, "knowledge_crdt_ai_edit_proposals").await;

    let definitions = case.storage.with_data_operation(|database| Box::pin(async move {
        database.query_values::<String, ()>(
            "RETURN [
                (INFO FOR TABLE knowledge_crdt_agent_lane_leases).fields.recorded_event_id,
                (INFO FOR TABLE knowledge_crdt_agent_lane_leases).fields.last_transition_event_id,
                (INFO FOR TABLE knowledge_crdt_ai_edit_proposals).fields.last_transition_event_id
            ];",
            (),
        ).await
    })).await.expect("read the stored field definitions");
    assert_eq!(definitions.len(), 3);
    for definition in &definitions {
        assert!(definition.contains("REFERENCE ON DELETE REJECT"), "{definition}");
    }

    // Positive control: after the release no row names the renewal event, and the same statement deletes it.
    let released = case.lease_transition("release", &lease_id).await.expect("release").expect("open lease");
    assert_ne!(released.last_transition_event_id, renewed.last_transition_event_id);
    assert_eq!(case.delete_event(&renewed.last_transition_event_id).await.expect("delete an unnamed event"), 1);
    assert_eq!(case.event_rows(&renewed.last_transition_event_id).await, 0);
    for event_id in [&released.recorded_event_id, &released.last_transition_event_id] {
        case.assert_event_is_held_by(event_id, "knowledge_crdt_agent_lane_leases").await;
    }
    case.cleanup().await;
}

/// The producers' receipts carry the exact identities, contents and links of their rows. An update on a
/// head that has moved on returns the typed current head and stores nothing, and the same operation is
/// denied after its session is revoked.
#[tokio::test]
async fn mt172_stale_update_returns_the_typed_head_and_a_revoked_operation_is_denied() {
    use handshake_core::kernel::crdt::actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1};
    use handshake_core::kernel::KernelEventType;
    use handshake_core::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
    use handshake_core::storage::surreal::RowFilter;
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneCrdtUpdateAppendOutcome, NewModelLaneCrdtUpdate,
    };
    use handshake_storage_support::canonical_json::canonical_json_bytes;
    let case = ProposalLedgerCase::create("stale-head").await;
    let posture = &case.posture;
    let actor = KnowledgeActorIdV1::parse(&posture.actor_id).expect("canonical CRDT actor");
    let kernel_actor = actor.to_kernel_actor();
    assert_eq!(posture.snapshot.covered_update_seq + 1, posture.update.update_seq);
    assert_eq!(posture.snapshot.state_vector, posture.update.state_vector_before);
    assert_eq!(posture.proposal.applied_event_id.as_deref(), Some(posture.proposal.last_transition_event_id.as_str()));

    let inspector = case.storage.test_inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger table");
    let fields = ["event_sequence", "event_type", "aggregate_type", "aggregate_id", "kernel_task_run_id", "session_run_id",
        "actor_kind", "actor_id", "correlation_id", "source_component", "payload_hash", "payload"]
        .map(|field| ledger.field(field).expect("ledger field"));
    let identity = &case.fixture.identity;
    let read = case.storage.authorize_protected_resource(AuthorizationRequest {
        session_token: identity.session_token.clone(),
        channel_binding_hash: Some(identity.channel_binding_hash.clone()),
        capability_id: "fs.read".into(),
        resource_kind: ResourceKind::Workspace,
        external_resource_id: identity.workspace_id.clone(),
        action: ResourceAction::Read,
    }).await.expect("the signed-in user may read the workspace");
    let trace = json!(posture.trace_id);
    let mut update_payload_hash = serde_json::Value::Null;
    for (event_id, event_type, aggregate_type, aggregate_id, correlation, members) in [
        (&posture.snapshot.event_ledger_event_id, KernelEventType::KnowledgeCrdtSnapshotRecorded,
            "knowledge_crdt_document", &posture.crdt_document_id, serde_json::Value::Null, json!({
                "snapshot_id": posture.snapshot.snapshot_id, "snapshot_sha256": posture.snapshot.snapshot_sha256,
                "covered_update_seq": posture.snapshot.covered_update_seq, "state_vector": posture.snapshot.state_vector,
            })),
        (&posture.update.event_ledger_event_id, KernelEventType::KnowledgeCrdtUpdateRecorded,
            "knowledge_crdt_document", &posture.crdt_document_id, trace.clone(), json!({
                "update_id": posture.update.update_id, "update_seq": posture.update.update_seq,
                "update_sha256": sha256_hex(&posture.yjs_update_bytes),
                "state_vector_before": posture.update.state_vector_before,
                "state_vector_after": posture.update.state_vector_after,
            })),
        (&posture.proposal.recorded_event_id, KernelEventType::AiEditProposalRecorded,
            "knowledge_crdt_ai_edit_proposal", &posture.proposal.proposal_id, trace.clone(), json!({
                "proposal_id": posture.proposal.proposal_id, "diff_sha256": sha256_hex(&posture.approved_diff_bytes),
                "proposed_diff": posture.proposal.proposed_diff,
            })),
        // The application names the update receipt and its payload hash, read in the turn before.
        (&posture.proposal.last_transition_event_id, KernelEventType::AiEditProposalDecided,
            "knowledge_crdt_ai_edit_proposal", &posture.proposal.proposal_id, trace.clone(), json!({
                "proposal_id": posture.proposal.proposal_id, "applied_update_id": posture.update.update_id,
                "yjs_update_sha256": posture.update.update_sha256, "approved_diff_sha256": posture.proposal.diff_sha256,
                "update_event_ledger_event_id": posture.update.event_ledger_event_id,
            })),
    ] {
        let kind = event_type.as_str();
        let rows = inspector.project(&ledger, &fields, RowFilter::IdEquals(event_id.clone())).await.expect("read the receipt");
        assert_eq!(rows.len(), 1, "{kind}: the reference resolves to one receipt");
        let row = &rows[0].values;
        assert!(row["event_sequence"].as_i64().is_some_and(|sequence| sequence > 0), "{kind}");
        for (field, expected) in [
            ("event_type", json!(kind)), ("aggregate_type", json!(aggregate_type)), ("aggregate_id", json!(aggregate_id)),
            ("kernel_task_run_id", json!(posture.run_id)), ("session_run_id", json!(posture.session_id)),
            ("actor_kind", json!(kernel_actor.actor_kind())), ("actor_id", json!(kernel_actor.actor_id())),
            ("correlation_id", correlation), ("source_component", json!("model_lane_crdt")),
            ("payload_hash", json!(sha256_hex(&canonical_json_bytes(&row["payload"])))),
        ] {
            assert_eq!(row[field], expected, "{kind}: {field}");
        }
        assert_eq!(row["payload"]["document_id"], json!(posture.document_id), "{kind}");
        assert_eq!(row["payload"]["crdt_document_id"], json!(posture.crdt_document_id), "{kind}");
        for (member, expected) in members.as_object().expect("expected payload members") {
            assert_eq!(&row["payload"][member], expected, "{kind}: payload.{member}");
        }
        // The signed-in user reads the same receipt under the navigation read. The schema shows it the row
        // and its payload hash and hides the payload.
        let signed_in = case.storage.test_record_user_ledger_fields(&identity.session_token,
            &identity.channel_binding_hash, &identity.session_id, &read.grant_id, &identity.workspace_id,
            &read.resource_id, "fs.read", "navigation_read", event_id).await.expect("signed-in ledger read");
        assert_eq!(signed_in.len(), 1, "{kind}: the signed-in user reads its own receipt");
        assert_eq!(signed_in[0]["payload_hash"], row["payload_hash"], "{kind}: signed-in payload hash");
        assert!(signed_in[0]["payload"].is_null(), "{kind}: the navigation read hides the payload");
        if event_id == &posture.update.event_ledger_event_id {
            update_payload_hash = row["payload_hash"].clone();
        }
        if event_id == &posture.proposal.last_transition_event_id {
            assert_eq!(row["payload"]["update_ledger_payload_hash"], update_payload_hash, "{kind}: hash of the update receipt");
        }
    }

    let stale = NewModelLaneCrdtUpdate {
        schema_id: handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        update_id: "update-stale-head-attempt".into(),
        update_seq: posture.update.update_seq,
        update_bytes: posture.yjs_update_bytes.clone(),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: posture.session_id.clone(),
        trace_id: posture.trace_id.clone(),
        state_vector_before: posture.update.state_vector_before.clone(),
        state_vector_after: posture.update.state_vector_after.clone(),
        replay_order_key: posture.update.replay_order_key.clone(),
        dependency_update_ids: posture.update.dependency_update_ids.clone(),
        site_id: derive_knowledge_site_id(&case.fixture.identity.workspace_id, &posture.crdt_document_id, &actor).site_id,
        kernel_task_run_id: posture.run_id.clone(),
        idempotency_key: "update-stale-head-attempt".into(),
    };
    // Every update of the document and the number of all receipts, read as the store owner.
    let stored = || case.stored_rows("kernel_crdt_updates", "crdt_document_id", &posture.crdt_document_id,
        &["update_id", "update_seq", "update_sha256", "state_vector_after", "event_ledger_event_id"]);
    let before = stored().await;
    assert_eq!(before.0.len(), 2, "the base update and the applied update");
    assert_eq!(case.update.run(case.store.append_crdt_update(stale.clone())).await.expect("a stale append is an outcome"),
        ModelLaneCrdtUpdateAppendOutcome::StaleHead {
            head_update_seq: posture.update.update_seq,
            head_state_vector: posture.update.state_vector_after.clone(),
        });
    assert_eq!(stored().await, before, "a stale append stores no update and no receipt");

    // Positive control: the same operation stores the update that follows the head.
    case.append_realizing_update().await;
    let advanced = stored().await;
    assert_eq!(advanced.0.len(), 3, "the following update is stored");

    case.storage.revoke_session(&case.fixture.identity.session_id).await.expect("revoke the signed-in session");
    let revoked = stored().await;
    match case.update.run(case.store.append_crdt_update(stale)).await {
        Err(ModelLaneError::AuthorityDenied(detail)) => assert_eq!(detail, "authorization denied"),
        other => panic!("an operation of a revoked session must be denied, got {other:?}"),
    }
    assert_eq!(stored().await, revoked, "the denied append stores no update and no receipt");
    assert_eq!(revoked.0.len(), advanced.0.len(), "the revocation leaves the updates as they are");
    drop(inspector);
    case.cleanup().await;
}
