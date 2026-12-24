//! MT-194 UserManualStorageModel: embedded SurrealDB store for UserManual pages,
//! sections, anchors, tool entries, feature entries, version metadata, and
//! legacy aliases (migration 0310). EventLedger receipts use the
//! `KNOWLEDGE_USER_MANUAL_ENTRY_RECORDED` family.
//!
//! Authority law (spec 2.3.13.11 / 10.15.8): these rows ARE the UserManual.
//! The compiled-in seed corpus (`super::seed`) is the deterministic input;
//! rendered markdown/HTML are projections. All list reads are bounded.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::surreal::event_ledger::{prepare_event, LedgerWrite};
use crate::storage::surreal::{SurrealDatabase, SurrealStorageError};
use crate::storage::{Database, StorageError, StorageResult};

/// Bound for list/search reads (matches the knowledge API convention).
pub const LIST_CAP: i64 = 500;

// ---------------------------------------------------------------------------
// Row types.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserManualPage {
    pub page_id: String,
    pub slug: String,
    pub title: String,
    pub page_kind: String,
    pub audience: String,
    pub body: Value,
    pub content_hash: String,
    pub manual_version: String,
    pub source_kind: String,
    pub spec_anchors: Vec<String>,
    pub status: String,
    pub superseded_by_slug: Option<String>,
    pub ledger_event_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserManualSection {
    pub section_id: String,
    pub page_id: String,
    pub position: i32,
    pub section_kind: String,
    pub title: String,
    pub body_md: String,
    pub body_json: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserManualAnchor {
    pub anchor_id: String,
    pub page_id: String,
    pub anchor_kind: String,
    pub anchor_value: String,
    /// Empty string when not an HTTP route anchor.
    pub http_method: String,
}

/// One page with its ordered sections and anchors.
pub type ManualPageRows = (
    UserManualPage,
    Vec<UserManualSection>,
    Vec<UserManualAnchor>,
);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserManualToolEntry {
    pub tool_id: String,
    pub page_id: Option<String>,
    pub name: String,
    pub status: String,
    pub ipc_channel: Option<String>,
    pub tauri_command: Option<String>,
    pub cli_flag: Option<String>,
    pub http_route: Option<String>,
    pub http_method: String,
    pub description: String,
    pub expected_input: String,
    pub expected_output: String,
    pub schema_fields: Vec<String>,
    pub common_errors: Vec<String>,
    pub recovery_steps: Vec<String>,
    pub origin: String,
    pub content_hash: String,
    pub manual_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserManualFeatureEntry {
    pub feature_id: String,
    pub title: String,
    pub description: String,
    pub tool_ids: Vec<String>,
    pub origin: String,
    pub content_hash: String,
    pub manual_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserManualVersionRow {
    pub manual_version: String,
    pub seeded_at: DateTime<Utc>,
    pub seed_content_hash: String,
    pub page_count: i32,
    pub tool_count: i32,
    pub feature_count: i32,
    pub ledger_event_id: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegacyAliasRow {
    pub alias: String,
    pub alias_kind: String,
    pub canonical_kind: String,
    pub canonical_ref: String,
    pub deprecation_note: String,
    pub manual_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ManualSearchHit {
    /// `page` | `section` | `tool`.
    pub result_kind: String,
    /// Page slug or tool id.
    pub result_ref: String,
    /// The owning page slug (for sections); equals `result_ref` for pages.
    pub page_slug: Option<String>,
    pub title: String,
    pub excerpt: String,
}

// ---------------------------------------------------------------------------
// Seed input types (`super::seed` builds these; the store persists them).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewManualSection {
    pub section_kind: &'static str,
    pub title: String,
    pub body_md: String,
    pub body_json: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewManualAnchor {
    pub anchor_kind: &'static str,
    pub anchor_value: String,
    /// Empty when not an HTTP route anchor.
    pub http_method: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewUserManualPage {
    pub slug: String,
    pub title: String,
    pub page_kind: &'static str,
    pub audience: &'static str,
    pub spec_anchors: Vec<String>,
    pub sections: Vec<NewManualSection>,
    pub anchors: Vec<NewManualAnchor>,
}

impl NewUserManualPage {
    /// Canonical content hash over everything a reader can observe. The
    /// MT-204 freshness check compares this compiled-in hash against the
    /// stored row: a drifted DB row (or a changed seed without resync) is
    /// `stale_content`, never silent.
    pub fn content_hash(&self) -> String {
        sha256_hex(
            &serde_json::to_string(&json!({
                "slug": self.slug,
                "title": self.title,
                "page_kind": self.page_kind,
                "audience": self.audience,
                "spec_anchors": self.spec_anchors,
                "sections": self.sections,
                "anchors": self.anchors,
            }))
            .expect("manual page serializes"),
        )
    }

    /// The denormalized `body` JSONB mirror persisted on the page row.
    pub fn body_json(&self) -> Value {
        json!({
            "sections": self.sections,
            "anchors": self.anchors,
        })
    }
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Record key of a seeded section.
fn section_row_id(page_id: &str, position: usize) -> String {
    sha256_hex(&format!("{page_id}:section:{position}"))
}

/// Record key of a seeded anchor.
fn anchor_row_id(page_id: &str, anchor: &NewManualAnchor) -> String {
    sha256_hex(&format!(
        "{page_id}:anchor:{}:{}:{}",
        anchor.anchor_kind, anchor.anchor_value, anchor.http_method
    ))
}

fn section_rows_match_seed(stored: &[UserManualSection], expected: &[NewManualSection]) -> bool {
    stored.len() == expected.len()
        && stored
            .iter()
            .zip(expected)
            .enumerate()
            .all(|(position, (stored, expected))| {
                stored.position == position as i32
                    && stored.section_kind.as_str() == expected.section_kind
                    && stored.title.as_str() == expected.title.as_str()
                    && stored.body_md.as_str() == expected.body_md.as_str()
                    && stored.body_json.as_ref() == expected.body_json.as_ref()
            })
}

fn anchor_rows_match_seed(stored: &[UserManualAnchor], expected: &[NewManualAnchor]) -> bool {
    let stored_keys: BTreeSet<_> = stored
        .iter()
        .map(|anchor| {
            (
                anchor.anchor_kind.as_str(),
                anchor.anchor_value.as_str(),
                anchor.http_method.as_str(),
            )
        })
        .collect();
    let expected_keys: BTreeSet<_> = expected
        .iter()
        .map(|anchor| {
            (
                anchor.anchor_kind,
                anchor.anchor_value.as_str(),
                anchor.http_method,
            )
        })
        .collect();
    stored_keys == expected_keys
}

// ---------------------------------------------------------------------------
// Store.
// ---------------------------------------------------------------------------

/// Embedded-SurrealDB UserManual store. Thin: borrows the shared database.
pub struct UserManualStore<'a> {
    db: &'a SurrealDatabase,
}

// ---------------------------------------------------------------------------
// SurrealDB implementation.
// ---------------------------------------------------------------------------

static USER_MANUAL_MUTATION_LOCK: Mutex<()> = Mutex::const_new(());

fn manual_thing(table: &str, id: &str) -> RecordId {
    RecordId::new(table, id.to_owned())
}

fn manual_opt_thing(table: &str, id: Option<&str>) -> Option<RecordId> {
    id.map(|id| manual_thing(table, id))
}

fn manual_key(id: RecordId) -> StorageResult<String> {
    match id.key {
        RecordIdKey::String(value) => Ok(value),
        _ => Err(StorageError::Serialization(
            "UserManual record link does not have a string key".to_owned(),
        )),
    }
}

fn manual_opt_key(id: Option<RecordId>) -> StorageResult<Option<String>> {
    id.map(manual_key).transpose()
}

fn manual_surreal_error(error: SurrealStorageError) -> StorageError {
    StorageError::Database(error.to_string())
}

#[derive(SurrealValue)]
struct ManualPageRecord {
    page_id: String,
    slug: String,
    title: String,
    page_kind: String,
    audience: String,
    body: Value,
    content_hash: String,
    manual_version: String,
    source_kind: String,
    spec_anchors: Vec<String>,
    status: String,
    superseded_by_slug: Option<String>,
    ledger_event_id: Option<RecordId>,
    created_at: Datetime,
    updated_at: Datetime,
}

fn manual_page(row: ManualPageRecord) -> StorageResult<UserManualPage> {
    Ok(UserManualPage {
        page_id: row.page_id,
        slug: row.slug,
        title: row.title,
        page_kind: row.page_kind,
        audience: row.audience,
        body: row.body,
        content_hash: row.content_hash,
        manual_version: row.manual_version,
        source_kind: row.source_kind,
        spec_anchors: row.spec_anchors,
        status: row.status,
        superseded_by_slug: row.superseded_by_slug,
        ledger_event_id: manual_opt_key(row.ledger_event_id)?,
        created_at: row.created_at.into_inner(),
        updated_at: row.updated_at.into_inner(),
    })
}

#[derive(SurrealValue)]
struct ManualSectionRecord {
    section_id: String,
    page_id: RecordId,
    position: i64,
    section_kind: String,
    title: String,
    body_md: String,
    body_json: Option<Value>,
}

fn manual_section(row: ManualSectionRecord) -> StorageResult<UserManualSection> {
    Ok(UserManualSection {
        section_id: row.section_id,
        page_id: manual_key(row.page_id)?,
        position: i32::try_from(row.position)
            .map_err(|_| StorageError::Serialization("manual position exceeds i32".to_owned()))?,
        section_kind: row.section_kind,
        title: row.title,
        body_md: row.body_md,
        body_json: row.body_json,
    })
}

#[derive(SurrealValue)]
struct ManualAnchorRecord {
    anchor_id: String,
    page_id: RecordId,
    anchor_kind: String,
    anchor_value: String,
    http_method: String,
}

fn manual_anchor(row: ManualAnchorRecord) -> StorageResult<UserManualAnchor> {
    Ok(UserManualAnchor {
        anchor_id: row.anchor_id,
        page_id: manual_key(row.page_id)?,
        anchor_kind: row.anchor_kind,
        anchor_value: row.anchor_value,
        http_method: row.http_method,
    })
}

#[derive(SurrealValue)]
struct ManualToolRecord {
    tool_id: String,
    page_id: Option<RecordId>,
    name: String,
    status: String,
    ipc_channel: Option<String>,
    tauri_command: Option<String>,
    cli_flag: Option<String>,
    http_route: Option<String>,
    http_method: String,
    description: String,
    expected_input: String,
    expected_output: String,
    schema_fields: Vec<String>,
    common_errors: Vec<String>,
    recovery_steps: Vec<String>,
    origin: String,
    content_hash: String,
    manual_version: String,
}

fn manual_tool(row: ManualToolRecord) -> StorageResult<UserManualToolEntry> {
    Ok(UserManualToolEntry {
        tool_id: row.tool_id,
        page_id: manual_opt_key(row.page_id)?,
        name: row.name,
        status: row.status,
        ipc_channel: row.ipc_channel,
        tauri_command: row.tauri_command,
        cli_flag: row.cli_flag,
        http_route: row.http_route,
        http_method: row.http_method,
        description: row.description,
        expected_input: row.expected_input,
        expected_output: row.expected_output,
        schema_fields: row.schema_fields,
        common_errors: row.common_errors,
        recovery_steps: row.recovery_steps,
        origin: row.origin,
        content_hash: row.content_hash,
        manual_version: row.manual_version,
    })
}

#[derive(SurrealValue)]
struct ManualFeatureRecord {
    feature_id: String,
    title: String,
    description: String,
    tool_ids: Vec<String>,
    origin: String,
    content_hash: String,
    manual_version: String,
}

fn manual_feature(row: ManualFeatureRecord) -> UserManualFeatureEntry {
    UserManualFeatureEntry {
        feature_id: row.feature_id,
        title: row.title,
        description: row.description,
        tool_ids: row.tool_ids,
        origin: row.origin,
        content_hash: row.content_hash,
        manual_version: row.manual_version,
    }
}

#[derive(SurrealValue)]
struct ManualAliasRecord {
    alias: String,
    alias_kind: String,
    canonical_kind: String,
    canonical_ref: String,
    deprecation_note: String,
    manual_version: String,
}

fn manual_alias(row: ManualAliasRecord) -> LegacyAliasRow {
    LegacyAliasRow {
        alias: row.alias,
        alias_kind: row.alias_kind,
        canonical_kind: row.canonical_kind,
        canonical_ref: row.canonical_ref,
        deprecation_note: row.deprecation_note,
        manual_version: row.manual_version,
    }
}

#[derive(SurrealValue)]
struct ManualVersionRecord {
    manual_version: String,
    seeded_at: Datetime,
    seed_content_hash: String,
    page_count: i64,
    tool_count: i64,
    feature_count: i64,
    ledger_event_id: Option<RecordId>,
    note: String,
}

fn manual_version(row: ManualVersionRecord) -> StorageResult<UserManualVersionRow> {
    Ok(UserManualVersionRow {
        manual_version: row.manual_version,
        seeded_at: row.seeded_at.into_inner(),
        seed_content_hash: row.seed_content_hash,
        page_count: i32::try_from(row.page_count)
            .map_err(|_| StorageError::Serialization("manual page_count exceeds i32".to_owned()))?,
        tool_count: i32::try_from(row.tool_count)
            .map_err(|_| StorageError::Serialization("manual tool_count exceeds i32".to_owned()))?,
        feature_count: i32::try_from(row.feature_count).map_err(|_| {
            StorageError::Serialization("manual feature_count exceeds i32".to_owned())
        })?,
        ledger_event_id: manual_opt_key(row.ledger_event_id)?,
        note: row.note,
    })
}

impl<'a> UserManualStore<'a> {
    pub fn new(db: &'a SurrealDatabase) -> Self {
        Self { db }
    }

    pub fn db(&self) -> &'a SurrealDatabase {
        self.db
    }

    pub async fn ensure_seeded(&self) -> StorageResult<super::seed::SeedReport> {
        super::seed::ensure_seeded(self.db).await
    }

    async fn rows<R, B>(&self, statement: &'static str, bindings: B) -> StorageResult<Vec<R>>
    where
        R: SurrealValue + Send + 'static,
        B: SurrealValue + Send + 'static,
    {
        self.db
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move { database.query_values(statement, bindings).await })
            })
            .await
            .map_err(manual_surreal_error)
    }

    async fn rows_at<R, B>(
        &self,
        statement: &'static str,
        bindings: B,
        index: usize,
    ) -> StorageResult<Vec<R>>
    where
        R: SurrealValue + Send + 'static,
        B: SurrealValue + Send + 'static,
    {
        self.db
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move { database.query_values_at(statement, bindings, index).await })
            })
            .await
            .map_err(manual_surreal_error)
    }

    fn manual_receipt_event(
        &self,
        action: &str,
        subject: &str,
        payload: Value,
    ) -> StorageResult<NewKernelEvent> {
        NewKernelEvent::builder(
            format!("UM-{}", Uuid::now_v7()),
            format!("UMS-{}", Uuid::now_v7()),
            KernelEventType::KnowledgeUserManualEntryRecorded,
            KernelActor::System("user_manual".to_owned()),
        )
        .aggregate("user_manual_entry", subject)
        .idempotency_key(format!("UMR-{}", Uuid::now_v7()))
        .source_component("user_manual::store")
        .payload(json!({"action": action, "subject": subject, "detail": payload}))
        .build()
        .map_err(|_| StorageError::Validation("user manual receipt event invalid"))
    }

    /// Receipt for a page mutation whose idempotency key is a fingerprint of
    /// (action, subject, predecessor fingerprint, target). Two writers that read
    /// the same predecessor and write the same target derive the same key, so
    /// the second one collides at the store (the in-transaction THROW, backed by
    /// the UNIQUE `idx_kernel_event_ledger_idempotency` index) instead of
    /// appending a second receipt (WP-1 98efa4d0 user_manual/store.rs:672-698).
    fn manual_mutation_receipt_event(
        &self,
        action: &str,
        subject: &str,
        payload: Value,
        predecessor: &str,
    ) -> StorageResult<NewKernelEvent> {
        let target = serde_json::to_string(&payload)
            .map_err(|_| StorageError::Validation("user manual mutation payload invalid"))?;
        let idempotency_key = format!(
            "UMR-MUT-{}",
            sha256_hex(&format!("{action}\0{subject}\0{predecessor}\0{target}"))
        );
        NewKernelEvent::builder(
            format!("UM-{}", Uuid::now_v7()),
            format!("UMS-{}", Uuid::now_v7()),
            KernelEventType::KnowledgeUserManualEntryRecorded,
            KernelActor::System("user_manual".to_owned()),
        )
        .aggregate("user_manual_entry", subject)
        .idempotency_key(idempotency_key)
        .source_component("user_manual::store")
        .payload(json!({
            "action": action,
            "subject": subject,
            "detail": {"predecessor_fingerprint": predecessor, "target": payload},
        }))
        .build()
        .map_err(|_| StorageError::Validation("user manual receipt event invalid"))
    }

    fn page_mutation_receipt_event(
        &self,
        page: &NewUserManualPage,
        existing: &Option<(
            UserManualPage,
            Vec<UserManualSection>,
            Vec<UserManualAnchor>,
        )>,
        content_hash: &str,
        manual_version: &str,
        status: &str,
        absent_after: Option<&str>,
    ) -> StorageResult<NewKernelEvent> {
        let predecessor =
            match existing {
                Some(stored) => sha256_hex(&serde_json::to_string(stored).map_err(|_| {
                    StorageError::Validation("user manual page predecessor invalid")
                })?),
                None => absent_after
                    .map(|receipt| format!("absent-after:{receipt}"))
                    .unwrap_or_else(|| "absent".to_owned()),
            };
        self.manual_mutation_receipt_event(
            if existing.is_some() {
                "page_updated"
            } else {
                "page_seeded"
            },
            &page.slug,
            json!({
                "content_hash": content_hash,
                "manual_version": manual_version,
                "page_kind": page.page_kind,
                "status": status,
            }),
            &predecessor,
        )
    }

    pub async fn append_manual_receipt(
        &self,
        action: &str,
        subject: &str,
        payload: Value,
    ) -> StorageResult<String> {
        Ok(self
            .db
            .append_kernel_event(self.manual_receipt_event(action, subject, payload)?)
            .await?
            .event_id)
    }

    pub async fn upsert_page(
        &self,
        page: &NewUserManualPage,
        manual_version: &str,
        status: &str,
    ) -> StorageResult<(String, bool)> {
        let (id, changed, _) = self
            .upsert_seed_page(page, manual_version, status, None)
            .await?;
        Ok((id, changed))
    }

    // Only the completed corpus can attest that a now-missing page was committed.
    // Verify its exact target and the still-current seed inside the page transaction.
    async fn completed_page_receipt(
        &self,
        seed: &UserManualVersionRow,
        slug: &str,
    ) -> StorageResult<Option<String>> {
        let Some(receipt) = &seed.ledger_event_id else {
            return Ok(None);
        };
        #[derive(SurrealValue)]
        struct Bindings {
            receipt: RecordId,
            version: String,
            hash: String,
        }
        #[derive(SurrealValue)]
        struct Witness {
            receipts: Option<Value>,
        }
        let rows = self
            .rows::<Witness, _>(
                "SELECT payload.detail.page_receipts AS receipts FROM $receipt \
                 WHERE source_component = 'user_manual::store' AND aggregate_type = 'user_manual_entry' \
                 AND aggregate_id = $version AND payload.action = 'corpus_seeded' \
                 AND payload.detail.seed_content_hash = $hash LIMIT 1;",
                Bindings {
                    receipt: manual_thing("kernel_event_ledger", receipt),
                    version: seed.manual_version.clone(),
                    hash: seed.seed_content_hash.clone(),
                },
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|row| row.receipts.as_ref())
            .and_then(|receipts| receipts.get(slug))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    pub(super) async fn upsert_seed_page(
        &self,
        page: &NewUserManualPage,
        manual_version: &str,
        status: &str,
        prior_seed: Option<&UserManualVersionRow>,
    ) -> StorageResult<(String, bool, Option<String>)> {
        let _guard = USER_MANUAL_MUTATION_LOCK.lock().await;
        let content_hash = page.content_hash();
        let existing = self.get_page_by_slug(&page.slug).await?;
        if let Some((stored, sections, anchors)) = &existing {
            if stored.manual_version == manual_version
                && stored.status == status
                && stored.content_hash == content_hash
                && section_rows_match_seed(sections, &page.sections)
                && anchor_rows_match_seed(anchors, &page.anchors)
            {
                return Ok((
                    stored.page_id.clone(),
                    false,
                    stored.ledger_event_id.clone(),
                ));
            }
        }
        let page_id = existing
            .as_ref()
            .map(|(page, _, _)| page.page_id.clone())
            .unwrap_or_else(|| page.slug.clone());
        let completed_receipt = match (existing.is_none(), prior_seed) {
            (true, Some(seed)) => self.completed_page_receipt(seed, &page.slug).await?,
            _ => None,
        };
        // A page that a resync removed comes back as a new mutation: its last removal is part
        // of the predecessor, so the receipt of its earlier creation cannot block it.
        let removal_receipt = match &existing {
            None => self.last_page_removal_receipt(&page.slug).await?,
            Some(_) => None,
        };
        let absent_after = match (&completed_receipt, &removal_receipt) {
            (Some(completed), Some(removal)) => Some(format!("{completed}:{removal}")),
            (Some(receipt), None) | (None, Some(receipt)) => Some(receipt.clone()),
            (None, None) => None,
        };
        let (receipt, event) = prepare_event(self.page_mutation_receipt_event(
            page,
            &existing,
            &content_hash,
            manual_version,
            status,
            absent_after.as_deref(),
        )?)?;
        #[derive(SurrealValue)]
        struct SectionInput {
            section_id: String,
            page_id: RecordId,
            position: i64,
            section_kind: String,
            title: String,
            body_md: String,
            body_json: Option<Value>,
        }
        #[derive(SurrealValue)]
        struct AnchorInput {
            anchor_id: String,
            page_id: RecordId,
            anchor_kind: String,
            anchor_value: String,
            http_method: String,
        }
        #[derive(SurrealValue)]
        struct Bindings {
            page_id: String,
            page_record: RecordId,
            slug: String,
            title: String,
            page_kind: String,
            audience: String,
            body: Value,
            content_hash: String,
            manual_version: String,
            spec_anchors: Vec<String>,
            status: String,
            receipt: RecordId,
            event: LedgerWrite,
            prior_seed: Option<RecordId>,
            prior_page: Option<RecordId>,
            sections: Vec<SectionInput>,
            anchors: Vec<AnchorInput>,
        }
        let page_record = manual_thing("user_manual_pages", &page_id);
        let sections = page
            .sections
            .iter()
            .enumerate()
            .map(|(position, section)| SectionInput {
                section_id: section_row_id(&page_id, position),
                page_id: page_record.clone(),
                position: position as i64,
                section_kind: section.section_kind.to_owned(),
                title: section.title.clone(),
                body_md: section.body_md.clone(),
                body_json: section.body_json.clone(),
            })
            .collect();
        let anchors = page
            .anchors
            .iter()
            .map(|anchor| AnchorInput {
                anchor_id: anchor_row_id(&page_id, anchor),
                page_id: page_record.clone(),
                anchor_kind: anchor.anchor_kind.to_owned(),
                anchor_value: anchor.anchor_value.clone(),
                http_method: anchor.http_method.to_owned(),
            })
            .collect();
        self.rows_at::<surrealdb::types::Value, _>(
            "BEGIN TRANSACTION; LET $event_existing = (SELECT VALUE id FROM kernel_event_ledger WHERE idempotency_key = $event.idempotency_key LIMIT 2); IF array::len($event_existing) != 0 \
                OR ($prior_page != NONE AND (record::exists($page_record) \
                    OR (SELECT VALUE ledger_event_id FROM user_manual_versions WHERE manual_version = $manual_version LIMIT 1)[0] != $prior_seed \
                    OR (SELECT VALUE id FROM $prior_page WHERE source_component = 'user_manual::store' \
                        AND aggregate_type = 'user_manual_entry' AND aggregate_id = $slug \
                        AND payload.action IN ['page_seeded', 'page_updated'] \
                        AND payload.detail.target.content_hash = $content_hash \
                        AND payload.detail.target.manual_version = $manual_version LIMIT 1)[0] != $prior_page)) \
                { THROW 'user manual page receipt already exists without this mutation'; }; CREATE $event.record CONTENT { event_id: $event.event_id, event_version: $event.event_version, kernel_task_run_id: $event.kernel_task_run_id, session_run_id: $event.session_run_id, aggregate_type: $event.aggregate_type, aggregate_id: $event.aggregate_id, idempotency_key: $event.idempotency_key, event_type: $event.event_type, actor_kind: $event.actor_kind, actor_id: $event.actor_id, causation_id: $event.causation_id, correlation_id: $event.correlation_id, payload_hash: $event.payload_hash, source_component: $event.source_component, payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, created_at: $event.created_at }; UPSERT $page_record CONTENT { page_id: $page_id, slug: $slug, title: $title, page_kind: $page_kind, audience: $audience, body: $body, content_hash: $content_hash, manual_version: $manual_version, source_kind: 'builtin_seed', spec_anchors: $spec_anchors, status: $status, ledger_event_id: $receipt, created_at: IF created_at = NONE { time::now() } ELSE { created_at }, updated_at: time::now() }; DELETE user_manual_sections WHERE page_id = $page_record; DELETE user_manual_anchors WHERE page_id = $page_record; FOR $section IN $sections { CREATE type::record('user_manual_sections', $section.section_id) CONTENT $section; }; FOR $anchor IN $anchors { CREATE type::record('user_manual_anchors', $anchor.anchor_id) CONTENT $anchor; }; COMMIT TRANSACTION;",
            Bindings { page_id: page_id.clone(), page_record, slug: page.slug.clone(), title: page.title.clone(), page_kind: page.page_kind.to_owned(), audience: page.audience.to_owned(), body: page.body_json(), content_hash, manual_version: manual_version.to_owned(), spec_anchors: page.spec_anchors.clone(), status: status.to_owned(), receipt: event.record.clone(), event,
                prior_seed: manual_opt_thing("kernel_event_ledger", prior_seed.and_then(|seed| seed.ledger_event_id.as_deref())),
                prior_page: manual_opt_thing("kernel_event_ledger", completed_receipt.as_deref()),
                sections, anchors },
            4,
        ).await?;
        Ok((page_id, true, Some(receipt.event_id)))
    }

    async fn last_page_removal_receipt(&self, slug: &str) -> StorageResult<Option<String>> {
        Ok(self
            .db
            .list_kernel_events_for_aggregate("user_manual_entry", slug)
            .await?
            .into_iter()
            .rev()
            .find(|event| event.payload["action"] == "page_removed")
            .map(|event| event.event_id))
    }

    /// Remove a stored `builtin_seed` page that the running corpus does not declare, with its
    /// sections and anchors, and append a `page_removed` receipt in the same transaction. The
    /// caller decides that the slug is not declared. A page of another source kind is kept.
    pub(super) async fn remove_surplus_seed_page(&self, slug: &str) -> StorageResult<bool> {
        let _guard = USER_MANUAL_MUTATION_LOCK.lock().await;
        let Some(stored) = self.get_page_by_slug(slug).await? else {
            return Ok(false);
        };
        let page = &stored.0;
        if page.source_kind != "builtin_seed" {
            return Ok(false);
        }
        let predecessor = sha256_hex(
            &serde_json::to_string(&stored)
                .map_err(|_| StorageError::Validation("user manual page predecessor invalid"))?,
        );
        let (_, event) = prepare_event(self.manual_mutation_receipt_event(
            "page_removed",
            slug,
            json!({
                "content_hash": page.content_hash,
                "manual_version": page.manual_version,
                "page_kind": page.page_kind,
            }),
            &predecessor,
        )?)?;
        #[derive(SurrealValue)]
        struct Bindings {
            page_record: RecordId,
            content_hash: String,
            page_receipt: Option<RecordId>,
            event: LedgerWrite,
        }
        self.rows_at::<surrealdb::types::Value, _>(
            "BEGIN TRANSACTION; IF array::len((SELECT VALUE id FROM $page_record WHERE source_kind = 'builtin_seed' \
                AND content_hash = $content_hash AND ledger_event_id = $page_receipt LIMIT 1)) != 1 \
                { THROW 'user manual page changed before its removal'; }; CREATE $event.record CONTENT { event_id: $event.event_id, event_version: $event.event_version, kernel_task_run_id: $event.kernel_task_run_id, session_run_id: $event.session_run_id, aggregate_type: $event.aggregate_type, aggregate_id: $event.aggregate_id, idempotency_key: $event.idempotency_key, event_type: $event.event_type, actor_kind: $event.actor_kind, actor_id: $event.actor_id, causation_id: $event.causation_id, correlation_id: $event.correlation_id, payload_hash: $event.payload_hash, source_component: $event.source_component, payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, created_at: $event.created_at }; DELETE user_manual_sections WHERE page_id = $page_record; DELETE user_manual_anchors WHERE page_id = $page_record; DELETE $page_record; COMMIT TRANSACTION;",
            Bindings {
                page_record: manual_thing("user_manual_pages", &page.page_id),
                content_hash: page.content_hash.clone(),
                page_receipt: manual_opt_thing(
                    "kernel_event_ledger",
                    page.ledger_event_id.as_deref(),
                ),
                event,
            },
            5,
        )
        .await?;
        Ok(true)
    }

    /// Test-only counterfactual: commit the receipt a concurrent writer of this
    /// exact (absent -> page) mutation would have committed, without the page.
    #[cfg(feature = "test-utils")]
    pub(crate) async fn fixture_inject_page_receipt_without_mutation(
        &self,
        page: &NewUserManualPage,
        manual_version: &str,
    ) -> StorageResult<String> {
        if self.get_page_by_slug(&page.slug).await?.is_some() {
            return Err(StorageError::Validation(
                "orphan receipt fixture requires an absent page",
            ));
        }
        let event = self.page_mutation_receipt_event(
            page,
            &None,
            &page.content_hash(),
            manual_version,
            "current",
            None,
        )?;
        Ok(self.db.append_kernel_event(event).await?.event_id)
    }

    pub(crate) async fn page_child_rows_match_seed(
        &self,
        page_id: &str,
        page: &NewUserManualPage,
    ) -> StorageResult<bool> {
        Ok(
            section_rows_match_seed(&self.sections_for(page_id).await?, &page.sections)
                && anchor_rows_match_seed(&self.anchors_for(page_id).await?, &page.anchors),
        )
    }

    pub async fn get_page_by_slug(
        &self,
        slug: &str,
    ) -> StorageResult<Option<ManualPageRows>> {
        #[derive(SurrealValue)]
        struct Bindings {
            slug: String,
        }
        let Some(row) = self
            .rows::<ManualPageRecord, _>(
                "SELECT * FROM user_manual_pages WHERE slug = $slug LIMIT 1;",
                Bindings {
                    slug: slug.to_owned(),
                },
            )
            .await?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let page = manual_page(row)?;
        let sections = self.sections_for(&page.page_id).await?;
        let anchors = self.anchors_for(&page.page_id).await?;
        Ok(Some((page, sections, anchors)))
    }

    pub async fn sections_for(&self, page_id: &str) -> StorageResult<Vec<UserManualSection>> {
        #[derive(SurrealValue)]
        struct Bindings {
            page: RecordId,
            limit: i64,
        }
        self.rows::<ManualSectionRecord, _>("SELECT * FROM user_manual_sections WHERE page_id = $page ORDER BY position ASC LIMIT $limit;", Bindings { page: manual_thing("user_manual_pages", page_id), limit: LIST_CAP }).await?.into_iter().map(manual_section).collect()
    }

    /// Every section of the page, read in steps of [`LIST_CAP`].
    async fn all_sections_for(&self, page_id: &str) -> StorageResult<Vec<UserManualSection>> {
        #[derive(SurrealValue)]
        struct Bindings {
            page: RecordId,
            after: i64,
            limit: i64,
        }
        let mut sections: Vec<UserManualSection> = Vec::new();
        loop {
            let after = sections.last().map_or(-1, |section| i64::from(section.position));
            let step = self.rows::<ManualSectionRecord, _>("SELECT * FROM user_manual_sections WHERE page_id = $page AND position > $after ORDER BY position ASC LIMIT $limit;", Bindings { page: manual_thing("user_manual_pages", page_id), after, limit: LIST_CAP }).await?;
            let is_last = step.len() < LIST_CAP as usize;
            for row in step {
                sections.push(manual_section(row)?);
            }
            if is_last {
                return Ok(sections);
            }
        }
    }

    pub async fn anchors_for(&self, page_id: &str) -> StorageResult<Vec<UserManualAnchor>> {
        #[derive(SurrealValue)]
        struct Bindings {
            page: RecordId,
            limit: i64,
        }
        self.rows::<ManualAnchorRecord, _>("SELECT * FROM user_manual_anchors WHERE page_id = $page ORDER BY anchor_kind, anchor_value LIMIT $limit;", Bindings { page: manual_thing("user_manual_pages", page_id), limit: LIST_CAP }).await?.into_iter().map(manual_anchor).collect()
    }

    pub async fn list_pages(
        &self,
        page_kind: Option<&str>,
        audience: Option<&str>,
        limit: i64,
    ) -> StorageResult<Vec<UserManualPage>> {
        #[derive(SurrealValue)]
        struct Bindings {
            page_kind: Option<String>,
            audience: Option<String>,
            limit: i64,
        }
        self.rows::<ManualPageRecord, _>("SELECT * FROM user_manual_pages WHERE ($page_kind = NONE OR page_kind = $page_kind) AND ($audience = NONE OR audience = $audience) ORDER BY slug ASC LIMIT $limit;", Bindings { page_kind: page_kind.map(str::to_owned), audience: audience.map(str::to_owned), limit: limit.clamp(1, LIST_CAP) }).await?.into_iter().map(manual_page).collect()
    }

    /// The pages that follow `slug`, at most [`LIST_CAP`]. Fewer than that are the last ones.
    async fn pages_after(&self, slug: &str) -> StorageResult<Vec<UserManualPage>> {
        #[derive(SurrealValue)]
        struct Bindings {
            after: String,
            limit: i64,
        }
        self.rows::<ManualPageRecord, _>("SELECT * FROM user_manual_pages WHERE slug > $after ORDER BY slug ASC LIMIT $limit;", Bindings { after: slug.to_owned(), limit: LIST_CAP }).await?.into_iter().map(manual_page).collect()
    }

    pub async fn anchors_by_kind(&self, anchor_kind: &str) -> StorageResult<Vec<UserManualAnchor>> {
        #[derive(SurrealValue)]
        struct Bindings {
            kind: String,
            limit: i64,
        }
        self.rows::<ManualAnchorRecord, _>("SELECT * FROM user_manual_anchors WHERE anchor_kind = $kind ORDER BY anchor_value LIMIT $limit;", Bindings { kind: anchor_kind.to_owned(), limit: LIST_CAP }).await?.into_iter().map(manual_anchor).collect()
    }

    /// Every page that this page links to, and every page that links to it. The database selects the links, so
    /// other anchors of a page take no place away from them.
    pub async fn page_links(
        &self,
        slug: &str,
    ) -> StorageResult<Option<(Vec<String>, Vec<String>)>> {
        let Some((page, _, _)) = self.get_page_by_slug(slug).await? else {
            return Ok(None);
        };
        #[derive(SurrealValue)]
        struct Outbound {
            page: RecordId,
        }
        #[derive(SurrealValue)]
        struct Inbound {
            slug: String,
        }
        let mut outbound = self.rows::<String, _>("SELECT VALUE anchor_value FROM user_manual_anchors WHERE page_id = $page AND anchor_kind = 'page_link';", Outbound { page: manual_thing("user_manual_pages", &page.page_id) }).await?;
        outbound.sort();
        let mut inbound = self.rows::<String, _>("SELECT VALUE page_id.slug FROM user_manual_anchors WHERE anchor_kind = 'page_link' AND anchor_value = $slug;", Inbound { slug: slug.to_owned() }).await?;
        inbound.sort();
        inbound.dedup();
        Ok(Some((outbound, inbound)))
    }

    /// Searches every stored page, section and tool, in steps of [`LIST_CAP`]. Only the answer is limited.
    pub async fn search(&self, query: &str, limit: i64) -> StorageResult<Vec<ManualSearchHit>> {
        let Some(mut matcher) = ManualMatcher::new(query) else {
            return Ok(Vec::new());
        };
        let mut after = String::new();
        loop {
            let pages = self.pages_after(&after).await?;
            for page in &pages {
                matcher.match_page(page, &self.all_sections_for(&page.page_id).await?);
            }
            match pages.last() {
                Some(last) if pages.len() == LIST_CAP as usize => after = last.slug.clone(),
                _ => break,
            }
        }
        after.clear();
        loop {
            let tools = self.tools_after(&after).await?;
            matcher.match_tools(&tools);
            match tools.last() {
                Some(last) if tools.len() == LIST_CAP as usize => after = last.tool_id.clone(),
                _ => break,
            }
        }
        Ok(matcher.into_hits(limit))
    }

    pub async fn upsert_tool_entry(&self, entry: &UserManualToolEntry) -> StorageResult<bool> {
        if self.get_tool_entry(&entry.tool_id).await?.as_ref() == Some(entry) {
            return Ok(false);
        }
        #[derive(SurrealValue)]
        struct Bindings {
            id: String,
            page: Option<RecordId>,
            name: String,
            status: String,
            ipc: Option<String>,
            tauri: Option<String>,
            cli: Option<String>,
            route: Option<String>,
            method: String,
            description: String,
            input: String,
            output: String,
            fields: Vec<String>,
            errors: Vec<String>,
            recovery: Vec<String>,
            origin: String,
            hash: String,
            version: String,
        }
        self.rows::<surrealdb::types::Value, _>("UPSERT type::record('user_manual_tool_entries', $id) CONTENT { tool_id: $id, page_id: $page, name: $name, status: $status, ipc_channel: $ipc, tauri_command: $tauri, cli_flag: $cli, http_route: $route, http_method: $method, description: $description, expected_input: $input, expected_output: $output, schema_fields: $fields, common_errors: $errors, recovery_steps: $recovery, origin: $origin, content_hash: $hash, manual_version: $version, updated_at: time::now() };", Bindings { id: entry.tool_id.clone(), page: manual_opt_thing("user_manual_pages", entry.page_id.as_deref()), name: entry.name.clone(), status: entry.status.clone(), ipc: entry.ipc_channel.clone(), tauri: entry.tauri_command.clone(), cli: entry.cli_flag.clone(), route: entry.http_route.clone(), method: entry.http_method.clone(), description: entry.description.clone(), input: entry.expected_input.clone(), output: entry.expected_output.clone(), fields: entry.schema_fields.clone(), errors: entry.common_errors.clone(), recovery: entry.recovery_steps.clone(), origin: entry.origin.clone(), hash: entry.content_hash.clone(), version: entry.manual_version.clone() }).await?;
        Ok(true)
    }

    pub async fn get_tool_entry(
        &self,
        tool_id: &str,
    ) -> StorageResult<Option<UserManualToolEntry>> {
        #[derive(SurrealValue)]
        struct Bindings {
            id: String,
        }
        self.rows::<ManualToolRecord, _>(
            "SELECT * FROM user_manual_tool_entries WHERE tool_id = $id LIMIT 1;",
            Bindings {
                id: tool_id.to_owned(),
            },
        )
        .await?
        .into_iter()
        .next()
        .map(manual_tool)
        .transpose()
    }
    pub async fn list_tool_entries(
        &self,
        status: Option<&str>,
        origin: Option<&str>,
        limit: i64,
    ) -> StorageResult<Vec<UserManualToolEntry>> {
        #[derive(SurrealValue)]
        struct Bindings {
            status: Option<String>,
            origin: Option<String>,
            limit: i64,
        }
        self.rows::<ManualToolRecord, _>("SELECT * FROM user_manual_tool_entries WHERE ($status = NONE OR status = $status) AND ($origin = NONE OR origin = $origin) ORDER BY tool_id LIMIT $limit;", Bindings { status: status.map(str::to_owned), origin: origin.map(str::to_owned), limit: limit.clamp(1, LIST_CAP) }).await?.into_iter().map(manual_tool).collect()
    }

    /// The tool entries that follow `tool_id`, at most [`LIST_CAP`]. Fewer than that are the last ones.
    async fn tools_after(&self, tool_id: &str) -> StorageResult<Vec<UserManualToolEntry>> {
        #[derive(SurrealValue)]
        struct Bindings {
            after: String,
            limit: i64,
        }
        self.rows::<ManualToolRecord, _>("SELECT * FROM user_manual_tool_entries WHERE tool_id > $after ORDER BY tool_id ASC LIMIT $limit;", Bindings { after: tool_id.to_owned(), limit: LIST_CAP }).await?.into_iter().map(manual_tool).collect()
    }

    pub async fn upsert_feature_entry(
        &self,
        entry: &UserManualFeatureEntry,
    ) -> StorageResult<bool> {
        if self.get_feature_entry(&entry.feature_id).await?.as_ref() == Some(entry) {
            return Ok(false);
        }
        #[derive(SurrealValue)]
        struct Bindings {
            id: String,
            title: String,
            description: String,
            tools: Vec<String>,
            origin: String,
            hash: String,
            version: String,
        }
        self.rows::<surrealdb::types::Value, _>("UPSERT type::record('user_manual_feature_entries', $id) CONTENT { feature_id: $id, title: $title, description: $description, tool_ids: $tools, origin: $origin, content_hash: $hash, manual_version: $version, updated_at: time::now() };", Bindings { id: entry.feature_id.clone(), title: entry.title.clone(), description: entry.description.clone(), tools: entry.tool_ids.clone(), origin: entry.origin.clone(), hash: entry.content_hash.clone(), version: entry.manual_version.clone() }).await?;
        Ok(true)
    }
    pub async fn get_feature_entry(
        &self,
        feature_id: &str,
    ) -> StorageResult<Option<UserManualFeatureEntry>> {
        #[derive(SurrealValue)]
        struct Bindings {
            id: String,
        }
        Ok(self
            .rows::<ManualFeatureRecord, _>(
                "SELECT * FROM user_manual_feature_entries WHERE feature_id = $id LIMIT 1;",
                Bindings {
                    id: feature_id.to_owned(),
                },
            )
            .await?
            .into_iter()
            .next()
            .map(manual_feature))
    }
    pub async fn list_feature_entries(
        &self,
        limit: i64,
    ) -> StorageResult<Vec<UserManualFeatureEntry>> {
        #[derive(SurrealValue)]
        struct Bindings {
            limit: i64,
        }
        Ok(self
            .rows::<ManualFeatureRecord, _>(
                "SELECT * FROM user_manual_feature_entries ORDER BY feature_id LIMIT $limit;",
                Bindings {
                    limit: limit.clamp(1, LIST_CAP),
                },
            )
            .await?
            .into_iter()
            .map(manual_feature)
            .collect())
    }

    pub async fn upsert_legacy_alias(&self, alias: &LegacyAliasRow) -> StorageResult<bool> {
        if self.get_legacy_alias(&alias.alias).await?.as_ref() == Some(alias) {
            return Ok(false);
        }
        #[derive(SurrealValue)]
        struct Bindings {
            alias: String,
            alias_kind: String,
            canonical_kind: String,
            canonical_ref: String,
            note: String,
            version: String,
        }
        self.rows::<surrealdb::types::Value, _>("UPSERT type::record('user_manual_legacy_aliases', $alias) CONTENT { alias: $alias, alias_kind: $alias_kind, canonical_kind: $canonical_kind, canonical_ref: $canonical_ref, deprecation_note: $note, manual_version: $version, updated_at: time::now() };", Bindings { alias: alias.alias.clone(), alias_kind: alias.alias_kind.clone(), canonical_kind: alias.canonical_kind.clone(), canonical_ref: alias.canonical_ref.clone(), note: alias.deprecation_note.clone(), version: alias.manual_version.clone() }).await?;
        Ok(true)
    }
    pub async fn get_legacy_alias(&self, alias: &str) -> StorageResult<Option<LegacyAliasRow>> {
        #[derive(SurrealValue)]
        struct Bindings {
            alias: String,
        }
        Ok(self
            .rows::<ManualAliasRecord, _>(
                "SELECT * FROM user_manual_legacy_aliases WHERE alias = $alias LIMIT 1;",
                Bindings {
                    alias: alias.to_owned(),
                },
            )
            .await?
            .into_iter()
            .next()
            .map(manual_alias))
    }
    pub async fn list_legacy_aliases(&self) -> StorageResult<Vec<LegacyAliasRow>> {
        #[derive(SurrealValue)]
        struct Bindings {
            limit: i64,
        }
        Ok(self
            .rows::<ManualAliasRecord, _>(
                "SELECT * FROM user_manual_legacy_aliases ORDER BY alias LIMIT $limit;",
                Bindings { limit: LIST_CAP },
            )
            .await?
            .into_iter()
            .map(manual_alias)
            .collect())
    }

    pub async fn record_version(
        &self,
        manual_version_value: &str,
        seed_content_hash: &str,
        page_count: i32,
        tool_count: i32,
        feature_count: i32,
        ledger_event_id: Option<&str>,
        note: &str,
    ) -> StorageResult<()> {
        #[derive(SurrealValue)]
        struct Bindings {
            version: String,
            hash: String,
            pages: i32,
            tools: i32,
            features: i32,
            event: Option<RecordId>,
            note: String,
        }
        self.rows::<surrealdb::types::Value, _>("UPSERT type::record('user_manual_versions', $version) CONTENT { manual_version: $version, seeded_at: time::now(), seed_content_hash: $hash, page_count: $pages, tool_count: $tools, feature_count: $features, ledger_event_id: $event, note: $note };", Bindings { version: manual_version_value.to_owned(), hash: seed_content_hash.to_owned(), pages: page_count, tools: tool_count, features: feature_count, event: manual_opt_thing("kernel_event_ledger", ledger_event_id), note: note.to_owned() }).await?;
        Ok(())
    }
    pub async fn record_version_with_receipt(
        &self,
        manual_version_value: &str,
        seed_content_hash: &str,
        page_count: i32,
        tool_count: i32,
        feature_count: i32,
        receipt_payload: Value,
        note: &str,
    ) -> StorageResult<String> {
        let (receipt, event) = prepare_event(self.manual_receipt_event(
            "corpus_seeded",
            manual_version_value,
            receipt_payload,
        )?)?;
        #[derive(SurrealValue)]
        struct Bindings {
            version: String,
            hash: String,
            pages: i32,
            tools: i32,
            features: i32,
            receipt: RecordId,
            note: String,
            event: LedgerWrite,
        }
        self.rows_at::<surrealdb::types::Value, _>(
            "BEGIN TRANSACTION; CREATE $event.record CONTENT { event_id: $event.event_id, event_version: $event.event_version, kernel_task_run_id: $event.kernel_task_run_id, session_run_id: $event.session_run_id, aggregate_type: $event.aggregate_type, aggregate_id: $event.aggregate_id, idempotency_key: $event.idempotency_key, event_type: $event.event_type, actor_kind: $event.actor_kind, actor_id: $event.actor_id, causation_id: $event.causation_id, correlation_id: $event.correlation_id, payload_hash: $event.payload_hash, source_component: $event.source_component, payload: $event.payload, wsids: $event.wsids, authority_resource_id: $event.authority_resource_id, authority_session_id: $event.authority_session_id, authority_capability_id: $event.authority_capability_id, authority_action: $event.authority_action, created_at: $event.created_at }; UPSERT type::record('user_manual_versions', $version) CONTENT { manual_version: $version, seeded_at: time::now(), seed_content_hash: $hash, page_count: $pages, tool_count: $tools, feature_count: $features, ledger_event_id: $receipt, note: $note }; COMMIT TRANSACTION;",
            Bindings { version: manual_version_value.to_owned(), hash: seed_content_hash.to_owned(), pages: page_count, tools: tool_count, features: feature_count, receipt: event.record.clone(), note: note.to_owned(), event },
            2,
        ).await?;
        Ok(receipt.event_id)
    }
    pub async fn get_version(
        &self,
        manual_version_value: &str,
    ) -> StorageResult<Option<UserManualVersionRow>> {
        #[derive(SurrealValue)]
        struct Bindings {
            version: String,
        }
        self.rows::<ManualVersionRecord, _>(
            "SELECT * FROM user_manual_versions WHERE manual_version = $version LIMIT 1;",
            Bindings {
                version: manual_version_value.to_owned(),
            },
        )
        .await?
        .into_iter()
        .next()
        .map(manual_version)
        .transpose()
    }
}

fn linked_slugs(anchors: &[UserManualAnchor]) -> Vec<String> {
    anchors
        .iter()
        .filter(|anchor| anchor.anchor_kind == "page_link")
        .map(|anchor| anchor.anchor_value.clone())
        .collect()
}

fn links_to(anchors: &[UserManualAnchor], slug: &str) -> bool {
    anchors
        .iter()
        .any(|anchor| anchor.anchor_kind == "page_link" && anchor.anchor_value == slug)
}

/// The search rule of the manual, the same for stored rows and the built-in corpus.
struct ManualMatcher<'q> {
    query: &'q str,
    needle: String,
    pages: Vec<ManualSearchHit>,
    sections: Vec<ManualSearchHit>,
    tools: Vec<ManualSearchHit>,
}

impl<'q> ManualMatcher<'q> {
    /// `None` when there is nothing to search for.
    fn new(query: &'q str) -> Option<Self> {
        let query = query.trim();
        let needle = query.to_lowercase();
        (!needle.is_empty()).then(|| Self {
            query,
            needle,
            pages: Vec::new(),
            sections: Vec::new(),
            tools: Vec::new(),
        })
    }

    fn matches(&self, text: &str) -> bool {
        text.to_lowercase().contains(&self.needle)
    }

    fn match_page(&mut self, page: &UserManualPage, sections: &[UserManualSection]) {
        if self.matches(&page.slug) || self.matches(&page.title) {
            self.pages.push(ManualSearchHit {
                result_kind: "page".to_owned(),
                result_ref: page.slug.clone(),
                page_slug: Some(page.slug.clone()),
                title: page.title.clone(),
                excerpt: String::new(),
            });
        }
        for section in sections {
            if self.matches(&section.title) || self.matches(&section.body_md) {
                self.sections.push(ManualSearchHit {
                    result_kind: "section".to_owned(),
                    result_ref: page.slug.clone(),
                    page_slug: Some(page.slug.clone()),
                    title: section.title.clone(),
                    excerpt: excerpt_around(&section.body_md, self.query),
                });
            }
        }
    }

    fn match_tools(&mut self, tools: &[UserManualToolEntry]) {
        for tool in tools {
            if self.matches(&tool.tool_id)
                || self.matches(&tool.name)
                || self.matches(&tool.description)
                || self.matches(tool.http_route.as_deref().unwrap_or(""))
            {
                self.tools.push(ManualSearchHit {
                    result_kind: "tool".to_owned(),
                    result_ref: tool.tool_id.clone(),
                    page_slug: None,
                    title: tool.name.clone(),
                    excerpt: tool.description.clone(),
                });
            }
        }
    }

    /// Pages named by the query first, then sections, then tools; a small limit cuts the end.
    fn into_hits(self, limit: i64) -> Vec<ManualSearchHit> {
        let mut hits = self.pages;
        hits.extend(self.sections);
        hits.extend(self.tools);
        hits.truncate(limit.clamp(1, LIST_CAP) as usize);
        hits
    }
}

// ---------------------------------------------------------------------------
// Reading without a store.
// ---------------------------------------------------------------------------

/// The compiled-in corpus as the rows a fresh seed would write, in the order the store reads them.
/// The two times of a page are the time of this projection and mean nothing.
pub struct BuiltinManual {
    pages: Vec<ManualPageRows>,
    tools: Vec<UserManualToolEntry>,
    features: Vec<UserManualFeatureEntry>,
    aliases: Vec<LegacyAliasRow>,
}

impl BuiltinManual {
    pub fn get() -> &'static Self {
        static BUILTIN: std::sync::OnceLock<BuiltinManual> = std::sync::OnceLock::new();
        BUILTIN.get_or_init(|| Self::from_corpus(super::seed::seed_corpus()))
    }

    fn from_corpus(corpus: super::seed::SeedCorpus) -> Self {
        let mut pages: Vec<ManualPageRows> = super::seed::projected_manual_pages(&corpus)
            .into_iter()
            .zip(&corpus.pages)
            .map(|(row, page)| {
                let sections = page
                    .sections
                    .iter()
                    .enumerate()
                    .map(|(position, section)| UserManualSection {
                        section_id: section_row_id(&row.page_id, position),
                        page_id: row.page_id.clone(),
                        position: position as i32,
                        section_kind: section.section_kind.to_owned(),
                        title: section.title.clone(),
                        body_md: section.body_md.clone(),
                        body_json: section.body_json.clone(),
                    })
                    .collect();
                let mut anchors: Vec<_> = page
                    .anchors
                    .iter()
                    .map(|anchor| UserManualAnchor {
                        anchor_id: anchor_row_id(&row.page_id, anchor),
                        page_id: row.page_id.clone(),
                        anchor_kind: anchor.anchor_kind.to_owned(),
                        anchor_value: anchor.anchor_value.clone(),
                        http_method: anchor.http_method.to_owned(),
                    })
                    .collect();
                anchors.sort_by(|left, right| {
                    (&left.anchor_kind, &left.anchor_value, &left.anchor_id).cmp(&(
                        &right.anchor_kind,
                        &right.anchor_value,
                        &right.anchor_id,
                    ))
                });
                (row, sections, anchors)
            })
            .collect();
        pages.sort_by(|(left, ..), (right, ..)| left.slug.cmp(&right.slug));
        let super::seed::SeedCorpus {
            mut tools,
            mut features,
            mut aliases,
            ..
        } = corpus;
        tools.sort_by(|left, right| left.tool_id.cmp(&right.tool_id));
        features.sort_by(|left, right| left.feature_id.cmp(&right.feature_id));
        aliases.sort_by(|left, right| left.alias.cmp(&right.alias));
        Self {
            pages,
            tools,
            features,
            aliases,
        }
    }
}

fn first_rows<'r, T: Clone + 'r>(rows: impl Iterator<Item = &'r T>, limit: i64) -> Vec<T> {
    rows.take(limit.clamp(1, LIST_CAP) as usize).cloned().collect()
}

/// Where a manual read takes its rows from: the store of the mounted workspace, or the compiled-in
/// corpus while no workspace is mounted. Both answer in the same order and with the same limits.
pub enum ManualSource<'a> {
    Stored(UserManualStore<'a>),
    Builtin(&'static BuiltinManual),
}

impl<'a> ManualSource<'a> {
    pub fn of(db: Option<&'a SurrealDatabase>) -> Self {
        match db {
            Some(db) => Self::Stored(UserManualStore::new(db)),
            None => Self::Builtin(BuiltinManual::get()),
        }
    }

    pub async fn get_page_by_slug(&self, slug: &str) -> StorageResult<Option<ManualPageRows>> {
        match self {
            Self::Stored(store) => store.get_page_by_slug(slug).await,
            Self::Builtin(manual) => {
                Ok(manual.pages.iter().find(|(page, ..)| page.slug == slug).cloned())
            }
        }
    }

    pub async fn list_pages(
        &self,
        page_kind: Option<&str>,
        audience: Option<&str>,
        limit: i64,
    ) -> StorageResult<Vec<UserManualPage>> {
        match self {
            Self::Stored(store) => store.list_pages(page_kind, audience, limit).await,
            Self::Builtin(manual) => Ok(first_rows(
                manual.pages.iter().map(|(page, ..)| page).filter(|page| {
                    page_kind.is_none_or(|kind| page.page_kind == kind)
                        && audience.is_none_or(|audience| page.audience == audience)
                }),
                limit,
            )),
        }
    }

    pub async fn page_links(
        &self,
        slug: &str,
    ) -> StorageResult<Option<(Vec<String>, Vec<String>)>> {
        match self {
            Self::Stored(store) => store.page_links(slug).await,
            Self::Builtin(manual) => Ok(manual
                .pages
                .iter()
                .find(|(page, ..)| page.slug == slug)
                .map(|(_, _, anchors)| {
                    let inbound = manual
                        .pages
                        .iter()
                        .filter(|(_, _, anchors)| links_to(anchors, slug))
                        .map(|(page, ..)| page.slug.clone())
                        .collect();
                    (linked_slugs(anchors), inbound)
                })),
        }
    }

    pub async fn search(&self, query: &str, limit: i64) -> StorageResult<Vec<ManualSearchHit>> {
        match self {
            Self::Stored(store) => store.search(query, limit).await,
            Self::Builtin(manual) => {
                let Some(mut matcher) = ManualMatcher::new(query) else {
                    return Ok(Vec::new());
                };
                for (page, sections, _) in &manual.pages {
                    matcher.match_page(page, sections);
                }
                matcher.match_tools(&manual.tools);
                Ok(matcher.into_hits(limit))
            }
        }
    }

    pub async fn list_tool_entries(
        &self,
        status: Option<&str>,
        origin: Option<&str>,
        limit: i64,
    ) -> StorageResult<Vec<UserManualToolEntry>> {
        match self {
            Self::Stored(store) => store.list_tool_entries(status, origin, limit).await,
            Self::Builtin(manual) => Ok(first_rows(
                manual.tools.iter().filter(|tool| {
                    status.is_none_or(|status| tool.status == status)
                        && origin.is_none_or(|origin| tool.origin == origin)
                }),
                limit,
            )),
        }
    }

    pub async fn get_tool_entry(
        &self,
        tool_id: &str,
    ) -> StorageResult<Option<UserManualToolEntry>> {
        match self {
            Self::Stored(store) => store.get_tool_entry(tool_id).await,
            Self::Builtin(manual) => {
                Ok(manual.tools.iter().find(|tool| tool.tool_id == tool_id).cloned())
            }
        }
    }

    pub async fn list_feature_entries(
        &self,
        limit: i64,
    ) -> StorageResult<Vec<UserManualFeatureEntry>> {
        match self {
            Self::Stored(store) => store.list_feature_entries(limit).await,
            Self::Builtin(manual) => Ok(first_rows(manual.features.iter(), limit)),
        }
    }

    pub async fn list_legacy_aliases(&self) -> StorageResult<Vec<LegacyAliasRow>> {
        match self {
            Self::Stored(store) => store.list_legacy_aliases().await,
            Self::Builtin(manual) => Ok(first_rows(manual.aliases.iter(), LIST_CAP)),
        }
    }
}

/// Bounded excerpt centred on the first case-insensitive match.
fn excerpt_around(body: &str, needle: &str) -> String {
    const WINDOW: usize = 160;
    let lower_body = body.to_lowercase();
    let lower_needle = needle.to_lowercase();
    let start = lower_body.find(&lower_needle).unwrap_or(0);
    let from = start.saturating_sub(WINDOW / 2);
    // Snap to char boundaries.
    let mut begin = from;
    while begin > 0 && !body.is_char_boundary(begin) {
        begin -= 1;
    }
    let mut end = (begin + WINDOW).min(body.len());
    while end < body.len() && !body.is_char_boundary(end) {
        end += 1;
    }
    body[begin..end].trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_is_stable_and_sensitive() {
        let mut page = NewUserManualPage {
            slug: "test-page".into(),
            title: "Test".into(),
            page_kind: "purpose",
            audience: "model_and_operator",
            spec_anchors: vec!["10.15.8".into()],
            sections: vec![NewManualSection {
                section_kind: "purpose",
                title: "Purpose".into(),
                body_md: "Body".into(),
                body_json: None,
            }],
            anchors: vec![NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/usermanual/pages".into(),
                http_method: "GET",
            }],
        };
        let h1 = page.content_hash();
        assert_eq!(h1, page.content_hash(), "hash is deterministic");
        assert_eq!(h1.len(), 64);
        page.sections[0].body_md = "Body changed".into();
        assert_ne!(h1, page.content_hash(), "hash tracks content");
    }

    #[test]
    fn excerpt_is_bounded_and_contains_match() {
        let body = "x".repeat(50) + " needle " + &"y".repeat(500);
        let excerpt = excerpt_around(&body, "NEEDLE");
        assert!(excerpt.len() <= 170);
        assert!(excerpt.to_lowercase().contains("needle"));
    }

    #[test]
    fn search_puts_page_titles_first_and_trims_the_query() {
        let page = |slug: &str, title: &str| UserManualPage {
            page_id: slug.to_owned(),
            slug: slug.to_owned(),
            title: title.to_owned(),
            page_kind: "purpose".to_owned(),
            audience: "model".to_owned(),
            body: Value::Null,
            content_hash: String::new(),
            manual_version: String::new(),
            source_kind: String::new(),
            spec_anchors: Vec::new(),
            status: "current".to_owned(),
            superseded_by_slug: None,
            ledger_event_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let section = UserManualSection {
            section_id: "section".to_owned(),
            page_id: "first".to_owned(),
            position: 0,
            section_kind: "purpose".to_owned(),
            title: "Body".to_owned(),
            body_md: "x".repeat(400) + " needle here",
            body_json: None,
        };
        let search = |limit| {
            let mut matcher = ManualMatcher::new("  Needle ").expect("a query");
            matcher.match_page(&page("first", "First"), std::slice::from_ref(&section));
            matcher.match_page(&page("second", "The needle"), &[]);
            matcher.into_hits(limit)
        };
        let hits = search(1);
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].result_kind.as_str(), hits[0].result_ref.as_str()), ("page", "second"));
        let hits = search(10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].result_kind, "section");
        assert!(hits[1].excerpt.contains("needle"), "the excerpt shows the match");
    }

    /// One page, one tool and one section more than a read takes at once. The last of each is found, and so is
    /// the link of the last page.
    #[tokio::test]
    async fn search_and_links_reach_the_rows_behind_the_first_step() {
        #[derive(SurrealValue)]
        struct Bindings {
            names: Vec<String>,
            positions: Vec<i64>,
            body: Value,
            hash: String,
        }
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("isolated embedded database");
        let db = SurrealDatabase::new(backend.storage.clone());
        let store = UserManualStore::new(&db);
        let mut names: Vec<String> = (0..LIST_CAP).map(|n| format!("filler-{n:03}")).collect();
        names.push("last-entry".to_owned());
        store
            .rows_at::<Value, _>(
                "FOR $name IN $names { \
                    CREATE type::record('user_manual_pages', $name) CONTENT { page_id: $name, slug: $name, title: 'Page', page_kind: 'purpose', audience: 'model', body: $body, content_hash: $hash, manual_version: 'steps' }; \
                    CREATE type::record('user_manual_tool_entries', $name) CONTENT { tool_id: $name, name: 'Tool', status: 'wired', description: 'Tool', expected_input: 'none', expected_output: 'none', origin: 'wp009_surface', content_hash: $hash, manual_version: 'steps' }; \
                }; \
                FOR $position IN $positions { \
                    LET $part = string::concat('part-', <string>$position); \
                    CREATE type::record('user_manual_sections', $part) CONTENT { section_id: $part, page_id: type::record('user_manual_pages', 'filler-000'), position: $position, section_kind: 'purpose', title: $part, body_md: 'Text' }; \
                }; \
                CREATE type::record('user_manual_anchors', 'last-link') CONTENT { anchor_id: 'last-link', page_id: type::record('user_manual_pages', 'last-entry'), anchor_kind: 'page_link', anchor_value: 'filler-000' }; \
                RETURN [];",
                Bindings {
                    names,
                    positions: (0..=LIST_CAP).collect(),
                    body: serde_json::json!({}),
                    hash: "0".repeat(64),
                },
                3,
            )
            .await
            .expect("store the rows");

        let found = |hits: Vec<ManualSearchHit>| {
            hits.into_iter().map(|hit| (hit.result_kind, hit.result_ref, hit.title)).collect::<Vec<_>>()
        };
        let row = |kind: &str, reference: &str, title: &str| {
            (kind.to_owned(), reference.to_owned(), title.to_owned())
        };
        assert_eq!(
            found(store.search("last-entry", 25).await.expect("search the last page and tool")),
            [row("page", "last-entry", "Page"), row("tool", "last-entry", "Tool")]
        );
        let last_part = format!("part-{LIST_CAP}");
        assert_eq!(
            found(store.search(&last_part, 25).await.expect("search the last section")),
            [row("section", "filler-000", &last_part)]
        );
        assert_eq!(
            store.page_links("filler-000").await.expect("read the links"),
            Some((Vec::new(), vec!["last-entry".to_owned()]))
        );
        assert_eq!(
            store.search("filler", LIST_CAP).await.expect("a query with many hits").len(),
            LIST_CAP as usize,
            "the answer keeps its limit"
        );
        drop(db);
        backend.close_and_remove().await.expect("close and remove the database");
    }

    /// The link of a page stands behind more anchors of another kind than one read returns.
    #[tokio::test]
    async fn a_link_behind_many_other_anchors_is_found_from_both_pages() {
        #[derive(SurrealValue)]
        struct Bindings {
            routes: Vec<String>,
            body: Value,
            hash: String,
        }
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("isolated embedded database");
        let db = SurrealDatabase::new(backend.storage.clone());
        let store = UserManualStore::new(&db);
        store
            .rows_at::<Value, _>(
                "FOR $name IN ['source', 'target'] { \
                    CREATE type::record('user_manual_pages', $name) CONTENT { page_id: $name, slug: $name, title: 'Page', page_kind: 'purpose', audience: 'model', body: $body, content_hash: $hash, manual_version: 'links' }; \
                }; \
                FOR $route IN $routes { \
                    CREATE type::record('user_manual_anchors', $route) CONTENT { anchor_id: $route, page_id: type::record('user_manual_pages', 'source'), anchor_kind: 'http_route', anchor_value: $route, http_method: 'GET' }; \
                }; \
                CREATE type::record('user_manual_anchors', 'link') CONTENT { anchor_id: 'link', page_id: type::record('user_manual_pages', 'source'), anchor_kind: 'page_link', anchor_value: 'target' }; \
                RETURN [];",
                Bindings {
                    routes: (0..LIST_CAP).map(|n| format!("route-{n:03}")).collect(),
                    body: serde_json::json!({}),
                    hash: "0".repeat(64),
                },
                3,
            )
            .await
            .expect("store the rows");
        let one_read = store.anchors_for("source").await.expect("one read of the anchors");
        assert_eq!(one_read.len(), LIST_CAP as usize);
        assert!(
            one_read.iter().all(|anchor| anchor.anchor_kind == "http_route"),
            "the link is not among the anchors of one read"
        );

        assert_eq!(
            store.page_links("source").await.expect("read the links of the source"),
            Some((vec!["target".to_owned()], Vec::new()))
        );
        assert_eq!(
            store.page_links("target").await.expect("read the links of the target"),
            Some((Vec::new(), vec!["source".to_owned()]))
        );
        drop(db);
        backend.close_and_remove().await.expect("close and remove the database");
    }

    use crate::user_manual::USER_MANUAL_VERSION;

    fn mt022_fixture_page(slug: &str, variant: &str) -> NewUserManualPage {
        NewUserManualPage {
            slug: slug.to_owned(),
            title: format!("Predecessor-bound manual {variant}"),
            page_kind: "surface_guide",
            audience: "model",
            spec_anchors: vec![format!("MT-022-AC9-{variant}")],
            sections: vec![NewManualSection {
                section_kind: "purpose",
                title: "Purpose".to_owned(),
                body_md: format!("Product-global UserManual transition {variant}."),
                body_json: None,
            }],
            anchors: Vec::new(),
        }
    }

    async fn page_receipt_count(db: &SurrealDatabase, slug: &str) -> usize {
        db.list_kernel_events_for_aggregate("user_manual_entry", slug)
            .await
            .expect("list page receipts")
            .iter()
            .filter(|event| event.event_type == KernelEventType::KnowledgeUserManualEntryRecorded)
            .count()
    }

    /// The second A of A -> B -> A keeps its content, its receipt and its idempotency after the
    /// database was closed and opened again.
    #[tokio::test]
    async fn mt022_second_a_and_its_receipt_survive_reopen() {
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("isolated embedded database");
        let db = SurrealDatabase::new(backend.storage.clone());
        let store = UserManualStore::new(&db);
        let slug = "fixture-predecessor-bound-reopen";
        let page_a = mt022_fixture_page(slug, "A");
        let page_b = mt022_fixture_page(slug, "B");
        let (page_id, _) = store
            .upsert_page(&page_a, USER_MANUAL_VERSION, "current")
            .await
            .expect("commit first A");
        let mut receipts = Vec::new();
        for page in [&page_b, &page_a] {
            receipts.push(
                store
                    .get_page_by_slug(slug)
                    .await
                    .expect("read page")
                    .expect("page exists")
                    .0
                    .ledger_event_id
                    .expect("page has a receipt"),
            );
            assert_eq!(
                store
                    .upsert_page(page, USER_MANUAL_VERSION, "current")
                    .await
                    .expect("commit transition"),
                (page_id.clone(), true)
            );
        }
        let before = store
            .get_page_by_slug(slug)
            .await
            .expect("read second A")
            .expect("second A exists")
            .0;
        let second_a_receipt = before.ledger_event_id.clone().expect("second A has a receipt");
        assert!(!receipts.contains(&second_a_receipt), "the second A has a receipt of its own");
        assert_eq!(page_receipt_count(&db, slug).await, 3);
        drop(db);

        let reopened = SurrealDatabase::new(
            backend.reopen_storage().await.expect("reopen the same database"),
        );
        let store = UserManualStore::new(&reopened);
        let persisted = store
            .get_page_by_slug(slug)
            .await
            .expect("read A after reopen")
            .expect("A survives reopen")
            .0;
        assert_eq!(persisted.page_id, page_id);
        assert_eq!(persisted.content_hash, page_a.content_hash());
        assert_eq!(persisted.ledger_event_id, Some(second_a_receipt));
        assert_eq!(
            store
                .upsert_page(&page_a, USER_MANUAL_VERSION, "current")
                .await
                .expect("retry A after reopen"),
            (page_id, false)
        );
        assert_eq!(page_receipt_count(&reopened, slug).await, 3, "the retry adds no receipt");
        drop(reopened);
        backend.close_and_remove().await.expect("close and remove the database");
    }
}
