//! `Database` implementation backed by the Handshake-native embedded SurrealDB
//! store.
//!
//! Every method here is either a real SurrealDB implementation or returns the
//! trait's own `StorageError::NotImplemented` contract, which fails closed and
//! is the same idiom the trait uses for its 93 default methods. A
//! `NotImplemented` arm is NOT a completed surface: no microtask may be closed
//! while a behaviour it claims still resolves to one. The remaining surface is
//! enumerated mechanically by `not_implemented_surface_is_declared` so it can
//! never be silently forgotten.

use std::future::Future;
use std::sync::LazyLock;
use std::time::Instant;

use async_trait::async_trait;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

use super::keyed_lock::{KeyedLockRegistry, LockKey, LockWaitTimeout};
use super::retry::{
    classify_storage_error, is_unique_index_violation, retry, retry_error_to_storage, Replay,
    RetryClass, RetryContext, RetryPolicy, SystemJitter, TokioClock,
};
use super::{SurrealDataContext, SurrealStorage, SurrealStorageError, SurrealStorageOperation};
use crate::storage::{Database, StorageError};

#[allow(unused_imports)]
use crate::storage::*;

/// Tables the MT-152 keyed locks below are scoped to (must match the store
/// modules' record tables so a lock key names the row the transaction writes).
const LOOM_BLOCKS_TABLE: &str = "loom_blocks";
const LOOM_EDGES_TABLE: &str = "loom_edges";
const LOOM_FOLDERS_TABLE: &str = "loom_folders";

fn map_canvas_placement_identity_error(
    error: super::resource_authority::ResourceAuthorityError,
) -> StorageError {
    match error {
        super::resource_authority::ResourceAuthorityError::Storage(error) => {
            StorageError::from(error)
        }
        super::resource_authority::ResourceAuthorityError::Denied { .. }
        | super::resource_authority::ResourceAuthorityError::InvalidInput(_)
        | super::resource_authority::ResourceAuthorityError::Entropy(_) => {
            StorageError::Guard("HSK-403-PROTECTED-RESOURCE")
        }
    }
}

/// Embedded-SurrealDB control-plane database.
///
/// Every value owns a [`KeyedLockRegistry`] used only as optional contention
/// shaping for knowledge writers (MT-142 D-142-3): correctness is owned by the
/// committing SurrealDB transaction, never by these locks. `Clone` shares the
/// registry (clones are one logical wrapper), whereas [`Self::new`] and
/// [`Self::with_lock_registry`] each create a wrapper with its own registry, so
/// two independent wrappers over one engine never coordinate through
/// process-local locks (AC-142-8).
#[derive(Clone)]
pub struct SurrealDatabase {
    storage: SurrealStorage,
    lock_registry: KeyedLockRegistry,
}

impl SurrealDatabase {
    pub(crate) async fn execute_job_admission(
        storage: &SurrealStorage,
        command: JobCreationCommand,
        cancellation: std::sync::Arc<super::ContextOperationCancellation>,
        retention: super::resource_authority::JobAdmissionTransactionRetention,
    ) -> Result<JobCreateCommitOutcome, JobAdmissionError> {
        storage.execute_job_admission(command, cancellation, retention).await
    }

    /// Wrapper with a fresh keyed registry in [`super::keyed_lock::LockMode::Keyed`]
    /// (today's contention-shaping behaviour).
    pub fn new(storage: SurrealStorage) -> Self {
        Self::with_lock_registry(storage, KeyedLockRegistry::keyed())
    }

    /// Wrapper over `storage` using the given registry; pass
    /// `KeyedLockRegistry::disabled()` to prove the database transactions own
    /// correctness without any process-local lock.
    pub fn with_lock_registry(storage: SurrealStorage, lock_registry: KeyedLockRegistry) -> Self {
        Self {
            storage,
            lock_registry,
        }
    }

    /// The registry this wrapper shapes same-key writers with (AC-142-10
    /// measurements read its entry counts).
    pub fn lock_registry(&self) -> &KeyedLockRegistry {
        &self.lock_registry
    }

    /// Borrow the embedded store for domain implementations.
    pub fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    /// Creates a record-user-owned Loom block and all of its required authority
    /// rows in one transaction. Canvas callers pass the initial board state;
    /// note callers pass `None`.
    pub(crate) async fn create_record_user_loom_bundle(
        &self,
        ctx: &WriteContext,
        mut block: NewLoomBlock,
        board_state: Option<serde_json::Value>,
    ) -> StorageResult<LoomBlock> {
        let block_id = block
            .block_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        block.block_id = Some(block_id.clone());
        let metadata = self.mutation_metadata(ctx, &block_id).await?;
        let workspace_id = block.workspace_id.clone();
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!(
                "record-user-loom-create:{block_id}:{}",
                metadata.edit_event_id
            )),
            (block, board_state, metadata, workspace_id),
            |database, (block, board_state, metadata, workspace_id)| {
                Box::pin(async move {
                    super::loom_canvas_store::create_record_user_loom_bundle(
                        &database,
                        block,
                        board_state,
                        metadata,
                        &workspace_id,
                    )
                    .await
                })
            },
        )
        .await
    }

    /// Reads a source-free Loom block through the active exact block-read scope.
    pub(crate) async fn get_record_user_loom_block(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<LoomBlock> {
        let scope = super::current_record_user_scope()
            .ok_or(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"))?;
        if scope.workspace_id.as_deref() != Some(block_id)
            || scope.capability_id != "fs.read"
            || !matches!(
                scope.action,
                super::resource_authority::ResourceAction::Read
            )
        {
            return Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"));
        }
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_loom_block(&database, &workspace_id, &block_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    /// Reads a Canvas board through the active exact canvas-block read scope.
    pub(crate) async fn get_record_user_canvas_board(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<LoomCanvasBoardView> {
        let scope = super::current_record_user_scope()
            .ok_or(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"))?;
        if scope.workspace_id.as_deref() != Some(block_id)
            || scope.capability_id != "fs.read"
            || !matches!(
                scope.action,
                super::resource_authority::ResourceAction::Read
            )
        {
            return Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"));
        }
        super::loom_canvas_store::get_canvas_board(&self.storage, workspace_id, block_id).await
    }

    /// Resolves the two immutable Loom-block witnesses for a placement after a
    /// workspace read grant has authenticated the caller. The API uses the
    /// returned ids only to obtain the exact board-update and source-read
    /// scopes required by the following atomic removal.
    pub(crate) async fn get_record_user_canvas_placement_identity(
        &self,
        workspace_id: &str,
        placement_id: &str,
    ) -> StorageResult<(String, String)> {
        let scope = super::current_record_user_scope()
            .ok_or(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"))?;
        if scope.workspace_id.as_deref() != Some(workspace_id)
            || scope.capability_id != "fs.read"
            || !matches!(
                scope.action,
                super::resource_authority::ResourceAction::Read
            )
        {
            return Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"));
        }
        self.storage
            .authorized_canvas_placement_identity(&scope, workspace_id, placement_id)
            .await
            .map_err(map_canvas_placement_identity_error)?
            .ok_or(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"))
    }

    /// Creates a placement and its record-user EventLedger receipt atomically.
    pub(crate) async fn place_record_user_canvas_block(
        &self,
        ctx: &WriteContext,
        placement: NewLoomCanvasPlacement,
        source_scope: super::resource_authority::RecordUserScope,
    ) -> StorageResult<LoomCanvasPlacementCreateReceipt> {
        let placement_id = format!("LCP-{}", uuid::Uuid::now_v7().simple());
        let metadata = self
            .mutation_metadata(ctx, &placement_id)
            .await
            .inspect_err(|_error| {
                #[cfg(test)]
                eprintln!(
                    "record-user-canvas-placement failure phase=mutation_metadata error={_error}"
                );
            })?;
        let result = self
            .guarded_storage_mutation(
                vec![
                    LockKey::record(LOOM_BLOCKS_TABLE, placement.placed_block_id.clone()),
                    LockKey::record("loom_canvas_placements", placement_id.clone()),
                ],
                Replay::idempotent(format!(
                    "record-user-canvas-placement-create:{placement_id}:{}",
                    metadata.edit_event_id
                )),
                (placement_id, placement, metadata, source_scope),
                |database, (placement_id, placement, metadata, source_scope)| {
                    Box::pin(async move {
                        super::loom_canvas_store::place_record_user_canvas_block(
                            &database,
                            placement_id,
                            placement,
                            metadata,
                            source_scope,
                        )
                        .await
                    })
                },
            )
            .await;
        #[cfg(test)]
        if let Err(error) = &result {
            eprintln!(
                "record-user-canvas-placement failure phase=guarded_storage_mutation error={error}"
            );
        }
        result
    }

    /// Deletes one placement and records the removal before the row disappears.
    pub(crate) async fn remove_record_user_canvas_placement(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        placement_id: &str,
        source_scope: super::resource_authority::RecordUserScope,
    ) -> StorageResult<LoomCanvasPlacementRemovalReceipt> {
        let metadata = self.mutation_metadata(ctx, placement_id).await?;
        let workspace_id = workspace_id.to_owned();
        let placement_id = placement_id.to_owned();
        self.guarded_storage_mutation(
            vec![LockKey::record(
                "loom_canvas_placements",
                placement_id.clone(),
            )],
            Replay::idempotent(format!(
                "record-user-canvas-placement-remove:{placement_id}:{}",
                metadata.edit_event_id
            )),
            (workspace_id, placement_id, metadata, source_scope),
            |database, (workspace_id, placement_id, metadata, source_scope)| {
                Box::pin(async move {
                    super::loom_canvas_store::remove_record_user_canvas_placement(
                        &database,
                        workspace_id,
                        placement_id,
                        metadata,
                        source_scope,
                    )
                    .await
                })
            },
        )
        .await
    }

    /// Construct the durable KB-003 authority adapter over this database's
    /// embedded store. The adapter implements the existing synchronous
    /// `Kb003Storage` consumer contract and also exposes async entrypoints.
    pub fn kb003_storage(&self) -> super::SurrealKb003Storage {
        super::SurrealKb003Storage::new(self.storage.clone())
    }

    async fn mutation_metadata(
        &self,
        ctx: &WriteContext,
        resource_id: &str,
    ) -> StorageResult<MutationMetadata> {
        self.storage
            .inner
            .guard
            .validate_write(ctx, resource_id)
            .await
            .map_err(StorageError::from)
    }

    /// Runs one mutation under the optional keyed locks and the bounded MT-142
    /// retry - the shared form of `knowledge.rs::guarded_mutation` (MT-152
    /// I-152-2; the knowledge copy is left in place for a later tidy). `op`
    /// must contain every pre-read the decision depends on so a retried
    /// attempt observes the state the winning writer committed; the
    /// transaction it executes wrote nothing when a commit conflict is
    /// reported (`surrealdb-core-3.2.0/src/kvs/rocksdb/mod.rs:2133-2138`),
    /// which is what makes the re-run safe. Callers whose replay safety is
    /// not proven pass [`Replay::NotIdempotent`]: they still get the keyed
    /// lock and the bounded wait, never a second attempt. `own_index` names
    /// the statement's OWN natural-key unique index for idempotent IF-exists
    /// upserts, whose violation is a benign snapshot change (the re-run takes
    /// the UPDATE branch); every other violation stays terminal.
    ///
    /// ONE wall-clock budget covers the whole logical mutation: the keyed-lock
    /// wait, every retry attempt and the sleeps between them share it, and
    /// `with_operation_deadline` clamps each attempt's statement bound to the
    /// remaining budget so the last attempt cannot overshoot. Lock waits also
    /// observe the store's shutdown cancellation, so a parked writer returns
    /// the typed closed-store error inside the drain grace.
    pub(crate) async fn guarded_mutation<T, F, Fut>(
        &self,
        keys: Vec<LockKey>,
        replay: Replay,
        own_index: Option<&'static str>,
        mut op: F,
    ) -> StorageResult<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = StorageResult<T>>,
    {
        let deadline = Instant::now().checked_add(self.storage.config().statement_timeout());
        let cancel = self.storage.cancellation_token();
        let _guards = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(closed_store_error()),
            guards = self
                .lock_registry
                .acquire_many_with_deadline(keys, deadline) => guards.map_err(lock_wait_error)?,
        };
        let mut context = RetryContext::unbounded().with_cancel(cancel);
        context.deadline = deadline;
        let attempts = retry(
            &RetryPolicy::CONTRACT,
            &context,
            replay,
            &TokioClock,
            &*RETRY_JITTER,
            |error| classify_mutation_error(error, own_index),
            |_attempt| op(),
        );
        match deadline {
            Some(deadline) => SurrealStorage::with_operation_deadline(deadline, attempts).await,
            None => attempts.await,
        }
        .map_err(retry_error_to_storage)
    }

    /// [`Self::guarded_mutation`] for the lease-bound stores whose functions
    /// take a [`SurrealDataContext`] (`loom_store`, `block_view_store`): each
    /// attempt runs `operation(context, args.clone())` under its own lifecycle
    /// lease through `with_storage_operation`, so the store function's
    /// pre-reads and transaction are re-run together on a retry.
    pub(crate) async fn guarded_storage_mutation<T, A, F>(
        &self,
        keys: Vec<LockKey>,
        replay: Replay,
        args: A,
        operation: F,
    ) -> StorageResult<T>
    where
        T: Send,
        A: Clone + Send + 'static,
        F: for<'a> Fn(SurrealDataContext<'a>, A) -> SurrealStorageOperation<'a, T>
            + Clone
            + Send
            + 'static,
    {
        self.guarded_mutation(keys, replay, None, || {
            let args = args.clone();
            let operation = operation.clone();
            async move {
                self.storage
                    .with_storage_operation(move |database| operation(database, args))
                    .await
                    .map_err(StorageError::from)?
            }
        })
        .await
    }
}

/// A block without a document that search cannot find yet: the block names no owner, or its index row has no receipt.
#[derive(SurrealValue)]
struct UnindexedBlock {
    block_id: String,
    is_view: bool,
    created_in_session_id: Option<RecordId>,
    own_resource: bool,
}

#[derive(SurrealValue)]
struct UnindexedBlocksBinding {
    workspace: RecordId,
    after: String,
    limit: i64,
}

// `$row_block_id` lets the engine find the resource by index. `external_resource_id != NONE` keeps the read permission
// of that field in force: a condition that the index answers is not tested again on the row as the login sees it.
const UNINDEXED_BLOCKS: &str = "SELECT block_id, (content_type = 'view_def') AS is_view, created_in_session_id, \
    { LET $row_block_id = block_id; LET $own_rows = (SELECT VALUE id FROM protected_resources WHERE resource_kind = 'loom_block' AND external_resource_id = $row_block_id AND external_resource_id != NONE AND created_by_principal_id = $auth.principal_id AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND lifecycle_state = 'active'); array::len($own_rows) = 1 } AS own_resource \
    FROM loom_blocks WHERE workspace_id = $workspace AND source_rich_document_id = NONE \
    AND content_type IN ['note', 'file', 'annotated_file', 'tag_hub', 'journal', 'canvas', 'view_def'] \
    AND block_id > $after AND (owner_account_id = NONE OR type::record('loom_block_search_index', block_id).index_event_id = NONE) \
    ORDER BY block_id LIMIT $limit;";

const BLOCK_INDEX_SKIPPED: &str = "HSK-LOOM-INDEX-SKIPPED";

#[derive(SurrealValue)]
struct OwnBlockIndexBinding {
    block: RecordId,
    block_id: String,
    workspace: RecordId,
    search: RecordId,
    content_type: String,
    title: Option<String>,
    updated_at: Datetime,
    created_in_session_id: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    index_content: super::loom_search::IndexContent,
    index_key: String,
    index_event: super::loom_search::KernelReceiptWrite,
}

/// Checks the proof again and then does one of two things. An index row with a receipt of this person stays as it is,
/// with its embedding, and only gives its scope to the block: that is a block renamed after the upgrade. Otherwise the
/// receipt, the index row and the scope of the block are written together. A row or block that names anybody else, or
/// a block that changed since it was read, ends the transaction without a write.
const INDEX_OWN_BLOCK: &str = "BEGIN TRANSACTION; \
    IF array::len((SELECT VALUE id FROM $block WHERE workspace_id = $workspace AND source_rich_document_id = NONE AND content_type = $content_type AND title = $title AND updated_at = $updated_at AND created_in_session_id = $created_in_session_id \
        AND ((owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE) OR (owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id AND access_space_id = $access_space_id)))) != 1 { THROW 'HSK-LOOM-INDEX-SKIPPED'; }; \
    IF $content_type != 'view_def' AND array::len((SELECT VALUE id FROM protected_resources WHERE resource_kind = 'loom_block' AND external_resource_id = $block_id AND created_by_principal_id = $auth.principal_id AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND lifecycle_state = 'active')) != 1 { THROW 'HSK-LOOM-INDEX-SKIPPED'; }; \
    LET $entry = (SELECT owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, index_event_id FROM $search)[0]; \
    IF $entry.index_event_id != NONE { \
        IF $entry.owner_account_id != $owner_account_id OR $entry.actor_principal_id != $actor_principal_id OR $entry.access_space_id != $access_space_id OR (SELECT VALUE owner_account_id FROM $block)[0] != NONE { THROW 'HSK-LOOM-INDEX-SKIPPED'; }; \
        IF array::len((UPDATE $block SET owner_account_id = $entry.owner_account_id, actor_principal_id = $entry.actor_principal_id, authenticated_session_id = $entry.authenticated_session_id, access_space_id = $entry.access_space_id RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    } ELSE { \
        IF $entry.owner_account_id != NONE OR $entry.actor_principal_id != NONE OR $entry.authenticated_session_id != NONE OR $entry.access_space_id != NONE { THROW 'HSK-LOOM-INDEX-SKIPPED'; }; \
        LET $indexed_receipts = (SELECT * FROM kernel_event_ledger WHERE idempotency_key = $index_key LIMIT 2); \
        IF array::len($indexed_receipts) = 0 { IF array::len((CREATE type::record('kernel_event_ledger', $index_event.event_id) CONTENT $index_event RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; } ELSE IF array::len($indexed_receipts) != 1 OR $indexed_receipts[0].payload_hash != $index_event.payload_hash OR $indexed_receipts[0].payload != $index_event.payload OR $indexed_receipts[0].source_component != $index_event.source_component OR $indexed_receipts[0].aggregate_type != $index_event.aggregate_type OR $indexed_receipts[0].aggregate_id != $index_event.aggregate_id OR $indexed_receipts[0].actor_kind != $index_event.actor_kind OR $indexed_receipts[0].actor_id != $index_event.actor_id OR $indexed_receipts[0].wsids != $index_event.wsids OR $indexed_receipts[0].authority_session_id != $index_event.authority_session_id { THROW 'HSK-LOOM-INDEX-RECEIPT-CONFLICT'; }; \
        IF array::len((UPSERT $search CONTENT object::extend($index_content, { index_event_id: IF array::len($indexed_receipts) = 0 { $index_content.index_event_id } ELSE { $indexed_receipts[0].id } }) RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
        IF array::len((UPDATE $block SET owner_account_id = $owner_account_id, actor_principal_id = $actor_principal_id, authenticated_session_id = $authenticated_session_id, access_space_id = $access_space_id RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
    }; \
    COMMIT TRANSACTION;";

impl SurrealDatabase {
    /// Makes up to `limit` saved views and blocks without a document, after `after`, findable for the person who
    /// created them. The caller must run as a signed-in user under the session receipt of the workspace; the table
    /// rules of that user decide every write.
    ///
    /// The creator is never guessed. For a block its resource row names the person. For a view only the session that
    /// created it does, and [`SurrealStorage::views_created_by_the_signed_in_person`] reads that. Everything else
    /// stays without an owner and is only counted.
    pub(crate) async fn index_own_blocks_batch(
        &self,
        workspace_id: &str,
        after: &str,
        limit: u32,
        stop: &tokio_util::sync::CancellationToken,
    ) -> StorageResult<super::knowledge::DocumentIndexBatch> {
        if super::current_record_user_scope().is_none() {
            return Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE"));
        }
        let binding = UnindexedBlocksBinding {
            workspace: RecordId::new("workspaces", workspace_id.to_owned()),
            after: after.to_owned(),
            limit: i64::from(limit),
        };
        let rows = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values::<UnindexedBlock, _>(UNINDEXED_BLOCKS, binding)
                        .await
                })
            })
            .await?;
        let views = rows
            .iter()
            .filter(|row| row.is_view)
            .map(|row| row.block_id.clone())
            .collect();
        // Without this answer the views count as failed; the other blocks of the batch and the batches after it go on.
        let own_views = self
            .storage
            .views_created_by_the_signed_in_person(workspace_id, views)
            .await
            .ok();
        let mut batch = super::knowledge::DocumentIndexBatch::default();
        if rows.len() == limit as usize {
            batch.next = rows.last().map(|row| row.block_id.clone());
        }
        for row in rows {
            if stop.is_cancelled() {
                batch.next = None;
                break;
            }
            let own = match &own_views {
                _ if !row.is_view => row.own_resource,
                Some(own_views) => own_views.contains(&row.block_id),
                None => {
                    batch.failed += 1;
                    continue;
                }
            };
            let Some(created_in) = row.created_in_session_id.filter(|_| own) else {
                batch.of_others += 1;
                continue;
            };
            match self
                .index_own_block(workspace_id, row.block_id, created_in)
                .await
            {
                Ok(true) => batch.indexed += 1,
                Ok(false) => batch.skipped += 1,
                Err(_) => batch.failed += 1,
            }
        }
        Ok(batch)
    }

    /// Indexes one block, or returns `false` if it no longer qualifies or this person may not update it. A rename at
    /// the same time writes the same block, so one of the two runs again.
    async fn index_own_block(
        &self,
        workspace_id: &str,
        block_id: String,
        created_in: RecordId,
    ) -> StorageResult<bool> {
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!("loom-block-index:{block_id}")),
            (workspace_id.to_owned(), block_id, created_in),
            |database, (workspace_id, block_id, created_in)| {
                Box::pin(async move {
                    let block =
                        match super::loom_store::get_loom_block(&database, &workspace_id, &block_id)
                            .await
                        {
                            Err(StorageError::NotFound(_)) => return Ok(false),
                            block => block?,
                        };
                    let exact =
                        super::event_ledger::current_loom_exact_scope(&database, &workspace_id)
                            .await?;
                    let (index_content, index_event) =
                        super::loom_search::keyword_index(&exact, &block)?;
                    let binding = OwnBlockIndexBinding {
                        block: RecordId::new(LOOM_BLOCKS_TABLE, block_id.clone()),
                        search: RecordId::new("loom_block_search_index", block_id.clone()),
                        block_id,
                        workspace: RecordId::new("workspaces", workspace_id),
                        content_type: block.content_type.as_str().to_owned(),
                        title: block.title,
                        updated_at: Datetime::from(block.updated_at),
                        created_in_session_id: created_in,
                        owner_account_id: exact.owner_account_id.to_string(),
                        actor_principal_id: exact.actor_principal_id.to_string(),
                        authenticated_session_id: exact.authenticated_session_id.to_string(),
                        access_space_id: exact.access_space_id.to_string(),
                        index_content,
                        index_key: index_event.idempotency_key.clone(),
                        index_event,
                    };
                    match database.query_bound(INDEX_OWN_BLOCK, binding).await {
                        Ok(()) => Ok(true),
                        Err(error) => {
                            let message = error.to_string();
                            // The second text: the table rules refused a write.
                            if message.contains(BLOCK_INDEX_SKIPPED)
                                || super::loom_store::is_protected_denial(&message)
                            {
                                Ok(false)
                            } else {
                                Err(StorageError::from(error))
                            }
                        }
                    }
                })
            },
        )
        .await
    }
}

impl SurrealDatabase {
    /// The guarded block-metadata mutation with caller-held `MutationMetadata` (MT-150). The
    /// `Database` wrapper mints the metadata from the write guard and delegates here; the
    /// metadata is the request identity the Loom receipt idempotency key is derived from, and
    /// the guarded retry loop re-runs the store function with this same value.
    async fn update_loom_block_with_metadata(
        &self,
        workspace_id: &str,
        block_id: &str,
        update: LoomBlockUpdate,
        metadata: MutationMetadata,
    ) -> StorageResult<LoomBlock> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!(
                "loom-block-update:{block_id}:{}",
                metadata.edit_event_id
            )),
            (workspace_id, block_id, update, metadata),
            |database, (workspace_id, block_id, update, metadata)| {
                Box::pin(async move {
                    super::loom_store::update_loom_block(
                        &database,
                        &workspace_id,
                        &block_id,
                        update,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    /// The guarded edge creation with caller-held `MutationMetadata` (MT-150); `edge.edge_id`
    /// must be set and must equal `metadata.resource_id`.
    async fn create_loom_edge_with_metadata(
        &self,
        edge: NewLoomEdge,
        metadata: MutationMetadata,
    ) -> StorageResult<LoomEdge> {
        let edge_id = edge
            .edge_id
            .clone()
            .unwrap_or_else(|| metadata.resource_id.clone());
        // Endpoint counters are `array::len` recomputes inside the transaction, so two
        // edges touching one block collide at commit and the loser's retry recounts.
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_EDGES_TABLE, edge_id.clone())],
            Replay::idempotent(format!(
                "loom-edge-create:{edge_id}:{}",
                metadata.edit_event_id
            )),
            (edge, metadata),
            |database, (edge, metadata)| {
                Box::pin(async move {
                    super::loom_store::create_loom_edge(&database, edge, metadata).await
                })
            },
        )
        .await
    }

    /// The guarded edge deletion with caller-held `MutationMetadata` (MT-150).
    async fn delete_loom_edge_with_metadata(
        &self,
        workspace_id: &str,
        edge_id: &str,
        metadata: MutationMetadata,
    ) -> StorageResult<LoomEdge> {
        let workspace_id = workspace_id.to_owned();
        let edge_id = edge_id.to_owned();
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_EDGES_TABLE, edge_id.clone())],
            Replay::idempotent(format!(
                "loom-edge-delete:{edge_id}:{}",
                metadata.edit_event_id
            )),
            (workspace_id, edge_id, metadata),
            |database, (workspace_id, edge_id, metadata)| {
                Box::pin(async move {
                    super::loom_store::delete_loom_edge(
                        &database,
                        &workspace_id,
                        &edge_id,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    /// MT-153 F2: a Kanban card move -- create the `add` tag edge and delete the `remove` tag
    /// edge of the same card -- as ONE guarded transaction
    /// ([`super::loom_store::move_loom_tag_edge`]). Each edge gets its own write-guard metadata,
    /// exactly as [`Database::create_loom_edge`] / [`Database::delete_loom_edge`] mint it, so
    /// both receipts keep their payloads and idempotency keys; both edge records are lock keys.
    pub(crate) async fn move_loom_tag_edge(
        &self,
        ctx: &WriteContext,
        add: NewLoomEdge,
        remove: &LoomEdge,
    ) -> StorageResult<LoomEdge> {
        let mut add = add;
        let add_id = add
            .edge_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        add.edge_id = Some(add_id.clone());
        let add_metadata = self.mutation_metadata(ctx, &add_id).await?;
        let remove_metadata = self.mutation_metadata(ctx, &remove.edge_id).await?;
        let remove = remove.clone();
        self.guarded_storage_mutation(
            vec![
                LockKey::record(LOOM_EDGES_TABLE, add_id.clone()),
                LockKey::record(LOOM_EDGES_TABLE, remove.edge_id.clone()),
            ],
            Replay::idempotent(format!(
                "loom-edge-move:{add_id}:{}:{}:{}",
                remove.edge_id, add_metadata.edit_event_id, remove_metadata.edit_event_id
            )),
            (add, add_metadata, remove, remove_metadata),
            |database, (add, add_metadata, remove, remove_metadata)| {
                Box::pin(async move {
                    super::loom_store::move_loom_tag_edge(
                        &database,
                        add,
                        add_metadata,
                        remove,
                        remove_metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    /// The tag hubs of the workspace with this name, in the order of their ids. Two titles are the same name when
    /// [`normalize_tag_name`](crate::knowledge_document::backlink::normalize_tag_name) writes them alike. An unused hub
    /// that was made for a tag in a note counts only when there is no other hub with the name.
    pub(crate) async fn loom_tag_hubs_named(
        &self,
        workspace_id: &str,
        name: &str,
    ) -> StorageResult<Vec<String>> {
        let workspace_id = workspace_id.to_owned();
        let hubs = self
            .storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::tag_hub_titles(&database, &workspace_id).await
                })
            })
            .await
            .map_err(StorageError::from)??;
        let (unused, used): (Vec<_>, Vec<_>) = hubs
            .into_iter()
            .filter(|(_, title, _)| {
                crate::knowledge_document::backlink::normalize_tag_name(title) == name
            })
            .partition(|(block_id, _, incoming)| {
                *incoming == 0 && block_id.starts_with(super::loom_store::CONTENT_TAG_HUB_PREFIX)
            });
        let named = if used.is_empty() { unused } else { used };
        let mut named: Vec<String> = named.into_iter().map(|(block_id, ..)| block_id).collect();
        named.sort();
        Ok(named)
    }

    /// Those of `session_ids` that the login in effect may read and that belong to `workspace_id`: by their job, or,
    /// for a session with an engine profile, which has no job, by the scope that it was started in. An unknown
    /// session is left out like any other.
    pub(crate) async fn model_sessions_of_workspace(
        &self,
        workspace_id: &str,
        session_ids: Vec<String>,
    ) -> StorageResult<Vec<String>> {
        #[derive(SurrealValue)]
        struct ListedSessions {
            listed_sessions: Vec<RecordId>,
            workspace_id: String,
        }
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let bindings = ListedSessions {
            listed_sessions: session_ids
                .into_iter()
                .map(|session_id| RecordId::new("model_sessions", session_id))
                .collect(),
            workspace_id: workspace_id.to_owned(),
        };
        // The purpose with which a login reads a single model session.
        super::with_model_lane_operation(
            super::ContextCoordinationPurpose::SourceRead,
            self.storage.with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT VALUE record::id(id) FROM $listed_sessions \
                             WHERE fn::mt154_job_workspace(job_id.entity_refs, job_id.job_inputs) = $workspace_id \
                                OR (job_id = NONE AND engine_profile_binding.scope.workspace_id = $workspace_id);",
                            bindings,
                        )
                        .await
                })
            }),
        )
        .await
        .map_err(StorageError::from)
    }

    /// Test-support replay seam (MT-150): runs the REAL guarded block update with an explicit,
    /// caller-held request identity, so a proof can submit one exact request twice (the
    /// production retry shape) and prove the receipt is reused, or resubmit the same identity
    /// with different content and prove the typed divergence conflict rolls everything back.
    /// Obtain the metadata from `Database::validate_write_with_guard`.
    #[cfg(any(test, feature = "surreal-test-support"))]
    pub async fn test_update_loom_block_with_metadata(
        &self,
        workspace_id: &str,
        block_id: &str,
        update: LoomBlockUpdate,
        metadata: MutationMetadata,
    ) -> StorageResult<LoomBlock> {
        self.update_loom_block_with_metadata(workspace_id, block_id, update, metadata)
            .await
    }

    /// Test-support replay seam (MT-150) for the REAL guarded edge creation; see
    /// [`Self::test_update_loom_block_with_metadata`].
    #[cfg(any(test, feature = "surreal-test-support"))]
    pub async fn test_create_loom_edge_with_metadata(
        &self,
        edge: NewLoomEdge,
        metadata: MutationMetadata,
    ) -> StorageResult<LoomEdge> {
        self.create_loom_edge_with_metadata(edge, metadata).await
    }

    /// Test-support replay seam (MT-150) for the REAL guarded edge deletion; see
    /// [`Self::test_update_loom_block_with_metadata`].
    #[cfg(any(test, feature = "surreal-test-support"))]
    pub async fn test_delete_loom_edge_with_metadata(
        &self,
        workspace_id: &str,
        edge_id: &str,
        metadata: MutationMetadata,
    ) -> StorageResult<LoomEdge> {
        self.delete_loom_edge_with_metadata(workspace_id, edge_id, metadata)
            .await
    }
}

static RETRY_JITTER: LazyLock<SystemJitter> = LazyLock::new(SystemJitter::new);

fn closed_store_error() -> StorageError {
    StorageError::Database(SurrealStorageError::Closed.to_string())
}

/// Engine transaction conflicts are transient; a unique-index violation on the
/// statement's OWN natural-key index is a benign snapshot change for an
/// idempotent IF-exists upsert; everything else, including a violation on any
/// other index and a statement timeout, is terminal.
fn classify_mutation_error(error: &StorageError, own_index: Option<&str>) -> RetryClass {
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
        code: super::knowledge::LOCK_WAIT_TIMEOUT_CONFLICT_CODE,
        detail: error.to_string(),
    }
}

#[async_trait]
impl Database for SurrealDatabase {
    fn supports_locus_runtime(&self) -> bool {
        true
    }

    fn supports_structured_collab_artifacts(&self) -> bool {
        true
    }

    fn loom_search_observability_tier(&self) -> u8 {
        2
    }

    fn supports_loom_graph_filtering(&self) -> bool {
        true
    }

    fn loom_traverse_graph_perf_target_ms(&self) -> u128 {
        // Mirrors the trait contract default target; revisited when the
        // SurrealDB graph traversal backend is implemented.
        250
    }

    async fn ping(&self) -> StorageResult<()> {
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database.client.query("RETURN true;").await?.check()?;
                    Ok(())
                })
            })
            .await
            .map_err(|error| StorageError::Database(error.to_string()))
    }

    async fn list_workspaces(&self) -> StorageResult<Vec<Workspace>> {
        self.storage.list_workspaces().await
    }

    async fn create_workspace(
        &self,
        ctx: &WriteContext,
        workspace: NewWorkspace,
    ) -> StorageResult<Workspace> {
        self.storage.create_workspace(ctx, workspace).await
    }

    async fn delete_workspace(&self, ctx: &WriteContext, id: &str) -> StorageResult<()> {
        self.storage.delete_workspace(ctx, id).await
    }

    async fn get_workspace(&self, id: &str) -> StorageResult<Option<Workspace>> {
        self.storage.get_workspace(id).await
    }

    async fn list_documents(&self, workspace_id: &str) -> StorageResult<Vec<Document>> {
        self.storage.list_documents(workspace_id).await
    }

    async fn get_document(&self, doc_id: &str) -> StorageResult<Document> {
        self.storage.get_document(doc_id).await
    }

    async fn create_document(
        &self,
        ctx: &WriteContext,
        doc: NewDocument,
    ) -> StorageResult<Document> {
        self.storage.create_document(ctx, doc).await
    }

    async fn delete_document(&self, ctx: &WriteContext, doc_id: &str) -> StorageResult<()> {
        self.storage.delete_document(ctx, doc_id).await
    }

    async fn get_blocks(&self, doc_id: &str) -> StorageResult<Vec<Block>> {
        self.storage.get_blocks(doc_id).await
    }

    async fn get_block(&self, block_id: &str) -> StorageResult<Block> {
        self.storage.get_block(block_id).await
    }

    async fn create_block(&self, ctx: &WriteContext, block: NewBlock) -> StorageResult<Block> {
        self.storage.create_block(ctx, block).await
    }

    async fn update_block(
        &self,
        ctx: &WriteContext,
        block_id: &str,
        data: BlockUpdate,
    ) -> StorageResult<()> {
        self.storage.update_block(ctx, block_id, data).await
    }

    async fn delete_block(&self, ctx: &WriteContext, block_id: &str) -> StorageResult<()> {
        self.storage.delete_block(ctx, block_id).await
    }

    async fn replace_blocks(
        &self,
        ctx: &WriteContext,
        document_id: &str,
        blocks: Vec<NewBlock>,
    ) -> StorageResult<Vec<Block>> {
        self.storage.replace_blocks(ctx, document_id, blocks).await
    }

    async fn create_asset(&self, ctx: &WriteContext, asset: NewAsset) -> StorageResult<Asset> {
        let asset_id = uuid::Uuid::now_v7().to_string();
        let metadata = self.mutation_metadata(ctx, &asset_id).await?;
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::create_asset(&database, asset_id, asset, metadata).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn get_loom_artifact_binding(
        &self,
        workspace_id: &str,
        asset_id: &str,
    ) -> StorageResult<Option<LoomArtifactBinding>> {
        let workspace_id = workspace_id.to_owned();
        let asset_id = asset_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_loom_artifact_binding(
                        &database,
                        &workspace_id,
                        &asset_id,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn reserve_loom_artifact_binding(
        &self,
        ctx: &WriteContext,
        expected: &Asset,
        retention_ttl_days: Option<u32>,
    ) -> StorageResult<LoomArtifactBinding> {
        let metadata = self.mutation_metadata(ctx, &expected.asset_id).await?;
        let expected = expected.clone();
        // MT-152 I-152-2: keyed lock on the asset row (no process-global mutex), one attempt.
        self.guarded_storage_mutation(
            vec![LockKey::record("assets", expected.asset_id.clone())],
            Replay::NotIdempotent,
            (expected, retention_ttl_days, metadata),
            |database, (expected, retention_ttl_days, metadata)| {
                Box::pin(async move {
                    super::loom_store::reserve_loom_artifact_binding(
                        &database,
                        &expected,
                        retention_ttl_days,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn publish_loom_artifact_binding(
        &self,
        ctx: &WriteContext,
        verified: VerifiedLoomArtifact,
    ) -> StorageResult<LoomArtifactBinding> {
        let metadata = self
            .mutation_metadata(ctx, &verified.asset.asset_id)
            .await?;
        // MT-152 I-152-2: keyed lock on the asset row (no process-global mutex), one attempt.
        self.guarded_storage_mutation(
            vec![LockKey::record("assets", verified.asset.asset_id.clone())],
            Replay::NotIdempotent,
            (verified, metadata),
            |database, (verified, metadata)| {
                Box::pin(async move {
                    super::loom_store::publish_loom_artifact_binding(&database, verified, metadata)
                        .await
                })
            },
        )
        .await
    }

    async fn get_asset(&self, workspace_id: &str, asset_id: &str) -> StorageResult<Asset> {
        let workspace_id = workspace_id.to_owned();
        let asset_id = asset_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_asset(&database, &workspace_id, &asset_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn find_asset_by_content_hash(
        &self,
        workspace_id: &str,
        content_hash: &str,
    ) -> StorageResult<Option<Asset>> {
        let workspace_id = workspace_id.to_owned();
        let content_hash = content_hash.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::find_asset_by_content_hash(
                        &database,
                        &workspace_id,
                        &content_hash,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn upsert_media_tier(
        &self,
        ctx: &WriteContext,
        upsert: MediaTierUpsert,
    ) -> StorageResult<MediaAssetTier> {
        self.mutation_metadata(ctx, &upsert.asset_id).await?;
        // One UPSERT on the (asset, tier) row: the row id is the stable key.
        let row_id = format!("{}--{}", upsert.asset_id, upsert.tier.as_str());
        self.guarded_storage_mutation(
            vec![LockKey::record("media_asset_tiers", row_id.clone())],
            Replay::idempotent(format!("media-tier:{row_id}")),
            upsert,
            |database, upsert| {
                Box::pin(
                    async move { super::loom_store::upsert_media_tier(&database, upsert).await },
                )
            },
        )
        .await
    }

    async fn set_media_tier_status(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        asset_id: &str,
        tier: MediaTier,
        status: MediaTierStatus,
        failure_reason: Option<String>,
    ) -> StorageResult<MediaAssetTier> {
        self.mutation_metadata(ctx, asset_id).await?;
        let workspace_id = workspace_id.to_owned();
        let asset_id = asset_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::set_media_tier_status(
                        &database,
                        &workspace_id,
                        &asset_id,
                        tier,
                        status,
                        failure_reason,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn get_media_tier(
        &self,
        workspace_id: &str,
        asset_id: &str,
        tier: MediaTier,
    ) -> StorageResult<Option<MediaAssetTier>> {
        let workspace_id = workspace_id.to_owned();
        let asset_id = asset_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_media_tier(&database, &workspace_id, &asset_id, tier)
                        .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn list_media_tiers(
        &self,
        workspace_id: &str,
        asset_id: &str,
    ) -> StorageResult<Vec<MediaAssetTier>> {
        let workspace_id = workspace_id.to_owned();
        let asset_id = asset_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::list_media_tiers(&database, &workspace_id, &asset_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn list_failed_media_tiers(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<MediaAssetTier>> {
        let workspace_id = workspace_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::list_failed_media_tiers(&database, &workspace_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn delete_media_tiers(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        asset_id: &str,
    ) -> StorageResult<u64> {
        self.mutation_metadata(ctx, asset_id).await?;
        let workspace_id = workspace_id.to_owned();
        let asset_id = asset_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::delete_media_tiers(&database, &workspace_id, &asset_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn create_loom_collection(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        title: Option<String>,
    ) -> StorageResult<LoomCollection> {
        let collection_id = uuid::Uuid::now_v7().to_string();
        let metadata = self.mutation_metadata(ctx, &collection_id).await?;
        let workspace_id = workspace_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::create_loom_collection(
                        &database,
                        collection_id,
                        &workspace_id,
                        title,
                        metadata,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn get_loom_collection(
        &self,
        workspace_id: &str,
        collection_id: &str,
    ) -> StorageResult<LoomCollectionWithMembers> {
        let workspace_id = workspace_id.to_owned();
        let collection_id = collection_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_loom_collection(&database, &workspace_id, &collection_id)
                        .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn set_loom_collection_order(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        collection_id: &str,
        asset_ids: &[String],
    ) -> StorageResult<LoomCollectionWithMembers> {
        self.mutation_metadata(ctx, collection_id).await?;
        let workspace_id = workspace_id.to_owned();
        let collection_id = collection_id.to_owned();
        let asset_ids = asset_ids.to_vec();
        self.guarded_storage_mutation(
            vec![LockKey::record("loom_collections", collection_id.clone())],
            Replay::idempotent(format!("loom-collection-order:{collection_id}")),
            (workspace_id, collection_id, asset_ids),
            |database, (workspace_id, collection_id, asset_ids)| {
                Box::pin(async move {
                    super::loom_store::set_loom_collection_order(
                        &database,
                        &workspace_id,
                        &collection_id,
                        &asset_ids,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn create_loom_block(
        &self,
        ctx: &WriteContext,
        block: NewLoomBlock,
    ) -> StorageResult<LoomBlock> {
        // MT-109 C3 (LM-RLS-001/002): under an account scope a Loom block is always created as
        // the owned bundle (block + protected resource + creator grant + knowledge bridge +
        // receipt), so the creating account can read and edit it afterwards.
        if super::current_record_user_scope().is_some() {
            return self.create_record_user_loom_bundle(ctx, block, None).await;
        }
        let mut block = block;
        let block_id = block
            .block_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        block.block_id = Some(block_id.clone());
        let metadata = self.mutation_metadata(ctx, &block_id).await?;
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!("loom-block-create:{block_id}")),
            (block, metadata),
            |database, (block, metadata)| {
                Box::pin(async move {
                    super::loom_store::create_loom_block(&database, block, metadata).await
                })
            },
        )
        .await
    }

    async fn get_or_create_daily_journal_block(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        journal_date: &str,
    ) -> StorageResult<LoomBlock> {
        let block_id = uuid::Uuid::now_v7().to_string();
        let metadata = self.mutation_metadata(ctx, &block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let journal_date = journal_date.to_owned();
        // The natural key of the get-or-create race (`uq_loom_blocks_journal_key`
        // owns it database-side); the lookup and the CREATE are one attempt.
        self.guarded_storage_mutation(
            vec![LockKey::natural_key(
                workspace_id.clone(),
                "loom_journal_date",
                journal_date.clone(),
            )],
            Replay::idempotent(format!("loom-journal:{workspace_id}:{journal_date}")),
            (block_id, workspace_id, journal_date, metadata),
            |database, (block_id, workspace_id, journal_date, metadata)| {
                Box::pin(async move {
                    super::loom_store::get_or_create_daily_journal_block(
                        &database,
                        block_id,
                        &workspace_id,
                        &journal_date,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn get_loom_block(&self, workspace_id: &str, block_id: &str) -> StorageResult<LoomBlock> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_loom_block(&database, &workspace_id, &block_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn bridge_loom_block_to_knowledge(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<LoomKnowledgeBridge> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        super::bridge_store::bridge_loom_block_to_knowledge(
            self,
            ctx,
            metadata,
            workspace_id,
            block_id,
        )
        .await
    }

    async fn get_loom_block_knowledge_bridge(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<Option<LoomKnowledgeBridge>> {
        super::bridge_store::get_loom_block_knowledge_bridge(&self.storage, workspace_id, block_id)
            .await
    }

    async fn list_loom_block_knowledge_bridges(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<LoomKnowledgeBridge>> {
        super::bridge_store::list_loom_block_knowledge_bridges(&self.storage, workspace_id).await
    }

    async fn find_loom_block_by_content_hash(
        &self,
        workspace_id: &str,
        content_hash: &str,
    ) -> StorageResult<Option<LoomBlock>> {
        let workspace_id = workspace_id.to_owned();
        let content_hash = content_hash.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::find_loom_block_by_content_hash(
                        &database,
                        &workspace_id,
                        &content_hash,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn find_loom_block_by_asset_id(
        &self,
        workspace_id: &str,
        asset_id: &str,
    ) -> StorageResult<Option<LoomBlock>> {
        let workspace_id = workspace_id.to_owned();
        let asset_id = asset_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::find_loom_block_by_asset_id(
                        &database,
                        &workspace_id,
                        &asset_id,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn update_loom_block(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        update: LoomBlockUpdate,
    ) -> StorageResult<LoomBlock> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        self.update_loom_block_with_metadata(workspace_id, block_id, update, metadata)
            .await
    }

    async fn set_loom_block_preview(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        preview_status: PreviewStatus,
        thumbnail_asset_id: Option<String>,
        proxy_asset_id: Option<String>,
    ) -> StorageResult<()> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::set_loom_block_preview(
                        &database,
                        &workspace_id,
                        &block_id,
                        preview_status,
                        thumbnail_asset_id,
                        proxy_asset_id,
                        metadata,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn delete_loom_block(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<()> {
        self.mutation_metadata(ctx, block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        // Neighbour counts are recomputed inside the one transaction (MT-151), so a
        // concurrent edge writer collides at commit and the retry re-runs the delete.
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!("loom-block-delete:{block_id}")),
            (workspace_id, block_id),
            |database, (workspace_id, block_id)| {
                Box::pin(async move {
                    super::loom_store::delete_loom_block(&database, &workspace_id, &block_id).await
                })
            },
        )
        .await
    }

    async fn create_loom_edge(
        &self,
        ctx: &WriteContext,
        edge: NewLoomEdge,
    ) -> StorageResult<LoomEdge> {
        let mut edge = edge;
        let edge_id = edge
            .edge_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        edge.edge_id = Some(edge_id.clone());
        let metadata = self.mutation_metadata(ctx, &edge_id).await?;
        self.create_loom_edge_with_metadata(edge, metadata).await
    }

    async fn delete_loom_edge(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        edge_id: &str,
    ) -> StorageResult<LoomEdge> {
        let metadata = self.mutation_metadata(ctx, edge_id).await?;
        self.delete_loom_edge_with_metadata(workspace_id, edge_id, metadata)
            .await
    }

    async fn list_loom_edges_for_block(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<Vec<LoomEdge>> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::list_loom_edges_for_block(
                        &database,
                        &workspace_id,
                        &block_id,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn get_backlinks(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<Vec<LoomEdge>> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_backlinks(&database, &workspace_id, &block_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn get_outgoing_edges(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<Vec<LoomEdge>> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_outgoing_edges(&database, &workspace_id, &block_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn traverse_graph(
        &self,
        workspace_id: &str,
        start_block_id: &str,
        max_depth: u32,
        edge_types: &[LoomEdgeType],
    ) -> StorageResult<Vec<(LoomBlock, u32)>> {
        let workspace_id = workspace_id.to_owned();
        let start_block_id = start_block_id.to_owned();
        let edge_types = edge_types.to_vec();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::traverse_graph(
                        &database,
                        &workspace_id,
                        &start_block_id,
                        max_depth,
                        &edge_types,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn recompute_block_metrics(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<()> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::recompute_block_metrics(&database, &workspace_id, &block_id)
                        .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn recompute_all_metrics(&self, workspace_id: &str) -> StorageResult<()> {
        let workspace_id = workspace_id.to_owned();
        // Rewrites every block's counters in the workspace: the one Loom mutation whose
        // invariant genuinely spans the workspace. Each recount is a pure function of
        // the edge rows, so re-running the sweep after a conflict converges.
        self.guarded_storage_mutation(
            vec![LockKey::workspace(workspace_id.clone())],
            Replay::idempotent(format!("loom-metrics-recompute:{workspace_id}")),
            workspace_id,
            |database, workspace_id| {
                Box::pin(async move {
                    super::loom_store::recompute_all_metrics(&database, &workspace_id).await
                })
            },
        )
        .await
    }

    async fn query_loom_view(
        &self,
        workspace_id: &str,
        view_type: LoomViewType,
        filters: LoomViewFilters,
        limit: u32,
        offset: u32,
    ) -> StorageResult<LoomViewResponse> {
        let workspace_id = workspace_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::query_loom_view(
                        &database,
                        &workspace_id,
                        view_type,
                        filters,
                        limit,
                        offset,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn search_loom_blocks(
        &self,
        workspace_id: &str,
        query: &str,
        filters: LoomSearchFilters,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<LoomBlockSearchResult>> {
        let workspace_id = workspace_id.to_owned();
        let query = query.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::search_loom_blocks(
                        &database,
                        &workspace_id,
                        &query,
                        filters,
                        limit,
                        offset,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn search_loom_graph(
        &self,
        workspace_id: &str,
        query: &str,
        filters: LoomSearchFilters,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<LoomGraphSearchResult>> {
        let manual =
            super::loom_store::manual_search_rows(&self.storage, query, &filters, limit).await?;
        let workspace_id = workspace_id.to_owned();
        let query = query.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::search_loom_graph(
                        &database,
                        &workspace_id,
                        &query,
                        filters,
                        manual,
                        limit,
                        offset,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn reindex_loom_block_search(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        search_text: &str,
        embedding: Option<&[f32]>,
        embedding_model: Option<&str>,
    ) -> StorageResult<()> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        let search_text = search_text.to_owned();
        let embedding = embedding.map(<[f32]>::to_vec);
        let embedding_model = embedding_model.map(str::to_owned);
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::search_store::reindex_loom_block_search(
                        &database,
                        &workspace_id,
                        &block_id,
                        &search_text,
                        embedding.as_deref(),
                        embedding_model.as_deref(),
                        metadata,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn loom_search_v2(
        &self,
        workspace_id: &str,
        request: LoomSearchV2Request,
    ) -> StorageResult<LoomSearchV2Response> {
        let workspace_id = workspace_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::search_store::loom_search_v2(&database, &workspace_id, request).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn record_quick_switcher_recent(
        &self,
        workspace_id: &str,
        input: QuickSwitcherRecentInput,
    ) -> StorageResult<QuickSwitcherRecent> {
        super::state_store::record_quick_switcher_recent(&self.storage, workspace_id, input).await
    }

    async fn list_quick_switcher_recents(
        &self,
        workspace_id: &str,
        limit: u32,
    ) -> StorageResult<Vec<QuickSwitcherRecent>> {
        super::state_store::list_quick_switcher_recents(&self.storage, workspace_id, limit).await
    }

    async fn get_workbench_layout_state(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Option<WorkbenchLayoutState>> {
        super::state_store::get_workbench_layout_state(&self.storage, workspace_id).await
    }

    async fn save_workbench_layout_state(
        &self,
        workspace_id: &str,
        input: WorkbenchLayoutStateInput,
    ) -> StorageResult<WorkbenchLayoutState> {
        super::state_store::save_workbench_layout_state(&self.storage, workspace_id, input).await
    }

    async fn get_workspace_settings_state(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Option<WorkspaceSettingsState>> {
        super::state_store::get_workspace_settings_state(&self.storage, workspace_id).await
    }

    async fn save_workspace_settings_state(
        &self,
        workspace_id: &str,
        input: WorkspaceSettingsStateInput,
    ) -> StorageResult<WorkspaceSettingsState> {
        super::state_store::save_workspace_settings_state(&self.storage, workspace_id, input).await
    }

    async fn get_workspace_search_bookmark_state(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Option<WorkspaceSearchBookmarkState>> {
        super::state_store::get_workspace_search_bookmark_state(&self.storage, workspace_id).await
    }

    async fn save_workspace_search_bookmark_state(
        &self,
        workspace_id: &str,
        input: WorkspaceSearchBookmarkStateInput,
    ) -> StorageResult<WorkspaceSearchBookmarkState> {
        super::state_store::save_workspace_search_bookmark_state(&self.storage, workspace_id, input)
            .await
    }

    async fn list_debug_breakpoints(
        &self,
        rich_document_id: &str,
    ) -> StorageResult<Vec<DebugBreakpoint>> {
        super::state_store::list_debug_breakpoints(&self.storage, rich_document_id).await
    }

    async fn set_debug_breakpoints(
        &self,
        rich_document_id: &str,
        workspace_id: &str,
        breakpoints: Vec<DebugBreakpointInput>,
    ) -> StorageResult<Vec<DebugBreakpoint>> {
        super::state_store::set_debug_breakpoints(
            &self.storage,
            rich_document_id,
            workspace_id,
            breakpoints,
        )
        .await
    }

    async fn loom_visual_debug_snapshot(
        &self,
        workspace_id: &str,
        start_block_id: &str,
        query: &str,
        limit: u32,
    ) -> StorageResult<LoomVisualDebugSnapshot> {
        super::visual_debug_store::snapshot(self, workspace_id, start_block_id, query, limit).await
    }

    async fn local_execution_authority_snapshot(
        &self,
        request: &crate::preferences::LocalExecutionAuthorityRequest,
    ) -> StorageResult<crate::preferences::LocalExecutionAuthorityLease> {
        self.storage.local_execution_authority_snapshot(request).await
    }

    async fn preference_set_expected(
        &self,
        scope: &crate::preferences::PreferenceScope,
        entry: &crate::preferences::PreferenceSchemaEntry,
        value: Value,
        source: crate::preferences::PreferenceSource,
        actor: &str,
        expected_revision: Option<i64>,
    ) -> StorageResult<(crate::preferences::PreferenceRecord, crate::preferences::PreferenceChangeReceipt)> {
        self.storage.preference_set_expected(scope, entry, value, source, actor, expected_revision).await
    }

    async fn preference_reset_expected(
        &self,
        scope: &crate::preferences::PreferenceScope,
        entry: &crate::preferences::PreferenceSchemaEntry,
        actor: &str,
        expected_revision: Option<i64>,
    ) -> StorageResult<(crate::preferences::PreferenceRecord, crate::preferences::PreferenceChangeReceipt)> {
        self.storage.preference_reset_expected(scope, entry, actor, expected_revision).await
    }

    async fn preference_get(
        &self,
        scope: &crate::preferences::PreferenceScope,
        entry: &crate::preferences::PreferenceSchemaEntry,
    ) -> StorageResult<crate::preferences::PreferenceRecord> {
        self.storage.preference_get(scope, entry).await
    }

    async fn preference_set(
        &self,
        scope: &crate::preferences::PreferenceScope,
        entry: &crate::preferences::PreferenceSchemaEntry,
        value: Value,
        source: crate::preferences::PreferenceSource,
        actor: &str,
    ) -> StorageResult<(
        crate::preferences::PreferenceRecord,
        crate::preferences::PreferenceChangeReceipt,
    )> {
        self.storage
            .preference_set(scope, entry, value, source, actor)
            .await
    }

    async fn preference_reset(
        &self,
        scope: &crate::preferences::PreferenceScope,
        entry: &crate::preferences::PreferenceSchemaEntry,
        actor: &str,
    ) -> StorageResult<(
        crate::preferences::PreferenceRecord,
        crate::preferences::PreferenceChangeReceipt,
    )> {
        self.storage.preference_reset(scope, entry, actor).await
    }

    async fn preference_history(
        &self,
        scope: &crate::preferences::PreferenceScope,
        preference_id: &str,
    ) -> StorageResult<Vec<crate::preferences::PreferenceChangeReceipt>> {
        self.storage.preference_history(scope, preference_id).await
    }

    async fn preference_projection(
        &self,
        scope: &crate::preferences::PreferenceScope,
        entries: &[crate::preferences::PreferenceSchemaEntry],
    ) -> StorageResult<Vec<crate::preferences::PreferenceProjectionRow>> {
        self.storage.preference_projection(scope, entries).await
    }

    async fn upsert_calendar_source(
        &self,
        ctx: &WriteContext,
        source: CalendarSourceUpsert,
    ) -> StorageResult<CalendarSource> {
        super::calendar_store::upsert_source(&self.storage, ctx, source).await
    }

    async fn list_calendar_sources(
        &self,
        workspace_id: &str,
    ) -> StorageResult<Vec<CalendarSource>> {
        super::calendar_store::list_sources(&self.storage, workspace_id).await
    }

    async fn get_calendar_source(
        &self,
        workspace_id: &str,
        source_id: &str,
    ) -> StorageResult<Option<CalendarSource>> {
        super::calendar_store::get_source(&self.storage, workspace_id, source_id).await
    }

    async fn upsert_calendar_event(
        &self,
        ctx: &WriteContext,
        event: CalendarEventUpsert,
    ) -> StorageResult<CalendarEvent> {
        super::calendar_store::upsert_event(&self.storage, ctx, event).await
    }

    async fn query_calendar_events(
        &self,
        query: CalendarEventWindowQuery,
    ) -> StorageResult<Vec<CalendarEvent>> {
        super::calendar_store::query_events(&self.storage, query).await
    }

    async fn delete_calendar_data_by_source(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        source_id: &str,
    ) -> StorageResult<()> {
        super::calendar_store::delete_source(&self.storage, ctx, workspace_id, source_id).await
    }

    async fn create_canvas(&self, ctx: &WriteContext, canvas: NewCanvas) -> StorageResult<Canvas> {
        super::canvas_store::create(&self.storage, ctx, canvas).await
    }

    async fn list_canvases(&self, workspace_id: &str) -> StorageResult<Vec<Canvas>> {
        super::canvas_store::list(&self.storage, workspace_id).await
    }

    async fn get_canvas_with_graph(&self, canvas_id: &str) -> StorageResult<CanvasGraph> {
        super::canvas_store::get_graph(&self.storage, canvas_id).await
    }

    async fn rename_canvas(
        &self,
        ctx: &WriteContext,
        canvas_id: &str,
        title: &str,
        expected_updated_at: Option<DateTime<Utc>>,
    ) -> StorageResult<Canvas> {
        super::canvas_store::rename(&self.storage, ctx, canvas_id, title, expected_updated_at).await
    }

    async fn update_canvas_graph(
        &self,
        ctx: &WriteContext,
        canvas_id: &str,
        nodes: Vec<NewCanvasNode>,
        edges: Vec<NewCanvasEdge>,
    ) -> StorageResult<CanvasGraph> {
        super::canvas_store::update_graph(&self.storage, ctx, canvas_id, nodes, edges).await
    }

    async fn delete_canvas(&self, ctx: &WriteContext, canvas_id: &str) -> StorageResult<()> {
        super::canvas_store::delete(&self.storage, ctx, canvas_id).await
    }

    async fn create_ai_bronze_record(
        &self,
        ctx: &WriteContext,
        record: NewBronzeRecord,
    ) -> StorageResult<BronzeRecord> {
        super::ai_ready_store::create_bronze(&self.storage, ctx, record).await
    }

    async fn get_ai_bronze_record(&self, bronze_id: &str) -> StorageResult<Option<BronzeRecord>> {
        super::ai_ready_store::get_bronze(&self.storage, bronze_id).await
    }

    async fn list_ai_bronze_records(&self, workspace_id: &str) -> StorageResult<Vec<BronzeRecord>> {
        super::ai_ready_store::list_bronze(&self.storage, workspace_id).await
    }

    async fn mark_ai_bronze_deleted(
        &self,
        ctx: &WriteContext,
        bronze_id: &str,
    ) -> StorageResult<()> {
        super::ai_ready_store::mark_bronze_deleted(&self.storage, ctx, bronze_id).await
    }

    async fn create_ai_silver_record(
        &self,
        ctx: &WriteContext,
        record: NewSilverRecord,
    ) -> StorageResult<SilverRecord> {
        super::ai_ready_store::create_silver(&self.storage, ctx, record).await
    }

    async fn get_ai_silver_record(&self, silver_id: &str) -> StorageResult<Option<SilverRecord>> {
        super::ai_ready_store::get_silver(&self.storage, silver_id).await
    }

    async fn list_ai_silver_records_by_bronze(
        &self,
        bronze_id: &str,
    ) -> StorageResult<Vec<SilverRecord>> {
        super::ai_ready_store::list_silver_by_bronze(&self.storage, bronze_id).await
    }

    async fn list_ai_silver_records(&self, workspace_id: &str) -> StorageResult<Vec<SilverRecord>> {
        super::ai_ready_store::list_silver(&self.storage, workspace_id).await
    }

    async fn supersede_ai_silver_record(
        &self,
        ctx: &WriteContext,
        superseded_silver_id: &str,
        new_silver_id: &str,
    ) -> StorageResult<()> {
        super::ai_ready_store::supersede_silver(
            &self.storage,
            ctx,
            superseded_silver_id,
            new_silver_id,
        )
        .await
    }

    async fn upsert_ai_embedding_model(
        &self,
        ctx: &WriteContext,
        model: EmbeddingModelRecord,
    ) -> StorageResult<()> {
        super::ai_ready_store::upsert_embedding_model(&self.storage, ctx, model).await
    }

    async fn list_ai_embedding_models(&self) -> StorageResult<Vec<EmbeddingModelRecord>> {
        super::ai_ready_store::list_embedding_models(&self.storage).await
    }

    async fn set_ai_embedding_default_model(
        &self,
        ctx: &WriteContext,
        model_id: &str,
        model_version: &str,
    ) -> StorageResult<()> {
        super::ai_ready_store::set_default_embedding_model(
            &self.storage,
            ctx,
            model_id,
            model_version,
        )
        .await
    }

    async fn get_ai_embedding_registry(&self) -> StorageResult<Option<EmbeddingRegistry>> {
        super::ai_ready_store::get_embedding_registry(&self.storage).await
    }

    async fn get_ai_job(&self, job_id: &str) -> StorageResult<AiJob> {
        super::ai_job_store::get(&self.storage, job_id).await
    }

    async fn list_ai_jobs(&self, filter: AiJobListFilter) -> StorageResult<Vec<AiJob>> {
        super::ai_job_store::list(&self.storage, filter).await
    }

    async fn create_ai_job(&self, job: NewAiJob) -> StorageResult<AiJob> {
        super::ai_job_store::create(&self.storage, job).await
    }

    async fn update_ai_job_status(&self, update: JobStatusUpdate) -> StorageResult<AiJob> {
        super::ai_job_store::update_status(&self.storage, update).await
    }

    async fn set_job_outputs(&self, job_id: &str, outputs: Option<Value>) -> StorageResult<()> {
        super::ai_job_store::set_outputs(&self.storage, job_id, outputs).await
    }

    async fn upsert_model_session(&self, session: NewModelSession) -> StorageResult<ModelSession> {
        super::session_store::upsert_model_session(&self.storage, session).await
    }

    async fn get_model_session(&self, session_id: &str) -> StorageResult<ModelSession> {
        super::session_store::get_model_session(&self.storage, session_id).await
    }

    async fn get_model_session_by_job_id(&self, job_id: Uuid) -> StorageResult<ModelSession> {
        super::session_store::get_model_session_by_job_id(&self.storage, job_id).await
    }

    async fn update_model_session_state_with_merge_back_artifact(
        &self,
        session_id: &str,
        state: ModelSessionState,
        job_id: Option<Uuid>,
        merge_back_artifact: Option<MergeBackArtifact>,
    ) -> StorageResult<ModelSession> {
        super::session_store::update_model_session_state(
            &self.storage,
            session_id,
            state,
            job_id,
            merge_back_artifact,
        )
        .await
    }

    async fn close_model_session(
        &self,
        session_id: &str,
        state: ModelSessionState,
        close_reason: &str,
        actor: &str,
    ) -> StorageResult<ModelSession> {
        super::session_store::close_model_session(
            &self.storage,
            session_id,
            state,
            close_reason,
            actor,
        )
        .await
    }

    async fn create_session_checkpoint(
        &self,
        checkpoint: SessionCheckpoint,
    ) -> StorageResult<SessionCheckpoint> {
        super::session_store::create_session_checkpoint(&self.storage, checkpoint).await
    }

    async fn get_latest_session_checkpoint(
        &self,
        session_id: &str,
    ) -> StorageResult<SessionCheckpoint> {
        super::session_store::get_latest_session_checkpoint(&self.storage, session_id).await
    }

    async fn append_session_message(
        &self,
        message: NewSessionMessage,
    ) -> StorageResult<SessionMessage> {
        super::session_store::append_session_message(&self.storage, message).await
    }

    async fn list_session_messages(&self, session_id: &str) -> StorageResult<Vec<SessionMessage>> {
        super::session_store::list_session_messages(&self.storage, session_id).await
    }

    async fn append_kernel_event(&self, event: NewKernelEvent) -> StorageResult<KernelEvent> {
        super::event_ledger::append(&self.storage, event).await
    }

    async fn get_backlinks_with_context(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<Vec<LoomBacklink>> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_backlinks_with_context(
                        &database,
                        &workspace_id,
                        &block_id,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn scan_unlinked_mentions(
        &self,
        workspace_id: &str,
        block_id: &str,
        aliases: &[String],
        limit: u32,
    ) -> StorageResult<Vec<LoomUnlinkedMention>> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        let aliases = aliases.to_vec();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::scan_unlinked_mentions(
                        &database,
                        &workspace_id,
                        &block_id,
                        &aliases,
                        limit,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn local_graph(
        &self,
        workspace_id: &str,
        start_block_id: &str,
        max_depth: u32,
        edge_types: &[LoomEdgeType],
        node_limit: u32,
    ) -> StorageResult<LoomGraph> {
        let workspace_id = workspace_id.to_owned();
        let start_block_id = start_block_id.to_owned();
        let edge_types = edge_types.to_vec();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::local_graph(
                        &database,
                        &workspace_id,
                        &start_block_id,
                        max_depth,
                        &edge_types,
                        node_limit,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn global_graph(
        &self,
        workspace_id: &str,
        edge_types: &[LoomEdgeType],
        node_limit: u32,
        hub_degree_threshold: u32,
    ) -> StorageResult<LoomGraph> {
        let workspace_id = workspace_id.to_owned();
        let edge_types = edge_types.to_vec();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::global_graph(
                        &database,
                        &workspace_id,
                        &edge_types,
                        node_limit,
                        hub_degree_threshold,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn list_tag_hubs(
        &self,
        workspace_id: &str,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<LoomBlock>> {
        let workspace_id = workspace_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::list_tag_hubs(&database, &workspace_id, limit, offset).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn get_tag_hub(
        &self,
        workspace_id: &str,
        tag_block_id: &str,
    ) -> StorageResult<LoomTagHub> {
        let workspace_id = workspace_id.to_owned();
        let tag_block_id = tag_block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_tag_hub(&database, &workspace_id, &tag_block_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn list_blocks_for_tag(
        &self,
        workspace_id: &str,
        tag_block_id: &str,
        include_subtags: bool,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<LoomBlock>> {
        let workspace_id = workspace_id.to_owned();
        let tag_block_id = tag_block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::list_blocks_for_tag(
                        &database,
                        &workspace_id,
                        &tag_block_id,
                        include_subtags,
                        limit,
                        offset,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn set_loom_block_pin_order(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        pin_order: Option<i32>,
    ) -> StorageResult<LoomBlock> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!(
                "loom-block-pin:{block_id}:{}",
                metadata.edit_event_id
            )),
            (workspace_id, block_id, metadata),
            move |database, (workspace_id, block_id, metadata)| {
                Box::pin(async move {
                    super::loom_store::set_loom_block_pin_order(
                        &database,
                        &workspace_id,
                        &block_id,
                        pin_order,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn remove_loom_block_pin(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<LoomBlockMutationReceipt> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!(
                "loom-block-unpin:{block_id}:{}",
                metadata.edit_event_id
            )),
            (workspace_id, block_id, metadata),
            |database, (workspace_id, block_id, metadata)| {
                Box::pin(async move {
                    super::loom_store::remove_loom_block_pin(
                        &database,
                        &workspace_id,
                        &block_id,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn create_loom_folder(
        &self,
        workspace_id: &str,
        folder: NewLoomFolder,
    ) -> StorageResult<LoomFolder> {
        let workspace_id = workspace_id.to_owned();
        let sibling_key = super::loom_store::loom_folder_sibling_key(
            &workspace_id,
            folder.parent_folder_id.as_deref(),
            &folder.name,
        );
        self.guarded_storage_mutation(
            vec![LockKey::natural_key(
                workspace_id.clone(),
                "loom_folder_sibling_name",
                sibling_key.clone(),
            )],
            Replay::idempotent(format!("loom-folder-create:{workspace_id}:{sibling_key}")),
            (workspace_id, folder),
            |database, (workspace_id, folder)| {
                Box::pin(async move {
                    super::loom_store::create_loom_folder(&database, &workspace_id, folder).await
                })
            },
        )
        .await
    }

    async fn get_loom_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
    ) -> StorageResult<LoomFolder> {
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::get_loom_folder(&database, &workspace_id, &folder_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn list_loom_folders(&self, workspace_id: &str) -> StorageResult<Vec<LoomFolder>> {
        let workspace_id = workspace_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::list_loom_folders(&database, &workspace_id).await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn update_loom_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
        update: LoomFolderUpdate,
    ) -> StorageResult<LoomFolder> {
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        // This read only selects contention keys. Correctness remains database-enforced, and the
        // guarded store closure re-reads the row and computes the persisted key on every retry.
        let current = self.get_loom_folder(&workspace_id, &folder_id).await?;
        let mut keys = vec![LockKey::record(LOOM_FOLDERS_TABLE, folder_id.clone())];
        if update.parent_folder_id.is_some() {
            // A re-parent's acyclicity check spans the workspace tree; the row it is
            // proven on is the per-workspace anchor the transaction compare-and-sets.
            keys.push(LockKey::record(
                super::loom_store::GRAPH_ANCHORS_TABLE,
                super::loom_store::folder_tree_anchor_id(&workspace_id),
            ));
        }
        if update.name.is_some() || update.parent_folder_id.is_some() {
            let target_parent_folder_id = match update.parent_folder_id.as_ref() {
                Some(parent_folder_id) => parent_folder_id.as_deref(),
                None => current.parent_folder_id.as_deref(),
            };
            let sibling_key = super::loom_store::loom_folder_sibling_key(
                &workspace_id,
                target_parent_folder_id,
                update.name.as_deref().unwrap_or(current.name.as_str()),
            );
            keys.push(LockKey::natural_key(
                workspace_id.clone(),
                "loom_folder_sibling_name",
                sibling_key,
            ));
        }
        self.guarded_storage_mutation(
            keys,
            Replay::idempotent(format!("loom-folder-update:{folder_id}")),
            (workspace_id, folder_id, update),
            |database, (workspace_id, folder_id, update)| {
                Box::pin(async move {
                    super::loom_store::update_loom_folder(
                        &database,
                        &workspace_id,
                        &folder_id,
                        update,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn delete_loom_folder(&self, workspace_id: &str, folder_id: &str) -> StorageResult<()> {
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_FOLDERS_TABLE, folder_id.clone())],
            Replay::idempotent(format!("loom-folder-delete:{folder_id}")),
            (workspace_id, folder_id),
            |database, (workspace_id, folder_id)| {
                Box::pin(async move {
                    super::loom_store::delete_loom_folder(&database, &workspace_id, &folder_id)
                        .await
                })
            },
        )
        .await
    }

    async fn add_block_to_loom_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
        block_id: &str,
        sort_order: Option<i32>,
    ) -> StorageResult<()> {
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        let block_id = block_id.to_owned();
        let member_id = super::loom_store::folder_member_id(&folder_id, &block_id);
        self.guarded_storage_mutation(
            vec![LockKey::record(
                super::loom_store::FOLDER_MEMBERS_TABLE,
                member_id.clone(),
            )],
            Replay::idempotent(format!("loom-folder-member-add:{member_id}")),
            (workspace_id, folder_id, block_id),
            move |database, (workspace_id, folder_id, block_id)| {
                Box::pin(async move {
                    super::loom_store::add_block_to_loom_folder(
                        &database,
                        &workspace_id,
                        &folder_id,
                        &block_id,
                        sort_order,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn remove_block_from_loom_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
        block_id: &str,
    ) -> StorageResult<()> {
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        let block_id = block_id.to_owned();
        let member_id = super::loom_store::folder_member_id(&folder_id, &block_id);
        self.guarded_storage_mutation(
            vec![LockKey::record(
                super::loom_store::FOLDER_MEMBERS_TABLE,
                member_id.clone(),
            )],
            Replay::idempotent(format!("loom-folder-member-remove:{member_id}")),
            (workspace_id, folder_id, block_id),
            |database, (workspace_id, folder_id, block_id)| {
                Box::pin(async move {
                    super::loom_store::remove_block_from_loom_folder(
                        &database,
                        &workspace_id,
                        &folder_id,
                        &block_id,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn list_loom_folder_blocks(
        &self,
        workspace_id: &str,
        folder_id: &str,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<LoomBlock>> {
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::loom_store::list_loom_folder_blocks(
                        &database,
                        &workspace_id,
                        &folder_id,
                        limit,
                        offset,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn create_canvas_board(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        board_state: Value,
    ) -> StorageResult<LoomCanvasBoard> {
        super::loom_canvas_store::create_canvas_board(
            self,
            ctx,
            workspace_id,
            block_id,
            board_state,
        )
        .await
    }

    async fn get_canvas_board(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<LoomCanvasBoardView> {
        super::loom_canvas_store::get_canvas_board(&self.storage, workspace_id, block_id).await
    }

    async fn update_canvas_board_state(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        board_state: Value,
        expected_event_ledger_event_id: &str,
    ) -> StorageResult<LoomCanvasBoard> {
        super::loom_canvas_store::update_canvas_board_state(
            self,
            ctx,
            workspace_id,
            block_id,
            board_state,
            expected_event_ledger_event_id,
        )
        .await
    }

    async fn place_block_on_canvas(
        &self,
        ctx: &WriteContext,
        placement: NewLoomCanvasPlacement,
    ) -> StorageResult<LoomCanvasPlacement> {
        super::loom_canvas_store::place_block_on_canvas(self, ctx, placement).await
    }

    async fn create_stage_canvas_card(
        &self,
        ctx: &WriteContext,
        card: NewLoomCanvasStageCard,
    ) -> StorageResult<LoomCanvasStageCard> {
        super::loom_canvas_store::create_stage_canvas_card(self, ctx, card).await
    }

    async fn compensate_stage_canvas_card(
        &self,
        ctx: &WriteContext,
        card: CompensateLoomCanvasStageCard,
    ) -> StorageResult<LoomCanvasStageCompensation> {
        super::loom_canvas_store::compensate_stage_canvas_card(self, ctx, card).await
    }

    async fn update_canvas_placement(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        placement_id: &str,
        update: LoomCanvasPlacementUpdate,
    ) -> StorageResult<LoomCanvasPlacement> {
        super::loom_canvas_store::update_canvas_placement(
            self,
            ctx,
            workspace_id,
            placement_id,
            update,
        )
        .await
    }

    async fn remove_canvas_placement(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        placement_id: &str,
    ) -> StorageResult<LoomCanvasPlacementRemovalReceipt> {
        super::loom_canvas_store::remove_canvas_placement(self, ctx, workspace_id, placement_id)
            .await
    }

    async fn add_canvas_visual_edge(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        canvas_block_id: &str,
        from_placement_id: &str,
        to_placement_id: &str,
        label: Option<String>,
    ) -> StorageResult<LoomCanvasVisualEdge> {
        super::loom_canvas_store::add_canvas_visual_edge(
            self,
            ctx,
            workspace_id,
            canvas_block_id,
            from_placement_id,
            to_placement_id,
            label,
        )
        .await
    }

    async fn remove_canvas_visual_edge(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        visual_edge_id: &str,
    ) -> StorageResult<()> {
        super::loom_canvas_store::remove_canvas_visual_edge(self, ctx, workspace_id, visual_edge_id)
            .await
    }

    async fn create_block_view(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        title: Option<String>,
        definition: BlockViewDefinition,
    ) -> StorageResult<BlockViewRecord> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        // Idempotent create keyed on the view block id; the knowledge-entity natural
        // identity it also creates is keyed on the same id (`entity_key`).
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!("block-view-create:{block_id}")),
            (workspace_id, block_id, title, definition, metadata),
            |database, (workspace_id, block_id, title, definition, metadata)| {
                Box::pin(async move {
                    super::block_view_store::create_block_view(
                        &database,
                        &workspace_id,
                        &block_id,
                        title,
                        definition,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn get_block_view(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<BlockViewRecord> {
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::block_view_store::get_block_view(&database, &workspace_id, &block_id)
                        .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn update_block_view_definition(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        block_id: &str,
        definition: BlockViewDefinition,
    ) -> StorageResult<BlockViewRecord> {
        let metadata = self.mutation_metadata(ctx, block_id).await?;
        let workspace_id = workspace_id.to_owned();
        let block_id = block_id.to_owned();
        self.guarded_storage_mutation(
            vec![LockKey::record(LOOM_BLOCKS_TABLE, block_id.clone())],
            Replay::idempotent(format!(
                "block-view-update:{block_id}:{}",
                metadata.edit_event_id
            )),
            (workspace_id, block_id, definition, metadata),
            |database, (workspace_id, block_id, definition, metadata)| {
                Box::pin(async move {
                    super::block_view_store::update_block_view_definition(
                        &database,
                        &workspace_id,
                        &block_id,
                        definition,
                        metadata,
                    )
                    .await
                })
            },
        )
        .await
    }

    async fn query_block_view_results(
        &self,
        workspace_id: &str,
        definition: &BlockViewDefinition,
        limit: u32,
        offset: u32,
    ) -> StorageResult<BlockViewResults> {
        let workspace_id = workspace_id.to_owned();
        let definition = definition.clone();
        self.storage
            .with_storage_operation(move |database| {
                Box::pin(async move {
                    super::block_view_store::query_block_view_results(
                        &database,
                        &workspace_id,
                        &definition,
                        limit,
                        offset,
                    )
                    .await
                })
            })
            .await
            .map_err(StorageError::from)?
    }

    async fn compile_loom_wiki_projection(
        &self,
        workspace_id: &str,
        title: &str,
        block_ids: &[String],
    ) -> StorageResult<LoomWikiProjection> {
        super::wiki_store::compile_loom_wiki_projection(self, workspace_id, title, block_ids).await
    }

    async fn get_loom_wiki_projection(
        &self,
        workspace_id: &str,
        projection_id: &str,
    ) -> StorageResult<LoomWikiProjection> {
        super::wiki_store::get_loom_wiki_projection(&self.storage, workspace_id, projection_id)
            .await
    }

    async fn loom_wiki_projection_is_stale(
        &self,
        workspace_id: &str,
        projection_id: &str,
    ) -> StorageResult<bool> {
        super::wiki_store::loom_wiki_projection_is_stale(&self.storage, workspace_id, projection_id)
            .await
    }

    async fn regenerate_loom_wiki_projection(
        &self,
        workspace_id: &str,
        projection_id: &str,
    ) -> StorageResult<LoomWikiProjection> {
        super::wiki_store::regenerate_loom_wiki_projection(self, workspace_id, projection_id).await
    }

    async fn delete_loom_wiki_projection(
        &self,
        workspace_id: &str,
        projection_id: &str,
    ) -> StorageResult<()> {
        super::wiki_store::delete_loom_wiki_projection(&self.storage, workspace_id, projection_id)
            .await
    }

    async fn add_loom_wiki_overlay(
        &self,
        workspace_id: &str,
        projection_id: &str,
        annotation: &str,
        anchor: Option<&str>,
    ) -> StorageResult<LoomWikiOverlay> {
        super::wiki_store::add_loom_wiki_overlay(
            self,
            workspace_id,
            projection_id,
            annotation,
            anchor,
        )
        .await
    }

    async fn list_loom_wiki_overlays(
        &self,
        workspace_id: &str,
        projection_id: &str,
    ) -> StorageResult<Vec<LoomWikiOverlay>> {
        super::wiki_store::list_loom_wiki_overlays(&self.storage, workspace_id, projection_id).await
    }

    async fn delete_loom_wiki_overlay(
        &self,
        workspace_id: &str,
        overlay_id: &str,
    ) -> StorageResult<()> {
        super::wiki_store::delete_loom_wiki_overlay(self, workspace_id, overlay_id).await
    }

    async fn import_markdown_to_loom(
        &self,
        ctx: &WriteContext,
        workspace_id: &str,
        title: &str,
        markdown: &str,
    ) -> StorageResult<LoomMarkdownImport> {
        super::wiki_store::import_markdown_to_loom(self, ctx, workspace_id, title, markdown).await
    }

    async fn loom_block_breadcrumbs(
        &self,
        workspace_id: &str,
        block_id: &str,
    ) -> StorageResult<LoomBreadcrumbTrail> {
        super::wiki_store::loom_block_breadcrumbs(&self.storage, workspace_id, block_id).await
    }

    async fn append_kernel_events_atomic(
        &self,
        events: Vec<NewKernelEvent>,
    ) -> StorageResult<Vec<KernelEvent>> {
        super::event_ledger::append_atomic(&self.storage, events).await
    }

    async fn append_kernel_event_pair_atomic_with_causation(
        &self,
        first: NewKernelEvent,
        second: NewKernelEvent,
    ) -> StorageResult<Vec<KernelEvent>> {
        super::event_ledger::append_pair_atomic_with_causation(&self.storage, first, second).await
    }

    async fn promote_graph_fact_atomic(
        &self,
        requested: NewKernelEvent,
        accepted: NewKernelEvent,
        fact: knowledge_crdt::NewPromotedFact,
    ) -> StorageResult<knowledge_crdt::PromotedFactRow> {
        super::promotion_store::promote_graph_fact_atomic(&self.storage, requested, accepted, fact)
            .await
    }

    async fn list_kernel_events_for_session(
        &self,
        session_run_id: &str,
    ) -> StorageResult<Vec<KernelEvent>> {
        super::event_ledger::list_for_session(&self.storage, session_run_id).await
    }

    async fn list_kernel_events_for_aggregate(
        &self,
        aggregate_type: &str,
        aggregate_id: &str,
    ) -> StorageResult<Vec<KernelEvent>> {
        super::event_ledger::list_for_aggregate(&self.storage, aggregate_type, aggregate_id).await
    }

    async fn list_pending_native_editor_mirrors(
        &self,
        after_event_sequence: i64,
        limit: i64,
    ) -> StorageResult<Vec<KernelEvent>> {
        super::event_ledger::list_pending_native_editor_mirrors(
            &self.storage,
            after_event_sequence,
            limit,
        )
        .await
    }

    async fn append_kernel_crdt_update(
        &self,
        record: CrdtUpdateRecordV1,
        update_bytes: Vec<u8>,
    ) -> StorageResult<CrdtUpdateRecordV1> {
        super::kernel_crdt_store::append_update(&self.storage, record, update_bytes).await
    }

    async fn append_kernel_crdt_update_with_event(
        &self,
        record: CrdtUpdateRecordV1,
        update_bytes: Vec<u8>,
        event: NewKernelEvent,
    ) -> StorageResult<CrdtUpdateRecordV1> {
        super::kernel_crdt_store::append_update_with_event(
            &self.storage,
            record,
            update_bytes,
            event,
        )
        .await
    }

    async fn list_kernel_crdt_updates(
        &self,
        workspace_id: &str,
        document_id: &str,
        crdt_document_id: &str,
    ) -> StorageResult<Vec<CrdtUpdateRecordV1>> {
        super::kernel_crdt_store::list_updates(
            &self.storage,
            workspace_id,
            document_id,
            crdt_document_id,
        )
        .await
    }

    async fn head_kernel_crdt_update(
        &self,
        workspace_id: &str,
        document_id: &str,
        crdt_document_id: &str,
    ) -> StorageResult<Option<CrdtUpdateRecordV1>> {
        super::kernel_crdt_store::head_update(
            &self.storage,
            workspace_id,
            document_id,
            crdt_document_id,
        )
        .await
    }

    async fn find_kernel_crdt_update(
        &self,
        workspace_id: &str,
        document_id: &str,
        crdt_document_id: &str,
        update_id: &str,
    ) -> StorageResult<Option<CrdtUpdateRecordV1>> {
        super::kernel_crdt_store::find_update(
            &self.storage,
            workspace_id,
            document_id,
            crdt_document_id,
            update_id,
        )
        .await
    }

    async fn list_kernel_crdt_updates_after(
        &self,
        workspace_id: &str,
        document_id: &str,
        crdt_document_id: &str,
        since_update_seq: u64,
    ) -> StorageResult<Vec<(CrdtUpdateRecordV1, Vec<u8>)>> {
        super::kernel_crdt_store::list_updates_after(
            &self.storage,
            workspace_id,
            document_id,
            crdt_document_id,
            since_update_seq,
        )
        .await
    }

    async fn read_kernel_crdt_update_bytes(
        &self,
        update_bytes_ref: &str,
    ) -> StorageResult<Vec<u8>> {
        super::kernel_crdt_store::read_update_bytes(&self.storage, update_bytes_ref).await
    }

    async fn append_kernel_crdt_snapshot(
        &self,
        record: CrdtSnapshotRecordV1,
        snapshot_bytes: Vec<u8>,
    ) -> StorageResult<CrdtSnapshotRecordV1> {
        super::kernel_crdt_store::append_snapshot(&self.storage, record, snapshot_bytes).await
    }

    async fn list_kernel_crdt_snapshots(
        &self,
        workspace_id: &str,
        document_id: &str,
        crdt_document_id: &str,
    ) -> StorageResult<Vec<CrdtSnapshotRecordV1>> {
        super::kernel_crdt_store::list_snapshots(
            &self.storage,
            workspace_id,
            document_id,
            crdt_document_id,
        )
        .await
    }

    async fn read_kernel_crdt_snapshot_bytes(
        &self,
        snapshot_bytes_ref: &str,
    ) -> StorageResult<Vec<u8>> {
        super::kernel_crdt_store::read_snapshot_bytes(&self.storage, snapshot_bytes_ref).await
    }

    async fn enqueue_kernel_session_run(&self, session: SessionRun) -> StorageResult<SessionRun> {
        super::kernel_queue_store::enqueue(&self.storage, session).await
    }

    async fn enqueue_kernel_session_run_and_record_event(
        &self,
        session: SessionRun,
        causation_id: Option<String>,
        correlation_id: String,
    ) -> StorageResult<(SessionRun, KernelEvent)> {
        super::kernel_queue_store::enqueue_and_record_event(
            &self.storage,
            session,
            causation_id,
            correlation_id,
        )
        .await
    }

    async fn claim_kernel_session_run(
        &self,
        session_run_id: &str,
        claimed_by: &str,
        lease_seconds: i64,
    ) -> StorageResult<Option<KernelSessionLease>> {
        super::kernel_queue_store::claim(&self.storage, session_run_id, claimed_by, lease_seconds)
            .await
    }

    async fn claim_kernel_session_run_and_record_event(
        &self,
        session_run_id: &str,
        claimed_by: &str,
        lease_seconds: i64,
        causation_id: Option<String>,
        correlation_id: String,
    ) -> StorageResult<Option<(KernelSessionLease, KernelEvent)>> {
        super::kernel_queue_store::claim_and_record_event(
            &self.storage,
            session_run_id,
            claimed_by,
            lease_seconds,
            causation_id,
            correlation_id,
        )
        .await
    }

    async fn update_kernel_session_run_state(
        &self,
        session_run_id: &str,
        claim: Option<&KernelSessionLease>,
        state: SessionRunState,
    ) -> StorageResult<KernelSessionLease> {
        super::kernel_queue_store::update_state(&self.storage, session_run_id, claim, state).await
    }

    async fn update_kernel_session_run_state_and_record_event(
        &self,
        session_run_id: &str,
        claim: Option<&KernelSessionLease>,
        state: SessionRunState,
        causation_id: Option<String>,
        correlation_id: String,
    ) -> StorageResult<(KernelSessionLease, KernelEvent)> {
        super::kernel_queue_store::update_state_and_record_event(
            &self.storage,
            session_run_id,
            claim,
            state,
            causation_id,
            correlation_id,
        )
        .await
    }

    async fn update_ai_job_mcp_fields(
        &self,
        job_id: Uuid,
        update: AiJobMcpUpdate,
    ) -> StorageResult<()> {
        super::mcp_store::update_ai_job_mcp_fields(&self.storage, job_id, update).await
    }

    async fn get_ai_job_mcp_fields(&self, job_id: Uuid) -> StorageResult<AiJobMcpFields> {
        super::mcp_store::get_ai_job_mcp_fields(&self.storage, job_id).await
    }

    async fn find_ai_job_id_by_mcp_progress_token(
        &self,
        progress_token: &str,
    ) -> StorageResult<Option<Uuid>> {
        super::mcp_store::find_ai_job_id_by_mcp_progress_token(&self.storage, progress_token).await
    }

    async fn create_workflow_run(
        &self,
        job_id: Uuid,
        status: JobState,
        last_heartbeat: Option<DateTime<Utc>>,
    ) -> StorageResult<WorkflowRun> {
        super::workflow_store::create_workflow_run(&self.storage, job_id, status, last_heartbeat)
            .await
    }

    async fn update_workflow_run_status(
        &self,
        run_id: Uuid,
        status: JobState,
        error_message: Option<String>,
    ) -> StorageResult<WorkflowRun> {
        super::workflow_store::update_workflow_run_status(
            &self.storage,
            run_id,
            status,
            error_message,
        )
        .await
    }

    async fn heartbeat_workflow(&self, run_id: Uuid, at: DateTime<Utc>) -> StorageResult<()> {
        super::workflow_store::heartbeat_workflow(&self.storage, run_id, at).await
    }

    async fn create_workflow_node_execution(
        &self,
        exec: NewNodeExecution,
    ) -> StorageResult<WorkflowNodeExecution> {
        super::workflow_store::create_node_execution(&self.storage, exec).await
    }

    async fn update_workflow_node_execution_status(
        &self,
        exec_id: Uuid,
        status: JobState,
        output: Option<Value>,
        error_message: Option<String>,
    ) -> StorageResult<WorkflowNodeExecution> {
        super::workflow_store::update_node_execution_status(
            &self.storage,
            exec_id,
            status,
            output,
            error_message,
        )
        .await
    }

    async fn list_workflow_node_executions(
        &self,
        run_id: Uuid,
    ) -> StorageResult<Vec<WorkflowNodeExecution>> {
        super::workflow_store::list_node_executions(&self.storage, run_id).await
    }

    async fn find_stalled_workflows(&self, threshold_secs: u64) -> StorageResult<Vec<WorkflowRun>> {
        super::workflow_store::find_stalled_workflows(&self.storage, threshold_secs).await
    }

    async fn create_governance_check_run(
        &self,
        ctx: &WriteContext,
        run: NewGovernanceCheckRun,
    ) -> StorageResult<GovernanceCheckRun> {
        let run_id = Uuid::now_v7();
        let metadata = self.mutation_metadata(ctx, &run_id.to_string()).await?;
        super::governance_check_store::create_governance_check_run(
            &self.storage,
            run_id,
            run,
            metadata,
        )
        .await
    }

    async fn list_governance_check_runs(
        &self,
        session_id: Uuid,
    ) -> StorageResult<Vec<GovernanceCheckRun>> {
        super::governance_check_store::list_governance_check_runs(&self.storage, session_id).await
    }

    async fn validate_write_with_guard(
        &self,
        ctx: &WriteContext,
        resource_id: &str,
    ) -> StorageResult<MutationMetadata> {
        self.storage
            .inner
            .guard
            .validate_write(ctx, resource_id)
            .await
            .map_err(StorageError::from)
    }

    async fn prune_ai_jobs(
        &self,
        cutoff: DateTime<Utc>,
        min_versions: u32,
        dry_run: bool,
    ) -> StorageResult<PruneReport> {
        super::ai_job_store::prune(&self.storage, cutoff, min_versions, dry_run).await
    }

    async fn run_migrations(&self) -> StorageResult<()> {
        super::bootstrap_production_schemas(&self.storage)
            .await
            .map(|_| ())
            .map_err(|error| StorageError::Migration(error.to_string()))
    }

    async fn migration_version(&self) -> StorageResult<i64> {
        Ok(super::SCHEMA_REVISION)
    }

    async fn execute_locus_operation(
        &self,
        op: crate::workflows::locus::types::LocusOperation,
    ) -> StorageResult<serde_json::Value> {
        super::locus_store::execute_locus_operation(self, op).await
    }

    async fn locus_task_board_update_work_packet(
        &self,
        expected_version: i64,
        status: &str,
        task_board_status: &str,
        updated_at: &str,
        metadata: &str,
        wp_id: &str,
    ) -> StorageResult<()> {
        super::locus_store::locus_task_board_update_work_packet(
            &self.storage,
            expected_version,
            status,
            task_board_status,
            updated_at,
            metadata,
            wp_id,
        )
        .await
    }

    async fn structured_collab_work_packet_row(
        &self,
        wp_id: &str,
    ) -> StorageResult<Option<StructuredCollabWorkPacketRow>> {
        super::structured_collab_store::work_packet_row(&self.storage, wp_id).await
    }

    async fn structured_collab_work_packet_rows(
        &self,
    ) -> StorageResult<Vec<StructuredCollabWorkPacketRow>> {
        super::structured_collab_store::work_packet_rows(&self.storage).await
    }

    async fn structured_collab_micro_task_status_rows(
        &self,
        wp_id: &str,
    ) -> StorageResult<Vec<(String, String)>> {
        super::structured_collab_store::micro_task_status_rows(&self.storage, wp_id).await
    }

    async fn structured_collab_micro_task_metadata(
        &self,
        wp_id: &str,
        mt_id: &str,
    ) -> StorageResult<Option<String>> {
        super::structured_collab_store::micro_task_metadata(&self.storage, wp_id, mt_id).await
    }

    async fn structured_collab_micro_task_rows(
        &self,
        wp_id: &str,
    ) -> StorageResult<Vec<(String, String)>> {
        super::structured_collab_store::micro_task_rows(&self.storage, wp_id).await
    }

    #[cfg(any(test, feature = "surreal-test-support"))]
    async fn test_overwrite_loom_block_metrics(
        &self,
        workspace_id: &str,
        block_id: &str,
        mention_count: i64,
        tag_count: i64,
        backlink_count: i64,
    ) -> StorageResult<()> {
        super::loom_store::test_overwrite_loom_block_metrics(
            &self.storage,
            workspace_id,
            block_id,
            mention_count,
            tag_count,
            backlink_count,
        )
        .await
    }

    #[cfg(any(test, feature = "surreal-test-support"))]
    async fn test_zero_workspace_loom_metrics(&self, workspace_id: &str) -> StorageResult<()> {
        super::loom_store::test_zero_workspace_loom_metrics(&self.storage, workspace_id).await
    }

    #[cfg(any(test, feature = "test-utils", feature = "surreal-test-support"))]
    async fn test_insert_loom_traversal_perf_fixture(
        &self,
        workspace_id: &str,
        total_blocks: usize,
    ) -> StorageResult<String> {
        super::loom_store::test_insert_loom_traversal_perf_fixture(
            &self.storage,
            workspace_id,
            total_blocks,
        )
        .await
    }

    #[cfg(any(test, feature = "surreal-test-support"))]
    async fn test_update_ai_job_metadata(
        &self,
        job_id: Uuid,
        status: &str,
        created_at: DateTime<Utc>,
        is_pinned: bool,
    ) -> StorageResult<()> {
        super::mcp_store::test_update_ai_job_metadata(
            &self.storage,
            job_id,
            status,
            created_at,
            is_pinned,
        )
        .await
    }

    #[cfg(any(test, feature = "surreal-test-support"))]
    async fn test_fetch_mutation_traceability_row(
        &self,
        table: &str,
        id: &str,
    ) -> StorageResult<MutationTraceabilityRow> {
        super::mcp_store::test_fetch_mutation_traceability_row(&self.storage, table, id).await
    }
}

#[cfg(test)]
mod not_implemented_surface {
    /// Number of `Database` methods on [`super::SurrealDatabase`] that still
    /// resolve to the trait's `NotImplemented` contract instead of a real
    /// SurrealDB implementation.
    ///
    /// This number MUST fall to zero before the SurrealDB port can be called
    /// complete. It is asserted mechanically so a port wave cannot quietly
    /// leave a surface unimplemented, and so raising it is always a deliberate,
    /// reviewable edit rather than an accident.
    const DECLARED_NOT_IMPLEMENTED: usize = 0;

    fn async_method_name(fragment: &str) -> Option<&str> {
        let signature = fragment.trim_start();
        let end = signature.find('(')?;
        let name = signature[..end].trim();
        (!name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
        .then_some(name)
    }

    fn method_names(source: &str) -> std::collections::BTreeSet<&str> {
        source
            .lines()
            .filter_map(|line| {
                let signature = line.trim_start();
                signature
                    .strip_prefix("async fn ")
                    .or_else(|| signature.strip_prefix("fn "))
                    .and_then(async_method_name)
            })
            .collect()
    }

    #[test]
    fn not_implemented_surface_is_declared() {
        // Normalized: a Windows checkout (core.autocrlf) has CRLF, the markers below are LF.
        let module_source = include_str!("../mod.rs").replace("\r\n", "\n");
        let trait_start = module_source
            .find("pub trait Database: Send + Sync {")
            .expect("Database trait declaration must remain discoverable");
        let trait_end = module_source[trait_start..]
            .find("\n}\n\nimpl<T> StorageCapabilityStore")
            .map(|offset| trait_start + offset)
            .expect("Database trait end marker must remain discoverable");
        let trait_source = &module_source[trait_start..trait_end];
        let trait_methods = method_names(trait_source);
        assert_eq!(
            trait_methods.len(),
            // Re-audited (MT-172 batch-02): +3 trait methods (local_execution_authority_snapshot,
            // preference_set_expected, preference_reset_expected), and +1
            // (append_kernel_crdt_update_with_event), all overridden below.
            // MT-172 speed-1: +3 (head_kernel_crdt_update, find_kernel_crdt_update,
            // list_kernel_crdt_updates_after), all overridden below.
            211,
            "Database method count changed; re-audit the exact Surreal override surface"
        );

        let module_impl_source = include_str!("database.rs").replace("\r\n", "\n");
        let impl_start = module_impl_source
            .find("impl Database for SurrealDatabase {")
            .expect("SurrealDatabase impl declaration must remain discoverable");
        let impl_end = module_impl_source[impl_start..]
            .find("\n}\n\n#[cfg(test)]\nmod not_implemented_surface")
            .map(|offset| impl_start + offset + 2)
            .expect("SurrealDatabase impl end marker must remain discoverable");
        let implemented = method_names(&module_impl_source[impl_start..impl_end]);
        assert_eq!(
            implemented.len(),
            209,
            "the exact `impl Database for SurrealDatabase` override count changed"
        );

        let inherited_methods = trait_methods
            .difference(&implemented)
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(
            inherited_methods,
            vec!["loom_authority_backend", "update_model_session_state"],
            "only the two audited working Database defaults may remain inherited"
        );

        let needle = concat!("StorageError::", "NotImplemented(");
        let inherited = trait_source
            .split("async fn ")
            .skip(1)
            .filter_map(|fragment| {
                let name = async_method_name(fragment)?;
                fragment.contains(needle).then_some(name)
            })
            .filter(|name| !implemented.contains(name))
            .collect::<Vec<_>>();
        let actual = inherited.len();
        assert_eq!(
            actual, DECLARED_NOT_IMPLEMENTED,
            "the un-ported SurrealDB surface changed: {actual} inherited Database methods still return NotImplemented but {DECLARED_NOT_IMPLEMENTED} were declared; inherited={inherited:?}. Update DECLARED_NOT_IMPLEMENTED in the same change that ports or adds a method so the remaining surface stays visible."
        );
    }
}
