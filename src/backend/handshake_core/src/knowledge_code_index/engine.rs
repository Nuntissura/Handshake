//! WP-KERNEL-009 CodeIndexingAndNavigation engine (orchestrator) + MT-108
//! partial-failure handling.
//!
//! Master Spec anchor: 2.3.13.11. The engine turns a registered code
//! `KnowledgeSource` into graph records: it parses the file (MT-097), extracts
//! symbols/docs/relationships (MT-098..MT-104), and writes each THROUGH the
//! storage layer (`storage::knowledge::KnowledgeStore`):
//!   * one `file` entity for the source file,
//!   * one `ast`-kind span per symbol (the citeable evidence unit),
//!   * one `symbol` entity per symbol, anchored to its span,
//!   * `contains` edges file -> symbol,
//!   * `references`/`depends_on`/`implements`/`validates`/`documents` edges
//!     (MT-104/102/103) once both endpoints resolve,
//!   * `text`-kind spans + `concept` entities for doc/TODO passages,
//!   * `schema`/`command`/`concept` entities for config facts (MT-101).
//!
//! The engine also maintains the per-file index state in `knowledge_code_files`
//! (0170) for staleness (MT-107). Every write leaves an EventLedger receipt
//! carrying actor/session/correlation identity (backend-navigation receipt law).
//!
//! MT-108 partial-failure: indexing a directory NEVER fails because one file
//! cannot be parsed OR cannot be read. A file whose grammar init/parse fails
//! (typed `CodeParseError`), whose tree-sitter FFI panics (caught via
//! `catch_unwind` in the parser and surfaced as a typed error), or whose bytes
//! are not valid UTF-8 / unreadable, is recorded with `parse_status = failed`, a
//! typed receipt, AND a durable `knowledge_code_repair_queue` entry (0230) that
//! holds it for re-parse with a typed reason class. A file that parses with
//! syntax errors but still yields symbols is `partial`. The run continues and
//! returns a per-file summary.
//!
//! No SQLite, no external LSP. The engine reuses the shared embedded
//! [`SurrealDatabase`] handle.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
#[cfg(feature = "test-utils")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use surrealdb::types::{RecordId, SurrealValue};

use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::knowledge::{
    derive_knowledge_relationship_id, new_knowledge_id, KnowledgeCodeLanguage,
    KnowledgeCodeParseStatus, KnowledgeCodeRepairReason, KnowledgeEdgeType, KnowledgeEntityKind,
    KnowledgeExtractionStatus, KnowledgeIndexRunCounts, KnowledgeIndexRunOutcome,
    KnowledgeParserStatus, KnowledgePermissionScope, KnowledgeRedactionState, KnowledgeSourceKind,
    KnowledgeSpanKind, KnowledgeStore, NewKnowledgeCodeRepairEntry, NewKnowledgeEdge,
    NewKnowledgeEntity, NewKnowledgeSource, NewKnowledgeSpan, UpsertKnowledgeCodeFile,
};
use crate::storage::surreal::event_ledger::{append, prepare_event, LedgerWrite, LedgerBulkInsert};
use crate::storage::surreal::owner_index_write::{
    checked_sources, index_writer, run_sources, stored_index_rows, write_index_portion, IndexPortion,
    PortionCodeFile, PortionEdge, PortionEntity, MODULE_KEY,
};
use crate::storage::surreal::resource_authority::{OwnedIndexResource, RecordUserScope, ResourceKind};
use crate::knowledge_ingestion::engine::{owned_index_authority_sql, scoped_index_payload, index_batch_may_run_again, index_batch_pause, index_write_fences, INDEX_PORTION_FILES};
use crate::storage::surreal::SurrealDatabase;
use crate::storage::{Database, StorageError};
use crate::swarm_orchestration::state_recovery::{
    AgentCapability, AgentLaneIdentity, ClaimScope, IndexingLeaseRecord, IndexingLeaseRequest,
    ParallelSwarmStateRecoveryStore, QuietBackgroundPolicy, QuietBackgroundWorkKind,
    QuietBackgroundWorkRecord, QuietBackgroundWorkRequest,
};

use super::config_schema::{detect_config_format, extract_config_facts, ConfigFactKind};
use super::docs_todo::{extract_doc_passages, extract_operator_strings, DocPassageKind};
use super::parser::{CodeLanguage, CodeParserAdapter};
use super::perf::{CodeIndexBudget, PerfSample};
use super::relationships::{extract_relationships, RelationshipKind};
use super::symbols::{extract_symbols, ExtractedSymbol, SymbolKind};
use super::tests_map::{extract_test_mappings, TestMapping};
use super::{CodeIndexError, CodeIndexResult, CODE_EXTRACTOR_VERSION};

use crate::knowledge_ingestion::engine::PreparedCodeNavFile;

/// Backend-navigation context (spec 2.3.13.11): every engine mutation carries
/// actor id, session id, and correlation id into its receipts.
#[derive(Clone, Debug)]
pub struct CodeIndexContext {
    pub actor: KernelActor,
    pub kernel_task_run_id: String,
    pub session_run_id: String,
    pub correlation_id: Option<String>,
}

impl CodeIndexContext {
    pub fn validate(&self) -> CodeIndexResult<()> {
        if self.actor.actor_id().trim().is_empty() {
            return Err(CodeIndexError::Validation(
                "code index context requires a non-empty actor id".to_string(),
            ));
        }
        if self.kernel_task_run_id.trim().is_empty() || self.session_run_id.trim().is_empty() {
            return Err(CodeIndexError::Validation(
                "code index context requires kernel_task_run_id and session_run_id".to_string(),
            ));
        }
        Ok(())
    }
}

/// The code-index engine. Cheap to construct; wraps a pooled handle.
pub struct CodeIndexEngine {
    db: Arc<SurrealDatabase>,
    #[cfg(feature = "test-utils")]
    fail_start_after_event: AtomicBool,
}

#[derive(SurrealValue)]
struct StartCodeIndexRunBindings {
    event: LedgerWrite,
    run: RecordId,
    index_run_id: String,
    workspace: RecordId,
    root_id: Option<RecordId>,
    scope: Value,
    actor_kind: String,
    actor_id: String,
}

#[derive(SurrealValue)]
struct RollbackQuietIndexRunBindings {
    run: RecordId,
    lease: Option<RecordId>,
}

const START_CODE_INDEX_RUN_QUERY: &str = "BEGIN TRANSACTION; \
     CREATE $event.record CONTENT { \
         event_id: $event.event_id, event_version: $event.event_version, \
         kernel_task_run_id: $event.kernel_task_run_id, \
         session_run_id: $event.session_run_id, aggregate_type: $event.aggregate_type, \
         aggregate_id: $event.aggregate_id, idempotency_key: $event.idempotency_key, \
         event_type: $event.event_type, actor_kind: $event.actor_kind, \
         actor_id: $event.actor_id, causation_id: $event.causation_id, \
         correlation_id: $event.correlation_id, payload_hash: $event.payload_hash, \
         source_component: $event.source_component, payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, \
         created_at: $event.created_at \
     }; \
     CREATE $run CONTENT { \
         created_in_session_id: $event.authority_session_id, index_run_id: $index_run_id, workspace_id: $workspace, root_id: $root_id, \
         scope: $scope, actor_kind: $actor_kind, actor_id: $actor_id, \
         worktree_id: NONE, start_receipt_event_id: $event.record \
     }; \
     COMMIT TRANSACTION; \
     RETURN $index_run_id;";

#[cfg(feature = "test-utils")]
const START_CODE_INDEX_RUN_FAIL_AFTER_EVENT_QUERY: &str = "BEGIN TRANSACTION; \
     CREATE $event.record CONTENT { \
         event_id: $event.event_id, event_version: $event.event_version, \
         kernel_task_run_id: $event.kernel_task_run_id, \
         session_run_id: $event.session_run_id, aggregate_type: $event.aggregate_type, \
         aggregate_id: $event.aggregate_id, idempotency_key: $event.idempotency_key, \
         event_type: $event.event_type, actor_kind: $event.actor_kind, \
         actor_id: $event.actor_id, causation_id: $event.causation_id, \
         correlation_id: $event.correlation_id, payload_hash: $event.payload_hash, \
         source_component: $event.source_component, payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, \
         created_at: $event.created_at \
     }; \
     THROW 'HSK-TEST-FAIL-CODE-INDEX-RUN-AFTER-EVENT'; \
     CREATE $run CONTENT { index_run_id: $index_run_id }; \
     COMMIT TRANSACTION;";

const ROLLBACK_QUIET_INDEX_RUN_QUERY: &str = "BEGIN TRANSACTION; \
     LET $run_event = (SELECT VALUE start_receipt_event_id FROM $run)[0]; \
     LET $lease_event = IF $lease = NONE { NONE } \
         ELSE { (SELECT VALUE event_ledger_event_id FROM $lease)[0] }; \
     IF $lease != NONE { DELETE $lease; }; \
     DELETE $run; \
     IF $lease_event != NONE { DELETE $lease_event; }; \
     IF $run_event != NONE { DELETE $run_event; }; \
     COMMIT TRANSACTION;";

fn stage_error<E>(
    stage: &'static str,
    workspace_id: &str,
    source_id: Option<&str>,
    error: E,
) -> CodeIndexError
where
    E: Into<CodeIndexError>,
{
    let error = error.into();
    #[cfg(test)]
    eprintln!("code-index-stage-failure stage={stage} error={error}");
    tracing::error!(
        target: "handshake_core::code_nav_index",
        stage,
        workspace_id,
        source_id = source_id.unwrap_or(""),
        error = %error,
        "knowledge_code_index_stage_failed"
    );
    error
}

#[derive(SurrealValue)]
struct CodeFileStateBindings {
    write_fences: Vec<RecordId>,
    created_in_session_id: Option<RecordId>,
    owned_resources: Vec<OwnedIndexResource>,
    new_rid: RecordId,
    workspace_id: RecordId,
    source_id: RecordId,
    file_entity_id: Option<RecordId>,
    language: String,
    indexed_content_hash: String,
    parser_version: String,
    parse_status: String,
    symbols_indexed: i64,
    edges_indexed: i64,
    failure_detail: Option<Value>,
    last_indexed_in_run: Option<RecordId>,
    last_index_receipt_event_id: Option<RecordId>,
}

#[derive(SurrealValue)]
struct CodeRepairBindings {
    write_fences: Vec<RecordId>,
    new_rid: RecordId,
    code_repair_id: String,
    workspace_id: RecordId,
    source_id: RecordId,
    relative_path: String,
    reason_class: String,
    reason_detail: Value,
    enqueue_event_id: Option<RecordId>,
}

#[derive(SurrealValue)]
struct CleanCodeBatchSymbolWrite {
    span: RecordId,
    span_id: String,
    symbol_entity: RecordId,
    symbol_entity_id: String,
    symbol_key: String,
    display_name: String,
    provenance: Value,
    range_start: i64,
    range_end: i64,
    line_start: i64,
    line_end: i64,
    section_path: String,
    content_sha256: String,
    edge: RecordId,
    edge_id: String,
    relationship_id: String,
}

#[derive(SurrealValue)]
struct CleanCodeBatchFileWrite {
    source: RecordId,
    source_id: String,
    receipt: Option<RecordId>,
    file_entity: RecordId,
    file_entity_id: String,
    file_key: String,
    relative_path: String,
    language: String,
    parser_version: String,
    content_hash: String,
    file_provenance: Value,
    failure_detail: Option<Value>,
    code_file: RecordId,
    code_file_id: String,
    symbols: Vec<CleanCodeBatchSymbolWrite>,
    edges_indexed: i64,
}

/// MT-167: doc/TODO/operator-string passages and calls/implements
/// relationships of one batched file, keyed by natural entity identity so the
/// rows resolve to existing or new record ids exactly like the per-file
/// writer's upserts (`index_code_file` / `write_relationships`).
#[derive(Default)]
struct BatchFileExtras {
    concepts: Vec<BatchConceptWrite>,
    spans: Vec<BatchSpanWrite>,
    entity_spans: Vec<(String, String)>,
    edges: Vec<BatchEdgeWrite>,
}

struct BatchConceptWrite {
    entity_key: String,
    display_name: String,
    provenance: Value,
    /// False for an imported module: it belongs to the workspace, not to one file.
    owned_by_file: bool,
}

struct BatchSpanWrite {
    span_id: String,
    span_kind: KnowledgeSpanKind,
    range_start: i64,
    range_end: i64,
    line_start: i64,
    line_end: i64,
    section_path: Option<String>,
    content_sha256: String,
    display_snippet: String,
}

struct BatchEdgeWrite {
    edge_type: KnowledgeEdgeType,
    source: (KnowledgeEntityKind, String),
    target: (KnowledgeEntityKind, String),
    confidence: f64,
    relationship_id: String,
    span_id: String,
}

#[derive(SurrealValue)]
struct CleanCodeBatchBindings {
    write_fences: Vec<RecordId>,
    owned_resources: Vec<OwnedIndexResource>,
    events: Vec<LedgerBulkInsert>,
    entities: Vec<CleanCodeEntityRow>,
    spans: Vec<CleanCodeSpanRow>,
    entity_spans: Vec<CleanCodeEntitySpanRow>,
    edges: Vec<CleanCodeEdgeRow>,
    edge_spans: Vec<CleanCodeEdgeSpanRow>,
    code_files: Vec<CleanCodeFileRow>,
    sources: Vec<RecordId>,
    receipt: RecordId,
    evidence_scopes: Vec<SourceEvidenceScope>,
}

/// MT-167 (DX-MT-167-20261002-EVIDENCE-LINK-ACCUMULATION): the entities and edges one
/// source's index pass re-asserts, with that pass's spans. Their older evidence links
/// on the SAME source are replaced, so re-indexing unchanged content does not add a
/// link per pass; links from other sources and entities/edges the pass did not
/// re-assert are untouched (MT-054 merge across sources; 2.3.13.11 evidence refs).
#[derive(SurrealValue)]
struct SourceEvidenceScope {
    source_id: RecordId,
    entities: Vec<RecordId>,
    edges: Vec<RecordId>,
    spans: Vec<RecordId>,
    /// Captured before this pass created its first span: only links whose span is
    /// OLDER than this are replaced, so a concurrent pass on the same source never
    /// deletes the other pass's fresh links (review F1; no evidence-less entity/edge).
    pass_started: surrealdb::types::Datetime,
}

/// One FOR loop per scope, keyed by bare-param equality so the (entity_id, span_id)
/// and (edge_id, span_id) unique indexes serve the lookups.
macro_rules! replace_source_evidence_sql {
    () => {
        "FOR $scope IN $evidence_scopes { \
           FOR $entity IN $scope.entities { DELETE knowledge_entity_spans WHERE entity_id = $entity AND span_id.source_id = $scope.source_id AND span_id.created_at < $scope.pass_started AND span_id NOT IN $scope.spans; }; \
           FOR $edge IN $scope.edges { DELETE knowledge_edge_spans WHERE edge_id = $edge AND span_id.source_id = $scope.source_id AND span_id.created_at < $scope.pass_started AND span_id NOT IN $scope.spans; }; \
         };"
    };
}

const REPLACE_SOURCE_EVIDENCE: &str = concat!(
    "BEGIN TRANSACTION; ",
    replace_source_evidence_sql!(),
    " COMMIT TRANSACTION;"
);

#[derive(SurrealValue)]
struct ReplaceSourceEvidenceBindings {
    evidence_scopes: Vec<SourceEvidenceScope>,
}

/// The evidence one per-file pass wrote (ids as strings, as the storage API returns them).
struct PassEvidence {
    entities: Vec<String>,
    edges: Vec<String>,
    spans: Vec<String>,
    started: surrealdb::types::Datetime,
}

impl PassEvidence {
    /// Start collecting BEFORE the pass creates its first span (see `pass_started`).
    fn start() -> Self {
        Self {
            entities: Vec::new(),
            edges: Vec::new(),
            spans: Vec::new(),
            started: surrealdb::types::Datetime::from(chrono::Utc::now()),
        }
    }

    fn link_entity(&mut self, entity_id: &str, span_id: &str) {
        self.entities.push(entity_id.to_owned());
        self.spans.push(span_id.to_owned());
    }

    fn link_edge(&mut self, edge_id: &str, span_id: &str) {
        self.edges.push(edge_id.to_owned());
        self.spans.push(span_id.to_owned());
    }

    fn into_scope(mut self, source_id: &str) -> SourceEvidenceScope {
        for ids in [&mut self.entities, &mut self.edges, &mut self.spans] {
            ids.sort();
            ids.dedup();
        }
        SourceEvidenceScope {
            source_id: RecordId::new("knowledge_sources", source_id.to_owned()),
            entities: self
                .entities
                .into_iter()
                .map(|id| RecordId::new("knowledge_entities", id))
                .collect(),
            edges: self
                .edges
                .into_iter()
                .map(|id| RecordId::new("knowledge_edges", id))
                .collect(),
            spans: self
                .spans
                .into_iter()
                .map(|id| RecordId::new("knowledge_spans", id))
                .collect(),
            pass_started: self.started,
        }
    }
}

#[derive(SurrealValue)]
struct CleanCodeEntityRow {
    id: RecordId,
    entity_id: String,
    workspace_id: RecordId,
    entity_kind: String,
    entity_key: String,
    display_name: String,
    detection_provenance: Value,
    lifecycle_state: String,
    primary_source_id: Option<RecordId>,
    first_detected_in_run: RecordId,
    last_detected_in_run: RecordId,
}

#[derive(SurrealValue)]
struct CleanCodeSpanRow {
    id: RecordId,
    span_id: String,
    source_id: RecordId,
    span_kind: String,
    range_start: i64,
    range_end: i64,
    line_start: i64,
    line_end: i64,
    section_path: Option<String>,
    content_sha256: String,
    parser_version: String,
    extraction_receipt_event_id: RecordId,
    index_run_id: RecordId,
    display_snippet: String,
}

#[derive(SurrealValue)]
struct CleanCodeEntitySpanRow {
    entity_id: RecordId,
    span_id: RecordId,
    detected_in_run: RecordId,
}

#[derive(SurrealValue)]
struct CleanCodeEdgeRow {
    id: RecordId,
    edge_id: String,
    workspace_id: RecordId,
    relationship_id: String,
    edge_type: String,
    source_entity_id: RecordId,
    target_entity_id: RecordId,
    extractor_version: String,
    lifecycle_state: String,
    confidence: f64,
    created_in_run: RecordId,
    last_seen_in_run: RecordId,
}

#[derive(SurrealValue)]
struct CleanCodeEdgeSpanRow {
    edge_id: RecordId,
    span_id: RecordId,
    recorded_in_run: RecordId,
}

#[derive(SurrealValue)]
struct CleanCodeFileRow {
    created_in_session_id: Option<RecordId>,
    id: RecordId,
    code_file_id: String,
    workspace_id: RecordId,
    source_id: RecordId,
    file_entity_id: RecordId,
    language: String,
    indexed_content_hash: String,
    parser_version: String,
    parse_status: String,
    stale: bool,
    symbols_indexed: i64,
    edges_indexed: i64,
    failure_detail: Option<Value>,
    last_indexed_in_run: RecordId,
    last_index_receipt_event_id: Option<RecordId>,
}

/// The same rows, written by the store owner after the rights were checked.
const WRITE_CODE_PORTION: &str = concat!("\
    INSERT INTO knowledge_entities $new_entities RETURN NONE; \
    FOR $entity IN $stored_entities { UPDATE $entity.id SET \
      display_name = $entity.display_name, detection_provenance = $entity.detection_provenance, \
      primary_source_id = $entity.primary_source_id, last_detected_in_run = $entity.last_detected_in_run, \
      lifecycle_state = $entity.lifecycle_state, updated_at = time::now() RETURN NONE; }; \
    INSERT INTO knowledge_code_files $new_code_files RETURN NONE; \
    FOR $file IN $stored_code_files { UPDATE $file.id SET \
      file_entity_id = $file.file_entity_id, language = $file.language, \
      indexed_content_hash = $file.indexed_content_hash, parser_version = $file.parser_version, \
      parse_status = $file.parse_status, stale = $file.stale, \
      symbols_indexed = $file.symbols_indexed, edges_indexed = $file.edges_indexed, \
      failure_detail = $file.failure_detail, last_indexed_in_run = $file.last_indexed_in_run, \
      last_index_receipt_event_id = $file.last_index_receipt_event_id, \
      updated_at = time::now() RETURN NONE; }; \
    INSERT INTO knowledge_spans $spans RETURN NONE; \
    ", replace_source_evidence_sql!(), " \
    INSERT INTO knowledge_entity_spans $entity_spans RETURN NONE; \
    INSERT INTO knowledge_edges $new_edges RETURN NONE; \
    FOR $edge IN $stored_edges { UPDATE $edge.id SET \
      confidence = $edge.confidence, extractor_version = $edge.extractor_version, \
      last_seen_in_run = $edge.last_seen_in_run, lifecycle_state = $edge.lifecycle_state, \
      updated_at = time::now() RETURN NONE; }; \
    INSERT INTO knowledge_edge_spans $edge_spans RETURN NONE; \
    UPDATE $sources SET parser_status = 'parsed', extraction_status = 'extracted', \
      last_index_receipt_event_id = $receipt, updated_at = time::now() RETURN NONE;");

#[derive(SurrealValue)]
struct CodePortionBindings {
    new_entities: Vec<CleanCodeEntityRow>,
    stored_entities: Vec<CleanCodeEntityRow>,
    new_code_files: Vec<CleanCodeFileRow>,
    stored_code_files: Vec<CleanCodeFileRow>,
    spans: Vec<CleanCodeSpanRow>,
    evidence_scopes: Vec<SourceEvidenceScope>,
    entity_spans: Vec<CleanCodeEntitySpanRow>,
    new_edges: Vec<CleanCodeEdgeRow>,
    stored_edges: Vec<CleanCodeEdgeRow>,
    edge_spans: Vec<CleanCodeEdgeSpanRow>,
    sources: Vec<RecordId>,
    receipt: RecordId,
}

const PERSIST_CLEAN_CODE_BATCH: &str = concat!("BEGIN TRANSACTION; \
    IF array::len((INSERT INTO knowledge_entities $entities ON DUPLICATE KEY UPDATE \
      display_name = $input.display_name, detection_provenance = $input.detection_provenance, \
      primary_source_id = $input.primary_source_id, last_detected_in_run = $input.last_detected_in_run, \
      lifecycle_state = $input.lifecycle_state, updated_at = time::now() RETURN VALUE id)) != array::len($entities) { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    INSERT INTO knowledge_code_files $code_files ON DUPLICATE KEY UPDATE \
      file_entity_id = $input.file_entity_id, language = $input.language, \
      indexed_content_hash = $input.indexed_content_hash, parser_version = $input.parser_version, \
      parse_status = $input.parse_status, stale = $input.stale, \
      symbols_indexed = $input.symbols_indexed, edges_indexed = $input.edges_indexed, \
      failure_detail = $input.failure_detail, last_indexed_in_run = $input.last_indexed_in_run, \
      last_index_receipt_event_id = $input.last_index_receipt_event_id, \
      updated_at = time::now() RETURN NONE; \
    ", owned_index_authority_sql!(), " \
    INSERT INTO kernel_event_ledger $events RETURN NONE; \
    FOR $file IN $code_files { IF array::len((UPDATE $file.id SET last_index_receipt_event_id = $receipt RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; \
    INSERT INTO knowledge_spans $spans RETURN NONE; \
    ", replace_source_evidence_sql!(), " \
    INSERT INTO knowledge_entity_spans $entity_spans RETURN NONE; \
    IF array::len((INSERT INTO knowledge_edges $edges ON DUPLICATE KEY UPDATE \
      confidence = $input.confidence, extractor_version = $input.extractor_version, \
      last_seen_in_run = $input.last_seen_in_run, lifecycle_state = $input.lifecycle_state, \
      updated_at = time::now() RETURN VALUE id)) != array::len($edges) { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    INSERT INTO knowledge_edge_spans $edge_spans RETURN NONE; \
    IF array::len((UPDATE array::distinct($sources) SET parser_status = 'parsed', extraction_status = 'extracted', \
      last_index_receipt_event_id = $receipt, \
      updated_at = time::now() RETURN VALUE id)) != array::len($sources) { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    IF array::len((SELECT VALUE id FROM array::filter(array::distinct($entities.id), |$record| record::table($record) = 'knowledge_entities') WHERE id != NONE)) != array::len($entities) OR array::len((SELECT VALUE id FROM array::filter(array::distinct($spans.id), |$record| record::table($record) = 'knowledge_spans') WHERE id != NONE)) != array::len($spans) OR array::len((SELECT VALUE id FROM array::filter(array::distinct($edges.id), |$record| record::table($record) = 'knowledge_edges') WHERE id != NONE)) != array::len($edges) { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    FOR $entity_verification_spans IN array::clump(array::distinct($entity_spans.span_id), 32) { LET $entity_verification_rows = (SELECT entity_id, span_id FROM knowledge_entity_spans WITH INDEX idx_knowledge_entity_spans_span WHERE span_id IN $entity_verification_spans); FOR $link IN array::filter($entity_spans, |$input| $input.span_id IN $entity_verification_spans) { LET $entity_verification_id = $link.entity_id; LET $entity_verification_span = $link.span_id; IF array::len(array::filter($entity_verification_rows, |$row| $row.entity_id = $entity_verification_id AND $row.span_id = $entity_verification_span)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; }; \
    FOR $edge_verification_spans IN array::clump(array::distinct($edge_spans.span_id), 32) { LET $edge_verification_rows = (SELECT edge_id, span_id FROM knowledge_edge_spans WITH INDEX idx_knowledge_edge_spans_span WHERE span_id IN $edge_verification_spans); FOR $link IN array::filter($edge_spans, |$input| $input.span_id IN $edge_verification_spans) { LET $edge_verification_id = $link.edge_id; LET $edge_verification_span = $link.span_id; IF array::len(array::filter($edge_verification_rows, |$row| $row.edge_id = $edge_verification_id AND $row.span_id = $edge_verification_span)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; }; \
    FOR $fence IN $write_fences { IF array::len((UPDATE $fence SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; };
    COMMIT TRANSACTION;");

const UPSERT_CODE_FILE_STATE: &str = concat!("BEGIN TRANSACTION; \
    LET $existing = (SELECT VALUE id FROM knowledge_code_files WHERE source_id = $source_id LIMIT 1)[0]; \
    LET $rid = $existing ?? $new_rid; \
    IF $existing IS NONE { \
      CREATE $new_rid CONTENT { created_in_session_id: $created_in_session_id, code_file_id: record::id($new_rid), workspace_id: $workspace_id, source_id: $source_id, file_entity_id: $file_entity_id, language: $language, indexed_content_hash: $indexed_content_hash, parser_version: $parser_version, parse_status: $parse_status, stale: false, symbols_indexed: $symbols_indexed, edges_indexed: $edges_indexed, failure_detail: $failure_detail, last_indexed_in_run: $last_indexed_in_run, last_index_receipt_event_id: $last_index_receipt_event_id }; \
    } ELSE { \
      UPDATE $rid SET file_entity_id = $file_entity_id ?? file_entity_id, language = $language, indexed_content_hash = $indexed_content_hash, parser_version = $parser_version, parse_status = $parse_status, stale = false, symbols_indexed = $symbols_indexed, edges_indexed = $edges_indexed, failure_detail = $failure_detail, last_indexed_in_run = $last_indexed_in_run ?? last_indexed_in_run, last_index_receipt_event_id = $last_index_receipt_event_id ?? last_index_receipt_event_id, updated_at = time::now(); \
    }; \
    ", owned_index_authority_sql!(), " \
    IF array::len((UPDATE $rid SET indexed_content_hash = $indexed_content_hash RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    FOR $fence IN $write_fences { IF array::len((UPDATE $fence SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; };
    COMMIT TRANSACTION;");

const ENQUEUE_CODE_REPAIR: &str = "BEGIN TRANSACTION; \
    LET $open = (SELECT VALUE id FROM knowledge_code_repair_queue WHERE source_id = $source_id AND state IN ['queued', 'retrying'] ORDER BY updated_at DESC LIMIT 1)[0]; \
    LET $dead = (SELECT VALUE id FROM knowledge_code_repair_queue WHERE source_id = $source_id AND state = 'dead_letter' ORDER BY updated_at DESC, code_repair_id DESC LIMIT 1)[0]; \
    LET $rid = $open ?? $dead ?? $new_rid; \
    IF $open != NONE { \
      UPDATE $rid SET reason_class = $reason_class, reason_detail = $reason_detail, relative_path = $relative_path, enqueue_event_id = $enqueue_event_id ?? enqueue_event_id, updated_at = time::now(); \
    } ELSE IF $dead != NONE { \
      UPDATE $rid SET state = 'queued', attempts = 0, reason_class = $reason_class, reason_detail = $reason_detail, relative_path = $relative_path, enqueue_event_id = $enqueue_event_id ?? enqueue_event_id, resolved_receipt_event_id = NONE, updated_at = time::now(); \
    } ELSE { \
      CREATE $rid CONTENT { code_repair_id: $code_repair_id, workspace_id: $workspace_id, source_id: $source_id, relative_path: $relative_path, reason_class: $reason_class, reason_detail: $reason_detail, enqueue_event_id: $enqueue_event_id }; \
    }; \
    IF array::len((SELECT VALUE id FROM $rid WHERE workspace_id = $workspace_id AND source_id = $source_id AND relative_path = $relative_path AND reason_class = $reason_class AND reason_detail = $reason_detail AND state IN ['queued','retrying'] AND ($enqueue_event_id = NONE OR enqueue_event_id = $enqueue_event_id))) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
    FOR $fence IN $write_fences { IF array::len((UPDATE $fence SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; };
    COMMIT TRANSACTION;";

/// The outcome of indexing one code file.
#[derive(Debug, Clone)]
pub struct CodeFileIndexOutcome {
    pub source_id: String,
    pub relative_path: String,
    pub language: Option<CodeLanguage>,
    pub parse_status: KnowledgeCodeParseStatus,
    pub symbols_indexed: usize,
    pub edges_indexed: usize,
    pub doc_passages_indexed: usize,
    pub config_facts_indexed: usize,
    /// True when the file could not be parsed at all (MT-108) — the run still
    /// continued.
    pub failed: bool,
    pub failure_reason: Option<String>,
    pub receipt_event_id: String,
}

/// What one prepared batch did, and what it leaves to the per-file writer.
pub(crate) struct PreparedBatchOutcome {
    pub written: Vec<CodeFileIndexOutcome>,
    /// `(source_id, relative_path)` of the files the batch does not write.
    pub per_file: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct QuietCodeIndexRun {
    pub index_run_id: String,
    pub indexing_lease: IndexingLeaseRecord,
    pub quiet_receipt: QuietBackgroundWorkRecord,
}

impl CodeIndexEngine {
    pub fn new(db: Arc<SurrealDatabase>) -> Self {
        Self {
            db,
            #[cfg(feature = "test-utils")]
            fail_start_after_event: AtomicBool::new(false),
        }
    }

    pub fn from_database(db: Arc<SurrealDatabase>) -> Self {
        Self::new(db)
    }

    #[cfg(feature = "test-utils")]
    pub fn arm_start_run_after_event_failpoint(&self) {
        self.fail_start_after_event.store(true, Ordering::Release);
    }

    pub fn db(&self) -> &SurrealDatabase {
        &self.db
    }

    /// MT-167: per-file twin of the batch's in-transaction evidence replace.
    async fn replace_source_evidence(&self, scope: SourceEvidenceScope) -> CodeIndexResult<()> {
        if scope.entities.is_empty() && scope.edges.is_empty() {
            return Ok(());
        }
        let bindings = ReplaceSourceEvidenceBindings {
            evidence_scopes: vec![scope],
        };
        self.db
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values::<surrealdb::types::Value, _>(
                            REPLACE_SOURCE_EVIDENCE,
                            bindings,
                        )
                        .await
                })
            })
            .await
            .map_err(StorageError::from)?;
        Ok(())
    }

    async fn persist_code_file_state(
        &self,
        upsert: UpsertKnowledgeCodeFile,
    ) -> CodeIndexResult<()> {
        if upsert.indexed_content_hash.len() != 64
            || !upsert
                .indexed_content_hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(StorageError::Validation(
                "knowledge code file indexed_content_hash must be a lowercase sha256 hex digest",
            )
            .into());
        }
        if upsert.parser_version.trim().is_empty() {
            return Err(
                StorageError::Validation("knowledge code file parser_version is required").into(),
            );
        }

        let code_file_id = format!("KCF-{}", &sha256_hex(upsert.source_id.as_bytes())[..32]);
        let scope = crate::storage::surreal::current_record_user_scope();
        let mut owned_resources = Vec::new();
        if scope.is_some() && self.db.get_knowledge_code_file_by_source(&upsert.source_id).await?.is_none() {
            if let Some(resource) = self.db.storage().prepare_owned_index_resource(
                ResourceKind::KnowledgeCodeFile, &code_file_id, &upsert.source_id,
            ).await.map_err(|_| CodeIndexError::Validation("HSK-403-PROTECTED-RESOURCE".into()))? {
                owned_resources.push(resource);
            }
        }
        let write_fences = index_write_fences(self.db.storage(), &upsert.source_id).await?;
        let bindings = CodeFileStateBindings {
            write_fences,
            created_in_session_id: scope.as_ref().map(|scope| RecordId::new("authenticated_sessions", scope.session_id.clone())),
            owned_resources,
            new_rid: RecordId::new("knowledge_code_files", code_file_id),
            workspace_id: RecordId::new("workspaces", upsert.workspace_id),
            source_id: RecordId::new("knowledge_sources", upsert.source_id),
            file_entity_id: upsert
                .file_entity_id
                .map(|id| RecordId::new("knowledge_entities", id)),
            language: upsert.language.as_str().to_owned(),
            indexed_content_hash: upsert.indexed_content_hash,
            parser_version: upsert.parser_version,
            parse_status: upsert.parse_status.as_str().to_owned(),
            symbols_indexed: i64::from(upsert.symbols_indexed),
            edges_indexed: i64::from(upsert.edges_indexed),
            failure_detail: upsert.failure_detail,
            last_indexed_in_run: upsert
                .last_indexed_in_run
                .map(|id| RecordId::new("knowledge_index_runs", id)),
            last_index_receipt_event_id: upsert
                .last_index_receipt_event_id
                .map(|id| RecordId::new("kernel_event_ledger", id)),
        };
        self.db
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values::<surrealdb::types::Value, _>(
                            UPSERT_CODE_FILE_STATE,
                            bindings,
                        )
                        .await
                })
            })
            .await
            .map_err(StorageError::from)?;
        Ok(())
    }

    async fn enqueue_code_repair(&self, entry: NewKnowledgeCodeRepairEntry) -> CodeIndexResult<()> {
        let identity = format!(
            "{}:{}",
            entry.source_id,
            entry.enqueue_event_id.as_deref().unwrap_or("no-event")
        );
        let code_repair_id = format!("KCRQ-{}", &sha256_hex(identity.as_bytes())[..32]);
        let write_fences = index_write_fences(self.db.storage(), &entry.source_id).await?;
        let bindings = CodeRepairBindings {
            write_fences,
            new_rid: RecordId::new("knowledge_code_repair_queue", code_repair_id.clone()),
            code_repair_id,
            workspace_id: RecordId::new("workspaces", entry.workspace_id),
            source_id: RecordId::new("knowledge_sources", entry.source_id),
            relative_path: entry.relative_path,
            reason_class: entry.reason_class.as_str().to_owned(),
            reason_detail: entry.reason_detail,
            enqueue_event_id: entry
                .enqueue_event_id
                .map(|id| RecordId::new("kernel_event_ledger", id)),
        };
        self.db
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values::<surrealdb::types::Value, _>(ENQUEUE_CODE_REPAIR, bindings)
                        .await
                })
            })
            .await
            .map_err(StorageError::from)?;
        Ok(())
    }

    /// Append one EventLedger receipt event carrying the backend-navigation
    /// identity.
    async fn append_receipt_event(
        &self,
        ctx: &CodeIndexContext,
        event_type: KernelEventType,
        aggregate_type: &str,
        aggregate_id: &str,
        payload: Value,
    ) -> CodeIndexResult<String> {
        let payload = scoped_index_payload(self.db.storage(), payload).await?;
        let mut builder = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            event_type,
            ctx.actor.clone(),
        )
        .aggregate(aggregate_type, aggregate_id)
        .source_component("knowledge_code_index")
        .payload(payload);
        if let Some(correlation_id) = &ctx.correlation_id {
            builder = builder.correlation_id(correlation_id.clone());
        }
        let event = builder
            .build()
            .map_err(|err| CodeIndexError::Kernel(err.to_string()))?;
        let stored = self.db.append_kernel_event(event).await?;
        Ok(stored.event_id)
    }

    /// The event that ends a run; `source_ids` are the files of a run that a signed-in person started.
    async fn terminal_receipt_event(
        &self,
        ctx: &CodeIndexContext,
        event_type: KernelEventType,
        index_run_id: &str,
        kind: &str,
        source_ids: Option<Value>,
    ) -> CodeIndexResult<NewKernelEvent> {
        let mut payload = json!({"kind": kind, "index_run_id": index_run_id});
        if let Some(source_ids) = source_ids {
            payload["source_ids"] = source_ids;
        }
        let payload = scoped_index_payload(self.db.storage(), payload).await?;
        let mut builder = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            event_type,
            ctx.actor.clone(),
        )
        .aggregate("knowledge_code_index_run", index_run_id)
        .idempotency_key(format!("knowledge-code-index:finish:{index_run_id}:{kind}"))
        .source_component("knowledge_code_index")
        .payload(payload);
        if let Some(correlation_id) = &ctx.correlation_id {
            builder = builder.correlation_id(correlation_id.clone());
        }
        builder
            .build()
            .map_err(|err| CodeIndexError::Kernel(err.to_string()))
    }

    /// Ends a run as the store owner: the rights on all its files are asked once, then the event and the run are
    /// written together.
    async fn finish_run_as_owner(
        &self,
        ctx: &CodeIndexContext,
        writer: RecordUserScope,
        index_run_id: &str,
        event_type: KernelEventType,
        kind: &str,
        outcome: &KnowledgeIndexRunOutcome,
    ) -> CodeIndexResult<()> {
        #[derive(SurrealValue)]
        struct Bindings {
            run: RecordId,
            source_ids: Vec<String>,
            run_state: String,
            sources_seen: i64,
            sources_indexed: i64,
            spans_extracted: i64,
            entities_detected: i64,
            edges_written: i64,
            claims_written: i64,
            error_capture: Option<Value>,
            receipt: RecordId,
        }
        let denied = || StorageError::Validation("HSK-403-PROTECTED-RESOURCE");
        let workspace_id = writer.workspace_id.clone().ok_or_else(denied)?;
        let run = RecordId::new("knowledge_index_runs", index_run_id.to_owned());
        let counts = outcome.counts();
        let mut attempt = 1;
        loop {
            let source_ids = run_sources(self.db.storage(), &workspace_id, index_run_id).await?;
            let any = [
                counts.sources_seen,
                counts.sources_indexed,
                counts.spans_extracted,
                counts.entities_detected,
                counts.edges_written,
            ]
            .iter()
            .any(|count| *count > 0);
            if any && source_ids.is_empty() {
                return Err(denied().into());
            }
            let event = self
                .terminal_receipt_event(
                    ctx,
                    event_type.clone(),
                    index_run_id,
                    kind,
                    Some(json!(source_ids)),
                )
                .await?;
            let (_, event) = prepare_event(event)?;
            let bindings = Bindings {
                run: run.clone(),
                source_ids: source_ids.clone(),
                run_state: outcome.state().as_str().to_owned(),
                sources_seen: i64::from(counts.sources_seen),
                sources_indexed: i64::from(counts.sources_indexed),
                spans_extracted: i64::from(counts.spans_extracted),
                entities_detected: i64::from(counts.entities_detected),
                edges_written: i64::from(counts.edges_written),
                claims_written: i64::from(counts.claims_written),
                error_capture: outcome.error_capture().cloned(),
                receipt: event.record.clone(),
            };
            let portion = IndexPortion {
                run: Some(run.clone()),
                changes_run: true,
                sources: checked_sources(source_ids),
                event: Some(event),
                ..IndexPortion::default()
            };
            let written = write_index_portion(
                self.db.storage(),
                writer.clone(),
                portion,
                "UPDATE $run SET scope.source_ids = $source_ids, run_state = $run_state, sources_seen = $sources_seen, sources_indexed = $sources_indexed, spans_extracted = $spans_extracted, entities_detected = $entities_detected, edges_written = $edges_written, claims_written = $claims_written, error_capture = $error_capture, finish_receipt_event_id = $receipt, restart_checkpoint = NONE, finished_at = time::now() RETURN NONE;",
                bindings,
            )
            .await;
            match written {
                Err(error) if index_batch_may_run_again(attempt, &error) => {}
                result => return Ok(result?),
            }
            index_batch_pause(attempt).await;
            attempt += 1;
        }
    }

    /// Start a code-index run (reuses the shared knowledge_index_runs
    /// lifecycle). Returns the run id to thread through per-file indexing.
    pub async fn start_run(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        root_id: Option<&str>,
    ) -> CodeIndexResult<String> {
        ctx.validate()?;
        let start_event = self.build_receipt_event(
            ctx,
            KernelEventType::KnowledgeIndexRunStarted,
            "knowledge_code_index_run",
            workspace_id,
            json!({
                "kind": "code_index_run_started",
                "workspace_id": workspace_id,
                "root_id": root_id,
                "extractor_version": CODE_EXTRACTOR_VERSION,
            }),
        ).await.map_err(|error| {
            stage_error("start_run.build_start_receipt", workspace_id, None, error)
        })?;
        let (_, event) = prepare_event(start_event).map_err(|error| {
            stage_error("start_run.prepare_start_receipt", workspace_id, None, error)
        })?;
        let index_run_id = new_knowledge_id("KIR");
        let bindings = StartCodeIndexRunBindings {
            event,
            run: RecordId::new("knowledge_index_runs", index_run_id.clone()),
            index_run_id: index_run_id.clone(),
            workspace: RecordId::new("workspaces", workspace_id.to_string()),
            root_id: root_id.map(|id| RecordId::new("knowledge_source_roots", id.to_string())),
            scope: json!({
                "index_kind": "code",
                "source_ids": [],
                "extractor_version": CODE_EXTRACTOR_VERSION,
            }),
            actor_kind: ctx.actor.actor_kind().to_string(),
            actor_id: ctx.actor.actor_id().to_string(),
        };
        let statement = START_CODE_INDEX_RUN_QUERY;
        #[cfg(feature = "test-utils")]
        let statement = if self.fail_start_after_event.swap(false, Ordering::AcqRel) {
            START_CODE_INDEX_RUN_FAIL_AFTER_EVENT_QUERY
        } else {
            statement
        };
        let stored_id: Option<String> = self
            .db
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    // Read RETURN after BEGIN, both CREATEs, and COMMIT.
                    Ok(database
                        .query_values_at::<String, _>(statement, bindings, 4)
                        .await?
                        .into_iter()
                        .next())
                })
            })
            .await
            .map_err(StorageError::from)
            .map_err(|error| stage_error("start_run.atomic_start", workspace_id, None, error))?;
        stored_id.ok_or_else(|| {
            stage_error(
                "start_run.atomic_start",
                workspace_id,
                None,
                StorageError::Database("atomic code-index start returned no run id".to_string()),
            )
        })
    }

    pub(crate) async fn bind_run_sources(&self, index_run_id: &str, source_ids: Vec<String>) -> CodeIndexResult<()> {
        if crate::storage::surreal::current_record_user_scope().is_none() { return Ok(()); }
        if let Some(writer) = index_writer() {
            #[derive(SurrealValue)]
            struct Bindings { run: RecordId, source_ids: Vec<String> }
            let run = RecordId::new("knowledge_index_runs", index_run_id.to_owned());
            let mut attempt = 1;
            loop {
                let portion = IndexPortion {
                    run: Some(run.clone()),
                    changes_run: true,
                    sources: checked_sources(source_ids.iter().cloned()),
                    ..IndexPortion::default()
                };
                let bindings = Bindings { run: run.clone(), source_ids: source_ids.clone() };
                match write_index_portion(self.db.storage(), writer.clone(), portion,
                    "UPDATE $run SET scope.source_ids = $source_ids RETURN NONE;", bindings).await {
                    Err(error) if index_batch_may_run_again(attempt, &error) => {}
                    result => return result.map_err(|error| {
                        stage_error("bind_run_sources.update_scope", "", None, error)
                    }),
                }
                index_batch_pause(attempt).await;
                attempt += 1;
            }
        }
        #[derive(SurrealValue)]
        struct Bindings { run: RecordId, source_ids: Vec<String> }
        let bindings = Bindings { run: RecordId::new("knowledge_index_runs", index_run_id.to_owned()), source_ids };
        let rows = self.db.storage().with_data_operation(move |database| Box::pin(async move {
            database.query_values::<RecordId, _>("UPDATE $run SET scope.source_ids = $source_ids RETURN VALUE id;", bindings).await
        })).await.map_err(StorageError::from).map_err(|error| {
            stage_error("bind_run_sources.update_scope", "", None, error)
        })?;
        if rows.len() != 1 {
            return Err(stage_error(
                "bind_run_sources.update_scope",
                "",
                None,
                StorageError::Validation("HSK-403-PROTECTED-RESOURCE".into()),
            ));
        }
        Ok(())
    }

    async fn rollback_quiet_run_start(
        &self,
        index_run_id: &str,
        lease_id: Option<&str>,
    ) -> CodeIndexResult<()> {
        let bindings = RollbackQuietIndexRunBindings {
            run: RecordId::new("knowledge_index_runs", index_run_id.to_string()),
            lease: lease_id
                .map(|id| RecordId::new("knowledge_parallel_indexing_lease_queue", id.to_string())),
        };
        let _: Vec<surrealdb::types::Value> = self
            .db
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(ROLLBACK_QUIET_INDEX_RUN_QUERY, bindings)
                        .await
                })
            })
            .await
            .map_err(StorageError::from)
            .map_err(|error| stage_error("start_quiet_run.rollback", "", None, error))?;
        Ok(())
    }

    /// Finish a code-index run with a terminal EventLedger receipt. Routes that
    /// fan out per-file work must call this on both success and failure so a
    /// client timeout or one bad file cannot leave a durable `started` run.
    pub async fn finish_run(
        &self,
        ctx: &CodeIndexContext,
        index_run_id: &str,
        outcome: KnowledgeIndexRunOutcome,
    ) -> CodeIndexResult<()> {
        let (event_type, kind) = match &outcome {
            KnowledgeIndexRunOutcome::Completed { .. } => (
                KernelEventType::KnowledgeIndexRunCompleted,
                "code_index_run_completed",
            ),
            KnowledgeIndexRunOutcome::Failed { .. } => (
                KernelEventType::KnowledgeIndexRunFailed,
                "code_index_run_failed",
            ),
            KnowledgeIndexRunOutcome::Cancelled { .. } => (
                KernelEventType::KnowledgeIndexRunCancelled,
                "code_index_run_cancelled",
            ),
        };
        if let Some(writer) = index_writer() {
            return self
                .finish_run_as_owner(ctx, writer, index_run_id, event_type, kind, &outcome)
                .await
                .map_err(|error| stage_error("finish_run.as_owner", "", None, error));
        }
        let append = async {
            let source_ids = if crate::storage::surreal::current_record_user_scope().is_some() {
                let run = self.db.get_knowledge_index_run(index_run_id).await?;
                let source_ids = run.and_then(|run| run.scope.get("source_ids").cloned());
                Some(source_ids.ok_or(StorageError::Validation("HSK-403-PROTECTED-RESOURCE"))?)
            } else {
                None
            };
            let event = self
                .terminal_receipt_event(ctx, event_type, index_run_id, kind, source_ids)
                .await?;
            Ok::<_, CodeIndexError>(self.db.append_kernel_event(event).await?.event_id)
        };
        let finish_receipt_event_id = append
            .await
            .map_err(|error| stage_error("finish_run.append_terminal_receipt", "", None, error))?;
        self.db
            .finish_knowledge_index_run(
                index_run_id,
                outcome,
                Some(finish_receipt_event_id.as_str()),
            )
            .await
            .map_err(|error| stage_error("finish_run.update_index_run", "", None, error))?;
        Ok(())
    }

    /// Terminalize a run with one bounded retry. A transient connection/lock
    /// failure must not strand the durable run in `started`; the operation is
    /// idempotent through the EventLedger key and the run-state guard.
    pub async fn finish_run_with_retry(
        &self,
        ctx: &CodeIndexContext,
        index_run_id: &str,
        outcome: KnowledgeIndexRunOutcome,
    ) -> CodeIndexResult<()> {
        const TERMINALIZATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let first = match tokio::time::timeout(
            TERMINALIZATION_TIMEOUT,
            self.finish_run(ctx, index_run_id, outcome.clone()),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(CodeIndexError::Kernel(format!(
                "terminalization timed out after {}s",
                TERMINALIZATION_TIMEOUT.as_secs()
            ))),
        };
        match first {
            Ok(()) => Ok(()),
            Err(first_error) => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                tokio::time::timeout(
                    TERMINALIZATION_TIMEOUT,
                    self.finish_run(ctx, index_run_id, outcome),
                )
                .await
                .map_err(|_| {
                    CodeIndexError::Kernel(format!(
                        "terminalization retry timed out after {}s",
                        TERMINALIZATION_TIMEOUT.as_secs()
                    ))
                })?
                .map_err(|retry_error| {
                    CodeIndexError::Kernel(format!(
                        "terminalization failed after retry: {first_error}; {retry_error}"
                    ))
                })
            }
        }
    }

    /// Use one embedded-SurrealDB transaction for the narrow clean-code shape
    /// exercised by large repository indexing. A richer or damaged file is handed
    /// back in `per_file` for the established per-file writer, which keeps its
    /// complete relationship, config, and failure semantics. Such a
    /// file does not take its siblings out of the batch.
    pub(crate) async fn try_index_prepared_batch(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        prepared: &[PreparedCodeNavFile],
        persisted_sources: &[(String, String)],
        index_run_id: &str,
    ) -> CodeIndexResult<PreparedBatchOutcome> {
        if prepared.len() != persisted_sources.len() {
            return Err(CodeIndexError::from(StorageError::Database(
                "prepared files and persisted sources do not match".to_owned(),
            )));
        }
        let size = if index_writer().is_some() {
            INDEX_PORTION_FILES
        } else {
            prepared.len().max(1)
        };
        let mut outcome = PreparedBatchOutcome {
            written: Vec::with_capacity(prepared.len()),
            per_file: Vec::new(),
        };
        let portions = prepared.chunks(size).zip(persisted_sources.chunks(size));
        for (number, (files, sources)) in portions.enumerate() {
            let mut attempt = 1;
            let portion = loop {
                match self
                    .try_index_prepared_batch_once(
                        ctx,
                        workspace_id,
                        number,
                        files,
                        sources,
                        index_run_id,
                    )
                    .await
                {
                    Err(CodeIndexError::Storage(error))
                        if index_batch_may_run_again(attempt, &error) => {}
                    result => break result?,
                }
                index_batch_pause(attempt).await;
                attempt += 1;
            };
            outcome.written.extend(portion.written);
            outcome.per_file.extend(portion.per_file);
        }
        Ok(outcome)
    }

    async fn try_index_prepared_batch_once(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        portion_number: usize,
        prepared: &[PreparedCodeNavFile],
        persisted_sources: &[(String, String)],
        index_run_id: &str,
    ) -> CodeIndexResult<PreparedBatchOutcome> {
        ctx.validate()?;
        if prepared.len() != persisted_sources.len()
            || prepared
                .iter()
                .zip(persisted_sources)
                .any(|(file, (_, relative_path))| &file.relative_path != relative_path)
        {
            return Err(CodeIndexError::from(StorageError::Database(
                "prepared files and persisted sources do not match".to_owned(),
            )));
        }
        let mut per_file = Vec::new();
        // MT-167: every span this batch inserts is newer than this instant.
        let pass_started = surrealdb::types::Datetime::from(chrono::Utc::now());

        let mut receipt_payloads = Vec::with_capacity(prepared.len());
        let mut writes = Vec::with_capacity(prepared.len());
        let mut file_extras = Vec::with_capacity(prepared.len());
        let mut outcomes = Vec::with_capacity(prepared.len());
        for (file, (source_id, relative_path)) in prepared.iter().zip(persisted_sources) {
            let Some(language) = super::parser::detect_code_language(relative_path) else {
                // Neither code nor configuration, a README for example: neither writer indexes it.
                if detect_config_format(relative_path).is_some() {
                    per_file.push((source_id.clone(), relative_path.clone()));
                }
                continue;
            };
            let Ok(text) = std::str::from_utf8(&file.content) else {
                per_file.push((source_id.clone(), relative_path.clone()));
                continue;
            };
            let adapter = CodeParserAdapter::new(language);
            let parser_version = adapter.parser_version();
            let started = Instant::now();
            let tree = match adapter.parse(text) {
                Ok(tree) if !tree.root_has_error => tree,
                _ => {
                    per_file.push((source_id.clone(), relative_path.clone()));
                    continue;
                }
            };
            let symbols = extract_symbols(&tree, text);
            let mut docs = extract_doc_passages(text);
            let operators = extract_operator_strings(&tree, text);
            let operator_string_count = operators.len();
            let relationships = extract_relationships(&tree, text, &symbols);
            let test_mappings = extract_test_mappings(&tree, text, &symbols);
            docs.extend(operators);
            // MT-167: passages, relationships and test mappings are written in this same transaction below.
            let file_key = format!("file:{relative_path}");
            let extras = batch_file_extras(
                language,
                relative_path,
                &file_key,
                &symbols,
                &docs,
                &relationships,
                &test_mappings,
            );
            let Some((extras, relationships_written)) = extras else {
                per_file.push((source_id.clone(), relative_path.clone()));
                continue;
            };

            let budget = CodeIndexBudget::default();
            let perf = PerfSample::measure(
                &budget,
                relative_path,
                text.lines().count(),
                started.elapsed().as_secs_f64() * 1000.0,
            );
            let failure_detail = (!perf.within_budget).then(|| {
                json!({
                    "kind": "code_index_perf_budget_exceeded",
                    "perf_budget": perf_sample_json(&perf, &budget),
                })
            });
            receipt_payloads.push(json!({
                "kind": "code_file_indexed",
                "workspace_id": workspace_id,
                "source_id": source_id,
                "relative_path": relative_path,
                "language": language.as_str(),
                "parser_version": &parser_version,
                "parse_status": KnowledgeCodeParseStatus::Parsed.as_str(),
                "symbols": symbols.len(),
                "doc_passages": docs.len(),
                "operator_strings": operator_string_count,
                "relationships": relationships.len(),
                "content_hash": &file.content_hash,
                "extractor_version": CODE_EXTRACTOR_VERSION,
                "perf_budget": perf_sample_json(&perf, &budget),
            }));

            let edges_indexed = symbols.len() + relationships_written;
            let file_entity_id = new_knowledge_id("KEN");
            let mut symbol_writes = Vec::with_capacity(symbols.len());
            for symbol in &symbols {
                let symbol_key = symbol.entity_key(language, relative_path);
                let relationship_id = derive_knowledge_relationship_id(
                    KnowledgeEdgeType::Contains,
                    KnowledgeEntityKind::File,
                    &file_key,
                    KnowledgeEntityKind::Symbol,
                    &symbol_key,
                );
                let span_id = new_knowledge_id("KSP");
                let symbol_entity_id = new_knowledge_id("KEN");
                let edge_id = new_knowledge_id("KED");
                symbol_writes.push(CleanCodeBatchSymbolWrite {
                    span: RecordId::new("knowledge_spans", span_id.clone()),
                    span_id,
                    symbol_entity: RecordId::new("knowledge_entities", symbol_entity_id.clone()),
                    symbol_entity_id,
                    symbol_key,
                    display_name: symbol.name.clone(),
                    provenance: json!({
                        "extractor": "knowledge_code_index",
                        "extractor_version": CODE_EXTRACTOR_VERSION,
                        "language": language.as_str(),
                        "symbol_kind": symbol.kind.as_str(),
                        "node_kind": symbol.node_kind,
                        "symbol_path": symbol.symbol_path,
                    }),
                    range_start: symbol.start_byte as i64,
                    range_end: symbol.end_byte as i64,
                    line_start: i64::from(symbol.start_line),
                    line_end: i64::from(symbol.end_line),
                    section_path: symbol.symbol_path.clone(),
                    content_sha256: sha256_hex(
                        format!(
                            "{}|{}|{}",
                            symbol.node_kind, symbol.symbol_path, symbol.start_byte
                        )
                        .as_bytes(),
                    ),
                    edge: RecordId::new("knowledge_edges", edge_id.clone()),
                    edge_id,
                    relationship_id,
                });
            }
            let code_file_id = format!("KCF-{}", &sha256_hex(source_id.as_bytes())[..32]);
            writes.push(CleanCodeBatchFileWrite {
                source: RecordId::new("knowledge_sources", source_id.clone()),
                source_id: source_id.clone(),
                receipt: None,
                file_entity: RecordId::new("knowledge_entities", file_entity_id.clone()),
                file_entity_id,
                file_key,
                relative_path: relative_path.clone(),
                language: code_language_to_storage(language).as_str().to_owned(),
                parser_version,
                content_hash: file.content_hash.clone(),
                file_provenance: json!({
                    "extractor": "knowledge_code_index",
                    "extractor_version": CODE_EXTRACTOR_VERSION,
                    "language": language.as_str(),
                }),
                failure_detail,
                code_file: RecordId::new("knowledge_code_files", code_file_id.clone()),
                code_file_id,
                symbols: symbol_writes,
                edges_indexed: edges_indexed as i64,
            });
            file_extras.push(extras);
            outcomes.push(CodeFileIndexOutcome {
                source_id: source_id.clone(),
                relative_path: relative_path.clone(),
                language: Some(language),
                parse_status: KnowledgeCodeParseStatus::Parsed,
                symbols_indexed: symbols.len(),
                edges_indexed,
                doc_passages_indexed: docs.len(),
                config_facts_indexed: 0,
                failed: false,
                failure_reason: None,
                receipt_event_id: String::new(),
            });
        }

        if writes.is_empty() {
            return Ok(PreparedBatchOutcome { written: Vec::new(), per_file });
        }
        let mut identities: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut relationship_ids = BTreeSet::new();
        for (file, extras) in writes.iter().zip(&file_extras) {
            identities
                .entry("file".to_owned())
                .or_default()
                .insert(file.file_key.clone());
            for symbol in &file.symbols {
                identities
                    .entry("symbol".to_owned())
                    .or_default()
                    .insert(symbol.symbol_key.clone());
                relationship_ids.insert(symbol.relationship_id.clone());
            }
            for concept in &extras.concepts {
                identities
                    .entry("concept".to_owned())
                    .or_default()
                    .insert(concept.entity_key.clone());
            }
            relationship_ids.extend(extras.edges.iter().map(|edge| edge.relationship_id.clone()));
        }
        let lookup_started = Instant::now();
        let existing = stored_index_rows(
            self.db.storage(),
            workspace_id,
            identities,
            relationship_ids,
            writes.iter().map(|file| file.source.clone()).collect(),
        )
        .await
        .map_err(|error| {
            stage_error("try_index_prepared_batch.lookup_existing", workspace_id, None, error)
        })?;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            stage = "try_index_prepared_batch.lookup_existing",
            workspace_id,
            index_run_id,
            files = writes.len(),
            stage_elapsed_ms = lookup_started.elapsed().as_millis() as u64,
            "knowledge_code_index_batch_stage_completed"
        );
        let existing_entities = existing
            .entities
            .into_iter()
            .map(|row| ((row.entity_kind, row.entity_key), row.record_id))
            .collect::<HashMap<_, _>>();
        let existing_edges = existing
            .edges
            .into_iter()
            .map(|row| (row.relationship_id, row.record_id))
            .collect::<HashMap<_, _>>();
        let existing_code_files = existing
            .code_files
            .into_iter()
            .map(|row| (row.source_id, row.record_id))
            .collect::<HashMap<_, _>>();
        let scope = crate::storage::surreal::current_record_user_scope();
        let writer = index_writer();
        let mut write_fences = Vec::new();
        let mut owned_resources = Vec::new();
        for file in writes.iter().filter(|_| writer.is_none()) {
            write_fences.extend(index_write_fences(self.db.storage(), &file.source_id).await.map_err(
                |error| stage_error("try_index_prepared_batch.index_write_fences", workspace_id, None, error),
            )?);
            if !existing_code_files.contains_key(&file.source_id) {
                if let Some(resource) = self.db.storage().prepare_owned_index_resource(
                    ResourceKind::KnowledgeCodeFile, &file.code_file_id, &file.source_id,
                ).await.map_err(|error| {
                    #[cfg(test)]
                    eprintln!(
                        "code-index-stage-failure stage=try_index_prepared_batch.prepare_owned_resource error={error}"
                    );
                    #[cfg(not(test))]
                    let _ = error;
                    CodeIndexError::Validation("HSK-403-PROTECTED-RESOURCE".into())
                })? {
                    owned_resources.push(resource);
                }
            }
        }
        for file in &mut writes {
            if let Some(record_id) =
                existing_entities.get(&("file".to_owned(), file.file_key.clone()))
            {
                file.file_entity_id = record_id.clone();
                file.file_entity = RecordId::new("knowledge_entities", record_id.clone());
            }
            if let Some(record_id) = existing_code_files.get(&file.source_id) {
                file.code_file_id = record_id.clone();
                file.code_file = RecordId::new("knowledge_code_files", record_id.clone());
            }
            for symbol in &mut file.symbols {
                if let Some(record_id) =
                    existing_entities.get(&("symbol".to_owned(), symbol.symbol_key.clone()))
                {
                    symbol.symbol_entity_id = record_id.clone();
                    symbol.symbol_entity = RecordId::new("knowledge_entities", record_id.clone());
                }
                if let Some(record_id) = existing_edges.get(&symbol.relationship_id) {
                    symbol.edge_id = record_id.clone();
                    symbol.edge = RecordId::new("knowledge_edges", record_id.clone());
                }
            }
        }

        let mut builder = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            KernelEventType::KnowledgeValidationRecorded,
            ctx.actor.clone(),
        )
        .aggregate("knowledge_code_index_run", index_run_id)
        .idempotency_key(format!("knowledge-code-index-batch:{index_run_id}:{portion_number}"))
        .source_component("knowledge_code_index")
        .payload(scoped_index_payload(self.db.storage(), json!({
            "kind": "code_files_indexed_batch",
            "workspace_id": workspace_id,
            "index_run_id": index_run_id,
            "file_count": writes.len(),
            "files": receipt_payloads,
        })).await.map_err(|error| {
            stage_error("try_index_prepared_batch.scoped_payload", workspace_id, None, error)
        })?);
        if let Some(correlation_id) = &ctx.correlation_id {
            builder = builder.correlation_id(correlation_id.clone());
        }
        let ledger_started = Instant::now();
        let event = builder.build().map_err(|error| {
            stage_error("try_index_prepared_batch.build_receipt", workspace_id, None, CodeIndexError::Kernel(error.to_string()))
        })?;
        let (stored_event, mut event) = if scope.is_some() {
            let (stored, write) = prepare_event(event).map_err(|error| {
                stage_error("try_index_prepared_batch.prepare_receipt", workspace_id, None, error)
            })?;
            (stored, Some(write))
        } else {
            (append(self.db.storage(), event).await.map_err(|error| {
                stage_error("try_index_prepared_batch.append_receipt", workspace_id, None, error)
            })?, None)
        };
        tracing::info!(
            target: "handshake_core::code_nav_index",
            stage = "try_index_prepared_batch.event_ledger",
            workspace_id,
            index_run_id,
            files = writes.len(),
            stage_elapsed_ms = ledger_started.elapsed().as_millis() as u64,
            "knowledge_code_index_batch_stage_completed"
        );
        let stored_event_id = stored_event.event_id;
        let stored_event = RecordId::new("kernel_event_ledger", stored_event_id.clone());
        for (write, outcome) in writes.iter_mut().zip(outcomes.iter_mut()) {
            write.receipt = Some(stored_event.clone());
            outcome.receipt_event_id = stored_event_id.clone();
        }

        let workspace = RecordId::new("workspaces", workspace_id.to_owned());
        let index_run = RecordId::new("knowledge_index_runs", index_run_id.to_owned());
        let entity_count = writes.iter().map(|file| 1usize + file.symbols.len()).sum();
        let symbol_count = writes.iter().map(|file| file.symbols.len()).sum();
        let mut entities = Vec::with_capacity(entity_count);
        let mut spans = Vec::with_capacity(symbol_count);
        let mut entity_spans = Vec::with_capacity(symbol_count);
        let mut edges = Vec::with_capacity(symbol_count);
        let mut edge_spans = Vec::with_capacity(symbol_count);
        let mut code_files = Vec::with_capacity(writes.len());
        let mut sources = Vec::with_capacity(writes.len());
        // MT-167: natural identity -> record id for every entity this batch writes, so
        // passage and relationship edges resolve exactly like the per-file upserts.
        let mut entity_records: HashMap<(String, String), RecordId> = HashMap::new();
        let mut concept_rows: HashMap<(String, String), usize> = HashMap::new();
        let mut edge_rows: HashMap<String, RecordId> = HashMap::new();
        let mut evidence_scopes = Vec::new();
        for (file, extras) in writes.into_iter().zip(file_extras) {
            let receipt = file.receipt.ok_or_else(|| {
                CodeIndexError::from(StorageError::Database(
                    "clean code batch is missing its EventLedger receipt".to_owned(),
                ))
            })?;
            let (spans_mark, entity_spans_mark, edge_spans_mark) =
                (spans.len(), entity_spans.len(), edge_spans.len());
            entity_records
                .entry(("file".to_owned(), file.file_key.clone()))
                .or_insert_with(|| file.file_entity.clone());
            for symbol in &file.symbols {
                entity_records
                    .entry(("symbol".to_owned(), symbol.symbol_key.clone()))
                    .or_insert_with(|| symbol.symbol_entity.clone());
            }
            entities.push(CleanCodeEntityRow {
                id: file.file_entity.clone(),
                entity_id: file.file_entity_id,
                workspace_id: workspace.clone(),
                entity_kind: "file".to_owned(),
                entity_key: file.file_key,
                display_name: file.relative_path,
                detection_provenance: file.file_provenance,
                lifecycle_state: "active".to_owned(),
                primary_source_id: Some(file.source.clone()),
                first_detected_in_run: index_run.clone(),
                last_detected_in_run: index_run.clone(),
            });
            let symbols_indexed = file.symbols.len() as i64;
            for symbol in file.symbols {
                entities.push(CleanCodeEntityRow {
                    id: symbol.symbol_entity.clone(),
                    entity_id: symbol.symbol_entity_id,
                    workspace_id: workspace.clone(),
                    entity_kind: "symbol".to_owned(),
                    entity_key: symbol.symbol_key,
                    display_name: symbol.display_name,
                    detection_provenance: symbol.provenance,
                    lifecycle_state: "active".to_owned(),
                    primary_source_id: Some(file.source.clone()),
                    first_detected_in_run: index_run.clone(),
                    last_detected_in_run: index_run.clone(),
                });
                spans.push(CleanCodeSpanRow {
                    id: symbol.span.clone(),
                    span_id: symbol.span_id,
                    source_id: file.source.clone(),
                    span_kind: "ast".to_owned(),
                    range_start: symbol.range_start,
                    range_end: symbol.range_end,
                    line_start: symbol.line_start,
                    line_end: symbol.line_end,
                    section_path: Some(symbol.section_path),
                    content_sha256: symbol.content_sha256,
                    parser_version: file.parser_version.clone(),
                    extraction_receipt_event_id: receipt.clone(),
                    index_run_id: index_run.clone(),
                    display_snippet: "symbol definition".to_owned(),
                });
                entity_spans.push(CleanCodeEntitySpanRow {
                    entity_id: symbol.symbol_entity.clone(),
                    span_id: symbol.span.clone(),
                    detected_in_run: index_run.clone(),
                });
                edges.push(CleanCodeEdgeRow {
                    id: symbol.edge.clone(),
                    edge_id: symbol.edge_id,
                    workspace_id: workspace.clone(),
                    relationship_id: symbol.relationship_id,
                    edge_type: "contains".to_owned(),
                    source_entity_id: file.file_entity.clone(),
                    target_entity_id: symbol.symbol_entity,
                    extractor_version: CODE_EXTRACTOR_VERSION.to_owned(),
                    lifecycle_state: "active".to_owned(),
                    confidence: 1.0,
                    created_in_run: index_run.clone(),
                    last_seen_in_run: index_run.clone(),
                });
                edge_spans.push(CleanCodeEdgeSpanRow {
                    edge_id: symbol.edge,
                    span_id: symbol.span,
                    recorded_in_run: index_run.clone(),
                });
            }
            // MT-167: concept entities (last write wins for display name, provenance and
            // primary source, like upsert_knowledge_entity's UPDATE branch).
            for concept in extras.concepts {
                let identity = ("concept".to_owned(), concept.entity_key.clone());
                let primary_source_id = concept.owned_by_file.then(|| file.source.clone());
                if let Some(&row) = concept_rows.get(&identity) {
                    let existing_row = &mut entities[row];
                    existing_row.display_name = concept.display_name;
                    existing_row.detection_provenance = concept.provenance;
                    existing_row.primary_source_id = primary_source_id;
                    continue;
                }
                let entity_id = existing_entities
                    .get(&identity)
                    .cloned()
                    .unwrap_or_else(|| new_knowledge_id("KEN"));
                let record = RecordId::new("knowledge_entities", entity_id.clone());
                entity_records.insert(identity.clone(), record.clone());
                concept_rows.insert(identity, entities.len());
                entities.push(CleanCodeEntityRow {
                    id: record,
                    entity_id,
                    workspace_id: workspace.clone(),
                    entity_kind: "concept".to_owned(),
                    entity_key: concept.entity_key,
                    display_name: concept.display_name,
                    detection_provenance: concept.provenance,
                    lifecycle_state: "active".to_owned(),
                    primary_source_id,
                    first_detected_in_run: index_run.clone(),
                    last_detected_in_run: index_run.clone(),
                });
            }
            for span in extras.spans {
                spans.push(CleanCodeSpanRow {
                    id: RecordId::new("knowledge_spans", span.span_id.clone()),
                    span_id: span.span_id,
                    source_id: file.source.clone(),
                    span_kind: span.span_kind.as_str().to_owned(),
                    range_start: span.range_start,
                    range_end: span.range_end,
                    line_start: span.line_start,
                    line_end: span.line_end,
                    section_path: span.section_path,
                    content_sha256: span.content_sha256,
                    parser_version: file.parser_version.clone(),
                    extraction_receipt_event_id: receipt.clone(),
                    index_run_id: index_run.clone(),
                    display_snippet: span.display_snippet,
                });
            }
            for (entity_key, span_id) in extras.entity_spans {
                entity_spans.push(CleanCodeEntitySpanRow {
                    entity_id: batch_entity_record(
                        &entity_records,
                        KnowledgeEntityKind::Concept,
                        &entity_key,
                    )?,
                    span_id: RecordId::new("knowledge_spans", span_id),
                    detected_in_run: index_run.clone(),
                });
            }
            for edge in extras.edges {
                let edge_record = match edge_rows.get(&edge.relationship_id) {
                    Some(record) => record.clone(),
                    None => {
                        let edge_id = existing_edges
                            .get(&edge.relationship_id)
                            .cloned()
                            .unwrap_or_else(|| new_knowledge_id("KED"));
                        let record = RecordId::new("knowledge_edges", edge_id.clone());
                        edges.push(CleanCodeEdgeRow {
                            id: record.clone(),
                            edge_id,
                            workspace_id: workspace.clone(),
                            relationship_id: edge.relationship_id.clone(),
                            edge_type: edge.edge_type.as_str().to_owned(),
                            source_entity_id: batch_entity_record(
                                &entity_records,
                                edge.source.0,
                                &edge.source.1,
                            )?,
                            target_entity_id: batch_entity_record(
                                &entity_records,
                                edge.target.0,
                                &edge.target.1,
                            )?,
                            extractor_version: CODE_EXTRACTOR_VERSION.to_owned(),
                            lifecycle_state: "active".to_owned(),
                            confidence: edge.confidence,
                            created_in_run: index_run.clone(),
                            last_seen_in_run: index_run.clone(),
                        });
                        edge_rows.insert(edge.relationship_id, record.clone());
                        record
                    }
                };
                edge_spans.push(CleanCodeEdgeSpanRow {
                    edge_id: edge_record,
                    span_id: RecordId::new("knowledge_spans", edge.span_id),
                    recorded_in_run: index_run.clone(),
                });
            }
            // MT-167: everything this file's rows link in this pass forms its evidence
            // scope; older links of those entities/edges on this source are replaced.
            let mut evidence_scope = SourceEvidenceScope {
                source_id: file.source.clone(),
                entities: Vec::new(),
                edges: Vec::new(),
                spans: spans[spans_mark..]
                    .iter()
                    .map(|row| row.id.clone())
                    .collect(),
                pass_started: pass_started.clone(),
            };
            for link in &entity_spans[entity_spans_mark..] {
                if !evidence_scope.entities.contains(&link.entity_id) {
                    evidence_scope.entities.push(link.entity_id.clone());
                }
            }
            for link in &edge_spans[edge_spans_mark..] {
                if !evidence_scope.edges.contains(&link.edge_id) {
                    evidence_scope.edges.push(link.edge_id.clone());
                }
            }
            evidence_scopes.push(evidence_scope);
            code_files.push(CleanCodeFileRow {
                created_in_session_id: scope.as_ref().map(|scope| RecordId::new("authenticated_sessions", scope.session_id.clone())),
                id: file.code_file,
                code_file_id: file.code_file_id,
                workspace_id: workspace.clone(),
                source_id: file.source.clone(),
                file_entity_id: file.file_entity,
                language: file.language,
                indexed_content_hash: file.content_hash,
                parser_version: file.parser_version,
                parse_status: "parsed".to_owned(),
                stale: false,
                symbols_indexed,
                edges_indexed: file.edges_indexed,
                failure_detail: file.failure_detail,
                last_indexed_in_run: index_run.clone(),
                last_index_receipt_event_id: if scope.is_some() && writer.is_none() { None } else { Some(receipt) },
            });
            sources.push(file.source);
        }
        let projection_started = Instant::now();
        let written = if let Some(writer) = writer {
            let stored_entities: HashSet<RecordId> = existing_entities
                .values()
                .map(|id| RecordId::new("knowledge_entities", id.clone()))
                .collect();
            let stored_edges: HashSet<RecordId> = existing_edges
                .values()
                .map(|id| RecordId::new("knowledge_edges", id.clone()))
                .collect();
            let stored_code_files: HashSet<RecordId> = existing_code_files
                .values()
                .map(|id| RecordId::new("knowledge_code_files", id.clone()))
                .collect();
            let portion = IndexPortion {
                workspace_id: Some(workspace_id.to_owned()),
                run: Some(index_run),
                sources: checked_sources(outcomes.iter().map(|file| file.source_id.clone())),
                entities: entities
                    .iter()
                    .map(|row| PortionEntity {
                        id: row.id.clone(),
                        kind: row.entity_kind.clone(),
                        key: row.entity_key.clone(),
                        primary_source: row.primary_source_id.clone(),
                        stored: stored_entities.contains(&row.id),
                    })
                    .collect(),
                edges: edges
                    .iter()
                    .map(|row| PortionEdge {
                        id: row.id.clone(),
                        relationship_id: row.relationship_id.clone(),
                        source: row.source_entity_id.clone(),
                        target: row.target_entity_id.clone(),
                        stored: stored_edges.contains(&row.id),
                    })
                    .collect(),
                spans: spans
                    .iter()
                    .map(|row| (row.id.clone(), row.source_id.clone()))
                    .collect(),
                entity_links: entity_spans
                    .iter()
                    .map(|row| (row.entity_id.clone(), row.span_id.clone()))
                    .collect(),
                edge_links: edge_spans
                    .iter()
                    .map(|row| (row.edge_id.clone(), row.span_id.clone()))
                    .collect(),
                code_files: code_files
                    .iter()
                    .map(|row| PortionCodeFile {
                        id: row.id.clone(),
                        source: row.source_id.clone(),
                        stored: stored_code_files.contains(&row.id),
                    })
                    .collect(),
                event: event.take(),
                ..IndexPortion::default()
            };
            let (stored_entities, new_entities) = entities
                .into_iter()
                .partition(|row| stored_entities.contains(&row.id));
            let (stored_edges, new_edges) = edges
                .into_iter()
                .partition(|row| stored_edges.contains(&row.id));
            let (stored_code_files, new_code_files) = code_files
                .into_iter()
                .partition(|row| stored_code_files.contains(&row.id));
            let bindings = CodePortionBindings {
                new_entities,
                stored_entities,
                new_code_files,
                stored_code_files,
                spans,
                evidence_scopes,
                entity_spans,
                new_edges,
                stored_edges,
                edge_spans,
                sources,
                receipt: stored_event,
            };
            write_index_portion(self.db.storage(), writer, portion, WRITE_CODE_PORTION, bindings)
                .await
        } else {
            let bindings = CleanCodeBatchBindings {
                owned_resources,
                events: event.into_iter().map(LedgerBulkInsert::from).collect(),
                write_fences,
                entities,
                spans,
                entity_spans,
                edges,
                edge_spans,
                code_files,
                sources,
                receipt: stored_event,
                evidence_scopes,
            };
            self.db
                .storage()
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .query_values::<surrealdb::types::Value, _>(PERSIST_CLEAN_CODE_BATCH, bindings)
                            .await
                    })
                })
                .await
                .map(|_| ())
                .map_err(StorageError::from)
        };
        written.map_err(|error| {
            stage_error("try_index_prepared_batch.projection", workspace_id, None, error)
        })?;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            stage = "try_index_prepared_batch.projection",
            workspace_id,
            index_run_id,
            files = outcomes.len(),
            stage_elapsed_ms = projection_started.elapsed().as_millis() as u64,
            "knowledge_code_index_batch_stage_completed"
        );
        Ok(PreparedBatchOutcome { written: outcomes, per_file })
    }

    async fn build_receipt_event(
        &self,
        ctx: &CodeIndexContext,
        event_type: KernelEventType,
        aggregate_type: &str,
        aggregate_id: &str,
        payload: Value,
    ) -> CodeIndexResult<NewKernelEvent> {
        let payload = scoped_index_payload(self.db.storage(), payload).await?;
        let mut builder = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            event_type,
            ctx.actor.clone(),
        )
        .aggregate(aggregate_type, aggregate_id)
        .source_component("knowledge_code_index")
        .payload(payload);
        if let Some(correlation_id) = &ctx.correlation_id {
            builder = builder.correlation_id(correlation_id.clone());
        }
        builder
            .build()
            .map_err(|err| CodeIndexError::Kernel(err.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_quiet_run(
        &self,
        ctx: &CodeIndexContext,
        swarm_state: &ParallelSwarmStateRecoveryStore,
        lane: AgentLaneIdentity,
        wp_id: &str,
        mt_id: &str,
        workspace_id: &str,
        root_id: Option<&str>,
        priority: i32,
        ttl_seconds: i64,
    ) -> CodeIndexResult<QuietCodeIndexRun> {
        ctx.validate()?;
        let source_root_id = root_id.unwrap_or(workspace_id).to_string();
        let scope = ClaimScope::IndexRun {
            workspace_id: workspace_id.to_string(),
            source_root_id,
        };
        if !lane
            .capabilities()
            .contains(&AgentCapability::WriteLocalIndex)
        {
            return Err(CodeIndexError::Validation(format!(
                "quiet indexing lane {} lacks required capability {:?}",
                lane.lane_id,
                AgentCapability::WriteLocalIndex
            )));
        }
        swarm_state
            .reclaim_orphaned_indexing_leases()
            .await
            .map_err(|err| {
                CodeIndexError::Validation(format!("quiet indexing lease preflight failed: {err}"))
            })?;
        let index_run_id = self.start_run(ctx, workspace_id, root_id).await?;
        let lease_request = IndexingLeaseRequest {
            workspace_id: workspace_id.to_string(),
            wp_id: wp_id.to_string(),
            mt_id: mt_id.to_string(),
            scope,
            lane: lane.clone(),
            session_id: ctx.session_run_id.clone(),
            index_run_id: index_run_id.clone(),
            priority,
            ttl_seconds,
            quiet_policy: QuietBackgroundPolicy::quiet_for(QuietBackgroundWorkKind::Indexing),
        };
        let quiet_request = QuietBackgroundWorkRequest {
            lane: lane.clone(),
            workspace_id: workspace_id.to_string(),
            wp_id: wp_id.to_string(),
            mt_id: mt_id.to_string(),
            work_kind: QuietBackgroundWorkKind::Indexing,
            subject_id: index_run_id.clone(),
            session_id: ctx.session_run_id.clone(),
            policy: QuietBackgroundPolicy::quiet_for(QuietBackgroundWorkKind::Indexing),
            evidence_ref: format!("knowledge-index-run://{index_run_id}"),
        };
        let indexing_lease = match swarm_state.try_acquire_indexing_lease(lease_request).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                self.rollback_quiet_run_start(&index_run_id, None).await?;
                return Err(CodeIndexError::Validation(format!(
                    "quiet indexing run {index_run_id} did not acquire index lease"
                )));
            }
            Err(error) => {
                self.rollback_quiet_run_start(&index_run_id, None).await?;
                return Err(CodeIndexError::Validation(format!(
                    "quiet indexing lease failed: {error}"
                )));
            }
        };
        let quiet_receipt = match swarm_state
            .record_quiet_background_work(quiet_request)
            .await
        {
            Ok(record) => record,
            Err(error) => {
                self.rollback_quiet_run_start(&index_run_id, Some(&indexing_lease.lease_id))
                    .await?;
                return Err(CodeIndexError::Validation(format!(
                    "quiet indexing receipt failed: {error}"
                )));
            }
        };
        Ok(QuietCodeIndexRun {
            index_run_id,
            indexing_lease,
            quiet_receipt,
        })
    }

    /// Index one code file's content. The source MUST already be registered as
    /// a `KnowledgeSource` (the ingestion group does this); the caller passes
    /// its `source_id`, the repo-relative path, and the exact file text.
    ///
    /// MT-108: a parse failure is captured (typed receipt + `failed` status)
    /// and returned in the outcome, never propagated as an error that would
    /// abort a directory run.
    pub async fn index_code_source(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        source_id: &str,
        relative_path: &str,
        text: &str,
        index_run_id: Option<&str>,
    ) -> CodeIndexResult<CodeFileIndexOutcome> {
        ctx.validate()?;

        // Route: code file -> AST extraction; config file -> config facts.
        if let Some(language) = super::parser::detect_code_language(relative_path) {
            self.index_code_file(
                ctx,
                workspace_id,
                source_id,
                relative_path,
                text,
                language,
                index_run_id,
            )
            .await
        } else if let Some(format) = detect_config_format(relative_path) {
            self.index_config_file(
                ctx,
                workspace_id,
                source_id,
                relative_path,
                text,
                format,
                index_run_id,
            )
            .await
        } else {
            Err(CodeIndexError::Validation(format!(
                "path '{relative_path}' is neither a recognised code nor config file"
            )))
        }
    }

    /// The code-file (AST) indexing path.
    #[allow(clippy::too_many_arguments)]
    async fn index_code_file(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        source_id: &str,
        relative_path: &str,
        text: &str,
        language: CodeLanguage,
        index_run_id: Option<&str>,
    ) -> CodeIndexResult<CodeFileIndexOutcome> {
        let content_hash = sha256_hex(text.as_bytes());
        let adapter = CodeParserAdapter::new(language);
        let parser_version = adapter.parser_version();
        let perf_started = Instant::now();

        // MT-108: a genuine parse failure (grammar init / no tree) OR a caught
        // tree-sitter FFI panic is captured here. `adapter.parse` wraps the FFI
        // in `catch_unwind` and returns a typed `Parse` error for a panic, so a
        // hostile file degrades to one failed file, never a dead run. A panic is
        // classified PANIC; any other parse failure is PARSE_ERROR.
        let tree = match adapter.parse(text) {
            Ok(tree) => tree,
            Err(err) => {
                let reason = err.to_string();
                let reason_class = if reason.contains("panicked") {
                    KnowledgeCodeRepairReason::Panic
                } else {
                    KnowledgeCodeRepairReason::ParseError
                };
                return self
                    .record_parse_failure(
                        ctx,
                        workspace_id,
                        source_id,
                        relative_path,
                        Some(language),
                        &content_hash,
                        &parser_version,
                        index_run_id,
                        &reason,
                        reason_class,
                    )
                    .await;
            }
        };

        let symbols = extract_symbols(&tree, text);
        // Doc/TODO/safety passages (line scanner) + operator-facing strings (AST
        // walk of output sinks). MT-103: operator strings are a DISTINCT passage
        // kind (`operator_string`) written as their own concept entity, never
        // merged with doc-comment or marker passages.
        let mut doc_passages = extract_doc_passages(text);
        let operator_strings = extract_operator_strings(&tree, text);
        let operator_string_count = operator_strings.len();
        doc_passages.extend(operator_strings);
        let relationships = extract_relationships(&tree, text, &symbols);
        let test_mappings = extract_test_mappings(&tree, text, &symbols);
        let perf_budget = CodeIndexBudget::default();
        let perf_sample = PerfSample::measure(
            &perf_budget,
            relative_path,
            text.lines().count(),
            perf_started.elapsed().as_secs_f64() * 1000.0,
        );
        let perf_budget_json = perf_sample_json(&perf_sample, &perf_budget);

        // A tree with syntax errors that still yielded symbols => partial.
        let parse_status = if tree.root_has_error {
            KnowledgeCodeParseStatus::Partial
        } else {
            KnowledgeCodeParseStatus::Parsed
        };

        // MT-167: the pass starts before its first span is created.
        let mut pass_evidence = PassEvidence::start();
        // Receipt first (FK target for spans).
        let receipt_event_id = self
            .append_receipt_event(
                ctx,
                KernelEventType::KnowledgeValidationRecorded,
                "knowledge_code_index_file",
                source_id,
                json!({
                    "kind": "code_file_indexed",
                    "workspace_id": workspace_id,
                    "source_id": source_id,
                    "relative_path": relative_path,
                    "language": language.as_str(),
                    "parser_version": parser_version,
                    "parse_status": parse_status.as_str(),
                    "symbols": symbols.len(),
                    "doc_passages": doc_passages.len(),
                    "operator_strings": operator_string_count,
                    "relationships": relationships.len(),
                    "content_hash": content_hash,
                    "extractor_version": CODE_EXTRACTOR_VERSION,
                    "perf_budget": perf_budget_json,
                }),
            )
            .await
            .map_err(|error| {
                stage_error(
                    "index_code_file.append_file_receipt",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;

        // The file entity (kind `file`).
        let file_entity = self
            .db
            .upsert_knowledge_entity(NewKnowledgeEntity {
                workspace_id: workspace_id.to_string(),
                entity_kind: KnowledgeEntityKind::File,
                entity_key: format!("file:{relative_path}"),
                display_name: relative_path.to_string(),
                detection_provenance: json!({
                    "extractor": "knowledge_code_index",
                    "extractor_version": CODE_EXTRACTOR_VERSION,
                    "language": language.as_str(),
                }),
                primary_source_id: Some(source_id.to_string()),
                detected_in_run: index_run_id.map(|s| s.to_string()),
                evidence_span_ids: Vec::new(),
            })
            .await
            .map_err(|error| {
                stage_error(
                    "index_code_file.upsert_file_entity",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;

        // Symbols: span + entity + contains edge each. Map symbol_path ->
        // (entity_id, span_id) so relationship resolution can wire edges.
        let mut symbol_index: HashMap<String, ResolvedSymbol> = HashMap::new();
        let mut test_symbol_index: HashMap<SymbolIdentityKey, ResolvedSymbol> = HashMap::new();
        for symbol in &symbols {
            let resolved = self
                .write_symbol(
                    ctx,
                    workspace_id,
                    source_id,
                    relative_path,
                    language,
                    &parser_version,
                    &receipt_event_id,
                    index_run_id,
                    symbol,
                )
                .await
                .map_err(|error| {
                    stage_error(
                        "index_code_file.write_symbol",
                        workspace_id,
                        Some(source_id),
                        error,
                    )
                })?;
            // contains edge: file -> symbol (evidence = the symbol span).
            let contains_edge = self
                .db
                .upsert_knowledge_edge(NewKnowledgeEdge {
                    workspace_id: workspace_id.to_string(),
                    edge_type: KnowledgeEdgeType::Contains,
                    source_entity_id: file_entity.entity_id.clone(),
                    target_entity_id: resolved.entity_id.clone(),
                    extractor_version: CODE_EXTRACTOR_VERSION.to_string(),
                    confidence: 1.0,
                    detected_in_run: index_run_id.map(|s| s.to_string()),
                    evidence_span_ids: vec![resolved.span_id.clone()],
                })
                .await
                .map_err(|error| {
                    stage_error(
                        "index_code_file.upsert_contains_edge",
                        workspace_id,
                        Some(source_id),
                        error,
                    )
                })?;
            pass_evidence.link_entity(&resolved.entity_id, &resolved.span_id);
            pass_evidence.link_edge(&contains_edge.edge_id, &resolved.span_id);
            if symbol.kind == SymbolKind::Test {
                test_symbol_index.insert(symbol_identity_key(symbol), resolved.clone());
            }
            symbol_index
                .entry(symbol.symbol_path.clone())
                .or_insert(resolved);
        }

        // Doc/TODO passages: text span + concept entity, documents edge to the
        // file. Then resolve documents edges onto enclosing symbols when a
        // passage immediately precedes one (best-effort; file-level otherwise).
        let mut doc_passages_indexed = 0usize;
        for passage in &doc_passages {
            let span = self
                .db
                .create_knowledge_span(NewKnowledgeSpan {
                    source_id: source_id.to_string(),
                    span_kind: KnowledgeSpanKind::Text,
                    range_start: passage.byte_start as i64,
                    range_end: passage.byte_end as i64,
                    line_start: Some(passage.start_line as i32),
                    line_end: Some(passage.end_line as i32),
                    section_path: passage.marker.clone(),
                    content_sha256: sha256_hex(passage.text.as_bytes()),
                    parser_version: parser_version.clone(),
                    extraction_receipt_event_id: Some(receipt_event_id.clone()),
                    index_run_id: index_run_id.map(|s| s.to_string()),
                    display_snippet: Some(truncate_snippet(&passage.text)),
                })
                .await?;
            let entity = self
                .db
                .upsert_knowledge_entity(NewKnowledgeEntity {
                    workspace_id: workspace_id.to_string(),
                    entity_kind: KnowledgeEntityKind::Concept,
                    entity_key: passage.entity_key(relative_path),
                    display_name: truncate_snippet(&passage.text),
                    detection_provenance: json!({
                        "extractor": "knowledge_code_index",
                        "extractor_version": CODE_EXTRACTOR_VERSION,
                        "passage_kind": passage.kind.as_str(),
                        "marker": passage.marker,
                    }),
                    primary_source_id: Some(source_id.to_string()),
                    detected_in_run: index_run_id.map(|s| s.to_string()),
                    evidence_span_ids: vec![span.span_id.clone()],
                })
                .await?;
            pass_evidence.link_entity(&entity.entity_id, &span.span_id);
            // documents edge: passage -> file (or enclosing symbol).
            let target = symbols
                .iter()
                .find(|s| s.start_line == passage.end_line + 1)
                .and_then(|s| symbol_index.get(&s.symbol_path))
                .map(|r| r.entity_id.clone())
                .unwrap_or_else(|| file_entity.entity_id.clone());
            // Only doc comments produce `documents` edges; TODO/SAFETY markers
            // remain searchable concept entities (claims) without a documents
            // edge, matching their non-API nature.
            if passage.kind == DocPassageKind::DocComment {
                let documents_edge = self
                    .db
                    .upsert_knowledge_edge(NewKnowledgeEdge {
                        workspace_id: workspace_id.to_string(),
                        edge_type: KnowledgeEdgeType::Documents,
                        source_entity_id: entity.entity_id.clone(),
                        target_entity_id: target,
                        extractor_version: CODE_EXTRACTOR_VERSION.to_string(),
                        confidence: 0.8,
                        detected_in_run: index_run_id.map(|s| s.to_string()),
                        evidence_span_ids: vec![span.span_id.clone()],
                    })
                    .await?;
                pass_evidence.link_edge(&documents_edge.edge_id, &span.span_id);
            }
            doc_passages_indexed += 1;
        }

        // Relationship edges (calls/imports/implements) resolved against the
        // workspace symbol entities.
        let mut edges_indexed = symbols.len(); // contains edges
        edges_indexed += self
            .write_relationships(
                ctx,
                workspace_id,
                source_id,
                &parser_version,
                &receipt_event_id,
                index_run_id,
                &relationships,
                &symbol_index,
                &file_entity.entity_id,
                &mut pass_evidence,
            )
            .await?;

        // Test mappings -> validates edges (test symbol -> tested symbol).
        edges_indexed += self
            .write_test_mappings(
                workspace_id,
                source_id,
                &parser_version,
                &receipt_event_id,
                index_run_id,
                &test_mappings,
                &symbol_index,
                &test_symbol_index,
                &mut pass_evidence,
            )
            .await?;

        // MT-167: replace this source's older evidence links of everything this pass
        // re-asserted, so re-indexing unchanged content does not add a link per pass.
        self.replace_source_evidence(pass_evidence.into_scope(source_id))
            .await
            .map_err(|error| {
                stage_error(
                    "index_code_file.replace_source_evidence",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;

        // Per-source rollup + per-code-file index state.
        self.db
            .record_knowledge_source_index_receipt(
                source_id,
                KnowledgeParserStatus::Parsed,
                KnowledgeExtractionStatus::Extracted,
                &receipt_event_id,
            )
            .await
            .map_err(|error| {
                stage_error(
                    "index_code_file.record_source_receipt",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;
        self.persist_code_file_state(UpsertKnowledgeCodeFile {
            workspace_id: workspace_id.to_string(),
            source_id: source_id.to_string(),
            file_entity_id: Some(file_entity.entity_id.clone()),
            language: code_language_to_storage(language),
            indexed_content_hash: content_hash,
            parser_version,
            parse_status,
            symbols_indexed: symbols.len() as i32,
            edges_indexed: edges_indexed as i32,
            failure_detail: if perf_sample.within_budget {
                None
            } else {
                Some(json!({
                    "kind": "code_index_perf_budget_exceeded",
                    "perf_budget": perf_sample_json(&perf_sample, &perf_budget),
                }))
            },
            last_indexed_in_run: index_run_id.map(|s| s.to_string()),
            last_index_receipt_event_id: Some(receipt_event_id.clone()),
        })
        .await
        .map_err(|error| {
            stage_error(
                "index_code_file.persist_code_file_state",
                workspace_id,
                Some(source_id),
                error,
            )
        })?;

        Ok(CodeFileIndexOutcome {
            source_id: source_id.to_string(),
            relative_path: relative_path.to_string(),
            language: Some(language),
            parse_status,
            symbols_indexed: symbols.len(),
            edges_indexed,
            doc_passages_indexed,
            config_facts_indexed: 0,
            failed: false,
            failure_reason: None,
            receipt_event_id,
        })
    }

    /// Write one symbol's span + entity. Returns the resolved ids.
    #[allow(clippy::too_many_arguments)]
    async fn write_symbol(
        &self,
        _ctx: &CodeIndexContext,
        workspace_id: &str,
        source_id: &str,
        relative_path: &str,
        language: CodeLanguage,
        parser_version: &str,
        receipt_event_id: &str,
        index_run_id: Option<&str>,
        symbol: &ExtractedSymbol,
    ) -> CodeIndexResult<ResolvedSymbol> {
        let snippet = "symbol definition";
        let span = self
            .db
            .create_knowledge_span(NewKnowledgeSpan {
                source_id: source_id.to_string(),
                span_kind: KnowledgeSpanKind::Ast,
                range_start: symbol.start_byte as i64,
                range_end: symbol.end_byte as i64,
                line_start: Some(symbol.start_line as i32),
                line_end: Some(symbol.end_line as i32),
                section_path: Some(symbol.symbol_path.clone()),
                content_sha256: sha256_hex(
                    format!(
                        "{}|{}|{}",
                        symbol.node_kind, symbol.symbol_path, symbol.start_byte
                    )
                    .as_bytes(),
                ),
                parser_version: parser_version.to_string(),
                extraction_receipt_event_id: Some(receipt_event_id.to_string()),
                index_run_id: index_run_id.map(|s| s.to_string()),
                display_snippet: Some(snippet.to_string()),
            })
            .await
            .map_err(|error| {
                stage_error(
                    "write_symbol.create_span",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;

        let entity = self
            .db
            .upsert_knowledge_entity(NewKnowledgeEntity {
                workspace_id: workspace_id.to_string(),
                entity_kind: KnowledgeEntityKind::Symbol,
                entity_key: symbol.entity_key(language, relative_path),
                display_name: symbol.name.clone(),
                detection_provenance: json!({
                    "extractor": "knowledge_code_index",
                    "extractor_version": CODE_EXTRACTOR_VERSION,
                    "language": language.as_str(),
                    "symbol_kind": symbol.kind.as_str(),
                    "node_kind": symbol.node_kind,
                    "symbol_path": symbol.symbol_path,
                }),
                primary_source_id: Some(source_id.to_string()),
                detected_in_run: index_run_id.map(|s| s.to_string()),
                evidence_span_ids: vec![span.span_id.clone()],
            })
            .await
            .map_err(|error| {
                stage_error(
                    "write_symbol.upsert_entity",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;
        self.db
            .replace_knowledge_entity_spans_for_source_kind(
                &entity.entity_id,
                source_id,
                KnowledgeSpanKind::Ast,
                std::slice::from_ref(&span.span_id),
                index_run_id,
            )
            .await
            .map_err(|error| {
                stage_error(
                    "write_symbol.replace_entity_spans",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;

        Ok(ResolvedSymbol {
            entity_id: entity.entity_id,
            span_id: span.span_id,
            symbol_kind: symbol.kind,
        })
    }

    /// Resolve and write call/import/implements edges. Returns count written.
    #[allow(clippy::too_many_arguments)]
    async fn write_relationships(
        &self,
        _ctx: &CodeIndexContext,
        workspace_id: &str,
        source_id: &str,
        parser_version: &str,
        receipt_event_id: &str,
        index_run_id: Option<&str>,
        relationships: &[super::relationships::RelationshipCandidate],
        symbol_index: &HashMap<String, ResolvedSymbol>,
        file_entity_id: &str,
        pass_evidence: &mut PassEvidence,
    ) -> CodeIndexResult<usize> {
        let mut written = 0usize;
        for rel in relationships {
            // Resolve the source endpoint.
            let source_entity_id = match &rel.source_symbol_path {
                Some(path) => match symbol_index.get(path) {
                    Some(r) => r.entity_id.clone(),
                    None => file_entity_id.to_string(),
                },
                None => file_entity_id.to_string(),
            };

            // Resolve the target endpoint. Calls/implements resolve against a
            // symbol entity by simple name within this file's symbol set;
            // imports resolve to a `concept` module entity (created on demand).
            let (target_entity_id, edge_type, confidence) = match rel.kind {
                RelationshipKind::Calls => {
                    match resolve_symbol_by_name(symbol_index, &rel.target_name) {
                        Some(id) => (
                            id,
                            KnowledgeEdgeType::References,
                            rel.kind.default_confidence(),
                        ),
                        // Unresolved call target: skip (no false edge).
                        None => continue,
                    }
                }
                RelationshipKind::Implements => {
                    match resolve_symbol_by_name(symbol_index, &rel.target_name) {
                        Some(id) => (
                            id,
                            KnowledgeEdgeType::Implements,
                            rel.kind.default_confidence(),
                        ),
                        None => continue,
                    }
                }
                RelationshipKind::Imports => {
                    // Module entity (concept) keyed by the import path.
                    let module = self
                        .db
                        .upsert_knowledge_entity(NewKnowledgeEntity {
                            workspace_id: workspace_id.to_string(),
                            entity_kind: KnowledgeEntityKind::Concept,
                            entity_key: module_entity_key(&rel.target_name),
                            display_name: rel.target_name.clone(),
                            detection_provenance: import_module_provenance(),
                            primary_source_id: None,
                            detected_in_run: index_run_id.map(|s| s.to_string()),
                            evidence_span_ids: Vec::new(),
                        })
                        .await?;
                    (
                        module.entity_id,
                        KnowledgeEdgeType::DependsOn,
                        rel.kind.default_confidence(),
                    )
                }
            };

            if source_entity_id == target_entity_id {
                // A symbol referencing itself recursively is not a useful edge.
                continue;
            }

            // Evidence span for the relationship (the call/import/impl site).
            let span = self
                .db
                .create_knowledge_span(NewKnowledgeSpan {
                    source_id: source_id.to_string(),
                    span_kind: KnowledgeSpanKind::Ast,
                    range_start: rel.start_byte as i64,
                    range_end: rel.end_byte as i64,
                    line_start: Some(rel.start_line as i32),
                    line_end: Some(rel.end_line as i32),
                    section_path: Some(format!("rel:{}", rel.kind.as_str())),
                    content_sha256: sha256_hex(
                        format!(
                            "{}|{}|{}",
                            rel.kind.as_str(),
                            rel.target_name,
                            rel.start_byte
                        )
                        .as_bytes(),
                    ),
                    parser_version: parser_version.to_string(),
                    extraction_receipt_event_id: Some(receipt_event_id.to_string()),
                    index_run_id: index_run_id.map(|s| s.to_string()),
                    display_snippet: Some(format!("{} {}", rel.kind.as_str(), rel.target_name)),
                })
                .await?;

            let edge = self
                .db
                .upsert_knowledge_edge(NewKnowledgeEdge {
                    workspace_id: workspace_id.to_string(),
                    edge_type,
                    source_entity_id,
                    target_entity_id,
                    extractor_version: CODE_EXTRACTOR_VERSION.to_string(),
                    confidence,
                    detected_in_run: index_run_id.map(|s| s.to_string()),
                    evidence_span_ids: vec![span.span_id.clone()],
                })
                .await?;
            pass_evidence.link_edge(&edge.edge_id, &span.span_id);
            written += 1;
        }
        Ok(written)
    }

    /// Resolve and write `validates` edges from test mappings (MT-102).
    #[allow(clippy::too_many_arguments)]
    async fn write_test_mappings(
        &self,
        workspace_id: &str,
        source_id: &str,
        parser_version: &str,
        receipt_event_id: &str,
        index_run_id: Option<&str>,
        mappings: &[TestMapping],
        symbol_index: &HashMap<String, ResolvedSymbol>,
        test_symbol_index: &HashMap<SymbolIdentityKey, ResolvedSymbol>,
        pass_evidence: &mut PassEvidence,
    ) -> CodeIndexResult<usize> {
        let mut written = 0usize;
        for mapping in mappings {
            let test_key = test_mapping_identity_key(mapping);
            let Some(test) = test_symbol_index
                .get(&test_key)
                .or_else(|| symbol_index.get(&mapping.test_symbol_path))
            else {
                continue;
            };
            let test_label = test_mapping_label(mapping);
            for name in &mapping.referenced_names {
                let Some(target_id) = resolve_symbol_by_name(symbol_index, name) else {
                    continue;
                };
                if target_id == test.entity_id {
                    continue;
                }
                let span = self
                    .db
                    .create_knowledge_span(NewKnowledgeSpan {
                        source_id: source_id.to_string(),
                        span_kind: KnowledgeSpanKind::Ast,
                        range_start: mapping.start_byte as i64,
                        range_end: mapping.end_byte as i64,
                        line_start: Some(mapping.start_line as i32),
                        line_end: Some(mapping.end_line as i32),
                        section_path: Some(format!("test:{test_label}")),
                        content_sha256: sha256_hex(
                            format!(
                                "validates|{test_label}|{}|{}|{name}",
                                mapping.start_byte, mapping.end_byte
                            )
                            .as_bytes(),
                        ),
                        parser_version: parser_version.to_string(),
                        extraction_receipt_event_id: Some(receipt_event_id.to_string()),
                        index_run_id: index_run_id.map(|s| s.to_string()),
                        display_snippet: Some(format!("test {test_label} -> {name}")),
                    })
                    .await?;
                let edge = self
                    .db
                    .upsert_knowledge_edge(NewKnowledgeEdge {
                        workspace_id: workspace_id.to_string(),
                        edge_type: KnowledgeEdgeType::Validates,
                        source_entity_id: test.entity_id.clone(),
                        target_entity_id: target_id,
                        extractor_version: CODE_EXTRACTOR_VERSION.to_string(),
                        confidence: 0.7,
                        detected_in_run: index_run_id.map(|s| s.to_string()),
                        evidence_span_ids: vec![span.span_id.clone()],
                    })
                    .await?;
                pass_evidence.link_edge(&edge.edge_id, &span.span_id);
                written += 1;
            }
        }
        Ok(written)
    }

    /// MT-108: record a parse/read FAILURE without aborting the run. Writes a
    /// `failed` source receipt + `failed` code-file state, ENQUEUES a durable
    /// code-index repair-queue entry (so the failed file is held for re-parse,
    /// not just flagged), and returns a failed outcome.
    ///
    /// `language` is the real [`CodeLanguage`] for a code-file failure, or
    /// `None` for a config/read failure that has no code language (the receipt
    /// then carries no misleading language tag — closing the config-receipt
    /// "says javascript for a failed .toml" accuracy bug).
    #[allow(clippy::too_many_arguments)]
    async fn record_parse_failure(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        source_id: &str,
        relative_path: &str,
        language: Option<CodeLanguage>,
        content_hash: &str,
        parser_version: &str,
        index_run_id: Option<&str>,
        reason: &str,
        reason_class: KnowledgeCodeRepairReason,
    ) -> CodeIndexResult<CodeFileIndexOutcome> {
        let receipt_event_id = self
            .append_receipt_event(
                ctx,
                KernelEventType::KnowledgeValidationRecorded,
                "knowledge_code_index_file",
                source_id,
                json!({
                    "kind": "code_file_parse_failed",
                    "workspace_id": workspace_id,
                    "source_id": source_id,
                    "relative_path": relative_path,
                    "language": language.map(|l| l.as_str()),
                    "parser_version": parser_version,
                    "reason": reason,
                    "reason_class": reason_class.as_str(),
                    "extractor_version": CODE_EXTRACTOR_VERSION,
                }),
            )
            .await?;

        self.db
            .record_knowledge_source_index_receipt(
                source_id,
                KnowledgeParserStatus::Failed,
                KnowledgeExtractionStatus::Failed,
                &receipt_event_id,
            )
            .await?;

        // The code-file state row needs a non-null language column; a failure
        // with no code language (config/read) is tagged with the storage
        // neutral default but the FAILURE RECEIPT + repair entry carry the real
        // cause, so no consumer is misled about a config/binary file's language.
        let storage_language = language
            .map(code_language_to_storage)
            .unwrap_or(KnowledgeCodeLanguage::Javascript);
        self.persist_code_file_state(UpsertKnowledgeCodeFile {
            workspace_id: workspace_id.to_string(),
            source_id: source_id.to_string(),
            file_entity_id: None,
            language: storage_language,
            indexed_content_hash: content_hash.to_string(),
            parser_version: parser_version.to_string(),
            parse_status: KnowledgeCodeParseStatus::Failed,
            symbols_indexed: 0,
            edges_indexed: 0,
            failure_detail: Some(json!({
                "reason": reason,
                "reason_class": reason_class.as_str(),
            })),
            last_indexed_in_run: index_run_id.map(|s| s.to_string()),
            last_index_receipt_event_id: Some(receipt_event_id.clone()),
        })
        .await?;

        // The durable repair surface: a re-failing file refreshes its open entry
        // (one per source); a previously dead-lettered file is reopened. This is
        // what holds the file for re-processing after the cause is fixed.
        self.enqueue_code_repair(NewKnowledgeCodeRepairEntry {
            workspace_id: workspace_id.to_string(),
            source_id: source_id.to_string(),
            relative_path: relative_path.to_string(),
            reason_class,
            reason_detail: json!({
                "reason": reason,
                "language": language.map(|l| l.as_str()),
                "parser_version": parser_version,
            }),
            enqueue_event_id: Some(receipt_event_id.clone()),
        })
        .await?;

        Ok(CodeFileIndexOutcome {
            source_id: source_id.to_string(),
            relative_path: relative_path.to_string(),
            language,
            parse_status: KnowledgeCodeParseStatus::Failed,
            symbols_indexed: 0,
            edges_indexed: 0,
            doc_passages_indexed: 0,
            config_facts_indexed: 0,
            failed: true,
            failure_reason: Some(reason.to_string()),
            receipt_event_id,
        })
    }

    /// The config-file (MT-101) indexing path: config keys / schema props /
    /// package scripts become `schema`/`command`/`concept` entities anchored to
    /// `byte`-kind spans.
    #[allow(clippy::too_many_arguments)]
    async fn index_config_file(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        source_id: &str,
        relative_path: &str,
        text: &str,
        format: super::config_schema::ConfigFormat,
        index_run_id: Option<&str>,
    ) -> CodeIndexResult<CodeFileIndexOutcome> {
        let parser_version = config_parser_version(format);
        let facts = match extract_config_facts(format, relative_path, text) {
            Ok(facts) => facts,
            Err(reason) => {
                // A config file has NO CodeLanguage; pass `None` so the failure
                // receipt does not claim a (wrong) code language for a .toml/.json
                // /.yaml. The repair entry is classed CONFIG_PARSE_ERROR.
                return self
                    .record_parse_failure(
                        ctx,
                        workspace_id,
                        source_id,
                        relative_path,
                        None,
                        &sha256_hex(text.as_bytes()),
                        &parser_version,
                        index_run_id,
                        &format!("config parse failed: {reason}"),
                        KnowledgeCodeRepairReason::ConfigParseError,
                    )
                    .await;
            }
        };

        let receipt_event_id = self
            .append_receipt_event(
                ctx,
                KernelEventType::KnowledgeValidationRecorded,
                "knowledge_code_index_config",
                source_id,
                json!({
                    "kind": "config_file_indexed",
                    "workspace_id": workspace_id,
                    "source_id": source_id,
                    "relative_path": relative_path,
                    "format": config_format_str(format),
                    "facts": facts.len(),
                    "extractor_version": CODE_EXTRACTOR_VERSION,
                }),
            )
            .await?;

        let file_entity = self
            .db
            .upsert_knowledge_entity(NewKnowledgeEntity {
                workspace_id: workspace_id.to_string(),
                entity_kind: KnowledgeEntityKind::File,
                entity_key: format!("file:{relative_path}"),
                display_name: relative_path.to_string(),
                detection_provenance: json!({
                    "extractor": "knowledge_code_index",
                    "extractor_version": CODE_EXTRACTOR_VERSION,
                    "format": config_format_str(format),
                }),
                primary_source_id: Some(source_id.to_string()),
                detected_in_run: index_run_id.map(|s| s.to_string()),
                evidence_span_ids: Vec::new(),
            })
            .await?;

        let mut count = 0usize;
        // MT-167 (review F2): config facts replace this source's older evidence too.
        let mut pass_evidence = PassEvidence::start();
        for fact in &facts {
            let span = self
                .db
                .create_knowledge_span(NewKnowledgeSpan {
                    source_id: source_id.to_string(),
                    span_kind: KnowledgeSpanKind::Byte,
                    range_start: fact.byte_start as i64,
                    range_end: fact.byte_end as i64,
                    line_start: Some(fact.line as i32),
                    line_end: Some(fact.line as i32),
                    section_path: Some(fact.key_path.clone()),
                    content_sha256: sha256_hex(fact.key_path.as_bytes()),
                    parser_version: parser_version.clone(),
                    extraction_receipt_event_id: Some(receipt_event_id.clone()),
                    index_run_id: index_run_id.map(|s| s.to_string()),
                    display_snippet: Some(fact.key_path.clone()),
                })
                .await?;
            let entity_kind = match fact.fact_kind {
                ConfigFactKind::SchemaProperty
                | ConfigFactKind::MigrationTable
                | ConfigFactKind::MigrationIndex
                | ConfigFactKind::MigrationFunction
                | ConfigFactKind::MigrationTrigger => KnowledgeEntityKind::Schema,
                ConfigFactKind::PackageScript => KnowledgeEntityKind::Command,
                ConfigFactKind::ConfigKey | ConfigFactKind::TomlTable => {
                    KnowledgeEntityKind::Concept
                }
            };
            let entity = self
                .db
                .upsert_knowledge_entity(NewKnowledgeEntity {
                    workspace_id: workspace_id.to_string(),
                    entity_kind,
                    entity_key: fact.entity_key(relative_path),
                    display_name: fact.key_path.clone(),
                    detection_provenance: json!({
                        "extractor": "knowledge_code_index",
                        "extractor_version": CODE_EXTRACTOR_VERSION,
                        "config_fact_kind": fact.fact_kind.as_str(),
                    }),
                    primary_source_id: Some(source_id.to_string()),
                    detected_in_run: index_run_id.map(|s| s.to_string()),
                    evidence_span_ids: vec![span.span_id.clone()],
                })
                .await?;
            let contains_edge = self
                .db
                .upsert_knowledge_edge(NewKnowledgeEdge {
                    workspace_id: workspace_id.to_string(),
                    edge_type: KnowledgeEdgeType::Contains,
                    source_entity_id: file_entity.entity_id.clone(),
                    target_entity_id: entity.entity_id.clone(),
                    extractor_version: CODE_EXTRACTOR_VERSION.to_string(),
                    confidence: 1.0,
                    detected_in_run: index_run_id.map(|s| s.to_string()),
                    evidence_span_ids: vec![span.span_id.clone()],
                })
                .await?;
            pass_evidence.link_entity(&entity.entity_id, &span.span_id);
            pass_evidence.link_edge(&contains_edge.edge_id, &span.span_id);
            count += 1;
        }
        self.replace_source_evidence(pass_evidence.into_scope(source_id))
            .await
            .map_err(|error| {
                stage_error(
                    "index_config_file.replace_source_evidence",
                    workspace_id,
                    Some(source_id),
                    error,
                )
            })?;

        self.db
            .record_knowledge_source_index_receipt(
                source_id,
                KnowledgeParserStatus::Parsed,
                KnowledgeExtractionStatus::Extracted,
                &receipt_event_id,
            )
            .await?;
        // MT-101 hardening: emit the per-file index-state row for config files
        // too (language 'config'). Without it, staleness (MT-107) and the monaco
        // lens are blind to config sources. `edges_indexed` == contains edges
        // (one per fact); symbols_indexed stays 0 (config keys are entities, not
        // tree-sitter symbols).
        self.persist_code_file_state(UpsertKnowledgeCodeFile {
            workspace_id: workspace_id.to_string(),
            source_id: source_id.to_string(),
            file_entity_id: Some(file_entity.entity_id.clone()),
            language: KnowledgeCodeLanguage::Config,
            indexed_content_hash: sha256_hex(text.as_bytes()),
            parser_version: parser_version.clone(),
            parse_status: KnowledgeCodeParseStatus::Parsed,
            symbols_indexed: 0,
            edges_indexed: count as i32,
            failure_detail: None,
            last_indexed_in_run: index_run_id.map(|s| s.to_string()),
            last_index_receipt_event_id: Some(receipt_event_id.clone()),
        })
        .await?;

        Ok(CodeFileIndexOutcome {
            source_id: source_id.to_string(),
            relative_path: relative_path.to_string(),
            language: None,
            parse_status: KnowledgeCodeParseStatus::Parsed,
            symbols_indexed: 0,
            edges_indexed: count,
            doc_passages_indexed: 0,
            config_facts_indexed: count,
            failed: false,
            failure_reason: None,
            receipt_event_id,
        })
    }

    /// MT-108: record a READ failure (binary / non-UTF8 / unreadable file)
    /// without aborting a directory run. `read_and_index` calls this when
    /// `std::fs::read` rejects a file (OS error such as a permission denial) or
    /// the bytes are not valid UTF-8 (a binary file that happens to carry a code
    /// extension). Such a file would otherwise abort the whole pass; instead it
    /// is recorded with `parse_status = failed`, a typed receipt, and a durable
    /// READ_ERROR repair-queue entry, and the run continues.
    ///
    /// No code language is asserted: a binary/unreadable file's true language is
    /// unknown, so the failure receipt carries `language: null` and the real
    /// cause, rather than guessing javascript.
    pub async fn record_read_failure(
        &self,
        ctx: &CodeIndexContext,
        workspace_id: &str,
        source_id: &str,
        relative_path: &str,
        content_hash: &str,
        reason: &str,
    ) -> CodeIndexResult<CodeFileIndexOutcome> {
        ctx.validate()?;
        self.record_parse_failure(
            ctx,
            workspace_id,
            source_id,
            relative_path,
            None,
            content_hash,
            "read_failed",
            None,
            reason,
            KnowledgeCodeRepairReason::ReadError,
        )
        .await
    }

    /// Register a code/config source row for content (mirrors the ingestion
    /// engine's source upsert) so the fixtures + nav tests have a `source_id`
    /// to index against without running the full ingestion pass. The source is
    /// a `file`-kind KnowledgeSource under the given root.
    pub async fn register_code_source(
        &self,
        workspace_id: &str,
        root_id: Option<&str>,
        relative_path: &str,
        text: &str,
    ) -> CodeIndexResult<String> {
        let source = self
            .db
            .upsert_knowledge_source(NewKnowledgeSource {
                workspace_id: workspace_id.to_string(),
                root_id: root_id.map(|s| s.to_string()),
                source_kind: KnowledgeSourceKind::File,
                relative_path: Some(relative_path.to_string()),
                asset_id: None,
                loom_block_id: None,
                document_id: None,
                content_hash: sha256_hex(text.as_bytes()),
                size_bytes: Some(text.len() as i64),
                provenance: json!({
                    "discovered_by": "knowledge_code_index_test_register",
                }),
                permission_scope: KnowledgePermissionScope::Workspace,
                redaction_state: KnowledgeRedactionState::None,
                source_modified_at: None,
            })
            .await?;
        Ok(source.source_id)
    }
}

/// A symbol resolved to its durable ids.
#[derive(Clone, Debug)]
struct ResolvedSymbol {
    entity_id: String,
    span_id: String,
    #[allow(dead_code)]
    symbol_kind: SymbolKind,
}

type SymbolIdentityKey = (String, Option<String>, usize, usize);

fn symbol_identity_key(symbol: &ExtractedSymbol) -> SymbolIdentityKey {
    (
        symbol.symbol_path.clone(),
        symbol.disambiguator.clone(),
        symbol.start_byte,
        symbol.end_byte,
    )
}

fn test_mapping_identity_key(mapping: &TestMapping) -> SymbolIdentityKey {
    (
        mapping.test_symbol_path.clone(),
        mapping.test_disambiguator.clone(),
        mapping.start_byte,
        mapping.end_byte,
    )
}

fn test_mapping_label(mapping: &TestMapping) -> String {
    match &mapping.test_disambiguator {
        Some(disambiguator) => format!("{}~{disambiguator}", mapping.test_symbol_path),
        None => mapping.test_symbol_path.clone(),
    }
}

/// Resolve a target symbol by SIMPLE name against this file's indexed symbols.
/// Matches the last path segment so `Foo::bar` resolves on `bar`. Returns the
/// first match (deterministic by the index insertion order; ambiguous names
/// keep the call edge at the file-scoped confidence the caller assigned).
fn resolve_symbol_by_name(
    symbol_index: &HashMap<String, ResolvedSymbol>,
    name: &str,
) -> Option<String> {
    // Exact path match first.
    if let Some(r) = symbol_index.get(name) {
        return Some(r.entity_id.clone());
    }
    // Last-segment match (sorted for determinism).
    let mut candidates: Vec<(&String, &ResolvedSymbol)> = symbol_index
        .iter()
        .filter(|(path, _)| {
            path.rsplit(['.', ':'])
                .next()
                .map(|seg| seg == name)
                .unwrap_or(false)
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(b.0));
    candidates.first().map(|(_, r)| r.entity_id.clone())
}

/// The version of the parser that reads this file, `None` when the code index does not read it.
pub(crate) fn code_index_parser_version(relative_path: &str) -> Option<String> {
    super::parser::detect_code_language(relative_path)
        .map(|language| CodeParserAdapter::new(language).parser_version())
        .or_else(|| detect_config_format(relative_path).map(config_parser_version))
}

fn config_parser_version(format: super::config_schema::ConfigFormat) -> String {
    format!("config_extractor_v1/{}", config_format_str(format))
}

/// An imported module: one entity per workspace without a source, so files that import the same module meet
/// there. `fn::mt167_module_node` in the schema recognizes it by this key; the right on the workspace decides.
fn module_entity_key(module: &str) -> String {
    format!("{MODULE_KEY}{module}")
}

fn import_module_provenance() -> Value {
    json!({
        "extractor": "knowledge_code_index",
        "extractor_version": CODE_EXTRACTOR_VERSION,
        "kind": "import_module",
    })
}

/// MT-167: the passage and relationship rows `index_code_file` would write for one
/// file, expressed against natural entity identities `(kind, entity_key)`. The
/// in-file symbol index carries symbol KEYS in `entity_id`, so resolution reuses
/// `resolve_symbol_by_name` unchanged (exact path, then sorted last segment). `None`
/// when a row would fail the per-file writer's validation,
/// so that file keeps the per-file path and its exact semantics. Returns the extras
/// and the number of relationship and test edges written (the per-file `write_relationships`
/// and `write_test_mappings` counts).
fn batch_file_extras(
    language: CodeLanguage,
    relative_path: &str,
    file_key: &str,
    symbols: &[ExtractedSymbol],
    docs: &[super::docs_todo::DocPassage],
    relationships: &[super::relationships::RelationshipCandidate],
    test_mappings: &[TestMapping],
) -> Option<(BatchFileExtras, usize)> {
    fn valid_identity(entity_key: &str, display_name: &str) -> bool {
        !entity_key.trim().is_empty()
            && entity_key.trim() == entity_key
            && !display_name.trim().is_empty()
    }

    let mut symbol_index: HashMap<String, ResolvedSymbol> = HashMap::new();
    for symbol in symbols {
        symbol_index
            .entry(symbol.symbol_path.clone())
            .or_insert_with(|| ResolvedSymbol {
                entity_id: symbol.entity_key(language, relative_path),
                span_id: String::new(),
                symbol_kind: symbol.kind,
            });
    }
    let file_identity = (KnowledgeEntityKind::File, file_key.to_owned());
    let mut extras = BatchFileExtras::default();

    for passage in docs {
        let entity_key = passage.entity_key(relative_path);
        let display_name = truncate_snippet(&passage.text);
        if !valid_identity(&entity_key, &display_name) {
            return None;
        }
        let span_id = new_knowledge_id("KSP");
        extras.spans.push(BatchSpanWrite {
            span_id: span_id.clone(),
            span_kind: KnowledgeSpanKind::Text,
            range_start: passage.byte_start as i64,
            range_end: passage.byte_end as i64,
            line_start: i64::from(passage.start_line),
            line_end: i64::from(passage.end_line),
            section_path: passage.marker.clone(),
            content_sha256: sha256_hex(passage.text.as_bytes()),
            display_snippet: display_name.clone(),
        });
        extras.concepts.push(BatchConceptWrite {
            entity_key: entity_key.clone(),
            display_name,
            provenance: json!({
                "extractor": "knowledge_code_index",
                "extractor_version": CODE_EXTRACTOR_VERSION,
                "passage_kind": passage.kind.as_str(),
                "marker": passage.marker,
            }),
            owned_by_file: true,
        });
        extras
            .entity_spans
            .push((entity_key.clone(), span_id.clone()));
        if passage.kind == DocPassageKind::DocComment {
            let target = symbols
                .iter()
                .find(|symbol| symbol.start_line == passage.end_line + 1)
                .and_then(|symbol| symbol_index.get(&symbol.symbol_path))
                .map(|resolved| (KnowledgeEntityKind::Symbol, resolved.entity_id.clone()))
                .unwrap_or_else(|| file_identity.clone());
            let source = (KnowledgeEntityKind::Concept, entity_key);
            extras.edges.push(BatchEdgeWrite {
                relationship_id: derive_knowledge_relationship_id(
                    KnowledgeEdgeType::Documents,
                    source.0,
                    &source.1,
                    target.0,
                    &target.1,
                ),
                edge_type: KnowledgeEdgeType::Documents,
                source,
                target,
                confidence: 0.8,
                span_id,
            });
        }
    }

    let mut relationships_written = 0usize;
    for rel in relationships {
        let source = rel
            .source_symbol_path
            .as_ref()
            .and_then(|path| symbol_index.get(path))
            .map(|resolved| (KnowledgeEntityKind::Symbol, resolved.entity_id.clone()))
            .unwrap_or_else(|| file_identity.clone());
        let (target, edge_type) = match rel.kind {
            RelationshipKind::Calls => {
                match resolve_symbol_by_name(&symbol_index, &rel.target_name) {
                    Some(key) => (
                        (KnowledgeEntityKind::Symbol, key),
                        KnowledgeEdgeType::References,
                    ),
                    None => continue,
                }
            }
            RelationshipKind::Implements => {
                match resolve_symbol_by_name(&symbol_index, &rel.target_name) {
                    Some(key) => (
                        (KnowledgeEntityKind::Symbol, key),
                        KnowledgeEdgeType::Implements,
                    ),
                    None => continue,
                }
            }
            RelationshipKind::Imports => {
                let entity_key = module_entity_key(&rel.target_name);
                if !valid_identity(&entity_key, &rel.target_name) {
                    return None;
                }
                extras.concepts.push(BatchConceptWrite {
                    entity_key: entity_key.clone(),
                    display_name: rel.target_name.clone(),
                    provenance: import_module_provenance(),
                    owned_by_file: false,
                });
                (
                    (KnowledgeEntityKind::Concept, entity_key),
                    KnowledgeEdgeType::DependsOn,
                )
            }
        };
        if source == target {
            // A symbol referencing itself recursively is not a useful edge.
            continue;
        }
        let span_id = new_knowledge_id("KSP");
        extras.spans.push(BatchSpanWrite {
            span_id: span_id.clone(),
            span_kind: KnowledgeSpanKind::Ast,
            range_start: rel.start_byte as i64,
            range_end: rel.end_byte as i64,
            line_start: i64::from(rel.start_line),
            line_end: i64::from(rel.end_line),
            section_path: Some(format!("rel:{}", rel.kind.as_str())),
            content_sha256: sha256_hex(
                format!(
                    "{}|{}|{}",
                    rel.kind.as_str(),
                    rel.target_name,
                    rel.start_byte
                )
                .as_bytes(),
            ),
            display_snippet: format!("{} {}", rel.kind.as_str(), rel.target_name),
        });
        extras.edges.push(BatchEdgeWrite {
            relationship_id: derive_knowledge_relationship_id(
                edge_type, source.0, &source.1, target.0, &target.1,
            ),
            edge_type,
            source,
            target,
            confidence: rel.kind.default_confidence(),
            span_id,
        });
        relationships_written += 1;
    }

    for mapping in test_mappings {
        let test_key = test_mapping_identity_key(mapping);
        let Some(test) = symbols
            .iter()
            .find(|symbol| symbol.kind == SymbolKind::Test && symbol_identity_key(symbol) == test_key)
            .map(|symbol| symbol.entity_key(language, relative_path))
            .or_else(|| symbol_index.get(&mapping.test_symbol_path).map(|test| test.entity_id.clone()))
        else {
            continue;
        };
        let test_label = test_mapping_label(mapping);
        for name in &mapping.referenced_names {
            let Some(target) = resolve_symbol_by_name(&symbol_index, name) else {
                continue;
            };
            if target == test {
                continue;
            }
            let span_id = new_knowledge_id("KSP");
            extras.spans.push(BatchSpanWrite {
                span_id: span_id.clone(),
                span_kind: KnowledgeSpanKind::Ast,
                range_start: mapping.start_byte as i64,
                range_end: mapping.end_byte as i64,
                line_start: i64::from(mapping.start_line),
                line_end: i64::from(mapping.end_line),
                section_path: Some(format!("test:{test_label}")),
                content_sha256: sha256_hex(
                    format!(
                        "validates|{test_label}|{}|{}|{name}",
                        mapping.start_byte, mapping.end_byte
                    )
                    .as_bytes(),
                ),
                display_snippet: format!("test {test_label} -> {name}"),
            });
            extras.edges.push(BatchEdgeWrite {
                relationship_id: derive_knowledge_relationship_id(
                    KnowledgeEdgeType::Validates,
                    KnowledgeEntityKind::Symbol,
                    &test,
                    KnowledgeEntityKind::Symbol,
                    &target,
                ),
                edge_type: KnowledgeEdgeType::Validates,
                source: (KnowledgeEntityKind::Symbol, test.clone()),
                target: (KnowledgeEntityKind::Symbol, target),
                confidence: 0.7,
                span_id,
            });
            relationships_written += 1;
        }
    }
    Some((extras, relationships_written))
}

/// MT-167: the record id this batch assigned to a natural entity identity.
fn batch_entity_record(
    entity_records: &HashMap<(String, String), RecordId>,
    kind: KnowledgeEntityKind,
    entity_key: &str,
) -> CodeIndexResult<RecordId> {
    entity_records
        .get(&(kind.as_str().to_owned(), entity_key.to_owned()))
        .cloned()
        .ok_or_else(|| {
            CodeIndexError::from(StorageError::Database(
                "clean code batch edge endpoint has no batch entity".to_owned(),
            ))
        })
}

fn code_language_to_storage(language: CodeLanguage) -> KnowledgeCodeLanguage {
    match language {
        CodeLanguage::Rust => KnowledgeCodeLanguage::Rust,
        CodeLanguage::JavaScript => KnowledgeCodeLanguage::Javascript,
        CodeLanguage::TypeScript => KnowledgeCodeLanguage::Typescript,
        CodeLanguage::Tsx => KnowledgeCodeLanguage::Tsx,
    }
}

fn config_format_str(format: super::config_schema::ConfigFormat) -> &'static str {
    use super::config_schema::ConfigFormat;
    match format {
        ConfigFormat::Json => "json",
        ConfigFormat::Yaml => "yaml",
        ConfigFormat::Toml => "toml",
        ConfigFormat::Sql => "sql",
    }
}

fn truncate_snippet(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 120 {
        collapsed
    } else {
        let truncated: String = collapsed.chars().take(117).collect();
        format!("{truncated}...")
    }
}

use crate::storage::artifacts::sha256_hex;

fn perf_sample_json(sample: &PerfSample, budget: &CodeIndexBudget) -> Value {
    json!({
        "relative_path": &sample.relative_path,
        "line_count": sample.line_count,
        "elapsed_ms": sample.elapsed_ms,
        "allowed_ms": sample.allowed_ms,
        "within_budget": sample.within_budget,
        "budget": {
            "max_ms_per_kloc": budget.max_ms_per_kloc,
            "fixed_overhead_ms": budget.fixed_overhead_ms,
        },
    })
}

/// Read a file under a runtime anchor and index it (convenience for a
/// directory run; the anchor is machine-local runtime config, never stored).
///
/// MT-108: a file that cannot be read as UTF-8 text (a binary file that carries
/// a code extension, or an OS read error such as a permission denial) does NOT
/// abort the run. We read raw bytes first so the content hash is always
/// available for the failure receipt, then attempt a UTF-8 decode; a decode or
/// IO failure is recorded as a `failed` file (typed receipt + repair-queue
/// entry) through [`CodeIndexEngine::record_read_failure`] and the run
/// continues with the remaining files.
pub async fn read_and_index(
    engine: &CodeIndexEngine,
    ctx: &CodeIndexContext,
    workspace_id: &str,
    source_id: &str,
    relative_path: &str,
    fs_anchor: &Path,
    index_run_id: Option<&str>,
) -> CodeIndexResult<CodeFileIndexOutcome> {
    let abs = fs_anchor.join(relative_path);
    // Read raw bytes so a non-UTF8 (binary) file still yields a content hash for
    // the failure receipt instead of aborting the whole directory run.
    let bytes = match std::fs::read(&abs) {
        Ok(bytes) => bytes,
        Err(err) => {
            let content_hash = sha256_hex(abs.display().to_string().as_bytes());
            return engine
                .record_read_failure(
                    ctx,
                    workspace_id,
                    source_id,
                    relative_path,
                    &content_hash,
                    &format!("file read failed at {}: {err}", abs.display()),
                )
                .await;
        }
    };
    let content_hash = sha256_hex(&bytes);
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => {
            return engine
                .record_read_failure(
                    ctx,
                    workspace_id,
                    source_id,
                    relative_path,
                    &content_hash,
                    &format!(
                        "file '{relative_path}' is not valid UTF-8 (binary or wrong encoding): {err}"
                    ),
                )
                .await;
        }
    };
    engine
        .index_code_source(
            ctx,
            workspace_id,
            source_id,
            relative_path,
            &text,
            index_run_id,
        )
        .await
}
