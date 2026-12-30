use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue};
use uuid::Uuid;

use super::keyed_lock::KeyedLockRegistry;
use super::retry::Replay;
use super::{SurrealDataContext, SurrealDatabase, SurrealStorage, SurrealStorageError};
use crate::storage::fems_memory::{workspace_write_anchor, WorkspaceWriteAnchor};
use crate::storage::{NewWorkspace, StorageError, StorageResult, Workspace, WriteContext};

const WORKSPACES_TABLE: &str = "workspaces";

// MT-172: the tiers go before the workspace. Two pictures with the same thumbnail share one derived asset. In the cascade
// that asset can go before the second picture. The engine then updates the tier, which checks that the workspace exists;
// its row is already gone, and the whole delete fails.
macro_rules! workspace_delete_body { () => { r#"UPSERT type::record('fems_workspace_write_anchors', $anchor.key) SET anchor_key = $anchor.key, workspace_key = $anchor.key, claim_nonce = $anchor.nonce, updated_at = time::now() RETURN NONE;
DELETE type::record('fems_workspace_write_anchors', $anchor.key) RETURN NONE;
DELETE kernel_crdt_updates WHERE workspace_id = record::id($workspace);
DELETE atelier_intake_item_loom_projection WHERE workspace_id = $workspace;
DELETE loom_canvas_visual_edges WHERE workspace_id = $workspace;
DELETE loom_canvas_placements WHERE workspace_id = $workspace;
DELETE loom_canvas_boards WHERE workspace_id = $workspace;
DELETE loom_edges WHERE workspace_id = $workspace;
DELETE loom_block_search_index WHERE workspace_id = $workspace;
DELETE loom_block_view_fr_outbox WHERE workspace_id = $workspace;
DELETE loom_blocks WHERE workspace_id = $workspace;
DELETE media_asset_tiers WHERE workspace_id = $workspace;
DELETE $workspace RETURN BEFORE;"# }; }
const WORKSPACE_DELETE_BODY: &str = workspace_delete_body!();
const WORKSPACE_DELETE_TRANSACTION: &str = concat!(
    "BEGIN TRANSACTION; ",
    workspace_delete_body!(),
    " COMMIT TRANSACTION;"
);

/// Check the physical cascade graph before the trusted delete, including incoming
/// references from another workspace. Unknown source families remain fail-closed.
#[cfg(test)]
fn workspace_cascade_guards() -> Result<String, SurrealStorageError> {
    use std::collections::{BTreeMap, BTreeSet};
    let edges = super::schema::workspace_cascade_edges()
        .map_err(|error| SurrealStorageError::TransactionWorker(error))?;
    let mut reachable = BTreeSet::from(["workspaces".to_owned()]);
    loop {
        let before = reachable.len();
        for (parent, child, _) in &edges {
            if reachable.contains(parent) {
                reachable.insert(child.clone());
            }
        }
        if reachable.len() == before {
            break;
        }
    }
    let mut scopes = BTreeMap::from([("workspaces".to_owned(), "id = $workspace".to_owned())]);
    for (parent, child, field) in &edges {
        if parent == "workspaces" {
            scopes.insert(child.clone(), format!("{field} = $workspace"));
        }
    }
    // Resolve only acyclic provenance paths. Self-cycles already have direct workspace scope.
    loop {
        let before = scopes.len();
        for (parent, child, field) in &edges {
            if reachable.contains(child) && !scopes.contains_key(child) {
                if let Some(parent_scope) = scopes.get(parent) {
                    scopes.insert(
                        child.clone(),
                        format!("{field} IN (SELECT VALUE id FROM {parent} WHERE {parent_scope})"),
                    );
                }
            }
        }
        if scopes.len() == before {
            break;
        }
    }
    let supported = BTreeSet::from([
        "workspaces",
        "assets",
        "media_asset_tiers",
        "calendar_activity_spans",
        "calendar_events",
        "calendar_sources",
        "canvases",
        "canvas_nodes",
        "canvas_edges",
        "knowledge_debug_breakpoints",
        "knowledge_quick_switcher_recents",
        "knowledge_wiki_projections",
        "loom_ai_suggestions",
        "loom_canvas_boards",
        "loom_canvas_placements",
        "loom_canvas_visual_edges",
        "loom_collections",
        "loom_collection_members",
        "loom_folders",
        "loom_folder_members",
        "loom_wiki_overlays",
        "stage_capture_artifacts",
        "knowledge_rich_documents",
        "knowledge_rich_document_versions",
        "knowledge_rich_document_drafts",
        "knowledge_document_embeds",
        "knowledge_editor_code_nodes",
        "knowledge_rich_document_title_anchors",
        "knowledge_idempotency_keys",
        "knowledge_document_backlinks",
        "knowledge_workbench_layout_states",
        "knowledge_workspace_settings_states",
        "knowledge_workspace_search_bookmark_states",
        "loom_blocks",
        "loom_edges",
        "loom_block_search_index",
        "loom_block_view_fr_outbox",
        // MT-172: an own bridge row goes with its block. A row of another workspace refuses the delete: each of its three
        // cascade references (block_id, workspace_id, entity_id) has its own line below, and the lines run inside a table
        // rule, where the engine reads every row and not only the rows that the select rule shows.
        "loom_block_knowledge_bridge",
        "knowledge_sources",
        "knowledge_source_roots",
        "knowledge_index_runs",
        "knowledge_ingestion_root_policies",
        "knowledge_ingestion_policy_decisions",
        "knowledge_ingestion_receipts",
        "knowledge_ingestion_spans",
        "knowledge_ingestion_repair_queue",
        "knowledge_code_repair_queue",
        "knowledge_spans",
        "knowledge_entities",
        "knowledge_entity_spans",
        "knowledge_edges",
        "knowledge_edge_spans",
        "knowledge_code_files",
        "fems_memory_packs",
        "fems_memory_proposals",
        "fems_memory_items",
        "fems_memory_commit_reports",
        "fems_memory_commit_fr_outbox",
        "fems_memory_lifecycle_fr_outbox",
    ]);
    let mut sql = String::new();
    for table in &reachable {
        let scope = scopes.get(table).ok_or_else(|| {
            SurrealStorageError::TransactionWorker("unresolved cascade provenance".to_owned())
        })?;
        // MT-172: the traces that the search wrote go with the workspace; every other trace refuses the delete.
        let scope = if table == "knowledge_retrieval_traces" {
            format!("{scope} AND (trace_receipt_event_id.source_component = 'loom_search::surreal_search' AND trace_receipt_event_id.workspace_id = $external AND owner_account_id = record::id($account) AND access_space_id = record::id($space)) != true")
        } else {
            scope.clone()
        };
        if !supported.contains(table.as_str()) {
            sql.push_str(&format!("IF array::len(SELECT id FROM {table} WHERE {scope}) > 0 {{ THROW 'HSK-403-PROTECTED-RESOURCE'; }};\n"));
        }
    }
    for (parent, child, field) in &edges {
        if !reachable.contains(parent) {
            continue;
        }
        let parent_scope = &scopes[parent];
        let child_scope = &scopes[child];
        sql.push_str(&format!("IF array::len(SELECT id FROM {child} WHERE {field} IN (SELECT VALUE id FROM {parent} WHERE {parent_scope}) AND ({child_scope}) != true) > 0 {{ THROW 'HSK-403-PROTECTED-RESOURCE'; }};\n"));
    }
    // MT-172: the schema binds the rows of each loop first; $workspace_delete_rows_1 and _2 belong to other loops.
    for ((table, kind, external), number) in [
        (
            "knowledge_sources",
            "knowledge_source",
            "record::id($source.id)",
        ),
        (
            "knowledge_code_files",
            "knowledge_code_file",
            "record::id($source.id)",
        ),
        ("fems_memory_packs", "memory_pack", "$external"),
        ("fems_memory_proposals", "memory_proposal", "$external"),
        ("fems_memory_items", "memory_item", "$external"),
        (
            "fems_memory_commit_reports",
            "memory_commit_report",
            "$external",
        ),
    ]
    .into_iter()
    .zip(3..)
    {
        sql.push_str(&format!("LET $workspace_delete_rows_{number} = SELECT id FROM {table} WHERE workspace_id = $workspace;\nFOR $source IN $workspace_delete_rows_{number} {{ IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = '{kind}' AND external_resource_id = {external} AND lifecycle_state = 'active') != 1 {{ THROW 'HSK-403-PROTECTED-RESOURCE'; }}; }};\n"));
    }
    Ok(sql)
}

/// MT-152 race-proof pause point between a read-decide step and its transaction; a no-op
/// outside `race_test_support::with_pause_after_decision`. Called with `first_attempt` so
/// only the FIRST attempt of a retried mutation parks on the two-party barrier: a retried
/// attempt (the loser of the engine-level collision the proof provokes) must not wait for a
/// second party that has already left.
async fn pause_after_decision(first_attempt: bool) {
    #[cfg(any(test, feature = "surreal-test-support"))]
    if first_attempt {
        super::keyed_lock::race_test_support::pause_after_decision().await;
    }
    #[cfg(not(any(test, feature = "surreal-test-support")))]
    let _ = first_attempt;
}

#[derive(SurrealValue)]
struct WorkspaceCreate {
    name: String,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
}

#[derive(Debug, SurrealValue)]
struct WorkspaceRecord {
    id: RecordId,
    name: String,
    created_at: Datetime,
    updated_at: Datetime,
}

#[derive(SurrealValue)]
struct WorkspaceDeleteBinding {
    workspace: RecordId,
    anchor: WorkspaceWriteAnchor,
}

impl TryFrom<WorkspaceRecord> for Workspace {
    type Error = SurrealStorageError;

    fn try_from(record: WorkspaceRecord) -> Result<Self, Self::Error> {
        if record.id.table.as_str() != WORKSPACES_TABLE {
            return Err(SurrealStorageError::InvalidWorkspaceRecord {
                reason: "record id belongs to a different table",
            });
        }
        let RecordIdKey::String(id) = record.id.key else {
            return Err(SurrealStorageError::InvalidWorkspaceRecord {
                reason: "record id is not a string key",
            });
        };

        Ok(Self {
            id,
            name: record.name,
            created_at: record.created_at.into_inner(),
            updated_at: record.updated_at.into_inner(),
        })
    }
}

impl SurrealDataContext<'_> {
    async fn create_workspace_record(
        &self,
        id: &str,
        content: WorkspaceCreate,
    ) -> Result<Workspace, SurrealStorageError> {
        let created: Option<WorkspaceRecord> = self
            .client
            .create((WORKSPACES_TABLE, id))
            .content(content)
            .await?;
        created
            .ok_or(SurrealStorageError::InvalidWorkspaceRecord {
                reason: "CREATE returned no record",
            })?
            .try_into()
    }

    async fn get_workspace_record(
        &self,
        id: &str,
    ) -> Result<Option<Workspace>, SurrealStorageError> {
        let record: Option<WorkspaceRecord> = self.client.select((WORKSPACES_TABLE, id)).await?;
        record.map(TryInto::try_into).transpose()
    }

    async fn list_workspace_records(&self) -> Result<Vec<Workspace>, SurrealStorageError> {
        let records: Vec<WorkspaceRecord> = self.client.select(WORKSPACES_TABLE).await?;
        // Named explicitly: with only `Vec<_>` the element type is not pinned
        // until the `Ok(workspaces)` at the end, so the `sort_by` closure below
        // has nothing to resolve `left`/`right` against and inference fails.
        let mut workspaces = records
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<Workspace>, SurrealStorageError>>()?;
        workspaces.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(workspaces)
    }

    async fn delete_workspace_record(&self, id: &str) -> Result<bool, SurrealStorageError> {
        // A workspace owns Loom blocks through ON DELETE CASCADE, while placements and Atelier
        // projections deliberately REJECT deletion of a referenced block. Remove those dependants,
        // then the high-cardinality CASCADE dependants before the blocks. Letting each block discover
        // and cascade its edges and search projection makes large workspace teardown effectively
        // quadratic. The final workspace delete can then cascade the remaining workspace-owned rows
        // atomically.
        //
        // MT-152 I-152-4 (D-146-1 database-side guard): the transaction first UPSERTs and then
        // DELETEs this workspace's `fems_workspace_write_anchors` row, so that key is in its
        // write set whether or not the row existed. Every FEMS transaction that creates a row
        // referencing the workspace UPSERTs the same key, so an overlapping FEMS insert and this
        // delete collide at commit (the pinned engine validates written keys only); the loser's
        // bounded retry re-reads - the insert fails closed on `record::exists`, this delete's
        // cascade now sees the committed row. The removed FEMS process-global mutex used to order the two.
        super::authority_mutation_submitted();
        let deleted = self
            .query_values_at::<WorkspaceRecord, _>(
                WORKSPACE_DELETE_TRANSACTION,
                WorkspaceDeleteBinding {
                    workspace: RecordId::new(WORKSPACES_TABLE, id.to_owned()),
                    anchor: workspace_write_anchor(id),
                },
                // The final `DELETE $workspace RETURN BEFORE` result. `take(index)` counts
                // `BEGIN TRANSACTION` as statement 0 (as fems_memory PROPOSAL_INSERT_TRANSACTION and
                // governance_check_store's index 3 do) and the body is one statement per line, so
                // the last body statement is index `lines().count()`. Derived so an added cascade
                // line (456dc63a, 7e73eb03) cannot shift it onto `DELETE loom_blocks` and turn every
                // trusted delete into NotFound("workspace").
                WORKSPACE_DELETE_BODY.lines().count(),
            )
            .await.map_err(|error| match error {
                SurrealStorageError::Database(error) =>
                    SurrealStorageError::Database(super::authority_mutation_error(error)),
                other => other,
            })?;
        Ok(!deleted.is_empty())
    }
}

#[derive(Clone, SurrealValue)]
struct MemorySurfaceBinding {
    kind: String,
    resource: RecordId,
    grant: RecordId,
}

impl SurrealStorage {
    pub async fn create_account_workspace(
        &self,
        context: &super::local_accounts::LocalSessionContext,
        scope: &super::resource_authority::RecordUserScope,
        workspace: NewWorkspace,
    ) -> Result<Workspace, super::resource_authority::ResourceAuthorityError> {
        self.begin_account_workspace_creation(context, scope, workspace).await?.workspace().await
    }

    /// Like `create_account_workspace`, for a request that names the kind of its author and, for an AI, the job and
    /// the workflow. The caller has checked these. The actor id is always the one of the login.
    pub(crate) async fn create_account_workspace_by(
        &self,
        context: &super::local_accounts::LocalSessionContext,
        scope: &super::resource_authority::RecordUserScope,
        workspace: NewWorkspace,
        author: &WriteContext,
    ) -> Result<Workspace, super::resource_authority::ResourceAuthorityError> {
        self.begin_workspace_original(context, scope, workspace, author, None).await?.workspace().await
    }

    pub(crate) async fn delete_account_workspace(
        &self,
        scope: &super::resource_authority::RecordUserScope,
        workspace_id: &str,
    ) -> Result<(), super::resource_authority::ResourceAuthorityError> {
        let scope = scope.clone();
        let workspace_id = workspace_id.to_owned();
        let reconciliation = (account_workspace_delete_key(&scope, &workspace_id),
            account_workspace_delete_reread(scope.clone(), workspace_id.clone()));
        let phases = super::loom_store::WorkspaceTiming::new();
        let timing = phases.start("delete_total");
        let result = self
            .with_owned_authority_mutation_reconciled(
                move |storage| async move {
                    storage
                        .delete_account_workspace_unfenced(&scope, &workspace_id, phases)
                        .await
                },
                Some(reconciliation),
            )
            .await;
        timing.finish(match result {
            Ok(inner) => inner,
            Err(error) => Err(error.into()),
        })
    }

    async fn delete_account_workspace_unfenced(
        &self,
        scope: &super::resource_authority::RecordUserScope,
        workspace_id: &str,
        phases: super::loom_store::WorkspaceTiming,
    ) -> Result<(), super::resource_authority::ResourceAuthorityError> {
        use super::resource_authority::{ResourceAction, ResourceAuthorityError};
        if scope.action != ResourceAction::Delete
            || scope.capability_id != "fs.write"
            || scope.workspace_id.as_deref() != Some(workspace_id)
        {
            return Err(ResourceAuthorityError::InvalidInput(
                "workspace delete scope mismatch",
            ));
        }
        let context = self
            .authenticate_local_session(
                &scope.session_token,
                scope.channel_binding_hash.as_deref().ok_or(
                    ResourceAuthorityError::InvalidInput("channel binding missing"),
                )?,
            )
            .await?;
        if context.session_id != scope.session_id {
            return Err(ResourceAuthorityError::InvalidInput(
                "workspace delete session mismatch",
            ));
        }
        let account = RecordId::new("local_accounts", context.identity.account_id);
        let principal = RecordId::new("principals", context.identity.principal_id);
        let space = RecordId::new("access_spaces", context.identity.access_space_id);
        let session = RecordId::new("authenticated_sessions", context.session_id);
        let resource = RecordId::new("protected_resources", scope.resource_id.clone());
        let workspace = RecordId::new("workspaces", workspace_id.to_owned());
        let external = workspace_id.to_owned();
        let grant = RecordId::new(
            "resource_grants",
            scope
                .grant_id
                .clone()
                .ok_or(ResourceAuthorityError::InvalidInput(
                    "workspace delete grant missing",
                ))?,
        );
        // MT-154 AC-154-6(b): keep the fems_workspace_write_anchors race guard (the anchor UPSERT puts
        // the workspace key in this transaction's write set so a concurrent FEMS write conflicts)
        // instead of slicing it off by line count; each record-user write here is silent-deny checked.
        let anchor = workspace_write_anchor(workspace_id);
        let delete_body = WORKSPACE_DELETE_BODY
            .replacen(
                "UPSERT type::record('fems_workspace_write_anchors', $anchor.key)",
                "IF array::len(UPSERT type::record('fems_workspace_write_anchors', $anchor.key)",
                1,
            )
            .replacen(
                "updated_at = time::now() RETURN NONE;\nDELETE type::record('fems_workspace_write_anchors', $anchor.key) RETURN NONE;",
                "updated_at = time::now() RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };\nIF array::len(DELETE type::record('fems_workspace_write_anchors', $anchor.key) RETURN BEFORE) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };",
                1,
            )
            .replace("DELETE $workspace RETURN BEFORE;", "IF array::len(DELETE $workspace RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };");
        debug_assert!(
            delete_body
                .starts_with("IF array::len(UPSERT type::record('fems_workspace_write_anchors'")
                && delete_body.contains("RETURN BEFORE) != 1"),
            "workspace delete keeps the checked FEMS write-anchor race guard"
        );
        // A commit conflict with a concurrent writer of this workspace (for example a mounted
        // CRDT push) wrote nothing; replay it under the bounded MT-142 policy instead of
        // surfacing it as a protected-resource denial. As in `guarded_mutation`, one statement
        // timeout covers all attempts together: without a deadline the policy stops after 2 s of
        // wall clock, so a first attempt slower than that was never replayed.
        use super::retry::{classify_surreal_storage_error, retry, RetryContext, RetryError, RetryPolicy, SystemJitter, TokioClock};
        let deadline = std::time::Instant::now().checked_add(self.config().statement_timeout());
        let mut context = RetryContext::unbounded().with_cancel(self.cancellation_token());
        context.deadline = deadline;
        let jitter = SystemJitter::new();
        let attempts = retry(&RetryPolicy::CONTRACT, &context, Replay::idempotent(format!("workspace-delete:{workspace_id}")),
            &TokioClock, &jitter, classify_surreal_storage_error, |_attempt| {
        let (session, account, principal, space, resource, workspace, external, grant, anchor, delete_body) = (
            session.clone(), account.clone(), principal.clone(), space.clone(), resource.clone(),
            workspace.clone(), external.clone(), grant.clone(), anchor.clone(), delete_body.clone());
        self.with_record_user_scope(scope.clone(), self.with_data_operation(move |database| Box::pin(async move {
            let broker = database.client;
            let query = r#"
BEGIN TRANSACTION;
IF array::len(UPDATE $account_session SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $account SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $principal SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $space SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $resource SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $grant SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
LET $direct_children = (SELECT id, resource_kind, creator_grant_id, policy_version FROM protected_resources WHERE parent_resource_id = $resource);
LET $direct_child_ids = $direct_children.id;
LET $children = array::concat($direct_children, (SELECT id, resource_kind, policy_version FROM protected_resources WHERE parent_resource_id IN $direct_child_ids));
FOR $child IN $children {
    LET $child_action = IF $child.resource_kind = 'flight_recorder' { 'read' } ELSE { 'delete' };
    LET $child_capability = IF $child.resource_kind = 'flight_recorder' { 'fr.read' } ELSE { 'fs.write' };
    LET $child_id = $child.id;
    -- MT-172: a job makes no grant on the artifact that it stores. The signed-in user sees only the own grants here;
    -- fn::mt120_workspace_delete sees all of them and refuses the delete of the workspace if anybody has one.
    IF $child.resource_kind = 'artifact' AND $child_id IN $direct_child_ids AND $child.creator_grant_id = NONE
        AND array::len(SELECT VALUE id FROM resource_grants WHERE account_id = $account AND principal_id = $principal
            AND access_space_id = $space AND resource_id = $child_id) = 0 { CONTINUE; };
    LET $child_policy = $child.policy_version;
    IF !type::is_int($child_policy) OR $child_policy < 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
    LET $child_grant = (SELECT VALUE id FROM (SELECT * FROM resource_grants WHERE account_id = $account
        AND principal_id = $principal AND access_space_id = $space AND resource_id = $child_id)
        WHERE status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now())
        AND actions CONTAINS $child_action AND capability_ids CONTAINS $child_capability
        AND delegation_chain = $auth.delegation_chain AND $child_policy <= policy_version
        AND policy_version <= $auth.policy_version LIMIT 1)[0];
    IF $child_grant = NONE { THROW 'HSK-403-PROTECTED-RESOURCE'; };
    IF array::len(UPDATE $child_grant SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
    LET $child_resource = $child.id;
    IF array::len(UPDATE $child_resource SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN NULL) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
};
__WORKSPACE_DELETE_BODY__
COMMIT TRANSACTION;
"#.replace("__WORKSPACE_DELETE_BODY__", &delete_body);
            #[cfg(test)]
            let probe_external = external.clone();
            super::authority_mutation_submitted();
            let timing = phases.start("delete_broker_request");
            let response = broker.query(query)
                .bind(super::original_operation_bindings(surrealdb::types::Value::None))
                .bind(("account_session", session)).bind(("account", account)).bind(("principal", principal))
                .bind(("space", space)).bind(("resource", resource)).bind(("workspace", workspace)).bind(("external", external))
                .bind(("grant", grant)).bind(("anchor", anchor)).await;
            let mut result = timing.finish(response)?;
            let mut errors = result.take_errors().into_iter().collect::<Vec<_>>();
            errors.sort_by_key(|(statement_index, _)| *statement_index);
            if !errors.is_empty() {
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
                // Local operator diagnostic only; the API response stays the constant denial.
                tracing::warn!(
                    target: "handshake_core",
                    statement_index,
                    %error,
                    "workspace delete transaction failed"
                );
                // MT-154 diagnostic (IV): test builds print the failing statement so a union run
                // records it (owned_workspace_delete_cascades 403) without a focused rerun.
                #[cfg(test)]
                eprintln!(
                    "HSK_WORKSPACE_DELETE_TRANSACTION_FAILED statement_index={statement_index} error={error}"
                );
                // MT-157 C1-FDELETE (test builds only): statement 10 is the checked anchor DELETE.
                // The cascade test installs this diagnostic copy; evaluate it on this exact
                // record-user connection inside a SELECT permission predicate after rollback.
                // This observes restored state, not the failed transaction's intermediate state.
                // Other tests may not install the copy,
                // in which case the probe error is diagnostic only; retain the original error.
                #[cfg(test)]
                if statement_index == 10 || std::env::var_os("HSK_C1_FDELETE_PROBE").is_some() {
                    let verdict = match broker
                        .query("SELECT * FROM type::record('c1_workspace_delete_probe', $external);")
                        .bind(("external", probe_external))
                        .await
                    {
                        Ok(probe) => match probe.check() {
                            Err(probe_error) => format!("predicate marker/error: {probe_error}"),
                            Ok(_) => "inconclusive: predicate emitted no marker".to_owned(),
                        },
                        Err(probe_error) => format!("probe error: {probe_error}"),
                    };
                    eprintln!("C1_FDELETE_ROUTE_PROBE phase=after-rollback statement_index={statement_index} verdict={verdict}");
                }
                return Err(super::authority_mutation_error(error).into());
            }
            Ok(())
        })))
        });
        let timing = phases.start("delete_attempts");
        let result = match deadline {
            Some(deadline) => Self::with_operation_deadline(deadline, attempts).await,
            None => attempts.await,
        };
        timing.finish(result).map_err(|error| match error {
            RetryError::Terminal { error, .. } | RetryError::Exhausted { last: error, .. } => error,
            RetryError::Cancelled { .. } => SurrealStorageError::Closed,
        })?;
        super::authority_mutation_submitted();
        self.resource_access_lifecycle().invalidate_workspace(workspace_id)
            .map_err(|_| ResourceAuthorityError::InvalidInput("lifecycle authority unavailable"))?;
        super::authority_mutation_settled();
        Ok(())
    }

    pub async fn list_account_workspaces(
        &self,
        token: &str,
        channel_hash: &str,
    ) -> Result<Vec<Workspace>, super::resource_authority::ResourceAuthorityError> {
        use super::resource_authority::{
            AuthorizationRequest, ResourceAction, ResourceAuthorityError, ResourceKind,
            SigninParams, AUTHORITY_ACCESS_METHOD,
        };
        use sha2::{Digest, Sha256};
        use surrealdb::opt::auth::Record;
        let namespace = self.config().namespace().to_owned();
        let database = self.config().database().to_owned();
        let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
        let channel_binding_hash = Some(channel_hash.to_owned());
        let storage = self.clone();
        let candidates: Vec<Workspace> = self
            .with_lease(move |client| {
                Box::pin(async move {
                    let ordinary = client.clone();
                    ordinary
                        .signin(Record {
                            namespace,
                            database,
                            access: AUTHORITY_ACCESS_METHOD.to_owned(),
                            params: SigninParams {
                                token_hash,
                                channel_binding_hash,
                            }.checked(&storage)?,
                        })
                        .await?;
                    // Table RLS evaluates grants with permission-predicate visibility. A normal WHERE
                    // invocation instead sees protected_resources.external_resource_id as NONE.
                    let mut result = ordinary
                        .query("SELECT * FROM workspaces ORDER BY created_at, id;")
                        .await?
                        .check()?;
                    let rows: Vec<WorkspaceRecord> = result.take(0)?;
                    rows.into_iter().map(TryInto::try_into).collect()
                })
            })
            .await?;
        let mut visible = Vec::with_capacity(candidates.len());
        for workspace in candidates {
            // Table RLS also admits memory/fr readers; this route still requires fs.read.
            match self
                .authorize_protected_resource(AuthorizationRequest {
                    session_token: token.to_owned(),
                    channel_binding_hash: Some(channel_hash.to_owned()),
                    capability_id: "fs.read".to_owned(),
                    resource_kind: ResourceKind::Workspace,
                    external_resource_id: workspace.id.clone(),
                    action: ResourceAction::Read,
                })
                .await
            {
                Ok(_) => visible.push(workspace),
                Err(ResourceAuthorityError::Denied { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(visible)
    }

    pub async fn create_workspace(
        &self,
        ctx: &WriteContext,
        workspace: NewWorkspace,
    ) -> StorageResult<Workspace> {
        let id = Uuid::now_v7().to_string();
        let metadata = self
            .inner
            .guard
            .validate_write(ctx, &id)
            .await
            .map_err(StorageError::from)?;
        let content = WorkspaceCreate {
            name: workspace.name,
            last_job_id: metadata.job_id.map(|value| value.to_string()),
            last_workflow_id: metadata.workflow_id.map(|value| value.to_string()),
            last_actor_id: metadata.actor_id,
            edit_event_id: metadata.edit_event_id.to_string(),
            last_actor_kind: metadata.actor_kind.as_str().to_owned(),
        };
        self.with_data_operation(move |database| {
            Box::pin(async move { database.create_workspace_record(&id, content).await })
        })
        .await
        .map_err(map_storage_error)
    }

    pub async fn get_workspace(&self, id: &str) -> StorageResult<Option<Workspace>> {
        let id = id.to_owned();
        self.with_data_operation(move |database| {
            Box::pin(async move { database.get_workspace_record(&id).await })
        })
        .await
        .map_err(map_storage_error)
    }

    pub async fn list_workspaces(&self) -> StorageResult<Vec<Workspace>> {
        self.with_data_operation(|database| {
            Box::pin(async move { database.list_workspace_records().await })
        })
        .await
        .map_err(map_storage_error)
    }

    pub async fn delete_workspace(&self, ctx: &WriteContext, id: &str) -> StorageResult<()> {
        let ctx = ctx.clone();
        let id = id.to_owned();
        self.with_owned_authority_mutation(move |storage| async move {
            storage.delete_workspace_unfenced(&ctx, &id).await
        }).await.map_err(map_storage_error)?
    }

    async fn delete_workspace_unfenced(&self, ctx: &WriteContext, id: &str) -> StorageResult<()> {
        self.inner
            .guard
            .validate_write(ctx, id)
            .await
            .map_err(StorageError::from)?;
        // WP-KERNEL-012 MT-146 D-146-1. SurrealDB gives snapshot isolation with write-write
        // conflict detection only, so a proposal insert racing this delete writes disjoint keys
        // and nothing aborts: the insert's `record::exists` assert reads a stale snapshot that
        // still holds the workspace, while this delete's REFERENCE cascade is a snapshot-bound
        // scan that cannot see the insert's reference key. Both commit and the proposal outlives
        // its workspace. MT-146 ordered the two snapshots with the process-global FEMS mutation
        // lock; MT-152 I-152-4 replaced that with the `fems_workspace_write_anchors` key both
        // transactions write (see `delete_workspace_record`), so the race is decided at commit
        // for any two callers, in-process or not, and the loser converges through the bounded
        // MT-142 retry: this delete re-runs and cascades the committed insert, or the insert
        // re-runs and fails closed with NotFound. No keyed lock is taken (empty key set): a
        // workspace delete is a rare, heavy teardown and must not serialize ordinary writes.
        super::authority_mutation_submitted();
        let replay_key = format!("workspace-delete:{id}");
        let mut attempts = 0u32;
        let deleted =
            SurrealDatabase::with_lock_registry(self.clone(), KeyedLockRegistry::disabled())
                .guarded_mutation(Vec::new(), Replay::idempotent(replay_key), None, || {
                    let owned_id = id.to_owned();
                    attempts += 1;
                    let first_attempt = attempts == 1;
                    async move {
                        pause_after_decision(first_attempt).await;
                        self.with_data_operation(move |database| {
                            Box::pin(
                                async move { database.delete_workspace_record(&owned_id).await },
                            )
                        })
                        .await
                        .map_err(map_storage_error)
                    }
                })
                .await?;
        super::authority_mutation_submitted();
        self.resource_access_lifecycle().invalidate_workspace(id)
            .map_err(|_| map_storage_error(SurrealStorageError::ResourceAuthorityUnavailable))?;
        super::authority_mutation_settled();
        if !deleted {
            return Err(StorageError::NotFound("workspace"));
        }
        Ok(())
    }
}

/// DX-172-SETTLEMENT-RECONCILE-01: the exact authority tuple and target of an account workspace
/// delete. Only a retry with the identical tuple and target may reconcile its retained fence.
fn account_workspace_delete_key(
    scope: &super::resource_authority::RecordUserScope,
    workspace_id: &str,
) -> super::AuthorityMutationKey {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    for part in [
        "handshake.authority-mutation.workspace-delete.v1",
        workspace_id,
        scope.session_id.as_str(),
        scope.resource_id.as_str(),
        scope.grant_id.as_deref().unwrap_or(""),
        scope.workspace_id.as_deref().unwrap_or(""),
        scope.capability_id.as_str(),
        &format!("{:?}", scope.action),
        scope.channel_binding_hash.as_deref().unwrap_or(""),
        scope.session_token.as_str(),
    ] {
        digest.update(part.as_bytes());
        digest.update([0u8]);
    }
    format!("{:x}", digest.finalize())
}

/// DX-172-SETTLEMENT-RECONCILE-01: authenticated canonical reread of the delete's own target as
/// the same record user. The delete is one atomic transaction that removes the workspace row, so
/// the row still being readable proves no commit. An absent row is not proof of commit for a
/// record user (absence and denial read the same), so it keeps the fence.
fn account_workspace_delete_reread(
    scope: super::resource_authority::RecordUserScope,
    workspace_id: String,
) -> super::AuthorityMutationReconciler {
    std::sync::Arc::new(move |storage: SurrealStorage| {
        let (scope, workspace_id) = (scope.clone(), workspace_id.clone());
        Box::pin(async move {
            let workspace = RecordId::new("workspaces", workspace_id);
            let present: Vec<RecordId> = storage.clone().with_record_user_scope(scope, storage.with_data_operation(move |database| {
                Box::pin(async move {
                    let mut response = database.client.query("SELECT VALUE id FROM $workspace;")
                        .bind(("workspace", workspace)).await?;
                    Ok(response.take::<Vec<RecordId>>(0)?)
                })
            })).await?;
            match present.len() {
                1 => Ok(super::AuthorityMutationReread::NoCommit),
                _ => Err(SurrealStorageError::ResourceAuthorityUnavailable),
            }
        })
    })
}

fn map_storage_error(error: SurrealStorageError) -> StorageError {
    StorageError::Database(error.to_string())
}

#[cfg(test)]
mod cascade_guard_tests {
    #[test]
    fn workspace_cascade_graph_is_cycle_safe_and_checks_transitive_provenance() {
        let query = super::workspace_cascade_guards().expect("closed schema graph");
        assert!(query.contains("FROM loom_folders WHERE workspace_id IN"));
        assert!(query.contains("FROM knowledge_rich_document_drafts WHERE rich_document_id IN"));
        assert!(query.contains("FROM knowledge_code_files WHERE workspace_id = $workspace"));
        assert!(query.contains("FROM calendar_sources WHERE workspace_id IN"));
        assert!(query.contains("AND (workspace_id = $workspace) != true"));
        let privileged_checks = query.replace("THROW 'HSK-403-PROTECTED-RESOURCE'", "RETURN false");
        for guard in privileged_checks.lines() {
            assert!(
                include_str!("schema.surql")
                    .lines()
                    .any(|line| line == guard),
                "schema permission closure is missing declarative graph guard: {guard}"
            );
        }
    }
}



use std::sync::Arc;
use super::resource_authority::{CanonicalResourceLocator, RecordUserScope, ResourceAction, ResourceAuthorityError};

#[derive(Clone, SurrealValue)]
struct WorkspaceCreationBindings {
    account_session: RecordId,
    account: RecordId,
    principal: RecordId,
    space: RecordId,
    workspace: RecordId,
    external: String,
    name: String,
    actor: String,
    edit: String,
    resource: RecordId,
    fr: RecordId,
    workspace_grant: RecordId,
    fr_grant: RecordId,
    capabilities: Vec<String>,
    memory_surfaces: Vec<MemorySurfaceBinding>,
    operation_id: String,
    channel_hash: String,
    deadline: Datetime,
    first_owner_workspace_receipt_read: bool,
}
#[derive(Clone, PartialEq, Eq, SurrealValue)]
struct FirstOwnerWorkspaceReceipt {
    setup_operation_id: String,
    account: RecordId,
    operator_principal: RecordId,
    space: RecordId,
    setup_receipt: RecordId,
    setup_policy_version: i64,
    created_at: Datetime,
    first_workspace_operation_id: String,
    first_workspace: RecordId,
    first_workspace_resource: RecordId,
    first_workspace_grant: RecordId,
    first_workspace_session: RecordId,
    first_workspace_channel_hash: String,
    first_workspace_name: String,
    first_workspace_deadline: Datetime,
    first_workspace_policy_version: i64,
    first_workspace_receipt_nonce: i64,
    first_workspace_original: surrealdb::types::Object,
}
#[derive(Clone, PartialEq, Eq, SurrealValue)]
struct DiagnosticsLookup {
    request: RecordId,
    approval: RecordId,
    request_id: String,
    account_session: RecordId,
    account: RecordId,
    principal: RecordId,
    space: RecordId,
    policy_version: i64,
    capabilities: Vec<String>,
    token_hash: String,
    channel_hash: String,
    name: String,
}

#[derive(SurrealValue)]
struct DiagnosticsEligibility {
    setup_operation_id: String,
    account_epoch: i64,
    principal_epoch: i64,
    space_epoch: i64,
    session_expires_at: Datetime,
    bound: Option<Datetime>,
    reserved: bool,
}

#[derive(Clone, PartialEq, Eq, SurrealValue)]
struct DiagnosticsReservation {
    request_id: String,
    setup_operation_id: String,
    operation_id: String,
    account: RecordId,
    principal: RecordId,
    space: RecordId,
    account_session: RecordId,
    channel_hash: String,
    workspace: RecordId,
    resource: RecordId,
    grant: RecordId,
    name: String,
    policy_version: i64,
    account_epoch: i64,
    principal_epoch: i64,
    space_epoch: i64,
    created_at: Datetime,
    expires_at: Datetime,
    decision: RecordId,
    payload_hash: String,
}

struct WorkspaceDiagnostics {
    lookup: DiagnosticsLookup,
    reservation: DiagnosticsReservation,
    event: super::event_ledger::LedgerWrite,
}

#[derive(SurrealValue)]
struct DiagnosticsResult {
    operation_id: String,
    name: String,
    workspace_created_at: Datetime,
    workspace_updated_at: Datetime,
}

const DIAGNOSTICS_LOOKUP: &str = r#"
BEGIN TRANSACTION;
SELECT first_owner_diagnostics:primary.setup_operation_id AS setup_operation_id,
 account_revocation_epoch AS account_epoch, principal_revocation_epoch AS principal_epoch,
 space_revocation_epoch AS space_epoch, expires_at AS session_expires_at,
 fn::mt172_diagnostics_bound(id) AS bound, record::exists($request) AS reserved
 FROM authenticated_sessions
 WHERE id = $account_session AND account_id = $account AND principal_id = $principal
 AND access_space_id = $space AND token_hash = $token_hash
 AND channel_binding_hash != NONE AND channel_binding_hash = $channel_hash
 AND authentication_strength = 'credential_exchange' AND parent_session_id = NONE
 AND delegation_chain = [record::id($principal)] AND delegated_capabilities = $capabilities
 AND principal_id.delegated_capabilities = $capabilities AND policy_version = $policy_version
 AND account_id.policy_version = policy_version AND principal_id.policy_version = policy_version
 AND access_space_id.policy_version = policy_version AND fn::mt109_session_lineage_live(id)
 AND first_owner_diagnostics:primary.account = $account
 AND first_owner_diagnostics:primary.operator_principal = $principal
 AND first_owner_diagnostics:primary.space = $space
 AND first_owner_diagnostics:primary.policy_version = $policy_version
 AND fn::mt172_diagnostics_setup(first_owner_diagnostics:primary) LIMIT 2;
SELECT request.operation_id AS operation_id, request.name AS name,
 workspace_created_at, workspace_updated_at FROM $approval
 WHERE request = $request AND request.request_id = $request_id
 AND request.name = $name AND request.account = $account AND request.principal = $principal
 AND request.space = $space AND request.account_session = $account_session
 AND request.channel_hash = $channel_hash AND request.policy_version = $policy_version
 AND grant = request.grant AND decision = request.decision
 AND request.operation_id = record::id(request.workspace)
 AND request.workspace.created_at = workspace_created_at
 AND fn::mt172_diagnostics_receipt(request, grant, $account_session, $channel_hash);
SELECT request_id, setup_operation_id, operation_id, account, principal, space, account_session,
 channel_hash, workspace, resource, grant, name, policy_version, account_epoch, principal_epoch,
 space_epoch, created_at, expires_at, decision, payload_hash FROM $request;
COMMIT TRANSACTION;
"#;

const DIAGNOSTICS_RESERVE: &str = r#"
BEGIN TRANSACTION;
IF record::exists($original.workspace) OR record::exists($original.resource)
 OR record::exists($original.grant) OR record::exists($original.decision)
 OR record::exists($approval) OR $original.expires_at <= time::now()
 OR $original.account_session.token_hash != $token_hash
 OR $original.account_session.channel_binding_hash != $original.channel_hash
 OR fn::mt172_diagnostics_setup(first_owner_diagnostics:primary) != true
 OR fn::mt109_session_lineage_live($original.account_session) != true
 OR fn::mt172_diagnostics_bound($original.account_session) != $original.expires_at
 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len((CREATE $request CONTENT $original RETURN VALUE id)) != 1
 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
COMMIT TRANSACTION;
"#;

const DIAGNOSTICS_ISSUE: &str = r#"
IF $auth.id != $original.account_session OR $captured_channel = NONE
 OR string::len($captured_channel) != 64 OR $captured_channel != $original.channel_hash
 OR $auth.delegated_capabilities != $capabilities
 OR $auth.principal_id.delegated_capabilities != $capabilities
 OR $auth.delegation_chain != [record::id($original.principal)]
 OR fn::mt172_diagnostics_current($request) != true
 OR $original.expires_at <= time::now()
 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
INSERT INTO kernel_event_ledger $event;
IF array::len((CREATE $approval SET request = $request, grant = $original.grant,
 decision = $original.decision, workspace_created_at = $original.workspace.created_at,
 workspace_updated_at = $original.workspace.updated_at RETURN VALUE id)) != 1
 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len((CREATE $original.grant SET account_id = $original.account,
 principal_id = $original.principal, access_space_id = $original.space,
 resource_id = $original.resource, actions = ['read'], capability_ids = ['diagnostics.read'],
 delegation_chain = $auth.delegation_chain, status = 'active', grant_version = 1,
 policy_version = $original.policy_version, expires_at = $original.expires_at, revoked_at = NONE,
 created_at = $original.created_at, updated_at = $original.created_at RETURN VALUE id)) != 1
 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
LET $original_account = $original.account;
LET $original_principal = $original.principal;
LET $original_space = $original.space;
LET $original_resource = $original.resource;
LET $issued = SELECT VALUE id FROM resource_grants
 WHERE account_id = $original_account AND principal_id = $original_principal
 AND access_space_id = $original_space AND resource_id = $original_resource
 AND capability_ids CONTAINS 'diagnostics.read' AND actions CONTAINS 'read'
 AND status = 'active' AND revoked_at = NONE LIMIT 2;
IF $issued != [$original.grant] OR fn::mt172_diagnostics_approved($original.grant) != true
 OR $original.expires_at <= time::now()
 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
"#;

#[cfg(feature = "test-utils")]
#[derive(Clone, Copy)]
struct DiagnosticsWorkspaceProbe(bool);

#[cfg(feature = "test-utils")]
impl DiagnosticsWorkspaceProbe {
    fn new(name: &str) -> Self {
        Self(
            name == "diagnostics-owner-filter"
                && matches!(
                    std::env::var("HANDSHAKE_MT172_DIAGNOSTICS_PROBE").as_deref(),
                    Ok("1")
                ),
        )
    }

    fn mark(self, phase: &'static str, class: &'static str) {
        if self.0 {
            eprintln!("HSK_MT172_DIAGNOSTICS phase={phase} class={class}");
        }
    }

    fn kind(error: &surrealdb::Error) -> &'static str {
        use surrealdb::types::ValidationError;
        match error.validation_details() {
            Some(ValidationError::Parse) => "parse",
            Some(ValidationError::InvalidParameter { .. }) => "invalid_parameter",
            Some(ValidationError::InvalidContent { .. }) => "invalid_content",
            _ if error.is_serialization() => "serialization",
            _ if error.is_already_exists() => "already_exists",
            _ if error.is_not_found() => "not_found",
            _ if error.is_internal() => {
                first_owner_workspace_receipt_internal_family(error.message())
            }
            _ => first_owner_workspace_claim_error_kind(error),
        }
    }

    fn decoded<T>(self, phase: &'static str, result: &Result<T, surrealdb::Error>) {
        if self.0 {
            if let Err(error) = result {
                self.mark(phase, Self::kind(error));
            }
        }
    }

    fn inspect(
        self,
        phase: &'static str,
        result: Result<surrealdb::IndexedResults, surrealdb::Error>,
    ) -> Result<surrealdb::IndexedResults, surrealdb::Error> {
        if !self.0 {
            return result;
        }
        let mut response = result.inspect_err(|error| self.mark(phase, Self::kind(error)))?;
        // Untouched SDK 3.2 responses are indexed in insertion order. Preserve check()'s first error.
        let mut errors = response.take_errors().into_iter().collect::<Vec<_>>();
        errors.sort_unstable_by_key(|(index, _)| *index);
        for (index, error) in &errors {
            const SLOTS: [&str; 14] = [
                "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13",
            ];
            let slot = SLOTS.get(*index).copied().unwrap_or("other");
            let class = Self::kind(error);
            eprintln!("HSK_MT172_DIAGNOSTICS phase={phase} statement={slot} class={class}");
        }
        if let Some((_, error)) = errors.into_iter().next() {
            return Err(error);
        }
        Ok(response)
    }
}

impl SurrealStorage {
    fn retained_diagnostics_workspace(
        &self,
        request: &RecordId,
    ) -> Result<Option<Arc<FirstOwnerWorkspaceCreationOperation>>, ResourceAuthorityError> {
        let retained = self
            .inner
            .transaction_settlements
            .lock()
            .map_err(|_| workspace_creation_denied())?;
        Ok(retained.values().find_map(|entry| match entry {
            Some(super::AuthenticatedTransactionRetention::FirstOwnerWorkspace(owner))
                if owner
                    .original
                    .diagnostics
                    .as_ref()
                    .is_some_and(|intent| &intent.lookup.request == request) =>
            {
                Some(owner.clone())
            }
            _ => None,
        }))
    }

    async fn lookup_diagnostics_workspace(
        &self,
        lookup: DiagnosticsLookup,
        retained: Option<&WorkspaceDiagnostics>,
    ) -> Result<(DiagnosticsEligibility, Option<Workspace>), ResourceAuthorityError> {
        let namespace = self.config().namespace().to_owned();
        let database = self.config().database().to_owned();
        #[cfg(feature = "test-utils")]
        let probe = DiagnosticsWorkspaceProbe::new(&lookup.name);
        #[cfg(feature = "test-utils")]
        probe.mark(
            "lookup",
            if retained.is_some() {
                "reread"
            } else {
                "initial"
            },
        );
        let (eligible, receipts, reservations): (
            Vec<DiagnosticsEligibility>,
            Vec<DiagnosticsResult>,
            Vec<DiagnosticsReservation>,
        ) = self
            .with_lease(move |client| {
                Box::pin(async move {
                    let authority = client.clone();
                    authority.use_ns(namespace).use_db(database).await?;
                    let response = authority.query(DIAGNOSTICS_LOOKUP).bind(lookup).await;
                    #[cfg(feature = "test-utils")]
                    let response = probe.inspect("lookup", response);
                    let mut response = response?.check()?;
                    let eligible = response.take(1);
                    #[cfg(feature = "test-utils")]
                    probe.decoded("decode_eligibility", &eligible);
                    let eligible = eligible?;
                    let receipts = response.take(2);
                    #[cfg(feature = "test-utils")]
                    probe.decoded("decode_receipt", &receipts);
                    let receipts = receipts?;
                    let reservations = response.take(3);
                    #[cfg(feature = "test-utils")]
                    probe.decoded("decode_reservation", &reservations);
                    Ok((eligible, receipts, reservations?))
                })
            })
            .await?;
        #[cfg(feature = "test-utils")]
        if probe.0 {
            let class = match eligible.as_slice() {
                [] => "absent",
                [row] if row.bound.is_none() => "unbound",
                [row] if row.reserved => "reserved",
                [_] => "fresh",
                _ => "ambiguous",
            };
            probe.mark("eligibility", class);
        }
        let [eligible] = <[DiagnosticsEligibility; 1]>::try_from(eligible)
            .map_err(|_| workspace_creation_denied())?;
        let bound = eligible
            .bound
            .as_ref()
            .ok_or_else(workspace_creation_denied)?;
        if bound.clone().into_inner() > eligible.session_expires_at.clone().into_inner()
            || bound.clone().into_inner() <= chrono::Utc::now()
        {
            #[cfg(feature = "test-utils")]
            probe.mark("eligibility", "invalid_bound");
            return Err(workspace_creation_denied());
        }
        let workspace = match (receipts.as_slice(), reservations.as_slice()) {
            ([], []) if !eligible.reserved && retained.is_none() => None,
            ([row], [reservation]) if eligible.reserved => {
                if retained.is_some_and(|original| &original.reservation != reservation)
                    || reservation.operation_id != row.operation_id
                    || reservation.setup_operation_id != eligible.setup_operation_id
                    || reservation.account_epoch != eligible.account_epoch
                    || reservation.principal_epoch != eligible.principal_epoch
                    || reservation.space_epoch != eligible.space_epoch
                    || reservation.expires_at.clone().into_inner() > bound.clone().into_inner()
                    || reservation.expires_at.clone().into_inner() <= chrono::Utc::now()
                {
                    #[cfg(feature = "test-utils")]
                    probe.mark("receipt", "mismatch");
                    return Err(workspace_creation_denied());
                }
                Some(Workspace {
                    id: row.operation_id.clone(),
                    name: row.name.clone(),
                    created_at: row.workspace_created_at.clone().into_inner(),
                    updated_at: row.workspace_updated_at.clone().into_inner(),
                })
            }
            _ => {
                #[cfg(feature = "test-utils")]
                probe.mark(
                    "receipt",
                    match (receipts.is_empty(), reservations.is_empty()) {
                        (true, false) => "missing_receipt",
                        (false, true) => "missing_reservation",
                        _ => "cardinality",
                    },
                );
                return Err(workspace_creation_denied());
            }
        };
        Ok((eligible, workspace))
    }

    async fn reserve_diagnostics_workspace(
        &self,
        intent: &WorkspaceDiagnostics,
    ) -> Result<(), ResourceAuthorityError> {
        let namespace = self.config().namespace().to_owned();
        let database = self.config().database().to_owned();
        let original = intent.reservation.clone();
        let lookup = intent.lookup.clone();
        self.with_lease(move |client| {
            Box::pin(async move {
                let authority = client.clone();
                authority.use_ns(namespace).use_db(database).await?;
                #[cfg(feature = "test-utils")]
                let probe = DiagnosticsWorkspaceProbe::new(&lookup.name);
                let response = authority
                    .query(DIAGNOSTICS_RESERVE)
                    .bind(("original", original))
                    .bind(("request", lookup.request))
                    .bind(("approval", lookup.approval))
                    .bind(("token_hash", lookup.token_hash))
                    .await;
                #[cfg(feature = "test-utils")]
                let response = probe.inspect("reservation", response);
                response?.check()?;
                Ok(())
            })
        })
        .await?;
        Ok(())
    }

    pub(crate) async fn create_diagnostics_workspace(
        &self,
        context: &super::local_accounts::LocalSessionContext,
        session_token: String,
        channel_hash: String,
        workspace: NewWorkspace,
        author: &WriteContext,
        request_id: Uuid,
        registry: &crate::capabilities::CapabilityRegistry,
    ) -> Result<Workspace, ResourceAuthorityError> {
        use sha2::{Digest, Sha256};

        #[cfg(feature = "test-utils")]
        let probe = DiagnosticsWorkspaceProbe::new(&workspace.name);
        #[cfg(feature = "test-utils")]
        probe.mark("create", "entered");
        if request_id.is_nil() {
            return Err(workspace_creation_denied());
        }
        let request_id = request_id.to_string();
        let request = RecordId::new("workspace_diagnostics_requests", request_id.clone());
        let retained = self.retained_diagnostics_workspace(&request)?;
        let mut capabilities = registry
            .profile_by_id("Operator")
            .map_err(|_| workspace_creation_denied())?
            .allowed
            .clone();
        capabilities.push("diagnostics.read".to_owned());
        if !registry.first_owner_diagnostics_configured()
            || context.delegated_capabilities != capabilities
            || context.principal_kind != "human_account"
            || context.actor_kind != "operator"
            || context.actor_id != context.identity.principal_id
            || context.delegation_chain.as_slice() != std::slice::from_ref(&context.actor_id)
            || channel_hash.len() != 64
            || workspace.name.trim().is_empty()
        {
            #[cfg(feature = "test-utils")]
            if probe.0 {
                let class = if !registry.first_owner_diagnostics_configured() {
                    "registry"
                } else if context.delegated_capabilities != capabilities {
                    "delegation"
                } else if context.principal_kind != "human_account"
                    || context.actor_kind != "operator"
                {
                    "actor_kind"
                } else if context.actor_id != context.identity.principal_id {
                    "actor_identity"
                } else if context.delegation_chain.as_slice()
                    != std::slice::from_ref(&context.actor_id)
                {
                    "chain"
                } else {
                    "input"
                };
                probe.mark("precondition", class);
            }
            return self.deny_diagnostics_workspace(context, &request_id).await;
        }
        let lookup = DiagnosticsLookup {
            request,
            approval: RecordId::new("workspace_diagnostics_approvals", request_id.clone()),
            request_id: request_id.clone(),
            account_session: RecordId::new("authenticated_sessions", context.session_id.clone()),
            account: RecordId::new("local_accounts", context.identity.account_id.clone()),
            principal: RecordId::new("principals", context.identity.principal_id.clone()),
            space: RecordId::new("access_spaces", context.identity.access_space_id.clone()),
            policy_version: context.policy_version,
            capabilities,
            token_hash: hex::encode(Sha256::digest(session_token.as_bytes())),
            channel_hash: channel_hash.clone(),
            name: workspace.name.clone(),
        };
        let original = if let Some(owner) = &retained {
            let original = owner
                .original
                .diagnostics
                .as_ref()
                .ok_or_else(workspace_creation_denied)?;
            if original.lookup != lookup {
                return self.deny_diagnostics_workspace(context, &request_id).await;
            }
            // Even a positive observation needs a live, credential-bound canonical read.
            let _ = owner.wait().await;
            Some(original)
        } else {
            None
        };
        let (eligible, prior) = match self
            .lookup_diagnostics_workspace(lookup.clone(), original)
            .await
        {
            Ok(result) => result,
            Err(ResourceAuthorityError::InvalidInput(_)) => {
                return self.deny_diagnostics_workspace(context, &request_id).await;
            }
            Err(error) => return Err(error),
        };
        if let Some(prior) = prior {
            return Ok(prior);
        }
        let operation_id = Uuid::now_v7().to_string();
        let resource_id = Uuid::now_v7().to_string();
        let grant_id = Uuid::now_v7().to_string();
        let scope = RecordUserScope {
            workspace_id: Some(operation_id.clone()),
            resource_id: resource_id.clone(),
            session_id: context.session_id.clone(),
            session_token,
            channel_binding_hash: Some(channel_hash.clone()),
            capability_id: "fs.write".to_owned(),
            action: ResourceAction::Create,
            grant_id: None,
        };
        let expires_at = eligible.bound.ok_or_else(workspace_creation_denied)?;
        let key = format!("workspace-diagnostics:{operation_id}");
        #[cfg(feature = "test-utils")]
        probe.mark("create", "decision");
        let decision = crate::kernel::NewKernelEvent::builder(
            &key,
            &context.session_id,
            crate::kernel::KernelEventType::WorkspaceDiagnosticsReadDecision,
            crate::kernel::KernelActor::Operator(context.actor_id.clone()),
        )
        .aggregate("workspace", &operation_id)
        .idempotency_key(key)
        .correlation_id(&operation_id)
        .causation_id(&eligible.setup_operation_id)
        .source_component("local_account_authority")
        .payload(serde_json::json!({
            "schema_version": "hsk.workspace_diagnostics_read_decision@1",
            "request_id": request_id,
            "setup_operation_id": eligible.setup_operation_id,
            "operation_id": operation_id,
            "account_id": context.identity.account_id,
            "principal_id": context.identity.principal_id,
            "access_space_id": context.identity.access_space_id,
            "session_id": context.session_id,
            "resource_id": resource_id,
            "grant_id": grant_id,
            "policy_version": context.policy_version,
            "expires_at": expires_at.clone().into_inner().to_rfc3339(),
            "action": "diagnostics.read",
            "result": "allow"
        }))
        .build()
        .map_err(|_| workspace_creation_denied())?;
        let (_, event) = self
            .with_record_user_scope(scope.clone(), async move {
                super::event_ledger::prepare_event(decision)
            })
            .await
            .map_err(|_| workspace_creation_denied())?;
        let reservation = DiagnosticsReservation {
            request_id,
            setup_operation_id: eligible.setup_operation_id,
            workspace: RecordId::new("workspaces", operation_id.clone()),
            operation_id,
            resource: RecordId::new("protected_resources", resource_id),
            grant: RecordId::new("resource_grants", grant_id),
            account: lookup.account.clone(),
            principal: lookup.principal.clone(),
            space: lookup.space.clone(),
            account_session: lookup.account_session.clone(),
            channel_hash,
            name: workspace.name.clone(),
            policy_version: context.policy_version,
            account_epoch: eligible.account_epoch,
            principal_epoch: eligible.principal_epoch,
            space_epoch: eligible.space_epoch,
            created_at: event.created_at.clone(),
            expires_at,
            decision: event.record.clone(),
            payload_hash: event.payload_hash.clone(),
        };
        let diagnostics = WorkspaceDiagnostics {
            lookup,
            reservation,
            event,
        };
        #[cfg(feature = "test-utils")]
        probe.mark("create", "begin");
        self.begin_workspace_original(context, &scope, workspace, author, Some(diagnostics))
            .await?
            .workspace()
            .await
    }

    async fn deny_diagnostics_workspace(
        &self,
        context: &super::local_accounts::LocalSessionContext,
        request_id: &str,
    ) -> Result<Workspace, ResourceAuthorityError> {
        let attempt = Uuid::now_v7().to_string();
        let event = crate::kernel::NewKernelEvent::builder(
            format!("workspace-diagnostics-denied:{attempt}"),
            &context.session_id,
            crate::kernel::KernelEventType::WorkspaceDiagnosticsReadDecision,
            crate::kernel::KernelActor::System("local_account_authority".to_owned()),
        )
        .aggregate("local_account", &context.identity.account_id)
        .correlation_id(&attempt)
        .source_component("local_account_authority")
        .payload(serde_json::json!({
            "schema_version": "hsk.workspace_diagnostics_read_decision@1",
            "request_id": request_id,
            "attempt_id": attempt,
            "account_id": context.identity.account_id,
            "principal_id": context.identity.principal_id,
            "access_space_id": context.identity.access_space_id,
            "session_id": context.session_id,
            "policy_version": context.policy_version,
            "action": "diagnostics.read",
            "result": "deny"
        }))
        .build()
        .map_err(|_| workspace_creation_denied())?;
        super::event_ledger::append(self, event)
            .await
            .map_err(|_| workspace_creation_denied())?;
        Err(workspace_creation_denied())
    }
}

struct FirstOwnerWorkspaceOriginal {
    diagnostics: Option<WorkspaceDiagnostics>,
    storage: SurrealStorage,
    scope: RecordUserScope,
    context: super::local_accounts::LocalSessionContext,
    operation_id: Uuid,
    bindings: WorkspaceCreationBindings,
    /// The author of the request under the actor id of the login. It is not part of the stored original.
    author: WriteContext,
    deadline: std::time::Instant,
    cancellation: Arc<super::ContextOperationCancellation>,
    expected: std::sync::OnceLock<Option<FirstOwnerWorkspaceReceipt>>,
    #[cfg(test)]
    receipt_scalar_probe: bool,
}

#[cfg(test)]
tokio::task_local! {
    static FIRST_OWNER_WORKSPACE_RECEIPT_SCALAR_PROBE: ();
}

#[cfg(test)]
const RECEIPT_SCALAR_PROBE_ROLLBACK: &str = "receipt_scalar_probe_rollback";

struct FirstOwnerWorkspaceProofSource {
    storage: SurrealStorage,
    context: super::local_accounts::LocalSessionContext,
    operation_id: Uuid,
    bindings: WorkspaceCreationBindings,
    deadline: Option<std::time::Instant>,
}
pub(super) struct FirstOwnerWorkspaceCreationWitness {
    original: Arc<FirstOwnerWorkspaceProofSource>,
    receipt: FirstOwnerWorkspaceReceipt,
    parent: CanonicalResourceLocator,
}
impl FirstOwnerWorkspaceCreationWitness {
    pub(super) fn parent_workspace(&self) -> &CanonicalResourceLocator { &self.parent }
    pub(super) fn parent_workspace_external_id(&self) -> &str { &self.original.bindings.external }
    pub(super) fn setup_operation_id(&self) -> Uuid {
        Uuid::parse_str(&self.receipt.setup_operation_id).expect("producer checked setup operation")
    }
    pub(super) fn operation_id(&self) -> Uuid { self.original.operation_id }
    pub(super) fn original_deadline(&self) -> Option<std::time::Instant> { self.original.deadline }
    pub(super) fn original_utc_deadline(&self) -> &Datetime { &self.original.bindings.deadline }
    pub(super) async fn require_current_in_transaction(
        &self, tx: &super::SurrealTransactionContext<'_>, storage: &SurrealStorage,
        session: &super::local_accounts::LocalSessionContext, channel_hash: &str,
    ) -> Result<(), ResourceAuthorityError> {
        let original = &self.original;
        if !Arc::ptr_eq(&storage.inner, &original.storage.inner)
            || session.identity.account_id != original.context.identity.account_id
            || session.identity.principal_id != original.context.identity.principal_id
            || session.identity.access_space_id != original.context.identity.access_space_id
            || session.session_id != original.context.session_id
            || channel_hash != original.bindings.channel_hash
        { return Err(workspace_creation_denied()); }
        let rows: Vec<FirstOwnerWorkspaceReceipt> = tx.query_values_at(
            FIRST_OWNER_WORKSPACE_READ_STRICT, original.bindings.clone(), 0,
        ).await?;
        if rows.as_slice() != [self.receipt.clone()] { return Err(workspace_creation_denied()); }
        Ok(())
    }
}
pub(super) struct WorkspaceCreationSuccess {
    workspace: Workspace,
    witness: Option<Arc<FirstOwnerWorkspaceCreationWitness>>,
}
#[cfg(any(test, feature = "test-utils"))]
fn first_owner_workspace_claim_error_kind(error: &surrealdb::Error) -> &'static str {
    use surrealdb::types::QueryError;

    match error.query_details() {
        Some(QueryError::NotExecuted) => "not_executed",
        Some(QueryError::Cancelled) => "cancelled",
        Some(QueryError::TimedOut { .. }) => "timed_out",
        Some(QueryError::TransactionConflict) => "transaction_conflict",
        _ if error.is_thrown() => "thrown",
        _ if error.is_internal() => "internal",
        _ if error.is_validation() => "validation",
        _ if error.is_not_allowed() => "not_allowed",
        _ => "database_error",
    }
}

// SurrealDB 3.2.0 maps these engine errors to the SDK's generic Internal kind.
#[cfg(any(test, feature = "test-utils"))]
fn first_owner_workspace_receipt_internal_family(message: &str) -> &'static str {
    const KVS_PREFIX: &str = "There was a problem with the key-value store: ";
    match message.strip_prefix(KVS_PREFIX) {
        Some(cause) if cause.starts_with("There was a problem with a transaction: ") => {
            "kvs_transaction"
        }
        Some(cause) if cause.starts_with("There was a problem with the datastore: ") => {
            "kvs_datastore"
        }
        _ if message == "Reached excessive computation depth due to functions, subqueries, or computed values" => {
            "computation_depth"
        }
        _ => "other_internal",
    }
}

#[test]
fn receipt_internal_family_classifies_only_pinned_engine_messages() {
    for (message, expected) in [
        (
            "Reached excessive computation depth due to functions, subqueries, or computed values",
            "computation_depth",
        ),
        (
            "There was a problem with the key-value store: There was a problem with a transaction: opaque detail",
            "kvs_transaction",
        ),
        (
            "There was a problem with the key-value store: There was a problem with the datastore: opaque detail",
            "kvs_datastore",
        ),
        (
            "Reached excessive computation depth due to functions, subqueries, or computed values: extra",
            "other_internal",
        ),
        (
            "There was a problem with a transaction: opaque detail",
            "other_internal",
        ),
    ] {
        assert_eq!(first_owner_workspace_receipt_internal_family(message), expected);
    }
}

async fn read_first_owner_workspace_transaction_receipt(
    tx: &super::SurrealTransactionContext<'_>,
    bindings: WorkspaceCreationBindings,
    #[cfg(test)] branch: &'static str,
) -> Result<Vec<FirstOwnerWorkspaceReceipt>, SurrealStorageError> {
    #[cfg(not(test))]
    {
        tx.query_values_at(FIRST_OWNER_WORKSPACE_READ, bindings, 0).await
    }
    #[cfg(test)]
    {
        observe_first_owner_workspace_receipt_query(tx, FIRST_OWNER_WORKSPACE_READ, bindings, branch)
            .await
    }
}

#[cfg(test)]
async fn observe_first_owner_workspace_receipt_query<R: surrealdb::types::SurrealValue>(
    tx: &super::SurrealTransactionContext<'_>,
    statement: &'static str,
    bindings: WorkspaceCreationBindings,
    branch: &'static str,
) -> Result<Vec<R>, SurrealStorageError> {
    let report = |stage, statement, error: &surrealdb::Error| {
        let kind = first_owner_workspace_claim_error_kind(error);
        if kind == "internal" {
            let family = first_owner_workspace_receipt_internal_family(error.message());
            eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_QUERY branch={branch} stage={stage} statement={statement} kind={kind} internal_family={family}");
        } else if kind == "validation" && branch == "scalar_probe" {
            let family = match error.validation_details() {
                Some(surrealdb::types::ValidationError::Parse) => "parse",
                Some(surrealdb::types::ValidationError::InvalidRequest) => "invalid_request",
                Some(surrealdb::types::ValidationError::InvalidParams) => "invalid_params",
                Some(surrealdb::types::ValidationError::NamespaceEmpty) => "namespace_empty",
                Some(surrealdb::types::ValidationError::DatabaseEmpty) => "database_empty",
                Some(surrealdb::types::ValidationError::InvalidParameter { .. }) => "invalid_parameter",
                Some(surrealdb::types::ValidationError::InvalidContent { .. }) => "invalid_content",
                Some(surrealdb::types::ValidationError::InvalidMerge { .. }) => "invalid_merge",
                Some(_) => "other_detail",
                None => "no_detail",
            };
            eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_QUERY branch={branch} stage={stage} statement={statement} kind={kind} validation_family={family}");
        } else {
            eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_QUERY branch={branch} stage={stage} statement={statement} kind={kind}");
        }
    };
    let bindings = super::original_operation_bindings(bindings.into_value());
    let query = tx.transaction.query(statement);
    let response = if matches!(bindings, surrealdb::types::Value::None) {
        query.await
    } else {
        query.bind(bindings).await
    }.map_err(|error| {
        report("await", "none", &error);
        SurrealStorageError::from(error)
    })?;
    let mut response = super::ObservedQueryResults::from(response);
    super::check_query_response(&mut response).map_err(|error| {
        if let SurrealStorageError::Database(database_error) = &error {
            report("response", "0", database_error);
        }
        error
    })?;
    response.take(0).map_err(|error| {
        report("decode", "0", &error);
        SurrealStorageError::from(error)
    })
}

#[cfg(test)]
fn report_first_owner_workspace_receipt_cardinality(branch: &'static str, rows: usize) {
    let reason = if rows == 0 { "empty" } else { "multiple" };
    eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch={branch} check=row_cardinality reason={reason}");
}

#[cfg(test)]
fn report_first_owner_workspace_receipt_read_probe<T>(
    check: &'static str,
    result: &Result<Vec<T>, SurrealStorageError>,
) {
    let reason = match result {
        Ok(rows) => match rows.as_slice() {
            [] => "empty",
            [_] => "one",
            _ => "multiple",
        },
        Err(SurrealStorageError::Database(error)) => {
            let kind = first_owner_workspace_claim_error_kind(error);
            eprintln!(
                "HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=first_claim check={check} reason=error kind={kind}"
            );
            return;
        }
        Err(_) => "storage_error",
    };
    eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=first_claim check={check} reason={reason}");
}

#[cfg(test)]
fn report_first_owner_workspace_original_mismatch(
    actual: &surrealdb::types::Object,
    expected: &surrealdb::types::Value,
) {
    use surrealdb::types::Value;

    let Value::Object(expected) = expected else {
        eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=first_claim check=original_payload reason=expected_non_object");
        return;
    };
    eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=first_claim check=original_payload reason=raw_mismatch");
    // Emit only fixed schema names and comparison classes, never observed keys or values.
    for field in [
        "account_session", "account", "principal", "space", "workspace", "external",
        "name", "actor", "edit", "resource", "fr", "workspace_grant", "fr_grant",
        "capabilities", "memory_surfaces", "operation_id", "channel_hash", "deadline",
        "first_owner_workspace_receipt_read",
    ] {
        let reason = match (actual.get(field), expected.get(field)) {
            (None, Some(_)) => "missing",
            (Some(_), None) => "unexpected",
            (Some(actual), Some(expected)) if actual != expected => {
                if std::mem::discriminant(actual) != std::mem::discriminant(expected) {
                    "type"
                } else {
                    "value"
                }
            }
            _ => continue,
        };
        eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=first_claim check=original_field field={field} reason={reason}");
    }
    if actual.keys().any(|key| !expected.contains_key(key)) {
        eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=first_claim check=original_payload reason=extra_keys");
    }
}

pub(super) struct FirstOwnerWorkspaceFailure {
    phase: &'static str,
    error: ResourceAuthorityError,
}
impl FirstOwnerWorkspaceFailure {
    fn at<E: Into<ResourceAuthorityError>>(phase: &'static str) -> impl FnOnce(E) -> Self {
        move |error| Self { phase, error: error.into() }
    }

    fn invalid_input(phase: &'static str) -> Self {
        Self::at(phase)(workspace_creation_denied())
    }

    fn class(&self) -> &'static str {
        match &self.error {
            ResourceAuthorityError::InvalidInput(_) => "invalid_input",
            ResourceAuthorityError::Denied { .. } => "denied",
            ResourceAuthorityError::Entropy(_) => "entropy",
            ResourceAuthorityError::Storage(error) => match error {
                SurrealStorageError::Database(error) => match error.query_details() {
                    Some(surrealdb::types::QueryError::TransactionConflict) => "transaction_conflict",
                    Some(surrealdb::types::QueryError::NotExecuted) => "query_not_executed",
                    Some(surrealdb::types::QueryError::Cancelled) => "query_cancelled",
                    _ => "database_error",
                },
                SurrealStorageError::TransactionCommit(_) => "commit_error",
                SurrealStorageError::TransactionCancel(_) => "cancel_error",
                SurrealStorageError::TransactionSettlementPending { .. } => "settlement_pending",
                SurrealStorageError::TransactionCancelled => "cancelled",
                SurrealStorageError::TransactionCallbackPanicked => "callback_panicked",
                SurrealStorageError::TransactionWorker(_) => "worker_error",
                SurrealStorageError::TransactionAuthorityRequired => "authority_required",
                SurrealStorageError::InvalidWorkspaceRecord { .. } => "invalid_workspace_record",
                SurrealStorageError::Closed => "storage_closed",
                SurrealStorageError::StatementBudgetExhausted { .. } => "budget_exhausted",
                SurrealStorageError::StatementTimeout { .. } => "statement_timeout",
                _ => "storage_error",
            },
        }
    }
}
impl From<SurrealStorageError> for FirstOwnerWorkspaceFailure {
    fn from(error: SurrealStorageError) -> Self {
        let phase = match &error {
            SurrealStorageError::TransactionCommit(_)
            | SurrealStorageError::TransactionCancel(_)
            | SurrealStorageError::TransactionSettlementPending { .. } => "engine_finalization",
            _ => "transaction_worker",
        };
        Self::at(phase)(error)
    }
}
#[derive(Clone)]
pub(super) enum FirstOwnerWorkspaceObservation {
    Complete(Arc<Result<WorkspaceCreationSuccess, FirstOwnerWorkspaceFailure>>),
    Join(Arc<tokio::task::JoinError>),
}
enum FirstOwnerWorkspaceState {
    Starting,
    Running(tokio::task::JoinHandle<Result<WorkspaceCreationSuccess, FirstOwnerWorkspaceFailure>>),
    Observed(FirstOwnerWorkspaceObservation),
}
pub(super) struct FirstOwnerWorkspaceCreationOperation {
    original: Arc<FirstOwnerWorkspaceOriginal>,
    state: tokio::sync::Mutex<FirstOwnerWorkspaceState>,
}
fn workspace_creation_denied() -> ResourceAuthorityError {
    ResourceAuthorityError::InvalidInput("first owner workspace creation denied")
}
impl FirstOwnerWorkspaceCreationOperation {
    pub(super) async fn wait(&self) -> FirstOwnerWorkspaceObservation {
        let mut state = self.state.lock().await;
        if let FirstOwnerWorkspaceState::Running(handle) = &mut *state {
            let observed = match handle.await {
                Ok(value) => FirstOwnerWorkspaceObservation::Complete(Arc::new(value)),
                Err(error) => FirstOwnerWorkspaceObservation::Join(Arc::new(error)),
            };
            let diagnostic = match &observed {
                FirstOwnerWorkspaceObservation::Complete(result) => {
                    result.as_ref().as_ref().err().map(|failure| (failure.phase, failure.class()))
                }
                FirstOwnerWorkspaceObservation::Join(error) => {
                    let class = if error.is_panic() { "panicked" } else { "cancelled" };
                    Some(("worker_join", class))
                }
            };
            *state = FirstOwnerWorkspaceState::Observed(observed);
            if let Some((phase, class)) = diagnostic {
                #[cfg(feature = "test-utils")]
                if let Some(intent) = &self.original.diagnostics {
                    DiagnosticsWorkspaceProbe::new(&intent.lookup.name).mark(phase, class);
                }
                tracing::warn!(
                    target: "handshake_core", phase, class,
                    "workspace create observation returned an error"
                );
                #[cfg(test)]
                eprintln!("HSK_FIRST_OWNER_WORKSPACE_CREATE_OBSERVATION_ERROR phase={phase} class={class}");
            }
        }
        match &*state {
            FirstOwnerWorkspaceState::Observed(value) => value.clone(),
            _ => unreachable!("workspace worker published before observation"),
        }
    }
    async fn workspace(&self) -> Result<Workspace, ResourceAuthorityError> {
        match self.wait().await {
            FirstOwnerWorkspaceObservation::Complete(result) => match result.as_ref() {
                Ok(success) => Ok(success.workspace.clone()),
                Err(_) => Err(SurrealStorageError::TransactionSettlementPending {
                    operation_id: self.original.operation_id,
                }.into()),
            },
            _ => Err(SurrealStorageError::TransactionSettlementPending {
                operation_id: self.original.operation_id,
            }.into()),
        }
    }
    /// Settled for the shutdown: a success, or a failure that proves one of three things.
    /// * The rollback succeeded. The transaction worker hands out an error of its callback, a panic in it, a
    ///   cancellation and a spent budget only after the engine confirmed the rollback; a failed one arrives as
    ///   `TransactionCancel`.
    /// * Nothing was written. A plain `Database` error of the worker comes from the namespace, the sign-in or the
    ///   begin, before the first statement: a failed commit or cancel has its own type.
    /// * The commit succeeded, and a later read got no answer.
    ///
    /// Everything else stays unsettled, also a read after the commit whose answer does not match.
    pub(super) async fn drain(&self) -> Result<(), ResourceAuthorityError> {
        let settled = match self.wait().await {
            FirstOwnerWorkspaceObservation::Complete(result) => match result.as_ref() {
                Ok(_) => true,
                Err(failure) => match (failure.phase, &failure.error) {
                    (_, ResourceAuthorityError::Storage(
                        SurrealStorageError::TransactionCommit(_)
                        | SurrealStorageError::TransactionCancel(_)
                        | SurrealStorageError::TransactionSettlementPending { .. }
                        | SurrealStorageError::TransactionWorker(_),
                    )) => false,
                    // The phases inside the callback.
                    ("applicability" | "origin" | "transaction_receipt" | "claim_write" | "diagnostics_issuance", _) => true,
                    ("transaction_worker", ResourceAuthorityError::Storage(
                        SurrealStorageError::TransactionCancelled
                        | SurrealStorageError::StatementTimeout { .. }
                        | SurrealStorageError::TransactionCallbackPanicked
                        | SurrealStorageError::Database(_),
                    )) => true,
                    ("post_commit_canonical_read" | "post_commit_receipt" | "diagnostics_receipt",
                        ResourceAuthorityError::Storage(error)) => super::resource_authority::read_got_no_answer(error),
                    _ => false,
                },
            },
            FirstOwnerWorkspaceObservation::Join(_) => false,
        };
        if settled {
            return Ok(());
        }
        Err(SurrealStorageError::TransactionSettlementPending { operation_id: self.original.operation_id }.into())
    }
}
impl SurrealStorage {
    #[cfg(test)]
    pub(crate) async fn probe_first_owner_workspace_receipt_projection(
        &self,
        context: &super::local_accounts::LocalSessionContext,
        scope: &RecordUserScope,
        workspace: NewWorkspace,
    ) -> Result<&'static str, ResourceAuthorityError> {
        let operation = FIRST_OWNER_WORKSPACE_RECEIPT_SCALAR_PROBE
            .scope((), self.begin_account_workspace_creation(context, scope, workspace))
            .await?;
        if !operation.original.receipt_scalar_probe {
            return Err(workspace_creation_denied());
        }
        let FirstOwnerWorkspaceObservation::Complete(result) = operation.wait().await else {
            return Err(workspace_creation_denied());
        };
        let Err(failure) = result.as_ref() else {
            return Err(workspace_creation_denied());
        };
        // The transaction worker returns this callback error only after the SDK
        // acknowledges cancellation. A failed cancel replaces it with a finalization error.
        let ResourceAuthorityError::InvalidInput(outcome) = &failure.error else {
            return Err(workspace_creation_denied());
        };
        if failure.phase != RECEIPT_SCALAR_PROBE_ROLLBACK {
            return Err(workspace_creation_denied());
        }
        let mut retained = self
            .inner
            .transaction_settlements
            .lock()
            .map_err(|_| workspace_creation_denied())?;
        let operation_id = operation.original.operation_id;
        if !matches!(
            retained.get(&operation_id),
            Some(Some(super::AuthenticatedTransactionRetention::FirstOwnerWorkspace(owner)))
                if Arc::ptr_eq(owner, &operation)
        ) {
            return Err(workspace_creation_denied());
        }
        retained.remove(&operation_id);
        Ok(*outcome)
    }

    pub(super) async fn begin_account_workspace_creation(
        &self, context: &super::local_accounts::LocalSessionContext,
        scope: &RecordUserScope, workspace: NewWorkspace,
    ) -> Result<Arc<FirstOwnerWorkspaceCreationOperation>, ResourceAuthorityError> {
        self.begin_workspace_original(context, scope, workspace, &WriteContext::human(None), None)
            .await
    }

    async fn begin_workspace_original(
        &self,
        context: &super::local_accounts::LocalSessionContext,
        scope: &RecordUserScope,
        workspace: NewWorkspace,
        author: &WriteContext,
        diagnostics: Option<WorkspaceDiagnostics>,
    ) -> Result<Arc<FirstOwnerWorkspaceCreationOperation>, ResourceAuthorityError> {
        // A request may name what made it, but never another person than the one of its login.
        let author = WriteContext { actor_id: Some(context.actor_id.clone()), ..author.clone() };
        let id = scope.workspace_id.clone().ok_or_else(workspace_creation_denied)?;
        let operation_id = Uuid::parse_str(&id).map_err(|_| workspace_creation_denied())?;
        if scope.action != ResourceAction::Create || scope.capability_id != "fs.write"
            || scope.session_id != context.session_id || scope.grant_id.is_some()
        { return Err(workspace_creation_denied()); }
        {
            let retained = self.inner.transaction_settlements.lock().map_err(|_| workspace_creation_denied())?;
            if let Some(entry) = retained.get(&operation_id) {
                return match entry {
                    Some(super::AuthenticatedTransactionRetention::FirstOwnerWorkspace(owner))
                        if diagnostics.is_none()
                            && owner.original.diagnostics.is_none()
                        && owner.original.scope.session_token == scope.session_token
                        && owner.original.scope.channel_binding_hash == scope.channel_binding_hash
                        && owner.original.scope.resource_id == scope.resource_id
                        && owner.original.scope.session_id == scope.session_id
                        && owner.original.scope.workspace_id == scope.workspace_id
                        && owner.original.bindings.name == workspace.name
                        && owner.original.author.actor_kind == author.actor_kind
                        && owner.original.author.job_id == author.job_id
                        && owner.original.author.workflow_id == author.workflow_id
                        && owner.original.context.identity.account_id == context.identity.account_id
                        && owner.original.context.identity.principal_id == context.identity.principal_id
                        && owner.original.context.identity.access_space_id == context.identity.access_space_id
                        => Ok(owner.clone()),
                    _ => Err(workspace_creation_denied()),
                };
            }
        }
        let channel_hash = scope.channel_binding_hash.clone().ok_or_else(workspace_creation_denied)?;
        let deadline = std::time::Instant::now() + self.effective_statement_timeout();
        let utc_deadline = chrono::Utc::now() + chrono::Duration::from_std(
            deadline.saturating_duration_since(std::time::Instant::now()),
        ).map_err(|_| workspace_creation_denied())?;
        let metadata = self.inner.guard.validate_write(&author, &id)
            .await.map_err(|_| workspace_creation_denied())?;
        let bindings = WorkspaceCreationBindings {
            account_session: RecordId::new("authenticated_sessions", context.session_id.clone()),
            account: RecordId::new("local_accounts", context.identity.account_id.clone()),
            principal: RecordId::new("principals", context.identity.principal_id.clone()),
            space: RecordId::new("access_spaces", context.identity.access_space_id.clone()),
            workspace: RecordId::new("workspaces", id.clone()), external: id,
            name: workspace.name, actor: context.actor_id.clone(), edit: metadata.edit_event_id.to_string(),
            resource: RecordId::new("protected_resources", scope.resource_id.clone()),
            fr: RecordId::new("protected_resources", Uuid::now_v7().to_string()),
            workspace_grant: RecordId::new("resource_grants", Uuid::now_v7().to_string()),
            fr_grant: RecordId::new("resource_grants", Uuid::now_v7().to_string()),
            capabilities: ["fs.read", "fs.write", "model_lane.navigation.read", "fr.read", "fr.ingest.runtime_chat", "fr.ingest.native_editor", "memory.read", "memory.propose", "memory.review", "memory.commit", "model_lane.recovery.execute"].into_iter().map(str::to_owned).collect(),
            memory_surfaces: ["memory_pack", "memory_proposal", "memory_commit_report", "memory_item", "memory_item_count"].into_iter().map(|kind| MemorySurfaceBinding {
                kind: kind.to_owned(), resource: RecordId::new("protected_resources", Uuid::now_v7().to_string()),
                grant: RecordId::new("resource_grants", Uuid::now_v7().to_string()),
            }).collect(), operation_id: operation_id.to_string(), channel_hash, deadline: utc_deadline.into(), first_owner_workspace_receipt_read: false,
        };
        validate_workspace_original_shape(&bindings)?;
        let original = Arc::new(FirstOwnerWorkspaceOriginal {
            diagnostics,
            storage: self.clone(), scope: scope.clone(), context: context.clone(), operation_id,
            bindings, author, deadline, cancellation: super::ContextOperationCancellation::new(),
            expected: std::sync::OnceLock::new(),
            #[cfg(test)]
            receipt_scalar_probe: FIRST_OWNER_WORKSPACE_RECEIPT_SCALAR_PROBE.try_with(|_| ()).is_ok(),
        });
        let operation = Arc::new(FirstOwnerWorkspaceCreationOperation {
            original: original.clone(), state: tokio::sync::Mutex::new(FirstOwnerWorkspaceState::Starting),
        });
        {
            let admission = self.inner.member_login_admission.lock().map_err(|_| workspace_creation_denied())?;
            if !*admission { return Err(SurrealStorageError::Closed.into()); }
            if let Some(intent) = &original.diagnostics {
                if self
                    .retained_diagnostics_workspace(&intent.lookup.request)?
                    .is_some()
                {
                    return Err(workspace_creation_denied());
                }
            }
            self.reserve_transaction_settlement(operation_id, Some(
                super::AuthenticatedTransactionRetention::FirstOwnerWorkspace(operation.clone()),
            ))?;
            let mut state = operation.state.try_lock().map_err(|_| workspace_creation_denied())?;
            *state = FirstOwnerWorkspaceState::Running(tokio::spawn(async move {
                original.storage.clone().run_first_owner_workspace_creation(original).await
            }));
            drop(state);
            drop(admission);
        }
        Ok(operation)
    }
    async fn run_first_owner_workspace_creation(
        &self, original: Arc<FirstOwnerWorkspaceOriginal>,
    ) -> Result<WorkspaceCreationSuccess, FirstOwnerWorkspaceFailure> {
        if let Some(intent) = &original.diagnostics {
            self.reserve_diagnostics_workspace(intent)
                .await
                .map_err(FirstOwnerWorkspaceFailure::at("diagnostics_reservation"))?;
        }
        let write = original.bindings.clone();
        let captured = original.clone();
        self.transaction_worker::<(), FirstOwnerWorkspaceFailure, _>(
            super::TransactionInvocation::Authenticated {
                scope: original.scope.clone(), deadline: original.deadline, operation_id: original.operation_id,
            }, Some(original.operation_id), Some(original.cancellation.clone()),
            super::TransactionSettlementMode::Mutation,
            move |tx| Box::pin(async move {
                let accounts: Vec<WorkspaceApplicability> = tx.query_values_at(
                    FIRST_OWNER_WORKSPACE_APPLICABILITY, write.clone(), 0,
                ).await.map_err(FirstOwnerWorkspaceFailure::at("applicability"))?;
                let [account] = accounts.as_slice() else {
                    return Err(FirstOwnerWorkspaceFailure::invalid_input("applicability"));
                };
                if account.id != write.account {
                    return Err(FirstOwnerWorkspaceFailure::invalid_input("applicability"));
                }
                let transaction_receipt = "transaction_receipt";
                let mut first_claim = false;
                if let Some(origin) = &account.first_owner_administration_origin {
                    if *origin != RecordId::new("first_owner_administration_origins", "primary") {
                        return Err(FirstOwnerWorkspaceFailure::invalid_input("origin"));
                    }
                    let origins: Vec<FirstOwnerWorkspaceOriginState> = tx.query_values_at(
                        FIRST_OWNER_WORKSPACE_ORIGIN_STATE, write.clone(), 0,
                    ).await.map_err(FirstOwnerWorkspaceFailure::at("origin"))?;
                    let [origin] = origins.as_slice() else {
                        return Err(FirstOwnerWorkspaceFailure::invalid_input("origin"));
                    };
                    if origin.account != write.account || origin.operator_principal != write.principal
                        || origin.space != write.space || origin.purpose != "prospective_first_owner_administration"
                        || origin.version != 1 { return Err(FirstOwnerWorkspaceFailure::invalid_input("origin")); }
                    match origin.first_workspace_state.as_str() {
                        "unclaimed" if origin.first_workspace_original.is_none() => first_claim = true,
                        "created" => {
                            let stored = decode_workspace_original(origin.first_workspace_original.as_ref()
                                .ok_or_else(|| {
                                    #[cfg(test)]
                                    eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=prior_created check=stored_original reason=missing");
                                    FirstOwnerWorkspaceFailure::invalid_input(transaction_receipt)
                                })?)
                                .map_err(|error| {
                                    #[cfg(test)]
                                    eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=prior_created check=stored_original reason=rejected");
                                    FirstOwnerWorkspaceFailure::at(transaction_receipt)(error)
                                })?;
                            // A further workspace belongs to the present login, whose live session and actor the
                            // two reads above demanded. The strict receipt would also demand the login that made
                            // the first workspace and that workspace unchanged; only the recovery needs that.
                            validate_workspace_original_shape(&stored)
                                .map_err(FirstOwnerWorkspaceFailure::at(transaction_receipt))?;
                            if stored.account != write.account || stored.principal != write.principal
                                || stored.space != write.space
                            {
                                return Err(FirstOwnerWorkspaceFailure::invalid_input(transaction_receipt));
                            }
                        }
                        _ => return Err(FirstOwnerWorkspaceFailure::invalid_input("origin")),
                    }
                }
                #[cfg(test)]
                if captured.receipt_scalar_probe && !first_claim {
                    return Err(FirstOwnerWorkspaceFailure::invalid_input("receipt_scalar_probe_not_first_claim"));
                }
                let claim_write_error = |error| FirstOwnerWorkspaceFailure::at("claim_write")(SurrealStorageError::from(error));
                // The receipt of a first claim (fn::wp012_first_owner_workspace_receipt) admits HUMAN and SYSTEM. An AI
                // cannot make one: its job is readable only in a workspace that the account already owns, and the
                // statement below refuses a first claim of such an account.
                let author = &captured.author;
                let response = tx.transaction.query(FIRST_OWNER_WORKSPACE_CREATE)
                    .bind(super::original_operation_bindings(write.clone().into_value()))
                    .bind(("first_claim", first_claim))
                    .bind(("author_kind", author.actor_kind.as_str().to_owned()))
                    .bind(("author_job", author.job_id.map(|id| id.to_string())))
                    .bind(("author_workflow", author.workflow_id.map(|id| id.to_string())))
                    .await.map_err(|error| {
                        #[cfg(test)]
                        eprintln!(
                            "HSK_FIRST_OWNER_WORKSPACE_CLAIM_QUERY stage=await statement=none kind={}",
                            first_owner_workspace_claim_error_kind(&error),
                        );
                        #[cfg(all(feature = "test-utils", not(test)))]
                        if let Some(intent) = &captured.diagnostics {
                            let probe = DiagnosticsWorkspaceProbe::new(&intent.lookup.name);
                            if probe.0 {
                                probe.mark("claim", DiagnosticsWorkspaceProbe::kind(&error));
                            }
                        }
                        claim_write_error(error)
                    })?;
                #[cfg(all(feature = "test-utils", not(test)))]
                let response = if let Some(intent) = &captured.diagnostics {
                    DiagnosticsWorkspaceProbe::new(&intent.lookup.name)
                        .inspect("claim", Ok(response))
                        .map_err(claim_write_error)?
                } else {
                    response
                };
                #[cfg(not(test))]
                response.check().map_err(claim_write_error)?;
                #[cfg(test)]
                {
                    let mut response = response;
                    let mut errors = response.take_errors().into_iter().collect::<Vec<_>>();
                    // The SDK inserts responses by statement index. Keep the same first error as check().
                    errors.sort_unstable_by_key(|(index, _)| *index);
                    if let Some(first) = errors.first() {
                        let (index, error) = errors.iter().find(|(_, error)| {
                            !matches!(error.query_details(), Some(
                                surrealdb::types::QueryError::NotExecuted | surrealdb::types::QueryError::Cancelled
                            ))
                        }).unwrap_or(first);
                        eprintln!(
                            "HSK_FIRST_OWNER_WORKSPACE_CLAIM_QUERY stage=response statement={index} kind={}",
                            first_owner_workspace_claim_error_kind(error),
                        );
                        return Err(claim_write_error(errors.into_iter().next().expect("first query error").1));
                    }
                }
                #[cfg(test)]
                if captured.receipt_scalar_probe {
                    let outcome = observe_first_owner_workspace_receipt_scalar(&tx, write.receipt_read()).await;
                    // An error deliberately prevents this test-only operation from reaching commit.
                    return Err(FirstOwnerWorkspaceFailure::at(RECEIPT_SCALAR_PROBE_ROLLBACK)(
                        ResourceAuthorityError::InvalidInput(outcome),
                    ));
                }
                let expected = if first_claim {
                    let receipts = read_first_owner_workspace_transaction_receipt(
                        &tx, write.receipt_read(),
                        #[cfg(test)] "first_claim",
                    ).await.map_err(FirstOwnerWorkspaceFailure::at(transaction_receipt))?;
                    let [receipt] = receipts.as_slice() else {
                        #[cfg(test)]
                        report_first_owner_workspace_receipt_cardinality("first_claim", receipts.len());
                        #[cfg(test)]
                        if receipts.is_empty() {
                            let actor_receipt = read_first_owner_workspace_transaction_receipt(
                                &tx, write.clone(), "first_claim_actor_only",
                            ).await;
                            report_first_owner_workspace_receipt_read_probe("actor_receipt", &actor_receipt);
                            if matches!(&actor_receipt, Ok(rows) if rows.is_empty()) {
                                let origin_state: Result<Vec<FirstOwnerWorkspaceOriginState>, SurrealStorageError> =
                                    tx.query_values_at(FIRST_OWNER_WORKSPACE_ORIGIN_STATE, write.clone(), 0).await;
                                report_first_owner_workspace_receipt_read_probe("origin_state", &origin_state);
                            }
                        }
                        return Err(FirstOwnerWorkspaceFailure::invalid_input(transaction_receipt));
                    };
                    let expected_original = write.clone().into_value();
                    if receipt.first_workspace_original.clone().into_value() != expected_original {
                        #[cfg(test)]
                        report_first_owner_workspace_original_mismatch(&receipt.first_workspace_original, &expected_original);
                        return Err(FirstOwnerWorkspaceFailure::invalid_input(transaction_receipt));
                    }
                    Some(receipt.clone())
                } else { None };
                if let Some(intent) = &captured.diagnostics {
                    let fail = |error| FirstOwnerWorkspaceFailure::at("diagnostics_issuance")(
                        SurrealStorageError::from(error),
                    );
                    let response = tx.transaction
                        .query(DIAGNOSTICS_ISSUE)
                        .bind(("captured_channel", intent.lookup.channel_hash.clone()))
                        .bind(("request", intent.lookup.request.clone()))
                        .bind(("approval", intent.lookup.approval.clone()))
                        .bind(("original", intent.reservation.clone()))
                        .bind(("capabilities", intent.lookup.capabilities.clone()))
                        .bind(("event", super::event_ledger::LedgerBulkInsert::from(intent.event.clone())))
                        .await;
                    #[cfg(feature = "test-utils")]
                    let response = DiagnosticsWorkspaceProbe::new(&intent.lookup.name)
                        .inspect("issuance", response);
                    response.map_err(fail)?.check().map_err(fail)?;
                }
                captured.expected.set(expected).map_err(|_| {
                    #[cfg(test)]
                    eprintln!("HSK_FIRST_OWNER_WORKSPACE_RECEIPT_CHECK branch=transaction check=expected_slot reason=already_set");
                    FirstOwnerWorkspaceFailure::invalid_input(transaction_receipt)
                })?;
                Ok(())
            }),
        ).await?;
        use std::sync::atomic::{AtomicBool, Ordering};

        let read = original.bindings.clone();
        let canonical_receipt = "post_commit_receipt";
        let expected_receipt = original.expected.get()
            .ok_or_else(|| FirstOwnerWorkspaceFailure::invalid_input(canonical_receipt))?.is_some();
        let receipt_query_started = Arc::new(AtomicBool::new(false));
        let receipt_query_marker = Arc::clone(&receipt_query_started);
        let (workspace, receipt) = self.with_record_user_scope(original.scope.clone(),
            self.with_data_operation(move |db| Box::pin(async move {
                let rows: Vec<WorkspaceRecord> = db.query_values_at(
                    "SELECT * FROM $workspace;", read.clone(), 0,
                ).await?;
                let [workspace] = rows.as_slice() else {
                    return Err(SurrealStorageError::InvalidWorkspaceRecord { reason: "workspace canonical read missing" });
                };
                let workspace = Workspace {
                    id: read.external.clone(), name: workspace.name.clone(),
                    created_at: workspace.created_at.clone().into_inner(), updated_at: workspace.updated_at.clone().into_inner(),
                };
                let receipt: Vec<FirstOwnerWorkspaceReceipt> = if expected_receipt {
                    receipt_query_marker.store(true, Ordering::Relaxed);
                    db.query_values_at(FIRST_OWNER_WORKSPACE_READ, read.receipt_read(), 0).await?
                } else { Vec::new() };
                Ok((workspace, receipt))
            })),
        ).await.map_err(|error| {
            let phase = if receipt_query_started.load(Ordering::Relaxed) {
                canonical_receipt
            } else {
                "post_commit_canonical_read"
            };
            FirstOwnerWorkspaceFailure::at(phase)(error)
        })?;
        if receipt.as_slice() != original.expected.get().and_then(Option::as_ref).map(std::slice::from_ref).unwrap_or(&[]) {
            return Err(FirstOwnerWorkspaceFailure::invalid_input(canonical_receipt));
        }
        let witness = if let [receipt] = receipt.as_slice() {
            Uuid::parse_str(&receipt.setup_operation_id).map_err(|_| FirstOwnerWorkspaceFailure::invalid_input(canonical_receipt))?;
            Some(Arc::new(FirstOwnerWorkspaceCreationWitness {
                original: Arc::new(FirstOwnerWorkspaceProofSource {
                    storage: original.storage.clone(), context: original.context.clone(),
                    operation_id: original.operation_id, bindings: original.bindings.clone(),
                    deadline: Some(original.deadline),
                }), receipt: receipt.clone(),
                parent: CanonicalResourceLocator {
                    id: original.bindings.resource.clone(), external_resource_id: original.bindings.external.clone(),
                    owner_account_id: original.bindings.account.clone(), access_space_id: original.bindings.space.clone(),
                    parent_resource_id: None, lifecycle_state: "active".to_owned(),
                    policy_version: receipt.first_workspace_policy_version,
                },
            }))
        } else if receipt.is_empty() {
            None
        } else {
            return Err(FirstOwnerWorkspaceFailure::invalid_input(canonical_receipt));
        };
        if let Some(intent) = &original.diagnostics {
            let (_, result) = self
                .lookup_diagnostics_workspace(intent.lookup.clone(), Some(intent))
                .await
                .map_err(FirstOwnerWorkspaceFailure::at("diagnostics_receipt"))?;
            let result = result
                .ok_or_else(|| FirstOwnerWorkspaceFailure::invalid_input("diagnostics_receipt"))?;
            if result.id != workspace.id
                || result.name != workspace.name
                || result.created_at != workspace.created_at
                || result.updated_at != workspace.updated_at
            {
                return Err(FirstOwnerWorkspaceFailure::invalid_input(
                    "diagnostics_receipt",
                ));
            }
        }
        Ok(WorkspaceCreationSuccess { workspace, witness })
    }
    pub(super) async fn first_owner_workspace_creation_witness(
        &self, operation_id: Uuid,
    ) -> Result<Arc<FirstOwnerWorkspaceCreationWitness>, ResourceAuthorityError> {
        let operation = {
            let retained = self.inner.transaction_settlements.lock().map_err(|_| workspace_creation_denied())?;
            match retained.get(&operation_id) {
                Some(Some(super::AuthenticatedTransactionRetention::FirstOwnerWorkspace(owner))) => owner.clone(),
                Some(Some(super::AuthenticatedTransactionRetention::FirstOwnerWorkspaceRecovery(witness))) => return Ok(witness.clone()),
                _ => return Err(workspace_creation_denied()),
            }
        };
        match operation.wait().await {
            FirstOwnerWorkspaceObservation::Complete(result) => match result.as_ref() {
                Ok(success) => success.witness.clone().ok_or_else(workspace_creation_denied),
                Err(_) => Err(workspace_creation_denied()),
            },
            _ => Err(workspace_creation_denied()),
        }
    }
    pub(crate) async fn drain_first_owner_workspace_operations(&self) -> Result<(), ResourceAuthorityError> {
        self.close_member_login_admission()?;
        let owners: Vec<_> = {
            let retained = self.inner.transaction_settlements.lock().map_err(|_| workspace_creation_denied())?;
            retained.values().filter_map(|entry| match entry {
                Some(super::AuthenticatedTransactionRetention::FirstOwnerWorkspace(owner)) => Some(owner.clone()),
                _ => None,
            }).collect()
        };
        let mut first_error = None;
        for owner in owners {
            if let Err(error) = owner.drain().await { if first_error.is_none() { first_error = Some(error); } }
        }
        first_error.map_or(Ok(()), Err)
    }
}

const FIRST_OWNER_WORKSPACE_CREATE: &str = r#"
IF $first_claim {
    IF array::len(SELECT VALUE id FROM protected_resources WHERE resource_kind = 'workspace'
        AND owner_account_id = $account LIMIT 1) != 0 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
    IF array::len(UPDATE first_owner_administration_origins:primary SET
        first_workspace_state = 'created', first_workspace_operation_id = $operation_id,
        first_workspace = $workspace, first_workspace_resource = $resource,
        first_workspace_grant = $workspace_grant, first_workspace_session = $account_session,
        first_workspace_channel_hash = $channel_hash, first_workspace_name = $name,
        first_workspace_deadline = $deadline, first_workspace_policy_version = $auth.policy_version,
        first_workspace_receipt_nonce = 1,
        first_workspace_original = { account_session: $account_session, account: $account,
          principal: $principal, space: $space, workspace: $workspace, external: $external,
          name: $name, actor: $actor, edit: $edit, resource: $resource, fr: $fr,
          workspace_grant: $workspace_grant, fr_grant: $fr_grant, capabilities: $capabilities,
          memory_surfaces: $memory_surfaces, operation_id: $operation_id, channel_hash: $channel_hash,
          deadline: $deadline, first_owner_workspace_receipt_read: false }
        WHERE first_workspace_state = 'unclaimed' AND first_workspace_receipt_nonce = 0
        AND first_workspace_original = NONE AND account = $account
        AND operator_principal = $principal AND space = $space
        RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
};
LET $live = $auth;
LET $granted = IF $live.delegated_capabilities CONTAINS '*' AND $live.principal_id.delegated_capabilities CONTAINS '*' { $capabilities } ELSE { array::filter($capabilities, |$capability| ($live.delegated_capabilities CONTAINS '*' OR $live.delegated_capabilities CONTAINS $capability) AND ($live.principal_id.delegated_capabilities CONTAINS '*' OR $live.principal_id.delegated_capabilities CONTAINS $capability)) };
CREATE $workspace SET created_in_session_id = $account_session, name = $name, last_actor_id = $actor, last_actor_kind = $author_kind,
    last_job_id = $author_job, last_workflow_id = $author_workflow, edit_event_id = $edit RETURN NONE;
CREATE $resource SET resource_kind = 'workspace', external_resource_id = $external, owner_account_id = $account,
    created_by_principal_id = $principal, created_in_session_id = $account_session, access_space_id = $space,
    creator_grant_id = $workspace_grant, parent_resource_id = NONE, schema_version = 1, lifecycle_state = 'active', policy_version = $live.policy_version,
    classification = 'account_private', storage_locator_hash = crypto::sha256('workspace:' + $external), created_at = time::now(), updated_at = time::now() RETURN NONE;
CREATE $fr SET resource_kind = 'flight_recorder', external_resource_id = $external, owner_account_id = $account,
    created_by_principal_id = $principal, created_in_session_id = $account_session, access_space_id = $space,
    creator_grant_id = $fr_grant, parent_resource_id = $resource, schema_version = 1, lifecycle_state = 'active', policy_version = $live.policy_version,
    classification = 'account_private', storage_locator_hash = crypto::sha256('flight_recorder:' + $external), created_at = time::now(), updated_at = time::now() RETURN NONE;
IF array::len((CREATE $workspace_grant SET account_id = $account, principal_id = $principal, access_space_id = $space,
    resource_id = $resource, actions = ['create','read','update','delete'], capability_ids = $granted,
    delegation_chain = $live.delegation_chain, status = 'active', grant_version = 1, policy_version = $live.policy_version,
    expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now() RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len((CREATE $fr_grant SET account_id = $account, principal_id = $principal, access_space_id = $space,
    resource_id = $fr, actions = ['create','read'], capability_ids = ['fr.read','fr.ingest.runtime_chat','fr.ingest.native_editor'],
    delegation_chain = $live.delegation_chain, status = 'active', grant_version = 1, policy_version = $live.policy_version,
    expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now() RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
FOR $surface IN $memory_surfaces {
    LET $memory_resource = $surface.resource;
    LET $memory_grant = $surface.grant;
    CREATE $memory_resource SET resource_kind = $surface.kind, external_resource_id = $external, owner_account_id = $account,
        created_by_principal_id = $principal, created_in_session_id = $account_session, access_space_id = $space,
        creator_grant_id = $memory_grant, parent_resource_id = $resource, schema_version = 1, lifecycle_state = 'active', policy_version = $live.policy_version,
        classification = 'account_private', storage_locator_hash = crypto::sha256($surface.kind + ':' + $external), created_at = time::now(), updated_at = time::now() RETURN NONE;
    IF array::len((CREATE $memory_grant SET account_id = $account, principal_id = $principal, access_space_id = $space,
        resource_id = $memory_resource, actions = ['create','read','update','delete'],
        capability_ids = array::filter(['memory.read','memory.propose','memory.review','memory.commit','fs.write'], |$capability| $granted CONTAINS $capability),
        delegation_chain = $live.delegation_chain, status = 'active', grant_version = 1, policy_version = $live.policy_version,
        expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now() RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
};
IF array::len(UPDATE $account_session SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $account SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $principal SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(UPDATE $space SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
IF array::len(SELECT VALUE id FROM $workspace) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };


"#;
const FIRST_OWNER_WORKSPACE_READ: &str = r#"
SELECT setup_operation_id, account, operator_principal, space, setup_receipt, setup_policy_version, created_at,
 first_workspace_operation_id, first_workspace, first_workspace_resource, first_workspace_grant,
 first_workspace_session, first_workspace_channel_hash, first_workspace_name, first_workspace_deadline,
 first_workspace_policy_version, first_workspace_receipt_nonce, first_workspace_original
FROM first_owner_administration_origins:primary
WHERE first_workspace_operation_id = $operation_id AND first_workspace = $workspace
 AND first_workspace_resource = $resource AND first_workspace_grant = $workspace_grant
 AND first_workspace_session = $account_session AND first_workspace_channel_hash = $channel_hash
 AND first_workspace_name = $name AND first_workspace_deadline = $deadline;
"#;

#[cfg(test)]
async fn observe_first_owner_workspace_receipt_scalar(
    transaction: &super::SurrealTransactionContext<'_>,
    bindings: WorkspaceCreationBindings,
) -> &'static str {
    // Use the production FROM and WHERE verbatim. Keep the receipt-read binding
    // and the same record user, transaction and claim writes.
    static SCALAR_QUERY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let (_, from) = FIRST_OWNER_WORKSPACE_READ
            .split_once("\nFROM ")
            .expect("workspace receipt SELECT has its canonical FROM clause");
        format!("\nSELECT VALUE true\nFROM {from}")
    });
    match observe_first_owner_workspace_receipt_query::<bool>(
        transaction, SCALAR_QUERY.as_str(), bindings, "scalar_probe",
    )
    .await
    {
        Ok(rows) if rows.as_slice() == [true] => "one_visible",
        Ok(rows) if rows.is_empty() => "empty",
        Ok(_) => "unexpected_scalar_shape",
        Err(SurrealStorageError::Database(error)) => first_owner_workspace_claim_error_kind(&error),
        Err(_) => "storage_error",
    }
}

const FIRST_OWNER_WORKSPACE_READ_STRICT: &str = r#"
SELECT setup_operation_id, account, operator_principal, space, setup_receipt, setup_policy_version, created_at,
 first_workspace_operation_id, first_workspace, first_workspace_resource, first_workspace_grant,
 first_workspace_session, first_workspace_channel_hash, first_workspace_name, first_workspace_deadline,
 first_workspace_policy_version, first_workspace_receipt_nonce, first_workspace_original
FROM first_owner_administration_origins:primary
WHERE fn::wp012_first_owner_workspace_receipt($this, $operation_id, $workspace, $resource,
 $workspace_grant, $account_session, $channel_hash, $name, $deadline);
"#;

#[derive(SurrealValue)]
struct WorkspaceApplicability {
    id: RecordId,
    first_owner_administration_origin: Option<RecordId>,
}
#[derive(SurrealValue)]
struct FirstOwnerWorkspaceOriginState {
    account: RecordId,
    operator_principal: RecordId,
    space: RecordId,
    purpose: String,
    version: i64,
    first_workspace_state: String,
    first_workspace_original: Option<surrealdb::types::Object>,
}
impl WorkspaceCreationBindings {
    fn receipt_read(&self) -> Self {
        let mut read = self.clone();
        read.first_owner_workspace_receipt_read = true;
        read
    }
}
fn decode_workspace_original(value: &surrealdb::types::Object) -> Result<WorkspaceCreationBindings, ResourceAuthorityError> {
    let raw = value.clone().into_value();
    let original = WorkspaceCreationBindings::from_value(raw.clone()).map_err(|_| workspace_creation_denied())?;
    if original.clone().into_value() != raw || original.first_owner_workspace_receipt_read {
        return Err(workspace_creation_denied());
    }
    Ok(original)
}
const FIRST_OWNER_WORKSPACE_APPLICABILITY: &str = r#"
SELECT id, first_owner_administration_origin FROM local_accounts
 WHERE id = $account AND id = $auth.account_id AND $auth.id = $account_session
 AND $auth.principal_id = $principal AND $auth.access_space_id = $space
 AND fn::mt109_live_session();
"#;
const FIRST_OWNER_WORKSPACE_ORIGIN_STATE: &str = r#"
SELECT account, operator_principal, space, purpose, version, first_workspace_state, first_workspace_original
 FROM first_owner_administration_origins:primary;
"#;


#[derive(SurrealValue)]
struct FirstOwnerWorkspaceRecoveryRead {
    operation_id: String,
    account: RecordId,
    principal: RecordId,
    space: RecordId,
    session_record: RecordId,
    channel_hash: String,
}
impl SurrealStorage {
    pub(super) async fn recover_first_owner_workspace_creation_witness(
        &self, transaction: &super::SurrealTransactionContext<'_>,
        session: &super::local_accounts::LocalSessionContext, channel_hash: &str, operation_id: Uuid,
    ) -> Result<Arc<FirstOwnerWorkspaceCreationWitness>, ResourceAuthorityError> {
        // A failed, Unknown, live or already-recovered owner must use the original getter.
        // Only a truly absent retained original permits reading the durable prospective receipt.
        {
            let retained = self.inner.transaction_settlements.lock().map_err(|_| workspace_creation_denied())?;
            if retained.contains_key(&operation_id) { return Err(workspace_creation_denied()); }
        }
        let rows: Vec<FirstOwnerWorkspaceReceipt> = transaction.query_values_at(
            FIRST_OWNER_WORKSPACE_RECOVERY_READ, FirstOwnerWorkspaceRecoveryRead {
                operation_id: operation_id.to_string(),
                account: RecordId::new("local_accounts", session.identity.account_id.clone()),
                principal: RecordId::new("principals", session.identity.principal_id.clone()),
                space: RecordId::new("access_spaces", session.identity.access_space_id.clone()),
                session_record: RecordId::new("authenticated_sessions", session.session_id.clone()),
                channel_hash: channel_hash.to_owned(),
            }, 0,
        ).await?;
        let [receipt] = rows.as_slice() else { return Err(workspace_creation_denied()); };
        let bindings = decode_workspace_original(&receipt.first_workspace_original)?;
        validate_workspace_original_shape(&bindings)?;
        Uuid::parse_str(&receipt.setup_operation_id).map_err(|_| workspace_creation_denied())?;
        if bindings.operation_id != operation_id.to_string()
            || bindings.account != RecordId::new("local_accounts", session.identity.account_id.clone())
            || bindings.principal != RecordId::new("principals", session.identity.principal_id.clone())
            || bindings.space != RecordId::new("access_spaces", session.identity.access_space_id.clone())
            || bindings.account_session != RecordId::new("authenticated_sessions", session.session_id.clone())
            || bindings.channel_hash != channel_hash || bindings.actor != session.actor_id
        { return Err(workspace_creation_denied()); }
        let canonical: Vec<FirstOwnerWorkspaceReceipt> = transaction.query_values_at(
            FIRST_OWNER_WORKSPACE_READ_STRICT, bindings.clone(), 0,
        ).await?;
        if canonical.as_slice() != std::slice::from_ref(receipt) { return Err(workspace_creation_denied()); }
        let witness = Arc::new(FirstOwnerWorkspaceCreationWitness {
            original: Arc::new(FirstOwnerWorkspaceProofSource {
                storage: self.clone(), context: session.clone(), operation_id,
                bindings: bindings.clone(), deadline: None,
            }), receipt: receipt.clone(),
            parent: CanonicalResourceLocator {
                id: bindings.resource, external_resource_id: bindings.external,
                owner_account_id: bindings.account, access_space_id: bindings.space,
                parent_resource_id: None, lifecycle_state: "active".to_owned(),
                policy_version: receipt.first_workspace_policy_version,
            },
        });
        // Atomic publication also rejects an original owner that appeared during canonical read.
        // No SDK mutation, UUID, execution deadline, password or session token is produced here.
        let admission = self.inner.member_login_admission.lock().map_err(|_| workspace_creation_denied())?;
        if !*admission { return Err(SurrealStorageError::Closed.into()); }
        self.reserve_transaction_settlement(operation_id, Some(
            super::AuthenticatedTransactionRetention::FirstOwnerWorkspaceRecovery(witness.clone()),
        ))?;
        drop(admission);
        Ok(witness)
    }
}
fn validate_workspace_original_shape(original: &WorkspaceCreationBindings) -> Result<(), ResourceAuthorityError> {
    let expected_capabilities: Vec<String> = ["fs.read", "fs.write", "model_lane.navigation.read", "fr.read",
        "fr.ingest.runtime_chat", "fr.ingest.native_editor", "memory.read", "memory.propose", "memory.review", "memory.commit"]
        .into_iter().map(str::to_owned).collect();
    let mut recovery_capabilities = expected_capabilities.clone();
    recovery_capabilities.push("model_lane.recovery.execute".to_owned());
    if (original.capabilities != expected_capabilities && original.capabilities != recovery_capabilities)
        || original.first_owner_workspace_receipt_read
        || original.workspace != RecordId::new("workspaces", original.external.clone())
        || original.operation_id != original.external
        || Uuid::parse_str(&original.operation_id).is_err() || Uuid::parse_str(&original.edit).is_err()
        || original.channel_hash.is_empty() || original.name.is_empty()
        || original.account.table.as_str() != "local_accounts" || original.principal.table.as_str() != "principals"
        || original.space.table.as_str() != "access_spaces" || original.account_session.table.as_str() != "authenticated_sessions"
        || original.resource.table.as_str() != "protected_resources" || original.fr.table.as_str() != "protected_resources"
        || original.workspace_grant.table.as_str() != "resource_grants" || original.fr_grant.table.as_str() != "resource_grants"
        || original.memory_surfaces.len() != 5
    { return Err(workspace_creation_denied()); }
    let mut resources = vec![original.resource.clone(), original.fr.clone()];
    let mut grants = vec![original.workspace_grant.clone(), original.fr_grant.clone()];
    for (surface, expected) in original.memory_surfaces.iter().zip(
        ["memory_pack", "memory_proposal", "memory_commit_report", "memory_item", "memory_item_count"],
    ) {
        if surface.kind != expected || surface.resource.table.as_str() != "protected_resources"
            || surface.grant.table.as_str() != "resource_grants"
            || resources.contains(&surface.resource) || grants.contains(&surface.grant)
        { return Err(workspace_creation_denied()); }
        resources.push(surface.resource.clone()); grants.push(surface.grant.clone());
    }
    if original.resource == original.fr || original.workspace_grant == original.fr_grant {
        return Err(workspace_creation_denied());
    }
    Ok(())
}
const FIRST_OWNER_WORKSPACE_RECOVERY_READ: &str = r#"
SELECT setup_operation_id, account, operator_principal, space, setup_receipt, setup_policy_version, created_at,
 first_workspace_operation_id, first_workspace, first_workspace_resource, first_workspace_grant,
 first_workspace_session, first_workspace_channel_hash, first_workspace_name, first_workspace_deadline,
 first_workspace_policy_version, first_workspace_receipt_nonce, first_workspace_original
FROM first_owner_administration_origins:primary
 WHERE purpose = 'prospective_first_owner_administration' AND version = 1
 AND account = $account AND operator_principal = $principal AND space = $space
 AND account.first_owner_administration_origin = first_owner_administration_origins:primary
 AND first_workspace_state = 'created' AND first_workspace_receipt_nonce = 1
 AND first_workspace_operation_id = $operation_id AND first_workspace_original != NONE
 AND first_workspace_session = $session_record AND first_workspace_channel_hash = $channel_hash;
"#;

#[cfg(test)]
mod protected_session_binding_tests {
    //! PROTECTED-SESSION-BINDINGS: SurrealDB 3.2.0 refuses to set a variable named `session`
    //! (surrealdb-core cnf/mod.rs PROTECTED_PARAM_NAMES) before any statement runs. Runs the real
    //! first-owner workspace recovery read with its production bindings on the production schema
    //! composition.
    use super::*;

    fn record(table: &str) -> RecordId {
        RecordId::new(table, Uuid::now_v7().to_string())
    }

    async fn body(storage: &SurrealStorage) {
        let namespace = storage.config().namespace().to_owned();
        let database = storage.config().database().to_owned();
        let rows = storage.with_lease(move |client| Box::pin(async move {
            let authority = client.clone();
            authority.use_ns(namespace).use_db(database).await?;
            let mut response = authority.query(FIRST_OWNER_WORKSPACE_RECOVERY_READ).bind(FirstOwnerWorkspaceRecoveryRead {
                operation_id: Uuid::now_v7().to_string(), account: record("local_accounts"),
                principal: record("principals"), space: record("access_spaces"),
                session_record: record("authenticated_sessions"), channel_hash: "1".repeat(64),
            }).await?.check()?;
            let rows: Vec<FirstOwnerWorkspaceReceipt> = response.take(0)?;
            Ok(rows.len())
        })).await.expect("the engine accepts every first-owner workspace recovery binding name");
        assert_eq!(rows, 0, "no first-owner origin exists in a fresh store");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_owner_workspace_recovery_read_binds_session_record_not_protected_session() {
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("the workspace recovery binding proof requires an isolated production-schema store");
        let storage = backend.storage.clone();
        let outcome = tokio::spawn(async move { body(&storage).await }).await;
        backend
            .close_and_remove()
            .await
            .expect("remove the workspace recovery binding store");
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic.into_panic());
        }
    }
}

#[cfg(test)]
mod further_workspace_creation_tests {
    //! The owner of the first setup makes further workspaces. Every creation runs the production operation as the
    //! signed-in user; only the rename, the damaged original and the two foreign accounts are written as root,
    //! because the product has no writer for them.
    use super::*;
    use super::super::local_accounts::LocalSessionContext;
    use super::super::resource_authority::{AuthorizationRequest, ResourceKind, RoleAuthorityAuthInput};
    use std::time::Duration;

    const NAME: &str = "Further workspace owner";
    const PASSWORD: &str = "further workspace owner password";

    struct Login { context: LocalSessionContext, token: String, channel: String }

    impl Login {
        async fn open(storage: &SurrealStorage, token: String, channel: String) -> Self {
            let context = storage.authenticate_local_session(&token, &channel).await.expect("the login is live");
            Self { context, token, channel }
        }

        fn creation_scope(&self) -> RecordUserScope {
            RecordUserScope {
                workspace_id: Some(Uuid::now_v7().to_string()), resource_id: Uuid::now_v7().to_string(),
                session_id: self.context.session_id.clone(), session_token: self.token.clone(),
                channel_binding_hash: Some(self.channel.clone()), capability_id: "fs.write".to_owned(),
                action: ResourceAction::Create, grant_id: None,
            }
        }

        async fn create(&self, storage: &SurrealStorage, name: &str) -> Result<Workspace, (&'static str, &'static str)> {
            let operation = storage.begin_account_workspace_creation(
                &self.context, &self.creation_scope(), NewWorkspace { name: name.to_owned() },
            ).await.expect("the operation starts");
            match operation.wait().await {
                FirstOwnerWorkspaceObservation::Complete(result) => match result.as_ref() {
                    Ok(success) => Ok(success.workspace.clone()),
                    Err(failure) => Err((failure.phase, failure.class())),
                },
                FirstOwnerWorkspaceObservation::Join(_) => panic!("the creation worker did not finish"),
            }
        }

        async fn delete(&self, storage: &SurrealStorage, workspace: &str) {
            let decision = storage.authorize_protected_resource(AuthorizationRequest {
                session_token: self.token.clone(), channel_binding_hash: Some(self.channel.clone()),
                capability_id: "fs.write".to_owned(), resource_kind: ResourceKind::Workspace,
                external_resource_id: workspace.to_owned(), action: ResourceAction::Delete,
            }).await.expect("the owner may delete his workspace");
            storage.delete_account_workspace(&RecordUserScope {
                workspace_id: Some(workspace.to_owned()), resource_id: decision.resource_id,
                session_id: decision.session_id, session_token: self.token.clone(),
                channel_binding_hash: Some(self.channel.clone()), capability_id: "fs.write".to_owned(),
                action: ResourceAction::Delete, grant_id: Some(decision.grant_id),
            }, workspace).await.expect("the workspace is deleted");
        }

        /// The first check of an Owner action, here the designation of a Validator, in one of his workspaces. It asks
        /// the same database function, without an original. The designation itself is not written.
        async fn may_act_as_owner(
            &self, bootstrap: &crate::AccountBootstrapState, workspace: &str,
        ) -> Result<(), ResourceAuthorityError> {
            use crate::swarm_orchestration::model_lane::{
                ValidatorRunnerRegistrationBinding, WorkspaceOwnerActionCommand, WorkspaceValidatorRunnerDesignationRequest,
            };
            use crate::swarm_orchestration::resource_scope::{
                AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution, OwnerAccountId,
                WorkspaceScopeRef,
            };
            use handshake_role_authority::domain as role;
            let id = |value: &str| Uuid::parse_str(value).expect("canonical id");
            let identity = &self.context.identity;
            let hash = || role::ContentSha256::from_hex(&"a1".repeat(32)).expect("canonical hash");
            let text = || "owner-action-check".to_owned();
            let command = WorkspaceOwnerActionCommand::IssueRunnerDesignation(WorkspaceValidatorRunnerDesignationRequest {
                operation_id: Uuid::now_v7(),
                action: role::ActionKey { action_id: text(), request_id: text(), idempotency_key: text() },
                scope: ExactResourceScopeAttribution {
                    owner_account_id: OwnerAccountId::from_uuid(id(&identity.account_id)),
                    actor_principal_id: ActorPrincipalId::from_uuid(id(&identity.principal_id)),
                    authenticated_session_id: AuthenticatedSessionRef::from_uuid(id(&self.context.session_id)),
                    access_space_id: AccessSpaceRef::from_uuid(id(&identity.access_space_id)),
                    workspace_id: WorkspaceScopeRef::new(workspace.to_owned()).expect("workspace scope"),
                },
                run: role::RunBinding {
                    run_id: text(), trace_id: text(), coordinator_session_id: text(), owner_session: text(),
                    work_packet_id: text(), micro_task_id: text(), task_board_id: text(), locus_binding_ref: text(),
                    launch_plan_hash: hash(),
                },
                subject: role::ArtifactSubject {
                    artifact_ref: text(), manifest_ref: text(), version: text(), sha256: hash(),
                },
                expected: role::ExpectedBase {
                    aggregate_id: text(), aggregate_version: 1, base_ref: None, base_vector_ref: None, schema_id: text(),
                },
                retention: role::RetentionBinding {
                    policy_ref: text(), authority_class: text(), replay_policy_ref: text(), artifact_retention_ttl_days: None,
                },
                runner: ValidatorRunnerRegistrationBinding {
                    producer_registration_ref: text(), producer_instance_ref: text(), producer_spawn_generation: 1,
                    producer_registered_principal: ActorPrincipalId::from_uuid(id(&identity.principal_id)),
                },
            });
            let credentials = RoleAuthorityAuthInput::new(self.token.clone(), self.channel.clone());
            let request = credentials.workspace_creation_request(workspace);
            bootstrap.surreal.capture_workspace_owner_action(bootstrap, credentials, request, command).await.map(|_| ())
        }

        async fn names(&self, storage: &SurrealStorage) -> Vec<String> {
            let mut names = storage.list_account_workspaces(&self.token, &self.channel).await
                .expect("the owner lists his workspaces").into_iter().map(|workspace| workspace.name).collect::<Vec<_>>();
            names.sort();
            names
        }

        /// The database's own answer for this login: for a new workspace, and in the form without an original that
        /// the Owner actions use.
        async fn database_admits(&self, storage: &SurrealStorage) -> [bool; 2] {
            let mut answers = [false; 2];
            for (answer, original) in answers.iter_mut().zip([true, false]) {
                let candidate = || original.then(|| Uuid::now_v7().to_string());
                let bindings = AdmissionBindings {
                    session_record: RecordId::new("authenticated_sessions", self.context.session_id.clone()),
                    candidate_workspace: candidate(), candidate_resource: candidate(),
                };
                let rows: Vec<bool> = storage.with_record_user_scope(self.creation_scope(),
                    storage.with_data_operation(move |database| Box::pin(async move {
                        database.query_values("SELECT VALUE fn::mt120_workspace_create(id, $candidate_workspace, \
                            $candidate_resource) FROM authenticated_sessions WHERE id = $session_record;", bindings).await
                    })),
                ).await.expect("the login may ask the database");
                let [admitted] = rows.as_slice() else { panic!("the login reads its own session row") };
                *answer = *admitted;
            }
            answers
        }
    }

    #[derive(SurrealValue)]
    struct AdmissionBindings {
        session_record: RecordId,
        candidate_workspace: Option<String>,
        candidate_resource: Option<String>,
    }

    async fn owner_login(storage: &SurrealStorage) -> Login {
        let credential = storage.login_local_owner(NAME, PASSWORD.to_owned()).await.expect("the owner logs in");
        let channel = "c3".repeat(32);
        let session = storage.exchange_session_credential(&credential.account_id, &credential.principal_id,
            &credential.access_space_id, &credential.token, &channel, Duration::from_secs(3600),
        ).await.expect("the credential becomes a session");
        Login::open(storage, session.token, channel).await
    }

    async fn set_up_owner(storage: &SurrealStorage) -> Login {
        let capabilities = crate::capabilities::CapabilityRegistry::new().profile_by_id("Operator")
            .expect("Operator profile").allowed.clone();
        let verifier = super::super::local_accounts::new_password_verifier(PASSWORD.to_owned()).await.expect("verifier");
        storage.setup_local_owner(NAME, verifier, capabilities).await.expect("first owner setup");
        storage.provision_reconciliation_principal(&[], None).await.expect("reconciliation principal");
        owner_login(storage).await
    }

    /// A login of another account that carries the link to the first owner's origin. The product never writes that
    /// link for a second account; without it an Owner account is judged by its own older rule.
    async fn linked_account_login(storage: &SurrealStorage, role: &str) -> Login {
        let key = format!("linked-{role}");
        root(storage, &format!("CREATE type::record('local_accounts', '{}') SET account_key = '{key}', \
            account_role = '{role}', status = 'enabled', revocation_epoch = 0, policy_version = 1, \
            first_owner_administration_origin = first_owner_administration_origins:primary, \
            created_at = time::now(), updated_at = time::now();", Uuid::now_v7())).await;
        let channel = "d4".repeat(32);
        let principal = storage.provision_principal(&key, &key, "human_account", &key, "Operator",
            &["fs.read".to_owned(), "fs.write".to_owned()], &key, Some(&channel), Duration::from_secs(3600),
        ).await.expect("the linked account gets a login");
        Login::open(storage, principal.session.token, channel).await
    }

    async fn root(storage: &SurrealStorage, statement: &str) {
        storage.test_admin_query(statement.to_owned()).await.expect("root statement runs")
            .check().expect("root statement is accepted");
    }

    /// Red at the state before this change: the second creation after the rename and the third after the new login
    /// both ended at `transaction_receipt`, and the Owner action after the deletion of the first workspace was denied.
    /// The refusal of the ended login held before as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_creates_further_workspaces_after_a_rename_and_after_a_new_login() {
        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let ended = set_up_owner(&storage).await;
        let first = ended.create(&storage, "first").await.expect("the first workspace");
        root(&storage, "UPDATE workspaces SET name = 'first renamed' RETURN NONE;").await;
        let second = ended.create(&storage, "second").await.expect("a workspace after the first one was renamed");
        storage.logout_local_account(&ended.context).await.expect("the owner logs out");
        assert_eq!(ended.create(&storage, "after the logout").await.unwrap_err(), ("transaction_worker", "database_error"),
            "an ended login is refused at the sign-in of the transaction");

        let present = owner_login(&storage).await;
        assert_ne!(present.context.session_id, ended.context.session_id);
        present.create(&storage, "third").await.expect("a workspace after logout and login");
        assert_eq!(present.names(&storage).await, ["first renamed", "second", "third"],
            "the owner sees all his workspaces, and nothing of the refused creation");
        assert_eq!(present.database_admits(&storage).await, [true, true]);

        let bootstrap = crate::AccountBootstrapState::new(backend.database.clone(), storage.clone(),
            std::sync::Arc::new(crate::capabilities::CapabilityRegistry::new()));
        present.may_act_as_owner(&bootstrap, &second.id).await.expect("an Owner action beside the first workspace");
        present.delete(&storage, &first.id).await;
        present.may_act_as_owner(&bootstrap, &second.id).await
            .expect("an Owner action in the second workspace after the first one was deleted");

        drop((bootstrap, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    /// Red at the state before this change: both workspaces were stored as made by a HUMAN. Without the kind SYSTEM in
    /// `fn::wp012_first_owner_workspace_receipt` the first creation ends at `transaction_receipt`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_workspace_of_the_first_owner_keeps_the_kind_of_its_author() {
        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let owner = set_up_owner(&storage).await;
        let system = WriteContext::system(Some("somebody else".to_owned()));
        let mut operations = Vec::new();
        for name in ["first", "second"] {
            let scope = owner.creation_scope();
            let workspace = || NewWorkspace { name: name.to_owned() };
            let operation = storage.begin_workspace_original(&owner.context, &scope, workspace(), &system, None)
                .await.expect("the operation starts");
            let made = operation.workspace().await.expect("the creation succeeds");
            let mut response = storage.test_admin_query(format!(
                "SELECT VALUE [last_actor_kind, last_actor_id] FROM type::record('workspaces', '{}');", made.id,
            )).await.expect("root statement runs").check().expect("root statement is accepted");
            let stored: Vec<Vec<String>> = response.take(0).expect("the stored author");
            assert_eq!(stored, [["SYSTEM".to_owned(), owner.context.actor_id.clone()]], "{name}");

            // The same request again gets the same workspace; as the request of another author it is refused.
            let again = storage.create_account_workspace_by(&owner.context, &scope, workspace(), &system).await;
            assert_eq!(again.expect("the repeated request").id, made.id, "{name}");
            let human = WriteContext::human(None);
            assert!(storage.create_account_workspace_by(&owner.context, &scope, workspace(), &human).await.is_err(),
                "{name}: another author got the workspace");
            operations.push(operation);
        }

        // Only the first one has a receipt. The owner reads it again, and so does the strict read of the recovery,
        // which the product runs without a signed-in user.
        let first = operations[0].original.clone();
        let receipt = first.expected.get().and_then(Option::as_ref).expect("the receipt of the first workspace");
        assert!(operations[1].original.expected.get().is_some_and(Option::is_none), "a second receipt");
        let read = first.bindings.receipt_read();
        let seen: Vec<FirstOwnerWorkspaceReceipt> = storage.with_record_user_scope(first.scope.clone(),
            storage.with_data_operation(move |database| Box::pin(async move {
                database.query_values_at(FIRST_OWNER_WORKSPACE_READ, read, 0).await
            })),
        ).await.expect("the owner reads the receipt");
        assert!(seen.as_slice() == std::slice::from_ref(receipt), "the owner reads another receipt");
        assert!(strict_receipts(&storage, &first).await.as_slice() == std::slice::from_ref(receipt),
            "the recovery reads another receipt");

        // The receipt admits no kind that a first claim cannot store.
        root(&storage, &format!("UPDATE type::record('workspaces', '{}') SET last_actor_kind = 'AI', \
            last_job_id = 'job' RETURN NONE;", first.bindings.external)).await;
        assert!(strict_receipts(&storage, &first).await.is_empty(), "the receipt admits an AI");

        drop((operations, first, storage));
        backend.close_and_remove().await.expect("remove the store");
    }

    async fn strict_receipts(
        storage: &SurrealStorage, original: &FirstOwnerWorkspaceOriginal,
    ) -> Vec<FirstOwnerWorkspaceReceipt> {
        storage.test_admin_query_bound(FIRST_OWNER_WORKSPACE_READ_STRICT.to_owned(), original.bindings.clone())
            .await.expect("root statement runs").check().expect("root statement is accepted")
            .take(0).expect("the receipts")
    }

    /// Red at the state before this change: the creation after the deletion ended at `transaction_receipt`, and the
    /// database answered `false` for both forms. The refusals held before as well. They would go red if
    /// `fn::mt120_workspace_create` answered a further creation without the account, the role or the stored original.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_creates_a_workspace_after_the_only_one_was_deleted_and_nobody_else_does() {
        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let owner = set_up_owner(&storage).await;
        assert_eq!(owner.database_admits(&storage).await, [false, false], "nothing further before the first claim");
        let first = owner.create(&storage, "first").await.expect("the first workspace");
        owner.delete(&storage, &first.id).await;
        assert!(owner.names(&storage).await.is_empty(), "the only workspace is gone");
        assert_eq!(owner.database_admits(&storage).await, [true, true]);

        for role in ["Owner", "Member"] {
            let other = linked_account_login(&storage, role).await;
            assert_eq!(other.create(&storage, "foreign").await.unwrap_err(), ("origin", "invalid_input"),
                "another account of the role {role} does not see the origin");
            assert_eq!(other.database_admits(&storage).await, [false, false], "role {role}");
        }

        owner.create(&storage, "second").await.expect("a workspace after the only one was deleted");
        assert_eq!(owner.names(&storage).await, ["second"]);

        root(&storage, "UPDATE first_owner_administration_origins:primary \
            SET first_workspace_original.name = 'another name' RETURN NONE;").await;
        assert_eq!(owner.database_admits(&storage).await, [false, false], "the stored original differs from the origin");
        assert_eq!(owner.create(&storage, "damaged").await.unwrap_err().0, "claim_write",
            "the database refuses the rows of a creation with a damaged original");
        root(&storage, "UPDATE first_owner_administration_origins:primary \
            SET first_workspace_original = NONE RETURN NONE;").await;
        assert_eq!(owner.create(&storage, "without original").await.unwrap_err(), ("transaction_receipt", "invalid_input"));
        assert_eq!(owner.names(&storage).await, ["second"], "the refused creations left nothing");

        drop(storage);
        backend.close_and_remove().await.expect("remove the store");
    }

    fn is_pending<T>(result: Result<T, ResourceAuthorityError>, operation: &FirstOwnerWorkspaceCreationOperation) -> bool {
        matches!(result, Err(ResourceAuthorityError::Storage(
            SurrealStorageError::TransactionSettlementPending { operation_id },
        )) if operation_id == operation.original.operation_id)
    }

    /// Red at the state before this change: the first of the two drains that the shutdown runs failed on the refused
    /// creations. What the caller of a refused creation gets held before as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refused_creations_do_not_block_the_shutdown() {
        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let owner = set_up_owner(&storage).await;
        let first = owner.create(&storage, "first").await.expect("the first workspace");
        // While the first workspace exists, the database does not look at the stored original.
        owner.delete(&storage, &first.id).await;
        let other = linked_account_login(&storage, "Member").await;
        root(&storage, "UPDATE first_owner_administration_origins:primary \
            SET first_workspace_original.name = 'another name' RETURN NONE;").await;

        // Refused by the product inside the transaction, by the database at the rows of the creation, and by the
        // database at the sign-in before the transaction.
        for (login, phase) in [(&other, "origin"), (&owner, "claim_write"), (&owner, "transaction_worker")] {
            if phase == "transaction_worker" {
                assert!(owner.names(&storage).await.is_empty(), "the refused creations left nothing");
                storage.logout_local_account(&owner.context).await.expect("the owner logs out");
            }
            let operation = storage.begin_account_workspace_creation(
                &login.context, &login.creation_scope(), NewWorkspace { name: "refused".to_owned() },
            ).await.expect("the operation starts");
            let FirstOwnerWorkspaceObservation::Complete(result) = operation.wait().await else {
                panic!("the creation worker did not finish");
            };
            assert_eq!(result.as_ref().as_ref().err().map(|failure| failure.phase), Some(phase));
            assert!(is_pending(operation.workspace().await, &operation), "the caller's answer is unchanged");
        }

        storage.drain_member_password_login_operations().await.expect("refused creations are settled");
        storage.drain_member_session_exchange_operations().await.expect("no exchange is open");

        drop(storage);
        backend.close_and_remove().await.expect("remove the store");
    }

    /// The outcome of one retained creation is replaced by each kind of failure. The settled ones are red at the state
    /// before this change. The others held before, and go red if the drain accepts a failure that proves nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_creation_with_an_unknown_outcome_fails_the_shutdown() {
        type Storage = SurrealStorageError;
        let backend = crate::storage::tests::embedded_test_backend().await.expect("isolated store");
        let storage = backend.storage.clone();
        let owner = set_up_owner(&storage).await;
        let operation = storage.begin_account_workspace_creation(
            &owner.context, &owner.creation_scope(), NewWorkspace { name: "first".to_owned() },
        ).await.expect("the operation starts");
        operation.workspace().await.expect("the first workspace");
        storage.drain_first_owner_workspace_operations().await.expect("a finished creation is settled");

        let engine = || surrealdb::Error::internal("injected".to_owned());
        let id = operation.original.operation_id;
        let worker = FirstOwnerWorkspaceFailure::from;
        let at = |phase, error: Storage| FirstOwnerWorkspaceFailure::at(phase)(error);
        let failures = [
            (true, worker(Storage::TransactionCancelled)),
            (true, worker(Storage::StatementTimeout { waited_ms: 1 })),
            (true, worker(Storage::TransactionCallbackPanicked)),
            (true, worker(Storage::Database(engine()))),
            (true, at("claim_write", Storage::Database(engine()))),
            (true, at("post_commit_canonical_read", Storage::StatementTimeout { waited_ms: 1 })),
            (true, at("post_commit_receipt", Storage::Database(surrealdb::Error::query(
                "injected".to_owned(), surrealdb::types::QueryError::Cancelled,
            )))),
            (false, worker(Storage::TransactionCommit(engine()))),
            (false, worker(Storage::TransactionCancel(engine()))),
            (false, worker(Storage::TransactionSettlementPending { operation_id: id })),
            (false, worker(Storage::TransactionWorker("injected".to_owned()))),
            (false, worker(Storage::Closed)),
            (false, at("claim_write", Storage::TransactionCancel(engine()))),
            (false, at("diagnostics_reservation", Storage::Database(engine()))),
            // The SDK reports a row that it cannot decode as an internal error: that is an answer that does not match.
            (false, at("post_commit_canonical_read", Storage::Database(engine()))),
            (false, at("post_commit_canonical_read", Storage::InvalidWorkspaceRecord { reason: "injected" })),
            (false, FirstOwnerWorkspaceFailure::invalid_input("post_commit_receipt")),
            (false, FirstOwnerWorkspaceFailure::invalid_input("diagnostics_receipt")),
        ];
        for (settled, failure) in failures {
            let case = format!("{} {}", failure.phase, failure.class());
            *operation.state.lock().await = FirstOwnerWorkspaceState::Observed(
                FirstOwnerWorkspaceObservation::Complete(Arc::new(Err(failure))),
            );
            let drained = storage.drain_first_owner_workspace_operations().await;
            assert_eq!(drained.is_ok(), settled, "{case}");
            assert!(settled || is_pending(drained, &operation), "{case}");
            assert!(is_pending(operation.workspace().await, &operation), "the caller's answer is unchanged: {case}");
        }

        let lost = tokio::spawn(std::future::pending::<()>());
        lost.abort();
        *operation.state.lock().await = FirstOwnerWorkspaceState::Observed(FirstOwnerWorkspaceObservation::Join(
            Arc::new(lost.await.expect_err("the worker was aborted")),
        ));
        assert!(is_pending(storage.drain_member_password_login_operations().await, &operation), "a lost worker");

        drop((operation, storage));
        backend.close_and_remove().await.expect("remove the store");
    }
}
