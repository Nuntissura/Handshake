//! Which rows of a workspace a signed-in person may read, worked out from their grants.
//!
//! The store asks the select permission of a table for every row that a statement looks at, some milliseconds each, so a
//! look through a whole workspace in the name of the reader takes longer than the app waits. Here the store owner reads
//! the login, its grants and the resources once and applies the same conditions to all rows together. A search then looks
//! at the texts of these rows only, and reads what it returns once more in the name of the reader. A graph has too many
//! rows for that second read: it returns the rows that this file worked out.
//!
//! The conditions are those of schema.surql: `fn::mt109_has_grant`, `fn::mt109_has_workspace_access`,
//! `fn::mt109_source_read`, `fn::mt120_document_access`, `fn::mt120_loom_block_access`, `fn::mt120_index_source_read`,
//! `fn::mt120_entity_read`, `fn::mt120_loom_endpoint_access` and the select permissions of `loom_blocks`, `loom_edges`,
//! `loom_block_knowledge_bridge`, `knowledge_rich_documents` and `knowledge_entities`. A change there needs the same change here; the test at the end compares both.

use std::collections::{HashMap, HashSet};

use surrealdb::types::{RecordId, RecordIdKey, SurrealValue, Value as StoredValue};

use super::{SurrealDataContext, SurrealStorage, SurrealStorageError};

/// How many records one statement names.
const RECORDS_PER_READ: usize = 500;

/// Runs one read as the store owner, also inside the operation of a signed-in person.
pub(super) async fn owner_rows<R, B>(
    storage: &SurrealStorage,
    statement: &'static str,
    bindings: B,
) -> Result<Vec<R>, SurrealStorageError>
where
    R: SurrealValue + Send + 'static,
    B: SurrealValue + Send + 'static,
{
    let read = storage.with_lease(move |client| {
        Box::pin(async move {
            let owner = SurrealDataContext {
                client,
                transaction: None,
            };
            owner.query_values(statement, bindings).await
        })
    });
    let wait = storage.effective_statement_timeout();
    tokio::time::timeout(wait, read).await.unwrap_or_else(|_| {
        Err(SurrealStorageError::StatementTimeout {
            waited_ms: wait.as_millis(),
        })
    })
}

#[derive(SurrealValue)]
struct RecordsBinding {
    workspace: RecordId,
    records: Vec<RecordId>,
}

/// The rows of `ids` as the store owner. The statement names them `$records`, and the workspace `$workspace`.
pub(super) async fn owner_records<R>(
    storage: &SurrealStorage,
    statement: &'static str,
    workspace_id: &str,
    table: &str,
    ids: &[String],
) -> Result<Vec<R>, SurrealStorageError>
where
    R: SurrealValue + Send + 'static,
{
    let mut rows = Vec::with_capacity(ids.len());
    for ids in ids.chunks(RECORDS_PER_READ) {
        let records = ids
            .iter()
            .map(|id| RecordId::new(table, id.clone()))
            .collect();
        let bindings = RecordsBinding {
            workspace: RecordId::new("workspaces", workspace_id.to_owned()),
            records,
        };
        rows.extend(owner_rows(storage, statement, bindings).await?);
    }
    Ok(rows)
}

#[derive(SurrealValue)]
struct LoginBinding {
    login: RecordId,
}

#[derive(SurrealValue)]
struct SessionRow {
    live: bool,
    account_id: RecordId,
    principal_id: RecordId,
    access_space_id: RecordId,
    policy_version: i64,
    delegation_chain: Vec<String>,
    session_capabilities: Vec<String>,
    principal_capabilities: Vec<String>,
}

#[derive(SurrealValue)]
struct GrantsBinding {
    account: RecordId,
    principal: RecordId,
    space: RecordId,
    chain: Vec<String>,
    policy: i64,
}

#[derive(SurrealValue)]
struct GrantRow {
    resource_id: RecordId,
    actions: Vec<String>,
    capability_ids: Vec<String>,
    policy_version: i64,
}

#[derive(SurrealValue)]
struct ResourcesBinding {
    account: RecordId,
    space: RecordId,
}

#[derive(SurrealValue)]
struct ResourceRow {
    id: RecordId,
    resource_kind: String,
    external_resource_id: String,
    parent_resource_id: Option<RecordId>,
    created_by_principal_id: RecordId,
    policy_version: i64,
}

#[derive(SurrealValue)]
struct PrincipalsBinding {
    principals: Vec<RecordId>,
}

/// The rows of one workspace that a reader may read, by the branches of the select permissions.
#[derive(Debug, Default)]
pub(super) struct ReadableRows {
    /// Blocks without a document.
    pub(super) blocks: Vec<String>,
    /// Notes of a document, as long as the block has the text of the document.
    pub(super) notes: Vec<String>,
    /// Notes of a document that the reader may change.
    pub(super) edited_notes: Vec<String>,
    /// All saved views of the workspace.
    pub(super) saved_views: bool,
    pub(super) documents: Vec<String>,
    sources: HashSet<String>,
    /// Blocks (`fn::mt120_loom_block_access`) and documents (`fn::mt120_document_access`) readable as files.
    file_blocks: HashSet<String>,
    file_documents: HashSet<String>,
}

struct Rights {
    session_capabilities: Vec<String>,
    principal_capabilities: Vec<String>,
    grants: HashMap<RecordId, Vec<GrantRow>>,
}

impl Rights {
    /// `fn::mt109_has_grant` for a resource that is active, of the reader's account and space, and of an enabled creator.
    fn grant(&self, resource: &ResourceRow, action: &str, capability: &str) -> bool {
        let delegated = |capabilities: &[String]| {
            capabilities
                .iter()
                .any(|held| held == "*" || held == capability)
        };
        delegated(&self.session_capabilities)
            && delegated(&self.principal_capabilities)
            && self.grants.get(&resource.id).is_some_and(|grants| {
                grants.iter().any(|grant| {
                    resource.policy_version <= grant.policy_version
                        && grant.actions.iter().any(|held| held == action)
                        && grant.capability_ids.iter().any(|held| held == capability)
                })
            })
    }

    fn source_grant(&self, resource: &ResourceRow) -> bool {
        self.grant(resource, "read", "memory.propose")
            || self.grant(resource, "read", "memory.read")
    }
}

impl ReadableRows {
    /// The select permission of `knowledge_sources` for a file or a document of the workspace.
    pub(super) fn reads_source(&self, id: &str) -> bool {
        self.sources.contains(id)
    }
}

/// What the present reader may read in `workspace_id`; `None` when nobody is signed in and the store owner reads.
pub(super) async fn readable_rows(
    storage: &SurrealStorage,
    workspace_id: &str,
) -> Result<Option<ReadableRows>, SurrealStorageError> {
    let Some(scope) = super::current_record_user_scope() else {
        return Ok(None);
    };
    let mut readable = ReadableRows::default();
    let session = owner_rows::<SessionRow, _>(
        storage,
        "SELECT fn::mt109_session_live(id) AS live, account_id, principal_id, access_space_id, policy_version, delegation_chain, delegated_capabilities AS session_capabilities, principal_id.delegated_capabilities AS principal_capabilities FROM $login;",
        LoginBinding {
            login: RecordId::new("authenticated_sessions", scope.session_id),
        },
    )
    .await?
    .pop();
    let Some(session) = session.filter(|session| session.live) else {
        return Ok(Some(readable));
    };
    let mut grants: HashMap<RecordId, Vec<GrantRow>> = HashMap::new();
    for grant in owner_rows::<GrantRow, _>(
        storage,
        "SELECT resource_id, actions, capability_ids, policy_version FROM resource_grants WHERE account_id = $account AND principal_id = $principal AND access_space_id = $space AND delegation_chain = $chain AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND policy_version <= $policy;",
        GrantsBinding {
            account: session.account_id.clone(),
            principal: session.principal_id,
            space: session.access_space_id.clone(),
            chain: session.delegation_chain,
            policy: session.policy_version,
        },
    )
    .await?
    {
        grants.entry(grant.resource_id.clone()).or_default().push(grant);
    }
    let rights = Rights {
        session_capabilities: session.session_capabilities,
        principal_capabilities: session.principal_capabilities,
        grants,
    };
    let mut resources: Vec<ResourceRow> = owner_rows(
        storage,
        "SELECT id, resource_kind, external_resource_id, parent_resource_id, created_by_principal_id, policy_version FROM protected_resources WHERE owner_account_id = $account AND access_space_id = $space AND lifecycle_state = 'active' AND ['workspace', 'rich_document', 'loom_block', 'knowledge_source'] CONTAINS resource_kind;",
        ResourcesBinding {
            account: session.account_id,
            space: session.access_space_id,
        },
    )
    .await?;
    let creators: HashSet<RecordId> = resources
        .iter()
        .map(|resource| resource.created_by_principal_id.clone())
        .collect();
    let enabled: HashSet<RecordId> = owner_rows::<RecordId, _>(
        storage,
        "SELECT VALUE id FROM $principals WHERE status = 'enabled';",
        PrincipalsBinding {
            principals: creators.into_iter().collect(),
        },
    )
    .await?
    .into_iter()
    .collect();
    resources.retain(|resource| enabled.contains(&resource.created_by_principal_id));

    let Some(workspace) = resources.iter().find(|resource| {
        resource.resource_kind == "workspace" && resource.external_resource_id == workspace_id
    }) else {
        return Ok(Some(readable));
    };
    let of_sources = rights.grant(workspace, "read", "memory.read");
    let of_files = rights.grant(workspace, "read", "fs.read");
    readable.saved_views = of_files;
    let in_workspace =
        |resource: &ResourceRow| resource.parent_resource_id.as_ref() == Some(&workspace.id);

    let mut documents = HashSet::new();
    let mut source_documents = HashMap::new();
    for resource in &resources {
        if resource.resource_kind != "rich_document" || !in_workspace(resource) {
            continue;
        }
        let id = &resource.external_resource_id;
        if of_sources && rights.source_grant(resource) {
            source_documents.insert(&resource.id, id);
            documents.insert(id);
        }
        if of_files && rights.grant(resource, "read", "fs.read") {
            readable.notes.push(id.clone());
            readable.file_documents.insert(id.clone());
            documents.insert(id);
        }
        if of_files && rights.grant(resource, "update", "fs.write") {
            readable.edited_notes.push(id.clone());
        }
    }
    readable.documents = documents.into_iter().cloned().collect();
    for resource in &resources {
        let id = &resource.external_resource_id;
        match resource.resource_kind.as_str() {
            "loom_block" if in_workspace(resource) => {
                let as_file = of_files && rights.grant(resource, "read", "fs.read");
                if as_file {
                    readable.file_blocks.insert(id.clone());
                }
                if as_file || (of_sources && rights.source_grant(resource)) {
                    readable.blocks.push(id.clone());
                }
            }
            "loom_block" => {
                let of_its_document = resource
                    .parent_resource_id
                    .as_ref()
                    .is_some_and(|parent| source_documents.get(parent) == Some(&id));
                if of_its_document && of_sources && rights.source_grant(resource) {
                    readable.notes.push(id.clone());
                }
            }
            "knowledge_source" if in_workspace(resource) => {
                if of_sources && rights.source_grant(resource) {
                    readable.sources.insert(id.clone());
                }
            }
            _ => {}
        }
    }
    Ok(Some(readable))
}

#[derive(SurrealValue)]
struct WorkspaceBinding {
    workspace: RecordId,
}

/// The blocks of the workspace that the reader may read, each once.
pub(super) async fn owner_blocks<R>(
    storage: &SurrealStorage,
    workspace_id: &str,
    readable: Option<&ReadableRows>,
    id: impl Fn(&R) -> &str,
) -> Result<Vec<R>, SurrealStorageError>
where
    R: SurrealValue + Send + 'static,
{
    let workspace = || WorkspaceBinding {
        workspace: RecordId::new("workspaces", workspace_id.to_owned()),
    };
    let Some(readable) = readable else {
        return owner_rows(
            storage,
            "SELECT * FROM loom_blocks WHERE workspace_id = $workspace;",
            workspace(),
        )
        .await;
    };
    let mut found: Vec<R> = Vec::new();
    for (statement, ids) in [
        (
            "SELECT * FROM $records WHERE workspace_id = $workspace AND source_rich_document_id = NONE;",
            &readable.blocks,
        ),
        (
            "SELECT * FROM $records WHERE workspace_id = $workspace AND source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256;",
            &readable.notes,
        ),
        (
            "SELECT * FROM $records WHERE workspace_id = $workspace AND source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE;",
            &readable.edited_notes,
        ),
    ] {
        // Most notes may be read and changed: the second look is only for those that the first one did not give.
        let ids: Vec<String> = {
            let known: HashSet<&str> = found.iter().map(&id).collect();
            ids.iter().filter(|id| !known.contains(id.as_str())).cloned().collect()
        };
        found.extend(owner_records::<R>(storage, statement, workspace_id, "loom_blocks", &ids).await?);
    }
    if readable.saved_views {
        found.extend(
            owner_rows::<R, _>(
                storage,
                "SELECT * FROM loom_blocks WHERE workspace_id = $workspace AND content_type = 'view_def' AND source_rich_document_id = NONE;",
                workspace(),
            )
            .await?,
        );
    }
    let mut seen = HashSet::new();
    found.retain(|row| seen.insert(id(row).to_owned()));
    Ok(found)
}

/// The tag hubs of the workspace that the reader may read. A tag hub is always a block without a document.
pub(super) async fn owner_tag_hubs<R>(
    storage: &SurrealStorage,
    workspace_id: &str,
    readable: Option<&ReadableRows>,
) -> Result<Vec<R>, SurrealStorageError>
where
    R: SurrealValue + Send + 'static,
{
    if let Some(readable) = readable {
        return owner_records(
            storage,
            "SELECT * FROM $records WHERE workspace_id = $workspace AND source_rich_document_id = NONE AND content_type = 'tag_hub';",
            workspace_id,
            "loom_blocks",
            &readable.blocks,
        )
        .await;
    }
    owner_rows(
        storage,
        "SELECT * FROM loom_blocks WHERE workspace_id = $workspace AND content_type = 'tag_hub';",
        WorkspaceBinding {
            workspace: RecordId::new("workspaces", workspace_id.to_owned()),
        },
    )
    .await
}

/// What the select permission of `loom_edges` asks about a connection.
#[derive(SurrealValue)]
struct EdgeEnds {
    edge_id: String,
    edge_type: String,
    source_block_id: RecordId,
    target_block_id: RecordId,
    source_block_document: Option<RecordId>,
    target_block_document: Option<RecordId>,
    source_document_id: Option<String>,
    last_actor_kind: String,
    last_actor_id: Option<String>,
    edit_event_id: String,
}

impl ReadableRows {
    /// Only what belongs to the blocks `ids`, for a read of these blocks. All saved views stay.
    pub(super) fn among(&self, ids: &HashSet<&str>) -> Self {
        let only = |all: &[String]| {
            all.iter()
                .filter(|id| ids.contains(id.as_str()))
                .cloned()
                .collect()
        };
        Self {
            blocks: only(&self.blocks),
            notes: only(&self.notes),
            edited_notes: only(&self.edited_notes),
            saved_views: self.saved_views,
            ..Self::default()
        }
    }

    /// `fn::mt120_loom_endpoint_access` with `read` and `fs.read`, for a block of the workspace.
    fn endpoint(&self, block: &RecordId, document: Option<&RecordId>) -> bool {
        text_key(block).is_some_and(|block| match document {
            None => self.file_blocks.contains(block),
            Some(document) => {
                text_key(document) == Some(block) && self.file_documents.contains(block)
            }
        })
    }

    /// The select permission of `loom_edges`, for two blocks of the workspace.
    fn edge(&self, edge: &EdgeEnds) -> bool {
        const OF_DOCUMENT_LINKS: &str = "knowledge_rich_document_backlink_projection";
        let target_document = edge.target_block_document.as_ref();
        if edge.last_actor_id.as_deref() != Some(OF_DOCUMENT_LINKS) {
            return self.endpoint(&edge.source_block_id, edge.source_block_document.as_ref())
                && self.endpoint(&edge.target_block_id, target_document);
        }
        let Some(source_document) = edge.source_document_id.as_deref() else {
            return false;
        };
        edge.source_block_document.as_ref().and_then(text_key) == Some(source_document)
            && edge.edge_type == "mention"
            && edge.last_actor_kind == "SYSTEM"
            && edge.edge_id.starts_with("KDLNK-")
            && edge.edit_event_id == "00000000-0000-0000-0000-000000000000"
            && self.file_documents.contains(source_document)
            && match target_document.map(text_key) {
                Some(document) => document.is_some_and(|id| self.file_documents.contains(id)),
                None => self.endpoint(&edge.target_block_id, None),
            }
    }
}

/// The connections between blocks of the workspace that the reader may read.
pub(super) async fn owner_edges<R: SurrealValue>(
    storage: &SurrealStorage,
    workspace_id: &str,
    readable: Option<&ReadableRows>,
) -> Result<Vec<R>, SurrealStorageError> {
    let workspace = WorkspaceBinding {
        workspace: RecordId::new("workspaces", workspace_id.to_owned()),
    };
    let statement = if readable.is_some() {
        "SELECT *, source_block_id.source_rich_document_id AS source_block_document, target_block_id.source_rich_document_id AS target_block_document FROM loom_edges WHERE workspace_id = $workspace AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id;"
    } else {
        "SELECT * FROM loom_edges WHERE workspace_id = $workspace;"
    };
    let mut edges = Vec::new();
    for row in owner_rows::<StoredValue, _>(storage, statement, workspace).await? {
        if let Some(readable) = readable {
            let ends = EdgeEnds::from_value(row.clone())?;
            if !readable.edge(&ends) {
                continue;
            }
        }
        edges.push(R::from_value(row)?);
    }
    Ok(edges)
}

#[derive(SurrealValue)]
struct BlockEntityRow {
    block_id: RecordId,
    entity_id: RecordId,
    document: Option<RecordId>,
    content_type: Option<String>,
    in_workspace: bool,
}

/// The entity of each of the blocks `ids`, by the select permission of `loom_block_knowledge_bridge`.
pub(super) async fn owner_block_entities(
    storage: &SurrealStorage,
    workspace_id: &str,
    readable: Option<&ReadableRows>,
    ids: &[String],
) -> Result<HashMap<String, String>, SurrealStorageError> {
    let rows: Vec<BlockEntityRow> = owner_records(
        storage,
        "SELECT block_id, entity_id, block_id.source_rich_document_id AS document, block_id.content_type AS content_type, (block_id.workspace_id = workspace_id) AS in_workspace FROM $records WHERE workspace_id = $workspace;",
        workspace_id,
        "loom_block_knowledge_bridge",
        ids,
    )
    .await?;
    let may_read = |row: &BlockEntityRow, block: &str| {
        readable.is_none_or(|readable| {
            readable.file_blocks.contains(block)
                || (row.in_workspace
                    && ((readable.saved_views && row.content_type.as_deref() == Some("view_def"))
                        || (row.document.as_ref().and_then(text_key) == Some(block)
                            && readable.file_documents.contains(block))))
        })
    };
    Ok(rows
        .iter()
        .filter_map(|row| {
            let (block, entity) = (text_key(&row.block_id)?, text_key(&row.entity_id)?);
            may_read(row, block).then(|| (block.to_owned(), entity.to_owned()))
        })
        .collect())
}

#[derive(SurrealValue)]
struct EntityKindBinding {
    workspace: RecordId,
    kind: String,
}

#[derive(SurrealValue)]
struct EntitySourceRow {
    id: RecordId,
    primary_source_id: Option<RecordId>,
}

#[derive(SurrealValue)]
struct EntitiesBinding {
    entities: Vec<RecordId>,
}

#[derive(SurrealValue)]
struct EvidenceRow {
    entity_id: RecordId,
    source_id: Option<RecordId>,
}

fn text_key(record: &RecordId) -> Option<&str> {
    match &record.key {
        RecordIdKey::String(key) => Some(key),
        _ => None,
    }
}

/// The ids of the active entities of `kind` that the reader may read: those whose source, and the source of every place
/// where they were found, the reader may read. Not for `loom_block` and for the node of a module
/// (`fn::mt167_module_node`), which have other conditions.
pub(super) async fn readable_entities(
    storage: &SurrealStorage,
    workspace_id: &str,
    readable: Option<&ReadableRows>,
    kind: &str,
) -> Result<Vec<String>, SurrealStorageError> {
    let mut entities: Vec<EntitySourceRow> = owner_rows(
        storage,
        "SELECT id, primary_source_id FROM knowledge_entities WHERE workspace_id = $workspace AND entity_kind = $kind AND lifecycle_state = 'active';",
        EntityKindBinding {
            workspace: RecordId::new("workspaces", workspace_id.to_owned()),
            kind: kind.to_owned(),
        },
    )
    .await?;
    if let Some(readable) = readable {
        let mut evidence: HashMap<RecordId, Vec<Option<RecordId>>> = HashMap::new();
        let granted = |source: &Option<RecordId>| {
            source
                .as_ref()
                .and_then(text_key)
                .is_some_and(|source| readable.sources.contains(source))
        };
        entities.retain(|entity| granted(&entity.primary_source_id));
        for entities in entities.chunks(RECORDS_PER_READ) {
            let rows: Vec<EvidenceRow> = owner_rows(
                storage,
                "SELECT entity_id, span_id.source_id AS source_id FROM knowledge_entity_spans WHERE entity_id IN $entities;",
                EntitiesBinding {
                    entities: entities.iter().map(|entity| entity.id.clone()).collect(),
                },
            )
            .await?;
            for row in rows {
                evidence
                    .entry(row.entity_id)
                    .or_default()
                    .push(row.source_id);
            }
        }
        for entity in &entities {
            evidence
                .entry(entity.id.clone())
                .or_default()
                .push(entity.primary_source_id.clone());
        }
        let named: HashSet<String> = evidence
            .values()
            .flatten()
            .flatten()
            .filter_map(text_key)
            .filter(|source| readable.sources.contains(*source))
            .map(str::to_owned)
            .collect();
        let sources: HashSet<RecordId> = owner_records::<RecordId>(
            storage,
            "SELECT VALUE id FROM $records WHERE workspace_id = $workspace AND source_kind IN ['file', 'rich_document'];",
            workspace_id,
            "knowledge_sources",
            &named.into_iter().collect::<Vec<_>>(),
        )
        .await?
        .into_iter()
        .collect();
        entities.retain(|entity| {
            evidence[&entity.id].iter().all(|source| {
                source
                    .as_ref()
                    .is_some_and(|source| sources.contains(source))
            })
        });
    }
    Ok(entities
        .iter()
        .filter_map(|entity| text_key(&entity.id).map(str::to_owned))
        .collect())
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
pub(super) mod tests {
    //! The rows that this file works out are the rows that the select permissions of the store give the same reader.
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::super::resource_authority::{
        ProvisionedIdentity, RecordUserScope, ResourceAction, ResourceGrantSpec, ResourceKind,
    };
    use super::*;
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture as Login;

    #[derive(Debug, Default, PartialEq)]
    struct Rows {
        blocks: BTreeSet<String>,
        documents: BTreeSet<String>,
        entities: BTreeSet<String>,
        edges: BTreeSet<String>,
        /// The blocks whose entity may be read.
        with_entity: BTreeSet<String>,
    }

    #[derive(SurrealValue)]
    struct BlockId {
        block_id: String,
    }

    #[derive(SurrealValue)]
    struct EdgeId {
        edge_id: String,
    }

    pub(in crate::storage::surreal) async fn change(storage: &SurrealStorage, statement: &str, bindings: serde_json::Value) {
        storage
            .test_admin_query_bound(statement.to_owned(), bindings)
            .await
            .and_then(|answer| Ok(answer.check()?))
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }

    pub(in crate::storage::surreal) async fn resource_id(storage: &SurrealStorage, kind: ResourceKind, id: &str) -> String {
        owner_rows::<String, _>(
            storage,
            "SELECT VALUE record::id(id) FROM protected_resources WHERE resource_kind = $kind AND external_resource_id = $id;",
            json!({"kind": kind.as_str(), "id": id}),
        )
        .await
        .expect("read the resource")
        .pop()
        .unwrap_or_else(|| panic!("{} {id} is a resource", kind.as_str()))
    }

    pub(in crate::storage::surreal) async fn give(
        reader: &Login,
        kind: ResourceKind,
        id: &str,
        action: ResourceAction,
        capabilities: &[&str],
    ) -> String {
        let storage = &reader.storage;
        let spec = ResourceGrantSpec {
            principal_id: reader.identity.principal_id.clone(),
            resource_id: resource_id(storage, kind, id).await,
            actions: vec![action],
            capability_ids: capabilities.iter().map(|name| (*name).to_owned()).collect(),
            expires_at: None,
            delegation_chain: Vec::new(),
        };
        storage
            .grant_resource(
                &reader.identity.account_id,
                &reader.identity.access_space_id,
                spec,
            )
            .await
            .expect("give a right")
            .grant_id
    }

    async fn note(owner: &Login, title: &str) -> String {
        owner
            .workspace_create()
            .await
            .expect("the owner may create")
            .create_loom_note(title)
            .await
            .expect("create a note")
    }

    /// What `reader` reads: worked out here, and by the store itself for a plain read. Both must agree.
    async fn rows(reader: &Login, case: &str) -> Rows {
        let storage = &reader.storage;
        let identity = &reader.identity;
        let workspace = identity.workspace_id.as_str();
        let scope = RecordUserScope {
            grant_id: None,
            workspace_id: Some(workspace.to_owned()),
            session_token: identity.session_token.clone(),
            channel_binding_hash: Some(identity.channel_binding_hash.clone()),
            resource_id: resource_id(storage, ResourceKind::Workspace, workspace).await,
            session_id: identity.session_id.clone(),
            capability_id: "fs.read".to_owned(),
            action: ResourceAction::Read,
        };
        let worked_out = storage
            .with_record_user_scope(scope.clone(), async {
                let readable = readable_rows(storage, workspace)
                    .await?
                    .expect("somebody is signed in");
                let blocks = owner_blocks::<BlockId>(storage, workspace, Some(&readable), |row| {
                    row.block_id.as_str()
                })
                .await?;
                let count = blocks.len();
                let blocks: BTreeSet<String> = blocks.into_iter().map(|row| row.block_id).collect();
                assert_eq!(blocks.len(), count, "{case}: every block once");
                let documents = owner_records::<String>(
                    storage,
                    "SELECT VALUE rich_document_id FROM $records WHERE workspace_id = $workspace AND deleted_at = NONE;",
                    workspace,
                    "knowledge_rich_documents",
                    &readable.documents,
                )
                .await?;
                let entities =
                    readable_entities(storage, workspace, Some(&readable), "symbol").await?;
                let edges = owner_edges::<EdgeId>(storage, workspace, Some(&readable)).await?;
                let every_block = owner_blocks::<BlockId>(storage, workspace, None, |row| {
                    row.block_id.as_str()
                })
                .await?;
                let every_block: Vec<String> =
                    every_block.into_iter().map(|row| row.block_id).collect();
                let with_entity =
                    owner_block_entities(storage, workspace, Some(&readable), &every_block).await?;
                Ok::<_, SurrealStorageError>(Rows {
                    blocks,
                    documents: documents.into_iter().collect(),
                    entities: entities.into_iter().collect(),
                    edges: edges.into_iter().map(|row| row.edge_id).collect(),
                    with_entity: with_entity.into_keys().collect(),
                })
            })
            .await
            .unwrap_or_else(|error| panic!("{case}: work out the rows: {error}"));

        let named = json!({"id": workspace});
        let read = storage
            .with_record_user_scope(
                scope,
                storage.with_data_operation(move |database| {
                    Box::pin(async move {
                        let ids = |rows: Vec<String>| rows.into_iter().collect::<BTreeSet<_>>();
                        Ok(Rows {
                            blocks: ids(database.query_values("SELECT VALUE block_id FROM loom_blocks WHERE workspace_id = type::record('workspaces', $id);", named.clone()).await?),
                            documents: ids(database.query_values("SELECT VALUE rich_document_id FROM knowledge_rich_documents WHERE workspace_id = type::record('workspaces', $id) AND deleted_at = NONE;", named.clone()).await?),
                            entities: ids(database.query_values("SELECT VALUE entity_id FROM knowledge_entities WHERE workspace_id = type::record('workspaces', $id) AND entity_kind = 'symbol' AND lifecycle_state = 'active';", named.clone()).await?),
                            edges: ids(database.query_values("SELECT VALUE edge_id FROM loom_edges WHERE workspace_id = type::record('workspaces', $id);", named.clone()).await?),
                            with_entity: ids(database.query_values("SELECT VALUE record::id(block_id) FROM loom_block_knowledge_bridge WHERE workspace_id = type::record('workspaces', $id);", named).await?),
                        })
                    })
                }),
            )
            .await;
        // The store refuses the sign-in of an ended login: it reads nothing.
        let read = read.unwrap_or_default();
        assert_eq!(worked_out, read, "{case}: left worked out, right read");
        worked_out
    }

    fn set(ids: &[&String]) -> BTreeSet<String> {
        ids.iter().map(|id| (*id).clone()).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_worked_out_rows_are_the_rows_that_the_store_gives_the_reader() {
        use ResourceAction::{Read, Update};
        use ResourceKind::{KnowledgeSource, LoomBlock, RichDocument, Workspace};

        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("isolated store");
        let storage = backend.storage.clone();
        let owner = Box::pin(Login::create(&storage, "readable-rows", &[]))
            .await
            .expect("signed-in owner");
        let reader = Box::pin(owner.colleague("reader")).await.expect("reader");
        let gone = Box::pin(owner.colleague("gone"))
            .await
            .expect("a third person");
        let workspace = owner.identity.workspace_id.clone();
        let root = resource_id(&storage, Workspace, &workspace).await;
        let creator = ProvisionedIdentity {
            account_id: owner.identity.account_id.clone(),
            principal_id: owner.identity.principal_id.clone(),
            access_space_id: owner.identity.access_space_id.clone(),
        };

        // Blocks without a document: three may be read, the others each miss one condition.
        let [by_file, by_memory, by_proposal] = [
            note(&owner, "file").await,
            note(&owner, "memory").await,
            note(&owner, "proposal").await,
        ];
        give(&reader, LoomBlock, &by_file, Read, &["fs.read"]).await;
        give(&reader, LoomBlock, &by_memory, Read, &["memory.read"]).await;
        give(&reader, LoomBlock, &by_proposal, Read, &["memory.propose"]).await;
        note(&owner, "no right").await;
        let other_capability = note(&owner, "other capability").await;
        give(&reader, LoomBlock, &other_capability, Read, &["fs.write"]).await;
        let any_capability = note(&owner, "a star is no capability of a right").await;
        give(&reader, LoomBlock, &any_capability, Read, &["*"]).await;
        let other_action = note(&owner, "other action").await;
        give(
            &reader,
            LoomBlock,
            &other_action,
            Update,
            &["fs.read", "fs.write"],
        )
        .await;
        for (title, change_of_grant) in [
            ("expired", "expires_at = time::now() - 1h"),
            ("other chain", "delegation_chain = ['somebody']"),
            ("newer than the login", "policy_version = 99"),
        ] {
            let block = note(&owner, title).await;
            let grant = give(&reader, LoomBlock, &block, Read, &["fs.read"]).await;
            let statement =
                format!("UPDATE type::record('resource_grants', $id) SET {change_of_grant};");
            change(&storage, &statement, json!({"id": grant})).await;
        }
        let revoked = note(&owner, "revoked").await;
        let grant = give(&reader, LoomBlock, &revoked, Read, &["fs.read"]).await;
        storage
            .revoke_grant(&grant)
            .await
            .expect("take the right back");
        for (title, change_of_resource) in [
            ("inactive", "lifecycle_state = 'quarantined'"),
            ("newer than the right", "policy_version = 99"),
            ("without its workspace", "parent_resource_id = NONE"),
            (
                "of a disabled person",
                "created_by_principal_id = type::record('principals', $gone)",
            ),
        ] {
            let block = note(&owner, title).await;
            give(&reader, LoomBlock, &block, Read, &["fs.read"]).await;
            let statement = format!(
                "UPDATE type::record('protected_resources', $id) SET {change_of_resource};"
            );
            let id = resource_id(&storage, LoomBlock, &block).await;
            let bindings = json!({"id": id, "gone": gone.identity.principal_id});
            change(&storage, &statement, bindings).await;
        }
        change(
            &storage,
            "UPDATE type::record('principals', $id) SET status = 'disabled';",
            json!({"id": gone.identity.principal_id}),
        )
        .await;
        let view = uuid::Uuid::now_v7().to_string();
        let create = owner
            .workspace_create()
            .await
            .expect("the owner may create");
        create
            .create_loom_view(&view, "a view")
            .await
            .expect("create a view");

        // Documents with their notes.
        let mut documents = Vec::new();
        for title in [
            "read",
            "changed",
            "memory",
            "half",
            "deleted",
            "older",
            "older changed",
        ] {
            documents.push(
                owner
                    .create_document(title)
                    .await
                    .expect("create a document"),
            );
        }
        let [read, changed, memory, half, deleted, older, older_changed] = &documents[..] else {
            unreachable!("seven documents");
        };
        for document in [read, deleted, older] {
            give(&reader, RichDocument, document, Read, &["fs.read"]).await;
        }
        for document in [changed, older_changed] {
            give(&reader, RichDocument, document, Update, &["fs.write"]).await;
        }
        for document in [memory, half] {
            give(&reader, RichDocument, document, Read, &["memory.read"]).await;
        }
        let parent = resource_id(&storage, RichDocument, memory).await;
        let block = storage
            .register_protected_resource(&creator, LoomBlock, memory, Some(&parent), "private")
            .await
            .expect("the note of a document as a resource");
        change(
            &storage,
            "UPDATE type::record('protected_resources', $id) SET parent_resource_id = type::record('protected_resources', $parent);",
            json!({"id": block.resource_id, "parent": parent}),
        )
        .await;
        give(&reader, LoomBlock, memory, Read, &["memory.read"]).await;
        change(
            &storage,
            "UPDATE type::record('knowledge_rich_documents', $id) SET deleted_at = time::now();",
            json!({"id": deleted}),
        )
        .await;
        for document in [older, older_changed] {
            change(
                &storage,
                "UPDATE type::record('loom_blocks', $id) SET content_hash = $hash;",
                json!({"id": document, "hash": "0".repeat(64)}),
            )
            .await;
        }

        // Entities: the reader has the first source only.
        for source in ["source-open", "source-hidden"] {
            change(
                &storage,
                "CREATE type::record('knowledge_sources', $id) SET source_id = $id, workspace_id = type::record('workspaces', $workspace), source_kind = 'file', content_hash = $hash; CREATE type::record('knowledge_spans', $id) SET span_id = $id, source_id = type::record('knowledge_sources', $id), span_kind = 'text', range_start = 0, range_end = 1, content_sha256 = $hash, parser_version = '1';",
                json!({"id": source, "workspace": workspace, "hash": "1".repeat(64)}),
            )
            .await;
            storage
                .register_protected_resource(
                    &creator,
                    KnowledgeSource,
                    source,
                    Some(&root),
                    "private",
                )
                .await
                .expect("a source as a resource");
        }
        give(
            &reader,
            KnowledgeSource,
            "source-open",
            Read,
            &["memory.read"],
        )
        .await;
        for (entity, source, spans) in [
            ("entity-open", Some("source-open"), vec!["source-open"]),
            ("entity-unproven", Some("source-open"), vec![]),
            (
                "entity-hidden-proof",
                Some("source-open"),
                vec!["source-open", "source-hidden"],
            ),
            ("entity-hidden", Some("source-hidden"), vec![]),
            ("entity-without-source", None, vec![]),
        ] {
            change(
                &storage,
                "CREATE type::record('knowledge_entities', $id) SET entity_id = $id, workspace_id = type::record('workspaces', $workspace), entity_kind = 'symbol', entity_key = $id, display_name = $id, primary_source_id = IF $source = NULL { NONE } ELSE { type::record('knowledge_sources', $source) }; FOR $span IN $spans { CREATE knowledge_entity_spans SET entity_id = type::record('knowledge_entities', $id), span_id = type::record('knowledge_spans', $span); };",
                json!({"id": entity, "workspace": workspace, "source": source, "spans": spans}),
            )
            .await;
        }

        // Connections: made by a person, and made from the links of a document (`KDLNK-`), one of these with a wrong mark.
        const BY_PERSON: Option<&str> = None;
        const BY_LINKS: Option<&str> = Some("knowledge_rich_document_backlink_projection");
        for (edge, source, target, by) in [
            ("edge-file-document", &by_file, read, BY_PERSON),
            ("edge-file-memory", &by_file, &by_memory, BY_PERSON),
            ("edge-document-changed", read, changed, BY_PERSON),
            ("edge-view-file", &view, &by_file, BY_PERSON),
            ("KDLNK-document-document", read, older, BY_LINKS),
            ("KDLNK-document-file", read, &by_file, BY_LINKS),
            ("KDLNK-document-memory", read, memory, BY_LINKS),
            ("KDLNK-changed-document", changed, read, BY_LINKS),
            ("unmarked-document-file", read, &by_file, BY_LINKS),
        ] {
            change(
                &storage,
                "CREATE type::record('loom_edges', $id) SET edge_id = $id, workspace_id = type::record('workspaces', $workspace), source_block_id = type::record('loom_blocks', $source), target_block_id = type::record('loom_blocks', $target), edge_type = 'mention', created_by = 'user', last_actor_id = $by ?? NONE, source_document_id = IF $by = NULL { NONE } ELSE { $source };",
                json!({"id": edge, "workspace": workspace, "source": source, "target": target, "by": by}),
            )
            .await;
        }

        assert_eq!(
            rows(&reader, "no right on the workspace").await,
            Rows::default()
        );
        let files = give(&reader, Workspace, &workspace, Read, &["fs.read"]).await;
        let of_files = rows(&reader, "files only").await;
        assert_eq!(
            of_files.blocks,
            set(&[&by_file, &view, read, changed, older_changed])
        );
        assert_eq!(of_files.documents, set(&[read, older]));
        assert!(of_files.entities.is_empty());
        assert_eq!(
            of_files.edges,
            [
                "edge-file-document",
                "KDLNK-document-document",
                "KDLNK-document-file"
            ]
            .map(str::to_owned)
            .into_iter()
            .collect()
        );
        give(&reader, Workspace, &workspace, Read, &["memory.read"]).await;
        let all = rows(&reader, "files and memory").await;
        assert_eq!(
            all.blocks,
            set(&[
                &by_file,
                &by_memory,
                &by_proposal,
                &view,
                read,
                changed,
                memory,
                older_changed
            ])
        );
        assert_eq!(all.documents, set(&[read, older, memory, half]));
        let open = ["entity-open", "entity-unproven"].map(str::to_owned);
        assert_eq!(all.entities, open.into_iter().collect());

        // The owner, who made all of it.
        assert!(rows(&owner, "the owner")
            .await
            .blocks
            .is_superset(&all.blocks));

        // A login that the reader delegated to an agent, with the rights that still hold.
        let agent = Box::pin(owner.agent("agent")).await.expect("agent");
        assert_eq!(
            rows(&agent, "an agent without rights").await,
            Rows::default()
        );
        change(
            &storage,
            "LET $parent = type::record('authenticated_sessions', $reader); LET $child = type::record('authenticated_sessions', $agent); LET $chain = array::append($parent.delegation_chain, $child.principal_id.principal_key); LET $given = SELECT * FROM resource_grants WHERE principal_id = $parent.principal_id AND delegation_chain = $parent.delegation_chain AND status = 'active' AND expires_at = NONE AND policy_version <= $parent.policy_version AND resource_id.policy_version <= policy_version AND resource_id.lifecycle_state = 'active' AND resource_id.created_by_principal_id.status = 'enabled' AND !(capability_ids CONTAINS '*'); FOR $grant IN $given { CREATE type::record('resource_grants', 'child-' + record::id($grant.id)) SET account_id = $grant.account_id, principal_id = $child.principal_id, access_space_id = $grant.access_space_id, resource_id = $grant.resource_id, actions = $grant.actions, capability_ids = $grant.capability_ids, delegation_chain = $chain, status = 'active', grant_version = 1, policy_version = $grant.policy_version, expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now(); }; LET $edges = (SELECT VALUE { child_grant_id: type::record('resource_grants', 'child-' + record::id(id)), parent_grant_id: id } FROM $given); UPDATE $child SET authentication_strength = 'local_delegated_opaque', delegation_chain = $chain, parent_session_id = $parent, ancestor_session_ids = [$parent], delegation_grant_edges = $edges, issued_at = $parent.issued_at, expires_at = $parent.expires_at, policy_version = $parent.policy_version;",
            json!({"reader": reader.identity.session_id, "agent": agent.identity.session_id}),
        )
        .await;
        assert_eq!(rows(&agent, "a delegated login").await, all);

        // Rights of the login and of the person bound the grants.
        for (table, id) in [
            ("authenticated_sessions", &reader.identity.session_id),
            ("principals", &reader.identity.principal_id),
        ] {
            let bindings = |capabilities: serde_json::Value| json!({"table": table, "id": id, "capabilities": capabilities});
            let statement =
                "UPDATE type::record($table, $id) SET delegated_capabilities = $capabilities;";
            change(&storage, statement, bindings(json!(["memory.read"]))).await;
            let bounded = rows(&reader, "without the capability for files").await;
            assert_eq!(bounded.blocks, set(&[&by_memory, memory]), "{table}");
            assert_eq!(bounded.entities, all.entities, "{table}");
            change(&storage, statement, bindings(json!(["*"]))).await;
            assert_eq!(rows(&reader, "with every capability").await, all, "{table}");
        }

        storage
            .revoke_grant(&files)
            .await
            .expect("take the right back");
        assert_eq!(
            rows(&agent, "a delegated login whose giver lost a right").await,
            Rows::default()
        );
        let of_memory = rows(&reader, "memory only").await;
        assert_eq!(of_memory.blocks, set(&[&by_memory, &by_proposal, memory]));
        assert_eq!(of_memory.documents, set(&[memory, half]));
        change(
            &storage,
            "UPDATE type::record('authenticated_sessions', $id) SET revoked_at = time::now();",
            json!({"id": reader.identity.session_id}),
        )
        .await;
        assert_eq!(rows(&reader, "an ended login").await, Rows::default());

        drop((owner, reader, gone, agent, create, storage));
        backend.close_and_remove().await.expect("remove the store");
    }
}
