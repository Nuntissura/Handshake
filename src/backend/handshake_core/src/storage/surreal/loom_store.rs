//! Embedded SurrealDB implementation of the original Loom storage surface.
//!
//! The functions in this module deliberately accept the lease-bound
//! [`SurrealDataContext`]. `SurrealDatabase` remains responsible for running the
//! write guard and passes the resulting [`MutationMetadata`] into mutating
//! functions. Multi-record invariants are kept in one SurrealQL transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::str::FromStr;
use std::time::Instant;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{json, Value as JsonValue};
use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue, Value as StoredValue};
use uuid::Uuid;

use super::readable_rows;
use super::{event_ledger, SurrealDataContext, SurrealStorage, SurrealStorageError};
use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::{
    Asset, LoomArtifactBinding, LoomArtifactBindingState, LoomBacklink, LoomBlock,
    LoomBlockContentType, LoomBlockDerived, LoomBlockMutationReceipt, LoomBlockSearchResult,
    LoomBlockUpdate, LoomCollection, LoomCollectionMember, LoomCollectionWithMembers, LoomEdge,
    LoomEdgeCreatedBy, LoomEdgeType, LoomFolder, LoomFolderSortMode, LoomFolderUpdate, LoomGraph,
    LoomGraphEdge, LoomGraphNode, LoomGraphSearchResult, LoomMutationEventReceipt,
    LoomSearchFilters, LoomSearchResultKind, LoomSearchSourceKind, LoomSourceAnchor, LoomTagHub,
    LoomUnlinkedMention, LoomViewFilters, LoomViewGroup, LoomViewResponse, LoomViewType,
    MediaAssetTier, MediaTier, MediaTierStatus, MediaTierUpsert, MutationMetadata, NewAsset,
    NewLoomBlock, NewLoomEdge, NewLoomFolder, PreviewStatus, StorageError, StorageResult,
    VerifiedLoomArtifact,
};

const ASSETS_TABLE: &str = "assets";
const BLOCKS_TABLE: &str = "loom_blocks";
const EDGES_TABLE: &str = "loom_edges";
const COLLECTIONS_TABLE: &str = "loom_collections";

#[derive(SurrealValue)]
struct LoomArtifactBindingRow {
    asset_id: String,
    workspace_id: RecordId,
    artifact_id: Option<String>,
    artifact_binding_state: Option<String>,
    artifact_retention_ttl_days: Option<i64>,
}

fn artifact_binding(row: LoomArtifactBindingRow) -> StorageResult<Option<LoomArtifactBinding>> {
    let Some(id) = row.artifact_id else {
        if row.artifact_binding_state.is_some() || row.artifact_retention_ttl_days.is_some() {
            return Err(StorageError::Validation("incomplete Loom artifact binding"));
        }
        return Ok(None);
    };
    Ok(Some(LoomArtifactBinding {
        asset_id: row.asset_id,
        workspace_id: record_key(row.workspace_id, "workspaces")?,
        artifact_id: Uuid::parse_str(&id)
            .map_err(|_| StorageError::Validation("invalid Loom artifact id"))?,
        state: match row.artifact_binding_state.as_deref() {
            Some("reserved") => LoomArtifactBindingState::Reserved,
            Some("ready") => LoomArtifactBindingState::Ready,
            _ => return Err(StorageError::Validation("invalid Loom artifact state")),
        },
        retention_ttl_days: row
            .artifact_retention_ttl_days
            .map(|n| {
                u32::try_from(n).map_err(|_| StorageError::Validation("invalid Loom retention TTL"))
            })
            .transpose()?,
    }))
}

pub(crate) async fn get_loom_artifact_binding(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    asset_id: &str,
) -> StorageResult<Option<LoomArtifactBinding>> {
    let row = db
        .query_first::<LoomArtifactBindingRow, _>(
            "SELECT * FROM $record WHERE workspace_id = $workspace LIMIT 1;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(ASSETS_TABLE, asset_id),
            },
        )
        .await
        .map_err(map_err)?
        .ok_or(StorageError::NotFound("asset"))?;
    artifact_binding(row)
}

#[derive(SurrealValue)]
struct ArtifactBindingWrite {
    original_filename: Option<String>,
    width: Option<i64>,
    height: Option<i64>,
    created_at: Datetime,
    is_proxy_of: Option<String>,
    proxy_asset_id: Option<String>,
    record: RecordId,
    workspace: RecordId,
    content_hash: String,
    size_bytes: i64,
    mime: String,
    kind: String,
    classification: String,
    exportable: bool,
    artifact_id: String,
    ttl: Option<i64>,
    publish: bool,
    actor_kind: String,
    actor_id: Option<String>,
    job_id: Option<String>,
    workflow_id: Option<String>,
    edit_event_id: String,
    ledger: event_ledger::LedgerWrite,
    binding_grant: Option<RecordId>,
}

pub(crate) async fn reserve_loom_artifact_binding(
    db: &SurrealDataContext<'_>,
    expected: &Asset,
    ttl: Option<u32>,
    metadata: MutationMetadata,
) -> StorageResult<LoomArtifactBinding> {
    write_loom_artifact_binding(db, expected, None, ttl, metadata).await
}

pub(crate) async fn publish_loom_artifact_binding(
    db: &SurrealDataContext<'_>,
    verified: VerifiedLoomArtifact,
    metadata: MutationMetadata,
) -> StorageResult<LoomArtifactBinding> {
    write_loom_artifact_binding(
        db,
        &verified.asset,
        Some(verified.binding.artifact_id),
        verified.binding.retention_ttl_days,
        metadata,
    )
    .await
}

async fn write_loom_artifact_binding(
    db: &SurrealDataContext<'_>,
    expected: &Asset,
    published_id: Option<Uuid>,
    ttl: Option<u32>,
    metadata: MutationMetadata,
) -> StorageResult<LoomArtifactBinding> {
    require_guarded_resource(&metadata, &expected.asset_id)?;
    // Serialized by the caller's keyed lock on the asset row (MT-152 I-152-2); the
    // stale/conflict checks below stay in the statement.
    let existing =
        get_loom_artifact_binding(db, &expected.workspace_id, &expected.asset_id).await?;
    let effective_ttl = existing.as_ref().and_then(|b| b.retention_ttl_days).or(ttl);
    if !matches!(expected.classification.as_str(), "low" | "medium" | "high")
        || effective_ttl == Some(0)
        || expected.classification == "high" && effective_ttl.is_none()
    {
        return Err(StorageError::Validation(
            "Loom classification requires an explicit valid retention policy",
        ));
    }
    if let Some(binding) = &existing {
        if ttl.is_some() && ttl != binding.retention_ttl_days {
            return Err(StorageError::Conflict("loom_artifact_retention_policy"));
        }
    }
    let publish = published_id.is_some();
    let artifact_id = published_id
        .or_else(|| existing.as_ref().map(|b| b.artifact_id))
        .unwrap_or_else(Uuid::now_v7);
    let operation = if publish { "ready" } else { "reserved" };
    let run_id = format!("loom-artifact-{}", expected.workspace_id);
    let event = NewKernelEvent::builder(run_id.clone(), run_id, if publish { KernelEventType::ArtifactStored } else { KernelEventType::ArtifactProposed }, KernelActor::System("loom-artifact-store".to_owned()))
        .aggregate("loom_asset", expected.asset_id.clone())
        .idempotency_key(format!("loom-artifact:{}:{}:{operation}", expected.asset_id, artifact_id))
        .source_component("loom_artifact_store")
        .payload(json!({"type":"loom_asset_artifact_binding","workspace_id":expected.workspace_id,"asset_id":expected.asset_id,"artifact_id":artifact_id,"state":operation,"content_hash":expected.content_hash,"size_bytes":expected.size_bytes,"actor_kind":metadata.actor_kind.as_str(),"actor_id":metadata.actor_id,"job_id":metadata.job_id,"workflow_id":metadata.workflow_id}))
        .build().map_err(|_| StorageError::Validation("Loom artifact event invalid"))?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    let binding_grant = super::current_record_user_scope()
        .and_then(|scope| scope.grant_id)
        .map(|id| thing("resource_grants", id));
    // Keep both writes inside the same statement. Record-user denials may return zero rows.
    let row = db.query_first::<LoomArtifactBindingRow, _>(
        "IF (SELECT VALUE id FROM $record WHERE workspace_id = $workspace LIMIT 1)[0] = NONE { THROW 'HSK-LOOM-ARTIFACT-NOT-FOUND'; } ELSE { \
        LET $current = (SELECT * FROM $record)[0]; \
        IF $current.content_hash != $content_hash OR $current.size_bytes != $size_bytes OR $current.mime != $mime OR $current.kind != $kind OR $current.classification != $classification OR $current.exportable != $exportable OR $current.original_filename != $original_filename OR $current.width != $width OR $current.height != $height OR $current.created_at != $created_at OR $current.is_proxy_of != $is_proxy_of OR $current.proxy_asset_id != $proxy_asset_id { THROW 'HSK-LOOM-ARTIFACT-STALE'; }; \
        IF $current.artifact_id != NONE AND $current.artifact_id != $artifact_id { THROW 'HSK-LOOM-ARTIFACT-CONFLICT'; }; \
        IF $publish AND $current.artifact_id = NONE { THROW 'HSK-LOOM-ARTIFACT-NOT-RESERVED'; }; \
        IF $current.artifact_id = NONE OR ($publish AND $current.artifact_binding_state = 'reserved') { \
          LET $receipts = (CREATE $ledger.record CONTENT { \
            event_id: $ledger.event_id, event_version: $ledger.event_version, kernel_task_run_id: $ledger.kernel_task_run_id, session_run_id: $ledger.session_run_id, \
            aggregate_type: $ledger.aggregate_type, aggregate_id: $ledger.aggregate_id, idempotency_key: $ledger.idempotency_key, event_type: $ledger.event_type, \
            actor_kind: $ledger.actor_kind, actor_id: $ledger.actor_id, causation_id: $ledger.causation_id, correlation_id: $ledger.correlation_id, \
            payload_hash: $ledger.payload_hash, source_component: $ledger.source_component, payload: $ledger.payload, wsids: $ledger.wsids, \
            authority_resource_id: $ledger.authority_resource_id, authority_session_id: $ledger.authority_session_id, authority_grant_id: $binding_grant, \
            authority_capability_id: $ledger.authority_capability_id, authority_action: $ledger.authority_action, created_at: $ledger.created_at \
          } RETURN VALUE id); \
          IF $receipts != [$ledger.record] { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
          LET $bound = (UPDATE $record SET artifact_id = $artifact_id, artifact_binding_state = IF $publish { 'ready' } ELSE { 'reserved' }, \
            artifact_retention_ttl_days = $ttl, artifact_binding_event_id = $ledger.record, last_actor_kind = $actor_kind, last_actor_id = $actor_id, \
            last_job_id = $job_id, last_workflow_id = $workflow_id, edit_event_id = $edit_event_id \
            WHERE workspace_id = $workspace AND content_hash = $content_hash AND size_bytes = $size_bytes \
              AND (($publish = false AND artifact_id = NONE) OR ($publish AND artifact_id = $artifact_id AND artifact_binding_state = 'reserved')) \
            RETURN VALUE id); \
          IF $bound != [$record] { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
        }; \
        RETURN SELECT * FROM $record; };",
        ArtifactBindingWrite { original_filename: expected.original_filename.clone(), width: expected.width, height: expected.height, created_at: expected.created_at.into(), is_proxy_of: expected.is_proxy_of.clone(), proxy_asset_id: expected.proxy_asset_id.clone(), record: thing(ASSETS_TABLE, &expected.asset_id), workspace: thing("workspaces", &expected.workspace_id), content_hash: expected.content_hash.clone(), size_bytes: expected.size_bytes, mime: expected.mime.clone(), kind: expected.kind.clone(), classification: expected.classification.clone(), exportable: expected.exportable, artifact_id: artifact_id.to_string(), ttl: effective_ttl.map(i64::from), publish, actor_kind: metadata.actor_kind.as_str().to_owned(), actor_id: metadata.actor_id, job_id: metadata.job_id.map(|id| id.to_string()), workflow_id: metadata.workflow_id.map(|id| id.to_string()), edit_event_id: metadata.edit_event_id.to_string(), ledger, binding_grant },
    ).await.map_err(map_err)?.ok_or(StorageError::NotFound("asset"))?;
    artifact_binding(row)?.ok_or(StorageError::Validation(
        "Loom artifact reservation missing",
    ))
}

/// The one canonical in-transaction EventLedger append for Loom mutations (MT-150). The
/// enclosing `BEGIN TRANSACTION; ... COMMIT TRANSACTION;` query binds `$ledger` to the
/// `event_ledger::LedgerWrite` prepared by `event_ledger::prepare_event` from
/// `build_loom_mutation_event`. Three statements:
///   1. read any committed receipt for this deterministic idempotency key;
///   2. append the receipt when absent, or THROW `HSK-LOOM-RECEIPT-DIVERGENT` when the same
///      request identity arrives with different content (the caller's transaction, and every
///      domain/count write in it, rolls back with zero residue);
///   3. bind `$receipt` to the durable ledger record id (the original one on an exact replay).
/// Callers test `$existing_receipt = NONE` to apply the domain write only once: an exact retry
/// of an already-committed request re-reads the committed state instead of re-applying it.
/// Because the receipt CREATE is a real statement in the caller's transaction, a failing
/// `kernel_event_ledger` write (the test-support fault seam redefines `event_id` with
/// `ASSERT false`) aborts the whole mutation.
// MT-153/MT-026: the receipt pre-read compares against the bare bound `$ledger_key` (the
// ledger's idempotency key). SurrealDB 3.2's streaming planner folds only bare params into
// index lookups; `$ledger.idempotency_key` fell back to a kernel_event_ledger table scan.
macro_rules! loom_ledger_append_sql {
    () => {
        concat!(
            "LET $existing_receipt = (SELECT id, payload_hash FROM kernel_event_ledger WHERE idempotency_key = $ledger_key LIMIT 1)[0]; ",
            "IF $existing_receipt = NONE { ",
            "IF array::len((CREATE $ledger.record CONTENT { event_id: $ledger.event_id, event_version: $ledger.event_version, kernel_task_run_id: $ledger.kernel_task_run_id, session_run_id: $ledger.session_run_id, aggregate_type: $ledger.aggregate_type, aggregate_id: $ledger.aggregate_id, idempotency_key: $ledger.idempotency_key, event_type: $ledger.event_type, actor_kind: $ledger.actor_kind, actor_id: $ledger.actor_id, causation_id: $ledger.causation_id, correlation_id: $ledger.correlation_id, payload_hash: $ledger.payload_hash, source_component: $ledger.source_component, payload: $ledger.payload, wsids: $ledger.wsids, authority_resource_id: $ledger.authority_resource_id, authority_session_id: $ledger.authority_session_id, authority_capability_id: $ledger.authority_capability_id, authority_action: $ledger.authority_action, created_at: $ledger.created_at } RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
            "} ELSE IF $existing_receipt.payload_hash != $ledger.payload_hash { THROW 'HSK-LOOM-RECEIPT-DIVERGENT'; }; ",
            "LET $receipt = $existing_receipt.id ?? $ledger.record; "
        )
    };
}

// MT-153 F2: the same three statements as `loom_ledger_append_sql!` with caller-chosen bare
// parameter names, so one transaction can append more than one receipt (the card-move
// transaction binds `$add_*` and `$del_*`). With the default names it expands to exactly
// the `loom_ledger_append_sql!` text.
macro_rules! loom_ledger_append_named_sql {
    ($ledger:literal, $key:literal, $existing:literal, $receipt:literal) => {
        concat!(
            "LET ",
            $existing,
            " = (SELECT id, payload_hash FROM kernel_event_ledger WHERE idempotency_key = ",
            $key,
            " LIMIT 1)[0]; ",
            "IF ",
            $existing,
            " = NONE { ",
            "IF array::len((CREATE ",
            $ledger,
            ".record CONTENT { event_id: ",
            $ledger,
            ".event_id, event_version: ",
            $ledger,
            ".event_version, kernel_task_run_id: ",
            $ledger,
            ".kernel_task_run_id, session_run_id: ",
            $ledger,
            ".session_run_id, aggregate_type: ",
            $ledger,
            ".aggregate_type, aggregate_id: ",
            $ledger,
            ".aggregate_id, idempotency_key: ",
            $ledger,
            ".idempotency_key, event_type: ",
            $ledger,
            ".event_type, actor_kind: ",
            $ledger,
            ".actor_kind, actor_id: ",
            $ledger,
            ".actor_id, causation_id: ",
            $ledger,
            ".causation_id, correlation_id: ",
            $ledger,
            ".correlation_id, payload_hash: ",
            $ledger,
            ".payload_hash, source_component: ",
            $ledger,
            ".source_component, payload: ",
            $ledger,
            ".payload, wsids: ",
            $ledger,
            ".wsids, authority_resource_id: ",
            $ledger,
            ".authority_resource_id, authority_session_id: ",
            $ledger,
            ".authority_session_id, authority_capability_id: ",
            $ledger,
            ".authority_capability_id, authority_action: ",
            $ledger,
            ".authority_action, created_at: ",
            $ledger,
            ".created_at } RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
            "} ELSE IF ",
            $existing,
            ".payload_hash != ",
            $ledger,
            ".payload_hash { THROW 'HSK-LOOM-RECEIPT-DIVERGENT'; }; ",
            "LET ",
            $receipt,
            " = ",
            $existing,
            ".id ?? ",
            $ledger,
            ".record; ",
        )
    };
}

// Concurrency (MT-152 I-152-2, replacing the process-global Loom mutation mutex):
// every invariant a Loom mutation depends on is owned database-side - record identity
// by `pk_loom_blocks` / `pk_loom_edges`, the journal get-or-create natural key by
// `uq_loom_blocks_journal_key` (schema.surql, `journal_key`), counters by in-statement
// `array::len` recomputes, folder acyclicity by the `storage_graph_anchors`
// compare-and-set (see `update_loom_folder`), sibling names by
// `uq_loom_folders_sibling_name`. The functions here therefore take no lock at all;
// the `SurrealDatabase` caller wraps each mutation in
// `SurrealDatabase::guarded_storage_mutation` on the narrowest stable key (the
// mutated record, the natural key of a uniqueness race, the per-workspace tree anchor
// for re-parents, the workspace only for `recompute_all_metrics`), which shapes
// same-key writers and absorbs engine commit conflicts with the bounded MT-142 retry.
// The per-workspace folder-tree anchor record id is [`folder_tree_anchor_id`].

/// MT-151 race-proof pause point between a read-decide step and its transaction; a no-op
/// outside `race_test_support::with_pause_after_decision`.
async fn pause_after_decision() {
    #[cfg(any(test, feature = "surreal-test-support"))]
    super::keyed_lock::race_test_support::pause_after_decision().await;
}

pub(crate) const GRAPH_ANCHORS_TABLE: &str = "storage_graph_anchors";
const FOLDER_TREE_GRAPH_KIND: &str = "loom_folder_tree";

/// Key of the per-workspace folder-tree version anchor row (MT-151); also the
/// `LockKey::record` id a folder re-parent is shaped on (MT-152).
pub(crate) fn folder_tree_anchor_id(workspace_id: &str) -> String {
    format!("{FOLDER_TREE_GRAPH_KIND}|{workspace_id}")
}

pub(crate) const FOLDER_MEMBERS_TABLE: &str = "loom_folder_members";

/// Canonical `loom_folders.sibling_key` encoder (MT-152).
///
/// The version tag, explicit root/parent variant, and byte-length-framed components make the
/// representation injective without reserving any legal workspace, folder, or name string.
/// Every writer, migration/backfill, and sibling natural-key lock uses this function.
pub(crate) fn loom_folder_sibling_key(
    workspace_id: &str,
    parent_folder_id: Option<&str>,
    name: &str,
) -> String {
    let name = name.trim();
    match parent_folder_id {
        Some(parent_folder_id) => format!(
            "v1|w{}:{workspace_id}|p{}:{parent_folder_id}|n{}:{name}",
            workspace_id.len(),
            parent_folder_id.len(),
            name.len()
        ),
        None => format!(
            "v1|w{}:{workspace_id}|r|n{}:{name}",
            workspace_id.len(),
            name.len()
        ),
    }
}

/// Key of the `loom_folder_members` row for (folder, block); length-prefixed so
/// the two ids cannot be confused. Also the `LockKey::record` id membership
/// writes are shaped on (MT-152).
pub(crate) fn folder_member_id(folder_id: &str, block_id: &str) -> String {
    format!(
        "{}:{folder_id}--{}:{block_id}",
        folder_id.len(),
        block_id.len()
    )
}

/// Record id of the per-workspace folder-tree version anchor (MT-151).
fn folder_tree_anchor(workspace_id: &str) -> RecordId {
    thing(GRAPH_ANCHORS_TABLE, folder_tree_anchor_id(workspace_id))
}

#[derive(SurrealValue)]
struct AnchorVersionBinding {
    anchor: RecordId,
}

/// Current version of a graph anchor, `0` before its first bump. Read BEFORE the graph
/// itself so any commit that lands after this read is caught by the in-transaction
/// compare-and-set.
async fn read_graph_anchor_version(
    db: &SurrealDataContext<'_>,
    anchor: RecordId,
) -> StorageResult<i64> {
    let versions = db
        .query_values::<i64, _>(
            "SELECT VALUE version FROM $anchor;",
            AnchorVersionBinding { anchor },
        )
        .await
        .map_err(map_err)?;
    Ok(versions.into_iter().next().unwrap_or(0))
}

/// The constant protected-resource denial (MT-154 silent-deny ruling; Master Spec
/// 02-system-architecture.md:2758 and :16447 HSK-403-SILENT-EDIT,
/// 11-shared-dev-platform-and-oss-foundations.md:4519). SurrealDB 3.2.0 silently drops a
/// record-user CREATE/UPDATE/UPSERT/DELETE its table or field permissions deny (no row, no
/// error), so every protected Loom write checks what it wrote and surfaces a dropped write as
/// this error, which `api/loom.rs` `map_storage_error` maps to the constant 403 body.
pub(crate) const PROTECTED_RESOURCE_DENIAL: &str = "HSK-403-PROTECTED-RESOURCE";

pub(crate) fn protected_denial() -> StorageError {
    StorageError::Guard(PROTECTED_RESOURCE_DENIAL)
}

/// Requires that a write returned exactly `expected` rows (RETURN AFTER / BEFORE / VALUE id);
/// anything else is a silently denied record-user write and becomes the constant denial.
pub(crate) fn require_written<T>(rows: Vec<T>, expected: usize) -> StorageResult<Vec<T>> {
    if rows.len() == expected {
        Ok(rows)
    } else {
        Err(protected_denial())
    }
}

/// [`require_written`] for a single-row write.
pub(crate) fn require_written_one<T>(rows: Vec<T>) -> StorageResult<T> {
    require_written(rows, 1)?
        .into_iter()
        .next()
        .ok_or_else(protected_denial)
}

#[derive(SurrealValue)]
struct DenialProbeBinding {
    record: RecordId,
}

/// A create-if-absent that returned no row either lost to an existing row the caller can read
/// (`existing` stands, e.g. a typed 409) or was silently denied (constant denial).
async fn existing_or_denied(
    db: &SurrealDataContext<'_>,
    record: RecordId,
    existing: StorageError,
) -> StorageError {
    match db
        .query_values::<RecordId, _>(
            "SELECT VALUE id FROM $record;",
            DenialProbeBinding { record },
        )
        .await
    {
        Ok(rows) if !rows.is_empty() => existing,
        Ok(_) => protected_denial(),
        Err(error) => map_err(error),
    }
}

/// An update/delete that returned no row on a record that is still readable in `workspace`
/// under the same scope was silently denied (constant denial); an unreadable or absent record
/// keeps the caller's `missing` outcome (typed 404).
async fn denied_or_missing(
    db: &SurrealDataContext<'_>,
    record: RecordId,
    workspace: RecordId,
    missing: StorageError,
) -> StorageError {
    match db
        .query_values::<RecordId, _>(
            "SELECT VALUE id FROM $record WHERE workspace_id = $workspace;",
            WorkspaceRecordBinding { workspace, record },
        )
        .await
    {
        Ok(rows) if !rows.is_empty() => protected_denial(),
        Ok(_) => missing,
        Err(error) => map_err(error),
    }
}

/// True when a SurrealDB error carries the in-transaction silent-deny guard
/// (`THROW 'HSK-403-PROTECTED-RESOURCE'`).
pub(crate) fn is_protected_denial(rendered: &str) -> bool {
    rendered.contains(PROTECTED_RESOURCE_DENIAL)
}

fn map_err(error: SurrealStorageError) -> StorageError {
    let rendered = error.to_string();
    if is_protected_denial(&rendered) {
        return protected_denial();
    }
    StorageError::Database(rendered)
}

fn guarded_err(error: SurrealStorageError) -> StorageError {
    let rendered = error.to_string();
    if is_protected_denial(&rendered) {
        protected_denial()
    } else if rendered.contains("HSK-LOOM-NOT-FOUND") {
        StorageError::NotFound("loom_block")
    } else if rendered.contains("HSK-LOOM-FOLDER-NOT-FOUND") {
        StorageError::NotFound("loom_folder")
    } else if rendered.contains("HSK-LOOM-COLLECTION-NOT-FOUND") {
        StorageError::NotFound("loom_collection")
    } else if rendered.contains("HSK-LOOM-EDGE-NOT-FOUND") {
        StorageError::NotFound("loom_edge")
    } else if rendered.contains("HSK-LOOM-STALE") {
        StorageError::Conflict("loom_block_stale_updated_at")
    } else if rendered.contains("HSK-LOOM-WORKSPACE-CONFLICT") {
        StorageError::Conflict("loom_workspace_conflict")
    } else if rendered.contains("HSK-MEDIA-TIER-NOT-FOUND") {
        StorageError::NotFound("media_asset_tier")
    } else if rendered.contains("uq_loom_folders_sibling_name")
        || rendered.contains("uq_loom_folders_sibling_key")
    {
        StorageError::Conflict("loom_folder_sibling_name")
    } else if rendered.contains("uq_loom_blocks_journal_key") {
        StorageError::Conflict("loom_journal_date_exists")
    } else if rendered.contains("HSK-LOOM-FOLDER-TREE-STALE") {
        StorageError::Conflict("loom_folder_tree_changed_concurrently")
    } else if rendered.contains("HSK-LOOM-RECEIPT-DIVERGENT") {
        StorageError::Conflict("loom_mutation_receipt_divergent")
    } else if rendered.contains("HSK-LOOM-EDGE-EXISTS") {
        StorageError::Conflict("loom_edge_exists")
    } else {
        StorageError::Database(rendered)
    }
}

/// `guarded_err` plus the engine's commit-time write-write conflict for the journal
/// get-or-create: two creators of one (workspace, date) that overlap in the engine both
/// insert the same `uq_loom_blocks_journal_key` entry and the second collides at commit
/// before the index's own violation text can fire; every other key this transaction
/// writes is a fresh record id, so the conflict can only be the journal key (MT-151).
fn journal_create_err(error: SurrealStorageError) -> StorageError {
    if super::retry::message_marks_transaction_conflict(&error.to_string()) {
        return StorageError::Conflict("loom_journal_date_exists");
    }
    guarded_err(error)
}

/// `guarded_err` plus the engine's commit-time write-write conflict, which is the typed
/// outcome for the loser of two reparent transactions that overlap in the engine (both
/// UPSERT the same `storage_graph_anchors` row; MT-151).
fn folder_tree_err(error: SurrealStorageError) -> StorageError {
    if super::retry::message_marks_transaction_conflict(&error.to_string()) {
        return StorageError::Conflict("loom_folder_tree_changed_concurrently");
    }
    guarded_err(error)
}

fn require_guarded_resource(metadata: &MutationMetadata, resource_id: &str) -> StorageResult<()> {
    if metadata.resource_id == resource_id {
        Ok(())
    } else {
        Err(StorageError::Guard("guarded resource id mismatch"))
    }
}

fn thing(table: &str, id: impl Into<String>) -> RecordId {
    RecordId::new(table, id.into())
}

fn record_key(record: RecordId, table: &'static str) -> StorageResult<String> {
    if record.table.as_str() != table {
        return Err(StorageError::Serialization(format!(
            "expected {table} record link, got {}",
            record.table.as_str()
        )));
    }
    match record.key {
        RecordIdKey::String(id) => Ok(id),
        _ => Err(StorageError::Serialization(format!(
            "{table} record link is not a string key"
        ))),
    }
}

fn opt_record_key(record: Option<RecordId>, table: &'static str) -> StorageResult<Option<String>> {
    record.map(|record| record_key(record, table)).transpose()
}

#[derive(SurrealValue)]
struct WorkspaceBinding {
    workspace: RecordId,
}

#[derive(SurrealValue)]
struct WorkspaceRecordBinding {
    workspace: RecordId,
    record: RecordId,
}

#[derive(SurrealValue)]
struct AssetHashBinding {
    workspace: RecordId,
    content_hash: String,
}

#[derive(SurrealValue)]
struct AssetContent {
    asset_id: String,
    workspace_id: RecordId,
    kind: String,
    mime: String,
    original_filename: Option<String>,
    content_hash: String,
    size_bytes: i64,
    width: Option<i64>,
    height: Option<i64>,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
    created_at: Datetime,
    classification: String,
    exportable: bool,
    is_proxy_of: Option<String>,
    proxy_asset_id: Option<String>,
}

#[derive(SurrealValue)]
struct AssetRow {
    asset_id: String,
    workspace_id: RecordId,
    kind: String,
    mime: String,
    original_filename: Option<String>,
    content_hash: String,
    size_bytes: i64,
    width: Option<i64>,
    height: Option<i64>,
    created_at: Datetime,
    classification: String,
    exportable: bool,
    is_proxy_of: Option<String>,
    proxy_asset_id: Option<String>,
}

fn asset_to_domain(row: AssetRow) -> StorageResult<Asset> {
    Ok(Asset {
        asset_id: row.asset_id,
        workspace_id: record_key(row.workspace_id, "workspaces")?,
        kind: row.kind,
        mime: row.mime,
        original_filename: row.original_filename,
        content_hash: row.content_hash,
        size_bytes: row.size_bytes,
        width: row.width,
        height: row.height,
        created_at: row.created_at.into_inner(),
        classification: row.classification,
        exportable: row.exportable,
        is_proxy_of: row.is_proxy_of,
        proxy_asset_id: row.proxy_asset_id,
    })
}

pub(crate) async fn create_asset(
    db: &SurrealDataContext<'_>,
    asset_id: String,
    asset: NewAsset,
    metadata: MutationMetadata,
) -> StorageResult<Asset> {
    require_guarded_resource(&metadata, &asset_id)?;
    let content = AssetContent {
        asset_id: asset_id.clone(),
        workspace_id: thing("workspaces", asset.workspace_id),
        kind: asset.kind,
        mime: asset.mime,
        original_filename: asset.original_filename,
        content_hash: asset.content_hash,
        size_bytes: asset.size_bytes,
        width: asset.width,
        height: asset.height,
        last_job_id: metadata.job_id.map(|id| id.to_string()),
        last_workflow_id: metadata.workflow_id.map(|id| id.to_string()),
        last_actor_id: metadata.actor_id,
        edit_event_id: metadata.edit_event_id.to_string(),
        last_actor_kind: metadata.actor_kind.as_str().to_owned(),
        created_at: Datetime::from(metadata.timestamp),
        classification: asset.classification,
        exportable: asset.exportable,
        is_proxy_of: asset.is_proxy_of,
        proxy_asset_id: asset.proxy_asset_id,
    };
    let row = db
        .create_if_absent::<AssetRow, _>(ASSETS_TABLE, &asset_id, content)
        .await
        .map_err(map_err)?;
    let row = match row {
        Some(row) => row,
        None => {
            return Err(existing_or_denied(
                db,
                thing(ASSETS_TABLE, &asset_id),
                StorageError::Conflict("asset_id"),
            )
            .await)
        }
    };
    asset_to_domain(row)
}

pub(crate) async fn get_asset(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    asset_id: &str,
) -> StorageResult<Asset> {
    let row = db
        .query_first::<AssetRow, _>(
            "SELECT * FROM $record WHERE workspace_id = $workspace LIMIT 1;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(ASSETS_TABLE, asset_id),
            },
        )
        .await
        .map_err(map_err)?
        .ok_or(StorageError::NotFound("asset"))?;
    asset_to_domain(row)
}

pub(crate) async fn find_asset_by_content_hash(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    content_hash: &str,
) -> StorageResult<Option<Asset>> {
    db.query_first::<AssetRow, _>(
        "SELECT * FROM assets WHERE workspace_id = $workspace AND content_hash = $content_hash LIMIT 1;",
        AssetHashBinding {
            workspace: thing("workspaces", workspace_id),
            content_hash: content_hash.to_owned(),
        },
    )
    .await
    .map_err(map_err)?
    .map(asset_to_domain)
    .transpose()
}

#[derive(SurrealValue)]
struct MediaTierRow {
    tier_row_id: String,
    workspace_id: RecordId,
    asset_id: RecordId,
    tier: String,
    status: String,
    tier_asset_id: Option<RecordId>,
    content_hash: Option<String>,
    failure_reason: Option<String>,
    attempt_count: i64,
    created_at: Datetime,
    updated_at: Datetime,
}

fn media_tier_to_domain(row: MediaTierRow) -> StorageResult<MediaAssetTier> {
    Ok(MediaAssetTier {
        tier_row_id: row.tier_row_id,
        workspace_id: record_key(row.workspace_id, "workspaces")?,
        asset_id: record_key(row.asset_id, ASSETS_TABLE)?,
        tier: MediaTier::from_str(&row.tier)?,
        status: MediaTierStatus::from_str(&row.status)?,
        tier_asset_id: opt_record_key(row.tier_asset_id, ASSETS_TABLE)?,
        content_hash: row.content_hash,
        failure_reason: row.failure_reason,
        attempt_count: i32::try_from(row.attempt_count)
            .map_err(|_| StorageError::Serialization("attempt_count exceeds i32".to_owned()))?,
        created_at: row.created_at.into_inner(),
        updated_at: row.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct MediaTierUpsertBinding {
    record: RecordId,
    workspace: RecordId,
    asset: RecordId,
    tier: String,
    status: String,
    tier_asset: Option<RecordId>,
    content_hash: Option<String>,
    failure_reason: Option<String>,
}

#[derive(SurrealValue)]
struct MediaTierKeyBinding {
    workspace: RecordId,
    asset: RecordId,
    tier: String,
}

pub(crate) async fn upsert_media_tier(
    db: &SurrealDataContext<'_>,
    upsert: MediaTierUpsert,
) -> StorageResult<MediaAssetTier> {
    let row_id = format!("{}--{}", upsert.asset_id, upsert.tier.as_str());
    let result = db
        .query_first::<MediaTierRow, _>(
            "IF (SELECT VALUE workspace_id FROM $record LIMIT 1)[0] != NONE AND (SELECT VALUE workspace_id FROM $record LIMIT 1)[0] != $workspace { THROW 'HSK-LOOM-WORKSPACE-CONFLICT'; } ELSE { RETURN UPSERT $record SET tier_row_id = record::id($record), workspace_id = $workspace, asset_id = $asset, tier = $tier, status = $status, tier_asset_id = $tier_asset, content_hash = $content_hash, failure_reason = $failure_reason, attempt_count = attempt_count ?? 0, updated_at = time::now() RETURN AFTER; };",
            MediaTierUpsertBinding {
                record: thing("media_asset_tiers", row_id),
                workspace: thing("workspaces", upsert.workspace_id),
                asset: thing(ASSETS_TABLE, upsert.asset_id),
                tier: upsert.tier.as_str().to_owned(),
                status: upsert.status.as_str().to_owned(),
                tier_asset: upsert.tier_asset_id.map(|id| thing(ASSETS_TABLE, id)),
                content_hash: upsert.content_hash,
                failure_reason: upsert.failure_reason,
            },
        )
        .await
        .map_err(guarded_err)?
        .ok_or_else(|| StorageError::Database("media tier upsert returned no row".to_owned()))?;
    media_tier_to_domain(result)
}

#[derive(SurrealValue)]
struct MediaTierStatusBinding {
    workspace: RecordId,
    asset: RecordId,
    tier: String,
    status: String,
    failure_reason: Option<String>,
}

pub(crate) async fn set_media_tier_status(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    asset_id: &str,
    tier: MediaTier,
    status: MediaTierStatus,
    failure_reason: Option<String>,
) -> StorageResult<MediaAssetTier> {
    let row = db
        .query_values_at::<MediaTierRow, _>(
            "BEGIN TRANSACTION; LET $rows = UPDATE media_asset_tiers SET attempt_count += IF $status = 'pending' AND status != 'pending' { 1 } ELSE { 0 }, status = $status, failure_reason = $failure_reason, updated_at = time::now() WHERE workspace_id = $workspace AND asset_id = $asset AND tier = $tier RETURN AFTER; IF array::len($rows) = 0 { IF (SELECT VALUE id FROM media_asset_tiers WHERE workspace_id = $workspace AND asset_id = $asset AND tier = $tier LIMIT 1)[0] != NONE { THROW 'HSK-403-PROTECTED-RESOURCE'; }; THROW 'HSK-MEDIA-TIER-NOT-FOUND'; } ELSE { RETURN $rows[0]; }; COMMIT TRANSACTION;",
            MediaTierStatusBinding {
                workspace: thing("workspaces", workspace_id),
                asset: thing(ASSETS_TABLE, asset_id),
                tier: tier.as_str().to_owned(),
                status: status.as_str().to_owned(),
                failure_reason,
            },
            2,
        )
        .await
        .map_err(guarded_err)?
        .into_iter()
        .next()
        .ok_or(StorageError::NotFound("media_asset_tier"))?;
    media_tier_to_domain(row)
}

pub(crate) async fn get_media_tier(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    asset_id: &str,
    tier: MediaTier,
) -> StorageResult<Option<MediaAssetTier>> {
    db.query_first::<MediaTierRow, _>(
        "SELECT * FROM media_asset_tiers WHERE workspace_id = $workspace AND asset_id = $asset AND tier = $tier LIMIT 1;",
        MediaTierKeyBinding {
            workspace: thing("workspaces", workspace_id),
            asset: thing(ASSETS_TABLE, asset_id),
            tier: tier.as_str().to_owned(),
        },
    )
    .await
    .map_err(map_err)?
    .map(media_tier_to_domain)
    .transpose()
}

pub(crate) async fn list_media_tiers(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    asset_id: &str,
) -> StorageResult<Vec<MediaAssetTier>> {
    let rows = db
        .query_values::<MediaTierRow, _>(
            "SELECT * FROM media_asset_tiers WHERE workspace_id = $workspace AND asset_id = $record ORDER BY tier ASC;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(ASSETS_TABLE, asset_id),
            },
        )
        .await
        .map_err(map_err)?;
    rows.into_iter().map(media_tier_to_domain).collect()
}

pub(crate) async fn list_failed_media_tiers(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
) -> StorageResult<Vec<MediaAssetTier>> {
    db.query_values::<MediaTierRow, _>(
        "SELECT * FROM media_asset_tiers WHERE workspace_id = $workspace AND status = 'failed' ORDER BY updated_at DESC, tier_row_id ASC;",
        WorkspaceBinding {
            workspace: thing("workspaces", workspace_id),
        },
    )
    .await
    .map_err(map_err)?
    .into_iter()
    .map(media_tier_to_domain)
    .collect()
}

pub(crate) async fn delete_media_tiers(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    asset_id: &str,
) -> StorageResult<u64> {
    let rows = db
        .query_values::<MediaTierRow, _>(
            "DELETE media_asset_tiers WHERE workspace_id = $workspace AND asset_id = $record RETURN BEFORE;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(ASSETS_TABLE, asset_id),
            },
        )
        .await
        .map_err(map_err)?;
    Ok(rows.len() as u64)
}

#[derive(SurrealValue)]
struct CollectionRow {
    collection_id: String,
    workspace_id: RecordId,
    title: Option<String>,
    created_at: Datetime,
    updated_at: Datetime,
}

#[derive(SurrealValue)]
struct CollectionContent {
    collection_id: String,
    workspace_id: RecordId,
    title: Option<String>,
    created_at: Datetime,
    updated_at: Datetime,
}

#[derive(SurrealValue)]
struct CollectionMemberRow {
    asset_id: RecordId,
    position: i64,
}

#[derive(SurrealValue)]
struct CollectionMemberInput {
    record: RecordId,
    asset: RecordId,
    position: i64,
}

#[derive(SurrealValue)]
struct CollectionOrderBinding {
    collection: RecordId,
    workspace: RecordId,
    members: Vec<CollectionMemberInput>,
}

fn collection_to_domain(row: CollectionRow) -> StorageResult<LoomCollection> {
    Ok(LoomCollection {
        collection_id: row.collection_id,
        workspace_id: record_key(row.workspace_id, "workspaces")?,
        title: row.title,
        created_at: row.created_at.into_inner(),
        updated_at: row.updated_at.into_inner(),
    })
}

pub(crate) async fn create_loom_collection(
    db: &SurrealDataContext<'_>,
    collection_id: String,
    workspace_id: &str,
    title: Option<String>,
    metadata: MutationMetadata,
) -> StorageResult<LoomCollection> {
    require_guarded_resource(&metadata, &collection_id)?;
    let row = db
        .create_if_absent::<CollectionRow, _>(
            COLLECTIONS_TABLE,
            &collection_id,
            CollectionContent {
                collection_id: collection_id.clone(),
                workspace_id: thing("workspaces", workspace_id),
                title,
                created_at: Datetime::from(metadata.timestamp),
                updated_at: Datetime::from(metadata.timestamp),
            },
        )
        .await
        .map_err(map_err)?;
    let row = match row {
        Some(row) => row,
        None => {
            return Err(existing_or_denied(
                db,
                thing(COLLECTIONS_TABLE, &collection_id),
                StorageError::Conflict("loom_collection_id"),
            )
            .await)
        }
    };
    collection_to_domain(row)
}

pub(crate) async fn get_loom_collection(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    collection_id: &str,
) -> StorageResult<LoomCollectionWithMembers> {
    let binding = WorkspaceRecordBinding {
        workspace: thing("workspaces", workspace_id),
        record: thing(COLLECTIONS_TABLE, collection_id),
    };
    let row = db
        .query_first::<CollectionRow, _>(
            "SELECT * FROM $record WHERE workspace_id = $workspace LIMIT 1;",
            binding,
        )
        .await
        .map_err(map_err)?
        .ok_or(StorageError::NotFound("loom_collection"))?;
    let members = db
        .query_values::<CollectionMemberRow, _>(
            "SELECT asset_id, position FROM loom_collection_members WHERE collection_id = $record ORDER BY position ASC;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(COLLECTIONS_TABLE, collection_id),
            },
        )
        .await
        .map_err(map_err)?
        .into_iter()
        .map(|row| {
            Ok(LoomCollectionMember {
                asset_id: record_key(row.asset_id, ASSETS_TABLE)?,
                position: i32::try_from(row.position).map_err(|_| {
                    StorageError::Serialization("collection position exceeds i32".to_owned())
                })?,
            })
        })
        .collect::<StorageResult<Vec<_>>>()?;
    Ok(LoomCollectionWithMembers {
        collection: collection_to_domain(row)?,
        members,
    })
}

pub(crate) async fn set_loom_collection_order(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    collection_id: &str,
    asset_ids: &[String],
) -> StorageResult<LoomCollectionWithMembers> {
    if asset_ids.iter().collect::<HashSet<_>>().len() != asset_ids.len() {
        return Err(StorageError::Conflict("duplicate loom collection asset"));
    }
    let collection = thing(COLLECTIONS_TABLE, collection_id);
    let members = asset_ids
        .iter()
        .enumerate()
        .map(|(position, asset_id)| CollectionMemberInput {
            record: thing(
                "loom_collection_members",
                format!("{collection_id}--{asset_id}"),
            ),
            asset: thing(ASSETS_TABLE, asset_id),
            position: position as i64,
        })
        .collect();
    db.execute_returning(
        "BEGIN TRANSACTION; IF (SELECT VALUE id FROM $collection WHERE workspace_id = $workspace LIMIT 1)[0] = NONE { THROW 'HSK-LOOM-COLLECTION-NOT-FOUND'; }; DELETE loom_collection_members WHERE collection_id = $collection; IF (SELECT VALUE id FROM loom_collection_members WHERE collection_id = $collection LIMIT 1)[0] != NONE { THROW 'HSK-403-PROTECTED-RESOURCE'; }; FOR $member IN $members { IF array::len((CREATE $member.record SET collection_id = $collection, asset_id = $member.asset, position = $member.position RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; IF array::len((UPDATE $collection SET updated_at = time::now() RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; COMMIT TRANSACTION;",
        CollectionOrderBinding {
            collection,
            workspace: thing("workspaces", workspace_id),
            members,
        },
    )
    .await
    .map_err(guarded_err)?;
    get_loom_collection(db, workspace_id, collection_id).await
}

#[derive(SurrealValue)]
struct BlockRow {
    block_id: String,
    workspace_id: RecordId,
    content_type: String,
    document_id: Option<RecordId>,
    asset_id: Option<RecordId>,
    title: Option<String>,
    original_filename: Option<String>,
    content_hash: Option<String>,
    pinned: bool,
    favorite: bool,
    pin_order: Option<i64>,
    journal_date: Option<String>,
    created_at: Datetime,
    updated_at: Datetime,
    imported_at: Option<Datetime>,
    backlink_count: i64,
    mention_count: i64,
    tag_count: i64,
    derived_json: JsonValue,
    preview_status: String,
    thumbnail_asset_id: Option<RecordId>,
    proxy_asset_id: Option<RecordId>,
}

fn block_to_domain(row: BlockRow) -> StorageResult<LoomBlock> {
    let mut derived: LoomBlockDerived =
        serde_json::from_value(row.derived_json).unwrap_or_default();
    derived.backlink_count = row.backlink_count;
    derived.mention_count = row.mention_count;
    derived.tag_count = row.tag_count;
    derived.preview_status = PreviewStatus::from_str(&row.preview_status)?;
    derived.thumbnail_asset_id = opt_record_key(row.thumbnail_asset_id, ASSETS_TABLE)?;
    derived.proxy_asset_id = opt_record_key(row.proxy_asset_id, ASSETS_TABLE)?;
    Ok(LoomBlock {
        block_id: row.block_id,
        workspace_id: record_key(row.workspace_id, "workspaces")?,
        content_type: LoomBlockContentType::from_str(&row.content_type)?,
        document_id: opt_record_key(row.document_id, "documents")?,
        asset_id: opt_record_key(row.asset_id, ASSETS_TABLE)?,
        title: row.title,
        original_filename: row.original_filename,
        content_hash: row.content_hash,
        pinned: row.pinned,
        favorite: row.favorite,
        pin_order: row
            .pin_order
            .map(i32::try_from)
            .transpose()
            .map_err(|_| StorageError::Serialization("pin_order exceeds i32".to_owned()))?,
        journal_date: row.journal_date,
        created_at: row.created_at.into_inner(),
        updated_at: row.updated_at.into_inner(),
        imported_at: row.imported_at.map(Datetime::into_inner),
        derived,
    })
}

fn loom_search_text(block: &LoomBlock) -> String {
    [
        block.title.as_deref(),
        block.original_filename.as_deref(),
        block.derived.full_text_index.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}

#[derive(SurrealValue)]
struct BlockContent {
    block_id: String,
    workspace_id: RecordId,
    content_type: String,
    document_id: Option<RecordId>,
    asset_id: Option<RecordId>,
    title: Option<String>,
    original_filename: Option<String>,
    content_hash: Option<String>,
    pinned: bool,
    favorite: bool,
    pin_order: Option<i64>,
    journal_date: Option<String>,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
    created_at: Datetime,
    updated_at: Datetime,
    imported_at: Option<Datetime>,
    backlink_count: i64,
    mention_count: i64,
    tag_count: i64,
    derived_json: JsonValue,
    preview_status: String,
    thumbnail_asset_id: Option<RecordId>,
    proxy_asset_id: Option<RecordId>,
}

#[derive(SurrealValue)]
struct BlockCreateBinding {
    block: RecordId,
    content: BlockContent,
    search: RecordId,
    workspace: RecordId,
    content_type: String,
    search_text: String,
}

fn block_content(
    id: String,
    block: NewLoomBlock,
    metadata: MutationMetadata,
) -> StorageResult<BlockContent> {
    let derived_json = serde_json::to_value(&block.derived)?;
    Ok(BlockContent {
        block_id: id,
        workspace_id: thing("workspaces", block.workspace_id),
        content_type: block.content_type.as_str().to_owned(),
        document_id: block.document_id.map(|id| thing("documents", id)),
        asset_id: block.asset_id.map(|id| thing(ASSETS_TABLE, id)),
        title: block.title,
        original_filename: block.original_filename,
        content_hash: block.content_hash,
        pinned: block.pinned,
        favorite: false,
        pin_order: None,
        journal_date: block.journal_date,
        last_job_id: metadata.job_id.map(|id| id.to_string()),
        last_workflow_id: metadata.workflow_id.map(|id| id.to_string()),
        last_actor_id: metadata.actor_id,
        edit_event_id: metadata.edit_event_id.to_string(),
        last_actor_kind: metadata.actor_kind.as_str().to_owned(),
        created_at: Datetime::from(metadata.timestamp),
        updated_at: Datetime::from(metadata.timestamp),
        imported_at: block.imported_at.map(Datetime::from),
        backlink_count: block.derived.backlink_count,
        mention_count: block.derived.mention_count,
        tag_count: block.derived.tag_count,
        derived_json,
        preview_status: block.derived.preview_status.as_str().to_owned(),
        thumbnail_asset_id: block
            .derived
            .thumbnail_asset_id
            .map(|id| thing(ASSETS_TABLE, id)),
        proxy_asset_id: block
            .derived
            .proxy_asset_id
            .map(|id| thing(ASSETS_TABLE, id)),
    })
}

pub(crate) async fn create_loom_block(
    db: &SurrealDataContext<'_>,
    block: NewLoomBlock,
    metadata: MutationMetadata,
) -> StorageResult<LoomBlock> {
    let id = block
        .block_id
        .clone()
        .unwrap_or_else(|| Uuid::now_v7().to_string());
    if id.trim().is_empty() || id.trim() != id {
        return Err(StorageError::Validation(
            "loom block_id must be non-empty without surrounding whitespace",
        ));
    }
    require_guarded_resource(&metadata, &id)?;
    let preview = LoomBlock {
        block_id: id.clone(),
        workspace_id: block.workspace_id.clone(),
        content_type: block.content_type.clone(),
        document_id: block.document_id.clone(),
        asset_id: block.asset_id.clone(),
        title: block.title.clone(),
        original_filename: block.original_filename.clone(),
        content_hash: block.content_hash.clone(),
        pinned: block.pinned,
        favorite: false,
        pin_order: None,
        journal_date: block.journal_date.clone(),
        created_at: metadata.timestamp,
        updated_at: metadata.timestamp,
        imported_at: block.imported_at,
        derived: block.derived.clone(),
    };
    let content = block_content(id.clone(), block, metadata)?;
    let row = db
        .query_values_at::<BlockRow, _>(
            "BEGIN TRANSACTION; CREATE $block CONTENT $content RETURN AFTER; UPSERT $search SET block_id = $block, workspace_id = $workspace, content_type = $content_type, search_text = $search_text, indexed_at = time::now(); COMMIT TRANSACTION;",
            BlockCreateBinding {
                block: thing(BLOCKS_TABLE, id.clone()),
                content,
                search: thing("loom_block_search_index", id),
                workspace: thing("workspaces", preview.workspace_id.clone()),
                content_type: preview.content_type.as_str().to_owned(),
                search_text: loom_search_text(&preview),
            },
            1,
        )
        .await
        .map_err(guarded_err)?
        .into_iter()
        .next()
        .ok_or_else(|| StorageError::Database("loom block create returned no row".to_owned()))?;
    block_to_domain(row)
}

#[derive(SurrealValue)]
struct JournalBinding {
    workspace: RecordId,
    journal_date: String,
}

pub(crate) async fn get_or_create_daily_journal_block(
    db: &SurrealDataContext<'_>,
    new_block_id: String,
    workspace_id: &str,
    journal_date: &str,
    metadata: MutationMetadata,
) -> StorageResult<LoomBlock> {
    require_guarded_resource(&metadata, &new_block_id)?;
    if let Some(row) = db
        .query_first::<BlockRow, _>(
            "SELECT * FROM loom_blocks WHERE workspace_id = $workspace AND content_type = 'journal' AND journal_date = $journal_date LIMIT 1;",
            JournalBinding {
                workspace: thing("workspaces", workspace_id),
                journal_date: journal_date.to_owned(),
            },
        )
        .await
        .map_err(map_err)?
    {
        return block_to_domain(row);
    }
    pause_after_decision().await;
    let title = format!("Daily Note {journal_date}");
    let mut derived = LoomBlockDerived::default();
    derived.full_text_index = Some(format!("# {title}\n\n"));
    // Inline create so the journal lookup and the CREATE run in one guarded attempt.
    let id = new_block_id;
    let block = NewLoomBlock {
        block_id: Some(id.clone()),
        workspace_id: workspace_id.to_owned(),
        content_type: LoomBlockContentType::Journal,
        document_id: None,
        asset_id: None,
        title: Some(title),
        original_filename: None,
        content_hash: None,
        pinned: false,
        journal_date: Some(journal_date.to_owned()),
        imported_at: None,
        derived,
    };
    let preview = LoomBlock {
        block_id: id.clone(),
        workspace_id: workspace_id.to_owned(),
        content_type: block.content_type.clone(),
        document_id: None,
        asset_id: None,
        title: block.title.clone(),
        original_filename: None,
        content_hash: None,
        pinned: false,
        favorite: false,
        pin_order: None,
        journal_date: block.journal_date.clone(),
        created_at: metadata.timestamp,
        updated_at: metadata.timestamp,
        imported_at: None,
        derived: block.derived.clone(),
    };
    let content = block_content(id.clone(), block, metadata)?;
    let row = db
        .query_values_at::<BlockRow, _>(
            "BEGIN TRANSACTION; CREATE $block CONTENT $content RETURN AFTER; UPSERT $search SET block_id = $block, workspace_id = $workspace, content_type = 'journal', search_text = $search_text, indexed_at = time::now(); COMMIT TRANSACTION;",
            BlockCreateBinding {
                block: thing(BLOCKS_TABLE, id.clone()),
                content,
                search: thing("loom_block_search_index", id),
                workspace: thing("workspaces", workspace_id),
                content_type: "journal".to_owned(),
                search_text: loom_search_text(&preview),
            },
            1,
        )
        .await
        .map_err(journal_create_err)?
        .into_iter()
        .next()
        .ok_or_else(|| StorageError::Database("journal create returned no row".to_owned()))?;
    block_to_domain(row)
}

pub(crate) async fn get_loom_block(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<LoomBlock> {
    let row = db
        .query_first::<BlockRow, _>(
            "SELECT * FROM $record WHERE workspace_id = $workspace LIMIT 1;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(BLOCKS_TABLE, block_id),
            },
        )
        .await
        .map_err(map_err)?
        .ok_or(StorageError::NotFound("loom_block"))?;
    block_to_domain(row)
}

pub(crate) async fn find_loom_block_by_content_hash(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    content_hash: &str,
) -> StorageResult<Option<LoomBlock>> {
    db.query_first::<BlockRow, _>(
        "SELECT * FROM loom_blocks WHERE workspace_id = $workspace AND content_hash = $content_hash LIMIT 1;",
        AssetHashBinding {
            workspace: thing("workspaces", workspace_id),
            content_hash: content_hash.to_owned(),
        },
    )
    .await
    .map_err(map_err)?
    .map(block_to_domain)
    .transpose()
}

pub(crate) async fn find_loom_block_by_asset_id(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    asset_id: &str,
) -> StorageResult<Option<LoomBlock>> {
    db.query_first::<BlockRow, _>(
        "SELECT * FROM loom_blocks WHERE workspace_id = $workspace AND asset_id = $record ORDER BY updated_at DESC LIMIT 1;",
        WorkspaceRecordBinding {
            workspace: thing("workspaces", workspace_id),
            record: thing(ASSETS_TABLE, asset_id),
        },
    )
    .await
    .map_err(map_err)?
    .map(block_to_domain)
    .transpose()
}

#[derive(SurrealValue)]
struct BlockUpdateBinding {
    index_content: Option<super::loom_search::IndexContent>,
    index_event: Option<super::loom_search::KernelReceiptWrite>,
    /// Bare copy of `index_event.idempotency_key`, as `ledger_key` below.
    index_key: Option<String>,
    block: RecordId,
    workspace: RecordId,
    title: Option<String>,
    pinned: Option<bool>,
    favorite: Option<bool>,
    pin_order: Option<i64>,
    journal_date: Option<String>,
    expected_updated_at: Option<Datetime>,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
    updated_at: Datetime,
    search: RecordId,
    search_text: String,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
}

/// Block metadata mutation (favorite / pinned / title / journal_date / pin_order). MT-150: the
/// KNOWLEDGE_LOOM_BLOCK_MUTATED receipt is appended by `loom_ledger_append_sql!` inside the SAME
/// transaction as the block row AND the search-index update, and the block binds
/// `event_ledger_event_id` to that exact receipt. A request that changes nothing (every requested
/// value already equals the stored value) is a no-op: no write, no receipt. An exact retry of an
/// already-committed request (same `MutationMetadata`, hence the same deterministic idempotency
/// key) re-reads the committed row without re-applying or re-receipting it.
///
/// The key of the index receipt comes from the indexed text. A title that returns to an earlier text of the same login
/// therefore meets the receipt that this text already has, and the index row points to that receipt again.
pub(crate) async fn update_loom_block(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
    update: LoomBlockUpdate,
    metadata: MutationMetadata,
) -> StorageResult<LoomBlock> {
    require_guarded_resource(&metadata, block_id)?;
    let existing = get_loom_block(db, workspace_id, block_id).await?;
    let mut projected = existing.clone();
    let mut fields_changed: Vec<&str> = Vec::new();
    if let Some(value) = update.title.clone() {
        if projected.title.as_deref() != Some(value.as_str()) {
            fields_changed.push("title");
        }
        projected.title = Some(value);
    }
    if let Some(value) = update.pinned {
        if projected.pinned != value {
            fields_changed.push("pinned");
        }
        projected.pinned = value;
    }
    if let Some(value) = update.favorite {
        if projected.favorite != value {
            fields_changed.push("favorite");
        }
        projected.favorite = value;
    }
    if let Some(value) = update.pin_order {
        if projected.pin_order != Some(value) {
            fields_changed.push("pin_order");
        }
        projected.pin_order = Some(value);
    }
    if let Some(value) = update.journal_date.clone() {
        if projected.journal_date.as_deref() != Some(value.as_str()) {
            fields_changed.push("journal_date");
        }
        projected.journal_date = Some(value);
    }
    if fields_changed.is_empty() {
        if let Some(expected) = update.expected_updated_at {
            if existing.updated_at != expected {
                return Err(StorageError::Conflict("loom_block_stale_updated_at"));
            }
        }
        return Ok(existing);
    }
    let identity = LoomMutationIdentity::from_metadata(&metadata);
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_block",
        block_id,
        "update",
        json!({
            "fields_changed": fields_changed,
            "title": projected.title,
            "pinned": projected.pinned,
            "favorite": projected.favorite,
            "pin_order": projected.pin_order,
            "journal_date": projected.journal_date,
        }),
        &identity,
    )?;
    let (_, mut ledger) = event_ledger::prepare_event(event)?;
    // MT-109 C2 (diagnosis b): a record-user scope authorizes the block resource, so bind the
    // receipt to the block workspace as `fn::mt120_loom_receipt` requires.
    if super::current_record_user_scope().is_some() {
        ledger.wsids = vec![workspace_id.to_owned()];
    }
    let (index_content, index_event) = if super::current_record_user_scope().is_some()
        && fields_changed.contains(&"title") {
        let exact = event_ledger::current_loom_exact_scope(db, workspace_id).await?;
        let (content, event) = super::loom_search::keyword_index(&exact, &projected)?;
        (Some(content), Some(event))
    } else { (None, None) };
    // Result-set index 6: BEGIN(0), workspace guard(1), receipt read(2), receipt append(3),
    // receipt bind(4), apply-once block(5), read(6), COMMIT(7).
    let rows = db
        .query_values_at::<BlockRow, _>(
            concat!(
                "BEGIN TRANSACTION; ",
                "IF (SELECT VALUE workspace_id FROM $block LIMIT 1)[0] != $workspace { THROW 'HSK-LOOM-NOT-FOUND'; }; ",
                loom_ledger_append_sql!(),
                "IF $existing_receipt = NONE { ",
                "IF $expected_updated_at != NONE AND (SELECT VALUE updated_at FROM $block LIMIT 1)[0] != $expected_updated_at { THROW 'HSK-LOOM-STALE'; }; ",
                "IF array::len((UPDATE $block SET title = IF $title = NONE { title } ELSE { $title }, pinned = IF $pinned = NONE { pinned } ELSE { $pinned }, favorite = IF $favorite = NONE { favorite } ELSE { $favorite }, pin_order = IF $pin_order = NONE { pin_order } ELSE { $pin_order }, journal_date = IF $journal_date = NONE { journal_date } ELSE { $journal_date }, last_job_id = $last_job_id, last_workflow_id = $last_workflow_id, last_actor_id = $last_actor_id, edit_event_id = $edit_event_id, last_actor_kind = $last_actor_kind, updated_at = $updated_at, event_ledger_event_id = $receipt RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "IF $index_content != NONE { ",
                "LET $indexed_receipts = (SELECT * FROM kernel_event_ledger WHERE idempotency_key = $index_key LIMIT 2); ",
                "IF array::len($indexed_receipts) = 0 { IF array::len((CREATE type::record('kernel_event_ledger', $index_event.event_id) CONTENT $index_event RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; } ELSE IF array::len($indexed_receipts) != 1 OR $indexed_receipts[0].payload_hash != $index_event.payload_hash OR $indexed_receipts[0].payload != $index_event.payload OR $indexed_receipts[0].source_component != $index_event.source_component OR $indexed_receipts[0].aggregate_type != $index_event.aggregate_type OR $indexed_receipts[0].aggregate_id != $index_event.aggregate_id OR $indexed_receipts[0].actor_kind != $index_event.actor_kind OR $indexed_receipts[0].actor_id != $index_event.actor_id OR $indexed_receipts[0].wsids != $index_event.wsids OR $indexed_receipts[0].authority_session_id != $index_event.authority_session_id { THROW 'HSK-LOOM-INDEX-RECEIPT-CONFLICT'; }; ",
                "IF array::len((UPSERT $search CONTENT object::extend($index_content, { index_event_id: IF array::len($indexed_receipts) = 0 { $index_content.index_event_id } ELSE { $indexed_receipts[0].id } }) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "} ELSE IF (SELECT VALUE id FROM $search)[0] != NONE AND array::len((UPDATE $search SET search_text = $search_text, indexed_at = time::now() RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "}; ",
                "SELECT * FROM $block; ",
                "COMMIT TRANSACTION;"
            ),
            BlockUpdateBinding {
                index_content,
                index_key: index_event.as_ref().map(|event| event.idempotency_key.clone()),
                index_event,
                block: thing(BLOCKS_TABLE, block_id),
                workspace: thing("workspaces", workspace_id),
                title: update.title,
                pinned: update.pinned,
                favorite: update.favorite,
                pin_order: update.pin_order.map(i64::from),
                journal_date: update.journal_date,
                expected_updated_at: update.expected_updated_at.map(Datetime::from),
                last_job_id: metadata.job_id.map(|id| id.to_string()),
                last_workflow_id: metadata.workflow_id.map(|id| id.to_string()),
                last_actor_id: metadata.actor_id,
                edit_event_id: metadata.edit_event_id.to_string(),
                last_actor_kind: metadata.actor_kind.as_str().to_owned(),
                updated_at: Datetime::from(metadata.timestamp),
                search: thing("loom_block_search_index", block_id),
                search_text: loom_search_text(&projected),
                ledger_key: ledger.idempotency_key.clone(),
                ledger,
            },
            6,
        )
        .await
        .map_err(guarded_err)?;
    block_to_domain(
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("loom_block"))?,
    )
}

#[derive(SurrealValue)]
struct PreviewBinding {
    block: RecordId,
    workspace: RecordId,
    preview_status: String,
    thumbnail: Option<RecordId>,
    proxy: Option<RecordId>,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
    updated_at: Datetime,
}

pub(crate) async fn set_loom_block_preview(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
    preview_status: PreviewStatus,
    thumbnail_asset_id: Option<String>,
    proxy_asset_id: Option<String>,
    metadata: MutationMetadata,
) -> StorageResult<()> {
    require_guarded_resource(&metadata, block_id)?;
    let count = db
        .execute_returning(
            "UPDATE $block SET preview_status = $preview_status, thumbnail_asset_id = $thumbnail, proxy_asset_id = $proxy, last_job_id = $last_job_id, last_workflow_id = $last_workflow_id, last_actor_id = $last_actor_id, edit_event_id = $edit_event_id, last_actor_kind = $last_actor_kind, updated_at = $updated_at WHERE workspace_id = $workspace RETURN AFTER;",
            PreviewBinding {
                block: thing(BLOCKS_TABLE, block_id),
                workspace: thing("workspaces", workspace_id),
                preview_status: preview_status.as_str().to_owned(),
                thumbnail: thumbnail_asset_id.map(|id| thing(ASSETS_TABLE, id)),
                proxy: proxy_asset_id.map(|id| thing(ASSETS_TABLE, id)),
                last_job_id: metadata.job_id.map(|id| id.to_string()),
                last_workflow_id: metadata.workflow_id.map(|id| id.to_string()),
                last_actor_id: metadata.actor_id,
                edit_event_id: metadata.edit_event_id.to_string(),
                last_actor_kind: metadata.actor_kind.as_str().to_owned(),
                updated_at: Datetime::from(metadata.timestamp),
            },
        )
        .await
        .map_err(map_err)?;
    if count == 0 {
        Err(StorageError::NotFound("loom_block"))
    } else {
        Ok(())
    }
}

pub(crate) async fn delete_loom_block(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<()> {
    // MT-151: the neighbour set is computed inside the transaction (same snapshot as the
    // DELETE) instead of from a Rust pre-read, so an edge committed between the two is
    // never left with a stale count; an edge writer still in flight collides on this
    // block's record at commit (its count UPDATE writes the key this DELETE removes).
    db.execute_returning(
        "BEGIN TRANSACTION; IF (SELECT VALUE id FROM $record WHERE workspace_id = $workspace LIMIT 1)[0] = NONE { THROW 'HSK-LOOM-NOT-FOUND'; }; LET $affected = array::distinct(array::flatten((SELECT VALUE [source_block_id, target_block_id] FROM loom_edges WHERE workspace_id = $workspace AND (source_block_id = $record OR target_block_id = $record)))); IF array::len((DELETE $record RETURN BEFORE)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; FOR $block IN $affected { IF $block != $record AND (SELECT VALUE id FROM $block)[0] != NONE { IF array::len((UPDATE $block SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $block AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $block AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $block AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; }; COMMIT TRANSACTION;",
        DeleteBlockBinding {
            workspace: thing("workspaces", workspace_id),
            record: thing(BLOCKS_TABLE, block_id),
        },
    )
    .await
    .map_err(guarded_err)?;
    Ok(())
}

#[derive(SurrealValue)]
struct DeleteBlockBinding {
    workspace: RecordId,
    record: RecordId,
}

#[derive(SurrealValue)]
struct EdgeRow {
    edge_id: String,
    workspace_id: RecordId,
    source_block_id: RecordId,
    target_block_id: RecordId,
    edge_type: String,
    created_by: String,
    created_at: Datetime,
    crdt_site_id: Option<String>,
    source_document_id: Option<String>,
    source_text_block_id: Option<String>,
    offset_start: Option<i64>,
    offset_end: Option<i64>,
    event_ledger_event_id: Option<RecordId>,
}

fn edge_to_domain(row: EdgeRow) -> StorageResult<LoomEdge> {
    let source_anchor = match (
        row.source_document_id,
        row.source_text_block_id,
        row.offset_start,
        row.offset_end,
    ) {
        (Some(document_id), Some(block_id), Some(offset_start), Some(offset_end)) => {
            Some(LoomSourceAnchor {
                document_id,
                block_id,
                offset_start,
                offset_end,
            })
        }
        // Rich-document backlink projection knows the owning document and text block, but its
        // extraction contract does not claim character offsets. Keep that internal ownership
        // metadata without fabricating a positioned public source anchor.
        (Some(_), Some(_), None, None) => None,
        (None, None, None, None) => None,
        _ => {
            return Err(StorageError::Serialization(
                "partial loom edge source anchor".to_owned(),
            ));
        }
    };
    Ok(LoomEdge {
        edge_id: row.edge_id,
        workspace_id: record_key(row.workspace_id, "workspaces")?,
        source_block_id: record_key(row.source_block_id, BLOCKS_TABLE)?,
        target_block_id: record_key(row.target_block_id, BLOCKS_TABLE)?,
        edge_type: LoomEdgeType::from_str(&row.edge_type)?,
        created_by: LoomEdgeCreatedBy::from_str(&row.created_by)?,
        created_at: row.created_at.into_inner(),
        crdt_site_id: row.crdt_site_id,
        source_anchor,
        event_ledger_event_id: opt_record_key(row.event_ledger_event_id, "kernel_event_ledger")?,
    })
}

#[derive(SurrealValue)]
struct EdgeContent {
    edge_id: String,
    workspace_id: RecordId,
    source_block_id: RecordId,
    target_block_id: RecordId,
    edge_type: String,
    created_by: String,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
    created_at: Datetime,
    crdt_site_id: Option<String>,
    source_document_id: Option<String>,
    source_text_block_id: Option<String>,
    offset_start: Option<i64>,
    offset_end: Option<i64>,
}

#[derive(SurrealValue)]
struct EdgeCreateBinding {
    edge: RecordId,
    content: EdgeContent,
    workspace: RecordId,
    source: RecordId,
    target: RecordId,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
}

/// Edge creation (tag / mention / ...). MT-150: the KNOWLEDGE_LOOM_TAG_MUTATED receipt
/// (aggregate_type `loom_edge`, aggregate_id = edge_id, operation `create`) is appended by
/// `loom_ledger_append_sql!` inside the SAME transaction as the edge CREATE and BOTH endpoint
/// mention/tag/backlink recomputes, and the edge binds `event_ledger_event_id` to that exact
/// receipt. An exact retry of an already-committed request re-reads the committed edge; a
/// different request reusing a committed edge id is a typed conflict
/// (`HSK-LOOM-EDGE-EXISTS`) whose transaction -- including the receipt it appended -- rolls back.
pub(crate) async fn create_loom_edge(
    db: &SurrealDataContext<'_>,
    edge: NewLoomEdge,
    metadata: MutationMetadata,
) -> StorageResult<LoomEdge> {
    let PreparedEdgeCreate {
        edge,
        content,
        workspace,
        source,
        target,
        ledger,
    } = prepare_edge_create(edge, &metadata)?;
    // Result-set index 6: BEGIN(0), endpoint guard(1), receipt read(2), receipt append(3),
    // receipt bind(4), create-once block(5), read(6), COMMIT(7).
    // MT-153: `$receipt` is bound (4) before the create-once block, so the CREATE binds the
    // edge to its receipt itself; a second record-user write of the new edge only to set
    // `event_ledger_event_id` would re-evaluate both endpoints' update permission.
    let rows = db
        .query_values_at::<EdgeRow, _>(
            concat!(
                "BEGIN TRANSACTION; ",
                "IF (SELECT VALUE workspace_id FROM $source LIMIT 1)[0] != $workspace OR (SELECT VALUE workspace_id FROM $target LIMIT 1)[0] != $workspace { THROW 'HSK-LOOM-NOT-FOUND'; }; ",
                loom_ledger_append_sql!(),
                "IF $existing_receipt = NONE { ",
                "IF record::exists($edge) { THROW 'HSK-LOOM-EDGE-EXISTS'; }; ",
                "IF array::len((CREATE $edge SET edge_id = $content.edge_id, workspace_id = $content.workspace_id, source_block_id = $content.source_block_id, target_block_id = $content.target_block_id, edge_type = $content.edge_type, created_by = $content.created_by, last_job_id = $content.last_job_id, last_workflow_id = $content.last_workflow_id, last_actor_id = $content.last_actor_id, edit_event_id = $content.edit_event_id, last_actor_kind = $content.last_actor_kind, created_at = $content.created_at, crdt_site_id = $content.crdt_site_id, source_document_id = $content.source_document_id, source_text_block_id = $content.source_text_block_id, offset_start = $content.offset_start, offset_end = $content.offset_end, event_ledger_event_id = $receipt RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "IF array::len((UPDATE $source SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $source AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $source AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $source AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "IF array::len((UPDATE $target SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $target AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $target AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $target AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "}; ",
                "SELECT * FROM $edge; ",
                "COMMIT TRANSACTION;"
            ),
            EdgeCreateBinding {
                edge,
                content,
                workspace,
                source,
                target,
                ledger_key: ledger.idempotency_key.clone(),
                ledger,
            },
            6,
        )
        .await
        .map_err(guarded_err)?;
    edge_to_domain(
        rows.into_iter()
            .next()
            .ok_or_else(|| StorageError::Database("loom edge create returned no row".to_owned()))?,
    )
}

/// The bindings an edge CREATE needs: record ids, row content and the
/// KNOWLEDGE_LOOM_TAG_MUTATED `create` receipt (shared by [`create_loom_edge`] and
/// [`move_loom_tag_edge`], so both produce the same receipt payload and idempotency key).
struct PreparedEdgeCreate {
    edge: RecordId,
    content: EdgeContent,
    workspace: RecordId,
    source: RecordId,
    target: RecordId,
    ledger: event_ledger::LedgerWrite,
}

fn prepare_edge_create(
    edge: NewLoomEdge,
    metadata: &MutationMetadata,
) -> StorageResult<PreparedEdgeCreate> {
    let id = edge
        .edge_id
        .clone()
        .unwrap_or_else(|| Uuid::now_v7().to_string());
    require_guarded_resource(metadata, &id)?;
    let identity = LoomMutationIdentity::from_metadata(metadata);
    let event = build_loom_mutation_event(
        &edge.workspace_id,
        "loom_edge",
        &id,
        "create",
        json!({
            "source_block_id": edge.source_block_id,
            "target_block_id": edge.target_block_id,
            "edge_type": edge.edge_type.as_str(),
            "created_by": edge.created_by.as_str(),
            "crdt_site_id": edge.crdt_site_id,
            "source_anchor": edge.source_anchor.as_ref().map(|anchor| json!({
                "document_id": anchor.document_id,
                "block_id": anchor.block_id,
                "offset_start": anchor.offset_start,
                "offset_end": anchor.offset_end,
            })),
        }),
        &identity,
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    let (source_document_id, source_text_block_id, offset_start, offset_end) =
        match edge.source_anchor {
            Some(anchor) => (
                Some(anchor.document_id),
                Some(anchor.block_id),
                Some(anchor.offset_start),
                Some(anchor.offset_end),
            ),
            None => (None, None, None, None),
        };
    let source = thing(BLOCKS_TABLE, edge.source_block_id);
    let target = thing(BLOCKS_TABLE, edge.target_block_id);
    Ok(PreparedEdgeCreate {
        edge: thing(EDGES_TABLE, id.clone()),
        content: EdgeContent {
            edge_id: id,
            workspace_id: thing("workspaces", edge.workspace_id.clone()),
            source_block_id: source.clone(),
            target_block_id: target.clone(),
            edge_type: edge.edge_type.as_str().to_owned(),
            created_by: edge.created_by.as_str().to_owned(),
            last_job_id: metadata.job_id.map(|id| id.to_string()),
            last_workflow_id: metadata.workflow_id.map(|id| id.to_string()),
            last_actor_id: metadata.actor_id.clone(),
            edit_event_id: metadata.edit_event_id.to_string(),
            last_actor_kind: metadata.actor_kind.as_str().to_owned(),
            created_at: Datetime::from(metadata.timestamp),
            crdt_site_id: edge.crdt_site_id,
            source_document_id,
            source_text_block_id,
            offset_start,
            offset_end,
        },
        workspace: thing("workspaces", edge.workspace_id),
        source,
        target,
        ledger,
    })
}

/// Edge deletion. MT-150: the KNOWLEDGE_LOOM_TAG_MUTATED receipt (operation `delete`) is
/// appended by `loom_ledger_append_sql!` inside the SAME transaction as the edge DELETE and
/// BOTH endpoint count recomputes; it stays durable in the ledger under aggregate_id = edge_id
/// although the edge row is gone. The domain read-back returns the deleted edge with the
/// receipt it carried while it existed; the delete receipt itself is read from the ledger.
pub(crate) async fn delete_loom_edge(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    edge_id: &str,
    metadata: MutationMetadata,
) -> StorageResult<LoomEdge> {
    require_guarded_resource(&metadata, edge_id)?;
    let existing = db
        .query_first::<EdgeRow, _>(
            "SELECT * FROM $record WHERE workspace_id = $workspace LIMIT 1;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(EDGES_TABLE, edge_id),
            },
        )
        .await
        .map_err(map_err)?
        .ok_or(StorageError::NotFound("loom_edge"))?;
    let mapped = edge_to_domain(existing)?;
    let ledger = prepare_edge_delete_receipt(workspace_id, &mapped, &metadata)?;
    db.execute_returning(
        concat!(
            "BEGIN TRANSACTION; ",
            "IF (SELECT VALUE workspace_id FROM $record LIMIT 1)[0] != $workspace { THROW 'HSK-LOOM-EDGE-NOT-FOUND'; }; ",
            loom_ledger_append_sql!(),
            "IF array::len((DELETE $record RETURN BEFORE)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
            "IF array::len((UPDATE $source SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $source AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $source AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $source AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
            "IF array::len((UPDATE $target SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $target AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $target AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $target AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
            "COMMIT TRANSACTION;"
        ),
        DeleteEdgeBinding {
            workspace: thing("workspaces", workspace_id),
            record: thing(EDGES_TABLE, edge_id),
            source: thing(BLOCKS_TABLE, mapped.source_block_id.clone()),
            target: thing(BLOCKS_TABLE, mapped.target_block_id.clone()),
            ledger_key: ledger.idempotency_key.clone(),
            ledger,
        },
    )
    .await
    .map_err(guarded_err)?;
    Ok(mapped)
}

/// The KNOWLEDGE_LOOM_TAG_MUTATED `delete` receipt for `edge` (shared by [`delete_loom_edge`]
/// and [`move_loom_tag_edge`]: same payload, same idempotency key).
fn prepare_edge_delete_receipt(
    workspace_id: &str,
    edge: &LoomEdge,
    metadata: &MutationMetadata,
) -> StorageResult<event_ledger::LedgerWrite> {
    let identity = LoomMutationIdentity::from_metadata(metadata);
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_edge",
        &edge.edge_id,
        "delete",
        json!({
            "source_block_id": edge.source_block_id,
            "target_block_id": edge.target_block_id,
            "edge_type": edge.edge_type.as_str(),
        }),
        &identity,
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    Ok(ledger)
}

/// MT-153 F2: a Kanban card move (one tag edge created, one tag edge of the same card deleted)
/// as ONE transaction instead of a create transaction plus a pre-read and a delete
/// transaction. Per edge it keeps exactly what [`create_loom_edge`] / [`delete_loom_edge`]
/// write: the endpoint guards, a KNOWLEDGE_LOOM_TAG_MUTATED receipt with the same payload and
/// idempotency key (appended by `loom_ledger_append_named_sql!`, bare `$add_*` / `$del_*`
/// params so the receipt pre-reads stay index lookups), the EDGE-EXISTS conflict guard, the
/// CREATE with its receipt and the DELETE with its `!= 1` denial. The mention/tag/backlink
/// recounts use the unchanged `array::len` formulas, once per affected block (card, new hub,
/// old hub) after both edge writes. Every read runs inside the transaction, so a commit-conflict
/// retry of the guarded closure re-reads everything.
///
/// Result-set index 14: BEGIN(0), add endpoint guard(1), removed-edge guard(2), add receipt
/// read/append/bind(3-5), delete receipt read/append/bind(6-8), create-once block(9),
/// DELETE(10), card recount(11), new-hub recount(12), old-hub recount(13), read(14), COMMIT(15).
pub(crate) async fn move_loom_tag_edge(
    db: &SurrealDataContext<'_>,
    add: NewLoomEdge,
    add_metadata: MutationMetadata,
    remove: LoomEdge,
    remove_metadata: MutationMetadata,
) -> StorageResult<LoomEdge> {
    require_guarded_resource(&remove_metadata, &remove.edge_id)?;
    if remove.workspace_id != add.workspace_id
        || remove.source_block_id != add.source_block_id
        || remove.target_block_id == add.target_block_id
    {
        return Err(StorageError::Validation(
            "loom tag move needs one card, one new and one different removed tag edge",
        ));
    }
    let workspace_id = add.workspace_id.clone();
    let PreparedEdgeCreate {
        edge,
        content,
        workspace,
        source,
        target,
        ledger,
    } = prepare_edge_create(add, &add_metadata)?;
    let del_ledger = prepare_edge_delete_receipt(&workspace_id, &remove, &remove_metadata)?;
    let rows = db
        .query_values_at::<EdgeRow, _>(
            concat!(
                "BEGIN TRANSACTION; ",
                "IF (SELECT VALUE workspace_id FROM $source LIMIT 1)[0] != $workspace OR (SELECT VALUE workspace_id FROM $add_target LIMIT 1)[0] != $workspace { THROW 'HSK-LOOM-NOT-FOUND'; }; ",
                "IF (SELECT VALUE workspace_id FROM $del_record LIMIT 1)[0] != $workspace { THROW 'HSK-LOOM-EDGE-NOT-FOUND'; }; ",
                loom_ledger_append_named_sql!("$add_ledger", "$add_ledger_key", "$add_existing_receipt", "$add_receipt"),
                loom_ledger_append_named_sql!("$del_ledger", "$del_ledger_key", "$del_existing_receipt", "$del_receipt"),
                "IF $add_existing_receipt = NONE { ",
                "IF record::exists($add_edge) { THROW 'HSK-LOOM-EDGE-EXISTS'; }; ",
                "IF array::len((CREATE $add_edge SET edge_id = $add_content.edge_id, workspace_id = $add_content.workspace_id, source_block_id = $add_content.source_block_id, target_block_id = $add_content.target_block_id, edge_type = $add_content.edge_type, created_by = $add_content.created_by, last_job_id = $add_content.last_job_id, last_workflow_id = $add_content.last_workflow_id, last_actor_id = $add_content.last_actor_id, edit_event_id = $add_content.edit_event_id, last_actor_kind = $add_content.last_actor_kind, created_at = $add_content.created_at, crdt_site_id = $add_content.crdt_site_id, source_document_id = $add_content.source_document_id, source_text_block_id = $add_content.source_text_block_id, offset_start = $add_content.offset_start, offset_end = $add_content.offset_end, event_ledger_event_id = $add_receipt RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "}; ",
                "IF array::len((DELETE $del_record RETURN BEFORE)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "IF array::len((UPDATE $source SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $source AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $source AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $source AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "IF array::len((UPDATE $add_target SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $add_target AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $add_target AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $add_target AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "IF array::len((UPDATE $del_target SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $del_target AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $del_target AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $del_target AND edge_type IN ['mention', 'tag'])) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "SELECT * FROM $add_edge; ",
                "COMMIT TRANSACTION;"
            ),
            EdgeMoveBinding {
                workspace,
                source,
                add_edge: edge,
                add_content: content,
                add_target: target,
                add_ledger_key: ledger.idempotency_key.clone(),
                add_ledger: ledger,
                del_record: thing(EDGES_TABLE, remove.edge_id.clone()),
                del_target: thing(BLOCKS_TABLE, remove.target_block_id.clone()),
                del_ledger_key: del_ledger.idempotency_key.clone(),
                del_ledger,
            },
            14,
        )
        .await
        .map_err(guarded_err)?;
    edge_to_domain(
        rows.into_iter()
            .next()
            .ok_or_else(|| StorageError::Database("loom tag move returned no edge".to_owned()))?,
    )
}

#[derive(SurrealValue)]
struct EdgeMoveBinding {
    workspace: RecordId,
    /// The card: source of both the created and the removed tag edge.
    source: RecordId,
    add_edge: RecordId,
    add_content: EdgeContent,
    add_target: RecordId,
    add_ledger: event_ledger::LedgerWrite,
    /// Bare copy of `add_ledger.idempotency_key` for the index-backed receipt pre-read.
    add_ledger_key: String,
    del_record: RecordId,
    del_target: RecordId,
    del_ledger: event_ledger::LedgerWrite,
    /// Bare copy of `del_ledger.idempotency_key` for the index-backed receipt pre-read.
    del_ledger_key: String,
}

#[derive(SurrealValue)]
struct DeleteEdgeBinding {
    workspace: RecordId,
    record: RecordId,
    source: RecordId,
    target: RecordId,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
}

#[derive(SurrealValue)]
struct EdgeListBinding {
    workspace: RecordId,
    block: RecordId,
}

async fn edge_query(
    db: &SurrealDataContext<'_>,
    statement: &'static str,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<Vec<LoomEdge>> {
    db.query_values::<EdgeRow, _>(
        statement,
        EdgeListBinding {
            workspace: thing("workspaces", workspace_id),
            block: thing(BLOCKS_TABLE, block_id),
        },
    )
    .await
    .map_err(map_err)?
    .into_iter()
    .map(edge_to_domain)
    .collect()
}

pub(crate) async fn list_loom_edges_for_block(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<Vec<LoomEdge>> {
    edge_query(db, "SELECT * FROM loom_edges WHERE workspace_id = $workspace AND (source_block_id = $block OR target_block_id = $block) ORDER BY created_at ASC, edge_id ASC;", workspace_id, block_id).await
}

pub(crate) async fn get_backlinks(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<Vec<LoomEdge>> {
    edge_query(db, "SELECT * FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $block ORDER BY created_at ASC, edge_id ASC;", workspace_id, block_id).await
}

pub(crate) async fn get_outgoing_edges(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<Vec<LoomEdge>> {
    edge_query(db, "SELECT * FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $block ORDER BY created_at ASC, edge_id ASC;", workspace_id, block_id).await
}

async fn workspace_blocks(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
) -> StorageResult<Vec<LoomBlock>> {
    block_query(
        db,
        "SELECT * FROM loom_blocks WHERE workspace_id = $workspace;",
        workspace_id,
    )
    .await
}

async fn block_query(
    db: &SurrealDataContext<'_>,
    statement: &'static str,
    workspace_id: &str,
) -> StorageResult<Vec<LoomBlock>> {
    db.query_values::<BlockRow, _>(
        statement,
        WorkspaceBinding {
            workspace: thing("workspaces", workspace_id),
        },
    )
    .await
    .map_err(map_err)?
    .into_iter()
    .map(block_to_domain)
    .collect()
}

#[derive(SurrealValue)]
struct WorkspaceRecordsBinding {
    workspace: RecordId,
    records: Vec<RecordId>,
}

/// The blocks with these ids that the reader may read.
async fn read_blocks(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    ids: Vec<String>,
) -> StorageResult<Vec<LoomBlock>> {
    let mut blocks = Vec::with_capacity(ids.len());
    for ids in ids.chunks(500) {
        let rows = db
            .query_values::<BlockRow, _>(
                "SELECT * FROM $records WHERE workspace_id = $workspace;",
                WorkspaceRecordsBinding {
                    workspace: thing("workspaces", workspace_id),
                    records: ids
                        .iter()
                        .map(|id| thing(BLOCKS_TABLE, id.as_str()))
                        .collect(),
                },
            )
            .await
            .map_err(map_err)?;
        for row in rows {
            blocks.push(block_to_domain(row)?);
        }
    }
    Ok(blocks)
}

pub(crate) async fn traverse_graph(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    start_block_id: &str,
    max_depth: u32,
    edge_types: &[LoomEdgeType],
) -> StorageResult<Vec<(LoomBlock, u32)>> {
    if max_depth == 0 {
        return Ok(Vec::new());
    }
    let allowed: HashSet<_> = edge_types.iter().map(LoomEdgeType::as_str).collect();
    let mut queue = VecDeque::from([(start_block_id.to_owned(), 0_u32)]);
    let mut depths: HashMap<String, u32> = HashMap::new();
    let mut seen = HashSet::from([start_block_id.to_owned()]);
    while let Some((current, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        // Query the indexed frontier instead of loading the whole workspace.
        for edge in get_outgoing_edges(db, workspace_id, &current).await? {
            if !allowed.is_empty() && !allowed.contains(edge.edge_type.as_str()) {
                continue;
            }
            let target = edge.target_block_id;
            // BFS discovers the shortest depth first; the origin stays excluded.
            if seen.insert(target.clone()) {
                let next_depth = depth + 1;
                depths.insert(target.clone(), next_depth);
                queue.push_back((target, next_depth));
            }
        }
    }
    let mut result = Vec::with_capacity(depths.len());
    for (id, depth) in depths {
        match get_loom_block(db, workspace_id, &id).await {
            Ok(block) => result.push((block, depth)),
            Err(StorageError::NotFound("loom_block")) => {}
            Err(error) => return Err(error),
        }
    }
    result.sort_by(|(left_block, left_depth), (right_block, right_depth)| {
        left_depth
            .cmp(right_depth)
            .then_with(|| left_block.block_id.cmp(&right_block.block_id))
    });
    Ok(result)
}

pub(crate) async fn recompute_block_metrics(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<()> {
    let count = db
        .execute_returning(
            "UPDATE $record SET mention_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $record AND edge_type = 'mention')), tag_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND source_block_id = $record AND edge_type = 'tag')), backlink_count = array::len((SELECT VALUE id FROM loom_edges WHERE workspace_id = $workspace AND target_block_id = $record AND edge_type IN ['mention', 'tag'])) WHERE workspace_id = $workspace RETURN AFTER;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing(BLOCKS_TABLE, block_id),
            },
        )
        .await
        .map_err(map_err)?;
    if count == 0 {
        Err(denied_or_missing(
            db,
            thing(BLOCKS_TABLE, block_id),
            thing("workspaces", workspace_id),
            StorageError::NotFound("loom_block"),
        )
        .await)
    } else {
        Ok(())
    }
}

pub(crate) async fn recompute_all_metrics(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
) -> StorageResult<()> {
    let block_ids: Vec<_> = workspace_blocks(db, workspace_id)
        .await?
        .into_iter()
        .map(|block| block.block_id)
        .collect();
    for block_id in block_ids {
        recompute_block_metrics(db, workspace_id, &block_id).await?;
    }
    Ok(())
}

async fn asset_mimes(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
) -> StorageResult<HashMap<String, String>> {
    Ok(db
        .query_values::<AssetRow, _>(
            "SELECT * FROM assets WHERE workspace_id = $workspace;",
            WorkspaceBinding {
                workspace: thing("workspaces", workspace_id),
            },
        )
        .await
        .map_err(map_err)?
        .into_iter()
        .map(|row| (row.asset_id, row.mime))
        .collect())
}

fn block_matches_view(
    block: &LoomBlock,
    filters: &LoomViewFilters,
    mimes: &HashMap<String, String>,
) -> bool {
    if filters
        .content_type
        .as_ref()
        .is_some_and(|kind| kind != &block.content_type)
    {
        return false;
    }
    if filters.mime.as_ref().is_some_and(|mime| {
        block
            .asset_id
            .as_ref()
            .and_then(|id| mimes.get(id))
            .is_none_or(|actual| actual != mime)
    }) {
        return false;
    }
    let date = if block.content_type == LoomBlockContentType::Journal {
        block.journal_date.clone()
    } else {
        Some(block.updated_at.format("%Y-%m-%d").to_string())
    };
    !(filters.date_from.is_some_and(|from| {
        let boundary = from.format("%Y-%m-%d").to_string();
        date.as_deref().is_none_or(|d| d < boundary.as_str())
    }) || filters.date_to.is_some_and(|to| {
        let boundary = to.format("%Y-%m-%d").to_string();
        date.as_deref().is_none_or(|d| d > boundary.as_str())
    }))
}

/// The blocks with a connection of `kind` to one of `targets`; `None` when nothing is asked.
fn blocks_connected_to<'a>(
    edges: &'a [LoomEdge],
    kind: LoomEdgeType,
    targets: &[String],
) -> Option<HashSet<&'a str>> {
    (!targets.is_empty()).then(|| {
        edges
            .iter()
            .filter(|edge| edge.edge_type == kind && targets.contains(&edge.target_block_id))
            .map(|edge| edge.source_block_id.as_str())
            .collect()
    })
}

/// A view of blocks and edges visible to the current reader.
pub(crate) async fn query_loom_view(
    storage: &SurrealStorage,
    workspace_id: &str,
    view_type: LoomViewType,
    filters: LoomViewFilters,
    limit: u32,
    offset: u32,
) -> StorageResult<LoomViewResponse> {
    let edges = if matches!(view_type, LoomViewType::Unlinked | LoomViewType::Sorted)
        || !filters.tag_ids.is_empty()
        || !filters.mention_ids.is_empty()
    {
        graph_edges(storage, workspace_id).await?
    } else {
        Vec::new()
    };
    let mimes = if filters.mime.is_some() {
        let workspace_id = workspace_id.to_owned();
        storage
            .with_storage_operation(move |db| {
                Box::pin(async move { asset_mimes(&db, &workspace_id).await })
            })
            .await
            .map_err(StorageError::from)??
    } else {
        HashMap::new()
    };
    let tagged = blocks_connected_to(&edges, LoomEdgeType::Tag, &filters.tag_ids);
    let mentioning = blocks_connected_to(&edges, LoomEdgeType::Mention, &filters.mention_ids);
    let linked: HashSet<&str> = if view_type == LoomViewType::Unlinked {
        edges
            .iter()
            .filter(|edge| matches!(edge.edge_type, LoomEdgeType::Mention | LoomEdgeType::Tag))
            .flat_map(|edge| [edge.source_block_id.as_str(), edge.target_block_id.as_str()])
            .collect()
    } else {
        HashSet::new()
    };
    let mut blocks = graph_blocks(storage, workspace_id).await?;
    blocks.retain(|block| {
        let id = block.block_id.as_str();
        let in_view = match view_type {
            LoomViewType::Pins => block.pinned,
            LoomViewType::Favorites => block.favorite,
            LoomViewType::Unlinked => !linked.contains(id),
            LoomViewType::All | LoomViewType::Sorted => true,
        };
        in_view
            && tagged.as_ref().is_none_or(|ids| ids.contains(id))
            && mentioning.as_ref().is_none_or(|ids| ids.contains(id))
            && block_matches_view(block, &filters, &mimes)
    });
    let (offset, limit) = (offset as usize, limit as usize);
    if view_type == LoomViewType::Sorted {
        let by_id: HashMap<&str, &LoomBlock> = blocks
            .iter()
            .map(|block| (block.block_id.as_str(), block))
            .collect();
        let mut grouped: BTreeMap<(&str, &str), Vec<&LoomBlock>> = BTreeMap::new();
        for edge in &edges {
            if !matches!(edge.edge_type, LoomEdgeType::Mention | LoomEdgeType::Tag) {
                continue;
            }
            if let Some(block) = by_id.get(edge.source_block_id.as_str()) {
                grouped
                    .entry((edge.edge_type.as_str(), edge.target_block_id.as_str()))
                    .or_default()
                    .push(block);
            }
        }
        let page: Vec<_> = grouped
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(group, mut blocks)| {
                blocks.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
                blocks.truncate(100);
                (group, blocks)
            })
            .collect();
        let ids: BTreeSet<String> = page
            .iter()
            .flat_map(|(_, blocks)| blocks.iter().map(|block| block.block_id.clone()))
            .collect();
        let read: HashMap<String, LoomBlock> =
            blocks_as_reader(storage, workspace_id, ids.into_iter().collect())
                .await?
                .into_iter()
                .map(|block| (block.block_id.clone(), block))
                .collect();
        let mut groups = Vec::with_capacity(page.len());
        for ((edge_type, target_block_id), blocks) in page {
            let blocks: Vec<LoomBlock> = blocks
                .into_iter()
                .filter_map(|block| read.get(&block.block_id).cloned())
                .collect();
            if !blocks.is_empty() {
                groups.push(LoomViewGroup {
                    edge_type: LoomEdgeType::from_str(edge_type)?,
                    target_block_id: target_block_id.to_owned(),
                    blocks,
                });
            }
        }
        return Ok(LoomViewResponse::Sorted { groups });
    }
    blocks.sort_by(|left, right| {
        let newest = right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.block_id.cmp(&right.block_id));
        if view_type != LoomViewType::Pins {
            return newest;
        }
        left.pin_order
            .is_none()
            .cmp(&right.pin_order.is_none())
            .then_with(|| left.pin_order.cmp(&right.pin_order))
            .then(newest)
    });
    let page = blocks
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|block| block.block_id)
        .collect();
    let blocks = blocks_as_reader(storage, workspace_id, page).await?;
    Ok(match view_type {
        LoomViewType::Pins => LoomViewResponse::Pins { blocks },
        LoomViewType::Favorites => LoomViewResponse::Favorites { blocks },
        LoomViewType::Unlinked => LoomViewResponse::Unlinked { blocks },
        LoomViewType::All | LoomViewType::Sorted => LoomViewResponse::All { blocks },
    })
}

fn source_kind(block: &LoomBlock) -> LoomSearchSourceKind {
    match block.content_type {
        LoomBlockContentType::File | LoomBlockContentType::AnnotatedFile => {
            LoomSearchSourceKind::File
        }
        LoomBlockContentType::TagHub => LoomSearchSourceKind::TagHub,
        _ => LoomSearchSourceKind::LoomBlock,
    }
}

/// The blocks from which one of `targets` is reached in at most `max_depth` links, the last of them of `kind`.
/// Goes back from the targets, so only their links are read. `None` without targets.
async fn blocks_linking_to(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    targets: &[String],
    kind: LoomEdgeType,
    max_depth: u32,
) -> StorageResult<Option<HashSet<String>>> {
    if targets.is_empty() {
        return Ok(None);
    }
    let mut linking = HashSet::new();
    let mut frontier = Vec::new();
    for target in targets {
        for edge in get_backlinks(db, workspace_id, target).await? {
            if edge.edge_type == kind && linking.insert(edge.source_block_id.clone()) {
                frontier.push(edge.source_block_id);
            }
        }
    }
    for _ in 1..max_depth {
        for block_id in std::mem::take(&mut frontier) {
            for edge in get_backlinks(db, workspace_id, &block_id).await? {
                if linking.insert(edge.source_block_id.clone()) {
                    frontier.push(edge.source_block_id);
                }
            }
        }
    }
    Ok(Some(linking))
}

fn text_matcher(
    query: &str,
    filters: &LoomSearchFilters,
) -> StorageResult<Box<dyn Fn(&str) -> bool + Send + Sync>> {
    if filters.is_regex {
        let pattern = if filters.case_sensitive {
            query.to_owned()
        } else {
            format!("(?i:{query})")
        };
        let regex = Regex::new(&pattern)
            .map_err(|_| StorageError::Validation("invalid loom search regex"))?;
        let whole_word = filters.whole_word;
        return Ok(Box::new(move |haystack| {
            if whole_word {
                regex
                    .find_iter(haystack)
                    .any(|found| stands_alone(haystack, found.start(), found.end()))
            } else {
                regex.is_match(haystack)
            }
        }));
    }
    let case_sensitive = filters.case_sensitive;
    let needles: Vec<String> = query
        .split_whitespace()
        .filter(|token| !token.is_empty())
        .map(|token| {
            if case_sensitive {
                token.to_owned()
            } else {
                token.to_lowercase()
            }
        })
        .collect();
    let whole_word = filters.whole_word;
    Ok(Box::new(move |haystack| {
        let haystack = if case_sensitive {
            haystack.to_owned()
        } else {
            haystack.to_lowercase()
        };
        if whole_word {
            needles
                .iter()
                .all(|needle| contains_whole_word(&haystack, needle))
        } else {
            needles.iter().all(|needle| haystack.contains(needle))
        }
    }))
}

fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    haystack
        .match_indices(needle)
        .any(|(start, matched)| stands_alone(haystack, start, start + matched.len()))
}

/// No letter, digit or underscore directly before or after `haystack[start..end]`.
fn stands_alone(haystack: &str, start: usize, end: usize) -> bool {
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    !haystack[..start].chars().next_back().is_some_and(is_word)
        && !haystack[end..].chars().next().is_some_and(is_word)
}

fn loom_search_source_allowed(
    filters: &LoomSearchFilters,
    source_kind: LoomSearchSourceKind,
) -> bool {
    filters.source_kinds.is_empty() || filters.source_kinds.contains(&source_kind)
}

/// A tag as written (`#Rust`, `rust`) in the form that is compared.
fn tag_name(raw: &str) -> String {
    raw.trim().trim_start_matches('#').to_lowercase()
}

/// `tag` is `wanted` or one nested below it (`rust/async` below `rust`).
fn tag_covers(wanted: &str, tag: &str) -> bool {
    tag.strip_prefix(wanted)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The tag names asked for. A value may be a name or the block id of a tag.
fn tag_names(values: &[String], hubs: &[(String, String)]) -> Vec<String> {
    values
        .iter()
        .map(|value| match hubs.iter().find(|(id, _)| id == value) {
            Some((_, title)) => tag_name(title),
            None => tag_name(value),
        })
        .collect()
}

/// The tag blocks asked for by id or by name. A value that fits no tag stays, and matches nothing.
fn tag_hub_ids(values: &[String], hubs: &[(String, String)]) -> Vec<String> {
    let mut ids = Vec::new();
    for value in values {
        let wanted = tag_name(value);
        let before = ids.len();
        ids.extend(
            hubs.iter()
                .filter(|(id, title)| id == value || tag_covers(&wanted, &tag_name(title)))
                .map(|(id, _)| id.clone()),
        );
        if ids.len() == before {
            ids.push(value.clone());
        }
    }
    ids
}

/// The note has one of these tags written in it.
fn note_has_tag(content: &JsonValue, wanted: &[String]) -> bool {
    match content {
        JsonValue::Object(node) => {
            let attrs = node.get("attrs");
            let attr = |key| attrs.and_then(|attrs| attrs.get(key)).and_then(JsonValue::as_str);
            let here = attr("refKind") == Some("tag")
                && attr("refValue").is_some_and(|value| {
                    let tag = tag_name(value);
                    wanted.iter().any(|wanted| tag_covers(wanted, &tag))
                });
            here || node.get("content").is_some_and(|content| note_has_tag(content, wanted))
        }
        JsonValue::Array(nodes) => nodes.iter().any(|node| note_has_tag(node, wanted)),
        _ => false,
    }
}

/// The tags asked for, by name and as the blocks that stand for them. Nothing is read when no tag is asked for.
async fn asked_tags(
    storage: &SurrealStorage,
    workspace_id: &str,
    values: &[String],
) -> StorageResult<(Vec<String>, Vec<String>)> {
    if values.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let hubs: Vec<(String, String)> = tag_hubs_named(storage, workspace_id, |_| true)
        .await?
        .into_iter()
        .map(|hub| (hub.block_id, hub.title.unwrap_or_default()))
        .collect();
    Ok((tag_names(values, &hubs), tag_hub_ids(values, &hubs)))
}

fn loom_search_has_block_scoped_filters(filters: &LoomSearchFilters) -> bool {
    filters.content_type.is_some()
        || filters.mime.is_some()
        || !filters.tag_ids.is_empty()
        || !filters.mention_ids.is_empty()
        || filters.backlink_depth.is_some()
}

fn loom_search_excerpt(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}

fn loom_search_path_matches(filters: &LoomSearchFilters, values: &[&str]) -> bool {
    let Some(path) = filters
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return true;
    };
    if filters.case_sensitive {
        values.iter().any(|value| value.contains(path))
    } else {
        let path = path.to_lowercase();
        values
            .iter()
            .any(|value| value.to_lowercase().contains(&path))
    }
}

fn loom_fuzzy_query(query: &str, filters: &LoomSearchFilters) -> Option<String> {
    if filters.case_sensitive || filters.whole_word || filters.is_regex {
        return None;
    }
    let mut tokens = query.split_whitespace();
    let token = tokens.next()?;
    if tokens.next().is_some() {
        return None;
    }
    let compact: String = token
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    (2..=12).contains(&compact.len()).then_some(compact)
}

fn is_ascii_subsequence(needle: &str, haystack: &str) -> bool {
    let mut haystack_chars = haystack.chars();
    needle.chars().all(|needle_ch| {
        haystack_chars
            .by_ref()
            .any(|haystack_ch| haystack_ch == needle_ch)
    })
}

fn loom_fuzzy_forms(value: &str) -> (String, String) {
    let mut compact = String::new();
    let mut initials = String::new();
    let mut at_word_start = true;
    let mut previous: Option<char> = None;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            let lower = ch.to_ascii_lowercase();
            compact.push(lower);
            let camel_boundary = ch.is_ascii_uppercase()
                && previous.is_some_and(|previous| {
                    previous.is_ascii_lowercase() || previous.is_ascii_digit()
                });
            if at_word_start || camel_boundary {
                initials.push(lower);
            }
            at_word_start = false;
        } else {
            at_word_start = true;
        }
        previous = Some(ch);
    }
    (compact, initials)
}

fn loom_typo_max_distance(query_len: usize) -> usize {
    match query_len {
        0..=3 => 0,
        4..=8 => 1,
        9..=16 => 2,
        _ => 3,
    }
}

fn loom_bounded_edit_distance(left: &str, right: &str, max_distance: usize) -> Option<usize> {
    if left.len().abs_diff(right.len()) > max_distance {
        return None;
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (left_index, left_byte) in left.bytes().enumerate() {
        current[0] = left_index + 1;
        let mut row_min = current[0];
        for (right_index, right_byte) in right.bytes().enumerate() {
            let substitution = usize::from(left_byte != right_byte);
            let value = (previous[right_index + 1] + 1)
                .min(current[right_index] + 1)
                .min(previous[right_index] + substitution);
            current[right_index + 1] = value;
            row_min = row_min.min(value);
        }
        if row_min > max_distance {
            return None;
        }
        std::mem::swap(&mut previous, &mut current);
    }
    let distance = previous[right.len()];
    (distance <= max_distance).then_some(distance)
}

fn loom_typo_field_score(query: &str, compact: &str) -> Option<f64> {
    let max_distance = loom_typo_max_distance(query.len());
    if max_distance == 0 || compact.len() < 4 {
        return None;
    }
    let min_window = query.len().saturating_sub(max_distance).max(1);
    let max_window = (query.len() + max_distance).min(compact.len());
    let mut best: Option<(usize, usize)> = None;
    for window_len in min_window..=max_window {
        for start in 0..=compact.len().saturating_sub(window_len) {
            if let Some(distance) =
                loom_bounded_edit_distance(query, &compact[start..start + window_len], max_distance)
            {
                let current = (distance, start.min(8));
                if best.is_none_or(|best| current < best) {
                    best = Some(current);
                }
            }
        }
    }
    best.map(|(distance, start_penalty)| {
        14.0 - (distance as f64 * 2.0) - (start_penalty as f64 * 0.25)
    })
    .filter(|score| *score > 0.0)
}

fn loom_fuzzy_field_score(query: &str, value: &str) -> Option<f64> {
    if value.trim().is_empty() {
        return None;
    }
    let (compact, initials) = loom_fuzzy_forms(value);
    if initials.starts_with(query) {
        return Some(24.0);
    }
    if is_ascii_subsequence(query, &initials) {
        return Some(20.0);
    }
    if compact.starts_with(query) {
        return Some(12.0);
    }
    if compact.contains(query) {
        return Some(10.0);
    }
    if query.len() >= 4 && is_ascii_subsequence(query, &compact) {
        return Some(6.0);
    }
    loom_typo_field_score(query, &compact)
}

fn loom_fuzzy_score<'a>(query: &str, fields: impl IntoIterator<Item = &'a str>) -> Option<f64> {
    fields
        .into_iter()
        .filter_map(|field| loom_fuzzy_field_score(query, field))
        .max_by(|left, right| left.total_cmp(right))
}

/// Added to the fuzzy score of a text that holds the searched word itself. More than any fuzzy score with every
/// retrieval bias on it, so a text that only has the letters in order never stands before it.
const LOOM_WORD_MATCH_SCORE: f64 = 100.0;

/// `names` are short (a title, a file name, a key) and also match by initials, letters in order or a typing error.
/// `texts` (ids and contents) match by the searched word only: nearly every long text has the letters of a short
/// word in order.
fn loom_graph_match_score(
    matcher: &(dyn Fn(&str) -> bool + Send + Sync),
    fuzzy_query: Option<&str>,
    names: &[&str],
    texts: &[&str],
) -> Option<f64> {
    let has_word = matcher(&[names, texts].concat().join("\n"));
    let Some(query) = fuzzy_query else {
        return has_word.then_some(0.0);
    };
    let name_score = loom_fuzzy_score(query, names.iter().copied());
    if has_word {
        Some(name_score.unwrap_or_default() + LOOM_WORD_MATCH_SCORE)
    } else {
        name_score
    }
}

const LOOM_GRAPH_SOURCE_ORDER: [LoomSearchSourceKind; 9] = [
    LoomSearchSourceKind::LoomBlock,
    LoomSearchSourceKind::File,
    LoomSearchSourceKind::TagHub,
    LoomSearchSourceKind::Document,
    LoomSearchSourceKind::Symbol,
    LoomSearchSourceKind::WorkPacket,
    LoomSearchSourceKind::MicroTask,
    LoomSearchSourceKind::UserManualPage,
    LoomSearchSourceKind::WikiPage,
];

/// A ranked match. Only block hits still need their page of records loaded.
struct GraphHit {
    source_kind: LoomSearchSourceKind,
    score: f64,
    ref_id: String,
    result: Option<Box<LoomGraphSearchResult>>,
}

impl From<LoomGraphSearchResult> for GraphHit {
    fn from(result: LoomGraphSearchResult) -> Self {
        Self {
            source_kind: result.source_kind,
            score: result.score,
            ref_id: result.ref_id.clone(),
            result: Some(Box::new(result)),
        }
    }
}

/// Texts with the searched word first, then the others; one result of every kind in turn within both.
fn order_loom_graph_results(results: Vec<GraphHit>) -> Vec<GraphHit> {
    let (word, letters): (Vec<_>, Vec<_>) = results
        .into_iter()
        .partition(|result| result.score >= LOOM_WORD_MATCH_SCORE);
    let mut ordered = order_loom_graph_results_for_breadth(word);
    ordered.extend(order_loom_graph_results_for_breadth(letters));
    ordered
}

fn order_loom_graph_results_for_breadth(results: Vec<GraphHit>) -> Vec<GraphHit> {
    let mut buckets: Vec<VecDeque<GraphHit>> = LOOM_GRAPH_SOURCE_ORDER
        .iter()
        .map(|_| VecDeque::new())
        .collect();
    for result in results {
        let index = LOOM_GRAPH_SOURCE_ORDER
            .iter()
            .position(|candidate| *candidate == result.source_kind)
            .unwrap_or(0);
        buckets[index].push_back(result);
    }
    for bucket in &mut buckets {
        bucket.make_contiguous().sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.ref_id.cmp(&right.ref_id))
        });
    }
    let mut ordered = Vec::new();
    loop {
        let mut added = false;
        for bucket in &mut buckets {
            if let Some(result) = bucket.pop_front() {
                ordered.push(result);
                added = true;
            }
        }
        if !added {
            return ordered;
        }
    }
}

#[derive(SurrealValue)]
struct KnowledgeEntitySearchRow {
    entity_id: String,
    entity_key: String,
    display_name: String,
    detection_provenance: JsonValue,
}

#[derive(SurrealValue)]
struct RichDocumentSearchRow {
    rich_document_id: String,
    document_id: Option<RecordId>,
    title: String,
    schema_version: String,
    doc_version: i64,
    authority_label: String,
    content_json: JsonValue,
}

#[derive(SurrealValue)]
struct UserManualPageSearchRow {
    page_id: String,
    slug: String,
    title: String,
    body: JsonValue,
}

#[derive(SurrealValue)]
struct EmptySearchBinding {}

#[derive(SurrealValue)]
struct UserManualSectionSearchRow {
    page_id: RecordId,
    title: String,
    body_md: String,
}

#[derive(SurrealValue)]
struct WikiPageSearchRow {
    projection_id: String,
    title: String,
    rendered_content: String,
    page_type: Option<String>,
    rebuild_status: String,
}

/// What a search or a list gives back.
pub(crate) struct SearchAnswer<T> {
    pub(crate) results: Vec<T>,
    /// How many entries that the reader may read were left out because their stored form is damaged.
    pub(crate) unreadable: usize,
}

impl<T> SearchAnswer<T> {
    fn nothing() -> Self {
        Self {
            results: Vec::new(),
            unreadable: 0,
        }
    }
}

/// The rows that can be read. The ids of the others go into `unreadable`; a note counts once, although the search looks
/// at its block and at its document, because both have the same id.
fn undamaged<R: SurrealValue, T>(
    rows: Vec<StoredValue>,
    id_field: &str,
    unreadable: &mut HashSet<String>,
    read: impl Fn(R) -> StorageResult<T>,
) -> Vec<T> {
    rows.into_iter()
        .filter_map(|row| {
            let id = stored_text(&row, id_field).to_owned();
            let entry = R::from_value(row).ok().and_then(|row| read(row).ok());
            if entry.is_none() {
                tracing::warn!(target: "handshake_core", entry = %id, "loom_search_entry_not_readable");
                unreadable.insert(id);
            }
            entry
        })
        .collect()
}

fn stored_text<'a>(row: &'a StoredValue, field: &str) -> &'a str {
    match row {
        StoredValue::Object(fields) => match fields.get(field) {
            Some(StoredValue::String(text)) => text,
            _ => "",
        },
        _ => "",
    }
}

/// A block that a search finds by its text.
struct BlockHit {
    score: f64,
    updated_at: DateTime<Utc>,
    source_kind: LoomSearchSourceKind,
    asset_id: Option<String>,
    block_id: String,
}

fn loom_block_score(
    matcher: &(dyn Fn(&str) -> bool + Send + Sync),
    fuzzy_query: Option<&str>,
    filters: &LoomSearchFilters,
    block: &LoomBlock,
) -> Option<f64> {
    if filters
        .content_type
        .as_ref()
        .is_some_and(|kind| kind != &block.content_type)
        || !loom_search_source_allowed(filters, source_kind(block))
        || !loom_search_path_matches(
            filters,
            &[
                block.block_id.as_str(),
                block.document_id.as_deref().unwrap_or_default(),
                block.original_filename.as_deref().unwrap_or_default(),
                block.title.as_deref().unwrap_or_default(),
            ],
        )
    {
        return None;
    }
    let searchable = loom_search_text(block);
    let score = if fuzzy_query.is_some() {
        loom_graph_match_score(
            matcher,
            fuzzy_query,
            &[
                block.title.as_deref().unwrap_or_default(),
                block.original_filename.as_deref().unwrap_or_default(),
            ],
            &[block.block_id.as_str(), searchable.as_str()],
        )?
    } else if matcher(&searchable) || matcher(&block.block_id) {
        1.0
    } else {
        return None;
    };
    Some(loom_retrieval_bias_score(block) + score)
}

/// Read protected rows through the current record-user session, including inside a transaction.
async fn scoped_rows<R, B>(
    storage: &SurrealStorage,
    statement: &'static str,
    bindings: B,
) -> StorageResult<Vec<R>>
where
    R: SurrealValue + Send + 'static,
    B: SurrealValue + Send + 'static,
{
    storage
        .with_data_operation(move |db| {
            Box::pin(async move { db.query_values(statement, bindings).await })
        })
        .await
        .map_err(map_err)
}

async fn block_hits(
    storage: &SurrealStorage,
    workspace_id: &str,
    query: &str,
    filters: &LoomSearchFilters,
    unreadable: &mut HashSet<String>,
) -> StorageResult<Vec<BlockHit>> {
    if ![
        LoomSearchSourceKind::LoomBlock,
        LoomSearchSourceKind::File,
        LoomSearchSourceKind::TagHub,
    ]
    .into_iter()
    .any(|kind| loom_search_source_allowed(filters, kind))
    {
        return Ok(Vec::new());
    }
    let matcher = text_matcher(query, filters)?;
    let fuzzy_query = loom_fuzzy_query(query, filters);
    let rows = scoped_rows(
        storage,
        "SELECT * FROM loom_blocks WHERE workspace_id = $workspace;",
        WorkspaceBinding {
            workspace: thing("workspaces", workspace_id),
        },
    )
    .await?;
    let mut hits = Vec::new();
    for block in undamaged(rows, "block_id", unreadable, block_to_domain) {
        if let Some(score) =
            loom_block_score(matcher.as_ref(), fuzzy_query.as_deref(), filters, &block)
        {
            hits.push(BlockHit {
                score,
                updated_at: block.updated_at,
                source_kind: source_kind(&block),
                asset_id: block.asset_id,
                block_id: block.block_id,
            });
        }
    }
    Ok(hits)
}

/// Keeps the hits that the filters for tags, mentions and file types allow. Links and assets are read as the reader.
async fn retain_filtered_hits(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    filters: &LoomSearchFilters,
    hits: &mut Vec<BlockHit>,
) -> StorageResult<()> {
    if hits.is_empty() {
        return Ok(());
    }
    let depth = filters.backlink_depth.unwrap_or(1);
    for (targets, kind) in [
        (&filters.tag_ids, LoomEdgeType::Tag),
        (&filters.mention_ids, LoomEdgeType::Mention),
    ] {
        if let Some(linking) = blocks_linking_to(db, workspace_id, targets, kind, depth).await? {
            hits.retain(|hit| linking.contains(&hit.block_id));
        }
    }
    if let Some(mime) = &filters.mime {
        let mimes = asset_mimes(db, workspace_id).await?;
        hits.retain(|hit| hit.asset_id.as_ref().and_then(|id| mimes.get(id)) == Some(mime));
    }
    Ok(())
}

/// Match visible blocks by text and load the requested page in rank order.
pub(crate) async fn search_loom_blocks(
    storage: &SurrealStorage,
    workspace_id: &str,
    query: &str,
    filters: LoomSearchFilters,
    limit: u32,
    offset: u32,
) -> StorageResult<SearchAnswer<LoomBlockSearchResult>> {
    let query = query.trim().to_owned();
    if (query.is_empty() && filters.tag_ids.is_empty()) || limit == 0 {
        return Ok(SearchAnswer::nothing());
    }
    let mut filters = filters;
    filters.tag_ids = asked_tags(storage, workspace_id, &filters.tag_ids).await?.1;
    let mut unreadable = HashSet::new();
    let mut hits = block_hits(storage, workspace_id, &query, &filters, &mut unreadable).await?;
    hits.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.block_id.cmp(&right.block_id))
    });
    let workspace_id = workspace_id.to_owned();
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move {
                retain_filtered_hits(&db, &workspace_id, &filters, &mut hits).await?;
                let matcher = text_matcher(&query, &filters)?;
                let fuzzy_query = loom_fuzzy_query(&query, &filters);
                let wanted = limit as usize;
                let mut places = hits
                    .into_iter()
                    .skip(offset as usize)
                    .map(|hit| hit.block_id);
                let mut results = Vec::new();
                while results.len() < wanted {
                    let ids: Vec<String> = places.by_ref().take(wanted - results.len()).collect();
                    if ids.is_empty() {
                        break;
                    }
                    let mut blocks = blocks_by_id(&db, &workspace_id, &ids).await?;
                    results.extend(ids.iter().filter_map(|id| {
                        let block = blocks.remove(id)?;
                        let score = loom_block_score(
                            matcher.as_ref(),
                            fuzzy_query.as_deref(),
                            &filters,
                            &block,
                        )?;
                        Some(LoomBlockSearchResult { block, score })
                    }));
                }
                Ok(SearchAnswer {
                    results,
                    unreadable: unreadable.len(),
                })
            })
        })
        .await
        .map_err(StorageError::from)?
}

async fn blocks_by_id(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    ids: &[String],
) -> StorageResult<HashMap<String, LoomBlock>> {
    Ok(read_blocks(db, workspace_id, ids.to_vec())
        .await?
        .into_iter()
        .map(|block| (block.block_id.clone(), block))
        .collect())
}

/// MT-189 Loom retrieval-bias visibility: every LoomBlock graph-search hit
/// carries the typed `hsk.loom_retrieval_bias@1` metadata (schema id, the
/// bias-inclusive score and the per-signal reasons) so the frontend and the
/// visual-debug snapshot (`visual_debug_store::search_summary`) can explain why
/// a hit outranks a newer plain block. The PostgreSQL-era writer emitted this
/// block; the SurrealDB port dropped it (MT-141 V2 red 422, restored here with
/// the same weights `search_loom_blocks` ranks by).
const LOOM_RETRIEVAL_BIAS_SCHEMA_ID: &str = "hsk.loom_retrieval_bias@1";
const LOOM_RETRIEVAL_BIAS_PINNED_WEIGHT: f64 = 5.0;
const LOOM_RETRIEVAL_BIAS_FAVORITE_WEIGHT: f64 = 3.0;
const LOOM_RETRIEVAL_BIAS_TAG_WEIGHT: f64 = 1.5;
const LOOM_RETRIEVAL_BIAS_BACKLINK_WEIGHT: f64 = 1.0;
const LOOM_RETRIEVAL_BIAS_COUNT_CAP: i64 = 10;

fn loom_retrieval_bias_count(value: i64) -> i64 {
    value.clamp(0, LOOM_RETRIEVAL_BIAS_COUNT_CAP)
}

fn loom_retrieval_bias_score(block: &LoomBlock) -> f64 {
    let mut score = 0.0;
    if block.pinned {
        score += LOOM_RETRIEVAL_BIAS_PINNED_WEIGHT;
    }
    if block.favorite {
        score += LOOM_RETRIEVAL_BIAS_FAVORITE_WEIGHT;
    }
    score +=
        loom_retrieval_bias_count(block.derived.tag_count) as f64 * LOOM_RETRIEVAL_BIAS_TAG_WEIGHT;
    score += loom_retrieval_bias_count(block.derived.backlink_count) as f64
        * LOOM_RETRIEVAL_BIAS_BACKLINK_WEIGHT;
    score
}

fn loom_retrieval_bias_reasons(block: &LoomBlock) -> Vec<JsonValue> {
    let mut reasons = Vec::new();
    if block.pinned {
        reasons.push(json!({
            "code": "pinned",
            "label": "Pinned Loom block",
            "weight": LOOM_RETRIEVAL_BIAS_PINNED_WEIGHT,
            "evidence_ref": "loom_blocks.pinned",
        }));
    }
    if block.favorite {
        reasons.push(json!({
            "code": "favorite",
            "label": "Favorite Loom block",
            "weight": LOOM_RETRIEVAL_BIAS_FAVORITE_WEIGHT,
            "evidence_ref": "loom_blocks.favorite",
        }));
    }
    let raw_tag_count = block.derived.tag_count.max(0);
    let score_tag_count = loom_retrieval_bias_count(raw_tag_count);
    if raw_tag_count > 0 {
        reasons.push(json!({
            "code": "tagged",
            "label": "Tagged Loom block",
            "weight": score_tag_count as f64 * LOOM_RETRIEVAL_BIAS_TAG_WEIGHT,
            "evidence_ref": "loom_blocks.tag_count",
            "count": raw_tag_count,
            "score_count": score_tag_count,
            "score_count_cap": LOOM_RETRIEVAL_BIAS_COUNT_CAP,
        }));
    }
    let raw_backlink_count = block.derived.backlink_count.max(0);
    let score_backlink_count = loom_retrieval_bias_count(raw_backlink_count);
    if raw_backlink_count > 0 {
        reasons.push(json!({
            "code": "backlinked",
            "label": "Backlinked Loom block",
            "weight": score_backlink_count as f64 * LOOM_RETRIEVAL_BIAS_BACKLINK_WEIGHT,
            "evidence_ref": "loom_blocks.backlink_count",
            "count": raw_backlink_count,
            "score_count": score_backlink_count,
            "score_count_cap": LOOM_RETRIEVAL_BIAS_COUNT_CAP,
        }));
    }
    reasons
}

fn loom_retrieval_bias_metadata(block: &LoomBlock, score: f64) -> JsonValue {
    json!({
        "authority_table": "loom_blocks",
        "content_type": block.content_type.as_str(),
        "backlink_count": block.derived.backlink_count,
        "tag_count": block.derived.tag_count,
        "retrieval_bias_schema_id": LOOM_RETRIEVAL_BIAS_SCHEMA_ID,
        "retrieval_bias_score": score,
        "retrieval_bias_reasons": loom_retrieval_bias_reasons(block),
    })
}

/// The rows of the product manual that a graph search looks through.
#[derive(Default)]
struct ManualSearchRows {
    pages: Vec<StoredValue>,
    sections: Vec<StoredValue>,
}

/// Reads the manual for [`search_loom_graph`] as the store owner, also inside the operation of a signed-in user.
/// Both tables are closed to every login, but the `/usermanual` routes show the same rows to everybody. Nothing is
/// read for a search that cannot return a manual page.
async fn manual_search_rows(
    storage: &SurrealStorage,
    query: &str,
    filters: &LoomSearchFilters,
    limit: u32,
) -> StorageResult<ManualSearchRows> {
    if query.trim().is_empty()
        || limit == 0
        || loom_search_has_block_scoped_filters(filters)
        || !loom_search_source_allowed(filters, LoomSearchSourceKind::UserManualPage)
    {
        return Ok(ManualSearchRows::default());
    }
    let pages = readable_rows::owner_rows::<StoredValue, _>(
        storage,
        "SELECT page_id, slug, title, body FROM user_manual_pages WHERE status = 'current';",
        EmptySearchBinding {},
    );
    let sections = readable_rows::owner_rows::<StoredValue, _>(
        storage,
        "SELECT section_id, page_id, title, body_md FROM user_manual_sections;",
        EmptySearchBinding {},
    );
    let (pages, sections) = tokio::try_join!(pages, sections).map_err(map_err)?;
    Ok(ManualSearchRows { pages, sections })
}

const ENTITY_SOURCE_KINDS: [LoomSearchSourceKind; 3] = [
    LoomSearchSourceKind::Symbol,
    LoomSearchSourceKind::WorkPacket,
    LoomSearchSourceKind::MicroTask,
];

#[derive(SurrealValue)]
struct EntityKindBinding {
    workspace: RecordId,
    kind: String,
}

fn loom_entity_score(
    matcher: &(dyn Fn(&str) -> bool + Send + Sync),
    fuzzy_query: Option<&str>,
    filters: &LoomSearchFilters,
    row: &KnowledgeEntitySearchRow,
) -> Option<f64> {
    if !loom_search_path_matches(
        filters,
        &[&row.entity_id, &row.entity_key, &row.display_name],
    ) {
        return None;
    }
    let provenance = row.detection_provenance.to_string();
    loom_graph_match_score(
        matcher,
        fuzzy_query,
        &[row.entity_key.as_str(), row.display_name.as_str()],
        &[row.entity_id.as_str(), provenance.as_str()],
    )
}

fn loom_document_score(
    matcher: &(dyn Fn(&str) -> bool + Send + Sync),
    fuzzy_query: Option<&str>,
    filters: &LoomSearchFilters,
    row: &RichDocumentSearchRow,
) -> StorageResult<Option<f64>> {
    let document_id = opt_record_key(row.document_id.clone(), "documents")?.unwrap_or_default();
    if !loom_search_path_matches(filters, &[&row.rich_document_id, &document_id, &row.title]) {
        return Ok(None);
    }
    let content = note_plain_text(&row.content_json);
    Ok(loom_graph_match_score(
        matcher,
        fuzzy_query,
        &[row.title.as_str()],
        &[
            row.rich_document_id.as_str(),
            document_id.as_str(),
            content.as_str(),
        ],
    ))
}

/// The entities that the reader may read and whose text matches, see [`block_hits`].
async fn entity_hits(
    storage: &SurrealStorage,
    workspace_id: &str,
    query: &str,
    filters: &LoomSearchFilters,
    unreadable: &mut HashSet<String>,
) -> StorageResult<Vec<GraphHit>> {
    let matcher = text_matcher(query, filters)?;
    let fuzzy_query = loom_fuzzy_query(query, filters);
    let mut hits = Vec::new();
    // Every note has an entity of another kind, so each asked kind is read on its own over the index.
    for kind in ENTITY_SOURCE_KINDS {
        if !loom_search_source_allowed(filters, kind) {
            continue;
        }
        let rows = scoped_rows(
            storage,
            "SELECT entity_id, entity_key, display_name, detection_provenance FROM knowledge_entities WHERE workspace_id = $workspace AND entity_kind = $kind AND lifecycle_state = 'active';",
            EntityKindBinding {
                workspace: thing("workspaces", workspace_id),
                kind: kind.as_str().to_owned(),
            },
        )
        .await?;
        let rows: Vec<KnowledgeEntitySearchRow> = undamaged(rows, "entity_id", unreadable, Ok);
        for row in rows {
            if let Some(score) =
                loom_entity_score(matcher.as_ref(), fuzzy_query.as_deref(), filters, &row)
            {
                hits.push(GraphHit::from(entity_result(row, kind, score)));
            }
        }
    }
    Ok(hits)
}

async fn document_rows(
    storage: &SurrealStorage,
    workspace_id: &str,
) -> StorageResult<Vec<StoredValue>> {
    scoped_rows(
        storage,
        "SELECT rich_document_id, document_id, title, schema_version, doc_version, authority_label, content_json FROM knowledge_rich_documents WHERE workspace_id = $workspace AND deleted_at = NONE;",
        WorkspaceBinding {
            workspace: thing("workspaces", workspace_id),
        },
    )
    .await
}

/// The documents that the reader may read and whose text matches, see [`block_hits`].
async fn document_hits(
    storage: &SurrealStorage,
    workspace_id: &str,
    query: &str,
    filters: &LoomSearchFilters,
    note_tags: &[String],
    unreadable: &mut HashSet<String>,
    early_rows: Option<StorageResult<Vec<StoredValue>>>,
) -> StorageResult<Vec<GraphHit>> {
    if !loom_search_source_allowed(filters, LoomSearchSourceKind::Document) {
        return Ok(Vec::new());
    }
    let matcher = text_matcher(query, filters)?;
    let fuzzy_query = loom_fuzzy_query(query, filters);
    let rows = match early_rows {
        Some(rows) => rows?,
        None => document_rows(storage, workspace_id).await?,
    };
    // Use this scoped read for both ranking and excerpts, avoiding a second permission scan.
    let hits = undamaged(
        rows,
        "rich_document_id",
        unreadable,
        |row: RichDocumentSearchRow| {
            let score = if !note_tags.is_empty() && !note_has_tag(&row.content_json, note_tags) {
                None
            } else {
                loom_document_score(matcher.as_ref(), fuzzy_query.as_deref(), filters, &row)?
            };
            let Some(score) = score else {
                return Ok(None);
            };
            let result = match note_tags.first() {
                Some(tag) if query.is_empty() => document_result(
                    row,
                    score,
                    &format!("#{tag}"),
                    &LoomSearchFilters::default(),
                )?,
                _ => document_result(row, score, query, filters)?,
            };
            Ok(Some(GraphHit::from(result)))
        },
    );
    Ok(hits.into_iter().flatten().collect())
}

fn manual_hits(
    manual: ManualSearchRows,
    query: &str,
    filters: &LoomSearchFilters,
    unreadable: &mut HashSet<String>,
) -> StorageResult<Vec<GraphHit>> {
    let matcher = text_matcher(query, filters)?;
    let fuzzy_query = loom_fuzzy_query(query, filters);
    let mut results = Vec::new();
    let mut sections_by_page: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let sections = undamaged(
        manual.sections,
        "section_id",
        unreadable,
        |section: UserManualSectionSearchRow| {
            let page = record_key(section.page_id, "user_manual_pages")?;
            Ok((page, section.title, section.body_md))
        },
    );
    for (page, title, body) in sections {
        sections_by_page.entry(page).or_default().push((title, body));
    }
    let pages: Vec<UserManualPageSearchRow> =
        undamaged(manual.pages, "page_id", unreadable, Ok);
    for row in pages {
        let sections = sections_by_page.remove(&row.page_id).unwrap_or_default();
        let body = row.body.to_string();
        let page_score = loom_search_path_matches(filters, &[&row.slug, &row.title])
            .then(|| {
                loom_graph_match_score(
                    matcher.as_ref(),
                    fuzzy_query.as_deref(),
                    &[row.slug.as_str(), row.title.as_str()],
                    &[body.as_str()],
                )
            })
            .flatten();
        let mut best_section: Option<(f64, String)> = None;
        for (section_title, section_body) in sections {
            if !loom_search_path_matches(filters, &[&row.slug, &row.title, &section_title]) {
                continue;
            }
            let Some(score) = loom_graph_match_score(
                matcher.as_ref(),
                fuzzy_query.as_deref(),
                &[row.slug.as_str(), row.title.as_str(), section_title.as_str()],
                &[section_body.as_str()],
            ) else {
                continue;
            };
            if best_section.as_ref().is_none_or(|(best, _)| score > *best) {
                best_section = Some((score, format!("{section_title}: {section_body}")));
            }
        }
        // One result for a page, with the text of its best section.
        let (score, text, authority_table) = match (page_score, best_section) {
            (page, Some((section, text))) => (
                page.map_or(section, |page| page.max(section)),
                text,
                "user_manual_sections",
            ),
            (Some(page), None) => (page, body, "user_manual_pages"),
            (None, None) => continue,
        };
        results.push(GraphHit::from(LoomGraphSearchResult {
            result_kind: LoomSearchResultKind::UserManualPage,
            source_kind: LoomSearchSourceKind::UserManualPage,
            ref_id: row.slug.clone(),
            title: row.title,
            excerpt: loom_search_excerpt(&text),
            block: None,
            score,
            metadata: json!({
                "authority_table": authority_table,
                "page_slug": row.slug,
            }),
        }));
    }
    Ok(results)
}

/// Wiki pages have one condition for the whole workspace, so they are read as the reader at once.
async fn wiki_hits(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    query: &str,
    filters: &LoomSearchFilters,
    unreadable: &mut HashSet<String>,
) -> StorageResult<Vec<GraphHit>> {
    let matcher = text_matcher(query, filters)?;
    let fuzzy_query = loom_fuzzy_query(query, filters);
    let mut results = Vec::new();
    let pages = db
        .query_values::<StoredValue, _>(
            "SELECT projection_id, title, rendered_content, page_type, rebuild_status FROM knowledge_wiki_projections WHERE workspace_id = $workspace AND projection_kind = 'wiki_page';",
            WorkspaceBinding {
                workspace: thing("workspaces", workspace_id),
            },
        )
        .await
        .map_err(map_err)?;
    let pages: Vec<WikiPageSearchRow> = undamaged(pages, "projection_id", unreadable, Ok);
    for row in pages {
        if !loom_search_path_matches(filters, &[&row.projection_id, &row.title]) {
            continue;
        }
        let Some(score) = loom_graph_match_score(
            matcher.as_ref(),
            fuzzy_query.as_deref(),
            &[row.title.as_str()],
            &[row.projection_id.as_str(), row.rendered_content.as_str()],
        ) else {
            continue;
        };
        results.push(GraphHit::from(LoomGraphSearchResult {
            result_kind: LoomSearchResultKind::WikiPage,
            source_kind: LoomSearchSourceKind::WikiPage,
            ref_id: row.projection_id.clone(),
            title: row.title,
            excerpt: loom_search_excerpt(&row.rendered_content),
            block: None,
            score,
            metadata: json!({
                "authority_table": "knowledge_wiki_projections",
                "projection_id": row.projection_id,
                "page_type": row.page_type,
                "rebuild_status": row.rebuild_status,
            }),
        }));
    }
    Ok(results)
}

#[derive(Clone, Copy)]
pub(super) struct WorkspaceTiming(Option<u64>);

impl WorkspaceTiming {
    pub(super) fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let enabled =
            tracing::enabled!(target: "handshake_core::workspace_timing", tracing::Level::DEBUG);
        Self(enabled.then(|| NEXT.fetch_add(1, Ordering::Relaxed)))
    }

    pub(super) fn start(self, stage: &'static str) -> WorkspaceStage {
        let started = self.0.map(|sequence| {
            tracing::debug!(
                target: "handshake_core::workspace_timing",
                sequence,
                stage,
                outcome = "started",
            );
            (sequence, Instant::now())
        });
        WorkspaceStage {
            stage,
            started,
            outcome: "dropped",
        }
    }
}

pub(super) struct WorkspaceStage {
    stage: &'static str,
    started: Option<(u64, Instant)>,
    outcome: &'static str,
}

impl WorkspaceStage {
    pub(super) fn finish<T, E>(mut self, result: Result<T, E>) -> Result<T, E> {
        self.outcome = if result.is_ok() { "completed" } else { "error" };
        result
    }
}

impl Drop for WorkspaceStage {
    fn drop(&mut self) {
        if let Some((sequence, started)) = self.started {
            tracing::debug!(
                target: "handshake_core::workspace_timing",
                sequence,
                stage = self.stage,
                elapsed_us = started.elapsed().as_micros() as u64,
                outcome = self.outcome,
            );
        }
    }
}

/// Search the visible workspace and public manual, ranking all matching sources before paging.
pub(crate) async fn search_loom_graph(
    storage: &SurrealStorage,
    workspace_id: &str,
    query: &str,
    filters: LoomSearchFilters,
    limit: u32,
    offset: u32,
) -> StorageResult<SearchAnswer<LoomGraphSearchResult>> {
    let phases = WorkspaceTiming::new();
    let timing = phases.start("graph_search");
    let result =
        search_loom_graph_inner(storage, workspace_id, query, filters, limit, offset, phases).await;
    timing.finish(result)
}

async fn search_loom_graph_inner(
    storage: &SurrealStorage,
    workspace_id: &str,
    query: &str,
    filters: LoomSearchFilters,
    limit: u32,
    offset: u32,
    phases: WorkspaceTiming,
) -> StorageResult<SearchAnswer<LoomGraphSearchResult>> {
    let query = query.trim().to_owned();
    if (query.is_empty() && filters.tag_ids.is_empty()) || limit == 0 {
        return Ok(SearchAnswer::nothing());
    }
    // Notes carry their tags in their text, so a tag filter alone does not leave them out.
    let tagged_notes = !filters.tag_ids.is_empty()
        && !loom_search_has_block_scoped_filters(&LoomSearchFilters {
            tag_ids: Vec::new(),
            ..filters.clone()
        });
    let mut filters = filters;
    let (note_tags, hub_ids) = asked_tags(storage, workspace_id, &filters.tag_ids).await?;
    filters.tag_ids = hub_ids;
    let timing = phases.start("manual_rows");
    let result = manual_search_rows(storage, &query, &filters, limit).await;
    let manual = timing.finish(result)?;
    let mut unreadable = HashSet::new();
    let whole_workspace = !loom_search_has_block_scoped_filters(&filters);
    let read_blocks = async {
        let timing = phases.start("block_hits");
        let result = block_hits(storage, workspace_id, &query, &filters, &mut unreadable).await;
        timing.finish(result)
    };
    // These reads sign in independently on the same task. A protected transaction shares a client.
    let overlap = whole_workspace
        && !tagged_notes
        && filters.source_kinds.is_empty()
        && filters.path.is_none()
        && !filters.case_sensitive
        && !filters.whole_word
        && !filters.is_regex
        && super::current_record_user_scope().is_some()
        && super::PROTECTED_TRANSACTION.try_with(|_| ()).is_err();
    let (mut blocks, early_documents) = if overlap {
        let read_documents = async {
            let timing = phases.start("document_rows");
            let rows = document_rows(storage, workspace_id).await;
            // Only a block error may short-circuit the join.
            Ok::<_, StorageError>(timing.finish(rows))
        };
        let (blocks, documents) = tokio::try_join!(biased; read_blocks, read_documents)?;
        (blocks, Some(documents))
    } else {
        (read_blocks.await?, None)
    };
    let mut hits = Vec::new();
    if whole_workspace {
        let timing = phases.start("entity_hits");
        let entities = entity_hits(storage, workspace_id, &query, &filters, &mut unreadable).await;
        hits.extend(timing.finish(entities)?);
        let timing = phases.start("manual_hits");
        let pages = manual_hits(manual, &query, &filters, &mut unreadable);
        hits.extend(timing.finish(pages)?);
    }
    if whole_workspace || tagged_notes {
        // Preserve the original error, warning and ranking order even when the read finished early.
        let timing = phases.start(if early_documents.is_some() {
            "document_processing"
        } else {
            "document_hits"
        });
        let documents = document_hits(
            storage,
            workspace_id,
            &query,
            &filters,
            &note_tags,
            &mut unreadable,
            early_documents,
        )
        .await;
        hits.extend(timing.finish(documents)?);
    }
    let workspace_id = workspace_id.to_owned();
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move {
                let timing = phases.start("retain_filtered_hits");
                let kept = retain_filtered_hits(&db, &workspace_id, &filters, &mut blocks).await;
                timing.finish(kept)?;
                hits.extend(blocks.into_iter().map(|hit| GraphHit {
                    source_kind: hit.source_kind,
                    score: hit.score,
                    ref_id: hit.block_id,
                    result: None,
                }));
                if whole_workspace
                    && loom_search_source_allowed(&filters, LoomSearchSourceKind::WikiPage)
                {
                    let timing = phases.start("wiki_hits");
                    let wiki =
                        wiki_hits(&db, &workspace_id, &query, &filters, &mut unreadable).await;
                    hits.extend(timing.finish(wiki)?);
                }
                let wanted = limit.min(500) as usize;
                let mut places = order_loom_graph_results(hits)
                    .into_iter()
                    .skip(offset as usize);
                let mut results = Vec::new();
                while results.len() < wanted {
                    let page: Vec<GraphHit> =
                        places.by_ref().take(wanted - results.len()).collect();
                    if page.is_empty() {
                        break;
                    }
                    let timing = phases.start("read_graph_hits");
                    let rows = read_graph_hits(&db, &workspace_id, page, &query, &filters).await;
                    results.extend(timing.finish(rows)?);
                }
                Ok(SearchAnswer {
                    results,
                    unreadable: unreadable.len(),
                })
            })
        })
        .await
        .map_err(StorageError::from)?
}

/// Fill in the block records for the selected page, preserving the combined order.
async fn read_graph_hits(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    hits: Vec<GraphHit>,
    query: &str,
    filters: &LoomSearchFilters,
) -> StorageResult<Vec<LoomGraphSearchResult>> {
    let ids: Vec<_> = hits
        .iter()
        .filter(|hit| hit.result.is_none())
        .map(|hit| hit.ref_id.clone())
        .collect();
    let mut blocks = blocks_by_id(db, workspace_id, &ids).await?;
    let mut results = Vec::with_capacity(hits.len());
    for hit in hits {
        if let Some(result) = hit.result {
            results.push(*result);
        } else {
            results.extend(
                blocks
                    .remove(&hit.ref_id)
                    .map(|block| block_result(block, hit.score, query, filters)),
            );
        }
    }
    Ok(results)
}

async fn reader_records<R: SurrealValue>(
    db: &SurrealDataContext<'_>,
    statement: &'static str,
    workspace_id: &str,
    table: &str,
    ids: Vec<String>,
) -> StorageResult<Vec<R>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    db.query_values(
        statement,
        WorkspaceRecordsBinding {
            workspace: thing("workspaces", workspace_id),
            records: ids.into_iter().map(|id| thing(table, id)).collect(),
        },
    )
    .await
    .map_err(map_err)
}

fn block_result(
    block: LoomBlock,
    score: f64,
    query: &str,
    filters: &LoomSearchFilters,
) -> LoomGraphSearchResult {
    LoomGraphSearchResult {
        result_kind: LoomSearchResultKind::LoomBlock,
        source_kind: source_kind(&block),
        ref_id: block.block_id.clone(),
        title: block
            .title
            .clone()
            .or_else(|| block.original_filename.clone())
            .unwrap_or_else(|| block.block_id.clone()),
        excerpt: block
            .derived
            .full_text_index
            .as_deref()
            .map(|text| loom_search_excerpt_at(text, query, filters))
            .unwrap_or_default(),
        metadata: loom_retrieval_bias_metadata(&block, score),
        block: Some(block),
        score,
    }
}

fn entity_result(
    row: KnowledgeEntitySearchRow,
    source_kind: LoomSearchSourceKind,
    score: f64,
) -> LoomGraphSearchResult {
    LoomGraphSearchResult {
        result_kind: LoomSearchResultKind::KnowledgeEntity,
        source_kind,
        ref_id: row.entity_id,
        title: row.display_name,
        excerpt: loom_search_excerpt(&row.entity_key),
        block: None,
        score,
        metadata: json!({
            "authority_table": "knowledge_entities",
            "entity_key": row.entity_key,
            "detection_provenance": row.detection_provenance,
        }),
    }
}

fn document_result(
    row: RichDocumentSearchRow,
    score: f64,
    query: &str,
    filters: &LoomSearchFilters,
) -> StorageResult<LoomGraphSearchResult> {
    let document_id = opt_record_key(row.document_id, "documents")?;
    Ok(LoomGraphSearchResult {
        result_kind: LoomSearchResultKind::KnowledgeEntity,
        source_kind: LoomSearchSourceKind::Document,
        ref_id: row.rich_document_id.clone(),
        title: row.title,
        excerpt: loom_search_excerpt_at(&note_plain_text(&row.content_json), query, filters),
        block: None,
        score,
        metadata: json!({
            "authority_table": "knowledge_rich_documents",
            "rich_document_id": row.rich_document_id,
            "document_id": document_id,
            "schema_version": row.schema_version,
            "doc_version": row.doc_version,
            "authority_label": row.authority_label,
        }),
    })
}

fn loom_block_scan_text(block: &LoomBlock) -> String {
    [
        block.title.as_deref(),
        block.derived.full_text_index.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

pub(crate) async fn get_backlinks_with_context(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
) -> StorageResult<Vec<LoomBacklink>> {
    let target = get_loom_block(db, workspace_id, block_id).await?;
    let target_title = target
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut result = Vec::new();
    for edge in get_backlinks(db, workspace_id, block_id).await? {
        let source_block = get_loom_block(db, workspace_id, &edge.source_block_id).await?;
        let scanned = loom_block_scan_text(&source_block);
        let context_snippet = target_title
            .and_then(|title| {
                crate::storage::loom_find_unlinked_term(&scanned, title)
                    .map(|(start, len)| crate::storage::loom_context_snippet(&scanned, start, len))
            })
            .or_else(|| {
                (!scanned.trim().is_empty())
                    .then(|| crate::storage::loom_context_snippet(&scanned, 0, 0))
            });
        result.push(LoomBacklink {
            edge,
            source_block,
            context_snippet,
        });
    }
    Ok(result)
}

/// Blocks that name `block_id` by its title or an alias without a connection to it. The texts are looked through as in
/// [`search_loom_blocks`].
pub(crate) async fn scan_unlinked_mentions(
    storage: &SurrealStorage,
    workspace_id: &str,
    block_id: &str,
    aliases: &[String],
    limit: u32,
) -> StorageResult<Vec<LoomUnlinkedMention>> {
    let (workspace, block) = (workspace_id.to_owned(), block_id.to_owned());
    let (target, linked) = storage
        .with_storage_operation(move |db| {
            Box::pin(async move {
                let target = get_loom_block(&db, &workspace, &block).await?;
                let linked: HashSet<String> = get_backlinks(&db, &workspace, &block)
                    .await?
                    .into_iter()
                    .filter(|edge| {
                        matches!(
                            edge.edge_type,
                            LoomEdgeType::Mention | LoomEdgeType::Tag | LoomEdgeType::SubTag
                        )
                    })
                    .map(|edge| edge.source_block_id)
                    .collect();
                Ok((target, linked))
            })
        })
        .await
        .map_err(StorageError::from)??;
    let terms: Vec<String> = target
        .title
        .iter()
        .chain(aliases)
        .map(|term| term.trim())
        .filter(|term| !term.is_empty())
        .map(str::to_owned)
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    let blocks = graph_blocks(storage, workspace_id).await?;
    let lowercase_terms: Vec<_> = terms.iter().map(|term| term.to_lowercase()).collect();
    let mut naming = Vec::new();
    for block in blocks {
        if block.block_id == block_id || linked.contains(&block.block_id) {
            continue;
        }
        let searchable = [
            block.title.as_deref(),
            block.original_filename.as_deref(),
            block.derived.full_text_index.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
        if lowercase_terms.iter().any(|term| searchable.contains(term)) {
            naming.push((block.updated_at, block.block_id));
        }
    }
    naming.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    naming.truncate(limit.clamp(1, 500) as usize);
    let naming = naming.into_iter().map(|(_, id)| id).collect();
    let mut mentions = Vec::new();
    for source_block in blocks_as_reader(storage, workspace_id, naming).await? {
        let scanned = loom_block_scan_text(&source_block);
        let best = terms
            .iter()
            .filter_map(|term| {
                crate::storage::loom_find_unlinked_term(&scanned, term)
                    .map(|(start, len)| (term, start, len))
            })
            .min_by_key(|(_, start, _)| *start);
        if let Some((term, start, len)) = best {
            mentions.push(LoomUnlinkedMention {
                source_block,
                matched_term: term.clone(),
                snippet: crate::storage::loom_context_snippet(&scanned, start, len),
                match_offset: start as i64,
            });
        }
    }
    Ok(mentions)
}

/// The blocks `ids` in this order, read as the reader. One that is gone by now is left out.
async fn blocks_as_reader(
    storage: &SurrealStorage,
    workspace_id: &str,
    ids: Vec<String>,
) -> StorageResult<Vec<LoomBlock>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let workspace_id = workspace_id.to_owned();
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move {
                let mut blocks = blocks_by_id(&db, &workspace_id, &ids).await?;
                Ok(ids.iter().filter_map(|id| blocks.remove(id)).collect())
            })
        })
        .await
        .map_err(StorageError::from)?
}

async fn graph_edges(storage: &SurrealStorage, workspace_id: &str) -> StorageResult<Vec<LoomEdge>> {
    scoped_rows(
        storage,
        "SELECT * FROM loom_edges WHERE workspace_id = $workspace;",
        WorkspaceBinding {
            workspace: thing("workspaces", workspace_id),
        },
    )
    .await?
    .into_iter()
    .map(edge_to_domain)
    .collect()
}

async fn graph_blocks(
    storage: &SurrealStorage,
    workspace_id: &str,
) -> StorageResult<Vec<LoomBlock>> {
    let workspace_id = workspace_id.to_owned();
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move { workspace_blocks(&db, &workspace_id).await })
        })
        .await
        .map_err(StorageError::from)?
}

#[derive(SurrealValue)]
struct GraphBridgeRow {
    block_id: RecordId,
    entity_id: RecordId,
}

async fn graph_entities(
    storage: &SurrealStorage,
    workspace_id: &str,
    node_ids: &[String],
) -> StorageResult<HashMap<String, String>> {
    let workspace_id = workspace_id.to_owned();
    let ids = node_ids.to_vec();
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move {
                let mut entities = HashMap::new();
                for chunk in ids.chunks(500) {
                    let rows: Vec<GraphBridgeRow> = reader_records(
                        &db,
                        "SELECT block_id, entity_id FROM $records WHERE workspace_id = $workspace;",
                        &workspace_id,
                        "loom_block_knowledge_bridge",
                        chunk.to_vec(),
                    )
                    .await?;
                    for row in rows {
                        entities.insert(
                            record_key(row.block_id, BLOCKS_TABLE)?,
                            record_key(row.entity_id, "knowledge_entities")?,
                        );
                    }
                }
                Ok(entities)
            })
        })
        .await
        .map_err(StorageError::from)?
}

#[allow(clippy::too_many_arguments)]
async fn assemble_loom_graph(
    storage: &SurrealStorage,
    workspace_id: &str,
    mut domain_edges: Vec<LoomEdge>,
    blocks: Vec<LoomBlock>,
    node_ids: &[String],
    depth_by_id: &HashMap<String, u32>,
    edge_types: &[LoomEdgeType],
    truncated: bool,
    suppressed_hub_ids: Vec<String>,
) -> StorageResult<LoomGraph> {
    if node_ids.is_empty() {
        return Ok(LoomGraph {
            nodes: Vec::new(),
            edges: Vec::new(),
            truncated,
            suppressed_hub_ids,
        });
    }
    let node_set: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
    let allowed: HashSet<&str> = edge_types.iter().map(LoomEdgeType::as_str).collect();
    let mut blocks: HashMap<String, LoomBlock> = blocks
        .into_iter()
        .filter(|block| node_set.contains(block.block_id.as_str()))
        .map(|block| (block.block_id.clone(), block))
        .collect();
    let mut edges = Vec::new();
    let mut degree: HashMap<String, u32> = HashMap::new();
    domain_edges.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.edge_id.cmp(&right.edge_id))
    });
    for edge in domain_edges {
        if node_set.contains(edge.source_block_id.as_str())
            && node_set.contains(edge.target_block_id.as_str())
            && (allowed.is_empty() || allowed.contains(edge.edge_type.as_str()))
        {
            *degree.entry(edge.source_block_id.clone()).or_default() += 1;
            *degree.entry(edge.target_block_id.clone()).or_default() += 1;
            let stale = edge.edge_type == LoomEdgeType::AiSuggested;
            edges.push(LoomGraphEdge { edge, stale });
        }
    }
    let entity_by_block = graph_entities(storage, workspace_id, node_ids).await?;
    let mut ordered_ids: Vec<_> = blocks.keys().cloned().collect();
    ordered_ids.sort_by(|left, right| {
        depth_by_id
            .get(left)
            .copied()
            .unwrap_or(0)
            .cmp(&depth_by_id.get(right).copied().unwrap_or(0))
            .then_with(|| left.cmp(right))
    });
    let nodes = ordered_ids
        .into_iter()
        .filter_map(|id| {
            let block = blocks.remove(&id)?;
            let entity_id = entity_by_block.get(&id).cloned();
            Some(LoomGraphNode {
                block,
                depth: depth_by_id.get(&id).copied().unwrap_or(0),
                degree: degree.get(&id).copied().unwrap_or(0),
                stale: entity_id.is_none(),
                entity_id,
            })
        })
        .collect();
    Ok(LoomGraph {
        nodes,
        edges,
        truncated,
        suppressed_hub_ids,
    })
}

/// The visible blocks around a block.
pub(crate) async fn local_graph(
    storage: &SurrealStorage,
    workspace_id: &str,
    start_block_id: &str,
    max_depth: u32,
    edge_types: &[LoomEdgeType],
    node_limit: u32,
) -> StorageResult<LoomGraph> {
    let (workspace, start) = (workspace_id.to_owned(), start_block_id.to_owned());
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move { get_loom_block(&db, &workspace, &start).await })
        })
        .await
        .map_err(StorageError::from)??;
    let edges = graph_edges(storage, workspace_id).await?;
    let allowed: HashSet<&str> = edge_types.iter().map(LoomEdgeType::as_str).collect();
    let mut adjacency: HashMap<String, Vec<String>> = HashMap::new();
    for edge in &edges {
        if !allowed.is_empty() && !allowed.contains(edge.edge_type.as_str()) {
            continue;
        }
        adjacency
            .entry(edge.source_block_id.clone())
            .or_default()
            .push(edge.target_block_id.clone());
        adjacency
            .entry(edge.target_block_id.clone())
            .or_default()
            .push(edge.source_block_id.clone());
    }
    for neighbors in adjacency.values_mut() {
        neighbors.sort();
        neighbors.dedup();
    }
    let depth_limit = max_depth.max(1);
    let mut queue = VecDeque::from([(start_block_id.to_owned(), 0_u32)]);
    let mut depth_by_id = HashMap::from([(start_block_id.to_owned(), 0_u32)]);
    while let Some((current, depth)) = queue.pop_front() {
        if depth >= depth_limit {
            continue;
        }
        for next in adjacency.get(&current).into_iter().flatten() {
            if !depth_by_id.contains_key(next) {
                depth_by_id.insert(next.clone(), depth + 1);
                queue.push_back((next.clone(), depth + 1));
            }
        }
    }
    let cap = node_limit.clamp(1, 5000) as usize;
    let mut node_ids: Vec<_> = depth_by_id.keys().cloned().collect();
    node_ids.sort_by(|left, right| {
        depth_by_id[left]
            .cmp(&depth_by_id[right])
            .then_with(|| left.cmp(right))
    });
    let truncated = node_ids.len() > cap;
    node_ids.truncate(cap);
    let blocks = blocks_as_reader(storage, workspace_id, node_ids.clone()).await?;
    assemble_loom_graph(
        storage,
        workspace_id,
        edges,
        blocks,
        &node_ids,
        &depth_by_id,
        edge_types,
        truncated,
        Vec::new(),
    )
    .await
}

/// The whole graph of a workspace, read like [`local_graph`].
pub(crate) async fn global_graph(
    storage: &SurrealStorage,
    workspace_id: &str,
    edge_types: &[LoomEdgeType],
    node_limit: u32,
    hub_degree_threshold: u32,
) -> StorageResult<LoomGraph> {
    let allowed: HashSet<&str> = edge_types.iter().map(LoomEdgeType::as_str).collect();
    let mut degree = HashMap::<String, u32>::new();
    let mut connected = HashSet::new();
    let edges = graph_edges(storage, workspace_id).await?;
    for edge in &edges {
        connected.insert(edge.source_block_id.clone());
        connected.insert(edge.target_block_id.clone());
        if allowed.is_empty() || allowed.contains(edge.edge_type.as_str()) {
            *degree.entry(edge.source_block_id.clone()).or_default() += 1;
            *degree.entry(edge.target_block_id.clone()).or_default() += 1;
        }
    }
    let mut suppressed_hub_ids: Vec<_> = degree
        .iter()
        .filter(|(_, value)| hub_degree_threshold > 0 && **value > hub_degree_threshold)
        .map(|(id, _)| id.clone())
        .collect();
    suppressed_hub_ids.sort();
    let suppressed: HashSet<&str> = suppressed_hub_ids.iter().map(String::as_str).collect();
    let mut blocks = graph_blocks(storage, workspace_id).await?;
    blocks.retain(|block| !is_unused_content_hub(block, &connected));
    blocks.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.block_id.cmp(&right.block_id))
    });
    let cap = node_limit.clamp(1, crate::storage::LOOM_GLOBAL_GRAPH_MAX_NODE_LIMIT) as usize;
    let mut node_ids: Vec<_> = blocks
        .iter()
        .map(|block| block.block_id.clone())
        .filter(|id| !suppressed.contains(id.as_str()))
        .collect();
    let truncated = node_ids.len() > cap;
    node_ids.truncate(cap);
    let depth_by_id = node_ids
        .iter()
        .map(|id| (id.clone(), 0_u32))
        .collect::<HashMap<_, _>>();
    assemble_loom_graph(
        storage,
        workspace_id,
        edges,
        blocks,
        &node_ids,
        &depth_by_id,
        edge_types,
        truncated,
        suppressed_hub_ids,
    )
    .await
}

/// The id of a tag hub that was made for a tag in the content of a block begins with this. A hub made by hand never
/// has it.
pub(crate) const CONTENT_TAG_HUB_PREFIX: &str = "KTAGHUB-";

/// True for a hub that was made for a tag and that nothing uses any more, for example a tag that was saved half typed.
/// The lists leave it out; it is there again as soon as something is connected with it.
fn is_unused_content_hub(block: &LoomBlock, connected: &HashSet<String>) -> bool {
    block.block_id.starts_with(CONTENT_TAG_HUB_PREFIX)
        && !block.pinned
        && !block.favorite
        && !connected.contains(&block.block_id)
}

/// Read visible tag hubs, counting malformed records separately.
async fn readable_tag_hubs<R: SurrealValue, T>(
    storage: &SurrealStorage,
    workspace_id: &str,
    unreadable: &mut HashSet<String>,
    read: impl Fn(R) -> StorageResult<T>,
) -> StorageResult<Vec<T>> {
    let hubs = scoped_rows(
        storage,
        "SELECT * FROM loom_blocks WHERE workspace_id = $workspace AND source_rich_document_id = NONE AND content_type = 'tag_hub';",
        WorkspaceBinding {
            workspace: thing("workspaces", workspace_id),
        },
    )
    .await?;
    Ok(undamaged(hubs, "block_id", unreadable, read))
}

/// What the look for the hub of a tag needs. A hub that is damaged elsewhere must not stop a note from being saved.
#[derive(SurrealValue)]
pub(crate) struct NamedTagHub {
    pub(crate) block_id: String,
    title: Option<String>,
    pub(crate) backlink_count: i64,
}

/// The tag hubs whose title `is_named` accepts.
pub(crate) async fn tag_hubs_named(
    storage: &SurrealStorage,
    workspace_id: &str,
    is_named: impl Fn(&str) -> bool,
) -> StorageResult<Vec<NamedTagHub>> {
    let hubs = readable_tag_hubs(
        storage,
        workspace_id,
        &mut HashSet::new(),
        |hub: NamedTagHub| Ok(hub),
    )
    .await?;
    let named: Vec<String> = hubs
        .into_iter()
        .filter(|hub| is_named(hub.title.as_deref().unwrap_or_default()))
        .map(|hub| hub.block_id)
        .collect();
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let workspace_id = workspace_id.to_owned();
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move {
                reader_records(
                    &db,
                    "SELECT block_id, title, backlink_count FROM $records WHERE workspace_id = $workspace;",
                    &workspace_id,
                    BLOCKS_TABLE,
                    named,
                )
                .await
            })
        })
        .await
        .map_err(StorageError::from)?
}

pub(crate) async fn list_tag_hubs(
    storage: &SurrealStorage,
    workspace_id: &str,
    limit: u32,
    offset: u32,
) -> StorageResult<SearchAnswer<LoomBlock>> {
    let mut unreadable = HashSet::new();
    let mut hubs =
        readable_tag_hubs(storage, workspace_id, &mut unreadable, block_to_domain).await?;
    hubs.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.block_id.cmp(&right.block_id))
    });
    let workspace_id = workspace_id.to_owned();
    storage
        .with_storage_operation(move |db| {
            Box::pin(async move {
                let wanted = limit.clamp(1, 500) as usize;
                let mut left_out = 0;
                let mut ids = Vec::new();
                for hub in hubs {
                    if ids.len() == wanted {
                        break;
                    }
                    // The connections are read only for a hub that has no tagged block and could be unused.
                    if hub.derived.backlink_count == 0
                        && is_unused_content_hub(&hub, &HashSet::new())
                        && get_backlinks(&db, &workspace_id, &hub.block_id)
                            .await?
                            .is_empty()
                        && get_outgoing_edges(&db, &workspace_id, &hub.block_id)
                            .await?
                            .is_empty()
                    {
                        continue;
                    }
                    if left_out < offset {
                        left_out += 1;
                    } else {
                        ids.push(hub.block_id);
                    }
                }
                let mut blocks = blocks_by_id(&db, &workspace_id, &ids).await?;
                Ok(SearchAnswer {
                    results: ids.iter().filter_map(|id| blocks.remove(id)).collect(),
                    unreadable: unreadable.len(),
                })
            })
        })
        .await
        .map_err(StorageError::from)?
}

pub(crate) async fn get_tag_hub(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    tag_block_id: &str,
) -> StorageResult<LoomTagHub> {
    let get_tag_block_started = Instant::now();
    let block = get_loom_block(db, workspace_id, tag_block_id).await?;
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "get_tag_block",
        elapsed_us = get_tag_block_started.elapsed().as_micros(),
        "loom_tag_hub_stage_timing"
    );
    if block.content_type != LoomBlockContentType::TagHub {
        return Err(StorageError::Validation("loom block is not a tag_hub"));
    }
    let edges = get_backlinks(db, workspace_id, tag_block_id).await?;
    let sources: HashSet<String> = edges
        .iter()
        .filter(|edge| matches!(edge.edge_type, LoomEdgeType::SubTag | LoomEdgeType::Tag))
        .map(|edge| edge.source_block_id.clone())
        .collect();
    let blocks: HashMap<_, _> = read_blocks(db, workspace_id, sources.into_iter().collect())
        .await?
        .into_iter()
        .map(|block| (block.block_id.clone(), block))
        .collect();
    let incoming = |edge_type: LoomEdgeType, edge_type_name: &'static str| {
        let incoming_edge_query_started = Instant::now();
        let incoming_edges: Vec<_> = edges
            .iter()
            .filter(|edge| edge.edge_type == edge_type)
            .collect();
        tracing::info!(
            target: "handshake_core",
            event = "loom_tag_hub_stage_timing",
            stage = "incoming_edge_query",
            edge_type = edge_type_name,
            row_count = incoming_edges.len(),
            elapsed_us = incoming_edge_query_started.elapsed().as_micros(),
            "loom_tag_hub_stage_timing"
        );

        let loom_block_mapping_started = Instant::now();
        let mut result: Vec<_> = incoming_edges
            .into_iter()
            .filter_map(|edge| blocks.get(&edge.source_block_id).cloned())
            .collect();
        result.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.block_id.cmp(&right.block_id))
        });
        result.dedup_by(|left, right| left.block_id == right.block_id);
        tracing::info!(
            target: "handshake_core",
            event = "loom_tag_hub_stage_timing",
            stage = "loom_block_mapping",
            edge_type = edge_type_name,
            row_count = result.len(),
            elapsed_us = loom_block_mapping_started.elapsed().as_micros(),
            "loom_tag_hub_stage_timing"
        );
        result
    };

    let sub_tag_total_started = Instant::now();
    let sub_tags = incoming(LoomEdgeType::SubTag, "sub_tag");
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "sub_tag_query_and_mapping_total",
        row_count = sub_tags.len(),
        elapsed_us = sub_tag_total_started.elapsed().as_micros(),
        "loom_tag_hub_stage_timing"
    );

    let tagged_block_total_started = Instant::now();
    let tagged_blocks = incoming(LoomEdgeType::Tag, "tag");
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "tagged_block_query_and_mapping_total",
        row_count = tagged_blocks.len(),
        elapsed_us = tagged_block_total_started.elapsed().as_micros(),
        "loom_tag_hub_stage_timing"
    );

    let backlink_count_started = Instant::now();
    let backlink_count = edges.len() as i64;
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "backlink_count_query",
        row_count = backlink_count,
        elapsed_us = backlink_count_started.elapsed().as_micros(),
        "loom_tag_hub_stage_timing"
    );

    Ok(LoomTagHub {
        block,
        sub_tags,
        tagged_blocks,
        backlink_count,
    })
}

pub(crate) async fn list_blocks_for_tag(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    tag_block_id: &str,
    include_subtags: bool,
    limit: u32,
    offset: u32,
) -> StorageResult<Vec<LoomBlock>> {
    let block = get_loom_block(db, workspace_id, tag_block_id).await?;
    if block.content_type != LoomBlockContentType::TagHub {
        return Err(StorageError::Validation("loom block is not a tag_hub"));
    }
    let mut seen = HashSet::from([tag_block_id.to_owned()]);
    let mut queue = VecDeque::from([tag_block_id.to_owned()]);
    let mut tagged_block_ids = HashSet::new();
    while let Some(tag_id) = queue.pop_front() {
        for edge in get_backlinks(db, workspace_id, &tag_id).await? {
            if edge.edge_type == LoomEdgeType::Tag {
                tagged_block_ids.insert(edge.source_block_id);
            } else if include_subtags
                && edge.edge_type == LoomEdgeType::SubTag
                && seen.insert(edge.source_block_id.clone())
            {
                queue.push_back(edge.source_block_id);
            }
        }
    }
    let mut blocks =
        read_blocks(db, workspace_id, tagged_block_ids.into_iter().collect()).await?;
    blocks.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.block_id.cmp(&right.block_id))
    });
    Ok(blocks
        .into_iter()
        .skip(offset as usize)
        .take(limit.clamp(1, 500) as usize)
        .collect())
}

/// Request identity of one Loom mutation (MT-150): the deterministic components every Loom
/// receipt idempotency key is derived from. `request_id` is the guard-minted
/// `MutationMetadata::edit_event_id` for the metadata-carrying block/edge mutations -- the exact
/// value the `SurrealDatabase` guarded retry loop re-runs the store function with, so a transient
/// retry of one logical request maps onto one ledger row -- or a fresh per-call nonce for the
/// folder mutations whose `Database` surface carries no `WriteContext` (every folder call is
/// its own request, exactly as before MT-150).
struct LoomMutationIdentity {
    request_id: String,
    actor_kind: String,
    actor_id: Option<String>,
    job_id: Option<String>,
    workflow_id: Option<String>,
    /// MT-109 C2 (diagnosis b): the session principal that a record-user receipt must carry.
    /// `fn::mt120_loom_receipt` requires the receipt actor to equal the session principal, so a
    /// scoped mutation is stamped with the request actor instead of the System component actor.
    session_actor: Option<KernelActor>,
}

impl LoomMutationIdentity {
    fn from_metadata(metadata: &MutationMetadata) -> Self {
        Self {
            request_id: metadata.edit_event_id.to_string(),
            actor_kind: metadata.actor_kind.as_str().to_owned(),
            actor_id: metadata.actor_id.clone(),
            job_id: metadata.job_id.map(|id| id.to_string()),
            workflow_id: metadata.workflow_id.map(|id| id.to_string()),
            session_actor: super::current_record_user_scope().and_then(|_| {
                metadata
                    .actor_id
                    .clone()
                    .map(|actor_id| match metadata.actor_kind {
                        crate::storage::WriteActorKind::Human => KernelActor::Operator(actor_id),
                        crate::storage::WriteActorKind::Ai => KernelActor::ModelAdapter(actor_id),
                        crate::storage::WriteActorKind::System => KernelActor::System(actor_id),
                    })
            }),
        }
    }

    fn per_call() -> Self {
        Self {
            request_id: format!("call-{}", Uuid::now_v7()),
            actor_kind: "SYSTEM".to_owned(),
            actor_id: None,
            job_id: None,
            workflow_id: None,
            session_actor: None,
        }
    }
}

/// Deterministic Loom receipt idempotency key (MT-150): workspace, aggregate kind, exact
/// aggregate id, operation, request identity and actor context. The payload hash is
/// deliberately NOT part of the key: the ledger keys idempotency by request identity and uses
/// `payload_hash` as the divergence discriminator (`event_ledger::append` /
/// `ensure_same_event` do the same), which is what lets `loom_ledger_append_sql!` reject a
/// reused request identity carrying different content instead of silently minting a second
/// receipt for it.
fn loom_mutation_idempotency_key(
    aggregate_kind: &str,
    workspace_id: &str,
    aggregate_id: &str,
    operation: &str,
    identity: &LoomMutationIdentity,
) -> String {
    format!(
        "KEI-loom:{aggregate_kind}:{workspace_id}:{aggregate_id}:{operation}:{}:{}:{}",
        identity.request_id,
        identity.actor_kind,
        identity.actor_id.as_deref().unwrap_or("-")
    )
}

/// The one canonical typed Loom mutation-event builder (MT-150): folder, block (favorite / pin
/// / metadata) and edge (tag / mention / ...) mutations all prepare their EventLedger receipt
/// here, with a deterministic idempotency key and a payload that is a pure function of the
/// request (no clock reads, no fresh ids), so an exact retry hashes identically.
fn build_loom_mutation_event(
    workspace_id: &str,
    aggregate_kind: &'static str,
    aggregate_id: &str,
    operation: &str,
    detail: JsonValue,
    identity: &LoomMutationIdentity,
) -> StorageResult<NewKernelEvent> {
    let (event_type, actor_id, source_component, schema_id, payload_type, id_field, run_kind) =
        match aggregate_kind {
            "loom_folder" => (
                KernelEventType::KnowledgeLoomFolderMutated,
                "loom-folder",
                "loom_folder",
                "hsk.loom_folder_mutation@1",
                "knowledge_loom_folder_mutated",
                "folder_id",
                "FOLDER",
            ),
            "loom_edge" => (
                KernelEventType::KnowledgeLoomTagMutated,
                "loom-edge",
                "loom_edge",
                "hsk.loom_edge_mutation@1",
                "knowledge_loom_tag_mutated",
                "edge_id",
                "EDGE",
            ),
            _ => (
                KernelEventType::KnowledgeLoomBlockMutated,
                "loom-block",
                "loom_block",
                "hsk.loom_block_mutation@1",
                "knowledge_loom_block_mutated",
                "block_id",
                "BLOCK",
            ),
        };
    let run_id = format!("LOOM-{run_kind}-{workspace_id}");
    let mut payload = json!({
        "type": payload_type,
        "schema_id": schema_id,
        "workspace_id": workspace_id,
        "operation": operation,
        "request": {
            "edit_event_id": identity.request_id,
            "actor_kind": identity.actor_kind,
            "actor_id": identity.actor_id,
            "job_id": identity.job_id,
            "workflow_id": identity.workflow_id,
        },
    });
    if let JsonValue::Object(map) = &mut payload {
        map.insert(
            id_field.to_owned(),
            JsonValue::String(aggregate_id.to_owned()),
        );
        if let JsonValue::Object(detail) = detail {
            map.extend(detail);
        }
    }
    let mut event = NewKernelEvent::builder(
        run_id.clone(),
        run_id,
        event_type,
        identity
            .session_actor
            .clone()
            .unwrap_or_else(|| KernelActor::System(actor_id.to_owned())),
    )
    .aggregate(aggregate_kind, aggregate_id.to_owned())
    .idempotency_key(loom_mutation_idempotency_key(
        aggregate_kind,
        workspace_id,
        aggregate_id,
        operation,
        identity,
    ))
    .source_component(source_component)
    .payload(payload)
    .build()
    .map_err(|_| StorageError::Validation("loom mutation event build failed"))?;
    event
        .validate()
        .map_err(|_| StorageError::Validation("loom mutation event build failed"))?;
    Ok(event)
}

#[derive(SurrealValue)]
struct PinMutationBinding {
    block: RecordId,
    workspace: RecordId,
    pin_order: Option<i64>,
    pinned: Option<bool>,
    actor_kind: String,
    actor_id: Option<String>,
    job_id: Option<String>,
    workflow_id: Option<String>,
    edit_event_id: String,
    updated_at: Datetime,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
}

#[derive(SurrealValue)]
struct EventKeyBinding {
    idempotency_key: String,
}

#[derive(SurrealValue)]
struct MutationEventRow {
    event_id: String,
    event_sequence: i64,
    created_at: Datetime,
}

async fn mutate_pin(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
    pin_order: Option<i32>,
    pinned: Option<bool>,
    operation: &str,
    metadata: MutationMetadata,
) -> StorageResult<(LoomBlock, LoomMutationEventReceipt)> {
    require_guarded_resource(&metadata, block_id)?;
    let identity = LoomMutationIdentity::from_metadata(&metadata);
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_block",
        block_id,
        operation,
        json!({
            "fields_changed": if pinned.is_some() { vec!["pin_order", "pinned"] } else { vec!["pin_order"] },
            "pin_order": pin_order,
            "pinned": pinned,
        }),
        &identity,
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    let idempotency_key = ledger.idempotency_key.clone();
    // Result-set index 6: BEGIN(0), block guard(1), receipt read(2), receipt append(3),
    // receipt bind(4), apply-once block(5), read(6), COMMIT(7).
    let rows = db
        .query_values_at::<BlockRow, _>(
            concat!(
                "BEGIN TRANSACTION; ",
                "IF (SELECT VALUE id FROM $block WHERE workspace_id = $workspace LIMIT 1)[0] = NONE { THROW 'HSK-LOOM-NOT-FOUND'; }; ",
                loom_ledger_append_sql!(),
                "IF $existing_receipt = NONE { ",
                "IF array::len((UPDATE $block SET pin_order = $pin_order, pinned = $pinned ?? pinned, last_actor_kind = $actor_kind, last_actor_id = $actor_id, last_job_id = $job_id, last_workflow_id = $workflow_id, edit_event_id = $edit_event_id, updated_at = $updated_at, event_ledger_event_id = $receipt RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "}; ",
                "SELECT * FROM $block; ",
                "COMMIT TRANSACTION;"
            ),
            PinMutationBinding {
                block: thing(BLOCKS_TABLE, block_id),
                workspace: thing("workspaces", workspace_id),
                pin_order: pin_order.map(i64::from),
                pinned,
                actor_kind: metadata.actor_kind.as_str().to_owned(),
                actor_id: metadata.actor_id,
                job_id: metadata.job_id.map(|id| id.to_string()),
                workflow_id: metadata.workflow_id.map(|id| id.to_string()),
                edit_event_id: metadata.edit_event_id.to_string(),
                updated_at: Datetime::from(metadata.timestamp),
                ledger_key: ledger.idempotency_key.clone(),
                ledger,
            },
            6,
        )
        .await
        .map_err(guarded_err)?;
    let block = rows
        .into_iter()
        .next()
        .ok_or(StorageError::NotFound("loom_block"))
        .and_then(block_to_domain)?;
    // The deterministic key resolves the committed receipt on the first attempt AND on an exact
    // replay (where the original row, not the freshly prepared record id, is the durable one).
    let event: Option<MutationEventRow> = db
        .query_first(
            "SELECT event_id, event_sequence, created_at FROM kernel_event_ledger WHERE idempotency_key = $idempotency_key LIMIT 1;",
            EventKeyBinding { idempotency_key },
        )
        .await
        .map_err(guarded_err)?;
    let event = event.ok_or_else(|| {
        StorageError::Database("committed Loom mutation EventLedger row is missing".to_owned())
    })?;
    Ok((
        block,
        LoomMutationEventReceipt {
            event_id: event.event_id,
            event_sequence: event.event_sequence,
            created_at: event.created_at.into_inner(),
        },
    ))
}

pub(crate) async fn set_loom_block_pin_order(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
    pin_order: Option<i32>,
    metadata: MutationMetadata,
) -> StorageResult<LoomBlock> {
    mutate_pin(
        db,
        workspace_id,
        block_id,
        pin_order,
        None,
        if pin_order.is_some() {
            "pin_order_set"
        } else {
            "pin_order_clear"
        },
        metadata,
    )
    .await
    .map(|(block, _)| block)
}

pub(crate) async fn remove_loom_block_pin(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    block_id: &str,
    metadata: MutationMetadata,
) -> StorageResult<LoomBlockMutationReceipt> {
    mutate_pin(
        db,
        workspace_id,
        block_id,
        None,
        Some(false),
        "pin_removed",
        metadata,
    )
    .await
    .map(|(block, event)| LoomBlockMutationReceipt { block, event })
}

#[derive(Clone, SurrealValue)]
struct FolderRow {
    folder_id: String,
    workspace_id: RecordId,
    parent_folder_id: Option<RecordId>,
    name: String,
    color: Option<String>,
    sort_mode: String,
    sort_order: Option<i64>,
    project_ref: Option<String>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn folder_to_domain(row: FolderRow) -> StorageResult<LoomFolder> {
    Ok(LoomFolder {
        folder_id: row.folder_id,
        workspace_id: record_key(row.workspace_id, "workspaces")?,
        parent_folder_id: opt_record_key(row.parent_folder_id, "loom_folders")?,
        name: row.name,
        color: row.color,
        sort_mode: LoomFolderSortMode::from_str(&row.sort_mode)?,
        sort_order: row
            .sort_order
            .map(i32::try_from)
            .transpose()
            .map_err(|_| StorageError::Serialization("folder sort_order exceeds i32".to_owned()))?,
        project_ref: row.project_ref,
        created_at: row.created_at.into_inner(),
        updated_at: row.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct FolderCreateBinding {
    folder: RecordId,
    workspace: RecordId,
    parent: Option<RecordId>,
    name: String,
    sibling_key: String,
    color: Option<String>,
    sort_mode: String,
    sort_order: Option<i64>,
    project_ref: Option<String>,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
}

pub(crate) async fn create_loom_folder(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    folder: NewLoomFolder,
) -> StorageResult<LoomFolder> {
    let name = folder.name.trim();
    if name.is_empty() {
        return Err(StorageError::Validation("loom folder name is required"));
    }
    if let Some(parent_id) = folder.parent_folder_id.as_deref() {
        get_loom_folder(db, workspace_id, parent_id).await?;
    }
    let folder_id = folder
        .folder_id
        .unwrap_or_else(|| format!("LFD-{}", Uuid::now_v7().simple()));
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_folder",
        &folder_id,
        "create",
        json!({}),
        &LoomMutationIdentity::per_call(),
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    let sibling_key =
        loom_folder_sibling_key(workspace_id, folder.parent_folder_id.as_deref(), name);
    // Result-set index 5: BEGIN(0), receipt read(1), append(2), bind(3), CREATE-LET(4),
    // silent-deny guard returning the created row(5), COMMIT(6).
    let rows = db
        .query_values_at::<FolderRow, _>(
            concat!(
                "BEGIN TRANSACTION; ",
                loom_ledger_append_sql!(),
                "LET $created = (CREATE $folder SET folder_id = record::id($folder), workspace_id = $workspace, parent_folder_id = $parent, name = $name, sibling_key = $sibling_key, color = $color, sort_mode = $sort_mode, sort_order = $sort_order, project_ref = $project_ref, event_ledger_event_id = $receipt RETURN AFTER); ",
                "IF array::len($created) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; } ELSE { RETURN $created; }; ",
                "COMMIT TRANSACTION;"
            ),
            FolderCreateBinding {
                folder: thing("loom_folders", folder_id),
                workspace: thing("workspaces", workspace_id),
                parent: folder.parent_folder_id.map(|id| thing("loom_folders", id)),
                name: name.to_owned(),
                sibling_key,
                color: folder.color.map(|value| value.trim().to_owned()),
                sort_mode: folder.sort_mode.as_str().to_owned(),
                sort_order: folder.sort_order.map(i64::from),
                project_ref: folder.project_ref,
                ledger_key: ledger.idempotency_key.clone(),
                ledger,
            },
            5,
        )
        .await
        .map_err(guarded_err)?;
    require_written_one(rows).and_then(folder_to_domain)
}

pub(crate) async fn get_loom_folder(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    folder_id: &str,
) -> StorageResult<LoomFolder> {
    db.query_first::<FolderRow, _>(
        "SELECT * FROM $record WHERE workspace_id = $workspace LIMIT 1;",
        WorkspaceRecordBinding {
            workspace: thing("workspaces", workspace_id),
            record: thing("loom_folders", folder_id),
        },
    )
    .await
    .map_err(map_err)?
    .ok_or(StorageError::NotFound("loom_folder"))
    .and_then(folder_to_domain)
}

pub(crate) async fn list_loom_folders(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
) -> StorageResult<Vec<LoomFolder>> {
    let rows = db
        .query_values::<FolderRow, _>(
            "SELECT * FROM loom_folders WHERE workspace_id = $workspace;",
            WorkspaceBinding {
                workspace: thing("workspaces", workspace_id),
            },
        )
        .await
        .map_err(map_err)?;
    let parents: HashMap<_, _> = rows
        .iter()
        .map(|row| {
            Ok((
                row.folder_id.clone(),
                opt_record_key(row.parent_folder_id.clone(), "loom_folders")?,
            ))
        })
        .collect::<StorageResult<_>>()?;
    let depth = |id: &str| {
        let mut current = Some(id.to_owned());
        let mut seen = HashSet::new();
        let mut depth = 0_u32;
        while let Some(candidate) = current {
            if !seen.insert(candidate.clone()) {
                break;
            }
            current = parents.get(&candidate).cloned().flatten();
            if current.is_some() {
                depth += 1;
            }
        }
        depth
    };
    let mut folders = rows
        .into_iter()
        .map(folder_to_domain)
        .collect::<StorageResult<Vec<_>>>()?;
    folders.sort_by(|left, right| {
        depth(&left.folder_id)
            .cmp(&depth(&right.folder_id))
            .then_with(|| left.sort_order.is_none().cmp(&right.sort_order.is_none()))
            .then_with(|| left.sort_order.cmp(&right.sort_order))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.folder_id.cmp(&right.folder_id))
    });
    Ok(folders)
}

#[derive(SurrealValue)]
struct FolderUpdateBinding {
    folder: RecordId,
    workspace: RecordId,
    name: Option<String>,
    sibling_key: String,
    set_color: bool,
    color: Option<String>,
    sort_mode: Option<String>,
    set_sort_order: bool,
    sort_order: Option<i64>,
    set_parent: bool,
    parent: Option<RecordId>,
    set_project_ref: bool,
    project_ref: Option<String>,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
    /// MT-151: the folder-tree anchor and the version the cycle walk was decided against.
    reparent: bool,
    anchor: RecordId,
    anchor_key: String,
    graph_kind: String,
    scope_key: String,
    expected_anchor_version: i64,
}

/// Re-parenting decides acyclicity from a Rust-side walk over `list_loom_folders`. MT-151:
/// that decision is bound to the per-workspace `storage_graph_anchors` version read BEFORE
/// the walk and compare-and-set inside the transaction, so a reparent committed after the
/// read fails closed (`HSK-LOOM-FOLDER-TREE-STALE`) and two reparents overlapping in the
/// engine collide on the anchor row at commit; both surface as
/// `Conflict("loom_folder_tree_changed_concurrently")`. Non-reparent updates keep the
/// version they read and never bump it.
pub(crate) async fn update_loom_folder(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    folder_id: &str,
    update: LoomFolderUpdate,
) -> StorageResult<LoomFolder> {
    let current = get_loom_folder(db, workspace_id, folder_id).await?;
    let anchor = folder_tree_anchor(workspace_id);
    let expected_anchor_version = read_graph_anchor_version(db, anchor.clone()).await?;
    let reparent = update.parent_folder_id.is_some();
    if let Some(Some(parent_id)) = update.parent_folder_id.as_ref() {
        if parent_id == folder_id {
            return Err(StorageError::Validation(
                "loom folder cannot be its own parent",
            ));
        }
        get_loom_folder(db, workspace_id, parent_id).await?;
        let folders = list_loom_folders(db, workspace_id).await?;
        let parents: HashMap<_, _> = folders
            .into_iter()
            .map(|folder| (folder.folder_id, folder.parent_folder_id))
            .collect();
        let mut current = Some(parent_id.clone());
        let mut seen = HashSet::new();
        while let Some(candidate) = current {
            if candidate == folder_id {
                return Err(StorageError::Validation(
                    "loom folder move would create a cycle",
                ));
            }
            if !seen.insert(candidate.clone()) {
                return Err(StorageError::Validation(
                    "loom folder hierarchy contains a cycle",
                ));
            }
            current = parents.get(&candidate).cloned().flatten();
        }
        pause_after_decision().await;
    }
    let name = update.name.as_deref().map(str::trim);
    if name.is_some_and(str::is_empty) {
        return Err(StorageError::Validation("loom folder name is required"));
    }
    let target_parent_folder_id = match update.parent_folder_id.as_ref() {
        Some(parent_folder_id) => parent_folder_id.as_deref(),
        None => current.parent_folder_id.as_deref(),
    };
    let sibling_key = loom_folder_sibling_key(
        workspace_id,
        target_parent_folder_id,
        name.unwrap_or(current.name.as_str()),
    );
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_folder",
        folder_id,
        "update",
        json!({}),
        &LoomMutationIdentity::per_call(),
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    // Result-set index 8: BEGIN(0), folder guard(1), receipt read(2), append(3), bind(4),
    // UPDATE-LET(5), sibling UPDATE guard(6), reparent block(7), silent-deny guard returning the
    // updated row(8), COMMIT(9). The RETURN is the last statement before COMMIT because a
    // RETURN inside a transaction skips every later non-COMMIT statement (surrealdb-core 3.2.0
    // dbs/executor.rs skip_remaining).
    let rows = db
        .query_values_at::<FolderRow, _>(
            concat!(
                "BEGIN TRANSACTION; ",
                "IF (SELECT VALUE id FROM $folder WHERE workspace_id = $workspace LIMIT 1)[0] = NONE { THROW 'HSK-LOOM-FOLDER-NOT-FOUND'; }; ",
                loom_ledger_append_sql!(),
                "LET $updated = (UPDATE $folder SET name = $name ?? name, color = IF $set_color { $color } ELSE { color }, sort_mode = $sort_mode ?? sort_mode, sort_order = IF $set_sort_order { $sort_order } ELSE { sort_order }, parent_folder_id = IF $set_parent { $parent } ELSE { parent_folder_id }, project_ref = IF $set_project_ref { $project_ref } ELSE { project_ref }, event_ledger_event_id = $receipt, updated_at = time::now() RETURN AFTER); ",
                "IF array::len($updated) != 1 OR array::len((UPDATE $folder SET sibling_key = $sibling_key RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "IF $reparent { ",
                "LET $anchor_version = (SELECT VALUE version FROM $anchor)[0] ?? 0; ",
                "IF $anchor_version != $expected_anchor_version { THROW 'HSK-LOOM-FOLDER-TREE-STALE'; }; ",
                "IF array::len((UPSERT $anchor SET anchor_key = $anchor_key, graph_kind = $graph_kind, scope_key = $scope_key, version = $anchor_version + 1, updated_at = time::now() RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
                "}; ",
                "IF array::len($updated) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; } ELSE { RETURN $updated; }; ",
                "COMMIT TRANSACTION;"
            ),
            FolderUpdateBinding {
                folder: thing("loom_folders", folder_id),
                workspace: thing("workspaces", workspace_id),
                name: name.map(str::to_owned),
                sibling_key,
                set_color: update.color.is_some(),
                color: update
                    .color
                    .clone()
                    .flatten()
                    .map(|value| value.trim().to_owned()),
                sort_mode: update.sort_mode.map(|mode| mode.as_str().to_owned()),
                set_sort_order: update.sort_order.is_some(),
                sort_order: update.sort_order.flatten().map(i64::from),
                set_parent: update.parent_folder_id.is_some(),
                parent: update
                    .parent_folder_id
                    .clone()
                    .flatten()
                    .map(|id| thing("loom_folders", id)),
                set_project_ref: update.project_ref.is_some(),
                project_ref: update.project_ref.flatten(),
                ledger_key: ledger.idempotency_key.clone(),
                ledger,
                reparent,
                anchor_key: format!("{FOLDER_TREE_GRAPH_KIND}|{workspace_id}"),
                anchor,
                graph_kind: FOLDER_TREE_GRAPH_KIND.to_owned(),
                scope_key: workspace_id.to_owned(),
                expected_anchor_version,
            },
            8,
        )
        .await
        .map_err(folder_tree_err)?;
    rows.into_iter()
        .next()
        .ok_or(StorageError::NotFound("loom_folder"))
        .and_then(folder_to_domain)
}

#[derive(SurrealValue)]
struct FolderDeleteBinding {
    folder: RecordId,
    workspace: RecordId,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
}

pub(crate) async fn delete_loom_folder(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    folder_id: &str,
) -> StorageResult<()> {
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_folder",
        folder_id,
        "delete",
        json!({}),
        &LoomMutationIdentity::per_call(),
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    // Result-set index 6 (COMMIT): BEGIN(0), delete(1), guard(2), receipt read(3), append(4),
    // bind(5), COMMIT(6).
    db.query_values_at::<JsonValue, _>(
        concat!(
            "BEGIN TRANSACTION; ",
            "LET $deleted = (DELETE $folder WHERE workspace_id = $workspace RETURN BEFORE); ",
            "IF array::len($deleted) = 0 { IF (SELECT VALUE id FROM $folder WHERE workspace_id = $workspace)[0] != NONE { THROW 'HSK-403-PROTECTED-RESOURCE'; }; THROW 'HSK-LOOM-FOLDER-NOT-FOUND'; }; ",
            loom_ledger_append_sql!(),
            "COMMIT TRANSACTION;"
        ),
        FolderDeleteBinding {
            folder: thing("loom_folders", folder_id),
            workspace: thing("workspaces", workspace_id),
            ledger_key: ledger.idempotency_key.clone(),
            ledger,
        },
        6,
    )
    .await
    .map_err(guarded_err)?;
    Ok(())
}

#[derive(SurrealValue)]
struct FolderMemberBinding {
    member: RecordId,
    folder: RecordId,
    block: RecordId,
    workspace: RecordId,
    sort_order: Option<i64>,
    ledger: event_ledger::LedgerWrite,
    /// Bare copy of `ledger.idempotency_key` for the index-backed receipt pre-read.
    ledger_key: String,
}

pub(crate) async fn add_block_to_loom_folder(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    folder_id: &str,
    block_id: &str,
    sort_order: Option<i32>,
) -> StorageResult<()> {
    get_loom_folder(db, workspace_id, folder_id).await?;
    get_loom_block(db, workspace_id, block_id).await?;
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_folder",
        folder_id,
        "add_member",
        json!({ "block_id": block_id }),
        &LoomMutationIdentity::per_call(),
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    // Result-set index 5 (COMMIT): BEGIN(0), receipt read(1), append(2), bind(3), UPSERT(4),
    // COMMIT(5).
    db.query_values_at::<JsonValue, _>(
        concat!(
            "BEGIN TRANSACTION; ",
            loom_ledger_append_sql!(),
            "IF array::len((UPSERT $member SET folder_id = $folder, block_id = $block, workspace_id = $workspace, sort_order = $sort_order, event_ledger_event_id = $receipt RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
            "COMMIT TRANSACTION;"
        ),
        FolderMemberBinding {
            member: thing(FOLDER_MEMBERS_TABLE, folder_member_id(folder_id, block_id)),
            folder: thing("loom_folders", folder_id),
            block: thing(BLOCKS_TABLE, block_id),
            workspace: thing("workspaces", workspace_id),
            sort_order: sort_order.map(i64::from),
            ledger_key: ledger.idempotency_key.clone(),
            ledger,
        },
        5,
    )
    .await
    .map_err(map_err)?;
    Ok(())
}

pub(crate) async fn remove_block_from_loom_folder(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    folder_id: &str,
    block_id: &str,
) -> StorageResult<()> {
    let event = build_loom_mutation_event(
        workspace_id,
        "loom_folder",
        folder_id,
        "remove_member",
        json!({ "block_id": block_id }),
        &LoomMutationIdentity::per_call(),
    )?;
    let (_, ledger) = event_ledger::prepare_event(event)?;
    // Result-set index 3 (COMMIT): BEGIN(0), delete(1), receipt-if-deleted block(2), COMMIT(3).
    db.query_values_at::<JsonValue, _>(
        concat!(
            "BEGIN TRANSACTION; ",
            "LET $deleted = (DELETE loom_folder_members WHERE workspace_id = $workspace AND folder_id = $folder AND block_id = $block RETURN BEFORE); ",
            "IF array::len($deleted) > 0 { ",
            loom_ledger_append_sql!(),
            "} ELSE IF (SELECT VALUE id FROM loom_folder_members WHERE workspace_id = $workspace AND folder_id = $folder AND block_id = $block LIMIT 1)[0] != NONE { THROW 'HSK-403-PROTECTED-RESOURCE'; }; ",
            "COMMIT TRANSACTION;"
        ),
        FolderMemberBinding {
            member: thing(FOLDER_MEMBERS_TABLE, folder_member_id(folder_id, block_id)),
            folder: thing("loom_folders", folder_id),
            block: thing(BLOCKS_TABLE, block_id),
            workspace: thing("workspaces", workspace_id),
            sort_order: None,
            ledger_key: ledger.idempotency_key.clone(),
            ledger,
        },
        3,
    )
    .await
    .map_err(map_err)?;
    Ok(())
}

#[derive(SurrealValue)]
struct FolderMemberRow {
    block_id: RecordId,
    sort_order: Option<i64>,
}

pub(crate) async fn list_loom_folder_blocks(
    db: &SurrealDataContext<'_>,
    workspace_id: &str,
    folder_id: &str,
    limit: u32,
    offset: u32,
) -> StorageResult<Vec<LoomBlock>> {
    let folder = get_loom_folder(db, workspace_id, folder_id).await?;
    let members = db
        .query_values::<FolderMemberRow, _>(
            "SELECT block_id, sort_order FROM loom_folder_members WHERE workspace_id = $workspace AND folder_id = $record;",
            WorkspaceRecordBinding {
                workspace: thing("workspaces", workspace_id),
                record: thing("loom_folders", folder_id),
            },
        )
        .await
        .map_err(map_err)?;
    let order_by_block: HashMap<String, _> = members
        .into_iter()
        .map(|member| {
            Ok((
                record_key(member.block_id, BLOCKS_TABLE)?,
                member.sort_order,
            ))
        })
        .collect::<StorageResult<_>>()?;
    let mut blocks =
        read_blocks(db, workspace_id, order_by_block.keys().cloned().collect()).await?;
    blocks.sort_by(|left, right| match folder.sort_mode {
        LoomFolderSortMode::NameAsc => left
            .title
            .as_deref()
            .unwrap_or_default()
            .cmp(right.title.as_deref().unwrap_or_default())
            .then_with(|| left.block_id.cmp(&right.block_id)),
        LoomFolderSortMode::NameDesc => right
            .title
            .as_deref()
            .unwrap_or_default()
            .cmp(left.title.as_deref().unwrap_or_default())
            .then_with(|| left.block_id.cmp(&right.block_id)),
        LoomFolderSortMode::CreatedDesc => right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.block_id.cmp(&right.block_id)),
        LoomFolderSortMode::UpdatedDesc => right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.block_id.cmp(&right.block_id)),
        LoomFolderSortMode::Manual => {
            let left_order = order_by_block[&left.block_id];
            let right_order = order_by_block[&right.block_id];
            left_order
                .is_none()
                .cmp(&right_order.is_none())
                .then_with(|| left_order.cmp(&right_order))
                .then_with(|| right.updated_at.cmp(&left.updated_at))
                .then_with(|| left.block_id.cmp(&right.block_id))
        }
    });
    Ok(blocks
        .into_iter()
        .skip(offset as usize)
        .take(limit.clamp(1, 500) as usize)
        .collect())
}

#[cfg(any(test, feature = "surreal-test-support"))]
#[derive(SurrealValue)]
struct TestMetricBindings {
    workspace: RecordId,
    record: RecordId,
    mention_count: i64,
    tag_count: i64,
    backlink_count: i64,
}

#[cfg(any(test, feature = "surreal-test-support"))]
#[derive(SurrealValue)]
struct TestWorkspaceBinding {
    workspace: RecordId,
}

#[cfg(any(test, feature = "surreal-test-support"))]
pub(crate) async fn test_overwrite_loom_block_metrics(
    storage: &super::SurrealStorage,
    workspace_id: &str,
    block_id: &str,
    mention_count: i64,
    tag_count: i64,
    backlink_count: i64,
) -> StorageResult<()> {
    if mention_count < 0 || tag_count < 0 || backlink_count < 0 {
        return Err(StorageError::Validation(
            "loom test metrics must be non-negative",
        ));
    }
    let workspace_id = workspace_id.to_owned();
    let block_id = block_id.to_owned();
    storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .execute_returning(
                        "UPDATE $record SET mention_count = $mention_count, tag_count = $tag_count, backlink_count = $backlink_count WHERE workspace_id = $workspace RETURN AFTER;",
                        TestMetricBindings {
                            workspace: thing("workspaces", workspace_id),
                            record: thing(BLOCKS_TABLE, block_id),
                            mention_count,
                            tag_count,
                            backlink_count,
                        },
                    )
                    .await
                    .map(|_| ())
            })
        })
        .await
        .map_err(map_err)
}

#[cfg(any(test, feature = "surreal-test-support"))]
pub(crate) async fn test_zero_workspace_loom_metrics(
    storage: &super::SurrealStorage,
    workspace_id: &str,
) -> StorageResult<()> {
    let workspace_id = workspace_id.to_owned();
    storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .execute_returning(
                        "UPDATE loom_blocks SET mention_count = 0, tag_count = 0, backlink_count = 0 WHERE workspace_id = $workspace RETURN AFTER;",
                        TestWorkspaceBinding {
                            workspace: thing("workspaces", workspace_id),
                        },
                    )
                    .await
                    .map(|_| ())
            })
        })
        .await
        .map_err(map_err)
}

#[cfg(any(test, feature = "test-utils", feature = "surreal-test-support"))]
#[derive(SurrealValue)]
struct PerfFixtureBlock {
    record: RecordId,
    block_id: String,
    title: String,
    edit_event_id: String,
}

#[cfg(any(test, feature = "test-utils", feature = "surreal-test-support"))]
#[derive(SurrealValue)]
struct PerfFixtureEdge {
    record: RecordId,
    edge_id: String,
    source: RecordId,
    target: RecordId,
    edit_event_id: String,
}

#[cfg(any(test, feature = "test-utils", feature = "surreal-test-support"))]
#[derive(SurrealValue)]
struct PerfFixtureBindings {
    workspace: RecordId,
    blocks: Vec<PerfFixtureBlock>,
    edges: Vec<PerfFixtureEdge>,
    now: Datetime,
}

#[cfg(any(test, feature = "test-utils", feature = "surreal-test-support"))]
pub(crate) async fn test_insert_loom_traversal_perf_fixture(
    storage: &super::SurrealStorage,
    workspace_id: &str,
    total_blocks: usize,
) -> StorageResult<String> {
    if total_blocks == 0 {
        return Err(StorageError::Validation(
            "loom traversal perf fixture requires at least one block",
        ));
    }
    let start_block_id = "perf-block-00000".to_owned();
    let blocks = (0..total_blocks)
        .map(|index| {
            let block_id = format!("perf-block-{index:05}");
            PerfFixtureBlock {
                record: thing(BLOCKS_TABLE, block_id.clone()),
                block_id,
                title: format!("Perf Block {index}"),
                edit_event_id: Uuid::now_v7().to_string(),
            }
        })
        .collect::<Vec<_>>();
    let edges = (1..total_blocks)
        .map(|index| {
            let edge_id = format!("perf-edge-{index:05}");
            PerfFixtureEdge {
                record: thing(EDGES_TABLE, edge_id.clone()),
                edge_id,
                source: thing(BLOCKS_TABLE, format!("perf-block-{:05}", index - 1)),
                target: thing(BLOCKS_TABLE, format!("perf-block-{index:05}")),
                edit_event_id: Uuid::now_v7().to_string(),
            }
        })
        .collect::<Vec<_>>();
    let bindings = PerfFixtureBindings {
        workspace: thing("workspaces", workspace_id.to_owned()),
        blocks,
        edges,
        now: Datetime::from(Utc::now()),
    };
    storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .execute_returning(
                        "BEGIN TRANSACTION; \
                         IF record::exists($workspace) = false { THROW 'HSK-LOOM-WORKSPACE-MISSING'; }; \
                         FOR $block IN $blocks { \
                           CREATE $block.record SET block_id = $block.block_id, workspace_id = $workspace, \
                             content_type = 'note', title = $block.title, pinned = false, favorite = false, \
                             edit_event_id = $block.edit_event_id, last_actor_kind = 'SYSTEM', \
                             created_at = $now, updated_at = $now, backlink_count = 0, mention_count = 0, \
                             tag_count = 0, derived_json = {}, preview_status = 'none'; \
                         }; \
                         FOR $edge IN $edges { \
                           CREATE $edge.record SET edge_id = $edge.edge_id, workspace_id = $workspace, \
                             source_block_id = $edge.source, target_block_id = $edge.target, \
                             edge_type = 'mention', created_by = 'user', edit_event_id = $edge.edit_event_id, \
                             last_actor_kind = 'SYSTEM', created_at = $now; \
                         }; \
                         COMMIT TRANSACTION;",
                        bindings,
                    )
                    .await
                    .map(|_| ())
            })
        })
        .await
        .map_err(|error| {
            if error.to_string().contains("HSK-LOOM-WORKSPACE-MISSING") {
                StorageError::NotFound("workspace")
            } else {
                map_err(error)
            }
        })?;
    Ok(start_block_id)
}

/// The words of a note as a person reads them: text runs of a block are joined, so that formatting does
/// not split a word, each block is a line, and links and code count with what they show. No key or node
/// name of the stored JSON is in it.
fn note_plain_text(content: &JsonValue) -> String {
    fn push(out: &mut String, value: &str) {
        out.push(' ');
        out.push_str(value);
        out.push(' ');
    }
    fn walk(node: &JsonValue, out: &mut String, depth: usize) {
        if depth > 64 {
            return;
        }
        if let Some(text) = node.get("text").and_then(JsonValue::as_str) {
            out.push_str(text);
        }
        for key in ["code", "label", "refValue"] {
            if let Some(value) = node.get("attrs").and_then(|attrs| attrs.get(key)).and_then(JsonValue::as_str) {
                push(out, value);
            }
        }
        for mark in node.get("marks").and_then(JsonValue::as_array).into_iter().flatten() {
            if let Some(href) = mark.pointer("/attrs/href").and_then(JsonValue::as_str) {
                push(out, href);
            }
        }
        if let Some(children) = node.get("content").and_then(JsonValue::as_array) {
            for child in children {
                walk(child, out, depth + 1);
            }
            out.push('\n');
        } else if node.get("type").and_then(JsonValue::as_str) == Some("hardBreak") {
            out.push('\n');
        }
    }
    let mut out = String::new();
    walk(content, &mut out, 0);
    out
}

/// The excerpt of a search result: the first line that has a searched word, from a little before it, so
/// that the result shows the place. The start of the text when only a name matched.
fn loom_search_excerpt_at(text: &str, query: &str, filters: &LoomSearchFilters) -> String {
    let pattern = if filters.is_regex {
        query.to_owned()
    } else {
        query.split_whitespace().map(regex::escape).collect::<Vec<_>>().join("|")
    };
    let pattern = if filters.case_sensitive { pattern } else { format!("(?i:{pattern})") };
    let place = Regex::new(&pattern)
        .ok()
        .filter(|_| !query.trim().is_empty())
        .and_then(|regex| text.lines().find_map(|line| regex.find(line).map(|found| (line, found.start()))));
    let Some((line, at)) = place else {
        return loom_search_excerpt(text);
    };
    let before = line[..at].chars().count();
    if before <= 40 {
        return loom_search_excerpt(line);
    }
    let cut: String = line.chars().skip(before - 40).collect();
    format!("\u{2026}{}", loom_search_excerpt(&cut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_is_found_by_its_name_in_notes_and_on_cards() {
        let note = json!({"type": "doc", "content": [{"type": "paragraph", "content": [
            {"type": "hsLink", "attrs": {"refKind": "tag", "refValue": "rust/async", "label": "#Rust/async"}}]}]});
        assert!(note_has_tag(&note, &[tag_name("#Rust")]));
        assert!(!note_has_tag(&note, &[tag_name("rus")]));
        let hubs = [("hub-1".to_owned(), "#Rust".to_owned()), ("hub-2".to_owned(), "rustic".to_owned())];
        assert_eq!(tag_hub_ids(&["rust".to_owned()], &hubs), ["hub-1"]);
    }

    #[test]
    fn a_whole_word_pattern_does_not_find_part_of_a_word() {
        let filters = LoomSearchFilters { is_regex: true, whole_word: true, ..Default::default() };
        let matcher = text_matcher("ca.", &filters).expect("matcher");
        assert!(matcher("the cat sleeps"));
        assert!(!matcher("category"));
    }

    #[test]
    fn a_note_is_searched_by_its_words_and_shows_where() {
        let note = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "x ".repeat(200)}]},
            {"type": "paragraph", "content": [
                {"type": "text", "text": "The ket"},
                {"type": "text", "text": "tle boils", "marks": [{"type": "bold"}]}]}]});
        let text = note_plain_text(&note);
        assert!(!text.contains("paragraph"), "the stored form is not searched");
        assert_eq!(loom_search_excerpt_at(&text, "KETTLE", &LoomSearchFilters::default()), "The kettle boils");
    }

    #[test]
    fn loom_folder_sibling_key_is_injective_for_legal_adversarial_components() {
        let root = loom_folder_sibling_key("workspace|one", None, " Name|A ");
        let parent_named_root = loom_folder_sibling_key("workspace|one", Some("root"), "Name|A");
        let shifted_boundaries = loom_folder_sibling_key("workspace", Some("one|root"), "Name|A");
        let empty_parent = loom_folder_sibling_key("workspace|one", Some(""), "Name|A");

        assert_ne!(root, parent_named_root);
        assert_ne!(parent_named_root, shifted_boundaries);
        assert_ne!(root, shifted_boundaries);
        assert_ne!(root, empty_parent);
        assert_eq!(
            root,
            loom_folder_sibling_key("workspace|one", None, "Name|A"),
            "name trimming is the only normalization"
        );
        assert!(root.starts_with("v1|"));
    }

    #[test]
    fn whole_word_match_preserves_internal_punctuation() {
        let filters = LoomSearchFilters {
            whole_word: true,
            ..Default::default()
        };
        let matcher = text_matcher("MT029_FIND_mt029-123-abc", &filters)
            .expect("whole-word matcher compiles");
        assert!(matcher("MT029_FIND_mt029-123-abc"));
        assert!(matcher("before MT029_FIND_mt029-123-abc after"));
        assert!(!matcher("xMT029_FIND_mt029-123-abc"));
        assert!(!matcher("MT029_FIND_mt029-123-abcx"));
    }
    use crate::storage::surreal::{SurrealStorage, SurrealStorageConfig};
    use crate::storage::WriteActorKind;

    #[derive(SurrealValue)]
    struct ArtifactFaultBindings {}

    #[derive(SurrealValue)]
    struct ArtifactEventState {
        state: String,
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loom_artifact_ready_event_failure_rolls_back_binding_and_retries() {
        use crate::loom_fs::{loom_asset_blob_path, migrate_loom_asset, read_loom_asset_bytes};
        use crate::storage::surreal::SurrealDatabase;
        use crate::storage::{artifacts, Database, WriteContext};
        let temp = tempfile::tempdir().unwrap();
        let (_, store) = open_store(&temp).await;
        super::super::schema::bootstrap_schema(&store)
            .await
            .expect("bootstrap production schema");
        let root = tempfile::tempdir().unwrap();
        let workspace = Uuid::now_v7().to_string();
        seed_workspace(&store, &workspace).await;
        let db = SurrealDatabase::new(store.clone());
        let ctx = WriteContext::human(None);
        let bytes = b"mt068-atomic-ready-publication";
        let mut input = new_asset(&workspace, &artifacts::sha256_hex(bytes));
        input.size_bytes = bytes.len() as i64;
        input.kind = "original".to_owned();
        let asset = db.create_asset(&ctx, input).await.unwrap();
        let source =
            loom_asset_blob_path(root.path(), &workspace, &asset.kind, &asset.content_hash);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, bytes).unwrap();
        let reserved = db
            .reserve_loom_artifact_binding(&ctx, &asset, None)
            .await
            .unwrap();
        store.with_data_operation(|db| Box::pin(async move {
            db.execute_returning("DEFINE EVENT mt068_reject_ready ON TABLE assets WHEN $event = 'UPDATE' AND $after.artifact_binding_state = 'ready' THEN { THROW 'mt068_ready_update_rejected'; };", ArtifactFaultBindings {}).await.map(|_| ())
        })).await.unwrap();
        let error = migrate_loom_asset(&db, &ctx, root.path(), &asset, None)
            .await
            .expect_err("late Ready update must roll back its earlier ledger CREATE");
        assert!(
            error.to_string().contains("mt068_ready_update_rejected"),
            "actual late failure: {error}"
        );
        assert_eq!(
            db.get_loom_artifact_binding(&workspace, &asset.asset_id)
                .await
                .unwrap(),
            Some(reserved.clone())
        );
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        let manifest = artifacts::read_artifact_manifest(
            root.path(),
            artifacts::ArtifactLayer::L1,
            reserved.artifact_id,
        )
        .unwrap();
        assert_eq!(
            artifacts::read_file_artifact_with_manifest(root.path(), &manifest).unwrap(),
            bytes
        );
        async fn states(store: &SurrealStorage) -> Vec<String> {
            let mut values = store.with_data_operation(|db| Box::pin(async move {
                db.query_values::<ArtifactEventState, _>("SELECT payload.state AS state FROM kernel_event_ledger WHERE aggregate_type = 'loom_asset';", ArtifactFaultBindings {}).await
            })).await.unwrap().into_iter().map(|row| row.state).collect::<Vec<_>>();
            values.sort();
            values
        }
        assert_eq!(states(&store).await, vec!["reserved"]);
        store
            .with_data_operation(|db| {
                Box::pin(async move {
                    db.execute_returning(
                        "REMOVE EVENT mt068_reject_ready ON TABLE assets;",
                        ArtifactFaultBindings {},
                    )
                    .await
                    .map(|_| ())
                })
            })
            .await
            .unwrap();
        assert_eq!(
            migrate_loom_asset(&db, &ctx, root.path(), &asset, None)
                .await
                .unwrap(),
            bytes
        );
        let ready = db
            .get_loom_artifact_binding(&workspace, &asset.asset_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.artifact_id, reserved.artifact_id);
        assert_eq!(ready.state, LoomArtifactBindingState::Ready);
        assert_eq!(states(&store).await, vec!["ready", "reserved"]);
        assert!(
            !source.exists(),
            "legacy retires only after successful canonical reread"
        );
        assert_eq!(
            read_loom_asset_bytes(&db, &ctx, root.path(), &asset)
                .await
                .unwrap(),
            bytes
        );
        assert_eq!(states(&store).await, vec!["ready", "reserved"]);
        store.shutdown().await.unwrap();
    }

    #[derive(SurrealValue)]
    struct WorkspaceSeed {
        name: String,
    }

    #[derive(SurrealValue)]
    struct RecordBinding {
        record: RecordId,
    }

    #[derive(SurrealValue)]
    struct SearchProjectionRow {
        search_text: String,
    }

    #[derive(SurrealValue)]
    struct MutationIdentityProofRow {
        event_id: String,
        event_sequence: i64,
        payload: JsonValue,
    }

    #[derive(SurrealValue)]
    struct BlockEventLinkProofRow {
        event_ledger_event_id: RecordId,
    }

    #[derive(SurrealValue)]
    struct KnowledgeEntitySearchSeed {
        entity_id: String,
        workspace_id: RecordId,
        entity_kind: String,
        entity_key: String,
        display_name: String,
        detection_provenance: JsonValue,
    }

    #[derive(SurrealValue)]
    struct RichDocumentSearchSeed {
        rich_document_id: String,
        workspace_id: RecordId,
        title: String,
        schema_version: String,
        content_json: JsonValue,
        content_sha256: String,
    }

    #[derive(SurrealValue)]
    struct UserManualSearchSeed {
        page_id: String,
        slug: String,
        title: String,
        page_kind: String,
        body: JsonValue,
        content_hash: String,
        manual_version: String,
    }

    #[derive(SurrealValue)]
    struct WikiPageSearchSeed {
        projection_id: String,
        workspace_id: RecordId,
        projection_kind: String,
        title: String,
        rendered_content: String,
        staleness_hash: String,
    }

    fn metadata(resource_id: &str, timestamp: DateTime<Utc>) -> MutationMetadata {
        MutationMetadata {
            actor_kind: WriteActorKind::System,
            actor_id: Some("loom-store-test".to_owned()),
            job_id: None,
            workflow_id: None,
            edit_event_id: Uuid::now_v7(),
            resource_id: resource_id.to_owned(),
            timestamp,
        }
    }

    async fn open_store(temp: &tempfile::TempDir) -> (SurrealStorageConfig, SurrealStorage) {
        let config = SurrealStorageConfig::for_data_dir(temp.path())
            .expect("configure real embedded Surreal store");
        let store = SurrealStorage::open(config.clone())
            .await
            .expect("open real embedded Surreal store");
        (config, store)
    }

    async fn seed_workspace(store: &SurrealStorage, workspace_id: &str) {
        let workspace_id = workspace_id.to_owned();
        store
            .with_data_operation(move |db| {
                Box::pin(async move {
                    let _: Option<surrealdb::types::Value> = db
                        .upsert_one(
                            "workspaces",
                            &workspace_id,
                            WorkspaceSeed {
                                name: "Loom test workspace".to_owned(),
                            },
                        )
                        .await?;
                    Ok(())
                })
            })
            .await
            .expect("seed workspace");
    }

    fn new_asset(workspace_id: &str, content_hash: &str) -> NewAsset {
        NewAsset {
            workspace_id: workspace_id.to_owned(),
            kind: "image".to_owned(),
            mime: "image/png".to_owned(),
            original_filename: Some(format!("{content_hash}.png")),
            content_hash: content_hash.to_owned(),
            size_bytes: 64,
            width: Some(8),
            height: Some(8),
            classification: "low".to_owned(),
            exportable: true,
            is_proxy_of: None,
            proxy_asset_id: None,
        }
    }

    fn new_block(workspace_id: &str, block_id: &str, title: &str) -> NewLoomBlock {
        let mut derived = LoomBlockDerived::default();
        derived.full_text_index = Some(format!("shared searchable text for {title}"));
        NewLoomBlock {
            block_id: Some(block_id.to_owned()),
            workspace_id: workspace_id.to_owned(),
            content_type: LoomBlockContentType::Note,
            document_id: None,
            asset_id: None,
            title: Some(title.to_owned()),
            original_filename: None,
            content_hash: Some(format!("hash-{block_id}")),
            pinned: false,
            journal_date: None,
            imported_at: None,
            derived,
        }
    }

    async fn create_test_asset(
        store: &SurrealStorage,
        workspace_id: &str,
        asset_id: &str,
        content_hash: &str,
    ) {
        let asset_id = asset_id.to_owned();
        let asset = new_asset(workspace_id, content_hash);
        let write_metadata = metadata(&asset_id, Utc::now());
        store
            .with_storage_operation(move |db| {
                Box::pin(async move { create_asset(&db, asset_id, asset, write_metadata).await })
            })
            .await
            .expect("asset lifecycle operation")
            .expect("create asset");
    }

    async fn create_test_block(
        store: &SurrealStorage,
        workspace_id: &str,
        block_id: &str,
        title: &str,
        timestamp: DateTime<Utc>,
    ) -> LoomBlock {
        let block = new_block(workspace_id, block_id, title);
        let write_metadata = metadata(block_id, timestamp);
        store
            .with_storage_operation(move |db| {
                Box::pin(async move { create_loom_block(&db, block, write_metadata).await })
            })
            .await
            .expect("block lifecycle operation")
            .expect("create block")
    }

    #[tokio::test]
    async fn concurrent_pin_removals_return_their_exact_committed_event_identity() {
        let temp = tempfile::tempdir().expect("create temporary data root");
        let (_, store) = open_store(&temp).await;
        super::super::schema::bootstrap_loom_receipt_test_schema(&store)
            .await
            .expect("bootstrap production Loom receipt schema");
        let workspace_id = "loom-pin-receipt-workspace";
        let block_id = "concurrent-pin";
        seed_workspace(&store, workspace_id).await;
        create_test_block(&store, workspace_id, block_id, "Concurrent pin", Utc::now()).await;

        let seed_workspace_id = workspace_id.to_owned();
        let seed_block_id = block_id.to_owned();
        store
            .with_storage_operation(move |db| {
                Box::pin(async move {
                    update_loom_block(
                        &db,
                        &seed_workspace_id,
                        &seed_block_id,
                        LoomBlockUpdate {
                            pinned: Some(true),
                            pin_order: Some(0),
                            ..LoomBlockUpdate::default()
                        },
                        metadata(&seed_block_id, Utc::now()),
                    )
                    .await
                })
            })
            .await
            .expect("seed pin lifecycle")
            .expect("seed pinned block");

        // MT-152: same-record writers are shaped by the `SurrealDatabase` keyed registry
        // (`Record(loom_blocks, block_id)`) with the bounded retry, no longer by a mutex inside
        // this module, so the racers go through the product entry point.
        let database = crate::storage::surreal::SurrealDatabase::new(store.clone());
        let remove = |database: crate::storage::surreal::SurrealDatabase, actor: &'static str| {
            let workspace_id = workspace_id.to_owned();
            let block_id = block_id.to_owned();
            async move {
                crate::storage::Database::remove_loom_block_pin(
                    &database,
                    &crate::storage::WriteContext::system(Some(actor.to_owned())),
                    &workspace_id,
                    &block_id,
                )
                .await
                .expect("remove pin")
            }
        };
        let (first, second) = tokio::join!(
            remove(database.clone(), "concurrent-removal-a"),
            remove(database.clone(), "concurrent-removal-b")
        );

        assert_ne!(first.event.event_id, second.event.event_id);
        assert_ne!(first.event.event_sequence, second.event.event_sequence);
        assert!(!first.block.pinned && first.block.pin_order.is_none());
        assert!(!second.block.pinned && second.block.pin_order.is_none());

        for receipt in [&first, &second] {
            let row = store
                .with_data_operation({
                    let event_id = receipt.event.event_id.clone();
                    move |db| {
                        Box::pin(async move {
                            db.query_first::<MutationIdentityProofRow, _>(
                                "SELECT event_id, event_sequence, payload FROM $record;",
                                RecordBinding {
                                    record: thing("kernel_event_ledger", event_id),
                                },
                            )
                            .await
                        })
                    }
                })
                .await
                .expect("read exact receipt event")
                .expect("receipt event exists");
            assert_eq!(row.event_id, receipt.event.event_id);
            assert_eq!(row.event_sequence, receipt.event.event_sequence);
            assert_eq!(row.payload["operation"], "pin_removed");
            assert_eq!(row.payload["block_id"], block_id);
        }

        let final_receipt = [&first, &second]
            .into_iter()
            .max_by_key(|receipt| receipt.event.event_sequence)
            .expect("one final pin-removal receipt");
        let final_block_link = store
            .with_data_operation({
                let block_id = block_id.to_owned();
                move |db| {
                    Box::pin(async move {
                        db.query_first::<BlockEventLinkProofRow, _>(
                            "SELECT event_ledger_event_id FROM $record;",
                            RecordBinding {
                                record: thing(BLOCKS_TABLE, block_id),
                            },
                        )
                        .await
                    })
                }
            })
            .await
            .expect("read final block EventLedger link")
            .expect("final block exists");
        assert_eq!(
            record_key(
                final_block_link.event_ledger_event_id,
                "kernel_event_ledger"
            )
            .expect("block links the EventLedger table"),
            final_receipt.event.event_id,
            "the final block revision must link the exact last committed removal receipt"
        );

        store.shutdown().await.expect("close embedded store");
    }

    #[tokio::test]
    async fn collection_replacement_is_atomic_and_survives_close_reopen() {
        let temp = tempfile::tempdir().expect("create temporary data root");
        let (config, store) = open_store(&temp).await;
        // MT-150: block/collection/edge mutations read and append `kernel_event_ledger`
        // inside their transaction, so the production schema must exist (as it always
        // does at runtime). MT-141 V2 carried lib debt: this test opened a schemaless store.
        super::super::schema::bootstrap_schema(&store)
            .await
            .expect("bootstrap production schema");
        let workspace_id = "loom-collection-workspace";
        seed_workspace(&store, workspace_id).await;
        create_test_asset(&store, workspace_id, "asset-a", "hash-a").await;
        create_test_asset(&store, workspace_id, "asset-b", "hash-b").await;
        create_test_asset(&store, workspace_id, "asset-c", "hash-c").await;

        let collection_id = "collection-1".to_owned();
        let collection_metadata = metadata(&collection_id, Utc::now());
        let workspace = workspace_id.to_owned();
        let persisted_id = collection_id.clone();
        store
            .with_storage_operation(move |db| {
                Box::pin(async move {
                    create_loom_collection(
                        &db,
                        persisted_id,
                        &workspace,
                        Some("Ordered assets".to_owned()),
                        collection_metadata,
                    )
                    .await
                })
            })
            .await
            .expect("collection lifecycle operation")
            .expect("create collection");

        let workspace = workspace_id.to_owned();
        let collection = collection_id.clone();
        store
            .with_storage_operation(move |db| {
                Box::pin(async move {
                    set_loom_collection_order(
                        &db,
                        &workspace,
                        &collection,
                        &["asset-a".to_owned(), "asset-b".to_owned()],
                    )
                    .await
                })
            })
            .await
            .expect("collection replacement lifecycle")
            .expect("initial collection order");

        // The missing asset violates the record-link assertion after the old
        // members were deleted. The surrounding transaction must restore the
        // prior member set instead of committing an empty/partial collection.
        let workspace = workspace_id.to_owned();
        let collection = collection_id.clone();
        let failed = store
            .with_storage_operation(move |db| {
                Box::pin(async move {
                    set_loom_collection_order(
                        &db,
                        &workspace,
                        &collection,
                        &["asset-c".to_owned(), "missing-asset".to_owned()],
                    )
                    .await
                })
            })
            .await
            .expect("failed collection replacement lifecycle");
        assert!(failed.is_err(), "missing asset must abort the transaction");

        let workspace = workspace_id.to_owned();
        let collection = collection_id.clone();
        let unchanged = store
            .with_storage_operation(move |db| {
                Box::pin(async move { get_loom_collection(&db, &workspace, &collection).await })
            })
            .await
            .expect("read collection lifecycle")
            .expect("read collection after rollback");
        assert_eq!(
            unchanged
                .members
                .iter()
                .map(|member| (member.asset_id.as_str(), member.position))
                .collect::<Vec<_>>(),
            vec![("asset-a", 0), ("asset-b", 1)]
        );

        let workspace = workspace_id.to_owned();
        let collection = collection_id.clone();
        store
            .with_storage_operation(move |db| {
                Box::pin(async move {
                    set_loom_collection_order(
                        &db,
                        &workspace,
                        &collection,
                        &["asset-c".to_owned(), "asset-a".to_owned()],
                    )
                    .await
                })
            })
            .await
            .expect("final collection replacement lifecycle")
            .expect("replace collection order");

        store.shutdown().await.expect("close embedded store");
        drop(store);
        let reopened = SurrealStorage::open(config)
            .await
            .expect("reopen the same embedded store");
        let workspace = workspace_id.to_owned();
        let collection = collection_id.clone();
        let durable = reopened
            .with_storage_operation(move |db| {
                Box::pin(async move { get_loom_collection(&db, &workspace, &collection).await })
            })
            .await
            .expect("reopened collection lifecycle")
            .expect("read durable collection");
        assert_eq!(
            durable
                .members
                .iter()
                .map(|member| (member.asset_id.as_str(), member.position))
                .collect::<Vec<_>>(),
            vec![("asset-c", 0), ("asset-a", 1)]
        );
        reopened.shutdown().await.expect("close reopened store");
    }

    #[tokio::test]
    async fn block_search_projection_update_and_view_ordering_use_real_store() {
        let temp = tempfile::tempdir().expect("create temporary data root");
        let (_, store) = open_store(&temp).await;
        // MT-150: block/collection/edge mutations read and append `kernel_event_ledger`
        // inside their transaction, so the production schema must exist (as it always
        // does at runtime). MT-141 V2 carried lib debt: this test opened a schemaless store.
        super::super::schema::bootstrap_schema(&store)
            .await
            .expect("bootstrap production schema");
        let workspace_id = "loom-search-workspace";
        seed_workspace(&store, workspace_id).await;
        let base = Utc::now();
        create_test_block(&store, workspace_id, "block-a", "Alpha", base).await;
        create_test_block(
            &store,
            workspace_id,
            "block-b",
            "Beta",
            base + chrono::Duration::seconds(1),
        )
        .await;
        create_test_block(
            &store,
            workspace_id,
            "block-c",
            "Gamma",
            base + chrono::Duration::seconds(2),
        )
        .await;

        for (block_id, pin_order, favorite, title, seconds) in [
            ("block-a", 1, false, "Alpha renamed", 3),
            ("block-b", 0, true, "Beta renamed", 4),
        ] {
            let workspace = workspace_id.to_owned();
            let block = block_id.to_owned();
            let update = LoomBlockUpdate {
                title: Some(title.to_owned()),
                pinned: Some(true),
                favorite: Some(favorite),
                pin_order: Some(pin_order),
                ..LoomBlockUpdate::default()
            };
            let write_metadata = metadata(block_id, base + chrono::Duration::seconds(seconds));
            store
                .with_storage_operation(move |db| {
                    Box::pin(async move {
                        update_loom_block(&db, &workspace, &block, update, write_metadata).await
                    })
                })
                .await
                .expect("block update lifecycle")
                .expect("update block");
        }

        let projection = store
            .with_data_operation(|db| {
                Box::pin(async move {
                    db.query_first::<SearchProjectionRow, _>(
                        "SELECT search_text FROM $record;",
                        RecordBinding {
                            record: thing("loom_block_search_index", "block-a"),
                        },
                    )
                    .await
                })
            })
            .await
            .expect("read real search projection")
            .expect("search projection exists");
        assert!(projection.search_text.contains("Alpha renamed"));

        let pins = query_loom_view(
            &store,
            workspace_id,
            LoomViewType::Pins,
            LoomViewFilters::default(),
            10,
            0,
        )
        .await
        .expect("query pins view");
        let LoomViewResponse::Pins { blocks } = pins else {
            panic!("pins query returned a different view variant");
        };
        assert_eq!(
            blocks
                .iter()
                .map(|block| block.block_id.as_str())
                .collect::<Vec<_>>(),
            vec!["block-b", "block-a"]
        );

        let workspace = workspace_id.to_owned();
        let search = search_loom_blocks(
            &store,
            &workspace,
            "shared searchable",
            LoomSearchFilters::default(),
            10,
            0,
        )
        .await
        .expect("search blocks")
        .results;
        assert_eq!(search.len(), 3);
        assert_eq!(search[0].block.block_id, "block-b");
        store.shutdown().await.expect("close embedded store");
    }

    #[test]
    fn a_long_text_matches_by_the_word_and_a_name_also_by_its_letters() {
        let manual = "The main schema file is storage/surreal/schema.surql; look there before a link is made.";
        let matcher = text_matcher("milk", &LoomSearchFilters::default()).expect("matcher");
        let score = |names: &[&str], texts: &[&str]| loom_graph_match_score(matcher.as_ref(), Some("milk"), names, texts);
        assert_eq!(score(&["Database schema"], &[manual]), None);
        assert!(score(&["Shopping"], &["Buy milk"]).is_some_and(|score| score >= LOOM_WORD_MATCH_SCORE));
        assert!(score(&["Mielke"], &[]).is_some_and(|score| score < LOOM_WORD_MATCH_SCORE));
    }

    #[tokio::test]
    async fn graph_search_covers_every_declared_source_kind() {
        let temp = tempfile::tempdir().expect("create temporary data root");
        let (_, store) = open_store(&temp).await;
        // MT-150: block/collection/edge mutations read and append `kernel_event_ledger`
        // inside their transaction, so the production schema must exist (as it always
        // does at runtime). MT-141 V2 carried lib debt: this test opened a schemaless store.
        super::super::schema::bootstrap_schema(&store)
            .await
            .expect("bootstrap production schema");
        let workspace_id = "loom-cross-source-workspace";
        seed_workspace(&store, workspace_id).await;
        let base = Utc::now();

        for (index, (block_id, title, content_type)) in [
            (
                "cross-block",
                "cross-source-needle block",
                LoomBlockContentType::Note,
            ),
            (
                "cross-file",
                "cross-source-needle file",
                LoomBlockContentType::File,
            ),
            (
                "cross-tag",
                "cross-source-needle tag",
                LoomBlockContentType::TagHub,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut block = new_block(workspace_id, block_id, title);
            block.content_type = content_type;
            let write_metadata = metadata(block_id, base + chrono::Duration::seconds(index as i64));
            store
                .with_storage_operation(move |db| {
                    Box::pin(async move { create_loom_block(&db, block, write_metadata).await })
                })
                .await
                .expect("cross-source block lifecycle")
                .expect("create cross-source block");
        }

        let workspace = workspace_id.to_owned();
        store
            .with_data_operation(move |db| {
                Box::pin(async move {
                    for (entity_id, entity_kind) in [
                        ("cross-symbol", "symbol"),
                        ("cross-work-packet", "work_packet"),
                        ("cross-micro-task", "micro_task"),
                    ] {
                        let _: Option<surrealdb::types::Value> = db
                            .upsert_one(
                                "knowledge_entities",
                                entity_id,
                                KnowledgeEntitySearchSeed {
                                    entity_id: entity_id.to_owned(),
                                    workspace_id: thing("workspaces", workspace.clone()),
                                    entity_kind: entity_kind.to_owned(),
                                    entity_key: format!("cross-source-needle-{entity_kind}"),
                                    display_name: if entity_kind == "symbol" {
                                        "cross-source-needle surrealnav symbol".to_owned()
                                    } else {
                                        format!("cross-source-needle {entity_kind}")
                                    },
                                    detection_provenance: json!({"test": true}),
                                },
                            )
                            .await?;
                    }
                    let _: Option<surrealdb::types::Value> = db
                        .upsert_one(
                            "knowledge_rich_documents",
                            "cross-document",
                            RichDocumentSearchSeed {
                                rich_document_id: "cross-document".to_owned(),
                                workspace_id: thing("workspaces", workspace.clone()),
                                title: "cross-source-needle document".to_owned(),
                                schema_version: "1".to_owned(),
                                content_json: json!({"text": "cross-source-needle"}),
                                content_sha256: "d".repeat(64),
                            },
                        )
                        .await?;
                    let _: Option<surrealdb::types::Value> = db
                        .upsert_one(
                            "user_manual_pages",
                            "cross-manual",
                            UserManualSearchSeed {
                                page_id: "cross-manual".to_owned(),
                                slug: "cross-source-needle-manual".to_owned(),
                                title: "cross-source-needle manual".to_owned(),
                                page_kind: "purpose".to_owned(),
                                body: json!({"text": "cross-source-needle"}),
                                content_hash: "m".repeat(64),
                                manual_version: "1".to_owned(),
                            },
                        )
                        .await?;
                    let _: Option<surrealdb::types::Value> = db
                        .upsert_one(
                            "knowledge_wiki_projections",
                            "cross-wiki",
                            WikiPageSearchSeed {
                                projection_id: "cross-wiki".to_owned(),
                                workspace_id: thing("workspaces", workspace.clone()),
                                projection_kind: "wiki_page".to_owned(),
                                title: "cross-source-needle wiki".to_owned(),
                                rendered_content: "cross-source-needle rendered".to_owned(),
                                staleness_hash: "w".repeat(64),
                            },
                        )
                        .await?;
                    Ok(())
                })
            })
            .await
            .expect("seed every graph-search source");

        let workspace = workspace_id.to_owned();
        let results = search_loom_graph(
            &store,
            &workspace,
            "cross-source-needle",
            LoomSearchFilters::default(),
            20,
            0,
        )
        .await
        .expect("search every source")
        .results;
        assert_eq!(results.len(), LOOM_GRAPH_SOURCE_ORDER.len());
        let actual: HashSet<&str> = results
            .iter()
            .map(|result| result.source_kind.as_str())
            .collect();
        let expected: HashSet<&str> = LOOM_GRAPH_SOURCE_ORDER
            .iter()
            .map(LoomSearchSourceKind::as_str)
            .collect();
        assert_eq!(actual, expected);

        for source_kind in LOOM_GRAPH_SOURCE_ORDER {
            let workspace = workspace_id.to_owned();
            let filters = LoomSearchFilters {
                source_kinds: vec![source_kind],
                ..LoomSearchFilters::default()
            };
            let manual = manual_search_rows(&store, "cross-source-needle", &filters, 20)
                .await
                .expect("read the manual");
            assert_eq!(
                manual.pages.len(),
                usize::from(source_kind == LoomSearchSourceKind::UserManualPage),
                "only a search for manual pages reads them"
            );
            let filtered =
                search_loom_graph(&store, &workspace, "cross-source-needle", filters, 20, 0)
                    .await
                    .expect("filter graph-search source")
                    .results;
            assert_eq!(filtered.len(), 1, "source kind {}", source_kind.as_str());
            assert_eq!(filtered[0].source_kind, source_kind);
        }

        let workspace = workspace_id.to_owned();
        let fuzzy = search_loom_graph(
            &store,
            &workspace,
            "surealnav",
            LoomSearchFilters {
                source_kinds: vec![LoomSearchSourceKind::Symbol],
                ..LoomSearchFilters::default()
            },
            10,
            0,
        )
        .await
        .expect("fuzzy graph-search typo")
        .results;
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].ref_id, "cross-symbol");
        assert!(fuzzy[0].score > 0.0);
        store.shutdown().await.expect("close embedded store");
    }

    #[tokio::test]
    async fn edge_mutations_refresh_metrics_and_graph_traversal() {
        let temp = tempfile::tempdir().expect("create temporary data root");
        let (_, store) = open_store(&temp).await;
        // MT-150: edge mutations now read and append `kernel_event_ledger` inside their
        // transaction, so the production schema must exist (as it always does at runtime).
        super::super::schema::bootstrap_schema(&store)
            .await
            .expect("bootstrap production schema");
        let workspace_id = "loom-graph-workspace";
        seed_workspace(&store, workspace_id).await;
        let base = Utc::now();
        for (index, block_id) in ["node-a", "node-b", "node-c"].into_iter().enumerate() {
            create_test_block(
                &store,
                workspace_id,
                block_id,
                block_id,
                base + chrono::Duration::seconds(index as i64),
            )
            .await;
        }

        for (edge_id, source, target, edge_type) in [
            ("edge-ab", "node-a", "node-b", LoomEdgeType::Mention),
            ("edge-bc", "node-b", "node-c", LoomEdgeType::Tag),
        ] {
            let edge = NewLoomEdge {
                edge_id: Some(edge_id.to_owned()),
                workspace_id: workspace_id.to_owned(),
                source_block_id: source.to_owned(),
                target_block_id: target.to_owned(),
                edge_type,
                created_by: LoomEdgeCreatedBy::User,
                crdt_site_id: None,
                source_anchor: None,
            };
            let write_metadata = metadata(edge_id, Utc::now());
            store
                .with_storage_operation(move |db| {
                    Box::pin(async move { create_loom_edge(&db, edge, write_metadata).await })
                })
                .await
                .expect("edge create lifecycle")
                .expect("create edge");
        }

        let workspace = workspace_id.to_owned();
        let traversal = store
            .with_storage_operation(move |db| {
                Box::pin(async move { traverse_graph(&db, &workspace, "node-a", 2, &[]).await })
            })
            .await
            .expect("traversal lifecycle")
            .expect("traverse graph");
        assert_eq!(
            traversal
                .iter()
                .map(|(block, depth)| (block.block_id.as_str(), *depth))
                .collect::<Vec<_>>(),
            vec![("node-b", 1), ("node-c", 2)]
        );

        let workspace = workspace_id.to_owned();
        let node_a = store
            .with_storage_operation(move |db| {
                Box::pin(async move { get_loom_block(&db, &workspace, "node-a").await })
            })
            .await
            .expect("node-a read lifecycle")
            .expect("read node-a");
        assert_eq!(node_a.derived.mention_count, 1);
        let workspace = workspace_id.to_owned();
        let node_b = store
            .with_storage_operation(move |db| {
                Box::pin(async move { get_loom_block(&db, &workspace, "node-b").await })
            })
            .await
            .expect("node-b read lifecycle")
            .expect("read node-b");
        assert_eq!(node_b.derived.backlink_count, 1);
        assert_eq!(node_b.derived.tag_count, 1);

        let workspace = workspace_id.to_owned();
        store
            .with_storage_operation(move |db| {
                Box::pin(async move {
                    delete_loom_edge(&db, &workspace, "edge-ab", metadata("edge-ab", Utc::now()))
                        .await
                })
            })
            .await
            .expect("edge delete lifecycle")
            .expect("delete edge");
        let workspace = workspace_id.to_owned();
        let node_a = store
            .with_storage_operation(move |db| {
                Box::pin(async move { get_loom_block(&db, &workspace, "node-a").await })
            })
            .await
            .expect("node-a reread lifecycle")
            .expect("reread node-a");
        assert_eq!(node_a.derived.mention_count, 0);
        store.shutdown().await.expect("close embedded store");
    }

    #[tokio::test]
    async fn database_test_helpers_use_the_durable_embedded_store() {
        let temp = tempfile::tempdir().expect("create temporary data root");
        let (config, store) = open_store(&temp).await;
        super::super::schema::bootstrap_schema(&store)
            .await
            .expect("bootstrap helper schema");
        let workspace_id = "loom-helper-workspace";
        seed_workspace(&store, workspace_id).await;

        let start = test_insert_loom_traversal_perf_fixture(&store, workspace_id, 4)
            .await
            .expect("insert real traversal fixture");
        assert_eq!(start, "perf-block-00000");
        assert!(matches!(
            test_insert_loom_traversal_perf_fixture(&store, workspace_id, 0).await,
            Err(StorageError::Validation(_))
        ));
        assert!(matches!(
            test_insert_loom_traversal_perf_fixture(&store, "missing-workspace", 1).await,
            Err(StorageError::NotFound("workspace"))
        ));

        test_overwrite_loom_block_metrics(&store, workspace_id, &start, 7, 8, 9)
            .await
            .expect("overwrite metrics in real store");
        let workspace = workspace_id.to_owned();
        let block = store
            .with_storage_operation(move |db| {
                Box::pin(async move { get_loom_block(&db, &workspace, "perf-block-00000").await })
            })
            .await
            .expect("helper block read lifecycle")
            .expect("read helper block");
        assert_eq!(block.derived.mention_count, 7);
        assert_eq!(block.derived.tag_count, 8);
        assert_eq!(block.derived.backlink_count, 9);
        test_zero_workspace_loom_metrics(&store, workspace_id)
            .await
            .expect("zero workspace metrics in real store");
        // PostgreSQL's test hook was intentionally a no-op when the target did
        // not exist; preserve that conformance behavior.
        test_overwrite_loom_block_metrics(&store, workspace_id, "missing-block", 1, 2, 3)
            .await
            .expect("missing metric target remains a no-op");

        store.shutdown().await.expect("close helper store");
        drop(store);
        let reopened = SurrealStorage::open(config)
            .await
            .expect("reopen helper store");
        super::super::schema::bootstrap_schema(&reopened)
            .await
            .expect("reassert helper schema");
        let workspace = workspace_id.to_owned();
        let durable = reopened
            .with_storage_operation(move |db| {
                Box::pin(async move {
                    traverse_graph(
                        &db,
                        &workspace,
                        "perf-block-00000",
                        3,
                        &[LoomEdgeType::Mention],
                    )
                    .await
                })
            })
            .await
            .expect("durable traversal lifecycle")
            .expect("traverse reopened fixture");
        assert_eq!(
            durable
                .iter()
                .map(|(block, depth)| (block.block_id.as_str(), *depth))
                .collect::<Vec<_>>(),
            vec![
                ("perf-block-00001", 1),
                ("perf-block-00002", 2),
                ("perf-block-00003", 3),
            ]
        );
        let workspace = workspace_id.to_owned();
        let start_block = reopened
            .with_storage_operation(move |db| {
                Box::pin(async move { get_loom_block(&db, &workspace, "perf-block-00000").await })
            })
            .await
            .expect("durable metric read lifecycle")
            .expect("read durable helper block");
        assert_eq!(start_block.derived.mention_count, 0);
        assert_eq!(start_block.derived.tag_count, 0);
        assert_eq!(start_block.derived.backlink_count, 0);
        reopened
            .shutdown()
            .await
            .expect("close reopened helper store");
    }
}

#[cfg(test)]
mod silent_deny_helper_tests {
    use super::*;

    /// MT-154 silent-deny ruling: a short write result and an in-transaction guard THROW both
    /// become the constant `HSK-403-PROTECTED-RESOURCE` denial that `api/loom.rs`
    /// `map_storage_error` maps to the constant 403 body.
    #[test]
    fn short_write_results_and_guard_throws_are_the_constant_denial() {
        assert!(matches!(
            require_written(Vec::<u8>::new(), 1),
            Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"))
        ));
        assert_eq!(
            require_written(vec![1_u8], 1).expect("exact write"),
            vec![1]
        );
        assert!(matches!(
            require_written_one(vec![1_u8, 2]),
            Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"))
        ));
        assert_eq!(require_written_one(vec![7_u8]).expect("one row"), 7);
        assert!(is_protected_denial(
            "An error occurred: HSK-403-PROTECTED-RESOURCE"
        ));
        assert!(!is_protected_denial("HSK-LOOM-NOT-FOUND"));
    }
}
