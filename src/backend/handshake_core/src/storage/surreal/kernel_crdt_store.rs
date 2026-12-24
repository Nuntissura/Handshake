//! Durable embedded-SurrealDB persistence for kernel CRDT updates and snapshots.

use sha2::{Digest, Sha256};
use surrealdb::types::{Bytes, RecordId, RecordIdKey, SurrealValue, Value};

use super::{event_ledger, SurrealStorage};
use crate::kernel::crdt::{
    persistence::{
        validate_crdt_update_record, CrdtReplayMetadataV1, CrdtStorageAuthorityPosture,
        CrdtUpdateRecordV1,
    },
    snapshot::{validate_crdt_snapshot_record, CrdtSnapshotRecordV1},
};
use crate::kernel::NewKernelEvent;
use crate::storage::{StorageError, StorageResult};

const UPDATE_TABLE: &str = "kernel_crdt_updates";
const SNAPSHOT_TABLE: &str = "kernel_crdt_snapshots";
const EVENT_TABLE: &str = "kernel_event_ledger";

/// The columns of [`UpdateRow`] without the bytes of the change.
macro_rules! update_columns {
    () => {
        "schema_id, workspace_id, document_id, crdt_document_id, update_id, update_seq, update_sha256, update_bytes_ref, actor_id, actor_kind, session_id, trace_id, state_vector_before, state_vector_after, replay_metadata_json, event_ledger_stream_id, event_ledger_event_id, storage_authority"
    };
}

/// The newest update of a draft, read backwards from `idx_kernel_crdt_updates_seq`.
///
/// The check of `update_sha256` is always true, the schema asserts it. It has to stay: for a
/// record user SurrealDB 3.2.0 ignores a LIMIT that the index scan serves alone until it has read
/// up to 1000 updates and has checked the right on each of them. With a condition that the index
/// does not cover, the scan reads four updates at a time and stops after the first.
const HEAD_UPDATE: &str = concat!(
    "SELECT ",
    update_columns!(),
    " FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND string::len(update_sha256) = 64 ORDER BY update_seq DESC LIMIT 1;"
);
const UPDATE_BY_ID: &str = concat!(
    "SELECT ",
    update_columns!(),
    " FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND update_id = $update_id LIMIT 1;"
);
const UPDATES_AFTER: &str = concat!(
    "SELECT ",
    update_columns!(),
    ", update_bytes FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND update_seq > $since_update_seq ORDER BY update_seq ASC;"
);

#[derive(SurrealValue)]
struct UpdateRow {
    schema_id: String,
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    update_id: String,
    update_seq: i64,
    update_sha256: String,
    update_bytes_ref: String,
    actor_id: String,
    actor_kind: String,
    session_id: String,
    trace_id: String,
    state_vector_before: String,
    state_vector_after: String,
    replay_metadata_json: serde_json::Value,
    event_ledger_stream_id: String,
    event_ledger_event_id: RecordId,
    storage_authority: String,
}

#[derive(SurrealValue)]
struct UpdateBytesRow {
    #[surreal(flatten)]
    update: UpdateRow,
    update_bytes: Bytes,
}

#[derive(SurrealValue)]
struct SnapshotRow {
    schema_id: String,
    snapshot_id: String,
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    covered_update_seq: i64,
    state_vector: String,
    snapshot_sha256: String,
    snapshot_bytes_ref: String,
    actor_id: String,
    actor_kind: String,
    event_ledger_stream_id: String,
    event_ledger_event_id: RecordId,
    promotion_evidence_update_ids: Vec<String>,
    storage_authority: String,
}

#[derive(SurrealValue)]
struct UpdateWriteBindings {
    record: RecordId,
    schema_id: String,
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    update_id: String,
    update_seq: i64,
    update_sha256: String,
    update_bytes_ref: String,
    update_bytes: Bytes,
    actor_id: String,
    actor_kind: String,
    session_id: String,
    trace_id: String,
    state_vector_before: String,
    state_vector_after: String,
    replay_metadata_json: serde_json::Value,
    event_ledger_stream_id: String,
    event_ledger_event_id: RecordId,
    storage_authority: String,
}

#[derive(SurrealValue)]
struct UpdateWithEventBindings {
    update: UpdateWriteBindings,
    event: event_ledger::LedgerWrite,
    // Bare copies: only bare parameters fold into index lookups.
    event_key: String,
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    update_id: String,
}

#[derive(SurrealValue)]
struct SnapshotWriteBindings {
    record: RecordId,
    schema_id: String,
    snapshot_id: String,
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    covered_update_seq: i64,
    state_vector: String,
    snapshot_sha256: String,
    snapshot_bytes_ref: String,
    snapshot_bytes: Bytes,
    actor_id: String,
    actor_kind: String,
    event_ledger_stream_id: String,
    event_ledger_event_id: RecordId,
    promotion_evidence_update_ids: Vec<String>,
    storage_authority: String,
}

#[derive(SurrealValue)]
struct IdentityBindings {
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
}

#[derive(SurrealValue)]
struct UpdateIdBindings {
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    update_id: String,
}

#[derive(SurrealValue)]
struct UpdatesAfterBindings {
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    since_update_seq: i64,
}

#[derive(SurrealValue)]
struct BytesRefBinding {
    bytes_ref: String,
}

#[derive(SurrealValue)]
struct BytesRow {
    bytes: Bytes,
}

/// Checks one update and its bytes and binds them for the write.
fn update_bindings(
    record: &CrdtUpdateRecordV1,
    update_bytes: Vec<u8>,
) -> StorageResult<UpdateWriteBindings> {
    validate_crdt_update_record(record)
        .map_err(|_| StorageError::Validation("invalid kernel CRDT update record"))?;
    if sha256_hex(&update_bytes) != record.update_sha256 {
        return Err(StorageError::Validation(
            "kernel CRDT update bytes do not match update_sha256",
        ));
    }
    let update_seq = i64::try_from(record.update_seq)
        .map_err(|_| StorageError::Validation("kernel CRDT update sequence too large"))?;
    let event_id = required_event_id(&record.event_ledger_event_id)?;
    Ok(UpdateWriteBindings {
        record: RecordId::new(
            UPDATE_TABLE,
            composite_id(
                "KCU",
                &[
                    &record.workspace_id,
                    &record.document_id,
                    &record.crdt_document_id,
                    &record.update_id,
                ],
            ),
        ),
        schema_id: record.schema_id.clone(),
        workspace_id: record.workspace_id.clone(),
        document_id: record.document_id.clone(),
        crdt_document_id: record.crdt_document_id.clone(),
        update_id: record.update_id.clone(),
        update_seq,
        update_sha256: record.update_sha256.clone(),
        update_bytes_ref: record.update_bytes_ref.clone(),
        update_bytes: Bytes::from(update_bytes),
        actor_id: record.actor_id.clone(),
        actor_kind: record.actor_kind.clone(),
        session_id: record.session_id.clone(),
        trace_id: record.trace_id.clone(),
        state_vector_before: record.state_vector_before.clone(),
        state_vector_after: record.state_vector_after.clone(),
        replay_metadata_json: serde_json::to_value(&record.replay_metadata)?,
        event_ledger_stream_id: record.event_ledger_stream_id.clone(),
        event_ledger_event_id: RecordId::new(EVENT_TABLE, event_id),
        storage_authority: authority_str(record.storage_authority).to_owned(),
    })
}

pub(crate) async fn append_update(
    storage: &SurrealStorage,
    record: CrdtUpdateRecordV1,
    update_bytes: Vec<u8>,
) -> StorageResult<CrdtUpdateRecordV1> {
    let bindings = update_bindings(&record, update_bytes)?;
    let result: Result<Vec<UpdateRow>, _> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values_at(
                        "IF !record::exists($event_ledger_event_id) { THROW 'HSK-CRDT-EVENT-MISSING'; }; \
                         IF (SELECT VALUE id FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND update_id = $update_id LIMIT 1)[0] != NONE { \
                             RETURN SELECT * FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND update_id = $update_id LIMIT 1; \
                         } ELSE { \
                             RETURN CREATE $record CONTENT { schema_id: $schema_id, workspace_id: $workspace_id, document_id: $document_id, crdt_document_id: $crdt_document_id, update_id: $update_id, update_seq: $update_seq, update_sha256: $update_sha256, update_bytes_ref: $update_bytes_ref, update_bytes: $update_bytes, actor_id: $actor_id, actor_kind: $actor_kind, session_id: $session_id, trace_id: $trace_id, state_vector_before: $state_vector_before, state_vector_after: $state_vector_after, replay_metadata_json: $replay_metadata_json, event_ledger_stream_id: $event_ledger_stream_id, event_ledger_event_id: $event_ledger_event_id, storage_authority: $storage_authority }; \
                         };",
                        bindings,
                        1,
                    )
                    .await
            })
        })
        .await;
    let stored = result
        .map_err(map_write_error)?
        .into_iter()
        .next()
        .ok_or_else(|| StorageError::Database("kernel CRDT update write returned no row".into()))
        .and_then(map_update)?;
    if stored != record {
        return Err(StorageError::Conflict(
            "kernel CRDT update idempotency conflict",
        ));
    }
    Ok(stored)
}

/// Writes one update and its EventLedger event in one transaction: a refused update leaves no
/// event, and a refused event leaves no update. The store sets the event id of `record`.
///
/// An update that is stored already is read back and writes nothing. An equal event without an
/// update, as an earlier crash between two transactions could leave it, becomes the event of this
/// update.
pub(crate) async fn append_update_with_event(
    storage: &SurrealStorage,
    mut record: CrdtUpdateRecordV1,
    update_bytes: Vec<u8>,
    event: NewKernelEvent,
) -> StorageResult<CrdtUpdateRecordV1> {
    let (candidate, event) = event_ledger::prepare_event(event)?;
    record.event_ledger_event_id = candidate.event_id;
    let bindings = UpdateWithEventBindings {
        update: update_bindings(&record, update_bytes)?,
        event_key: event.idempotency_key.clone(),
        event,
        workspace_id: record.workspace_id.clone(),
        document_id: record.document_id.clone(),
        crdt_document_id: record.crdt_document_id.clone(),
        update_id: record.update_id.clone(),
    };
    let result: Result<Vec<UpdateRow>, _> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                // A record user's CREATE that the table permissions deny returns no row and no
                // error. The THROW makes it an error, so that the transaction writes nothing.
                database
                    .query_values_at(
                        "BEGIN TRANSACTION; \
                         LET $stored_update = (SELECT VALUE id FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND update_id = $update_id LIMIT 1)[0]; \
                         IF $stored_update = NONE { \
                             LET $stored_event = (SELECT id, event_version, kernel_task_run_id, session_run_id, aggregate_type, aggregate_id, event_type, actor_kind, actor_id, causation_id, correlation_id, payload_hash, source_component FROM kernel_event_ledger WHERE idempotency_key = $event_key LIMIT 1)[0]; \
                             IF $stored_event != NONE { \
                                 IF $stored_event.event_version != $event.event_version \
                                     OR $stored_event.kernel_task_run_id != $event.kernel_task_run_id \
                                     OR $stored_event.session_run_id != $event.session_run_id \
                                     OR $stored_event.aggregate_type != $event.aggregate_type \
                                     OR $stored_event.aggregate_id != $event.aggregate_id \
                                     OR $stored_event.event_type != $event.event_type \
                                     OR $stored_event.actor_kind != $event.actor_kind \
                                     OR $stored_event.actor_id != $event.actor_id \
                                     OR $stored_event.causation_id != $event.causation_id \
                                     OR $stored_event.correlation_id != $event.correlation_id \
                                     OR $stored_event.payload_hash != $event.payload_hash \
                                     OR $stored_event.source_component != $event.source_component { \
                                     THROW 'HSK-EVENT-LEDGER-IDEMPOTENCY-CONFLICT'; \
                                 }; \
                             } ELSE { \
                                 IF array::len((CREATE $event.record CONTENT { event_id: $event.event_id, event_version: $event.event_version, kernel_task_run_id: $event.kernel_task_run_id, session_run_id: $event.session_run_id, aggregate_type: $event.aggregate_type, aggregate_id: $event.aggregate_id, idempotency_key: $event.idempotency_key, event_type: $event.event_type, actor_kind: $event.actor_kind, actor_id: $event.actor_id, causation_id: $event.causation_id, correlation_id: $event.correlation_id, payload_hash: $event.payload_hash, source_component: $event.source_component, payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, created_at: $event.created_at } RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
                             }; \
                             LET $ledger_event = IF $stored_event != NONE { $stored_event.id } ELSE { $event.record }; \
                             IF array::len((CREATE $update.record CONTENT { schema_id: $update.schema_id, workspace_id: $update.workspace_id, document_id: $update.document_id, crdt_document_id: $update.crdt_document_id, update_id: $update.update_id, update_seq: $update.update_seq, update_sha256: $update.update_sha256, update_bytes_ref: $update.update_bytes_ref, update_bytes: $update.update_bytes, actor_id: $update.actor_id, actor_kind: $update.actor_kind, session_id: $update.session_id, trace_id: $update.trace_id, state_vector_before: $update.state_vector_before, state_vector_after: $update.state_vector_after, replay_metadata_json: $update.replay_metadata_json, event_ledger_stream_id: $update.event_ledger_stream_id, event_ledger_event_id: $ledger_event, storage_authority: $update.storage_authority } RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
                         }; \
                         COMMIT TRANSACTION; \
                         SELECT * FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND update_id = $update_id LIMIT 1;",
                        bindings,
                        4,
                    )
                    .await
            })
        })
        .await;
    let stored = result
        .map_err(map_update_with_event_error)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            StorageError::Database("the stored kernel CRDT update cannot be read back".into())
        })
        .and_then(map_update)?;
    record.event_ledger_event_id = stored.event_ledger_event_id.clone();
    if stored != record {
        return Err(StorageError::Conflict(
            "kernel CRDT update idempotency conflict",
        ));
    }
    Ok(stored)
}

pub(crate) async fn list_updates(
    storage: &SurrealStorage,
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
) -> StorageResult<Vec<CrdtUpdateRecordV1>> {
    let bindings = IdentityBindings {
        workspace_id: workspace_id.to_owned(),
        document_id: document_id.to_owned(),
        crdt_document_id: crdt_document_id.to_owned(),
    };
    let rows: Vec<UpdateRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values(
                        "SELECT * FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id ORDER BY update_seq ASC;",
                        bindings,
                    )
                    .await
            })
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter().map(map_update).collect()
}

/// The newest update of a draft, without its bytes.
pub(crate) async fn head_update(
    storage: &SurrealStorage,
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
) -> StorageResult<Option<CrdtUpdateRecordV1>> {
    let bindings = IdentityBindings {
        workspace_id: workspace_id.to_owned(),
        document_id: document_id.to_owned(),
        crdt_document_id: crdt_document_id.to_owned(),
    };
    let row: Option<UpdateRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move { database.query_first(HEAD_UPDATE, bindings).await })
        })
        .await
        .map_err(StorageError::from)?;
    row.map(map_update).transpose()
}

/// One update of a draft by its id, without its bytes.
pub(crate) async fn find_update(
    storage: &SurrealStorage,
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
    update_id: &str,
) -> StorageResult<Option<CrdtUpdateRecordV1>> {
    let bindings = UpdateIdBindings {
        workspace_id: workspace_id.to_owned(),
        document_id: document_id.to_owned(),
        crdt_document_id: crdt_document_id.to_owned(),
        update_id: update_id.to_owned(),
    };
    let row: Option<UpdateRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move { database.query_first(UPDATE_BY_ID, bindings).await })
        })
        .await
        .map_err(StorageError::from)?;
    row.map(map_update).transpose()
}

/// The updates of a draft after `since_update_seq` with their bytes, in order.
pub(crate) async fn list_updates_after(
    storage: &SurrealStorage,
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
    since_update_seq: u64,
) -> StorageResult<Vec<(CrdtUpdateRecordV1, Vec<u8>)>> {
    let bindings = UpdatesAfterBindings {
        workspace_id: workspace_id.to_owned(),
        document_id: document_id.to_owned(),
        crdt_document_id: crdt_document_id.to_owned(),
        since_update_seq: i64::try_from(since_update_seq)
            .map_err(|_| StorageError::Validation("kernel CRDT update sequence too large"))?,
    };
    let rows: Vec<UpdateBytesRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move { database.query_values(UPDATES_AFTER, bindings).await })
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter()
        .map(|row| {
            Ok((
                map_update(row.update)?,
                row.update_bytes.into_inner().to_vec(),
            ))
        })
        .collect()
}

pub(crate) async fn read_update_bytes(
    storage: &SurrealStorage,
    update_bytes_ref: &str,
) -> StorageResult<Vec<u8>> {
    read_bytes(storage, UPDATE_TABLE, update_bytes_ref).await
}

pub(crate) async fn append_snapshot(
    storage: &SurrealStorage,
    record: CrdtSnapshotRecordV1,
    snapshot_bytes: Vec<u8>,
) -> StorageResult<CrdtSnapshotRecordV1> {
    validate_crdt_snapshot_record(&record)
        .map_err(|_| StorageError::Validation("invalid kernel CRDT snapshot record"))?;
    if sha256_hex(&snapshot_bytes) != record.snapshot_sha256 {
        return Err(StorageError::Validation(
            "kernel CRDT snapshot bytes do not match snapshot_sha256",
        ));
    }
    let covered_update_seq = i64::try_from(record.covered_update_seq)
        .map_err(|_| StorageError::Validation("kernel CRDT snapshot covered sequence too large"))?;
    let event_id = required_event_id(&record.event_ledger_event_id)?;
    let bindings = SnapshotWriteBindings {
        record: RecordId::new(
            SNAPSHOT_TABLE,
            composite_id(
                "KCS",
                &[
                    &record.workspace_id,
                    &record.document_id,
                    &record.crdt_document_id,
                    &record.snapshot_id,
                ],
            ),
        ),
        schema_id: record.schema_id.clone(),
        snapshot_id: record.snapshot_id.clone(),
        workspace_id: record.workspace_id.clone(),
        document_id: record.document_id.clone(),
        crdt_document_id: record.crdt_document_id.clone(),
        covered_update_seq,
        state_vector: record.state_vector.clone(),
        snapshot_sha256: record.snapshot_sha256.clone(),
        snapshot_bytes_ref: record.snapshot_bytes_ref.clone(),
        snapshot_bytes: Bytes::from(snapshot_bytes),
        actor_id: record.actor_id.clone(),
        actor_kind: record.actor_kind.clone(),
        event_ledger_stream_id: record.event_ledger_stream_id.clone(),
        event_ledger_event_id: RecordId::new(EVENT_TABLE, event_id),
        promotion_evidence_update_ids: record.promotion_evidence_update_ids.clone(),
        storage_authority: authority_str(record.storage_authority).to_owned(),
    };
    let result: Result<Vec<SnapshotRow>, _> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values_at(
                        "IF !record::exists($event_ledger_event_id) { THROW 'HSK-CRDT-EVENT-MISSING'; }; \
                         IF (SELECT VALUE id FROM kernel_crdt_snapshots WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND snapshot_id = $snapshot_id LIMIT 1)[0] != NONE { \
                             RETURN SELECT * FROM kernel_crdt_snapshots WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id AND snapshot_id = $snapshot_id LIMIT 1; \
                         } ELSE { \
                             RETURN CREATE $record CONTENT { schema_id: $schema_id, snapshot_id: $snapshot_id, workspace_id: $workspace_id, document_id: $document_id, crdt_document_id: $crdt_document_id, covered_update_seq: $covered_update_seq, state_vector: $state_vector, snapshot_sha256: $snapshot_sha256, snapshot_bytes_ref: $snapshot_bytes_ref, snapshot_bytes: $snapshot_bytes, actor_id: $actor_id, actor_kind: $actor_kind, event_ledger_stream_id: $event_ledger_stream_id, event_ledger_event_id: $event_ledger_event_id, promotion_evidence_update_ids: $promotion_evidence_update_ids, storage_authority: $storage_authority }; \
                         };",
                        bindings,
                        1,
                    )
                    .await
            })
        })
        .await;
    let stored = result
        .map_err(map_write_error)?
        .into_iter()
        .next()
        .ok_or_else(|| StorageError::Database("kernel CRDT snapshot write returned no row".into()))
        .and_then(map_snapshot)?;
    if stored != record {
        return Err(StorageError::Conflict(
            "kernel CRDT snapshot idempotency conflict",
        ));
    }
    Ok(stored)
}

pub(crate) async fn list_snapshots(
    storage: &SurrealStorage,
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
) -> StorageResult<Vec<CrdtSnapshotRecordV1>> {
    let bindings = IdentityBindings {
        workspace_id: workspace_id.to_owned(),
        document_id: document_id.to_owned(),
        crdt_document_id: crdt_document_id.to_owned(),
    };
    let rows: Vec<SnapshotRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values(
                        "SELECT * FROM kernel_crdt_snapshots WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id ORDER BY covered_update_seq DESC, snapshot_id ASC;",
                        bindings,
                    )
                    .await
            })
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter().map(map_snapshot).collect()
}

pub(crate) async fn read_snapshot_bytes(
    storage: &SurrealStorage,
    snapshot_bytes_ref: &str,
) -> StorageResult<Vec<u8>> {
    read_bytes(storage, SNAPSHOT_TABLE, snapshot_bytes_ref).await
}

async fn read_bytes(
    storage: &SurrealStorage,
    table: &'static str,
    bytes_ref: &str,
) -> StorageResult<Vec<u8>> {
    let statement = match table {
        UPDATE_TABLE => {
            "SELECT update_bytes AS bytes FROM kernel_crdt_updates WHERE update_bytes_ref = $bytes_ref LIMIT 1;"
        }
        SNAPSHOT_TABLE => {
            "SELECT snapshot_bytes AS bytes FROM kernel_crdt_snapshots WHERE snapshot_bytes_ref = $bytes_ref LIMIT 1;"
        }
        _ => return Err(StorageError::Validation("invalid kernel CRDT byte table")),
    };
    let bytes_ref = bytes_ref.to_owned();
    let row: Option<BytesRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_first(statement, BytesRefBinding { bytes_ref })
                    .await
            })
        })
        .await
        .map_err(StorageError::from)?;
    row.map(|row| row.bytes.into_inner().to_vec())
        .ok_or(StorageError::NotFound("kernel CRDT bytes"))
}

fn map_update(row: UpdateRow) -> StorageResult<CrdtUpdateRecordV1> {
    Ok(CrdtUpdateRecordV1 {
        schema_id: row.schema_id,
        workspace_id: row.workspace_id,
        document_id: row.document_id,
        crdt_document_id: row.crdt_document_id,
        update_id: row.update_id,
        update_seq: u64::try_from(row.update_seq)
            .map_err(|_| StorageError::Validation("invalid kernel CRDT update sequence"))?,
        update_sha256: row.update_sha256,
        update_bytes_ref: row.update_bytes_ref,
        actor_id: row.actor_id,
        actor_kind: row.actor_kind,
        session_id: row.session_id,
        trace_id: row.trace_id,
        state_vector_before: row.state_vector_before,
        state_vector_after: row.state_vector_after,
        replay_metadata: serde_json::from_value::<CrdtReplayMetadataV1>(row.replay_metadata_json)?,
        event_ledger_stream_id: row.event_ledger_stream_id,
        event_ledger_event_id: record_key(row.event_ledger_event_id, "kernel CRDT update event")?,
        storage_authority: parse_authority(&row.storage_authority)?,
    })
}

fn map_snapshot(row: SnapshotRow) -> StorageResult<CrdtSnapshotRecordV1> {
    Ok(CrdtSnapshotRecordV1 {
        schema_id: row.schema_id,
        snapshot_id: row.snapshot_id,
        workspace_id: row.workspace_id,
        document_id: row.document_id,
        crdt_document_id: row.crdt_document_id,
        covered_update_seq: u64::try_from(row.covered_update_seq)
            .map_err(|_| StorageError::Validation("invalid kernel CRDT snapshot sequence"))?,
        state_vector: row.state_vector,
        snapshot_sha256: row.snapshot_sha256,
        snapshot_bytes_ref: row.snapshot_bytes_ref,
        actor_id: row.actor_id,
        actor_kind: row.actor_kind,
        event_ledger_stream_id: row.event_ledger_stream_id,
        event_ledger_event_id: record_key(row.event_ledger_event_id, "kernel CRDT snapshot event")?,
        promotion_evidence_update_ids: row.promotion_evidence_update_ids,
        storage_authority: parse_authority(&row.storage_authority)?,
    })
}

fn required_event_id(value: &str) -> StorageResult<String> {
    let value = value.trim();
    if value.is_empty() {
        Err(StorageError::Validation(
            "kernel CRDT EventLedger event ref is missing",
        ))
    } else {
        Ok(value.to_owned())
    }
}

fn composite_id(prefix: &str, components: &[&str]) -> String {
    let mut hash = Sha256::new();
    for component in components {
        hash.update(component.as_bytes());
        hash.update([0]);
    }
    format!("{prefix}-{}", &hex::encode(hash.finalize())[..32])
}

use crate::storage::artifacts::sha256_hex;

fn authority_str(authority: CrdtStorageAuthorityPosture) -> &'static str {
    match authority {
        CrdtStorageAuthorityPosture::SurrealEventLedger => "surreal_event_ledger",
        CrdtStorageAuthorityPosture::FileSystemAuthority => "filesystem_authority",
        CrdtStorageAuthorityPosture::MemoryOnly => "memory_only",
    }
}

fn parse_authority(value: &str) -> StorageResult<CrdtStorageAuthorityPosture> {
    match value {
        "surreal_event_ledger" => Ok(CrdtStorageAuthorityPosture::SurrealEventLedger),
        "filesystem_authority" => Ok(CrdtStorageAuthorityPosture::FileSystemAuthority),
        "memory_only" => Ok(CrdtStorageAuthorityPosture::MemoryOnly),
        _ => Err(StorageError::Validation("invalid CRDT storage authority")),
    }
}

fn record_key(record: RecordId, context: &'static str) -> StorageResult<String> {
    match record.key {
        RecordIdKey::String(value) => Ok(value),
        _ => Err(StorageError::Database(format!(
            "{context} has a non-string record id"
        ))),
    }
}

fn map_write_error(error: super::SurrealStorageError) -> StorageError {
    let message = error.to_string();
    if message.contains("HSK-CRDT-EVENT-MISSING") {
        StorageError::Validation("kernel CRDT EventLedger event ref is missing")
    } else if message.contains("kernel_crdt_updates")
        || message.contains("kernel_crdt_snapshots")
        || message.contains("idx_kernel_crdt")
        || message.contains("pk_kernel_crdt")
    {
        StorageError::Conflict("kernel CRDT persistence uniqueness conflict")
    } else {
        StorageError::Database(message)
    }
}

fn map_update_with_event_error(error: super::SurrealStorageError) -> StorageError {
    let message = error.to_string();
    if message.contains("HSK-EVENT-LEDGER-IDEMPOTENCY-CONFLICT")
        || message.contains("idx_kernel_event_ledger_idempotency")
    {
        StorageError::Conflict(
            "kernel event idempotency key was reused with different event content",
        )
    } else if message.contains("HSK-403-PROTECTED-RESOURCE") {
        StorageError::Guard("HSK-403-PROTECTED-RESOURCE")
    } else if message.contains("idx_kernel_crdt_updates_seq")
        || message.contains("model_lane_crdt_update_scope_sequence")
    {
        // `push_yjs_update` answers this index name with a denial that the client can retry.
        StorageError::Conflict("the update sequence is taken (idx_kernel_crdt_updates_seq)")
    } else {
        map_write_error(error)
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use yrs::{Doc, ReadTxn, Text, Transact};

    use super::*;
    use crate::kernel::crdt::{
        actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1, KnowledgeActorKind},
        state_vector::KnowledgeStateVectorV1,
        yjs_bridge::{
            pull_yjs_updates, push_yjs_update, read_draft_head, YjsPushOutcomeV1,
            YjsUpdateEnvelopeV1, YJS_UPDATE_ENCODING_V1, YJS_UPDATE_ENVELOPE_SCHEMA_ID,
        },
    };

    const CHANGES: u64 = 120;
    /// Four updates in one read, and the few reads that the query runs ahead.
    const HEAD_READ_LIMIT: u64 = 60;

    /// The rows that the index scan of `statement` read, and its line of the plan.
    async fn rows_read<B>(storage: &SurrealStorage, statement: &str, bindings: B) -> (u64, String)
    where
        B: SurrealValue + Send + 'static,
    {
        let statement = format!("EXPLAIN ANALYZE {statement}");
        let namespace = storage.config().namespace().to_owned();
        let database = storage.config().database().to_owned();
        let plan: Option<String> = storage
            .with_lease(move |client| {
                Box::pin(async move {
                    let client = client.clone();
                    client.use_ns(namespace).use_db(database).await?;
                    let mut response = client.query(statement).bind(bindings).await?.check()?;
                    Ok(response.take(0)?)
                })
            })
            .await
            .expect("explain the statement");
        let plan = plan.expect("a plan");
        let scan = plan
            .lines()
            .find(|line| line.contains("IndexScan"))
            .unwrap_or_else(|| panic!("no index scan: {plan}"));
        let rows = scan
            .split("rows: ")
            .nth(1)
            .and_then(|text| text.split(',').next())
            .and_then(|text| text.parse().ok())
            .unwrap_or_else(|| panic!("no row count: {plan}"));
        (rows, scan.to_owned())
    }

    /// A push reads the head and looks up its id. Neither read grows with the history, and the
    /// answers are those of the whole history.
    #[tokio::test]
    async fn a_push_does_not_read_the_history_of_its_draft() {
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("isolated store");
        let db = backend.database.as_ref();
        let (ws, doc, crdt) = ("ws-long", "doc-long", "crdt-long");
        let actor =
            KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-long").expect("actor");
        let site = derive_knowledge_site_id(ws, crdt, &actor);
        let draft = Doc::with_client_id(u64::from(site.yjs_client_id));
        let text = draft.get_or_insert_text("body");
        let mut vector = KnowledgeStateVectorV1::new();
        let mut pushed = Vec::new();
        for step in 1..=CHANGES {
            let known = draft.transact().state_vector();
            text.push(&mut draft.transact_mut(), "x");
            let update = draft.transact().encode_diff_v1(&known);
            let before = vector.encode();
            vector.increment(&site.site_id);
            let envelope = YjsUpdateEnvelopeV1 {
                schema_id: YJS_UPDATE_ENVELOPE_SCHEMA_ID.to_owned(),
                workspace_id: ws.to_owned(),
                document_id: doc.to_owned(),
                crdt_document_id: crdt.to_owned(),
                update_id: format!("u-{step}"),
                actor_id: actor.canonical(),
                site_id: site.site_id.clone(),
                session_id: "sr-long".to_owned(),
                trace_id: "trace-long".to_owned(),
                document_schema_id: "hsk.doc.rich_document@1".to_owned(),
                update_b64: base64::engine::general_purpose::STANDARD.encode(&update),
                update_sha256: sha256_hex(&update),
                state_vector_before: before,
                state_vector_after: vector.encode(),
                encoding: YJS_UPDATE_ENCODING_V1.to_owned(),
            };
            let outcome = push_yjs_update(db, &envelope).await.expect("push");
            assert!(
                matches!(outcome, YjsPushOutcomeV1::Stored { update_seq, .. } if update_seq == step),
                "{outcome:?}"
            );
            pushed.push(envelope);
        }

        let head = read_draft_head(db, ws, doc, crdt).await.expect("head");
        assert_eq!(head.head_update_seq, CHANGES);
        assert_eq!(head.head_state_vector, vector.encode());
        let repeat = push_yjs_update(db, &pushed[4]).await.expect("repeat");
        assert!(
            matches!(&repeat, YjsPushOutcomeV1::AlreadyStored { update_seq: 5, head_state_vector, .. }
                if *head_state_vector == vector.encode()),
            "{repeat:?}"
        );
        for since in [0, CHANGES - 2, CHANGES, CHANGES + 7] {
            let pull = pull_yjs_updates(db, ws, doc, crdt, since, "hsk.doc.rich_document@1")
                .await
                .expect("pull");
            assert_eq!(pull.head_update_seq, CHANGES);
            assert_eq!(pull.head_state_vector, vector.encode());
            assert_eq!(pull.updates, pushed[since.min(CHANGES) as usize..]);
        }

        let identity = || IdentityBindings {
            workspace_id: ws.to_owned(),
            document_id: doc.to_owned(),
            crdt_document_id: crdt.to_owned(),
        };
        let (rows, scan) = rows_read(&backend.storage, HEAD_UPDATE, identity()).await;
        // A limit that the scan serves alone does not bound the reads of a record user.
        assert!(
            rows <= HEAD_READ_LIMIT && !scan.contains("limit:"),
            "{scan}"
        );
        let (rows, scan) = rows_read(
            &backend.storage,
            UPDATE_BY_ID,
            UpdateIdBindings {
                workspace_id: ws.to_owned(),
                document_id: doc.to_owned(),
                crdt_document_id: crdt.to_owned(),
                update_id: "u-5".to_owned(),
            },
        )
        .await;
        assert_eq!(rows, 1, "{scan}");

        backend.close_and_remove().await.expect("remove the store");
    }
}
