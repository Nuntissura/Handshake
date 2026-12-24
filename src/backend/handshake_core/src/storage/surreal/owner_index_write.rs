//! What a signed-in person writes while a folder with code is indexed: the rights are checked once, then the rows are
//! written as the store owner.
//!
//! The store asks the table rules and the update guards for every row that a statement writes, some milliseconds each,
//! and one code file gives dozens of rows. Here one transaction of the store owner first reads the login, its grants and
//! the stored rows that the portion touches, asks the same conditions once for the workspace and once for each source,
//! and then writes the rows. A portion that misses one condition writes nothing.
//!
//! The conditions are those of schema.surql: `fn::mt109_has_grant`, `fn::mt109_has_workspace_access`,
//! `fn::mt109_source_read`, `fn::mt120_index_source_read`, `fn::mt120_index_source_write`, `fn::mt120_entity_write`,
//! `fn::mt120_edge_write`, `fn::mt120_index_run_access`, `fn::mt120_index_receipt`, `fn::mt120_creator_grant`, and the
//! rules and update guards of the tables of the code index. A change there needs the same change here; the test at the end compares both.
//!
//! An imported module belongs to the workspace and not to one file, so its node has no source
//! (`fn::mt167_module_node`): it needs the rights to create and to update in the workspace instead.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use surrealdb::types::{RecordId, RecordIdKey, SurrealValue, Value as StoredValue};

use super::event_ledger::{LedgerBulkInsert, LedgerWrite};
use super::resource_authority::{OwnedIndexResource, RecordUserScope, ResourceKind};
use super::{SurrealStorage, SurrealTransactionContext};
use crate::storage::{StorageError, StorageResult};

const READ: &str = "memory.read";
const PROPOSE: &str = "memory.propose";
const DELETE: &str = "fs.write";
/// The key of an imported module starts with this.
pub(crate) const MODULE_KEY: &str = "module:";

fn refused() -> StorageError {
    StorageError::Validation("HSK-403-PROTECTED-RESOURCE")
}

/// Another run stored or removed a row since this portion was prepared: the portion is prepared and written again.
fn changed_meanwhile() -> StorageError {
    StorageError::Database(
        "Transaction conflict: Resource busy. This transaction can be retried".to_owned(),
    )
}

fn key(record: &RecordId) -> StorageResult<&str> {
    match &record.key {
        RecordIdKey::String(key) => Ok(key),
        _ => Err(refused()),
    }
}

/// The login whose index run the store owner writes. `None` when nobody is signed in, and inside a transaction of the
/// person, whose rows another transaction would not see: both write with the statements of the person.
pub(crate) fn index_writer() -> Option<RecordUserScope> {
    let own_transaction = super::PROTECTED_TRANSACTION.try_with(|_| ()).is_ok();
    super::current_record_user_scope().filter(|_| !own_transaction)
}

/// What one transaction of an index run writes. `stored` says what the caller found; the transaction looks again.
#[derive(Default)]
pub(crate) struct IndexPortion {
    /// The workspace that the rows name.
    pub(crate) workspace_id: Option<String>,
    /// The run that the rows name.
    pub(crate) run: Option<RecordId>,
    /// The run itself is changed: the rights on all its sources are asked too.
    pub(crate) changes_run: bool,
    pub(crate) sources: Vec<PortionSource>,
    pub(crate) entities: Vec<PortionEntity>,
    pub(crate) edges: Vec<PortionEdge>,
    /// The new places in the text, with their source.
    pub(crate) spans: Vec<(RecordId, RecordId)>,
    /// The entities and the edges that get a link, with the place in the text.
    pub(crate) entity_links: Vec<(RecordId, RecordId)>,
    pub(crate) edge_links: Vec<(RecordId, RecordId)>,
    pub(crate) code_files: Vec<PortionCodeFile>,
    pub(crate) event: Option<LedgerWrite>,
}

pub(crate) struct PortionSource {
    pub(crate) id: RecordId,
    /// The folder and the path of a file that this portion writes; `None` when only its rights count.
    pub(crate) file: Option<(RecordId, String)>,
    pub(crate) stored: bool,
}

pub(crate) struct PortionEntity {
    pub(crate) id: RecordId,
    pub(crate) kind: String,
    pub(crate) key: String,
    pub(crate) primary_source: Option<RecordId>,
    pub(crate) stored: bool,
}

pub(crate) struct PortionEdge {
    pub(crate) id: RecordId,
    pub(crate) relationship_id: String,
    pub(crate) source: RecordId,
    pub(crate) target: RecordId,
    pub(crate) stored: bool,
}

pub(crate) struct PortionCodeFile {
    pub(crate) id: RecordId,
    pub(crate) source: RecordId,
    pub(crate) stored: bool,
}

/// Checks the rights of the login of `scope` and writes `portion`: its event, then `statement`, then the access rows of
/// new files. All of it or nothing.
pub(crate) async fn write_index_portion<B>(
    storage: &SurrealStorage,
    scope: RecordUserScope,
    portion: IndexPortion,
    statement: &'static str,
    bindings: B,
) -> StorageResult<()>
where
    B: SurrealValue + Send + 'static,
{
    let login = RecordId::new("authenticated_sessions", scope.session_id.clone());
    let workspace = scope.workspace_id.clone();
    let written = storage
        .with_transaction::<(), StorageError, _>(move |transaction| {
            Box::pin(async move {
                let mut portion = portion;
                let event = portion.event.take();
                if portion.workspace_id.is_some() && portion.workspace_id != scope.workspace_id {
                    return Err(refused());
                }
                let mut check = Check::start(&transaction, &scope).await?;
                check.run(&portion).await?;
                let owned_resources = check.portion(&portion).await?;
                if let Some(event) = &event {
                    check.event(event, &portion)?;
                }
                let Check { mut used, .. } = check;
                for owned in &owned_resources {
                    used.insert(owned.resource.clone());
                    used.insert(owned.grant.clone());
                }
                if let Some(event) = event {
                    let _: Vec<StoredValue> = transaction
                        .query_values_at(
                            "INSERT INTO kernel_event_ledger $events RETURN NONE;",
                            EventBinding {
                                events: vec![event.into()],
                            },
                            0,
                        )
                        .await?;
                }
                let _: Vec<StoredValue> =
                    transaction.query_values_at(statement, bindings, 0).await?;
                let _: Vec<StoredValue> = transaction
                    .query_values_at(
                        CLOSE_PORTION,
                        CloseBinding {
                            owned_resources,
                            used: used.into_iter().collect(),
                        },
                        0,
                    )
                    .await?;
                Ok(())
            })
        })
        .await;
    if matches!(&written, Err(error) if error.to_string().contains("HSK-403-PROTECTED-RESOURCE")) {
        storage
            .audit_refused_index_write(login, workspace.as_deref().unwrap_or_default())
            .await;
    }
    written
}

/// Writes one event of an index run that names many files. The rights on all of them are asked once.
pub(crate) async fn write_index_event(
    storage: &SurrealStorage,
    scope: RecordUserScope,
    source_ids: Vec<String>,
    event: LedgerWrite,
) -> StorageResult<()> {
    let portion = IndexPortion {
        sources: checked_sources(source_ids),
        event: Some(event),
        ..IndexPortion::default()
    };
    write_index_portion(storage, scope, portion, "RETURN NONE;", StoredValue::None).await
}

/// Stored files of which only the rights count.
pub(crate) fn checked_sources(source_ids: impl IntoIterator<Item = String>) -> Vec<PortionSource> {
    source_ids
        .into_iter()
        .map(|id| PortionSource {
            id: RecordId::new("knowledge_sources", id),
            file: None,
            stored: true,
        })
        .collect()
}

#[derive(SurrealValue)]
struct EventBinding {
    events: Vec<LedgerBulkInsert>,
}

#[derive(SurrealValue)]
struct CloseBinding {
    owned_resources: Vec<OwnedIndexResource>,
    used: Vec<RecordId>,
}

/// The access rows of new files, as `owned_index_authority_sql` writes them for the person. Then every right that was
/// used counts one up: a change of it that runs at the same moment meets this transaction, and one of both runs again.
const CLOSE_PORTION: &str = "FOR $owned IN $owned_resources { \
      CREATE $owned.resource SET resource_kind = $owned.kind, external_resource_id = $owned.external_id, owner_account_id = $owned.account, created_by_principal_id = $owned.principal, created_in_session_id = $owned.session, creator_grant_id = $owned.grant, access_space_id = $owned.space, parent_resource_id = $owned.parent, schema_version = 1, lifecycle_state = 'active', policy_version = $owned.policy_version, classification = 'account_private', storage_locator_hash = $owned.locator_hash, created_at = time::now(), updated_at = time::now() RETURN NONE; \
      LET $actions = IF $owned.delete_parent_grant = NONE { ['read','create','update'] } ELSE { ['read','create','update','delete'] }; \
      LET $capabilities = IF $owned.delete_parent_grant = NONE { ['memory.read','memory.propose'] } ELSE { ['memory.read','memory.propose','fs.write'] }; \
      CREATE $owned.grant SET account_id = $owned.account, principal_id = $owned.principal, access_space_id = $owned.space, resource_id = $owned.resource, actions = $actions, capability_ids = $capabilities, delegation_chain = $owned.delegation_chain, status = 'active', grant_version = 1, policy_version = $owned.policy_version, expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now() RETURN NONE; \
    }; \
    IF array::len((UPDATE $used SET authorization_touch_nonce = (authorization_touch_nonce ?? 0) + 1 RETURN VALUE id)) != array::len($used) { THROW 'HSK-403-PROTECTED-RESOURCE'; };";

#[derive(SurrealValue)]
struct LoginBinding {
    login: RecordId,
}

#[derive(SurrealValue)]
struct LoginRow {
    live: bool,
    account_id: RecordId,
    principal_id: RecordId,
    access_space_id: RecordId,
    policy_version: i64,
    delegation_chain: Vec<String>,
    session_capabilities: Vec<String>,
    principal_capabilities: Vec<String>,
    ancestors: Vec<RecordId>,
    actor_kind: String,
    actor_id: String,
    /// The highest version of the account, the principal and the space.
    identity_policy: i64,
}

#[derive(SurrealValue)]
struct ResourcesBinding {
    kind: String,
    ids: Vec<String>,
}

#[derive(SurrealValue)]
struct ResourceRow {
    id: RecordId,
    external_resource_id: String,
    parent_resource_id: Option<RecordId>,
    owner_account_id: RecordId,
    access_space_id: RecordId,
    lifecycle_state: String,
    creator_status: Option<String>,
    policy_version: i64,
}

#[derive(SurrealValue)]
struct GrantsBinding {
    resources: Vec<RecordId>,
    account: RecordId,
    principal: RecordId,
    space: RecordId,
    chain: Vec<String>,
    policy: i64,
}

#[derive(SurrealValue)]
struct GrantRow {
    id: RecordId,
    resource_id: RecordId,
    actions: Vec<String>,
    capability_ids: Vec<String>,
    policy_version: i64,
}

#[derive(SurrealValue)]
struct RecordsBinding {
    records: Vec<RecordId>,
}

#[derive(SurrealValue)]
struct RunRow {
    workspace_id: RecordId,
    run_state: String,
    account_id: Option<RecordId>,
    access_space_id: Option<RecordId>,
    source_ids: Option<Vec<String>>,
}

#[derive(SurrealValue)]
struct RootRow {
    id: RecordId,
    workspace_id: RecordId,
    account_id: Option<RecordId>,
    access_space_id: Option<RecordId>,
}

#[derive(SurrealValue)]
struct SourceRow {
    id: RecordId,
    workspace_id: RecordId,
    source_kind: String,
    root_id: Option<RecordId>,
    relative_path: Option<String>,
}

#[derive(SurrealValue)]
struct EntityRow {
    id: RecordId,
    workspace_id: RecordId,
    entity_kind: String,
    entity_key: String,
    primary_source_id: Option<RecordId>,
}

#[derive(SurrealValue)]
struct EdgeRow {
    id: RecordId,
    workspace_id: RecordId,
    relationship_id: String,
    source_entity_id: RecordId,
    target_entity_id: RecordId,
}

#[derive(SurrealValue)]
struct CodeFileRow {
    id: RecordId,
    workspace_id: RecordId,
    source_id: RecordId,
}

/// The rights of one login inside the transaction that writes. Every right that it finds goes to `used`.
struct Check<'c, 't> {
    transaction: &'c SurrealTransactionContext<'t>,
    login: RecordId,
    row: LoginRow,
    workspace: RecordId,
    workspace_id: String,
    workspace_resource: RecordId,
    resources: HashMap<(ResourceKind, String), ResourceRow>,
    grants: HashMap<RecordId, Vec<GrantRow>>,
    sources: HashMap<RecordId, SourceRow>,
    used: BTreeSet<RecordId>,
}

impl<'c, 't> Check<'c, 't> {
    /// The login is live, and it may read the workspace and add to it. Every index write needs that.
    async fn start(
        transaction: &'c SurrealTransactionContext<'t>,
        scope: &RecordUserScope,
    ) -> StorageResult<Self> {
        let workspace_id = scope.workspace_id.clone().ok_or_else(refused)?;
        let login = RecordId::new("authenticated_sessions", scope.session_id.clone());
        let row = transaction
            .query_first::<LoginRow, _>(
                "SELECT fn::mt109_session_live(id) AS live, account_id, principal_id, access_space_id, policy_version, delegation_chain, delegated_capabilities AS session_capabilities, principal_id.delegated_capabilities AS principal_capabilities, ancestor_session_ids ?? [] AS ancestors, principal_id.actor_kind AS actor_kind, principal_id.actor_id AS actor_id, math::max([account_id.policy_version, principal_id.policy_version, access_space_id.policy_version]) AS identity_policy FROM $login;",
                LoginBinding {
                    login: login.clone(),
                },
            )
            .await?
            .filter(|row| row.live)
            .ok_or_else(refused)?;
        let mut used: BTreeSet<RecordId> = row.ancestors.iter().cloned().collect();
        used.extend([
            login.clone(),
            row.account_id.clone(),
            row.principal_id.clone(),
            row.access_space_id.clone(),
        ]);
        let mut check = Self {
            transaction,
            login,
            row,
            workspace: RecordId::new("workspaces", workspace_id.clone()),
            workspace_resource: RecordId::new("protected_resources", scope.resource_id.clone()),
            workspace_id,
            resources: HashMap::new(),
            grants: HashMap::new(),
            sources: HashMap::new(),
            used,
        };
        let id = check.workspace_id.clone();
        check
            .load(ResourceKind::Workspace, vec![id.clone()])
            .await?;
        let resource = check.resources.get(&(ResourceKind::Workspace, id));
        if resource.map(|resource| &resource.id) != Some(&check.workspace_resource) {
            return Err(refused());
        }
        check.workspace_right("read", READ)?;
        check.workspace_right("create", PROPOSE)?;
        Ok(check)
    }

    /// Reads resources and the live grants of the login on them.
    async fn load(&mut self, kind: ResourceKind, ids: Vec<String>) -> StorageResult<()> {
        let ids: Vec<String> = ids
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|id| !self.resources.contains_key(&(kind, id.clone())))
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let rows: Vec<ResourceRow> = self
            .transaction
            .query_values_at(
                "RETURN array::flatten(array::map($ids, |$id| (SELECT id, external_resource_id, parent_resource_id, owner_account_id, access_space_id, lifecycle_state, created_by_principal_id.status AS creator_status, policy_version FROM protected_resources WITH INDEX protected_resources_external_unique WHERE resource_kind = $kind AND external_resource_id = $id)));",
                ResourcesBinding {
                    kind: kind.as_str().to_owned(),
                    ids,
                },
                0,
            )
            .await?;
        let grants: Vec<GrantRow> = self
            .transaction
            .query_values_at(
                "RETURN array::flatten(array::map($resources, |$resource| (SELECT id, resource_id, actions, capability_ids, policy_version FROM resource_grants WITH INDEX resource_grants_exact_idx WHERE account_id = $account AND principal_id = $principal AND access_space_id = $space AND resource_id = $resource AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND policy_version <= $policy AND delegation_chain = $chain)));",
                GrantsBinding {
                    resources: rows.iter().map(|row| row.id.clone()).collect(),
                    account: self.row.account_id.clone(),
                    principal: self.row.principal_id.clone(),
                    space: self.row.access_space_id.clone(),
                    chain: self.row.delegation_chain.clone(),
                    policy: self.row.policy_version,
                },
                0,
            )
            .await?;
        for grant in grants {
            self.grants
                .entry(grant.resource_id.clone())
                .or_default()
                .push(grant);
        }
        for row in rows {
            self.resources
                .insert((kind, row.external_resource_id.clone()), row);
        }
        Ok(())
    }

    /// `fn::mt109_has_grant`: the resource and the version of the grant that gives the right.
    fn right(
        &mut self,
        kind: ResourceKind,
        id: &str,
        action: &str,
        capability: &str,
    ) -> StorageResult<(RecordId, RecordId, i64)> {
        let delegated = |capabilities: &[String]| {
            capabilities
                .iter()
                .any(|held| held == "*" || held == capability)
        };
        let resource = self
            .resources
            .get(&(kind, id.to_owned()))
            .filter(|resource| {
                resource.lifecycle_state == "active"
                    && resource.creator_status.as_deref() == Some("enabled")
                    && resource.owner_account_id == self.row.account_id
                    && resource.access_space_id == self.row.access_space_id
                    && delegated(&self.row.session_capabilities)
                    && delegated(&self.row.principal_capabilities)
            })
            .ok_or_else(refused)?;
        let grant = self
            .grants
            .get(&resource.id)
            .into_iter()
            .flatten()
            .find(|grant| {
                resource.policy_version <= grant.policy_version
                    && grant.actions.iter().any(|held| held == action)
                    && grant.capability_ids.iter().any(|held| held == capability)
            })
            .ok_or_else(refused)?;
        let found = (
            resource.id.clone(),
            grant.id.clone(),
            resource.policy_version.max(grant.policy_version),
        );
        self.used.insert(found.0.clone());
        self.used.insert(found.1.clone());
        Ok(found)
    }

    fn workspace_right(&mut self, action: &str, capability: &str) -> StorageResult<()> {
        let id = self.workspace_id.clone();
        self.right(ResourceKind::Workspace, &id, action, capability)
            .map(|_| ())
    }

    /// `fn::mt120_index_source_read` and `fn::mt120_index_source_write` for stored sources.
    async fn stored_sources(&mut self, ids: Vec<RecordId>) -> StorageResult<()> {
        let ids: BTreeSet<RecordId> = ids
            .into_iter()
            .filter(|id| !self.sources.contains_key(id))
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let keys = ids
            .iter()
            .map(|id| key(id).map(str::to_owned))
            .collect::<StorageResult<Vec<_>>>()?;
        self.load(ResourceKind::KnowledgeSource, keys).await?;
        let rows: Vec<SourceRow> = self
            .records(
                "SELECT id, workspace_id, source_kind, root_id, relative_path FROM $records;",
                ids.iter().cloned().collect(),
            )
            .await?;
        for row in rows {
            let id = key(&row.id)?.to_owned();
            let in_workspace = self
                .resources
                .get(&(ResourceKind::KnowledgeSource, id.clone()))
                .and_then(|resource| resource.parent_resource_id.as_ref())
                == Some(&self.workspace_resource);
            if row.workspace_id != self.workspace
                || !matches!(row.source_kind.as_str(), "file" | "rich_document")
                || !in_workspace
            {
                return Err(refused());
            }
            self.right(ResourceKind::KnowledgeSource, &id, "read", READ)
                .or_else(|_| self.right(ResourceKind::KnowledgeSource, &id, "read", PROPOSE))?;
            self.right(ResourceKind::KnowledgeSource, &id, "update", PROPOSE)?;
            self.sources.insert(row.id.clone(), row);
        }
        if ids.iter().any(|id| !self.sources.contains_key(id)) {
            return Err(refused());
        }
        Ok(())
    }

    async fn records<R: SurrealValue>(
        &self,
        statement: &'static str,
        records: Vec<RecordId>,
    ) -> StorageResult<Vec<R>> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .transaction
            .query_values_at(statement, RecordsBinding { records }, 0)
            .await?)
    }

    /// The run that the rows name belongs to the workspace, the account and the space of the login, and it still runs.
    async fn run(&mut self, portion: &IndexPortion) -> StorageResult<()> {
        let Some(run) = &portion.run else {
            return Ok(());
        };
        let row = self
            .records::<RunRow>(
                "SELECT workspace_id, run_state, created_in_session_id.account_id AS account_id, created_in_session_id.access_space_id AS access_space_id, scope.source_ids AS source_ids FROM $records;",
                vec![run.clone()],
            )
            .await?
            .pop()
            .ok_or_else(refused)?;
        if row.workspace_id != self.workspace
            || row.account_id.as_ref() != Some(&self.row.account_id)
            || row.access_space_id.as_ref() != Some(&self.row.access_space_id)
        {
            return Err(refused());
        }
        if row.run_state != "started" {
            return Err(StorageError::Conflict(
                "knowledge index run lifecycle violation: run is already terminal",
            ));
        }
        if portion.changes_run {
            self.workspace_right("update", PROPOSE)?;
            let sources = row.source_ids.ok_or_else(refused)?;
            let sources = sources
                .into_iter()
                .map(|id| RecordId::new("knowledge_sources", id))
                .collect();
            self.stored_sources(sources).await?;
        }
        Ok(())
    }

    /// Every row of the portion; gives the access rows of its new files.
    async fn portion(&mut self, portion: &IndexPortion) -> StorageResult<Vec<OwnedIndexResource>> {
        let stored = portion
            .sources
            .iter()
            .filter(|source| source.stored)
            .map(|source| source.id.clone())
            .collect();
        self.stored_sources(stored).await?;
        let mut owned = self.files(portion).await?;
        let sources: HashSet<&RecordId> = portion.sources.iter().map(|source| &source.id).collect();
        self.entities(portion).await?;
        self.edges(portion).await?;

        let spans: HashMap<&RecordId, &RecordId> = portion
            .spans
            .iter()
            .map(|(span, source)| (span, source))
            .collect();
        let entities: HashSet<&RecordId> = portion.entities.iter().map(|row| &row.id).collect();
        let edges: HashSet<&RecordId> = portion.edges.iter().map(|row| &row.id).collect();
        let known = |ids: &HashSet<&RecordId>, links: &[(RecordId, RecordId)]| {
            links
                .iter()
                .all(|(id, span)| ids.contains(id) && spans.contains_key(span))
        };
        if !spans.values().all(|source| sources.contains(source))
            || !known(&entities, &portion.entity_links)
            || !known(&edges, &portion.edge_links)
        {
            return Err(refused());
        }
        owned.extend(self.code_files(portion).await?);
        Ok(owned)
    }

    /// The files that the portion writes: a stored one keeps its folder and path, a new one goes into a folder of the
    /// workspace that a login of the same account and space added.
    async fn files(&mut self, portion: &IndexPortion) -> StorageResult<Vec<OwnedIndexResource>> {
        let mut new = Vec::new();
        let mut roots = BTreeSet::new();
        for source in &portion.sources {
            match (&source.file, self.sources.get(&source.id)) {
                (Some((root, path)), Some(row)) => {
                    if row.root_id.as_ref() != Some(root)
                        || row.relative_path.as_ref() != Some(path)
                    {
                        return Err(refused());
                    }
                }
                (Some((root, _)), None) => {
                    roots.insert(root.clone());
                    new.push(key(&source.id)?.to_owned());
                }
                (None, Some(_)) => {}
                (None, None) => return Err(refused()),
            }
        }
        if new.is_empty() {
            return Ok(Vec::new());
        }
        let count = roots.len();
        let rows: Vec<RootRow> = self
            .records(
                "SELECT id, workspace_id, created_in_session_id.account_id AS account_id, created_in_session_id.access_space_id AS access_space_id FROM $records;",
                roots.into_iter().collect(),
            )
            .await?;
        if rows.len() != count
            || rows.iter().any(|root| {
                root.workspace_id != self.workspace
                    || root.account_id.as_ref() != Some(&self.row.account_id)
                    || root.access_space_id.as_ref() != Some(&self.row.access_space_id)
            })
        {
            return Err(refused());
        }
        let workspace = self.workspace_id.clone();
        self.load(ResourceKind::KnowledgeSource, new.clone())
            .await?;
        new.into_iter()
            .map(|id| {
                self.owned(
                    ResourceKind::KnowledgeSource,
                    id,
                    ResourceKind::Workspace,
                    &workspace,
                )
            })
            .collect()
    }

    /// The access rows of a new file, as `prepare_owned_index_resource` makes them for the person.
    fn owned(
        &mut self,
        kind: ResourceKind,
        id: String,
        parent_kind: ResourceKind,
        parent_id: &str,
    ) -> StorageResult<OwnedIndexResource> {
        if self.resources.contains_key(&(kind, id.clone())) {
            return Err(refused());
        }
        let (parent, grant, policy) = self.right(parent_kind, parent_id, "create", PROPOSE)?;
        let delete = self.right(parent_kind, parent_id, "delete", DELETE).ok();
        let policy = policy.max(self.row.identity_policy);
        if policy > self.row.policy_version {
            return Err(refused());
        }
        Ok(OwnedIndexResource::new(
            kind,
            id,
            (parent, grant),
            delete.map(|(_, grant, _)| grant),
            (
                self.login.clone(),
                self.row.account_id.clone(),
                self.row.principal_id.clone(),
                self.row.access_space_id.clone(),
            ),
            policy,
            self.row.delegation_chain.clone(),
        ))
    }

    /// `fn::mt120_entity_write`, as stored and as written.
    async fn entities(&mut self, portion: &IndexPortion) -> StorageResult<()> {
        let stored: Vec<RecordId> = portion
            .entities
            .iter()
            .filter(|entity| entity.stored)
            .map(|entity| entity.id.clone())
            .collect();
        let rows: HashMap<RecordId, EntityRow> = self
            .records::<EntityRow>(
                "SELECT id, workspace_id, entity_kind, entity_key, primary_source_id FROM $records;",
                stored.clone(),
            )
            .await?
            .into_iter()
            .map(|row| (row.id.clone(), row))
            .collect();
        let mut sources: BTreeSet<RecordId> = self
            .records::<RecordId>(
                "RETURN array::distinct(array::flatten(array::map($records, |$record| (SELECT VALUE span_id.source_id FROM knowledge_entity_spans WHERE entity_id = $record))));",
                stored,
            )
            .await?
            .into_iter()
            .collect();
        for entity in &portion.entities {
            let module = entity.kind == "concept" && entity.key.starts_with(MODULE_KEY);
            if entity.stored {
                let row = rows.get(&entity.id).ok_or_else(changed_meanwhile)?;
                if row.workspace_id != self.workspace
                    || row.entity_kind != entity.kind
                    || row.entity_key != entity.key
                {
                    return Err(refused());
                }
                match &row.primary_source_id {
                    Some(source) => {
                        sources.insert(source.clone());
                    }
                    None if module => {}
                    None => return Err(refused()),
                }
            }
            match &entity.primary_source {
                Some(source) => {
                    sources.insert(source.clone());
                }
                None if module => self.workspace_right("update", PROPOSE)?,
                None => return Err(refused()),
            }
        }
        self.stored_sources(sources.into_iter().collect()).await
    }

    /// `fn::mt120_edge_write`, as stored and as written. Both ends are entities of the portion, whose sources are checked.
    async fn edges(&mut self, portion: &IndexPortion) -> StorageResult<()> {
        let entities: HashSet<&RecordId> = portion.entities.iter().map(|row| &row.id).collect();
        let stored: Vec<RecordId> = portion
            .edges
            .iter()
            .filter(|edge| edge.stored)
            .map(|edge| edge.id.clone())
            .collect();
        let rows: HashMap<RecordId, EdgeRow> = self
            .records::<EdgeRow>(
                "SELECT id, workspace_id, relationship_id, source_entity_id, target_entity_id FROM $records;",
                stored.clone(),
            )
            .await?
            .into_iter()
            .map(|row| (row.id.clone(), row))
            .collect();
        for edge in &portion.edges {
            if !entities.contains(&edge.source) || !entities.contains(&edge.target) {
                return Err(refused());
            }
            if edge.stored {
                let row = rows.get(&edge.id).ok_or_else(changed_meanwhile)?;
                if row.workspace_id != self.workspace
                    || row.relationship_id != edge.relationship_id
                    || row.source_entity_id != edge.source
                    || row.target_entity_id != edge.target
                {
                    return Err(refused());
                }
            }
        }
        let sources: Vec<RecordId> = self
            .records(
                "RETURN array::distinct(array::flatten(array::map($records, |$record| (SELECT VALUE span_id.source_id FROM knowledge_edge_spans WHERE edge_id = $record))));",
                stored,
            )
            .await?;
        self.stored_sources(sources).await
    }

    /// A stored row keeps its file and needs its own right; a new one needs the right to create in its file.
    async fn code_files(
        &mut self,
        portion: &IndexPortion,
    ) -> StorageResult<Vec<OwnedIndexResource>> {
        let keys = portion
            .code_files
            .iter()
            .map(|file| key(&file.id).map(str::to_owned))
            .collect::<StorageResult<Vec<_>>>()?;
        self.load(ResourceKind::KnowledgeCodeFile, keys).await?;
        let rows: HashMap<RecordId, CodeFileRow> = self
            .records::<CodeFileRow>(
                "SELECT id, workspace_id, source_id FROM $records;",
                portion
                    .code_files
                    .iter()
                    .filter(|file| file.stored)
                    .map(|file| file.id.clone())
                    .collect(),
            )
            .await?
            .into_iter()
            .map(|row| (row.id.clone(), row))
            .collect();
        let mut owned = Vec::new();
        for file in &portion.code_files {
            let id = key(&file.id)?.to_owned();
            let source_kind = self
                .sources
                .get(&file.source)
                .map(|source| source.source_kind.as_str());
            if source_kind != Some("file") {
                return Err(refused());
            }
            if file.stored {
                let row = rows.get(&file.id).ok_or_else(changed_meanwhile)?;
                if row.workspace_id != self.workspace || row.source_id != file.source {
                    return Err(refused());
                }
                self.right(ResourceKind::KnowledgeCodeFile, &id, "update", PROPOSE)?;
            } else {
                let source = key(&file.source)?.to_owned();
                owned.push(self.owned(
                    ResourceKind::KnowledgeCodeFile,
                    id,
                    ResourceKind::KnowledgeSource,
                    &source,
                )?);
            }
        }
        Ok(owned)
    }

    /// `fn::mt120_index_receipt`: the event names the login, its person and only sources that were checked.
    fn event(&self, event: &LedgerWrite, portion: &IndexPortion) -> StorageResult<()> {
        let payload = &event.payload;
        let text = |name: &str| payload.get(name).and_then(serde_json::Value::as_str);
        let is = |name: &str, record: &RecordId| -> StorageResult<bool> {
            Ok(text(name) == Some(key(record)?))
        };
        let rows = |name: &str| {
            payload
                .get(name)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
        };
        let mut sources = Vec::new();
        for id in rows("source_ids") {
            sources.push(id.as_str().ok_or_else(refused)?);
        }
        for row in rows("files").chain(rows("receipts")) {
            if row.get("workspace_id").and_then(serde_json::Value::as_str)
                != Some(self.workspace_id.as_str())
            {
                return Err(refused());
            }
            sources.push(
                row.get("source_id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(refused)?,
            );
        }
        let checked = portion
            .sources
            .iter()
            .map(|source| &source.id)
            .chain(self.sources.keys())
            .map(key)
            .collect::<StorageResult<HashSet<_>>>()?;
        let chain = serde_json::json!(self.row.delegation_chain);
        let of_the_login = event.authority_session_id.as_ref() == Some(&self.login)
            && event.authority_resource_id.as_ref() == Some(&self.workspace_resource)
            && event.authority_capability_id.as_deref() == Some(PROPOSE)
            && event.authority_action.as_deref() == Some("create")
            && event.wsids == [self.workspace_id.clone()]
            && event.session_run_id == key(&self.login)?
            && event.actor_kind == self.row.actor_kind
            && event.actor_id == self.row.actor_id
            && text("workspace_id") == Some(self.workspace_id.as_str())
            && is("minted_by_principal", &self.row.principal_id)?
            && is("account_id", &self.row.account_id)?
            && is("access_space_id", &self.row.access_space_id)?
            && payload.get("delegation_chain") == Some(&chain);
        let of_the_index = matches!(
            event.source_component.as_str(),
            "knowledge_ingestion" | "knowledge_code_index"
        );
        let any_file = payload
            .get("files_ingested")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            > 0;
        if !of_the_login
            || !of_the_index
            || (any_file && sources.is_empty())
            || !sources.iter().all(|id| checked.contains(id))
        {
            return Err(refused());
        }
        Ok(())
    }
}

#[derive(SurrealValue)]
struct IdentitiesBinding {
    workspace: RecordId,
    identities: Vec<Vec<String>>,
    relationships: Vec<String>,
    sources: Vec<RecordId>,
}

/// A stored entity: its id, kind and key.
#[derive(SurrealValue)]
pub(crate) struct StoredEntity {
    pub(crate) record_id: String,
    pub(crate) entity_kind: String,
    pub(crate) entity_key: String,
}

#[derive(SurrealValue)]
pub(crate) struct StoredEdge {
    pub(crate) record_id: String,
    pub(crate) relationship_id: String,
}

#[derive(SurrealValue)]
pub(crate) struct StoredCodeFile {
    pub(crate) record_id: String,
    pub(crate) source_id: String,
}

#[derive(SurrealValue)]
pub(crate) struct StoredIndexRows {
    pub(crate) entities: Vec<StoredEntity>,
    pub(crate) edges: Vec<StoredEdge>,
    pub(crate) code_files: Vec<StoredCodeFile>,
}

/// The stored rows that a portion would meet, each looked up by the key that must be unique. Only for the ids of the
/// portion: the caller returns nothing of it, and the transaction checks every row before it writes.
pub(crate) async fn stored_index_rows(
    storage: &SurrealStorage,
    workspace_id: &str,
    identities: BTreeMap<String, BTreeSet<String>>,
    relationships: BTreeSet<String>,
    sources: Vec<RecordId>,
) -> StorageResult<StoredIndexRows> {
    let identities = identities
        .into_iter()
        .flat_map(|(kind, keys)| keys.into_iter().map(move |key| vec![kind.clone(), key]))
        .collect();
    super::readable_rows::owner_rows(
        storage,
        "RETURN { \
           entities: array::flatten(array::map($identities, |$identity| { LET $kind = $identity[0]; LET $key = $identity[1]; RETURN (SELECT record::id(id) AS record_id, entity_kind, entity_key FROM knowledge_entities WITH INDEX uq_knowledge_entities_identity WHERE workspace_id = $workspace AND entity_kind = $kind AND entity_key = $key); })), \
           edges: array::flatten(array::map($relationships, |$relationship| (SELECT record::id(id) AS record_id, relationship_id FROM knowledge_edges WITH INDEX uq_knowledge_edges_relationship WHERE workspace_id = $workspace AND relationship_id = $relationship))), \
           code_files: array::flatten(array::map($sources, |$source| (SELECT record::id(id) AS record_id, record::id(source_id) AS source_id FROM knowledge_code_files WITH INDEX uq_knowledge_code_files_source WHERE source_id = $source))) \
         };",
        IdentitiesBinding {
            workspace: RecordId::new("workspaces", workspace_id.to_owned()),
            identities,
            relationships: relationships.into_iter().collect(),
            sources,
        },
    )
    .await?
    .pop()
    .ok_or_else(|| StorageError::Database("the stored index rows gave no answer".to_owned()))
}

/// The stored files of a folder with these paths which the login may read, by the key that must be unique. A file that
/// it may not read counts as new: storing it fails with the path that is taken, not with a refusal.
pub(crate) async fn stored_files(
    storage: &SurrealStorage,
    workspace_id: &str,
    root_id: &str,
    paths: Vec<String>,
) -> StorageResult<HashMap<String, String>> {
    #[derive(SurrealValue)]
    struct Paths {
        root: RecordId,
        paths: Vec<String>,
    }
    #[derive(SurrealValue)]
    struct File {
        source_id: String,
        relative_path: String,
    }
    let files: Vec<File> = super::readable_rows::owner_rows(
        storage,
        "RETURN array::flatten(array::map($paths, |$path| { LET $key = 'path:' + type::string($root) + '|' + $path; RETURN (SELECT source_id, relative_path FROM knowledge_sources WITH INDEX uq_knowledge_sources_root_path WHERE root_path_key = $key); }));",
        Paths {
            root: RecordId::new("knowledge_source_roots", root_id.to_owned()),
            paths,
        },
    )
    .await?;
    if files.is_empty() {
        return Ok(HashMap::new());
    }
    let readable = super::readable_rows::readable_rows(storage, workspace_id).await?;
    Ok(files
        .into_iter()
        .filter(|file| {
            readable
                .as_ref()
                .is_none_or(|readable| readable.reads_source(&file.source_id))
        })
        .map(|file| (file.relative_path, file.source_id))
        .collect())
}

/// What the code index holds of a file.
#[derive(SurrealValue)]
pub(crate) struct IndexedCodeFile {
    source_id: String,
    indexed_content_hash: String,
    parser_version: String,
    parse_status: String,
    stale: bool,
    pub(crate) symbols_indexed: i64,
    node_version: Option<String>,
    node_source: Option<RecordId>,
}

impl IndexedCodeFile {
    /// Whether indexing this content again with this parser would give the same rows. A file that could not be parsed is
    /// tried again.
    pub(crate) fn is_of(&self, content_hash: &str, parser_version: &str) -> bool {
        let own_node = self
            .node_source
            .as_ref()
            .is_some_and(|source| key(source).is_ok_and(|id| id == self.source_id));
        !self.stale
            && own_node
            && self.indexed_content_hash == content_hash
            && self.parser_version == parser_version
            && self.parse_status != "failed"
            && self.node_version.as_deref()
                == Some(crate::knowledge_code_index::CODE_EXTRACTOR_VERSION)
    }
}

/// What the code index holds of these files, which the login may read.
pub(crate) async fn indexed_code_files(
    storage: &SurrealStorage,
    sources: Vec<String>,
) -> StorageResult<HashMap<String, IndexedCodeFile>> {
    const INDEXED: &str = "RETURN array::flatten(array::map($records, |$source| (SELECT record::id(source_id) AS source_id, indexed_content_hash, parser_version, parse_status, stale, symbols_indexed, file_entity_id.detection_provenance.extractor_version AS node_version, file_entity_id.primary_source_id AS node_source FROM knowledge_code_files WITH INDEX uq_knowledge_code_files_source WHERE source_id = $source)));";
    if sources.is_empty() {
        return Ok(HashMap::new());
    }
    let bindings = RecordsBinding {
        records: sources
            .into_iter()
            .map(|id| RecordId::new("knowledge_sources", id))
            .collect(),
    };
    let files: Vec<IndexedCodeFile> = if index_writer().is_some() {
        super::readable_rows::owner_rows(storage, INDEXED, bindings).await?
    } else {
        storage
            .with_data_operation(move |database| {
                Box::pin(async move { database.query_values(INDEXED, bindings).await })
            })
            .await?
    };
    Ok(files
        .into_iter()
        .map(|file| (file.source_id.clone(), file))
        .collect())
}

/// The files that a run names or indexed, for the event that ends it. The transaction that writes the event checks them.
pub(crate) async fn run_sources(
    storage: &SurrealStorage,
    workspace_id: &str,
    index_run_id: &str,
) -> StorageResult<Vec<String>> {
    #[derive(SurrealValue)]
    struct Sources {
        named: Option<Vec<String>>,
        indexed: Vec<String>,
        read: Vec<String>,
    }
    #[derive(SurrealValue)]
    struct Run {
        run: RecordId,
        workspace: RecordId,
    }
    let Sources {
        named,
        indexed,
        read,
    } = super::readable_rows::owner_rows::<Sources, _>(
        storage,
        "RETURN { \
           named: $run.scope.source_ids, \
           indexed: (SELECT VALUE record::id(source_id) FROM knowledge_code_files WITH INDEX idx_knowledge_code_files_workspace WHERE workspace_id = $workspace AND last_indexed_in_run = $run), \
           read: array::distinct((SELECT VALUE record::id(source_id) FROM knowledge_spans WITH INDEX idx_knowledge_spans_run WHERE index_run_id = $run)) \
         };",
        Run {
            run: RecordId::new("knowledge_index_runs", index_run_id.to_owned()),
            workspace: RecordId::new("workspaces", workspace_id.to_owned()),
        },
    )
    .await?
    .pop()
    .ok_or_else(refused)?;
    let mut sources = named.ok_or_else(refused)?;
    let mut seen: HashSet<String> = HashSet::new();
    sources.extend(indexed);
    sources.extend(read);
    sources.retain(|id| seen.insert(id.clone()));
    Ok(sources)
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
mod tests {
    //! The rights that this file asks are the rights that the store asks for the same change of the same login.
    use serde_json::json;

    use super::super::readable_rows::tests::{change, give, resource_id};
    use super::super::resource_authority::{ProvisionedIdentity, ResourceAction};
    use super::*;
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture as Login;

    #[derive(SurrealValue)]
    struct Entity {
        id: String,
    }

    /// The names of the entities that `login` may write: worked out here, and by an update of the login itself. Both
    /// must agree.
    async fn writable(login: &Login, case: &str) -> Vec<&'static str> {
        let storage = &login.storage;
        let identity = &login.identity;
        let workspace = identity.workspace_id.as_str();
        let scope = RecordUserScope {
            grant_id: None,
            workspace_id: Some(workspace.to_owned()),
            session_token: identity.session_token.clone(),
            channel_binding_hash: Some(identity.channel_binding_hash.clone()),
            resource_id: resource_id(storage, ResourceKind::Workspace, workspace).await,
            session_id: identity.session_id.clone(),
            capability_id: PROPOSE.to_owned(),
            action: ResourceAction::Create,
        };
        let source = |id: &str| RecordId::new("knowledge_sources", id.to_owned());
        let mut found = Vec::new();
        for (name, kind, entity_key, primary) in [
            ("proven", "symbol", "proven", Some("source-open")),
            (
                "hidden-proof",
                "symbol",
                "hidden-proof",
                Some("source-open"),
            ),
            ("module", "concept", "module:serde", None),
        ] {
            let portion = IndexPortion {
                entities: vec![PortionEntity {
                    id: RecordId::new("knowledge_entities", name),
                    kind: kind.to_owned(),
                    key: entity_key.to_owned(),
                    primary_source: primary.map(source),
                    stored: true,
                }],
                ..IndexPortion::default()
            };
            let worked_out = write_index_portion(
                storage,
                scope.clone(),
                portion,
                "RETURN NONE;",
                StoredValue::None,
            )
            .await;
            let by_store = storage
                .with_record_user_scope(
                    scope.clone(),
                    storage.with_data_operation(move |database| {
                        Box::pin(async move {
                            database
                                .query_values::<RecordId, _>(
                                    "UPDATE type::record('knowledge_entities', $id) SET display_name = 'changed' RETURN VALUE id;",
                                    Entity { id: name.to_owned() },
                                )
                                .await
                        })
                    }),
                )
                .await;
            assert_eq!(
                worked_out.is_ok(),
                matches!(&by_store, Ok(rows) if rows.len() == 1),
                "{case}, {name}: worked out {worked_out:?}, by the store {by_store:?}"
            );
            if worked_out.is_ok() {
                found.push(name);
            }
        }
        found
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_rights_asked_once_are_the_rights_that_the_store_asks() {
        use ResourceAction::{Create, Read, Update};
        use ResourceKind::{KnowledgeSource, Workspace};

        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("isolated store");
        let storage = backend.storage.clone();
        let owner = Box::pin(Login::create(&storage, "owner-index-write", &[]))
            .await
            .expect("signed-in owner");
        let reader = Box::pin(owner.colleague("reader")).await.expect("reader");
        let workspace = owner.identity.workspace_id.clone();
        let root = resource_id(&storage, Workspace, &workspace).await;
        let creator = ProvisionedIdentity {
            account_id: owner.identity.account_id.clone(),
            principal_id: owner.identity.principal_id.clone(),
            access_space_id: owner.identity.access_space_id.clone(),
        };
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
        for (name, kind, entity_key, source, span) in [
            (
                "proven",
                "symbol",
                "proven",
                Some("source-open"),
                "source-open",
            ),
            (
                "hidden-proof",
                "symbol",
                "hidden-proof",
                Some("source-open"),
                "source-hidden",
            ),
            ("module", "concept", "module:serde", None, "source-open"),
        ] {
            change(
                &storage,
                "CREATE type::record('knowledge_entities', $id) SET entity_id = $id, workspace_id = type::record('workspaces', $workspace), entity_kind = $kind, entity_key = $key, display_name = $id, primary_source_id = IF $source = NULL { NONE } ELSE { type::record('knowledge_sources', $source) }; CREATE knowledge_entity_spans SET entity_id = type::record('knowledge_entities', $id), span_id = type::record('knowledge_spans', $span);",
                json!({"id": name, "workspace": workspace, "kind": kind, "key": entity_key, "source": source, "span": span}),
            )
            .await;
        }

        let nothing: Vec<&str> = Vec::new();
        assert_eq!(writable(&reader, "no right").await, nothing);
        let read = give(&reader, Workspace, &workspace, Read, &[READ]).await;
        give(&reader, Workspace, &workspace, Create, &[PROPOSE]).await;
        assert_eq!(writable(&reader, "the workspace only").await, nothing);
        give(&reader, KnowledgeSource, "source-open", Read, &[READ]).await;
        assert_eq!(writable(&reader, "reads the file").await, nothing);
        give(&reader, KnowledgeSource, "source-open", Update, &[PROPOSE]).await;
        assert_eq!(writable(&reader, "changes the file").await, ["proven"]);
        give(&reader, Workspace, &workspace, Update, &[PROPOSE]).await;
        assert_eq!(
            writable(&reader, "changes the workspace").await,
            ["proven", "module"]
        );
        give(&reader, KnowledgeSource, "source-hidden", Read, &[READ]).await;
        give(
            &reader,
            KnowledgeSource,
            "source-hidden",
            Update,
            &[PROPOSE],
        )
        .await;
        let all = ["proven", "hidden-proof", "module"];
        assert_eq!(writable(&reader, "changes both files").await, all);

        storage
            .revoke_grant(&read)
            .await
            .expect("take the right back");
        assert_eq!(writable(&reader, "lost the workspace").await, nothing);
        give(&reader, Workspace, &workspace, Read, &[READ]).await;
        assert_eq!(writable(&reader, "has it again").await, all);
        change(
            &storage,
            "UPDATE type::record('authenticated_sessions', $id) SET revoked_at = time::now();",
            json!({"id": reader.identity.session_id}),
        )
        .await;
        assert_eq!(writable(&reader, "an ended login").await, nothing);

        drop((owner, reader, storage));
        backend.close_and_remove().await.expect("remove the store");
    }
}
