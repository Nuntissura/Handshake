//! Command-corpus and action-catalog parity contract (MT-206, WP-KERNEL-005).
//!
//! Spec authority: Section 10.19 "Command Corpus and Action Catalog Parity"
//! (Normative) [ADD v02.189] of `10-product-surfaces.md`. This module is the
//! backend-authority + projection implementation of that contract:
//!   * 10.19.2 -- the per-command action-catalog parity descriptor
//!     (`PRIM-CommandCorpusEntryV1`): `action_id`, `corpus_source`, `owner`,
//!     `actor_eligibility`, `params` schema ref + version, `capabilities`,
//!     `execution_class`, `receipt_shape`, `errors`, `foreground_flag`,
//!     `manual_anchor`, `evidence_class`.
//!   * 10.19.4 -- the durable BLOCKED-anchor record
//!     (`PRIM-CommandCorpusBlockedRecordV1`): a command with no valid product
//!     anchor MUST carry a BLOCKED record, never be silently omitted.
//!   * 10.19.3 -- the deterministic, mechanical ModelManual coverage
//!     cross-check producing a parity report
//!     (`PRIM-CommandCorpusParityReportV1`): total / covered / BLOCKED /
//!     orphaned-manual counts plus per-defect rows.
//!   * 10.19.5 -- the invocation evidence guard: an invocable command can emit
//!     only a descriptor-declared EventLedger evidence family; BLOCKED commands
//!     and undeclared evidence families are denied before any event is written.
//!
//! legacy source (INTENT ONLY; the SQLite/Electron/localhost/polling originals are
//! never copied): `app/backend/automationCommandMap.js`
//! (`getAutomationCommandMap`, `TOP_LEVEL_AUTOMATION_IPC`,
//! `getAllWiredAutomationCommands`, `classifyAutomationCommand` -- the single
//! canonical command surface) and `app/backend/automationManual.js`
//! (`featureGroups[].commands`, `commandReference[].id` -- the code-truth rule
//! that every advertised manual command MUST resolve to a wired command). legacy source
//! enforced this as a JS self-consistency test over an in-process command list;
//! Handshake promotes it to a typed, database-backed parity contract.
//!
//! Storage authority is the single embedded Handshake SurrealDB store only.
//! SQLite and PostgreSQL are forbidden (MT-004, MT-138).
//! module header (MT-138). This module is enumeration + parity + projection only:
//! it stores and queries the governed catalog/manual/blocked records and emits
//! events. It NEVER opens a socket, spawns a process, or calls an external
//! endpoint. Every catalog entry whose work is external (LLM/ComfyUI/ASR/
//! download) only DECLARES that execution routes through a governed
//! Workflow-Engine / AI job (LAW-CORPUS-PARITY-004); the actual execution is
//! out of this module.
//!
//! Redaction (10.19.5 EVIDENCE-003): `params_schema_ref`, `receipt_shape`, and
//! every other descriptor field are typed handles / ids, never raw values, so
//! no secret material is stored. Recorded events echo only ids and counts.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use surrealdb::types::{Datetime, RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

use super::{
    atelier_event_sql, AtelierError, AtelierResult, AtelierStore,
};

/// Command-corpus parity event families (MT-206, MT-005).
pub mod command_corpus_event_family {
    /// A command-corpus catalog descriptor was registered or updated.
    pub const CORPUS_ENTRY_UPSERTED: &str = "atelier.command_corpus.entry_upserted";
    /// A command's manual anchor was bound to a live ModelManual entry.
    pub const CORPUS_ENTRY_ANCHORED: &str = "atelier.command_corpus.entry_anchored";
    /// A durable BLOCKED record was opened or refreshed for a command.
    pub const CORPUS_BLOCKED_RECORDED: &str = "atelier.command_corpus.blocked_recorded";
    /// A BLOCKED record was cleared because its anchor was supplied.
    pub const CORPUS_BLOCKED_CLEARED: &str = "atelier.command_corpus.blocked_cleared";
}

/// Re-export at module root so callers can write `command_corpus::CORPUS_*`.
pub use command_corpus_event_family::{
    CORPUS_BLOCKED_CLEARED, CORPUS_BLOCKED_RECORDED, CORPUS_ENTRY_ANCHORED, CORPUS_ENTRY_UPSERTED,
};

/// Mechanical source a command was discovered in (10.19.2 `corpus_source`).
///
/// Mirrors legacy source `classifyAutomationCommand` returning preload/renderer vs
/// backend dispatcher origin: `Preload` is the renderer-exposed command name,
/// `IpcHandler` is the backend `#[tauri::command]` / kernel action handler,
/// `Both` is a command discovered in both mechanical sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorpusSource {
    Preload,
    IpcHandler,
    Both,
}

impl CorpusSource {
    /// Stable DB token.
    pub fn as_token(self) -> &'static str {
        match self {
            CorpusSource::Preload => "preload",
            CorpusSource::IpcHandler => "ipc_handler",
            CorpusSource::Both => "both",
        }
    }

    /// Parse a stored token. Unknown tokens are a validation error rather than
    /// a silent default so a corrupt row never masquerades as a valid source.
    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "preload" => Ok(CorpusSource::Preload),
            "ipc_handler" => Ok(CorpusSource::IpcHandler),
            "both" => Ok(CorpusSource::Both),
            other => Err(AtelierError::Validation(format!(
                "unknown corpus_source token: {other}"
            ))),
        }
    }
}

/// Execution class of a catalog command (10.19.2 `execution_class`).
///
/// `PureProjection` is read-only; `WriteBox` routes through the write-box +
/// promotion path; `WorkflowJob` / `AiJob` route through the governed
/// Workflow-Engine (LAW-CORPUS-PARITY-004). No variant ever describes a
/// process-local hidden call or a localhost-as-authority path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionClass {
    PureProjection,
    WriteBox,
    WorkflowJob,
    AiJob,
}

impl ExecutionClass {
    pub fn as_token(self) -> &'static str {
        match self {
            ExecutionClass::PureProjection => "pure_projection",
            ExecutionClass::WriteBox => "write_box",
            ExecutionClass::WorkflowJob => "workflow_job",
            ExecutionClass::AiJob => "ai_job",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "pure_projection" => Ok(ExecutionClass::PureProjection),
            "write_box" => Ok(ExecutionClass::WriteBox),
            "workflow_job" => Ok(ExecutionClass::WorkflowJob),
            "ai_job" => Ok(ExecutionClass::AiJob),
            other => Err(AtelierError::Validation(format!(
                "unknown execution_class token: {other}"
            ))),
        }
    }

    /// Whether this class performs external/governed-execution work and so
    /// MUST declare a Workflow-Engine route (LAW-CORPUS-PARITY-004). A
    /// `WorkflowJob`/`AiJob` descriptor without an event-evidence class is a
    /// parity defect surfaced as BLOCKED.
    pub fn requires_governed_execution(self) -> bool {
        matches!(self, ExecutionClass::WorkflowJob | ExecutionClass::AiJob)
    }
}

/// Reason a command carries a BLOCKED anchor record (10.19.4 BLOCKED-002).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    /// No live ModelManual entry covers this command.
    NoManualAnchor,
    /// The handler currently performs ungoverned external execution.
    UngovernedExecution,
    /// External work without a required capability gate.
    NoCapabilityGate,
    /// Unbounded foreground interaction (violates HBR-QUIET).
    ForegroundUnbounded,
    /// No typed receipt shape, or a receipt that can leak secrets.
    NoTypedReceipt,
    /// No EventLedger / Flight Recorder evidence class.
    NoEventEvidence,
}

impl BlockedReason {
    pub fn as_token(self) -> &'static str {
        match self {
            BlockedReason::NoManualAnchor => "no_manual_anchor",
            BlockedReason::UngovernedExecution => "ungoverned_execution",
            BlockedReason::NoCapabilityGate => "no_capability_gate",
            BlockedReason::ForegroundUnbounded => "foreground_unbounded",
            BlockedReason::NoTypedReceipt => "no_typed_receipt",
            BlockedReason::NoEventEvidence => "no_event_evidence",
        }
    }

    pub fn from_token(token: &str) -> AtelierResult<Self> {
        match token {
            "no_manual_anchor" => Ok(BlockedReason::NoManualAnchor),
            "ungoverned_execution" => Ok(BlockedReason::UngovernedExecution),
            "no_capability_gate" => Ok(BlockedReason::NoCapabilityGate),
            "foreground_unbounded" => Ok(BlockedReason::ForegroundUnbounded),
            "no_typed_receipt" => Ok(BlockedReason::NoTypedReceipt),
            "no_event_evidence" => Ok(BlockedReason::NoEventEvidence),
            other => Err(AtelierError::Validation(format!(
                "unknown blocked_reason token: {other}"
            ))),
        }
    }
}

/// Sentinel manual-anchor value meaning "no valid product anchor; see BLOCKED
/// record" (10.19.2 `manual_anchor`, 10.19.4). Stored as the literal
/// `manual_anchor` column value when a command is blocked.
pub const MANUAL_ANCHOR_BLOCKED: &str = "BLOCKED";

/// One action-catalog parity descriptor (10.19.2, `PRIM-CommandCorpusEntryV1`).
///
/// This is the projection of a single corpus command into a typed descriptor.
/// `capabilities` is an explicit list (empty means "explicitly no capability",
/// never absent, per 10.19.2). `manual_anchor` is either a live ModelManual id
/// or [`MANUAL_ANCHOR_BLOCKED`]. All fields are storage-portable handles/ids:
/// no drive-letter, user-profile, or machine-local path appears in any field.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandCorpusEntry {
    pub entry_id: Uuid,
    /// Stable kebab/dotted action id, e.g. `media.download`, `version.commit`.
    pub action_id: String,
    pub corpus_source: CorpusSource,
    /// Owning subsystem/module id; MUST be a real backend owner, never "ui".
    pub owner: String,
    /// Actor classes that MAY invoke (e.g. `operator`, `model`, `mechanical`).
    pub actor_eligibility: Vec<String>,
    /// Typed input schema reference id (no free-form blob).
    pub params_schema_ref: String,
    pub input_schema_version: i32,
    /// Required capability set; empty list is meaningful (explicitly none).
    pub capabilities: Vec<String>,
    pub execution_class: ExecutionClass,
    /// Typed receipt/output schema id emitted on success.
    pub receipt_shape: String,
    /// Enumerated typed error variants + recovery instruction per variant.
    pub errors: Vec<CorpusErrorVariant>,
    /// True ONLY if the command unavoidably requires foreground interaction.
    pub foreground_flag: bool,
    /// Live ModelManual command id, or [`MANUAL_ANCHOR_BLOCKED`].
    pub manual_anchor: String,
    /// EventLedger event type(s) / Flight Recorder span(s) the command emits.
    pub evidence_class: Vec<String>,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

/// One enumerated error variant for a catalog command (10.19.2 `errors`).
/// A denied or failed invocation MUST yield a typed error, never an untyped
/// throw; each variant carries its own recovery instruction.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorpusErrorVariant {
    pub code: String,
    pub recovery_instruction: String,
}

/// Input to register (create-or-update) a catalog descriptor.
#[derive(Clone, Debug)]
pub struct UpsertCommandCorpusEntry {
    pub action_id: String,
    pub corpus_source: CorpusSource,
    pub owner: String,
    pub actor_eligibility: Vec<String>,
    pub params_schema_ref: String,
    pub input_schema_version: i32,
    pub capabilities: Vec<String>,
    pub execution_class: ExecutionClass,
    pub receipt_shape: String,
    pub errors: Vec<CorpusErrorVariant>,
    pub foreground_flag: bool,
    /// Live ModelManual id, or [`MANUAL_ANCHOR_BLOCKED`] when no anchor exists.
    pub manual_anchor: String,
    pub evidence_class: Vec<String>,
}

/// A durable BLOCKED-anchor record (10.19.4, `PRIM-CommandCorpusBlockedRecordV1`).
///
/// Persists until the underlying anchor is supplied or the command leaves the
/// corpus (BLOCKED-003). BLOCKED is a parity state, not an execution grant
/// (BLOCKED-004): the entry remains non-invocable while a record exists.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandCorpusBlockedRecord {
    pub blocked_id: Uuid,
    pub action_id: String,
    pub blocked_reason: BlockedReason,
    /// The corpus source(s) the command was discovered in.
    pub discovered_in: CorpusSource,
    pub recovery_instruction: String,
    pub first_seen_utc: DateTime<Utc>,
    pub last_seen_utc: DateTime<Utc>,
}

fn parse_str_list(value: serde_json::Value) -> AtelierResult<Vec<String>> {
    serde_json::from_value::<Vec<String>>(value)
        .map_err(|e| AtelierError::Validation(format!("expected JSON string array: {e}")))
}

fn parse_error_variants(value: serde_json::Value) -> AtelierResult<Vec<CorpusErrorVariant>> {
    serde_json::from_value::<Vec<CorpusErrorVariant>>(value)
        .map_err(|e| AtelierError::Validation(format!("invalid errors array: {e}")))
}

#[derive(SurrealValue)]
struct CommandCorpusEntryRow {
    entry_id: SurrealUuid,
    action_id: String,
    corpus_source: String,
    owner: String,
    actor_eligibility: serde_json::Value,
    params_schema_ref: String,
    input_schema_version: i64,
    capabilities: serde_json::Value,
    execution_class: String,
    receipt_shape: String,
    errors: serde_json::Value,
    foreground_flag: bool,
    manual_anchor: String,
    evidence_class: serde_json::Value,
    created_at_utc: Datetime,
    updated_at_utc: Datetime,
}

fn entry_from_row(row: CommandCorpusEntryRow) -> AtelierResult<CommandCorpusEntry> {
    Ok(CommandCorpusEntry {
        entry_id: row.entry_id.into(),
        action_id: row.action_id,
        corpus_source: CorpusSource::from_token(&row.corpus_source)?,
        owner: row.owner,
        actor_eligibility: parse_str_list(row.actor_eligibility)?,
        params_schema_ref: row.params_schema_ref,
        input_schema_version: i32::try_from(row.input_schema_version)
            .map_err(|_| AtelierError::Internal("input schema version exceeds i32".into()))?,
        capabilities: parse_str_list(row.capabilities)?,
        execution_class: ExecutionClass::from_token(&row.execution_class)?,
        receipt_shape: row.receipt_shape,
        errors: parse_error_variants(row.errors)?,
        foreground_flag: row.foreground_flag,
        manual_anchor: row.manual_anchor,
        evidence_class: parse_str_list(row.evidence_class)?,
        created_at_utc: row.created_at_utc.into(),
        updated_at_utc: row.updated_at_utc.into(),
    })
}

#[derive(SurrealValue)]
struct CommandCorpusBlockedRow {
    blocked_id: SurrealUuid,
    action_id: String,
    blocked_reason: String,
    discovered_in: String,
    recovery_instruction: String,
    first_seen_utc: Datetime,
    last_seen_utc: Datetime,
}

#[cfg(feature = "runtime-full")]
#[derive(SurrealValue)]
struct ReconcileBuiltinMembershipBindings {
    action_ids: Vec<String>,
}

fn blocked_from_row(row: CommandCorpusBlockedRow) -> AtelierResult<CommandCorpusBlockedRecord> {
    Ok(CommandCorpusBlockedRecord {
        blocked_id: row.blocked_id.into(),
        action_id: row.action_id,
        blocked_reason: BlockedReason::from_token(&row.blocked_reason)?,
        discovered_in: CorpusSource::from_token(&row.discovered_in)?,
        recovery_instruction: row.recovery_instruction,
        first_seen_utc: row.first_seen_utc.into(),
        last_seen_utc: row.last_seen_utc.into(),
    })
}

macro_rules! entry_columns {
    () => {
        "entry_id, action_id, corpus_source, owner, actor_eligibility, params_schema_ref, \
         input_schema_version, capabilities, execution_class, receipt_shape, errors, \
         foreground_flag, manual_anchor, evidence_class, created_at_utc, updated_at_utc"
    };
}

macro_rules! blocked_columns {
    () => {
        "blocked_id, action_id, blocked_reason, discovered_in, recovery_instruction, \
         first_seen_utc, last_seen_utc"
    };
}

#[derive(SurrealValue)]
struct ActionBinding {
    action_id: String,
}

#[derive(SurrealValue)]
struct OwnerLimitBinding {
    owner: Option<String>,
    limit: i64,
}

#[derive(Clone, SurrealValue)]
struct UpsertEntryBindings {
    new_rid: RecordId,
    entry_id: SurrealUuid,
    action_id: String,
    corpus_source: String,
    owner: String,
    actor_eligibility: serde_json::Value,
    params_schema_ref: String,
    input_schema_version: i64,
    capabilities: serde_json::Value,
    execution_class: String,
    receipt_shape: String,
    errors: serde_json::Value,
    foreground_flag: bool,
    manual_anchor: String,
    evidence_class: serde_json::Value,
}

#[derive(Clone, SurrealValue)]
struct AnchorBindings {
    action_id: String,
    manual_anchor: String,
}

#[derive(Clone, SurrealValue)]
struct BlockedBindings {
    new_rid: RecordId,
    blocked_id: SurrealUuid,
    action_id: String,
    blocked_reason: String,
    discovered_in: String,
    recovery_instruction: String,
    pin_manual_anchor: bool,
}

const UPSERT_ENTRY_STATEMENT: &str = concat!(
    "RETURN { LET $existing = (SELECT VALUE id FROM atelier_command_corpus_entry \
       WHERE action_id = $domain.action_id LIMIT 1)[0]; LET $rid = $existing ?? $domain.new_rid; ",
    atelier_event_sql!(),
    " IF $existing IS NONE { CREATE $domain.new_rid CONTENT { entry_id: $domain.entry_id, \
       action_id: $domain.action_id, corpus_source: $domain.corpus_source, owner: $domain.owner, \
       actor_eligibility: $domain.actor_eligibility, params_schema_ref: $domain.params_schema_ref, \
       input_schema_version: $domain.input_schema_version, capabilities: $domain.capabilities, \
       execution_class: $domain.execution_class, receipt_shape: $domain.receipt_shape, \
       errors: $domain.errors, foreground_flag: $domain.foreground_flag, \
       manual_anchor: $domain.manual_anchor, evidence_class: $domain.evidence_class }; \
     } ELSE { UPDATE $existing SET corpus_source=$domain.corpus_source, owner=$domain.owner, \
       actor_eligibility=$domain.actor_eligibility, params_schema_ref=$domain.params_schema_ref, \
       input_schema_version=$domain.input_schema_version, capabilities=$domain.capabilities, \
       execution_class=$domain.execution_class, receipt_shape=$domain.receipt_shape, \
       errors=$domain.errors, foreground_flag=$domain.foreground_flag, \
       manual_anchor=$domain.manual_anchor, evidence_class=$domain.evidence_class, \
       updated_at_utc=time::now(); }; RETURN (SELECT ",
    entry_columns!(),
    " FROM $rid); };"
);

const ANCHOR_ENTRY_STATEMENT: &str = concat!(
    "RETURN { LET $rid = (SELECT VALUE id FROM atelier_command_corpus_entry \
       WHERE action_id=$domain.action_id LIMIT 1)[0]; IF $rid IS NONE { RETURN NONE; }; ",
    atelier_event_sql!(),
    " UPDATE $rid SET manual_anchor=$domain.manual_anchor, updated_at_utc=time::now(); \
       LET $cleared = (SELECT VALUE blocked_id FROM atelier_command_corpus_blocked \
         WHERE action_id=$domain.action_id AND blocked_reason='no_manual_anchor'); \
       DELETE atelier_command_corpus_blocked WHERE action_id=$domain.action_id \
         AND blocked_reason='no_manual_anchor'; RETURN { entry: (SELECT ",
    entry_columns!(),
    " FROM $rid)[0], cleared: $cleared }; };"
);

/// MT-141 R1 follow-up: the Surreal port never emitted `CORPUS_BLOCKED_CLEARED` (the
/// PostgreSQL original recorded it inside the anchor transaction). The clear is appended as its
/// own event after the anchor transaction committed; see `anchor_command_manual`.
const EMIT_EVENT_ONLY_STATEMENT: &str =
    concat!("RETURN { ", atelier_event_sql!(), " RETURN NONE; };");

#[derive(SurrealValue)]
struct AnchorOutcomeRow {
    entry: CommandCorpusEntryRow,
    cleared: Vec<SurrealUuid>,
}

const RECORD_BLOCKED_STATEMENT: &str = concat!(
    "RETURN { LET $existing = (SELECT VALUE id FROM atelier_command_corpus_blocked \
       WHERE action_id=$domain.action_id AND blocked_reason=$domain.blocked_reason LIMIT 1)[0]; \
       LET $rid=$existing ?? $domain.new_rid; ",
    atelier_event_sql!(),
    " IF $existing IS NONE { CREATE $domain.new_rid CONTENT { blocked_id:$domain.blocked_id, \
       action_id:$domain.action_id, blocked_reason:$domain.blocked_reason, \
       discovered_in:$domain.discovered_in, recovery_instruction:$domain.recovery_instruction }; \
       } ELSE { UPDATE $existing SET discovered_in=$domain.discovered_in, \
       recovery_instruction=$domain.recovery_instruction,last_seen_utc=time::now(); }; \
       IF $domain.pin_manual_anchor { UPDATE atelier_command_corpus_entry SET \
       manual_anchor='BLOCKED',updated_at_utc=time::now() WHERE action_id=$domain.action_id; }; \
       RETURN (SELECT ",
    blocked_columns!(),
    " FROM $rid); };"
);

#[cfg(feature = "runtime-full")]
const RECONCILE_BUILTIN_MEMBERSHIP_STATEMENT: &str =
    "RETURN { LET $stale = (SELECT VALUE action_id FROM atelier_command_corpus_entry \
       WHERE action_id NOT IN $action_ids); \
       DELETE atelier_command_corpus_blocked WHERE action_id IN $stale; \
       DELETE atelier_command_corpus_entry WHERE action_id IN $stale; \
       RETURN $stale; };";

impl AtelierStore {
    #[cfg(feature = "runtime-full")]
    async fn reconcile_builtin_command_corpus_membership(
        &self,
        action_ids: Vec<String>,
    ) -> AtelierResult<Vec<String>> {
        let rows: Vec<String> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move {
                    ctx.query_values(
                        RECONCILE_BUILTIN_MEMBERSHIP_STATEMENT,
                        ReconcileBuiltinMembershipBindings { action_ids },
                    )
                    .await
                })
            })
            .await?;
        Ok(rows)
    }

    /// Register (create or update) one action-catalog descriptor (10.19.2).
    ///
    /// Upsert key is `action_id` (the corpus is a single typed catalog;
    /// LAW-CORPUS-PARITY-001 forbids competing lists, so each action id appears
    /// exactly once). Re-projecting the same command updates its descriptor in
    /// place. The descriptor's typed fields are validated server-side: an
    /// external-execution command (`workflow_job`/`ai_job`) MUST declare at
    /// least one `evidence_class` (LAW-CORPUS-PARITY-004 / EVIDENCE-001); a
    /// `BLOCKED` manual anchor is allowed but does not by itself create the
    /// BLOCKED record (use [`AtelierStore::record_blocked_command`]). Emits
    /// `CORPUS_ENTRY_UPSERTED`. The event echoes only ids/flags, never raw
    /// param or receipt values (EVIDENCE-003 redaction).
    pub async fn upsert_command_corpus_entry(
        &self,
        input: &UpsertCommandCorpusEntry,
    ) -> AtelierResult<CommandCorpusEntry> {
        if input.action_id.trim().is_empty() {
            return Err(AtelierError::Validation(
                "action_id must not be empty".into(),
            ));
        }
        if input.owner.trim().is_empty() || input.owner.trim().eq_ignore_ascii_case("ui") {
            return Err(AtelierError::Validation(
                "owner must be a real backend owner, never empty or 'ui'".into(),
            ));
        }
        if input.params_schema_ref.trim().is_empty() {
            return Err(AtelierError::Validation(
                "params_schema_ref must reference a typed input schema".into(),
            ));
        }
        if input.receipt_shape.trim().is_empty() {
            return Err(AtelierError::Validation(
                "receipt_shape must reference a typed receipt schema".into(),
            ));
        }
        if input.execution_class.requires_governed_execution() && input.evidence_class.is_empty() {
            return Err(AtelierError::Validation(format!(
                "execution_class {} requires a governed-execution evidence_class \
                 (Workflow-Engine event/span); declare one or mark the command BLOCKED",
                input.execution_class.as_token()
            )));
        }

        let actor_json = serde_json::to_value(&input.actor_eligibility)
            .map_err(|e| AtelierError::Validation(format!("actor_eligibility: {e}")))?;
        let caps_json = serde_json::to_value(&input.capabilities)
            .map_err(|e| AtelierError::Validation(format!("capabilities: {e}")))?;
        let errors_json = serde_json::to_value(&input.errors)
            .map_err(|e| AtelierError::Validation(format!("errors: {e}")))?;
        let evidence_json = serde_json::to_value(&input.evidence_class)
            .map_err(|e| AtelierError::Validation(format!("evidence_class: {e}")))?;

        let entry_id = Uuid::now_v7();
        let row: Option<CommandCorpusEntryRow> = self
            .write_with_event(
                UPSERT_ENTRY_STATEMENT,
                UpsertEntryBindings {
                    new_rid: RecordId::new(
                        "atelier_command_corpus_entry",
                        SurrealUuid::from(entry_id),
                    ),
                    entry_id: entry_id.into(),
                    action_id: input.action_id.clone(),
                    corpus_source: input.corpus_source.as_token().to_owned(),
                    owner: input.owner.clone(),
                    actor_eligibility: actor_json,
                    params_schema_ref: input.params_schema_ref.clone(),
                    input_schema_version: i64::from(input.input_schema_version),
                    capabilities: caps_json,
                    execution_class: input.execution_class.as_token().to_owned(),
                    receipt_shape: input.receipt_shape.clone(),
                    errors: errors_json,
                    foreground_flag: input.foreground_flag,
                    manual_anchor: input.manual_anchor.clone(),
                    evidence_class: evidence_json,
                },
                CORPUS_ENTRY_UPSERTED,
                "atelier_command_corpus_entry",
                &input.action_id,
                serde_json::json!({
                    "entry_id": entry_id,
                    "action_id": input.action_id,
                    "corpus_source": input.corpus_source.as_token(),
                    "owner": input.owner,
                    "execution_class": input.execution_class.as_token(),
                    "foreground_flag": input.foreground_flag,
                    "manual_anchor": input.manual_anchor,
                    "capability_count": input.capabilities.len(),
                    "evidence_count": input.evidence_class.len(),
                }),
            )
            .await?;
        entry_from_row(row.ok_or_else(|| {
            AtelierError::Internal("command corpus upsert returned no row".into())
        })?)
    }

    /// Fetch one catalog descriptor by its stable `action_id`.
    pub async fn get_command_corpus_entry(
        &self,
        action_id: &str,
    ) -> AtelierResult<Option<CommandCorpusEntry>> {
        let bindings = ActionBinding {
            action_id: action_id.to_owned(),
        };
        let row: Option<CommandCorpusEntryRow> = self.store().with_data_operation(move |ctx| {
            Box::pin(async move { ctx.query_first(concat!("SELECT ",entry_columns!()," FROM atelier_command_corpus_entry WHERE action_id=$action_id LIMIT 1;"),bindings).await })
        }).await?;
        row.map(entry_from_row).transpose()
    }

    /// List at most `limit` descriptors, with filtering and capping performed
    /// by SurrealDB rather than after the full catalog is materialized.
    pub async fn list_command_corpus_entries_limited(
        &self,
        owner: Option<&str>,
        limit: i64,
    ) -> AtelierResult<Vec<CommandCorpusEntry>> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let bindings = OwnerLimitBinding {
            owner: owner.map(str::to_owned),
            limit,
        };
        let rows: Vec<CommandCorpusEntryRow> = self.store().with_data_operation(move |ctx| {
            Box::pin(async move { ctx.query_values(concat!("SELECT ",entry_columns!()," FROM atelier_command_corpus_entry WHERE $owner=NONE OR owner=$owner ORDER BY action_id ASC LIMIT $limit;"),bindings).await })
        }).await?;
        rows.into_iter().map(entry_from_row).collect()
    }

    /// Bind a catalog entry's `manual_anchor` to a live ModelManual command id
    /// (10.19.3 PARITY-MANUAL-001 case (a)). This is the inverse of marking a
    /// command BLOCKED: when a real anchor is supplied, this method points the
    /// descriptor at it AND clears any open BLOCKED record whose reason was the
    /// missing manual anchor, in one transaction. Emits `CORPUS_ENTRY_ANCHORED`
    /// (and `CORPUS_BLOCKED_CLEARED` when a record is cleared).
    pub async fn anchor_command_manual(
        &self,
        action_id: &str,
        manual_command_id: &str,
    ) -> AtelierResult<CommandCorpusEntry> {
        if manual_command_id.trim().is_empty() || manual_command_id == MANUAL_ANCHOR_BLOCKED {
            return Err(AtelierError::Validation(
                "manual_command_id must be a real ModelManual id, not empty or BLOCKED".into(),
            ));
        }

        let outcome: Option<AnchorOutcomeRow> = self
            .write_with_event(
                ANCHOR_ENTRY_STATEMENT,
                AnchorBindings {
                    action_id: action_id.to_owned(),
                    manual_anchor: manual_command_id.to_owned(),
                },
                CORPUS_ENTRY_ANCHORED,
                "atelier_command_corpus_entry",
                action_id,
                serde_json::json!({
                    "action_id": action_id,
                    "manual_anchor": manual_command_id,
                }),
            )
            .await?;
        let outcome = outcome.ok_or_else(|| {
            AtelierError::NotFound(format!("command corpus entry action_id={action_id}"))
        })?;
        // Ordering guarantee: the anchor transaction (entry update + BLOCKED delete) has
        // committed before any cleared event is appended, so a CORPUS_BLOCKED_CLEARED event
        // never exists without its anchor; a crash between the two leaves the block cleared
        // without its event (recorded deviation from the PostgreSQL single transaction).
        for blocked_id in &outcome.cleared {
            let blocked_id = Uuid::from(blocked_id.clone());
            let _: Option<surrealdb::types::Value> = self
                .write_with_event(
                    EMIT_EVENT_ONLY_STATEMENT,
                    EmptyBindings {},
                    CORPUS_BLOCKED_CLEARED,
                    "atelier_command_corpus_blocked",
                    action_id,
                    serde_json::json!({
                        "blocked_id": blocked_id,
                        "action_id": action_id,
                        "blocked_reason": "no_manual_anchor",
                        "cleared_by_manual_anchor": manual_command_id,
                    }),
                )
                .await?;
        }
        entry_from_row(outcome.entry)
    }

    /// Record (open or refresh) a durable BLOCKED record for a command
    /// (10.19.4). A command with no valid product anchor MUST carry a BLOCKED
    /// record rather than be silently omitted (BLOCKED-001). The upsert key is
    /// `(action_id, blocked_reason)` so a command can carry several distinct
    /// block reasons at once; re-recording the same `(action_id, reason)`
    /// refreshes `last_seen_utc` and keeps the original `first_seen_utc`
    /// (BLOCKED-002 first/last-seen semantics). Also pins the entry's
    /// `manual_anchor` to the `BLOCKED` sentinel when the reason is a missing
    /// manual anchor, so the descriptor and record agree. Emits
    /// `CORPUS_BLOCKED_RECORDED`. Idempotent.
    pub async fn record_blocked_command(
        &self,
        action_id: &str,
        reason: BlockedReason,
        discovered_in: CorpusSource,
        recovery_instruction: &str,
    ) -> AtelierResult<CommandCorpusBlockedRecord> {
        if action_id.trim().is_empty() {
            return Err(AtelierError::Validation(
                "action_id must not be empty".into(),
            ));
        }
        if recovery_instruction.trim().is_empty() {
            return Err(AtelierError::Validation(
                "recovery_instruction must not be empty (BLOCKED-002)".into(),
            ));
        }

        let blocked_id = Uuid::now_v7();
        let row: Option<CommandCorpusBlockedRow> = self
            .write_with_event(
                RECORD_BLOCKED_STATEMENT,
                BlockedBindings {
                    new_rid: RecordId::new(
                        "atelier_command_corpus_blocked",
                        SurrealUuid::from(blocked_id),
                    ),
                    blocked_id: blocked_id.into(),
                    action_id: action_id.to_owned(),
                    blocked_reason: reason.as_token().to_owned(),
                    discovered_in: discovered_in.as_token().to_owned(),
                    recovery_instruction: recovery_instruction.to_owned(),
                    pin_manual_anchor: reason == BlockedReason::NoManualAnchor,
                },
                CORPUS_BLOCKED_RECORDED,
                "atelier_command_corpus_blocked",
                action_id,
                serde_json::json!({
                    "blocked_id": blocked_id,
                    "action_id": action_id,
                    "blocked_reason": reason.as_token(),
                    "discovered_in": discovered_in.as_token(),
                }),
            )
            .await?;
        blocked_from_row(row.ok_or_else(|| {
            AtelierError::Internal("blocked command upsert returned no row".into())
        })?)
    }

    /// List all open BLOCKED records, newest activity first. Optionally filter
    /// to one command. These remain visible in the Dev Command Center
    /// projection until the anchor is supplied (BLOCKED-003).
    pub async fn list_blocked_commands(
        &self,
        action_id: Option<&str>,
    ) -> AtelierResult<Vec<CommandCorpusBlockedRecord>> {
        #[derive(SurrealValue)]
        struct Filter {
            action_id: Option<String>,
        }
        let bindings = Filter {
            action_id: action_id.map(str::to_owned),
        };
        let rows:Vec<CommandCorpusBlockedRow>=self.store().with_data_operation(move|ctx|Box::pin(async move{ctx.query_values(concat!("SELECT ",blocked_columns!()," FROM atelier_command_corpus_blocked WHERE $action_id=NONE OR action_id=$action_id ORDER BY last_seen_utc DESC,action_id ASC;"),bindings).await})).await?;
        rows.into_iter().map(blocked_from_row).collect()
    }
}

#[derive(SurrealValue)]
struct EmptyBindings {}

// ===========================================================================
// MT-206: full builtin CKC command-corpus enumeration (const descriptor
// bootstrap).
//
// LAW-CORPUS-PARITY-002 fixes the mechanical corpus source-of-truth as (a) the
// preload command registry (the names the renderer is allowed to call) and (b)
// the backend IPC handler set. In Handshake-native terms that is the
// `handshake_invoke_handlers!` registration list in `app/src-tauri/src/lib.rs`
// (every `#[tauri::command]` the webview can invoke). `BUILTIN_COMMAND_CORPUS`
// below is the typed action-catalog enumeration of that full surface --
// one row per registered handler -- and
// [`AtelierStore::bootstrap_builtin_command_corpus`] projects it into the
// embedded SurrealDB catalog, cross-checked live against the ModelManual
// (`crate::model_manual`):
//   * a command covered by a live ModelManual `CommandReference` is anchored
//     to that manual id (clearing any stale `no_manual_anchor` block);
//   * a command with no manual coverage is stored with the `BLOCKED` sentinel
//     plus a durable `no_manual_anchor` BLOCKED record (10.19.4 BLOCKED-001),
//     never silently omitted.
// The cross-check is a deterministic scan over the live manual content
// (PARITY-MANUAL-004), not a judgement baked into the table, so manual
// coverage added later flips a command from BLOCKED to covered on the next
// bootstrap without editing this enumeration.
// ===========================================================================

/// EventLedger evidence family declared by every mutating / governed builtin
/// descriptor (`write_box` / `workflow_job` / `ai_job`). Dispatchers record
/// invocation evidence of this family through
/// [`AtelierStore::record_command_corpus_invocation`] (10.19.5 EVIDENCE-001).
/// Pure projections declare no evidence family (read-only).
pub const CORPUS_GOVERNED_INVOCATION_FAMILY: &str = "atelier.command_corpus.governed_invocation";

/// One row of the builtin CKC command-corpus enumeration table. The manual
/// anchor is intentionally NOT part of the row: it is derived live from the
/// ModelManual during [`builtin_command_corpus`] so the table cannot drift
/// from the manual.
#[cfg(feature = "runtime-full")]
#[derive(Clone, Copy, Debug)]
struct BuiltinCommandSpec {
    /// Stable action id == the registered Tauri command / preload name.
    action_id: &'static str,
    /// Owning backend module (the `app/src-tauri` handler module), never "ui".
    owner: &'static str,
    corpus_source: CorpusSource,
    execution_class: ExecutionClass,
    /// True ONLY for unavoidably-foreground commands (HBR-QUIET).
    foreground_flag: bool,
}

#[cfg(feature = "runtime-full")]
mod builtin_table {
    use super::{BuiltinCommandSpec, CorpusSource, ExecutionClass};

    const IPC: CorpusSource = CorpusSource::IpcHandler;
    const BOTH: CorpusSource = CorpusSource::Both;
    const PURE: ExecutionClass = ExecutionClass::PureProjection;
    const WRITE: ExecutionClass = ExecutionClass::WriteBox;
    const WF: ExecutionClass = ExecutionClass::WorkflowJob;
    const AI: ExecutionClass = ExecutionClass::AiJob;

    const fn row(
        action_id: &'static str,
        owner: &'static str,
        corpus_source: CorpusSource,
        execution_class: ExecutionClass,
        foreground_flag: bool,
    ) -> BuiltinCommandSpec {
        BuiltinCommandSpec {
            action_id,
            owner,
            corpus_source,
            execution_class,
            foreground_flag,
        }
    }

    /// The full builtin corpus: one row per handler registered in
    /// `handshake_invoke_handlers!` (`app/src-tauri/src/lib.rs`), in
    /// registration order. `BOTH` marks commands also invoked from the
    /// renderer (`app/src`); `IPC` marks handler-only registrations.
    pub(super) const ROWS: &[BuiltinCommandSpec] = &[
        // -- app shell (lib.rs root handlers) --
        row("greet", "app_shell", IPC, PURE, false),
        row("md_output_root_dir_get", "app_shell", BOTH, PURE, false),
        row("md_output_root_dir_set", "app_shell", BOTH, WRITE, false),
        row("md_sessions_list", "app_shell", BOTH, PURE, false),
        row("md_session_create", "app_shell", BOTH, WRITE, false),
        row("md_session_open", "app_shell", BOTH, WRITE, false),
        row("md_session_export_cookies", "app_shell", BOTH, WRITE, false),
        // -- fonts --
        row("fonts_bootstrap_pack", "fonts", BOTH, WRITE, false),
        row("fonts_rebuild_manifest", "fonts", IPC, WRITE, false),
        row("fonts_list", "fonts", BOTH, PURE, false),
        row("fonts_import", "fonts", BOTH, WRITE, false),
        row("fonts_remove", "fonts", BOTH, WRITE, false),
        // -- foreground warning --
        row(
            "foreground_warning_emit",
            "foreground_warning",
            IPC,
            WRITE,
            false,
        ),
        // -- kernel inspector --
        row("kernel_inspector_port", "inspector", IPC, PURE, false),
        row(
            "kernel_inspector_list_sessions",
            "inspector",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_inspector_session_state",
            "inspector",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_inspector_event_ledger_tail",
            "inspector",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_inspector_process_ledger_active",
            "inspector",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_inspector_trace_projection",
            "inspector",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_inspector_loaded_models",
            "inspector",
            IPC,
            PURE,
            false,
        ),
        // -- model runtime --
        row(
            "kernel_model_runtime_capabilities",
            "model_runtime",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_model_runtime_list_loaded",
            "model_runtime",
            BOTH,
            PURE,
            false,
        ),
        row("kernel_model_runtime_load", "model_runtime", IPC, WF, false),
        row(
            "kernel_model_runtime_unload",
            "model_runtime",
            IPC,
            WF,
            false,
        ),
        // -- swarm runtime --
        row(
            "kernel_swarm_spawn_session",
            "swarm_runtime",
            BOTH,
            WF,
            false,
        ),
        row(
            "kernel_swarm_spawn_local_cloud_pair",
            "swarm_runtime",
            BOTH,
            WF,
            false,
        ),
        row(
            "kernel_swarm_spawn_with_cloud_escalation",
            "swarm_runtime",
            BOTH,
            WF,
            false,
        ),
        row(
            "kernel_swarm_resume_session",
            "swarm_runtime",
            BOTH,
            WF,
            false,
        ),
        row(
            "kernel_swarm_get_spawn_template",
            "swarm_runtime",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_swarm_cancel_session",
            "swarm_runtime",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_swarm_list_active_sessions",
            "swarm_runtime",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_swarm_list_worktrees",
            "swarm_runtime",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_swarm_resource_snapshot",
            "swarm_runtime",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_swarm_board_snapshot",
            "swarm_runtime",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_swarm_chat_generate",
            "swarm_runtime",
            BOTH,
            AI,
            false,
        ),
        row(
            "kernel_swarm_chat_generate_with_cloud_escalation",
            "swarm_runtime",
            BOTH,
            AI,
            false,
        ),
        // -- swarm schedule --
        row(
            "kernel_swarm_schedule_add",
            "swarm_schedule",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_swarm_schedule_list",
            "swarm_schedule",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_swarm_schedule_remove",
            "swarm_schedule",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_swarm_schedule_export_ics",
            "swarm_schedule",
            BOTH,
            WRITE,
            false,
        ),
        // -- LoRA runtime --
        row("kernel_model_runtime_lora_mount", "lora", BOTH, WF, false),
        row("kernel_model_runtime_lora_unmount", "lora", BOTH, WF, false),
        row("kernel_model_runtime_lora_swap", "lora", BOTH, WF, false),
        row("kernel_model_runtime_lora_list", "lora", BOTH, PURE, false),
        // -- KV cache --
        row(
            "kernel_model_runtime_kv_set_quantization",
            "kv_cache",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_kv_prefix_commit",
            "kv_cache",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_kv_prefix_restore",
            "kv_cache",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_kv_evict_all",
            "kv_cache",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_kv_occupancy",
            "kv_cache",
            BOTH,
            PURE,
            false,
        ),
        // -- speculative decoding --
        row(
            "kernel_model_runtime_spec_set_mode",
            "speculative",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_spec_get_mode",
            "speculative",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_model_runtime_spec_validate",
            "speculative",
            BOTH,
            PURE,
            false,
        ),
        // -- subquadratic state --
        row(
            "kernel_model_runtime_subquad_state_commit",
            "subquadratic",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_subquad_state_restore",
            "subquadratic",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_subquad_state_list",
            "subquadratic",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_model_runtime_subquad_state_evict_all",
            "subquadratic",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_subquad_persist",
            "subquadratic",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_subquad_rehydrate",
            "subquadratic",
            BOTH,
            WRITE,
            false,
        ),
        // -- memory capsule --
        row(
            "kernel_memory_capsule_list_recent",
            "memory_capsule",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_memory_capsule_get",
            "memory_capsule",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_memory_capsule_suppress_item",
            "memory_capsule",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_memory_capsule_suppress_capsule",
            "memory_capsule",
            IPC,
            WRITE,
            false,
        ),
        // -- memory calibration --
        row(
            "kernel_memory_calibration_snapshot",
            "memory_calibration",
            IPC,
            PURE,
            false,
        ),
        // -- memory pin --
        row("kernel_memory_pin_set", "memory_pin", IPC, WRITE, false),
        row("kernel_memory_pin_unset", "memory_pin", IPC, WRITE, false),
        row("kernel_memory_pin_list", "memory_pin", IPC, PURE, false),
        // -- stealth reference windows --
        row(
            "kernel_stealth_ref_list_windows",
            "stealth_ref",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_stealth_ref_list_refs",
            "stealth_ref",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_stealth_ref_resolve_ref",
            "stealth_ref",
            IPC,
            PURE,
            false,
        ),
        // -- sandbox adapters --
        row("kernel_sandbox_list_adapters", "sandbox", BOTH, PURE, false),
        row("kernel_sandbox_capabilities", "sandbox", IPC, PURE, false),
        // -- self-improvement loop --
        row(
            "kernel_self_improve_status",
            "self_improve",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_self_improve_pause",
            "self_improve",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_self_improve_unpause",
            "self_improve",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_self_improve_review_pending",
            "self_improve",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_self_improve_approve_promotion",
            "self_improve",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_self_improve_reject_promotion",
            "self_improve",
            IPC,
            WRITE,
            false,
        ),
        // -- activation steering --
        row(
            "kernel_model_runtime_steering_capture",
            "steering",
            BOTH,
            AI,
            false,
        ),
        row(
            "kernel_model_runtime_steering_register_vector",
            "steering",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_steering_set_active",
            "steering",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_steering_unregister",
            "steering",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_steering_list_vectors",
            "steering",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_model_runtime_steering_approve",
            "steering",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_model_runtime_steering_generate_ab",
            "steering",
            BOTH,
            AI,
            false,
        ),
        // -- foreground focus audit --
        row(
            "kernel_operator_foreground_focus_audit_start",
            "focus_audit",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_operator_foreground_focus_audit_stop",
            "focus_audit",
            IPC,
            WRITE,
            false,
        ),
        // -- foreground exception (unavoidably foreground: opens a window) --
        row(
            "foreground_exception_window_open",
            "foreground_exception",
            IPC,
            WRITE,
            true,
        ),
        // -- refusal / CAA extraction --
        row(
            "kernel_model_runtime_refusal_extract",
            "refusal",
            BOTH,
            AI,
            false,
        ),
        row("kernel_model_runtime_caa_extract", "caa", BOTH, AI, false),
        // -- session distillation flags --
        row(
            "kernel_session_mark_for_distillation",
            "session_distill",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_session_get_distill_flag",
            "session_distill",
            IPC,
            PURE,
            false,
        ),
        // -- distillation pipeline --
        row("list_distill_sessions", "distillation", BOTH, PURE, false),
        row("list_distill_candidates", "distillation", BOTH, PURE, false),
        row("list_distill_jobs", "distillation", BOTH, PURE, false),
        row("extract_distill_corpus", "distillation", BOTH, WF, false),
        row(
            "promote_distill_candidate",
            "distillation",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "reject_distill_candidate",
            "distillation",
            BOTH,
            WRITE,
            false,
        ),
        // -- PEFT training --
        row("start_peft_training_job", "peft", IPC, AI, false),
        // -- cloud lanes --
        row("list_cloud_lanes", "cloud_lane", BOTH, PURE, false),
        row("register_cloud_lane", "cloud_lane", BOTH, WRITE, false),
        row("remove_cloud_lane", "cloud_lane", BOTH, WRITE, false),
        row("toggle_cloud_lane", "cloud_lane", BOTH, WRITE, false),
        row("store_api_key", "cloud_lane", BOTH, WRITE, false),
        row("rotate_api_key", "cloud_lane", BOTH, WRITE, false),
        row("delete_api_key", "cloud_lane", BOTH, WRITE, false),
        row("list_stored_keys", "cloud_lane", BOTH, PURE, false),
        row("grant_consent", "cloud_lane", BOTH, WRITE, false),
        row("deny_consent", "cloud_lane", BOTH, WRITE, false),
        // -- CLI bridge config --
        row(
            "kernel_cli_bridge_get_config",
            "cli_bridge_config",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_cli_bridge_set_config",
            "cli_bridge_config",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_cli_bridge_clear_config",
            "cli_bridge_config",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_cli_bridge_list_presets",
            "cli_bridge_config",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_cli_bridge_test_config",
            "cli_bridge_config",
            BOTH,
            WF,
            false,
        ),
        // -- model manual --
        row("model_manual_get", "model_manual", IPC, PURE, false),
        row(
            "model_manual_list_commands",
            "model_manual",
            IPC,
            PURE,
            false,
        ),
        row("model_manual_search", "model_manual", IPC, PURE, false),
        // -- session chat log --
        row(
            "session_chat_get_session_id",
            "session_chat_log",
            BOTH,
            PURE,
            false,
        ),
        row(
            "session_chat_append",
            "session_chat_log",
            BOTH,
            WRITE,
            false,
        ),
        row("session_chat_read", "session_chat_log", BOTH, PURE, false),
        // -- visual debug (kernel-side) --
        row(
            "kernel_visual_debug_launch_config",
            "visual_debug",
            IPC,
            PURE,
            false,
        ),
        row("kernel_visual_debug_port", "visual_debug", IPC, PURE, false),
        row(
            "kernel_visual_debug_screenshot",
            "visual_debug",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_visual_debug_dom_snapshot",
            "visual_debug",
            IPC,
            PURE,
            false,
        ),
        row(
            "kernel_visual_debug_console_stream_start",
            "visual_debug",
            IPC,
            WRITE,
            false,
        ),
        row(
            "kernel_visual_debug_console_stream_stop",
            "visual_debug",
            IPC,
            WRITE,
            false,
        ),
        // -- visual debugger (window-side) --
        row("visual_debug_capture", "visual_debugger", BOTH, PURE, false),
        row("visual_debug_ax_tree", "visual_debugger", BOTH, PURE, false),
        row("visual_debug_console", "visual_debugger", BOTH, PURE, false),
        // -- terminal --
        row(
            "kernel_terminal_create_session",
            "terminal",
            BOTH,
            WF,
            false,
        ),
        row(
            "kernel_terminal_write_stdin",
            "terminal",
            BOTH,
            WRITE,
            false,
        ),
        row("kernel_terminal_resize", "terminal", BOTH, WRITE, false),
        row(
            "kernel_terminal_close_session",
            "terminal",
            BOTH,
            WRITE,
            false,
        ),
        row(
            "kernel_terminal_list_sessions",
            "terminal",
            BOTH,
            PURE,
            false,
        ),
        row("kernel_terminal_run_command", "terminal", BOTH, WF, false),
        row("kernel_terminal_scrollback", "terminal", BOTH, PURE, false),
        // unavoidably foreground: interactive authorization hand-off
        row(
            "kernel_terminal_authorize_interactive",
            "terminal",
            IPC,
            WRITE,
            true,
        ),
        // -- session transcripts --
        row(
            "kernel_session_list",
            "session_transcript",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_session_transcript_get",
            "session_transcript",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_session_search",
            "session_transcript",
            BOTH,
            PURE,
            false,
        ),
        row(
            "kernel_session_export",
            "session_transcript",
            BOTH,
            WRITE,
            false,
        ),
    ];
}

/// Find the live ModelManual `CommandReference` covering a corpus action id:
/// the manual binds a command either through its `tauri_command` field or by
/// using the action id itself as the manual command id/name.
#[cfg(feature = "runtime-full")]
fn manual_entry_covering(
    action_id: &str,
) -> Option<&'static crate::model_manual::CommandReference> {
    crate::model_manual::model_manual()
        .command_reference
        .iter()
        .find(|cmd| {
            cmd.tauri_command == Some(action_id) || cmd.id == action_id || cmd.name == action_id
        })
}

/// Every action id the live ModelManual advertises as an invocable product
/// command (its `tauri_command` bindings). This is the mechanical manual-side
/// scan input for the PARITY-MANUAL-002 orphan check: ids in this list that
/// are absent from the corpus surface as `orphaned_manual` defects in
/// [`AtelierStore::build_command_corpus_parity_report`].
#[cfg(feature = "runtime-full")]
pub fn model_manual_advertised_action_ids() -> Vec<String> {
    crate::model_manual::model_manual()
        .command_reference
        .iter()
        .filter_map(|cmd| cmd.tauri_command)
        .map(str::to_string)
        .collect()
}

/// Materialize the FULL builtin CKC command corpus as typed catalog
/// descriptors (10.19.2), cross-checked live against the ModelManual: covered
/// commands carry their manual id as `manual_anchor`; uncovered commands carry
/// [`MANUAL_ANCHOR_BLOCKED`]. Pure projections declare explicitly-empty
/// capabilities; mutating/governed classes declare a per-owner capability and
/// the [`CORPUS_GOVERNED_INVOCATION_FAMILY`] evidence family (EVIDENCE-001).
#[cfg(feature = "runtime-full")]
pub fn builtin_command_corpus() -> Vec<UpsertCommandCorpusEntry> {
    builtin_table::ROWS.iter().map(builtin_entry).collect()
}

#[cfg(feature = "runtime-full")]
fn builtin_entry(spec: &BuiltinCommandSpec) -> UpsertCommandCorpusEntry {
    let manual_anchor = manual_entry_covering(spec.action_id)
        .map(|cmd| cmd.id.to_string())
        .unwrap_or_else(|| MANUAL_ANCHOR_BLOCKED.to_string());

    let capabilities = match spec.execution_class {
        // Explicitly no capability (10.19.2: empty set is meaningful).
        ExecutionClass::PureProjection => Vec::new(),
        ExecutionClass::WriteBox => vec![format!("{}.write", spec.owner)],
        ExecutionClass::WorkflowJob | ExecutionClass::AiJob => {
            vec![format!("{}.execute", spec.owner)]
        }
    };

    let evidence_class = if spec.execution_class == ExecutionClass::PureProjection {
        Vec::new()
    } else {
        vec![CORPUS_GOVERNED_INVOCATION_FAMILY.to_string()]
    };

    let mut errors = vec![CorpusErrorVariant {
        code: "validation".to_string(),
        recovery_instruction: "correct the rejected input field to satisfy the typed params \
                               schema, then resubmit"
            .to_string(),
    }];
    if !capabilities.is_empty() {
        errors.push(CorpusErrorVariant {
            code: "capability_denied".to_string(),
            recovery_instruction: "request the missing capability grant, then retry the command"
                .to_string(),
        });
    }
    if manual_anchor == MANUAL_ANCHOR_BLOCKED {
        errors.push(CorpusErrorVariant {
            code: "command_blocked".to_string(),
            recovery_instruction: "add ModelManual coverage for this command, then bind it via \
                                   anchor_command_manual"
                .to_string(),
        });
    }

    UpsertCommandCorpusEntry {
        action_id: spec.action_id.to_string(),
        corpus_source: spec.corpus_source,
        owner: spec.owner.to_string(),
        actor_eligibility: vec!["operator".to_string(), "model".to_string()],
        params_schema_ref: format!("schema://handshake/command/{}/params@v1", spec.action_id),
        input_schema_version: 1,
        capabilities,
        execution_class: spec.execution_class,
        receipt_shape: format!("schema://handshake/command/{}/receipt@v1", spec.action_id),
        errors,
        foreground_flag: spec.foreground_flag,
        manual_anchor,
        evidence_class,
    }
}

/// Receipt returned by [`AtelierStore::bootstrap_builtin_command_corpus`]:
/// mechanical counts over the enumeration plus the manual-side orphan-scan
/// input for the parity report.
#[cfg(feature = "runtime-full")]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuiltinCorpusBootstrapReceipt {
    /// Total builtin commands enumerated (the full corpus).
    pub total_commands: usize,
    /// Commands anchored to a live ModelManual entry.
    pub covered_count: usize,
    /// Commands stored with the BLOCKED sentinel + a no_manual_anchor record.
    pub blocked_count: usize,
    /// Manual-advertised action ids (PARITY-MANUAL-002 orphan-scan input).
    pub manual_advertised_action_ids: Vec<String>,
}

#[cfg(feature = "runtime-full")]
const BUILTIN_MISSING_MANUAL_RECOVERY: &str =
    "add a ModelManual CommandReference covering this command, then bind it via \
     anchor_command_manual";

#[cfg(feature = "runtime-full")]
fn stored_entry_matches_builtin(
    stored: &CommandCorpusEntry,
    builtin: &UpsertCommandCorpusEntry,
) -> bool {
    stored.action_id == builtin.action_id
        && stored.corpus_source == builtin.corpus_source
        && stored.owner == builtin.owner
        && stored.actor_eligibility == builtin.actor_eligibility
        && stored.params_schema_ref == builtin.params_schema_ref
        && stored.input_schema_version == builtin.input_schema_version
        && stored.capabilities == builtin.capabilities
        && stored.execution_class == builtin.execution_class
        && stored.receipt_shape == builtin.receipt_shape
        && stored.errors == builtin.errors
        && stored.foreground_flag == builtin.foreground_flag
        && stored.manual_anchor == builtin.manual_anchor
        && stored.evidence_class == builtin.evidence_class
}

#[cfg(feature = "runtime-full")]
impl AtelierStore {
    /// Project the FULL builtin command corpus ([`builtin_command_corpus`])
    /// into the durable action catalog. Idempotent: an unchanged descriptor,
    /// anchor, and BLOCKED record performs no mutation, timestamp refresh, or
    /// event append. Changed builtin state is reconciled in place while keeping
    /// the stable `entry_id` per `action_id`.
    ///
    /// For every command the live ModelManual cross-check decides the anchor:
    ///   * covered -> upsert + [`AtelierStore::anchor_command_manual`] (which
    ///     also clears any stale `no_manual_anchor` BLOCKED record and emits
    ///     `CORPUS_ENTRY_ANCHORED`);
    ///   * uncovered -> upsert with [`MANUAL_ANCHOR_BLOCKED`] + a durable
    ///     `no_manual_anchor` BLOCKED record (BLOCKED-001/002, emits
    ///     `CORPUS_BLOCKED_RECORDED`).
    ///
    /// Called at backend startup (after `ensure_schema`) so the Dev Command
    /// Center `/atelier/command-corpus` projection serves the full corpus from
    /// boot, and callable from proofs/tools at any time.
    pub async fn bootstrap_builtin_command_corpus(
        &self,
    ) -> AtelierResult<BuiltinCorpusBootstrapReceipt> {
        let entries = builtin_command_corpus();

        // LAW-CORPUS-PARITY-001: a single catalog, each action id exactly once.
        let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for entry in &entries {
            if !seen.insert(entry.action_id.as_str()) {
                return Err(AtelierError::Validation(format!(
                    "duplicate builtin corpus action_id: {}",
                    entry.action_id
                )));
            }
        }
        self.reconcile_builtin_command_corpus_membership(
            entries
                .iter()
                .map(|entry| entry.action_id.clone())
                .collect(),
        )
        .await?;

        let mut covered_count = 0usize;
        let mut blocked_count = 0usize;
        for input in &entries {
            let existing = self.get_command_corpus_entry(&input.action_id).await?;
            let existing_blocked = self.list_blocked_commands(Some(&input.action_id)).await?;
            let descriptor_current = existing
                .as_ref()
                .is_some_and(|stored| stored_entry_matches_builtin(stored, input));
            if !descriptor_current {
                self.upsert_command_corpus_entry(input).await?;
            }

            if input.manual_anchor == MANUAL_ANCHOR_BLOCKED {
                blocked_count += 1;
                let blocked_current = existing_blocked.iter().any(|record| {
                    record.blocked_reason == BlockedReason::NoManualAnchor
                        && record.discovered_in == input.corpus_source
                        && record.recovery_instruction == BUILTIN_MISSING_MANUAL_RECOVERY
                });
                if !blocked_current
                    || existing
                        .as_ref()
                        .is_none_or(|stored| stored.manual_anchor != MANUAL_ANCHOR_BLOCKED)
                {
                    self.record_blocked_command(
                        &input.action_id,
                        BlockedReason::NoManualAnchor,
                        input.corpus_source,
                        BUILTIN_MISSING_MANUAL_RECOVERY,
                    )
                    .await?;
                }
            } else {
                covered_count += 1;
                let stale_missing_anchor_block = existing_blocked
                    .iter()
                    .any(|record| record.blocked_reason == BlockedReason::NoManualAnchor);
                if existing
                    .as_ref()
                    .is_none_or(|stored| stored.manual_anchor != input.manual_anchor)
                    || stale_missing_anchor_block
                {
                    self.anchor_command_manual(&input.action_id, &input.manual_anchor)
                        .await?;
                }
            }
        }

        Ok(BuiltinCorpusBootstrapReceipt {
            total_commands: entries.len(),
            covered_count,
            blocked_count,
            manual_advertised_action_ids: model_manual_advertised_action_ids(),
        })
    }
}
