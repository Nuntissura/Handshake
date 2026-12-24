//! Ingestion engine: orchestrates allowlist enforcement, storage-layer
//! writes, and EventLedger receipts for the SourceIngestionAndEvidence group.
//!
//! The engine writes THROUGH the existing storage layer
//! (`storage::knowledge::KnowledgeStore` on `SurrealDatabase`) for the
//! pre-existing knowledge tables, and through [`KnowledgeIngestionStore`] for
//! the ingestion-owned tables (0160-0169). Every mutation leaves an
//! EventLedger receipt carrying actor, session, and correlation ids
//! (spec 2.3.13.11 backend-navigation receipt law).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use futures_util::stream::{self, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::{RecordId, SurrealValue};

use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::knowledge::{
    new_knowledge_id, KnowledgeExtractionStatus, KnowledgeIndexingEligibility,
    KnowledgeParserStatus, KnowledgePermissionScope, KnowledgeRedactionState, KnowledgeRootKind,
    KnowledgeSource, KnowledgeSourceKind, KnowledgeSourceRoot, KnowledgeStore, NewKnowledgeSource,
    NewKnowledgeSourceRoot,
};
use crate::storage::surreal::event_ledger::{append, prepare_event, LedgerBulkInsert};
use crate::storage::surreal::owner_index_write::{
    index_writer, indexed_code_files, stored_files, write_index_event, write_index_portion,
    IndexPortion, IndexedCodeFile, PortionSource,
};
use crate::storage::surreal::resource_authority::{OwnedIndexResource, ResourceKind};
use crate::storage::surreal::SurrealDatabase;
use crate::storage::Database;

use super::allowlist::{CompiledRootPolicy, RootRegistrationPolicy};
use super::backpressure::IngestionLimits;
use super::governance::{parse_governance_json, parse_governance_jsonl, GovernanceSpanLimits};
use super::hashing::{compute_content_hashes, ContentHashes};
use super::kinds::{detect_governance_sub_kind, detect_kind, spec_for, IngestionSourceKind};
use super::notes::parse_note;
use super::paths::normalize_source_relative_path;
use super::pdf::{extract_pdf_text, PDF_EXTRACTOR_ID, PDF_EXTRACTOR_VERSION};
use super::receipts::{
    ExtractionReceipt, ExtractionStatus, IngestionErrorClass, NewExtractionReceipt,
};
use super::repair::{NewRepairEntry, RepairAttemptOutcome, RepairEntry, RepairReason};
use super::secrets::{
    redact_span_with_whole_file_findings, redact_text, scan_text, SecretScanReport,
};
use super::spans::{ExtractedSpan, SpanAnchor, SpanRedaction};
use super::store::{KnowledgeIngestionStore, NewPolicyDecision, PolicyDecision, StoredSpan};
use super::transcripts::parse_transcript_artifact;
use super::{new_ingestion_id, IngestionError, IngestionResult};

/// How often one index batch may run.
const INDEX_BATCH_ATTEMPTS: u32 = 5;

/// How many files one transaction of a signed-in person writes.
pub(crate) const INDEX_PORTION_FILES: usize = 20;

/// Whether a failed index batch runs again. Two people who index at the same moment write the same workspace and
/// account rows and can both create the node of a new module: the later batch is refused, and it succeeds once it
/// has read what the other one stored. Only for a signed-in person, whose batch is one transaction with its
/// receipt; without one the receipt is already stored.
pub(crate) fn index_batch_may_run_again(
    attempt: u32,
    error: &crate::storage::StorageError,
) -> bool {
    use crate::storage::surreal::retry::{
        classify_storage_error, is_unique_index_violation, RetryClass,
    };
    let met_another_batch = classify_storage_error(error) == RetryClass::RetryableTransient
        || matches!(error, crate::storage::StorageError::Database(message)
        if is_unique_index_violation(message).is_some_and(|index| matches!(
            index.as_str(),
            "uq_knowledge_sources_root_path"
                | "uq_knowledge_code_files_source"
                | "uq_knowledge_entities_identity"
                | "uq_knowledge_edges_relationship"
        )));
    met_another_batch
        && attempt < INDEX_BATCH_ATTEMPTS
        && crate::storage::surreal::current_record_user_scope().is_some()
}

pub(crate) async fn index_batch_pause(attempt: u32) {
    tokio::time::sleep(std::time::Duration::from_millis(25 * u64::from(attempt))).await;
}

pub(crate) async fn index_write_fences(
    storage: &crate::storage::surreal::SurrealStorage, source_id: &str,
) -> Result<Vec<RecordId>, crate::storage::StorageError> {
    use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction};
    use crate::storage::StorageError;
    let Some(scope) = crate::storage::surreal::current_record_user_scope() else { return Ok(Vec::new()); };
    let decision = storage.authorize_protected_resource(AuthorizationRequest {
        session_token: scope.session_token, channel_binding_hash: scope.channel_binding_hash,
        capability_id: "memory.propose".into(), resource_kind: ResourceKind::KnowledgeSource,
        external_resource_id: source_id.to_owned(), action: ResourceAction::Update,
    }).await.map_err(|_| StorageError::Validation("HSK-403-PROTECTED-RESOURCE"))?;
    let mut rows = vec![
        RecordId::new("authenticated_sessions", decision.session_id),
        RecordId::new("local_accounts", decision.account_id),
        RecordId::new("principals", decision.principal_id),
        RecordId::new("access_spaces", decision.access_space_id),
        RecordId::new("protected_resources", decision.resource_id),
        RecordId::new("resource_grants", decision.grant_id),
        RecordId::new("protected_resources", scope.resource_id),
    ];
    if let Some(grant) = scope.grant_id { rows.push(RecordId::new("resource_grants", grant)); }
    Ok(rows)
}

pub(crate) async fn scoped_index_payload(
    storage: &crate::storage::surreal::SurrealStorage, mut payload: Value,
) -> Result<Value, crate::storage::StorageError> {
    use crate::storage::StorageError;
    if let Some(scope) = crate::storage::surreal::current_record_user_scope() {
        let denied = || StorageError::Validation("HSK-403-PROTECTED-RESOURCE");
        let workspace = scope.workspace_id.as_deref().ok_or_else(denied)?;
        if payload.get("workspace_id").and_then(Value::as_str).is_some_and(|value| value != workspace) {
            return Err(denied());
        }
        let context = storage.authenticate_local_session(&scope.session_token,
            scope.channel_binding_hash.as_deref().ok_or_else(denied)?).await.map_err(|_| denied())?;
        payload["workspace_id"] = json!(workspace);
        payload["minted_by_principal"] = json!(context.identity.principal_id);
        payload["account_id"] = json!(context.identity.account_id);
        payload["access_space_id"] = json!(context.identity.access_space_id);
        payload["delegation_chain"] = json!(context.delegation_chain);
        payload["policy_version"] = json!(context.policy_version);
        let mut sources = std::collections::BTreeSet::new();
        if let Some(id) = payload.get("source_id").and_then(Value::as_str) { sources.insert(id.to_owned()); }
        for field in ["receipts", "files"] {
            if let Some(rows) = payload.get(field).and_then(Value::as_array) {
                for row in rows { if let Some(id) = row.get("source_id").and_then(Value::as_str) { sources.insert(id.to_owned()); } }
            }
        }
        if let Some(ids) = payload.get("source_ids").and_then(Value::as_array) {
            for id in ids { sources.insert(id.as_str().ok_or_else(denied)?.to_owned()); }
        }
        payload["source_ids"] = json!(sources);
    }
    Ok(payload)
}

/// Backend-navigation context (spec 2.3.13.11): every engine mutation must
/// carry actor id, session id, and correlation id into its receipts.
#[derive(Clone, Debug)]
pub struct IngestionContext {
    pub actor: KernelActor,
    pub kernel_task_run_id: String,
    pub session_run_id: String,
    pub correlation_id: Option<String>,
}

impl IngestionContext {
    pub fn validate(&self) -> IngestionResult<()> {
        if self.actor.actor_id().trim().is_empty() {
            return Err(IngestionError::Validation(
                "ingestion context requires a non-empty actor id".to_string(),
            ));
        }
        if self.kernel_task_run_id.trim().is_empty() || self.session_run_id.trim().is_empty() {
            return Err(IngestionError::Validation(
                "ingestion context requires kernel_task_run_id and session_run_id".to_string(),
            ));
        }
        Ok(())
    }
}

/// Request to register a knowledge source root (MT-081 enforcement path).
#[derive(Clone, Debug)]
pub struct RootRegistrationRequest {
    pub workspace_id: String,
    pub display_name: String,
    pub root_kind: KnowledgeRootKind,
    pub repo_relative_path: String,
    /// Per-root FILE allowlist (0131 `allowlist_policy` JSONB shape).
    pub file_allowlist_policy: serde_json::Value,
    /// Explicit operator waving-through for approval-gated registrations.
    pub operator_approved: bool,
}

/// The ingestion engine. Cheap to construct per request: both handles wrap
/// lifecycle-managed embedded handles.
#[derive(Clone)]
pub struct IngestionEngine {
    db: Arc<SurrealDatabase>,
    store: KnowledgeIngestionStore,
}

/// Pure, side-effect-free preparation record for the code-nav batch writer.
/// Files are hashed and passed through the canonical ingestion extractor before
/// any PostgreSQL transaction begins; persistence phases consume this record
/// without re-reading or reinterpreting source bytes.
pub(crate) struct PreparedCodeNavFile {
    pub relative_path: String,
    /// Original UTF-8 payload retained for the downstream code-index batch.
    /// Keeping the already-read bytes avoids a second filesystem pass and
    /// ensures indexing uses the exact content that ingestion hashed.
    pub content: Vec<u8>,
    pub size_bytes: i64,
    pub content_hash: String,
    pub kind: Option<IngestionSourceKind>,
    pub extraction: ExtractionOutput,
    pub duration_ms: i64,
}

#[derive(SurrealValue)]
struct CleanIngestionSpanWrite {
    record: RecordId,
    span_id: String,
    span_index: i64,
    anchor_kind: String,
    anchor: Value,
    byte_start: Option<i64>,
    byte_end: Option<i64>,
    content: String,
    content_hash: String,
    redaction_state: String,
    link_candidates: Value,
}

#[derive(SurrealValue)]
struct CleanIngestionFileWrite {
    source: RecordId,
    source_id: String,
    relative_path: String,
    content_hash: String,
    size_bytes: i64,
    provenance: Value,
    redaction_state: String,
    event_receipt: Option<RecordId>,
    receipt: RecordId,
    receipt_id: String,
    extractor_id: String,
    extractor_version: String,
    duration_ms: i64,
    spans_failed: i64,
    redaction_count: i64,
    spans: Vec<CleanIngestionSpanWrite>,
}

#[derive(SurrealValue)]
struct CleanIngestionBatchBindings {
    write_fences: Vec<RecordId>,
    owned_resources: Vec<OwnedIndexResource>,
    events: Vec<LedgerBulkInsert>,
    receipt_event: RecordId,
    sources: Vec<CleanIngestionSourceRow>,
    receipts: Vec<CleanIngestionReceiptRow>,
    spans: Vec<CleanIngestionSpanRow>,
}

#[derive(SurrealValue)]
struct CleanIngestionSourceRow {
    created_in_session_id: Option<RecordId>,
    id: RecordId,
    source_id: String,
    workspace_id: RecordId,
    root_id: RecordId,
    source_kind: String,
    relative_path: String,
    content_hash: String,
    size_bytes: i64,
    provenance: Value,
    permission_scope: String,
    redaction_state: String,
    parser_status: String,
    extraction_status: String,
    stale: bool,
    last_index_receipt_event_id: Option<RecordId>,
}

#[derive(SurrealValue)]
struct CleanIngestionReceiptRow {
    id: RecordId,
    receipt_id: String,
    workspace_id: RecordId,
    source_id: RecordId,
    ingestion_run_token: String,
    extractor_id: String,
    extractor_version: String,
    status: String,
    error_class: Option<String>,
    error_detail: Option<Value>,
    spans_produced: i64,
    spans_failed: i64,
    redaction_count: i64,
    content_hash: String,
    duration_ms: i64,
    receipt_event_id: RecordId,
}

#[derive(SurrealValue)]
struct CleanIngestionSpanRow {
    id: RecordId,
    span_id: String,
    workspace_id: RecordId,
    source_id: RecordId,
    receipt_id: RecordId,
    span_index: i64,
    anchor_kind: String,
    anchor: Value,
    byte_start: Option<i64>,
    byte_end: Option<i64>,
    content: String,
    content_hash: String,
    redaction_state: String,
    link_candidates: Value,
}

macro_rules! owned_index_authority_sql {
    () => {
        "FOR $owned IN $owned_resources { \
          CREATE $owned.resource SET resource_kind = $owned.kind, external_resource_id = $owned.external_id, owner_account_id = $owned.account, created_by_principal_id = $owned.principal, created_in_session_id = $owned.session, creator_grant_id = $owned.grant, access_space_id = $owned.space, parent_resource_id = $owned.parent, schema_version = 1, lifecycle_state = 'active', policy_version = $owned.policy_version, classification = 'account_private', storage_locator_hash = $owned.locator_hash, created_at = time::now(), updated_at = time::now() RETURN NONE; \
          LET $actions = IF $owned.delete_parent_grant = NONE { ['read','create','update'] } ELSE { ['read','create','update','delete'] }; \
          LET $capabilities = IF $owned.delete_parent_grant = NONE { ['memory.read','memory.propose'] } ELSE { ['memory.read','memory.propose','fs.write'] }; \
          IF array::len((CREATE $owned.grant SET account_id = $owned.account, principal_id = $owned.principal, access_space_id = $owned.space, resource_id = $owned.resource, actions = $actions, capability_ids = $capabilities, delegation_chain = $owned.delegation_chain, status = 'active', grant_version = 1, policy_version = $owned.policy_version, expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now() RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
          FOR $fence IN [$owned.session,$owned.account,$owned.principal,$owned.space,$owned.parent,$owned.parent_grant,$owned.resource,$owned.grant] { IF array::len((UPDATE $fence SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; \
          IF $owned.delete_parent_grant != NONE AND $owned.delete_parent_grant != $owned.parent_grant { IF array::len((UPDATE $owned.delete_parent_grant SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; \
        }; "
    };
}
pub(crate) use owned_index_authority_sql;

mod companion;

macro_rules! persist_ingestion {
    ($insert:literal) => { concat!("BEGIN TRANSACTION; ", $insert, owned_index_authority_sql!(), " \
    INSERT INTO kernel_event_ledger $events RETURN NONE; \
    FOR $source IN $sources { IF array::len((UPDATE $source.id SET last_index_receipt_event_id = $receipt_event RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; }; \
    INSERT INTO knowledge_ingestion_receipts $receipts RETURN NONE; \
    INSERT INTO knowledge_ingestion_spans $spans RETURN NONE; \
    IF array::len((SELECT VALUE id FROM knowledge_ingestion_receipts WHERE id IN $receipts.id)) != array::len($receipts) OR array::len((SELECT VALUE id FROM knowledge_ingestion_spans WHERE id IN $spans.id)) != array::len($spans) { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    FOR $fence IN $write_fences { IF array::len((UPDATE $fence SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; };
    COMMIT TRANSACTION;") };
}
const PERSIST_IMPORT: &str = persist_ingestion!("INSERT INTO knowledge_sources $sources RETURN NONE; ");

const PERSIST_CLEAN_INGESTION_BATCH: &str = persist_ingestion!("\
    INSERT INTO knowledge_sources $sources ON DUPLICATE KEY UPDATE \
      workspace_id = $input.workspace_id, root_id = $input.root_id, \
      source_kind = $input.source_kind, relative_path = $input.relative_path, \
      content_hash = $input.content_hash, size_bytes = $input.size_bytes, \
      provenance = $input.provenance, permission_scope = $input.permission_scope, \
      redaction_state = $input.redaction_state, parser_status = $input.parser_status, \
      extraction_status = $input.extraction_status, stale = $input.stale, \
      last_index_receipt_event_id = $input.last_index_receipt_event_id, \
      updated_at = time::now() RETURN NONE; ");

/// The same rows, written by the store owner after the rights were checked.
const WRITE_INGESTED_PORTION: &str = "\
    INSERT INTO knowledge_sources $new_sources RETURN NONE; \
    FOR $source IN $stored_sources { UPDATE $source.id SET \
      content_hash = $source.content_hash, size_bytes = $source.size_bytes, \
      provenance = $source.provenance, permission_scope = $source.permission_scope, \
      redaction_state = $source.redaction_state, parser_status = $source.parser_status, \
      extraction_status = $source.extraction_status, stale = $source.stale, \
      last_index_receipt_event_id = $source.last_index_receipt_event_id, \
      updated_at = time::now() RETURN NONE; }; \
    INSERT INTO knowledge_ingestion_receipts $receipts RETURN NONE; \
    INSERT INTO knowledge_ingestion_spans $spans RETURN NONE;";

#[derive(SurrealValue)]
struct IngestedPortionBindings {
    new_sources: Vec<CleanIngestionSourceRow>,
    stored_sources: Vec<CleanIngestionSourceRow>,
    receipts: Vec<CleanIngestionReceiptRow>,
    spans: Vec<CleanIngestionSpanRow>,
}

/// A stored file of a folder and what the code index holds of it.
pub(crate) struct StoredCodeNavFile {
    source: KnowledgeSource,
    code: Option<IndexedCodeFile>,
}

impl StoredCodeNavFile {
    /// Whether indexing this content again would give what is stored: the same content, read by the same versions.
    fn is_of(&self, root_kind: KnowledgeRootKind, relative_path: &str, content_hash: &str) -> bool {
        let source = &self.source;
        if source.stale || source.content_hash != content_hash {
            return false;
        }
        let kind = detect_kind(root_kind, relative_path);
        let read = match source.extraction_status {
            KnowledgeExtractionStatus::Extracted => {
                let (id, version) = extractor_identity(kind);
                source.provenance["extractor_id"] == id
                    && source.provenance["extractor_version"] == version
            }
            // A picture for example: nothing is read from it.
            KnowledgeExtractionStatus::Skipped => kind.is_none(),
            _ => false,
        };
        let parser = crate::knowledge_code_index::engine::code_index_parser_version(relative_path);
        read && parser.is_none_or(|version| {
            self.code
                .as_ref()
                .is_some_and(|code| code.is_of(content_hash, &version))
        })
    }
}

/// The files of a folder that an index run looks at, by their path in the folder.
#[derive(Default)]
pub(crate) struct CodeNavPaths {
    pub(crate) files: Vec<(String, PathBuf)>,
    pub(crate) skipped: usize,
    /// The given paths where no file is any more.
    pub(crate) gone: HashSet<String>,
}

/// The files of the folder, or only those of the `given` paths. The same rules hold for both.
pub(crate) fn find_code_nav_files(
    root: &KnowledgeSourceRoot,
    fs_anchor: &Path,
    given: Option<&[String]>,
) -> IngestionResult<CodeNavPaths> {
    companion::require_filesystem_root(root)?;
    let root_dir = if root.repo_relative_path.is_empty() {
        fs_anchor.to_path_buf()
    } else {
        fs_anchor.join(&root.repo_relative_path)
    };
    let filter = compile_file_allowlist(&root.allowlist_policy)?;
    let mut found = CodeNavPaths::default();
    if let Some(given) = given {
        let mut seen = HashSet::new();
        for path in given {
            let path = normalize_source_relative_path(path)?;
            match file_without_links(&root_dir, &path) {
                Ok(Some((path, file))) => {
                    let mut folders = path.split('/');
                    folders.next_back();
                    if folders.any(|name| ALWAYS_SKIPPED_DIRS.contains(&name))
                        || !filter.allows(&path)
                    {
                        found.skipped += 1;
                    } else if seen.insert(path.clone()) {
                        found.files.push((path, file));
                    }
                }
                Ok(None) => found.skipped += 1,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    found.gone.insert(path);
                }
                Err(error) => {
                    return Err(IngestionError::Io {
                        path,
                        detail: error.to_string(),
                    })
                }
            }
        }
        return Ok(found);
    }
    let mut walked = Vec::new();
    let mut walk_errors = Vec::new();
    walk_files(&root_dir, &root_dir, &mut walked, &mut walk_errors);
    if let Some(error) = walk_errors.first() {
        return Err(IngestionError::Io {
            path: root_dir.display().to_string(),
            detail: error.clone(),
        });
    }
    for (relative, absolute, _) in walked {
        let path = normalize_source_relative_path(&relative)?;
        if filter.allows(&path) {
            found.files.push((path, absolute));
        } else {
            found.skipped += 1;
        }
    }
    Ok(found)
}

/// The file at `path` in `root_dir`, with its path as the disk writes it: Windows finds it in any letter case, but it is
/// one file. `None` when a part of the path is a link, or when it is no file.
fn file_without_links(root_dir: &Path, path: &str) -> std::io::Result<Option<(String, PathBuf)>> {
    let mut file = root_dir.to_path_buf();
    let mut is_file = false;
    for name in path.split('/') {
        file.push(name);
        let kind = std::fs::symlink_metadata(&file)?.file_type();
        if kind.is_symlink() {
            return Ok(None);
        }
        is_file = kind.is_file();
    }
    if !is_file {
        return Ok(None);
    }
    let on_disk = std::fs::canonicalize(&file)?;
    Ok(on_disk
        .strip_prefix(std::fs::canonicalize(root_dir)?)
        .ok()
        .map(|on_disk| {
            let names: Vec<_> = on_disk
                .components()
                .map(|name| name.as_os_str().to_string_lossy())
                .collect();
            (names.join("/"), file)
        }))
}

/// What an index run read of the files of a folder.
#[derive(Default)]
pub(crate) struct CodeNavFiles {
    /// The new and the changed ones.
    pub(crate) prepared: Vec<PreparedCodeNavFile>,
    /// The others, how many of them the code index reads, and their symbols.
    pub(crate) unchanged: usize,
    pub(crate) unchanged_code_files: usize,
    pub(crate) unchanged_symbols: usize,
    /// The files that could not be read, because another program holds them for example. What is stored of them stays.
    pub(crate) unreadable: usize,
}

pub(crate) fn prepare_code_nav_file(
    root_kind: KnowledgeRootKind,
    relative_path: &str,
    bytes: &[u8],
    limits: &IngestionLimits,
) -> IngestionResult<PreparedCodeNavFile> {
    let normalized = normalize_source_relative_path(relative_path)?;
    let hashes = compute_content_hashes(bytes);
    let started = Instant::now();
    let kind = detect_kind(root_kind, &normalized);
    let extraction = run_extraction(root_kind, &normalized, bytes, &hashes, limits);
    Ok(PreparedCodeNavFile {
        relative_path: normalized,
        content: bytes.to_vec(),
        size_bytes: bytes.len() as i64,
        content_hash: hashes.raw_sha256,
        kind,
        extraction,
        duration_ms: started.elapsed().as_millis() as i64,
    })
}

impl IngestionEngine {
    pub fn new(db: Arc<SurrealDatabase>, store: KnowledgeIngestionStore) -> Self {
        Self { db, store }
    }

    /// Build an engine over one SurrealDB handle: the ingestion store reuses
    /// the same lifecycle-managed embedded store (no reconnect).
    pub fn from_database(db: Arc<SurrealDatabase>) -> Self {
        let store = KnowledgeIngestionStore::new(Arc::clone(&db));
        Self { db, store }
    }

    async fn mark_source_and_code_file_stale(&self, source_id: &str) -> IngestionResult<()> {
        self.db.mark_knowledge_source_stale(source_id).await?;
        if let Some(code_file) = self.db.get_knowledge_code_file_by_source(source_id).await? {
            self.db
                .mark_knowledge_code_file_stale(&code_file.code_file_id)
                .await?;
        }
        Ok(())
    }

    pub fn store(&self) -> &KnowledgeIngestionStore {
        &self.store
    }

    pub fn knowledge(&self) -> &SurrealDatabase {
        &self.db
    }

    /// The files of the folder that are stored, as far as the login may read them, by their path.
    pub(crate) async fn stored_code_nav_files(
        &self,
        root: &KnowledgeSourceRoot,
    ) -> IngestionResult<HashMap<String, StoredCodeNavFile>> {
        let sources = self
            .db
            .list_knowledge_sources_for_root(&root.root_id)
            .await?;
        let ids = sources
            .iter()
            .map(|source| source.source_id.clone())
            .collect();
        let mut code = indexed_code_files(self.db.storage(), ids).await?;
        Ok(sources
            .into_iter()
            .filter_map(|source| {
                let path = source.relative_path.clone()?;
                let code = code.remove(&source.source_id);
                Some((path, StoredCodeNavFile { source, code }))
            })
            .collect())
    }

    pub(crate) async fn prepare_code_nav_files(
        &self,
        root: &KnowledgeSourceRoot,
        paths: &[(String, PathBuf)],
        limits: &IngestionLimits,
        stored: &HashMap<String, StoredCodeNavFile>,
    ) -> IngestionResult<CodeNavFiles> {
        let mut files = CodeNavFiles::default();
        for (path, absolute) in paths {
            // Reading and parsing keep this thread busy: other requests get their turn between two files.
            tokio::task::yield_now().await;
            let bytes = match std::fs::read(absolute) {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!(
                        target: "handshake_core::code_nav_index",
                        path = %absolute.display(),
                        %error,
                        "code_nav_index_file_not_readable"
                    );
                    files.unreadable += 1;
                    continue;
                }
            };
            let content_hash = hex::encode(Sha256::digest(&bytes));
            if let Some(known) = stored
                .get(path)
                .filter(|known| known.is_of(root.root_kind, path, &content_hash))
            {
                if let Some(code) = &known.code {
                    files.unchanged_code_files += 1;
                    files.unchanged_symbols += usize::try_from(code.symbols_indexed).unwrap_or(0);
                }
                files.unchanged += 1;
                continue;
            }
            files
                .prepared
                .push(prepare_code_nav_file(root.root_kind, path, &bytes, limits)?);
        }
        Ok(files)
    }

    /// Stores the prepared files. The stored files of the folder whose path `is_gone` accepts are marked stale.
    pub(crate) async fn persist_code_nav_batch(
        &self,
        ctx: &IngestionContext,
        root: &KnowledgeSourceRoot,
        run_token: &str,
        prepared: &[PreparedCodeNavFile],
        is_gone: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
    ) -> IngestionResult<Vec<(String, String)>> {
        ctx.validate()?;
        companion::require_filesystem_root(root)?;
        let start_event_id = self
            .append_receipt_event(
                ctx,
                KernelEventType::ValidationRecorded,
                "knowledge_ingestion_run",
                run_token,
                json!({"kind":"ingestion_run_started","workspace_id":root.workspace_id,"root_id":root.root_id,"run_token":run_token}),
            )
            .await?;

        // A file without a clean extraction, a picture for example, goes alone
        // to the per-file writer. The others stay in the one batch.
        let (clean, single): (Vec<&PreparedCodeNavFile>, Vec<&PreparedCodeNavFile>) = prepared
            .iter()
            .partition(|file| file.extraction.status == ExtractionStatus::Success);
        let mut sources_result = if clean.is_empty() {
            Ok(Vec::new())
        } else {
            self.persist_clean_code_nav_batch(ctx, root, run_token, &clean)
                .await
        };
        for file in single {
            let Ok(sources) = sources_result.as_mut() else {
                break;
            };
            let hashes = compute_content_hashes(&file.content);
            match self
                .persist_attempt(
                    ctx,
                    root,
                    &file.relative_path,
                    &hashes,
                    file.size_bytes,
                    run_token,
                    file.extraction.clone(),
                    file.duration_ms,
                    false,
                )
                .await
            {
                Ok(outcome) => sources.push((outcome.source.source_id, file.relative_path.clone())),
                Err(error) => sources_result = Err(error),
            }
        }
        if let Ok(sources) = sources_result.as_mut() {
            // The caller pairs the sources with `prepared` by position.
            let positions: std::collections::HashMap<&str, usize> = prepared
                .iter()
                .enumerate()
                .map(|(index, file)| (file.relative_path.as_str(), index))
                .collect();
            sources.sort_by_key(|(_, path)| positions.get(path.as_str()).copied());
        }
        let sources = match sources_result {
            Ok(sources) => sources,
            Err(error) => {
                self.append_ingestion_failure_receipt(
                    ctx,
                    root,
                    run_token,
                    &start_event_id,
                    &error,
                )
                .await;
                return Err(error);
            }
        };

        let mut stale_marked = 0usize;
        let stored = match is_gone {
            Some(_) => {
                self.db
                    .list_knowledge_sources_for_root(&root.root_id)
                    .await?
            }
            None => Vec::new(),
        };
        for source in stored {
            let Some(relative_path) = source.relative_path.as_deref() else {
                continue;
            };
            if source.stale || !is_gone.is_some_and(|is_gone| is_gone(relative_path)) {
                continue;
            }
            self.mark_source_and_code_file_stale(&source.source_id)
                .await?;
            stale_marked += 1;
            self.append_receipt_event(
                ctx,
                KernelEventType::ValidationRecorded,
                "knowledge_source_lifecycle",
                &source.source_id,
                json!({"kind":"source_stale_marked","workspace_id":root.workspace_id,"root_id":root.root_id,"source_id":source.source_id,"relative_path":relative_path,"run_token":run_token}),
            )
            .await?;
        }

        let source_ids = sources.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
        let finished = self
            .build_receipt_event(
                ctx,
                KernelEventType::ValidationRecorded,
                "knowledge_ingestion_run",
                run_token,
                json!({"kind":"ingestion_run_finished","workspace_id":root.workspace_id,"root_id":root.root_id,"run_token":run_token,"files_ingested":sources.len(),"source_ids":source_ids,"stale_marked":stale_marked,"causation_id":start_event_id}),
            )
            .await?;
        if let Some(writer) = index_writer() {
            let mut attempt = 1;
            loop {
                let (_, event) = prepare_event(finished.clone())?;
                match write_index_event(self.db.storage(), writer.clone(), source_ids.clone(), event).await {
                    Err(error) if index_batch_may_run_again(attempt, &error) => {}
                    result => break result?,
                }
                index_batch_pause(attempt).await;
                attempt += 1;
            }
        } else {
            self.db.append_kernel_event(finished).await?;
        }
        Ok(sources)
    }

    async fn persist_clean_code_nav_batch(
        &self,
        ctx: &IngestionContext,
        root: &KnowledgeSourceRoot,
        run_token: &str,
        prepared: &[&PreparedCodeNavFile],
    ) -> IngestionResult<Vec<(String, String)>> {
        let size = if index_writer().is_some() {
            INDEX_PORTION_FILES
        } else {
            prepared.len().max(1)
        };
        let mut sources = Vec::with_capacity(prepared.len());
        for (number, portion) in prepared.chunks(size).enumerate() {
            let mut attempt = 1;
            sources.extend(loop {
                match self
                    .persist_clean_code_nav_batch_once(ctx, root, run_token, number, portion)
                    .await
                {
                    Err(IngestionError::Storage(error))
                        if index_batch_may_run_again(attempt, &error) => {}
                    result => break result?,
                }
                index_batch_pause(attempt).await;
                attempt += 1;
            });
        }
        Ok(sources)
    }

    async fn persist_clean_code_nav_batch_once(
        &self,
        ctx: &IngestionContext,
        root: &KnowledgeSourceRoot,
        run_token: &str,
        portion_number: usize,
        prepared: &[&PreparedCodeNavFile],
    ) -> IngestionResult<Vec<(String, String)>> {
        let writer = index_writer();
        let existing_by_path = if writer.is_some() {
            let paths = prepared
                .iter()
                .map(|file| file.relative_path.clone())
                .collect();
            stored_files(self.db.storage(), &root.workspace_id, &root.root_id, paths).await?
        } else {
            self.db
                .list_knowledge_sources_for_root(&root.root_id)
                .await?
                .into_iter()
                .filter_map(|source| {
                    source
                        .relative_path
                        .map(|relative_path| (relative_path, source.source_id))
                })
                .collect()
        };

        let scope = crate::storage::surreal::current_record_user_scope();
        let mut owned_resources = Vec::new();
        let mut write_fences = Vec::new();
        let mut receipt_payloads = Vec::with_capacity(prepared.len());
        let mut files = Vec::with_capacity(prepared.len());
        let mut sources = Vec::with_capacity(prepared.len());
        for file in prepared {
            let source_id = existing_by_path
                .get(&file.relative_path)
                .cloned()
                .unwrap_or_else(|| new_knowledge_id("KSRC"));
            if writer.is_none() && existing_by_path.contains_key(&file.relative_path) {
                write_fences.extend(index_write_fences(self.db.storage(), &source_id).await?);
            }
            if writer.is_none() && !existing_by_path.contains_key(&file.relative_path) {
                if let Some(resource) = self.db.storage().prepare_owned_index_resource(
                    ResourceKind::KnowledgeSource, &source_id, &root.workspace_id,
                ).await.map_err(|_| IngestionError::Validation("HSK-403-PROTECTED-RESOURCE".into()))? {
                    owned_resources.push(resource);
                }
            }
            let hashes = compute_content_hashes(&file.content);
            let (extractor_id, extractor_version) = extractor_identity(file.extraction.kind);
            let receipt = NewExtractionReceipt {
                workspace_id: root.workspace_id.clone(),
                source_id: source_id.clone(),
                ingestion_run_token: Some(run_token.to_string()),
                extractor_id: extractor_id.to_string(),
                extractor_version: extractor_version.to_string(),
                status: file.extraction.status,
                error_class: file.extraction.error_class,
                error_detail: file.extraction.error_detail.clone(),
                spans_produced: file.extraction.spans.len() as i32,
                spans_failed: file.extraction.spans_failed,
                redaction_count: file.extraction.redaction_count,
                content_hash: file.content_hash.clone(),
                duration_ms: file.duration_ms,
            };
            receipt.validate()?;

            receipt_payloads.push(json!({
                "kind": "extraction_receipt",
                "workspace_id": root.workspace_id,
                "root_id": root.root_id,
                "source_id": source_id,
                "relative_path": file.relative_path,
                "ingestion_kind": file.extraction.kind.map(|kind| kind.as_str()),
                "extractor_id": extractor_id,
                "extractor_version": extractor_version,
                "status": file.extraction.status.as_str(),
                "error_class": file.extraction.error_class.map(|class| class.as_str()),
                "spans_produced": file.extraction.spans.len(),
                "spans_failed": file.extraction.spans_failed,
                "redaction_count": file.extraction.redaction_count,
                "content_hash": file.content_hash,
                "run_token": run_token,
            }));

            let receipt_id = new_ingestion_id("KIRC");
            let mut spans = Vec::with_capacity(file.extraction.spans.len());
            for (span_index, span) in file.extraction.spans.iter().enumerate() {
                super::store::validate_span_redaction(span)?;
                let span_id = new_ingestion_id("KISP");
                spans.push(CleanIngestionSpanWrite {
                    record: RecordId::new("knowledge_ingestion_spans", span_id.clone()),
                    span_id,
                    span_index: span_index as i64,
                    anchor_kind: span.anchor.kind_str().to_string(),
                    anchor: span.anchor.to_json(),
                    byte_start: span.byte_start,
                    byte_end: span.byte_end,
                    content: span.content.clone(),
                    content_hash: hex::encode(Sha256::digest(span.content.as_bytes())),
                    redaction_state: span.redaction.as_str().to_string(),
                    link_candidates: json!(span.link_candidates),
                });
            }
            let mut provenance = json!({
                "discovered_by": "knowledge_ingestion_v1",
                "run_token": run_token,
                "ingestion_kind": file.extraction.kind.map(|kind| kind.as_str()),
                "normalized_text_sha256": hashes.normalized_text_sha256,
                "extractor_id": extractor_id,
                "extractor_version": extractor_version,
            });
            if file.extraction.kind == Some(IngestionSourceKind::GovernanceArtifact) {
                provenance["governance_sub_kind"] = json!(detect_governance_sub_kind(
                    &file.relative_path
                )
                .map(|value| value.as_str()));
            }
            if file.extraction.kind == Some(IngestionSourceKind::OperatorResearchNote) {
                provenance["authority"] = json!("non_normative_context");
            }
            files.push(CleanIngestionFileWrite {
                source: RecordId::new("knowledge_sources", source_id.clone()),
                source_id: source_id.clone(),
                relative_path: file.relative_path.clone(),
                content_hash: file.content_hash.clone(),
                size_bytes: file.size_bytes,
                provenance,
                redaction_state: file.extraction.redaction_state.as_str().to_string(),
                event_receipt: None,
                receipt: RecordId::new("knowledge_ingestion_receipts", receipt_id.clone()),
                receipt_id,
                extractor_id: extractor_id.to_string(),
                extractor_version: extractor_version.to_string(),
                duration_ms: file.duration_ms,
                spans_failed: i64::from(file.extraction.spans_failed),
                redaction_count: i64::from(file.extraction.redaction_count),
                spans,
            });
            sources.push((source_id, file.relative_path.clone()));
        }

        let mut event_builder = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            KernelEventType::ValidationRecorded,
            ctx.actor.clone(),
        )
        .aggregate("knowledge_ingestion_batch", run_token)
        .idempotency_key(format!(
            "knowledge-ingestion-batch:{}:{run_token}:{portion_number}",
            root.root_id
        ))
        .source_component("knowledge_ingestion")
        .payload(scoped_index_payload(self.db.storage(), json!({
            "kind": "extraction_receipt_batch",
            "workspace_id": root.workspace_id,
            "root_id": root.root_id,
            "run_token": run_token,
            "file_count": files.len(),
            "receipts": receipt_payloads,
        })).await?);
        if let Some(correlation_id) = &ctx.correlation_id {
            event_builder = event_builder.correlation_id(correlation_id.clone());
        }
        let batch_event = event_builder
            .build()
            .map_err(|error| IngestionError::Kernel(error.to_string()))?;
        let ledger_started = Instant::now();
        let (stored_event, mut event) = if scope.is_some() {
            let (stored, write) = prepare_event(batch_event).map_err(IngestionError::from)?;
            (stored, Some(write))
        } else {
            (append(self.db.storage(), batch_event).await.map_err(IngestionError::from)?, None)
        };
        tracing::info!(
            target: "handshake_core::code_nav_index",
            stage = "persist_clean_ingestion_batch.event_ledger",
            workspace_id = root.workspace_id,
            files = files.len(),
            stage_elapsed_ms = ledger_started.elapsed().as_millis() as u64,
            "knowledge_ingestion_batch_stage_completed"
        );
        let stored_event = RecordId::new("kernel_event_ledger", stored_event.event_id);
        for file in &mut files {
            file.event_receipt = Some(stored_event.clone());
        }

        let workspace = RecordId::new("workspaces", root.workspace_id.clone());
        let source_root = RecordId::new("knowledge_source_roots", root.root_id.clone());
        let mut source_rows = Vec::with_capacity(files.len());
        let mut receipt_rows = Vec::with_capacity(files.len());
        let span_count = files.iter().map(|file| file.spans.len()).sum();
        let mut span_rows = Vec::with_capacity(span_count);
        for file in files {
            let CleanIngestionFileWrite {
                source,
                source_id,
                relative_path,
                content_hash,
                size_bytes,
                provenance,
                redaction_state,
                event_receipt,
                receipt,
                receipt_id,
                extractor_id,
                extractor_version,
                duration_ms,
                spans_failed,
                redaction_count,
                spans,
            } = file;
            let event_receipt = event_receipt.ok_or_else(|| {
                IngestionError::from(crate::storage::StorageError::Database(
                    "clean ingestion batch is missing its EventLedger receipt".to_owned(),
                ))
            })?;
            source_rows.push(CleanIngestionSourceRow {
                created_in_session_id: scope.as_ref().map(|scope| RecordId::new("authenticated_sessions", scope.session_id.clone())),
                id: source.clone(),
                source_id: source_id.clone(),
                workspace_id: workspace.clone(),
                root_id: source_root.clone(),
                source_kind: "file".to_owned(),
                relative_path,
                content_hash: content_hash.clone(),
                size_bytes,
                provenance,
                permission_scope: "workspace".to_owned(),
                redaction_state,
                parser_status: "parsed".to_owned(),
                extraction_status: "extracted".to_owned(),
                stale: false,
                last_index_receipt_event_id: if scope.is_some() && writer.is_none() { None } else { Some(event_receipt.clone()) },
            });
            receipt_rows.push(CleanIngestionReceiptRow {
                id: receipt.clone(),
                receipt_id,
                workspace_id: workspace.clone(),
                source_id: source.clone(),
                ingestion_run_token: run_token.to_owned(),
                extractor_id,
                extractor_version,
                status: "success".to_owned(),
                error_class: None,
                error_detail: None,
                spans_produced: spans.len() as i64,
                spans_failed,
                redaction_count,
                content_hash,
                duration_ms,
                receipt_event_id: event_receipt,
            });
            for span in spans {
                span_rows.push(CleanIngestionSpanRow {
                    id: span.record,
                    span_id: span.span_id,
                    workspace_id: workspace.clone(),
                    source_id: source.clone(),
                    receipt_id: receipt.clone(),
                    span_index: span.span_index,
                    anchor_kind: span.anchor_kind,
                    anchor: span.anchor,
                    byte_start: span.byte_start,
                    byte_end: span.byte_end,
                    content: span.content,
                    content_hash: span.content_hash,
                    redaction_state: span.redaction_state,
                    link_candidates: span.link_candidates,
                });
            }
        }
        let projection_started = Instant::now();
        if let Some(writer) = writer {
            let portion = IndexPortion {
                workspace_id: Some(root.workspace_id.clone()),
                sources: source_rows
                    .iter()
                    .map(|row| PortionSource {
                        id: row.id.clone(),
                        file: Some((row.root_id.clone(), row.relative_path.clone())),
                        stored: existing_by_path.contains_key(&row.relative_path),
                    })
                    .collect(),
                event: event.take(),
                ..IndexPortion::default()
            };
            let (stored_sources, new_sources) = source_rows
                .into_iter()
                .partition(|row| existing_by_path.contains_key(&row.relative_path));
            let bindings = IngestedPortionBindings {
                new_sources,
                stored_sources,
                receipts: receipt_rows,
                spans: span_rows,
            };
            write_index_portion(
                self.db.storage(),
                writer,
                portion,
                WRITE_INGESTED_PORTION,
                bindings,
            )
            .await?;
        } else {
            let bindings = CleanIngestionBatchBindings {
                owned_resources,
                events: event.into_iter().map(LedgerBulkInsert::from).collect(),
                write_fences,
                receipt_event: stored_event.clone(),
                sources: source_rows,
                receipts: receipt_rows,
                spans: span_rows,
            };
            let _ = self
                .db
                .storage()
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .query_values::<surrealdb::types::Value, _>(PERSIST_CLEAN_INGESTION_BATCH, bindings)
                            .await
                    })
                })
                .await
                .map_err(crate::storage::StorageError::from)?;
        }
        tracing::info!(
            target: "handshake_core::code_nav_index",
            stage = "persist_clean_ingestion_batch.projection",
            workspace_id = root.workspace_id,
            files = sources.len(),
            stage_elapsed_ms = projection_started.elapsed().as_millis() as u64,
            "knowledge_ingestion_batch_stage_completed"
        );
        Ok(sources)
    }

    /// Append one ingestion EventLedger receipt event.
    pub(crate) async fn append_receipt_event(
        &self,
        ctx: &IngestionContext,
        event_type: KernelEventType,
        aggregate_type: &str,
        aggregate_id: &str,
        payload: serde_json::Value,
    ) -> IngestionResult<String> {
        let event = self
            .build_receipt_event(ctx, event_type, aggregate_type, aggregate_id, payload)
            .await?;
        let stored = self.db.append_kernel_event(event).await?;
        Ok(stored.event_id)
    }

    async fn build_receipt_event(
        &self,
        ctx: &IngestionContext,
        event_type: KernelEventType,
        aggregate_type: &str,
        aggregate_id: &str,
        payload: serde_json::Value,
    ) -> IngestionResult<NewKernelEvent> {
        let payload = scoped_index_payload(self.db.storage(), payload).await?;
        let mut builder = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            event_type,
            ctx.actor.clone(),
        )
        .aggregate(aggregate_type, aggregate_id)
        .source_component("knowledge_ingestion")
        .payload(payload);
        if let Some(correlation_id) = &ctx.correlation_id {
            builder = builder.correlation_id(correlation_id.clone());
        }
        builder
            .build()
            .map_err(|err| IngestionError::Kernel(err.to_string()))
    }

    /// Close an ingestion pass with a durable terminal failure receipt. This
    /// is deliberately best-effort: the original storage/IO error remains the
    /// caller-visible failure, while a healthy ledger records that the started
    /// pass did not finish successfully.
    async fn append_ingestion_failure_receipt(
        &self,
        ctx: &IngestionContext,
        root: &KnowledgeSourceRoot,
        run_token: &str,
        start_event_id: &str,
        error: &IngestionError,
    ) {
        let payload = match scoped_index_payload(self.db.storage(), json!({
            "kind": "ingestion_run_failed", "workspace_id": root.workspace_id,
            "root_id": root.root_id, "run_token": run_token, "error": error.to_string(),
        })).await { Ok(payload) => payload, Err(_) => return };
        let mut builder = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            KernelEventType::ValidationRecorded,
            ctx.actor.clone(),
        )
        .aggregate("knowledge_ingestion_run", run_token)
        .causation_id(start_event_id.to_string())
        .source_component("knowledge_ingestion")
        .payload(payload);
        if let Some(correlation_id) = &ctx.correlation_id {
            builder = builder.correlation_id(correlation_id.clone());
        }
        if let Ok(event) = builder.build() {
            let _ = self.db.append_kernel_event(event).await;
        }
    }

    /// MT-081: enforce the workspace root allowlist, persist the decision
    /// (durable row + EventLedger receipt), then register the root through
    /// the storage layer. Denials return a typed error carrying the durable
    /// decision id — never a silent skip.
    pub async fn register_root(
        &self,
        ctx: &IngestionContext,
        request: RootRegistrationRequest,
    ) -> IngestionResult<(KnowledgeSourceRoot, PolicyDecision)> {
        ctx.validate()?;
        let candidate_path =
            crate::storage::knowledge::normalize_repo_relative_path(&request.repo_relative_path)?;

        let stored_policy = self
            .store
            .get_active_root_policy(&request.workspace_id)
            .await?;
        let (policy_id, policy) = match &stored_policy {
            Some(stored) => (Some(stored.policy_id.clone()), stored.policy.clone()),
            None => (None, RootRegistrationPolicy::default()),
        };
        let compiled = CompiledRootPolicy::compile(policy)?;
        let verdict = compiled.evaluate(
            &candidate_path,
            request.root_kind,
            request.operator_approved,
        );

        let event_id = self
            .append_receipt_event(
                ctx,
                KernelEventType::ValidationRecorded,
                "knowledge_root_registration",
                if candidate_path.is_empty() {
                    "."
                } else {
                    &candidate_path
                },
                json!({
                    "kind": "root_registration_policy_decision",
                    "workspace_id": request.workspace_id,
                    "candidate_path": candidate_path,
                    "root_kind": request.root_kind.as_str(),
                    "verdict": verdict.kind.as_str(),
                    "matched_pattern": verdict.matched_pattern,
                    "operator_approved": request.operator_approved,
                    "policy_id": policy_id,
                }),
            )
            .await?;

        let decision = self
            .store
            .record_policy_decision(NewPolicyDecision {
                workspace_id: request.workspace_id.clone(),
                policy_id,
                candidate_path: candidate_path.clone(),
                root_kind: request.root_kind.as_str().to_string(),
                verdict: verdict.kind,
                matched_pattern: verdict.matched_pattern.clone(),
                operator_approved: request.operator_approved,
                actor_kind: ctx.actor.actor_kind().to_string(),
                actor_id: ctx.actor.actor_id().to_string(),
                receipt_event_id: Some(event_id),
            })
            .await?;

        if !verdict.kind.is_allowed() {
            return Err(IngestionError::PolicyDenied {
                verdict: verdict.kind,
                candidate_path,
                matched_pattern: verdict.matched_pattern,
                decision_id: decision.decision_id,
            });
        }

        let root = self
            .db
            .create_knowledge_source_root(NewKnowledgeSourceRoot {
                workspace_id: request.workspace_id,
                display_name: request.display_name,
                root_kind: request.root_kind,
                repo_relative_path: candidate_path,
                allowlist_policy: request.file_allowlist_policy,
                indexing_eligibility: KnowledgeIndexingEligibility::Eligible,
            })
            .await?;
        Ok((root, decision))
    }

    /// Ingest one file payload under a registered root: the full
    /// MT-082..MT-092 pipeline. Pure extraction first, then durable
    /// persistence (source upsert through the storage layer, receipt + ledger
    /// event, spans, rollup statuses, repair enqueue).
    pub async fn ingest_file_bytes(
        &self,
        ctx: &IngestionContext,
        root: &KnowledgeSourceRoot,
        relative_path: &str,
        bytes: &[u8],
        run_token: &str,
        limits: &IngestionLimits,
        suppress_repair: bool,
    ) -> IngestionResult<FileIngestOutcome> {
        ctx.validate()?;
        let normalized = normalize_source_relative_path(relative_path)?;
        let hashes = compute_content_hashes(bytes);
        let started = Instant::now();
        let extraction = run_extraction(root.root_kind, &normalized, bytes, &hashes, limits);
        let duration_ms = started.elapsed().as_millis() as i64;
        self.persist_attempt(
            ctx,
            root,
            &normalized,
            &hashes,
            bytes.len() as i64,
            run_token,
            extraction,
            duration_ms,
            suppress_repair,
        )
        .await
    }

    /// Ingest a file from disk. Oversize files (per metadata) are
    /// stream-hashed (bounded memory, never loaded whole) and recorded as
    /// typed deferrals (MT-092 no-OOM guarantee).
    #[allow(clippy::too_many_arguments)]
    async fn ingest_file_from_disk(
        &self,
        ctx: &IngestionContext,
        root: &KnowledgeSourceRoot,
        relative_path: &str,
        absolute_path: &Path,
        size_bytes: u64,
        run_token: &str,
        limits: &IngestionLimits,
        suppress_repair: bool,
    ) -> IngestionResult<FileIngestOutcome> {
        let normalized = normalize_source_relative_path(relative_path)?;
        let kind = detect_kind(root.root_kind, &normalized);
        let byte_limit = kind
            .map(|k| limits.byte_limit_for(k))
            .unwrap_or(limits.max_bytes);

        if size_bytes > byte_limit {
            // Stream-hash without loading the file (same SHA-256 authority).
            let raw_sha256 = stream_sha256(absolute_path)?;
            let hashes = ContentHashes {
                raw_sha256,
                normalized_text_sha256: None,
                is_text: false,
            };
            let deferral_detail = json!({
                "reason": "oversize_bytes",
                "limit": byte_limit,
                "actual": size_bytes,
            });
            let extraction = ExtractionOutput {
                kind,
                status: ExtractionStatus::Deferred,
                error_class: Some(IngestionErrorClass::Oversize),
                error_detail: Some(deferral_detail),
                spans: Vec::new(),
                spans_failed: 0,
                redaction_count: 0,
                redaction_state: KnowledgeRedactionState::None,
            };
            return self
                .persist_attempt(
                    ctx,
                    root,
                    &normalized,
                    &hashes,
                    size_bytes as i64,
                    run_token,
                    extraction,
                    0,
                    suppress_repair,
                )
                .await;
        }

        let bytes = std::fs::read(absolute_path).map_err(|err| IngestionError::Io {
            path: absolute_path.display().to_string(),
            detail: err.to_string(),
        })?;
        self.ingest_file_bytes(
            ctx,
            root,
            &normalized,
            &bytes,
            run_token,
            limits,
            suppress_repair,
        )
        .await
    }

    /// Persist one extraction attempt: source upsert THROUGH the storage
    /// layer, EventLedger receipt event, receipt row, span replacement,
    /// per-source rollup statuses, repair-queue enqueue.
    #[allow(clippy::too_many_arguments)]
    async fn persist_attempt(
        &self,
        ctx: &IngestionContext,
        root: &KnowledgeSourceRoot,
        normalized_path: &str,
        hashes: &ContentHashes,
        size_bytes: i64,
        run_token: &str,
        extraction: ExtractionOutput,
        duration_ms: i64,
        suppress_repair: bool,
    ) -> IngestionResult<FileIngestOutcome> {
        companion::require_filesystem_root(root)?;
        let (extractor_id, extractor_version) = extractor_identity(extraction.kind);
        let mut provenance = json!({
            "discovered_by": "knowledge_ingestion_v1",
            "run_token": run_token,
            "ingestion_kind": extraction.kind.map(|k| k.as_str()),
            "normalized_text_sha256": hashes.normalized_text_sha256,
        });
        if extraction.kind == Some(IngestionSourceKind::GovernanceArtifact) {
            provenance["governance_sub_kind"] =
                json!(detect_governance_sub_kind(normalized_path).map(|s| s.as_str()));
        }
        if extraction.kind == Some(IngestionSourceKind::OperatorResearchNote) {
            // MT-090: operator research notes are context, not authority,
            // until a spec enrichment promotes them.
            provenance["authority"] = json!("non_normative_context");
        }

        let source = self
            .db
            .upsert_knowledge_source(NewKnowledgeSource {
                workspace_id: root.workspace_id.clone(),
                root_id: Some(root.root_id.clone()),
                source_kind: KnowledgeSourceKind::File,
                relative_path: Some(normalized_path.to_string()),
                asset_id: None,
                loom_block_id: None,
                document_id: None,
                content_hash: hashes.raw_sha256.clone(),
                size_bytes: Some(size_bytes),
                provenance,
                permission_scope: KnowledgePermissionScope::Workspace,
                redaction_state: extraction.redaction_state,
                source_modified_at: None,
            })
            .await?;

        let event_id = self
            .append_receipt_event(
                ctx,
                KernelEventType::ValidationRecorded,
                "knowledge_ingestion_receipt",
                &source.source_id,
                json!({
                    "kind": "extraction_receipt",
                    "workspace_id": root.workspace_id,
                    "root_id": root.root_id,
                    "source_id": source.source_id,
                    "relative_path": normalized_path,
                    "ingestion_kind": extraction.kind.map(|k| k.as_str()),
                    "extractor_id": extractor_id,
                    "extractor_version": extractor_version,
                    "status": extraction.status.as_str(),
                    "error_class": extraction.error_class.map(|c| c.as_str()),
                    "spans_produced": extraction.spans.len(),
                    "spans_failed": extraction.spans_failed,
                    "redaction_count": extraction.redaction_count,
                    "content_hash": hashes.raw_sha256,
                    "run_token": run_token,
                }),
            )
            .await?;

        let receipt = self
            .store
            .record_extraction_receipt(
                NewExtractionReceipt {
                    workspace_id: root.workspace_id.clone(),
                    source_id: source.source_id.clone(),
                    ingestion_run_token: Some(run_token.to_string()),
                    extractor_id: extractor_id.to_string(),
                    extractor_version: extractor_version.to_string(),
                    status: extraction.status,
                    error_class: extraction.error_class,
                    error_detail: extraction.error_detail.clone(),
                    spans_produced: extraction.spans.len() as i32,
                    spans_failed: extraction.spans_failed,
                    redaction_count: extraction.redaction_count,
                    content_hash: hashes.raw_sha256.clone(),
                    duration_ms,
                },
                Some(&event_id),
            )
            .await?;

        let stored_spans = if extraction.spans.is_empty() {
            Vec::new()
        } else {
            self.store
                .replace_source_spans(
                    &root.workspace_id,
                    &source.source_id,
                    &receipt.receipt_id,
                    &extraction.spans,
                )
                .await?
        };

        // Per-source rollup (storage layer): deferred attempts leave the
        // source pending; everything else lands a terminal parser/extraction
        // status plus the FK-bound ledger receipt.
        let source = match extraction.status {
            ExtractionStatus::Deferred => source,
            ExtractionStatus::Success | ExtractionStatus::Partial => {
                self.db
                    .record_knowledge_source_index_receipt(
                        &source.source_id,
                        KnowledgeParserStatus::Parsed,
                        KnowledgeExtractionStatus::Extracted,
                        &event_id,
                    )
                    .await?
            }
            ExtractionStatus::Failed => {
                self.db
                    .record_knowledge_source_index_receipt(
                        &source.source_id,
                        KnowledgeParserStatus::Failed,
                        KnowledgeExtractionStatus::Failed,
                        &event_id,
                    )
                    .await?
            }
            ExtractionStatus::Skipped | ExtractionStatus::Blocked => {
                self.db
                    .record_knowledge_source_index_receipt(
                        &source.source_id,
                        KnowledgeParserStatus::Skipped,
                        KnowledgeExtractionStatus::Skipped,
                        &event_id,
                    )
                    .await?
            }
        };

        let repair = if !suppress_repair {
            match (extraction.status, extraction.error_class) {
                (
                    ExtractionStatus::Failed
                    | ExtractionStatus::Partial
                    | ExtractionStatus::Deferred,
                    Some(class),
                ) if class.is_repairable() => Some(
                    self.store
                        .enqueue_repair(NewRepairEntry {
                            workspace_id: root.workspace_id.clone(),
                            source_id: source.source_id.clone(),
                            receipt_id: Some(receipt.receipt_id.clone()),
                            reason_class: RepairReason::Extraction(class),
                            reason_detail: extraction
                                .error_detail
                                .clone()
                                .unwrap_or_else(|| json!({})),
                            max_attempts: 3,
                            enqueue_event_id: Some(event_id.clone()),
                        })
                        .await?,
                ),
                _ => None,
            }
        } else {
            None
        };

        Ok(FileIngestOutcome {
            source,
            receipt,
            spans: stored_spans,
            repair,
        })
    }

    /// MT-093 + orchestration: run a full ingestion pass over a registered
    /// root anchored at `fs_anchor` (the machine-local checkout root —
    /// runtime configuration, never stored authority). Walks eligible files,
    /// ingests each, then detects deleted/moved sources (stale markers +
    /// events, no hard deletes).
    pub async fn run_ingestion_pass(
        &self,
        ctx: &IngestionContext,
        root_id: &str,
        fs_anchor: &Path,
        limits: &IngestionLimits,
    ) -> IngestionResult<IngestionPassSummary> {
        ctx.validate()?;
        let root =
            self.db
                .get_knowledge_source_root(root_id)
                .await?
                .ok_or(IngestionError::Storage(
                    crate::storage::StorageError::NotFound("knowledge source root"),
                ))?;
        companion::require_filesystem_root(&root)?;
        if root.indexing_eligibility != KnowledgeIndexingEligibility::Eligible {
            return Err(IngestionError::Validation(format!(
                "root {root_id} is not eligible for indexing ({})",
                root.indexing_eligibility.as_str()
            )));
        }

        let run_token = new_ingestion_id("KIRUN");
        let start_event_id = self
            .append_receipt_event(
                ctx,
                KernelEventType::ValidationRecorded,
                "knowledge_ingestion_run",
                &run_token,
                json!({
                    "kind": "ingestion_run_started",
                    "workspace_id": root.workspace_id,
                    "root_id": root.root_id,
                    "run_token": run_token,
                }),
            )
            .await?;

        let root_dir = if root.repo_relative_path.is_empty() {
            fs_anchor.to_path_buf()
        } else {
            fs_anchor.join(&root.repo_relative_path)
        };
        if !root_dir.is_dir() {
            let error = IngestionError::Io {
                path: root_dir.display().to_string(),
                detail: "registered root does not exist on disk under the runtime anchor"
                    .to_string(),
            };
            self.append_ingestion_failure_receipt(ctx, &root, &run_token, &start_event_id, &error)
                .await;
            return Err(error);
        }

        let file_filter = compile_file_allowlist(&root.allowlist_policy)?;
        let mut walked: Vec<(String, PathBuf, u64)> = Vec::new();
        let mut walk_errors: Vec<String> = Vec::new();
        walk_files(&root_dir, &root_dir, &mut walked, &mut walk_errors);

        let mut outcomes: Vec<FileIngestOutcome> = Vec::new();
        let mut skipped_by_allowlist = 0usize;
        let mut invalid_paths: Vec<String> = Vec::new();
        let mut ingest_inputs: Vec<(String, PathBuf, u64)> = Vec::new();
        for (rel_path, abs_path, size) in walked {
            let normalized = match normalize_source_relative_path(&rel_path) {
                Ok(normalized) => normalized,
                Err(err) => {
                    invalid_paths.push(format!("{rel_path}: {err}"));
                    continue;
                }
            };
            if !file_filter.allows(&normalized) {
                skipped_by_allowlist += 1;
                continue;
            }
            ingest_inputs.push((normalized, abs_path, size));
        }

        // Extraction and persistence are independent per source. Keep the
        // canonical walk, allowlist, and stale-source reconciliation ordered,
        // but overlap bounded file work so a large codebase does not spend the
        // whole route serially waiting on one pooled connection at a time.
        // Every future is drained before the first error is returned; this
        // prevents fail-fast cancellation from leaving sibling source writes
        // half-completed or receipts missing.
        let engine = Arc::new(self.clone());
        let context = ctx.clone();
        let root_for_tasks = root.clone();
        let run_token_for_tasks = run_token.clone();
        let limits_for_tasks = *limits;
        let ingestion_concurrency = crate::storage::configured_surreal_operation_concurrency();
        let ingest_results = stream::iter(ingest_inputs)
            .map(|(normalized, abs_path, size)| {
                let engine = engine.clone();
                let context = context.clone();
                let root = root_for_tasks.clone();
                let run_token = run_token_for_tasks.clone();
                async move {
                    engine
                        .ingest_file_from_disk(
                            &context,
                            &root,
                            &normalized,
                            &abs_path,
                            size,
                            &run_token,
                            &limits_for_tasks,
                            false,
                        )
                        .await
                }
            })
            .buffer_unordered(ingestion_concurrency)
            .collect::<Vec<_>>()
            .await;
        let mut first_ingestion_error = None;
        for result in ingest_results {
            match result {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => {
                    first_ingestion_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_ingestion_error {
            self.append_ingestion_failure_receipt(ctx, &root, &run_token, &start_event_id, &error)
                .await;
            return Err(error);
        }

        // MT-093: deleted/moved detection over the storage layer.
        let seen_paths: HashSet<String> = outcomes
            .iter()
            .filter_map(|o| o.source.relative_path.clone())
            .collect();
        let existing = self
            .db
            .list_knowledge_sources_for_root(&root.root_id)
            .await?;
        let mut stale_marked: Vec<StaleSourceMark> = Vec::new();
        for source in existing {
            let Some(path) = source.relative_path.clone() else {
                continue;
            };
            if seen_paths.contains(&path) || source.stale {
                continue;
            }
            // Same content at a new path => moved; otherwise deleted.
            let moved_to = outcomes
                .iter()
                .find(|o| {
                    o.source.content_hash == source.content_hash
                        && o.source.source_id != source.source_id
                })
                .and_then(|o| o.source.relative_path.clone());
            let disposition = if moved_to.is_some() {
                "moved"
            } else {
                "deleted"
            };
            self.mark_source_and_code_file_stale(&source.source_id)
                .await?;
            let event_id = self
                .append_receipt_event(
                    ctx,
                    KernelEventType::ValidationRecorded,
                    "knowledge_source_lifecycle",
                    &source.source_id,
                    json!({
                        "kind": "source_stale_marked",
                        "disposition": disposition,
                        "workspace_id": root.workspace_id,
                        "root_id": root.root_id,
                        "source_id": source.source_id,
                        "relative_path": path,
                        "moved_to": moved_to,
                        "run_token": run_token,
                    }),
                )
                .await?;
            stale_marked.push(StaleSourceMark {
                source_id: source.source_id,
                relative_path: path,
                disposition: disposition.to_string(),
                moved_to,
                event_id,
            });
        }

        let summary_counts = json!({
            "files_ingested": outcomes.len(),
            "skipped_by_allowlist": skipped_by_allowlist,
            "invalid_paths": invalid_paths.len(),
            "walk_errors": walk_errors.len(),
            "stale_marked": stale_marked.len(),
            "success": count_status(&outcomes, ExtractionStatus::Success),
            "partial": count_status(&outcomes, ExtractionStatus::Partial),
            "failed": count_status(&outcomes, ExtractionStatus::Failed),
            "deferred": count_status(&outcomes, ExtractionStatus::Deferred),
            "skipped": count_status(&outcomes, ExtractionStatus::Skipped),
            "blocked": count_status(&outcomes, ExtractionStatus::Blocked),
        });
        let finish_event_id = {
            let mut builder = NewKernelEvent::builder(
                ctx.kernel_task_run_id.clone(),
                ctx.session_run_id.clone(),
                KernelEventType::ValidationRecorded,
                ctx.actor.clone(),
            )
            .aggregate("knowledge_ingestion_run", run_token.clone())
            .causation_id(start_event_id.clone())
            .source_component("knowledge_ingestion")
            .payload(json!({
                "kind": "ingestion_run_finished",
                "workspace_id": root.workspace_id,
                "root_id": root.root_id,
                "run_token": run_token,
                "counts": summary_counts,
            }));
            if let Some(correlation_id) = &ctx.correlation_id {
                builder = builder.correlation_id(correlation_id.clone());
            }
            let event = builder
                .build()
                .map_err(|err| IngestionError::Kernel(err.to_string()))?;
            self.db.append_kernel_event(event).await?.event_id
        };

        Ok(IngestionPassSummary {
            run_token,
            root_id: root.root_id,
            workspace_id: root.workspace_id,
            outcomes,
            stale_marked,
            skipped_by_allowlist,
            invalid_paths,
            walk_errors,
            start_event_id,
            finish_event_id,
        })
    }

    /// MT-094: retry one repair-queue entry. Claims the attempt (budgeted),
    /// re-runs the ingest for the source's file, settles the entry
    /// (resolved / requeued / dead-lettered) and returns both.
    pub async fn retry_repair(
        &self,
        ctx: &IngestionContext,
        repair_id: &str,
        fs_anchor: &Path,
        limits: &IngestionLimits,
    ) -> IngestionResult<(RepairEntry, Option<FileIngestOutcome>)> {
        ctx.validate()?;
        let entry = self.store.begin_repair_attempt(repair_id).await?;
        let source = self
            .db
            .get_knowledge_source(&entry.source_id)
            .await?
            .ok_or(IngestionError::Storage(
                crate::storage::StorageError::NotFound("knowledge source for repair entry"),
            ))?;
        let root_id = source
            .root_id
            .clone()
            .ok_or_else(|| IngestionError::Validation("repair source has no root".to_string()))?;
        let root =
            self.db
                .get_knowledge_source_root(&root_id)
                .await?
                .ok_or(IngestionError::Storage(
                    crate::storage::StorageError::NotFound("root for repair entry"),
                ))?;
        let relative_path = source.relative_path.clone().ok_or_else(|| {
            IngestionError::Validation("repair source has no relative path".to_string())
        })?;

        let root_dir = if root.repo_relative_path.is_empty() {
            fs_anchor.to_path_buf()
        } else {
            fs_anchor.join(&root.repo_relative_path)
        };
        let absolute = root_dir.join(&relative_path);
        let metadata = match std::fs::metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(err) => {
                // File vanished: the entry stays open (or dead-letters) with
                // a missing-asset reason.
                let settled = self
                    .store
                    .settle_repair_attempt(
                        repair_id,
                        RepairAttemptOutcome::FailedAgain {
                            receipt_id: None,
                            reason_detail: json!({
                                "reason": "MISSING_ASSET",
                                "path": relative_path,
                                "io_error": err.to_string(),
                            }),
                        },
                    )
                    .await?;
                return Ok((settled, None));
            }
        };

        let outcome = self
            .ingest_file_from_disk(
                ctx,
                &root,
                &relative_path,
                &absolute,
                metadata.len(),
                &format!("KIRETRY-{}", entry.attempts),
                limits,
                true,
            )
            .await?;

        let settled = match outcome.receipt.status {
            // Partial resolves too: the retry produced spans and the
            // residual loss is documented on the receipt — keeping the entry
            // open would loop forever on identical content.
            ExtractionStatus::Success | ExtractionStatus::Partial => {
                self.store
                    .settle_repair_attempt(
                        repair_id,
                        RepairAttemptOutcome::Resolved {
                            resolved_receipt_id: outcome.receipt.receipt_id.clone(),
                        },
                    )
                    .await?
            }
            _ => {
                self.store
                    .settle_repair_attempt(
                        repair_id,
                        RepairAttemptOutcome::FailedAgain {
                            receipt_id: Some(outcome.receipt.receipt_id.clone()),
                            reason_detail: outcome
                                .receipt
                                .error_detail
                                .clone()
                                .unwrap_or_else(|| json!({})),
                        },
                    )
                    .await?
            }
        };
        Ok((settled, Some(outcome)))
    }
}

// ---------------------------------------------------------------------------
// Pure extraction phase (no DB).
// ---------------------------------------------------------------------------

/// Outcome of the pure extraction phase.
#[derive(Clone)]
struct ExtractionOutput {
    kind: Option<IngestionSourceKind>,
    status: ExtractionStatus,
    error_class: Option<IngestionErrorClass>,
    error_detail: Option<Value>,
    spans: Vec<ExtractedSpan>,
    spans_failed: i32,
    redaction_count: i32,
    redaction_state: KnowledgeRedactionState,
}

impl ExtractionOutput {
    fn failure(
        kind: Option<IngestionSourceKind>,
        status: ExtractionStatus,
        class: IngestionErrorClass,
        detail: Value,
    ) -> Self {
        Self {
            kind,
            status,
            error_class: Some(class),
            error_detail: Some(detail),
            spans: Vec::new(),
            spans_failed: 0,
            redaction_count: 0,
            redaction_state: KnowledgeRedactionState::None,
        }
    }
}

/// Extractor identity per kind (recorded on receipts; version-bumped when
/// extractor behavior changes).
fn extractor_identity(kind: Option<IngestionSourceKind>) -> (&'static str, &'static str) {
    match kind {
        Some(IngestionSourceKind::Pdf) => (PDF_EXTRACTOR_ID, PDF_EXTRACTOR_VERSION),
        Some(IngestionSourceKind::MediaTranscript) => ("media_transcript", "v1"),
        Some(IngestionSourceKind::GovernanceArtifact) => ("governance_artifact", "v1"),
        Some(IngestionSourceKind::OperatorResearchNote) => ("operator_research_note", "v1"),
        Some(IngestionSourceKind::MarkdownText) => ("markdown_text", "v1"),
        Some(IngestionSourceKind::CodeFile) => ("code_file_windows", "v1"),
        Some(IngestionSourceKind::RichDocument) => ("rich_document", "v1"),
        Some(IngestionSourceKind::ExternalImport) => ("external_import_stat", "v1"),
        None => ("kind_detector", "v1"),
    }
}

/// Fixed-window line spans for code files (120 lines per span).
fn code_spans(text: &str) -> Vec<ExtractedSpan> {
    const WINDOW: usize = 120;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut byte_cursor = 0usize;
    // Pre-compute line byte offsets.
    let mut offsets = Vec::with_capacity(lines.len() + 1);
    for line in &lines {
        offsets.push(byte_cursor);
        byte_cursor += line.len() + 1; // '\n'
    }
    offsets.push(text.len());

    for window_start in (0..lines.len()).step_by(WINDOW) {
        let window_end = (window_start + WINDOW).min(lines.len());
        let content = lines[window_start..window_end].join("\n");
        if content.trim().is_empty() {
            continue;
        }
        let byte_start = offsets[window_start] as i64;
        let byte_end = (offsets[window_end].min(text.len())) as i64;
        spans.push(
            ExtractedSpan::new(
                SpanAnchor::LineRange {
                    line_start: (window_start + 1) as u32,
                    line_end: window_end as u32,
                    heading_path: Vec::new(),
                },
                content,
            )
            .with_bytes(byte_start, byte_end),
        );
    }
    spans
}

/// Apply the MT-091 redaction pass over extracted spans using WHOLE-FILE
/// findings (#1 cross-span boundary fix). Spans carry their byte offset into
/// the original scanned text; whole-file findings are mapped onto each span's
/// byte range so a secret that STRADDLES a window boundary — and therefore
/// matches no per-window re-scan — is still excised from every span it
/// touches. Spans WITHOUT byte offsets (PDF pages, transcript cues, JSON
/// pointers) are natural units extracted from their own text and fall back to
/// a per-span scan. Returns the total redaction count.
fn redact_spans(spans: &mut [ExtractedSpan], whole_file: &SecretScanReport) -> i32 {
    let mut total = 0i32;
    for span in spans.iter_mut() {
        match span.byte_start {
            Some(byte_start) if byte_start >= 0 => {
                let outcome = redact_span_with_whole_file_findings(
                    &span.content,
                    byte_start as usize,
                    whole_file,
                );
                if outcome.redactions > 0 {
                    total += outcome.redactions as i32;
                    span.content = outcome.content;
                    span.redaction = SpanRedaction::Redacted;
                }
            }
            // No source-byte mapping: scan the span's own content directly.
            _ => {
                let report = scan_text(&span.content);
                if !report.is_clean() {
                    total += report.redaction_count() as i32;
                    span.content = redact_text(&span.content, &report);
                    span.redaction = SpanRedaction::Redacted;
                }
            }
        }
    }
    total
}

/// The pure extraction pipeline: kind detection, backpressure, secret
/// preflight, per-kind span extraction, span-level redaction.
fn run_extraction(
    root_kind: KnowledgeRootKind,
    normalized_path: &str,
    bytes: &[u8],
    hashes: &ContentHashes,
    limits: &IngestionLimits,
) -> ExtractionOutput {
    let Some(kind) = detect_kind(root_kind, normalized_path) else {
        return ExtractionOutput::failure(
            None,
            ExtractionStatus::Skipped,
            IngestionErrorClass::UnsupportedFormat,
            json!({"path": normalized_path, "reason": "no ingestion kind claims this file"}),
        );
    };
    let spec = spec_for(kind);

    if let Err(deferral) = limits.check_size(kind, bytes.len() as u64) {
        return ExtractionOutput::failure(
            Some(kind),
            ExtractionStatus::Deferred,
            IngestionErrorClass::Oversize,
            deferral.detail_json(),
        );
    }

    // Text decode + whole-file secret preflight for text-based kinds.
    let text: Option<&str> = if hashes.is_text {
        // Safe: is_text == valid UTF-8 (computed by compute_content_hashes).
        std::str::from_utf8(bytes).ok()
    } else {
        None
    };

    let needs_text = !matches!(
        kind,
        IngestionSourceKind::Pdf | IngestionSourceKind::ExternalImport
    );
    let Some(text) = text.or(if needs_text { None } else { Some("") }) else {
        return ExtractionOutput::failure(
            Some(kind),
            ExtractionStatus::Failed,
            IngestionErrorClass::ParseError,
            json!({"reason": "binary content where text was required", "kind": kind.as_str()}),
        );
    };

    if needs_text {
        if let Err(deferral) = limits.check_lines(text.lines().count() as u64) {
            return ExtractionOutput::failure(
                Some(kind),
                ExtractionStatus::Deferred,
                IngestionErrorClass::Oversize,
                deferral.detail_json(),
            );
        }
    }

    // MT-091 whole-file preflight: scan ONCE over the full contiguous text.
    // The report is reused for (a) the HIGH-severity block decision and (b)
    // the span-level redaction pass below, so MEDIUM findings that straddle a
    // window boundary (#1) are caught — they are visible to the whole-file
    // scan even when no single window holds the whole secret.
    let whole_file_report: Option<SecretScanReport> = if spec.capabilities.secret_scan && needs_text
    {
        let report = scan_text(text);
        if report.must_block() {
            return ExtractionOutput {
                kind: Some(kind),
                status: ExtractionStatus::Blocked,
                error_class: Some(IngestionErrorClass::SecretBlocked),
                error_detail: Some(secret_block_detail(&report)),
                spans: Vec::new(),
                spans_failed: 0,
                redaction_count: report.redaction_count() as i32,
                redaction_state: KnowledgeRedactionState::Redacted,
            };
        }
        Some(report)
    } else {
        None
    };

    // Per-kind extraction over the RAW text (anchors reference the source;
    // redaction below only rewrites stored content).
    let mut output = match kind {
        IngestionSourceKind::CodeFile => ExtractionOutput {
            kind: Some(kind),
            status: ExtractionStatus::Success,
            error_class: None,
            error_detail: None,
            spans: code_spans(text),
            spans_failed: 0,
            redaction_count: 0,
            redaction_state: KnowledgeRedactionState::None,
        },
        IngestionSourceKind::MarkdownText | IngestionSourceKind::OperatorResearchNote => {
            let parse = parse_note(text);
            ExtractionOutput {
                kind: Some(kind),
                status: ExtractionStatus::Success,
                error_class: None,
                error_detail: Some(json!({
                    "headings_seen": parse.headings_seen,
                    "link_candidates": parse.link_candidates,
                })),
                spans: parse.spans,
                spans_failed: 0,
                redaction_count: 0,
                redaction_state: KnowledgeRedactionState::None,
            }
        }
        IngestionSourceKind::GovernanceArtifact => {
            let is_jsonl = normalized_path.to_ascii_lowercase().ends_with(".jsonl");
            let parse_result = if is_jsonl {
                parse_governance_jsonl(text, &GovernanceSpanLimits::default())
            } else {
                parse_governance_json(text, &GovernanceSpanLimits::default())
            };
            match parse_result {
                Ok(parse) => {
                    let lossy = is_jsonl && parse.skipped_nodes > 0;
                    ExtractionOutput {
                        kind: Some(kind),
                        status: if lossy {
                            ExtractionStatus::Partial
                        } else {
                            ExtractionStatus::Success
                        },
                        error_class: if lossy {
                            Some(IngestionErrorClass::ParseError)
                        } else {
                            None
                        },
                        error_detail: Some(json!({"skipped_nodes": parse.skipped_nodes})),
                        spans_failed: parse.skipped_nodes as i32,
                        spans: parse.spans,
                        redaction_count: 0,
                        redaction_state: KnowledgeRedactionState::None,
                    }
                }
                Err(err) => ExtractionOutput::failure(
                    Some(kind),
                    ExtractionStatus::Failed,
                    err.class,
                    json!({"detail": err.detail}),
                ),
            }
        }
        IngestionSourceKind::MediaTranscript => {
            match parse_transcript_artifact(normalized_path, text) {
                Ok(parse) => {
                    let spans: Vec<ExtractedSpan> = parse
                        .cues
                        .iter()
                        .map(|cue| {
                            ExtractedSpan::new(
                                SpanAnchor::MediaTime {
                                    start_ms: cue.start_ms,
                                    end_ms: cue.end_ms,
                                    cue_index: cue.index,
                                },
                                cue.text.clone(),
                            )
                        })
                        .collect();
                    let lossy = !parse.malformed.is_empty();
                    ExtractionOutput {
                        kind: Some(kind),
                        status: if lossy {
                            ExtractionStatus::Partial
                        } else {
                            ExtractionStatus::Success
                        },
                        error_class: if lossy {
                            Some(IngestionErrorClass::MalformedCue)
                        } else {
                            None
                        },
                        error_detail: Some(json!({
                            "format": parse.format.as_str(),
                            "malformed_cues": parse.malformed,
                        })),
                        spans_failed: parse.malformed.len() as i32,
                        spans,
                        redaction_count: 0,
                        redaction_state: KnowledgeRedactionState::None,
                    }
                }
                Err(err) => ExtractionOutput::failure(
                    Some(kind),
                    ExtractionStatus::Failed,
                    err.class,
                    json!({"detail": err.detail}),
                ),
            }
        }
        IngestionSourceKind::Pdf => match extract_pdf_text(bytes) {
            Ok(extraction) => {
                let spans: Vec<ExtractedSpan> = extraction
                    .pages
                    .iter()
                    .map(|page| {
                        ExtractedSpan::new(
                            SpanAnchor::PdfPage { page: page.page },
                            page.text.clone(),
                        )
                    })
                    .collect();
                let partial = extraction.is_partial();
                // MT-091 for PDFs: preflight over the EXTRACTED text.
                let concatenated: String = extraction
                    .pages
                    .iter()
                    .map(|p| p.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let report = scan_text(&concatenated);
                if report.must_block() {
                    ExtractionOutput {
                        kind: Some(kind),
                        status: ExtractionStatus::Blocked,
                        error_class: Some(IngestionErrorClass::SecretBlocked),
                        error_detail: Some(secret_block_detail(&report)),
                        spans: Vec::new(),
                        spans_failed: 0,
                        redaction_count: report.redaction_count() as i32,
                        redaction_state: KnowledgeRedactionState::Redacted,
                    }
                } else {
                    ExtractionOutput {
                        kind: Some(kind),
                        status: if partial {
                            ExtractionStatus::Partial
                        } else {
                            ExtractionStatus::Success
                        },
                        error_class: if partial {
                            Some(IngestionErrorClass::NoTextLayer)
                        } else {
                            None
                        },
                        error_detail: Some(json!({
                            "failed_pages": extraction.failed_pages,
                            "report": extraction.report.detail_json(),
                        })),
                        spans_failed: extraction.failed_pages.len() as i32,
                        spans,
                        redaction_count: 0,
                        redaction_state: KnowledgeRedactionState::None,
                    }
                }
            }
            Err(err) => ExtractionOutput::failure(
                Some(kind),
                ExtractionStatus::Failed,
                err.class,
                json!({"detail": err.detail}),
            ),
        },
        IngestionSourceKind::RichDocument | IngestionSourceKind::ExternalImport => {
            // File-backed external imports register hash+provenance only
            // (capability span_extraction = false). Rich documents are
            // ingested from their authority table, not from files.
            ExtractionOutput {
                kind: Some(kind),
                status: ExtractionStatus::Success,
                error_class: None,
                error_detail: Some(json!({"reason": "registered without span extraction"})),
                spans: Vec::new(),
                spans_failed: 0,
                redaction_count: 0,
                redaction_state: KnowledgeRedactionState::None,
            }
        }
    };

    // MT-091 span-level redaction pass (MEDIUM severity rewrites content).
    // Whole-file findings drive redaction for byte-anchored spans (#1); kinds
    // without a whole-file scan (PDF page text, external imports) fall back to
    // a per-span scan inside redact_spans against this empty report.
    if spec.capabilities.secret_scan && !output.spans.is_empty() {
        let empty = SecretScanReport {
            findings: Vec::new(),
        };
        let report = whole_file_report.as_ref().unwrap_or(&empty);
        let redactions = redact_spans(&mut output.spans, report);
        if redactions > 0 {
            output.redaction_count += redactions;
            output.redaction_state = KnowledgeRedactionState::Partial;
        }
    }
    output
}

fn secret_block_detail(report: &SecretScanReport) -> Value {
    json!({
        "reason": "high-severity secret material detected; content not stored",
        "findings": report
            .findings
            .iter()
            .map(|f| json!({
                "kind": f.kind.as_str(),
                "line": f.line,
                "matched_len": f.matched_len,
            }))
            .collect::<Vec<_>>(),
    })
}

// ---------------------------------------------------------------------------
// Filesystem walking + helpers.
// ---------------------------------------------------------------------------

/// Directories never walked (derived outputs / VCS internals).
const ALWAYS_SKIPPED_DIRS: &[&str] = &[".git", "node_modules", "target", "__pycache__"];

struct FileAllowlist {
    include: globset::GlobSet,
    exclude: globset::GlobSet,
}

impl FileAllowlist {
    fn allows(&self, path: &str) -> bool {
        if self.exclude.is_match(path) {
            return false;
        }
        self.include.is_match(path)
    }
}

/// Compile the per-root FILE allowlist (`knowledge_source_roots.
/// allowlist_policy`, 0131 shape `{"include": [...], "exclude": [...]}`).
fn compile_file_allowlist(policy: &Value) -> IngestionResult<FileAllowlist> {
    fn set_from(value: Option<&Value>, default_all: bool) -> IngestionResult<globset::GlobSet> {
        let mut builder = globset::GlobSetBuilder::new();
        match value.and_then(|v| v.as_array()) {
            Some(items) => {
                for item in items {
                    let Some(pattern) = item.as_str() else {
                        return Err(IngestionError::Validation(
                            "file allowlist patterns must be strings".to_string(),
                        ));
                    };
                    let glob = globset::Glob::new(pattern).map_err(|err| {
                        IngestionError::Validation(format!(
                            "invalid file allowlist glob '{pattern}': {err}"
                        ))
                    })?;
                    builder.add(glob);
                }
            }
            None if default_all => {
                builder.add(globset::Glob::new("**/*").expect("static glob"));
            }
            None => {}
        }
        builder
            .build()
            .map_err(|err| IngestionError::Validation(format!("allowlist globset: {err}")))
    }
    Ok(FileAllowlist {
        include: set_from(policy.get("include"), true)?,
        exclude: set_from(policy.get("exclude"), false)?,
    })
}

/// Recursive walk collecting `(root-relative POSIX path, absolute path,
/// size)`. Symlinks are skipped (no cycle/escape risk); per-entry IO errors
/// are collected, never silently dropped.
fn walk_files(
    dir: &Path,
    base: &Path,
    out: &mut Vec<(String, PathBuf, u64)>,
    errors: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            errors.push(format!("{}: {err}", dir.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                errors.push(format!("{}: {err}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                errors.push(format!("{}: {err}", path.display()));
                continue;
            }
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if ALWAYS_SKIPPED_DIRS.contains(&name.as_ref()) {
                continue;
            }
            walk_files(&path, base, out, errors);
        } else if file_type.is_file() {
            let Ok(relative) = path.strip_prefix(base) else {
                errors.push(format!("{}: escaped the walk base", path.display()));
                continue;
            };
            let rel_posix = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let size = match entry.metadata() {
                Ok(metadata) => metadata.len(),
                Err(err) => {
                    errors.push(format!("{}: {err}", path.display()));
                    continue;
                }
            };
            out.push((rel_posix, path, size));
        }
    }
}

/// Streaming SHA-256 of a file (64 KiB chunks): the MT-092 oversize path
/// hashes without loading the file. Same algorithm/authority as
/// `hashing::compute_content_hashes().raw_sha256`.
fn stream_sha256(path: &Path) -> IngestionResult<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|err| IngestionError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut reader = std::io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer).map_err(|err| IngestionError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn count_status(outcomes: &[FileIngestOutcome], status: ExtractionStatus) -> usize {
    outcomes
        .iter()
        .filter(|o| o.receipt.status == status)
        .count()
}

// ---------------------------------------------------------------------------
// Outcome types.
// ---------------------------------------------------------------------------

/// Durable result of one file ingestion attempt.
#[derive(Debug)]
pub struct FileIngestOutcome {
    pub source: KnowledgeSource,
    pub receipt: ExtractionReceipt,
    pub spans: Vec<StoredSpan>,
    pub repair: Option<RepairEntry>,
}

/// One source marked stale during MT-093 detection.
#[derive(Clone, Debug)]
pub struct StaleSourceMark {
    pub source_id: String,
    pub relative_path: String,
    /// `moved` (same content found at a new path) or `deleted`.
    pub disposition: String,
    pub moved_to: Option<String>,
    pub event_id: String,
}

/// Summary of one ingestion pass.
pub struct IngestionPassSummary {
    pub run_token: String,
    pub root_id: String,
    pub workspace_id: String,
    pub outcomes: Vec<FileIngestOutcome>,
    pub stale_marked: Vec<StaleSourceMark>,
    pub skipped_by_allowlist: usize,
    pub invalid_paths: Vec<String>,
    pub walk_errors: Vec<String>,
    pub start_event_id: String,
    pub finish_event_id: String,
}
