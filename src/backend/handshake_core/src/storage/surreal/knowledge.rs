//! Embedded-SurrealDB implementation of the WP-009 [`KnowledgeStore`] surface
//! (WP-KERNEL-012 MT-136).
//!
//! Semantics are implemented against canonical embedded SurrealDB while
//! retaining the storage invariants recorded at reference commit 1af216a1.
//! Three deliberate rules apply:
//!
//! 1. Multi-write operations that form one atomic unit are one
//!    `BEGIN TRANSACTION; ...; COMMIT TRANSACTION;` query string here, so
//!    they stay crash-atomic. Conditional guards inside those transactions
//!    `THROW` module-scoped `HSK-…` codes which map to typed [`StorageError`]
//!    values.
//! 2. Concurrency is owned by the committing transaction (MT-142 AC-142-2):
//!    RocksDB optimistic transactions detect every write-write race at commit
//!    and the guards above revalidate each decision inside the write set, so
//!    no process-local mutex serializes writers. Same-key writers are shaped
//!    by the optional per-[`SurrealDatabase`] keyed-lock registry
//!    (`storage::surreal::keyed_lock`) and engine commit conflicts are absorbed
//!    by the bounded full-jitter retry in `storage::surreal::retry`; a wrapper
//!    whose registry is disabled stays correct.
//! 3. Affected-row detection uses `RETURN AFTER` row counts: a conditional
//!    `UPDATE` that matched nothing yields zero rows, which is the lost-race
//!    signal (mirrors `rows_affected`).

use handshake_storage_support::diagnostics::observe_result;
#[cfg(any(test, feature = "surreal-test-support"))]
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::LazyLock;
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue, Value as SurrealValueData};

use super::keyed_lock::{LockKey, LockWaitTimeout};
use super::retry::{
    classify_storage_error, is_unique_index_violation, retry, retry_error_to_storage, Replay,
    RetryClass, RetryContext, RetryPolicy, SystemJitter, TokioClock,
};
use super::{schema::parse_named_array, SurrealDatabase, SurrealStorage, SurrealStorageError};
use crate::kernel::{KernelEventType, NewKernelEvent};
use crate::storage::knowledge::{
    derive_knowledge_relationship_id, is_sha256_hex, knowledge_canonical_json_sha256,
    knowledge_request_hash, new_knowledge_id, normalize_repo_relative_path,
    parse_rich_document_version_result_ref_id, rich_document_crdt_id_change_requested,
    rich_document_loom_projection, rich_document_version_result_ref_id,
    validate_knowledge_idempotency_key, KnowledgeClaim, KnowledgeClaimConflict,
    KnowledgeClaimRetirement, KnowledgeClaimRetirementReason, KnowledgeClaimState,
    KnowledgeCodeFile, KnowledgeCodeLanguage, KnowledgeCodeParseStatus, KnowledgeCodeRepairEntry,
    KnowledgeCompactionPolicy, KnowledgeContextBundle, KnowledgeContextBundleItem,
    KnowledgeDocumentBacklink, KnowledgeDocumentEmbed, KnowledgeEdge, KnowledgeEdgeLifecycle,
    KnowledgeEdgeType, KnowledgeEditorCodeNode, KnowledgeEntity, KnowledgeEntityKind,
    KnowledgeExtractionStatus, KnowledgeIdempotentWrite, KnowledgeIndexRun,
    KnowledgeIndexRunCounts, KnowledgeIndexRunOutcome, KnowledgeIndexingEligibility,
    KnowledgeMemoryPassage, KnowledgeNamespaceAudit, KnowledgeParserStatus,
    KnowledgePassageEvidenceRef, KnowledgeRebuildStatus, KnowledgeRetrievalTrace,
    KnowledgeRichDocument, KnowledgeRichDocumentDraft, KnowledgeRichDocumentVersion,
    KnowledgeRichDocumentVersionMeta, KnowledgeSchemaRegistryRow, KnowledgeScipFormat,
    KnowledgeScipImport, KnowledgeScipImportStatus, KnowledgeSource, KnowledgeSourceKind,
    KnowledgeSourceRoot, KnowledgeSpan, KnowledgeSpanKind, KnowledgeStore, KnowledgeWikiProjection,
    NewKnowledgeClaim, NewKnowledgeContextBundle, NewKnowledgeEdge, NewKnowledgeEntity,
    NewKnowledgeIndexRun, NewKnowledgeMemoryPassage, NewKnowledgeRichDocument,
    NewKnowledgeScipImport, NewKnowledgeSource, NewKnowledgeSourceRoot, NewKnowledgeSpan,
    NewKnowledgeWikiPage, NewKnowledgeWikiProjection, UpsertEditorCodeNode,
    UpsertKnowledgeDocumentBacklink, UpsertKnowledgeDocumentEmbed,
    UpsertKnowledgeRichDocumentDraft, WikiCodeFileInput, WikiCrossSourceEdge, WikiEntityWithSpan,
    WikiLoomBlockState, RICH_DOCUMENT_RESULT_REF_KIND, RICH_DOCUMENT_VERSION_RESULT_REF_KIND,
};
use crate::storage::{StorageError, StorageResult};
use handshake_document_surreal::{
    backlink_to_domain, backlink_write_binds, entity_to_domain, owned_source_upsert_rows,
    read_live_rich_document, replace_backlinks_attempt, resolve_backlink_rows,
    rich_document_to_domain, source_to_domain, BacklinkRecord, EntityRecord, RichDocRecord,
    SourceRecord, BACKLINK_GUARDS, BACKLINK_WRITE_STATEMENTS,
};

const WORKSPACES_TABLE: &str = "workspaces";
const DOCUMENTS_TABLE: &str = "documents";
const ASSETS_TABLE: &str = "assets";
const LOOM_BLOCKS_TABLE: &str = "loom_blocks";
const KERNEL_EVENT_LEDGER_TABLE: &str = "kernel_event_ledger";
const KNOWLEDGE_SOURCE_ROOTS_TABLE: &str = "knowledge_source_roots";
const KNOWLEDGE_SOURCES_TABLE: &str = "knowledge_sources";
const KNOWLEDGE_INDEX_RUNS_TABLE: &str = "knowledge_index_runs";
const KNOWLEDGE_SPANS_TABLE: &str = "knowledge_spans";
const KNOWLEDGE_ENTITIES_TABLE: &str = "knowledge_entities";
const KNOWLEDGE_CLAIMS_TABLE: &str = "knowledge_claims";
const KNOWLEDGE_RICH_DOCUMENTS_TABLE: &str = "knowledge_rich_documents";
const KNOWLEDGE_CONTEXT_BUNDLES_TABLE: &str = "knowledge_context_bundles";
const KNOWLEDGE_CODE_FILES_TABLE: &str = "knowledge_code_files";
const KNOWLEDGE_ENTITY_SPANS_TABLE: &str = "knowledge_entity_spans";
const KNOWLEDGE_EDGES_TABLE: &str = "knowledge_edges";
const KNOWLEDGE_WIKI_PROJECTIONS_TABLE: &str = "knowledge_wiki_projections";

/// Typed 409-class code returned when engine-level conflicts exhausted the
/// bounded MT-142 retry budget (research basis
/// `selected_design.retry_policy.exhaustion`; D-142-2 keeps `StorageError`
/// unchanged, so the existing `ConflictDetails` variant carries it).
/// Typed 409-class code returned when an optional keyed-lock wait exceeded the
/// configured statement timeout instead of hanging.
pub const LOCK_WAIT_TIMEOUT_CONFLICT_CODE: &str = "HSK-STORAGE-LOCK-WAIT-TIMEOUT";
/// Typed 409-class code for a retryable conflict whose operation budget ended
/// BEFORE any replay could be scheduled - the attempt itself consumed the
/// budget. Distinct from [`RETRY_EXHAUSTED_CONFLICT_CODE`] so a no-context
/// model can tell a load-budget problem (raise the budget, or reduce
/// contention) from replays that genuinely did not converge.
const TITLE_ANCHOR_LOCK_KIND: &str = "rich_document_title";

static RETRY_JITTER: LazyLock<SystemJitter> = LazyLock::new(SystemJitter::new);

fn map_err(error: SurrealStorageError) -> StorageError {
    StorageError::Database(error.to_string())
}

fn closed_store_error() -> StorageError {
    map_err(SurrealStorageError::Closed)
}

/// MT-142 classifier for knowledge writes: engine transaction conflicts are
/// transient; a unique-index violation on the statement's OWN natural-key
/// index is a benign snapshot change for an idempotent IF-exists upsert (the
/// re-run takes the UPDATE branch); everything else, including a violation on
/// any other index and a statement timeout, is terminal.
fn classify_knowledge_error(error: &StorageError, own_index: Option<&str>) -> RetryClass {
    match classify_storage_error(error) {
        RetryClass::Terminal => match (error, own_index) {
            (StorageError::Database(message), Some(index))
                if is_unique_index_violation(message).as_deref() == Some(index) =>
            {
                RetryClass::RetryableSnapshotChange
            }
            _ => RetryClass::Terminal,
        },
        class => class,
    }
}

fn lock_wait_error(error: LockWaitTimeout) -> StorageError {
    StorageError::ConflictDetails {
        code: LOCK_WAIT_TIMEOUT_CONFLICT_CODE,
        detail: error.to_string(),
    }
}

/// Runs one replay-safe mutation under the optional keyed locks and the
/// bounded MT-142 retry. `op` must contain every pre-read the decision depends
/// on so a retried attempt observes the state the winning writer committed;
/// the transaction it executes wrote nothing when a commit conflict is
/// reported (`surrealdb-core-3.2.0/src/kvs/rocksdb/mod.rs:2133-2138`), which
/// is what makes the re-run safe. Lock waits are bounded by the statement
/// timeout and the retry observes the store's shutdown cancellation token.
async fn guarded_mutation<T, F, Fut>(
    database: &SurrealDatabase,
    keys: Vec<LockKey>,
    replay_key: String,
    own_index: Option<&'static str>,
    mut op: F,
) -> StorageResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = StorageResult<T>>,
{
    let storage = database.storage();
    // ONE wall-clock budget for the whole logical mutation: the keyed-lock
    // wait, every retry attempt and the sleeps between them share it. Without
    // a caller deadline the per-attempt statement bound would multiply by the
    // retry policy's 8 attempts (8 x `statement_timeout`), because
    // `RetryPolicy::maximum_elapsed` bounds only the sleeps - an in-flight
    // attempt is never raced against a deadline so an acknowledged commit is
    // never dropped. `with_operation_deadline` clamps each attempt's statement
    // bound to the remaining budget, so the last attempt cannot overshoot.
    let deadline = Instant::now().checked_add(storage.config().statement_timeout());
    let cancel = storage.cancellation_token();
    // Lock waits observe the store's shutdown cancellation as well as the
    // deadline, so a parked writer returns the typed closed-store error inside
    // the drain grace instead of holding out for the statement timeout.
    let _guards = observe_result("mutation_lock_wait", async {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(closed_store_error()),
            guards = database
                .lock_registry()
                .acquire_many_with_deadline(keys, deadline) => guards.map_err(lock_wait_error),
        }
    })
    .await?;
    let mut context = RetryContext::unbounded().with_cancel(cancel);
    context.deadline = deadline;
    let attempts = retry(
        &RetryPolicy::CONTRACT,
        &context,
        Replay::idempotent(replay_key),
        &TokioClock,
        &*RETRY_JITTER,
        |error| classify_knowledge_error(error, own_index),
        |_attempt| op(),
    );
    match deadline {
        Some(deadline) => SurrealStorage::with_operation_deadline(deadline, attempts).await,
        None => attempts.await,
    }
    .map_err(retry_error_to_storage)
}

/// Per-(workspace, normalized title) write anchor UPSERTed by EVERY
/// title-mutating rich-document transaction (MT-142; review finding R1-1-2
/// remediation (b)): create, create-if-title-absent, rename (old and new
/// title) and the atomic delete.
///
/// Two purposes, both resting on the pinned engine detecting conflicts only on
/// keys a transaction WRITES (`surrealdb-core-3.2.0/src/kvs/rocksdb/mod.rs:2133-2138`):
///
/// 1. Concurrent creators of one normalized title write the same anchor key,
///    so exactly one commits; the loser's retry re-reads and returns the winner.
/// 2. Every transaction whose decision depends on which live documents hold a
///    title - the delete's `$unique_title`, which widens the backlink cleanup
///    and is stamped into the durable tombstone - writes that title's anchor,
///    so a concurrent rename or create into the same title cannot commit
///    invisibly to it. Without the anchor those title rows are read but never
///    written, the read is not validated at commit, and the delete can stamp a
///    count computed from a snapshot the rename already invalidated.
///
/// The anchor is a serialization device, not a uniqueness rule: it is one
/// UPSERTed row per (workspace, normalized title), so duplicate titles created
/// through the plain path stay legal and still surface
/// `knowledge_rich_document_title_ambiguous`. `claim_nonce` changes on every
/// attempt because the engine skips unchanged documents
/// (`surrealdb-core-3.2.0/src/doc/store.rs:15-18`).
///
/// Reclamation invariant (MT-152 I-152-1): an anchor row exists for a title
/// iff at least one live (`deleted_at = NONE`) document in the workspace holds
/// that normalized title - eventually, with the transient window bounded by a
/// single conflicting transaction. The atomic delete and the rename (for the
/// OLD title) reclaim inside their own transaction
/// ([`title_anchor_reclaim_statement`]): they UPSERT the anchor first, so the
/// key is in the write set whether or not the row existed, then count the live
/// holders of the title key AFTER their own tombstone/retitle and DELETE the
/// anchor when that count is zero. Because every title-mutating transaction
/// writes the same key, a reclaim racing a create (or a rename INTO the title)
/// collides at commit: if the create loses, its bounded retry re-runs and
/// re-UPSERTs the anchor; if the reclaim loses, its retry re-counts, sees the
/// new live holder and keeps the row. A naive read-count-then-delete outside
/// the write set was rejected by MT-142 because it reopened the R1-1-2 window.
struct TitleAnchor {
    anchor_key: String,
    title_key: String,
}

fn title_anchor(workspace_id: &str, title: &str) -> TitleAnchor {
    let title_key = normalize_rich_document_title(title);
    let anchor_key = format!(
        "{workspace_id}:{}",
        crate::kernel::context_bundle::sha256_hex(title_key.as_bytes())
    );
    TitleAnchor {
        anchor_key,
        title_key,
    }
}

/// Anchor slot names; a rename writes both in one transaction.
const TITLE_ANCHOR_SLOT_CURRENT: &str = "current";
const TITLE_ANCHOR_SLOT_PREVIOUS: &str = "previous";

/// The anchor UPSERT for one slot. Slot-scoped bind names let a single
/// transaction write more than one title anchor.
fn title_anchor_statement(slot: &str) -> String {
    format!(
        "UPSERT type::record('knowledge_rich_document_title_anchors', $anchor_key_{slot}) SET anchor_key = $anchor_key_{slot}, workspace_id = $workspace, title_key = $anchor_title_key_{slot}, last_rich_document_id = $doc_id, claim_nonce = $anchor_nonce_{slot}, updated_at = time::now() RETURN NONE;"
    )
}

/// The anchor UPSERT for one slot followed by its reclamation: the row stays
/// only while a live document in the workspace holds the normalized title.
/// The SurrealQL normalization (`string::lowercase` -> `string::words` ->
/// `array::join`) is the exact image of [`normalize_rich_document_title`]
/// (trim, lowercase, collapse whitespace), proven against case and whitespace
/// variants by `tests/mt152_anchor_reclamation_tests.rs`. The UPSERT precedes
/// the conditional DELETE so the key is in the transaction's write set even
/// when no row existed (a legacy title never touched since MT-142) - a bare
/// DELETE of an absent record writes nothing and would leave a concurrent
/// create undetected.
fn title_anchor_reclaim_statement(slot: &str) -> String {
    let upsert = title_anchor_statement(slot);
    format!(
        "{upsert} \
         LET $anchor_live_{slot} = array::len((SELECT VALUE id FROM knowledge_rich_documents \
             WHERE workspace_id = $workspace AND deleted_at = NONE \
                 AND array::join(string::words(string::lowercase(title)), ' ') = $anchor_title_key_{slot})); \
         IF $anchor_live_{slot} = 0 {{ \
             DELETE type::record('knowledge_rich_document_title_anchors', $anchor_key_{slot}) RETURN NONE; \
         }};"
    )
}

fn title_anchor_binds(slot: &str, anchor: &TitleAnchor) -> Binds {
    vec![
        b(&format!("anchor_key_{slot}"), anchor.anchor_key.clone()),
        b(
            &format!("anchor_title_key_{slot}"),
            anchor.title_key.clone(),
        ),
        b(
            &format!("anchor_nonce_{slot}"),
            uuid::Uuid::now_v7().to_string(),
        ),
    ]
}

/// Maps a transaction aborted by one of this module's `THROW` guard codes to
/// the typed error the removed backend raised for the same condition.
fn map_guarded_err(
    error: SurrealStorageError,
    guards: &[(&str, fn() -> StorageError)],
) -> StorageError {
    let rendered = error.to_string();
    if rendered.contains("HSK-403-PROTECTED-RESOURCE") {
        return StorageError::Guard("HSK-403-PROTECTED-RESOURCE");
    }
    // A foreign-workspace search projection is hidden from the scoped SELECT,
    // so CREATE detects its occupied identity instead of the SQL guard. Preserve
    // the same opaque conflict without exposing the record or widening access.
    let search_identity_collision = match &error {
        SurrealStorageError::Database(error) => matches!(
            error.already_exists_details(),
            Some(surrealdb::types::AlreadyExistsError::Record { id })
                if id.starts_with("loom_block_search_index:")
        ),
        _ => false,
    };
    for (code, to_error) in guards {
        if rendered.contains(code)
            || (search_identity_collision && *code == "HSK-KRD-SEARCH-IDENTITY")
        {
            return to_error();
        }
    }
    StorageError::Database(rendered)
}

fn thing(table: &str, key: &str) -> RecordId {
    RecordId::new(table, key.to_owned())
}

fn opt_thing(table: &str, key: Option<&str>) -> Option<RecordId> {
    key.map(|key| thing(table, key))
}

fn record_key(record_id: RecordId) -> StorageResult<String> {
    match record_id.key {
        RecordIdKey::String(id) => Ok(id),
        _ => Err(StorageError::Serialization(
            "knowledge record link is not a string key".to_owned(),
        )),
    }
}

fn opt_record_key(record_id: Option<RecordId>) -> StorageResult<Option<String>> {
    record_id.map(record_key).transpose()
}

fn opt_time(datetime: Option<Datetime>) -> Option<DateTime<Utc>> {
    datetime.map(Datetime::into_inner)
}

fn int_i32(value: i64, field: &'static str) -> StorageResult<i32> {
    i32::try_from(value)
        .map_err(|_| StorageError::Serialization(format!("{field} exceeds the i32 range")))
}

fn opt_int_i32(value: Option<i64>, field: &'static str) -> StorageResult<Option<i32>> {
    value.map(|value| int_i32(value, field)).transpose()
}

// ---------------------------------------------------------------------------
// Row shapes (SurrealValue) and their domain conversions.
// ---------------------------------------------------------------------------

#[derive(SurrealValue)]
struct RegistryRecord {
    family_key: String,
    table_name: String,
    record_family: String,
    authority_class: String,
    schema_source: String,
    wp_id: String,
    mt_id: String,
    registered_at: Datetime,
}

fn registry_to_domain(record: RegistryRecord) -> StorageResult<KnowledgeSchemaRegistryRow> {
    Ok(KnowledgeSchemaRegistryRow {
        family_key: record.family_key,
        table_name: record.table_name,
        record_family: record.record_family,
        authority_class: record.authority_class.parse()?,
        schema_source: record.schema_source,
        wp_id: record.wp_id,
        mt_id: record.mt_id,
        registered_at: record.registered_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct RootRecord {
    root_id: String,
    workspace_id: RecordId,
    display_name: String,
    root_kind: String,
    repo_relative_path: String,
    path_normalization: String,
    allowlist_policy: JsonValue,
    indexing_eligibility: String,
    created_at: Datetime,
    updated_at: Datetime,
}

fn root_to_domain(record: RootRecord) -> StorageResult<KnowledgeSourceRoot> {
    Ok(KnowledgeSourceRoot {
        root_id: record.root_id,
        workspace_id: record_key(record.workspace_id)?,
        display_name: record.display_name,
        root_kind: record.root_kind.parse()?,
        repo_relative_path: record.repo_relative_path,
        path_normalization: record.path_normalization,
        allowlist_policy: record.allowlist_policy,
        indexing_eligibility: record.indexing_eligibility.parse()?,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct RunRecord {
    index_run_id: String,
    workspace_id: RecordId,
    root_id: Option<RecordId>,
    run_state: String,
    scope: JsonValue,
    actor_kind: String,
    actor_id: String,
    worktree_id: Option<String>,
    restart_checkpoint: Option<JsonValue>,
    sources_seen: i64,
    sources_indexed: i64,
    spans_extracted: i64,
    entities_detected: i64,
    edges_written: i64,
    claims_written: i64,
    error_capture: Option<JsonValue>,
    start_receipt_event_id: Option<RecordId>,
    finish_receipt_event_id: Option<RecordId>,
    started_at: Datetime,
    finished_at: Option<Datetime>,
}

fn run_to_domain(record: RunRecord) -> StorageResult<KnowledgeIndexRun> {
    Ok(KnowledgeIndexRun {
        index_run_id: record.index_run_id,
        workspace_id: record_key(record.workspace_id)?,
        root_id: opt_record_key(record.root_id)?,
        run_state: record.run_state.parse()?,
        scope: record.scope,
        actor_kind: record.actor_kind,
        actor_id: record.actor_id,
        worktree_id: record.worktree_id,
        restart_checkpoint: record.restart_checkpoint,
        counts: KnowledgeIndexRunCounts {
            sources_seen: int_i32(record.sources_seen, "sources_seen")?,
            sources_indexed: int_i32(record.sources_indexed, "sources_indexed")?,
            spans_extracted: int_i32(record.spans_extracted, "spans_extracted")?,
            entities_detected: int_i32(record.entities_detected, "entities_detected")?,
            edges_written: int_i32(record.edges_written, "edges_written")?,
            claims_written: int_i32(record.claims_written, "claims_written")?,
        },
        error_capture: record.error_capture,
        start_receipt_event_id: opt_record_key(record.start_receipt_event_id)?,
        finish_receipt_event_id: opt_record_key(record.finish_receipt_event_id)?,
        started_at: record.started_at.into_inner(),
        finished_at: opt_time(record.finished_at),
    })
}

#[derive(SurrealValue)]
struct SpanRecord {
    span_id: String,
    source_id: RecordId,
    span_kind: String,
    range_start: i64,
    range_end: i64,
    line_start: Option<i64>,
    line_end: Option<i64>,
    section_path: Option<String>,
    content_sha256: String,
    parser_version: String,
    extraction_receipt_event_id: Option<RecordId>,
    index_run_id: Option<RecordId>,
    display_snippet: Option<String>,
    created_at: Datetime,
}

fn span_to_domain(record: SpanRecord) -> StorageResult<KnowledgeSpan> {
    Ok(KnowledgeSpan {
        span_id: record.span_id,
        source_id: record_key(record.source_id)?,
        span_kind: record.span_kind.parse()?,
        range_start: record.range_start,
        range_end: record.range_end,
        line_start: opt_int_i32(record.line_start, "line_start")?,
        line_end: opt_int_i32(record.line_end, "line_end")?,
        section_path: record.section_path,
        content_sha256: record.content_sha256,
        parser_version: record.parser_version,
        extraction_receipt_event_id: opt_record_key(record.extraction_receipt_event_id)?,
        index_run_id: opt_record_key(record.index_run_id)?,
        display_snippet: record.display_snippet,
        created_at: record.created_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct EdgeRecord {
    edge_id: String,
    workspace_id: RecordId,
    relationship_id: String,
    edge_type: String,
    source_entity_id: RecordId,
    target_entity_id: RecordId,
    extractor_version: String,
    lifecycle_state: String,
    confidence: f64,
    conflict_marker: Option<JsonValue>,
    created_in_run: Option<RecordId>,
    last_seen_in_run: Option<RecordId>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn edge_to_domain(record: EdgeRecord) -> StorageResult<KnowledgeEdge> {
    Ok(KnowledgeEdge {
        edge_id: record.edge_id,
        workspace_id: record_key(record.workspace_id)?,
        relationship_id: record.relationship_id,
        edge_type: record.edge_type.parse()?,
        source_entity_id: record_key(record.source_entity_id)?,
        target_entity_id: record_key(record.target_entity_id)?,
        extractor_version: record.extractor_version,
        lifecycle_state: record.lifecycle_state.parse()?,
        confidence: record.confidence,
        conflict_marker: record.conflict_marker,
        created_in_run: opt_record_key(record.created_in_run)?,
        last_seen_in_run: opt_record_key(record.last_seen_in_run)?,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct ClaimRecord {
    claim_id: String,
    workspace_id: RecordId,
    claim_kind: String,
    claim_text: String,
    subject_entity_id: Option<RecordId>,
    lifecycle_state: String,
    temporal_qualifier: Option<JsonValue>,
    granularity_qualifier: Option<String>,
    confidence: f64,
    retirement_reason: Option<String>,
    superseded_by_claim_id: Option<RecordId>,
    proposed_in_run: Option<RecordId>,
    resolution_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn claim_to_domain(record: ClaimRecord) -> StorageResult<KnowledgeClaim> {
    Ok(KnowledgeClaim {
        claim_id: record.claim_id,
        workspace_id: record_key(record.workspace_id)?,
        claim_kind: record.claim_kind.parse()?,
        claim_text: record.claim_text,
        subject_entity_id: opt_record_key(record.subject_entity_id)?,
        lifecycle_state: record.lifecycle_state.parse()?,
        temporal_qualifier: record.temporal_qualifier,
        granularity_qualifier: record.granularity_qualifier,
        confidence: record.confidence,
        retirement_reason: record
            .retirement_reason
            .map(|reason| reason.parse::<KnowledgeClaimRetirementReason>())
            .transpose()?,
        superseded_by_claim_id: opt_record_key(record.superseded_by_claim_id)?,
        proposed_in_run: opt_record_key(record.proposed_in_run)?,
        resolution_receipt_event_id: opt_record_key(record.resolution_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct ConflictRecord {
    conflict_id: String,
    claim_id: RecordId,
    conflicting_claim_id: RecordId,
    detected_in_run: Option<RecordId>,
    conflict_reason: String,
    resolution_receipt_event_id: Option<RecordId>,
    detected_at: Datetime,
    resolved_at: Option<Datetime>,
}

fn conflict_to_domain(record: ConflictRecord) -> StorageResult<KnowledgeClaimConflict> {
    Ok(KnowledgeClaimConflict {
        conflict_id: record.conflict_id,
        claim_id: record_key(record.claim_id)?,
        conflicting_claim_id: record_key(record.conflicting_claim_id)?,
        detected_in_run: opt_record_key(record.detected_in_run)?,
        conflict_reason: record.conflict_reason,
        resolution_receipt_event_id: opt_record_key(record.resolution_receipt_event_id)?,
        detected_at: record.detected_at.into_inner(),
        resolved_at: opt_time(record.resolved_at),
    })
}

#[derive(SurrealValue)]
struct PassageRecord {
    passage_id: String,
    workspace_id: RecordId,
    passage_text: String,
    token_count: Option<i64>,
    ocr_transcript_metadata: Option<JsonValue>,
    extraction_confidence: f64,
    ranking_features: JsonValue,
    retrieval_mode: String,
    freshness_at: Datetime,
    compaction_policy: String,
    failure_receipt_event_id: Option<RecordId>,
    derived_in_run: Option<RecordId>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn passage_to_domain(record: PassageRecord) -> StorageResult<KnowledgeMemoryPassage> {
    Ok(KnowledgeMemoryPassage {
        passage_id: record.passage_id,
        workspace_id: record_key(record.workspace_id)?,
        passage_text: record.passage_text,
        token_count: opt_int_i32(record.token_count, "token_count")?,
        ocr_transcript_metadata: record.ocr_transcript_metadata,
        extraction_confidence: record.extraction_confidence,
        ranking_features: record.ranking_features,
        retrieval_mode: record.retrieval_mode.parse()?,
        freshness_at: record.freshness_at.into_inner(),
        compaction_policy: record.compaction_policy.parse()?,
        failure_receipt_event_id: opt_record_key(record.failure_receipt_event_id)?,
        derived_in_run: opt_record_key(record.derived_in_run)?,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct EvidenceRecord {
    ref_kind: String,
    source_id: Option<RecordId>,
    claim_id: Option<RecordId>,
    span_id: Option<RecordId>,
}

fn evidence_to_domain(record: EvidenceRecord) -> StorageResult<KnowledgePassageEvidenceRef> {
    match record.ref_kind.as_str() {
        "source" => Ok(KnowledgePassageEvidenceRef::Source {
            source_id: opt_record_key(record.source_id)?.ok_or(StorageError::Validation(
                "passage evidence row missing source_id",
            ))?,
        }),
        "claim" => Ok(KnowledgePassageEvidenceRef::Claim {
            claim_id: opt_record_key(record.claim_id)?.ok_or(StorageError::Validation(
                "passage evidence row missing claim_id",
            ))?,
        }),
        "span" => Ok(KnowledgePassageEvidenceRef::Span {
            span_id: opt_record_key(record.span_id)?.ok_or(StorageError::Validation(
                "passage evidence row missing span_id",
            ))?,
        }),
        _ => Err(StorageError::Validation(
            "invalid knowledge passage evidence ref_kind",
        )),
    }
}

#[derive(SurrealValue)]
struct ProjectionRecord {
    projection_id: String,
    workspace_id: RecordId,
    projection_kind: String,
    title: String,
    source_records: JsonValue,
    rendered_content: String,
    rebuild_status: String,
    staleness_hash: String,
    rebuild_receipt_event_id: Option<RecordId>,
    last_rebuilt_at: Option<Datetime>,
    page_type: Option<String>,
    compile_stamp: Option<JsonValue>,
    compile_recipe: Option<JsonValue>,
    page_links: JsonValue,
    created_at: Datetime,
    updated_at: Datetime,
}

fn projection_to_domain(record: ProjectionRecord) -> StorageResult<KnowledgeWikiProjection> {
    Ok(KnowledgeWikiProjection {
        projection_id: record.projection_id,
        workspace_id: record_key(record.workspace_id)?,
        projection_kind: record.projection_kind.parse()?,
        title: record.title,
        source_records: record.source_records,
        rendered_content: record.rendered_content,
        rebuild_status: record.rebuild_status.parse()?,
        staleness_hash: record.staleness_hash,
        rebuild_receipt_event_id: opt_record_key(record.rebuild_receipt_event_id)?,
        last_rebuilt_at: opt_time(record.last_rebuilt_at),
        page_type: record.page_type,
        compile_stamp: record.compile_stamp,
        compile_recipe: record.compile_recipe,
        page_links: record.page_links,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct WikiCodeFileRecord {
    code_file_id: String,
    source_id: RecordId,
    language: String,
    parse_status: String,
    stale: bool,
    symbols_indexed: i64,
}

#[derive(SurrealValue)]
struct KnowledgeCodeFileRecord {
    code_file_id: String,
    workspace_id: RecordId,
    source_id: RecordId,
    file_entity_id: Option<RecordId>,
    language: String,
    indexed_content_hash: String,
    parser_version: String,
    parse_status: String,
    stale: bool,
    symbols_indexed: i64,
    edges_indexed: i64,
    failure_detail: Option<JsonValue>,
    last_indexed_in_run: Option<RecordId>,
    last_index_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn knowledge_code_file_to_domain(
    record: KnowledgeCodeFileRecord,
) -> StorageResult<KnowledgeCodeFile> {
    Ok(KnowledgeCodeFile {
        code_file_id: record.code_file_id,
        workspace_id: record_key(record.workspace_id)?,
        source_id: record_key(record.source_id)?,
        file_entity_id: opt_record_key(record.file_entity_id)?,
        language: record.language.parse()?,
        indexed_content_hash: record.indexed_content_hash,
        parser_version: record.parser_version,
        parse_status: record.parse_status.parse()?,
        stale: record.stale,
        symbols_indexed: int_i32(record.symbols_indexed, "symbols_indexed")?,
        edges_indexed: int_i32(record.edges_indexed, "edges_indexed")?,
        failure_detail: record.failure_detail,
        last_indexed_in_run: opt_record_key(record.last_indexed_in_run)?,
        last_index_receipt_event_id: opt_record_key(record.last_index_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct EntitySpanLinkRecord {
    span_id: RecordId,
}

#[derive(SurrealValue)]
struct WikiEntitySpanLinkRecord {
    entity_id: RecordId,
    span_id: RecordId,
}

#[derive(Clone, SurrealValue)]
struct WikiSpanRecord {
    span_id: String,
    content_sha256: String,
    line_start: Option<i64>,
    line_end: Option<i64>,
    section_path: Option<String>,
    created_at: Datetime,
}

#[derive(SurrealValue)]
struct WikiCrossSourceEdgeRecord {
    edge_type: String,
    from_source_id: RecordId,
    to_source_id: RecordId,
}

#[derive(SurrealValue)]
struct WikiLoomBlockRecord {
    block_id: String,
    title: Option<String>,
    content_type: String,
    derived_json: JsonValue,
    document_id: Option<RecordId>,
    asset_id: Option<RecordId>,
    content_hash: Option<String>,
}

#[derive(SurrealValue)]
struct WikiSourceHashRecord {
    source_id: String,
    content_hash: String,
}

#[derive(SurrealValue)]
struct WikiRichDocumentHashRecord {
    rich_document_id: String,
    content_sha256: String,
}

#[derive(SurrealValue)]
struct WikiLedgerVersionRecord {
    event_sequence: i64,
}

#[derive(SurrealValue)]
struct RichDocumentDeleteEventRow {
    event_id: String,
    event_version: String,
    kernel_task_run_id: String,
    session_run_id: String,
    aggregate_type: String,
    aggregate_id: String,
    event_type: String,
    actor_kind: String,
    actor_id: String,
    causation_id: Option<String>,
    correlation_id: Option<String>,
    payload_hash: String,
    source_component: String,
}

#[derive(SurrealValue)]
struct RichDocumentDeleteTombstoneRow {
    deleted_at: Option<Datetime>,
    deleted_receipt_event_id: Option<RecordId>,
    projection_refs: JsonValue,
}

/// Durable effects returned by the atomic rich-document deletion boundary.
///
/// This is intentionally an inherent embedded-store surface instead of a
/// `KnowledgeStore` method: deletion owns EventLedger, RichDocument, source,
/// backlink, Loom, and Canvas records in one transaction and must not be
/// decomposed by a provider-neutral caller.
// `pub` (MT-152 I-152-1): the anchor-reclamation race proof in
// `tests/mt152_anchor_reclamation_tests.rs` drives the atomic delete directly
// on two `SurrealDatabase` wrappers, so the delete entrypoint and its outcome
// are crate-external; the operation stays Surreal-specific and is still not
// part of the provider-neutral `KnowledgeStore` trait.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnowledgeRichDocumentDeleteOutcome {
    pub receipt_event_id: String,
    pub source_marked_stale: bool,
    pub backlinks_deleted: usize,
    pub loom_block_deleted: bool,
}

#[derive(SurrealValue)]
struct VersionRecord {
    rich_document_id: RecordId,
    doc_version: i64,
    schema_version: String,
    content_json: JsonValue,
    content_sha256: String,
    crdt_snapshot_id: Option<String>,
    promotion_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
}

fn version_to_domain(record: VersionRecord) -> StorageResult<KnowledgeRichDocumentVersion> {
    Ok(KnowledgeRichDocumentVersion {
        rich_document_id: record_key(record.rich_document_id)?,
        doc_version: record.doc_version,
        schema_version: record.schema_version,
        content_json: record.content_json,
        content_sha256: record.content_sha256,
        crdt_snapshot_id: record.crdt_snapshot_id,
        promotion_receipt_event_id: opt_record_key(record.promotion_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct VersionMetaRecord {
    rich_document_id: RecordId,
    doc_version: i64,
    schema_version: String,
    content_sha256: String,
    crdt_snapshot_id: Option<String>,
    promotion_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
}

fn version_meta_to_domain(
    record: VersionMetaRecord,
) -> StorageResult<KnowledgeRichDocumentVersionMeta> {
    Ok(KnowledgeRichDocumentVersionMeta {
        rich_document_id: record_key(record.rich_document_id)?,
        doc_version: record.doc_version,
        schema_version: record.schema_version,
        content_sha256: record.content_sha256,
        crdt_snapshot_id: record.crdt_snapshot_id,
        promotion_receipt_event_id: opt_record_key(record.promotion_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct DraftRecord {
    rich_document_id: RecordId,
    workspace_id: RecordId,
    base_doc_version: i64,
    base_content_sha256: String,
    draft_content_json: JsonValue,
    draft_content_sha256: String,
    actor_kind: String,
    actor_id: String,
    kernel_task_run_id: String,
    session_run_id: String,
    created_at: Datetime,
    updated_at: Datetime,
}

fn draft_to_domain(record: DraftRecord) -> StorageResult<KnowledgeRichDocumentDraft> {
    Ok(KnowledgeRichDocumentDraft {
        rich_document_id: record_key(record.rich_document_id)?,
        workspace_id: record_key(record.workspace_id)?,
        base_doc_version: record.base_doc_version,
        base_content_sha256: record.base_content_sha256,
        draft_content_json: record.draft_content_json,
        draft_content_sha256: record.draft_content_sha256,
        actor_kind: record.actor_kind,
        actor_id: record.actor_id,
        kernel_task_run_id: record.kernel_task_run_id,
        session_run_id: record.session_run_id,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct CodeNodeRecord {
    code_node_id: String,
    rich_document_id: RecordId,
    node_path: String,
    language_id: String,
    code_text: String,
    round_trip_sha256: String,
    worker_requirements: JsonValue,
    source_mapping: Option<JsonValue>,
    lint_diagnostics: JsonValue,
    created_at: Datetime,
    updated_at: Datetime,
}

fn code_node_to_domain(record: CodeNodeRecord) -> StorageResult<KnowledgeEditorCodeNode> {
    Ok(KnowledgeEditorCodeNode {
        code_node_id: record.code_node_id,
        rich_document_id: record_key(record.rich_document_id)?,
        node_path: record.node_path,
        language_id: record.language_id,
        code_text: record.code_text,
        round_trip_sha256: record.round_trip_sha256,
        worker_requirements: record.worker_requirements,
        source_mapping: record.source_mapping,
        lint_diagnostics: record.lint_diagnostics,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct EmbedRecord {
    embed_id: String,
    rich_document_id: RecordId,
    block_id: String,
    ref_kind: String,
    ref_value: String,
    caption: Option<String>,
    repair_state: String,
    repair_reason: Option<String>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn embed_to_domain(record: EmbedRecord) -> StorageResult<KnowledgeDocumentEmbed> {
    Ok(KnowledgeDocumentEmbed {
        embed_id: record.embed_id,
        rich_document_id: record_key(record.rich_document_id)?,
        block_id: record.block_id,
        ref_kind: record.ref_kind,
        ref_value: record.ref_value,
        caption: record.caption,
        repair_state: record.repair_state,
        repair_reason: record.repair_reason,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct BundleRecord {
    bundle_id: String,
    workspace_id: RecordId,
    kernel_task_run_id: String,
    session_run_id: String,
    allowed_context: JsonValue,
    context_hash: String,
    query_text: Option<String>,
    token_budget: Option<i64>,
    tokens_used: Option<i64>,
    build_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
}

fn bundle_to_domain(record: BundleRecord) -> StorageResult<KnowledgeContextBundle> {
    Ok(KnowledgeContextBundle {
        bundle_id: record.bundle_id,
        workspace_id: record_key(record.workspace_id)?,
        kernel_task_run_id: record.kernel_task_run_id,
        session_run_id: record.session_run_id,
        allowed_context: record.allowed_context,
        context_hash: record.context_hash,
        query_text: record.query_text,
        token_budget: opt_int_i32(record.token_budget, "token_budget")?,
        tokens_used: opt_int_i32(record.tokens_used, "tokens_used")?,
        build_receipt_event_id: opt_record_key(record.build_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct BundleItemRecord {
    bundle_id: RecordId,
    item_ordinal: i64,
    ref_kind: String,
    ref_id: String,
    retrieval_decision: String,
    relevance_score: Option<f64>,
    token_count: Option<i64>,
    citation: Option<String>,
    supported: bool,
    unsupported_reason: Option<String>,
}

fn bundle_item_to_domain(record: BundleItemRecord) -> StorageResult<KnowledgeContextBundleItem> {
    Ok(KnowledgeContextBundleItem {
        bundle_id: record_key(record.bundle_id)?,
        item_ordinal: int_i32(record.item_ordinal, "item_ordinal")?,
        ref_kind: record.ref_kind.parse()?,
        ref_id: record.ref_id,
        retrieval_decision: record.retrieval_decision.parse()?,
        relevance_score: record.relevance_score,
        token_count: opt_int_i32(record.token_count, "token_count")?,
        citation: record.citation,
        supported: record.supported,
        unsupported_reason: record.unsupported_reason,
    })
}

#[derive(SurrealValue)]
struct TraceRecord {
    trace_id: String,
    workspace_id: RecordId,
    retrieval_mode: String,
    mode_reason: String,
    query_text: Option<String>,
    bundle_id: Option<RecordId>,
    decisions: JsonValue,
    trace_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
}

fn trace_to_domain(record: TraceRecord) -> StorageResult<KnowledgeRetrievalTrace> {
    Ok(KnowledgeRetrievalTrace {
        trace_id: record.trace_id,
        workspace_id: record_key(record.workspace_id)?,
        retrieval_mode: record.retrieval_mode.parse()?,
        mode_reason: record.mode_reason,
        query_text: record.query_text,
        bundle_id: opt_record_key(record.bundle_id)?,
        decisions: record.decisions,
        trace_receipt_event_id: opt_record_key(record.trace_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct IdemKeyRecord {
    request_hash: String,
    result_ref_kind: String,
    result_ref_id: String,
}

#[derive(SurrealValue)]
struct LedgerAggregateRecord {
    aggregate_type: String,
    aggregate_id: String,
}

// ---------------------------------------------------------------------------
// Query plumbing: one bound query through the lifecycle lease, one result set.
// ---------------------------------------------------------------------------

type Binds = Vec<(String, SurrealValueData)>;

#[cfg(any(test, feature = "surreal-test-support"))]
tokio::task_local! {
    static KNOWLEDGE_QUERY_COUNT: Cell<usize>;
}

/// Measures actual queries crossing this module's embedded-store boundary for
/// one proof operation. Task-local scope prevents unrelated concurrent tests
/// or runtime work from contaminating the count.
#[cfg(any(test, feature = "surreal-test-support"))]
pub(super) async fn measure_knowledge_store_queries<F, Fut, T>(operation: F) -> (T, usize)
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    KNOWLEDGE_QUERY_COUNT
        .scope(Cell::new(0), async move {
            let output = operation().await;
            let count = KNOWLEDGE_QUERY_COUNT.with(Cell::get);
            (output, count)
        })
        .await
}

fn b(name: &str, value: impl SurrealValue) -> (String, SurrealValueData) {
    (name.to_owned(), value.into_value())
}

/// Runs one (possibly multi-statement) query and returns the rows of the
/// result set at `index`, without translating the error. Statement indexes
/// count every `;`-terminated statement including `BEGIN TRANSACTION`
/// (matching `storage/surreal/blocks.rs`); top-level `LET` is never used in
/// this module, so indexes stay mechanical.
async fn raw_rows_at<R>(
    storage: &SurrealStorage,
    statement: impl Into<String>,
    binds: Binds,
    index: usize,
) -> Result<Vec<R>, SurrealStorageError>
where
    R: SurrealValue + Send + 'static,
{
    raw_response(storage, statement, binds, move |response| {
        Ok(response.take(index)?)
    })
    .await
}

/// [`raw_rows_at`] for a caller that needs more than one result set: `decode` takes them.
async fn raw_response<R>(
    storage: &SurrealStorage,
    statement: impl Into<String>,
    binds: Binds,
    decode: impl FnOnce(&mut super::ObservedQueryResults) -> Result<R, SurrealStorageError>
        + Send
        + 'static,
) -> Result<R, SurrealStorageError>
where
    R: Send + 'static,
{
    let statement = statement.into();
    #[cfg(any(test, feature = "surreal-test-support"))]
    let _ = KNOWLEDGE_QUERY_COUNT.try_with(|count| count.set(count.get() + 1));
    // Bounded by `statement_timeout` inside `with_data_operation` (MT-142):
    // a timed-out attempt surfaces as the terminal `StatementTimeout`.
    storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                let mut query = database.client.query(statement);
                for (name, value) in binds {
                    query = query.bind((name, value));
                }
                let response =
                    observe_result("storage_query", super::query_with_document_stats(query))
                        .await?;
                let mut response = observe_result("storage_response_check", async {
                    meaningful_check(response)
                })
                .await?;
                observe_result("storage_response_decode", async { decode(&mut response) }).await
            })
        })
        .await
}

/// Surfaces the meaningful statement error of a failed multi-statement query.
///
/// When `COMMIT` fails the executor rewrites every prior result slot to the
/// generic `The query was not executed due to a failed transaction` text and
/// pushes the real cause on a trailing COMMIT row (`Cannot COMMIT: Transaction
/// conflict: ...`, `surrealdb-core-3.2.0/src/dbs/executor.rs:1476-1492`), so
/// the SDK's `check()` (first slot wins, `surrealdb-3.2.0/src/method/query.rs:496-509`)
/// would hide every engine conflict from the MT-142 retry classifier and every
/// guard code from `map_guarded_err`. Mirrors `decode_query_values` in
/// `storage/surreal.rs`.
fn meaningful_check(
    mut response: super::ObservedQueryResults,
) -> Result<super::ObservedQueryResults, SurrealStorageError> {
    let mut errors = response.take_errors().into_iter().collect::<Vec<_>>();
    if errors.is_empty() {
        return Ok(response);
    }
    errors.sort_by_key(|(statement_index, _)| *statement_index);
    let meaningful = errors
        .iter()
        .position(|(_, error)| {
            !error
                .to_string()
                .to_ascii_lowercase()
                .contains("query was not executed due to a failed transaction")
        })
        .unwrap_or(0);
    let (statement_index, error) = errors.swap_remove(meaningful);
    // Test builds and surreal-test-support integration binaries print the failing statement so a
    // union run records it (MT-154 diagnostic, IV); the product build only returns the error.
    #[cfg(any(test, feature = "surreal-test-support"))]
    eprintln!("knowledge-transactionfailed statement_index={statement_index} error={error}");
    #[cfg(not(any(test, feature = "surreal-test-support")))]
    let _ = statement_index;
    Err(error.into())
}

/// Runs one statement that returns no rows, under the same lease and bound.
async fn raw_execute(
    storage: &SurrealStorage,
    statement: impl Into<String>,
    binds: Binds,
) -> Result<(), SurrealStorageError> {
    let statement = statement.into();
    #[cfg(any(test, feature = "surreal-test-support"))]
    let _ = KNOWLEDGE_QUERY_COUNT.try_with(|count| count.set(count.get() + 1));
    storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                let mut query = database.client.query(statement);
                for (name, value) in binds {
                    query = query.bind((name, value));
                }
                let response =
                    observe_result("storage_query", super::query_with_document_stats(query))
                        .await?;
                observe_result("storage_response_check", async {
                    meaningful_check(response)
                })
                .await?;
                Ok(())
            })
        })
        .await
}

async fn query_rows<R>(
    storage: &SurrealStorage,
    statement: impl Into<String>,
    binds: Binds,
) -> StorageResult<Vec<R>>
where
    R: SurrealValue + Send + 'static,
{
    raw_rows_at(storage, statement, binds, 0)
        .await
        .map_err(map_err)
}

// Scoped producers create immutable ownership only with a new source; existing rows never gain it.
async fn owned_root_upsert_rows(
    storage: &SurrealStorage,
    statement: &str,
    mut binds: Binds,
) -> StorageResult<Vec<RootRecord>> {
    let Some(scope) = super::current_record_user_scope() else {
        return query_rows(storage, statement, binds).await;
    };
    binds.push(b(
        "creator",
        thing("authenticated_sessions", &scope.session_id),
    ));
    let mutation = statement
        .replace("RETURN UPDATE", "UPDATE")
        .replace("RETURN CREATE", "CREATE")
        .replace("RETURN AFTER", "RETURN NONE")
        .replace(
            "CONTENT { root_id:",
            "CONTENT { created_in_session_id: $creator, root_id:",
        );
    let sql = format!("BEGIN TRANSACTION; {mutation} IF array::len((UPDATE knowledge_source_roots SET display_name = $display_name WHERE workspace_id = $workspace AND repo_relative_path = $path RETURN VALUE id)) != 1 {{ THROW 'HSK-403-PROTECTED-RESOURCE'; }}; COMMIT TRANSACTION;");
    raw_execute(storage, sql, binds.clone())
        .await
        .map_err(map_err)?;
    query_rows(storage, "SELECT * FROM knowledge_source_roots WHERE workspace_id = $workspace AND repo_relative_path = $path;", binds).await
}

async fn query_first_row<R>(
    storage: &SurrealStorage,
    statement: impl Into<String>,
    binds: Binds,
) -> StorageResult<Option<R>>
where
    R: SurrealValue + Send + 'static,
{
    Ok(query_rows::<R>(storage, statement, binds)
        .await?
        .into_iter()
        .next())
}

// ---------------------------------------------------------------------------
// Rich-document projection fragments (MT-032). One statement each; used inside
// the create/save/rename transactions. The nested IF + THROW retains fail-closed
// identity behavior when an existing block does not match the expected owner.
// ---------------------------------------------------------------------------

const LOOM_PROJECTION_STATEMENT: &str = "IF (SELECT VALUE id FROM loom_blocks WHERE block_id = $doc_block_id LIMIT 1)[0] != NONE { IF (SELECT VALUE id FROM loom_blocks WHERE block_id = $doc_block_id AND workspace_id = $workspace AND content_type = 'note' LIMIT 1)[0] = NONE { THROW 'HSK-KRD-LOOM-IDENTITY'; }; UPDATE loom_blocks SET source_rich_document_id = type::record('knowledge_rich_documents', $doc_block_id), title = $doc_title, content_hash = $doc_content_sha256, derived_json = $doc_derived_json, last_actor_kind = $loom_actor_kind, last_actor_id = $loom_actor_id, edit_event_id = $loom_edit_event_id, updated_at = time::now() WHERE block_id = $doc_block_id RETURN NONE; } ELSE { CREATE type::record('loom_blocks', $doc_block_id) CONTENT { source_rich_document_id: type::record('knowledge_rich_documents', $doc_block_id), block_id: $doc_block_id, workspace_id: $workspace, content_type: 'note', title: $doc_title, content_hash: $doc_content_sha256, derived_json: $doc_derived_json, last_actor_kind: $loom_actor_kind, last_actor_id: $loom_actor_id, edit_event_id: $loom_edit_event_id } RETURN NONE; };";

/// Without a signed-in user the row carries no scope and no receipt, as before. If a signed-in principal without a
/// receipt of its own replaces a text, the earlier entry is emptied: its receipt is for the replaced text and names
/// somebody else. The document then waits, as an older one, for its creator or for the next save. As a signed-in user
/// the document writer is also the index writer: block, index row and receipt name this person and the present login.
/// A text that returns within one login repeats the idempotency key, so the statement then uses the receipt that exists.
const SEARCH_PROJECTION_STATEMENT: &str = "IF $doc_index_event = NONE { IF (SELECT VALUE id FROM loom_block_search_index WHERE block_id = type::record('loom_blocks', $doc_block_id) LIMIT 1)[0] != NONE { IF (SELECT VALUE id FROM loom_block_search_index WHERE block_id = type::record('loom_blocks', $doc_block_id) AND workspace_id = $workspace AND content_type = 'note' LIMIT 1)[0] = NONE { THROW 'HSK-KRD-SEARCH-IDENTITY'; }; UPDATE loom_block_search_index SET search_text = $doc_search_text, indexed_at = time::now() WHERE block_id = type::record('loom_blocks', $doc_block_id) RETURN NONE; IF $auth != NONE AND (SELECT VALUE index_event_id FROM loom_block_search_index WHERE block_id = type::record('loom_blocks', $doc_block_id) LIMIT 1)[0] != NONE { IF array::len((UPDATE loom_block_search_index SET owner_account_id = NONE, actor_principal_id = NONE, authenticated_session_id = NONE, access_space_id = NONE, source_content_hash = NONE, mutation_fingerprint = NONE, index_event_id = NONE, embedding = NONE, embedding_model = NONE, embedding_dimension = NONE WHERE block_id = type::record('loom_blocks', $doc_block_id) RETURN VALUE id)) != 1 OR array::len((UPDATE loom_blocks SET owner_account_id = NONE, actor_principal_id = NONE, authenticated_session_id = NONE, access_space_id = NONE WHERE block_id = $doc_block_id RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; } ELSE { CREATE type::record('loom_block_search_index', type::record('loom_blocks', $doc_block_id)) CONTENT { block_id: type::record('loom_blocks', $doc_block_id), workspace_id: $workspace, content_type: 'note', search_text: $doc_search_text } RETURN NONE; }; } ELSE { LET $index_row = (SELECT VALUE id FROM loom_block_search_index WHERE block_id = type::record('loom_blocks', $doc_block_id) LIMIT 1)[0]; IF $index_row != NONE AND array::len((SELECT VALUE id FROM $index_row WHERE workspace_id = $workspace AND content_type = 'note')) != 1 { THROW 'HSK-KRD-SEARCH-IDENTITY'; }; LET $doc_index_idempotency_key = $doc_index_event.idempotency_key; LET $index_receipts = (SELECT id, payload_hash FROM kernel_event_ledger WHERE idempotency_key = $doc_index_idempotency_key LIMIT 2); IF array::len($index_receipts) = 0 { IF array::len((CREATE type::record('kernel_event_ledger', $doc_index_event.event_id) CONTENT $doc_index_event RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; } ELSE IF array::len($index_receipts) != 1 OR $index_receipts[0].payload_hash != $doc_index_event.payload_hash { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE loom_blocks SET owner_account_id = $doc_index_content.owner_account_id, actor_principal_id = $doc_index_content.actor_principal_id, authenticated_session_id = $doc_index_content.authenticated_session_id, access_space_id = $doc_index_content.access_space_id WHERE block_id = $doc_block_id RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; LET $index_content = object::extend($doc_index_content, { index_event_id: IF array::len($index_receipts) = 0 { $doc_index_content.index_event_id } ELSE { $index_receipts[0].id } }); IF $index_row != NONE { IF array::len((UPDATE $index_row CONTENT $index_content RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; } ELSE { IF array::len((CREATE type::record('loom_block_search_index', $doc_block_id) CONTENT $index_content RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; };";

const LOOM_IDENTITY_GUARDS: [(&str, fn() -> StorageError); 2] = [
    ("HSK-KRD-LOOM-IDENTITY", || {
        StorageError::Conflict("rich document LoomBlock projection identity mismatch")
    }),
    ("HSK-KRD-SEARCH-IDENTITY", || {
        StorageError::Conflict("rich document LoomBlock search projection identity mismatch")
    }),
];

/// The index row and the receipt of a document's search text, written by the signed-in user. Both are absent without
/// one, and for a signed-in principal of a kind that no receipt can name.
type DocumentIndexWrite = (
    Option<super::loom_search::IndexContent>,
    Option<super::loom_search::KernelReceiptWrite>,
);

#[derive(SurrealValue)]
struct SignedInActor {
    actor_kind: String,
    actor_id: String,
}

/// Prepares the index row and the receipt for `search_text`, with the helper that Loom blocks use. The scope and the
/// actor come from the session that the database authenticated, never from the caller.
///
/// The product also signs in principals of the kind 'agent', which `KernelActor` does not have. Such a principal still
/// writes the document, but without a search receipt, because a receipt would have to name another kind.
pub(super) async fn document_index_write(
    storage: &SurrealStorage,
    workspace_id: &str,
    document_id: &str,
    content_sha256: &str,
    search_text: &str,
) -> StorageResult<DocumentIndexWrite> {
    use crate::kernel::KernelActor;
    if super::current_record_user_scope().is_none() {
        return Ok((None, None));
    }
    let workspace = workspace_id.to_owned();
    let (exact, actors) = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                let exact =
                    super::event_ledger::current_loom_exact_scope(&database, &workspace).await;
                let actors = database
                    .query_values::<SignedInActor, _>(
                        "RETURN [{ actor_kind: $auth.principal_id.actor_kind, actor_id: $auth.principal_id.actor_id }];",
                        serde_json::json!({}),
                    )
                    .await?;
                Ok((exact, actors))
            })
        })
        .await
        .map_err(map_err)?;
    let exact = exact?;
    let SignedInActor { actor_kind, actor_id: id } = actors
        .into_iter()
        .next()
        .ok_or(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"))?;
    let actor = match actor_kind.as_str() {
        "operator" => KernelActor::Operator(id),
        "system" => KernelActor::System(id),
        "session_broker" => KernelActor::SessionBroker(id),
        "model_adapter" => KernelActor::ModelAdapter(id),
        "toolgate" => KernelActor::ToolGate(id),
        "validation_runner" => KernelActor::ValidationRunner(id),
        "promotion_gate" => KernelActor::PromotionGate(id),
        _ => {
            tracing::info!(target: "handshake_core::document_index", outcome = "actor_kind_without_receipt",
                "a document is stored without a search receipt");
            return Ok((None, None));
        }
    };
    // `keyword_index` joins the text fields of a block. The title alone carries the document's search text here, so
    // the stored text stays byte-equal to `$doc_search_text`.
    let now = Utc::now();
    let block = crate::storage::LoomBlock {
        block_id: document_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        content_type: crate::storage::LoomBlockContentType::Note,
        document_id: None,
        asset_id: None,
        title: Some(search_text.to_owned()),
        original_filename: None,
        content_hash: Some(content_sha256.to_owned()),
        pinned: false,
        favorite: false,
        pin_order: None,
        journal_date: None,
        created_at: now,
        updated_at: now,
        imported_at: None,
        derived: crate::storage::LoomBlockDerived::default(),
    };
    let (content, event) = super::event_ledger::with_loom_session_receipt(
        actor,
        workspace_id.to_owned(),
        async { super::loom_search::keyword_index(&exact, &block) },
    )
    .await?;
    Ok((Some(content), Some(event)))
}

fn document_index_binds((content, event): DocumentIndexWrite) -> Binds {
    vec![b("doc_index_content", content), b("doc_index_event", event)]
}

/// Binds shared by every transaction embedding the two projection statements.
#[allow(clippy::too_many_arguments)]
fn projection_binds(
    document_id: &str,
    workspace: RecordId,
    title: &str,
    content_sha256: &str,
    derived_json: JsonValue,
    search_text: &str,
    loom_actor_kind: &str,
    loom_actor_id: Option<String>,
    index: DocumentIndexWrite,
) -> Binds {
    let mut binds = document_index_binds(index);
    binds.extend([
        b("doc_block_id", document_id.to_owned()),
        b("workspace", workspace),
        b("doc_title", title.to_owned()),
        b("doc_content_sha256", content_sha256.to_owned()),
        b("doc_derived_json", derived_json),
        b("doc_search_text", search_text.to_owned()),
        b("loom_actor_kind", loom_actor_kind.to_owned()),
        b("loom_actor_id", loom_actor_id),
        b("loom_edit_event_id", uuid::Uuid::now_v7().to_string()),
    ]);
    binds
}

fn loom_projection_inputs(
    title: &str,
    content_json: &JsonValue,
) -> StorageResult<(JsonValue, String)> {
    let (derived_json, search_text) = rich_document_loom_projection(title, content_json)?;
    let derived_json: JsonValue = serde_json::from_str(&derived_json)?;
    Ok((derived_json, search_text))
}

// ---------------------------------------------------------------------------
// MT-032 backlink rebuild: read + resolve inside the retried attempt (MT-142),
// then apply every write in ONE transaction so the rebuild stays crash-atomic.
// ---------------------------------------------------------------------------

fn delete_event_matches(
    stored: &RichDocumentDeleteEventRow,
    candidate: &super::event_ledger::LedgerWrite,
) -> bool {
    stored.event_version == candidate.event_version
        && stored.kernel_task_run_id == candidate.kernel_task_run_id
        && stored.session_run_id == candidate.session_run_id
        && stored.aggregate_type == candidate.aggregate_type
        && stored.aggregate_id == candidate.aggregate_id
        && stored.event_type == candidate.event_type
        && stored.actor_kind == candidate.actor_kind
        && stored.actor_id == candidate.actor_id
        && stored.causation_id == candidate.causation_id
        && stored.correlation_id == candidate.correlation_id
        && stored.payload_hash == candidate.payload_hash
        && stored.source_component == candidate.source_component
}

fn delete_outcome_from_tombstone(
    tombstone: RichDocumentDeleteTombstoneRow,
    receipt_event_id: &str,
) -> StorageResult<KnowledgeRichDocumentDeleteOutcome> {
    if tombstone.deleted_at.is_none()
        || tombstone
            .deleted_receipt_event_id
            .map(record_key)
            .transpose()?
            .as_deref()
            != Some(receipt_event_id)
    {
        return Err(StorageError::Database(
            "rich document delete receipt is not linked to its tombstone".to_owned(),
        ));
    }
    let stored = tombstone
        .projection_refs
        .as_array()
        .and_then(|refs| {
            refs.iter().find(|value| {
                value.get("kind").and_then(JsonValue::as_str)
                    == Some("rich_document_delete_outcome_v1")
                    && value.get("receipt_event_id").and_then(JsonValue::as_str)
                        == Some(receipt_event_id)
            })
        })
        .ok_or_else(|| {
            StorageError::Database(
                "rich document tombstone is missing its delete outcome".to_owned(),
            )
        })?;
    let backlinks_deleted = stored
        .get("backlinks_deleted")
        .and_then(JsonValue::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| {
            StorageError::Database(
                "rich document tombstone has an invalid backlink delete count".to_owned(),
            )
        })?;
    let source_marked_stale = stored
        .get("source_marked_stale")
        .and_then(JsonValue::as_bool)
        .ok_or_else(|| {
            StorageError::Database(
                "rich document tombstone has an invalid source outcome".to_owned(),
            )
        })?;
    let loom_block_deleted = stored
        .get("loom_block_deleted")
        .and_then(JsonValue::as_bool)
        .ok_or_else(|| {
            StorageError::Database("rich document tombstone has an invalid Loom outcome".to_owned())
        })?;
    Ok(KnowledgeRichDocumentDeleteOutcome {
        receipt_event_id: receipt_event_id.to_owned(),
        source_marked_stale,
        backlinks_deleted,
        loom_block_deleted,
    })
}

async fn read_rich_document_delete_replay(
    storage: &SurrealStorage,
    rich_document_id: &str,
    candidate: &super::event_ledger::LedgerWrite,
) -> StorageResult<Option<KnowledgeRichDocumentDeleteOutcome>> {
    let stored = query_first_row::<RichDocumentDeleteEventRow>(
        storage,
        "SELECT event_id, event_version, kernel_task_run_id, session_run_id, aggregate_type, \
         aggregate_id, event_type, actor_kind, actor_id, causation_id, correlation_id, \
         payload_hash, source_component FROM kernel_event_ledger \
         WHERE idempotency_key = $idempotency_key LIMIT 1;",
        vec![b("idempotency_key", candidate.idempotency_key.clone())],
    )
    .await?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    if !delete_event_matches(&stored, candidate) {
        return Err(StorageError::Conflict(
            "kernel event idempotency key was reused with different event content",
        ));
    }
    let tombstone = query_first_row::<RichDocumentDeleteTombstoneRow>(
        storage,
        "SELECT deleted_at, deleted_receipt_event_id, projection_refs \
         FROM knowledge_rich_documents WHERE rich_document_id = $doc_id LIMIT 1;",
        vec![b("doc_id", rich_document_id.to_owned())],
    )
    .await?
    .ok_or_else(|| {
        StorageError::Database(
            "rich document delete receipt exists without its tombstone".to_owned(),
        )
    })?;
    delete_outcome_from_tombstone(tombstone, &stored.event_id).map(Some)
}

impl SurrealDatabase {
    /// Bounded code-symbol lookup for the navigation API.
    ///
    /// The workspace/kind equality prefix is forced through the existing
    /// `idx_knowledge_entities_workspace_kind` index. Name, prefix, and path
    /// matching are then evaluated by SurrealDB before the ordered `LIMIT`, so
    /// callers never materialize every symbol in a workspace and false-positive
    /// candidates cannot consume the result bound.
    pub(crate) async fn lookup_knowledge_code_symbols(
        &self,
        workspace_id: &str,
        name: Option<&str>,
        prefix: Option<&str>,
        path: Option<&str>,
        limit: i64,
    ) -> StorageResult<Vec<KnowledgeEntity>> {
        const MAX_LIMIT: i64 = 500;
        let limit = limit.clamp(1, MAX_LIMIT);
        let name = name.unwrap_or_default();
        let prefix = prefix.unwrap_or_default().to_ascii_lowercase();
        let path = path.unwrap_or_default();

        // This expression exactly mirrors `symbol_simple_name` in the API:
        // take the last `#` segment, remove the `~` discriminator, then take
        // the last Rust `::` and JavaScript `.` path segments.
        let rows: Vec<EntityRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_entities WITH INDEX idx_knowledge_entities_workspace_kind \
             WHERE workspace_id = $workspace AND entity_kind = 'symbol' \
               AND ($name_enabled = false OR display_name = $name OR \
                    array::last(string::split(array::last(string::split(array::first(string::split(array::last(string::split(entity_key, '#')), '~')), '::')), '.')) = $name) \
               AND ($prefix_enabled = false OR string::starts_with(string::lowercase(display_name), $prefix) OR \
                    string::starts_with(string::lowercase(array::last(string::split(array::last(string::split(array::first(string::split(array::last(string::split(entity_key, '#')), '~')), '::')), '.'))), $prefix)) \
               AND ($path_enabled = false OR string::starts_with(entity_key, $rust_path) \
                    OR string::starts_with(entity_key, $typescript_path) \
                    OR string::starts_with(entity_key, $tsx_path) \
                    OR string::starts_with(entity_key, $javascript_path)) \
             ORDER BY entity_key ASC LIMIT $limit;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("name_enabled", !name.is_empty()),
                b("name", name.to_owned()),
                b("prefix_enabled", !prefix.is_empty()),
                b("prefix", prefix),
                b("path_enabled", !path.is_empty()),
                b("rust_path", format!("rust:{path}#")),
                b("typescript_path", format!("typescript:{path}#")),
                b("tsx_path", format!("tsx:{path}#")),
                b("javascript_path", format!("javascript:{path}#")),
                b("limit", limit),
            ],
        )
        .await?;
        rows.into_iter().map(entity_to_domain).collect()
    }

    /// Public code-symbol lookup retained for fixture and integration consumers.
    /// The argument order matches the former storage API while execution stays
    /// entirely inside the embedded SurrealDB query above.
    pub async fn lookup_code_symbols(
        &self,
        workspace_id: &str,
        name: Option<&str>,
        path: Option<&str>,
        prefix: Option<&str>,
        limit: i64,
    ) -> StorageResult<Vec<KnowledgeEntity>> {
        self.lookup_knowledge_code_symbols(workspace_id, name, prefix, path, limit)
            .await
    }

    /// `KnowledgeStore::save_knowledge_rich_document_version` that also writes `receipt` in the
    /// transaction of the save. The second value is the id of the stored receipt, and `None` when
    /// there was no receipt or the ledger permission refused it. `automatic` says that the app saved
    /// by itself: such a version takes the place of the previous automatic one of the same login
    /// ([`AUTOMATIC_SAVES_BECOME_ONE_VERSION_FOR`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn save_knowledge_rich_document_version_with_receipt(
        &self,
        rich_document_id: &str,
        expected_version: i64,
        content_json: &JsonValue,
        crdt_document_id: Option<&str>,
        crdt_snapshot_id: Option<&str>,
        promotion_receipt_event_id: Option<&str>,
        automatic: bool,
        receipt: Option<&NewKernelEvent>,
    ) -> StorageResult<(KnowledgeRichDocument, Option<String>)> {
        let next_version = checked_next_rich_document_version(expected_version)?;
        // Replay-safe in the API's sense: `expected_version` makes a re-run
        // succeed once or report the typed stale outcome (MT-142 item 4).
        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            rich_document_id.to_owned(),
        )];
        let replay_key = format!("krd-save:{rich_document_id}:{expected_version}");
        guarded_mutation(self, keys, replay_key, None, || {
            save_rich_document_version_transaction(
                self.storage(),
                rich_document_id,
                expected_version,
                next_version,
                content_json,
                crdt_document_id,
                crdt_snapshot_id,
                promotion_receipt_event_id,
                automatic,
                None,
                receipt,
            )
        })
        .await?
        .ok_or(StorageError::Database(
            "knowledge rich document save without an idempotency claim cannot lose a key race"
                .to_owned(),
        ))
    }

    /// Tombstone one live RichDocument and remove every addressable projection
    /// in the same embedded-Surreal transaction as its EventLedger receipt.
    ///
    /// `expected` is the API's preflight read. The mutation lock and the
    /// transaction guards revalidate every receipt-bearing identity dimension,
    /// so a concurrent save can never make the delete receipt describe stale
    /// document state. Exact EventLedger idempotency replays reuse the stored
    /// receipt; divergent reuse aborts before any tombstone or cleanup commits.
    pub async fn delete_knowledge_rich_document_atomic(
        &self,
        expected: &KnowledgeRichDocument,
        event: NewKernelEvent,
    ) -> StorageResult<KnowledgeRichDocumentDeleteOutcome> {
        if event.event_type != KernelEventType::KnowledgeRichDocumentDeleted
            || event.aggregate_type != "knowledge_rich_document"
            || event.aggregate_id != expected.rich_document_id
        {
            return Err(StorageError::Validation(
                "rich document delete receipt identity is invalid",
            ));
        }

        let (_, event) = super::event_ledger::prepare_event(event)?;
        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            expected.rich_document_id.clone(),
        )];
        let replay_key = format!("krd-delete:{}", event.idempotency_key);
        guarded_mutation(self, keys, replay_key, None, || {
            let event = event.clone();
            async move { self.delete_rich_document_attempt(expected, event).await }
        })
        .await
    }

    /// One attempt of the atomic delete: replay preflight, live compare, the
    /// guarded transaction and the receipt reconciliation all run inside the
    /// retried closure so a re-run observes what the winning writer committed.
    async fn delete_rich_document_attempt(
        &self,
        expected: &KnowledgeRichDocument,
        event: super::event_ledger::LedgerWrite,
    ) -> StorageResult<KnowledgeRichDocumentDeleteOutcome> {
        if let Some(outcome) =
            read_rich_document_delete_replay(self.storage(), &expected.rich_document_id, &event)
                .await?
        {
            return Ok(outcome);
        }
        let current = read_live_rich_document(self.storage(), &expected.rich_document_id)
            .await?
            .ok_or(StorageError::NotFound("knowledge rich document"))?;
        if current.workspace_id != expected.workspace_id
            || current.block_id != expected.block_id
            || current.title != expected.title
            || current.doc_version != expected.doc_version
            || current.content_sha256 != expected.content_sha256
        {
            return Err(StorageError::Conflict(
                "knowledge rich document changed before delete",
            ));
        }

        // The transaction stores its externally returned counts on the
        // tombstone after cleaning the contributing rows. That durable
        // outcome, linked to the EventLedger receipt, makes an exact replay
        // return byte-for-byte-equivalent semantics after the first commit.
        // The receipt is read before the UPDATE: inside a write the engine
        // refuses a login the index on `idempotency_key`, whose read
        // permission is conditional, and reads the whole ledger.
        let statement = "BEGIN TRANSACTION; \
            LET $delete_receipt_key = $event.idempotency_key; \
            IF (SELECT VALUE id FROM kernel_event_ledger \
                WHERE idempotency_key = $delete_receipt_key LIMIT 1)[0] != NONE { \
                LET $stored = (SELECT event_version, kernel_task_run_id, session_run_id, \
                    aggregate_type, aggregate_id, event_type, actor_kind, actor_id, causation_id, \
                    correlation_id, payload_hash, source_component FROM kernel_event_ledger \
                    WHERE idempotency_key = $delete_receipt_key LIMIT 1)[0]; \
                IF $stored.event_version != $event.event_version \
                    OR $stored.kernel_task_run_id != $event.kernel_task_run_id \
                    OR $stored.session_run_id != $event.session_run_id \
                    OR $stored.aggregate_type != $event.aggregate_type \
                    OR $stored.aggregate_id != $event.aggregate_id \
                    OR $stored.event_type != $event.event_type \
                    OR $stored.actor_kind != $event.actor_kind \
                    OR $stored.actor_id != $event.actor_id \
                    OR $stored.causation_id != $event.causation_id \
                    OR $stored.correlation_id != $event.correlation_id \
                    OR $stored.payload_hash != $event.payload_hash \
                    OR $stored.source_component != $event.source_component { \
                    THROW 'HSK-EVENT-LEDGER-IDEMPOTENCY-CONFLICT'; \
                }; \
                THROW 'HSK-KRD-DELETE-REPLAY'; \
            }; \
            IF array::len((SELECT id FROM $document WHERE deleted_at = NONE)) != 1 { \
                THROW 'HSK-KRD-DELETE-NOT-FOUND'; \
            }; \
            IF array::len((SELECT id FROM $document WHERE deleted_at = NONE \
                AND workspace_id = $workspace AND rich_document_id = $doc_id \
                AND title = $expected_title AND doc_version = $expected_doc_version \
                AND content_sha256 = $expected_content_sha256)) != 1 { \
                THROW 'HSK-KRD-DELETE-STALE'; \
            }; \
            IF array::len((SELECT id FROM $block WHERE workspace_id = $workspace \
                AND block_id = $doc_id AND content_type = 'note')) != 1 { \
                THROW 'HSK-KRD-LOOM-IDENTITY'; \
            }; \
            IF array::len((SELECT id FROM $search)) > 0 \
                AND array::len((SELECT id FROM $search WHERE workspace_id = $workspace \
                    AND block_id = $block AND content_type = 'note')) != 1 { \
                THROW 'HSK-KRD-SEARCH-IDENTITY'; \
            }; \
            IF array::len((SELECT id FROM $search)) = 0 { \
                CREATE $search CONTENT { block_id: $block, workspace_id: $workspace, \
                    content_type: 'note', search_text: '' } RETURN NONE; \
            }; \
            LET $affected_blocks = array::distinct(array::union( \
                (SELECT VALUE target_block_id FROM loom_edges WHERE workspace_id = $workspace \
                    AND source_block_id = $block AND target_block_id != $block), \
                (SELECT VALUE source_block_id FROM loom_edges WHERE workspace_id = $workspace \
                    AND target_block_id = $block AND source_block_id != $block) \
            )); \
            LET $unique_title = array::len((SELECT id FROM knowledge_rich_documents \
                WHERE workspace_id = $workspace AND title = $expected_title \
                    AND deleted_at = NONE)) = 1; \
            LET $sources = (SELECT VALUE id FROM knowledge_sources \
                WITH INDEX idx_knowledge_sources_rich_document \
                WHERE workspace_id = $workspace AND source_kind = 'rich_document' \
                    AND provenance.rich_document_id = $doc_id \
                    AND type::is_string(provenance.rich_document_id)); \
            LET $source_count = array::len($sources); \
            LET $backlink_count = array::len((SELECT id FROM knowledge_document_backlinks \
                WHERE workspace_id = $workspace AND (source_document_id = $document \
                    OR target = $doc_id OR ($unique_title AND target = $expected_title)))); \
            CREATE $event.record CONTENT { event_id: $event.event_id, \
                event_version: $event.event_version, \
                kernel_task_run_id: $event.kernel_task_run_id, \
                session_run_id: $event.session_run_id, aggregate_type: $event.aggregate_type, \
                aggregate_id: $event.aggregate_id, idempotency_key: $event.idempotency_key, \
                event_type: $event.event_type, actor_kind: $event.actor_kind, \
                actor_id: $event.actor_id, causation_id: $event.causation_id, \
                correlation_id: $event.correlation_id, payload_hash: $event.payload_hash, \
                source_component: $event.source_component, payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, \
                created_at: $event.created_at } RETURN NONE; \
            UPDATE $sources SET stale = true, updated_at = time::now() \
                WHERE workspace_id = $workspace AND source_kind = 'rich_document' \
                    AND provenance.rich_document_id = $doc_id RETURN AFTER; \
            DELETE knowledge_document_backlinks WHERE workspace_id = $workspace \
                AND (source_document_id = $document OR target = $doc_id \
                    OR ($unique_title AND target = $expected_title)) RETURN BEFORE; \
            DELETE knowledge_rich_document_drafts WHERE rich_document_id = $document; \
            DELETE loom_canvas_placements WHERE workspace_id = $workspace \
                AND placed_block_id = $block; \
            IF array::len(SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $workspace AND placed_block_id = $block LIMIT 1) != 0 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
            IF array::len((DELETE $block WHERE workspace_id = $workspace \
                AND block_id = $doc_id AND content_type = 'note' RETURN BEFORE)) != 1 { \
                THROW 'HSK-403-PROTECTED-RESOURCE'; \
            }; \
            FOR $affected IN $affected_blocks { \
                UPDATE loom_blocks SET \
                    mention_count = array::len((SELECT VALUE id FROM loom_edges \
                        WHERE workspace_id = $workspace AND source_block_id = $affected \
                            AND edge_type = 'mention')), \
                    tag_count = array::len((SELECT VALUE id FROM loom_edges \
                        WHERE workspace_id = $workspace AND source_block_id = $affected \
                            AND edge_type = 'tag')), \
                    backlink_count = array::len((SELECT VALUE id FROM loom_edges \
                        WHERE workspace_id = $workspace AND target_block_id = $affected \
                            AND edge_type IN ['mention', 'tag'])) \
                    WHERE workspace_id = $workspace AND id = $affected RETURN NONE; \
            }; \
            LET $delete_receipt_id = (SELECT VALUE id FROM kernel_event_ledger \
                WHERE idempotency_key = $delete_receipt_key LIMIT 1)[0]; \
            IF array::len((UPDATE $document SET deleted_at = time::now(), \
                deleted_receipt_event_id = $delete_receipt_id, \
                projection_refs = array::append(projection_refs, { \
                    kind: 'rich_document_delete_outcome_v1', \
                    receipt_event_id: $event.event_id, \
                    source_marked_stale: $source_count > 0, \
                    backlinks_deleted: $backlink_count, \
                    loom_block_deleted: true \
                }), \
                updated_at = time::now() WHERE deleted_at = NONE RETURN AFTER)) != 1 { \
                THROW 'HSK-KRD-DELETE-NOT-FOUND'; \
            }; \
            ";
        // `$unique_title` above reads OTHER documents' title rows, which this
        // transaction would otherwise never write: on the pinned engine only
        // written keys are validated at commit
        // (`surrealdb-core-3.2.0/src/kvs/rocksdb/mod.rs:2133-2138`), so a
        // concurrent rename or create into this title could commit invisibly
        // and leave the widened backlink DELETE - and the `backlinks_deleted`
        // count stamped on the durable tombstone - decided from a stale
        // snapshot. Writing this title's anchor puts the decision in the write
        // set, so those operations collide and the loser re-reads
        // (review finding R1-1-2, remediation (b)). MT-152 I-152-1: the same
        // write then reclaims the anchor when this tombstone removed the last
        // live holder of the title (see `TitleAnchor`).
        let anchor = title_anchor(&current.workspace_id, &current.title);
        let anchor_statement = title_anchor_reclaim_statement(TITLE_ANCHOR_SLOT_CURRENT);
        let statement = format!("{statement}{anchor_statement} COMMIT TRANSACTION;");
        let mut binds = vec![
            b(
                "document",
                thing(KNOWLEDGE_RICH_DOCUMENTS_TABLE, &current.rich_document_id),
            ),
            b("workspace", thing(WORKSPACES_TABLE, &current.workspace_id)),
            b("block", thing(LOOM_BLOCKS_TABLE, &current.block_id)),
            b(
                "search",
                thing("loom_block_search_index", &current.block_id),
            ),
            b("doc_id", current.rich_document_id),
            b("expected_title", current.title),
            b("expected_doc_version", current.doc_version),
            b("expected_content_sha256", current.content_sha256),
            b("event", event.clone()),
        ];
        binds.extend(title_anchor_binds(TITLE_ANCHOR_SLOT_CURRENT, &anchor));

        let replay_event = event;
        let result: Result<(), SurrealStorageError> =
            delete_owned_document_execute(self.storage(), statement, binds).await;
        if let Err(error) = result {
            // A second process can commit the exact operation between this
            // process's replay preflight and BEGIN. Reconcile every failure
            // against the canonical receipt+tombstone pair before classifying
            // the transaction error.
            if let Some(outcome) = read_rich_document_delete_replay(
                self.storage(),
                &expected.rich_document_id,
                &replay_event,
            )
            .await?
            {
                return Ok(outcome);
            }
            return Err(map_guarded_err(
                error,
                &[
                    ("HSK-KRD-DELETE-NOT-FOUND", || {
                        StorageError::NotFound("knowledge rich document")
                    }),
                    ("HSK-KRD-DELETE-STALE", || {
                        StorageError::Conflict("knowledge rich document changed before delete")
                    }),
                    LOOM_IDENTITY_GUARDS[0],
                    LOOM_IDENTITY_GUARDS[1],
                    ("HSK-EVENT-LEDGER-IDEMPOTENCY-CONFLICT", || {
                        StorageError::Conflict(
                            "kernel event idempotency key was reused with different event content",
                        )
                    }),
                ],
            ));
        }
        read_rich_document_delete_replay(self.storage(), &expected.rich_document_id, &replay_event)
            .await?
            .ok_or_else(|| {
                StorageError::Database(
                    "rich document delete committed without a replayable receipt".to_owned(),
                )
            })
    }
}

async fn delete_owned_document_execute(
    storage: &SurrealStorage,
    statement: String,
    mut binds: Binds,
) -> Result<(), SurrealStorageError> {
    let Some(scope) = super::current_record_user_scope() else {
        return raw_execute(storage, statement, binds).await;
    };
    binds.extend([
        b(
            "creator",
            thing("authenticated_sessions", &scope.session_id),
        ),
        b(
            "owned_resource",
            thing("protected_resources", &scope.resource_id),
        ),
        b(
            "authorizing_grant",
            opt_thing("resource_grants", scope.grant_id.as_deref()),
        ),
    ]);
    // Do not call mt120_document_access directly as a record user: it traverses
    // protected_resources.external_resource_id, whose SELECT permission is NONE.
    // The mandatory tombstone UPDATE invokes mt120_knowledge_rich_documents_update_guard
    // with event permissions, checking mt120_document_delete on BOTH row versions.
    // That guard enforces live delete authority and receipt identity; any denial
    // rolls back this entire transaction, including all earlier projection writes.
    // MT-172: the same function decides about the folder memberships, the origin and the edges of the block. The
    // DELETE of the block asks it first and finds no row on a refusal; the block was read above in this transaction,
    // so that result is a refusal and not a wrong identity.
    // Keep the caller/receipt bindings here and the revocation write anchors below.
    let guard = "IF $creator != $auth.id { THROW 'HSK-403-PROTECTED-RESOURCE:delete-session'; }; IF $event.authority_resource_id != $owned_resource OR $event.authority_session_id != $auth.id { THROW 'HSK-403-PROTECTED-RESOURCE:delete-event-authority'; }; IF $event.authority_action != 'delete' OR $event.authority_capability_id != 'fs.write' { THROW 'HSK-403-PROTECTED-RESOURCE:delete-event-action'; }; IF $block.source_rich_document_id != $document OR $block.content_hash != $document.content_sha256 { THROW 'HSK-403-PROTECTED-RESOURCE'; };";
    let anchors = "LET $creator_account = $creator.account_id; LET $creator_principal = $creator.principal_id; LET $creator_space = $creator.access_space_id; IF $authorizing_grant = NONE { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator_account SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator_principal SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator_space SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $owned_resource SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $authorizing_grant SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };";
    // Surreal 3.2 classifies a standalone parameter-field IF/LET as Root context,
    // but dereferencing record fields (including $auth.id) requires Database context.
    // Keep the unchanged guards and anchor UPDATEs in one block: its write statements
    // establish Database context for every preceding guard and anchor dereference.
    let statement = statement.replacen(
        "BEGIN TRANSACTION;",
        &format!("BEGIN TRANSACTION; {{ {guard} {anchors} }};"),
        1,
    );
    raw_execute(storage, statement, binds).await
}

/// Extracts the initial backlink upserts from a document's content, exactly
/// as the removed create-transaction did.
fn extract_backlink_upserts(
    document: &KnowledgeRichDocument,
) -> StorageResult<Vec<UpsertKnowledgeDocumentBacklink>> {
    let tree = crate::knowledge_document::block_tree::BlockTree::from_document_json(
        &document.rich_document_id,
        &document.schema_version,
        &document.content_json,
    )
    .map_err(|_| StorageError::Validation("knowledge rich document block tree is malformed"))?;
    let references = crate::knowledge_document::backlink::DocumentLinkReferences::extract(&tree);
    Ok(references
        .references
        .into_iter()
        .map(|reference| UpsertKnowledgeDocumentBacklink {
            workspace_id: document.workspace_id.clone(),
            relationship_id: reference.relationship_id,
            source_document_id: document.rich_document_id.clone(),
            link_kind: reference.kind.as_str().to_string(),
            target: reference.target,
            block_id: reference.block_id,
        })
        .collect())
}

/// MT-032 create transaction: authority row, version 1, same-id Loom
/// projection, search projection, and initial backlinks become durable in one
/// transaction, together with the MT-142 title write anchor (see
/// [`TitleAnchor`]). Runs inside a retried attempt, so the backlink target
/// resolution below is re-read on every attempt. Target liveness is not
/// revalidated inside the transaction: a target deleted between resolution and
/// commit leaves derived backlink data that the next save rebuilds. That
/// staleness is accepted by decision `MT-142-D-006-DERIVED-BACKLINK-STALENESS`
/// in `.GOV/task_packets/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1/MT-142.json`,
/// which covers derived backlink and Loom-edge rows only.
async fn create_rich_document_transaction(
    storage: &SurrealStorage,
    new_document: &NewKnowledgeRichDocument,
    title_anchor: &TitleAnchor,
    profile_can_read_fs: Option<bool>,
) -> StorageResult<KnowledgeRichDocument> {
    if new_document.title.trim() != new_document.title || new_document.title.is_empty() {
        return Err(StorageError::Validation(
            "knowledge rich document title must be non-empty and trimmed",
        ));
    }
    if new_document.schema_version.trim() != new_document.schema_version
        || new_document.schema_version.is_empty()
    {
        return Err(StorageError::Validation(
            "knowledge rich document schema_version must be non-empty and trimmed",
        ));
    }
    let authority_label = new_document
        .authority_label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("promoted");
    if !matches!(authority_label, "draft" | "promoted" | "archived") {
        return Err(StorageError::Validation(
            "knowledge rich document authority_label must be draft|promoted|archived",
        ));
    }
    if new_document.owner_actor_kind.is_some() != new_document.owner_actor_id.is_some() {
        return Err(StorageError::Validation(
            "knowledge rich document owner_actor_kind and owner_actor_id must be set together",
        ));
    }
    let rich_document_id = new_knowledge_id("KRD");
    let content_sha256 = knowledge_canonical_json_sha256(&new_document.content_json);
    let (derived_json, search_text) =
        loom_projection_inputs(&new_document.title, &new_document.content_json)?;
    let loom_actor_kind = match new_document.owner_actor_kind.as_deref() {
        Some("system" | "local_model" | "cloud_model") => "SYSTEM",
        _ => "HUMAN",
    };

    // The document does not exist yet, so the prior backlink state is empty;
    // the initial reference set comes from the new content.
    let pending = KnowledgeRichDocument {
        rich_document_id: rich_document_id.clone(),
        block_id: rich_document_id.clone(),
        workspace_id: new_document.workspace_id.clone(),
        document_id: new_document.document_id.clone(),
        title: new_document.title.clone(),
        schema_version: new_document.schema_version.clone(),
        doc_version: 1,
        content_json: new_document.content_json.clone(),
        content_sha256: content_sha256.clone(),
        crdt_document_id: new_document.crdt_document_id.clone(),
        crdt_snapshot_id: new_document.crdt_snapshot_id.clone(),
        promotion_receipt_event_id: new_document.promotion_receipt_event_id.clone(),
        projection_refs: JsonValue::Array(Vec::new()),
        project_ref: new_document.project_ref.clone(),
        folder_ref: new_document.folder_ref.clone(),
        authority_label: authority_label.to_owned(),
        owner_actor_kind: new_document.owner_actor_kind.clone(),
        owner_actor_id: new_document.owner_actor_id.clone(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let upserts = extract_backlink_upserts(&pending)?;
    let resolved = resolve_backlink_rows(
        storage,
        &new_document.workspace_id,
        &rich_document_id,
        upserts,
        &HashMap::new(),
        &[],
        profile_can_read_fs,
    )
    .await?;
    let affected_blocks: BTreeSet<String> = resolved
        .iter()
        .filter(|row| row.project_to_loom)
        .map(|row| row.target.clone())
        .chain(std::iter::once(rich_document_id.clone()))
        .collect();

    // Statements: BEGIN(0) CREATE doc(1) loom(2) search(3) version(4)
    // backlink writes(5..9) title anchor(10) COMMIT. The document row is read
    // back from index 1, so appending the anchor keeps every index stable.
    let anchor_statement = title_anchor_statement(TITLE_ANCHOR_SLOT_CURRENT);
    let index = document_index_write(
        storage,
        &new_document.workspace_id,
        &rich_document_id,
        &content_sha256,
        &search_text,
    )
    .await?;
    let statement = format!(
        "BEGIN TRANSACTION;\n\
         CREATE type::record('knowledge_rich_documents', $doc_id) CONTENT {{ rich_document_id: $doc_id, workspace_id: $workspace, document_id: $legacy_document_id, title: $doc_title, schema_version: $schema_version, content_json: $content_json, content_sha256: $doc_content_sha256, crdt_document_id: $crdt_document_id, crdt_snapshot_id: $crdt_snapshot_id, promotion_receipt_event_id: $promotion_receipt, project_ref: $project_ref, folder_ref: $folder_ref, authority_label: $authority_label, owner_actor_kind: $owner_actor_kind, owner_actor_id: $owner_actor_id }} RETURN AFTER;\n\
         {LOOM_PROJECTION_STATEMENT}\n\
         {SEARCH_PROJECTION_STATEMENT}\n\
         CREATE knowledge_rich_document_versions CONTENT {{ rich_document_id: type::record('knowledge_rich_documents', $doc_id), doc_version: 1, schema_version: $schema_version, content_json: $content_json, content_sha256: $doc_content_sha256, crdt_snapshot_id: $crdt_snapshot_id, promotion_receipt_event_id: $promotion_receipt }} RETURN NONE;\n\
         {BACKLINK_WRITE_STATEMENTS}\n\
         {anchor_statement}\n\
         COMMIT TRANSACTION;"
    );
    let mut binds = vec![
        b("doc_id", rich_document_id.clone()),
        b(
            "legacy_document_id",
            opt_thing(DOCUMENTS_TABLE, new_document.document_id.as_deref()),
        ),
        b("schema_version", new_document.schema_version.clone()),
        b("content_json", new_document.content_json.clone()),
        b("crdt_document_id", new_document.crdt_document_id.clone()),
        b("crdt_snapshot_id", new_document.crdt_snapshot_id.clone()),
        b(
            "promotion_receipt",
            opt_thing(
                KERNEL_EVENT_LEDGER_TABLE,
                new_document.promotion_receipt_event_id.as_deref(),
            ),
        ),
        b("project_ref", new_document.project_ref.clone()),
        b("folder_ref", new_document.folder_ref.clone()),
        b("authority_label", authority_label.to_owned()),
        b("owner_actor_kind", new_document.owner_actor_kind.clone()),
        b("owner_actor_id", new_document.owner_actor_id.clone()),
    ];
    binds.extend(projection_binds(
        &rich_document_id,
        thing(WORKSPACES_TABLE, &new_document.workspace_id),
        &new_document.title,
        &content_sha256,
        derived_json,
        &search_text,
        loom_actor_kind,
        new_document.owner_actor_id.clone(),
        index,
    ));
    binds.extend(backlink_write_binds(
        thing(WORKSPACES_TABLE, &new_document.workspace_id),
        &rich_document_id,
        &resolved,
        &affected_blocks,
    ));
    binds.extend(title_anchor_binds(TITLE_ANCHOR_SLOT_CURRENT, title_anchor));
    // `projection_binds` and `backlink_write_binds` both carry `workspace`;
    // duplicate bind names would overwrite with the identical value, which is
    // harmless, but deduplicate for determinism.
    binds = dedup_binds(binds);

    let rows: Vec<RichDocRecord> =
        create_owned_document_rows(storage, statement, binds, &rich_document_id)
            .await
            .map_err(|error| {
                map_guarded_err(
                    error,
                    &[
                        LOOM_IDENTITY_GUARDS[0],
                        LOOM_IDENTITY_GUARDS[1],
                        BACKLINK_GUARDS[0],
                    ],
                )
            })?;
    rows.into_iter()
        .next()
        .ok_or(StorageError::Database(
            "knowledge rich document CREATE returned no record".to_owned(),
        ))
        .and_then(rich_document_to_domain)
}

/// The record-user transaction creates the source and its exact initial authority together.
/// Immutable source/session and creator-grant bindings prevent adoption and re-granting.
async fn create_owned_document_rows(
    storage: &SurrealStorage,
    statement: String,
    mut binds: Binds,
    document_id: &str,
) -> Result<Vec<RichDocRecord>, SurrealStorageError> {
    let Some(scope) = super::current_record_user_scope() else {
        return raw_rows_at(storage, statement, binds, 1).await;
    };
    let resource_id = uuid::Uuid::now_v7().to_string();
    binds.extend([
        b(
            "creator",
            thing("authenticated_sessions", &scope.session_id),
        ),
        b("parent", thing("protected_resources", &scope.resource_id)),
        b(
            "authorizing_grant",
            opt_thing("resource_grants", scope.grant_id.as_deref()),
        ),
        b("owned_resource", thing("protected_resources", &resource_id)),
        b(
            "owned_grant",
            thing("resource_grants", &uuid::Uuid::now_v7().to_string()),
        ),
        b(
            "locator_hash",
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                format!("rich_document:{document_id}").as_bytes(),
            )),
        ),
    ]);
    let guard = "IF $creator != $auth.id OR !fn::mt109_live_session() { THROW 'HSK-403-PROTECTED-RESOURCE'; };";
    let authority_rows = "CREATE $owned_resource SET resource_kind = 'rich_document', external_resource_id = $doc_id, owner_account_id = $creator.account_id, created_by_principal_id = $creator.principal_id, created_in_session_id = $creator.id, creator_grant_id = $owned_grant, access_space_id = $creator.access_space_id, parent_resource_id = $parent, schema_version = 1, lifecycle_state = 'active', policy_version = $creator.policy_version, classification = 'account_private', storage_locator_hash = $locator_hash, created_at = time::now(), updated_at = time::now(); CREATE $owned_grant SET account_id = $creator.account_id, principal_id = $creator.principal_id, access_space_id = $creator.access_space_id, resource_id = $owned_resource, actions = ['read', 'create', 'update', 'delete'], capability_ids = ['fs.read', 'fs.write'], delegation_chain = $creator.delegation_chain, status = 'active', grant_version = 1, policy_version = $creator.policy_version, expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now();";
    let early_required_rows = "IF array::len((SELECT VALUE id FROM knowledge_rich_documents WHERE rich_document_id = $doc_id AND workspace_id = $workspace AND content_sha256 = $doc_content_sha256 AND doc_version = 1 AND created_in_session_id = $creator)) != 1 OR array::len((SELECT VALUE id FROM $owned_resource WHERE resource_kind = 'rich_document' AND owner_account_id = $creator.account_id AND created_by_principal_id = $creator.principal_id AND created_in_session_id = $creator AND creator_grant_id = $owned_grant AND access_space_id = $creator.access_space_id AND parent_resource_id = $parent AND lifecycle_state = 'active')) != 1 OR array::len((SELECT VALUE id FROM $owned_grant WHERE account_id = $creator.account_id AND principal_id = $creator.principal_id AND access_space_id = $creator.access_space_id AND resource_id = $owned_resource AND actions = ['read', 'create', 'update', 'delete'] AND capability_ids = ['fs.read', 'fs.write'] AND delegation_chain = $creator.delegation_chain AND status = 'active')) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };";
    // Direct calls to mt120_document_access cannot read hidden authority fields
    // under record-user permissions. Revalidate target write authority through
    // the exact rich-document projection's table permission instead. This no-op
    // preserves its counters; a silent denial must abort the entire create.
    let target_guard = "FOR $target IN $affected_blocks { IF $target != $doc_id { IF array::len((UPDATE type::record('loom_blocks', $target) SET backlink_count = backlink_count WHERE workspace_id = $workspace AND block_id = $target AND content_type = 'note' AND (source_rich_document_id = type::record('knowledge_rich_documents', $target) OR source_rich_document_id = NONE) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; };";
    let anchors = "LET $creator_account = $creator.account_id; LET $creator_principal = $creator.principal_id; LET $creator_space = $creator.access_space_id; IF $authorizing_grant = NONE { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator_account SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator_principal SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $creator_space SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $parent SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; IF array::len((UPDATE $authorizing_grant SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };";
    let required_rows = "IF array::len((SELECT VALUE id FROM $owned_resource)) != 1 OR array::len((SELECT VALUE id FROM $owned_grant)) != 1 OR array::len((SELECT VALUE id FROM knowledge_rich_documents WHERE rich_document_id = $doc_id AND content_sha256 = $doc_content_sha256 AND doc_version = 1)) != 1 OR array::len((SELECT VALUE id FROM knowledge_rich_document_versions WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND doc_version = 1 AND content_sha256 = $doc_content_sha256)) != 1 OR array::len((SELECT VALUE id FROM loom_blocks WHERE block_id = $doc_id AND source_rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND content_hash = $doc_content_sha256)) != 1 OR array::len((SELECT VALUE id FROM loom_block_search_index WHERE block_id = type::record('loom_blocks', $doc_id) AND search_text = $doc_search_text)) != 1 OR array::len((SELECT VALUE id FROM knowledge_rich_document_title_anchors WHERE anchor_key = $anchor_key_current AND last_rich_document_id = $doc_id AND claim_nonce = $anchor_nonce_current)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; FOR $row IN $backlink_rows { IF array::len((SELECT VALUE id FROM knowledge_document_backlinks WHERE backlink_id = $row.backlink_id AND source_document_id = type::record('knowledge_rich_documents', $doc_id))) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; FOR $row IN $loom_edge_rows { LET $link_edge_id = $row.relationship_id; IF array::len((SELECT VALUE id FROM loom_edges WHERE edge_id = $link_edge_id AND source_document_id = $doc_id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; };";
    let statement = statement
        .replacen(
            "BEGIN TRANSACTION;",
            &format!("BEGIN TRANSACTION; {guard}"),
            1,
        )
        .replacen(
            "rich_document_id: $doc_id, workspace_id:",
            "created_in_session_id: $creator, rich_document_id: $doc_id, workspace_id:",
            1,
        )
        .replacen(
            "RETURN AFTER;",
            &format!("RETURN NONE; {authority_rows} {early_required_rows}"),
            1,
        )
        .replacen(
            "COMMIT TRANSACTION;",
            &format!("{target_guard} {anchors} {required_rows} COMMIT TRANSACTION;"),
            1,
        );
    if let Err(error) = observe_result(
        "create_owned_transaction",
        raw_execute(storage, statement, binds),
    )
    .await
    {
        #[cfg(any(test, feature = "surreal-test-support"))]
        eprintln!("owned-rich-document-create transactionfailed error={error}");
        return Err(error);
    }
    observe_result(
        "create_owned_result_read",
        raw_rows_at(
            storage,
            "SELECT * FROM type::record('knowledge_rich_documents', $doc_id);",
            vec![b("doc_id", document_id.to_owned())],
            0,
        ),
    )
    .await
}

fn dedup_binds(binds: Binds) -> Binds {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(binds.len());
    // Keep the LAST occurrence of every name so later bind groups win, then
    // restore the original relative order.
    for (name, value) in binds.into_iter().rev() {
        if seen.insert(name.clone()) {
            out.push((name, value));
        }
    }
    out.reverse();
    out
}

/// Optional idempotency-key claim appended inside the save transaction
/// (MT-062): the write and the key row commit or roll back together.
struct IdempotentSaveClaim {
    idempotency_key: String,
    workspace_key: String,
    request_hash: String,
    result_ref_id: String,
}

const IDEMPOTENCY_CLAIM_STATEMENT: &str = "IF (SELECT VALUE id FROM $idem_key_record)[0] = NONE { CREATE $idem_key_record CONTENT { idempotency_key: $idempotency_key, workspace_id: $idem_workspace, operation_kind: $idem_operation_kind, request_hash: $idem_request_hash, result_ref_kind: $idem_result_ref_kind, result_ref_id: $idem_result_ref_id, rich_document_id: $idem_document } RETURN NONE; } ELSE { THROW 'HSK-KIDEM-RACE'; };";

fn checked_next_rich_document_version(expected_version: i64) -> StorageResult<i64> {
    expected_version
        .checked_add(1)
        .ok_or(StorageError::Validation(
            "knowledge rich document version cannot exceed i64::MAX",
        ))
}

fn idempotency_claim_binds(
    idempotency_key: &str,
    workspace_key: &str,
    operation_kind: &str,
    request_hash: &str,
    result_ref_kind: &str,
    result_ref_id: &str,
    rich_document_id: Option<&str>,
) -> Binds {
    vec![
        b(
            "idem_key_record",
            thing("knowledge_idempotency_keys", idempotency_key),
        ),
        b("idempotency_key", idempotency_key.to_owned()),
        b("idem_workspace", thing(WORKSPACES_TABLE, workspace_key)),
        b("idem_operation_kind", operation_kind.to_owned()),
        b("idem_request_hash", request_hash.to_owned()),
        b("idem_result_ref_kind", result_ref_kind.to_owned()),
        b("idem_result_ref_id", result_ref_id.to_owned()),
        b(
            "idem_document",
            opt_thing("knowledge_rich_documents", rich_document_id),
        ),
    ]
}

/// Optimistic-concurrency save shared by the plain and idempotent paths.
/// Returns `Ok(None)` when the appended idempotency-key claim lost its race:
/// the transaction aborted, so nothing was written (the caller re-reads the
/// winner's committed result). Runs inside a retried attempt: the live read,
/// the stale pre-check and the compare-and-set transaction all repeat, so a
/// re-run after an engine commit conflict either succeeds once or reports the
/// typed stale outcome (MT-142 item 4).
#[allow(clippy::too_many_arguments)]
/// Returns the saved document and the id of `receipt`, when the store wrote it.
///
/// `receipt` is written by the same transaction, under the same signed-in user and the same ledger
/// permission as an append of its own: document and receipt are stored together or not at all.
/// A receipt that this permission refuses writes nothing and does not stop the save.
/// How long the automatic saves of one login replace each other in the history of a note. It counts from the
/// first of them, so uninterrupted typing still leaves a version every five minutes.
const AUTOMATIC_SAVES_BECOME_ONE_VERSION_FOR: &str = "5m";

async fn save_rich_document_version_transaction(
    storage: &SurrealStorage,
    rich_document_id: &str,
    expected_version: i64,
    next_version: i64,
    content_json: &JsonValue,
    crdt_document_id: Option<&str>,
    crdt_snapshot_id: Option<&str>,
    promotion_receipt_event_id: Option<&str>,
    automatic: bool,
    claim: Option<IdempotentSaveClaim>,
    receipt: Option<&NewKernelEvent>,
) -> StorageResult<Option<(KnowledgeRichDocument, Option<String>)>> {
    let current = read_live_rich_document(storage, rich_document_id)
        .await?
        .ok_or(StorageError::NotFound("knowledge rich document"))?;
    if current.doc_version == expected_version
        && rich_document_crdt_id_change_requested(
            current.crdt_document_id.as_deref(),
            crdt_document_id,
        )
    {
        return Err(StorageError::Validation(
            "knowledge rich document crdt_document_id cannot change once set",
        ));
    }
    if current.doc_version != expected_version {
        return Err(StorageError::Conflict(
            "knowledge rich document version conflict: expected_version is stale",
        ));
    }

    let content_sha256 = knowledge_canonical_json_sha256(content_json);
    let (derived_json, search_text) = loom_projection_inputs(&current.title, content_json)?;
    let index = document_index_write(
        storage,
        &current.workspace_id,
        rich_document_id,
        &content_sha256,
        &search_text,
    )
    .await?;

    // Statements: BEGIN(0) guarded-update(1) loom(2) search(3) version(4)
    // draft-delete(5) [claim] [receipt] final-select [replace] COMMIT.
    let claim_statement = if claim.is_some() {
        IDEMPOTENCY_CLAIM_STATEMENT
    } else {
        ""
    };
    let receipt_index = receipt.map(|_| if claim.is_some() { 7 } else { 6 });
    let final_select_index = 6 + usize::from(claim.is_some()) + usize::from(receipt.is_some());
    let receipt_statement = receipt.map_or_else(String::new, |_| {
        format!(
            "{} RETURN VALUE event_id;",
            super::event_ledger::CREATE_LEDGER_ROW.replace("$event.", "$save_receipt.")
        )
    });
    // A version that a snapshot, a promotion or an idempotency key refers to is not an automatic one, so it stays.
    let automatic = automatic
        && crdt_snapshot_id.is_none()
        && promotion_receipt_event_id.is_none()
        && claim.is_none();
    let (automatic_fields, replace_statement) = if automatic {
        const VERSION: &str = "FROM knowledge_rich_document_versions WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND doc_version";
        const OWN: &str = "automatic_in_session_id != NONE AND automatic_in_session_id = $auth.id";
        (
            format!(", automatic_in_session_id: $auth.id, automatic_since: (SELECT VALUE automatic_since {VERSION} = $expected_version AND {OWN} AND automatic_since > time::now() - {AUTOMATIC_SAVES_BECOME_ONE_VERSION_FOR} LIMIT 1)[0] ?? time::now()"),
            format!("DELETE {VERSION} = $expected_version AND {OWN} AND automatic_since = (SELECT VALUE automatic_since {VERSION} = $next_version LIMIT 1)[0];\n"),
        )
    } else {
        (String::new(), String::new())
    };
    let statement = format!(
        "BEGIN TRANSACTION;\n\
         IF array::len((UPDATE type::record('knowledge_rich_documents', $doc_id) SET doc_version = $next_version, content_json = $content_json, content_sha256 = $doc_content_sha256, crdt_document_id = $crdt_document_id ?? crdt_document_id, crdt_snapshot_id = $crdt_snapshot_id, promotion_receipt_event_id = $promotion_receipt, updated_at = time::now() WHERE rich_document_id = $doc_id AND doc_version = $expected_version AND deleted_at = NONE AND ($crdt_document_id = NONE OR crdt_document_id = NONE OR crdt_document_id = $crdt_document_id) RETURN AFTER)) != 1 {{ THROW 'HSK-KRD-SAVE-STALE'; }};\n\
         {LOOM_PROJECTION_STATEMENT}\n\
         {SEARCH_PROJECTION_STATEMENT}\n\
         CREATE knowledge_rich_document_versions CONTENT {{ rich_document_id: type::record('knowledge_rich_documents', $doc_id), doc_version: $next_version, schema_version: $schema_version, content_json: $content_json, content_sha256: $doc_content_sha256, crdt_snapshot_id: $crdt_snapshot_id, promotion_receipt_event_id: $promotion_receipt{automatic_fields} }} RETURN NONE;\n\
         DELETE knowledge_rich_document_drafts WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id);\n\
         {claim_statement}\n\
         {receipt_statement}\n\
         SELECT * FROM knowledge_rich_documents WHERE rich_document_id = $doc_id;\n\
         {replace_statement}COMMIT TRANSACTION;"
    );
    let mut binds = vec![
        b("doc_id", rich_document_id.to_owned()),
        b("expected_version", expected_version),
        b("next_version", next_version),
        b("content_json", content_json.clone()),
        b("schema_version", current.schema_version.clone()),
        b("crdt_document_id", crdt_document_id.map(str::to_owned)),
        b("crdt_snapshot_id", crdt_snapshot_id.map(str::to_owned)),
        b(
            "promotion_receipt",
            opt_thing(KERNEL_EVENT_LEDGER_TABLE, promotion_receipt_event_id),
        ),
    ];
    binds.extend(projection_binds(
        rich_document_id,
        thing(WORKSPACES_TABLE, &current.workspace_id),
        &current.title,
        &content_sha256,
        derived_json,
        &search_text,
        "SYSTEM",
        Some(
            if claim.is_some() {
                "knowledge_rich_document_idempotent_save"
            } else {
                "knowledge_rich_document_save"
            }
            .to_owned(),
        ),
        index,
    ));
    if let Some(claim) = &claim {
        binds.extend(idempotency_claim_binds(
            &claim.idempotency_key,
            &claim.workspace_key,
            "rich_document_save",
            &claim.request_hash,
            RICH_DOCUMENT_VERSION_RESULT_REF_KIND,
            &claim.result_ref_id,
            Some(rich_document_id),
        ));
    }
    if let Some(receipt) = receipt {
        let (_, write) = super::event_ledger::prepare_event(receipt.clone())?;
        binds.push(b("save_receipt", write));
    }
    binds = dedup_binds(binds);

    let result: Result<(Vec<RichDocRecord>, Option<String>), SurrealStorageError> =
        raw_response(storage, statement, binds, move |response| {
            let receipts: Vec<String> = match receipt_index {
                Some(index) => response.take(index)?,
                None => Vec::new(),
            };
            Ok((
                response.take(final_select_index)?,
                receipts.into_iter().next(),
            ))
        })
        .await;
    match result {
        Ok((rows, receipt_event_id)) => rows
            .into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge rich document"))
            .and_then(rich_document_to_domain)
            .map(|document| Some((document, receipt_event_id))),
        Err(error) => {
            let rendered = error.to_string();
            if rendered.contains("HSK-KIDEM-RACE") {
                return Ok(None);
            }
            if rendered.contains("HSK-KRD-SAVE-STALE") {
                // A concurrent writer committed between the live read and the
                // compare-and-set (the engine validated the written row);
                // classify exactly like the removed backend did after its
                // failed UPDATE.
                return Err(
                    match read_live_rich_document(storage, rich_document_id).await? {
                        Some(current)
                            if current.doc_version == expected_version
                                && rich_document_crdt_id_change_requested(
                                    current.crdt_document_id.as_deref(),
                                    crdt_document_id,
                                ) =>
                        {
                            StorageError::Validation(
                                "knowledge rich document crdt_document_id cannot change once set",
                            )
                        }
                        Some(_) => StorageError::Conflict(
                            "knowledge rich document version conflict: expected_version is stale",
                        ),
                        None => StorageError::NotFound("knowledge rich document"),
                    },
                );
            }
            Err(map_guarded_err(
                error,
                &[LOOM_IDENTITY_GUARDS[0], LOOM_IDENTITY_GUARDS[1]],
            ))
        }
    }
}

/// Reads a committed idempotency key. Same hash: prior result ref. Different
/// hash: typed Conflict (divergent duplicate).
async fn find_idempotency_result(
    storage: &SurrealStorage,
    idempotency_key: &str,
    request_hash: &str,
) -> StorageResult<Option<(String, String)>> {
    let record: Option<IdemKeyRecord> = query_first_row(
        storage,
        "SELECT request_hash, result_ref_kind, result_ref_id FROM $idem_key_record;",
        vec![b(
            "idem_key_record",
            thing("knowledge_idempotency_keys", idempotency_key),
        )],
    )
    .await?;
    let Some(record) = record else {
        return Ok(None);
    };
    if record.request_hash != request_hash {
        return Err(StorageError::Conflict(
            "knowledge idempotency key replayed with a different request payload",
        ));
    }
    Ok(Some((record.result_ref_kind, record.result_ref_id)))
}

/// The retired backend derived this key inside its database layer so Rust and the
/// database could never disagree; with the embedded store both the key and
/// the candidate comparison happen in this same function, so consistency
/// holds by construction.
fn normalize_rich_document_title(title: &str) -> String {
    title
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(SurrealValue)]
struct DocTitleRecord {
    rich_document_id: String,
    title: String,
    updated_at: Datetime,
}

fn validate_new_passage(new_passage: &NewKnowledgeMemoryPassage) -> StorageResult<()> {
    if new_passage.evidence.is_empty() {
        return Err(StorageError::Validation(
            "knowledge memory passages are derived from sources and claims; evidence is required (spec 2.3.13.11)",
        ));
    }
    if new_passage.passage_text.is_empty() {
        return Err(StorageError::Validation(
            "knowledge passage_text is required",
        ));
    }
    if !(0.0..=1.0).contains(&new_passage.extraction_confidence) {
        return Err(StorageError::Validation(
            "knowledge passage extraction_confidence must be within [0.0, 1.0]",
        ));
    }
    Ok(())
}

/// Two statements: the passage CREATE (result-bearing) and the lineage loop.
const PASSAGE_INSERT_STATEMENTS: &str = "CREATE type::record('knowledge_memory_passages', $passage_id) CONTENT { passage_id: $passage_id, workspace_id: $workspace, passage_text: $passage_text, token_count: $token_count, ocr_transcript_metadata: $ocr_transcript_metadata, extraction_confidence: $extraction_confidence, ranking_features: $ranking_features, retrieval_mode: $retrieval_mode, compaction_policy: $compaction_policy, failure_receipt_event_id: $failure_receipt, derived_in_run: $derived_in_run } RETURN AFTER;\nFOR $item IN $evidence_rows { CREATE knowledge_passage_evidence CONTENT { passage_id: type::record('knowledge_memory_passages', $passage_id), ref_kind: $item.ref_kind, source_id: IF $item.source_id != NONE { type::record('knowledge_sources', $item.source_id) } ELSE { NONE }, claim_id: IF $item.claim_id != NONE { type::record('knowledge_claims', $item.claim_id) } ELSE { NONE }, span_id: IF $item.span_id != NONE { type::record('knowledge_spans', $item.span_id) } ELSE { NONE }, ordinal: $item.ordinal } RETURN NONE; };";

fn passage_insert_binds(passage_id: &str, new_passage: &NewKnowledgeMemoryPassage) -> Binds {
    let evidence_rows: Vec<JsonValue> = new_passage
        .evidence
        .iter()
        .enumerate()
        .map(|(index, evidence)| {
            let mut row = serde_json::Map::new();
            row.insert("ordinal".into(), JsonValue::from(index as i64));
            match evidence {
                KnowledgePassageEvidenceRef::Source { source_id } => {
                    row.insert("ref_kind".into(), JsonValue::from("source"));
                    row.insert("source_id".into(), JsonValue::from(source_id.clone()));
                }
                KnowledgePassageEvidenceRef::Claim { claim_id } => {
                    row.insert("ref_kind".into(), JsonValue::from("claim"));
                    row.insert("claim_id".into(), JsonValue::from(claim_id.clone()));
                }
                KnowledgePassageEvidenceRef::Span { span_id } => {
                    row.insert("ref_kind".into(), JsonValue::from("span"));
                    row.insert("span_id".into(), JsonValue::from(span_id.clone()));
                }
            }
            JsonValue::Object(row)
        })
        .collect();
    vec![
        b("passage_id", passage_id.to_owned()),
        b(
            "workspace",
            thing(WORKSPACES_TABLE, &new_passage.workspace_id),
        ),
        b("passage_text", new_passage.passage_text.clone()),
        b("token_count", new_passage.token_count.map(i64::from)),
        b(
            "ocr_transcript_metadata",
            new_passage.ocr_transcript_metadata.clone(),
        ),
        b("extraction_confidence", new_passage.extraction_confidence),
        b("ranking_features", new_passage.ranking_features.clone()),
        b(
            "retrieval_mode",
            new_passage.retrieval_mode.as_str().to_owned(),
        ),
        b(
            "compaction_policy",
            new_passage.compaction_policy.as_str().to_owned(),
        ),
        b(
            "failure_receipt",
            opt_thing(
                KERNEL_EVENT_LEDGER_TABLE,
                new_passage.failure_receipt_event_id.as_deref(),
            ),
        ),
        b(
            "derived_in_run",
            opt_thing(
                KNOWLEDGE_INDEX_RUNS_TABLE,
                new_passage.derived_in_run.as_deref(),
            ),
        ),
        b("evidence_rows", JsonValue::Array(evidence_rows)),
    ]
}

#[async_trait]
impl KnowledgeStore for SurrealDatabase {
    async fn list_knowledge_schema_registry(
        &self,
    ) -> StorageResult<Vec<KnowledgeSchemaRegistryRow>> {
        let rows: Vec<RegistryRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_schema_registry ORDER BY family_key ASC;",
            Vec::new(),
        )
        .await?;
        rows.into_iter().map(registry_to_domain).collect()
    }

    async fn audit_knowledge_namespace(&self) -> StorageResult<KnowledgeNamespaceAudit> {
        let registered = self.list_knowledge_schema_registry().await?;
        let info: SurrealValueData = self
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    let mut response = database
                        .client
                        .query("INFO FOR DB STRUCTURE;")
                        .await?
                        .check()?;
                    Ok(response.take(0)?)
                })
            })
            .await
            .map_err(map_err)?;
        let mut present =
            parse_named_array(&info, "tables").map_err(StorageError::Serialization)?;
        present.retain(|table| table.starts_with("knowledge_"));
        present.sort();

        let missing_tables = registered
            .iter()
            .filter(|row| !present.contains(&row.table_name))
            .map(|row| row.table_name.clone())
            .collect();
        let unregistered_tables = present
            .iter()
            .filter(|table| !registered.iter().any(|row| &row.table_name == *table))
            .cloned()
            .collect();
        Ok(KnowledgeNamespaceAudit {
            registered,
            missing_tables,
            unregistered_tables,
        })
    }

    async fn create_knowledge_source_root(
        &self,
        new_root: NewKnowledgeSourceRoot,
    ) -> StorageResult<KnowledgeSourceRoot> {
        if new_root.display_name.trim().is_empty() {
            return Err(StorageError::Validation(
                "knowledge source root display_name is required",
            ));
        }
        let repo_relative_path = normalize_repo_relative_path(&new_root.repo_relative_path)?;
        let keys = vec![LockKey::natural_key(
            new_root.workspace_id.clone(),
            "knowledge_source_root_path",
            repo_relative_path.clone(),
        )];
        let replay_key = format!("ksr:{}:{repo_relative_path}", new_root.workspace_id);
        let new_root = &new_root;
        let repo_relative_path = &repo_relative_path;
        let rows: Vec<RootRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_source_roots_workspace_path"),
            || {
                let root_id = new_knowledge_id("KSR");
                owned_root_upsert_rows(
                    self.storage(),
                    "IF (SELECT VALUE id FROM knowledge_source_roots WHERE workspace_id = $workspace AND repo_relative_path = $path LIMIT 1)[0] != NONE { RETURN UPDATE knowledge_source_roots SET display_name = $display_name, root_kind = $root_kind, allowlist_policy = $allowlist_policy, indexing_eligibility = $indexing_eligibility, updated_at = time::now() WHERE workspace_id = $workspace AND repo_relative_path = $path RETURN AFTER; } ELSE { RETURN CREATE type::record('knowledge_source_roots', $root_id) CONTENT { root_id: $root_id, workspace_id: $workspace, display_name: $display_name, root_kind: $root_kind, repo_relative_path: $path, allowlist_policy: $allowlist_policy, indexing_eligibility: $indexing_eligibility } RETURN AFTER; };",
                    vec![
                        b("workspace", thing(WORKSPACES_TABLE, &new_root.workspace_id)),
                        b("path", repo_relative_path.clone()),
                        b("root_id", root_id),
                        b("display_name", new_root.display_name.clone()),
                        b("root_kind", new_root.root_kind.as_str().to_owned()),
                        b("allowlist_policy", new_root.allowlist_policy.clone()),
                        b(
                            "indexing_eligibility",
                            new_root.indexing_eligibility.as_str().to_owned(),
                        ),
                    ],
                )
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge source root upsert returned no record".to_owned(),
            ))
            .and_then(root_to_domain)
    }

    async fn get_knowledge_source_root(
        &self,
        root_id: &str,
    ) -> StorageResult<Option<KnowledgeSourceRoot>> {
        query_first_row::<RootRecord>(
            self.storage(),
            "SELECT * FROM knowledge_source_roots WHERE root_id = $root_id;",
            vec![b("root_id", root_id.to_owned())],
        )
        .await?
        .map(root_to_domain)
        .transpose()
    }

    async fn list_knowledge_source_roots(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<KnowledgeSourceRoot>> {
        let rows: Vec<RootRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_source_roots WHERE workspace_id = $workspace ORDER BY repo_relative_path ASC;",
            vec![b("workspace", thing(WORKSPACES_TABLE, workspace_id))],
        )
        .await?;
        rows.into_iter().map(root_to_domain).collect()
    }

    async fn set_knowledge_root_eligibility(
        &self,
        root_id: &str,
        eligibility: KnowledgeIndexingEligibility,
    ) -> StorageResult<KnowledgeSourceRoot> {
        let rows: Vec<RootRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_source_roots SET indexing_eligibility = $indexing_eligibility, updated_at = time::now() WHERE root_id = $root_id RETURN AFTER;",
            vec![
                b("root_id", root_id.to_owned()),
                b("indexing_eligibility", eligibility.as_str().to_owned()),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge source root"))
            .and_then(root_to_domain)
    }

    async fn upsert_knowledge_source(
        &self,
        new_source: NewKnowledgeSource,
    ) -> StorageResult<KnowledgeSource> {
        if !is_sha256_hex(&new_source.content_hash) {
            return Err(StorageError::Validation(
                "knowledge source content_hash must be a lowercase sha256 hex digest",
            ));
        }
        let relative_path = new_source
            .relative_path
            .as_deref()
            .map(normalize_repo_relative_path)
            .transpose()?;
        if matches!(new_source.source_kind, KnowledgeSourceKind::File)
            && (new_source.root_id.is_none() || relative_path.is_none())
        {
            return Err(StorageError::Validation(
                "file-kind knowledge sources require root_id and relative_path",
            ));
        }
        // Only file sources carry a natural key; other kinds always CREATE.
        // Distinct `kind` from `create_knowledge_source_root` (R1-1-5): both
        // are workspace-scoped path keys but their grammars differ, and a
        // shared kind would alias unrelated writers into one lock-wait bucket.
        let keys = relative_path
            .as_ref()
            .map(|path| {
                vec![LockKey::natural_key(
                    new_source.workspace_id.clone(),
                    "knowledge_source_relative_path",
                    format!("{}|{path}", new_source.root_id.as_deref().unwrap_or("")),
                )]
            })
            .unwrap_or_default();
        let replay_key = format!(
            "ksrc:{}:{}:{}",
            new_source.workspace_id,
            new_source.root_id.as_deref().unwrap_or(""),
            relative_path.as_deref().unwrap_or(&new_source.content_hash)
        );
        let new_source = &new_source;
        let relative_path = &relative_path;
        let rows: Vec<SourceRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_sources_root_path"),
            || {
                let source_id = new_knowledge_id("KSRC");
                owned_source_upsert_rows(
                    self.storage(),
                    handshake_document_surreal::SOURCE_UPSERT_STATEMENT,
                    vec![
                        b("source_id", source_id.clone()),
                        b(
                            "workspace",
                            thing(WORKSPACES_TABLE, &new_source.workspace_id),
                        ),
                        b(
                            "root_id",
                            opt_thing(KNOWLEDGE_SOURCE_ROOTS_TABLE, new_source.root_id.as_deref()),
                        ),
                        b("source_kind", new_source.source_kind.as_str().to_owned()),
                        b("relative_path", relative_path.clone()),
                        b(
                            "asset_id",
                            opt_thing(ASSETS_TABLE, new_source.asset_id.as_deref()),
                        ),
                        b(
                            "loom_block_id",
                            opt_thing(LOOM_BLOCKS_TABLE, new_source.loom_block_id.as_deref()),
                        ),
                        b(
                            "document_id",
                            opt_thing(DOCUMENTS_TABLE, new_source.document_id.as_deref()),
                        ),
                        b("content_hash", new_source.content_hash.clone()),
                        b("size_bytes", new_source.size_bytes),
                        b("provenance", new_source.provenance.clone()),
                        b(
                            "permission_scope",
                            new_source.permission_scope.as_str().to_owned(),
                        ),
                        b(
                            "redaction_state",
                            new_source.redaction_state.as_str().to_owned(),
                        ),
                        b(
                            "source_modified_at",
                            new_source.source_modified_at.map(Datetime::from),
                        ),
                    ],
                    source_id,
                    new_source.workspace_id.clone(),
                    relative_path.is_some(),
                )
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge source upsert returned no record".to_owned(),
            ))
            .and_then(source_to_domain)
    }

    async fn get_knowledge_source(
        &self,
        source_id: &str,
    ) -> StorageResult<Option<KnowledgeSource>> {
        query_first_row::<SourceRecord>(
            self.storage(),
            "SELECT * FROM knowledge_sources WHERE source_id = $source_id;",
            vec![b("source_id", source_id.to_owned())],
        )
        .await?
        .map(source_to_domain)
        .transpose()
    }

    async fn get_knowledge_source_by_document_id(
        &self,
        workspace_id: &str,
        document_id: &str,
    ) -> StorageResult<Option<KnowledgeSource>> {
        handshake_document_surreal::get_knowledge_source_by_document_id(
            self.storage(),
            workspace_id,
            document_id,
        )
        .await
    }

    async fn list_knowledge_sources_for_root(
        &self,
        root_id: &str,
    ) -> StorageResult<Vec<KnowledgeSource>> {
        const FILES: &str = "SELECT * FROM knowledge_sources WHERE root_id = type::record('knowledge_source_roots', $root_id) ORDER BY relative_path ASC;";
        // MT-167: a folder can hold thousands of files, and the store asks the select permission for each of them.
        if let Some(workspace_id) =
            super::owner_index_write::index_writer().and_then(|scope| scope.workspace_id)
        {
            let readable = super::readable_rows::readable_rows(self.storage(), &workspace_id)
                .await?
                .unwrap_or_default();
            let rows: Vec<SourceRecord> = super::readable_rows::owner_rows(
                self.storage(),
                FILES,
                serde_json::json!({"root_id": root_id}),
            )
            .await?;
            return rows
                .into_iter()
                .map(source_to_domain)
                .filter(|source| {
                    source.as_ref().map_or(true, |source| {
                        source.workspace_id == workspace_id
                            && matches!(
                                source.source_kind,
                                KnowledgeSourceKind::File | KnowledgeSourceKind::RichDocument
                            )
                            && readable.reads_source(&source.source_id)
                    })
                })
                .collect();
        }
        let rows: Vec<SourceRecord> = query_rows(
            self.storage(),
            FILES,
            vec![b("root_id", root_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(source_to_domain).collect()
    }

    async fn mark_knowledge_source_stale(&self, source_id: &str) -> StorageResult<KnowledgeSource> {
        handshake_document_surreal::mark_knowledge_source_stale(self.storage(), source_id).await
    }

    async fn record_knowledge_source_index_receipt(
        &self,
        source_id: &str,
        parser_status: KnowledgeParserStatus,
        extraction_status: KnowledgeExtractionStatus,
        receipt_event_id: &str,
    ) -> StorageResult<KnowledgeSource> {
        let rows: Vec<SourceRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_sources SET parser_status = $parser_status, extraction_status = $extraction_status, last_index_receipt_event_id = $receipt, stale = false, updated_at = time::now() WHERE source_id = $source_id RETURN AFTER;",
            vec![
                b("source_id", source_id.to_owned()),
                b("parser_status", parser_status.as_str().to_owned()),
                b("extraction_status", extraction_status.as_str().to_owned()),
                b("receipt", thing(KERNEL_EVENT_LEDGER_TABLE, receipt_event_id)),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge source"))
            .and_then(source_to_domain)
    }

    async fn start_knowledge_index_run(
        &self,
        new_run: NewKnowledgeIndexRun,
    ) -> StorageResult<KnowledgeIndexRun> {
        if new_run.actor_kind.trim().is_empty() || new_run.actor_id.trim().is_empty() {
            return Err(StorageError::Validation(
                "knowledge index run requires actor_kind and actor_id",
            ));
        }
        let scope = super::current_record_user_scope();
        let mut run_scope = new_run.scope.clone();
        if scope.is_some() {
            let object = run_scope.as_object_mut().ok_or(StorageError::Validation(
                "index run scope must be an object",
            ))?;
            object.insert("source_ids".into(), serde_json::json!([]));
        }
        let index_run_id = new_knowledge_id("KIR");
        let rows: Vec<RunRecord> = query_rows(
            self.storage(),
            "CREATE type::record('knowledge_index_runs', $index_run_id) CONTENT { created_in_session_id: $creator, index_run_id: $index_run_id, workspace_id: $workspace, root_id: $root_id, scope: $scope, actor_kind: (IF $creator = NONE { $actor_kind } ELSE { $creator.principal_id.actor_kind }), actor_id: (IF $creator = NONE { $actor_id } ELSE { $creator.principal_id.actor_id }), worktree_id: $worktree_id, start_receipt_event_id: $start_receipt } RETURN AFTER;",
            vec![
                b("index_run_id", index_run_id),
                b("workspace", thing(WORKSPACES_TABLE, &new_run.workspace_id)),
                b(
                    "root_id",
                    opt_thing(KNOWLEDGE_SOURCE_ROOTS_TABLE, new_run.root_id.as_deref()),
                ),
                b("scope", run_scope),
                b("creator", opt_thing("authenticated_sessions", scope.as_ref().map(|scope| scope.session_id.as_str()))),
                b("actor_kind", new_run.actor_kind.clone()),
                b("actor_id", new_run.actor_id.clone()),
                b("worktree_id", new_run.worktree_id.clone()),
                b(
                    "start_receipt",
                    opt_thing(
                        KERNEL_EVENT_LEDGER_TABLE,
                        new_run.start_receipt_event_id.as_deref(),
                    ),
                ),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge index run CREATE returned no record".to_owned(),
            ))
            .and_then(run_to_domain)
    }

    async fn get_knowledge_index_run(
        &self,
        index_run_id: &str,
    ) -> StorageResult<Option<KnowledgeIndexRun>> {
        query_first_row::<RunRecord>(
            self.storage(),
            "SELECT * FROM knowledge_index_runs WHERE index_run_id = $index_run_id;",
            vec![b("index_run_id", index_run_id.to_owned())],
        )
        .await?
        .map(run_to_domain)
        .transpose()
    }

    async fn checkpoint_knowledge_index_run(
        &self,
        index_run_id: &str,
        restart_checkpoint: JsonValue,
    ) -> StorageResult<KnowledgeIndexRun> {
        let rows: Vec<RunRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_index_runs SET restart_checkpoint = $restart_checkpoint WHERE index_run_id = $index_run_id AND run_state = 'started' RETURN AFTER;",
            vec![
                b("index_run_id", index_run_id.to_owned()),
                b("restart_checkpoint", restart_checkpoint),
            ],
        )
        .await?;
        match rows.into_iter().next() {
            Some(row) => run_to_domain(row),
            None => {
                if self.get_knowledge_index_run(index_run_id).await?.is_some() {
                    Err(StorageError::Conflict(
                        "knowledge index run is terminal; checkpoints only apply to started runs",
                    ))
                } else {
                    Err(StorageError::NotFound("knowledge index run"))
                }
            }
        }
    }

    async fn finish_knowledge_index_run(
        &self,
        index_run_id: &str,
        outcome: KnowledgeIndexRunOutcome,
        finish_receipt_event_id: Option<&str>,
    ) -> StorageResult<KnowledgeIndexRun> {
        let state = outcome.state();
        let counts = outcome.counts();
        let rows: Vec<RunRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_index_runs SET scope.source_ids = array::distinct(array::concat(scope.source_ids ?? [], (SELECT VALUE record::id(source_id) FROM knowledge_code_files WHERE last_indexed_in_run = type::record('knowledge_index_runs', $index_run_id)), (SELECT VALUE record::id(source_id) FROM knowledge_spans WHERE index_run_id = type::record('knowledge_index_runs', $index_run_id)))), run_state = $run_state, sources_seen = $sources_seen, sources_indexed = $sources_indexed, spans_extracted = $spans_extracted, entities_detected = $entities_detected, edges_written = $edges_written, claims_written = $claims_written, error_capture = $error_capture, finish_receipt_event_id = $finish_receipt, restart_checkpoint = NONE, finished_at = time::now() WHERE index_run_id = $index_run_id AND run_state = 'started' RETURN AFTER;",
            vec![
                b("index_run_id", index_run_id.to_owned()),
                b("run_state", state.as_str().to_owned()),
                b("sources_seen", i64::from(counts.sources_seen)),
                b("sources_indexed", i64::from(counts.sources_indexed)),
                b("spans_extracted", i64::from(counts.spans_extracted)),
                b("entities_detected", i64::from(counts.entities_detected)),
                b("edges_written", i64::from(counts.edges_written)),
                b("claims_written", i64::from(counts.claims_written)),
                b("error_capture", outcome.error_capture().cloned()),
                b(
                    "finish_receipt",
                    opt_thing(KERNEL_EVENT_LEDGER_TABLE, finish_receipt_event_id),
                ),
            ],
        )
        .await?;
        match rows.into_iter().next() {
            Some(row) => run_to_domain(row),
            None => {
                if self.get_knowledge_index_run(index_run_id).await?.is_some() {
                    Err(StorageError::Conflict(
                        "knowledge index run lifecycle violation: run is already terminal",
                    ))
                } else {
                    Err(StorageError::NotFound("knowledge index run"))
                }
            }
        }
    }

    async fn create_knowledge_span(
        &self,
        new_span: NewKnowledgeSpan,
    ) -> StorageResult<KnowledgeSpan> {
        if !is_sha256_hex(&new_span.content_sha256) {
            return Err(StorageError::Validation(
                "knowledge span content_sha256 must be a lowercase sha256 hex digest",
            ));
        }
        if new_span.parser_version.trim().is_empty() {
            return Err(StorageError::Validation(
                "knowledge span parser_version is required",
            ));
        }
        if new_span.range_end < new_span.range_start || new_span.range_start < 0 {
            return Err(StorageError::Validation(
                "knowledge span range must satisfy 0 <= range_start <= range_end",
            ));
        }
        let span_id = new_knowledge_id("KSP");
        let rows: Vec<SpanRecord> = query_rows(
            self.storage(),
            "CREATE type::record('knowledge_spans', $span_id) CONTENT { span_id: $span_id, source_id: type::record('knowledge_sources', $source_id), span_kind: $span_kind, range_start: $range_start, range_end: $range_end, line_start: $line_start, line_end: $line_end, section_path: $section_path, content_sha256: $content_sha256, parser_version: $parser_version, extraction_receipt_event_id: $extraction_receipt, index_run_id: $index_run_id, display_snippet: $display_snippet } RETURN AFTER;",
            vec![
                b("span_id", span_id),
                b("source_id", new_span.source_id.clone()),
                b("span_kind", new_span.span_kind.as_str().to_owned()),
                b("range_start", new_span.range_start),
                b("range_end", new_span.range_end),
                b("line_start", new_span.line_start.map(i64::from)),
                b("line_end", new_span.line_end.map(i64::from)),
                b("section_path", new_span.section_path.clone()),
                b("content_sha256", new_span.content_sha256.clone()),
                b("parser_version", new_span.parser_version.clone()),
                b(
                    "extraction_receipt",
                    opt_thing(
                        KERNEL_EVENT_LEDGER_TABLE,
                        new_span.extraction_receipt_event_id.as_deref(),
                    ),
                ),
                b(
                    "index_run_id",
                    opt_thing(KNOWLEDGE_INDEX_RUNS_TABLE, new_span.index_run_id.as_deref()),
                ),
                b("display_snippet", new_span.display_snippet.clone()),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge span CREATE returned no record".to_owned(),
            ))
            .and_then(span_to_domain)
    }

    async fn get_knowledge_span(&self, span_id: &str) -> StorageResult<Option<KnowledgeSpan>> {
        query_first_row::<SpanRecord>(
            self.storage(),
            "SELECT * FROM knowledge_spans WHERE span_id = $span_id;",
            vec![b("span_id", span_id.to_owned())],
        )
        .await?
        .map(span_to_domain)
        .transpose()
    }

    async fn list_knowledge_spans_for_source(
        &self,
        source_id: &str,
    ) -> StorageResult<Vec<KnowledgeSpan>> {
        let rows: Vec<SpanRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_spans WHERE source_id = type::record('knowledge_sources', $source_id) ORDER BY range_start ASC, range_end ASC;",
            vec![b("source_id", source_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(span_to_domain).collect()
    }

    async fn upsert_knowledge_entity(
        &self,
        new_entity: NewKnowledgeEntity,
    ) -> StorageResult<KnowledgeEntity> {
        if new_entity.entity_key.trim().is_empty()
            || new_entity.entity_key.trim() != new_entity.entity_key
        {
            return Err(StorageError::Validation(
                "knowledge entity_key must be non-empty without surrounding whitespace",
            ));
        }
        if new_entity.display_name.trim().is_empty() {
            return Err(StorageError::Validation(
                "knowledge entity display_name is required",
            ));
        }
        let keys = vec![LockKey::natural_key(
            new_entity.workspace_id.clone(),
            "knowledge_entity_identity",
            format!(
                "{}|{}",
                new_entity.entity_kind.as_str(),
                new_entity.entity_key
            ),
        )];
        let replay_key = format!(
            "ken:{}:{}:{}",
            new_entity.workspace_id,
            new_entity.entity_kind.as_str(),
            new_entity.entity_key
        );
        let new_entity = &new_entity;
        // Statements: BEGIN(0) upsert(1) evidence-loop(2) select(3) COMMIT.
        let rows: Vec<EntityRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_entities_identity"),
            || {
                let entity_id = new_knowledge_id("KEN");
                async move {
                    handshake_document_surreal::upsert_entity_attempt(
                        self.storage(),
                        new_entity,
                        entity_id,
                    )
                    .await
                }
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge entity upsert returned no record".to_owned(),
            ))
            .and_then(entity_to_domain)
    }

    async fn get_knowledge_entity(
        &self,
        entity_id: &str,
    ) -> StorageResult<Option<KnowledgeEntity>> {
        query_first_row::<EntityRecord>(
            self.storage(),
            "SELECT * FROM knowledge_entities WHERE entity_id = $entity_id;",
            vec![b("entity_id", entity_id.to_owned())],
        )
        .await?
        .map(entity_to_domain)
        .transpose()
    }

    async fn get_knowledge_entity_by_identity(
        &self,
        workspace_id: &str,
        entity_kind: KnowledgeEntityKind,
        entity_key: &str,
    ) -> StorageResult<Option<KnowledgeEntity>> {
        query_first_row::<EntityRecord>(
            self.storage(),
            "SELECT * FROM knowledge_entities WHERE workspace_id = $workspace AND entity_kind = $entity_kind AND entity_key = $entity_key;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("entity_kind", entity_kind.as_str().to_owned()),
                b("entity_key", entity_key.to_owned()),
            ],
        )
        .await?
        .map(entity_to_domain)
        .transpose()
    }

    async fn list_knowledge_entities_by_kind(
        &self,
        workspace_id: &str,
        entity_kind: KnowledgeEntityKind,
    ) -> StorageResult<Vec<KnowledgeEntity>> {
        let rows: Vec<EntityRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_entities WHERE workspace_id = $workspace AND entity_kind = $entity_kind ORDER BY entity_key ASC;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("entity_kind", entity_kind.as_str().to_owned()),
            ],
        )
        .await?;
        rows.into_iter().map(entity_to_domain).collect()
    }

    async fn list_knowledge_entity_span_ids(&self, entity_id: &str) -> StorageResult<Vec<String>> {
        let ids: Vec<RecordId> = query_rows(
            self.storage(),
            "SELECT VALUE span_id FROM knowledge_entity_spans WHERE entity_id = type::record('knowledge_entities', $entity_id);",
            vec![b("entity_id", entity_id.to_owned())],
        )
        .await?;
        let mut keys = ids
            .into_iter()
            .map(record_key)
            .collect::<StorageResult<Vec<_>>>()?;
        keys.sort();
        Ok(keys)
    }

    async fn replace_knowledge_entity_spans_for_source_kind(
        &self,
        entity_id: &str,
        source_id: &str,
        span_kind: KnowledgeSpanKind,
        evidence_span_ids: &[String],
        detected_in_run: Option<&str>,
    ) -> StorageResult<()> {
        let mut replacement_ids = evidence_span_ids.to_vec();
        replacement_ids.sort();
        replacement_ids.dedup();
        if replacement_ids.is_empty() {
            return Err(StorageError::Validation(
                "replacement entity evidence spans must not be empty",
            ));
        }
        let matching: Vec<RecordId> = query_rows(
            self.storage(),
            "SELECT VALUE id FROM knowledge_spans WHERE source_id = type::record('knowledge_sources', $source_id) AND span_kind = $span_kind AND span_id IN $replacement_ids;",
            vec![
                b("source_id", source_id.to_owned()),
                b("span_kind", span_kind.as_str().to_owned()),
                b("replacement_ids", replacement_ids.clone()),
            ],
        )
        .await?;
        if matching.len() != replacement_ids.len() {
            return Err(StorageError::Validation(
                "replacement entity evidence spans must all exist on the requested source/kind",
            ));
        }
        // Statements: BEGIN(0) delete(1) upsert-loop(2) COMMIT.
        raw_rows_at::<SurrealValueData>(
            self.storage(),
            "BEGIN TRANSACTION;\n\
             DELETE knowledge_entity_spans WHERE entity_id = type::record('knowledge_entities', $entity_id) AND span_id.source_id = type::record('knowledge_sources', $source_id) AND span_id.span_kind = $span_kind AND span_id.span_id NOT IN $replacement_ids;\n\
             FOR $span_id IN $replacement_ids { LET $existing = (SELECT VALUE id FROM knowledge_entity_spans WHERE entity_id = type::record('knowledge_entities', $entity_id) AND span_id = type::record('knowledge_spans', $span_id) LIMIT 1)[0]; IF $existing != NONE { UPDATE $existing SET detected_in_run = $detected_in_run RETURN NONE; } ELSE { CREATE knowledge_entity_spans CONTENT { entity_id: type::record('knowledge_entities', $entity_id), span_id: type::record('knowledge_spans', $span_id), detected_in_run: $detected_in_run } RETURN NONE; }; };\n\
             COMMIT TRANSACTION;",
            vec![
                b("entity_id", entity_id.to_owned()),
                b("source_id", source_id.to_owned()),
                b("span_kind", span_kind.as_str().to_owned()),
                b("replacement_ids", replacement_ids),
                b(
                    "detected_in_run",
                    opt_thing(KNOWLEDGE_INDEX_RUNS_TABLE, detected_in_run),
                ),
            ],
            0,
        )
        .await
        .map_err(map_err)?;
        Ok(())
    }

    async fn retire_knowledge_entity(&self, entity_id: &str) -> StorageResult<KnowledgeEntity> {
        let rows: Vec<EntityRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_entities SET lifecycle_state = 'retired', updated_at = time::now() WHERE entity_id = $entity_id RETURN AFTER;",
            vec![b("entity_id", entity_id.to_owned())],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge entity"))
            .and_then(entity_to_domain)
    }

    async fn upsert_knowledge_edge(
        &self,
        new_edge: NewKnowledgeEdge,
    ) -> StorageResult<KnowledgeEdge> {
        if new_edge.evidence_span_ids.is_empty() {
            return Err(StorageError::Validation(
                "knowledge edge MUST carry at least one source span ref (spec 2.3.13.11)",
            ));
        }
        if !(0.0..=1.0).contains(&new_edge.confidence) {
            return Err(StorageError::Validation(
                "knowledge edge confidence must be within [0.0, 1.0]",
            ));
        }
        if new_edge.extractor_version.trim().is_empty() {
            return Err(StorageError::Validation(
                "knowledge edge extractor_version is required",
            ));
        }
        // The natural key is derived from the entity identities, which are
        // stable for the given entity ids; the entity reads themselves happen
        // inside the retried attempt (MT-142 pre-reads stay in the closure).
        let keys = vec![LockKey::natural_key(
            new_edge.workspace_id.clone(),
            "knowledge_edge_identity",
            format!(
                "{}:{}->{}",
                new_edge.edge_type.as_str(),
                new_edge.source_entity_id,
                new_edge.target_entity_id
            ),
        )];
        let replay_key = format!(
            "ked:{}:{}:{}->{}",
            new_edge.workspace_id,
            new_edge.edge_type.as_str(),
            new_edge.source_entity_id,
            new_edge.target_entity_id
        );
        let new_edge = &new_edge;
        let rows: Vec<EdgeRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_edges_relationship"),
            || async move {
                let source = self
                    .get_knowledge_entity(&new_edge.source_entity_id)
                    .await?
                    .ok_or(StorageError::NotFound("knowledge edge source entity"))?;
                let target = self
                    .get_knowledge_entity(&new_edge.target_entity_id)
                    .await?
                    .ok_or(StorageError::NotFound("knowledge edge target entity"))?;
                if source.workspace_id != new_edge.workspace_id
                    || target.workspace_id != new_edge.workspace_id
                {
                    return Err(StorageError::Validation(
                        "knowledge edge entities must belong to the edge workspace",
                    ));
                }
                let relationship_id = derive_knowledge_relationship_id(
                    new_edge.edge_type,
                    source.entity_kind,
                    &source.entity_key,
                    target.entity_kind,
                    &target.entity_key,
                );
                let edge_id = new_knowledge_id("KED");
                // Statements: BEGIN(0) upsert(1) evidence-loop(2) select(3) COMMIT.
                raw_rows_at(
                    self.storage(),
                    "BEGIN TRANSACTION;\n\
                     IF (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace AND relationship_id = $relationship_id LIMIT 1)[0] != NONE { UPDATE knowledge_edges SET confidence = $confidence, extractor_version = $extractor_version, last_seen_in_run = $detected_in_run ?? last_seen_in_run, updated_at = time::now() WHERE workspace_id = $workspace AND relationship_id = $relationship_id RETURN NONE; } ELSE { CREATE type::record('knowledge_edges', $edge_id) CONTENT { edge_id: $edge_id, workspace_id: $workspace, relationship_id: $relationship_id, edge_type: $edge_type, source_entity_id: type::record('knowledge_entities', $source_entity_id), target_entity_id: type::record('knowledge_entities', $target_entity_id), extractor_version: $extractor_version, confidence: $confidence, created_in_run: $detected_in_run, last_seen_in_run: $detected_in_run } RETURN NONE; };\n\
                     FOR $span_id IN $evidence_span_ids { LET $edge = (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace AND relationship_id = $relationship_id LIMIT 1)[0]; IF (SELECT VALUE id FROM knowledge_edge_spans WHERE edge_id = $edge AND span_id = type::record('knowledge_spans', $span_id) LIMIT 1)[0] = NONE { CREATE knowledge_edge_spans CONTENT { edge_id: $edge, span_id: type::record('knowledge_spans', $span_id), recorded_in_run: $detected_in_run } RETURN NONE; }; };\n\
                     SELECT * FROM knowledge_edges WHERE workspace_id = $workspace AND relationship_id = $relationship_id LIMIT 1;\n\
                     COMMIT TRANSACTION;",
                    vec![
                        b("edge_id", edge_id),
                        b("workspace", thing(WORKSPACES_TABLE, &new_edge.workspace_id)),
                        b("relationship_id", relationship_id),
                        b("edge_type", new_edge.edge_type.as_str().to_owned()),
                        b("source_entity_id", new_edge.source_entity_id.clone()),
                        b("target_entity_id", new_edge.target_entity_id.clone()),
                        b("extractor_version", new_edge.extractor_version.clone()),
                        b("confidence", new_edge.confidence),
                        b(
                            "detected_in_run",
                            opt_thing(
                                KNOWLEDGE_INDEX_RUNS_TABLE,
                                new_edge.detected_in_run.as_deref(),
                            ),
                        ),
                        b("evidence_span_ids", new_edge.evidence_span_ids.clone()),
                    ],
                    3,
                )
                .await
                .map_err(map_err)
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge edge upsert returned no record".to_owned(),
            ))
            .and_then(edge_to_domain)
    }

    async fn get_knowledge_edge(&self, edge_id: &str) -> StorageResult<Option<KnowledgeEdge>> {
        query_first_row::<EdgeRecord>(
            self.storage(),
            "SELECT * FROM knowledge_edges WHERE edge_id = $edge_id;",
            vec![b("edge_id", edge_id.to_owned())],
        )
        .await?
        .map(edge_to_domain)
        .transpose()
    }

    async fn get_knowledge_edge_by_relationship_id(
        &self,
        workspace_id: &str,
        relationship_id: &str,
    ) -> StorageResult<Option<KnowledgeEdge>> {
        query_first_row::<EdgeRecord>(
            self.storage(),
            "SELECT * FROM knowledge_edges WHERE workspace_id = $workspace AND relationship_id = $relationship_id;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("relationship_id", relationship_id.to_owned()),
            ],
        )
        .await?
        .map(edge_to_domain)
        .transpose()
    }

    async fn list_knowledge_edges_for_entity(
        &self,
        entity_id: &str,
    ) -> StorageResult<Vec<KnowledgeEdge>> {
        let rows: Vec<EdgeRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_edges WHERE source_entity_id = type::record('knowledge_entities', $entity_id) OR target_entity_id = type::record('knowledge_entities', $entity_id) ORDER BY relationship_id ASC;",
            vec![b("entity_id", entity_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(edge_to_domain).collect()
    }

    async fn list_knowledge_edge_span_ids(&self, edge_id: &str) -> StorageResult<Vec<String>> {
        let ids: Vec<RecordId> = query_rows(
            self.storage(),
            "SELECT VALUE span_id FROM knowledge_edge_spans WHERE edge_id = type::record('knowledge_edges', $edge_id);",
            vec![b("edge_id", edge_id.to_owned())],
        )
        .await?;
        let mut keys = ids
            .into_iter()
            .map(record_key)
            .collect::<StorageResult<Vec<_>>>()?;
        keys.sort();
        Ok(keys)
    }

    async fn set_knowledge_edge_lifecycle(
        &self,
        edge_id: &str,
        lifecycle: KnowledgeEdgeLifecycle,
        conflict_marker: Option<JsonValue>,
    ) -> StorageResult<KnowledgeEdge> {
        if matches!(lifecycle, KnowledgeEdgeLifecycle::Conflicted) && conflict_marker.is_none() {
            return Err(StorageError::Validation(
                "conflicted knowledge edges must carry a conflict marker",
            ));
        }
        let rows: Vec<EdgeRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_edges SET lifecycle_state = $lifecycle_state, conflict_marker = $conflict_marker, updated_at = time::now() WHERE edge_id = $edge_id RETURN AFTER;",
            vec![
                b("edge_id", edge_id.to_owned()),
                b("lifecycle_state", lifecycle.as_str().to_owned()),
                b("conflict_marker", conflict_marker),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge edge"))
            .and_then(edge_to_domain)
    }

    async fn create_knowledge_claim(
        &self,
        new_claim: NewKnowledgeClaim,
    ) -> StorageResult<KnowledgeClaim> {
        if new_claim.evidence_span_ids.is_empty() {
            return Err(StorageError::Validation(
                "knowledge claim MUST carry evidence spans (spec 2.3.13.11)",
            ));
        }
        if new_claim.claim_text.trim().is_empty() {
            return Err(StorageError::Validation("knowledge claim_text is required"));
        }
        if !(0.0..=1.0).contains(&new_claim.confidence) {
            return Err(StorageError::Validation(
                "knowledge claim confidence must be within [0.0, 1.0]",
            ));
        }
        let claim_id = new_knowledge_id("KCL");
        // Statements: BEGIN(0) create(1) evidence-loop(2) COMMIT.
        let rows: Vec<ClaimRecord> = raw_rows_at(
            self.storage(),
            "BEGIN TRANSACTION;\n\
             CREATE type::record('knowledge_claims', $claim_id) CONTENT { claim_id: $claim_id, workspace_id: $workspace, claim_kind: $claim_kind, claim_text: $claim_text, subject_entity_id: $subject_entity_id, temporal_qualifier: $temporal_qualifier, granularity_qualifier: $granularity_qualifier, confidence: $confidence, proposed_in_run: $proposed_in_run } RETURN AFTER;\n\
             FOR $span_id IN $evidence_span_ids { IF (SELECT VALUE id FROM knowledge_claim_spans WHERE claim_id = type::record('knowledge_claims', $claim_id) AND span_id = type::record('knowledge_spans', $span_id) LIMIT 1)[0] = NONE { CREATE knowledge_claim_spans CONTENT { claim_id: type::record('knowledge_claims', $claim_id), span_id: type::record('knowledge_spans', $span_id) } RETURN NONE; }; };\n\
             COMMIT TRANSACTION;",
            vec![
                b("claim_id", claim_id),
                b("workspace", thing(WORKSPACES_TABLE, &new_claim.workspace_id)),
                b("claim_kind", new_claim.claim_kind.as_str().to_owned()),
                b("claim_text", new_claim.claim_text.clone()),
                b(
                    "subject_entity_id",
                    opt_thing(
                        KNOWLEDGE_ENTITIES_TABLE,
                        new_claim.subject_entity_id.as_deref(),
                    ),
                ),
                b("temporal_qualifier", new_claim.temporal_qualifier.clone()),
                b(
                    "granularity_qualifier",
                    new_claim.granularity_qualifier.clone(),
                ),
                b("confidence", new_claim.confidence),
                b(
                    "proposed_in_run",
                    opt_thing(
                        KNOWLEDGE_INDEX_RUNS_TABLE,
                        new_claim.proposed_in_run.as_deref(),
                    ),
                ),
                b("evidence_span_ids", new_claim.evidence_span_ids.clone()),
            ],
            1,
        )
        .await
        .map_err(map_err)?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge claim CREATE returned no record".to_owned(),
            ))
            .and_then(claim_to_domain)
    }

    async fn get_knowledge_claim(&self, claim_id: &str) -> StorageResult<Option<KnowledgeClaim>> {
        query_first_row::<ClaimRecord>(
            self.storage(),
            "SELECT * FROM knowledge_claims WHERE claim_id = $claim_id;",
            vec![b("claim_id", claim_id.to_owned())],
        )
        .await?
        .map(claim_to_domain)
        .transpose()
    }

    async fn list_knowledge_claim_span_ids(&self, claim_id: &str) -> StorageResult<Vec<String>> {
        let ids: Vec<RecordId> = query_rows(
            self.storage(),
            "SELECT VALUE span_id FROM knowledge_claim_spans WHERE claim_id = type::record('knowledge_claims', $claim_id);",
            vec![b("claim_id", claim_id.to_owned())],
        )
        .await?;
        let mut keys = ids
            .into_iter()
            .map(record_key)
            .collect::<StorageResult<Vec<_>>>()?;
        keys.sort();
        Ok(keys)
    }

    async fn transition_knowledge_claim(
        &self,
        claim_id: &str,
        to_state: KnowledgeClaimState,
        retirement: Option<KnowledgeClaimRetirement>,
        resolution_receipt_event_id: Option<&str>,
    ) -> StorageResult<KnowledgeClaim> {
        let current = self
            .get_knowledge_claim(claim_id)
            .await?
            .ok_or(StorageError::NotFound("knowledge claim"))?;
        if !current.lifecycle_state.can_transition_to(to_state) {
            return Err(StorageError::Conflict(
                "knowledge claim lifecycle violation: transition not allowed",
            ));
        }
        if matches!(
            (current.lifecycle_state, to_state),
            (
                KnowledgeClaimState::Conflicted,
                KnowledgeClaimState::Accepted
            ) | (
                KnowledgeClaimState::Conflicted,
                KnowledgeClaimState::Retired
            )
        ) {
            let unresolved: Vec<RecordId> = query_rows(
                self.storage(),
                "SELECT VALUE id FROM knowledge_claim_conflicts WHERE resolved_at = NONE AND (claim_id = type::record('knowledge_claims', $claim_id) OR conflicting_claim_id = type::record('knowledge_claims', $claim_id));",
                vec![b("claim_id", claim_id.to_owned())],
            )
            .await?;
            if !unresolved.is_empty() {
                return Err(StorageError::Conflict(
                    "knowledge claim lifecycle violation: unresolved conflicts must be receipt-resolved before exiting conflicted",
                ));
            }
            let Some(resolution_receipt_event_id) = resolution_receipt_event_id else {
                return Err(StorageError::Conflict(
                    "knowledge claim lifecycle violation: exiting conflicted requires a conflict-resolution receipt",
                ));
            };
            let matching_resolved: Vec<RecordId> = query_rows(
                self.storage(),
                "SELECT VALUE id FROM knowledge_claim_conflicts WHERE resolved_at != NONE AND resolution_receipt_event_id = $receipt AND (claim_id = type::record('knowledge_claims', $claim_id) OR conflicting_claim_id = type::record('knowledge_claims', $claim_id));",
                vec![
                    b("claim_id", claim_id.to_owned()),
                    b(
                        "receipt",
                        thing(KERNEL_EVENT_LEDGER_TABLE, resolution_receipt_event_id),
                    ),
                ],
            )
            .await?;
            if matching_resolved.is_empty() {
                return Err(StorageError::Conflict(
                    "knowledge claim lifecycle violation: exiting conflicted receipt must match a resolved conflict for the claim",
                ));
            }
            let matching_authority: Vec<RecordId> = query_rows(
                self.storage(),
                "SELECT VALUE id FROM knowledge_claim_conflicts WHERE resolved_at != NONE AND resolution_receipt_event_id = $receipt AND (claim_id = type::record('knowledge_claims', $claim_id) OR conflicting_claim_id = type::record('knowledge_claims', $claim_id)) AND resolution_receipt_event_id.aggregate_type = 'knowledge_claim_conflict' AND resolution_receipt_event_id.aggregate_id = conflict_id;",
                vec![
                    b("claim_id", claim_id.to_owned()),
                    b(
                        "receipt",
                        thing(KERNEL_EVENT_LEDGER_TABLE, resolution_receipt_event_id),
                    ),
                ],
            )
            .await?;
            if matching_authority.is_empty() {
                return Err(StorageError::Conflict(
                    "knowledge claim lifecycle violation: conflict resolution receipt aggregate mismatch",
                ));
            }
        }
        let (retirement_reason, superseded_by) = match (to_state, retirement) {
            (KnowledgeClaimState::Retired, Some(retirement)) => {
                if matches!(
                    retirement.reason,
                    KnowledgeClaimRetirementReason::Superseded
                ) && retirement.superseded_by_claim_id.is_none()
                {
                    return Err(StorageError::Validation(
                        "superseded claims must name superseded_by_claim_id",
                    ));
                }
                if !matches!(
                    retirement.reason,
                    KnowledgeClaimRetirementReason::Superseded
                ) && retirement.superseded_by_claim_id.is_some()
                {
                    return Err(StorageError::Validation(
                        "superseded_by_claim_id requires retirement reason 'superseded'",
                    ));
                }
                (
                    Some(retirement.reason.as_str().to_owned()),
                    retirement.superseded_by_claim_id,
                )
            }
            (KnowledgeClaimState::Retired, None) => {
                return Err(StorageError::Validation(
                    "retiring a knowledge claim requires a retirement reason",
                ));
            }
            (_, Some(_)) => {
                return Err(StorageError::Validation(
                    "retirement payload only applies when entering 'retired'",
                ));
            }
            (_, None) => (None, None),
        };

        // Optimistic transition: the WHERE pins the observed source state so a
        // concurrent transition cannot be silently overwritten.
        let rows: Vec<ClaimRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_claims SET lifecycle_state = $to_state, retirement_reason = $retirement_reason, superseded_by_claim_id = $superseded_by, resolution_receipt_event_id = $receipt ?? resolution_receipt_event_id, updated_at = time::now() WHERE claim_id = $claim_id AND lifecycle_state = $from_state RETURN AFTER;",
            vec![
                b("claim_id", claim_id.to_owned()),
                b("from_state", current.lifecycle_state.as_str().to_owned()),
                b("to_state", to_state.as_str().to_owned()),
                b("retirement_reason", retirement_reason),
                b(
                    "superseded_by",
                    opt_thing(KNOWLEDGE_CLAIMS_TABLE, superseded_by.as_deref()),
                ),
                b(
                    "receipt",
                    opt_thing(KERNEL_EVENT_LEDGER_TABLE, resolution_receipt_event_id),
                ),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Conflict(
                "knowledge claim lifecycle violation: state changed concurrently",
            ))
            .and_then(claim_to_domain)
    }

    async fn record_knowledge_claim_conflict(
        &self,
        claim_id: &str,
        conflicting_claim_id: &str,
        conflict_reason: &str,
        detected_in_run: Option<&str>,
    ) -> StorageResult<KnowledgeClaimConflict> {
        if claim_id == conflicting_claim_id {
            return Err(StorageError::Validation(
                "a knowledge claim cannot conflict with itself",
            ));
        }
        if conflict_reason.trim().is_empty() {
            return Err(StorageError::Validation(
                "knowledge claim conflict_reason is required",
            ));
        }
        let conflict_id = new_knowledge_id("KCC");
        // Statements: BEGIN(0) reverse-guard(1) create(2) claims-update(3) COMMIT.
        let result: Result<Vec<ConflictRecord>, SurrealStorageError> = raw_rows_at(
            self.storage(),
            "BEGIN TRANSACTION;\n\
             IF (SELECT VALUE id FROM knowledge_claim_conflicts WHERE claim_id = type::record('knowledge_claims', $conflicting_claim_id) AND conflicting_claim_id = type::record('knowledge_claims', $claim_id) LIMIT 1)[0] != NONE { THROW 'HSK-KCC-REVERSE-EXISTS'; };\n\
             CREATE type::record('knowledge_claim_conflicts', $conflict_id) CONTENT { conflict_id: $conflict_id, claim_id: type::record('knowledge_claims', $claim_id), conflicting_claim_id: type::record('knowledge_claims', $conflicting_claim_id), conflict_reason: $conflict_reason, detected_in_run: $detected_in_run } RETURN AFTER;\n\
             UPDATE knowledge_claims SET lifecycle_state = 'conflicted', updated_at = time::now() WHERE claim_id IN [$claim_id, $conflicting_claim_id] AND lifecycle_state IN ['proposed', 'accepted'] RETURN NONE;\n\
             COMMIT TRANSACTION;",
            vec![
                b("conflict_id", conflict_id),
                b("claim_id", claim_id.to_owned()),
                b("conflicting_claim_id", conflicting_claim_id.to_owned()),
                b("conflict_reason", conflict_reason.to_owned()),
                b(
                    "detected_in_run",
                    opt_thing(KNOWLEDGE_INDEX_RUNS_TABLE, detected_in_run),
                ),
            ],
            2,
        )
        .await;
        let rows = result.map_err(|error| {
            map_guarded_err(
                error,
                &[("HSK-KCC-REVERSE-EXISTS", || {
                    StorageError::Conflict(
                        "knowledge claim conflict pair already exists in reverse order",
                    )
                })],
            )
        })?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge claim conflict CREATE returned no record".to_owned(),
            ))
            .and_then(conflict_to_domain)
    }

    async fn resolve_knowledge_claim_conflict(
        &self,
        conflict_id: &str,
        resolution_receipt_event_id: &str,
    ) -> StorageResult<KnowledgeClaimConflict> {
        let receipt_aggregate: Option<LedgerAggregateRecord> = query_first_row(
            self.storage(),
            "SELECT aggregate_type, aggregate_id FROM $receipt;",
            vec![b(
                "receipt",
                thing(KERNEL_EVENT_LEDGER_TABLE, resolution_receipt_event_id),
            )],
        )
        .await?;
        if let Some(aggregate) = receipt_aggregate {
            if aggregate.aggregate_type != "knowledge_claim_conflict"
                || aggregate.aggregate_id != conflict_id
            {
                return Err(StorageError::Conflict(
                    "knowledge claim conflict resolution receipt aggregate mismatch",
                ));
            }
        }
        let rows: Vec<ConflictRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_claim_conflicts SET resolution_receipt_event_id = $receipt, resolved_at = time::now() WHERE conflict_id = $conflict_id AND resolved_at = NONE RETURN AFTER;",
            vec![
                b("conflict_id", conflict_id.to_owned()),
                b(
                    "receipt",
                    thing(KERNEL_EVENT_LEDGER_TABLE, resolution_receipt_event_id),
                ),
            ],
        )
        .await?;
        match rows.into_iter().next() {
            Some(row) => conflict_to_domain(row),
            None => {
                let exists: Vec<RecordId> = query_rows(
                    self.storage(),
                    "SELECT VALUE id FROM knowledge_claim_conflicts WHERE conflict_id = $conflict_id;",
                    vec![b("conflict_id", conflict_id.to_owned())],
                )
                .await?;
                if exists.is_empty() {
                    Err(StorageError::NotFound("knowledge claim conflict"))
                } else {
                    Err(StorageError::Conflict(
                        "knowledge claim conflict is already resolved",
                    ))
                }
            }
        }
    }

    async fn list_knowledge_claim_conflicts(
        &self,
        claim_id: &str,
    ) -> StorageResult<Vec<KnowledgeClaimConflict>> {
        let rows: Vec<ConflictRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_claim_conflicts WHERE claim_id = type::record('knowledge_claims', $claim_id) OR conflicting_claim_id = type::record('knowledge_claims', $claim_id) ORDER BY detected_at ASC;",
            vec![b("claim_id", claim_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(conflict_to_domain).collect()
    }

    async fn create_knowledge_memory_passage(
        &self,
        new_passage: NewKnowledgeMemoryPassage,
    ) -> StorageResult<KnowledgeMemoryPassage> {
        validate_new_passage(&new_passage)?;
        let passage_id = new_knowledge_id("KMP");
        // Statements: BEGIN(0) create(1) lineage-loop(2) COMMIT.
        let statement =
            format!("BEGIN TRANSACTION;\n{PASSAGE_INSERT_STATEMENTS}\nCOMMIT TRANSACTION;");
        let rows: Vec<PassageRecord> = raw_rows_at(
            self.storage(),
            statement,
            passage_insert_binds(&passage_id, &new_passage),
            1,
        )
        .await
        .map_err(map_err)?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge memory passage CREATE returned no record".to_owned(),
            ))
            .and_then(passage_to_domain)
    }

    async fn get_knowledge_memory_passage(
        &self,
        passage_id: &str,
    ) -> StorageResult<Option<KnowledgeMemoryPassage>> {
        query_first_row::<PassageRecord>(
            self.storage(),
            "SELECT * FROM knowledge_memory_passages WHERE passage_id = $passage_id;",
            vec![b("passage_id", passage_id.to_owned())],
        )
        .await?
        .map(passage_to_domain)
        .transpose()
    }

    async fn list_knowledge_passage_evidence(
        &self,
        passage_id: &str,
    ) -> StorageResult<Vec<KnowledgePassageEvidenceRef>> {
        let rows: Vec<EvidenceRecord> = query_rows(
            self.storage(),
            "SELECT ref_kind, source_id, claim_id, span_id, ordinal FROM knowledge_passage_evidence WHERE passage_id = type::record('knowledge_memory_passages', $passage_id) ORDER BY ordinal ASC;",
            vec![b("passage_id", passage_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(evidence_to_domain).collect()
    }

    async fn set_knowledge_passage_compaction(
        &self,
        passage_id: &str,
        compaction_policy: KnowledgeCompactionPolicy,
        refresh_freshness: bool,
    ) -> StorageResult<KnowledgeMemoryPassage> {
        let rows: Vec<PassageRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_memory_passages SET compaction_policy = $compaction_policy, freshness_at = IF $refresh_freshness { time::now() } ELSE { freshness_at }, updated_at = time::now() WHERE passage_id = $passage_id RETURN AFTER;",
            vec![
                b("passage_id", passage_id.to_owned()),
                b(
                    "compaction_policy",
                    compaction_policy.as_str().to_owned(),
                ),
                b("refresh_freshness", refresh_freshness),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge memory passage"))
            .and_then(passage_to_domain)
    }

    async fn upsert_knowledge_wiki_projection(
        &self,
        new_projection: NewKnowledgeWikiProjection,
    ) -> StorageResult<KnowledgeWikiProjection> {
        if new_projection.title.trim() != new_projection.title || new_projection.title.is_empty() {
            return Err(StorageError::Validation(
                "knowledge projection title must be non-empty and trimmed",
            ));
        }
        if !is_sha256_hex(&new_projection.staleness_hash) {
            return Err(StorageError::Validation(
                "knowledge projection staleness_hash must be lowercase sha256 hex",
            ));
        }
        let keys = vec![LockKey::natural_key(
            new_projection.workspace_id.clone(),
            "knowledge_wiki_projection_identity",
            format!(
                "{}|{}",
                new_projection.projection_kind.as_str(),
                new_projection.title
            ),
        )];
        let replay_key = format!(
            "kwp:{}:{}:{}",
            new_projection.workspace_id,
            new_projection.projection_kind.as_str(),
            new_projection.title
        );
        let new_projection = &new_projection;
        let rows: Vec<ProjectionRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_wiki_projections_identity"),
            || {
                let projection_id = new_knowledge_id("KWP");
                query_rows(
                    self.storage(),
                    "IF (SELECT VALUE id FROM knowledge_wiki_projections WHERE workspace_id = $workspace AND projection_kind = $projection_kind AND title = $title LIMIT 1)[0] != NONE { RETURN UPDATE knowledge_wiki_projections SET source_records = $source_records, rendered_content = $rendered_content, rebuild_status = 'stale', staleness_hash = $staleness_hash, updated_at = time::now() WHERE workspace_id = $workspace AND projection_kind = $projection_kind AND title = $title RETURN AFTER; } ELSE { RETURN CREATE type::record('knowledge_wiki_projections', $projection_id) CONTENT { projection_id: $projection_id, workspace_id: $workspace, projection_kind: $projection_kind, title: $title, source_records: $source_records, rendered_content: $rendered_content, rebuild_status: 'stale', staleness_hash: $staleness_hash } RETURN AFTER; };",
                    vec![
                        b("projection_id", projection_id),
                        b(
                            "workspace",
                            thing(WORKSPACES_TABLE, &new_projection.workspace_id),
                        ),
                        b(
                            "projection_kind",
                            new_projection.projection_kind.as_str().to_owned(),
                        ),
                        b("title", new_projection.title.clone()),
                        b("source_records", new_projection.source_records.clone()),
                        b("rendered_content", new_projection.rendered_content.clone()),
                        b("staleness_hash", new_projection.staleness_hash.clone()),
                    ],
                )
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge wiki projection upsert returned no record".to_owned(),
            ))
            .and_then(projection_to_domain)
    }

    async fn get_knowledge_wiki_projection(
        &self,
        projection_id: &str,
    ) -> StorageResult<Option<KnowledgeWikiProjection>> {
        query_first_row::<ProjectionRecord>(
            self.storage(),
            "SELECT * FROM knowledge_wiki_projections WHERE projection_id = $projection_id;",
            vec![b("projection_id", projection_id.to_owned())],
        )
        .await?
        .map(projection_to_domain)
        .transpose()
    }

    async fn mark_knowledge_projection_rebuilt(
        &self,
        projection_id: &str,
        staleness_hash: &str,
        rendered_content: &str,
        rebuild_receipt_event_id: Option<&str>,
    ) -> StorageResult<KnowledgeWikiProjection> {
        if !is_sha256_hex(staleness_hash) {
            return Err(StorageError::Validation(
                "knowledge projection staleness_hash must be lowercase sha256 hex",
            ));
        }
        let rows: Vec<ProjectionRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_wiki_projections SET rebuild_status = 'fresh', staleness_hash = $staleness_hash, rendered_content = $rendered_content, rebuild_receipt_event_id = $rebuild_receipt, last_rebuilt_at = time::now(), updated_at = time::now() WHERE projection_id = $projection_id RETURN AFTER;",
            vec![
                b("projection_id", projection_id.to_owned()),
                b("staleness_hash", staleness_hash.to_owned()),
                b("rendered_content", rendered_content.to_owned()),
                b(
                    "rebuild_receipt",
                    opt_thing(KERNEL_EVENT_LEDGER_TABLE, rebuild_receipt_event_id),
                ),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge wiki projection"))
            .and_then(projection_to_domain)
    }

    async fn set_knowledge_projection_rebuild_status(
        &self,
        projection_id: &str,
        rebuild_status: KnowledgeRebuildStatus,
    ) -> StorageResult<KnowledgeWikiProjection> {
        let rows: Vec<ProjectionRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_wiki_projections SET rebuild_status = $rebuild_status, updated_at = time::now() WHERE projection_id = $projection_id RETURN AFTER;",
            vec![
                b("projection_id", projection_id.to_owned()),
                b("rebuild_status", rebuild_status.as_str().to_owned()),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge wiki projection"))
            .and_then(projection_to_domain)
    }

    async fn delete_knowledge_wiki_projection(&self, projection_id: &str) -> StorageResult<()> {
        let deleted: Vec<SurrealValueData> = query_rows(
            self.storage(),
            "DELETE knowledge_wiki_projections WHERE projection_id = $projection_id RETURN BEFORE;",
            vec![b("projection_id", projection_id.to_owned())],
        )
        .await?;
        if deleted.is_empty() {
            return Err(StorageError::NotFound("knowledge wiki projection"));
        }
        Ok(())
    }

    async fn create_knowledge_rich_document(
        &self,
        new_document: NewKnowledgeRichDocument,
    ) -> StorageResult<KnowledgeRichDocument> {
        self.create_knowledge_rich_document_with_profile_read(new_document, None)
            .await
    }

    async fn create_knowledge_rich_document_with_profile_read(
        &self,
        new_document: NewKnowledgeRichDocument,
        profile_can_read_fs: Option<bool>,
    ) -> StorageResult<KnowledgeRichDocument> {
        // No natural key of its own (a fresh KRD id is generated per attempt,
        // and a commit conflict wrote nothing, so the re-run creates exactly
        // one document), but the transaction writes the title anchor so a
        // concurrent delete of another document with this title cannot decide
        // its backlink scope without seeing this create (R1-1-2).
        let anchor = title_anchor(&new_document.workspace_id, &new_document.title);
        let keys = vec![LockKey::natural_key(
            new_document.workspace_id.clone(),
            TITLE_ANCHOR_LOCK_KIND,
            anchor.title_key.clone(),
        )];
        let replay_key = format!(
            "krd-create:{}:{}",
            new_document.workspace_id,
            knowledge_canonical_json_sha256(&new_document.content_json)
        );
        let new_document = &new_document;
        let anchor = &anchor;
        guarded_mutation(self, keys, replay_key, None, || {
            create_rich_document_transaction(
                self.storage(),
                new_document,
                anchor,
                profile_can_read_fs,
            )
        })
        .await
    }

    async fn create_knowledge_rich_document_if_title_absent(
        &self,
        new_document: NewKnowledgeRichDocument,
    ) -> StorageResult<(KnowledgeRichDocument, bool)> {
        self.create_knowledge_rich_document_if_title_absent_with_profile_read(new_document, None)
            .await
    }

    async fn create_knowledge_rich_document_if_title_absent_with_profile_read(
        &self,
        new_document: NewKnowledgeRichDocument,
        profile_can_read_fs: Option<bool>,
    ) -> StorageResult<(KnowledgeRichDocument, bool)> {
        if new_document.title.trim() != new_document.title || new_document.title.is_empty() {
            return Err(StorageError::Validation(
                "knowledge rich document title must be non-empty and trimmed",
            ));
        }
        // Independent creators of one normalized title are serialized by the
        // title write anchor inside the create transaction; the keyed lock only
        // shapes local contention (MT-142 AC-142-8).
        let anchor = title_anchor(&new_document.workspace_id, &new_document.title);
        let keys = vec![LockKey::natural_key(
            new_document.workspace_id.clone(),
            TITLE_ANCHOR_LOCK_KIND,
            anchor.title_key.clone(),
        )];
        let replay_key = format!("krd-title:{}", anchor.anchor_key);
        let new_document = &new_document;
        let anchor = &anchor;
        guarded_mutation(self, keys, replay_key, None, || {
            create_if_title_absent_attempt(self, new_document, anchor, profile_can_read_fs)
        })
        .await
    }

    async fn get_knowledge_rich_document(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<Option<KnowledgeRichDocument>> {
        read_live_rich_document(self.storage(), rich_document_id).await
    }

    async fn get_knowledge_rich_document_by_document_id(
        &self,
        workspace_id: &str,
        document_id: &str,
    ) -> StorageResult<Option<KnowledgeRichDocument>> {
        query_first_row::<RichDocRecord>(
            self.storage(),
            "SELECT * FROM knowledge_rich_documents WHERE workspace_id = $workspace AND document_id = type::record('documents', $document_id) AND deleted_at = NONE ORDER BY updated_at DESC, rich_document_id DESC LIMIT 1;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("document_id", document_id.to_owned()),
            ],
        )
        .await?
        .map(rich_document_to_domain)
        .transpose()
    }

    async fn get_knowledge_rich_document_draft(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<Option<KnowledgeRichDocumentDraft>> {
        query_first_row::<DraftRecord>(
            self.storage(),
            "SELECT * FROM knowledge_rich_document_drafts WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id);",
            vec![b("doc_id", rich_document_id.to_owned())],
        )
        .await?
        .map(draft_to_domain)
        .transpose()
    }

    async fn upsert_knowledge_rich_document_draft(
        &self,
        upsert: UpsertKnowledgeRichDocumentDraft,
    ) -> StorageResult<KnowledgeRichDocumentDraft> {
        if upsert.base_doc_version < 1 {
            return Err(StorageError::Validation(
                "knowledge rich document draft base_doc_version must be >= 1",
            ));
        }
        if !is_sha256_hex(&upsert.base_content_sha256) {
            return Err(StorageError::Validation(
                "knowledge rich document draft base_content_sha256 must be a sha256 hex digest",
            ));
        }
        for value in [
            upsert.actor_kind.as_str(),
            upsert.actor_id.as_str(),
            upsert.kernel_task_run_id.as_str(),
            upsert.session_run_id.as_str(),
        ] {
            if value.trim() != value || value.is_empty() {
                return Err(StorageError::Validation(
                    "knowledge rich document draft identity fields must be non-empty and trimmed",
                ));
            }
        }
        if !matches!(
            upsert.actor_kind.as_str(),
            "operator" | "local_model" | "cloud_model" | "validator" | "system" | "unauthenticated"
        ) {
            return Err(StorageError::Validation(
                "knowledge rich document draft actor_kind must be a document actor kind",
            ));
        }
        let draft_content_sha256 = knowledge_canonical_json_sha256(&upsert.content_json);

        // The live-document guard runs inside the transaction (THROW
        // HSK-KRD-NOT-FOUND) and the UPSERT is keyed by the document id, so
        // the invariant holds without any lock; the keyed lock only orders
        // same-document drafts locally.
        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            upsert.rich_document_id.clone(),
        )];
        let replay_key = format!(
            "krd-draft:{}:{draft_content_sha256}",
            upsert.rich_document_id
        );
        let upsert = &upsert;
        let draft_content_sha256 = &draft_content_sha256;
        guarded_mutation(self, keys, replay_key, None, || async move {
            let document = read_live_rich_document(self.storage(), &upsert.rich_document_id)
                .await?
                .ok_or(StorageError::NotFound("knowledge rich document"))?;
            // Statements: BEGIN(0) live-guard(1) upsert(2) COMMIT.
            let result: Result<Vec<DraftRecord>, SurrealStorageError> = raw_rows_at(
                self.storage(),
                "BEGIN TRANSACTION;\n\
                 IF (SELECT VALUE id FROM knowledge_rich_documents WHERE rich_document_id = $doc_id AND deleted_at = NONE LIMIT 1)[0] = NONE { THROW 'HSK-KRD-NOT-FOUND'; };\n\
                 UPSERT type::record('knowledge_rich_document_drafts', type::record('knowledge_rich_documents', $doc_id)) SET rich_document_id = type::record('knowledge_rich_documents', $doc_id), workspace_id = $workspace, base_doc_version = $base_doc_version, base_content_sha256 = $base_content_sha256, draft_content_json = $draft_content_json, draft_content_sha256 = $draft_content_sha256, actor_kind = $actor_kind, actor_id = $actor_id, kernel_task_run_id = $kernel_task_run_id, session_run_id = $session_run_id, updated_at = time::now() RETURN AFTER;\n\
                 COMMIT TRANSACTION;",
                vec![
                    b("doc_id", upsert.rich_document_id.clone()),
                    b("workspace", thing(WORKSPACES_TABLE, &document.workspace_id)),
                    b("base_doc_version", upsert.base_doc_version),
                    b("base_content_sha256", upsert.base_content_sha256.clone()),
                    b("draft_content_json", upsert.content_json.clone()),
                    b("draft_content_sha256", draft_content_sha256.clone()),
                    b("actor_kind", upsert.actor_kind.clone()),
                    b("actor_id", upsert.actor_id.clone()),
                    b("kernel_task_run_id", upsert.kernel_task_run_id.clone()),
                    b("session_run_id", upsert.session_run_id.clone()),
                ],
                2,
            )
            .await;
            let rows = result.map_err(|error| {
                map_guarded_err(
                    error,
                    &[("HSK-KRD-NOT-FOUND", || {
                        StorageError::NotFound("knowledge rich document")
                    })],
                )
            })?;
            rows.into_iter()
                .next()
                .ok_or(StorageError::NotFound("knowledge rich document"))
                .and_then(draft_to_domain)
        })
        .await
    }

    async fn clear_knowledge_rich_document_draft(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<bool> {
        // DELETE is idempotent; only the returned bool can differ under a race.
        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            rich_document_id.to_owned(),
        )];
        let replay_key = format!("krd-draft-clear:{rich_document_id}");
        guarded_mutation(self, keys, replay_key, None, || async move {
            read_live_rich_document(self.storage(), rich_document_id)
                .await?
                .ok_or(StorageError::NotFound("knowledge rich document"))?;
            let deleted: Vec<SurrealValueData> = query_rows(
                self.storage(),
                "DELETE knowledge_rich_document_drafts WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) RETURN BEFORE;",
                vec![b("doc_id", rich_document_id.to_owned())],
            )
            .await?;
            Ok(!deleted.is_empty())
        })
        .await
    }

    async fn save_knowledge_rich_document_version(
        &self,
        rich_document_id: &str,
        expected_version: i64,
        content_json: JsonValue,
        crdt_document_id: Option<&str>,
        crdt_snapshot_id: Option<&str>,
        promotion_receipt_event_id: Option<&str>,
    ) -> StorageResult<KnowledgeRichDocument> {
        self.save_knowledge_rich_document_version_with_receipt(
            rich_document_id,
            expected_version,
            &content_json,
            crdt_document_id,
            crdt_snapshot_id,
            promotion_receipt_event_id,
            false,
            None,
        )
        .await
        .map(|(document, _)| document)
    }

    async fn list_knowledge_rich_document_versions(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<Vec<KnowledgeRichDocumentVersion>> {
        let rows: Vec<VersionRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_rich_document_versions WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) ORDER BY doc_version ASC;",
            vec![b("doc_id", rich_document_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(version_to_domain).collect()
    }

    async fn list_knowledge_rich_document_version_metas(
        &self,
        rich_document_id: &str,
        limit: i64,
        offset: i64,
    ) -> StorageResult<Vec<KnowledgeRichDocumentVersionMeta>> {
        // MT-156: metadata only - content_json is deliberately NOT selected so
        // a long history can never balloon the response.
        let rows: Vec<VersionMetaRecord> = query_rows(
            self.storage(),
            "SELECT rich_document_id, doc_version, schema_version, content_sha256, crdt_snapshot_id, promotion_receipt_event_id, created_at FROM knowledge_rich_document_versions WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) ORDER BY doc_version ASC LIMIT $limit START $offset;",
            vec![
                b("doc_id", rich_document_id.to_owned()),
                b("limit", limit.max(0)),
                b("offset", offset.max(0)),
            ],
        )
        .await?;
        rows.into_iter().map(version_meta_to_domain).collect()
    }

    async fn count_knowledge_rich_document_versions(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<i64> {
        let counts: Vec<i64> = query_rows(
            self.storage(),
            "RETURN array::len((SELECT VALUE id FROM knowledge_rich_document_versions WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id)));",
            vec![b("doc_id", rich_document_id.to_owned())],
        )
        .await?;
        Ok(counts.into_iter().next().unwrap_or(0))
    }

    async fn get_knowledge_rich_document_version(
        &self,
        rich_document_id: &str,
        doc_version: i64,
    ) -> StorageResult<Option<KnowledgeRichDocumentVersion>> {
        query_first_row::<VersionRecord>(
            self.storage(),
            "SELECT * FROM knowledge_rich_document_versions WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND doc_version = $doc_version;",
            vec![
                b("doc_id", rich_document_id.to_owned()),
                b("doc_version", doc_version),
            ],
        )
        .await?
        .map(version_to_domain)
        .transpose()
    }

    async fn rename_knowledge_rich_document(
        &self,
        rich_document_id: &str,
        title: &str,
        expected_updated_at: Option<DateTime<Utc>>,
    ) -> StorageResult<KnowledgeRichDocument> {
        if title.trim() != title || title.is_empty() {
            return Err(StorageError::Validation(
                "knowledge rich document title must be non-empty and trimmed",
            ));
        }
        // The updated_at compare-and-set is inside the transaction (the
        // UPDATE writes the row, so the engine validates it at commit); with
        // `None` the contract is last-writer-wins and a re-run is idempotent.
        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            rich_document_id.to_owned(),
        )];
        let replay_key = format!("krd-rename:{rich_document_id}:{title}");
        guarded_mutation(self, keys, replay_key, None, || async move {
            let current = read_live_rich_document(self.storage(), rich_document_id)
                .await?
                .ok_or(StorageError::NotFound("knowledge rich document"))?;
            if let Some(expected) = expected_updated_at {
                if current.updated_at != expected {
                    return Err(StorageError::Conflict(
                        "knowledge_rich_document_stale_updated_at",
                    ));
                }
            }
            let (_, search_text) = loom_projection_inputs(title, &current.content_json)?;
            let index = document_index_write(
                self.storage(),
                &current.workspace_id,
                rich_document_id,
                &current.content_sha256,
                &search_text,
            )
            .await?;
            // A rename changes which live documents hold BOTH titles, and the
            // atomic delete decides its backlink scope from exactly that set,
            // so the transaction writes both anchors (R1-1-2 remediation (b)).
            // MT-152 I-152-1: the OLD title's anchor is reclaimed when this
            // document was its last live holder (see `TitleAnchor`).
            let new_anchor = title_anchor(&current.workspace_id, title);
            let previous_anchor = title_anchor(&current.workspace_id, &current.title);
            // Statements: BEGIN(0) guarded-rename(1) loom-title(2) search(3)
            // final-select(4) title anchors(5..) COMMIT; the appended anchors
            // keep the read-back index 4 stable.
            let new_anchor_statement = title_anchor_statement(TITLE_ANCHOR_SLOT_CURRENT);
            let previous_anchor_statement = if previous_anchor.anchor_key == new_anchor.anchor_key {
                String::new()
            } else {
                title_anchor_reclaim_statement(TITLE_ANCHOR_SLOT_PREVIOUS)
            };
            let statement = format!(
                "BEGIN TRANSACTION;\n\
                 IF array::len((UPDATE knowledge_rich_documents SET title = $doc_title, updated_at = time::now() WHERE rich_document_id = $doc_id AND deleted_at = NONE AND ($expected_updated_at = NONE OR updated_at = $expected_updated_at) RETURN AFTER)) != 1 {{ THROW 'HSK-KRD-RENAME-STALE'; }};\n\
                 IF array::len((UPDATE loom_blocks SET title = $doc_title, updated_at = time::now() WHERE block_id = $doc_id AND workspace_id = $workspace AND content_type = 'note' RETURN AFTER)) != 1 {{ THROW 'HSK-KRD-RENAME-LOOM-MISSING'; }};\n\
                 {SEARCH_PROJECTION_STATEMENT}\n\
                 SELECT * FROM knowledge_rich_documents WHERE rich_document_id = $doc_id;\n\
                 {new_anchor_statement}\n\
                 {previous_anchor_statement}\n\
                 COMMIT TRANSACTION;"
            );
            let mut binds = vec![
                b("doc_id", rich_document_id.to_owned()),
                b("doc_title", title.to_owned()),
                b(
                    "expected_updated_at",
                    expected_updated_at.map(Datetime::from),
                ),
                b("workspace", thing(WORKSPACES_TABLE, &current.workspace_id)),
                b("doc_block_id", rich_document_id.to_owned()),
                b("doc_search_text", search_text),
            ];
            binds.extend(document_index_binds(index));
            binds.extend(title_anchor_binds(TITLE_ANCHOR_SLOT_CURRENT, &new_anchor));
            if !previous_anchor_statement.is_empty() {
                binds.extend(title_anchor_binds(
                    TITLE_ANCHOR_SLOT_PREVIOUS,
                    &previous_anchor,
                ));
            }
            let result: Result<Vec<RichDocRecord>, SurrealStorageError> =
                raw_rows_at(self.storage(), statement, binds, 4).await;
            let rows = result.map_err(|error| {
                map_guarded_err(
                    error,
                    &[
                        ("HSK-KRD-RENAME-STALE", || {
                            StorageError::Conflict("knowledge_rich_document_stale_updated_at")
                        }),
                        ("HSK-KRD-RENAME-LOOM-MISSING", || {
                            StorageError::Conflict(
                                "rich document LoomBlock projection missing during rename",
                            )
                        }),
                        LOOM_IDENTITY_GUARDS[1],
                    ],
                )
            })?;
            rows.into_iter()
                .next()
                .ok_or(StorageError::NotFound("knowledge rich document"))
                .and_then(rich_document_to_domain)
        })
        .await
    }

    async fn move_knowledge_rich_document(
        &self,
        rich_document_id: &str,
        project_ref: Option<&str>,
        folder_ref: Option<&str>,
    ) -> StorageResult<KnowledgeRichDocument> {
        let rows: Vec<RichDocRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_rich_documents SET project_ref = $project_ref, folder_ref = $folder_ref, updated_at = time::now() WHERE rich_document_id = $doc_id AND deleted_at = NONE RETURN AFTER;",
            vec![
                b("doc_id", rich_document_id.to_owned()),
                b("project_ref", project_ref.map(str::to_owned)),
                b("folder_ref", folder_ref.map(str::to_owned)),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge rich document"))
            .and_then(rich_document_to_domain)
    }

    async fn set_knowledge_rich_document_authority_label(
        &self,
        rich_document_id: &str,
        authority_label: &str,
    ) -> StorageResult<KnowledgeRichDocument> {
        if !matches!(authority_label, "draft" | "promoted" | "archived") {
            return Err(StorageError::Validation(
                "knowledge rich document authority_label must be draft|promoted|archived",
            ));
        }
        let rows: Vec<RichDocRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_rich_documents SET authority_label = $authority_label, updated_at = time::now() WHERE rich_document_id = $doc_id AND deleted_at = NONE RETURN AFTER;",
            vec![
                b("doc_id", rich_document_id.to_owned()),
                b("authority_label", authority_label.to_owned()),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge rich document"))
            .and_then(rich_document_to_domain)
    }

    async fn list_knowledge_rich_documents(
        &self,
        workspace_id: &str,
        project_ref: Option<&str>,
        folder_ref: Option<&str>,
    ) -> StorageResult<Vec<KnowledgeRichDocument>> {
        let rows: Vec<RichDocRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_rich_documents WHERE workspace_id = $workspace AND deleted_at = NONE AND ($project_ref = NONE OR project_ref = $project_ref) AND ($folder_ref = NONE OR folder_ref = $folder_ref) ORDER BY updated_at DESC, rich_document_id ASC;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("project_ref", project_ref.map(str::to_owned)),
                b("folder_ref", folder_ref.map(str::to_owned)),
            ],
        )
        .await?;
        rows.into_iter().map(rich_document_to_domain).collect()
    }

    async fn upsert_knowledge_editor_code_node(
        &self,
        upsert: UpsertEditorCodeNode,
    ) -> StorageResult<KnowledgeEditorCodeNode> {
        if upsert.node_path.trim() != upsert.node_path || upsert.node_path.is_empty() {
            return Err(StorageError::Validation(
                "knowledge editor code node node_path must be non-empty and trimmed",
            ));
        }
        if upsert.language_id.trim() != upsert.language_id || upsert.language_id.is_empty() {
            return Err(StorageError::Validation(
                "knowledge editor code node language_id must be non-empty and trimmed",
            ));
        }
        // Document-scoped natural key: the scope field carries the owning
        // rich document id instead of a workspace id.
        let keys = vec![LockKey::natural_key(
            upsert.rich_document_id.clone(),
            "knowledge_editor_code_node_path",
            upsert.node_path.clone(),
        )];
        let replay_key = format!("kcn:{}:{}", upsert.rich_document_id, upsert.node_path);
        let round_trip_sha256 =
            crate::kernel::context_bundle::sha256_hex(upsert.code_text.as_bytes());
        let upsert = &upsert;
        let round_trip_sha256 = &round_trip_sha256;
        let rows: Vec<CodeNodeRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_editor_code_nodes_path"),
            || {
                let code_node_id = new_knowledge_id("KCN");
                query_rows(
                    self.storage(),
                    "IF (SELECT VALUE id FROM knowledge_editor_code_nodes WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND node_path = $node_path LIMIT 1)[0] != NONE { RETURN UPDATE knowledge_editor_code_nodes SET language_id = $language_id, code_text = $code_text, round_trip_sha256 = $round_trip_sha256, worker_requirements = $worker_requirements, source_mapping = $source_mapping, lint_diagnostics = $lint_diagnostics, updated_at = time::now() WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND node_path = $node_path RETURN AFTER; } ELSE { RETURN CREATE type::record('knowledge_editor_code_nodes', $code_node_id) CONTENT { code_node_id: $code_node_id, rich_document_id: type::record('knowledge_rich_documents', $doc_id), node_path: $node_path, language_id: $language_id, code_text: $code_text, round_trip_sha256: $round_trip_sha256, worker_requirements: $worker_requirements, source_mapping: $source_mapping, lint_diagnostics: $lint_diagnostics } RETURN AFTER; };",
                    vec![
                        b("code_node_id", code_node_id),
                        b("doc_id", upsert.rich_document_id.clone()),
                        b("node_path", upsert.node_path.clone()),
                        b("language_id", upsert.language_id.clone()),
                        b("code_text", upsert.code_text.clone()),
                        b("round_trip_sha256", round_trip_sha256.clone()),
                        b("worker_requirements", upsert.worker_requirements.clone()),
                        b("source_mapping", upsert.source_mapping.clone()),
                        b("lint_diagnostics", upsert.lint_diagnostics.clone()),
                    ],
                )
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge editor code node upsert returned no record".to_owned(),
            ))
            .and_then(code_node_to_domain)
    }

    async fn list_knowledge_editor_code_nodes(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<Vec<KnowledgeEditorCodeNode>> {
        let rows: Vec<CodeNodeRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_editor_code_nodes WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) ORDER BY node_path ASC;",
            vec![b("doc_id", rich_document_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(code_node_to_domain).collect()
    }

    async fn upsert_knowledge_document_embed(
        &self,
        upsert: UpsertKnowledgeDocumentEmbed,
    ) -> StorageResult<KnowledgeDocumentEmbed> {
        if upsert.block_id.trim() != upsert.block_id || upsert.block_id.is_empty() {
            return Err(StorageError::Validation(
                "knowledge document embed block_id must be non-empty and trimmed",
            ));
        }
        if !matches!(
            upsert.ref_kind.as_str(),
            "artifact" | "media" | "source" | "url"
        ) {
            return Err(StorageError::Validation(
                "knowledge document embed ref_kind must be artifact|media|source|url",
            ));
        }
        // Document-scoped natural key (scope field = owning rich document id).
        let keys = vec![LockKey::natural_key(
            upsert.rich_document_id.clone(),
            "knowledge_document_embed_block",
            upsert.block_id.clone(),
        )];
        let replay_key = format!("kemb:{}:{}", upsert.rich_document_id, upsert.block_id);
        let upsert = &upsert;
        // An upsert re-points the embed; resolution is fresh, so the update
        // branch resets the repair state to ok (MT-153 repair through relink).
        let rows: Vec<EmbedRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_document_embeds_block"),
            || {
                let embed_id = new_knowledge_id("KEMB");
                query_rows(
                    self.storage(),
                    "IF (SELECT VALUE id FROM knowledge_document_embeds WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND block_id = $block_id LIMIT 1)[0] != NONE { RETURN UPDATE knowledge_document_embeds SET ref_kind = $ref_kind, ref_value = $ref_value, caption = $caption, repair_state = 'ok', repair_reason = NONE, updated_at = time::now() WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND block_id = $block_id RETURN AFTER; } ELSE { RETURN CREATE type::record('knowledge_document_embeds', $embed_id) CONTENT { embed_id: $embed_id, rich_document_id: type::record('knowledge_rich_documents', $doc_id), block_id: $block_id, ref_kind: $ref_kind, ref_value: $ref_value, caption: $caption } RETURN AFTER; };",
                    vec![
                        b("embed_id", embed_id),
                        b("doc_id", upsert.rich_document_id.clone()),
                        b("block_id", upsert.block_id.clone()),
                        b("ref_kind", upsert.ref_kind.clone()),
                        b("ref_value", upsert.ref_value.clone()),
                        b("caption", upsert.caption.clone()),
                    ],
                )
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge document embed upsert returned no record".to_owned(),
            ))
            .and_then(embed_to_domain)
    }

    async fn list_knowledge_document_embeds(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<Vec<KnowledgeDocumentEmbed>> {
        let rows: Vec<EmbedRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_document_embeds WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) ORDER BY block_id ASC;",
            vec![b("doc_id", rich_document_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(embed_to_domain).collect()
    }

    async fn set_knowledge_document_embed_repair_state(
        &self,
        embed_id: &str,
        broken_reason: Option<&str>,
    ) -> StorageResult<KnowledgeDocumentEmbed> {
        let (state, reason) = match broken_reason {
            Some(reason) => ("broken", Some(reason.to_owned())),
            None => ("ok", None),
        };
        let rows: Vec<EmbedRecord> = query_rows(
            self.storage(),
            "UPDATE knowledge_document_embeds SET repair_state = $repair_state, repair_reason = $repair_reason, updated_at = time::now() WHERE embed_id = $embed_id RETURN AFTER;",
            vec![
                b("embed_id", embed_id.to_owned()),
                b("repair_state", state.to_owned()),
                b("repair_reason", reason),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge document embed"))
            .and_then(embed_to_domain)
    }

    async fn list_knowledge_document_broken_embeds(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<Vec<KnowledgeDocumentEmbed>> {
        let rows: Vec<EmbedRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_document_embeds WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id) AND repair_state = 'broken' ORDER BY block_id ASC;",
            vec![b("doc_id", rich_document_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(embed_to_domain).collect()
    }

    async fn replace_knowledge_document_embeds(
        &self,
        rich_document_id: &str,
        upserts: Vec<UpsertKnowledgeDocumentEmbed>,
    ) -> StorageResult<Vec<KnowledgeDocumentEmbed>> {
        // Sync semantics (MT-152): the document content is the source of
        // truth, so a re-save is delete-all-for-document + insert in one
        // transaction (mirrors replace_knowledge_document_backlinks).
        for upsert in &upserts {
            if upsert.block_id.trim() != upsert.block_id || upsert.block_id.is_empty() {
                return Err(StorageError::Validation(
                    "knowledge document embed block_id must be non-empty and trimmed",
                ));
            }
            if !matches!(
                upsert.ref_kind.as_str(),
                "artifact" | "media" | "source" | "url"
            ) {
                return Err(StorageError::Validation(
                    "knowledge document embed ref_kind must be artifact|media|source|url",
                ));
            }
        }
        let embed_rows: Vec<JsonValue> = upserts
            .iter()
            .map(|upsert| {
                let mut row = serde_json::Map::new();
                row.insert("embed_id".into(), JsonValue::from(new_knowledge_id("KEMB")));
                row.insert("block_id".into(), JsonValue::from(upsert.block_id.clone()));
                row.insert("ref_kind".into(), JsonValue::from(upsert.ref_kind.clone()));
                row.insert(
                    "ref_value".into(),
                    JsonValue::from(upsert.ref_value.clone()),
                );
                if let Some(caption) = &upsert.caption {
                    row.insert("caption".into(), JsonValue::from(caption.clone()));
                }
                JsonValue::Object(row)
            })
            .collect();
        let block_order: HashMap<String, usize> = upserts
            .iter()
            .enumerate()
            .map(|(index, upsert)| (upsert.block_id.clone(), index))
            .collect();
        // Statements: BEGIN(0) delete(1) insert-loop(2) final-select(3) COMMIT.
        let rows: Vec<EmbedRecord> = raw_rows_at(
            self.storage(),
            "BEGIN TRANSACTION;\n\
             DELETE knowledge_document_embeds WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id);\n\
             FOR $row IN $embed_rows { CREATE type::record('knowledge_document_embeds', $row.embed_id) CONTENT { embed_id: $row.embed_id, rich_document_id: type::record('knowledge_rich_documents', $doc_id), block_id: $row.block_id, ref_kind: $row.ref_kind, ref_value: $row.ref_value, caption: $row.caption } RETURN NONE; };\n\
             SELECT * FROM knowledge_document_embeds WHERE rich_document_id = type::record('knowledge_rich_documents', $doc_id);\n\
             COMMIT TRANSACTION;",
            vec![
                b("doc_id", rich_document_id.to_owned()),
                b("embed_rows", JsonValue::Array(embed_rows)),
            ],
            3,
        )
        .await
        .map_err(map_err)?;
        let mut out = rows
            .into_iter()
            .map(embed_to_domain)
            .collect::<StorageResult<Vec<_>>>()?;
        // Return rows in upsert order, as the removed backend did.
        out.sort_by_key(|embed| {
            block_order
                .get(&embed.block_id)
                .copied()
                .unwrap_or(usize::MAX)
        });
        Ok(out)
    }

    async fn upsert_knowledge_document_backlink(
        &self,
        upsert: UpsertKnowledgeDocumentBacklink,
    ) -> StorageResult<KnowledgeDocumentBacklink> {
        let keys = vec![LockKey::natural_key(
            upsert.workspace_id.clone(),
            "knowledge_document_backlink_relationship",
            upsert.relationship_id.clone(),
        )];
        let replay_key = format!("kdbl:{}:{}", upsert.workspace_id, upsert.relationship_id);
        let upsert = &upsert;
        let rows: Vec<BacklinkRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_document_backlinks_relationship"),
            || {
                let backlink_id = new_knowledge_id("KDBL");
                query_rows(
                    self.storage(),
                    "IF (SELECT VALUE id FROM knowledge_document_backlinks WHERE workspace_id = $workspace AND relationship_id = $relationship_id LIMIT 1)[0] != NONE { RETURN UPDATE knowledge_document_backlinks SET source_document_id = type::record('knowledge_rich_documents', $source_key), link_kind = $link_kind, target = $target, block_id = $block_id, updated_at = time::now() WHERE workspace_id = $workspace AND relationship_id = $relationship_id RETURN AFTER; } ELSE { RETURN CREATE type::record('knowledge_document_backlinks', $backlink_id) CONTENT { backlink_id: $backlink_id, workspace_id: $workspace, relationship_id: $relationship_id, source_document_id: type::record('knowledge_rich_documents', $source_key), link_kind: $link_kind, target: $target, block_id: $block_id } RETURN AFTER; };",
                    vec![
                        b("backlink_id", backlink_id),
                        b("workspace", thing(WORKSPACES_TABLE, &upsert.workspace_id)),
                        b("relationship_id", upsert.relationship_id.clone()),
                        b("source_key", upsert.source_document_id.clone()),
                        b("link_kind", upsert.link_kind.clone()),
                        b("target", upsert.target.clone()),
                        b("block_id", upsert.block_id.clone()),
                    ],
                )
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge document backlink upsert returned no record".to_owned(),
            ))
            .and_then(backlink_to_domain)
    }

    async fn replace_knowledge_document_backlinks(
        &self,
        source_document_id: &str,
        upserts: Vec<UpsertKnowledgeDocumentBacklink>,
    ) -> StorageResult<Vec<KnowledgeDocumentBacklink>> {
        self.replace_knowledge_document_backlinks_with_profile_read(
            source_document_id,
            upserts,
            None,
        )
        .await
    }

    async fn replace_knowledge_document_backlinks_with_profile_read(
        &self,
        source_document_id: &str,
        upserts: Vec<UpsertKnowledgeDocumentBacklink>,
        profile_can_read_fs: Option<bool>,
    ) -> StorageResult<Vec<KnowledgeDocumentBacklink>> {
        // Content-derived, idempotent rebuild: the prior-state read, target
        // resolution and the atomic rewrite all run inside the retried attempt.
        // Target liveness is not revalidated in the transaction; that derived
        // staleness (rebuilt on the next save) is accepted by decision
        // `MT-142-D-006-DERIVED-BACKLINK-STALENESS` in
        // `.GOV/task_packets/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1/MT-142.json`.
        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            source_document_id.to_owned(),
        )];
        let replay_key = format!("krd-backlinks:{source_document_id}");
        let upserts = &upserts;
        guarded_mutation(self, keys, replay_key, None, || async move {
            replace_backlinks_attempt(
                self.storage(),
                source_document_id,
                upserts,
                profile_can_read_fs,
            )
            .await
        })
        .await
    }

    async fn list_knowledge_document_backlinks_from(
        &self,
        source_document_id: &str,
    ) -> StorageResult<Vec<KnowledgeDocumentBacklink>> {
        let rows: Vec<BacklinkRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_document_backlinks WHERE source_document_id = type::record('knowledge_rich_documents', $source_key) ORDER BY link_kind ASC, target ASC, block_id ASC;",
            vec![b("source_key", source_document_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(backlink_to_domain).collect()
    }

    async fn list_knowledge_document_backlinks_to(
        &self,
        workspace_id: &str,
        link_kind: &str,
        target: &str,
    ) -> StorageResult<Vec<KnowledgeDocumentBacklink>> {
        let rows: Vec<BacklinkRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_document_backlinks WHERE workspace_id = $workspace AND link_kind = $link_kind AND target = $target ORDER BY source_document_id ASC, block_id ASC;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("link_kind", link_kind.to_owned()),
                b("target", target.to_owned()),
            ],
        )
        .await?;
        rows.into_iter().map(backlink_to_domain).collect()
    }

    async fn record_knowledge_context_bundle(
        &self,
        new_bundle: NewKnowledgeContextBundle,
    ) -> StorageResult<KnowledgeContextBundle> {
        for item in &new_bundle.items {
            if item.ref_id.trim() != item.ref_id || item.ref_id.is_empty() {
                return Err(StorageError::Validation(
                    "knowledge bundle item ref_id must be non-empty and trimmed",
                ));
            }
            let citation_marks_unsupported = item
                .citation
                .as_deref()
                .is_some_and(|citation| citation.ends_with("@UNSUPPORTED"));
            if item.supported && (item.unsupported_reason.is_some() || citation_marks_unsupported) {
                return Err(StorageError::Validation(
                    "supported knowledge bundle items must not carry unsupported markers",
                ));
            }
            if !item.supported {
                let reason = item.unsupported_reason.as_deref().unwrap_or("");
                if reason.trim() != reason || reason.is_empty() {
                    return Err(StorageError::Validation(
                        "unsupported knowledge bundle items must carry a trimmed unsupported_reason",
                    ));
                }
                if item
                    .citation
                    .as_deref()
                    .is_some_and(|citation| !citation.ends_with("@UNSUPPORTED"))
                {
                    return Err(StorageError::Validation(
                        "unsupported knowledge bundle item citations must carry @UNSUPPORTED",
                    ));
                }
            }
        }
        let bundle = &new_bundle.bundle;
        let item_rows: Vec<JsonValue> = new_bundle
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let mut row = serde_json::Map::new();
                row.insert("item_ordinal".into(), JsonValue::from(index as i64));
                row.insert(
                    "ref_kind".into(),
                    JsonValue::from(item.ref_kind.as_str().to_owned()),
                );
                row.insert("ref_id".into(), JsonValue::from(item.ref_id.clone()));
                row.insert(
                    "retrieval_decision".into(),
                    JsonValue::from(item.retrieval_decision.as_str().to_owned()),
                );
                if let Some(score) = item.relevance_score {
                    row.insert("relevance_score".into(), JsonValue::from(score));
                }
                if let Some(count) = item.token_count {
                    row.insert("token_count".into(), JsonValue::from(i64::from(count)));
                }
                if let Some(citation) = &item.citation {
                    row.insert("citation".into(), JsonValue::from(citation.clone()));
                }
                row.insert("supported".into(), JsonValue::from(item.supported));
                if let Some(reason) = &item.unsupported_reason {
                    row.insert("unsupported_reason".into(), JsonValue::from(reason.clone()));
                }
                JsonValue::Object(row)
            })
            .collect();
        // Statements: BEGIN(0) create-bundle(1) item-loop(2) COMMIT.
        let rows: Vec<BundleRecord> = raw_rows_at(
            self.storage(),
            "BEGIN TRANSACTION;\n\
             CREATE type::record('knowledge_context_bundles', $bundle_id) CONTENT { bundle_id: $bundle_id, workspace_id: $workspace, kernel_task_run_id: $kernel_task_run_id, session_run_id: $session_run_id, allowed_context: $allowed_context, context_hash: $context_hash, query_text: $query_text, token_budget: $token_budget, tokens_used: $tokens_used, build_receipt_event_id: $build_receipt } RETURN AFTER;\n\
             FOR $item IN $item_rows { CREATE knowledge_context_bundle_items CONTENT { bundle_id: type::record('knowledge_context_bundles', $bundle_id), item_ordinal: $item.item_ordinal, ref_kind: $item.ref_kind, ref_id: $item.ref_id, retrieval_decision: $item.retrieval_decision, relevance_score: $item.relevance_score, token_count: $item.token_count, citation: $item.citation, supported: $item.supported, unsupported_reason: $item.unsupported_reason } RETURN NONE; };\n\
             COMMIT TRANSACTION;",
            vec![
                b("bundle_id", bundle.context_bundle_id.clone()),
                b("workspace", thing(WORKSPACES_TABLE, &new_bundle.workspace_id)),
                b("kernel_task_run_id", bundle.kernel_task_run_id.clone()),
                b("session_run_id", bundle.session_run_id.clone()),
                b("allowed_context", bundle.allowed_context.clone()),
                b("context_hash", bundle.context_hash.clone()),
                b("query_text", new_bundle.query_text.clone()),
                b("token_budget", new_bundle.token_budget.map(i64::from)),
                b("tokens_used", new_bundle.tokens_used.map(i64::from)),
                b(
                    "build_receipt",
                    opt_thing(
                        KERNEL_EVENT_LEDGER_TABLE,
                        new_bundle.build_receipt_event_id.as_deref(),
                    ),
                ),
                b("item_rows", JsonValue::Array(item_rows)),
            ],
            1,
        )
        .await
        .map_err(map_err)?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge context bundle CREATE returned no record".to_owned(),
            ))
            .and_then(bundle_to_domain)
    }

    async fn get_knowledge_context_bundle(
        &self,
        bundle_id: &str,
    ) -> StorageResult<Option<(KnowledgeContextBundle, Vec<KnowledgeContextBundleItem>)>> {
        let bundle: Option<BundleRecord> = query_first_row(
            self.storage(),
            "SELECT * FROM knowledge_context_bundles WHERE bundle_id = $bundle_id;",
            vec![b("bundle_id", bundle_id.to_owned())],
        )
        .await?;
        let Some(bundle) = bundle else {
            return Ok(None);
        };
        let bundle = bundle_to_domain(bundle)?;
        let item_rows: Vec<BundleItemRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_context_bundle_items WHERE bundle_id = type::record('knowledge_context_bundles', $bundle_id) ORDER BY item_ordinal ASC;",
            vec![b("bundle_id", bundle_id.to_owned())],
        )
        .await?;
        let items = item_rows
            .into_iter()
            .map(bundle_item_to_domain)
            .collect::<StorageResult<Vec<_>>>()?;
        Ok(Some((bundle, items)))
    }

    async fn record_knowledge_retrieval_trace(
        &self,
        new_trace: crate::storage::knowledge::NewKnowledgeRetrievalTrace,
    ) -> StorageResult<KnowledgeRetrievalTrace> {
        if new_trace.mode_reason.trim() != new_trace.mode_reason || new_trace.mode_reason.is_empty()
        {
            return Err(StorageError::Validation(
                "knowledge retrieval trace mode_reason is a spec MUST: record why broader retrieval was used or skipped",
            ));
        }
        let trace_id = new_knowledge_id("KRT");
        let rows: Vec<TraceRecord> = query_rows(
            self.storage(),
            "CREATE type::record('knowledge_retrieval_traces', $trace_id) CONTENT { trace_id: $trace_id, workspace_id: $workspace, retrieval_mode: $retrieval_mode, mode_reason: $mode_reason, query_text: $query_text, bundle_id: $bundle_id, decisions: $decisions, trace_receipt_event_id: $trace_receipt } RETURN AFTER;",
            vec![
                b("trace_id", trace_id),
                b("workspace", thing(WORKSPACES_TABLE, &new_trace.workspace_id)),
                b(
                    "retrieval_mode",
                    new_trace.retrieval_mode.as_str().to_owned(),
                ),
                b("mode_reason", new_trace.mode_reason.clone()),
                b("query_text", new_trace.query_text.clone()),
                b(
                    "bundle_id",
                    opt_thing(
                        KNOWLEDGE_CONTEXT_BUNDLES_TABLE,
                        new_trace.bundle_id.as_deref(),
                    ),
                ),
                b("decisions", new_trace.decisions.clone()),
                b(
                    "trace_receipt",
                    opt_thing(
                        KERNEL_EVENT_LEDGER_TABLE,
                        new_trace.trace_receipt_event_id.as_deref(),
                    ),
                ),
            ],
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::Database(
                "knowledge retrieval trace CREATE returned no record".to_owned(),
            ))
            .and_then(trace_to_domain)
    }

    async fn list_knowledge_retrieval_traces_for_bundle(
        &self,
        bundle_id: &str,
    ) -> StorageResult<Vec<KnowledgeRetrievalTrace>> {
        let rows: Vec<TraceRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_retrieval_traces WHERE bundle_id = type::record('knowledge_context_bundles', $bundle_id) ORDER BY created_at ASC;",
            vec![b("bundle_id", bundle_id.to_owned())],
        )
        .await?;
        rows.into_iter().map(trace_to_domain).collect()
    }

    async fn create_knowledge_memory_passage_idempotent(
        &self,
        idempotency_key: &str,
        new_passage: NewKnowledgeMemoryPassage,
    ) -> StorageResult<KnowledgeIdempotentWrite<KnowledgeMemoryPassage>> {
        validate_knowledge_idempotency_key(idempotency_key)?;
        validate_new_passage(&new_passage)?;
        let request_hash = knowledge_request_hash("passage_write", &new_passage)?;

        // Committed replay: return the prior result without writing.
        if let Some((_, passage_id)) =
            find_idempotency_result(self.storage(), idempotency_key, &request_hash).await?
        {
            let passage = self
                .get_knowledge_memory_passage(&passage_id)
                .await?
                .ok_or(StorageError::NotFound(
                    "knowledge idempotency result passage",
                ))?;
            return Ok(KnowledgeIdempotentWrite {
                value: passage,
                replayed: true,
            });
        }

        // Write + key claim in ONE transaction; a lost key race aborts the
        // whole transaction (no double-write).
        // Statements: BEGIN(0) create(1) lineage-loop(2) key-claim(3) COMMIT.
        let passage_id = new_knowledge_id("KMP");
        let statement = format!(
            "BEGIN TRANSACTION;\n{PASSAGE_INSERT_STATEMENTS}\n{IDEMPOTENCY_CLAIM_STATEMENT}\nCOMMIT TRANSACTION;"
        );
        let mut binds = passage_insert_binds(&passage_id, &new_passage);
        binds.extend(idempotency_claim_binds(
            idempotency_key,
            &new_passage.workspace_id,
            "passage_write",
            &request_hash,
            "memory_passage",
            &passage_id,
            None,
        ));
        let binds = dedup_binds(binds);
        let result: Result<Vec<PassageRecord>, SurrealStorageError> =
            raw_rows_at(self.storage(), statement, binds, 1).await;
        match result {
            Ok(rows) => rows
                .into_iter()
                .next()
                .ok_or(StorageError::Database(
                    "knowledge memory passage CREATE returned no record".to_owned(),
                ))
                .and_then(passage_to_domain)
                .map(|passage| KnowledgeIdempotentWrite {
                    value: passage,
                    replayed: false,
                }),
            Err(error) => {
                // SurrealDB can collapse a THROW inside a failed transaction
                // into a generic transaction error. Re-read the authoritative
                // idempotency row instead of depending on rendered error text.
                let Some((_, passage_id)) =
                    find_idempotency_result(self.storage(), idempotency_key, &request_hash).await?
                else {
                    return Err(map_err(error));
                };
                let passage = self
                    .get_knowledge_memory_passage(&passage_id)
                    .await?
                    .ok_or(StorageError::NotFound(
                        "knowledge idempotency result passage",
                    ))?;
                Ok(KnowledgeIdempotentWrite {
                    value: passage,
                    replayed: true,
                })
            }
        }
    }

    async fn save_knowledge_rich_document_version_idempotent(
        &self,
        idempotency_key: &str,
        rich_document_id: &str,
        expected_version: i64,
        content_json: JsonValue,
        crdt_document_id: Option<&str>,
        crdt_snapshot_id: Option<&str>,
        promotion_receipt_event_id: Option<&str>,
    ) -> StorageResult<KnowledgeIdempotentWrite<KnowledgeRichDocument>> {
        validate_knowledge_idempotency_key(idempotency_key)?;
        let next_version = checked_next_rich_document_version(expected_version)?;
        let request_hash = knowledge_request_hash(
            "rich_document_save",
            &serde_json::json!({
                "rich_document_id": rich_document_id,
                "expected_version": expected_version,
                "content_json": content_json,
                "crdt_document_id": crdt_document_id,
                "crdt_snapshot_id": crdt_snapshot_id,
                "promotion_receipt_event_id": promotion_receipt_event_id,
            }),
        )?;

        // Committed replay: return the prior result without writing.
        if let Some((result_ref_kind, result_ref_id)) =
            find_idempotency_result(self.storage(), idempotency_key, &request_hash).await?
        {
            let replayed = self
                .replay_rich_document_save(&result_ref_kind, &result_ref_id)
                .await?;
            return Ok(KnowledgeIdempotentWrite {
                value: replayed,
                replayed: true,
            });
        }

        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            rich_document_id.to_owned(),
        )];
        let content_json = &content_json;
        let request_hash = &request_hash;
        let save_result = guarded_mutation(
            self,
            keys,
            idempotency_key.to_owned(),
            None,
            || async move {
                // The claim row needs the document's workspace; read it inside
                // the attempt so a retried attempt sees the committed state.
                let current = read_live_rich_document(self.storage(), rich_document_id)
                    .await?
                    .ok_or(StorageError::NotFound("knowledge rich document"))?;
                let claim = IdempotentSaveClaim {
                    idempotency_key: idempotency_key.to_owned(),
                    workspace_key: current.workspace_id.clone(),
                    request_hash: request_hash.clone(),
                    result_ref_id: rich_document_version_result_ref_id(
                        rich_document_id,
                        next_version,
                    ),
                };
                save_rich_document_version_transaction(
                    self.storage(),
                    rich_document_id,
                    expected_version,
                    next_version,
                    content_json,
                    crdt_document_id,
                    crdt_snapshot_id,
                    promotion_receipt_event_id,
                    false,
                    Some(claim),
                    None,
                )
                .await
            },
        )
        .await;
        match save_result {
            Ok(Some((document, _))) => Ok(KnowledgeIdempotentWrite {
                value: document,
                replayed: false,
            }),
            // Race lost on the key claim: the write rolled back; re-read the
            // winner's committed result.
            Ok(None) => {
                let (result_ref_kind, result_ref_id) =
                    find_idempotency_result(self.storage(), idempotency_key, &request_hash)
                        .await?
                        .ok_or(StorageError::Conflict(
                            "knowledge idempotency race lost without a committed winner row",
                        ))?;
                let replayed = self
                    .replay_rich_document_save(&result_ref_kind, &result_ref_id)
                    .await?;
                Ok(KnowledgeIdempotentWrite {
                    value: replayed,
                    replayed: true,
                })
            }
            // A replayed save can lose either the key claim or optimistic
            // version race. SurrealDB may surface a transaction THROW only as
            // a generic failure, so the committed key is the authoritative
            // replay signal for every error class.
            Err(error) => {
                if let Some((result_ref_kind, result_ref_id)) =
                    find_idempotency_result(self.storage(), idempotency_key, &request_hash).await?
                {
                    let replayed = self
                        .replay_rich_document_save(&result_ref_kind, &result_ref_id)
                        .await?;
                    return Ok(KnowledgeIdempotentWrite {
                        value: replayed,
                        replayed: true,
                    });
                }
                Err(error)
            }
        }
    }

    async fn get_knowledge_code_file_by_source(
        &self,
        source_id: &str,
    ) -> StorageResult<Option<KnowledgeCodeFile>> {
        SurrealDatabase::get_knowledge_code_file_by_source(self, source_id).await
    }
}

/// One attempt of create-if-title-absent: the live-title scan and the create
/// transaction (which UPSERTs the title anchor) run together inside the
/// retried closure, so an attempt that lost a commit conflict re-reads and
/// returns the winner as `(existing, false)`.
async fn create_if_title_absent_attempt(
    database: &SurrealDatabase,
    new_document: &NewKnowledgeRichDocument,
    anchor: &TitleAnchor,
    profile_can_read_fs: Option<bool>,
) -> StorageResult<(KnowledgeRichDocument, bool)> {
    let storage = database.storage();
    let candidates: Vec<DocTitleRecord> = query_rows(
        storage,
        "SELECT rich_document_id, title, updated_at FROM knowledge_rich_documents WHERE workspace_id = $workspace AND deleted_at = NONE;",
        vec![b(
            "workspace",
            thing(WORKSPACES_TABLE, &new_document.workspace_id),
        )],
    )
    .await?;
    let mut matches: Vec<DocTitleRecord> = candidates
        .into_iter()
        .filter(|row| normalize_rich_document_title(&row.title) == anchor.title_key)
        .collect();
    matches.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.rich_document_id.cmp(&right.rich_document_id))
    });
    match matches.len() {
        0 => {
            let document = create_rich_document_transaction(
                storage,
                new_document,
                anchor,
                profile_can_read_fs,
            )
            .await?;
            Ok((document, true))
        }
        1 => {
            let document = read_live_rich_document(storage, &matches[0].rich_document_id)
                .await?
                .ok_or(StorageError::NotFound("knowledge rich document"))?;
            Ok((document, false))
        }
        _ => Err(StorageError::Conflict(
            "knowledge_rich_document_title_ambiguous",
        )),
    }
}

/// One attempt of the backlink rebuild (see `replace_knowledge_document_backlinks`).
const WIKI_PAGE_TYPES: [&str; 6] = ["module", "concept", "flow", "entity", "decision", "index"];

fn validate_wiki_page(page: &NewKnowledgeWikiPage) -> StorageResult<()> {
    if page.title.trim() != page.title || page.title.is_empty() {
        return Err(StorageError::Validation(
            "wiki page title must be non-empty and trimmed",
        ));
    }
    if !is_sha256_hex(&page.staleness_hash) {
        return Err(StorageError::Validation(
            "wiki page staleness_hash must be lowercase sha256 hex",
        ));
    }
    if page
        .page_type
        .as_deref()
        .is_some_and(|page_type| !WIKI_PAGE_TYPES.contains(&page_type))
    {
        return Err(StorageError::Validation("invalid wiki page_type"));
    }
    let stamp_ok = page
        .compile_stamp
        .get("ledger_version")
        .is_some_and(|value| value.is_i64() || value.is_u64())
        && page
            .compile_stamp
            .get("cited_sources")
            .is_some_and(JsonValue::is_array);
    if !stamp_ok {
        return Err(StorageError::Validation(
            "wiki page compile_stamp must carry ledger_version + cited_sources (LM-PWIKI-006)",
        ));
    }
    Ok(())
}

impl SurrealDatabase {
    /// Upsert a stamped compiled page on the stable workspace/kind/title
    /// identity. The page becomes visible with its stamp, links and receipt in
    /// the same statement.
    pub async fn upsert_knowledge_wiki_page(
        &self,
        page: NewKnowledgeWikiPage,
    ) -> StorageResult<KnowledgeWikiProjection> {
        validate_wiki_page(&page)?;
        let keys = vec![LockKey::natural_key(
            page.workspace_id.clone(),
            "knowledge_wiki_projection_identity",
            format!("wiki_page|{}", page.title),
        )];
        let replay_key = format!("kwp:{}:wiki_page:{}", page.workspace_id, page.title);
        let page = &page;
        let rows: Vec<ProjectionRecord> = guarded_mutation(
            self,
            keys,
            replay_key,
            Some("uq_knowledge_wiki_projections_identity"),
            || {
                let projection_id = new_knowledge_id("KWP");
                query_rows(
                    self.storage(),
                    "IF (SELECT VALUE id FROM knowledge_wiki_projections WHERE workspace_id = $workspace AND projection_kind = 'wiki_page' AND title = $title LIMIT 1)[0] != NONE { RETURN UPDATE knowledge_wiki_projections SET source_records = $source_records, rendered_content = $rendered_content, rebuild_status = 'fresh', staleness_hash = $staleness_hash, rebuild_receipt_event_id = $receipt, last_rebuilt_at = time::now(), page_type = $page_type, compile_stamp = $compile_stamp, compile_recipe = $compile_recipe, page_links = $page_links, updated_at = time::now() WHERE workspace_id = $workspace AND projection_kind = 'wiki_page' AND title = $title RETURN AFTER; } ELSE { RETURN CREATE type::record('knowledge_wiki_projections', $projection_id) CONTENT { projection_id: $projection_id, workspace_id: $workspace, projection_kind: 'wiki_page', title: $title, source_records: $source_records, rendered_content: $rendered_content, rebuild_status: 'fresh', staleness_hash: $staleness_hash, rebuild_receipt_event_id: $receipt, last_rebuilt_at: time::now(), page_type: $page_type, compile_stamp: $compile_stamp, compile_recipe: $compile_recipe, page_links: $page_links } RETURN AFTER; };",
                    vec![
                        b("projection_id", projection_id),
                        b("workspace", thing(WORKSPACES_TABLE, &page.workspace_id)),
                        b("title", page.title.clone()),
                        b("source_records", page.source_records.clone()),
                        b("rendered_content", page.rendered_content.clone()),
                        b("staleness_hash", page.staleness_hash.clone()),
                        b(
                            "receipt",
                            opt_thing(
                                KERNEL_EVENT_LEDGER_TABLE,
                                page.rebuild_receipt_event_id.as_deref(),
                            ),
                        ),
                        b("page_type", page.page_type.clone()),
                        b("compile_stamp", page.compile_stamp.clone()),
                        b("compile_recipe", page.compile_recipe.clone()),
                        b("page_links", page.page_links.clone()),
                    ],
                )
            },
        )
        .await?;
        rows.into_iter()
            .next()
            .ok_or_else(|| {
                // spec_ruling_c3_silent_deny: a record user's UPSERT dropped by the
                // knowledge_wiki_projections permissions returns no row.
                if super::current_record_user_scope().is_some() {
                    StorageError::Guard("HSK-403-PROTECTED-RESOURCE")
                } else {
                    StorageError::Database(
                        "knowledge wiki page upsert returned no record".to_owned(),
                    )
                }
            })
            .and_then(projection_to_domain)
    }

    /// Replace one page by stable projection id, retaining fan-out identity
    /// even when authority changes the rendered title.
    pub async fn replace_knowledge_wiki_page_by_projection_id(
        &self,
        projection_id: &str,
        page: NewKnowledgeWikiPage,
    ) -> StorageResult<KnowledgeWikiProjection> {
        validate_wiki_page(&page)?;
        // Keyed by projection id (idempotent UPDATE); a title collision with a
        // concurrent upsert is a genuine unique-index violation and stays
        // terminal (no own_index), so the lock only orders it against the
        // same-title upsert path.
        let keys = vec![LockKey::natural_key(
            page.workspace_id.clone(),
            "knowledge_wiki_projection_identity",
            format!("wiki_page|{}", page.title),
        )];
        let replay_key = format!("kwp-replace:{}:{projection_id}", page.workspace_id);
        let page = &page;
        let rows: Vec<ProjectionRecord> = guarded_mutation(self, keys, replay_key, None, || {
            query_rows(
                self.storage(),
                "UPDATE knowledge_wiki_projections SET title = $title, source_records = $source_records, rendered_content = $rendered_content, rebuild_status = 'fresh', staleness_hash = $staleness_hash, rebuild_receipt_event_id = $receipt, last_rebuilt_at = time::now(), page_type = $page_type, compile_stamp = $compile_stamp, compile_recipe = $compile_recipe, page_links = $page_links, updated_at = time::now() WHERE projection_id = $projection_id AND workspace_id = $workspace AND projection_kind = 'wiki_page' RETURN AFTER;",
                vec![
                    b("projection_id", projection_id.to_owned()),
                    b("workspace", thing(WORKSPACES_TABLE, &page.workspace_id)),
                    b("title", page.title.clone()),
                    b("source_records", page.source_records.clone()),
                    b("rendered_content", page.rendered_content.clone()),
                    b("staleness_hash", page.staleness_hash.clone()),
                    b(
                        "receipt",
                        opt_thing(
                            KERNEL_EVENT_LEDGER_TABLE,
                            page.rebuild_receipt_event_id.as_deref(),
                        ),
                    ),
                    b("page_type", page.page_type.clone()),
                    b("compile_stamp", page.compile_stamp.clone()),
                    b("compile_recipe", page.compile_recipe.clone()),
                    b("page_links", page.page_links.clone()),
                ],
            )
        })
        .await?;
        rows.into_iter()
            .next()
            .ok_or(StorageError::NotFound("knowledge wiki projection"))
            .and_then(projection_to_domain)
    }

    pub async fn list_knowledge_wiki_pages(
        &self,
        workspace_id: &str,
        page_type: Option<&str>,
        typed_only: bool,
        limit: i64,
        offset: i64,
    ) -> StorageResult<Vec<KnowledgeWikiProjection>> {
        let rows: Vec<ProjectionRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_wiki_projections WHERE workspace_id = $workspace AND projection_kind = 'wiki_page' AND ($page_type = NONE OR page_type = $page_type) AND (!$typed_only OR page_type != NONE);",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("page_type", page_type.map(str::to_owned)),
                b("typed_only", typed_only),
            ],
        )
        .await?;
        let mut pages = rows
            .into_iter()
            .map(projection_to_domain)
            .collect::<StorageResult<Vec<_>>>()?;
        pages.sort_by(|left, right| {
            left.page_type
                .as_deref()
                .unwrap_or("zz")
                .cmp(right.page_type.as_deref().unwrap_or("zz"))
                .then_with(|| left.title.cmp(&right.title))
        });
        let offset = usize::try_from(offset.max(0)).unwrap_or(usize::MAX);
        Ok(pages
            .into_iter()
            .skip(offset)
            .take(limit.clamp(1, 2_000) as usize)
            .collect())
    }

    pub async fn list_knowledge_wiki_pages_citing(
        &self,
        workspace_id: &str,
        cited_kind: &str,
        cited_id: &str,
    ) -> StorageResult<Vec<KnowledgeWikiProjection>> {
        self.list_wiki_pages_matching_citation(workspace_id, cited_kind, "id", cited_id)
            .await
    }

    pub async fn list_knowledge_wiki_pages_citing_entity_source(
        &self,
        workspace_id: &str,
        source_id: &str,
    ) -> StorageResult<Vec<KnowledgeWikiProjection>> {
        self.list_wiki_pages_matching_citation(workspace_id, "entity", "source_id", source_id)
            .await
    }

    async fn list_wiki_pages_matching_citation(
        &self,
        workspace_id: &str,
        cited_kind: &str,
        id_field: &'static str,
        cited_id: &str,
    ) -> StorageResult<Vec<KnowledgeWikiProjection>> {
        let statement = if id_field == "source_id" {
            "SELECT * FROM knowledge_wiki_projections WHERE workspace_id = $workspace AND projection_kind = 'wiki_page' AND compile_stamp != NONE AND array::len(compile_stamp.cited_sources[WHERE $this.kind = $kind AND $this.source_id = $cited_id]) > 0 ORDER BY title ASC;"
        } else {
            "SELECT * FROM knowledge_wiki_projections WHERE workspace_id = $workspace AND projection_kind = 'wiki_page' AND compile_stamp != NONE AND array::len(compile_stamp.cited_sources[WHERE $this.kind = $kind AND $this.id = $cited_id]) > 0 ORDER BY title ASC;"
        };
        let rows: Vec<ProjectionRecord> = query_rows(
            self.storage(),
            statement,
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("kind", cited_kind.to_owned()),
                b("cited_id", cited_id.to_owned()),
            ],
        )
        .await?;
        rows.into_iter().map(projection_to_domain).collect()
    }

    pub async fn update_knowledge_wiki_page_links(
        &self,
        projection_id: &str,
        page_links: &JsonValue,
    ) -> StorageResult<()> {
        let rows: Vec<SurrealValueData> = query_rows(
            self.storage(),
            "UPDATE knowledge_wiki_projections SET page_links = $page_links, updated_at = time::now() WHERE projection_id = $projection_id RETURN AFTER;",
            vec![
                b("projection_id", projection_id.to_owned()),
                b("page_links", page_links.clone()),
            ],
        )
        .await?;
        if rows.is_empty() {
            return Err(StorageError::NotFound("knowledge wiki projection"));
        }
        Ok(())
    }

    pub async fn current_event_ledger_version(&self) -> StorageResult<i64> {
        Ok(query_first_row::<WikiLedgerVersionRecord>(
            self.storage(),
            "SELECT event_sequence FROM kernel_event_ledger ORDER BY event_sequence DESC LIMIT 1;",
            Vec::new(),
        )
        .await?
        .map_or(0, |row| row.event_sequence))
    }

    /// Return the complete code-index state for one source, if it has been
    /// indexed. Source identity is unique in the Surreal schema, matching the
    /// retired relational seam this canonical SurrealDB method replaces.
    pub async fn get_knowledge_code_file_by_source(
        &self,
        source_id: &str,
    ) -> StorageResult<Option<KnowledgeCodeFile>> {
        query_first_row::<KnowledgeCodeFileRecord>(
            self.storage(),
            "SELECT * FROM knowledge_code_files WHERE source_id = $source LIMIT 1;",
            vec![b("source", thing(KNOWLEDGE_SOURCES_TABLE, source_id))],
        )
        .await?
        .map(knowledge_code_file_to_domain)
        .transpose()
    }

    pub async fn list_knowledge_code_files(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<KnowledgeCodeFile>> {
        let rows: Vec<KnowledgeCodeFileRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_code_files WHERE workspace_id = $workspace ORDER BY source_id ASC;",
            vec![b("workspace", thing(WORKSPACES_TABLE, workspace_id))],
        )
        .await?;
        rows.into_iter()
            .map(knowledge_code_file_to_domain)
            .collect()
    }

    /// Mark one indexed code file stale. The update is idempotent and returns
    /// the canonical row after the SurrealDB mutation.
    pub async fn mark_knowledge_code_file_stale(
        &self,
        code_file_id: &str,
    ) -> StorageResult<KnowledgeCodeFile> {
        query_first_row::<KnowledgeCodeFileRecord>(
            self.storage(),
            "UPDATE knowledge_code_files SET stale = true, updated_at = time::now() WHERE code_file_id = $code_file_id RETURN AFTER;",
            vec![b("code_file_id", code_file_id.to_owned())],
        )
        .await?
        .ok_or(StorageError::NotFound("knowledge code file"))
        .and_then(knowledge_code_file_to_domain)
    }

    pub async fn list_wiki_code_file_inputs(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<WikiCodeFileInput>> {
        self.list_wiki_code_file_inputs_inner(workspace_id, None)
            .await
    }

    pub async fn list_wiki_code_file_inputs_by_sources(
        &self,
        workspace_id: &str,
        source_ids: &[String],
    ) -> StorageResult<Vec<WikiCodeFileInput>> {
        if source_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.list_wiki_code_file_inputs_inner(workspace_id, Some(source_ids))
            .await
    }

    async fn list_wiki_code_file_inputs_inner(
        &self,
        workspace_id: &str,
        source_ids: Option<&[String]>,
    ) -> StorageResult<Vec<WikiCodeFileInput>> {
        let rows: Vec<WikiCodeFileRecord> = query_rows(
            self.storage(),
            "SELECT code_file_id, source_id, language, parse_status, stale, symbols_indexed FROM knowledge_code_files WHERE workspace_id = $workspace AND ($source_ids = NONE OR source_id IN $source_ids);",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b(
                    "source_ids",
                    source_ids.map(|ids| {
                        ids.iter()
                            .map(|id| thing(KNOWLEDGE_SOURCES_TABLE, id))
                            .collect::<Vec<_>>()
                    }),
                ),
            ],
        )
        .await?;
        let mut inputs = Vec::with_capacity(rows.len());
        for row in rows {
            let source_id = record_key(row.source_id)?;
            let source = query_first_row::<SourceRecord>(
                self.storage(),
                "SELECT * FROM knowledge_sources WHERE source_id = $source_id LIMIT 1;",
                vec![b("source_id", source_id.clone())],
            )
            .await?
            .ok_or(StorageError::NotFound("knowledge code-file source"))?;
            let Some(relative_path) = source.relative_path else {
                continue;
            };
            inputs.push(WikiCodeFileInput {
                code_file_id: row.code_file_id,
                source_id,
                relative_path,
                content_hash: source.content_hash,
                language: row.language.parse::<KnowledgeCodeLanguage>()?,
                parse_status: row.parse_status.parse::<KnowledgeCodeParseStatus>()?,
                stale: row.stale,
                symbols_indexed: int_i32(row.symbols_indexed, "symbols_indexed")?,
            });
        }
        inputs.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        Ok(inputs)
    }

    pub async fn list_wiki_source_entities_with_spans(
        &self,
        workspace_id: &str,
        source_id: &str,
        entity_kind: KnowledgeEntityKind,
    ) -> StorageResult<Vec<WikiEntityWithSpan>> {
        let rows: Vec<EntityRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_entities WHERE workspace_id = $workspace AND primary_source_id = $source AND entity_kind = $entity_kind AND lifecycle_state = 'active';",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("source", thing(KNOWLEDGE_SOURCES_TABLE, source_id)),
                b("entity_kind", entity_kind.as_str().to_owned()),
            ],
        )
        .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let entity_ids = rows
            .iter()
            .map(|row| thing(KNOWLEDGE_ENTITIES_TABLE, &row.entity_id))
            .collect::<Vec<_>>();
        let links: Vec<WikiEntitySpanLinkRecord> = query_rows(
            self.storage(),
            "SELECT entity_id, span_id FROM knowledge_entity_spans \
             WHERE entity_id IN $entity_ids;",
            vec![b("entity_ids", entity_ids)],
        )
        .await?;
        let mut span_ids_by_entity: HashMap<String, Vec<String>> = HashMap::new();
        let mut span_ids = Vec::with_capacity(links.len());
        for link in links {
            let entity_id = record_key(link.entity_id)?;
            let span_id = record_key(link.span_id)?;
            span_ids_by_entity
                .entry(entity_id)
                .or_default()
                .push(span_id.clone());
            span_ids.push(span_id);
        }
        let spans: Vec<WikiSpanRecord> = if span_ids.is_empty() {
            Vec::new()
        } else {
            query_rows(
                self.storage(),
                "SELECT span_id, content_sha256, line_start, line_end, section_path, created_at \
                 FROM knowledge_spans WHERE span_id IN $span_ids AND source_id = $source;",
                vec![
                    b("span_ids", span_ids),
                    b("source", thing(KNOWLEDGE_SOURCES_TABLE, source_id)),
                ],
            )
            .await?
        };
        let spans_by_id = spans
            .into_iter()
            .map(|span| (span.span_id.clone(), span))
            .collect::<HashMap<_, _>>();

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let entity_id = row.entity_id.clone();
            let latest = span_ids_by_entity.get(&entity_id).and_then(|span_ids| {
                span_ids
                    .iter()
                    .filter_map(|span_id| spans_by_id.get(span_id))
                    .max_by(|left, right| {
                        left.created_at
                            .cmp(&right.created_at)
                            .then_with(|| left.span_id.cmp(&right.span_id))
                    })
            });
            if let Some(span) = latest {
                out.push(WikiEntityWithSpan {
                    entity: entity_to_domain(row)?,
                    span_id: span.span_id.clone(),
                    span_content_sha256: span.content_sha256.clone(),
                    line_start: opt_int_i32(span.line_start, "line_start")?,
                    line_end: opt_int_i32(span.line_end, "line_end")?,
                    section_path: span.section_path.clone(),
                });
            }
        }
        out.sort_by(|left, right| left.entity.entity_key.cmp(&right.entity.entity_key));
        Ok(out)
    }

    pub async fn list_wiki_cross_source_code_edges(
        &self,
        workspace_id: &str,
        limit: i64,
    ) -> StorageResult<Vec<WikiCrossSourceEdge>> {
        let rows: Vec<WikiCrossSourceEdgeRecord> = query_rows(
            self.storage(),
            "SELECT edge_type, source_entity_id.primary_source_id AS from_source_id, target_entity_id.primary_source_id AS to_source_id FROM knowledge_edges WHERE workspace_id = $workspace AND edge_type IN ['references', 'depends_on', 'implements'] AND lifecycle_state = 'active' AND source_entity_id.primary_source_id != NONE AND target_entity_id.primary_source_id != NONE AND source_entity_id.primary_source_id != target_entity_id.primary_source_id ORDER BY source_entity_id.primary_source_id ASC, target_entity_id.primary_source_id ASC LIMIT $limit;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("limit", limit.clamp(1, 100_000)),
            ],
        )
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(WikiCrossSourceEdge {
                    edge_type: row.edge_type.parse::<KnowledgeEdgeType>()?,
                    from_source_id: record_key(row.from_source_id)?,
                    to_source_id: record_key(row.to_source_id)?,
                })
            })
            .collect()
    }

    pub async fn get_wiki_source_hashes(
        &self,
        source_ids: &[String],
    ) -> StorageResult<HashMap<String, String>> {
        if source_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<WikiSourceHashRecord> = query_rows(
            self.storage(),
            "SELECT source_id, content_hash FROM knowledge_sources WHERE source_id IN $source_ids;",
            vec![b("source_ids", source_ids.to_vec())],
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.source_id, row.content_hash))
            .collect())
    }

    pub async fn get_wiki_entity_states(
        &self,
        entity_ids: &[String],
    ) -> StorageResult<Vec<(KnowledgeEntity, Option<String>)>> {
        if entity_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<EntityRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_entities WHERE entity_id IN $entity_ids ORDER BY entity_id ASC;",
            vec![b("entity_ids", entity_ids.to_vec())],
        )
        .await?;
        let source_ids = rows
            .iter()
            .filter_map(|row| row.primary_source_id.clone())
            .map(record_key)
            .collect::<StorageResult<BTreeSet<_>>>()?;
        let source_hashes = if source_ids.is_empty() {
            HashMap::new()
        } else {
            query_rows::<WikiSourceHashRecord>(
                self.storage(),
                "SELECT source_id, content_hash FROM knowledge_sources \
                 WHERE source_id IN $source_ids;",
                vec![b("source_ids", source_ids.into_iter().collect::<Vec<_>>())],
            )
            .await?
            .into_iter()
            .map(|source| (source.source_id, source.content_hash))
            .collect::<HashMap<_, _>>()
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let source_id = opt_record_key(row.primary_source_id.clone())?;
            let source_hash =
                source_id.and_then(|source_id| source_hashes.get(&source_id).cloned());
            out.push((entity_to_domain(row)?, source_hash));
        }
        Ok(out)
    }

    pub async fn get_wiki_loom_block_states(
        &self,
        workspace_id: &str,
        block_ids: &[String],
    ) -> StorageResult<Vec<WikiLoomBlockState>> {
        if block_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<WikiLoomBlockRecord> = query_rows(
            self.storage(),
            "SELECT block_id, title, content_type, derived_json, document_id, asset_id, content_hash FROM loom_blocks WHERE workspace_id = $workspace AND block_id IN $block_ids;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("block_ids", block_ids.to_vec()),
            ],
        )
        .await?;
        rows.into_iter()
            .map(|row| {
                let full_text_index = row
                    .derived_json
                    .get("full_text_index")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned);
                Ok(WikiLoomBlockState {
                    block_id: row.block_id,
                    title: row.title,
                    content_type: row.content_type,
                    full_text_index,
                    document_id: opt_record_key(row.document_id)?,
                    asset_id: opt_record_key(row.asset_id)?,
                    content_hash: row.content_hash,
                })
            })
            .collect()
    }

    pub async fn get_wiki_rich_document_hashes(
        &self,
        rich_document_ids: &[String],
    ) -> StorageResult<HashMap<String, String>> {
        if rich_document_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<WikiRichDocumentHashRecord> = query_rows(
            self.storage(),
            "SELECT rich_document_id, content_sha256 FROM knowledge_rich_documents WHERE rich_document_id IN $document_ids;",
            vec![b("document_ids", rich_document_ids.to_vec())],
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.rich_document_id, row.content_sha256))
            .collect())
    }

    /// Rebuilds the replayed rich-document view from an idempotency result
    /// ref, mirroring the removed backend's replay closure.
    async fn replay_rich_document_save(
        &self,
        result_ref_kind: &str,
        result_ref_id: &str,
    ) -> StorageResult<KnowledgeRichDocument> {
        match result_ref_kind {
            RICH_DOCUMENT_VERSION_RESULT_REF_KIND => {
                let (document_id, doc_version) =
                    parse_rich_document_version_result_ref_id(result_ref_id)?;
                let current = self
                    .get_knowledge_rich_document(&document_id)
                    .await?
                    .ok_or(StorageError::NotFound(
                        "knowledge idempotency result rich document",
                    ))?;
                let version = self
                    .get_knowledge_rich_document_version(&document_id, doc_version)
                    .await?
                    .ok_or(StorageError::NotFound(
                        "knowledge idempotency result rich document version",
                    ))?;
                Ok(KnowledgeRichDocument {
                    schema_version: version.schema_version,
                    doc_version: version.doc_version,
                    content_json: version.content_json,
                    content_sha256: version.content_sha256,
                    crdt_snapshot_id: version.crdt_snapshot_id,
                    promotion_receipt_event_id: version.promotion_receipt_event_id,
                    updated_at: version.created_at,
                    ..current
                })
            }
            RICH_DOCUMENT_RESULT_REF_KIND => self
                .get_knowledge_rich_document(result_ref_id)
                .await?
                .ok_or(StorageError::NotFound(
                    "knowledge idempotency result rich document",
                )),
            _ => Err(StorageError::Validation(
                "knowledge idempotency result ref kind is not valid for rich document save",
            )),
        }
    }
}

/// What one batch of [`SurrealDatabase::index_own_documents_batch`] did. Counts only: it goes into the log.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct DocumentIndexBatch {
    /// The last document that the batch looked at. `None` after the last batch.
    pub(crate) next: Option<String>,
    pub(crate) indexed: u64,
    /// Documents that this person did not create. They wait for a save.
    pub(crate) of_others: u64,
    /// Changed, deleted, indexed or withdrawn from this person since the batch was read.
    pub(crate) skipped: u64,
    pub(crate) failed: u64,
}

#[derive(SurrealValue)]
struct UnindexedDocument {
    rich_document_id: String,
    own: bool,
}

const INDEX_CATCH_UP_SKIPPED: &str = "HSK-KRD-INDEX-SKIPPED";

impl SurrealDatabase {
    /// Indexes up to `limit` documents after `after` that no signed-in user has indexed yet. The caller must run as
    /// a signed-in user, whose table rules decide every read and write.
    ///
    /// Only documents that this person created in this account and access space count as own. Their resource row
    /// proves it: `created_by_principal_id` is fixed by the database at the creation and cannot change. Who saved a
    /// document last is not stored in a provable way, so nothing is derived from that.
    pub(crate) async fn index_own_documents_batch(
        &self,
        workspace_id: &str,
        after: &str,
        limit: u32,
        stop: &tokio_util::sync::CancellationToken,
    ) -> StorageResult<DocumentIndexBatch> {
        if super::current_record_user_scope().is_none() {
            return Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"));
        }
        // As in UNINDEXED_BLOCKS: a name of its own for the index, and `!= NONE` for the read permission of the field.
        let rows: Vec<UnindexedDocument> = query_rows(
            self.storage(),
            "SELECT rich_document_id, { LET $row_document_id = rich_document_id; LET $own_rows = (SELECT VALUE id FROM protected_resources WHERE resource_kind = 'rich_document' AND external_resource_id = $row_document_id AND external_resource_id != NONE AND created_by_principal_id = $auth.principal_id AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND lifecycle_state = 'active'); array::len($own_rows) = 1 } AS own FROM knowledge_rich_documents WHERE workspace_id = $workspace AND deleted_at = NONE AND rich_document_id > $after AND type::record('loom_block_search_index', rich_document_id).index_event_id = NONE ORDER BY rich_document_id LIMIT $limit;",
            vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("after", after.to_owned()),
                b("limit", i64::from(limit)),
            ],
        )
        .await?;
        let mut batch = DocumentIndexBatch::default();
        if rows.len() == limit as usize {
            batch.next = rows.last().map(|row| row.rich_document_id.clone());
        }
        for row in rows {
            if stop.is_cancelled() {
                batch.next = None;
                break;
            }
            if !row.own {
                batch.of_others += 1;
                continue;
            }
            match self.index_own_document(workspace_id, &row.rich_document_id).await {
                Ok(true) => batch.indexed += 1,
                Ok(false) => batch.skipped += 1,
                Err(_) => batch.failed += 1,
            }
        }
        Ok(batch)
    }

    /// Indexes one document, or returns `false` if it no longer qualifies. The transaction checks again what the
    /// batch read: the creator, the content, and that nobody has indexed the document. It never replaces an entry. A
    /// save, a rename or a deletion at the same time writes the same block, so one of the two runs again.
    async fn index_own_document(
        &self,
        workspace_id: &str,
        rich_document_id: &str,
    ) -> StorageResult<bool> {
        let keys = vec![LockKey::record(
            KNOWLEDGE_RICH_DOCUMENTS_TABLE,
            rich_document_id.to_owned(),
        )];
        let replay_key = format!("krd-index:{rich_document_id}");
        guarded_mutation(self, keys, replay_key, None, || async move {
            let Some(current) = read_live_rich_document(self.storage(), rich_document_id).await?
            else {
                return Ok(false);
            };
            if current.workspace_id != workspace_id {
                return Ok(false);
            }
            let (_, search_text) = loom_projection_inputs(&current.title, &current.content_json)?;
            let index = document_index_write(
                self.storage(),
                workspace_id,
                rich_document_id,
                &current.content_sha256,
                &search_text,
            )
            .await?;
            if index.1.is_none() {
                return Ok(false);
            }
            let statement = format!(
                "BEGIN TRANSACTION;\n\
                 IF array::len((SELECT VALUE id FROM protected_resources WHERE resource_kind = 'rich_document' AND external_resource_id = $doc_block_id AND created_by_principal_id = $auth.principal_id AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND lifecycle_state = 'active')) != 1 \
                 OR array::len((SELECT VALUE id FROM knowledge_rich_documents WHERE rich_document_id = $doc_block_id AND workspace_id = $workspace AND deleted_at = NONE AND content_sha256 = $doc_content_sha256 AND title = $doc_title)) != 1 \
                 OR array::len((SELECT VALUE id FROM loom_blocks WHERE block_id = $doc_block_id AND workspace_id = $workspace AND content_type = 'note' AND owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE)) != 1 \
                 OR array::len((SELECT VALUE id FROM loom_block_search_index WHERE block_id = type::record('loom_blocks', $doc_block_id) AND (owner_account_id != NONE OR actor_principal_id != NONE OR authenticated_session_id != NONE OR access_space_id != NONE OR index_event_id != NONE))) != 0 \
                 {{ THROW '{INDEX_CATCH_UP_SKIPPED}'; }};\n\
                 {SEARCH_PROJECTION_STATEMENT}\n\
                 COMMIT TRANSACTION;"
            );
            let mut binds = vec![
                b("workspace", thing(WORKSPACES_TABLE, workspace_id)),
                b("doc_block_id", rich_document_id.to_owned()),
                b("doc_title", current.title.clone()),
                b("doc_content_sha256", current.content_sha256.clone()),
                b("doc_search_text", search_text),
            ];
            binds.extend(document_index_binds(index));
            match raw_execute(self.storage(), statement, binds).await {
                Ok(()) => Ok(true),
                Err(error) if error.to_string().contains(INDEX_CATCH_UP_SKIPPED) => Ok(false),
                Err(error) => match map_guarded_err(error, &[LOOM_IDENTITY_GUARDS[1]]) {
                    // The table rules refused the write: this person may not update the document.
                    StorageError::Guard(_) => Ok(false),
                    error => Err(error),
                },
            }
        })
        .await
    }
}

#[cfg(test)]
mod guarded_error_tests {
    use super::*;

    fn record_collision(id: &str) -> SurrealStorageError {
        surrealdb::Error::already_exists(
            "record collision".to_owned(),
            surrealdb::types::AlreadyExistsError::Record { id: id.to_owned() },
        )
        .into()
    }

    #[test]
    fn hidden_search_projection_collision_preserves_identity_conflict() {
        assert!(matches!(
            map_guarded_err(
                record_collision("loom_block_search_index:`KRD-foreign`"),
                &LOOM_IDENTITY_GUARDS,
            ),
            StorageError::Conflict("rich document LoomBlock search projection identity mismatch")
        ));
    }

    #[test]
    fn unrelated_collisions_and_undeclared_guards_are_not_reclassified() {
        for id in [
            "knowledge_entities:KEN-1",
            "loom_block_search_index_other:KRD-1",
        ] {
            assert!(matches!(
                map_guarded_err(record_collision(id), &LOOM_IDENTITY_GUARDS),
                StorageError::Database(_)
            ));
        }
        assert!(matches!(
            map_guarded_err(record_collision("loom_block_search_index:KRD-1"), &[]),
            StorageError::Database(_)
        ));
        let denied = surrealdb::Error::already_exists(
            "HSK-403-PROTECTED-RESOURCE".to_owned(),
            surrealdb::types::AlreadyExistsError::Record {
                id: "loom_block_search_index:KRD-1".to_owned(),
            },
        );
        assert!(matches!(
            map_guarded_err(denied.into(), &LOOM_IDENTITY_GUARDS),
            StorageError::Guard("HSK-403-PROTECTED-RESOURCE")
        ));
    }
}

#[cfg(test)]
mod title_anchor_tests {
    use super::*;

    /// Review finding R1-1-2: the anchor only serializes title mutations if
    /// every path derives the SAME row id from the same normalized title, and
    /// only stays a serialization device (not a uniqueness rule) if unrelated
    /// titles and workspaces never collide.
    #[test]
    fn title_anchor_keys_collapse_normalized_titles_within_one_workspace() {
        let canonical = title_anchor("WS-1", "Race Title");
        for variant in ["Race Title", "  race   title ", "RACE TITLE"] {
            let anchor = title_anchor("WS-1", variant);
            assert_eq!(
                anchor.anchor_key, canonical.anchor_key,
                "normalized-equal titles must share one anchor row: {variant}"
            );
            assert_eq!(anchor.title_key, "race title");
        }
        assert_ne!(
            title_anchor("WS-1", "Other Title").anchor_key,
            canonical.anchor_key,
            "different titles must not serialize against each other"
        );
        assert_ne!(
            title_anchor("WS-2", "Race Title").anchor_key,
            canonical.anchor_key,
            "the anchor is workspace-scoped"
        );
    }

    /// MT-152 I-152-1: the reclaim form writes the anchor BEFORE deciding, and
    /// its live-holder count and DELETE are slot-scoped like the UPSERT.
    #[test]
    fn title_anchor_reclaim_statement_writes_then_conditionally_deletes() {
        for slot in [TITLE_ANCHOR_SLOT_CURRENT, TITLE_ANCHOR_SLOT_PREVIOUS] {
            let statement = title_anchor_reclaim_statement(slot);
            let upsert = statement
                .find("UPSERT type::record('knowledge_rich_document_title_anchors'")
                .expect("reclaim starts with the anchor UPSERT");
            let count = statement
                .find(&format!("LET $anchor_live_{slot} = array::len("))
                .expect("reclaim counts live holders");
            let delete = statement
                .find(&format!(
                    "IF $anchor_live_{slot} = 0 {{ DELETE type::record('knowledge_rich_document_title_anchors', $anchor_key_{slot}) RETURN NONE; }};"
                ))
                .expect("reclaim deletes only at zero live holders");
            assert!(upsert < count && count < delete, "order: {statement}");
            assert!(statement.contains("deleted_at = NONE"));
            assert!(statement.contains("array::join(string::words(string::lowercase(title)), ' ')"));
            assert!(statement.contains(&format!("= $anchor_title_key_{slot}")));
        }
        let current = title_anchor_reclaim_statement(TITLE_ANCHOR_SLOT_CURRENT);
        assert!(!current.contains("_previous"));
    }

    /// Both slots address the anchor table and carry slot-scoped bind names,
    /// so a rename can write the old and the new title in one transaction.
    #[test]
    fn title_anchor_statement_slots_do_not_share_bind_names() {
        let current = title_anchor_statement(TITLE_ANCHOR_SLOT_CURRENT);
        let previous = title_anchor_statement(TITLE_ANCHOR_SLOT_PREVIOUS);
        for statement in [&current, &previous] {
            assert!(
                statement.contains("knowledge_rich_document_title_anchors"),
                "anchor statement must address the anchor table: {statement}"
            );
            assert!(statement.contains("claim_nonce = $anchor_nonce_"));
        }
        assert!(current.contains("$anchor_key_current"));
        assert!(previous.contains("$anchor_key_previous"));
        assert!(!current.contains("$anchor_key_previous"));

        let anchor = title_anchor("WS-1", "Race Title");
        let names: Vec<String> = title_anchor_binds(TITLE_ANCHOR_SLOT_CURRENT, &anchor)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            names,
            vec![
                "anchor_key_current".to_owned(),
                "anchor_title_key_current".to_owned(),
                "anchor_nonce_current".to_owned()
            ]
        );
        // A fresh nonce per attempt keeps the row in the write set even when
        // nothing else about it changes (`doc/store.rs:15-18` skips unchanged
        // documents).
        let first = title_anchor_binds(TITLE_ANCHOR_SLOT_CURRENT, &anchor);
        let second = title_anchor_binds(TITLE_ANCHOR_SLOT_CURRENT, &anchor);
        assert_ne!(
            first[2].1, second[2].1,
            "claim_nonce must change per attempt"
        );
    }
}

#[cfg(test)]
mod wiki_store_tests {
    use super::*;
    use crate::storage::{tests::embedded_test_backend, Database, NewWorkspace, WriteContext};
    use serde_json::json;

    fn wiki_page(workspace_id: &str, title: &str, rendered_content: &str) -> NewKnowledgeWikiPage {
        NewKnowledgeWikiPage {
            workspace_id: workspace_id.to_owned(),
            title: title.to_owned(),
            page_type: Some("module".to_owned()),
            source_records: json!([]),
            rendered_content: rendered_content.to_owned(),
            staleness_hash: "a".repeat(64),
            compile_stamp: json!({
                "ledger_version": 0,
                "cited_sources": [
                    {"kind": "source", "id": "SRC-1"},
                    {"kind": "entity", "id": "ENT-1", "source_id": "SRC-1"}
                ]
            }),
            compile_recipe: Some(json!({"kind": "module"})),
            page_links: json!([]),
            rebuild_receipt_event_id: None,
        }
    }

    #[tokio::test]
    async fn embedded_wiki_page_seam_preserves_identity_citations_and_links() -> StorageResult<()> {
        let backend = embedded_test_backend().await?;
        let workspace = backend
            .database
            .create_workspace(
                &WriteContext::human(None),
                NewWorkspace {
                    name: "Surreal wiki seam".to_owned(),
                },
            )
            .await?;
        let database = SurrealDatabase::new(backend.storage.clone());

        assert_eq!(database.current_event_ledger_version().await?, 0);
        assert!(database
            .get_knowledge_code_file_by_source("missing-source")
            .await?
            .is_none());

        let created = database
            .upsert_knowledge_wiki_page(wiki_page(&workspace.id, "Module A", "first"))
            .await?;
        let updated = database
            .upsert_knowledge_wiki_page(wiki_page(&workspace.id, "Module A", "second"))
            .await?;
        assert_eq!(created.projection_id, updated.projection_id);
        assert_eq!(updated.rendered_content, "second");

        let source_citations = database
            .list_knowledge_wiki_pages_citing(&workspace.id, "source", "SRC-1")
            .await?;
        assert_eq!(source_citations.len(), 1);
        let entity_source_citations = database
            .list_knowledge_wiki_pages_citing_entity_source(&workspace.id, "SRC-1")
            .await?;
        assert_eq!(entity_source_citations.len(), 1);

        let links = json!([{"title": "Module B", "projection_id": "KWP-B"}]);
        database
            .update_knowledge_wiki_page_links(&updated.projection_id, &links)
            .await?;
        let listed = database
            .list_knowledge_wiki_pages(&workspace.id, Some("module"), true, 100, 0)
            .await?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].page_links, links);

        let replacement = database
            .replace_knowledge_wiki_page_by_projection_id(
                &updated.projection_id,
                wiki_page(&workspace.id, "Module Renamed", "replacement"),
            )
            .await?;
        assert_eq!(replacement.projection_id, updated.projection_id);
        assert_eq!(replacement.title, "Module Renamed");
        assert_eq!(
            database
                .list_knowledge_wiki_pages(&workspace.id, None, false, 100, 0)
                .await?
                .len(),
            1
        );

        drop(database);
        backend.close_and_remove().await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// MT-108 code-index repair queue + MT-105 SCIP import ledger read model.
//
// RESTORED under WP-KERNEL-012 MT-149. These accessors were added by
// WP-KERNEL-009 (MT-108 repair queue, MT-105 SCIP ledger) against the
// PostgreSQL backend and were dropped with that backend by commit b1802e5d.
// Neither the durable data nor the writers went away: the
// `knowledge_code_repair_queue` and `knowledge_code_scip_imports` tables are
// still defined in `schema.surql`, and `knowledge_code_index::engine` still
// enqueues repairs through `ENQUEUE_CODE_REPAIR`. Only the ways of READING
// that data were missing, which is why the MT-108 and MT-105 acceptance
// proofs in `knowledge_code_index_tests` could not compile.
//
// Every method below reads or writes the same durable columns the retired
// relational seam used; nothing here returns a default, a stub or an empty
// collection in place of stored state.
// ---------------------------------------------------------------------------

#[derive(SurrealValue)]
struct KnowledgeCodeRepairRecord {
    code_repair_id: String,
    workspace_id: RecordId,
    source_id: RecordId,
    relative_path: String,
    reason_class: String,
    reason_detail: JsonValue,
    state: String,
    attempts: i64,
    max_attempts: i64,
    last_attempt_at: Option<Datetime>,
    enqueue_event_id: Option<RecordId>,
    resolved_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn knowledge_code_repair_to_domain(
    record: KnowledgeCodeRepairRecord,
) -> StorageResult<KnowledgeCodeRepairEntry> {
    Ok(KnowledgeCodeRepairEntry {
        code_repair_id: record.code_repair_id,
        workspace_id: record_key(record.workspace_id)?,
        source_id: record_key(record.source_id)?,
        relative_path: record.relative_path,
        reason_class: record.reason_class.parse()?,
        reason_detail: record.reason_detail,
        state: record.state,
        attempts: int_i32(record.attempts, "attempts")?,
        max_attempts: int_i32(record.max_attempts, "max_attempts")?,
        last_attempt_at: record.last_attempt_at.map(Datetime::into_inner),
        enqueue_event_id: opt_record_key(record.enqueue_event_id)?,
        resolved_receipt_event_id: opt_record_key(record.resolved_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
        updated_at: record.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct KnowledgeScipImportRecord {
    scip_import_id: String,
    workspace_id: RecordId,
    artifact_format: String,
    tool_name: Option<String>,
    tool_version: Option<String>,
    artifact_hash: String,
    status: String,
    reason: Option<String>,
    symbols_imported: i64,
    occurrences_imported: i64,
    edges_imported: i64,
    import_detail: Option<JsonValue>,
    imported_in_run: Option<RecordId>,
    import_receipt_event_id: Option<RecordId>,
    created_at: Datetime,
}

fn knowledge_scip_import_to_domain(
    record: KnowledgeScipImportRecord,
) -> StorageResult<KnowledgeScipImport> {
    Ok(KnowledgeScipImport {
        scip_import_id: record.scip_import_id,
        workspace_id: record_key(record.workspace_id)?,
        // Mirrors the retired relational mapper: an unknown format is a typed
        // validation error, never a silent default.
        artifact_format: match record.artifact_format.as_str() {
            "scip" => KnowledgeScipFormat::Scip,
            "lsif" => KnowledgeScipFormat::Lsif,
            _ => return Err(StorageError::Validation("invalid scip artifact_format")),
        },
        tool_name: record.tool_name,
        tool_version: record.tool_version,
        artifact_hash: record.artifact_hash,
        status: record.status.parse()?,
        reason: record.reason,
        symbols_imported: int_i32(record.symbols_imported, "symbols_imported")?,
        occurrences_imported: int_i32(record.occurrences_imported, "occurrences_imported")?,
        edges_imported: int_i32(record.edges_imported, "edges_imported")?,
        import_detail: record.import_detail,
        imported_in_run: opt_record_key(record.imported_in_run)?,
        import_receipt_event_id: opt_record_key(record.import_receipt_event_id)?,
        created_at: record.created_at.into_inner(),
    })
}

impl SurrealDatabase {
    /// MT-108: the open (`queued`/`retrying`) code-index repair entry for a
    /// source, if any. Lets the engine and a no-context model confirm a failed
    /// file is actually held for repair.
    pub async fn get_open_knowledge_code_repair(
        &self,
        source_id: &str,
    ) -> StorageResult<Option<KnowledgeCodeRepairEntry>> {
        query_first_row::<KnowledgeCodeRepairRecord>(
            self.storage(),
            "SELECT * FROM knowledge_code_repair_queue WHERE source_id = $source \
             AND state IN ['queued', 'retrying'] ORDER BY updated_at DESC LIMIT 1;",
            vec![b("source", thing(KNOWLEDGE_SOURCES_TABLE, source_id))],
        )
        .await?
        .map(knowledge_code_repair_to_domain)
        .transpose()
    }

    /// MT-108: the operator-visible code-index repair queue for a workspace,
    /// newest first.
    pub async fn list_knowledge_code_repairs(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<KnowledgeCodeRepairEntry>> {
        let rows: Vec<KnowledgeCodeRepairRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_code_repair_queue WHERE workspace_id = $workspace \
             ORDER BY created_at DESC;",
            vec![b("workspace", thing(WORKSPACES_TABLE, workspace_id))],
        )
        .await?;
        rows.into_iter()
            .map(knowledge_code_repair_to_domain)
            .collect()
    }

    /// MT-108: resolve a code-index repair entry after a successful re-index.
    /// The resolving receipt is required by the table's `resolved_receipt_event_id`
    /// assertion, and only an open (`queued`/`retrying`) entry transitions, so a
    /// terminal entry never moves again. A conditional `UPDATE` that matched
    /// nothing yields zero rows, which is the not-found signal.
    pub async fn resolve_knowledge_code_repair(
        &self,
        code_repair_id: &str,
        resolved_receipt_event_id: &str,
    ) -> StorageResult<KnowledgeCodeRepairEntry> {
        query_first_row::<KnowledgeCodeRepairRecord>(
            self.storage(),
            "UPDATE knowledge_code_repair_queue SET state = 'resolved', \
             resolved_receipt_event_id = $receipt, updated_at = time::now() \
             WHERE code_repair_id = $code_repair_id AND state IN ['queued', 'retrying'] \
             RETURN AFTER;",
            vec![
                b("code_repair_id", code_repair_id.to_owned()),
                b(
                    "receipt",
                    thing(KERNEL_EVENT_LEDGER_TABLE, resolved_receipt_event_id),
                ),
            ],
        )
        .await?
        .ok_or(StorageError::NotFound("open knowledge code repair entry"))
        .and_then(knowledge_code_repair_to_domain)
    }

    /// MT-105: record a SCIP/LSIF import attempt. Never executes the artifact.
    /// The validation rules are the ones the retired relational seam enforced:
    /// the artifact hash must be a lowercase sha256 digest, and any
    /// non-`imported` outcome must carry a reason.
    pub async fn record_knowledge_scip_import(
        &self,
        new_import: NewKnowledgeScipImport,
    ) -> StorageResult<KnowledgeScipImport> {
        if !is_sha256_hex(&new_import.artifact_hash) {
            return Err(StorageError::Validation(
                "scip import artifact_hash must be a lowercase sha256 hex digest",
            ));
        }
        if new_import.status != KnowledgeScipImportStatus::Imported
            && new_import.reason.as_deref().unwrap_or("").trim().is_empty()
        {
            return Err(StorageError::Validation(
                "non-imported scip import must carry a reason",
            ));
        }
        let scip_import_id = new_knowledge_id("KSCIP");
        query_first_row::<KnowledgeScipImportRecord>(
            self.storage(),
            "CREATE type::record('knowledge_code_scip_imports', $scip_import_id) CONTENT { \
             scip_import_id: $scip_import_id, workspace_id: $workspace, \
             artifact_format: $artifact_format, tool_name: $tool_name, \
             tool_version: $tool_version, artifact_hash: $artifact_hash, status: $status, \
             reason: $reason, symbols_imported: $symbols_imported, \
             occurrences_imported: $occurrences_imported, edges_imported: $edges_imported, \
             import_detail: $import_detail, imported_in_run: $imported_in_run, \
             import_receipt_event_id: $import_receipt_event_id } RETURN AFTER;",
            vec![
                b("scip_import_id", scip_import_id.clone()),
                b(
                    "workspace",
                    thing(WORKSPACES_TABLE, &new_import.workspace_id),
                ),
                b(
                    "artifact_format",
                    new_import.artifact_format.as_str().to_owned(),
                ),
                b("tool_name", new_import.tool_name),
                b("tool_version", new_import.tool_version),
                b("artifact_hash", new_import.artifact_hash),
                b("status", new_import.status.as_str().to_owned()),
                b("reason", new_import.reason),
                b("symbols_imported", i64::from(new_import.symbols_imported)),
                b(
                    "occurrences_imported",
                    i64::from(new_import.occurrences_imported),
                ),
                b("edges_imported", i64::from(new_import.edges_imported)),
                b("import_detail", new_import.import_detail),
                b(
                    "imported_in_run",
                    opt_thing(
                        KNOWLEDGE_INDEX_RUNS_TABLE,
                        new_import.imported_in_run.as_deref(),
                    ),
                ),
                b(
                    "import_receipt_event_id",
                    opt_thing(
                        KERNEL_EVENT_LEDGER_TABLE,
                        new_import.import_receipt_event_id.as_deref(),
                    ),
                ),
            ],
        )
        .await?
        .ok_or(StorageError::NotFound("knowledge scip import"))
        .and_then(knowledge_scip_import_to_domain)
    }

    /// MT-105: the SCIP/LSIF import ledger for a workspace, newest first.
    pub async fn list_knowledge_scip_imports(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<KnowledgeScipImport>> {
        let rows: Vec<KnowledgeScipImportRecord> = query_rows(
            self.storage(),
            "SELECT * FROM knowledge_code_scip_imports WHERE workspace_id = $workspace \
             ORDER BY created_at DESC;",
            vec![b("workspace", thing(WORKSPACES_TABLE, workspace_id))],
        )
        .await?;
        rows.into_iter()
            .map(knowledge_scip_import_to_domain)
            .collect()
    }
}

#[cfg(test)]
mod knowledge_store_surface {
    //! WP-KERNEL-012 MT-135 remediation R-135-1 (CX-573D): `KnowledgeStore`
    //! carries NO default method bodies, and `SurrealDatabase` overrides every
    //! method. The compiler already enforces the override once the trait is
    //! abstract; this test is the tripwire that keeps the trait abstract and
    //! keeps the two surfaces enumerated in lock-step, so a future editor
    //! cannot re-introduce a `NotImplemented` default that would silently go
    //! live for any other implementor. It mirrors
    //! `super::super::database::not_implemented_surface` for the `Database`
    //! trait.

    use std::collections::BTreeSet;

    const TRAIT_START: &str = "pub trait KnowledgeStore: Send + Sync {";
    const TRAIT_END: &str = "\n}\n\n// ===========================================================================\n// WP-KERNEL-009 CodeIndexingAndNavigation";
    const IMPL_START: &str = "impl KnowledgeStore for SurrealDatabase {";
    const IMPL_END: &str = "\n}\n\n/// One attempt of create-if-title-absent";

    /// Number of methods on the `KnowledgeStore` trait. Pinned so adding or
    /// removing a method is a deliberate, reviewable edit of this constant in
    /// the same change that touches both the trait and the Surreal impl.
    const KNOWLEDGE_STORE_METHODS: usize = 85;

    fn method_name(fragment: &str) -> Option<&str> {
        let signature = fragment.trim_start();
        let end = signature.find('(')?;
        let name = signature[..end].trim();
        (!name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
        .then_some(name)
    }

    fn method_names(source: &str) -> BTreeSet<&str> {
        source
            .lines()
            .filter_map(|line| {
                let signature = line.trim_start();
                signature
                    .strip_prefix("async fn ")
                    .or_else(|| signature.strip_prefix("fn "))
                    .and_then(method_name)
            })
            .collect()
    }

    fn slice<'a>(source: &'a str, start: &str, end: &str, what: &str) -> &'a str {
        let begin = source
            .find(start)
            .unwrap_or_else(|| panic!("{what} start marker must remain discoverable"));
        let finish = source[begin..]
            .find(end)
            .map(|offset| begin + offset + 2)
            .unwrap_or_else(|| panic!("{what} end marker must remain discoverable"));
        &source[begin..finish]
    }

    #[test]
    fn surreal_database_overrides_every_knowledge_store_method() {
        // A checkout may be CRLF on disk (git autocrlf); the markers are
        // written with `\n`, so normalise before slicing.
        let trait_file = include_str!("../knowledge.rs").replace("\r\n", "\n");
        let impl_file = include_str!("knowledge.rs").replace("\r\n", "\n");
        let trait_source = slice(&trait_file, TRAIT_START, TRAIT_END, "KnowledgeStore trait");
        let impl_source = slice(
            &impl_file,
            IMPL_START,
            IMPL_END,
            "impl KnowledgeStore for SurrealDatabase",
        );

        let trait_methods = method_names(trait_source);
        let implemented = method_names(impl_source);
        assert_eq!(
            trait_methods.len(),
            KNOWLEDGE_STORE_METHODS,
            "KnowledgeStore method count changed; add the method to `impl KnowledgeStore for \
             SurrealDatabase` (never as a trait default) and update KNOWLEDGE_STORE_METHODS in \
             the same change"
        );

        let missing = trait_methods
            .difference(&implemented)
            .copied()
            .collect::<Vec<_>>();
        assert!(
            missing.is_empty(),
            "SurrealDatabase must override every KnowledgeStore method; missing={missing:?}"
        );
        let extra = implemented
            .difference(&trait_methods)
            .copied()
            .collect::<Vec<_>>();
        assert!(
            extra.is_empty(),
            "impl KnowledgeStore for SurrealDatabase declares methods the trait does not; extra={extra:?}"
        );

        let placeholder = concat!("StorageError::", "NotImplemented(");
        let defaulted = trait_source
            .split("async fn ")
            .skip(1)
            .filter_map(|fragment| {
                let name = method_name(fragment)?;
                fragment.contains(placeholder).then_some(name)
            })
            .collect::<Vec<_>>();
        assert!(
            defaulted.is_empty(),
            "KnowledgeStore must not carry NotImplemented default bodies (CX-573D, MT-135 \
             R-135-1); defaulted={defaulted:?}"
        );

        let bodies = trait_source
            .lines()
            .filter(|line| line.trim_end().ends_with("{") && !line.contains(TRAIT_START))
            .count();
        assert_eq!(
            bodies, 0,
            "KnowledgeStore must be fully abstract: every method ends in `;`, not a body"
        );
    }
}

#[async_trait]
impl handshake_document_surreal::DocumentQuery for SurrealStorage {
    async fn execute(&self, statement: String, binds: Binds) -> StorageResult<()> {
        raw_execute(self, statement, binds).await.map_err(map_err)
    }
    fn session_id(&self) -> Option<String> {
        super::current_record_user_scope().map(|scope| scope.session_id)
    }
    fn source_authority_sql(&self) -> &'static str {
        crate::knowledge_ingestion::engine::owned_index_authority_sql!()
    }
    async fn prepare_source_resource(
        &self,
        source_id: &str,
        workspace_id: &str,
    ) -> StorageResult<SurrealValueData> {
        self.prepare_owned_index_resource(
            super::resource_authority::ResourceKind::KnowledgeSource,
            source_id,
            workspace_id,
        )
        .await
        .map_err(|_| StorageError::Validation("HSK-403-PROTECTED-RESOURCE"))?
        .ok_or(StorageError::Validation("HSK-403-PROTECTED-RESOURCE"))
        .map(SurrealValue::into_value)
    }

    async fn authorize_loom_block_read(
        &self,
        block_id: &str,
        rich_document_backed: bool,
    ) -> StorageResult<bool> {
        let Some(scope) = super::current_record_user_scope() else {
            return Ok(false);
        };
        let request = super::resource_authority::AuthorizationRequest {
            session_token: scope.session_token,
            channel_binding_hash: scope.channel_binding_hash,
            capability_id: "fs.read".to_owned(),
            resource_kind: if rich_document_backed {
                super::resource_authority::ResourceKind::RichDocument
            } else {
                super::resource_authority::ResourceKind::LoomBlock
            },
            external_resource_id: block_id.to_owned(),
            action: super::resource_authority::ResourceAction::Read,
        };
        match self.authorize_protected_resource(request).await {
            Ok(_) => Ok(true),
            Err(super::resource_authority::ResourceAuthorityError::Denied { .. }) => Ok(false),
            Err(error) => Err(map_err(error.into())),
        }
    }

    async fn rows_pair<A: SurrealValue + Send + 'static, B: SurrealValue + Send + 'static>(
        &self,
        statement: String,
        binds: Binds,
    ) -> StorageResult<(Vec<A>, Vec<B>)> {
        #[cfg(any(test, feature = "surreal-test-support"))]
        let _ = KNOWLEDGE_QUERY_COUNT.try_with(|count| count.set(count.get() + 1));
        self.with_data_operation(move |database| {
            Box::pin(async move {
                let mut query = database.client.query(statement);
                for (name, value) in binds {
                    query = query.bind((name, value));
                }
                let response =
                    observe_result("storage_query", super::query_with_document_stats(query))
                        .await?;
                let mut response = observe_result("storage_response_check", async {
                    meaningful_check(response)
                })
                .await?;
                observe_result("storage_response_decode_pair", async {
                    Ok((response.take(0)?, response.take(1)?))
                })
                .await
            })
        })
        .await
        .map_err(map_err)
    }

    async fn rows<R: SurrealValue + Send + 'static>(
        &self,
        statement: String,
        binds: Binds,
        index: usize,
        guards: Option<&[handshake_document_surreal::Guard]>,
    ) -> StorageResult<Vec<R>> {
        raw_rows_at(self, statement, binds, index)
            .await
            .map_err(|error| match guards {
                Some(guards) => map_guarded_err(error, guards),
                None => map_err(error),
            })
    }
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
mod document_index_receipt_tests {
    //! Documents write a search receipt, and older documents get one at the activation. Everything runs through the
    //! production operations as signed-in people. Stored rows are read back by the database owner.
    use super::super::resource_authority::{ResourceAction, ResourceKind};
    use super::*;
    use crate::storage::tests::embedded_test_backend;
    use crate::swarm_orchestration::model_lane::ModelLaneError;
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture as Login;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    fn body(text: &str) -> JsonValue {
        json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]})
    }

    /// Saves `text` as the version after `version`, as the signed-in user of a document update.
    async fn save(login: &Login, document: &str, version: i64, text: &str) {
        let database = SurrealDatabase::new(login.storage.clone());
        login.operation(ResourceKind::RichDocument, document, ResourceAction::Update, "fs.write").await
            .expect("the login may update the document")
            .run(async {
                database.save_knowledge_rich_document_version(document, version, body(text), None, None, None).await
                    .map_err(ModelLaneError::from)
            }).await.expect("the save commits");
    }

    /// One batch of the activation, with the right that the activation holds.
    async fn batch(login: &Login, after: &str, limit: u32, stop: &CancellationToken) -> DocumentIndexBatch {
        let database = SurrealDatabase::new(login.storage.clone());
        let workspace = login.identity.workspace_id.as_str();
        login.operation(ResourceKind::Workspace, workspace, ResourceAction::Create, "fs.write").await
            .expect("the login may create in the workspace")
            .run(async {
                database.index_own_documents_batch(workspace, after, limit, stop).await.map_err(ModelLaneError::from)
            }).await.expect("the batch runs")
    }

    async fn indexed_by(login: &Login, document: &str) -> Option<(String, String)> {
        login.document_indexed_by(document).await.expect("the database owner reads the index row")
    }

    fn name(login: &Login) -> Option<(String, String)> {
        Some((login.identity.principal_id.clone(), login.identity.session_id.clone()))
    }

    fn counts(indexed: u64, of_others: u64, skipped: u64) -> DocumentIndexBatch {
        DocumentIndexBatch { next: None, indexed, of_others, skipped, failed: 0 }
    }

    /// Red at the state before this change: a document wrote no receipt, so no search found it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_document_is_found_after_create_save_and_rename_in_a_later_login() {
        let backend = embedded_test_backend().await.expect("isolated store");
        let first = Box::pin(Login::create(&backend.storage, "document-receipt", &[])).await.expect("signed-in owner");
        let document = first.create_document("quarry").await.expect("the document is created");
        let hit = vec![(document.clone(), 0)];
        assert_eq!(first.search_loom("quarry").await.expect("search"), hit, "created");
        assert_eq!(indexed_by(&first, &document).await, name(&first));

        let second = Box::pin(first.log_in_again()).await.expect("logout and login");
        assert_eq!(second.search_loom("quarry").await.expect("search"), hit, "created in the earlier login");
        // The third save returns to the first text, in the same login and so under the same receipt key.
        for (version, text) in [(1, "granite"), (2, "marble"), (3, "granite")] {
            save(&second, &document, version, text).await;
            assert_eq!(second.search_loom(text).await.expect("search"), hit, "saved as version {}", version + 1);
        }
        assert!(second.search_loom("marble").await.expect("search").is_empty(), "the replaced text is gone");
        assert_eq!(indexed_by(&second, &document).await, name(&second));

        let database = SurrealDatabase::new(backend.storage.clone());
        second.operation(ResourceKind::RichDocument, &document, ResourceAction::Update, "fs.write").await
            .expect("the login may update the document")
            .run(async {
                database.rename_knowledge_rich_document(&document, "lighthouse", None).await.map_err(ModelLaneError::from)
            }).await.expect("the rename commits");
        let third = Box::pin(second.log_in_again()).await.expect("logout and login");
        assert_eq!(third.search_loom("lighthouse").await.expect("search"), hit, "renamed in the earlier login");
        assert!(third.search_loom("quarry").await.expect("search").is_empty(), "the old title is gone");
        drop((first, second, third, database));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Red at the state before this change: nothing indexed an older document. The two checks on the member go red if
    /// the batch took documents of another person or replaced an entry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_who_activates_first_does_not_take_over_the_documents_of_the_owner() {
        let backend = embedded_test_backend().await.expect("isolated store");
        let owner = Box::pin(Login::create(&backend.storage, "document-member-first", &[])).await.expect("signed-in owner");
        let document = owner.create_document_without_receipt("quarry").await.expect("an older document");
        assert_eq!(indexed_by(&owner, &document).await, None);
        assert!(owner.search_loom("quarry").await.expect("search").is_empty(), "nobody finds it yet");
        let member = Box::pin(owner.colleague("member")).await.expect("second person");
        let workspace = owner.identity.workspace_id.clone();
        for (kind, id) in [(ResourceKind::Workspace, &workspace), (ResourceKind::RichDocument, &document)] {
            owner.grant_to(&member, kind, id, &[ResourceAction::Read, ResourceAction::Create, ResourceAction::Update])
                .await.expect("the member may read and update");
        }
        let run = CancellationToken::new();
        assert_eq!(batch(&member, "", 16, &run).await, counts(0, 1, 0), "the member only counts it");
        assert_eq!(indexed_by(&owner, &document).await, None, "still free for its creator");

        let stopped = CancellationToken::new();
        stopped.cancel();
        assert_eq!(batch(&owner, "", 16, &stopped).await, counts(0, 0, 0), "a stopped run writes nothing");
        let later = Box::pin(owner.log_in_again()).await.expect("logout and login");
        assert_eq!(batch(&later, "", 16, &run).await, counts(1, 0, 0), "the creator indexes it");
        assert_eq!(indexed_by(&later, &document).await, name(&later));
        assert_eq!(later.search_loom("quarry").await.expect("search"), [(document.clone(), 0)]);

        // The member saves and becomes the index writer. The next activation of the creator leaves that entry alone.
        save(&member, &document, 1, "granite").await;
        assert_eq!(batch(&later, "", 16, &run).await, counts(0, 0, 0), "nothing is left to index");
        let database = SurrealDatabase::new(backend.storage.clone());
        let taken = later.operation(ResourceKind::Workspace, &workspace, ResourceAction::Create, "fs.write").await
            .expect("the creator may create in the workspace")
            .run(async { database.index_own_document(&workspace, &document).await.map_err(ModelLaneError::from) })
            .await.expect("the check runs");
        assert!(!taken, "the transaction itself refuses to replace an entry");
        assert_eq!(indexed_by(&later, &document).await, name(&member));
        drop((owner, member, later, database));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Red with the first version of this change: every write of an agent ended at HSK-403. It goes red as well if the
    /// agent's text stayed under the receipt of the person whose text it replaced.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_creates_saves_and_renames_a_document_without_a_receipt() {
        let backend = embedded_test_backend().await.expect("isolated store");
        let owner = Box::pin(Login::create(&backend.storage, "document-agent", &[])).await.expect("signed-in owner");
        let agent = Box::pin(owner.agent("agent")).await.expect("an agent of the same account");
        let workspace = owner.identity.workspace_id.clone();
        owner.grant_to(&agent, ResourceKind::Workspace, &workspace, &[ResourceAction::Read, ResourceAction::Create])
            .await.expect("the agent may create in the workspace");
        let database = SurrealDatabase::new(backend.storage.clone());
        let rename = |document: String, title: &'static str| {
            let (agent, database) = (&agent, &database);
            async move {
                agent.operation(ResourceKind::RichDocument, &document, ResourceAction::Update, "fs.write").await
                    .expect("the agent may update the document")
                    .run(async {
                        database.rename_knowledge_rich_document(&document, title, None).await.map_err(ModelLaneError::from)
                    }).await.expect("the rename commits")
            }
        };
        let read = |document: String| {
            let (agent, database) = (&agent, &database);
            async move {
                agent.operation(ResourceKind::RichDocument, &document, ResourceAction::Read, "fs.read").await
                    .expect("the agent may read the document")
                    .run(async {
                        read_live_rich_document(database.storage(), &document).await.map_err(ModelLaneError::from)
                    }).await.expect("the read runs").expect("the document is live")
            }
        };

        let own = agent.create_document("quarry").await.expect("the agent creates a document");
        save(&agent, &own, 1, "granite").await;
        rename(own.clone(), "lighthouse").await;
        let stored = read(own.clone()).await;
        assert_eq!((stored.title.as_str(), stored.content_json), ("lighthouse", body("granite")));
        assert_eq!(indexed_by(&owner, &own).await, None, "no entry names an actor");

        // A document of the owner that the agent changes.
        let shared = owner.create_document("harbour").await.expect("the owner creates a document");
        owner.grant_to(&agent, ResourceKind::RichDocument, &shared, &[ResourceAction::Read, ResourceAction::Update])
            .await.expect("the agent may update this document");
        assert_eq!(indexed_by(&owner, &shared).await, name(&owner), "positive control");
        save(&agent, &shared, 1, "marble").await;
        assert_eq!(read(shared.clone()).await.content_json, body("marble"));
        assert_eq!(indexed_by(&owner, &shared).await, None, "the receipt of the replaced text is no longer named");
        assert!(owner.search_loom("harbour").await.expect("search").is_empty(), "without a receipt nobody finds it");
        let run = CancellationToken::new();
        assert_eq!(batch(&owner, "", 16, &run).await, counts(1, 0, 0), "the next activation of the owner indexes it");
        assert_eq!(owner.search_loom("marble").await.expect("search"), [(shared, 0)]);
        assert_eq!(batch(&agent, "", 16, &run).await, counts(0, 0, 1), "the agent's own document is passed over");
        assert_eq!(indexed_by(&owner, &own).await, None);
        drop((owner, agent, database));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Red at the state before this change, where no batch exists. The document whose right ends goes red if a later
    /// batch relied on what an earlier one had checked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_right_that_ends_between_two_batches_ends_the_indexing_of_that_document() {
        let backend = embedded_test_backend().await.expect("isolated store");
        let owner = Box::pin(Login::create(&backend.storage, "document-right-ends", &[])).await.expect("signed-in owner");
        let mut documents = Vec::new();
        for title in ["quarry", "harbour", "lighthouse"] {
            documents.push(owner.create_document_without_receipt(title).await.expect("an older document"));
        }
        documents.sort();
        let run = CancellationToken::new();
        let first = batch(&owner, "", 1, &run).await;
        assert_eq!(first, DocumentIndexBatch { next: Some(documents[0].clone()), ..counts(1, 0, 0) });

        // One document stays readable but no longer writable, the other is withdrawn entirely.
        backend.storage.test_admin_query(format!(
            "UPDATE resource_grants SET actions = ['read'] WHERE resource_id.external_resource_id = '{}';", documents[1]
        )).await.expect("narrow the right").check().expect("the right is narrowed");
        owner.give_up(ResourceKind::RichDocument, &documents[2]).await.expect("the right is withdrawn");
        assert_eq!(batch(&owner, &documents[0], 16, &run).await, counts(0, 0, 1), "read right alone does not index");
        assert_eq!(indexed_by(&owner, &documents[0]).await, name(&owner));
        assert_eq!(indexed_by(&owner, &documents[1]).await, None);
        assert_eq!(indexed_by(&owner, &documents[2]).await, None);
        drop(owner);
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Red at the state before this change, where no batch exists. The counts go red if one document were indexed
    /// twice or if the loser of the race reported a failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_activations_at_once_index_every_document_once() {
        let backend = embedded_test_backend().await.expect("isolated store");
        let owner = Box::pin(Login::create(&backend.storage, "document-two-runs", &[])).await.expect("signed-in owner");
        let mut documents = Vec::new();
        for title in ["quarry", "harbour", "lighthouse"] {
            documents.push(owner.create_document_without_receipt(title).await.expect("an older document"));
        }
        let owner = Box::pin(owner.log_in_again()).await.expect("logout and login");
        let run = CancellationToken::new();
        // Two database handles, so that no lock inside the process orders the two runs.
        let (left, right) = tokio::join!(batch(&owner, "", 16, &run), batch(&owner, "", 16, &run));
        assert_eq!(left.indexed + right.indexed, 3, "{left:?} {right:?}");
        assert_eq!(left.failed + right.failed, 0, "{left:?} {right:?}");
        for document in &documents {
            assert_eq!(indexed_by(&owner, document).await, name(&owner));
            assert_eq!(owner.storage.test_admin_query(format!(
                "SELECT VALUE event_id FROM kernel_event_ledger WHERE aggregate_type = 'loom_block_search_index' \
                 AND aggregate_id = '{document}' AND authenticated_session_id = '{}';", owner.identity.session_id
            )).await.expect("read the receipts").take::<Vec<String>>(0).expect("event ids").len(), 1, "one receipt");
        }
        drop(owner);
        backend.close_and_remove().await.expect("remove the store");
    }
}
