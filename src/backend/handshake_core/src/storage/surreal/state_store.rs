//! Durable native-editor support state backed by embedded SurrealDB.
//!
//! Every mutation in this module writes its EventLedger receipt and domain
//! row(s) in one SurrealQL transaction. Values are always passed as bindings;
//! none of the operator-controlled state is interpolated into query text.

use std::collections::{BTreeSet, HashSet};
use std::str::FromStr;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue};

use super::{event_ledger, SurrealStorage};
use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::{
    DebugBreakpoint, DebugBreakpointInput, LoomSearchResultKind, LoomSearchSourceKind,
    QuickSwitcherRecent, QuickSwitcherRecentInput, StorageError, StorageResult,
    WorkbenchLayoutState, WorkbenchLayoutStateInput, WorkspaceSearchBookmarkState,
    WorkspaceSearchBookmarkStateInput, WorkspaceSettingsState, WorkspaceSettingsStateInput,
    NATIVE_LAYOUT_SCHEMA_ID, WORKBENCH_LAYOUT_SCHEMA_ID, WORKSPACE_SEARCH_BOOKMARK_SCHEMA_ID,
    WORKSPACE_SETTINGS_SCHEMA_ID,
};

const WORKSPACES: &str = "workspaces";
const EVENT_LEDGER: &str = "kernel_event_ledger";
const QUICK_RECENTS: &str = "knowledge_quick_switcher_recents";
const RICH_DOCUMENTS: &str = "knowledge_rich_documents";
const DEBUG_BREAKPOINTS: &str = "knowledge_debug_breakpoints";

macro_rules! atomic_with_event {
    ($mutation:literal, $projection:literal) => {
        concat!(
            "BEGIN TRANSACTION; ",
            "CREATE $event.record CONTENT { ",
            "event_id: $event.event_id, event_version: $event.event_version, ",
            "kernel_task_run_id: $event.kernel_task_run_id, session_run_id: $event.session_run_id, ",
            "aggregate_type: $event.aggregate_type, aggregate_id: $event.aggregate_id, ",
            "idempotency_key: $event.idempotency_key, event_type: $event.event_type, ",
            "actor_kind: $event.actor_kind, actor_id: $event.actor_id, ",
            "causation_id: $event.causation_id, correlation_id: $event.correlation_id, ",
            "payload_hash: $event.payload_hash, source_component: $event.source_component, ",
            "payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, created_at: $event.created_at }; ",
            $mutation,
            " COMMIT TRANSACTION; ",
            $projection
        )
    };
}

#[derive(SurrealValue)]
struct WorkspaceBinding {
    workspace: RecordId,
}

#[derive(SurrealValue)]
struct DocumentBinding {
    document: RecordId,
}

#[derive(SurrealValue)]
struct QuickRecentBindings {
    recent: RecordId,
    workspace: RecordId,
    hit_key: String,
    source_kind: String,
    ref_id: String,
    result_kind: String,
    title: String,
    excerpt: String,
    metadata: Value,
    event: event_ledger::LedgerWrite,
}

#[derive(SurrealValue)]
struct StateWriteBindings {
    workspace: RecordId,
    state: Value,
    event: event_ledger::LedgerWrite,
}

#[derive(SurrealValue)]
struct BreakpointWrite {
    record: RecordId,
    source_url: String,
    line: i32,
    condition: Option<String>,
    verified: bool,
}

#[derive(SurrealValue)]
struct BreakpointSetBindings {
    document: RecordId,
    workspace: RecordId,
    breakpoints: Vec<BreakpointWrite>,
    event: event_ledger::LedgerWrite,
}

#[derive(SurrealValue)]
struct QuickRecentRow {
    workspace_id: RecordId,
    hit_key: String,
    source_kind: String,
    ref_id: String,
    result_kind: String,
    title: String,
    excerpt: String,
    metadata: Value,
    selected_count: i64,
    selected_at: Datetime,
    event_ledger_event_id: RecordId,
}

#[derive(SurrealValue)]
struct WorkbenchLayoutRow {
    workspace_id: RecordId,
    layout_state: Value,
    updated_at: Datetime,
    event_ledger_event_id: RecordId,
}

#[derive(SurrealValue)]
struct WorkspaceSettingsRow {
    workspace_id: RecordId,
    settings_state: Value,
    updated_at: Datetime,
    event_ledger_event_id: RecordId,
}

#[derive(SurrealValue)]
struct SearchBookmarkRow {
    workspace_id: RecordId,
    bookmark_state: Value,
    updated_at: Datetime,
    event_ledger_event_id: RecordId,
}

#[derive(SurrealValue)]
struct DebugBreakpointRow {
    breakpoint_id: String,
    rich_document_id: RecordId,
    workspace_id: RecordId,
    source_url: String,
    line: i32,
    condition: Option<String>,
    verified: bool,
    updated_at: Datetime,
    event_ledger_event_id: RecordId,
}

fn string_key(record: RecordId, expected_table: &'static str) -> StorageResult<String> {
    if record.table.as_str() != expected_table {
        return Err(StorageError::Database(format!(
            "expected {expected_table} record id, observed {}",
            record.table
        )));
    }
    match record.key {
        RecordIdKey::String(value) => Ok(value),
        _ => Err(StorageError::Database(format!(
            "{expected_table} record id has a non-string key"
        ))),
    }
}

fn quick_recent_key(workspace_id: &str, hit_key: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(workspace_id.as_bytes());
    digest.update([0]);
    digest.update(hit_key.as_bytes());
    format!("{:x}", digest.finalize())
}

async fn build_event(
    storage: &SurrealStorage,
    run_id: String,
    event_type: KernelEventType,
    actor_id: &str,
    aggregate_type: &str,
    aggregate_id: String,
    source_component: &str,
    mut payload: Value,
) -> StorageResult<event_ledger::LedgerWrite> {
    let (session_run_id, actor) = if let Some(scope) = super::current_record_user_scope() {
        let channel = scope
            .channel_binding_hash
            .as_deref()
            .ok_or(StorageError::Validation("authentication denied"))?;
        let context = storage
            .authenticate_local_session(&scope.session_token, channel)
            .await
            .map_err(|_| StorageError::Validation("authentication denied"))?;
        let fields = payload
            .as_object_mut()
            .ok_or(StorageError::Validation("invalid state receipt"))?;
        fields.insert(
            "minted_by_principal".into(),
            json!(context.identity.principal_id),
        );
        fields.insert("account_id".into(), json!(context.identity.account_id));
        fields.insert(
            "access_space_id".into(),
            json!(context.identity.access_space_id),
        );
        fields.insert("policy_version".into(), json!(context.policy_version));
        fields.insert("delegation_chain".into(), json!(context.delegation_chain));
        fields.insert("producer_actor_id".into(), json!(actor_id));
        (context.session_id, KernelActor::Operator(context.actor_id))
    } else {
        (run_id.clone(), KernelActor::System(actor_id.to_owned()))
    };
    let event = NewKernelEvent::builder(run_id.clone(), session_run_id, event_type, actor)
        .aggregate(aggregate_type, aggregate_id)
        .source_component(source_component)
        .payload(payload)
        .build()
        .map_err(|error| {
            tracing::error!(target: "handshake_core", %error, "state_store_event_build_failed");
            StorageError::Validation("loom bridge EventLedger receipt build failed")
        })?;
    event_ledger::prepare_event(event).map(|(_, write)| write)
}

fn map_quick_recent(row: QuickRecentRow) -> StorageResult<QuickSwitcherRecent> {
    Ok(QuickSwitcherRecent {
        workspace_id: string_key(row.workspace_id, WORKSPACES)?,
        hit_key: row.hit_key,
        source_kind: LoomSearchSourceKind::from_str(&row.source_kind)?,
        ref_id: row.ref_id,
        result_kind: LoomSearchResultKind::from_str(&row.result_kind)?,
        title: row.title,
        excerpt: row.excerpt,
        metadata: row.metadata,
        selected_count: row.selected_count,
        selected_at: row.selected_at.into_inner(),
        event_ledger_event_id: string_key(row.event_ledger_event_id, EVENT_LEDGER)?,
    })
}

fn map_workbench_layout(row: WorkbenchLayoutRow) -> StorageResult<WorkbenchLayoutState> {
    Ok(WorkbenchLayoutState {
        workspace_id: string_key(row.workspace_id, WORKSPACES)?,
        layout_state: row.layout_state,
        updated_at: row.updated_at.into_inner(),
        event_ledger_event_id: string_key(row.event_ledger_event_id, EVENT_LEDGER)?,
    })
}

fn map_workspace_settings(row: WorkspaceSettingsRow) -> StorageResult<WorkspaceSettingsState> {
    Ok(WorkspaceSettingsState {
        workspace_id: string_key(row.workspace_id, WORKSPACES)?,
        settings_state: row.settings_state,
        updated_at: row.updated_at.into_inner(),
        event_ledger_event_id: string_key(row.event_ledger_event_id, EVENT_LEDGER)?,
    })
}

fn map_search_bookmarks(row: SearchBookmarkRow) -> StorageResult<WorkspaceSearchBookmarkState> {
    Ok(WorkspaceSearchBookmarkState {
        workspace_id: string_key(row.workspace_id, WORKSPACES)?,
        bookmark_state: row.bookmark_state,
        updated_at: row.updated_at.into_inner(),
        event_ledger_event_id: string_key(row.event_ledger_event_id, EVENT_LEDGER)?,
    })
}

fn map_debug_breakpoint(row: DebugBreakpointRow) -> StorageResult<DebugBreakpoint> {
    Ok(DebugBreakpoint {
        breakpoint_id: row.breakpoint_id,
        rich_document_id: string_key(row.rich_document_id, RICH_DOCUMENTS)?,
        workspace_id: string_key(row.workspace_id, WORKSPACES)?,
        source_url: row.source_url,
        line: row.line,
        condition: row.condition,
        verified: row.verified,
        updated_at: row.updated_at.into_inner(),
        event_ledger_event_id: string_key(row.event_ledger_event_id, EVENT_LEDGER)?,
    })
}

pub(crate) async fn record_quick_switcher_recent(
    storage: &SurrealStorage,
    workspace_id: &str,
    input: QuickSwitcherRecentInput,
) -> StorageResult<QuickSwitcherRecent> {
    let ref_id = input.ref_id.trim();
    if ref_id.is_empty() {
        return Err(StorageError::Validation(
            "quick switcher recent ref_id is required",
        ));
    }
    let title = input.title.trim();
    if title.is_empty() {
        return Err(StorageError::Validation(
            "quick switcher recent title is required",
        ));
    }

    let ref_id = ref_id.to_owned();
    let title = title.to_owned();
    let excerpt = input.excerpt.trim().to_owned();
    let source_kind = input.source_kind.as_str().to_owned();
    let result_kind = input.result_kind.as_str().to_owned();
    let hit_key = format!("{source_kind}:{ref_id}");
    let metadata = if input.metadata.is_null() {
        json!({})
    } else {
        input.metadata
    };
    let event = build_event(
        storage,
        format!("QUICK-SWITCHER-RECENTS-{workspace_id}"),
        KernelEventType::KnowledgeQuickSwitcherRecentRecorded,
        "quick-switcher-ui",
        "quick_switcher_recent",
        format!("{workspace_id}:{hit_key}"),
        "quick_switcher_recents",
        json!({
            "type": "knowledge_quick_switcher_recent_recorded",
            "workspace_id": workspace_id,
            "hit_key": hit_key.clone(),
            "source_kind": source_kind.clone(),
            "ref_id": ref_id.clone(),
            "result_kind": result_kind.clone(),
            "title": title.clone(),
            "metadata": metadata.clone(),
        }),
    )
    .await?;
    let bindings = QuickRecentBindings {
        recent: RecordId::new(QUICK_RECENTS, quick_recent_key(workspace_id, &hit_key)),
        workspace: RecordId::new(WORKSPACES, workspace_id.to_owned()),
        hit_key,
        source_kind,
        ref_id,
        result_kind,
        title,
        excerpt,
        metadata,
        event,
    };
    let rows: Vec<QuickRecentRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values_at(
                        atomic_with_event!(
                            "LET $prior = SELECT selected_count FROM ONLY $recent; \
                             UPSERT $recent SET workspace_id = $workspace, hit_key = $hit_key, \
                               source_kind = $source_kind, ref_id = $ref_id, result_kind = $result_kind, \
                               title = $title, excerpt = $excerpt, metadata = $metadata, \
                               selected_count = IF $prior = NONE { 1 } ELSE { $prior.selected_count + 1 }, \
                               selected_at = time::now(), event_ledger_event_id = $event.record;",
                            "SELECT workspace_id, hit_key, source_kind, ref_id, result_kind, title, excerpt, \
                               metadata, selected_count, selected_at, event_ledger_event_id FROM $recent;"
                        ),
                        bindings,
                        5,
                    )
                    .await
            })
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter()
        .next()
        .map(map_quick_recent)
        .transpose()?
        .ok_or_else(|| StorageError::Database("quick switcher recent write returned no row".into()))
}

pub(crate) async fn list_quick_switcher_recents(
    storage: &SurrealStorage,
    workspace_id: &str,
    limit: u32,
) -> StorageResult<Vec<QuickSwitcherRecent>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    #[derive(SurrealValue)]
    struct Bindings {
        workspace: RecordId,
        limit: i64,
    }
    let rows: Vec<QuickRecentRow> = storage
        .with_data_operation({
            let workspace = RecordId::new(WORKSPACES, workspace_id.to_owned());
            move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT workspace_id, hit_key, source_kind, ref_id, result_kind, title, excerpt, \
                               metadata, selected_count, selected_at, event_ledger_event_id \
                             FROM knowledge_quick_switcher_recents WHERE workspace_id = $workspace \
                               AND (source_kind != 'document' OR ref_id IN (SELECT VALUE rich_document_id \
                                 FROM knowledge_rich_documents WHERE workspace_id = $workspace AND deleted_at = NONE)) \
                             ORDER BY selected_at DESC, hit_key ASC LIMIT $limit;",
                            Bindings {
                                workspace,
                                limit: i64::from(limit.min(100)),
                            },
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter().map(map_quick_recent).collect()
}

/// The layout of this person in the workspace. Without one, the layout that an older app kept for the whole workspace.
pub(crate) async fn get_workbench_layout_state(
    storage: &SurrealStorage,
    workspace_id: &str,
) -> StorageResult<Option<WorkbenchLayoutState>> {
    for statement in [
        "SELECT workspace_id, layout_state, updated_at, event_ledger_event_id \
         FROM type::record('knowledge_workbench_layout_states', \
           IF $auth.principal_id = NONE { record::id($workspace) } \
           ELSE { [record::id($workspace), record::id($auth.principal_id)] });",
        "SELECT workspace_id, layout_state, updated_at, event_ledger_event_id \
         FROM type::record('knowledge_workbench_layout_states', record::id($workspace));",
    ] {
        let row: Option<WorkbenchLayoutRow> = storage
            .with_data_operation({
                let workspace = RecordId::new(WORKSPACES, workspace_id.to_owned());
                move |database| {
                    Box::pin(async move {
                        database
                            .query_first(statement, WorkspaceBinding { workspace })
                            .await
                    })
                }
            })
            .await
            .map_err(StorageError::from)?;
        if let Some(row) = row {
            return map_workbench_layout(row).map(Some);
        }
    }
    Ok(None)
}

pub(crate) async fn save_workbench_layout_state(
    storage: &SurrealStorage,
    workspace_id: &str,
    input: WorkbenchLayoutStateInput,
) -> StorageResult<WorkbenchLayoutState> {
    if !input.layout_state.is_object() {
        return Err(StorageError::Validation(
            "workbench layout_state must be a JSON object",
        ));
    }
    let receipt = match input.layout_state.get("schema_id").and_then(Value::as_str) {
        // The receipt names the layout by size and hash. A copy would grow the ledger with every opened tab, and would
        // show the open tabs of one person to everybody who reads the ledger of the workspace.
        Some(NATIVE_LAYOUT_SCHEMA_ID) => {
            let bytes = serde_json::to_vec(&input.layout_state)
                .map_err(|_| StorageError::Validation(NATIVE_LAYOUT_SHAPE_ERROR))?;
            validate_native_layout(workspace_id, &input.layout_state, bytes.len())?;
            json!({
                "type": "knowledge_workbench_layout_state_recorded",
                "workspace_id": workspace_id,
                "layout_schema_id": NATIVE_LAYOUT_SCHEMA_ID,
                "layout_bytes": bytes.len(),
                "layout_sha256": hex::encode(Sha256::digest(&bytes)),
            })
        }
        Some(WORKBENCH_LAYOUT_SCHEMA_ID) => {
            validate_workbench_layout_state_shape(&input.layout_state)?;
            json!({
                "type": "knowledge_workbench_layout_state_recorded",
                "workspace_id": workspace_id,
                "layout_state": input.layout_state.clone(),
            })
        }
        _ => {
            return Err(StorageError::Validation(
                "workbench layout_state schema_id must be hsk.native_worksurface_layout@1 or hsk.workbench_layout_state@1",
            ))
        }
    };
    let event = build_event(
        storage,
        format!("WORKBENCH-LAYOUT-{workspace_id}"),
        KernelEventType::KnowledgeWorkbenchLayoutStateRecorded,
        "workbench-layout-ui",
        "workbench_layout_state",
        workspace_id.to_owned(),
        "workbench_layout_state",
        receipt,
    )
    .await?;
    let rows: Vec<WorkbenchLayoutRow> = storage
        .with_data_operation({
            let workspace = RecordId::new(WORKSPACES, workspace_id.to_owned());
            let bindings = StateWriteBindings {
                workspace,
                state: input.layout_state,
                event,
            };
            move |database| {
                Box::pin(async move {
                    database
                        .query_values_at(
                            atomic_with_event!(
                                "LET $state_record = type::record('knowledge_workbench_layout_states', \
                                   IF $auth.principal_id = NONE { record::id($workspace) } \
                                   ELSE { [record::id($workspace), record::id($auth.principal_id)] }); \
                                 UPSERT $state_record SET principal_id = $auth.principal_id, \
                                   workspace_id = $workspace, layout_state = $state, \
                                   updated_at = time::now(), event_ledger_event_id = $event.record;",
                                "SELECT workspace_id, layout_state, updated_at, event_ledger_event_id \
                                 FROM $state_record;"
                            ),
                            bindings,
                            5,
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter()
        .next()
        .map(map_workbench_layout)
        .transpose()?
        .ok_or_else(|| StorageError::Database("workbench layout write returned no row".into()))
}

pub(crate) async fn get_workspace_settings_state(
    storage: &SurrealStorage,
    workspace_id: &str,
) -> StorageResult<Option<WorkspaceSettingsState>> {
    let row: Option<WorkspaceSettingsRow> = storage
        .with_data_operation({
            let workspace = RecordId::new(WORKSPACES, workspace_id.to_owned());
            move |database| {
                Box::pin(async move {
                    database
                        .query_first(
                            "SELECT workspace_id, settings_state, updated_at, event_ledger_event_id \
                             FROM knowledge_workspace_settings_states WHERE workspace_id = $workspace LIMIT 1;",
                            WorkspaceBinding { workspace },
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    row.map(map_workspace_settings).transpose()
}

pub(crate) async fn save_workspace_settings_state(
    storage: &SurrealStorage,
    workspace_id: &str,
    input: WorkspaceSettingsStateInput,
) -> StorageResult<WorkspaceSettingsState> {
    if !input.settings_state.is_object() {
        return Err(StorageError::Validation(
            "workspace settings_state must be a JSON object",
        ));
    }
    if input
        .settings_state
        .get("schema_id")
        .and_then(Value::as_str)
        != Some(WORKSPACE_SETTINGS_SCHEMA_ID)
    {
        return Err(StorageError::Validation(
            "workspace settings_state schema_id must be hsk.workspace_settings_state@1",
        ));
    }
    validate_workspace_settings_state_shape(&input.settings_state)?;
    let event = build_event(
        storage,
        format!("WORKSPACE-SETTINGS-{workspace_id}"),
        KernelEventType::KnowledgeWorkspaceSettingsStateRecorded,
        "workspace-settings-ui",
        "workspace_settings_state",
        workspace_id.to_owned(),
        "workspace_settings_state",
        json!({
            "type": "knowledge_workspace_settings_state_recorded",
            "workspace_id": workspace_id,
            "settings_state": input.settings_state.clone(),
        }),
    )
    .await?;
    let rows: Vec<WorkspaceSettingsRow> = storage
        .with_data_operation({
            let workspace = RecordId::new(WORKSPACES, workspace_id.to_owned());
            let bindings = StateWriteBindings {
                workspace,
                state: input.settings_state,
                event,
            };
            move |database| {
                Box::pin(async move {
                    database
                        .query_values_at(
                            atomic_with_event!(
                                "LET $state_record = type::record('knowledge_workspace_settings_states', $workspace); \
                                 UPSERT $state_record SET workspace_id = $workspace, settings_state = $state, \
                                   updated_at = time::now(), event_ledger_event_id = $event.record;",
                                "SELECT workspace_id, settings_state, updated_at, event_ledger_event_id \
                                 FROM $state_record;"
                            ),
                            bindings,
                            5,
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter()
        .next()
        .map(map_workspace_settings)
        .transpose()?
        .ok_or_else(|| StorageError::Database("workspace settings write returned no row".into()))
}

pub(crate) async fn get_workspace_search_bookmark_state(
    storage: &SurrealStorage,
    workspace_id: &str,
) -> StorageResult<Option<WorkspaceSearchBookmarkState>> {
    let row: Option<SearchBookmarkRow> = storage
        .with_data_operation({
            let workspace = RecordId::new(WORKSPACES, workspace_id.to_owned());
            move |database| {
                Box::pin(async move {
                    database
                        .query_first(
                            "SELECT workspace_id, bookmark_state, updated_at, event_ledger_event_id \
                             FROM knowledge_workspace_search_bookmark_states \
                             WHERE workspace_id = $workspace LIMIT 1;",
                            WorkspaceBinding { workspace },
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    row.map(map_search_bookmarks).transpose()
}

pub(crate) async fn save_workspace_search_bookmark_state(
    storage: &SurrealStorage,
    workspace_id: &str,
    input: WorkspaceSearchBookmarkStateInput,
) -> StorageResult<WorkspaceSearchBookmarkState> {
    if !input.bookmark_state.is_object() {
        return Err(StorageError::Validation(
            "workspace search bookmark_state must be a JSON object",
        ));
    }
    if input
        .bookmark_state
        .get("schema_id")
        .and_then(Value::as_str)
        != Some(WORKSPACE_SEARCH_BOOKMARK_SCHEMA_ID)
    {
        return Err(StorageError::Validation(
            "workspace search bookmark_state schema_id must be hsk.workspace_search_bookmark_state@1",
        ));
    }
    validate_workspace_search_bookmark_state_shape(&input.bookmark_state)?;
    let event = build_event(
        storage,
        format!("WORKSPACE-SEARCH-BOOKMARKS-{workspace_id}"),
        KernelEventType::KnowledgeWorkspaceSearchBookmarkStateRecorded,
        "workspace-search-bookmarks-ui",
        "workspace_search_bookmark_state",
        workspace_id.to_owned(),
        "workspace_search_bookmark_state",
        json!({
            "type": "knowledge_workspace_search_bookmark_state_recorded",
            "workspace_id": workspace_id,
            "bookmark_state": input.bookmark_state.clone(),
        }),
    )
    .await?;
    let rows: Vec<SearchBookmarkRow> = storage
        .with_data_operation({
            let workspace = RecordId::new(WORKSPACES, workspace_id.to_owned());
            let bindings = StateWriteBindings {
                workspace,
                state: input.bookmark_state,
                event,
            };
            move |database| {
                Box::pin(async move {
                    database
                        .query_values_at(
                            atomic_with_event!(
                                "LET $state_record = type::record('knowledge_workspace_search_bookmark_states', $workspace); \
                                 UPSERT $state_record SET workspace_id = $workspace, bookmark_state = $state, \
                                   updated_at = time::now(), event_ledger_event_id = $event.record;",
                                "SELECT workspace_id, bookmark_state, updated_at, event_ledger_event_id \
                                 FROM $state_record;"
                            ),
                            bindings,
                            5,
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter()
        .next()
        .map(map_search_bookmarks)
        .transpose()?
        .ok_or_else(|| StorageError::Database("workspace bookmark write returned no row".into()))
}

pub(crate) async fn list_debug_breakpoints(
    storage: &SurrealStorage,
    rich_document_id: &str,
) -> StorageResult<Vec<DebugBreakpoint>> {
    let rows: Vec<DebugBreakpointRow> = storage
        .with_data_operation({
            let document = RecordId::new(RICH_DOCUMENTS, rich_document_id.to_owned());
            move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT breakpoint_id, rich_document_id, workspace_id, source_url, line, \
                               condition, verified, updated_at, event_ledger_event_id \
                             FROM knowledge_debug_breakpoints WHERE rich_document_id = $document \
                             ORDER BY source_url ASC, line ASC;",
                            DocumentBinding { document },
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter().map(map_debug_breakpoint).collect()
}

pub(crate) async fn set_debug_breakpoints(
    storage: &SurrealStorage,
    rich_document_id: &str,
    workspace_id: &str,
    breakpoints: Vec<DebugBreakpointInput>,
) -> StorageResult<Vec<DebugBreakpoint>> {
    for breakpoint in &breakpoints {
        if breakpoint.line < 1 {
            return Err(StorageError::Validation(
                "debug breakpoint line must be >= 1",
            ));
        }
        if breakpoint.source_url.trim().is_empty() {
            return Err(StorageError::Validation(
                "debug breakpoint source_url is required",
            ));
        }
    }
    let requested = breakpoints.len();
    // MT-157: under an account route the record-user scope makes `build_event` stamp the session
    // principal as the receipt actor (and the route's `with_loom_session_receipt` binds it to the
    // document's workspace); `debug-breakpoints-ui` survives only as `payload.producer_actor_id`.
    // Outside any account scope (internal/root callers) it remains the System producer actor.
    let event = build_event(
        storage,
        format!("DEBUG-BREAKPOINTS-{rich_document_id}"),
        KernelEventType::KnowledgeRichDocumentSaved,
        "debug-breakpoints-ui",
        "debug_breakpoints",
        rich_document_id.to_owned(),
        "debug_breakpoints",
        json!({
            "type": "knowledge_debug_breakpoints_recorded",
            "rich_document_id": rich_document_id,
            "workspace_id": workspace_id,
            "breakpoint_count": breakpoints.len(),
        }),
    )
    .await?;
    let bindings = BreakpointSetBindings {
        document: RecordId::new(RICH_DOCUMENTS, rich_document_id.to_owned()),
        workspace: RecordId::new(WORKSPACES, workspace_id.to_owned()),
        breakpoints: breakpoints
            .into_iter()
            .map(|breakpoint| BreakpointWrite {
                record: RecordId::new(DEBUG_BREAKPOINTS, format!("bp-{}", uuid::Uuid::new_v4())),
                source_url: breakpoint.source_url,
                line: breakpoint.line,
                condition: breakpoint.condition,
                verified: breakpoint.verified,
            })
            .collect(),
        event,
    };
    let rows: Vec<DebugBreakpointRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values_at(DEBUG_BREAKPOINT_SET_QUERY, bindings, 7)
                    .await
            })
        })
        .await
        .map_err(|error| {
            let rendered = error.to_string();
            if rendered.contains("HSK-DEBUG-BREAKPOINT-DOCUMENT-WORKSPACE") {
                StorageError::Validation(
                    "debug breakpoint workspace_id must be the rich document's workspace",
                )
            } else if rendered.contains(DEBUG_BREAKPOINT_DENIAL) {
                StorageError::Guard(DEBUG_BREAKPOINT_DENIAL)
            } else if rendered.contains("uq_knowledge_debug_breakpoints_doc_src_line") {
                StorageError::Conflict("HSK-409-DEBUG-BREAKPOINT-DUPLICATE")
            } else {
                StorageError::from(error)
            }
        })?;
    // MT-157 / spec_ruling_c3_silent_deny (Master Spec 02-system-architecture.md:2758): a record
    // user's write that the table predicates dropped returns fewer rows than requested; that is a
    // denial, never a partial success.
    if rows.len() != requested {
        return Err(if super::current_record_user_scope().is_some() {
            StorageError::Guard(DEBUG_BREAKPOINT_DENIAL)
        } else {
            StorageError::Database(format!(
                "debug breakpoint write returned {} of {requested} rows",
                rows.len()
            ))
        });
    }
    rows.into_iter().map(map_debug_breakpoint).collect()
}

const DEBUG_BREAKPOINT_DENIAL: &str = "HSK-403-PROTECTED-RESOURCE";

/// MT-157: replace-all breakpoint write. Every statement that a record user's table predicates
/// could silently drop (the receipt CREATE, the DELETE of the old set, each breakpoint CREATE) is
/// checked inside the transaction and THROWs the constant denial, so a dropped write rolls the
/// whole replace back instead of leaving a partial set (Master Spec 02-system-architecture.md:2758,
/// LM-RLS-002). Statement 7 is the committed projection.
const DEBUG_BREAKPOINT_SET_QUERY: &str = "BEGIN TRANSACTION; \
     IF (SELECT VALUE id FROM $document WHERE workspace_id = $workspace)[0] = NONE { \
       THROW 'HSK-DEBUG-BREAKPOINT-DOCUMENT-WORKSPACE'; \
     }; \
     IF array::len((CREATE $event.record CONTENT { \
       event_id: $event.event_id, event_version: $event.event_version, \
       kernel_task_run_id: $event.kernel_task_run_id, session_run_id: $event.session_run_id, \
       aggregate_type: $event.aggregate_type, aggregate_id: $event.aggregate_id, \
       idempotency_key: $event.idempotency_key, event_type: $event.event_type, \
       actor_kind: $event.actor_kind, actor_id: $event.actor_id, \
       causation_id: $event.causation_id, correlation_id: $event.correlation_id, \
       payload_hash: $event.payload_hash, source_component: $event.source_component, \
       payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, \
       authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, \
       authority_action: $event.authority_action, created_at: $event.created_at \
     } RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
     DELETE knowledge_debug_breakpoints \
       WHERE rich_document_id = $document AND workspace_id = $workspace; \
     IF array::len((SELECT VALUE id FROM knowledge_debug_breakpoints WHERE rich_document_id = $document)) != 0 { \
       THROW 'HSK-403-PROTECTED-RESOURCE'; \
     }; \
     FOR $breakpoint IN $breakpoints { \
       IF array::len((CREATE $breakpoint.record SET breakpoint_id = record::id($breakpoint.record), \
         rich_document_id = $document, workspace_id = $workspace, \
         source_url = $breakpoint.source_url, line = $breakpoint.line, \
         condition = $breakpoint.condition, verified = $breakpoint.verified, \
         created_at = time::now(), updated_at = time::now(), \
         event_ledger_event_id = $event.record RETURN VALUE id)) != 1 { \
         THROW 'HSK-403-PROTECTED-RESOURCE'; \
       }; \
     }; \
     COMMIT TRANSACTION; \
     SELECT breakpoint_id, rich_document_id, workspace_id, source_url, line, \
       condition, verified, updated_at, event_ledger_event_id \
     FROM knowledge_debug_breakpoints WHERE rich_document_id = $document \
     ORDER BY source_url ASC, line ASC;";

const WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR: &str =
    "workspace search bookmark_state must match hsk.workspace_search_bookmark_state@1 shape";
const WORKSPACE_SEARCH_BOOKMARK_MAX: usize = 20;
const WORKSPACE_SEARCH_BOOKMARK_KINDS: [&str; 10] = [
    "all",
    "document",
    "loom_block",
    "file",
    "tag_hub",
    "symbol",
    "work_packet",
    "micro_task",
    "user_manual_page",
    "wiki_page",
];

fn validate_workspace_search_bookmark_state_shape(bookmark_state: &Value) -> StorageResult<()> {
    let Some(object) = bookmark_state.as_object() else {
        return Err(StorageError::Validation(
            WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
        ));
    };
    let Some(bookmarks) = object.get("bookmarks").and_then(Value::as_array) else {
        return Err(StorageError::Validation(
            WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
        ));
    };
    if bookmarks.len() > WORKSPACE_SEARCH_BOOKMARK_MAX {
        return Err(StorageError::Validation(
            "workspace search bookmark_state exceeds 20 saved searches",
        ));
    }
    for bookmark in bookmarks {
        let Some(entry) = bookmark.as_object() else {
            return Err(StorageError::Validation(
                WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
            ));
        };
        let require_str = |key: &str| -> StorageResult<()> {
            entry
                .get(key)
                .and_then(Value::as_str)
                .map(|_| ())
                .ok_or(StorageError::Validation(
                    WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
                ))
        };
        let require_nonempty_str = |key: &str| -> StorageResult<()> {
            match entry.get(key).and_then(Value::as_str) {
                Some(value) if !value.trim().is_empty() => Ok(()),
                _ => Err(StorageError::Validation(
                    WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
                )),
            }
        };
        let require_bool = |key: &str| -> StorageResult<()> {
            match entry.get(key) {
                Some(Value::Bool(_)) => Ok(()),
                _ => Err(StorageError::Validation(
                    WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
                )),
            }
        };
        require_nonempty_str("id")?;
        require_nonempty_str("label")?;
        require_str("query")?;
        require_nonempty_str("kind")?;
        let kind = entry
            .get("kind")
            .and_then(Value::as_str)
            .ok_or(StorageError::Validation(
                WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
            ))?;
        if !WORKSPACE_SEARCH_BOOKMARK_KINDS.contains(&kind) {
            return Err(StorageError::Validation(
                WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
            ));
        }
        require_str("tagFilter")?;
        require_str("pathFilter")?;
        require_bool("caseSensitive")?;
        require_bool("wholeWord")?;
        require_bool("isRegex")?;
        require_nonempty_str("savedAt")?;
        let saved_at =
            entry
                .get("savedAt")
                .and_then(Value::as_str)
                .ok_or(StorageError::Validation(
                    WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
                ))?;
        if chrono::DateTime::parse_from_rfc3339(saved_at).is_err() {
            return Err(StorageError::Validation(
                WORKSPACE_SEARCH_BOOKMARK_SHAPE_VALIDATION_ERROR,
            ));
        }
    }
    Ok(())
}

const WORKBENCH_LAYOUT_SHAPE_VALIDATION_ERROR: &str =
    "workbench layout_state must match hsk.workbench_layout_state@1 renderable shape";
const WORKBENCH_LAYOUT_PANE_IDS: [&str; 4] = ["pane-a", "pane-b", "pane-c", "pane-d"];
const WORKBENCH_LAYOUT_MODULE_IDS: [&str; 6] = ["MAIN", "CKC", "INGEST", "STAGE", "LAB", "STUDIO"];
const WORKBENCH_LAYOUT_TAB_IDS: [&str; 17] = [
    "workspace",
    "media-downloader",
    "fonts",
    "flight-recorder",
    "kernel-dcc",
    "inference-lab",
    "model-runtime",
    "swarm",
    "problems",
    "jobs",
    "timeline",
    "user-manual",
    "code-symbol",
    "loom-block",
    "loom-wiki-page",
    "atelier",
    "visual-debugger",
];

fn json_string_in(value: Option<&Value>, allowed: &[&str]) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|candidate| allowed.contains(&candidate))
}

fn json_required_bool(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(_)))
}

fn json_optional_non_empty_string(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(candidate)) => !candidate.trim().is_empty(),
        _ => false,
    }
}

fn json_required_split_weight(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_f64)
        .is_some_and(|candidate| (0.2..=0.8).contains(&candidate))
}

fn validate_workbench_layout_open_documents(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(documents) = value.as_array() else {
        return false;
    };
    documents.iter().all(|document| {
        let Some(document) = document.as_object() else {
            return false;
        };
        document
            .get("documentId")
            .and_then(Value::as_str)
            .is_some_and(|document_id| !document_id.trim().is_empty())
            && document
                .get("pinned")
                .is_none_or(|value| matches!(value, Value::Bool(_)))
            && document
                .get("dirty")
                .is_none_or(|value| matches!(value, Value::Bool(_)))
    })
}

fn validate_workbench_layout_pane(value: &Value) -> bool {
    let Some(pane) = value.as_object() else {
        return false;
    };
    let Some(tabs) = pane.get("tabs").and_then(Value::as_array) else {
        return false;
    };
    let active_document_id = pane.get("activeDocumentId");
    let active_canvas_id = pane.get("activeCanvasId");
    json_string_in(pane.get("id"), &WORKBENCH_LAYOUT_PANE_IDS)
        && json_string_in(pane.get("module"), &WORKBENCH_LAYOUT_MODULE_IDS)
        && json_string_in(pane.get("activeTab"), &WORKBENCH_LAYOUT_TAB_IDS)
        && tabs
            .iter()
            .all(|tab| json_string_in(Some(tab), &WORKBENCH_LAYOUT_TAB_IDS))
        && json_required_bool(pane.get("locked"))
        && matches!(pane.get("projectRef"), Some(Value::String(_)))
        && json_optional_non_empty_string(active_document_id)
        && json_optional_non_empty_string(active_canvas_id)
        && !(matches!(active_document_id, Some(Value::String(_)))
            && matches!(active_canvas_id, Some(Value::String(_))))
        && validate_workbench_layout_open_documents(pane.get("openDocuments"))
}

fn validate_workbench_layout_state_shape(layout_state: &Value) -> StorageResult<()> {
    let Some(layout) = layout_state.as_object() else {
        return Err(StorageError::Validation(
            WORKBENCH_LAYOUT_SHAPE_VALIDATION_ERROR,
        ));
    };
    let Some(split_weights) = layout.get("splitWeights").and_then(Value::as_object) else {
        return Err(StorageError::Validation(
            WORKBENCH_LAYOUT_SHAPE_VALIDATION_ERROR,
        ));
    };
    let Some(drawers) = layout.get("drawers").and_then(Value::as_object) else {
        return Err(StorageError::Validation(
            WORKBENCH_LAYOUT_SHAPE_VALIDATION_ERROR,
        ));
    };
    let Some(panes) = layout.get("panes").and_then(Value::as_array) else {
        return Err(StorageError::Validation(
            WORKBENCH_LAYOUT_SHAPE_VALIDATION_ERROR,
        ));
    };
    let pane_ids = panes
        .iter()
        .filter_map(|pane| pane.get("id").and_then(Value::as_str))
        .collect::<BTreeSet<_>>();
    if !json_string_in(layout.get("activePaneId"), &WORKBENCH_LAYOUT_PANE_IDS)
        || !json_string_in(layout.get("activeModule"), &WORKBENCH_LAYOUT_MODULE_IDS)
        || !json_required_split_weight(split_weights.get("vertical"))
        || !json_required_split_weight(split_weights.get("horizontal"))
        || !json_required_bool(drawers.get("project"))
        || !json_required_bool(drawers.get("file"))
        || !json_required_bool(drawers.get("bottom"))
        || panes.len() != WORKBENCH_LAYOUT_PANE_IDS.len()
        || !WORKBENCH_LAYOUT_PANE_IDS
            .iter()
            .all(|pane_id| pane_ids.contains(pane_id))
        || !panes.iter().all(validate_workbench_layout_pane)
    {
        return Err(StorageError::Validation(
            WORKBENCH_LAYOUT_SHAPE_VALIDATION_ERROR,
        ));
    }
    Ok(())
}

const NATIVE_LAYOUT_SHAPE_ERROR: &str =
    "workbench layout_state must match hsk.native_worksurface_layout@1 shape";
/// Far above a real layout, and below the 2 MB at which the route itself refuses a request.
const NATIVE_LAYOUT_MAX_BYTES: usize = 1024 * 1024;
/// The panes of a layout in which none of them was closed (`CANONICAL_PANE_IDS`). The app sets `free_panes` when one was.
const NATIVE_LAYOUT_PANE_IDS: [&str; 3] = ["pane-a", "pane-b", "pane-c"];
/// Far above a real layout.
const NATIVE_LAYOUT_MAX_PANES: usize = 32;

/// Accepts what the app can restore. The names of the surfaces, and the dock model that the app keeps as text, stay
/// with the app, which checks them in full before it uses a layout.
fn validate_native_layout(workspace_id: &str, layout: &Value, bytes: usize) -> StorageResult<()> {
    if bytes > NATIVE_LAYOUT_MAX_BYTES {
        return Err(StorageError::Validation(
            "workbench layout_state is larger than 1 MiB",
        ));
    }
    if layout["project_id"].as_str() != Some(workspace_id) {
        return Err(StorageError::Validation(
            "workbench layout_state belongs to another workspace",
        ));
    }
    let id = |value: &Value| value.as_str().is_some_and(|id| !id.trim().is_empty());
    let optional_text =
        |value: Option<&Value>| matches!(value, Some(Value::Null | Value::String(_)));
    let flag = |value: &Value| value.is_boolean();
    let point = |value: &Value| value["x"].is_number() && value["y"].is_number();
    // A surface or an author is a name, or a name with one text.
    let named = |value: &Value| {
        id(value)
            || value
                .as_object()
                .is_some_and(|variant| variant.len() == 1 && variant.values().all(Value::is_string))
    };
    let share = |value: &Value| {
        value
            .as_f64()
            .is_some_and(|part| (0.0..=1.0).contains(&part))
    };
    let module = |value: &Value| json_string_in(Some(value), &WORKBENCH_LAYOUT_MODULE_IDS);
    let valid = || -> Option<bool> {
        let panes = layout["panes"].as_object()?;
        let tab_bars = layout["tab_bars"].as_object()?;
        let pop_outs = layout["pop_outs"].as_object()?;
        let dock = match layout.get("kumihimo") {
            None => true,
            Some(dock) => {
                let dock = (dock["state"] == "captured").then(|| &dock["layout"])?;
                let windows = dock["windows"].as_array()?;
                serde_json::from_str::<Value>(dock["model_json"].as_str()?)
                    .is_ok_and(|model| model.is_object())
                    && windows
                        .iter()
                        .any(|window| window["window"]["kind"] == "root")
                    && windows.iter().all(|window| {
                        window["frames"].is_object()
                            && window["active"]
                                .as_array()
                                .is_some_and(|ids| ids.iter().all(id))
                    })
                    && dock["views"].as_array()?.iter().all(|view| {
                        view["window"].is_object()
                            && id(&view["pane_id"])
                            && view["resource_key"].is_string()
                    })
            }
        };
        Some(
            dock && layout["version"] == 1
                && share(&layout["split_weights"]["vertical"])
                && share(&layout["split_weights"]["horizontal"])
                && module(&layout["active_module"])
                && layout.get("pane_modules").is_none_or(|modules| {
                    modules
                        .as_object()
                        .is_some_and(|modules| modules.values().all(module))
                })
                && flag(&layout["drawers"]["project"])
                && flag(&layout["drawers"]["bottom"])
                && match layout.get("free_panes") {
                    None | Some(Value::Bool(false)) => NATIVE_LAYOUT_PANE_IDS
                        .iter()
                        .all(|pane| panes.contains_key(*pane)),
                    free => free == Some(&Value::Bool(true)),
                }
                && (1..=NATIVE_LAYOUT_MAX_PANES).contains(&panes.len())
                && panes.keys().all(|pane| tab_bars.contains_key(pane))
                && match layout.get("active_pane")? {
                    Value::Null => true,
                    active => panes.contains_key(active.as_str()?),
                }
                && panes.iter().all(|(key, pane)| {
                    pane["pane_id"] == key.as_str()
                        && named(&pane["pane_type"])
                        && pane["project_id"].is_string()
                        && optional_text(pane.get("content_id"))
                        && json_string_in(pane.get("lock_state"), &["Unlocked", "Locked"])
                        && json_string_in(pane.get("dirty"), &["Clean", "Dirty"])
                        && named(&pane["authority"])
                })
                && tab_bars.iter().all(|(key, bar)| {
                    let (Some(tabs), Some(active)) =
                        (bar["tabs"].as_array(), bar["active_index"].as_u64())
                    else {
                        return false;
                    };
                    bar["pane_id"] == key.as_str()
                        && (tabs.is_empty() || active < tabs.len() as u64)
                        && tabs.iter().all(|tab| {
                            named(&tab["pane_type"])
                                && optional_text(tab.get("content_id"))
                                && optional_text(tab.get("label_override"))
                                && flag(&tab["pinned"])
                                && flag(&tab["dirty"])
                        })
                })
                && pop_outs.values().all(|pop_out| {
                    flag(&pop_out["open"])
                        && point(&pop_out["geometry"]["pos"])
                        && point(&pop_out["geometry"]["size"])
                }),
        )
    };
    if valid() == Some(true) {
        Ok(())
    } else {
        Err(StorageError::Validation(NATIVE_LAYOUT_SHAPE_ERROR))
    }
}

const WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR: &str =
    "workspace settings_state must match hsk.workspace_settings_state@1 shape";
const WORKSPACE_SETTINGS_KEYBINDING_ACTION_IDS: [&str; 2] =
    ["app.quick_switcher.open", "app.command_palette.open"];

fn normalize_workspace_settings_chord(value: &str) -> Option<String> {
    let mut parts = value
        .split('-')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return None;
    }
    let key = parts.pop()?;
    let mut modifiers = BTreeSet::new();
    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "mod" | "cmd" | "command" | "meta" | "ctrl" | "control" => {
                modifiers.insert("Mod");
            }
            "alt" | "option" => {
                modifiers.insert("Alt");
            }
            "shift" => {
                modifiers.insert("Shift");
            }
            _ => return None,
        }
    }
    let key = if key.chars().count() == 1 {
        key.to_ascii_lowercase()
    } else {
        key.to_owned()
    };
    let mut normalized = Vec::new();
    for modifier in ["Mod", "Alt", "Shift"] {
        if modifiers.contains(modifier) {
            normalized.push(modifier.to_owned());
        }
    }
    normalized.push(key);
    Some(normalized.join("-"))
}

fn validate_workspace_settings_state_shape(settings_state: &Value) -> StorageResult<()> {
    let Some(settings_object) = settings_state.as_object() else {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    };
    if !json_string_in(settings_object.get("theme"), &["light", "dark"]) {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    }
    let Some(custom_theme_tokens) = settings_object
        .get("custom_theme_tokens")
        .and_then(Value::as_object)
    else {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    };
    if !custom_theme_tokens
        .iter()
        .all(|(key, value)| key.starts_with("--hs-color-") && value.as_str().is_some())
    {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    }
    let Some(keybindings) = settings_object
        .get("keybindings")
        .and_then(Value::as_object)
    else {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    };
    if !keybindings
        .keys()
        .all(|key| WORKSPACE_SETTINGS_KEYBINDING_ACTION_IDS.contains(&key.as_str()))
        || !WORKSPACE_SETTINGS_KEYBINDING_ACTION_IDS
            .iter()
            .all(|action_id| keybindings.contains_key(*action_id))
    {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    }
    let mut normalized_chords = HashSet::new();
    for action_id in WORKSPACE_SETTINGS_KEYBINDING_ACTION_IDS {
        let Some(chord) = keybindings.get(action_id).and_then(Value::as_str) else {
            return Err(StorageError::Validation(
                WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
            ));
        };
        let Some(normalized) = normalize_workspace_settings_chord(chord) else {
            return Err(StorageError::Validation(
                WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
            ));
        };
        if !normalized_chords.insert(normalized) {
            return Err(StorageError::Validation(
                "workspace settings_state duplicate keybinding chord",
            ));
        }
    }
    let Some(settings) = settings_object.get("settings").and_then(Value::as_object) else {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    };
    if !json_string_in(settings.get("view_mode"), &["NSFW", "SFW"])
        || !json_required_bool(settings.get("swarm_board_default_open"))
    {
        return Err(StorageError::Validation(
            WORKSPACE_SETTINGS_SHAPE_VALIDATION_ERROR,
        ));
    }
    Ok(())
}
