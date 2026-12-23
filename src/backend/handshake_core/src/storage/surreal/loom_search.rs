use std::{collections::BTreeMap, str::FromStr};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::{RecordId, SurrealValue};

use crate::{
    kernel::{KernelActor, KernelEvent, KernelEventType, NewKernelEvent},
    model_runtime::{ModelCapabilities, ModelRuntimeRole, RoleBoundModelRegistration},
    storage::{
        LoomBlock, LoomBlockContentType, LoomBlockDerived, LoomSearchV2Hit, LoomSearchV2Request,
        LoomSearchV2Response, SemanticUnavailableReason, StorageError, StorageResult,
    },
    swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
};

use super::{SurrealStorage, SurrealStorageError};

const SCHEMA: &str = include_str!("loom_search_schema.surql");
const EMBEDDING_DIMENSION: usize = 768;
const MODEL_REGISTRY_SCHEMA_ID: &str = "hsk.model_runtime_registry.row@2";
const MODEL_CAPABILITIES_SCHEMA_ID: &str = "hsk.model_runtime.capabilities@1";

#[derive(Clone)]
pub struct SurrealLoomSearchStore {
    storage: SurrealStorage,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SurrealEmbeddingRegistration {
    pub registry_row_id: String,
    pub artifact_sha256: String,
    pub runtime_model_id: String,
    pub runtime_binding: String,
    pub runtime_role: ModelRuntimeRole,
    pub declared_capabilities: ModelCapabilities,
    pub base_model_tag: String,
    pub embedding_space_id: String,
    pub embedding_dimension: usize,
    pub lifecycle_state: String,
    pub selection_event_id: String,
    pub changed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurrealLoomIndexMutation {
    pub block_id: String,
    pub embedding_space_id: Option<String>,
    pub index_event_id: String,
    pub mutation_fingerprint: String,
    pub changed: bool,
}

#[derive(Clone, Debug)]
pub struct SurrealLoomSearchEvidence {
    pub response: LoomSearchV2Response,
    pub trace_id: String,
    pub result_set_id: String,
    pub receipt_event_id: String,
    pub query_fingerprint: String,
    pub result_set_fingerprint: String,
    pub changed: bool,
}

#[derive(Debug, SurrealValue)]
struct ExactScopeBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
}

#[derive(Clone, Debug, SurrealValue)]
pub(crate) struct KernelReceiptWrite {
    pub(crate) event_id: String,
    event_version: String,
    kernel_task_run_id: String,
    session_run_id: String,
    aggregate_type: String,
    aggregate_id: String,
    pub(crate) idempotency_key: String,
    event_type: String,
    actor_kind: String,
    actor_id: String,
    causation_id: Option<String>,
    correlation_id: Option<String>,
    payload_hash: String,
    source_component: String,
    payload: Value,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    wsids: Vec<String>,
    authority_resource_id: Option<RecordId>,
    authority_session_id: Option<RecordId>,
    authority_capability_id: Option<String>,
    authority_action: Option<String>,
    created_at: surrealdb::types::Datetime,
}

#[derive(Debug, SurrealValue)]
struct EmbeddingRegistrationContent {
    registry_row_id: String,
    schema_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
    artifact_sha256: String,
    artifact_locator: String,
    last_observed_runtime_model_id: String,
    runtime_binding: String,
    runtime_role: String,
    capabilities_schema_id: String,
    capabilities: Value,
    provider: String,
    base_model_tag: String,
    embedding_space_id: String,
    embedding_dimension: i64,
    lifecycle_state: String,
    mutation_fingerprint: String,
    selection_event_id: RecordId,
    last_observed_at_utc: DateTime<Utc>,
}

#[derive(Debug, SurrealValue)]
struct RegisterEmbeddingBindings {
    record: RecordId,
    content: EmbeddingRegistrationContent,
    event: KernelReceiptWrite,
}

#[derive(Debug, SurrealValue)]
struct StoredEmbeddingRegistration {
    registry_row_id: String,
    artifact_sha256: String,
    last_observed_runtime_model_id: String,
    runtime_binding: String,
    runtime_role: String,
    capabilities: Value,
    base_model_tag: String,
    embedding_space_id: String,
    embedding_dimension: i64,
    lifecycle_state: String,
    selection_event_id: String,
    mutation_fingerprint: String,
    changed: bool,
}

#[derive(Clone, Debug, SurrealValue)]
pub(crate) struct IndexContent {
    block_id: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
    content_type: String,
    search_text: String,
    source_content_hash: String,
    embedding: Option<Vec<f32>>,
    embedding_model: Option<String>,
    embedding_dimension: Option<i64>,
    lifecycle_state: String,
    mutation_fingerprint: String,
    index_event_id: RecordId,
    indexed_at: DateTime<Utc>,
}

#[derive(Debug, SurrealValue)]
struct ReindexBindings {
    block_record: RecordId,
    index_record: RecordId,
    content: IndexContent,
    event: KernelReceiptWrite,
}

#[derive(Debug, SurrealValue)]
struct StoredIndexMutation {
    block_id: String,
    embedding_model: Option<String>,
    index_event_id: String,
    mutation_fingerprint: String,
    changed: bool,
}

#[derive(Debug, SurrealValue)]
struct SearchRowsBindings {
    owner_account_id: String,
    actor_principal_id: String,
    access_space_id: String,
    workspace_id: RecordId,
    query_embedding: Option<Vec<f32>>,
    query_embedding_model: Option<String>,
}

#[derive(Clone, Debug, SurrealValue)]
struct SearchIndexRow {
    block_id: String,
    workspace_id: String,
    content_type: String,
    document_id: Option<String>,
    asset_id: Option<String>,
    title: Option<String>,
    original_filename: Option<String>,
    content_hash: Option<String>,
    pinned: bool,
    favorite: bool,
    pin_order: Option<i64>,
    journal_date: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    imported_at: Option<DateTime<Utc>>,
    derived_json: Value,
    backlink_count: i64,
    mention_count: i64,
    tag_count: i64,
    preview_status: String,
    thumbnail_asset_id: Option<String>,
    proxy_asset_id: Option<String>,
    search_text: String,
    embedding: Option<Vec<f32>>,
    embedding_model: Option<String>,
    vector_sim: f64,
    mutation_fingerprint: String,
    index_event_id: String,
}

#[derive(Debug, SurrealValue)]
struct EdgeRow {
    edge_id: String,
    event_ledger_event_id: String,
    source_block_id: String,
    target_block_id: String,
    edge_type: String,
}

#[derive(Debug, SurrealValue)]
struct SearchTraceContent {
    trace_id: String,
    workspace_id: RecordId,
    retrieval_mode: String,
    mode_reason: String,
    query_text: Option<String>,
    bundle_id: Option<RecordId>,
    decisions: Value,
    trace_receipt_event_id: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    query_fingerprint: String,
    result_set_fingerprint: String,
    contributor_manifest: Value,
}

#[derive(Debug, SurrealValue)]
struct SearchResultSetContent {
    result_set_id: String,
    trace_id: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
    query_fingerprint: String,
    result_set_fingerprint: String,
    semantic_available: bool,
    embedding_model: Option<String>,
    total: i64,
    receipt_event_id: RecordId,
    contributor_manifest: Value,
}

#[derive(Debug, SurrealValue)]
struct PersistSearchBindings {
    trace_record: RecordId,
    result_set_record: RecordId,
    trace: SearchTraceContent,
    result_set: SearchResultSetContent,
    event: KernelReceiptWrite,
}

#[derive(Debug, SurrealValue)]
struct StoredSearchEvidence {
    trace_id: String,
    result_set_id: String,
    receipt_event_id: String,
    changed: bool,
}

#[cfg(feature = "test-utils")]
#[derive(Debug, SurrealValue)]
struct LoomBlockFixtureContent {
    block_id: String,
    workspace_id: RecordId,
    content_type: String,
    title: Option<String>,
    content_hash: Option<String>,
    pinned: bool,
    favorite: bool,
    derived_json: Value,
    preview_status: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[cfg(feature = "test-utils")]
#[derive(Debug, SurrealValue)]
struct LifecycleFixtureBindings {
    record: RecordId,
    lifecycle_state: String,
}

struct ScoredSearch {
    response: LoomSearchV2Response,
    all_hits: Vec<(LoomSearchV2Hit, String, String)>,
    contributor_manifest: Value,
}

const REGISTER_EMBEDDING_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $existing = (SELECT
    registry_row_id,
    artifact_sha256,
    last_observed_runtime_model_id,
    runtime_binding,
    runtime_role,
    capabilities,
    base_model_tag,
    embedding_space_id,
    embedding_dimension,
    lifecycle_state,
    record::id(selection_event_id) AS selection_event_id,
    mutation_fingerprint
FROM $record LIMIT 2);
LET $receipt = IF array::len($existing) = 1 {
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $existing[0].selection_event_id
       AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $existing[0].registry_row_id
       AND payload.mutation_fingerprint = $existing[0].mutation_fingerprint
       AND owner_account_id = $content.owner_account_id
       AND actor_principal_id = $content.actor_principal_id
       AND authenticated_session_id = $content.authenticated_session_id
       AND access_space_id = $content.access_space_id
       AND workspace_id = record::id($content.workspace_id)
     LIMIT 2); $hsk_rows
} ELSE { [] };
LET $event_existing = (SELECT event_id FROM kernel_event_ledger
WHERE idempotency_key = $event.idempotency_key
  AND owner_account_id = $event.owner_account_id
  AND actor_principal_id = $event.actor_principal_id
  AND authenticated_session_id = $event.authenticated_session_id
  AND access_space_id = $event.access_space_id
  AND workspace_id = $event.workspace_id
LIMIT 2);
IF array::len($existing) > 1 OR array::len($receipt) > 1 OR array::len($event_existing) > 1 {
    THROW 'MT-016 embedding registration identity or receipt is ambiguous';
} ELSE IF array::len($existing) = 1 {
    IF $existing[0].mutation_fingerprint != $content.mutation_fingerprint {
        THROW 'MT-016 embedding registration immutable selection conflict';
    } ELSE IF array::len($receipt) != 1 {
        THROW 'MT-016 embedding registration has inconsistent receipt evidence';
    };
    RETURN SELECT registry_row_id, artifact_sha256,
        last_observed_runtime_model_id, runtime_binding, runtime_role,
        capabilities, base_model_tag, embedding_space_id,
        embedding_dimension, lifecycle_state,
        record::id(selection_event_id) AS selection_event_id,
        mutation_fingerprint, false AS changed FROM $record;
} ELSE {
    IF array::len($event_existing) != 0 {
        THROW 'MT-016 embedding receipt exists without registration mutation';
    };
    CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event;
    CREATE $record CONTENT $content;
    RETURN SELECT *, record::id(selection_event_id) AS selection_event_id, true AS changed FROM $record;
};
COMMIT TRANSACTION;
"#;

const RESOLVE_EMBEDDING_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $rows = (SELECT
    registry_row_id,
    artifact_sha256,
    last_observed_runtime_model_id,
    runtime_binding,
    runtime_role,
    capabilities,
    base_model_tag,
    embedding_space_id,
    embedding_dimension,
    lifecycle_state,
    record::id(selection_event_id) AS selection_event_id,
    mutation_fingerprint,
    false AS changed
FROM model_runtime_registry
WHERE owner_account_id = $owner_account_id
  AND actor_principal_id = $actor_principal_id
  AND authenticated_session_id = $authenticated_session_id
  AND access_space_id = $access_space_id
  AND workspace_id = $workspace_id
  AND runtime_role = 'embedding'
  AND embedding_dimension = 768
  AND lifecycle_state = 'active'
LIMIT 2);
LET $receipts = IF array::len($rows) = 1 {
    LET $selection_receipt_id = $rows[0].selection_event_id;
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $selection_receipt_id
       AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $rows[0].registry_row_id
       AND payload.mutation_fingerprint = $rows[0].mutation_fingerprint
       AND owner_account_id = $owner_account_id
       AND actor_principal_id = $actor_principal_id
       AND authenticated_session_id = $authenticated_session_id
       AND access_space_id = $access_space_id
       AND workspace_id = record::id($workspace_id)
     LIMIT 2); $hsk_rows
} ELSE { [] };
IF array::len($rows) > 1 OR array::len($receipts) > 1 {
    THROW 'MT-016 active embedding selection is ambiguous';
} ELSE IF array::len($rows) = 1 AND array::len($receipts) != 1 {
    THROW 'MT-016 active embedding selection has inconsistent receipt evidence';
};
RETURN $rows;
COMMIT TRANSACTION;
"#;

/// The source may come from an earlier login of the same person. The receipt and the index row that this writes
/// name the present login.
const REINDEX_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $source = (SELECT block_id, content_type, content_hash,
    owner_account_id, actor_principal_id, authenticated_session_id,
    access_space_id, workspace_id
FROM $block_record
WHERE owner_account_id = $content.owner_account_id
  AND actor_principal_id = $content.actor_principal_id
  AND access_space_id = $content.access_space_id
  AND workspace_id = $content.workspace_id
LIMIT 2);
LET $existing = (SELECT
    record::id(block_id) AS block_id,
    embedding_model,
    IF index_event_id = NONE { NONE } ELSE { record::id(index_event_id) } AS index_event_id,
    mutation_fingerprint
FROM $index_record LIMIT 2);
LET $receipt = IF array::len($existing) = 1 {
    LET $indexed_receipt_id = $existing[0].index_event_id;
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $indexed_receipt_id
       AND event_type = 'KNOWLEDGE_LOOM_BLOCK_INDEXED'
       AND aggregate_type = 'loom_block_search_index'
       AND aggregate_id = $existing[0].block_id
       AND payload.mutation_fingerprint = $existing[0].mutation_fingerprint
       AND owner_account_id = $content.owner_account_id
       AND actor_principal_id = $content.actor_principal_id
       AND authenticated_session_id = $content.authenticated_session_id
       AND access_space_id = $content.access_space_id
       AND workspace_id = record::id($content.workspace_id)
     LIMIT 2); $hsk_rows
} ELSE { [] };
LET $index_receipt_key = $event.idempotency_key;
LET $event_existing = (SELECT event_id, event_type, aggregate_type, aggregate_id, source_component, actor_kind, actor_id,
    payload_hash, payload, wsids, authority_session_id FROM kernel_event_ledger
WHERE idempotency_key = $index_receipt_key
  AND owner_account_id = $event.owner_account_id
  AND actor_principal_id = $event.actor_principal_id
  AND authenticated_session_id = $event.authenticated_session_id
  AND access_space_id = $event.access_space_id
  AND workspace_id = $event.workspace_id
LIMIT 2);
IF array::len($source) != 1 {
    THROW 'MT-016 Loom source is absent, unattributed, or outside exact scope';
} ELSE IF array::len($existing) > 1 OR array::len($receipt) > 1 OR array::len($event_existing) > 1 {
    THROW 'MT-016 Loom index identity or receipt is ambiguous';
} ELSE IF array::len($existing) = 1
    AND $existing[0].mutation_fingerprint = $content.mutation_fingerprint {
    IF array::len($receipt) != 1 {
        THROW 'MT-016 Loom index has inconsistent receipt evidence';
    };
    LET $result = (SELECT record::id(block_id) AS block_id, embedding_model,
        record::id(index_event_id) AS index_event_id, mutation_fingerprint,
        false AS changed FROM $index_record
        WHERE owner_account_id = $content.owner_account_id
          AND actor_principal_id = $content.actor_principal_id
          AND authenticated_session_id = $content.authenticated_session_id
          AND access_space_id = $content.access_space_id
          AND workspace_id = $content.workspace_id
          AND index_event_id = type::record('kernel_event_ledger', $receipt[0].event_id)
        LIMIT 2);
    IF array::len($result) != 1 {
        THROW 'MT-016 Loom index has inconsistent receipt evidence';
    };
    RETURN $result;
} ELSE {
    -- A text that returns within one login has its receipt already, and the row points to it again.
    IF array::len($event_existing) = 0 {
        CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event;
    } ELSE IF $event_existing[0].event_type != $event.event_type
        OR $event_existing[0].aggregate_type != $event.aggregate_type
        OR $event_existing[0].aggregate_id != $event.aggregate_id
        OR $event_existing[0].source_component != $event.source_component
        OR $event_existing[0].actor_kind != $event.actor_kind
        OR $event_existing[0].actor_id != $event.actor_id
        OR $event_existing[0].payload_hash != $event.payload_hash
        OR $event_existing[0].payload != $event.payload
        OR $event_existing[0].wsids != $event.wsids
        OR $event_existing[0].authority_session_id != $event.authority_session_id {
        THROW 'MT-016 Loom index receipt exists without its mutation';
    };
    LET $written = object::extend($content, {
        index_event_id: IF array::len($event_existing) = 0 { $content.index_event_id }
            ELSE { type::record('kernel_event_ledger', $event_existing[0].event_id) }
    });
    UPSERT $index_record CONTENT $written;
    LET $result = (SELECT record::id(block_id) AS block_id, embedding_model,
        record::id(index_event_id) AS index_event_id, mutation_fingerprint,
        true AS changed FROM $index_record
        WHERE owner_account_id = $content.owner_account_id
          AND actor_principal_id = $content.actor_principal_id
          AND authenticated_session_id = $content.authenticated_session_id
          AND access_space_id = $content.access_space_id
          AND workspace_id = $content.workspace_id
          AND index_event_id = $written.index_event_id
        LIMIT 2);
    IF array::len($result) != 1 {
        THROW 'MT-016 Loom index has inconsistent receipt evidence';
    };
    RETURN $result;
};
COMMIT TRANSACTION;
"#;

/// Finds what this person indexed in this access space and workspace, in every login. A row agrees with its own
/// receipt, the login included. The block may name another login: an edit in a later login writes only the index.
const SEARCH_ROWS_QUERY: &str = r#"
SELECT
    record::id(block_id) AS block_id,
    record::id(workspace_id) AS workspace_id,
    content_type,
    IF block_id.document_id = NONE { NONE } ELSE { record::id(block_id.document_id) } AS document_id,
    IF block_id.asset_id = NONE { NONE } ELSE { record::id(block_id.asset_id) } AS asset_id,
    block_id.title AS title,
    block_id.original_filename AS original_filename,
    block_id.content_hash AS content_hash,
    block_id.pinned AS pinned,
    block_id.favorite AS favorite,
    block_id.pin_order AS pin_order,
    block_id.journal_date AS journal_date,
    block_id.created_at AS created_at,
    block_id.updated_at AS updated_at,
    block_id.imported_at AS imported_at,
    block_id.derived_json AS derived_json,
    block_id.backlink_count AS backlink_count,
    block_id.mention_count AS mention_count,
    block_id.tag_count AS tag_count,
    block_id.preview_status AS preview_status,
    IF block_id.thumbnail_asset_id = NONE { NONE } ELSE { record::id(block_id.thumbnail_asset_id) } AS thumbnail_asset_id,
    IF block_id.proxy_asset_id = NONE { NONE } ELSE { record::id(block_id.proxy_asset_id) } AS proxy_asset_id,
    search_text,
    embedding,
    embedding_model,
    IF $query_embedding != NONE
       AND embedding != NONE
       AND embedding_model = $query_embedding_model
       AND array::len(embedding) = 768
       AND array::len($query_embedding) = 768 {
        vector::similarity::cosine(embedding, $query_embedding)
    } ELSE { 0.0 } AS vector_sim,
    mutation_fingerprint,
    record::id(index_event_id) AS index_event_id
FROM loom_block_search_index
WHERE owner_account_id = $owner_account_id
  AND actor_principal_id = $actor_principal_id
  AND access_space_id = $access_space_id
  AND workspace_id = $workspace_id
  AND lifecycle_state = 'active'
  AND block_id.owner_account_id = $owner_account_id
  AND block_id.actor_principal_id = $actor_principal_id
  AND block_id.access_space_id = $access_space_id
  AND block_id.workspace_id = $workspace_id
  AND index_event_id.event_type = 'KNOWLEDGE_LOOM_BLOCK_INDEXED'
  AND index_event_id.aggregate_type = 'loom_block_search_index'
  AND index_event_id.aggregate_id = record::id(block_id)
  AND index_event_id.payload.mutation_fingerprint = mutation_fingerprint
  AND index_event_id.owner_account_id = $owner_account_id
  AND index_event_id.actor_principal_id = $actor_principal_id
  AND index_event_id.authenticated_session_id = authenticated_session_id
  AND index_event_id.access_space_id = $access_space_id
  AND index_event_id.workspace_id = record::id($workspace_id);
"#;

/// The search receipt names the receipt of every edge that it counts, so an edge without one is left out. The
/// edges that a document writes for its links have none.
const SEARCH_EDGES_QUERY: &str = r#"
SELECT edge_id, record::id(event_ledger_event_id) AS event_ledger_event_id,
       record::id(source_block_id) AS source_block_id,
       record::id(target_block_id) AS target_block_id,
       edge_type
FROM loom_edges
WHERE workspace_id = $workspace_id
  AND event_ledger_event_id != NONE
  AND source_block_id.owner_account_id = $owner_account_id
  AND source_block_id.actor_principal_id = $actor_principal_id
  AND source_block_id.access_space_id = $access_space_id
  AND source_block_id.workspace_id = $workspace_id
  AND target_block_id.owner_account_id = $owner_account_id
  AND target_block_id.actor_principal_id = $actor_principal_id
  AND target_block_id.access_space_id = $access_space_id
  AND target_block_id.workspace_id = $workspace_id;
"#;

#[cfg(feature = "test-utils")]
const SET_LIFECYCLE_FIXTURE_QUERY: &str =
    "UPDATE $record SET lifecycle_state = $lifecycle_state RETURN AFTER;";

impl SurrealLoomSearchStore {
    pub fn new(storage: SurrealStorage) -> Self {
        Self { storage }
    }

    pub async fn open(storage: SurrealStorage) -> StorageResult<Self> {
        bootstrap_loom_search_schema(&storage).await?;
        Ok(Self::new(storage))
    }

    pub fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    #[cfg(feature = "test-utils")]
    pub async fn ensure_workspace_fixture(&self, workspace_id: &str) -> StorageResult<()> {
        #[derive(Debug, SurrealValue)]
        struct WorkspaceFixture {
            name: String,
            updated_at: DateTime<Utc>,
        }
        if workspace_id.trim().is_empty() || workspace_id.trim() != workspace_id {
            return Err(StorageError::Validation(
                "MT-016 fixture workspace id is invalid",
            ));
        }
        let workspace_id = workspace_id.to_owned();
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .upsert_one::<Value, _>(
                            "workspaces",
                            &workspace_id,
                            WorkspaceFixture {
                                name: "MT-016 embedded Loom search fixture".to_owned(),
                                updated_at: Utc::now(),
                            },
                        )
                        .await
                })
            })
            .await?;
        Ok(())
    }

    #[cfg(feature = "test-utils")]
    pub async fn upsert_block_fixture(
        &self,
        scope: &ExactResourceScopeAttribution,
        block: &LoomBlock,
    ) -> StorageResult<()> {
        validate_block_scope(scope, block)?;
        let exact = exact_scope_bindings(scope);
        let block_id = block.block_id.clone();
        let derived_json = serde_json::to_value(&block.derived)?;
        let content = LoomBlockFixtureContent {
            block_id: block_id.clone(),
            workspace_id: exact.workspace_id,
            content_type: block.content_type.as_str().to_owned(),
            title: block.title.clone(),
            content_hash: block.content_hash.clone(),
            pinned: block.pinned,
            favorite: block.favorite,
            derived_json,
            preview_status: block.derived.preview_status.as_str().to_owned(),
            owner_account_id: exact.owner_account_id,
            actor_principal_id: exact.actor_principal_id,
            authenticated_session_id: exact.authenticated_session_id,
            access_space_id: exact.access_space_id,
            created_at: block.created_at,
            updated_at: block.updated_at,
        };
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .upsert_one::<Value, _>("loom_blocks", &block_id, content)
                        .await
                })
            })
            .await?;
        Ok(())
    }

    #[cfg(feature = "test-utils")]
    pub async fn set_embedding_lifecycle_fixture(
        &self,
        registry_row_id: &str,
        lifecycle_state: &str,
    ) -> StorageResult<()> {
        set_lifecycle_fixture(
            &self.storage,
            "model_runtime_registry",
            registry_row_id,
            lifecycle_state,
        )
        .await
    }

    #[cfg(feature = "test-utils")]
    pub async fn set_index_lifecycle_fixture(
        &self,
        block_id: &str,
        lifecycle_state: &str,
    ) -> StorageResult<()> {
        set_lifecycle_fixture(
            &self.storage,
            "loom_block_search_index",
            block_id,
            lifecycle_state,
        )
        .await
    }

    #[cfg(feature = "test-utils")]
    pub async fn delete_index_mutation_fixture(&self, block_id: &str) -> StorageResult<()> {
        let block_id = block_id.to_owned();
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .delete_one::<Value>("loom_block_search_index", &block_id)
                        .await
                })
            })
            .await?;
        Ok(())
    }

    #[cfg(feature = "test-utils")]
    pub async fn delete_search_result_set_fixture(&self, result_set_id: &str) -> StorageResult<()> {
        let result_set_id = result_set_id.to_owned();
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .delete_one::<Value>("loom_search_result_sets", &result_set_id)
                        .await
                })
            })
            .await?;
        Ok(())
    }

    pub async fn register_embedding_model(
        &self,
        scope: &ExactResourceScopeAttribution,
        registration: &RoleBoundModelRegistration,
    ) -> StorageResult<SurrealEmbeddingRegistration> {
        validate_embedding_registration(registration)?;
        let existing = self.resolve_embedding_model(scope).await?;
        super::model_registry::SurrealModelRegistryStore::new(self.storage.clone())
            .persist_initial_role_bound_set_and_read_back(scope, std::slice::from_ref(registration))
            .await
            .map_err(|error| StorageError::Database(error.to_string()))?;
        let mut stored = self.resolve_embedding_model(scope).await?.ok_or(
            StorageError::Validation("initial embedding registration canonical readback is absent"),
        )?;
        if stored.runtime_model_id != registration.registration.model_id.to_string()
            || stored.artifact_sha256 != hex::encode(registration.registration.sha256)
            || stored.declared_capabilities != registration.registration.declared_capabilities
        {
            return Err(StorageError::Conflict("initial embedding registration identity conflict"));
        }
        stored.changed = existing.is_none();
        Ok(stored)
    }

    pub async fn resolve_embedding_model(
        &self,
        scope: &ExactResourceScopeAttribution,
    ) -> StorageResult<Option<SurrealEmbeddingRegistration>> {
        let exact = exact_scope_bindings(scope);
        let mut rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredEmbeddingRegistration, _>(
                            RESOLVE_EMBEDDING_QUERY,
                            exact,
                            4,
                        )
                        .await
                })
            })
            .await?;
        if rows.len() > 1 {
            return Err(StorageError::Conflict(
                "active embedding selection is ambiguous",
            ));
        }
        rows.pop().map(stored_embedding).transpose()
    }

    pub async fn reindex_block(
        &self,
        scope: &ExactResourceScopeAttribution,
        block: &LoomBlock,
        embedding_model: Option<&SurrealEmbeddingRegistration>,
        embedding: Option<Vec<f32>>,
    ) -> StorageResult<SurrealLoomIndexMutation> {
        validate_block_scope(scope, block)?;
        let (embedding_model_id, embedding_dimension) =
            validate_index_embedding(embedding_model, embedding.as_deref())?;
        let search_text = block_search_text(block);
        let source_content_hash = block
            .content_hash
            .clone()
            .unwrap_or_else(|| sha256_hex(&search_text));
        let mutation_fingerprint = sha256_json(&json!({
            "scope": scope_json(scope),
            "block_id": block.block_id,
            "content_type": block.content_type.as_str(),
            "source_content_hash": source_content_hash,
            "search_text": search_text,
            "embedding_model": embedding_model_id,
            "embedding": embedding,
        }))?;
        let event = receipt_write(
            receipt_event(
                scope,
                KernelEventType::KnowledgeLoomBlockIndexed,
                "loom_block_search_index",
                &block.block_id,
                "loom_search_v2",
                &mutation_fingerprint,
                json!({
                    "action": "loom_block_indexed",
                    "block_id": block.block_id,
                    "embedding_space_id": embedding_model_id,
                    "mutation_fingerprint": mutation_fingerprint,
                }),
            )?,
            scope,
        )?;
        let exact = exact_scope_bindings(scope);
        let block_id = block.block_id.clone();
        let content_type = block.content_type.as_str().to_owned();
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredIndexMutation, _>(
                            REINDEX_QUERY,
                            ReindexBindings {
                                block_record: RecordId::new("loom_blocks", block_id.clone()),
                                index_record: RecordId::new(
                                    "loom_block_search_index",
                                    block_id.clone(),
                                ),
                                content: IndexContent {
                                    block_id: RecordId::new("loom_blocks", block_id),
                                    owner_account_id: exact.owner_account_id,
                                    actor_principal_id: exact.actor_principal_id,
                                    authenticated_session_id: exact.authenticated_session_id,
                                    access_space_id: exact.access_space_id,
                                    workspace_id: exact.workspace_id,
                                    content_type,
                                    search_text,
                                    source_content_hash,
                                    embedding,
                                    embedding_model: embedding_model_id,
                                    embedding_dimension,
                                    lifecycle_state: "active".to_owned(),
                                    mutation_fingerprint,
                                    index_event_id: RecordId::new(
                                        "kernel_event_ledger",
                                        event.event_id.clone(),
                                    ),
                                    indexed_at: Utc::now(),
                                },
                                event,
                            },
                            6,
                        )
                        .await
                })
            })
            .await?;
        let row = one(rows, "Loom index mutation")?;
        Ok(SurrealLoomIndexMutation {
            block_id: row.block_id,
            embedding_space_id: row.embedding_model,
            index_event_id: row.index_event_id,
            mutation_fingerprint: row.mutation_fingerprint,
            changed: row.changed,
        })
    }

    pub async fn search(
        &self,
        scope: &ExactResourceScopeAttribution,
        request: &LoomSearchV2Request,
    ) -> StorageResult<SurrealLoomSearchEvidence> {
        validate_search_request(request)?;
        let exact = exact_scope_bindings(scope);
        let query_embedding = request.query_embedding.clone();
        let query_embedding_model = request.query_embedding_model.clone();
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<SearchIndexRow, _>(
                            SEARCH_ROWS_QUERY,
                            SearchRowsBindings {
                                owner_account_id: exact.owner_account_id,
                                actor_principal_id: exact.actor_principal_id,
                                access_space_id: exact.access_space_id,
                                workspace_id: exact.workspace_id,
                                query_embedding,
                                query_embedding_model,
                            },
                        )
                        .await
                })
            })
            .await?;
        let edge_scope = exact_scope_bindings(scope);
        let edges = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<EdgeRow, _>(
                            SEARCH_EDGES_QUERY,
                            SearchRowsBindings {
                                owner_account_id: edge_scope.owner_account_id,
                                actor_principal_id: edge_scope.actor_principal_id,
                                access_space_id: edge_scope.access_space_id,
                                workspace_id: edge_scope.workspace_id,
                                query_embedding: None,
                                query_embedding_model: None,
                            },
                        )
                        .await
                })
            })
            .await?;
        let scored = score_rows(rows, &edges, request)?;
        self.persist_search(scope, request, scored).await
    }

    async fn persist_search(
        &self,
        scope: &ExactResourceScopeAttribution,
        request: &LoomSearchV2Request,
        scored: ScoredSearch,
    ) -> StorageResult<SurrealLoomSearchEvidence> {
        let query_fingerprint = sha256_json(&json!({
            "scope": scope_json(scope),
            "query": request.query,
            "content_type": request.content_type.as_ref().map(LoomBlockContentType::as_str),
            "tag_ids": request.tag_ids,
            "query_embedding_model": request.query_embedding_model,
            "query_embedding": request.query_embedding,
            "graph_boost": request.graph_boost,
        }))?;
        let result_set_fingerprint = sha256_json(&json!({ "contributor_manifest": scored.contributor_manifest, "hits": scored
            .all_hits
            .iter()
            .map(|(hit, index_event_id, mutation_fingerprint)| json!({
                "block_id": hit.block.block_id,
                "score": hit.score,
                "fts_rank": hit.fts_rank,
                "trgm_sim": hit.trgm_sim,
                "vector_sim": hit.vector_sim,
                "edge_degree": hit.edge_degree,
                "source_index_event_id": index_event_id,
                "source_index_fingerprint": mutation_fingerprint,
            }))
            .collect::<Vec<_>>() }))?;
        let identity_hash = sha256_hex(&format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}",
            scope.owner_account_id,
            scope.actor_principal_id,
            scope.authenticated_session_id,
            scope.access_space_id,
            scope.workspace_id.as_str(),
            query_fingerprint,
            result_set_fingerprint
        ));
        let trace_id = format!("KRT-{identity_hash}");
        let result_set_id = format!("LSR-{identity_hash}");
        let ordered_hits = scored.all_hits.iter().enumerate().map(|(ordinal, (hit, index_event_id, fingerprint))| json!({
            "result_id": format!("LSH-{}", sha256_hex(&format!("{identity_hash}\0{ordinal}"))),
            "block_id": hit.block.block_id, "ordinal": ordinal,
            "source_index_event_id": index_event_id, "source_index_fingerprint": fingerprint,
            "score": hit.score, "fts_rank": hit.fts_rank, "trgm_sim": hit.trgm_sim,
            "vector_sim": hit.vector_sim, "edge_degree": hit.edge_degree, "highlight": hit.highlight,
        })).collect::<Vec<_>>();
        let mut receipt_payload = json!({
            "action": "loom_search_result_set_recorded",
            "ordered_hits": ordered_hits,
            "total": scored.all_hits.len(),
            "semantic_available": scored.response.semantic_available,
            "embedding_model": request.query_embedding_model,
            "query_text": request.query,
            "retrieval_mode": "hybrid_rag",
            "mode_reason": if scored.response.semantic_available { "exact_scope_keyword_trigram_vector_graph" } else { "exact_scope_keyword_trigram_graph" },
            "decisions": { "content_type": request.content_type.as_ref().map(LoomBlockContentType::as_str), "tag_ids": request.tag_ids, "semantic_available": scored.response.semantic_available, "result_count": scored.all_hits.len() },
            "result_set_id": result_set_id,
            "trace_id": trace_id,
            "query_fingerprint": query_fingerprint,
            "result_set_fingerprint": result_set_fingerprint,
            "contributor_manifest": scored.contributor_manifest,
            "source_index_event_ids": scored.all_hits.iter().map(|(_, id, _)| id).collect::<Vec<_>>(),
        });
        // SurrealQL NULL is not NONE: fn::wp012_search_evidence compares
        // `$receipt.payload.embedding_model = $row.embedding_model`, and the result-set
        // row stores an absent model as NONE. Serializing `None` as JSON null would make
        // that exact check fail and silently deny the result-set CREATE, so an absent
        // model is omitted from the receipt payload (read back as NONE).
        if request.query_embedding_model.is_none() {
            if let Some(fields) = receipt_payload.as_object_mut() {
                fields.remove("embedding_model");
            }
        }
        let event = receipt_write(
            receipt_event(
                scope,
                KernelEventType::KnowledgeRetrievalTraceRecorded,
                "loom_search_result_set",
                &result_set_id,
                "loom_search::surreal_search",
                // Not the fingerprint of the hits: equal hits, or none, are the rule for other queries and logins,
                // and the ledger allows a key once in the whole store.
                &identity_hash,
                receipt_payload,
            )?,
            scope,
        )?;
        let exact = exact_scope_bindings(scope);
        let semantic_available = scored.response.semantic_available;
        let embedding_model = request.query_embedding_model.clone();
        let trace = SearchTraceContent {
            trace_id: trace_id.clone(),
            workspace_id: RecordId::new("workspaces", scope.workspace_id.as_str().to_owned()),
            retrieval_mode: "hybrid_rag".to_owned(),
            mode_reason: if semantic_available {
                "exact_scope_keyword_trigram_vector_graph"
            } else {
                "exact_scope_keyword_trigram_graph"
            }
            .to_owned(),
            query_text: Some(request.query.clone()),
            bundle_id: None,
            contributor_manifest: scored.contributor_manifest.clone(),
            decisions: json!({
                "content_type": request.content_type.as_ref().map(LoomBlockContentType::as_str),
                "tag_ids": request.tag_ids,
                "semantic_available": semantic_available,
                "result_count": scored.all_hits.len(),
            }),
            trace_receipt_event_id: RecordId::new("kernel_event_ledger", event.event_id.clone()),
            owner_account_id: exact.owner_account_id.clone(),
            actor_principal_id: exact.actor_principal_id.clone(),
            authenticated_session_id: exact.authenticated_session_id.clone(),
            access_space_id: exact.access_space_id.clone(),
            query_fingerprint: query_fingerprint.clone(),
            result_set_fingerprint: result_set_fingerprint.clone(),
        };
        let result_set = SearchResultSetContent {
            result_set_id: result_set_id.clone(),
            trace_id: RecordId::new("knowledge_retrieval_traces", trace_id.clone()),
            owner_account_id: exact.owner_account_id,
            actor_principal_id: exact.actor_principal_id,
            authenticated_session_id: exact.authenticated_session_id,
            access_space_id: exact.access_space_id,
            workspace_id: exact.workspace_id,
            query_fingerprint: query_fingerprint.clone(),
            result_set_fingerprint: result_set_fingerprint.clone(),
            semantic_available,
            embedding_model,
            contributor_manifest: scored.contributor_manifest.clone(),
            total: scored.all_hits.len() as i64,
            receipt_event_id: RecordId::new("kernel_event_ledger", event.event_id.clone()),
        };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredSearchEvidence, _>(
                            PERSIST_SEARCH_QUERY,
                            PersistSearchBindings {
                                trace_record: RecordId::new("knowledge_retrieval_traces", trace_id),
                                result_set_record: RecordId::new(
                                    "loom_search_result_sets",
                                    result_set_id,
                                ),
                                trace,
                                result_set,
                                event,
                            },
                            5,
                        )
                        .await
                })
            })
            .await?;
        let stored = one(rows, "Loom search evidence")?;
        Ok(SurrealLoomSearchEvidence {
            response: scored.response,
            trace_id: stored.trace_id,
            result_set_id: stored.result_set_id,
            receipt_event_id: stored.receipt_event_id,
            query_fingerprint,
            result_set_fingerprint,
            changed: stored.changed,
        })
    }
}

pub async fn bootstrap_loom_search_schema(
    storage: &SurrealStorage,
) -> Result<(), SurrealStorageError> {
    storage
        .with_admin_operation(|database| Box::pin(async move { database.query(SCHEMA).await }))
        .await?;
    Ok(())
}

const PERSIST_SEARCH_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $existing = (SELECT * OMIT id, created_at FROM $result_set_record LIMIT 2);
LET $trace_existing = (SELECT * OMIT id, created_at FROM $trace_record LIMIT 2);
LET $search_receipt_key = $event.idempotency_key;
LET $event_existing = (SELECT event_id, event_version, kernel_task_run_id, session_run_id, aggregate_type, aggregate_id, idempotency_key, event_type, actor_kind, actor_id, causation_id, correlation_id, payload_hash, source_component, payload, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, wsids, authority_resource_id, authority_session_id, authority_capability_id, authority_action FROM kernel_event_ledger
WHERE idempotency_key = $search_receipt_key
  AND owner_account_id = $event.owner_account_id
  AND actor_principal_id = $event.actor_principal_id
  AND authenticated_session_id = $event.authenticated_session_id
  AND access_space_id = $event.access_space_id
  AND workspace_id = $event.workspace_id
LIMIT 2);
IF array::len($existing) > 1 OR array::len($trace_existing) > 1
   OR array::len($event_existing) > 1 {
    THROW 'MT-016 search evidence identity or receipt is ambiguous';
} ELSE IF array::len($existing) = 1 {
    IF object::from_entries(array::filter(object::entries($existing[0]), |$entry| $entry[1] != NONE)) != object::from_entries(array::filter(object::entries(object::extend($result_set, { receipt_event_id: $existing[0].receipt_event_id })), |$entry| $entry[1] != NONE))
       OR array::len($trace_existing) != 1 OR object::from_entries(array::filter(object::entries($trace_existing[0]), |$entry| $entry[1] != NONE)) != object::from_entries(array::filter(object::entries(object::extend($trace, { trace_receipt_event_id: $existing[0].receipt_event_id })), |$entry| $entry[1] != NONE))
       OR array::len($event_existing) != 1
       OR $event_existing[0].event_id != record::id($existing[0].receipt_event_id)
       OR object::from_entries(array::filter(object::entries(object::remove($event_existing[0], 'event_id')), |$entry| $entry[1] != NONE)) != object::from_entries(array::filter(object::entries(object::remove(object::remove($event, 'created_at'), 'event_id')), |$entry| $entry[1] != NONE)) {
        THROW 'MT-016 committed search evidence is internally inconsistent';
    };
    RETURN [{ trace_id: record::id($existing[0].trace_id),
        result_set_id: $existing[0].result_set_id,
        receipt_event_id: record::id($existing[0].receipt_event_id),
        changed: false }];
} ELSE {
    IF array::len($trace_existing) != 0 OR array::len($event_existing) != 0 {
        THROW 'MT-016 search receipt or derivative exists without result-set authority';
    };
    CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event;
    CREATE $trace_record CONTENT $trace;
    LET $made = (CREATE $result_set_record CONTENT $result_set RETURN VALUE id);
    -- The database writes the hits of the receipt with the result set (event wp012_search_result_set_hits). The rule of the
    -- table refuses without an error, and it also asks whether every hit is stored.
    IF array::len($made) != 1 { THROW 'MT-016 search evidence was not stored'; };
    RETURN [{ trace_id: $trace.trace_id,
        result_set_id: $result_set.result_set_id,
        receipt_event_id: $event.event_id,
        changed: true }];
};
COMMIT TRANSACTION;
"#;

fn validate_embedding_registration(registration: &RoleBoundModelRegistration) -> StorageResult<()> {
    let capabilities = &registration.registration.declared_capabilities;
    if registration.runtime_role != ModelRuntimeRole::Embedding {
        return Err(StorageError::Validation(
            "MT-016 registration must use the dedicated embedding role",
        ));
    }
    if !capabilities.supports_embedding {
        return Err(StorageError::Validation(
            "MT-016 embedding registration must declare supports_embedding",
        ));
    }
    if capabilities.embedding_dimension != Some(EMBEDDING_DIMENSION) {
        return Err(StorageError::Validation(
            "MT-016 embedding registration must declare dimension 768",
        ));
    }
    if registration.registration.provider != crate::model_runtime::ProviderKind::Local {
        return Err(StorageError::Validation(
            "MT-016 embedded model registration requires the local provider",
        ));
    }
    Ok(())
}

fn validate_block_scope(
    scope: &ExactResourceScopeAttribution,
    block: &LoomBlock,
) -> StorageResult<()> {
    if block.block_id.trim().is_empty() || block.workspace_id != scope.workspace_id.as_str() {
        return Err(StorageError::Validation(
            "MT-016 Loom block must have identity in the exact workspace scope",
        ));
    }
    Ok(())
}

fn validate_index_embedding(
    model: Option<&SurrealEmbeddingRegistration>,
    embedding: Option<&[f32]>,
) -> StorageResult<(Option<String>, Option<i64>)> {
    match (model, embedding) {
        (None, None) => Ok((None, None)),
        (Some(model), Some(embedding)) => {
            if model.runtime_role != ModelRuntimeRole::Embedding
                || !model.declared_capabilities.supports_embedding
                || model.embedding_dimension != EMBEDDING_DIMENSION
                || model.lifecycle_state != "active"
                || embedding.len() != EMBEDDING_DIMENSION
            {
                return Err(StorageError::Validation(
                    "MT-016 index vector/model identity or dimension is invalid",
                ));
            }
            Ok((
                Some(model.embedding_space_id.clone()),
                Some(EMBEDDING_DIMENSION as i64),
            ))
        }
        _ => Err(StorageError::Validation(
            "MT-016 index vectors require the exact dedicated embedding selection",
        )),
    }
}

fn validate_search_request(request: &LoomSearchV2Request) -> StorageResult<()> {
    if request.limit > 1000 {
        return Err(StorageError::Validation("Loom search limit exceeds 1000"));
    }
    if request.query_embedding.is_some() != request.query_embedding_model.is_some() {
        return Err(StorageError::Validation(
            "MT-016 semantic search requires both vector and embedding-space identity",
        ));
    }
    if request
        .query_embedding_model
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(StorageError::Validation(
            "MT-016 embedding-space identity must not be empty",
        ));
    }
    Ok(())
}

fn score_rows(
    rows: Vec<SearchIndexRow>,
    edges: &[EdgeRow],
    request: &LoomSearchV2Request,
) -> StorageResult<ScoredSearch> {
    let mut contributors = BTreeMap::new();
    let normalized_query = request.query.trim().to_lowercase();
    let tokens = normalized_query
        .split_whitespace()
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    let dimension_matches = request
        .query_embedding
        .as_ref()
        .is_none_or(|embedding| embedding.len() == EMBEDDING_DIMENSION);
    let semantic_available = request.query_embedding.is_some() && dimension_matches;
    let semantic_unavailable_reason = if semantic_available {
        None
    } else if let Some(embedding) = request.query_embedding.as_ref() {
        Some(SemanticUnavailableReason::DimMismatch {
            expected: EMBEDDING_DIMENSION,
            actual: embedding.len(),
        })
    } else {
        Some(SemanticUnavailableReason::NoModel)
    };
    let mut scored = Vec::new();
    for row in rows {
        if request
            .content_type
            .as_ref()
            .is_some_and(|filter| filter.as_str() != row.content_type)
        {
            continue;
        }
        if !request.tag_ids.is_empty()
            && !edges.iter().any(|edge| {
                edge.source_block_id == row.block_id
                    && edge.edge_type == "tag"
                    && request.tag_ids.contains(&edge.target_block_id)
            })
        {
            continue;
        }
        let text = row.search_text.to_lowercase();
        let fts_rank = if tokens.is_empty() {
            1.0
        } else {
            tokens.iter().filter(|token| text.contains(**token)).count() as f64
                / tokens.len() as f64
        };
        let trgm_sim = trigram_similarity(&normalized_query, &text);
        let vector_sim = if semantic_available {
            row.vector_sim
        } else {
            0.0
        };
        if !tokens.is_empty() && fts_rank == 0.0 && trgm_sim == 0.0 && vector_sim <= 0.0 {
            continue;
        }
        let edge_degree = edges
            .iter()
            .filter(|edge| {
                edge.source_block_id == row.block_id || edge.target_block_id == row.block_id
            })
            .count() as i64;
        let score = fts_rank * 0.45
            + trgm_sim * 0.20
            + vector_sim * 0.35
            + edge_degree as f64 * request.graph_boost;
        // The receipt is JSON, which has no infinite number, so the hit could never match it. Nothing is stored yet.
        if !score.is_finite() {
            return Err(StorageError::Validation("Loom search score must be finite"));
        }
        contributors.insert(format!("index:{}", row.block_id), json!({
            "kind": "index", "block_id": row.block_id,
            "index_event_id": row.index_event_id, "index_fingerprint": row.mutation_fingerprint,
        }));
        for edge in edges.iter().filter(|edge| edge.source_block_id == row.block_id || edge.target_block_id == row.block_id) {
            contributors.insert(format!("edge:{}", edge.edge_id), json!({
                "kind": "edge", "edge_id": edge.edge_id, "receipt_event_id": edge.event_ledger_event_id,
                "source_block_id": edge.source_block_id, "target_block_id": edge.target_block_id,
                "edge_type": edge.edge_type,
            }));
        }
        let block = stored_block(&row)?;
        let highlight = highlight(&row.search_text, &tokens);
        scored.push((
            LoomSearchV2Hit {
                block,
                score,
                fts_rank,
                trgm_sim,
                vector_sim,
                edge_degree,
                highlight,
            },
            row.index_event_id,
            row.mutation_fingerprint,
        ));
    }
    scored.sort_by(|left, right| {
        right
            .0
            .score
            .total_cmp(&left.0.score)
            .then_with(|| left.0.block.block_id.cmp(&right.0.block.block_id))
    });
    let mut facets = BTreeMap::new();
    for (hit, _, _) in &scored {
        *facets
            .entry(hit.block.content_type.as_str().to_owned())
            .or_insert(0) += 1;
    }
    let total = scored.len() as i64;
    let limit = if request.limit == 0 {
        20
    } else {
        request.limit
    } as usize;
    let hits = scored
        .iter()
        .skip(request.offset as usize)
        .take(limit)
        .map(|(hit, _, _)| hit.clone())
        .collect();
    Ok(ScoredSearch {
        response: LoomSearchV2Response {
            hits,
            content_type_facets: facets,
            semantic_available,
            semantic_unavailable_reason,
            total,
        },
        all_hits: scored,
        contributor_manifest: json!(contributors.into_values().collect::<Vec<_>>()),
    })
}

fn stored_block(row: &SearchIndexRow) -> StorageResult<LoomBlock> {
    Ok(LoomBlock {
        block_id: row.block_id.clone(),
        workspace_id: row.workspace_id.clone(),
        content_type: LoomBlockContentType::from_str(&row.content_type)?,
        document_id: row.document_id.clone(),
        asset_id: row.asset_id.clone(),
        title: row.title.clone(),
        original_filename: row.original_filename.clone(),
        content_hash: row.content_hash.clone(),
        pinned: row.pinned,
        favorite: row.favorite,
        pin_order: row.pin_order.map(|value| value as i32),
        journal_date: row.journal_date.clone(),
        created_at: row.created_at,
        updated_at: row.updated_at,
        imported_at: row.imported_at,
        derived: serde_json::from_value::<LoomBlockDerived>(row.derived_json.clone())?,
    })
}

fn stored_embedding(
    row: StoredEmbeddingRegistration,
) -> StorageResult<SurrealEmbeddingRegistration> {
    let runtime_role = match row.runtime_role.as_str() {
        "embedding" => ModelRuntimeRole::Embedding,
        "completion" => ModelRuntimeRole::Completion,
        _ => {
            return Err(StorageError::Validation(
                "stored model runtime role is invalid",
            ))
        }
    };
    Ok(SurrealEmbeddingRegistration {
        registry_row_id: row.registry_row_id,
        artifact_sha256: row.artifact_sha256,
        runtime_model_id: row.last_observed_runtime_model_id,
        runtime_binding: row.runtime_binding,
        runtime_role,
        declared_capabilities: serde_json::from_value(row.capabilities)?,
        base_model_tag: row.base_model_tag,
        embedding_space_id: row.embedding_space_id,
        embedding_dimension: usize::try_from(row.embedding_dimension)
            .map_err(|_| StorageError::Validation("stored embedding dimension is invalid"))?,
        lifecycle_state: row.lifecycle_state,
        selection_event_id: row.selection_event_id,
        changed: row.changed,
    })
}

fn one<T>(rows: Vec<T>, label: &'static str) -> StorageResult<T> {
    if rows.len() != 1 {
        return Err(StorageError::Validation(label));
    }
    Ok(rows.into_iter().next().expect("one row checked"))
}

fn exact_scope_bindings(scope: &ExactResourceScopeAttribution) -> ExactScopeBindings {
    ExactScopeBindings {
        owner_account_id: scope.owner_account_id.to_string(),
        actor_principal_id: scope.actor_principal_id.to_string(),
        authenticated_session_id: scope.authenticated_session_id.to_string(),
        access_space_id: scope.access_space_id.to_string(),
        workspace_id: RecordId::new("workspaces", scope.workspace_id.as_str().to_owned()),
    }
}

fn scope_json(scope: &ExactResourceScopeAttribution) -> Value {
    json!({
        "owner_account_id": scope.owner_account_id.to_string(),
        "actor_principal_id": scope.actor_principal_id.to_string(),
        "authenticated_session_id": scope.authenticated_session_id.to_string(),
        "access_space_id": scope.access_space_id.to_string(),
        "workspace_id": scope.workspace_id.as_str(),
    })
}

pub(crate) fn keyword_index(
    scope: &ExactResourceScopeAttribution,
    block: &LoomBlock,
) -> StorageResult<(IndexContent, KernelReceiptWrite)> {
    validate_block_scope(scope, block)?;
    let search_text = block_search_text(block);
    let source_content_hash = block.content_hash.clone().unwrap_or_else(|| sha256_hex(&search_text));
    let fingerprint = sha256_json(&json!({
        "scope": scope_json(scope), "block_id": block.block_id,
        "content_type": block.content_type.as_str(), "source_content_hash": source_content_hash,
        "search_text": search_text, "embedding_model": Option::<String>::None,
        "embedding": Option::<Vec<f32>>::None,
    }))?;
    let event = receipt_write(receipt_event(scope, KernelEventType::KnowledgeLoomBlockIndexed,
        "loom_block_search_index", &block.block_id, "loom_search_v2", &fingerprint,
        json!({"action": "loom_block_indexed", "block_id": block.block_id,
            "embedding_space_id": Option::<String>::None, "mutation_fingerprint": fingerprint}))?, scope)?;
    let exact = exact_scope_bindings(scope);
    Ok((IndexContent {
        block_id: RecordId::new("loom_blocks", block.block_id.clone()),
        owner_account_id: exact.owner_account_id, actor_principal_id: exact.actor_principal_id,
        authenticated_session_id: exact.authenticated_session_id, access_space_id: exact.access_space_id,
        workspace_id: exact.workspace_id, content_type: block.content_type.as_str().to_owned(),
        search_text, source_content_hash, embedding: None, embedding_model: None,
        embedding_dimension: None, lifecycle_state: "active".to_owned(), mutation_fingerprint: fingerprint,
        index_event_id: RecordId::new("kernel_event_ledger", event.event_id.clone()), indexed_at: Utc::now(),
    }, event))
}

fn block_search_text(block: &LoomBlock) -> String {
    [
        block.title.as_deref(),
        block.original_filename.as_deref(),
        block.derived.full_text_index.as_deref(),
        block.derived.auto_caption.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
}

fn trigram_similarity(left: &str, right: &str) -> f64 {
    fn trigrams(value: &str) -> std::collections::BTreeSet<String> {
        let chars = format!("  {} ", value).chars().collect::<Vec<_>>();
        chars
            .windows(3)
            .map(|window| window.iter().collect())
            .collect()
    }
    if left.is_empty() {
        return 1.0;
    }
    let left = trigrams(left);
    let right = trigrams(right);
    let union = left.union(&right).count();
    if union == 0 {
        0.0
    } else {
        left.intersection(&right).count() as f64 / union as f64
    }
}

fn highlight(text: &str, tokens: &[&str]) -> String {
    let mut value = text.chars().take(240).collect::<String>();
    for token in tokens.iter().take(3) {
        if let Some(start) = value.to_lowercase().find(*token) {
            let end = start + token.len();
            if value.is_char_boundary(start) && value.is_char_boundary(end) {
                value.insert_str(end, "</mark>");
                value.insert_str(start, "<mark>");
            }
        }
    }
    value
}

fn receipt_event(
    scope: &ExactResourceScopeAttribution,
    event_type: KernelEventType,
    aggregate_type: &str,
    aggregate_id: &str,
    source_component: &str,
    mutation_fingerprint: &str,
    payload: Value,
) -> StorageResult<NewKernelEvent> {
    NewKernelEvent::builder(
        format!("MT016-{mutation_fingerprint}"),
        scope.authenticated_session_id.to_string(),
        event_type,
        KernelActor::System(source_component.to_owned()),
    )
    .aggregate(aggregate_type, aggregate_id)
    .idempotency_key(format!("MT016-{aggregate_type}-{mutation_fingerprint}"))
    .source_component(source_component)
    .payload(payload)
    .build()
    .map_err(|_| StorageError::Validation("MT-016 EventLedger receipt is invalid"))
}

fn receipt_write(
    event: NewKernelEvent,
    scope: &ExactResourceScopeAttribution,
) -> StorageResult<KernelReceiptWrite> {
    let (event, authority) = super::event_ledger::prepare_scoped_loom_event(event, scope)?;
    Ok(KernelReceiptWrite {
        event_id: event.event_id,
        event_version: event.event_version,
        kernel_task_run_id: event.kernel_task_run_id,
        session_run_id: event.session_run_id,
        aggregate_type: event.aggregate_type,
        aggregate_id: event.aggregate_id,
        idempotency_key: event.idempotency_key,
        event_type: event.event_type.to_string(),
        actor_kind: event.actor.actor_kind().to_owned(),
        actor_id: event.actor.actor_id().to_owned(),
        causation_id: event.causation_id,
        correlation_id: event.correlation_id,
        payload_hash: event.payload_hash,
        source_component: event.source_component,
        payload: event.payload,
        owner_account_id: scope.owner_account_id.to_string(),
        actor_principal_id: scope.actor_principal_id.to_string(),
        authenticated_session_id: scope.authenticated_session_id.to_string(),
        access_space_id: scope.access_space_id.to_string(),
        workspace_id: scope.workspace_id.as_str().to_owned(),
        wsids: authority.wsids,
        authority_resource_id: authority.authority_resource_id,
        authority_session_id: authority.authority_session_id,
        authority_capability_id: authority.authority_capability_id,
        authority_action: authority.authority_action,
        created_at: authority.created_at,
    })
}

fn sha256_json(value: &Value) -> StorageResult<String> {
    Ok(sha256_hex(&serde_json::to_string(value)?))
}

fn sha256_hex(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

#[cfg(feature = "test-utils")]
async fn set_lifecycle_fixture(
    storage: &SurrealStorage,
    table: &str,
    record_id: &str,
    lifecycle_state: &str,
) -> StorageResult<()> {
    if !matches!(lifecycle_state, "active" | "stale" | "revoked") {
        return Err(StorageError::Validation(
            "MT-016 fixture lifecycle state is invalid",
        ));
    }
    let record = RecordId::new(table, record_id.to_owned());
    let lifecycle_state = lifecycle_state.to_owned();
    let rows = storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<Value, _>(
                        SET_LIFECYCLE_FIXTURE_QUERY,
                        LifecycleFixtureBindings {
                            record,
                            lifecycle_state,
                        },
                    )
                    .await
            })
        })
        .await?;
    if rows.len() != 1 {
        return Err(StorageError::Validation(
            "MT-016 fixture target does not exist",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod reindex_unattributed_index_row_tests {
    //! SC-4 (MT-173), schema repair spec row 4 code guard: REINDEX_QUERY read the stored row's receipt
    //! as `record::id(index_event_id)`, which SurrealDB 3.2.0 rejects for NONE (InvalidFunctionArguments:
    //! the argument must coerce to a record), so re-indexing a block whose index row has no receipt
    //! aborted the whole transaction. Runs the production storage reindex
    //! (`SurrealLoomSearchStore::reindex_block`, called by `loom_search::reindex_block` when no
    //! embedding model is selected) as the account record user inside the Loom session receipt scope
    //! the journal route sets, on the full production schema composition. On the old text it fails at
    //! the unattributed reindex `expect`.
    //!
    //! The workspace, both blocks and their protected resources and grants are root writes with full
    //! field processing. The attributed index row is written by the production reindex. The
    //! unattributed row has the shape the row-4 writers store (block, workspace, content type, search
    //! text, lifecycle, indexed_at; no scope, hash, fingerprint or receipt). The current schema requires
    //! all of those, so that one row is written under `OPTION IMPORT` (no field processing, indexes
    //! still maintained).
    use super::super::resource_authority::{
        RecordUserScope, ResourceAction, ResourceGrantSpec, ResourceKind,
    };
    use super::*;
    use crate::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId, WorkspaceScopeRef,
    };
    use uuid::Uuid;

    const BINDING: &str = "sc4-loom-reindex-binding";
    const ACTOR: &str = "sc4-loom-reindex-actor";
    const SEED_WORKSPACE: &str = "CREATE $workspace SET name = 'SC-4 Loom reindex workspace';";
    const SEED_BLOCK: &str = "CREATE $block CONTENT { block_id: record::id($block), workspace_id: $workspace, \
        created_in_session_id: $session_record, owner_account_id: $owner_account_id, \
        actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, \
        access_space_id: $access_space_id, content_type: 'note', title: $title };";
    const IMPORT_UNATTRIBUTED_INDEX_ROW: &str = "OPTION IMPORT; CREATE $index_record CONTENT { \
        block_id: $block, workspace_id: $workspace, content_type: 'note', search_text: $search_text, \
        lifecycle_state: 'active', indexed_at: time::now() };";
    const READ_INDEX_ROW: &str = "SELECT record::id(block_id) AS block_id, index_event_id, \
        mutation_fingerprint, owner_account_id FROM $index_record;";
    const READ_RECEIPT: &str = "SELECT event_type, aggregate_type, aggregate_id, source_component, wsids \
        FROM type::record('kernel_event_ledger', $event_id);";

    #[derive(SurrealValue)]
    struct WorkspaceSeed {
        workspace: RecordId,
    }

    #[derive(SurrealValue)]
    struct BlockSeed {
        block: RecordId,
        index_record: RecordId,
        workspace: RecordId,
        session_record: RecordId,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        title: Option<String>,
        search_text: String,
    }

    #[derive(SurrealValue)]
    struct IndexKey {
        index_record: RecordId,
    }

    #[derive(Debug, SurrealValue)]
    struct StoredIndexRow {
        block_id: String,
        index_event_id: Option<RecordId>,
        mutation_fingerprint: Option<String>,
        owner_account_id: Option<String>,
    }

    #[derive(SurrealValue)]
    struct ReceiptKey {
        event_id: String,
    }

    #[derive(Debug, SurrealValue)]
    struct StoredReceipt {
        event_type: String,
        aggregate_type: String,
        aggregate_id: String,
        source_component: String,
        wsids: Vec<String>,
    }

    fn note(workspace: &str, title: &str) -> LoomBlock {
        let now = Utc::now();
        LoomBlock {
            block_id: Uuid::now_v7().to_string(),
            workspace_id: workspace.to_owned(),
            content_type: LoomBlockContentType::Note,
            document_id: None,
            asset_id: None,
            title: Some(title.to_owned()),
            original_filename: None,
            content_hash: None,
            pinned: false,
            favorite: false,
            pin_order: None,
            journal_date: None,
            created_at: now,
            updated_at: now,
            imported_at: None,
            derived: LoomBlockDerived::default(),
        }
    }

    async fn root<B>(storage: &SurrealStorage, statement: &'static str, bindings: B)
    where
        B: SurrealValue + Send + 'static,
    {
        storage
            .with_data_operation(move |database| {
                Box::pin(async move { database.query_bound(statement, bindings).await })
            })
            .await
            .expect("root seed write");
    }

    async fn stored_row(storage: &SurrealStorage, block_id: &str) -> StoredIndexRow {
        let key = IndexKey {
            index_record: RecordId::new("loom_block_search_index", block_id.to_owned()),
        };
        let mut rows = storage
            .with_data_operation(move |database| {
                Box::pin(async move { database.query_values::<StoredIndexRow, _>(READ_INDEX_ROW, key).await })
            })
            .await
            .expect("read the stored index row as root");
        assert_eq!(rows.len(), 1, "exactly one index row for block {block_id}");
        rows.remove(0)
    }

    async fn stored_receipt(storage: &SurrealStorage, event_id: &str) -> StoredReceipt {
        let key = ReceiptKey { event_id: event_id.to_owned() };
        let mut rows = storage
            .with_data_operation(move |database| {
                Box::pin(async move { database.query_values::<StoredReceipt, _>(READ_RECEIPT, key).await })
            })
            .await
            .expect("read the stored receipt as root");
        assert_eq!(rows.len(), 1, "exactly one stored receipt {event_id}");
        rows.remove(0)
    }

    async fn reindex(
        storage: &SurrealStorage,
        scope: &RecordUserScope,
        exact: &ExactResourceScopeAttribution,
        block: &LoomBlock,
    ) -> StorageResult<SurrealLoomIndexMutation> {
        let store = SurrealLoomSearchStore::new(storage.clone());
        storage
            .with_record_user_scope(
                scope.clone(),
                super::super::event_ledger::with_loom_session_receipt(
                    KernelActor::Operator(ACTOR.to_owned()),
                    exact.workspace_id.as_str().to_owned(),
                    store.reindex_block(exact, block, None, None),
                ),
            )
            .await
    }

    async fn body(storage: &SurrealStorage) {
        let capabilities = vec!["fs.read".to_owned(), "fs.write".to_owned()];
        let principal = storage
            .provision_principal(
                "sc4-loom-reindex-account", "sc4-loom-reindex-principal", "human_account", ACTOR, "Operator",
                &capabilities, "sc4-loom-reindex-space", Some(BINDING), std::time::Duration::from_secs(3600),
            )
            .await
            .expect("provision the Loom account principal");
        let identity = &principal.identity;
        let workspace = Uuid::now_v7().to_string();
        let workspace_resource = storage
            .register_workspace_resource(identity, &workspace)
            .await
            .expect("register the Loom workspace resource");
        let workspace_grant = storage
            .grant_resource(&identity.account_id, &identity.access_space_id, ResourceGrantSpec {
                principal_id: identity.principal_id.clone(), resource_id: workspace_resource.resource_id.clone(),
                actions: vec![ResourceAction::Read, ResourceAction::Create, ResourceAction::Update],
                capability_ids: capabilities.clone(), expires_at: Some(principal.session.expires_at),
                delegation_chain: vec![],
            })
            .await
            .expect("grant the Loom workspace");
        let uuid = |value: &str| Uuid::parse_str(value).expect("provisioned identities are UUIDs");
        let exact = ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::from_uuid(uuid(&identity.account_id)),
            actor_principal_id: ActorPrincipalId::from_uuid(uuid(&identity.principal_id)),
            authenticated_session_id: AuthenticatedSessionRef::from_uuid(uuid(&principal.session.session_id)),
            access_space_id: AccessSpaceRef::from_uuid(uuid(&identity.access_space_id)),
            workspace_id: WorkspaceScopeRef::new(workspace.clone()).expect("Loom workspace scope"),
        };
        // The journal route's account authority for its reindex: workspace grant, Create, fs.write.
        let scope = RecordUserScope {
            grant_id: Some(workspace_grant.grant_id), workspace_id: Some(workspace.clone()),
            session_token: principal.session.token.clone(), channel_binding_hash: Some(BINDING.to_owned()),
            resource_id: workspace_resource.resource_id.clone(), session_id: principal.session.session_id.clone(),
            capability_id: "fs.write".to_owned(), action: ResourceAction::Create,
        };

        let workspace_record = RecordId::new("workspaces", workspace.clone());
        root(storage, SEED_WORKSPACE, WorkspaceSeed { workspace: workspace_record.clone() }).await;
        let unattributed = note(&workspace, "SC-4 note whose index row has no receipt");
        let attributed = note(&workspace, "SC-4 note indexed with a receipt");
        let seed = |block: &LoomBlock| {
            let bound = exact_scope_bindings(&exact);
            BlockSeed {
                block: RecordId::new("loom_blocks", block.block_id.clone()),
                index_record: RecordId::new("loom_block_search_index", block.block_id.clone()),
                workspace: workspace_record.clone(),
                session_record: RecordId::new("authenticated_sessions", principal.session.session_id.clone()),
                owner_account_id: bound.owner_account_id,
                actor_principal_id: bound.actor_principal_id,
                authenticated_session_id: bound.authenticated_session_id,
                access_space_id: bound.access_space_id,
                title: block.title.clone(),
                search_text: block_search_text(block),
            }
        };
        for block in [&unattributed, &attributed] {
            root(storage, SEED_BLOCK, seed(block)).await;
            let resource = storage
                .register_protected_resource(
                    identity, ResourceKind::LoomBlock, &block.block_id,
                    Some(workspace_resource.resource_id.as_str()), "account_private",
                )
                .await
                .expect("register the Loom block resource under the workspace");
            storage
                .grant_resource(&identity.account_id, &identity.access_space_id, ResourceGrantSpec {
                    principal_id: identity.principal_id.clone(), resource_id: resource.resource_id,
                    actions: vec![ResourceAction::Read, ResourceAction::Create, ResourceAction::Update, ResourceAction::Delete],
                    capability_ids: capabilities.clone(), expires_at: None, delegation_chain: vec![],
                })
                .await
                .expect("grant the Loom block");
        }

        // Attributed row, written by the production reindex.
        let indexed = reindex(storage, &scope, &exact, &attributed)
            .await
            .expect("index the attributed note as the account record user");
        assert!(indexed.changed, "the first reindex writes the attributed row");
        assert_eq!(indexed.block_id, attributed.block_id);
        let stored = stored_row(storage, &attributed.block_id).await;
        assert_eq!(stored.index_event_id, Some(RecordId::new("kernel_event_ledger", indexed.index_event_id.clone())));
        assert_eq!(stored.mutation_fingerprint.as_deref(), Some(indexed.mutation_fingerprint.as_str()));

        // Unattributed row, the shape the row-4 writers store.
        root(storage, IMPORT_UNATTRIBUTED_INDEX_ROW, seed(&unattributed)).await;
        let seeded = stored_row(storage, &unattributed.block_id).await;
        assert_eq!(seeded.block_id, unattributed.block_id);
        assert_eq!(seeded.index_event_id, None, "the seeded index row has no receipt");
        assert_eq!(seeded.mutation_fingerprint, None);
        assert_eq!(seeded.owner_account_id, None);

        let repaired = reindex(storage, &scope, &exact, &unattributed)
            .await
            .expect("re-index the note whose index row has no receipt (SC-4 guard)");
        assert!(repaired.changed, "the unattributed row is replaced by an attributed one");
        assert_eq!(repaired.block_id, unattributed.block_id);
        assert_ne!(repaired.index_event_id, indexed.index_event_id);
        let stored = stored_row(storage, &unattributed.block_id).await;
        assert_eq!(stored.index_event_id, Some(RecordId::new("kernel_event_ledger", repaired.index_event_id.clone())));
        assert_eq!(stored.mutation_fingerprint.as_deref(), Some(repaired.mutation_fingerprint.as_str()));
        assert_eq!(stored.owner_account_id.as_deref(), Some(identity.account_id.as_str()));
        let receipt = stored_receipt(storage, &repaired.index_event_id).await;
        assert_eq!(
            (receipt.event_type.as_str(), receipt.aggregate_type.as_str(), receipt.aggregate_id.as_str(), receipt.source_component.as_str()),
            ("KNOWLEDGE_LOOM_BLOCK_INDEXED", "loom_block_search_index", unattributed.block_id.as_str(), "loom_search_v2"),
        );
        assert_eq!(receipt.wsids, vec![workspace.clone()]);

        // Unchanged re-runs take the receipt branch, which reads each stored id through the guard.
        for (block, expected) in [(&attributed, &indexed), (&unattributed, &repaired)] {
            let again = reindex(storage, &scope, &exact, block)
                .await
                .expect("re-index an unchanged attributed note");
            assert_eq!(again, SurrealLoomIndexMutation { changed: false, ..expected.clone() });
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reindex_replaces_an_index_row_without_receipt_and_keeps_stored_receipt_ids() {
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("the SC-4 reindex proof requires an isolated production-schema store");
        let storage = backend.storage.clone();
        let outcome = tokio::spawn(async move { body(&storage).await }).await;
        // Close before re-raising so a failed reindex cannot leave the store open.
        let removed = backend.close_and_remove().await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic.into_panic());
        }
        removed.expect("remove the SC-4 reindex store");
    }
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
mod search_after_a_new_login_tests {
    //! A person finds and re-indexes in a new login what the same person indexed in an earlier one. Blocks, edge,
    //! edit, index rows and searches come from the production operations as the signed-in person. One test also runs
    //! the search queries as the database owner, who sees every row, so that only the conditions of a query decide.
    use super::super::event_ledger::with_loom_session_receipt;
    use super::super::resource_authority::{ResourceAction, ResourceKind};
    use super::super::SurrealDatabase;
    use super::*;
    use crate::storage::{
        Database, LoomBlockUpdate, LoomEdgeCreatedBy, LoomEdgeType, NewLoomEdge, WriteContext,
    };
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture as Login;
    use std::future::Future;

    /// Runs `operation` as a Loom route does: signed in, on one authorized resource, with the session receipt.
    async fn act<T>(
        login: &Login, kind: ResourceKind, id: &str, action: ResourceAction,
        operation: impl Future<Output = StorageResult<T>>,
    ) -> StorageResult<T> {
        let capability = if matches!(action, ResourceAction::Read) { "fs.read" } else { "fs.write" };
        login.operation(kind, id, action, capability).await.expect("the login holds this right")
            .run(Box::pin(with_loom_session_receipt(
                KernelActor::Operator(login.identity.actor_id.clone()), login.identity.workspace_id.clone(),
                async { Ok(operation.await) },
            ))).await.expect("the operation runs signed in")
    }

    async fn note(login: &Login, title: &str) -> String {
        login.operation(ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Create, "fs.write")
            .await.expect("the login may create in the workspace")
            .create_loom_note(title).await.expect("the note is created and indexed")
    }

    async fn link(login: &Login, source: &str, target: &str) {
        let workspace = login.identity.workspace_id.as_str();
        let database = SurrealDatabase::new(login.storage.clone());
        let context = WriteContext::human(Some(login.identity.actor_id.clone()));
        act(login, ResourceKind::Workspace, workspace, ResourceAction::Create, database.create_loom_edge(&context, NewLoomEdge {
            edge_id: None, workspace_id: workspace.to_owned(), source_block_id: source.to_owned(),
            target_block_id: target.to_owned(), edge_type: LoomEdgeType::Mention, created_by: LoomEdgeCreatedBy::User,
            crdt_site_id: None, source_anchor: None,
        })).await.expect("the edge is created");
    }

    async fn search(login: &Login, query: &str) -> Vec<(String, i64)> {
        login.search_loom(query).await.expect("the search runs")
    }

    async fn read_block(login: &Login, block: &str) -> StorageResult<LoomBlock> {
        let database = SurrealDatabase::new(login.storage.clone());
        let workspace = login.identity.workspace_id.as_str();
        act(login, ResourceKind::Workspace, workspace, ResourceAction::Read, database.get_loom_block(workspace, block)).await
    }

    /// Re-indexes `block` on the resource and with the action that the login may use.
    async fn reindex(login: &Login, kind: ResourceKind, id: &str, action: ResourceAction, block: &LoomBlock)
        -> StorageResult<SurrealLoomIndexMutation> {
        let store = SurrealLoomSearchStore::new(login.storage.clone());
        act(login, kind, id, action, store.reindex_block(&login.identity.exact, block, None, None)).await
    }

    #[derive(SurrealValue)]
    struct RowKey { index_record: RecordId, other_login: String }

    #[derive(Debug, PartialEq, SurrealValue)]
    struct StoredLogins { row: String, receipt: String, receipt_id: String }

    fn row_key(block: &str) -> RowKey {
        RowKey {
            index_record: RecordId::new("loom_block_search_index", block.to_owned()),
            other_login: uuid::Uuid::now_v7().to_string(),
        }
    }

    /// The login that the index row names, the one that its receipt names, and the receipt itself.
    async fn stored_logins(storage: &SurrealStorage, block: &str) -> StoredLogins {
        let key = row_key(block);
        let mut rows = storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<StoredLogins, _>("SELECT authenticated_session_id AS row, \
                index_event_id.authenticated_session_id AS receipt, record::id(index_event_id) AS receipt_id \
                FROM $index_record;", key).await
        })).await.expect("the database owner reads the index row");
        assert_eq!(rows.len(), 1, "one index row");
        rows.remove(0)
    }

    /// How many index rows and edges the two search queries give the database owner for these three.
    async fn queried(storage: &SurrealStorage, exact: &ExactResourceScopeAttribution) -> (usize, usize) {
        let bindings = || {
            let bound = exact_scope_bindings(exact);
            SearchRowsBindings {
                owner_account_id: bound.owner_account_id, actor_principal_id: bound.actor_principal_id,
                access_space_id: bound.access_space_id, workspace_id: bound.workspace_id,
                query_embedding: None, query_embedding_model: None,
            }
        };
        let (rows, edges) = (bindings(), bindings());
        storage.with_data_operation(move |database| Box::pin(async move {
            Ok((database.query_values::<SearchIndexRow, _>(SEARCH_ROWS_QUERY, rows).await?.len(),
                database.query_values::<EdgeRow, _>(SEARCH_EDGES_QUERY, edges).await?.len()))
        })).await.expect("the search queries run as the database owner")
    }

    /// Red at the state before this change: the search of the second login found nothing, and its re-index of the
    /// edited block ended at 'Loom source is absent, unattributed, or outside exact scope'. The refusal of the ended
    /// login held before as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_login_finds_edits_and_reindexes_the_blocks_of_the_earlier_one() {
        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let first = Box::pin(Login::create(&storage, "loom-new-login", &[])).await.expect("signed-in owner");
        let (harbour, bridge) = (note(&first, "alpha harbour").await, note(&first, "alpha bridge").await);
        link(&first, &harbour, &bridge).await;
        let mut both = vec![(harbour.clone(), 1), (bridge.clone(), 1)];
        both.sort();
        assert_eq!(search(&first, "alpha").await, both, "the login that wrote them");

        let second = Box::pin(first.log_in_again()).await.expect("logout and login");
        assert_ne!(second.identity.session_id, first.identity.session_id);
        assert!(first.operation(ResourceKind::Workspace, &first.identity.workspace_id, ResourceAction::Read, "fs.read")
            .await.is_err(), "the ended login is refused");
        assert_eq!(search(&second, "alpha").await, both, "blocks and edge of the earlier login");

        // An edit as the route does it: the title with its index row, then the re-index.
        let database = SurrealDatabase::new(storage.clone());
        let context = WriteContext::human(Some(second.identity.actor_id.clone()));
        let edited = act(&second, ResourceKind::LoomBlock, &harbour, ResourceAction::Update, database.update_loom_block(
            &context, &second.identity.workspace_id, &harbour,
            LoomBlockUpdate { title: Some("alpha lantern".to_owned()), ..Default::default() },
        )).await.expect("the second login edits the block");
        let unchanged = read_block(&second, &bridge).await.expect("the second login reads the other block");
        for block in [&edited, &unchanged] {
            let indexed = reindex(&second, ResourceKind::LoomBlock, &block.block_id, ResourceAction::Update, block).await
                .expect("the second login re-indexes a block of the first");
            let session = second.identity.session_id.clone();
            assert_eq!(stored_logins(&storage, &block.block_id).await,
                StoredLogins { row: session.clone(), receipt: session, receipt_id: indexed.index_event_id },
                "the present login wrote row and receipt");
        }
        assert_eq!(search(&second, "lantern").await, [(harbour.clone(), 1)], "the edited block, once");
        assert_eq!(search(&second, "alpha").await, both);

        let third = Box::pin(second.log_in_again()).await.expect("logout and login");
        assert_eq!(search(&third, "lantern").await, [(harbour, 1)], "a block of the first login, indexed in the second");
        drop((first, second, third, database, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// The positive control is red at the state before this change. The refusals held before as well. They go red
    /// without the condition on the person, the access space or the account, or if a row no longer had to agree with the
    /// login of its receipt.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nobody_else_finds_or_reindexes_the_blocks_of_an_earlier_login() {
        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let first = Box::pin(Login::create(&storage, "loom-other-person", &[])).await.expect("signed-in owner");
        let (harbour, bridge) = (note(&first, "alpha harbour").await, note(&first, "alpha bridge").await);
        link(&first, &harbour, &bridge).await;
        let owner = Box::pin(first.log_in_again()).await.expect("logout and login");
        assert_eq!(search(&owner, "alpha").await.len(), 2, "positive control: a new login of the same person");

        // Another person of the same account and access space may read the workspace and both blocks.
        let reader = Box::pin(owner.colleague("reader")).await.expect("second person");
        let workspace = owner.identity.workspace_id.clone();
        for (kind, id) in [(ResourceKind::Workspace, &workspace), (ResourceKind::LoomBlock, &harbour),
            (ResourceKind::LoomBlock, &bridge)] {
            owner.grant_to(&reader, kind, id, &[ResourceAction::Read]).await.expect("read right");
        }
        let block = read_block(&reader, &harbour).await.expect("positive control: the reader opens the block");
        assert!(search(&reader, "alpha").await.is_empty(), "the search shows a person only what that person indexed");
        let before = stored_logins(&storage, &harbour).await;
        let refused = reindex(&reader, ResourceKind::Workspace, &workspace, ResourceAction::Read, &block).await
            .expect_err("a reader must not re-index").to_string();
        assert!(refused.contains("MT-016 Loom source is absent, unattributed, or outside exact scope"), "{refused}");
        assert_eq!(stored_logins(&storage, &harbour).await, before, "the refusal wrote nothing");

        // The database owner sees every row, so here the queries alone refuse.
        let own = &owner.identity.exact;
        assert_eq!(queried(&storage, own).await, (2, 1), "positive control");
        let mint = uuid::Uuid::now_v7;
        for (label, other) in [
            ("account", ExactResourceScopeAttribution {
                owner_account_id: crate::swarm_orchestration::resource_scope::OwnerAccountId::from_uuid(mint()), ..own.clone() }),
            ("person", ExactResourceScopeAttribution {
                actor_principal_id: crate::swarm_orchestration::resource_scope::ActorPrincipalId::from_uuid(mint()), ..own.clone() }),
            ("access space", ExactResourceScopeAttribution {
                access_space_id: crate::swarm_orchestration::resource_scope::AccessSpaceRef::from_uuid(mint()), ..own.clone() }),
        ] {
            assert_eq!(queried(&storage, &other).await, (0, 0), "another {label}");
        }

        // A row that names another login than its receipt.
        let key = row_key(&bridge);
        storage.with_data_operation(move |database| Box::pin(async move {
            database.query_bound("UPDATE $index_record SET authenticated_session_id = $other_login;", key).await
        })).await.expect("the database owner damages one row");
        let after = search(&owner, "alpha").await;
        assert_eq!(after, [(harbour.clone(), 1)], "only the row that agrees with its receipt");

        // The right on the remaining block ends.
        owner.give_up(ResourceKind::LoomBlock, &harbour).await.expect("the right is withdrawn");
        assert!(search(&owner, "alpha").await.is_empty(), "a withdrawn right ends the search result");
        let refused = reindex(&owner, ResourceKind::Workspace, &workspace, ResourceAction::Create, &block).await
            .expect_err("a withdrawn right ends the re-index").to_string();
        assert!(refused.contains("MT-016 Loom source is absent, unattributed, or outside exact scope"), "{refused}");
        assert_eq!(stored_logins(&storage, &harbour).await, before, "the refusal wrote nothing");
        drop((first, owner, reader, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// The edit of a title, as the route does it.
    async fn retitle(login: &Login, block: &str, title: &str) -> StorageResult<LoomBlock> {
        let database = SurrealDatabase::new(login.storage.clone());
        let context = WriteContext::human(Some(login.identity.actor_id.clone()));
        act(login, ResourceKind::LoomBlock, block, ResourceAction::Update, database.update_loom_block(
            &context, &login.identity.workspace_id, block,
            LoomBlockUpdate { title: Some(title.to_owned()), ..Default::default() },
        )).await
    }

    /// How many index receipts a block has.
    async fn index_receipts(storage: &SurrealStorage, block: &str) -> usize {
        let key = row_key(block);
        storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<String, _>("SELECT VALUE event_id FROM kernel_event_ledger \
                WHERE aggregate_type = 'loom_block_search_index' AND aggregate_id = record::id($index_record);", key).await
        })).await.expect("the database owner reads the receipts").len()
    }

    /// Red at the state before this change: the first return ended the edit at the unique key of the ledger, with a
    /// model and without one. With the edit repaired alone, the run with a model stays red: the re-index then ends at
    /// 'receipt exists without its mutation' and leaves the block without its vector.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_title_that_returns_in_one_login_is_saved_and_found_again() {
        for with_model in [false, true] {
            let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
            let storage = backend.storage.clone();
            let login = Box::pin(Login::create(&storage, "loom-title", &[])).await.expect("signed-in owner");
            let exact = &login.identity.exact;
            let store = SurrealLoomSearchStore::new(storage.clone());
            let model = if with_model {
                let registration = RoleBoundModelRegistration::embedding(crate::model_runtime::ModelRegistration {
                    model_id: crate::model_runtime::ModelId::new_v7(),
                    artifact_path: std::path::PathBuf::from("title-embedding"),
                    sha256: [0x54; 32],
                    runtime_binding: crate::model_runtime::RuntimeBinding::Candle,
                    declared_capabilities: ModelCapabilities {
                        supports_embedding: true, embedding_dimension: Some(EMBEDDING_DIMENSION), ..Default::default()
                    },
                    base_model_tag: crate::model_runtime::BaseModelTag::new("title-embedding"),
                    registered_at_utc: Utc::now(),
                    registered_by: crate::model_runtime::OperatorId::new(login.identity.account_id.clone()),
                    provider: crate::model_runtime::ProviderKind::Local,
                });
                Some(act(&login, ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Create,
                    store.register_embedding_model(exact, &registration)).await.expect("the embedding model is registered"))
            } else {
                None
            };
            // One direction for each title, so that a vector belongs to one of them only.
            let vector = |title: &str| {
                let mut vector = vec![0.0_f32; EMBEDDING_DIMENSION];
                vector[usize::from(title == "quartz")] = 1.0;
                vector
            };
            let block = note(&login, "harbour").await;
            let mut receipts = BTreeMap::new();
            for (step, title) in ["harbour", "quartz", "harbour", "quartz", "harbour"].into_iter().enumerate() {
                if step > 0 {
                    let edited = retitle(&login, &block, title).await.expect("the title is saved");
                    assert_eq!(edited.title.as_deref(), Some(title), "step {step}");
                }
                let stored = read_block(&login, &block).await.expect("the block is read");
                assert_eq!(stored.title.as_deref(), Some(title), "step {step}");
                let saved = stored_logins(&storage, &block).await.receipt_id;
                let indexed = act(&login, ResourceKind::LoomBlock, &block, ResourceAction::Update, store.reindex_block(
                    exact, &stored, model.as_ref(), model.as_ref().map(|_| vector(title)),
                )).await.expect("the re-index runs");
                assert_eq!(indexed.changed, with_model, "step {step}: only a vector changes what the edit wrote");
                assert_eq!(stored_logins(&storage, &block).await.receipt_id, indexed.index_event_id, "step {step}");
                let pair = (saved, indexed.index_event_id);
                assert_eq!(receipts.entry(title).or_insert_with(|| pair.clone()), &pair, "step {step}: the same receipts");

                let other = if title == "quartz" { "harbour" } else { "quartz" };
                assert_eq!(search(&login, title).await, [(block.clone(), 0)], "step {step}");
                assert!(search(&login, other).await.is_empty(), "step {step}: the earlier title is gone");
                let Some(model) = &model else { continue };
                for (asked, hits) in [(title, 1), (other, 0)] {
                    // The words match neither title, so only the vector can find the block.
                    let request = LoomSearchV2Request {
                        query: "mmm".to_owned(), limit: 25, query_embedding: Some(vector(asked)),
                        query_embedding_model: Some(model.embedding_space_id.clone()), ..Default::default()
                    };
                    let found = act(&login, ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Read,
                        store.search(exact, &request)).await.expect("the search by vector runs").response.hits;
                    assert_eq!(found.len(), hits, "step {step}: the vector of {asked}");
                    assert!(found.iter().all(|hit| hit.block.block_id == block && hit.vector_sim > 0.99), "step {step}");
                }
            }
            assert_eq!(index_receipts(&storage, &block).await, if with_model { 4 } else { 2 }, "one for each text");
            drop((login, store, storage));
            backend.close_and_remove().await.expect("remove the store");
        }
    }

    async fn evidence(login: &Login, query: &str, content_type: Option<LoomBlockContentType>)
        -> StorageResult<SurrealLoomSearchEvidence> {
        let store = SurrealLoomSearchStore::new(login.storage.clone());
        let request = LoomSearchV2Request { query: query.to_owned(), content_type, limit: 25, ..Default::default() };
        act(login, ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Read,
            store.search(&login.identity.exact, &request)).await
    }

    /// Red at the state before this change: the key of a search receipt named only the hits, so the second search with the
    /// same hits, or without any, ended with an error (500 for the user) instead of a result or an empty list. The list
    /// names every search that failed. It goes red as well if two searches shared a receipt, or if a repeated search
    /// wrote a second one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn searches_with_the_same_hits_or_none_each_get_their_result_and_receipt() {
        #[derive(SurrealValue)]
        struct ReceiptKey { event_id: String }
        #[derive(Debug, PartialEq, SurrealValue)]
        struct Asked { login: String, workspace: String, query: String }

        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let first = Box::pin(Login::create(&storage, "loom-equal-hits", &[])).await.expect("signed-in owner");
        let harbour = note(&first, "alpha harbour").await;
        let second = Box::pin(first.another_login()).await.expect("a second login of the same person");
        assert_ne!(second.identity.session_id, first.identity.session_id);
        let stranger = Box::pin(Login::create(&storage, "loom-equal-hits-stranger", &[])).await
            .expect("another person in another workspace");
        assert_ne!(stranger.identity.workspace_id, first.identity.workspace_id);

        let only_notes = Some(LoomBlockContentType::Note);
        let searches = [
            ("a word without a hit", &first, "quartz", None, false),
            ("another word without a hit", &first, "basalt", None, false),
            ("a word with a hit", &first, "alpha", None, true),
            ("the same word for notes only", &first, "alpha", only_notes, true),
            ("the same word in the second login", &second, "alpha", None, true),
            ("no hit in the second login", &second, "quartz", None, false),
            ("no hit for another person in another workspace", &stranger, "quartz", None, false),
        ];
        let mut failed = Vec::new();
        let mut receipts = std::collections::BTreeSet::new();
        for (name, login, query, content_type, found) in &searches {
            let evidence = match evidence(login, query, content_type.clone()).await {
                Ok(evidence) => evidence,
                Err(error) => {
                    failed.push(format!("{name}: {error}"));
                    continue;
                }
            };
            let hits = evidence.response.hits.iter().map(|hit| hit.block.block_id.as_str()).collect::<Vec<_>>();
            assert_eq!(hits, if *found { vec![harbour.as_str()] } else { Vec::new() }, "{name}");
            assert!(evidence.changed, "{name}: a new search is recorded");
            let key = ReceiptKey { event_id: evidence.receipt_event_id.clone() };
            let asked = storage.with_data_operation(move |database| Box::pin(async move {
                database.query_values::<Asked, _>("SELECT authenticated_session_id AS login, workspace_id AS workspace, \
                    payload.query_text AS query FROM type::record('kernel_event_ledger', $event_id);", key).await
            })).await.expect("the database owner reads the receipt");
            assert_eq!(asked, [Asked {
                login: login.identity.session_id.clone(), workspace: login.identity.workspace_id.clone(),
                query: (*query).to_owned(),
            }], "{name}: the receipt names this search");
            assert!(receipts.insert(evidence.receipt_event_id), "{name}: a receipt of its own");
        }
        assert!(failed.is_empty(), "searches that ended with an error: {failed:#?}");

        // The same searches again are the recorded ones.
        for (name, login, query, content_type, _) in &searches {
            let again = evidence(login, query, content_type.clone()).await.expect("the repeated search runs");
            assert!(!again.changed && receipts.contains(&again.receipt_event_id), "{name}: no second receipt");
        }
        drop((first, second, stranger, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// A stored hit. The database writes it, so the program itself has no such type.
    #[derive(Debug, SurrealValue)]
    struct SearchResultContent {
        result_id: String,
        result_set_id: RecordId,
        block_id: RecordId,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        workspace_id: RecordId,
        result_set_fingerprint: String,
        ordinal: i64,
        score: f64,
        fts_rank: f64,
        trgm_sim: f64,
        vector_sim: f64,
        edge_degree: i64,
        highlight: String,
        source_index_event_id: RecordId,
    }

    #[derive(Clone, SurrealValue)]
    struct SearchKey { result_set_id: String, receipt_event_id: String }

    #[derive(SurrealValue)]
    struct ChangedHit { row: surrealdb::types::Value, change: surrealdb::types::Value }

    const STORED_HITS: &str = "SELECT * OMIT id, created_at FROM loom_search_results \
        WHERE result_set_id = type::record('loom_search_result_sets', $result_set_id) ORDER BY ordinal ASC;";

    /// The hits that a search stored, read by the database owner.
    async fn stored_hits<T: SurrealValue + Send + 'static>(storage: &SurrealStorage, key: &SearchKey) -> Vec<T> {
        let key = key.clone();
        storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<T, _>(STORED_HITS, key).await
        })).await.expect("the database owner reads the stored hits")
    }

    /// How many of the stored hits this login may read.
    async fn readable_hits(login: &Login, key: &SearchKey) -> usize {
        let key = key.clone();
        act(login, ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Read, async {
            Ok(login.storage.with_data_operation(move |database| Box::pin(async move {
                database.query_values::<String, _>("SELECT VALUE result_id FROM loom_search_results \
                    WHERE result_set_id = type::record('loom_search_result_sets', $result_set_id);", key).await
            })).await?)
        }).await.expect("the login reads the stored hits").len()
    }

    /// Writes a hit as this login and says how many hits of the search are stored afterwards. The table refuses it with an
    /// error or without one.
    async fn write_hit(login: &Login, key: &SearchKey, hit: ChangedHit) -> usize {
        let _refused = act(login, ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Read, async {
            login.storage.with_data_operation(move |database| Box::pin(async move {
                database.query_bound("LET $hit = object::extend($row, $change); \
                    CREATE type::record('loom_search_results', $hit.result_id) CONTENT $hit;", hit).await
            })).await?;
            Ok(())
        }).await;
        stored_hits::<SearchResultContent>(&login.storage, key).await.len()
    }

    /// Puts these hits in place of the stored ones, as the database owner, whom no rule stops.
    async fn replace_hits(storage: &SurrealStorage, key: &SearchKey, hits: Vec<ChangedHit>) {
        #[derive(SurrealValue)]
        struct Replaced { result_set_id: String, hits: Vec<ChangedHit> }
        let count = hits.len();
        let replaced = Replaced { result_set_id: key.result_set_id.clone(), hits };
        storage.with_data_operation(move |database| Box::pin(async move {
            database.query_bound("DELETE loom_search_results \
                WHERE result_set_id = type::record('loom_search_result_sets', $result_set_id); \
                FOR $item IN $hits { \
                    LET $hit = object::extend($item.row, $item.change); \
                    CREATE type::record('loom_search_results', $hit.result_id) CONTENT $hit; \
                };", replaced).await
        })).await.expect("the database owner replaces the hits");
        assert_eq!(stored_hits::<SearchResultContent>(storage, key).await.len(), count, "positive control");
    }

    /// Red at the state before this change: the rule of the table looked for the hit without its place, so it refused
    /// every hit, the search stored none, and the same search again ended with an error. It goes red as well if a login
    /// could write a hit, if a stored hit that differs from the receipt could be read, or if anyone but the login of the
    /// search could read one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_stored_hits_are_those_of_the_receipt_and_only_their_login_reads_them() {
        fn id(record: &RecordId) -> &str {
            match &record.key {
                surrealdb::types::RecordIdKey::String(id) => id,
                other => panic!("a text id, not {other:?}"),
            }
        }

        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let first = Box::pin(Login::create(&storage, "loom-stored-hits", &[])).await.expect("signed-in owner");
        let (harbour, bridge) = (note(&first, "alpha harbour").await, note(&first, "alpha bridge").await);
        link(&first, &harbour, &bridge).await;
        let found = evidence(&first, "alpha", None).await.expect("the search runs");
        assert!(found.changed, "a new search is recorded");
        let key = SearchKey {
            result_set_id: found.result_set_id.clone(), receipt_event_id: found.receipt_event_id.clone(),
        };

        let receipt = key.clone();
        let named = storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<Value, _>("SELECT payload.ordered_hits AS hits \
                FROM type::record('kernel_event_ledger', $receipt_event_id);", receipt).await
        })).await.expect("the database owner reads the receipt");
        let named = named[0]["hits"].as_array().expect("the hits of the receipt");
        let stored = stored_hits::<SearchResultContent>(&storage, &key).await;
        assert_eq!((stored.len(), named.len(), found.response.hits.len()), (2, 2, 2));
        for (place, ((row, named), hit)) in stored.iter().zip(named).zip(&found.response.hits).enumerate() {
            assert_eq!((row.ordinal, row.edge_degree), (place as i64, 1), "{row:?}");
            assert_eq!((id(&row.block_id), row.score), (hit.block.block_id.as_str(), hit.score), "the answer");
            for (field, value) in [("result_id", row.result_id.as_str()), ("block_id", id(&row.block_id)),
                ("source_index_event_id", id(&row.source_index_event_id)), ("highlight", row.highlight.as_str())] {
                assert_eq!(named[field].as_str(), Some(value), "hit {place}: {field}");
            }
            for (field, value) in [("score", row.score), ("fts_rank", row.fts_rank), ("trgm_sim", row.trgm_sim),
                ("vector_sim", row.vector_sim), ("ordinal", row.ordinal as f64), ("edge_degree", row.edge_degree as f64)] {
                assert_eq!(named[field].as_f64(), Some(value), "hit {place}: {field}");
            }
        }
        let again = evidence(&first, "alpha", None).await.expect("the same search again");
        assert_eq!((again.changed, &again.result_set_id, &again.receipt_event_id),
            (false, &key.result_set_id, &key.receipt_event_id), "the recorded search");

        // A colleague who may read the workspace and both blocks, and another login of the same person.
        let colleague = Box::pin(first.colleague("reader")).await.expect("second person");
        for (kind, resource) in [(ResourceKind::Workspace, &first.identity.workspace_id),
            (ResourceKind::LoomBlock, &harbour), (ResourceKind::LoomBlock, &bridge)] {
            first.grant_to(&colleague, kind, resource, &[ResourceAction::Read]).await.expect("read right");
        }
        read_block(&colleague, &harbour).await.expect("positive control: the colleague opens the block");
        let second = Box::pin(first.another_login()).await.expect("a second login of the same person");
        assert_eq!(readable_hits(&first, &key).await, 2, "positive control");
        assert_eq!(readable_hits(&colleague, &key).await, 0, "a colleague");
        assert_eq!(readable_hits(&second, &key).await, 0, "another login");

        // The database writes the hits with the result set. The login can write none itself, neither a further one nor, when
        // the hits are gone, the same ones again.
        let rows = stored_hits::<surrealdb::types::Value>(&storage, &key).await;
        let hit = |place: usize, change: Value| ChangedHit { row: rows[place].clone(), change: change.into_value() };
        assert_eq!(write_hit(&first, &key, hit(0, json!({"result_id": "LSH-another", "ordinal": 2}))).await, 2, "a further hit");
        replace_hits(&storage, &key, Vec::new()).await;
        for place in [0, 1] {
            assert_eq!(write_hit(&first, &key, hit(place, json!({}))).await, 0, "the unchanged hit {place}");
        }
        assert!(evidence(&first, "alpha", None).await.is_err(), "a search without its hits is not used again");

        // A stored hit that differs from the receipt is not readable, and its search is not used again. One value differs.
        for change in [json!({"result_id": "LSH-another"}), json!({"score": 99.0}), json!({"fts_rank": 99.0}),
            json!({"trgm_sim": 99.0}), json!({"vector_sim": 99.0}), json!({"edge_degree": 7}),
            json!({"highlight": "another"})] {
            replace_hits(&storage, &key, vec![hit(0, change.clone()), hit(1, json!({}))]).await;
            assert_eq!(readable_hits(&first, &key).await, 1, "only the unchanged hit: {change}");
            assert!(evidence(&first, "alpha", None).await.is_err(), "not used again: {change}");
        }
        // More than one condition refuses each of these, so they do not show which one does. Another place has another
        // result and block in the receipt, and the index receipt must also be the present one of the block. The index
        // fingerprint is no value of the row: the rule reads it from the index row of the block.
        #[derive(SurrealValue)]
        struct OtherReceipt { source_index_event_id: RecordId }
        #[derive(SurrealValue)]
        struct OtherBlock { block_id: RecordId, source_index_event_id: RecordId }
        let (block_id, source_index_event_id) = (stored[1].block_id.clone(), stored[1].source_index_event_id.clone());
        for (name, change) in [
            ("another place", json!({"ordinal": 1}).into_value()),
            ("the index receipt of another block",
                OtherReceipt { source_index_event_id: source_index_event_id.clone() }.into_value()),
            ("another block with its index receipt", OtherBlock { block_id, source_index_event_id }.into_value()),
        ] {
            replace_hits(&storage, &key, vec![ChangedHit { row: rows[0].clone(), change }]).await;
            assert_eq!(readable_hits(&first, &key).await, 0, "{name}");
            assert!(evidence(&first, "alpha", None).await.is_err(), "not used again: {name}");
        }
        replace_hits(&storage, &key, vec![hit(0, json!({}))]).await;
        assert!(evidence(&first, "alpha", None).await.is_err(), "one of the two hits is missing");
        replace_hits(&storage, &key, vec![hit(0, json!({})), hit(1, json!({}))]).await;
        assert_eq!(readable_hits(&first, &key).await, 2, "positive control: the unchanged hits");
        assert!(!evidence(&first, "alpha", None).await.expect("the same search again").changed);

        first.give_up(ResourceKind::LoomBlock, &harbour).await.expect("the right is withdrawn");
        assert_eq!(readable_hits(&first, &key).await, 0, "without the right on one of the blocks");
        let left = evidence(&first, "alpha", None).await.expect("the search finds what the login may still read");
        assert_eq!(left.response.hits.iter().map(|hit| hit.block.block_id.as_str()).collect::<Vec<_>>(), [bridge.as_str()]);
        drop((first, colleague, second, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Red at the state before this change: every further hit made the database ask the rights to all blocks of the search
    /// again, six times in a first search and twice in a repeated one. A document asks for up to 200 hits when it is opened.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_search_asks_the_rights_to_its_blocks_equally_often_for_one_hit_and_for_three() {
        const HEAD: &str = "DEFINE FUNCTION OVERWRITE fn::wp012_search_contributors($manifest: array<object>, $workspace: string) {\n";

        /// The next number of the counter. Between two of these lie the questions asked in between.
        async fn number(storage: &SurrealStorage) -> i64 {
            storage.with_data_operation(|database| Box::pin(async move {
                database.query_values::<i64, _>("RETURN [sequence::nextval('search_rights_questions')];",
                    surrealdb::types::Value::None).await
            })).await.expect("the database owner reads the counter")[0]
        }

        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let login = Box::pin(Login::create(&storage, "loom-rights-questions", &[])).await.expect("signed-in owner");
        for title in ["alpha harbour", "quartz harbour", "quartz bridge", "quartz lantern"] {
            note(&login, title).await;
        }

        // The function of the product with a counter in its first line.
        let schema = include_str!("schema.surql").replace("\r\n", "\n");
        let start = schema.find(HEAD).expect("the function that asks the rights");
        let end = start + schema[start..].find("\n};\n").expect("its end") + "\n};\n".len();
        let counted = schema[start..end].replacen(HEAD,
            &format!("{HEAD}    LET $counted = sequence::nextval('search_rights_questions');\n"), 1);
        storage.with_admin_operation(move |database| Box::pin(async move {
            database.query(format!("DEFINE SEQUENCE OVERWRITE search_rights_questions BATCH 1000000 START 0;\n{counted}")).await
        })).await.expect("the database owner counts the questions");

        let mut asked = Vec::new();
        for (word, hits) in [("alpha", 1), ("quartz", 3)] {
            for changed in [true, false] {
                let before = number(&storage).await;
                let found = evidence(&login, word, None).await.expect("the search runs");
                assert_eq!((found.response.hits.len(), found.changed), (hits, changed), "{word}");
                asked.push(number(&storage).await - before - 1);
            }
        }
        assert!(asked.iter().all(|questions| *questions > 0), "positive control: the counter counts: {asked:?}");
        assert_eq!(asked[..2], asked[2..], "first and repeated search, with one hit and with three");
        drop((login, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// A receipt with its trace and its result set, as a search writes them.
    #[derive(SurrealValue)]
    struct Recorded { event: KernelReceiptWrite, trace: SearchTraceContent, result_set: SearchResultSetContent }

    /// The records of a search, read by the database owner, as those of a new search `number` after `change` of the payload.
    /// Trace and result set repeat the changed values, so that only the rules for the content can refuse them.
    async fn made_by_hand(storage: &SurrealStorage, key: &SearchKey, number: usize, change: impl FnOnce(&mut Value)) -> Recorded {
        let key = key.clone();
        let mut made = storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<Recorded, _>("RETURN [{ \
                event: (SELECT event_id, event_version, kernel_task_run_id, session_run_id, aggregate_type, aggregate_id, \
                    idempotency_key, event_type, actor_kind, actor_id, causation_id, correlation_id, payload_hash, \
                    source_component, payload, owner_account_id, actor_principal_id, authenticated_session_id, \
                    access_space_id, workspace_id, wsids, authority_resource_id, authority_session_id, \
                    authority_capability_id, authority_action, created_at \
                    FROM type::record('kernel_event_ledger', $receipt_event_id))[0], \
                trace: (SELECT * OMIT id, created_at FROM knowledge_retrieval_traces \
                    WHERE trace_receipt_event_id = type::record('kernel_event_ledger', $receipt_event_id))[0], \
                result_set: (SELECT * OMIT id, created_at FROM type::record('loom_search_result_sets', $result_set_id))[0] \
            }];", key).await
        })).await.expect("the database owner reads the search").remove(0);
        let event_id = format!("KE-by-hand-{number}");
        let trace_id = format!("KRT-by-hand-{number}");
        let result_set_id = format!("LSR-by-hand-{number}");
        let query_fingerprint = sha256_hex(&format!("by hand {number}"));

        let payload = &mut made.event.payload;
        payload["trace_id"] = json!(trace_id);
        payload["result_set_id"] = json!(result_set_id);
        payload["query_fingerprint"] = json!(query_fingerprint);
        for (place, hit) in payload["ordered_hits"].as_array_mut().expect("the hits").iter_mut().enumerate() {
            hit["result_id"] = json!(format!("LSH-by-hand-{number}-{place}"));
        }
        change(payload);
        payload["decisions"]["result_count"] = payload["total"].clone();
        let (decisions, manifest) = (payload["decisions"].clone(), payload["contributor_manifest"].clone());
        let total = payload["total"].as_i64().expect("the total");
        made.event.payload_hash = crate::kernel::context_bundle::sha256_hex(
            &crate::kernel::context_bundle::canonical_json_bytes(&made.event.payload),
        );
        made.event.event_id = event_id.clone();
        made.event.aggregate_id = result_set_id.clone();
        made.event.idempotency_key = format!("by-hand-{number}");

        made.trace.trace_id = trace_id.clone();
        made.trace.query_fingerprint = query_fingerprint.clone();
        made.trace.decisions = decisions;
        made.trace.contributor_manifest = manifest.clone();
        made.trace.trace_receipt_event_id = RecordId::new("kernel_event_ledger", event_id.clone());

        made.result_set.result_set_id = result_set_id;
        made.result_set.trace_id = RecordId::new("knowledge_retrieval_traces", trace_id);
        made.result_set.query_fingerprint = query_fingerprint;
        made.result_set.contributor_manifest = manifest;
        made.result_set.total = total;
        made.result_set.receipt_event_id = RecordId::new("kernel_event_ledger", event_id);
        made
    }

    /// Writes the three records as this login, without the statement of the product. Returns how many receipts, result sets
    /// and hits of them are stored. A rule refuses a record without an error, a field or the event with one.
    async fn write_by_hand(login: &Login, made: Recorded) -> (i64, i64, usize) {
        #[derive(SurrealValue)]
        struct Stored { receipts: i64, sets: i64 }
        let key = SearchKey {
            result_set_id: made.result_set.result_set_id.clone(), receipt_event_id: made.event.event_id.clone(),
        };
        let _refused = act(login, ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Read, async {
            login.storage.with_data_operation(move |database| Box::pin(async move {
                database.query_bound("CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event; \
                    CREATE type::record('knowledge_retrieval_traces', $trace.trace_id) CONTENT $trace; \
                    CREATE type::record('loom_search_result_sets', $result_set.result_set_id) CONTENT $result_set;", made).await
            })).await?;
            Ok(())
        }).await;
        let asked = key.clone();
        let stored = login.storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<Stored, _>("RETURN [{ \
                receipts: array::len((SELECT VALUE id FROM type::record('kernel_event_ledger', $receipt_event_id))), \
                sets: array::len((SELECT VALUE id FROM type::record('loom_search_result_sets', $result_set_id))) \
            }];", asked).await
        })).await.expect("the database owner counts").remove(0);
        (stored.receipts, stored.sets, stored_hits::<SearchResultContent>(&login.storage, &key).await.len())
    }

    /// The database now writes the hits, and no rule stops it. So a receipt that a login writes by hand must name only blocks
    /// that this login may read, each once and with its present index receipt. It goes red if one of these receipts gave a
    /// result set or a hit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_receipt_written_by_hand_gives_no_hit_that_the_search_would_not_give() {
        #[derive(SurrealValue)]
        struct Block { block_id: String }
        #[derive(SurrealValue)]
        struct Indexed { index_event_id: String, fingerprint: String }
        type Change<'a> = Box<dyn FnOnce(&mut Value) + 'a>;

        /// What the manifest says about the block of the first hit.
        fn first_item(payload: &mut Value) -> &mut Value {
            let block = payload["ordered_hits"][0]["block_id"].clone();
            payload["contributor_manifest"].as_array_mut().expect("the manifest").iter_mut()
                .find(|item| item["kind"] == "index" && item["block_id"] == block).expect("the block in the manifest")
        }

        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let login = Box::pin(Login::create(&storage, "loom-by-hand", &[])).await.expect("signed-in owner");
        let (harbour, bridge) = (note(&login, "alpha harbour").await, note(&login, "alpha bridge").await);
        let stranger = Box::pin(Login::create(&storage, "loom-by-hand-stranger", &[])).await
            .expect("another person in another workspace");
        let foreign = note(&stranger, "alpha secret").await;
        let asked = Block { block_id: foreign.clone() };
        let index = storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<Indexed, _>("SELECT record::id(index_event_id) AS index_event_id, \
                mutation_fingerprint AS fingerprint FROM type::record('loom_block_search_index', $block_id);", asked).await
        })).await.expect("the database owner reads the index row of the stranger").remove(0);

        let found = evidence(&login, "alpha", None).await.expect("the search runs");
        assert_eq!(found.response.hits.len(), 2, "positive control");
        let key = SearchKey { result_set_id: found.result_set_id, receipt_event_id: found.receipt_event_id };
        let own = stored_hits::<SearchResultContent>(&storage, &key).await;

        let made = made_by_hand(&storage, &key, 0, |_| {}).await;
        let accepted = SearchKey {
            result_set_id: made.result_set.result_set_id.clone(), receipt_event_id: made.event.event_id.clone(),
        };
        assert_eq!(write_by_hand(&login, made).await, (1, 1, 2), "positive control: an unchanged receipt");
        assert_eq!(readable_hits(&login, &accepted).await, 2, "positive control: its hits are readable");

        let to_foreign = |hit: &mut Value| {
            hit["block_id"] = json!(foreign);
            hit["source_index_event_id"] = json!(index.index_event_id);
            hit["source_index_fingerprint"] = json!(index.fingerprint);
        };
        let other_fingerprint = "0".repeat(64);
        let cases: [(&str, Change<'_>); 9] = [
            ("a foreign block in hit and manifest", Box::new(|payload: &mut Value| {
                let item = first_item(payload);
                item["block_id"] = json!(foreign);
                item["index_event_id"] = json!(index.index_event_id);
                item["index_fingerprint"] = json!(index.fingerprint);
                to_foreign(&mut payload["ordered_hits"][0]);
            })),
            ("a foreign block only in the hit", Box::new(|payload: &mut Value| {
                to_foreign(&mut payload["ordered_hits"][0]);
            })),
            ("another fingerprint in hit and manifest", Box::new(|payload: &mut Value| {
                first_item(payload)["index_fingerprint"] = json!(other_fingerprint);
                payload["ordered_hits"][0]["source_index_fingerprint"] = json!(other_fingerprint);
            })),
            ("another fingerprint only in the hit", Box::new(|payload: &mut Value| {
                payload["ordered_hits"][0]["source_index_fingerprint"] = json!(other_fingerprint);
            })),
            ("the index receipt of the other block", Box::new(|payload: &mut Value| {
                let other = payload["ordered_hits"][1]["source_index_event_id"].clone();
                payload["ordered_hits"][0]["source_index_event_id"] = other;
            })),
            ("one result id twice", Box::new(|payload: &mut Value| {
                let other = payload["ordered_hits"][0]["result_id"].clone();
                payload["ordered_hits"][1]["result_id"] = other;
            })),
            ("one block twice", Box::new(|payload: &mut Value| {
                for field in ["block_id", "source_index_event_id", "source_index_fingerprint"] {
                    let other = payload["ordered_hits"][0][field].clone();
                    payload["ordered_hits"][1][field] = other;
                }
            })),
            ("another total", Box::new(|payload: &mut Value| payload["total"] = json!(3))),
            ("the places exchanged", Box::new(|payload: &mut Value| {
                payload["ordered_hits"][0]["ordinal"] = json!(1);
                payload["ordered_hits"][1]["ordinal"] = json!(0);
            })),
        ];
        for (number, (name, change)) in cases.into_iter().enumerate() {
            let made = made_by_hand(&storage, &key, number + 1, change).await;
            assert_eq!(write_by_hand(&login, made).await, (0, 0, 0), "{name}");
        }

        // These receipts are accepted. The result set differs from its receipt, or a hit of that name is there already.
        let mut made = made_by_hand(&storage, &key, 20, |_| {}).await;
        made.result_set.total = 1;
        assert_eq!(write_by_hand(&login, made).await, (1, 0, 0), "another total only in the result set");
        let made = made_by_hand(&storage, &key, 21, |payload| {
            payload["ordered_hits"][0]["result_id"] = json!(own[0].result_id);
        }).await;
        assert_eq!(write_by_hand(&login, made).await, (1, 0, 0), "the result id of a hit of the first search");
        assert_eq!(readable_hits(&login, &key).await, 2, "the first search keeps its hits");

        login.give_up(ResourceKind::LoomBlock, &harbour).await.expect("the right is withdrawn");
        read_block(&login, &bridge).await.expect("positive control: the right on the other block stays");
        let made = made_by_hand(&storage, &key, 22, |_| {}).await;
        assert_eq!(write_by_hand(&login, made).await, (0, 0, 0), "a block without a right");
        drop((login, stranger, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Before this change a signed-in search stored no hit, so no login ever deleted a block that has some. The table
    /// refuses a login every delete of a hit. It goes red if that stopped the delete of a block or of a document, or
    /// if a hit of a deleted block stayed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_block_and_a_document_with_stored_hits_are_deleted_together_with_these_hits() {
        use crate::storage::knowledge::KnowledgeStore;

        async fn hit_blocks(storage: &SurrealStorage, key: &SearchKey) -> std::collections::BTreeSet<String> {
            stored_hits::<SearchResultContent>(storage, key).await.into_iter().map(|hit| match hit.block_id.key {
                surrealdb::types::RecordIdKey::String(id) => id,
                other => panic!("a text id, not {other:?}"),
            }).collect()
        }

        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let login = Box::pin(Login::create(&storage, "loom-delete-hits", &[])).await.expect("signed-in owner");
        let database = SurrealDatabase::new(storage.clone());
        let workspace = login.identity.workspace_id.as_str();
        let (harbour, bridge) = (note(&login, "alpha harbour").await, note(&login, "alpha bridge").await);
        let document = login.create_document("alpha handbook").await.expect("the document is created and indexed");
        let blocks = |ids: &[&String]| ids.iter().map(|id| (*id).clone()).collect::<std::collections::BTreeSet<_>>();

        let found = evidence(&login, "alpha", None).await.expect("the search runs");
        let key = SearchKey { result_set_id: found.result_set_id, receipt_event_id: found.receipt_event_id };
        assert_eq!(hit_blocks(&storage, &key).await, blocks(&[&harbour, &bridge, &document]), "positive control");

        let context = WriteContext::human(Some(login.identity.actor_id.clone()));
        act(&login, ResourceKind::LoomBlock, &harbour, ResourceAction::Delete,
            database.delete_loom_block(&context, workspace, &harbour)).await.expect("the block is deleted");
        assert!(read_block(&login, &harbour).await.is_err(), "the block is gone");
        assert_eq!(hit_blocks(&storage, &key).await, blocks(&[&bridge, &document]), "without the deleted block");

        // As the document route does, with the receipt that it writes.
        login.operation(ResourceKind::RichDocument, &document, ResourceAction::Delete, "fs.write").await
            .expect("the login may delete its document")
            .run(async {
                let stored = database.get_knowledge_rich_document(&document).await?.expect("the document is there");
                let receipt = NewKernelEvent::builder("loom-delete-hits", login.identity.session_id.clone(),
                    KernelEventType::KnowledgeRichDocumentDeleted, KernelActor::Operator(login.identity.actor_id.clone()))
                    .aggregate("knowledge_rich_document", document.clone())
                    .source_component("knowledge_documents_api")
                    .payload(json!({
                        "event": "deleted", "workspace_id": workspace, "doc_version": stored.doc_version,
                        "title": stored.title, "minted_by_principal": login.identity.principal_id,
                        "declared_actor_id": login.identity.actor_id,
                    }))
                    .build().expect("the receipt of the delete");
                let deleted = database.delete_knowledge_rich_document_atomic(&stored, receipt).await?;
                assert!(deleted.loom_block_deleted);
                Ok(())
            }).await.expect("the document is deleted");
        assert!(read_block(&login, &document).await.is_err(), "the block of the document is gone");
        assert_eq!(hit_blocks(&storage, &key).await, blocks(&[&bridge]), "without the deleted document");

        let after = evidence(&login, "alpha", None).await.expect("the same search after the deletes");
        assert!(after.changed && after.result_set_id != key.result_set_id, "a search of its own");
        let key = SearchKey { result_set_id: after.result_set_id, receipt_event_id: after.receipt_event_id };
        assert_eq!(hit_blocks(&storage, &key).await, blocks(&[&bridge]));
        drop((login, database, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Held before this change as well, through the unique key of the ledger. It goes red if a receipt were used again
    /// without the comparison of its content.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_receipt_with_another_content_is_not_used_again() {
        #[derive(SurrealValue)]
        struct ReceiptKey { event: KernelReceiptWrite }

        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let login = Box::pin(Login::create(&storage, "loom-receipt-content", &[])).await.expect("signed-in owner");
        let block = note(&login, "harbour").await;
        let mut projected = read_block(&login, &block).await.expect("the block is read");
        projected.title = Some("quartz".to_owned());
        let exact = &login.identity.exact;
        let mut event = act(&login, ResourceKind::LoomBlock, &block, ResourceAction::Update, async {
            keyword_index(exact, &projected).map(|(_, event)| event)
        }).await.expect("the receipt that the edit would write");
        event.payload["embedding_space_id"] = json!("another space");
        event.payload_hash = crate::kernel::context_bundle::sha256_hex(
            &crate::kernel::context_bundle::canonical_json_bytes(&event.payload),
        );
        let key = ReceiptKey { event };
        storage.with_data_operation(move |database| Box::pin(async move {
            database.query_bound(
                "CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event;", key,
            ).await
        })).await.expect("the database owner stores a receipt with this key and another content");
        assert_eq!(index_receipts(&storage, &block).await, 2, "positive control");
        let before = stored_logins(&storage, &block).await;

        let refused = retitle(&login, &block, "quartz").await.expect_err("the edit must not use it").to_string();
        assert!(refused.contains("HSK-LOOM-INDEX-RECEIPT-CONFLICT"), "{refused}");
        let refused = reindex(&login, ResourceKind::LoomBlock, &block, ResourceAction::Update, &projected).await
            .expect_err("the re-index must not use it").to_string();
        assert!(refused.contains("MT-016 Loom index receipt exists without its mutation"), "{refused}");
        assert_eq!(read_block(&login, &block).await.expect("the block is read").title.as_deref(), Some("harbour"));
        assert_eq!(stored_logins(&storage, &block).await, before, "the index row is unchanged");
        assert_eq!(index_receipts(&storage, &block).await, 2);
        drop((login, storage));
        backend.close_and_remove().await.expect("remove the store");
    }
}
