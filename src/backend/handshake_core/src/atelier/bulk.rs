//! Bulk atelier operations (MT-014).
//!
//! Bulk mutations validate the complete target set before writing, then
//! commit all target changes of one kind plus their event atomically. The
//! durable receipt and its event follow in their own atomic statement, so a
//! receipt can never describe writes that did not land.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use surrealdb::types::{Datetime, RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

use super::{atelier_event_sql, event_family, AtelierError, AtelierResult, AtelierStore};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BulkOperationReceipt {
    pub receipt_id: Uuid,
    pub operation: String,
    pub requested_by: String,
    pub target_count: i64,
    pub mutation_count: i64,
    pub status: String,
    pub payload: serde_json::Value,
    pub created_at_utc: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DeletionTargetKind {
    MediaAsset,
    SheetVersion,
}

impl DeletionTargetKind {
    pub fn as_token(self) -> &'static str {
        match self {
            Self::MediaAsset => "media_asset",
            Self::SheetVersion => "sheet_version",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct DeletionTargetRef {
    pub target_type: DeletionTargetKind,
    pub target_id: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletionImpactPreviewRequest {
    pub targets: Vec<DeletionTargetRef>,
    pub reason: String,
    pub requested_by: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletionArchiveRequest {
    pub targets: Vec<DeletionTargetRef>,
    pub reason: String,
    pub requested_by: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletionRestoreRequest {
    pub targets: Vec<DeletionTargetRef>,
    pub reason: String,
    pub requested_by: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletionImpactTarget {
    pub target_type: DeletionTargetKind,
    pub target_id: Uuid,
    pub currently_archived: bool,
    pub would_archive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletionImpactPreview {
    pub requested_by: String,
    pub reason: String,
    pub target_count: i64,
    pub would_archive_count: i64,
    pub already_archived_count: i64,
    pub targets: Vec<DeletionImpactTarget>,
}

/// One `atelier_bulk_operation_receipt` row as the store returns it.
#[derive(SurrealValue)]
struct BulkReceiptRow {
    receipt_id: SurrealUuid,
    operation: String,
    requested_by: String,
    target_count: i64,
    mutation_count: i64,
    status: String,
    payload: serde_json::Value,
    created_at_utc: Datetime,
}

impl From<BulkReceiptRow> for BulkOperationReceipt {
    fn from(row: BulkReceiptRow) -> Self {
        BulkOperationReceipt {
            receipt_id: row.receipt_id.into(),
            operation: row.operation,
            requested_by: row.requested_by,
            target_count: row.target_count,
            mutation_count: row.mutation_count,
            status: row.status,
            payload: row.payload,
            created_at_utc: row.created_at_utc.into(),
        }
    }
}

fn dedup_deletion_targets(targets: &[DeletionTargetRef]) -> Vec<DeletionTargetRef> {
    let mut seen = HashSet::new();
    targets
        .iter()
        .filter(|target| seen.insert((target.target_type, target.target_id)))
        .cloned()
        .collect()
}

fn require_requester(requested_by: &str) -> AtelierResult<&str> {
    let requested_by = requested_by.trim();
    if requested_by.is_empty() {
        return Err(AtelierError::Validation(
            "requested_by must not be empty".into(),
        ));
    }
    Ok(requested_by)
}

fn require_reason(reason: &str) -> AtelierResult<&str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(AtelierError::Validation("reason must not be empty".into()));
    }
    Ok(reason)
}

/// Deterministic trash-marker id for a `(target_type, target_id)` pair. The
/// stable UUID replaces the former `ON CONFLICT (target_type, target_id)` upsert
/// key: the same pair always maps to the same record, so archive replays
/// update in place and the unique index stays the last line of defence.
pub(crate) fn trash_marker_uuid(target_type: &str, target_id: Uuid) -> Uuid {
    let digest =
        Sha256::digest(format!("atelier_trash_marker:{target_type}:{target_id}").as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

#[derive(Clone, SurrealValue)]
struct RecordReceiptBindings {
    receipt_rid: RecordId,
    receipt_id: SurrealUuid,
    operation: String,
    requested_by: String,
    target_count: i64,
    mutation_count: i64,
    payload: serde_json::Value,
}

const RECORD_RECEIPT_STATEMENT: &str = concat!(
    "RETURN { \
       LET $rid = $domain.receipt_rid; ",
    atelier_event_sql!(),
    " RETURN (CREATE $rid CONTENT { \
         receipt_id: $domain.receipt_id, \
         operation: $domain.operation, \
         requested_by: $domain.requested_by, \
         target_count: $domain.target_count, \
         mutation_count: $domain.mutation_count, \
         status: 'applied', \
         payload: $domain.payload \
       }); };"
);

/// One trash-marker upsert travelling to [`ARCHIVE_TARGETS_STATEMENT`].
#[derive(Clone, SurrealValue)]
struct TrashMarkerInsert {
    marker_id: SurrealUuid,
    target_type: String,
    target_id: SurrealUuid,
}

#[derive(Clone, SurrealValue)]
struct ArchiveTargetsBindings {
    markers: Vec<TrashMarkerInsert>,
    reason: String,
    requested_by: String,
}

/// Upsert every trash marker in one atomic statement; a replay refreshes
/// reason/requester/timestamp exactly like the former conflict update.
const ARCHIVE_TARGETS_STATEMENT: &str = "RETURN { \
       FOR $m IN $markers { \
         IF array::len((UPSERT type::record('atelier_trash_marker', $m.marker_id) SET \
           marker_id = $m.marker_id, \
           target_type = $m.target_type, \
           target_id = $m.target_id, \
           reason = $reason, \
           requested_by = $requested_by, \
           created_at_utc = time::now() RETURN VALUE id)) != 1 { \
           THROW 'HSK-403-PROTECTED-RESOURCE'; \
         }; \
       }; \
       RETURN array::len($markers); };";

#[derive(SurrealValue)]
struct RestoreTargetsBindings {
    marker_ids: Vec<SurrealUuid>,
}

/// Delete the named markers atomically, reporting how many actually existed
/// (the former `rows_affected` sum).
const RESTORE_TARGETS_STATEMENT: &str = "RETURN { \
       LET $existing = count(SELECT id FROM atelier_trash_marker \
                             WHERE marker_id IN $marker_ids); \
       LET $deleted = (DELETE atelier_trash_marker WHERE marker_id IN $marker_ids RETURN BEFORE); \
       IF array::len($deleted) != $existing { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
       RETURN $existing; };";

#[derive(SurrealValue)]
struct TrashMarkerLookupBindings {
    target_type: String,
    target_id: SurrealUuid,
}

const TRASH_MARKER_EXISTS_STATEMENT: &str = "RETURN count(SELECT id FROM atelier_trash_marker \
                  WHERE target_type = $target_type AND target_id = $target_id) > 0;";

#[derive(SurrealValue)]
struct TargetExistsBinding {
    target_id: SurrealUuid,
}

const MEDIA_ASSET_EXISTS_STATEMENT: &str =
    "RETURN record::exists(type::record('atelier_media_asset', $target_id));";

const SHEET_VERSION_EXISTS_STATEMENT: &str =
    "RETURN record::exists(type::record('atelier_sheet_version', $target_id));";

impl AtelierStore {
    async fn collect_deletion_target_states(
        &self,
        targets: &[DeletionTargetRef],
    ) -> AtelierResult<Vec<DeletionImpactTarget>> {
        if targets.is_empty() {
            return Err(AtelierError::Validation(
                "deletion operation requires at least one target".into(),
            ));
        }

        let mut states = Vec::with_capacity(targets.len());
        for target in targets {
            let target_type = target.target_type.as_token();
            let statement = match target.target_type {
                DeletionTargetKind::MediaAsset => MEDIA_ASSET_EXISTS_STATEMENT,
                DeletionTargetKind::SheetVersion => SHEET_VERSION_EXISTS_STATEMENT,
            };
            let bindings = TargetExistsBinding {
                target_id: SurrealUuid::from(target.target_id),
            };
            let exists: Option<bool> = self
                .store()
                .with_data_operation(move |ctx| {
                    Box::pin(async move { ctx.query_first(statement, bindings).await })
                })
                .await?;
            if !exists.unwrap_or(false) {
                return Err(AtelierError::NotFound(format!(
                    "{target_type} target_id={}",
                    target.target_id
                )));
            }

            let bindings = TrashMarkerLookupBindings {
                target_type: target_type.to_owned(),
                target_id: SurrealUuid::from(target.target_id),
            };
            let currently_archived: Option<bool> = self
                .store()
                .with_data_operation(move |ctx| {
                    Box::pin(async move {
                        ctx.query_first(TRASH_MARKER_EXISTS_STATEMENT, bindings)
                            .await
                    })
                })
                .await?;
            let currently_archived = currently_archived.unwrap_or(false);

            states.push(DeletionImpactTarget {
                target_type: target.target_type,
                target_id: target.target_id,
                currently_archived,
                would_archive: !currently_archived,
            });
        }

        Ok(states)
    }

    /// Record the durable receipt for one applied bulk operation and its
    /// `BULK_OPERATION_APPLIED` event in one atomic statement.
    pub(crate) async fn record_bulk_operation_receipt(
        &self,
        operation: &str,
        requested_by: &str,
        target_count: i64,
        mutation_count: i64,
        payload: serde_json::Value,
    ) -> AtelierResult<BulkOperationReceipt> {
        let receipt_id = Uuid::now_v7();
        let bindings = RecordReceiptBindings {
            receipt_rid: RecordId::new(
                "atelier_bulk_operation_receipt",
                SurrealUuid::from(receipt_id),
            ),
            receipt_id: SurrealUuid::from(receipt_id),
            operation: operation.to_owned(),
            requested_by: requested_by.to_owned(),
            target_count,
            mutation_count,
            payload: payload.clone(),
        };
        let row: Option<BulkReceiptRow> = self
            .write_with_event(
                RECORD_RECEIPT_STATEMENT,
                bindings,
                event_family::BULK_OPERATION_APPLIED,
                "atelier_bulk_operation_receipt",
                &receipt_id.to_string(),
                serde_json::json!({
                    "receipt_id": receipt_id,
                    "operation": operation,
                    "requested_by": requested_by,
                    "target_count": target_count,
                    "mutation_count": mutation_count,
                    "status": "applied",
                    "receipt_payload": payload,
                }),
            )
            .await?;
        Ok(row
            .ok_or_else(|| {
                AtelierError::Internal(
                    "recording a bulk operation receipt returned no row".to_owned(),
                )
            })?
            .into())
    }

    pub async fn preview_deletion_impact(
        &self,
        request: &DeletionImpactPreviewRequest,
    ) -> AtelierResult<DeletionImpactPreview> {
        let requested_by = require_requester(&request.requested_by)?.to_string();
        let reason = require_reason(&request.reason)?.to_string();
        let targets = dedup_deletion_targets(&request.targets);
        let states = self.collect_deletion_target_states(&targets).await?;
        let already_archived_count = states
            .iter()
            .filter(|target| target.currently_archived)
            .count() as i64;
        let would_archive_count =
            states.iter().filter(|target| target.would_archive).count() as i64;
        Ok(DeletionImpactPreview {
            requested_by,
            reason,
            target_count: states.len() as i64,
            would_archive_count,
            already_archived_count,
            targets: states,
        })
    }

    pub async fn archive_deletion_targets(
        &self,
        request: &DeletionArchiveRequest,
    ) -> AtelierResult<BulkOperationReceipt> {
        let requested_by = require_requester(&request.requested_by)?;
        let reason = require_reason(&request.reason)?;
        let targets = dedup_deletion_targets(&request.targets);
        let states = self.collect_deletion_target_states(&targets).await?;

        let markers: Vec<TrashMarkerInsert> = targets
            .iter()
            .map(|target| TrashMarkerInsert {
                marker_id: SurrealUuid::from(trash_marker_uuid(
                    target.target_type.as_token(),
                    target.target_id,
                )),
                target_type: target.target_type.as_token().to_owned(),
                target_id: SurrealUuid::from(target.target_id),
            })
            .collect();
        let bindings = ArchiveTargetsBindings {
            markers,
            reason: reason.to_owned(),
            requested_by: requested_by.to_owned(),
        };
        let written: Option<i64> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move { ctx.query_first(ARCHIVE_TARGETS_STATEMENT, bindings).await })
            })
            .await?;
        let written = written.ok_or_else(|| {
            AtelierError::Internal("archiving deletion targets returned no result".to_owned())
        })?;

        self.record_bulk_operation_receipt(
            "archive_deletion_targets",
            requested_by,
            targets.len() as i64,
            written,
            serde_json::json!({
                "reason": reason,
                "targets": states
                    .iter()
                    .map(|target| serde_json::json!({
                        "target_type": target.target_type.as_token(),
                        "target_id": target.target_id,
                        "previously_archived": target.currently_archived,
                        "would_archive": target.would_archive,
                    }))
                    .collect::<Vec<_>>(),
            }),
        )
        .await
    }

    pub async fn restore_deletion_targets(
        &self,
        request: &DeletionRestoreRequest,
    ) -> AtelierResult<BulkOperationReceipt> {
        let requested_by = require_requester(&request.requested_by)?;
        let reason = require_reason(&request.reason)?;
        let targets = dedup_deletion_targets(&request.targets);
        let states = self.collect_deletion_target_states(&targets).await?;

        let marker_ids: Vec<SurrealUuid> = targets
            .iter()
            .map(|target| {
                SurrealUuid::from(trash_marker_uuid(
                    target.target_type.as_token(),
                    target.target_id,
                ))
            })
            .collect();
        let bindings = RestoreTargetsBindings { marker_ids };
        let written: Option<i64> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move { ctx.query_first(RESTORE_TARGETS_STATEMENT, bindings).await })
            })
            .await?;
        let written = written.ok_or_else(|| {
            AtelierError::Internal("restoring deletion targets returned no result".to_owned())
        })?;

        self.record_bulk_operation_receipt(
            "restore_deletion_targets",
            requested_by,
            targets.len() as i64,
            written,
            serde_json::json!({
                "reason": reason,
                "targets": states
                    .iter()
                    .map(|target| serde_json::json!({
                        "target_type": target.target_type.as_token(),
                        "target_id": target.target_id,
                        "previously_archived": target.currently_archived,
                    }))
                    .collect::<Vec<_>>(),
            }),
        )
        .await
    }
}
