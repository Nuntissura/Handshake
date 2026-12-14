use handshake_core::kernel::crdt::identity::{CrdtAuthorityLinksV1, CrdtWorkspaceIdentityV1};
use handshake_core::kernel::crdt::persistence::{
    new_crdt_update_record, CrdtReplayMetadataV1, CrdtStorageAuthorityPosture,
    CrdtUpdateRecordInputV1, CrdtUpdateRecordV1,
};
use handshake_core::kernel::crdt::snapshot::{
    apply_crdt_compaction, build_snapshot_bounded_replay_plan, new_crdt_snapshot_record,
    plan_crdt_compaction, validate_crdt_snapshot_record, CrdtCompactionAuditMode,
    CrdtCompactionDisposition, CrdtCompactionPolicyV1, CrdtSnapshotRecordInputV1,
    CrdtSnapshotReplayError, CRDT_APPLIED_COMPACTION_SCHEMA_ID,
    CRDT_COMPACTED_UPDATE_AUDIT_SCHEMA_ID,
};
use handshake_core::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use handshake_core::storage::{
    tests::{embedded_test_backend, EmbeddedTestBackend},
    StorageError,
};
use serde_json::json;
use uuid::Uuid;

async fn surreal_or_environment_blocked() -> EmbeddedTestBackend {
    match embedded_test_backend().await {
        Ok(backend) => backend,
        Err(err) => panic!("failed to init embedded SurrealDB backend: {err:?}"),
    }
}

#[test]
fn kernel_crdt_snapshot_record_carries_state_vector_hash_and_surreal_authority() {
    let snapshot = sample_snapshot(3, &["crdt-update-2"]);

    assert_eq!(snapshot.schema_id, "hsk.kernel.crdt_snapshot_record@1");
    assert_eq!(snapshot.covered_update_seq, 3);
    assert_eq!(snapshot.state_vector, "sv-3");
    assert_eq!(
        snapshot.storage_authority,
        CrdtStorageAuthorityPosture::SurrealEventLedger
    );
    assert!(snapshot.snapshot_bytes_ref.starts_with("surreal://"));
    assert_eq!(
        snapshot.promotion_evidence_update_ids,
        vec!["crdt-update-2".to_string()]
    );

    validate_crdt_snapshot_record(&snapshot).expect("snapshot record must validate");
}

#[test]
fn kernel_crdt_snapshot_bounds_replay_to_updates_after_snapshot_cursor() {
    let snapshot = sample_snapshot(3, &["crdt-update-2"]);
    let updates = vec![
        sample_update(1, "crdt-update-1", b"update-1", "sv-0", "sv-1"),
        sample_update(2, "crdt-update-2", b"update-2", "sv-1", "sv-2"),
        sample_update(3, "crdt-update-3", b"update-3", "sv-2", "sv-3"),
        sample_update(5, "crdt-update-5", b"update-5", "sv-4", "sv-5"),
        sample_update(4, "crdt-update-4", b"update-4", "sv-3", "sv-4"),
    ];

    let plan = build_snapshot_bounded_replay_plan(&snapshot, &updates)
        .expect("snapshot must bound replay");

    assert_eq!(plan.base_snapshot_id, "snapshot-3");
    assert_eq!(plan.base_snapshot_state_vector, "sv-3");
    assert_eq!(plan.replay_from_update_seq, 4);
    assert_eq!(plan.ordered_updates.len(), 2);
    assert_eq!(plan.ordered_updates[0].update_seq, 4);
    assert_eq!(plan.ordered_updates[1].update_seq, 5);
    assert_eq!(plan.final_state_vector, "sv-5");
}

#[test]
fn kernel_crdt_snapshot_replay_rejects_gap_after_snapshot_cursor() {
    let snapshot = sample_snapshot(3, &["crdt-update-2"]);
    let updates = vec![
        sample_update(1, "crdt-update-1", b"update-1", "sv-0", "sv-1"),
        sample_update(3, "crdt-update-3", b"update-3", "sv-2", "sv-3"),
        sample_update(5, "crdt-update-5", b"update-5", "sv-4", "sv-5"),
    ];

    let error = build_snapshot_bounded_replay_plan(&snapshot, &updates)
        .expect_err("gap after snapshot must fail bounded replay");
    assert!(matches!(
        error,
        CrdtSnapshotReplayError::SequenceGap {
            expected: 4,
            found: 5
        }
    ));
}

#[test]
fn kernel_crdt_compaction_compacts_old_updates_but_retains_promotion_evidence() {
    let snapshot = sample_snapshot(3, &["crdt-update-2"]);
    let updates = vec![
        sample_update(1, "crdt-update-1", b"update-1", "sv-0", "sv-1"),
        sample_update(2, "crdt-update-2", b"update-2", "sv-1", "sv-2"),
        sample_update(3, "crdt-update-3", b"update-3", "sv-2", "sv-3"),
        sample_update(4, "crdt-update-4", b"update-4", "sv-3", "sv-4"),
    ];

    let plan = plan_crdt_compaction(&snapshot, &updates, &sample_policy())
        .expect("compaction plan must preserve audit and promotion evidence");

    let promotion = plan
        .decisions
        .iter()
        .find(|decision| decision.update_id == "crdt-update-2")
        .expect("promotion evidence update must have decision");
    assert_eq!(
        promotion.disposition,
        CrdtCompactionDisposition::RetainPromotionEvidence
    );
    assert!(plan.decisions.iter().any(|decision| {
        decision.update_id == "crdt-update-1"
            && decision.disposition == CrdtCompactionDisposition::CompactWithAudit
            && decision.audit_ref.starts_with("eventledger://")
    }));
    assert!(plan.decisions.iter().any(|decision| {
        decision.update_id == "crdt-update-4"
            && decision.disposition == CrdtCompactionDisposition::RetainForReplay
    }));
}

#[test]
fn kernel_crdt_compaction_policy_cannot_drop_promotion_evidence() {
    let snapshot = sample_snapshot(3, &["crdt-update-2"]);
    let updates = vec![sample_update(
        2,
        "crdt-update-2",
        b"update-2",
        "sv-1",
        "sv-2",
    )];
    let mut unsafe_policy = sample_policy();
    unsafe_policy.preserve_promotion_evidence = false;

    let error = plan_crdt_compaction(&snapshot, &updates, &unsafe_policy)
        .expect_err("unsafe compaction policy must fail");
    assert!(matches!(
        error,
        CrdtSnapshotReplayError::PromotionEvidenceWouldBeDropped {
            update_id
        } if update_id == "crdt-update-2"
    ));
}

#[tokio::test]
async fn kernel_crdt_snapshot_persists_in_surreal_and_bounds_replay_after_restart() {
    let backend = surreal_or_environment_blocked().await;
    let db = backend.database.clone();
    let suffix = Uuid::now_v7().simple().to_string();
    let mut update =
        sample_update_for_workspace(&suffix, 4, "crdt-update-4", b"update-4", "sv-3", "sv-4");
    let mut snapshot = sample_snapshot_for_workspace(&suffix, 3, &["crdt-update-2"]);
    snapshot.event_ledger_event_id =
        append_kernel_crdt_event(db.as_ref(), &suffix, &snapshot.snapshot_id, "snapshot").await;
    update.event_ledger_event_id =
        append_kernel_crdt_event(db.as_ref(), &suffix, &update.update_id, "update").await;

    db.append_kernel_crdt_snapshot(snapshot.clone(), b"snapshot-state-3".to_vec())
        .await
        .expect("append CRDT snapshot to SurrealDB");
    db.append_kernel_crdt_update(update.clone(), b"update-4".to_vec())
        .await
        .expect("append CRDT update after snapshot");

    let snapshots = db
        .list_kernel_crdt_snapshots(
            &snapshot.workspace_id,
            &snapshot.document_id,
            &snapshot.crdt_document_id,
        )
        .await
        .expect("list persisted CRDT snapshots");
    let updates = db
        .list_kernel_crdt_updates(
            &update.workspace_id,
            &update.document_id,
            &update.crdt_document_id,
        )
        .await
        .expect("list persisted CRDT updates");
    let bounded = build_snapshot_bounded_replay_plan(&snapshots[0], &updates)
        .expect("persisted snapshot bounds replay");

    assert_eq!(snapshots[0].snapshot_id, snapshot.snapshot_id);
    assert_eq!(bounded.base_snapshot_state_vector, "sv-3");
    assert_eq!(bounded.final_state_vector, "sv-4");
    assert_eq!(bounded.ordered_updates[0].update_id, "crdt-update-4");
    assert_eq!(
        db.read_kernel_crdt_snapshot_bytes(&snapshot.snapshot_bytes_ref)
            .await
            .expect("read CRDT snapshot bytes"),
        b"snapshot-state-3".to_vec()
    );
    assert_eq!(
        db.read_kernel_crdt_update_bytes(&update.update_bytes_ref)
            .await
            .expect("read post-snapshot CRDT update bytes"),
        b"update-4".to_vec()
    );
}

#[tokio::test]
async fn kernel_crdt_snapshot_persistence_rejects_missing_eventledger_ref() {
    let backend = surreal_or_environment_blocked().await;
    let db = backend.database.clone();
    let suffix = Uuid::now_v7().simple().to_string();
    let missing_event = sample_snapshot_for_workspace(&suffix, 3, &["crdt-update-2"]);

    let error = db
        .append_kernel_crdt_snapshot(missing_event, b"snapshot-state-3".to_vec())
        .await
        .expect_err("CRDT snapshots must cite an existing EventLedger event");
    assert!(matches!(
        error,
        StorageError::Validation(message)
            if message.contains("kernel CRDT EventLedger event ref is missing")
    ));
}

// ---------------------------------------------------------------------------
// MT-172 batch-11 item 6: apply_crdt_compaction plan validation (WP-1 98efa4d0
// kernel/crdt/snapshot.rs:391-525). Pure plan validation plus the embedded
// SurrealDB path (the WP-1 consumer was a retired PostgreSQL test).
// ---------------------------------------------------------------------------

fn four_sample_updates() -> Vec<CrdtUpdateRecordV1> {
    vec![
        sample_update(1, "crdt-update-1", b"update-1", "sv-0", "sv-1"),
        sample_update(2, "crdt-update-2", b"update-2", "sv-1", "sv-2"),
        sample_update(3, "crdt-update-3", b"update-3", "sv-2", "sv-3"),
        sample_update(4, "crdt-update-4", b"update-4", "sv-3", "sv-4"),
    ]
}

#[test]
fn kernel_crdt_apply_compaction_drops_only_audited_covered_updates() {
    let snapshot = sample_snapshot(3, &["crdt-update-2"]);
    let updates = four_sample_updates();
    let plan = plan_crdt_compaction(&snapshot, &updates, &sample_policy()).expect("plan");

    let applied = apply_crdt_compaction(&snapshot, &updates, &plan).expect("valid plan applies");

    assert_eq!(applied.schema_id, CRDT_APPLIED_COMPACTION_SCHEMA_ID);
    assert_eq!(applied.snapshot_id, snapshot.snapshot_id);
    assert_eq!(applied.snapshot_sha256, snapshot.snapshot_sha256);
    assert_eq!(
        applied
            .retained_updates
            .iter()
            .map(|update| update.update_id.as_str())
            .collect::<Vec<_>>(),
        vec!["crdt-update-2", "crdt-update-4"],
        "promotion evidence and replay-required updates are retained"
    );
    assert_eq!(
        applied
            .compacted_update_audits
            .iter()
            .map(|audit| audit.update_id.as_str())
            .collect::<Vec<_>>(),
        vec!["crdt-update-1", "crdt-update-3"]
    );
    for audit in &applied.compacted_update_audits {
        assert_eq!(audit.schema_id, CRDT_COMPACTED_UPDATE_AUDIT_SCHEMA_ID);
        assert_eq!(
            audit.audit_ref,
            format!(
                "eventledger://{}/{}",
                audit.event_ledger_stream_id, audit.event_ledger_event_id
            )
        );
    }
    assert_eq!(applied.final_state_vector, "sv-4");
}

#[test]
fn kernel_crdt_apply_compaction_rejects_invalid_plans_before_dropping_updates() {
    let snapshot = sample_snapshot(3, &["crdt-update-2"]);
    let updates = four_sample_updates();
    let plan = plan_crdt_compaction(&snapshot, &updates, &sample_policy()).expect("plan");

    let mut wrong_schema = plan.clone();
    wrong_schema.schema_id = "hsk.kernel.crdt_compaction_plan@0".to_string();
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &wrong_schema),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan { field: "schema_id", .. })
    ));

    let mut wrong_snapshot = plan.clone();
    wrong_snapshot.snapshot_id = "snapshot-forged".to_string();
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &wrong_snapshot),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan { field: "snapshot_id", .. })
    ));

    let mut duplicate = plan.clone();
    duplicate.decisions.push(duplicate.decisions[0].clone());
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &duplicate),
        Err(CrdtSnapshotReplayError::DuplicateCompactionDecision { update_id })
            if update_id == "crdt-update-1"
    ));

    let mut missing = plan.clone();
    missing.decisions.retain(|decision| decision.update_id != "crdt-update-3");
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &missing),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan { field: "decisions", .. })
    ));

    let mut renamed = plan.clone();
    for decision in &mut renamed.decisions {
        if decision.update_id == "crdt-update-3" {
            decision.update_id = "crdt-update-unknown".to_string();
        }
    }
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &renamed),
        Err(CrdtSnapshotReplayError::MissingCompactionDecision { update_id })
            if update_id == "crdt-update-3"
    ));

    let mut wrong_seq = plan.clone();
    wrong_seq.decisions[0].update_seq = 99;
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &wrong_seq),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan {
            field: "decisions[].update_seq",
            ..
        })
    ));

    let mut forged_audit = plan.clone();
    forged_audit.decisions[0].audit_ref = "eventledger://forged/evt-forged".to_string();
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &forged_audit),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan {
            field: "decisions[].audit_ref",
            ..
        })
    ));

    let mut drops_evidence = plan.clone();
    for decision in &mut drops_evidence.decisions {
        if decision.update_id == "crdt-update-2" {
            decision.disposition = CrdtCompactionDisposition::CompactWithAudit;
        }
    }
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &drops_evidence),
        Err(CrdtSnapshotReplayError::PromotionEvidenceWouldBeDropped { update_id })
            if update_id == "crdt-update-2"
    ));

    let mut compacts_replay_required = plan.clone();
    for decision in &mut compacts_replay_required.decisions {
        if decision.update_id == "crdt-update-4" {
            decision.disposition = CrdtCompactionDisposition::CompactWithAudit;
        }
    }
    assert!(matches!(
        apply_crdt_compaction(&snapshot, &updates, &compacts_replay_required),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan {
            field: "decisions[].disposition",
            ..
        })
    ));
}

#[tokio::test]
async fn kernel_crdt_apply_compaction_validates_plans_over_persisted_surreal_records() {
    let backend = surreal_or_environment_blocked().await;
    let db = backend.database.clone();
    let suffix = Uuid::now_v7().simple().to_string();
    for (seq, update_id, bytes, before, after) in [
        (1u64, "crdt-update-1", b"update-1".as_slice(), "sv-0", "sv-1"),
        (2, "crdt-update-2", b"update-2".as_slice(), "sv-1", "sv-2"),
        (3, "crdt-update-3", b"update-3".as_slice(), "sv-2", "sv-3"),
        (4, "crdt-update-4", b"update-4".as_slice(), "sv-3", "sv-4"),
    ] {
        let mut update =
            sample_update_for_workspace(&suffix, seq, update_id, bytes, before, after);
        update.event_ledger_event_id =
            append_kernel_crdt_event(db.as_ref(), &suffix, update_id, "update").await;
        db.append_kernel_crdt_update(update, bytes.to_vec())
            .await
            .expect("append CRDT update to SurrealDB");
    }
    let mut snapshot = sample_snapshot_for_workspace(&suffix, 3, &["crdt-update-2"]);
    snapshot.event_ledger_event_id =
        append_kernel_crdt_event(db.as_ref(), &suffix, &snapshot.snapshot_id, "snapshot").await;
    db.append_kernel_crdt_snapshot(snapshot.clone(), b"snapshot-state-3".to_vec())
        .await
        .expect("append CRDT snapshot to SurrealDB");

    let snapshots = db
        .list_kernel_crdt_snapshots(
            &snapshot.workspace_id,
            &snapshot.document_id,
            &snapshot.crdt_document_id,
        )
        .await
        .expect("list persisted CRDT snapshots");
    let updates = db
        .list_kernel_crdt_updates(
            &snapshot.workspace_id,
            &snapshot.document_id,
            &snapshot.crdt_document_id,
        )
        .await
        .expect("list persisted CRDT updates");
    assert_eq!(updates.len(), 4);
    let plan = plan_crdt_compaction(&snapshots[0], &updates, &sample_policy())
        .expect("plan over persisted records");

    let applied = apply_crdt_compaction(&snapshots[0], &updates, &plan)
        .expect("valid plan applies over persisted records");
    assert_eq!(
        applied
            .retained_updates
            .iter()
            .map(|update| update.update_id.as_str())
            .collect::<Vec<_>>(),
        vec!["crdt-update-2", "crdt-update-4"]
    );
    assert_eq!(applied.compacted_update_audits.len(), 2);
    for audit in &applied.compacted_update_audits {
        let persisted = updates
            .iter()
            .find(|update| update.update_id == audit.update_id)
            .expect("audit names a persisted update");
        assert_eq!(audit.update_sha256, persisted.update_sha256);
        assert_eq!(
            audit.audit_ref,
            format!(
                "eventledger://{}/{}",
                persisted.event_ledger_stream_id, persisted.event_ledger_event_id
            ),
            "audit ref binds the persisted EventLedger event"
        );
    }
    assert_eq!(applied.final_state_vector, "sv-4");

    let mut forged = plan.clone();
    forged.decisions[0].audit_ref = format!("eventledger://event-ledger-stream-{suffix}/evt-forged");
    assert!(matches!(
        apply_crdt_compaction(&snapshots[0], &updates, &forged),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan {
            field: "decisions[].audit_ref",
            ..
        })
    ));
    let mut cross_snapshot = plan.clone();
    cross_snapshot.snapshot_id = format!("snapshot-{suffix}-forged");
    assert!(matches!(
        apply_crdt_compaction(&snapshots[0], &updates, &cross_snapshot),
        Err(CrdtSnapshotReplayError::InvalidCompactionPlan { field: "snapshot_id", .. })
    ));
    let after = db
        .list_kernel_crdt_updates(
            &snapshot.workspace_id,
            &snapshot.document_id,
            &snapshot.crdt_document_id,
        )
        .await
        .expect("re-list persisted CRDT updates");
    assert_eq!(after, updates, "rejected plans leave the persisted update set unchanged");
}

async fn append_kernel_crdt_event(
    db: &(dyn handshake_core::storage::Database + '_),
    suffix: &str,
    item_id: &str,
    item_kind: &str,
) -> String {
    let event = NewKernelEvent::builder(
        format!("KTR-CRDT-SNAPSHOT-{suffix}"),
        format!("SR-CRDT-SNAPSHOT-{suffix}"),
        KernelEventType::ArtifactStored,
        KernelActor::System("kernel-crdt-snapshot-test".to_string()),
    )
    .aggregate(format!("kernel_crdt_{item_kind}"), item_id.to_string())
    .idempotency_key(format!("kernel-crdt-{item_kind}:{suffix}:{item_id}"))
    .source_component("kernel_crdt_snapshot_test")
    .payload(json!({
        "suffix": suffix,
        "item_id": item_id,
        "item_kind": item_kind
    }))
    .build()
    .expect("valid CRDT snapshot EventLedger event");

    db.append_kernel_event(event)
        .await
        .expect("append CRDT snapshot EventLedger event")
        .event_id
}

fn sample_snapshot(
    covered_update_seq: u64,
    promotion_evidence_update_ids: &[&str],
) -> handshake_core::kernel::crdt::snapshot::CrdtSnapshotRecordV1 {
    let identity = sample_identity();
    new_crdt_snapshot_record(CrdtSnapshotRecordInputV1 {
        identity: &identity,
        snapshot_id: &format!("snapshot-{covered_update_seq}"),
        covered_update_seq,
        snapshot_bytes: format!("snapshot-state-{covered_update_seq}").as_bytes(),
        snapshot_bytes_ref: &format!(
            "surreal://kernel_crdt_snapshots/snapshot-{covered_update_seq}/snapshot_bytes"
        ),
        state_vector: &format!("sv-{covered_update_seq}"),
        event_ledger_event_id: &format!("evt-snapshot-{covered_update_seq}"),
        promotion_evidence_update_ids,
    })
}

fn sample_update(
    update_seq: u64,
    update_id: &str,
    update_bytes: &[u8],
    state_vector_before: &str,
    state_vector_after: &str,
) -> CrdtUpdateRecordV1 {
    let identity = sample_identity();
    new_crdt_update_record(CrdtUpdateRecordInputV1 {
        identity: &identity,
        update_id,
        update_seq,
        update_bytes,
        update_bytes_ref: &format!("surreal://kernel_crdt_updates/{update_id}/update_bytes"),
        session_id: "session-kernel-builder",
        trace_id: &format!("trace-{update_id}"),
        state_vector_before,
        state_vector_after,
        replay_metadata: CrdtReplayMetadataV1 {
            replay_order_key: format!("workspace-kernel/document-kernel/{update_seq:020}"),
            dependency_update_ids: Vec::new(),
            encoding: "yjs-update-v1".to_string(),
            schema_version: "kernel-crdt-update-v1".to_string(),
        },
        event_ledger_event_id: &format!("evt-{update_id}"),
    })
}

fn sample_snapshot_for_workspace(
    suffix: &str,
    covered_update_seq: u64,
    promotion_evidence_update_ids: &[&str],
) -> handshake_core::kernel::crdt::snapshot::CrdtSnapshotRecordV1 {
    let mut identity = sample_identity();
    identity.workspace_id = format!("workspace-kernel-{suffix}");
    identity.document_id = format!("document-kernel-{suffix}");
    identity.crdt_document_id = format!("crdt-document-kernel-{suffix}");
    identity.authority_links.event_ledger_stream_id = format!("event-ledger-stream-{suffix}");
    new_crdt_snapshot_record(CrdtSnapshotRecordInputV1 {
        identity: &identity,
        snapshot_id: &format!("snapshot-{suffix}-{covered_update_seq}"),
        covered_update_seq,
        snapshot_bytes: format!("snapshot-state-{covered_update_seq}").as_bytes(),
        snapshot_bytes_ref: &format!(
            "surreal://kernel_crdt_snapshots/{}/snapshot-{covered_update_seq}/snapshot_bytes",
            identity.crdt_document_id
        ),
        state_vector: &format!("sv-{covered_update_seq}"),
        event_ledger_event_id: &format!("evt-{suffix}-snapshot-{covered_update_seq}"),
        promotion_evidence_update_ids,
    })
}

fn sample_update_for_workspace(
    suffix: &str,
    update_seq: u64,
    update_id: &str,
    update_bytes: &[u8],
    state_vector_before: &str,
    state_vector_after: &str,
) -> CrdtUpdateRecordV1 {
    let mut identity = sample_identity();
    identity.workspace_id = format!("workspace-kernel-{suffix}");
    identity.document_id = format!("document-kernel-{suffix}");
    identity.crdt_document_id = format!("crdt-document-kernel-{suffix}");
    identity.authority_links.event_ledger_stream_id = format!("event-ledger-stream-{suffix}");
    new_crdt_update_record(CrdtUpdateRecordInputV1 {
        identity: &identity,
        update_id,
        update_seq,
        update_bytes,
        update_bytes_ref: &format!(
            "surreal://kernel_crdt_updates/{}/{update_id}/update_bytes",
            identity.crdt_document_id
        ),
        session_id: "session-kernel-builder",
        trace_id: &format!("trace-{suffix}-{update_id}"),
        state_vector_before,
        state_vector_after,
        replay_metadata: CrdtReplayMetadataV1 {
            replay_order_key: format!(
                "{}/{}/{update_seq:020}",
                identity.workspace_id, identity.document_id
            ),
            dependency_update_ids: Vec::new(),
            encoding: "yjs-update-v1".to_string(),
            schema_version: "kernel-crdt-update-v1".to_string(),
        },
        event_ledger_event_id: &format!("evt-{suffix}-{update_id}"),
    })
}

fn sample_policy() -> CrdtCompactionPolicyV1 {
    CrdtCompactionPolicyV1 {
        policy_id: "kernel-crdt-compaction-policy-v1".to_string(),
        compact_through_update_seq: 3,
        audit_mode: CrdtCompactionAuditMode::EventLedgerAuditRefs,
        preserve_promotion_evidence: true,
    }
}

fn sample_identity() -> CrdtWorkspaceIdentityV1 {
    CrdtWorkspaceIdentityV1 {
        schema_id: "hsk.kernel.crdt_workspace_identity@1".to_string(),
        workspace_id: "workspace-kernel".to_string(),
        document_id: "document-kernel".to_string(),
        crdt_document_id: "crdt-document-kernel".to_string(),
        actor_id: "actor-kernel-builder".to_string(),
        actor_kind: "model".to_string(),
        crdt_site_id: "site-kernel-builder".to_string(),
        crdt_client_id: "client-kernel-builder".to_string(),
        document_schema_id: "hsk.kernel.crdt_document@1".to_string(),
        authority_links: CrdtAuthorityLinksV1 {
            work_item_id: "WP-KERNEL-002-CRDT-Workspace-Write-Box-Preuse-Hardening-v1/MT-012"
                .to_string(),
            action_trace_id: "trace-crdt-workspace".to_string(),
            artifact_proposal_id: "artifact-proposal-crdt".to_string(),
            role_mailbox_thread_id: "role-mailbox-thread-crdt".to_string(),
            dcc_projection_id: "dcc-crdt-projection".to_string(),
            event_ledger_stream_id: "event-ledger-stream-crdt".to_string(),
        },
    }
}
