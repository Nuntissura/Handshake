use chrono::{DateTime, SecondsFormat, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fmt, fs,
    path::PathBuf,
    sync::Arc,
};
use surrealdb::types::{Object, RecordId, SurrealValue};
use uuid::Uuid;

use crate::ace::ArtifactHandle;
use crate::bundles::redactor::SecretRedactor;
use crate::bundles::schemas::RedactionMode;
use crate::role_mailbox_v1::repo::{message_record, thread_record};
use crate::role_mailbox_v1::{MessageDeliveryState, MessageType};
use crate::flight_recorder::{
    FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use crate::runtime_governance::RuntimeGovernancePaths;
use crate::storage::surreal::SurrealStorage;
use crate::workflows::locus::task_board::SoftwareDeliveryCloseoutProjectionBadgeV1;
use crate::workflows::locus::SoftwareDeliveryProjectionSurfaceV1;
use crate::workflows::locus::SoftwareDeliveryWorkflowBindingState;
use crate::workflows::locus::{
    validate_structured_collaboration_record, ProjectProfileKind,
    StructuredCollaborationRecordFamily, StructuredCollaborationValidationCode,
};

pub const ROLE_MAILBOX_EXPORT_SCHEMA_VERSION: &str = "role_mailbox_export_v1";

#[derive(thiserror::Error, Debug)]
pub enum RoleMailboxError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("role mailbox store error: {0}")]
    Store(String),
    #[error("flight recorder error: {0}")]
    FlightRecorder(String),
}

impl From<crate::storage::surreal::SurrealStorageError> for RoleMailboxError {
    fn from(value: crate::storage::surreal::SurrealStorageError) -> Self {
        Self::Store(value.to_string())
    }
}

impl From<surrealdb::Error> for RoleMailboxError {
    fn from(value: surrealdb::Error) -> Self {
        Self::Store(value.to_string())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GovernanceMode {
    GovStrict,
    GovStandard,
    GovLight,
}

impl GovernanceMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            GovernanceMode::GovStrict => "gov_strict",
            GovernanceMode::GovStandard => "gov_standard",
            GovernanceMode::GovLight => "gov_light",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RoleId {
    Operator,
    Orchestrator,
    Coder,
    Validator,
    Advisory(String),
}

impl fmt::Display for RoleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RoleId::Operator => write!(f, "operator"),
            RoleId::Orchestrator => write!(f, "orchestrator"),
            RoleId::Coder => write!(f, "coder"),
            RoleId::Validator => write!(f, "validator"),
            RoleId::Advisory(id) => write!(f, "advisory:{id}"),
        }
    }
}

impl RoleId {
    pub fn parse(value: &str) -> Result<Self, RoleMailboxError> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(RoleMailboxError::InvalidInput(
                "role id must be non-empty".to_string(),
            ));
        }

        match trimmed {
            "operator" => Ok(RoleId::Operator),
            "orchestrator" => Ok(RoleId::Orchestrator),
            "coder" => Ok(RoleId::Coder),
            "validator" => Ok(RoleId::Validator),
            _ => {
                let suffix = trimmed
                    .strip_prefix("advisory:")
                    .ok_or_else(|| RoleMailboxError::InvalidInput("invalid role id".to_string()))?;
                if !is_safe_id(suffix, 128) {
                    return Err(RoleMailboxError::InvalidInput(
                        "advisory role id must be a safe id".to_string(),
                    ));
                }
                Ok(RoleId::Advisory(suffix.to_string()))
            }
        }
    }

    pub fn is_advisory(&self) -> bool {
        matches!(self, RoleId::Advisory(_))
    }
}

impl Serialize for RoleId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for RoleId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        RoleId::parse(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoleMailboxMessageType {
    AnnounceBack,
    ClarificationRequest,
    ClarificationResponse,
    ScopeRisk,
    ScopeChangeProposal,
    ScopeChangeApproval,
    WaiverProposal,
    WaiverApproval,
    ValidationFinding,
    Handoff,
    Blocker,
    ToolingRequest,
    ToolingResult,
    #[serde(rename = "fyi")]
    FYI,
}

impl RoleMailboxMessageType {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoleMailboxMessageType::AnnounceBack => "announce_back",
            RoleMailboxMessageType::ClarificationRequest => "clarification_request",
            RoleMailboxMessageType::ClarificationResponse => "clarification_response",
            RoleMailboxMessageType::ScopeRisk => "scope_risk",
            RoleMailboxMessageType::ScopeChangeProposal => "scope_change_proposal",
            RoleMailboxMessageType::ScopeChangeApproval => "scope_change_approval",
            RoleMailboxMessageType::WaiverProposal => "waiver_proposal",
            RoleMailboxMessageType::WaiverApproval => "waiver_approval",
            RoleMailboxMessageType::ValidationFinding => "validation_finding",
            RoleMailboxMessageType::Handoff => "handoff",
            RoleMailboxMessageType::Blocker => "blocker",
            RoleMailboxMessageType::ToolingRequest => "tooling_request",
            RoleMailboxMessageType::ToolingResult => "tooling_result",
            RoleMailboxMessageType::FYI => "fyi",
        }
    }

    pub fn requires_transcription_links(&self) -> bool {
        matches!(
            self,
            RoleMailboxMessageType::ScopeChangeApproval
                | RoleMailboxMessageType::WaiverApproval
                | RoleMailboxMessageType::ValidationFinding
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoleMailboxAnnounceBackStatus {
    Completed,
    Failed,
    Cancelled,
}

impl RoleMailboxAnnounceBackStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoleMailboxAnnounceBackStatus::Completed => "completed",
            RoleMailboxAnnounceBackStatus::Failed => "failed",
            RoleMailboxAnnounceBackStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoleMailboxAnnounceBackMessage {
    pub child_session_id: String,
    pub requester_session_id: String,
    pub status: RoleMailboxAnnounceBackStatus,
    pub summary_artifact_id: Option<ArtifactHandle>,
    pub correlation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleMailboxContext {
    pub spec_id: Option<String>,
    pub work_packet_id: Option<String>,
    pub task_board_id: Option<String>,
    pub governance_mode: GovernanceMode,
    pub project_id: Option<String>,
}

/// Role mailbox thread record.
///
/// For `project_profile_kind = software_delivery` (v02.181): mailbox
/// chronology (latest reply, message ordering, unread state) is advisory only
/// and MUST NOT mutate authoritative work meaning. Linked work items derive
/// authority from the canonical `StructuredCollaborationSummaryV1`; this
/// thread contributes only its `thread_id` to the projection surface.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleMailboxThread {
    pub thread_id: String,
    pub subject: String,
    pub context: RoleMailboxContext,
    pub participants: Vec<RoleId>,
    pub created_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptionTargetKind {
    Refinement,
    TaskPacket,
    TaskBoard,
    GateState,
    SignatureAudit,
    Waiver,
    SpecArtifact,
}

impl TranscriptionTargetKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TranscriptionTargetKind::Refinement => "refinement",
            TranscriptionTargetKind::TaskPacket => "task_packet",
            TranscriptionTargetKind::TaskBoard => "task_board",
            TranscriptionTargetKind::GateState => "gate_state",
            TranscriptionTargetKind::SignatureAudit => "signature_audit",
            TranscriptionTargetKind::Waiver => "waiver",
            TranscriptionTargetKind::SpecArtifact => "spec_artifact",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptionLink {
    pub target_kind: TranscriptionTargetKind,
    pub target_ref: ArtifactHandle,
    pub target_sha256: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleMailboxMessage {
    pub message_id: String,
    pub thread_id: String,
    pub created_at: DateTime<Utc>,
    pub from_role: RoleId,
    pub to_roles: Vec<RoleId>,
    pub message_type: RoleMailboxMessageType,
    pub body_ref: ArtifactHandle,
    pub body_sha256: String,
    pub attachments: Vec<ArtifactHandle>,
    pub relates_to_message_id: Option<String>,
    pub transcription_links: Vec<TranscriptionLink>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone)]
pub struct AppendWorkflowSpecSessionLogRequest {
    pub spec_id: String,
    pub task_board_id: String,
    pub work_packet_id: Option<String>,
    pub governance_mode: GovernanceMode,
    pub actor: String,
    pub event_type: String,
    pub summary: String,
    pub linked_artifacts: Vec<ArtifactHandle>,
}

#[derive(Debug, Clone)]
pub struct QueryWorkflowSpecSessionLogRequest {
    pub spec_id: String,
    pub task_board_id: String,
    pub work_packet_id: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpecSessionLogEntry {
    pub entry_id: String,
    pub spec_id: String,
    pub task_board_id: String,
    pub work_packet_id: Option<String>,
    pub event_type: String,
    pub governance_mode: GovernanceMode,
    pub actor: String,
    pub timestamp: DateTime<Utc>,
    pub summary: String,
    pub linked_artifacts: Vec<ArtifactHandle>,
}

use crate::storage::artifacts::sha256_hex;

fn sha256_hex_utf8(value: &str) -> String {
    sha256_hex(value.as_bytes())
}

fn now_utc_seconds() -> DateTime<Utc> {
    let now = Utc::now();
    now.with_nanosecond(0).unwrap_or(now)
}

fn format_rfc3339_seconds(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn bounded_single_line(value: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(value.len().min(max_len));
    for ch in value.chars() {
        if ch == '\r' || ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
        if out.chars().count() >= max_len {
            break;
        }
    }
    out.trim().to_string()
}

fn redact_bounded_single_line(redactor: &SecretRedactor, value: &str) -> String {
    let (redacted, _logs) = redactor.redact_value(
        &serde_json::Value::String(value.to_string()),
        RedactionMode::SafeDefault,
        "role_mailbox",
    );

    let text = redacted.as_str().unwrap_or("");
    let bounded = bounded_single_line(text, 160);
    if bounded.is_empty() {
        "[REDACTED]".to_string()
    } else {
        bounded
    }
}

fn is_safe_id(value: &str, max_len: usize) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > max_len {
        return false;
    }

    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_safe_token(value: &str, max_len: usize) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > max_len {
        return false;
    }

    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '/'))
}

fn is_sha256_hex(value: &str) -> bool {
    let value = value.trim();
    if value.len() != 64 {
        return false;
    }

    value
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f'))
}

fn ensure_advisory_not_solo(
    mode: GovernanceMode,
    participants: &[RoleId],
) -> Result<(), RoleMailboxError> {
    if matches!(
        mode,
        GovernanceMode::GovStandard | GovernanceMode::GovStrict
    ) && participants.iter().all(RoleId::is_advisory)
    {
        return Err(RoleMailboxError::InvalidInput(
            "advisory roles must not be the only participants in GOV_STANDARD/GOV_STRICT"
                .to_string(),
        ));
    }
    Ok(())
}

/// Threads and messages are rows of `role_mailbox_thread` and `role_mailbox_message`, the tables of
/// the executor mailbox too. A message of this mailbox carries in `body.gov_mailbox` what those
/// tables have no field for. The other mailbox writes no such key, so its rows are never read here.
const STORED_MESSAGE: &str = "message_id, from_role, to_roles, body.gov_mailbox AS gov";
const SPEC_LOG: &str = "spec_session_log_entries";
const SPEC_LOG_COLUMNS: &str = "entry_id, spec_id, task_board_id, work_packet_id, event_type, \
    governance_mode, actor, timestamp, summary, linked_artifacts";

/// One message writer at a time: the idempotency key, the thread and the body are read before the
/// write.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A thread as it was opened.
#[derive(Clone, SurrealValue)]
struct GovThread {
    created_at: String,
    participants: Vec<String>,
    context_spec_id: Option<String>,
    context_work_packet_id: Option<String>,
    context_task_board_id: Option<String>,
    context_governance_mode: String,
    context_project_id: Option<String>,
    subject_redacted: String,
    subject_sha256: String,
}

#[derive(Clone, SurrealValue)]
struct GovMessage {
    thread_id: String,
    /// Set on the message that opened the thread.
    thread: Option<GovThread>,
    created_at: String,
    message_type: String,
    body_ref: String,
    body_sha256: String,
    attachments: Vec<String>,
    relates_to_message_id: Option<String>,
    transcription_links: String,
    idempotency_key: String,
    context_spec_id: Option<String>,
    context_work_packet_id: Option<String>,
    context_task_board_id: Option<String>,
    context_governance_mode: String,
    context_project_id: Option<String>,
}

#[derive(Clone, SurrealValue)]
struct StoredMessage {
    message_id: Uuid,
    from_role: String,
    to_roles: Vec<String>,
    gov: GovMessage,
}

#[derive(SurrealValue)]
struct MessageBody {
    gov_mailbox: GovMessage,
}

#[derive(SurrealValue)]
struct NewThreadRow {
    thread_id: Uuid,
    title: String,
    linked_record_kind: String,
    linked_record_id: Option<String>,
    lifecycle_state: String,
    executor_kind_allowlist: Vec<String>,
    claim_mode: String,
    takeover_policy: String,
    response_authority_scope: String,
    created_at_utc: DateTime<Utc>,
    updated_at_utc: DateTime<Utc>,
}

#[derive(SurrealValue)]
struct NewMessageRow {
    message_id: Uuid,
    thread_id: RecordId,
    message_type: String,
    from_role: String,
    to_roles: Vec<String>,
    delivery_state: String,
    body: MessageBody,
    parent_message_id: Option<Uuid>,
    created_at_utc: DateTime<Utc>,
}

/// The uuid that stands for a text or a body, the same every time.
fn uuid_of(bytes: &[u8]) -> Uuid {
    let digest = Sha256::digest(bytes);
    let mut head = [0u8; 16];
    head.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(head).into_uuid()
}

/// The record key of a thread id. The table keys threads by uuid: an id that is not a uuid in its
/// plain form gets the one that stands for it, and keeps its text in its messages.
fn thread_key(thread_id: &str) -> Uuid {
    match Uuid::parse_str(thread_id) {
        Ok(id) if id.to_string() == thread_id => id,
        _ => uuid_of(thread_id.as_bytes()),
    }
}

#[derive(SurrealValue)]
struct SpecLogRow {
    entry_id: String,
    spec_id: String,
    task_board_id: String,
    work_packet_id: Option<String>,
    event_type: String,
    governance_mode: String,
    actor: String,
    timestamp: String,
    summary: String,
    linked_artifacts: String,
}

fn bind(bindings: &mut Object, name: &str, value: impl SurrealValue) {
    bindings.insert(name.to_string(), value.into_value());
}

#[derive(Debug, Clone)]
pub struct CreateRoleMailboxMessageRequest {
    pub thread_id: Option<String>,
    pub thread_subject: Option<String>,
    pub thread_participants: Option<Vec<RoleId>>,
    pub context: RoleMailboxContext,
    pub from_role: RoleId,
    pub to_roles: Vec<RoleId>,
    pub message_type: RoleMailboxMessageType,
    pub body: String,
    pub attachments: Vec<ArtifactHandle>,
    pub relates_to_message_id: Option<String>,
    pub transcription_links: Vec<TranscriptionLink>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone)]
pub struct AddTranscriptionLinkRequest {
    pub thread_id: String,
    pub message_id: String,
    pub link: TranscriptionLink,
}

#[derive(Clone)]
pub struct RoleMailbox {
    root_dir: PathBuf,
    export_dir: PathBuf,
    export_root_display: String,
    default_task_board_id: String,
    storage: SurrealStorage,
    flight_recorder: Arc<dyn FlightRecorder>,
    redactor: SecretRedactor,
}

impl RoleMailbox {
    pub fn new_for_repo(
        storage: SurrealStorage,
        flight_recorder: Arc<dyn FlightRecorder>,
    ) -> Result<Self, RoleMailboxError> {
        let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
            RoleMailboxError::InvalidInput(format!(
                "failed to resolve runtime governance paths: {e}"
            ))
        })?;
        Self::new_for_runtime_paths(runtime_paths, storage, flight_recorder)
    }

    pub fn new_for_root(
        root_dir: PathBuf,
        storage: SurrealStorage,
        flight_recorder: Arc<dyn FlightRecorder>,
    ) -> Result<Self, RoleMailboxError> {
        let runtime_paths = RuntimeGovernancePaths::from_workspace_root(root_dir).map_err(|e| {
            RoleMailboxError::InvalidInput(format!(
                "failed to resolve runtime governance paths: {e}"
            ))
        })?;
        Self::new_for_runtime_paths(runtime_paths, storage, flight_recorder)
    }

    fn new_for_runtime_paths(
        runtime_paths: RuntimeGovernancePaths,
        storage: SurrealStorage,
        flight_recorder: Arc<dyn FlightRecorder>,
    ) -> Result<Self, RoleMailboxError> {
        let root_dir = runtime_paths.workspace_root().to_path_buf();
        let data_dir = root_dir.join("data");
        fs::create_dir_all(&data_dir)?;

        Ok(Self {
            export_dir: runtime_paths.role_mailbox_export_dir(),
            export_root_display: runtime_paths.role_mailbox_export_dir_display(),
            default_task_board_id: runtime_paths.task_board_display(),
            root_dir,
            storage,
            flight_recorder,
            redactor: SecretRedactor::new(),
        })
    }

    pub async fn create_message(
        &self,
        req: CreateRoleMailboxMessageRequest,
    ) -> Result<RoleMailboxMessage, RoleMailboxError> {
        if !is_safe_token(&req.idempotency_key, 256) {
            return Err(RoleMailboxError::InvalidInput(
                "idempotency_key must be a bounded safe token".to_string(),
            ));
        }
        if req.to_roles.is_empty() {
            return Err(RoleMailboxError::InvalidInput(
                "to_roles must be non-empty".to_string(),
            ));
        }
        if req.message_type.requires_transcription_links() && req.transcription_links.is_empty() {
            return Err(RoleMailboxError::InvalidInput(format!(
                "message_type {} requires transcription_links",
                req.message_type.as_str()
            )));
        }

        let thread_id = req
            .thread_id
            .clone()
            .unwrap_or_else(|| Uuid::now_v7().to_string());
        if !is_safe_id(&thread_id, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "thread_id must be a safe id".to_string(),
            ));
        }
        if let Some(relates) = req.relates_to_message_id.as_deref() {
            if !is_safe_id(relates, 128) {
                return Err(RoleMailboxError::InvalidInput(
                    "relates_to_message_id must be a safe id".to_string(),
                ));
            }
        }

        let created_at = now_utc_seconds();
        let message_uuid = Uuid::now_v7();
        let message_id = message_uuid.to_string();

        enum CreateMessageDbOutcome {
            Existing {
                message_id: String,
            },
            Created {
                body_ref: ArtifactHandle,
                body_sha256: String,
            },
        }

        let outcome = {
            let _writing = WRITES.lock().await;
            let mut bindings = Object::new();
            bind(&mut bindings, "idempotency_key", req.idempotency_key.clone());
            let existing: Option<Uuid> = self
                .first(
                    "SELECT VALUE message_id FROM role_mailbox_message \
                     WHERE body.gov_mailbox.idempotency_key = $idempotency_key LIMIT 1;"
                        .to_string(),
                    bindings,
                )
                .await?;
            if let Some(existing_id) = existing {
                CreateMessageDbOutcome::Existing {
                    message_id: existing_id.to_string(),
                }
            } else {
                let key = thread_key(&thread_id);
                let (new_thread, thread) = self
                    .new_thread(&thread_id, key, &req, created_at)
                    .await?
                    .unzip();
                let (body_ref, body_sha256) = self.ensure_body_artifact(req.body.as_bytes())?;

                let gov_mailbox = GovMessage {
                    thread_id: thread_id.clone(),
                    thread,
                    created_at: format_rfc3339_seconds(created_at),
                    message_type: req.message_type.as_str().to_string(),
                    body_ref: body_ref.canonical_id(),
                    body_sha256: body_sha256.clone(),
                    attachments: req
                        .attachments
                        .iter()
                        .map(ArtifactHandle::canonical_id)
                        .collect(),
                    relates_to_message_id: req.relates_to_message_id.clone(),
                    transcription_links: serde_json::to_string(
                        &req.transcription_links
                            .iter()
                            .map(|link| self.export_link_shape(link))
                            .collect::<Result<Vec<_>, RoleMailboxError>>()?,
                    )?,
                    idempotency_key: req.idempotency_key.clone(),
                    context_spec_id: req.context.spec_id.clone(),
                    context_work_packet_id: req.context.work_packet_id.clone(),
                    context_task_board_id: req.context.task_board_id.clone(),
                    context_governance_mode: req.context.governance_mode.as_str().to_string(),
                    context_project_id: req.context.project_id.clone(),
                };
                let kind = match req.message_type {
                    RoleMailboxMessageType::AnnounceBack => MessageType::AnnounceBack,
                    RoleMailboxMessageType::Blocker => MessageType::Blocker,
                    _ => MessageType::Other,
                };
                let message = NewMessageRow {
                    message_id: message_uuid,
                    thread_id: thread_record(key),
                    message_type: kind.as_str().to_string(),
                    from_role: req.from_role.to_string(),
                    to_roles: req.to_roles.iter().map(|r| r.to_string()).collect(),
                    // This mailbox has no delivery steps, and the executor mailbox counts queued
                    // and delivered messages as waiting.
                    delivery_state: MessageDeliveryState::Acknowledged.as_str().to_string(),
                    body: MessageBody { gov_mailbox },
                    parent_message_id: req
                        .relates_to_message_id
                        .as_deref()
                        .and_then(|id| Uuid::parse_str(id).ok()),
                    created_at_utc: created_at,
                };

                // One transaction: a message is stored with its thread or not at all.
                let mut bindings = Object::new();
                bind(&mut bindings, "thread_row", thread_record(key));
                bind(&mut bindings, "new_thread", new_thread);
                bind(&mut bindings, "message_row", message_record(message_uuid));
                bind(&mut bindings, "message", message);
                self.storage
                    .role_mailbox_query(
                        "BEGIN TRANSACTION; \
                         IF $new_thread != NONE { CREATE $thread_row CONTENT $new_thread RETURN NONE; }; \
                         CREATE $message_row CONTENT $message RETURN NONE; \
                         COMMIT TRANSACTION;"
                            .to_string(),
                        bindings,
                    )
                    .await?;

                CreateMessageDbOutcome::Created {
                    body_ref,
                    body_sha256,
                }
            }
        };

        let (body_ref, body_sha256) = match outcome {
            CreateMessageDbOutcome::Existing { message_id } => {
                return self.load_message_by_id(&message_id).await;
            }
            CreateMessageDbOutcome::Created {
                body_ref,
                body_sha256,
            } => (body_ref, body_sha256),
        };

        self.emit_fr_message_created(
            &req.context,
            &thread_id,
            &message_id,
            &req.from_role,
            &req.to_roles,
            req.message_type,
            &body_ref,
            &body_sha256,
            &req.idempotency_key,
        )
        .await?;

        self.append_spec_session_log(
            &req.context,
            req.from_role.to_string(),
            "mailbox_message_created",
            bounded_single_line(
                &format!(
                    "mailbox_message_created {} thread={} message={}",
                    req.message_type.as_str(),
                    thread_id,
                    message_id
                ),
                256,
            ),
            self.collect_linked_artifacts(&body_ref, &req.attachments, &req.transcription_links),
        )
        .await?;

        if matches!(
            req.context.governance_mode,
            GovernanceMode::GovStandard | GovernanceMode::GovStrict
        ) {
            let _ = self
                .export_repo(&req.context, req.from_role.to_string())
                .await?;
        }

        Ok(RoleMailboxMessage {
            message_id,
            thread_id,
            created_at,
            from_role: req.from_role,
            to_roles: req.to_roles,
            message_type: req.message_type,
            body_ref,
            body_sha256,
            attachments: req.attachments,
            relates_to_message_id: req.relates_to_message_id,
            transcription_links: req
                .transcription_links
                .into_iter()
                .map(|mut link| {
                    link.note = redact_bounded_single_line(&self.redactor, &link.note);
                    link
                })
                .collect(),
            idempotency_key: req.idempotency_key,
        })
    }

    pub async fn add_transcription_link(
        &self,
        req: AddTranscriptionLinkRequest,
    ) -> Result<(), RoleMailboxError> {
        if !is_safe_id(&req.thread_id, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "thread_id must be a safe id".to_string(),
            ));
        }
        if !is_safe_id(&req.message_id, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "message_id must be a safe id".to_string(),
            ));
        }
        if !is_sha256_hex(&req.link.target_sha256) {
            return Err(RoleMailboxError::InvalidInput(
                "target_sha256 must be a 64-char lowercase hex sha256".to_string(),
            ));
        }

        let (context, actor) = {
            let _writing = WRITES.lock().await;
            let row = self
                .message_row(&req.message_id)
                .await?
                .filter(|row| row.gov.thread_id == req.thread_id)
                .ok_or_else(|| {
                    RoleMailboxError::InvalidInput("message not found".to_string())
                })?;

            let mode = parse_governance_mode(&row.gov.context_governance_mode)?;

            let mut links_value: Value = serde_json::from_str(&row.gov.transcription_links)?;
            let links_arr = links_value.as_array_mut().ok_or_else(|| {
                RoleMailboxError::InvalidInput("transcription_links must be array".to_string())
            })?;
            links_arr.push(json!(self.export_link_shape(&req.link)?));

            let mut bindings = Object::new();
            bind(&mut bindings, "message_row", message_record(row.message_id));
            bind(&mut bindings, "links", serde_json::to_string(&links_value)?);
            self.storage
                .role_mailbox_query(
                    "UPDATE $message_row SET body.gov_mailbox.transcription_links = $links \
                     RETURN NONE;"
                        .to_string(),
                    bindings,
                )
                .await?;

            (
                RoleMailboxContext {
                    spec_id: row.gov.context_spec_id,
                    work_packet_id: row.gov.context_work_packet_id,
                    task_board_id: row.gov.context_task_board_id,
                    governance_mode: mode,
                    project_id: row.gov.context_project_id,
                },
                row.from_role,
            )
        };

        self.emit_fr_transcribed(&req.thread_id, &req.message_id, &req.link)
            .await?;

        self.append_spec_session_log(
            &context,
            actor.clone(),
            "mailbox_transcribed",
            bounded_single_line(
                &format!(
                    "mailbox_transcribed kind={} thread={} message={}",
                    req.link.target_kind.as_str(),
                    req.thread_id,
                    req.message_id
                ),
                256,
            ),
            vec![req.link.target_ref.clone()],
        )
        .await?;

        if matches!(
            context.governance_mode,
            GovernanceMode::GovStandard | GovernanceMode::GovStrict
        ) {
            let _ = self.export_repo(&context, actor).await?;
        }

        Ok(())
    }

    pub async fn append_workflow_spec_session_log(
        &self,
        req: AppendWorkflowSpecSessionLogRequest,
    ) -> Result<SpecSessionLogEntry, RoleMailboxError> {
        if !req.event_type.starts_with("workflow_") {
            return Err(RoleMailboxError::InvalidInput(
                "workflow spec session log entries must use workflow_* event_type values"
                    .to_string(),
            ));
        }

        let runtime_paths = RuntimeGovernancePaths::from_workspace_root(self.root_dir.clone())
            .map_err(|e| {
                RoleMailboxError::InvalidInput(format!(
                    "failed to resolve runtime governance paths: {e}"
                ))
            })?;
        if req.task_board_id == runtime_paths.task_board_display() {
            return Err(RoleMailboxError::InvalidInput(
                "task_board_id must use the stable logical task-board id, not the runtime artifact display path"
                    .to_string(),
            ));
        }
        if !is_safe_token(&req.task_board_id, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "task_board_id must be a bounded safe token".to_string(),
            ));
        }

        let linked_paths = req
            .linked_artifacts
            .iter()
            .map(|artifact| artifact.path.clone())
            .collect::<Vec<_>>();
        let invalid_refs = runtime_paths.invalid_runtime_authority_refs(&linked_paths);
        if !invalid_refs.is_empty() {
            return Err(RoleMailboxError::InvalidInput(format!(
                "workflow linked_artifacts must stay within {}: {}",
                runtime_paths.governance_root_display(),
                invalid_refs.join(",")
            )));
        }

        self.insert_spec_session_log_entry(
            req.spec_id,
            req.task_board_id,
            req.work_packet_id,
            req.governance_mode,
            req.actor,
            req.event_type,
            req.summary,
            req.linked_artifacts,
        )
        .await
    }

    pub async fn query_workflow_spec_session_log(
        &self,
        req: QueryWorkflowSpecSessionLogRequest,
    ) -> Result<Vec<SpecSessionLogEntry>, RoleMailboxError> {
        if !is_safe_token(&req.spec_id, 256) {
            return Err(RoleMailboxError::InvalidInput(
                "spec_id must be a bounded safe token".to_string(),
            ));
        }
        if !is_safe_token(&req.task_board_id, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "task_board_id must be a bounded safe token".to_string(),
            ));
        }
        if let Some(work_packet_id) = req.work_packet_id.as_deref() {
            if !is_safe_token(work_packet_id, 128) {
                return Err(RoleMailboxError::InvalidInput(
                    "work_packet_id must be a bounded safe token".to_string(),
                ));
            }
        }

        let limit = req.limit.clamp(1, 512) as i64;
        let mut bindings = Object::new();
        bind(&mut bindings, "spec_id", req.spec_id);
        bind(&mut bindings, "task_board_id", req.task_board_id);
        bind(&mut bindings, "rows", limit);
        let mut condition = "spec_id = $spec_id AND task_board_id = $task_board_id".to_string();
        if let Some(work_packet_id) = req.work_packet_id {
            condition.push_str(" AND work_packet_id = $work_packet_id");
            bind(&mut bindings, "work_packet_id", work_packet_id);
        }
        let statement = format!(
            "SELECT {SPEC_LOG_COLUMNS} FROM {SPEC_LOG} WHERE {condition} \
             AND string::starts_with(event_type, 'workflow_') \
             ORDER BY timestamp ASC, entry_id ASC LIMIT $rows;"
        );
        self.rows::<SpecLogRow>(statement, bindings)
            .await?
            .into_iter()
            .map(spec_log_entry)
            .collect()
    }

    /// The number of spec session log entries of one event type, for tests.
    #[cfg(feature = "test-utils")]
    pub async fn spec_session_log_count(
        &self,
        event_type: &str,
    ) -> Result<usize, RoleMailboxError> {
        let mut bindings = Object::new();
        bind(&mut bindings, "event_type", event_type.to_string());
        Ok(self
            .rows::<String>(
                format!("SELECT VALUE entry_id FROM {SPEC_LOG} WHERE event_type = $event_type;"),
                bindings,
            )
            .await?
            .len())
    }

    async fn rows<T: SurrealValue>(
        &self,
        statement: String,
        bindings: Object,
    ) -> Result<Vec<T>, RoleMailboxError> {
        Ok(self
            .storage
            .role_mailbox_query(statement, bindings)
            .await?
            .take(0)?)
    }

    async fn first<T: SurrealValue>(
        &self,
        statement: String,
        bindings: Object,
    ) -> Result<Option<T>, RoleMailboxError> {
        Ok(self.rows(statement, bindings).await?.into_iter().next())
    }

    async fn message_row(
        &self,
        message_id: &str,
    ) -> Result<Option<StoredMessage>, RoleMailboxError> {
        let Ok(message_id) = Uuid::parse_str(message_id) else {
            return Ok(None);
        };
        let mut bindings = Object::new();
        bind(&mut bindings, "message_row", message_record(message_id));
        self.first(
            format!("SELECT {STORED_MESSAGE} FROM $message_row WHERE body.gov_mailbox != NONE;"),
            bindings,
        )
        .await
    }

    async fn load_message_by_id(
        &self,
        message_id: &str,
    ) -> Result<RoleMailboxMessage, RoleMailboxError> {
        let row = self
            .message_row(message_id)
            .await?
            .ok_or_else(|| RoleMailboxError::InvalidInput("message not found".to_string()))?;

        let gov = row.gov;
        let created_at = DateTime::parse_from_rfc3339(&gov.created_at)
            .map_err(|e| RoleMailboxError::InvalidInput(format!("invalid created_at: {e}")))?
            .with_timezone(&Utc);
        let from_role = RoleId::parse(&row.from_role)?;
        let to_roles = row
            .to_roles
            .iter()
            .map(|v| RoleId::parse(v))
            .collect::<Result<Vec<_>, _>>()?;
        let message_type = match gov.message_type.as_str() {
            "announce_back" => RoleMailboxMessageType::AnnounceBack,
            "clarification_request" => RoleMailboxMessageType::ClarificationRequest,
            "clarification_response" => RoleMailboxMessageType::ClarificationResponse,
            "scope_risk" => RoleMailboxMessageType::ScopeRisk,
            "scope_change_proposal" => RoleMailboxMessageType::ScopeChangeProposal,
            "scope_change_approval" => RoleMailboxMessageType::ScopeChangeApproval,
            "waiver_proposal" => RoleMailboxMessageType::WaiverProposal,
            "waiver_approval" => RoleMailboxMessageType::WaiverApproval,
            "validation_finding" => RoleMailboxMessageType::ValidationFinding,
            "handoff" => RoleMailboxMessageType::Handoff,
            "blocker" => RoleMailboxMessageType::Blocker,
            "tooling_request" => RoleMailboxMessageType::ToolingRequest,
            "tooling_result" => RoleMailboxMessageType::ToolingResult,
            "fyi" => RoleMailboxMessageType::FYI,
            other => {
                return Err(RoleMailboxError::InvalidInput(format!(
                    "stored message_type invalid: {other}"
                )))
            }
        };

        let body_ref = parse_artifact_handle_string(&gov.body_ref)?;
        let attachments = gov
            .attachments
            .iter()
            .map(|v| parse_artifact_handle_string(v))
            .collect::<Result<Vec<_>, _>>()?;

        let transcription_links: Vec<ExportTranscriptionLinkV1> = serde_json::from_str(&gov.transcription_links)?;
        let transcription_links = transcription_links
            .into_iter()
            .map(|link| {
                Ok(TranscriptionLink {
                    target_kind: parse_transcription_target_kind(&link.target_kind)?,
                    target_ref: parse_artifact_handle_string(&link.target_ref)?,
                    target_sha256: link.target_sha256,
                    note: link.note_redacted,
                })
            })
            .collect::<Result<Vec<_>, RoleMailboxError>>()?;

        Ok(RoleMailboxMessage {
            message_id: row.message_id.to_string(),
            thread_id: gov.thread_id,
            created_at,
            from_role,
            to_roles,
            message_type,
            body_ref,
            body_sha256: gov.body_sha256,
            attachments,
            relates_to_message_id: gov.relates_to_message_id,
            transcription_links,
            idempotency_key: gov.idempotency_key,
        })
    }

    /// The row of the thread to create, or nothing if the thread exists.
    async fn new_thread(
        &self,
        thread_id: &str,
        key: Uuid,
        req: &CreateRoleMailboxMessageRequest,
        created_at: DateTime<Utc>,
    ) -> Result<Option<(NewThreadRow, GovThread)>, RoleMailboxError> {
        let mut bindings = Object::new();
        bind(&mut bindings, "thread_row", thread_record(key));
        bind(&mut bindings, "thread_id", thread_id.to_string());
        let exists: Option<Uuid> = self
            .first(
                "SELECT VALUE thread_id FROM $thread_row;".to_string(),
                bindings.clone(),
            )
            .await?;
        if exists.is_some() {
            // A thread this mailbox did not open, such as one of the executor mailbox, is not its
            // to write into.
            let ours: Option<Uuid> = self
                .first(
                    "SELECT VALUE message_id FROM role_mailbox_message \
                     WHERE thread_id = $thread_row AND body.gov_mailbox.thread_id = $thread_id \
                     LIMIT 1;"
                        .to_string(),
                    bindings,
                )
                .await?;
            if ours.is_none() {
                return Err(RoleMailboxError::InvalidInput(
                    "thread_id names a thread this mailbox did not open".to_string(),
                ));
            }
            return Ok(None);
        }

        let subject = req.thread_subject.as_deref().ok_or_else(|| {
            RoleMailboxError::InvalidInput(
                "thread_subject required when creating a new thread".to_string(),
            )
        })?;

        let participants = match req.thread_participants.clone() {
            Some(value) => value,
            None => {
                let mut out = Vec::new();
                out.push(req.from_role.clone());
                out.extend(req.to_roles.clone());
                out
            }
        };

        if participants.is_empty() {
            return Err(RoleMailboxError::InvalidInput(
                "thread participants must be non-empty".to_string(),
            ));
        }
        ensure_advisory_not_solo(req.context.governance_mode, &participants)?;

        let subject_sha256 = sha256_hex_utf8(subject);
        let subject_redacted = redact_bounded_single_line(&self.redactor, subject);
        let thread = GovThread {
            created_at: format_rfc3339_seconds(created_at),
            participants: participants.iter().map(|r| r.to_string()).collect(),
            context_spec_id: req.context.spec_id.clone(),
            context_work_packet_id: req.context.work_packet_id.clone(),
            context_task_board_id: req.context.task_board_id.clone(),
            context_governance_mode: req.context.governance_mode.as_str().to_string(),
            context_project_id: req.context.project_id.clone(),
            subject_redacted: subject_redacted.clone(),
            subject_sha256,
        };
        let row = NewThreadRow {
            thread_id: key,
            title: subject_redacted,
            linked_record_kind: if req.context.work_packet_id.is_some() {
                "wp"
            } else {
                "freeform"
            }
            .to_string(),
            linked_record_id: req.context.work_packet_id.clone(),
            lifecycle_state: "open".to_string(),
            executor_kind_allowlist: Vec::new(),
            claim_mode: "open".to_string(),
            takeover_policy: "never".to_string(),
            response_authority_scope: "lease_holder".to_string(),
            created_at_utc: created_at,
            updated_at_utc: created_at,
        };
        Ok(Some((row, thread)))
    }

    /// The artifact of the body, written to disk. The same body is the same artifact: its path and
    /// its id follow from the hash of its bytes.
    fn ensure_body_artifact(
        &self,
        body_bytes: &[u8],
    ) -> Result<(ArtifactHandle, String), RoleMailboxError> {
        let body_sha256 = sha256_hex(body_bytes);
        let rel_path = format!("data/role_mailbox_bodies/{}.bin", body_sha256);
        let abs_path = self.root_dir.join(&rel_path);
        if let Some(parent) = abs_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !abs_path.exists() {
            fs::write(&abs_path, body_bytes)?;
        }
        Ok((
            ArtifactHandle::new(uuid_of(body_bytes), rel_path),
            body_sha256,
        ))
    }

    fn export_link_shape(
        &self,
        link: &TranscriptionLink,
    ) -> Result<ExportTranscriptionLinkV1, RoleMailboxError> {
        if !is_sha256_hex(&link.target_sha256) {
            return Err(RoleMailboxError::InvalidInput(
                "transcription target_sha256 must be a 64-char lowercase hex sha256".to_string(),
            ));
        }
        Ok(ExportTranscriptionLinkV1 {
            target_kind: link.target_kind.as_str().to_string(),
            target_ref: link.target_ref.canonical_id(),
            target_sha256: link.target_sha256.clone(),
            note_redacted: redact_bounded_single_line(&self.redactor, &link.note),
            note_sha256: sha256_hex_utf8(&link.note),
        })
    }

    fn collect_linked_artifacts(
        &self,
        body_ref: &ArtifactHandle,
        attachments: &[ArtifactHandle],
        transcription_links: &[TranscriptionLink],
    ) -> Vec<ArtifactHandle> {
        let mut out = Vec::new();
        out.push(body_ref.clone());
        out.extend(attachments.iter().cloned());
        out.extend(transcription_links.iter().map(|l| l.target_ref.clone()));
        out
    }

    async fn append_spec_session_log(
        &self,
        context: &RoleMailboxContext,
        actor: String,
        event_type: &str,
        summary: String,
        linked_artifacts: Vec<ArtifactHandle>,
    ) -> Result<(), RoleMailboxError> {
        let entry_id = Uuid::now_v7().to_string();
        let row = SpecLogRow {
            entry_id,
            spec_id: context
                .spec_id
                .clone()
                .unwrap_or_else(|| "UNKNOWN".to_string()),
            task_board_id: context
                .task_board_id
                .clone()
                .unwrap_or_else(|| self.default_task_board_id.clone()),
            work_packet_id: context.work_packet_id.clone(),
            event_type: event_type.to_string(),
            governance_mode: context.governance_mode.as_str().to_string(),
            actor,
            timestamp: format_rfc3339_seconds(now_utc_seconds()),
            summary,
            linked_artifacts: serde_json::to_string(&linked_artifacts)?,
        };

        self.store_spec_log_row(row).await
    }

    async fn store_spec_log_row(&self, row: SpecLogRow) -> Result<(), RoleMailboxError> {
        let mut bindings = Object::new();
        bind(&mut bindings, "entry_row", RecordId::new(SPEC_LOG, row.entry_id.clone()));
        bind(&mut bindings, "entry", row);
        self.storage
            .role_mailbox_query(
                "CREATE $entry_row CONTENT $entry RETURN NONE;".to_string(),
                bindings,
            )
            .await?;
        Ok(())
    }

    async fn insert_spec_session_log_entry(
        &self,
        spec_id: String,
        task_board_id: String,
        work_packet_id: Option<String>,
        governance_mode: GovernanceMode,
        actor: String,
        event_type: String,
        summary: String,
        linked_artifacts: Vec<ArtifactHandle>,
    ) -> Result<SpecSessionLogEntry, RoleMailboxError> {
        if !is_safe_token(&spec_id, 256) {
            return Err(RoleMailboxError::InvalidInput(
                "spec_id must be a bounded safe token".to_string(),
            ));
        }
        if !is_safe_token(&task_board_id, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "task_board_id must be a bounded safe token".to_string(),
            ));
        }
        if let Some(work_packet_id) = work_packet_id.as_deref() {
            if !is_safe_token(work_packet_id, 128) {
                return Err(RoleMailboxError::InvalidInput(
                    "work_packet_id must be a bounded safe token".to_string(),
                ));
            }
        }
        if !is_safe_token(&actor, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "actor must be a bounded safe token".to_string(),
            ));
        }
        if !is_safe_token(&event_type, 128) {
            return Err(RoleMailboxError::InvalidInput(
                "event_type must be a bounded safe token".to_string(),
            ));
        }

        let summary = bounded_single_line(&summary, 256);
        if summary.is_empty() {
            return Err(RoleMailboxError::InvalidInput(
                "summary must be non-empty".to_string(),
            ));
        }

        let entry = SpecSessionLogEntry {
            entry_id: Uuid::now_v7().to_string(),
            spec_id,
            task_board_id,
            work_packet_id,
            event_type,
            governance_mode,
            actor,
            timestamp: now_utc_seconds(),
            summary,
            linked_artifacts,
        };
        self.store_spec_log_row(SpecLogRow {
            entry_id: entry.entry_id.clone(),
            spec_id: entry.spec_id.clone(),
            task_board_id: entry.task_board_id.clone(),
            work_packet_id: entry.work_packet_id.clone(),
            event_type: entry.event_type.clone(),
            governance_mode: entry.governance_mode.as_str().to_string(),
            actor: entry.actor.clone(),
            timestamp: format_rfc3339_seconds(entry.timestamp),
            summary: entry.summary.clone(),
            linked_artifacts: serde_json::to_string(&entry.linked_artifacts)?,
        })
        .await?;

        Ok(entry)
    }

    async fn emit_fr_message_created(
        &self,
        context: &RoleMailboxContext,
        thread_id: &str,
        message_id: &str,
        from_role: &RoleId,
        to_roles: &[RoleId],
        message_type: RoleMailboxMessageType,
        body_ref: &ArtifactHandle,
        body_sha256: &str,
        idempotency_key: &str,
    ) -> Result<(), RoleMailboxError> {
        let actor = match from_role {
            RoleId::Operator => FlightRecorderActor::Human,
            _ => FlightRecorderActor::Agent,
        };

        let payload = json!({
            "type": "gov_mailbox_message_created",
            "spec_id": context.spec_id,
            "work_packet_id": context.work_packet_id,
            "governance_mode": context.governance_mode.as_str(),
            "thread_id": thread_id,
            "message_id": message_id,
            "from_role": from_role.to_string(),
            "to_roles": to_roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
            "message_type": message_type.as_str(),
            "body_ref": body_ref.canonical_id(),
            "body_sha256": body_sha256,
            "idempotency_key": idempotency_key,
        });

        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::GovMailboxMessageCreated,
            actor,
            Uuid::now_v7(),
            payload,
        )
        .with_actor_id(from_role.to_string());

        self.flight_recorder
            .record_event(event)
            .await
            .map_err(|e| RoleMailboxError::FlightRecorder(e.to_string()))
    }

    async fn emit_fr_transcribed(
        &self,
        thread_id: &str,
        message_id: &str,
        link: &TranscriptionLink,
    ) -> Result<(), RoleMailboxError> {
        let payload = json!({
            "type": "gov_mailbox_transcribed",
            "thread_id": thread_id,
            "message_id": message_id,
            "transcription_target_kind": link.target_kind.as_str(),
            "target_ref": link.target_ref.canonical_id(),
            "target_sha256": link.target_sha256,
        });

        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::GovMailboxTranscribed,
            FlightRecorderActor::Agent,
            Uuid::now_v7(),
            payload,
        )
        .with_actor_id("role_mailbox".to_string());

        self.flight_recorder
            .record_event(event)
            .await
            .map_err(|e| RoleMailboxError::FlightRecorder(e.to_string()))
    }

    pub async fn export_repo(
        &self,
        context: &RoleMailboxContext,
        actor: String,
    ) -> Result<RoleMailboxExportSummary, RoleMailboxError> {
        fs::create_dir_all(&self.export_dir)?;
        let runtime_paths = RuntimeGovernancePaths::from_workspace_root(self.root_dir.clone())
            .map_err(|e| {
                RoleMailboxError::InvalidInput(format!(
                    "failed to resolve runtime governance paths: {e}"
                ))
            })?;

        let (index_bytes, thread_files, thread_count, message_count, generated_at) = {
            let mut messages = {
                let _writing = WRITES.lock().await;
                self.rows::<StoredMessage>(
                    format!(
                        "SELECT {STORED_MESSAGE} FROM role_mailbox_message \
                         WHERE body.gov_mailbox != NONE;"
                    ),
                    Object::new(),
                )
                .await?
            };
            messages.sort_by(|a, b| {
                (&a.gov.created_at, a.message_id).cmp(&(&b.gov.created_at, b.message_id))
            });
            let mut threads: Vec<(String, GovThread)> = messages
                .iter()
                .filter_map(|row| {
                    row.gov
                        .thread
                        .clone()
                        .map(|thread| (row.gov.thread_id.clone(), thread))
                })
                .collect();
            threads.sort_by(|a, b| (&a.1.created_at, &a.0).cmp(&(&b.1.created_at, &b.0)));

            let mut threads_out: Vec<Value> = Vec::new();
            let mut thread_files_out: Vec<(String, Vec<u8>, u64)> = Vec::new();
            let mut max_ts = "1970-01-01T00:00:00Z".to_string();
            let mut total_messages: u64 = 0;
            let index_display = format!("{}index.json", self.export_root_display);
            let mailbox_profile_kind = ProjectProfileKind::Generic.as_str();

            for (thread_id, thread) in threads {
                let GovThread {
                    created_at,
                    participants,
                    context_spec_id,
                    context_work_packet_id,
                    context_task_board_id,
                    context_governance_mode,
                    context_project_id,
                    subject_redacted,
                    subject_sha256,
                } = thread;

                if !is_safe_id(&thread_id, 128) {
                    return Err(RoleMailboxError::InvalidInput(format!(
                        "thread_id not safe for export: {thread_id}"
                    )));
                }

                max_ts = max_ts.max(created_at.clone());

                let thread_file_rel = format!("threads/{}.jsonl", thread_id);

                let mut thread_bytes: Vec<u8> = Vec::new();
                let mut thread_message_count: u64 = 0;

                for msg_row in messages.iter().filter(|row| row.gov.thread_id == thread_id) {
                    let StoredMessage {
                        message_id,
                        from_role,
                        to_roles,
                        gov,
                    } = msg_row.clone();
                    let GovMessage {
                        created_at: msg_created_at,
                        message_type,
                        body_ref,
                        body_sha256,
                        attachments,
                        relates_to_message_id,
                        transcription_links,
                        idempotency_key,
                        ..
                    } = gov;
                    let message_id = message_id.to_string();

                    if !is_safe_id(&message_id, 128) {
                        return Err(RoleMailboxError::InvalidInput(format!(
                            "message_id not safe for export: {message_id}"
                        )));
                    }

                    max_ts = max_ts.max(msg_created_at.clone());

                    let transcription_links: Vec<ExportTranscriptionLinkV1> =
                        serde_json::from_str(&transcription_links)?;
                    let thread_display = format!("{}{}", self.export_root_display, thread_file_rel);
                    let mut evidence_refs = vec![thread_display, body_ref.clone()];
                    evidence_refs.extend(attachments.iter().cloned());
                    evidence_refs.extend(
                        transcription_links
                            .iter()
                            .map(|link| link.target_ref.clone()),
                    );

                    let line = json!({
                        "schema_id": "hsk.role_mailbox_thread_line@1",
                        "schema_version": ROLE_MAILBOX_EXPORT_SCHEMA_VERSION,
                        "record_id": message_id,
                        "record_kind": "role_mailbox_message",
                        "project_profile_kind": mailbox_profile_kind,
                        "profile_extension": Value::Null,
                        "mirror_state": "canonical_only",
                        "updated_at": msg_created_at,
                        "authority_refs": [index_display.as_str()],
                        "evidence_refs": evidence_refs,
                        "message_id": message_id,
                        "thread_id": thread_id,
                        "created_at": msg_created_at,
                        "from_role": from_role,
                        "to_roles": to_roles,
                        "message_type": message_type,
                        "body_ref": body_ref,
                        "body_sha256": body_sha256,
                        "attachments": attachments,
                        "relates_to_message_id": relates_to_message_id,
                        "transcription_links": transcription_links,
                        "idempotency_key": idempotency_key,
                    });
                    validate_runtime_mailbox_record(
                        StructuredCollaborationRecordFamily::RoleMailboxThreadLine,
                        &line,
                        &runtime_paths,
                    )?;

                    thread_bytes.extend(canonical_json_bytes(&line));
                    thread_message_count += 1;
                    total_messages += 1;
                }

                if thread_message_count == 0 {
                    thread_bytes = Vec::new();
                }

                thread_files_out.push((
                    thread_file_rel.clone(),
                    thread_bytes,
                    thread_message_count,
                ));

                threads_out.push(json!({
                    "thread_id": thread_id,
                    "created_at": created_at,
                    // Nothing closes a thread of this mailbox.
                    "closed_at": Value::Null,
                    "participants": participants,
                    "context": {
                        "spec_id": context_spec_id,
                        "work_packet_id": context_work_packet_id,
                        "task_board_id": context_task_board_id,
                        "governance_mode": context_governance_mode,
                        "project_id": context_project_id,
                    },
                    "subject_redacted": subject_redacted,
                    "subject_sha256": subject_sha256,
                    "message_count": thread_message_count,
                    "thread_file": thread_file_rel,
                }));
            }

            thread_files_out.sort_by(|a, b| a.0.cmp(&b.0));

            let thread_count = threads_out.len() as u64;
            let index_evidence_refs: Vec<String> = thread_files_out
                .iter()
                .map(|(rel_path, _, _)| format!("{}{}", self.export_root_display, rel_path))
                .collect();
            let index = json!({
                "schema_id": "hsk.role_mailbox_index@1",
                "schema_version": ROLE_MAILBOX_EXPORT_SCHEMA_VERSION,
                "record_id": "role_mailbox_index",
                "record_kind": "generic",
                "project_profile_kind": mailbox_profile_kind,
                "profile_extension": Value::Null,
                "mirror_state": "canonical_only",
                "updated_at": max_ts,
                "generated_at": max_ts,
                "authority_refs": [index_display.as_str()],
                "evidence_refs": index_evidence_refs,
                "threads": threads_out,
            });
            validate_runtime_mailbox_record(
                StructuredCollaborationRecordFamily::RoleMailboxIndex,
                &index,
                &runtime_paths,
            )?;
            let index_bytes = canonical_json_bytes(&index);

            Ok::<_, RoleMailboxError>((
                index_bytes,
                thread_files_out,
                thread_count,
                total_messages,
                max_ts,
            ))
        }?;

        // Write thread files first, then index+manifest for sync.
        let mut thread_manifest_entries: Vec<Value> = Vec::new();
        for (rel_path, bytes, msg_count) in &thread_files {
            let abs = self.export_dir.join(rel_path);
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&abs, bytes)?;
            thread_manifest_entries.push(json!({
                "path": rel_path,
                "sha256": sha256_hex(bytes),
                "message_count": msg_count,
            }));
        }

        keep_export_of_unknown_threads(&self.export_dir, &thread_files)?;
        let index_path = self.export_dir.join("index.json");
        fs::write(&index_path, &index_bytes)?;
        let index_sha256 = sha256_hex(&index_bytes);

        let manifest = json!({
            "schema_id": "hsk.role_mailbox_export_manifest@1",
            "schema_version": ROLE_MAILBOX_EXPORT_SCHEMA_VERSION,
            "record_id": "role_mailbox_export_manifest",
            "record_kind": "generic",
            "project_profile_kind": ProjectProfileKind::Generic.as_str(),
            "profile_extension": Value::Null,
            "mirror_state": "canonical_only",
            "updated_at": generated_at,
            "authority_refs": [
                "locus:role_mailbox"
            ],
            "evidence_refs": [],
            "export_root": self.export_root_display.as_str(),
            "generated_at": generated_at,
            "index_sha256": index_sha256,
            "thread_files": thread_manifest_entries,
        });
        let manifest_bytes = canonical_json_bytes(&manifest);
        let manifest_path = self.export_dir.join("export_manifest.json");
        fs::write(&manifest_path, &manifest_bytes)?;
        let export_manifest_sha256 = sha256_hex(&manifest_bytes);

        self.emit_fr_exported(&export_manifest_sha256, thread_count, message_count)
            .await?;
        self.append_spec_session_log(
            context,
            actor,
            "mailbox_exported",
            bounded_single_line(
                &format!(
                    "mailbox_exported threads={} messages={} manifest_sha256={}",
                    thread_count, message_count, export_manifest_sha256
                ),
                256,
            ),
            vec![ArtifactHandle::new(
                Uuid::now_v7(),
                self.export_manifest_ref_path(),
            )],
        )
        .await?;

        Ok(RoleMailboxExportSummary {
            export_manifest_sha256,
            thread_count,
            message_count,
        })
    }

    async fn emit_fr_exported(
        &self,
        export_manifest_sha256: &str,
        thread_count: u64,
        message_count: u64,
    ) -> Result<(), RoleMailboxError> {
        let payload = json!({
            "type": "gov_mailbox_exported",
            "export_root": self.export_root_display.as_str(),
            "export_manifest_sha256": export_manifest_sha256,
            "thread_count": thread_count,
            "message_count": message_count,
        });

        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::GovMailboxExported,
            FlightRecorderActor::Agent,
            Uuid::now_v7(),
            payload,
        )
        .with_actor_id("role_mailbox".to_string());

        self.flight_recorder
            .record_event(event)
            .await
            .map_err(|e| RoleMailboxError::FlightRecorder(e.to_string()))
    }

    fn export_manifest_ref_path(&self) -> String {
        format!(
            "{}/export_manifest.json",
            self.export_root_display.trim_end_matches('/')
        )
    }
}

/// Before an index is overwritten that names a thread the store does not have, such as a thread
/// from before the mailbox moved into SurrealDB, copies the index and its manifest aside.
/// `thread_files` are those of the new export. The thread files themselves are never removed.
fn keep_export_of_unknown_threads(
    export_dir: &std::path::Path,
    thread_files: &[(String, Vec<u8>, u64)],
) -> Result<(), RoleMailboxError> {
    let index = match fs::read(export_dir.join("index.json")) {
        Ok(index) => index,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let known = |thread: &Value| {
        thread["thread_file"]
            .as_str()
            .is_some_and(|file| thread_files.iter().any(|(path, _, _)| path == file))
    };
    let all_known = serde_json::from_slice::<Value>(&index)
        .ok()
        .and_then(|index| Some(index["threads"].as_array()?.iter().all(known)))
        .unwrap_or(false);
    if all_known {
        return Ok(());
    }
    let tag = sha256_hex(&index);
    let tag = &tag[..16];
    fs::write(export_dir.join(format!("index.kept-{tag}.json")), &index)?;
    match fs::read(export_dir.join("export_manifest.json")) {
        Ok(manifest) => fs::write(
            export_dir.join(format!("export_manifest.kept-{tag}.json")),
            manifest,
        )?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct RoleMailboxExportSummary {
    pub export_manifest_sha256: String,
    pub thread_count: u64,
    pub message_count: u64,
}

// ── MT-004 v02.181: Role Mailbox software-delivery overlay triage row ───────
//
// Per Master Spec v02.173 "Role Mailbox message contract, thread lifecycle,
// and authority boundary": replying to or rendering a mailbox thread MUST NOT
// silently mutate Work Packet, Micro-Task, Task Board, or canonical overlay
// state. The triage row below is the bounded ADVISORY surface that lets
// Role Mailbox readers route to the linked canonical claim/lease and
// queued-instruction overlay records by stable identifier; it carries no
// authority of its own. The row is built from the projection surface that
// already enforced canonical authority (DCC, Task Board, validators read the
// same surface), so the mailbox can never silently re-derive ownership or
// queued steering intent from chronology.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SoftwareDeliveryOverlayTriageRowV1 {
    pub work_packet_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_binding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_binding_state: Option<SoftwareDeliveryWorkflowBindingState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_lease_record_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_lease_record_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_instruction_record_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_instruction_record_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mailbox_thread_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closeout_badge: Option<SoftwareDeliveryCloseoutProjectionBadgeV1>,
}

/// Build an advisory mailbox triage row from a software-delivery projection
/// surface plus a runtime-backed closeout badge. Returns `None` when the
/// projection is not `SoftwareDelivery` or the badge is not advisory and
/// scoped to the same work packet. The row is a STABLE-ID PROJECTION ONLY:
/// the mailbox MUST NOT mutate the canonical claim/lease, queued-instruction,
/// validator-gate, or closeout-posture state from this surface; it surfaces
/// ids and canonical record refs so operators can navigate to authoritative
/// records.
pub fn build_software_delivery_overlay_triage_row(
    projection: &SoftwareDeliveryProjectionSurfaceV1,
    closeout_badge: SoftwareDeliveryCloseoutProjectionBadgeV1,
) -> Option<SoftwareDeliveryOverlayTriageRowV1> {
    build_software_delivery_overlay_triage_row_with_closeout_badge(projection, Some(closeout_badge))
}

fn build_software_delivery_overlay_triage_row_with_closeout_badge(
    projection: &SoftwareDeliveryProjectionSurfaceV1,
    closeout_badge: Option<SoftwareDeliveryCloseoutProjectionBadgeV1>,
) -> Option<SoftwareDeliveryOverlayTriageRowV1> {
    if projection.project_profile_kind != ProjectProfileKind::SoftwareDelivery {
        return None;
    }
    if let Some(badge) = closeout_badge.as_ref() {
        if !badge.advisory_only || badge.work_packet_id != projection.work_packet_id {
            return None;
        }
    }
    Some(SoftwareDeliveryOverlayTriageRowV1 {
        work_packet_id: projection.work_packet_id.clone(),
        workflow_run_id: projection.workflow_run_id.clone(),
        workflow_binding_id: projection.workflow_binding_id.clone(),
        workflow_binding_state: projection.workflow_binding_state,
        claim_lease_record_id: projection.claim_lease_record_id.clone(),
        claim_lease_record_ref: projection.claim_lease_record_ref.clone(),
        queued_instruction_record_ids: projection.queued_instruction_record_ids.clone(),
        queued_instruction_record_refs: projection.queued_instruction_record_refs.clone(),
        mailbox_thread_ids: projection.advisory_role_mailbox_thread_ids.clone(),
        closeout_badge,
    })
}

fn validate_runtime_mailbox_record(
    family: StructuredCollaborationRecordFamily,
    value: &Value,
    runtime_paths: &RuntimeGovernancePaths,
) -> Result<(), RoleMailboxError> {
    let mut validation = validate_structured_collaboration_record(family, value);
    let authority_refs = value
        .get("authority_refs")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let invalid_refs = runtime_paths.invalid_runtime_authority_refs(&authority_refs);
    if !invalid_refs.is_empty() {
        validation.push_issue(
            StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_refs.join(",")),
            "authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }

    if validation.ok {
        Ok(())
    } else {
        Err(RoleMailboxError::InvalidInput(
            serde_json::to_string(&validation).unwrap_or_else(|_| {
                "structured collaboration validation failed for role mailbox export".to_string()
            }),
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExportTranscriptionLinkV1 {
    target_kind: String,
    target_ref: String,
    target_sha256: String,
    note_redacted: String,
    note_sha256: String,
}

fn parse_transcription_target_kind(
    value: &str,
) -> Result<TranscriptionTargetKind, RoleMailboxError> {
    match value.trim() {
        "refinement" => Ok(TranscriptionTargetKind::Refinement),
        "task_packet" => Ok(TranscriptionTargetKind::TaskPacket),
        "task_board" => Ok(TranscriptionTargetKind::TaskBoard),
        "gate_state" => Ok(TranscriptionTargetKind::GateState),
        "signature_audit" => Ok(TranscriptionTargetKind::SignatureAudit),
        "waiver" => Ok(TranscriptionTargetKind::Waiver),
        "spec_artifact" => Ok(TranscriptionTargetKind::SpecArtifact),
        other => Err(RoleMailboxError::InvalidInput(format!(
            "invalid transcription_target_kind: {other}"
        ))),
    }
}

fn parse_governance_mode(value: &str) -> Result<GovernanceMode, RoleMailboxError> {
    match value {
        "gov_strict" => Ok(GovernanceMode::GovStrict),
        "gov_standard" => Ok(GovernanceMode::GovStandard),
        "gov_light" => Ok(GovernanceMode::GovLight),
        other => Err(RoleMailboxError::InvalidInput(format!(
            "stored governance_mode invalid: {other}"
        ))),
    }
}

fn spec_log_entry(row: SpecLogRow) -> Result<SpecSessionLogEntry, RoleMailboxError> {
    Ok(SpecSessionLogEntry {
        entry_id: row.entry_id,
        spec_id: row.spec_id,
        task_board_id: row.task_board_id,
        work_packet_id: row.work_packet_id,
        event_type: row.event_type,
        governance_mode: parse_governance_mode(&row.governance_mode)?,
        actor: row.actor,
        timestamp: parse_rfc3339_seconds(&row.timestamp)?,
        summary: row.summary,
        linked_artifacts: serde_json::from_str(&row.linked_artifacts)?,
    })
}

fn parse_rfc3339_seconds(value: &str) -> Result<DateTime<Utc>, RoleMailboxError> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|e| RoleMailboxError::InvalidInput(format!("invalid timestamp: {e}")))
}

fn parse_artifact_handle_string(value: &str) -> Result<ArtifactHandle, RoleMailboxError> {
    let trimmed = value.trim();
    let mut parts = trimmed.splitn(3, ':');
    let tag = parts.next().unwrap_or_default();
    let id_part = parts.next().unwrap_or_default();
    let path_part = parts.next().unwrap_or_default();

    if tag != "artifact" || id_part.is_empty() || path_part.is_empty() {
        return Err(RoleMailboxError::InvalidInput(
            "invalid artifact handle string".to_string(),
        ));
    }

    let artifact_id = Uuid::parse_str(id_part).map_err(|e| {
        RoleMailboxError::InvalidInput(format!("invalid artifact handle uuid: {e}"))
    })?;

    Ok(ArtifactHandle::new(artifact_id, path_part.to_string()))
}

fn canonical_json_bytes(value: &Value) -> Vec<u8> {
    let mut out = String::new();
    write_canonical_json_value(&mut out, value);
    out.push('\n');
    out.into_bytes()
}

fn write_canonical_json_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
        Value::Number(num) => out.push_str(&num.to_string()),
        Value::String(s) => write_canonical_json_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json_value(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json_string(out, key);
                out.push(':');
                if let Some(v) = map.get(*key) {
                    write_canonical_json_value(out, v);
                } else {
                    out.push_str("null");
                }
            }
            out.push('}');
        }
    }
}

fn write_canonical_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c if (c as u32) <= 0x7F => out.push(c),
            c if (c as u32) <= 0xFFFF => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => {
                let code = (c as u32) - 0x1_0000;
                let high = 0xD800 + ((code >> 10) & 0x3FF);
                let low = 0xDC00 + (code & 0x3FF);
                out.push_str(&format!("\\u{:04X}\\u{:04X}", high, low));
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_export_that_names_unknown_threads_is_copied_aside() {
        let dir = tempfile::tempdir().expect("temp dir");
        let index = br#"{"threads":[{"thread_file":"threads/earlier.jsonl"}]}"#;
        std::fs::write(dir.path().join("index.json"), index).expect("index");
        std::fs::write(dir.path().join("export_manifest.json"), b"{}").expect("manifest");
        let kept = |name: &str| {
            std::fs::read_dir(dir.path())
                .expect("list")
                .filter_map(Result::ok)
                .find(|entry| entry.file_name().to_string_lossy().starts_with(name))
                .map(|entry| std::fs::read(entry.path()).expect("read"))
        };

        let known = [("threads/earlier.jsonl".to_string(), Vec::new(), 0)];
        super::keep_export_of_unknown_threads(dir.path(), &known).expect("check");
        assert_eq!(kept("index.kept-"), None, "nothing is unknown");

        super::keep_export_of_unknown_threads(dir.path(), &[]).expect("keep");
        assert_eq!(kept("index.kept-"), Some(index.to_vec()));
        assert_eq!(kept("export_manifest.kept-"), Some(b"{}".to_vec()));
    }

    #[tokio::test]
    async fn the_mailbox_keeps_a_named_thread_and_writes_into_no_thread_it_did_not_open(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::role_mailbox_v1::{
            ClaimMode, LinkedRecordKind, ResponseAuthorityScope, RoleMailboxRepository,
            RoleMailboxThread, TakeoverPolicy,
        };

        let dir = tempfile::tempdir()?;
        let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await?);
        let storage = recorder.storage().clone();
        let mailbox =
            RoleMailbox::new_for_root(dir.path().to_path_buf(), storage.clone(), recorder)?;
        let request = |thread_id: &str, key: &str| CreateRoleMailboxMessageRequest {
            thread_id: Some(thread_id.to_string()),
            thread_subject: Some("Named thread".to_string()),
            thread_participants: Some(vec![RoleId::Operator, RoleId::Coder]),
            context: RoleMailboxContext {
                spec_id: Some("SPEC-1".to_string()),
                work_packet_id: Some("WP-1".to_string()),
                task_board_id: Some("task_board".to_string()),
                governance_mode: GovernanceMode::GovStandard,
                project_id: None,
            },
            from_role: RoleId::Operator,
            to_roles: vec![RoleId::Coder],
            message_type: RoleMailboxMessageType::FYI,
            body: "hello".to_string(),
            attachments: Vec::new(),
            relates_to_message_id: None,
            transcription_links: Vec::new(),
            idempotency_key: key.to_string(),
        };

        let first = mailbox.create_message(request("thread-alpha", "key-1")).await?;
        let again = mailbox.create_message(request("thread-alpha", "key-1")).await?;
        assert_eq!(again.message_id, first.message_id);
        assert_eq!(again.thread_id, "thread-alpha");
        assert_eq!(again.body_ref.artifact_id, first.body_ref.artifact_id);
        mailbox.create_message(request("thread-alpha", "key-2")).await?;
        mailbox
            .add_transcription_link(AddTranscriptionLinkRequest {
                thread_id: "thread-alpha".to_string(),
                message_id: first.message_id.clone(),
                link: TranscriptionLink {
                    target_kind: TranscriptionTargetKind::TaskPacket,
                    target_ref: ArtifactHandle::new(Uuid::now_v7(), "packet.md".to_string()),
                    target_sha256: "0".repeat(64),
                    note: "recorded".to_string(),
                },
            })
            .await?;

        let executor_thread = RoleMailboxThread::open(
            "executor thread".to_string(),
            LinkedRecordKind::Freeform,
            None,
            Vec::new(),
            ClaimMode::Open,
            TakeoverPolicy::Never,
            ResponseAuthorityScope::LeaseHolder,
        );
        let executor_thread_id = executor_thread.thread_id.as_uuid().to_string();
        RoleMailboxRepository::new(storage)
            .create_thread(executor_thread)
            .await?;
        let refused = mailbox
            .create_message(request(&executor_thread_id, "key-3"))
            .await
            .expect_err("a thread of the executor mailbox");
        assert!(refused.to_string().contains("did not open"));

        let lines = std::fs::read_to_string(mailbox.export_dir.join("threads/thread-alpha.jsonl"))?;
        assert_eq!(lines.lines().count(), 2);
        assert!(lines.contains("\"target_sha256\""));
        let index = std::fs::read_to_string(mailbox.export_dir.join("index.json"))?;
        assert!(!index.contains(&executor_thread_id));
        Ok(())
    }

    use super::*;
    use crate::flight_recorder::{surreal::SurrealFlightRecorder, FlightRecorder};

    #[tokio::test]
    async fn governance_workflow_mirror_spec_session_log_enforces_runtime_artifact_boundary(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let runtime_paths = RuntimeGovernancePaths::from_workspace_root(dir.path().to_path_buf())?;
        let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await?);
        let storage = recorder.storage().clone();
        let flight_recorder: Arc<dyn FlightRecorder> = recorder;
        let mailbox =
            RoleMailbox::new_for_root(dir.path().to_path_buf(), storage, flight_recorder)?;

        let err = mailbox
            .append_workflow_spec_session_log(AppendWorkflowSpecSessionLogRequest {
                spec_id: "SPEC-BOUNDARY-1".to_string(),
                task_board_id: runtime_paths.task_board_display(),
                work_packet_id: Some("WP-BOUNDARY-1".to_string()),
                governance_mode: GovernanceMode::GovStrict,
                actor: "workflow:governance_workflow_mirror_sync".to_string(),
                event_type: "workflow_gate_transition".to_string(),
                summary: "workflow boundary rejection".to_string(),
                linked_artifacts: vec![ArtifactHandle::new(
                    Uuid::now_v7(),
                    runtime_paths.validator_gate_display("WP-BOUNDARY-1"),
                )],
            })
            .await
            .expect_err(
                "runtime task-board display path must be rejected as logical task_board_id",
            );
        assert!(err
            .to_string()
            .contains("task_board_id must use the stable logical task-board id"));

        let err = mailbox
            .append_workflow_spec_session_log(AppendWorkflowSpecSessionLogRequest {
                spec_id: "SPEC-BOUNDARY-1".to_string(),
                task_board_id: "task_board".to_string(),
                work_packet_id: Some("WP-BOUNDARY-1".to_string()),
                governance_mode: GovernanceMode::GovStrict,
                actor: "workflow:governance_workflow_mirror_sync".to_string(),
                event_type: "workflow_gate_transition".to_string(),
                summary: "workflow boundary rejection".to_string(),
                linked_artifacts: vec![ArtifactHandle::new(
                    Uuid::now_v7(),
                    ".GOV/validator_gates/WP-BOUNDARY-1.json".to_string(),
                )],
            })
            .await
            .expect_err("repo-governance paths must be rejected");
        assert!(err
            .to_string()
            .contains("workflow linked_artifacts must stay within"));
        assert!(err.to_string().contains(".handshake/gov/"));

        let gate_ref = runtime_paths.validator_gate_display("WP-BOUNDARY-1");
        let activation_ref = runtime_paths.activation_traceability_display("WP-BOUNDARY-1");
        let entry = mailbox
            .append_workflow_spec_session_log(AppendWorkflowSpecSessionLogRequest {
                spec_id: "SPEC-BOUNDARY-1".to_string(),
                task_board_id: "task_board".to_string(),
                work_packet_id: Some("WP-BOUNDARY-1".to_string()),
                governance_mode: GovernanceMode::GovStrict,
                actor: "workflow:governance_workflow_mirror_sync".to_string(),
                event_type: "workflow_gate_transition".to_string(),
                summary: "workflow boundary accept".to_string(),
                linked_artifacts: vec![ArtifactHandle::new(Uuid::now_v7(), gate_ref.clone())],
            })
            .await?;
        assert_eq!(entry.linked_artifacts.len(), 1);
        assert_eq!(entry.linked_artifacts[0].path, gate_ref);

        mailbox
            .append_workflow_spec_session_log(AppendWorkflowSpecSessionLogRequest {
            spec_id: "SPEC-BOUNDARY-1".to_string(),
            task_board_id: "task_board".to_string(),
            work_packet_id: Some("WP-BOUNDARY-1".to_string()),
            governance_mode: GovernanceMode::GovStrict,
            actor: "workflow:governance_workflow_mirror_activation".to_string(),
            event_type: "workflow_stub_activation".to_string(),
            summary: "workflow activation accept".to_string(),
            linked_artifacts: vec![ArtifactHandle::new(Uuid::now_v7(), activation_ref.clone())],
        })
        .await?;

        let entries = mailbox
            .query_workflow_spec_session_log(QueryWorkflowSpecSessionLogRequest {
                spec_id: "SPEC-BOUNDARY-1".to_string(),
                task_board_id: "task_board".to_string(),
                work_packet_id: Some("WP-BOUNDARY-1".to_string()),
                limit: 16,
            })
            .await?;
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|entry| entry.task_board_id == "task_board"));
        let gate_entry = entries
            .iter()
            .find(|entry| entry.event_type == "workflow_gate_transition")
            .expect("gate entry should exist");
        assert_eq!(gate_entry.linked_artifacts[0].path, gate_ref);
        let activation_entry = entries
            .iter()
            .find(|entry| entry.event_type == "workflow_stub_activation")
            .expect("activation entry should exist");
        assert_eq!(activation_entry.linked_artifacts[0].path, activation_ref);

        Ok(())
    }
}
