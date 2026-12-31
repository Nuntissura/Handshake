use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use surrealdb::types::{RecordId, SurrealValue, Value as SurrealDataValue};
use thiserror::Error;
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{self, MissedTickBehavior},
};
use uuid::Uuid;

use crate::storage::surreal::{retry::retry_transaction_conflicts, SurrealStorage};

use super::{
    LedgerEvent, LedgerEventKind, ProcessEngineKind, ProcessLedgerError, ProcessLedgerStore,
    ProcessRuntimeOwner, ProcessStop, SurrealProcessLedgerStore,
};

pub use handshake_runtime_instance::{
    acquire_embedded_runtime_instance_lease, resolve_embedded_runtime_host_scope,
    resolve_embedded_runtime_host_scope_with_override, EmbeddedRuntimeInstanceDescriptor,
    EmbeddedRuntimeInstanceLease, EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID,
    EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL, HANDSHAKE_HOST_SCOPE_ID_ENV,
};
pub(crate) use handshake_runtime_instance::runtime_owner_loopback_lease_is_free;

/// Sentinel written into `stop_reason` when the claim finds the column empty.
///
/// It is also the marker the follow-up STOP upsert overwrites, and â€” together
/// with the bound claim timestamp â€” the precise guard the compensating
/// un-claim uses.
const RECLAIM_CLAIM_STOP_REASON: &str = "reclaim_claimed";
const RECLAIM_KILLED_STOP_REASON: &str = "reclaim_killed";
static RECLAIM_BOOT_OWNER_ID: OnceLock<Uuid> = OnceLock::new();

fn reclaim_boot_owner_id() -> Uuid {
    *RECLAIM_BOOT_OWNER_ID.get_or_init(Uuid::now_v7)
}

/// MT-008: atomically claim the active (un-stopped) rows for a session.
///
/// The retired server-database form was `SELECT ... FOR UPDATE` executed in a
/// transaction that was committed immediately, releasing the row locks *before*
/// the reclaim decision (sandbox kill + stop-event write) ran. Two concurrent
/// reclaims could therefore both read the same active rows and both act on
/// them, double-killing a process and writing duplicate STOP rows (or, under
/// interleaving, missing a row).
///
/// The exclusion must cover the rows being reclaimed for the *whole* reclaim
/// decision, so the read-modify-write is collapsed into ONE statement. SurrealDB
/// runs a single statement in its own transaction, so this `UPDATE ... WHERE
/// stopped_at = NONE ... RETURN BEFORE` is the direct equivalent of the
/// `UPDATE ... WHERE stopped_at IS NULL ... RETURNING` it replaces: it claims
/// each matching row by stamping `stopped_at`, and a concurrent reclaim's
/// identical statement then matches zero of those rows because `stopped_at` is
/// no longer `NONE`. Claiming and excluding happen in the same commit, so two
/// racing reclaims cannot both observe a row as active.
///
/// Two details are load-bearing:
///
/// * The claim timestamp is BOUND from the caller rather than produced by
///   `time::now()` server-side. Knowing the exact stamp we wrote is what lets
///   the compensating un-claim below target only rows this claim actually took:
///   if a real STOP landed in between it overwrote `stopped_at`, the guard no
///   longer matches, and the row is correctly left alone.
/// * `RETURN BEFORE` yields the pre-claim row. Every field the caller needs is
///   an identity field the UPDATE does not touch, so BEFORE and AFTER are
///   identical for them â€” but BEFORE additionally carries the original
///   `stop_reason`, which the compensation restores verbatim.
/// * The same UPDATE persists the exact prior terminal pair under a reserved
///   metadata key before replacing it. If the returned row is too malformed to
///   identify, compensation re-reads these per-record receipts; it never resets
///   a whole session to an invented `NONE/NONE` state.
///
/// The claim is durable the instant the statement commits; the kill outcome /
/// exit_code is refined afterward by the normal STOP upsert, which overwrites
/// the sentinel `stopped_at` with the real stop time. The owner suffix in
/// `stop_reason` is a process-boot token, not a time lease: every store handle in
/// one live process shares it, so a slow kill can never be stolen merely because
/// time elapsed. A restarted process has a different suffix and can immediately
/// recover the prior boot's abandoned sentinel.
pub const SURREAL_ACTIVE_RECLAIM_CLAIM_QUERY: &str = "UPDATE kernel_process_lifecycle SET \
     metadata.__handshake_internal_reclaim_durable_receipt_v1 = IF stop_reason = $killed_reason { \
         NONE \
     } ELSE { { \
         receipt_kind: 'handshake_reclaim_durable_receipt_v1', \
         previous_stopped_at: stopped_at, \
         previous_stop_reason: stop_reason \
     } }, \
     stopped_at = IF stop_reason = $killed_reason { stopped_at } ELSE { $claimed_at }, \
     stop_reason = IF stop_reason = $killed_reason { stop_reason } ELSE { $claim_reason } \
     WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE AND parent_session_id = $session_id AND ( \
         stopped_at = NONE OR ( \
             exit_code = NONE AND ( \
                 (string::starts_with(stop_reason, $claim_prefix) \
                  AND stop_reason != $claim_reason) \
                 OR string::starts_with(stop_reason, $killed_prefix) \
             ) \
         ) \
     ) RETURN BEFORE;";

/// Releases one row claimed by [`SURREAL_ACTIVE_RECLAIM_CLAIM_QUERY`].
///
/// `stopped_at = $claimed_at` is the whole safety of this statement: it matches
/// only a row still carrying the exact sentinel this claim wrote. A row whose
/// STOP has since landed has a different `stopped_at` and is skipped.
const SURREAL_ACTIVE_RECLAIM_RELEASE_QUERY: &str = "UPDATE kernel_process_lifecycle SET \
     stopped_at = $previous_stopped_at, stop_reason = $stop_reason, \
     metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE \
     WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE AND id = $record AND stopped_at = $claimed_at \
       AND stop_reason = $claim_reason RETURN AFTER;";

const SURREAL_ACTIVE_RECLAIM_OUTSTANDING_SESSION_QUERY: &str = "SELECT VALUE id FROM \
     kernel_process_lifecycle WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE AND parent_session_id = $session_id \
     AND stopped_at = $claimed_at AND stop_reason = $claim_reason;";

const SURREAL_ACTIVE_RECLAIM_DURABLE_RECEIPTS_QUERY: &str = "SELECT id, \
     metadata.__handshake_internal_reclaim_durable_receipt_v1.receipt_kind AS receipt_kind, \
     metadata.__handshake_internal_reclaim_durable_receipt_v1.previous_stopped_at AS previous_stopped_at, \
     metadata.__handshake_internal_reclaim_durable_receipt_v1.previous_stop_reason AS previous_stop_reason \
     FROM kernel_process_lifecycle WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE AND parent_session_id = $session_id \
     AND stopped_at = $claimed_at AND stop_reason = $claim_reason;";

const SURREAL_ACTIVE_RECLAIM_SAME_OWNER_QUERY: &str = "SELECT VALUE id FROM \
     kernel_process_lifecycle WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE AND parent_session_id = $session_id \
     AND exit_code = NONE AND stop_reason = $claim_reason;";

const SURREAL_ACTIVE_RECLAIM_ABANDON_QUERY: &str = "UPDATE kernel_process_lifecycle SET \
     stopped_at = $previous_stopped_at, stop_reason = $previous_stop_reason, \
     metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE \
     WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE AND id = $record AND stopped_at = $claimed_at \
        AND exit_code = NONE AND stop_reason = $claim_reason RETURN AFTER;";

const SURREAL_ACTIVE_RECLAIM_CANONICAL_READ_QUERY: &str = "SELECT stopped_at, stop_reason, \
     exit_code FROM ONLY $record WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE;";

const RECLAIM_RECEIPT_METADATA_KEY: &str = "__handshake_internal_reclaim_receipt_v1";
const RECLAIM_DURABLE_RECEIPT_METADATA_KEY: &str =
    "__handshake_internal_reclaim_durable_receipt_v1";
const RECLAIM_DURABLE_RECEIPT_KIND: &str = "handshake_reclaim_durable_receipt_v1";

const SURREAL_ACTIVE_RECLAIM_MARK_KILLED_QUERY: &str = "UPDATE kernel_process_lifecycle SET \
     stop_reason = $killed_reason \
     WHERE owner_account_id = NONE AND actor_principal_id = NONE AND authenticated_session_id = NONE AND access_space_id = NONE AND workspace_id = NONE AND owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE AND owner_lease_address = NONE AND owner_lease_port = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE AND reclaim_generation = NONE AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE AND reclaim_state = NONE AND event_ledger_event_id = NONE AND metadata.owner_account_id = NONE AND metadata.actor_principal_id = NONE AND metadata.authenticated_session_id = NONE AND metadata.access_space_id = NONE AND metadata.workspace_id = NONE AND metadata.runtime_instance_id = NONE AND metadata.runtime_host_scope_id = NONE AND metadata.runtime_instance_schema_id = NONE AND metadata.runtime_lease_protocol = NONE AND metadata.runtime_lease_address = NONE AND metadata.runtime_lease_port = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE AND metadata.reclaim_last_kill_operation = NONE AND process_uuid = $process_uuid AND stopped_at = $claimed_at \
       AND exit_code = NONE AND stop_reason = $claim_reason RETURN VALUE process_uuid;";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReclaimTrigger {
    Close,
    Failure,
    Stale,
    OperatorCancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimClaim {
    pub resource_scope: ReclaimResourceScope,
    pub claimant_uuid: Uuid,
    pub kill_operation_uuid: Uuid,
    pub generation: u64,
    pub claimed_at_unix_ms: i64,
    pub lease_expires_at_unix_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReclaimKillOperationStatus {
    NotStarted,
    InProgress,
    Succeeded,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimKillOperation {
    pub resource_scope: ReclaimResourceScope,
    pub process_uuid: Uuid,
    pub kill_operation_uuid: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "candidate", rename_all = "snake_case")]
pub enum ReclaimKillOperationCandidate {
    Operation {
        operation: ReclaimKillOperation,
    },
    Malformed {
        process_identity: String,
        kill_operation_identity: Option<String>,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimKillOperationSweep {
    pub operations: Vec<ReclaimKillOperationSweepEntry>,
    pub reclaim_report: Option<ReclaimReport>,
    pub reclaim_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimKillOperationSweepEntry {
    pub candidate: ReclaimKillOperationCandidate,
    pub outcome: ReclaimKillOperationSweepOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ReclaimKillOperationSweepOutcome {
    StateAdvanced {
        status: ReclaimKillOperationStatus,
    },
    StateOpen {
        status: ReclaimKillOperationStatus,
    },
    StatusQueryFailed {
        error: String,
    },
    StateTransitionFailed {
        status: ReclaimKillOperationStatus,
        error: String,
    },
    MalformedRecoveryRow {
        error: String,
    },
}

impl ReclaimKillOperationStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::InProgress => "in_progress",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

impl ReclaimTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Failure => "failure",
            Self::Stale => "stale",
            Self::OperatorCancel => "operator_cancel",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedReclaimableProcess {
    pub resource_scope: ReclaimResourceScope,
    pub process_uuid: Uuid,
    pub os_pid: Option<u32>,
    /// Nullable in the authority table (migration 0021) and genuinely absent for
    /// adapter-owned official-CLI probe children, so the reclaim view must not
    /// pretend every reclaimable row belongs to a coordinator session.
    pub parent_session_id: Option<String>,
    pub parent_process_id: Option<Uuid>,
    pub sandbox_adapter_id: Option<String>,
    pub sandbox_internal_id: Option<String>,
    pub engine_kind: ProcessEngineKind,
    pub started_at: DateTime<Utc>,
    pub model_artifact_sha256: Option<String>,
    pub work_profile_id: Option<String>,
    pub owner_role: String,
    pub owner_wp: Option<String>,
    pub role_id: Option<String>,
    pub wp_id: Option<String>,
    pub mt_id: Option<String>,
    pub runtime_owner: Option<ProcessRuntimeOwner>,
    pub sandbox_capabilities_snapshot: serde_json::Value,
    pub metadata_jsonb: serde_json::Value,
    pub reclaim_claim: ReclaimClaim,
    /// A prior claimant recorded the kill as proven. Recovery persists STOP from
    /// the durable row and kills again only when the owning adapter answers that
    /// the process still runs (`confirm_pending_stop`).
    pub kill_succeeded_pending_stop: bool,
}

impl ScopedReclaimableProcess {
    /// Whether the store recorded the kill of this claim together with a proven end. Rows of older
    /// builds do not say so.
    fn recorded_kill_proved_the_end(&self) -> bool {
        let operation = &self.metadata_jsonb["reclaim_last_kill_operation"];
        operation["end_proven"] == true
            && operation["kill_operation_uuid"]
                == serde_json::json!(self.reclaim_claim.kill_operation_uuid)
    }

    fn sync_reclaim_claim_metadata(&mut self) -> Result<(), ProcessLedgerError> {
        let claim = serde_json::to_value(&self.reclaim_claim).map_err(|error| {
            ProcessLedgerError::Store(format!(
                "failed to serialize reclaim claim for process_uuid {}: {error}",
                self.process_uuid
            ))
        })?;
        if let Some(metadata) = self.metadata_jsonb.as_object_mut() {
            metadata.insert("reclaim_claim".to_string(), claim);
            Ok(())
        } else {
            Err(ProcessLedgerError::Store(format!(
                "reclaim metadata for process_uuid {} is not a JSON object",
                self.process_uuid
            )))
        }
    }

    pub fn reclaim_stop(&self, exit_code: i32) -> ProcessStop {
        let mut metadata_jsonb = self.metadata_jsonb.clone();
        if let Some(metadata) = metadata_jsonb.as_object_mut() {
            metadata.insert(
                "reclaim_claim".to_owned(),
                serde_json::json!(self.reclaim_claim),
            );
            metadata.insert(
                "reclaim_pending_stop".to_string(),
                serde_json::json!({
                    "exit_code": exit_code,
                    "stop_reason": "reclaim",
                    "claimant_uuid": self.reclaim_claim.claimant_uuid,
                    "kill_operation_uuid": self.reclaim_claim.kill_operation_uuid,
                    "generation": self.reclaim_claim.generation,
                }),
            );
            metadata.insert(
                "reclaim_last_kill_operation".to_string(),
                serde_json::json!({
                    "kill_operation_uuid": self.reclaim_claim.kill_operation_uuid,
                    "status": "succeeded",
                }),
            );
        }
        ProcessStop {
            process_uuid: self.process_uuid,
            os_pid: self.os_pid,
            parent_session_id: self.parent_session_id.clone(),
            parent_process_id: self.parent_process_id,
            sandbox_adapter_id: self.sandbox_adapter_id.clone(),
            sandbox_internal_id: self.sandbox_internal_id.clone(),
            engine_kind: self.engine_kind,
            started_at: self.started_at,
            stopped_at: Utc::now(),
            exit_code: Some(exit_code),
            stop_reason: Some("reclaim".to_string()),
            model_artifact_sha256: self.model_artifact_sha256.clone(),
            work_profile_id: self.work_profile_id.clone(),
            owner_role: self.owner_role.clone(),
            owner_wp: self.owner_wp.clone(),
            role_id: self.role_id.clone(),
            wp_id: self.wp_id.clone(),
            mt_id: self.mt_id.clone(),
            runtime_owner: self.runtime_owner.clone(),
            sandbox_capabilities_snapshot: self.sandbox_capabilities_snapshot.clone(),
            metadata_jsonb,
            reclaim_claimed_at: None,
            reclaim_expected_reason: None,
            reclaim_expected_killed_reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimableProcess {
    pub process_uuid: Uuid,
    pub os_pid: Option<u32>,
    pub parent_session_id: String,
    pub parent_process_id: Option<Uuid>,
    pub sandbox_adapter_id: Option<String>,
    pub sandbox_internal_id: Option<String>,
    pub engine_kind: ProcessEngineKind,
    pub started_at: DateTime<Utc>,
    pub model_artifact_sha256: Option<String>,
    pub work_profile_id: Option<String>,
    pub owner_role: String,
    pub owner_wp: Option<String>,
    pub role_id: Option<String>,
    pub wp_id: Option<String>,
    pub mt_id: Option<String>,
    pub sandbox_capabilities_snapshot: serde_json::Value,
    pub metadata_jsonb: serde_json::Value,
    /// Exact timestamp written by the atomic reclaim claim. The terminal STOP
    /// must present this stamp before it may replace the durable sentinel.
    pub reclaim_claimed_at: DateTime<Utc>,
    /// Exact owner-qualified sentinel reason that must still be durable when
    /// the terminal reclaim STOP is applied.
    pub reclaim_expected_reason: String,
    /// Exact owner-qualified cleanup-completed sentinel that may replace the
    /// claim reason before terminalization.
    pub reclaim_expected_killed_reason: String,
    /// `true` when this claim re-acquired a durable post-cleanup marker from a
    /// prior attempt. The external cleanup must not be repeated; only the exact
    /// terminal STOP remains.
    pub reclaim_cleanup_completed: bool,
}

impl ReclaimableProcess {
    fn reclaim_receipt(&self) -> Result<ReclaimPriorState, ProcessLedgerError> {
        let receipt = self
            .metadata_jsonb
            .as_object()
            .and_then(|metadata| metadata.get(RECLAIM_RECEIPT_METADATA_KEY))
            .ok_or_else(|| {
                ProcessLedgerError::Store(format!(
                    "missing exact reclaim receipt for process {}",
                    self.process_uuid
                ))
            })?;
        serde_json::from_value(receipt.clone()).map_err(|error| {
            ProcessLedgerError::Store(format!(
                "invalid exact reclaim receipt for process {}: {error}",
                self.process_uuid
            ))
        })
    }

    fn metadata_without_reclaim_receipt(&self) -> serde_json::Value {
        let mut metadata = self.metadata_jsonb.clone();
        if let Some(object) = metadata.as_object_mut() {
            let is_our_receipt = object
                .get(RECLAIM_RECEIPT_METADATA_KEY)
                .and_then(|value| serde_json::from_value::<ReclaimPriorState>(value.clone()).ok())
                .is_some_and(|receipt| receipt.record_process_uuid == self.process_uuid);
            if is_our_receipt {
                object.remove(RECLAIM_RECEIPT_METADATA_KEY);
            }
        }
        metadata
    }

    pub fn reclaim_stop(&self, exit_code: i32) -> ProcessStop {
        ProcessStop {
            process_uuid: self.process_uuid,
            os_pid: self.os_pid,
            parent_session_id: Some(self.parent_session_id.clone()),
            parent_process_id: self.parent_process_id,
            sandbox_adapter_id: self.sandbox_adapter_id.clone(),
            sandbox_internal_id: self.sandbox_internal_id.clone(),
            engine_kind: self.engine_kind,
            started_at: self.started_at,
            stopped_at: Utc::now(),
            exit_code: Some(exit_code),
            stop_reason: Some("reclaim".to_string()),
            model_artifact_sha256: self.model_artifact_sha256.clone(),
            work_profile_id: self.work_profile_id.clone(),
            owner_role: self.owner_role.clone(),
            owner_wp: self.owner_wp.clone(),
            role_id: self.role_id.clone(),
            wp_id: self.wp_id.clone(),
            mt_id: self.mt_id.clone(),
            runtime_owner: None,
            sandbox_capabilities_snapshot: self.sandbox_capabilities_snapshot.clone(),
            metadata_jsonb: self.metadata_without_reclaim_receipt(),
            reclaim_claimed_at: Some(self.reclaim_claimed_at),
            reclaim_expected_reason: Some(self.reclaim_expected_reason.clone()),
            reclaim_expected_killed_reason: Some(self.reclaim_expected_killed_reason.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReclaimPriorState {
    record: RecordId,
    record_process_uuid: Uuid,
    previous_stopped_at: Option<DateTime<Utc>>,
    previous_stop_reason: Option<String>,
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct KillError {
    message: String,
    end_unproven: bool,
}

impl KillError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            end_unproven: false,
        }
    }

    /// The adapter answered, but it proved neither that the process runs nor that it ended. That
    /// is no failure of the query.
    pub fn unproven_end(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            end_unproven: true,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_unproven_end(&self) -> bool {
        self.end_unproven
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum KillOutcome {
    Killed,
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimedProcess {
    pub process_uuid: Uuid,
    pub engine_kind: ProcessEngineKind,
    pub sandbox_adapter_id: Option<String>,
    pub kill_result: KillOutcome,
    pub stop_event_kind: LedgerEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimReport {
    pub session_id: String,
    pub trigger: ReclaimTrigger,
    pub processes_reclaimed: Vec<ReclaimedProcess>,
    pub total_duration_ms: u128,
}

#[async_trait]
pub trait ScopedReclaimProcessStore: Send + Sync + 'static {
    async fn active_processes_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
    ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError>;

    async fn active_process_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        process_uuid: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError>;

    async fn active_owned_process(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        owner_runtime_instance_id: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError>;

    async fn active_foreign_owner_processes_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
    ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError>;

    async fn active_stale_owned_processes_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
    ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError>;

    async fn renew_reclaim_claim(
        &self,
        process: &ScopedReclaimableProcess,
        claim: &ReclaimClaim,
    ) -> Result<ReclaimClaim, ProcessLedgerError>;

    async fn mark_reclaim_kill_started(
        &self,
        process: &ScopedReclaimableProcess,
        claim: &ReclaimClaim,
    ) -> Result<(), ProcessLedgerError>;

    async fn mark_reclaim_kill_succeeded(
        &self,
        process: &ScopedReclaimableProcess,
        stop: &ProcessStop,
        claim: &ReclaimClaim,
    ) -> Result<(), ProcessLedgerError>;

    async fn release_reclaim_claim(
        &self,
        process: &ScopedReclaimableProcess,
        claim: &ReclaimClaim,
    ) -> Result<(), ProcessLedgerError>;

    async fn resolve_reclaim_kill_operation(
        &self,
        process: &ScopedReclaimableProcess,
        authorized_process_uuids: &[Uuid],
        excluded_owner_runtime_instance_id: Option<Uuid>,
        status: ReclaimKillOperationStatus,
    ) -> Result<(), ProcessLedgerError>;

    async fn in_progress_kill_operations_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
        limit: usize,
    ) -> Result<Vec<ReclaimKillOperationCandidate>, ProcessLedgerError>;

    async fn in_progress_kill_operations_for_stale_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
        limit: usize,
    ) -> Result<Vec<ReclaimKillOperationCandidate>, ProcessLedgerError>;

    async fn claimed_recovery_process_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError>;

    async fn claimed_recovery_process_for_stale_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError>;
    async fn resolve_recovery_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
        status: ReclaimKillOperationStatus,
    ) -> Result<(), ProcessLedgerError> {
        let process = self
            .claimed_recovery_process_for_session(
                resource_scope,
                session_id,
                excluded_owner_runtime_instance_id,
                authorized_process_uuids,
                process_uuid,
                kill_operation_uuid,
            )
            .await?
            .ok_or_else(|| {
                ProcessLedgerError::Store("canonical scoped recovery claim unavailable".to_owned())
            })?;
        self.resolve_reclaim_kill_operation(
            &process,
            authorized_process_uuids,
            Some(excluded_owner_runtime_instance_id),
            status,
        )
        .await
    }

    async fn resolve_recovery_for_stale_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
        status: ReclaimKillOperationStatus,
    ) -> Result<(), ProcessLedgerError> {
        let process = self
            .claimed_recovery_process_for_stale_owner(
                resource_scope,
                session_id,
                owner_runtime_instance_id,
                owner_host_scope_id,
                authorized_process_uuids,
                process_uuid,
                kill_operation_uuid,
            )
            .await?
            .ok_or_else(|| {
                ProcessLedgerError::Store(
                    "canonical stale-owner recovery claim unavailable".to_owned(),
                )
            })?;
        self.resolve_reclaim_kill_operation(&process, authorized_process_uuids, None, status)
            .await
    }
}

#[async_trait]
pub trait ReclaimProcessStore: Send + Sync + 'static {
    async fn active_processes_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<ReclaimableProcess>, ProcessLedgerError>;

    /// Durably records that external cleanup succeeded before terminal STOP.
    /// A later claim may then finish the ledger transition without repeating
    /// the external kill/cleanup side effect.
    async fn mark_cleanup_completed(
        &self,
        process: &ReclaimableProcess,
    ) -> Result<(), ProcessLedgerError>;

    /// Release claims whose external cleanup has not been durably recorded, so
    /// the same boot can retry instead of waiting for process restart.
    async fn abandon(&self, processes: &[ReclaimableProcess]) -> Result<(), ProcessLedgerError>;
}

pub trait SandboxKill: Send + Sync + 'static {
    fn kill(&self, process_uuid: Uuid) -> Result<(), KillError>;
}

#[async_trait]
pub trait ScopedSandboxKill: Send + Sync + 'static {
    /// Execute or coalesce one stable kill operation. Implementations must use
    /// `kill_operation_uuid` as their idempotency key across retries.
    async fn kill(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<(), KillError>;

    /// Query the adapter's authoritative idempotency record for crash recovery.
    async fn kill_operation_status(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<ReclaimKillOperationStatus, KillError>;
}

const RECLAIM_KILL_TIMEOUT: Duration = Duration::from_secs(30);

/// Production process killer for ledger rows whose owning adapter exposes an
/// OS process identity. The ledger's immutable executable hash and launch
/// process-generation identity are checked before termination, so a reused PID
/// cannot redirect stale reclaim to another process generation.
#[derive(Clone)]
pub struct ProductionSandboxKill {
    storage: SurrealStorage,
    sandbox_registry: Arc<crate::sandbox::SandboxAdapterRegistry>,
}

impl ProductionSandboxKill {
    pub fn new(storage: SurrealStorage, _runtime: tokio::runtime::Handle) -> Self {
        let adapter_id =
            crate::sandbox::AdapterId::new(crate::sandbox::HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID);
        let mut registry = crate::sandbox::SandboxAdapterRegistry::new(adapter_id);
        registry.register(Arc::new(
            crate::sandbox::HandshakeNativeSandboxAdapter::new(),
        ));
        Self::with_registry(storage, Arc::new(registry))
    }

    pub fn with_registry(
        storage: SurrealStorage,
        sandbox_registry: Arc<crate::sandbox::SandboxAdapterRegistry>,
    ) -> Self {
        Self {
            storage,
            sandbox_registry,
        }
    }

    async fn identity(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
    ) -> Result<ProductionKillIdentity, KillError> {
        tokio::time::timeout(
            RECLAIM_KILL_TIMEOUT,
            load_production_kill_identity(&self.storage, resource_scope, process_uuid),
        )
        .await
        .map_err(|_| {
            KillError::new(format!(
                "production reclaim identity lookup timed out for process {process_uuid}"
            ))
        })?
        .map_err(|error| KillError::new(error.to_string()))
    }

    async fn owning_adapter(
        &self,
        identity: &ProductionKillIdentity,
    ) -> Result<Arc<dyn crate::sandbox::SandboxAdapter>, KillError> {
        self.sandbox_registry
            .get_after_check(&identity.detached.handle.adapter_id)
            .await
            .ok_or_else(|| {
                KillError::new(format!(
                    "process {} owning sandbox adapter {} is not registered",
                    identity.detached.process_uuid, identity.detached.handle.adapter_id
                ))
            })
    }
}

#[derive(Debug, Clone)]
struct ProductionKillIdentity {
    stopped: bool,
    detached: crate::sandbox::DetachedProcessIdentity,
    kill_operation_uuid: Option<Uuid>,
}

#[derive(Debug, SurrealValue)]
struct ProductionKillIdentityBindings {
    record: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct ProductionKillIdentityRow {
    process_uuid: Uuid,
    os_pid: Option<i64>,
    started_at: DateTime<Utc>,
    stopped_at: Option<DateTime<Utc>>,
    sandbox_adapter_id: Option<String>,
    sandbox_internal_id: Option<String>,
    metadata: Value,
}

const LOAD_PRODUCTION_KILL_IDENTITY: &str = r#"
SELECT process_uuid, os_pid, started_at, stopped_at, sandbox_adapter_id,
    sandbox_internal_id, metadata
FROM ONLY $record
WHERE owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id;
"#;

async fn load_production_kill_identity(
    storage: &SurrealStorage,
    resource_scope: &ReclaimResourceScope,
    process_uuid: Uuid,
) -> Result<ProductionKillIdentity, ProcessLedgerError> {
    let bindings = ProductionKillIdentityBindings {
        record: RecordId::new(super::PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string()),
        owner_account_id: resource_scope.account_uuid.to_string(),
        actor_principal_id: resource_scope.actor_uuid.to_string(),
        authenticated_session_id: resource_scope.session_uuid.to_string(),
        access_space_id: resource_scope.access_space_uuid.to_string(),
        workspace_id: resource_scope.workspace_id.clone(),
    };
    let row = storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_first::<ProductionKillIdentityRow, _>(
                        LOAD_PRODUCTION_KILL_IDENTITY,
                        bindings,
                    )
                    .await
            })
        })
        .await
        .map_err(|error| ProcessLedgerError::Store(error.to_string()))?
        .ok_or_else(|| {
            ProcessLedgerError::Store(format!(
                "production reclaim identity missing in the exact ResourceScope for process {process_uuid}"
            ))
        })?;
    if row.process_uuid != process_uuid {
        return Err(ProcessLedgerError::Store(format!(
            "production reclaim identity returned the wrong process for {process_uuid}"
        )));
    }
    let metadata = row.metadata;
    let executable_sha256 = metadata
        .get("effective_executable_sha256")
        .or_else(|| metadata.get("executable_sha256"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let os_creation_time_100ns = metadata
        .get("os_creation_time_100ns")
        .and_then(Value::as_u64);
    let kill_operation_uuid = metadata
        .get("reclaim_last_kill_operation")
        .and_then(|value| value.get("kill_operation_uuid"))
        .and_then(Value::as_str)
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|error| {
            ProcessLedgerError::Store(format!(
                "invalid production reclaim operation identity: {error}"
            ))
        })?;
    let os_pid = row.os_pid.map(os_pid_to_u32).transpose()?;
    let adapter_id = row
        .sandbox_adapter_id
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ProcessLedgerError::Store(format!(
                "production reclaim identity for process {process_uuid} has no owning sandbox adapter"
            ))
        })?;
    let handle_id = metadata
        .get("sandbox_handle_id")
        .and_then(Value::as_str)
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|error| {
            ProcessLedgerError::Store(format!(
                "invalid production sandbox handle identity for process {process_uuid}: {error}"
            ))
        })?
        .unwrap_or(process_uuid);
    let sandbox_internal_id = row
        .sandbox_internal_id
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| process_uuid.to_string());
    Ok(ProductionKillIdentity {
        stopped: row.stopped_at.is_some(),
        detached: crate::sandbox::DetachedProcessIdentity {
            process_uuid,
            handle: crate::sandbox::ProcessHandle {
                id: handle_id,
                adapter_id: crate::sandbox::AdapterId::new(adapter_id),
                pid: os_pid,
                sandbox_internal_id,
                spawned_at_utc: row.started_at,
            },
            executable_sha256,
            os_creation_time_100ns,
        },
        kill_operation_uuid,
    })
}

#[async_trait]
impl ScopedSandboxKill for ProductionSandboxKill {
    async fn kill(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<(), KillError> {
        let identity = self.identity(resource_scope, process_uuid).await?;
        if identity.stopped {
            return Ok(());
        }
        if identity.kill_operation_uuid != Some(kill_operation_uuid) {
            return Err(KillError::new(format!(
                "process {process_uuid} kill operation does not match the durable reclaim fence"
            )));
        }
        let adapter = self.owning_adapter(&identity).await?;
        adapter
            .reclaim_detached(&identity.detached, crate::sandbox::Signal::Kill)
            .await
            .map_err(|error| KillError::new(error.to_string()))
    }

    async fn kill_operation_status(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<ReclaimKillOperationStatus, KillError> {
        let identity = self.identity(resource_scope, process_uuid).await?;
        if identity.stopped {
            return Ok(ReclaimKillOperationStatus::Succeeded);
        }
        if identity.kill_operation_uuid != Some(kill_operation_uuid) {
            return Ok(ReclaimKillOperationStatus::NotStarted);
        }
        let adapter = self.owning_adapter(&identity).await?;
        let status = tokio::time::timeout(
            Duration::from_secs(10),
            adapter.detached_status(&identity.detached),
        )
        .await
        .map_err(|_| {
            KillError::new(format!(
                "owning adapter status timed out for process {process_uuid}"
            ))
        })?
        .map_err(|error| KillError::new(error.to_string()))?;
        kill_operation_status_from(process_uuid, status)
    }
}

/// Only a proven end counts as a kill that succeeded. `Orphaned` proves nothing,
/// so it is an error of the query and the operation stays open.
fn kill_operation_status_from(
    process_uuid: Uuid,
    status: crate::sandbox::ProcessStatus,
) -> Result<ReclaimKillOperationStatus, KillError> {
    match status {
        crate::sandbox::ProcessStatus::Running => Ok(ReclaimKillOperationStatus::InProgress),
        crate::sandbox::ProcessStatus::Exited { .. }
        | crate::sandbox::ProcessStatus::Killed { .. }
        | crate::sandbox::ProcessStatus::Ended => Ok(ReclaimKillOperationStatus::Succeeded),
        crate::sandbox::ProcessStatus::FailedToStart { .. } => {
            Ok(ReclaimKillOperationStatus::Failed)
        }
        crate::sandbox::ProcessStatus::Orphaned => Err(KillError::unproven_end(format!(
            "owning adapter proved neither that process {process_uuid} runs nor that it ended"
        ))),
    }
}

#[async_trait]
pub trait ScopedReclaimStopReservation: Send + 'static {
    async fn persist(
        self: Box<Self>,
        stop: ProcessStop,
        timeout: Duration,
    ) -> Result<(), ProcessLedgerError>;
}

pub trait ScopedReclaimStopWriter: Send + Sync + 'static {
    fn reserve_reclaim_stop(
        &self,
    ) -> Result<Box<dyn ScopedReclaimStopReservation>, ProcessLedgerError>;
}

struct WriterScopedReclaimStopReservation {
    reserved: super::ReservedProcessStop,
}

#[async_trait]
impl ScopedReclaimStopReservation for WriterScopedReclaimStopReservation {
    async fn persist(
        self: Box<Self>,
        stop: ProcessStop,
        timeout: Duration,
    ) -> Result<(), ProcessLedgerError> {
        self.reserved
            .commit_with_durable_ack(stop)?
            .wait(timeout)
            .await
    }
}

impl ScopedReclaimStopWriter for super::ProcessLedgerWriter {
    fn reserve_reclaim_stop(
        &self,
    ) -> Result<Box<dyn ScopedReclaimStopReservation>, ProcessLedgerError> {
        Ok(Box::new(WriterScopedReclaimStopReservation {
            reserved: self.try_reserve_reclaim_stop()?,
        }))
    }
}

impl ScopedReclaimStopWriter for super::LedgerBatcher {
    fn reserve_reclaim_stop(
        &self,
    ) -> Result<Box<dyn ScopedReclaimStopReservation>, ProcessLedgerError> {
        Ok(Box::new(WriterScopedReclaimStopReservation {
            reserved: self.try_reserve_reclaim_stop()?,
        }))
    }
}

#[async_trait]
pub trait ReclaimStopWriter: Send + Sync + 'static {
    /// Persist the exact reclaim STOP before returning success. Queue acceptance
    /// is not sufficient because reclaim reports are durability receipts.
    async fn append_reclaim_stop(&self, stop: ProcessStop) -> Result<(), ProcessLedgerError>;
}

pub const RECLAIM_IN_PROGRESS_RECOVERY_LIMIT: usize = 64;
const RECLAIM_CLAIM_TTL: Duration = Duration::from_secs(30);
const RECLAIM_CLAIM_RENEW_INTERVAL: Duration = Duration::from_secs(10);
const RECLAIM_STOP_ACK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct ProcessKillFence {
    result: std::sync::Mutex<Option<Result<(), KillError>>>,
    completed: tokio::sync::Notify,
}

static PROCESS_KILL_FENCES: OnceLock<
    std::sync::Mutex<std::collections::HashMap<Uuid, Arc<ProcessKillFence>>>,
> = OnceLock::new();

fn acquire_process_kill_fence(process_uuid: Uuid) -> (Arc<ProcessKillFence>, bool) {
    let fences = PROCESS_KILL_FENCES.get_or_init(Default::default);
    let mut fences = match fences.lock() {
        Ok(fences) => fences,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(existing) = fences.get(&process_uuid) {
        return (Arc::clone(existing), false);
    }
    let fence = Arc::new(ProcessKillFence::default());
    fences.insert(process_uuid, Arc::clone(&fence));
    (fence, true)
}

fn clear_process_kill_fence(process_uuid: Uuid, completed: &Arc<ProcessKillFence>) {
    let Some(fences) = PROCESS_KILL_FENCES.get() else {
        return;
    };
    let mut fences = match fences.lock() {
        Ok(fences) => fences,
        Err(poisoned) => poisoned.into_inner(),
    };
    if fences
        .get(&process_uuid)
        .is_some_and(|current| Arc::ptr_eq(current, completed))
    {
        fences.remove(&process_uuid);
    }
}

fn clear_completed_process_kill_fence(process_uuid: Uuid) {
    let Some(fences) = PROCESS_KILL_FENCES.get() else {
        return;
    };
    let completed = {
        let fences = match fences.lock() {
            Ok(fences) => fences,
            Err(poisoned) => poisoned.into_inner(),
        };
        fences.get(&process_uuid).cloned()
    };
    let Some(completed) = completed else {
        return;
    };
    let is_complete = match completed.result.lock() {
        Ok(result) => result.is_some(),
        Err(poisoned) => poisoned.into_inner().is_some(),
    };
    if is_complete {
        clear_process_kill_fence(process_uuid, &completed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopedReclaimTrigger {
    Close,
    Failure,
    Restart,
    Stale,
    OperatorCancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ScopedKillOutcome {
    Killed,
    /// The kill completed, but store acknowledgement did not arrive within the
    /// bounded wait. The queued writer row remains retained for retry and the
    /// fenced durable row remains recoverable without another kill.
    KilledPendingStop {
        error: String,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedReclaimedProcess {
    pub process_uuid: Uuid,
    pub engine_kind: ProcessEngineKind,
    pub sandbox_adapter_id: Option<String>,
    pub kill_result: ScopedKillOutcome,
    pub stop_event_kind: Option<LedgerEventKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedReclaimReport {
    pub session_id: String,
    pub trigger: ScopedReclaimTrigger,
    pub processes_reclaimed: Vec<ScopedReclaimedProcess>,
    pub total_duration_ms: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedReclaimKillOperationSweep {
    pub operations: Vec<ReclaimKillOperationSweepEntry>,
    pub reclaim_report: Option<ScopedReclaimReport>,
    pub reclaim_error: Option<String>,
}

pub struct ScopedReclaim {
    store: Arc<dyn ScopedReclaimProcessStore>,
    sandbox_kill: Arc<dyn ScopedSandboxKill>,
    stop_writer: Arc<dyn ScopedReclaimStopWriter>,
    claim_renew_interval: Duration,
    kill_timeout: Duration,
    stop_ack_timeout: Duration,
}

#[derive(Clone, Copy)]
enum ScopedRecoveryContext<'a> {
    Restart {
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &'a [Uuid],
    },
    StaleOwner {
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &'a str,
        authorized_process_uuids: &'a [Uuid],
    },
}
impl<'a> ScopedRecoveryContext<'a> {
    fn authorized_process_uuids(self) -> &'a [Uuid] {
        match self {
            Self::Restart {
                authorized_process_uuids,
                ..
            }
            | Self::StaleOwner {
                authorized_process_uuids,
                ..
            } => authorized_process_uuids,
        }
    }
    fn excluded_owner_runtime_instance_id(self) -> Option<Uuid> {
        match self {
            Self::Restart {
                excluded_owner_runtime_instance_id,
                ..
            } => Some(excluded_owner_runtime_instance_id),
            Self::StaleOwner { .. } => None,
        }
    }
}

impl ScopedReclaim {
    pub fn new<S, K, W>(store: Arc<S>, sandbox_kill: Arc<K>, stop_writer: Arc<W>) -> Self
    where
        S: ScopedReclaimProcessStore,
        K: ScopedSandboxKill,
        W: ScopedReclaimStopWriter,
    {
        Self {
            store,
            sandbox_kill,
            stop_writer,
            claim_renew_interval: RECLAIM_CLAIM_RENEW_INTERVAL,
            kill_timeout: RECLAIM_KILL_TIMEOUT,
            stop_ack_timeout: RECLAIM_STOP_ACK_TIMEOUT,
        }
    }

    #[doc(hidden)]
    #[cfg(feature = "test-utils")]
    pub fn with_reclaim_timings_for_test(
        mut self,
        claim_renew_interval: Duration,
        stop_ack_timeout: Duration,
    ) -> Self {
        self.claim_renew_interval = claim_renew_interval;
        self.stop_ack_timeout = stop_ack_timeout;
        self
    }

    #[doc(hidden)]
    #[cfg(feature = "test-utils")]
    pub fn with_kill_timeout_for_test(mut self, kill_timeout: Duration) -> Self {
        self.kill_timeout = kill_timeout;
        self
    }

    pub async fn run(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        trigger: ScopedReclaimTrigger,
    ) -> Result<ScopedReclaimReport, ProcessLedgerError> {
        let started = std::time::Instant::now();
        let active = self
            .store
            .active_processes_for_session(resource_scope, session_id)
            .await?;
        self.run_claimed(session_id, trigger, started, active).await
    }

    pub async fn run_process(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        process_uuid: Uuid,
        trigger: ScopedReclaimTrigger,
    ) -> Result<ScopedReclaimReport, ProcessLedgerError> {
        let started = std::time::Instant::now();
        let active = self
            .store
            .active_process_for_session(resource_scope, session_id, process_uuid)
            .await?
            .into_iter()
            .collect();
        self.run_claimed(session_id, trigger, started, active).await
    }

    /// MT-019 F1/P-2: reap exactly one process this runtime instance owns,
    /// without needing a coordinator session id.
    ///
    /// This is the running-app reap path. It exists because the row class it
    /// targets — an adapter-owned official-CLI child left OPEN mid-run because
    /// its STOP could not be proven — carries no `parent_session_id`, so it is
    /// invisible to every session-keyed claim AND to `restart_sessions`, and was
    /// therefore not reaped until some later boot.
    ///
    /// `owner_runtime_instance_id` is enforced inside the claim statement, so
    /// this path structurally cannot reach another live instance's processes.
    pub async fn run_owned_process(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        owner_runtime_instance_id: Uuid,
        trigger: ScopedReclaimTrigger,
    ) -> Result<ScopedReclaimReport, ProcessLedgerError> {
        let started = std::time::Instant::now();
        let claimed = self
            .store
            .active_owned_process(resource_scope, process_uuid, owner_runtime_instance_id)
            .await?;
        let session_id = claimed
            .as_ref()
            .and_then(|process| process.parent_session_id.clone())
            .unwrap_or_else(|| format!("process-ledger://{process_uuid}"));
        let active = claimed.into_iter().collect();
        self.run_claimed(&session_id, trigger, started, active)
            .await
    }

    /// MT-019 P-4(c): Restart-triggered reclaim of one surfaced orphan session
    /// that structurally excludes rows owned by the calling instance.
    pub async fn run_restart_orphan_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
    ) -> Result<ScopedReclaimReport, ProcessLedgerError> {
        let started = std::time::Instant::now();
        let active = self
            .store
            .active_foreign_owner_processes_for_session(
                resource_scope,
                session_id,
                excluded_owner_runtime_instance_id,
                authorized_process_uuids,
            )
            .await?;
        self.run_claimed(session_id, ScopedReclaimTrigger::Restart, started, active)
            .await
    }

    /// ScopedReclaim a stale session without widening the source's runtime+host
    /// ownership decision to foreign rows that happen to share the session id.
    pub async fn run_stale_owned_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
    ) -> Result<ScopedReclaimReport, ProcessLedgerError> {
        let started = std::time::Instant::now();
        let active = self
            .store
            .active_stale_owned_processes_for_session(
                resource_scope,
                session_id,
                owner_runtime_instance_id,
                owner_host_scope_id,
                authorized_process_uuids,
            )
            .await?;
        self.run_claimed(session_id, ScopedReclaimTrigger::Stale, started, active)
            .await
    }

    async fn run_claimed(
        &self,
        session_id: &str,
        trigger: ScopedReclaimTrigger,
        started: std::time::Instant,
        active: Vec<ScopedReclaimableProcess>,
    ) -> Result<ScopedReclaimReport, ProcessLedgerError> {
        let mut reclaimed = Vec::with_capacity(active.len());
        let mut active = active.into_iter();

        while let Some(mut process) = active.next() {
            if process.resource_scope != process.reclaim_claim.resource_scope {
                self.release_unprocessed_claims_after_abort(
                    std::iter::once(&process).chain(active.as_slice().iter()),
                    "claim ResourceScope mismatch",
                )
                .await;
                return Err(ProcessLedgerError::Store(format!(
                    "reclaim claim for process {} escaped its exact ResourceScope",
                    process.process_uuid
                )));
            }
            let reservation = match self.stop_writer.reserve_reclaim_stop() {
                Ok(reservation) => reservation,
                Err(error) => {
                    self.release_unprocessed_claims_after_abort(
                        std::iter::once(&process).chain(active.as_slice().iter()),
                        "STOP reservation rejection",
                    )
                    .await;
                    return Err(error);
                }
            };

            let (kill_result, stop_event_kind) = if process.kill_succeeded_pending_stop {
                if let Err(error) = self.confirm_pending_stop(&mut process).await? {
                    // The row stays pending; the next pass asks the adapter again.
                    drop(reservation);
                    (
                        ScopedKillOutcome::Failed {
                            error: error.message().to_string(),
                        },
                        None,
                    )
                } else {
                    let stop = process.reclaim_stop(-1);
                    match reservation.persist(stop, self.stop_ack_timeout).await {
                        Ok(()) => {
                            clear_completed_process_kill_fence(process.process_uuid);
                            (ScopedKillOutcome::Killed, Some(LedgerEventKind::Stop))
                        }
                        Err(error) => (
                            ScopedKillOutcome::KilledPendingStop {
                                error: error.to_string(),
                            },
                            None,
                        ),
                    }
                }
            } else {
                if let Err(error) = self
                    .store
                    .mark_reclaim_kill_started(&process, &process.reclaim_claim)
                    .await
                {
                    drop(reservation);
                    self.release_unprocessed_claims_after_abort(
                        std::iter::once(&process).chain(active.as_slice().iter()),
                        "kill-start fence rejection",
                    )
                    .await;
                    return Err(error);
                }
                let (kill, renewal_error, renewed_claim, kill_fence) =
                    self.kill_with_claim_renewal(&process).await?;
                process.reclaim_claim = renewed_claim;
                process.sync_reclaim_claim_metadata()?;
                match kill {
                    Ok(()) => {
                        let stop = process.reclaim_stop(-1);
                        let pending_mark_error = self
                            .store
                            .mark_reclaim_kill_succeeded(&process, &stop, &process.reclaim_claim)
                            .await
                            .err();
                        let stop_persisted = reservation.persist(stop, self.stop_ack_timeout).await;
                        if renewal_error.is_none()
                            && pending_mark_error.is_none()
                            && stop_persisted.is_ok()
                        {
                            clear_process_kill_fence(process.process_uuid, &kill_fence);
                            (ScopedKillOutcome::Killed, Some(LedgerEventKind::Stop))
                        } else {
                            let mut errors = Vec::new();
                            if let Some(error) = renewal_error {
                                errors.push(format!("claim renewal failed: {error}"));
                            }
                            if let Some(error) = pending_mark_error {
                                errors.push(format!("pending-stop marker failed: {error}"));
                            }
                            if let Err(error) = stop_persisted {
                                errors.push(format!("STOP durability failed: {error}"));
                            } else {
                                errors.push(
                                    "STOP was durable but reclaim ownership continuity was not proven"
                                        .to_string(),
                                );
                            }
                            (
                                ScopedKillOutcome::KilledPendingStop {
                                    error: errors.join("; "),
                                },
                                None,
                            )
                        }
                    }
                    Err(error) => {
                        drop(reservation);
                        let release_result = self
                            .store
                            .release_reclaim_claim(&process, &process.reclaim_claim)
                            .await;
                        // The process-global fence only coalesces one live kill
                        // attempt. It must never retain a completed failure just
                        // because durable claim release also failed; otherwise
                        // a later durable retry replays the stale in-memory error
                        // without invoking the owning adapter again.
                        clear_process_kill_fence(process.process_uuid, &kill_fence);
                        release_result?;
                        (
                            ScopedKillOutcome::Failed {
                                error: error.message().to_string(),
                            },
                            None,
                        )
                    }
                }
            };
            reclaimed.push(ScopedReclaimedProcess {
                process_uuid: process.process_uuid,
                engine_kind: process.engine_kind,
                sandbox_adapter_id: process.sandbox_adapter_id,
                kill_result,
                stop_event_kind,
            });
        }

        Ok(ScopedReclaimReport {
            session_id: session_id.to_string(),
            trigger,
            processes_reclaimed: reclaimed,
            total_duration_ms: started.elapsed().as_millis(),
        })
    }

    /// Reconcile one original restart recovery operation without widening its
    /// excluded runtime owner or complete authorized process population.
    pub async fn reconcile_kill_operation_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<ReclaimKillOperationStatus, ProcessLedgerError> {
        self.reconcile_original_kill_operation(
            resource_scope,
            session_id,
            process_uuid,
            kill_operation_uuid,
            ScopedRecoveryContext::Restart {
                excluded_owner_runtime_instance_id,
                authorized_process_uuids,
            },
        )
        .await
    }

    /// Reconcile one original stale-owner operation under the same instance,
    /// host and complete authorized process population.
    pub async fn reconcile_kill_operation_for_stale_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<ReclaimKillOperationStatus, ProcessLedgerError> {
        self.reconcile_original_kill_operation(
            resource_scope,
            session_id,
            process_uuid,
            kill_operation_uuid,
            ScopedRecoveryContext::StaleOwner {
                owner_runtime_instance_id,
                owner_host_scope_id,
                authorized_process_uuids,
            },
        )
        .await
    }

    async fn reconcile_original_kill_operation(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
        context: ScopedRecoveryContext<'_>,
    ) -> Result<ReclaimKillOperationStatus, ProcessLedgerError> {
        let process = match context {
            ScopedRecoveryContext::Restart {
                excluded_owner_runtime_instance_id,
                authorized_process_uuids,
            } => {
                self.store
                    .claimed_recovery_process_for_session(
                        resource_scope,
                        session_id,
                        excluded_owner_runtime_instance_id,
                        authorized_process_uuids,
                        process_uuid,
                        kill_operation_uuid,
                    )
                    .await?
            }
            ScopedRecoveryContext::StaleOwner {
                owner_runtime_instance_id,
                owner_host_scope_id,
                authorized_process_uuids,
            } => {
                self.store
                    .claimed_recovery_process_for_stale_owner(
                        resource_scope,
                        session_id,
                        owner_runtime_instance_id,
                        owner_host_scope_id,
                        authorized_process_uuids,
                        process_uuid,
                        kill_operation_uuid,
                    )
                    .await?
            }
        }
        .ok_or_else(|| {
            ProcessLedgerError::Store("canonical scoped recovery claim unavailable".to_owned())
        })?;
        let status = tokio::time::timeout(Duration::from_secs(10),
            self.sandbox_kill.kill_operation_status(&process.resource_scope, process.process_uuid, process.reclaim_claim.kill_operation_uuid))
            .await.map_err(|_| ProcessLedgerError::Store("owning adapter recovery status deadline exceeded".to_owned()))?
            .map_err(|error| ProcessLedgerError::Store(format!("kill-operation status query failed for process {process_uuid} operation {kill_operation_uuid}: {error}")))?;
        if matches!(
            status,
            ReclaimKillOperationStatus::Succeeded
                | ReclaimKillOperationStatus::Failed
                | ReclaimKillOperationStatus::NotStarted
        ) {
            self.store
                .resolve_reclaim_kill_operation(
                    &process,
                    context.authorized_process_uuids(),
                    context.excluded_owner_runtime_instance_id(),
                    status,
                )
                .await?;
        }
        Ok(status)
    }

    pub async fn reconcile_in_progress_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
    ) -> Result<ScopedReclaimKillOperationSweep, ProcessLedgerError> {
        let recoverable = self
            .store
            .in_progress_kill_operations_for_session(
                resource_scope,
                session_id,
                excluded_owner_runtime_instance_id,
                authorized_process_uuids,
                RECLAIM_IN_PROGRESS_RECOVERY_LIMIT,
            )
            .await?;
        self.reconcile_in_progress_candidates(
            resource_scope,
            session_id,
            recoverable,
            ScopedRecoveryContext::Restart {
                excluded_owner_runtime_instance_id,
                authorized_process_uuids,
            },
        )
        .await
    }

    pub async fn reconcile_in_progress_for_stale_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
    ) -> Result<ScopedReclaimKillOperationSweep, ProcessLedgerError> {
        let recoverable = self
            .store
            .in_progress_kill_operations_for_stale_owner(
                resource_scope,
                session_id,
                owner_runtime_instance_id,
                owner_host_scope_id,
                authorized_process_uuids,
                RECLAIM_IN_PROGRESS_RECOVERY_LIMIT,
            )
            .await?;
        self.reconcile_in_progress_candidates(
            resource_scope,
            session_id,
            recoverable,
            ScopedRecoveryContext::StaleOwner {
                owner_runtime_instance_id,
                owner_host_scope_id,
                authorized_process_uuids,
            },
        )
        .await
    }

    async fn reconcile_in_progress_candidates(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        recoverable: Vec<ReclaimKillOperationCandidate>,
        context: ScopedRecoveryContext<'_>,
    ) -> Result<ScopedReclaimKillOperationSweep, ProcessLedgerError> {
        let mut operations = Vec::with_capacity(recoverable.len());
        let mut state_advanced = false;
        for candidate in recoverable {
            let operation = match candidate {
                ReclaimKillOperationCandidate::Operation { operation } => operation,
                ReclaimKillOperationCandidate::Malformed {
                    process_identity,
                    kill_operation_identity,
                    error,
                } => {
                    operations.push(ReclaimKillOperationSweepEntry {
                        candidate: ReclaimKillOperationCandidate::Malformed {
                            process_identity,
                            kill_operation_identity,
                            error: error.clone(),
                        },
                        outcome: ReclaimKillOperationSweepOutcome::MalformedRecoveryRow { error },
                    });
                    continue;
                }
            };
            if operation.resource_scope != *resource_scope {
                return Err(ProcessLedgerError::Store(format!(
                    "reclaim recovery operation for process {} escaped its exact ResourceScope",
                    operation.process_uuid
                )));
            }
            let acquired = match context {
                ScopedRecoveryContext::Restart {
                    excluded_owner_runtime_instance_id,
                    authorized_process_uuids,
                } => {
                    self.store
                        .claimed_recovery_process_for_session(
                            resource_scope,
                            session_id,
                            excluded_owner_runtime_instance_id,
                            authorized_process_uuids,
                            operation.process_uuid,
                            operation.kill_operation_uuid,
                        )
                        .await
                }
                ScopedRecoveryContext::StaleOwner {
                    owner_runtime_instance_id,
                    owner_host_scope_id,
                    authorized_process_uuids,
                } => {
                    self.store
                        .claimed_recovery_process_for_stale_owner(
                            resource_scope,
                            session_id,
                            owner_runtime_instance_id,
                            owner_host_scope_id,
                            authorized_process_uuids,
                            operation.process_uuid,
                            operation.kill_operation_uuid,
                        )
                        .await
                }
            };
            let process = match acquired {
                Ok(Some(process)) => process,
                missing_or_error => {
                    let error = match missing_or_error {
                        Ok(None) => "canonical scoped recovery claim unavailable".to_owned(),
                        Err(error) => error.to_string(),
                        Ok(Some(_)) => unreachable!(),
                    };
                    operations.push(ReclaimKillOperationSweepEntry {
                        candidate: ReclaimKillOperationCandidate::Operation { operation },
                        outcome: ReclaimKillOperationSweepOutcome::MalformedRecoveryRow { error },
                    });
                    continue;
                }
            };
            let status_result = tokio::time::timeout(
                Duration::from_secs(10),
                self.sandbox_kill.kill_operation_status(
                    &process.resource_scope,
                    process.process_uuid,
                    process.reclaim_claim.kill_operation_uuid,
                ),
            )
            .await;
            let status = match status_result.unwrap_or_else(|_| {
                Err(KillError::new(
                    "owning adapter recovery status deadline exceeded",
                ))
            }) {
                Ok(status) => status,
                Err(error) => {
                    operations.push(ReclaimKillOperationSweepEntry {
                        candidate: ReclaimKillOperationCandidate::Operation { operation },
                        outcome: ReclaimKillOperationSweepOutcome::StatusQueryFailed {
                            error: error.message().to_string(),
                        },
                    });
                    continue;
                }
            };
            if matches!(
                status,
                ReclaimKillOperationStatus::Succeeded
                    | ReclaimKillOperationStatus::Failed
                    | ReclaimKillOperationStatus::NotStarted
            ) {
                match self
                    .store
                    .resolve_reclaim_kill_operation(
                        &process,
                        context.authorized_process_uuids(),
                        context.excluded_owner_runtime_instance_id(),
                        status,
                    )
                    .await
                {
                    Ok(()) => {
                        state_advanced = true;
                        operations.push(ReclaimKillOperationSweepEntry {
                            candidate: ReclaimKillOperationCandidate::Operation { operation },
                            outcome: ReclaimKillOperationSweepOutcome::StateAdvanced { status },
                        });
                    }
                    Err(error) => operations.push(ReclaimKillOperationSweepEntry {
                        candidate: ReclaimKillOperationCandidate::Operation { operation },
                        outcome: ReclaimKillOperationSweepOutcome::StateTransitionFailed {
                            status,
                            error: error.to_string(),
                        },
                    }),
                }
            } else {
                operations.push(ReclaimKillOperationSweepEntry {
                    candidate: ReclaimKillOperationCandidate::Operation { operation },
                    outcome: ReclaimKillOperationSweepOutcome::StateOpen { status },
                });
            }
        }
        let (reclaim_report, reclaim_error) = if state_advanced {
            let reclaim_result = match context {
                ScopedRecoveryContext::Restart {
                    excluded_owner_runtime_instance_id,
                    authorized_process_uuids,
                } => {
                    self.run_restart_orphan_session(
                        resource_scope,
                        session_id,
                        excluded_owner_runtime_instance_id,
                        authorized_process_uuids,
                    )
                    .await
                }
                ScopedRecoveryContext::StaleOwner {
                    owner_runtime_instance_id,
                    owner_host_scope_id,
                    authorized_process_uuids,
                } => {
                    self.run_stale_owned_session(
                        resource_scope,
                        session_id,
                        owner_runtime_instance_id,
                        owner_host_scope_id,
                        authorized_process_uuids,
                    )
                    .await
                }
            };
            match reclaim_result {
                Ok(report) => (Some(report), None),
                Err(error) => (None, Some(error.to_string())),
            }
        } else {
            (None, None)
        };
        Ok(ScopedReclaimKillOperationSweep {
            operations,
            reclaim_report,
            reclaim_error,
        })
    }

    async fn release_unprocessed_claims_after_abort<'a>(
        &self,
        processes: impl Iterator<Item = &'a ScopedReclaimableProcess>,
        context: &'static str,
    ) {
        for process in processes {
            if process.kill_succeeded_pending_stop {
                continue;
            }
            if let Err(error) = self
                .store
                .release_reclaim_claim(process, &process.reclaim_claim)
                .await
            {
                tracing::error!(
                    process_uuid = %process.process_uuid,
                    error = %error,
                    context,
                    "failed to release an unprocessed reclaim claim after abort"
                );
            }
        }
    }

    /// Asks the owning adapter once more before the STOP of a row that is recorded
    /// as killed. Older builds recorded that also for an `Orphaned` answer, which
    /// proves nothing. Only a proven end confirms the row. A process that still runs,
    /// or whose state is no end (Podman reports `stopping` that way), is killed now,
    /// under the same kill operation; when that fails there is no STOP. Any other
    /// answer, also a new `Orphaned`, leaves the row pending for a later pass; the report
    /// of the run names the reason. When the query itself fails, the recorded kill stands only if
    /// it was stored with a proven end: an adapter may have forgotten a process that it really killed.
    /// Otherwise the row stays pending too.
    async fn confirm_pending_stop(
        &self,
        process: &mut ScopedReclaimableProcess,
    ) -> Result<Result<(), KillError>, ProcessLedgerError> {
        let process_uuid = process.process_uuid;
        let answer = tokio::time::timeout(
            Duration::from_secs(10),
            self.sandbox_kill.kill_operation_status(
                &process.resource_scope,
                process_uuid,
                process.reclaim_claim.kill_operation_uuid,
            ),
        )
        .await
        .unwrap_or_else(|_| {
            Err(KillError::new(
                "owning adapter status deadline exceeded before the pending STOP",
            ))
        });
        match answer {
            Ok(ReclaimKillOperationStatus::Succeeded) => return Ok(Ok(())),
            Ok(ReclaimKillOperationStatus::InProgress | ReclaimKillOperationStatus::Failed) => {}
            Ok(
                status @ (ReclaimKillOperationStatus::NotStarted
                | ReclaimKillOperationStatus::Unknown),
            ) => {
                return Ok(Err(KillError::new(format!(
                    "the owning adapter did not confirm the recorded kill: {status:?}"
                ))));
            }
            Err(error) if error.is_unproven_end() => return Ok(Err(error)),
            Err(error) if !process.recorded_kill_proved_the_end() => {
                return Ok(Err(KillError::new(format!(
                    "the end of the recorded kill is not proven and the owning adapter did not answer: {error}"
                ))));
            }
            Err(error) => {
                tracing::warn!(
                    process_uuid = %process_uuid,
                    error = %error,
                    "the end of a process recorded as killed was not confirmed again; its recorded STOP is written"
                );
                return Ok(Ok(()));
            }
        }
        // A completed fence would answer with the old result instead of killing.
        clear_completed_process_kill_fence(process_uuid);
        let (kill, renewal_error, renewed_claim, kill_fence) =
            self.kill_with_claim_renewal(process).await?;
        clear_process_kill_fence(process_uuid, &kill_fence);
        process.reclaim_claim = renewed_claim;
        process.sync_reclaim_claim_metadata()?;
        Ok(kill.and_then(|()| match renewal_error {
            Some(error) => Err(KillError::new(format!("claim renewal failed: {error}"))),
            None => Ok(()),
        }))
    }

    async fn kill_with_claim_renewal(
        &self,
        process: &ScopedReclaimableProcess,
    ) -> Result<
        (
            Result<(), KillError>,
            Option<ProcessLedgerError>,
            ReclaimClaim,
            Arc<ProcessKillFence>,
        ),
        ProcessLedgerError,
    > {
        let process_uuid = process.process_uuid;
        let (kill_fence, owns_kill) = acquire_process_kill_fence(process_uuid);
        let mut claim = process.reclaim_claim.clone();
        let mut renewal_process = process.clone();
        let mut renewal_error = None;
        let renew_every = if self.claim_renew_interval.is_zero() {
            Duration::from_millis(1)
        } else {
            self.claim_renew_interval.min(RECLAIM_CLAIM_TTL / 2)
        };
        let mut renewal = time::interval(renew_every);
        renewal.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // `interval` ticks immediately; the claim was just committed, so wait
        // one full interval before the first renewal.
        renewal.tick().await;
        let kill_timeout = if self.kill_timeout.is_zero() {
            Duration::from_millis(1)
        } else {
            self.kill_timeout
        };
        let kill_deadline = time::sleep(kill_timeout);
        tokio::pin!(kill_deadline);

        if owns_kill {
            let killer = Arc::clone(&self.sandbox_kill);
            let resource_scope = process.resource_scope.clone();
            let kill_operation_uuid = process.reclaim_claim.kill_operation_uuid;
            let mut kill_task = tokio::spawn(async move {
                killer
                    .kill(&resource_scope, process_uuid, kill_operation_uuid)
                    .await
            });
            loop {
                tokio::select! {
                    joined = &mut kill_task => {
                    let result = joined.unwrap_or_else(|error| {
                        Err(KillError::new(format!(
                            "reclaim kill task for process {process_uuid} failed to join: {error}"
                        )))
                    });
                    match kill_fence.result.lock() {
                        Ok(mut published) => *published = Some(result.clone()),
                        Err(poisoned) => *poisoned.into_inner() = Some(result.clone()),
                    }
                    kill_fence.completed.notify_waiters();
                    return Ok((result, renewal_error, claim, kill_fence));
                    }
                    _ = renewal.tick() => {
                        match self.store.renew_reclaim_claim(&renewal_process, &claim).await {
                            Ok(renewed) => {
                                claim = renewed;
                                renewal_process.reclaim_claim = claim.clone();
                                renewal_error = renewal_process.sync_reclaim_claim_metadata().err();
                            }
                            Err(error) => renewal_error = Some(error),
                        }
                    }
                    _ = &mut kill_deadline => {
                        kill_task.abort();
                        let _ = (&mut kill_task).await;
                        let result = Err(KillError::new(format!(
                            "reclaim kill operation for process {process_uuid} exceeded {}ms",
                            kill_timeout.as_millis()
                        )));
                        match kill_fence.result.lock() {
                            Ok(mut published) => *published = Some(result.clone()),
                            Err(poisoned) => *poisoned.into_inner() = Some(result.clone()),
                        }
                        kill_fence.completed.notify_waiters();
                        return Ok((result, renewal_error, claim, kill_fence));
                    }
                }
            }
        } else {
            loop {
                let completed = kill_fence.completed.notified();
                tokio::pin!(completed);
                if let Some(result) = match kill_fence.result.lock() {
                    Ok(result) => result.clone(),
                    Err(poisoned) => poisoned.into_inner().clone(),
                } {
                    return Ok((result, renewal_error, claim, Arc::clone(&kill_fence)));
                }
                tokio::select! {
                    _ = &mut completed => {}
                    _ = renewal.tick() => {
                        match self.store.renew_reclaim_claim(&renewal_process, &claim).await {
                            Ok(renewed) => {
                                claim = renewed;
                                renewal_process.reclaim_claim = claim.clone();
                                renewal_error = renewal_process.sync_reclaim_claim_metadata().err();
                            }
                            Err(error) => renewal_error = Some(error),
                        }
                    }
                    _ = &mut kill_deadline => {
                        return Ok((
                            Err(KillError::new(format!(
                                "coalesced reclaim wait for process {process_uuid} exceeded {}ms",
                                kill_timeout.as_millis()
                            ))),
                            renewal_error,
                            claim,
                            Arc::clone(&kill_fence),
                        ));
                    }
                }
            }
        }
    }
}

pub struct Reclaim {
    store: Arc<dyn ReclaimProcessStore>,
    sandbox_kill: Arc<dyn SandboxKill>,
    stop_writer: Arc<dyn ReclaimStopWriter>,
}

impl Reclaim {
    pub fn new<S, K, W>(store: Arc<S>, sandbox_kill: Arc<K>, stop_writer: Arc<W>) -> Self
    where
        S: ReclaimProcessStore,
        K: SandboxKill,
        W: ReclaimStopWriter,
    {
        Self {
            store,
            sandbox_kill,
            stop_writer,
        }
    }

    async fn release_after_failure(
        &self,
        claimed: &[ReclaimableProcess],
        cause: String,
    ) -> ProcessLedgerError {
        match self.store.abandon(claimed).await {
            Ok(()) => ProcessLedgerError::Store(cause),
            Err(release_error) => ProcessLedgerError::Store(format!(
                "{cause}; exact reclaim-claim release also failed: {release_error}"
            )),
        }
    }

    pub async fn run(
        &self,
        session_id: &str,
        trigger: ReclaimTrigger,
    ) -> Result<ReclaimReport, ProcessLedgerError> {
        let started = std::time::Instant::now();
        let active = self.store.active_processes_for_session(session_id).await?;
        let mut reclaimed = Vec::with_capacity(active.len());

        for (index, process) in active.iter().enumerate() {
            let kill_result = if process.reclaim_cleanup_completed {
                KillOutcome::Killed
            } else {
                match self.sandbox_kill.kill(process.process_uuid) {
                    Ok(()) => {
                        if let Err(error) = self.store.mark_cleanup_completed(process).await {
                            return Err(self
                                .release_after_failure(
                                    &active[index..],
                                    format!(
                                        "durable post-cleanup marker failed for process {}: {error}",
                                        process.process_uuid
                                    ),
                                )
                                .await);
                        }
                        KillOutcome::Killed
                    }
                    Err(error) => {
                        return Err(self
                            .release_after_failure(
                                &active[index..],
                                format!(
                                    "external reclaim cleanup failed for process {}: {}",
                                    process.process_uuid,
                                    error.message()
                                ),
                            )
                            .await);
                    }
                }
            };
            if let Err(error) = self
                .stop_writer
                .append_reclaim_stop(process.reclaim_stop(-1))
                .await
            {
                let release_from = if process.reclaim_cleanup_completed
                    || matches!(&kill_result, KillOutcome::Killed)
                {
                    index.saturating_add(1)
                } else {
                    index
                };
                return Err(self
                    .release_after_failure(
                        &active[release_from..],
                        format!(
                            "durable reclaim STOP failed for process {}: {error}",
                            process.process_uuid
                        ),
                    )
                    .await);
            }
            reclaimed.push(ReclaimedProcess {
                process_uuid: process.process_uuid,
                engine_kind: process.engine_kind,
                sandbox_adapter_id: process.sandbox_adapter_id.clone(),
                kill_result,
                stop_event_kind: LedgerEventKind::Stop,
            });
        }

        Ok(ReclaimReport {
            session_id: session_id.to_string(),
            trigger,
            processes_reclaimed: reclaimed,
            total_duration_ms: started.elapsed().as_millis(),
        })
    }
}

pub fn reclaim_handle<S, K, W>(store: Arc<S>, sandbox_kill: Arc<K>, stop_writer: Arc<W>) -> Reclaim
where
    S: ReclaimProcessStore,
    K: SandboxKill,
    W: ReclaimStopWriter,
{
    Reclaim::new(store, sandbox_kill, stop_writer)
}

#[async_trait]
impl ReclaimStopWriter for SurrealProcessLedgerStore {
    async fn append_reclaim_stop(&self, stop: ProcessStop) -> Result<(), ProcessLedgerError> {
        self.write_batch(vec![LedgerEvent::Stop(stop)]).await
    }
}

/// The projection the claim statement returns.
///
/// Field types mirror the `SCHEMAFULL` `kernel_process_lifecycle` definition, so
/// the conversions the retired server-database version had to perform by hand no longer
/// exist: `process_uuid`/`parent_process_id` arrive as native `uuid`, and the
/// two JSON columns arrive as `object FLEXIBLE` rather than text that had to be
/// re-parsed. Only `engine_kind` and `os_pid` still need a checked conversion,
/// and both are constrained by the schema (`engine_kind` is a literal union
/// matching [`ProcessEngineKind`] exactly; `os_pid` asserts `>= 0`).
#[derive(Debug, Clone, SurrealValue)]
struct ClaimedRow {
    process_uuid: Uuid,
    os_pid: Option<i64>,
    parent_session_id: Option<String>,
    parent_process_id: Option<Uuid>,
    sandbox_adapter_id: Option<String>,
    sandbox_internal_id: Option<String>,
    engine_kind: String,
    started_at: DateTime<Utc>,
    stopped_at: Option<DateTime<Utc>>,
    stop_reason: Option<String>,
    model_artifact_sha256: Option<String>,
    work_profile_id: Option<String>,
    owner_role: String,
    owner_wp: Option<String>,
    role_id: Option<String>,
    wp_id: Option<String>,
    mt_id: Option<String>,
    sandbox_capabilities_snapshot: Value,
    metadata: Value,
}

#[derive(Debug, Clone)]
struct ClaimReceipt {
    record: RecordId,
    previous_stopped_at: Option<DateTime<Utc>>,
    previous_stop_reason: Option<String>,
    raw_row: SurrealDataValue,
}

impl ClaimReceipt {
    fn from_raw(raw_row: SurrealDataValue) -> Result<Self, ProcessLedgerError> {
        let SurrealDataValue::Object(object) = &raw_row else {
            return Err(ProcessLedgerError::Store(
                "reclaim claim returned a non-object row".to_string(),
            ));
        };
        let record = object
            .get("id")
            .cloned()
            .ok_or_else(|| {
                ProcessLedgerError::Store(
                    "reclaim claim returned a row without its record id".to_string(),
                )
            })
            .and_then(|value| {
                RecordId::from_value(value).map_err(|error| {
                    ProcessLedgerError::Store(format!(
                        "reclaim claim returned an invalid record id: {error}"
                    ))
                })
            })?;
        let previous_stopped_at = Option::<DateTime<Utc>>::from_value(
            object
                .get("stopped_at")
                .cloned()
                .unwrap_or(SurrealDataValue::None),
        )
        .map_err(|error| {
            ProcessLedgerError::Store(format!(
                "reclaim claim returned an invalid prior stopped_at for {record:?}: {error}"
            ))
        })?;
        let previous_stop_reason = Option::<String>::from_value(
            object
                .get("stop_reason")
                .cloned()
                .unwrap_or(SurrealDataValue::None),
        )
        .map_err(|error| {
            ProcessLedgerError::Store(format!(
                "reclaim claim returned an invalid prior stop_reason for {record:?}: {error}"
            ))
        })?;
        Ok(Self {
            record,
            previous_stopped_at,
            previous_stop_reason,
            raw_row,
        })
    }

    fn decode(&self) -> Result<ClaimedRow, ProcessLedgerError> {
        ClaimedRow::from_value(self.raw_row.clone()).map_err(|error| {
            ProcessLedgerError::Store(format!(
                "reclaim claimed row {:?} failed typed decode: {error}",
                self.record
            ))
        })
    }
}

impl ClaimedRow {
    fn into_reclaimable(
        self,
        session_id: &str,
        reclaim_claimed_at: DateTime<Utc>,
        reclaim_expected_reason: String,
        reclaim_expected_killed_reason: String,
        record: RecordId,
    ) -> Result<ReclaimableProcess, ProcessLedgerError> {
        let reclaim_cleanup_completed = self.stop_reason.as_deref().is_some_and(|reason| {
            reason
                .strip_prefix(RECLAIM_KILLED_STOP_REASON)
                .is_some_and(|suffix| suffix.starts_with(':'))
        });
        let receipt = ReclaimPriorState {
            record,
            record_process_uuid: self.process_uuid,
            previous_stopped_at: self.stopped_at,
            previous_stop_reason: self.stop_reason.clone(),
        };
        let mut metadata = self.metadata;
        let metadata_object = metadata.as_object_mut().ok_or_else(|| {
            ProcessLedgerError::Store(format!(
                "reclaim metadata for process {} is not an object",
                self.process_uuid
            ))
        })?;
        if metadata_object.contains_key(RECLAIM_RECEIPT_METADATA_KEY) {
            return Err(ProcessLedgerError::Store(format!(
                "reclaim metadata for process {} uses reserved key {RECLAIM_RECEIPT_METADATA_KEY}",
                self.process_uuid
            )));
        }
        if let Some(durable_receipt) = metadata_object
            .get(RECLAIM_DURABLE_RECEIPT_METADATA_KEY)
            .cloned()
        {
            let receipt_kind = durable_receipt
                .as_object()
                .and_then(|receipt| receipt.get("receipt_kind"))
                .and_then(Value::as_str);
            if receipt_kind != Some(RECLAIM_DURABLE_RECEIPT_KIND) {
                return Err(ProcessLedgerError::Store(format!(
                    "reclaim metadata for process {} uses reserved key {RECLAIM_DURABLE_RECEIPT_METADATA_KEY}",
                    self.process_uuid
                )));
            }
            metadata_object.remove(RECLAIM_DURABLE_RECEIPT_METADATA_KEY);
        }
        metadata_object.insert(
            RECLAIM_RECEIPT_METADATA_KEY.to_owned(),
            serde_json::to_value(receipt).map_err(|error| {
                ProcessLedgerError::Store(format!(
                    "failed to retain exact reclaim receipt for process {}: {error}",
                    self.process_uuid
                ))
            })?,
        );
        Ok(ReclaimableProcess {
            process_uuid: self.process_uuid,
            os_pid: self.os_pid.map(os_pid_to_u32).transpose()?,
            // The claim's `WHERE parent_session_id = $session_id` makes this
            // provably equal to `session_id`; the fallback only covers the
            // schema's `option<string>` typing, it is not a guess.
            parent_session_id: self
                .parent_session_id
                .unwrap_or_else(|| session_id.to_owned()),
            parent_process_id: self.parent_process_id,
            sandbox_adapter_id: self.sandbox_adapter_id,
            sandbox_internal_id: self.sandbox_internal_id,
            engine_kind: ProcessEngineKind::try_from(self.engine_kind.as_str())
                .map_err(ProcessLedgerError::Store)?,
            started_at: self.started_at,
            model_artifact_sha256: self.model_artifact_sha256,
            work_profile_id: self.work_profile_id,
            owner_role: self.owner_role,
            owner_wp: self.owner_wp,
            role_id: self.role_id,
            wp_id: self.wp_id,
            mt_id: self.mt_id,
            sandbox_capabilities_snapshot: self.sandbox_capabilities_snapshot,
            metadata_jsonb: metadata,
            reclaim_claimed_at,
            reclaim_expected_reason,
            reclaim_expected_killed_reason,
            reclaim_cleanup_completed,
        })
    }
}

#[derive(Clone, SurrealValue)]
struct ClaimBindings {
    session_id: String,
    claimed_at: DateTime<Utc>,
    claim_prefix: String,
    killed_prefix: String,
    claim_reason: String,
    killed_reason: String,
}

#[derive(Clone, SurrealValue)]
struct ReleaseBindings {
    record: RecordId,
    claimed_at: DateTime<Utc>,
    previous_stopped_at: Option<DateTime<Utc>>,
    stop_reason: Option<String>,
    claim_reason: String,
}

#[derive(Clone, SurrealValue)]
struct ReleaseSessionBindings {
    session_id: String,
    claimed_at: DateTime<Utc>,
    claim_reason: String,
}

#[derive(Debug, Clone, SurrealValue)]
struct DurableClaimReceiptRow {
    id: RecordId,
    receipt_kind: String,
    previous_stopped_at: Option<DateTime<Utc>>,
    previous_stop_reason: Option<String>,
}

#[derive(Clone, SurrealValue)]
struct AbandonBindings {
    record: RecordId,
    claimed_at: DateTime<Utc>,
    claim_reason: String,
    previous_stopped_at: Option<DateTime<Utc>>,
    previous_stop_reason: Option<String>,
}

#[derive(Clone, SurrealValue)]
struct CanonicalReadBindings {
    record: RecordId,
}

#[derive(Debug, SurrealValue)]
struct CanonicalReclaimState {
    stopped_at: Option<DateTime<Utc>>,
    stop_reason: Option<String>,
    exit_code: Option<i64>,
}

#[derive(SurrealValue)]
struct MarkKilledBindings {
    process_uuid: Uuid,
    claimed_at: DateTime<Utc>,
    claim_reason: String,
    killed_reason: String,
}

#[async_trait]
impl ReclaimProcessStore for SurrealProcessLedgerStore {
    async fn active_processes_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<ReclaimableProcess>, ProcessLedgerError> {
        self.active_processes_for_session_at_with_owner(
            session_id,
            Utc::now(),
            reclaim_boot_owner_id(),
        )
        .await
    }

    async fn mark_cleanup_completed(
        &self,
        process: &ReclaimableProcess,
    ) -> Result<(), ProcessLedgerError> {
        self.mark_reclaim_cleanup_completed(process).await
    }

    async fn abandon(&self, processes: &[ReclaimableProcess]) -> Result<(), ProcessLedgerError> {
        self.abandon_reclaim_claims(processes).await
    }
}

/// Unfinished rows of every scope, because the restart pass of the process runtime looks at every scope too. A row whose
/// clean-up is recorded needs no adapter any more.
const UNFINISHED_ROW_OF_ANOTHER_ADAPTER: &str = "RETURN array::len((SELECT VALUE id FROM \
     kernel_process_lifecycle WHERE sandbox_adapter_id != NONE AND sandbox_adapter_id NOT IN $adapter_ids \
     AND (stopped_at = NONE OR (exit_code = NONE AND stop_reason != NONE \
         AND string::starts_with(stop_reason, $claim_prefix))) LIMIT 1)) > 0;";

#[derive(SurrealValue)]
struct UnfinishedRowBindings {
    adapter_ids: Vec<String>,
    claim_prefix: String,
}

impl SurrealProcessLedgerStore {
    /// Whether a process is recorded as unfinished whose sandbox adapter is none of `adapter_ids`.
    pub(crate) async fn has_unfinished_process_outside(
        &self,
        adapter_ids: &[&str],
    ) -> Result<bool, ProcessLedgerError> {
        let bindings = UnfinishedRowBindings {
            adapter_ids: adapter_ids.iter().map(|id| (*id).to_owned()).collect(),
            claim_prefix: RECLAIM_CLAIM_STOP_REASON.to_owned(),
        };
        self.storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_first::<bool, _>(UNFINISHED_ROW_OF_ANOTHER_ADAPTER, bindings)
                        .await
                })
            })
            .await
            .map_err(ProcessLedgerError::from)?
            .ok_or_else(|| {
                ProcessLedgerError::Store("the search for unfinished processes gave no answer".to_owned())
            })
    }

    /// Atomically claims active rows and re-acquires only a sentinel owned by a
    /// different process boot. Explicit time and owner inputs make close/reopen
    /// and concurrent-owner proofs deterministic without sleeping.
    pub(crate) async fn active_processes_for_session_at_with_owner(
        &self,
        session_id: &str,
        claimed_at: DateTime<Utc>,
        owner_id: Uuid,
    ) -> Result<Vec<ReclaimableProcess>, ProcessLedgerError> {
        self.active_processes_for_session_at_with_owner_inner(
            session_id, claimed_at, owner_id, None,
        )
        .await
    }

    #[cfg(feature = "surreal-test-support")]
    pub(crate) async fn active_processes_for_session_with_raw_receipt_failure(
        &self,
        session_id: &str,
        claimed_at: DateTime<Utc>,
        owner_id: Uuid,
        corrupt_process_uuid: Uuid,
    ) -> Result<Vec<ReclaimableProcess>, ProcessLedgerError> {
        self.active_processes_for_session_at_with_owner_inner(
            session_id,
            claimed_at,
            owner_id,
            Some(corrupt_process_uuid),
        )
        .await
    }

    async fn active_processes_for_session_at_with_owner_inner(
        &self,
        session_id: &str,
        claimed_at: DateTime<Utc>,
        owner_id: Uuid,
        corrupt_raw_receipt_for: Option<Uuid>,
    ) -> Result<Vec<ReclaimableProcess>, ProcessLedgerError> {
        // MT-008: the claim (exclusion + stopped_at mutation) is atomic inside
        // the single UPDATE ... RETURN BEFORE statement.
        let bindings = ClaimBindings {
            session_id: session_id.to_owned(),
            claimed_at,
            claim_prefix: format!("{RECLAIM_CLAIM_STOP_REASON}:"),
            killed_prefix: format!("{RECLAIM_KILLED_STOP_REASON}:"),
            claim_reason: format!("{RECLAIM_CLAIM_STOP_REASON}:{owner_id}"),
            killed_reason: format!("{RECLAIM_KILLED_STOP_REASON}:{owner_id}"),
        };
        // A commit conflict wrote nothing, so the bounded shared retry re-runs the same
        // claim on fresh state; rows another claimant now holds no longer match.
        let storage = self.storage();
        let mut raw_rows: Vec<SurrealDataValue> = retry_transaction_conflicts(
            storage,
            format!("reclaim-claim:{session_id}"),
            || {
                let attempt_bindings = bindings.clone();
                async move {
                    storage
                        .with_data_operation(move |database| {
                            Box::pin(async move {
                                database
                                    .query_values::<SurrealDataValue, _>(
                                        SURREAL_ACTIVE_RECLAIM_CLAIM_QUERY,
                                        attempt_bindings,
                                    )
                                    .await
                            })
                        })
                        .await
                }
            },
        )
        .await
        .map_err(ProcessLedgerError::from)?;

        #[cfg(feature = "surreal-test-support")]
        if let Some(process_uuid) = corrupt_raw_receipt_for {
            let raw_row = raw_rows
                .iter_mut()
                .find(|raw_row| {
                    let SurrealDataValue::Object(object) = raw_row else {
                        return false;
                    };
                    object
                        .get("process_uuid")
                        .cloned()
                        .and_then(|value| Uuid::from_value(value).ok())
                        == Some(process_uuid)
                })
                .ok_or_else(|| {
                    ProcessLedgerError::Store(format!(
                        "raw receipt failure injection target {process_uuid} was not claimed"
                    ))
                })?;
            *raw_row = SurrealDataValue::None;
        }
        #[cfg(not(feature = "surreal-test-support"))]
        let _ = corrupt_raw_receipt_for;

        // The retired server-database version mapped rows inside the claiming transaction so
        // that a mapping failure rolled the claim back and left the rows
        // reclaimable. The seam commits the claim before Rust sees the rows, so
        // that intent is preserved by an explicit compensating release rather
        // than by a rollback. A crash after the claim commit is recovered by
        // the different-process-boot branch in the same atomic claim query.
        // The release is precise (see its exact current-claim guard), and for a
        // re-acquired row it restores the prior sentinel rather than falsely
        // making that row active again.
        let receipts = match raw_rows
            .into_iter()
            .map(ClaimReceipt::from_raw)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(receipts) => receipts,
            Err(error) => {
                let release = self
                    .release_session_claim_from_durable_receipts(session_id, claimed_at, owner_id)
                    .await;
                return match release {
                    Ok(()) => Err(error),
                    Err(release_error) => Err(ProcessLedgerError::Store(format!(
                        "{error}; exact durable-receipt compensation also failed: {release_error}"
                    ))),
                };
            }
        };
        let same_owner: Vec<RecordId> = match self
            .storage()
            .with_data_operation({
                let bindings = bindings.clone();
                move |database| {
                    Box::pin(async move {
                        database
                            .query_values(SURREAL_ACTIVE_RECLAIM_SAME_OWNER_QUERY, bindings)
                            .await
                    })
                }
            })
            .await
        {
            Ok(rows) => rows,
            Err(read_error) => {
                let release = self.release_claim(&receipts, claimed_at, owner_id).await;
                return match release {
                    Ok(()) => Err(ProcessLedgerError::Store(format!(
                        "same-owner reclaim convergence read failed: {read_error}"
                    ))),
                    Err(release_error) => Err(ProcessLedgerError::Store(format!(
                        "same-owner reclaim convergence read failed: {read_error}; claim compensation failed: {release_error}"
                    ))),
                };
            }
        };
        let stale_same_owner = same_owner
            .into_iter()
            .filter(|record| !receipts.iter().any(|receipt| receipt.record == *record))
            .collect::<Vec<_>>();
        if !stale_same_owner.is_empty() {
            let error = ProcessLedgerError::Store(format!(
                "same-boot reclaim claims have not converged: {stale_same_owner:?}"
            ));
            return match self.release_claim(&receipts, claimed_at, owner_id).await {
                Ok(()) => Err(error),
                Err(release_error) => Err(ProcessLedgerError::Store(format!(
                    "{error}; current claim compensation failed: {release_error}"
                ))),
            };
        }
        let decoded = receipts
            .iter()
            .map(|receipt| {
                let effective_claimed_at = if receipt.previous_stop_reason.as_deref()
                    == Some(bindings.killed_reason.as_str())
                {
                    receipt.previous_stopped_at.ok_or_else(|| {
                        ProcessLedgerError::Store(format!(
                            "same-boot cleanup marker {:?} has no stopped_at guard",
                            receipt.record
                        ))
                    })?
                } else {
                    claimed_at
                };
                receipt.decode().and_then(|row| {
                    row.into_reclaimable(
                        session_id,
                        effective_claimed_at,
                        bindings.claim_reason.clone(),
                        bindings.killed_reason.clone(),
                        receipt.record.clone(),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>();
        match decoded {
            Ok(reclaimable) => Ok(reclaimable),
            Err(error) => {
                // The atomic statement claimed every returned row before any
                // Rust decoding began. A failure in any row must therefore
                // compensate the complete statement result, including rows
                // decoded before the malformed row.
                match self.release_claim(&receipts, claimed_at, owner_id).await {
                    Ok(()) => Err(error),
                    Err(release_error) => Err(ProcessLedgerError::Store(format!(
                        "{error}; claim compensation failed: {release_error}"
                    ))),
                }
            }
        }
    }

    async fn canonical_reclaim_state(
        &self,
        record: RecordId,
    ) -> Result<Option<CanonicalReclaimState>, ProcessLedgerError> {
        let bindings = CanonicalReadBindings {
            record: record.clone(),
        };
        let rows: Vec<CanonicalReclaimState> = self
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(SURREAL_ACTIVE_RECLAIM_CANONICAL_READ_QUERY, bindings)
                        .await
                })
            })
            .await
            .map_err(ProcessLedgerError::from)?;
        match rows.len() {
            0 => Ok(None),
            1 => Ok(rows.into_iter().next()),
            count => Err(ProcessLedgerError::Store(format!(
                "canonical reclaim read returned {count} rows for {record:?}"
            ))),
        }
    }

    async fn verify_reclaim_release_converged(
        &self,
        record: RecordId,
        previous_stopped_at: Option<DateTime<Utc>>,
        previous_stop_reason: Option<&str>,
        current_claim_reason: &str,
    ) -> Result<(), ProcessLedgerError> {
        let Some(state) = self.canonical_reclaim_state(record.clone()).await? else {
            return Err(ProcessLedgerError::Store(format!(
                "canonical reclaim row {record:?} is missing"
            )));
        };
        if state.stopped_at == previous_stopped_at
            && state.stop_reason.as_deref() == previous_stop_reason
        {
            return Ok(());
        }
        // A current-boot sentinel is never convergence. In particular, it must
        // not make the next same-boot recovery's excluded claim look like a
        // successful zero-row recovery.
        if state.stop_reason.as_deref() == Some(current_claim_reason) {
            return Err(ProcessLedgerError::Store(format!(
                "{record:?} still carries current reclaim sentinel"
            )));
        }
        // A different durable stopped state proves that another writer has
        // advanced the row. Compensation must not overwrite that terminal or
        // post-cleanup state.
        if state.stopped_at.is_some() && (state.exit_code.is_some() || state.stop_reason.is_some())
        {
            return Ok(());
        }
        Err(ProcessLedgerError::Store(format!(
            "{record:?} did not converge to its pre-claim or a durable advanced state"
        )))
    }

    /// Puts rows this claim took back into the reclaimable pool.
    ///
    /// Transaction conflicts are retried with the same bounded jitter policy as
    /// the claim. Any exhausted/non-retryable failure is returned with the exact
    /// record id, so a failed compensation can never be mistaken for success.
    async fn release_claim(
        &self,
        receipts: &[ClaimReceipt],
        claimed_at: DateTime<Utc>,
        owner_id: Uuid,
    ) -> Result<(), ProcessLedgerError> {
        let mut failures = Vec::new();
        for receipt in receipts {
            let claim_reason = format!("{RECLAIM_CLAIM_STOP_REASON}:{owner_id}");
            let bindings = ReleaseBindings {
                record: receipt.record.clone(),
                claimed_at,
                previous_stopped_at: receipt.previous_stopped_at,
                stop_reason: receipt.previous_stop_reason.clone(),
                claim_reason: claim_reason.clone(),
            };
            let storage = self.storage();
            let outcome = retry_transaction_conflicts(
                storage,
                format!("reclaim-release:{:?}", receipt.record),
                || {
                    let attempt_bindings = bindings.clone();
                    async move {
                        storage
                            .with_data_operation(move |database| {
                                Box::pin(async move {
                                    database
                                        .execute_returning(
                                            SURREAL_ACTIVE_RECLAIM_RELEASE_QUERY,
                                            attempt_bindings,
                                        )
                                        .await
                                })
                            })
                            .await
                    }
                },
            )
            .await;
            match outcome {
                Ok(1) => {}
                Ok(0) => {
                    let convergence = self
                        .verify_reclaim_release_converged(
                            receipt.record.clone(),
                            receipt.previous_stopped_at,
                            receipt.previous_stop_reason.as_deref(),
                            &claim_reason,
                        )
                        .await;
                    match convergence {
                        Ok(()) => {}
                        Err(error) => failures.push(format!(
                            "{:?}: zero-row release did not converge: {error}",
                            receipt.record
                        )),
                    }
                }
                Ok(count) => {
                    failures.push(format!(
                        "{:?} returned impossible affected-row count {count}",
                        receipt.record
                    ));
                }
                Err(error) => {
                    let convergence = self
                        .verify_reclaim_release_converged(
                            receipt.record.clone(),
                            receipt.previous_stopped_at,
                            receipt.previous_stop_reason.as_deref(),
                            &claim_reason,
                        )
                        .await;
                    if let Err(convergence_error) = convergence {
                        failures.push(format!(
                            "{:?}: {error}; canonical convergence failed: {convergence_error}",
                            receipt.record
                        ));
                    }
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(ProcessLedgerError::Store(format!(
                "unreleased reclaim records: {}",
                failures.join(", ")
            )))
        }
    }

    /// Restores every row claimed by this invocation from the pre-claim receipt
    /// persisted atomically in that same row. If the receipt query or any
    /// receipt validation fails, the claims remain fail-closed; this path never
    /// substitutes `NONE/NONE` for an unknown prior state.
    async fn release_session_claim_from_durable_receipts(
        &self,
        session_id: &str,
        claimed_at: DateTime<Utc>,
        owner_id: Uuid,
    ) -> Result<(), ProcessLedgerError> {
        let bindings = ReleaseSessionBindings {
            session_id: session_id.to_owned(),
            claimed_at,
            claim_reason: format!("{RECLAIM_CLAIM_STOP_REASON}:{owner_id}"),
        };
        let durable_rows: Vec<DurableClaimReceiptRow> = self
            .storage()
            .with_data_operation({
                let bindings = bindings.clone();
                move |database| {
                    Box::pin(async move {
                        database
                            .query_values(SURREAL_ACTIVE_RECLAIM_DURABLE_RECEIPTS_QUERY, bindings)
                            .await
                    })
                }
            })
            .await
            .map_err(ProcessLedgerError::from)?;
        let mut receipts = Vec::with_capacity(durable_rows.len());
        for durable in durable_rows {
            if durable.receipt_kind != RECLAIM_DURABLE_RECEIPT_KIND {
                return Err(ProcessLedgerError::Store(format!(
                    "durable reclaim receipt for {:?} has unexpected kind {:?}",
                    durable.id, durable.receipt_kind
                )));
            }
            receipts.push(ClaimReceipt {
                record: durable.id,
                previous_stopped_at: durable.previous_stopped_at,
                previous_stop_reason: durable.previous_stop_reason,
                raw_row: SurrealDataValue::None,
            });
        }
        self.release_claim(&receipts, claimed_at, owner_id).await?;

        let outstanding: Vec<RecordId> = self
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(SURREAL_ACTIVE_RECLAIM_OUTSTANDING_SESSION_QUERY, bindings)
                        .await
                })
            })
            .await
            .map_err(ProcessLedgerError::from)?;
        if outstanding.is_empty() {
            Ok(())
        } else {
            Err(ProcessLedgerError::Store(format!(
                "exact durable-receipt compensation left outstanding reclaim records: {outstanding:?}"
            )))
        }
    }

    /// Releases exact claims that could not be completed by an external kill or
    /// durable STOP. Exact timestamp + boot-owner guards prevent this recovery
    /// path from undoing a concurrent terminal event or a later boot's claim.
    pub(crate) async fn abandon_reclaim_claims(
        &self,
        processes: &[ReclaimableProcess],
    ) -> Result<(), ProcessLedgerError> {
        let owner_id = reclaim_boot_owner_id();
        let claim_reason = format!("{RECLAIM_CLAIM_STOP_REASON}:{owner_id}");
        let mut failures = Vec::new();
        for process in processes {
            let receipt = match process.reclaim_receipt() {
                Ok(receipt) if receipt.record_process_uuid == process.process_uuid => receipt,
                Ok(receipt) => {
                    failures.push(format!(
                        "kernel_process_lifecycle:{}: receipt identifies {}",
                        process.process_uuid, receipt.record_process_uuid
                    ));
                    continue;
                }
                Err(error) => {
                    failures.push(format!(
                        "kernel_process_lifecycle:{}: {error}",
                        process.process_uuid
                    ));
                    continue;
                }
            };
            let record = receipt.record.clone();
            let bindings = AbandonBindings {
                record: record.clone(),
                claimed_at: process.reclaim_claimed_at,
                claim_reason: claim_reason.clone(),
                previous_stopped_at: receipt.previous_stopped_at,
                previous_stop_reason: receipt.previous_stop_reason.clone(),
            };
            let storage = self.storage();
            let outcome = retry_transaction_conflicts(
                storage,
                format!("reclaim-abandon:{}", process.process_uuid),
                || {
                    let attempt_bindings = bindings.clone();
                    async move {
                        storage
                            .with_data_operation(move |database| {
                                Box::pin(async move {
                                    database
                                        .execute_returning(
                                            SURREAL_ACTIVE_RECLAIM_ABANDON_QUERY,
                                            attempt_bindings,
                                        )
                                        .await
                                })
                            })
                            .await
                    }
                },
            )
            .await;
            match outcome {
                Ok(1) => {}
                Ok(0) => {
                    if let Err(error) = self
                        .verify_reclaim_release_converged(
                            record.clone(),
                            receipt.previous_stopped_at,
                            receipt.previous_stop_reason.as_deref(),
                            &claim_reason,
                        )
                        .await
                    {
                        failures.push(format!(
                            "kernel_process_lifecycle:{}: zero-row abandon did not converge: {error}",
                            process.process_uuid
                        ));
                    }
                }
                Ok(count) => {
                    failures.push(format!(
                        "kernel_process_lifecycle:{}: impossible affected-row count {count}",
                        process.process_uuid
                    ));
                }
                Err(error) => {
                    if let Err(convergence_error) = self
                        .verify_reclaim_release_converged(
                            record.clone(),
                            receipt.previous_stopped_at,
                            receipt.previous_stop_reason.as_deref(),
                            &claim_reason,
                        )
                        .await
                    {
                        failures.push(format!(
                            "kernel_process_lifecycle:{}: {error}; canonical convergence failed: {convergence_error}",
                            process.process_uuid
                        ));
                    }
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(ProcessLedgerError::Store(format!(
                "unabandoned reclaim records: {}",
                failures.join(", ")
            )))
        }
    }

    /// Persist that external cleanup has succeeded before attempting the final
    /// STOP. A later boot can then finish the ledger transition without killing
    /// the same external identity again.
    pub(crate) async fn mark_reclaim_cleanup_completed(
        &self,
        process: &ReclaimableProcess,
    ) -> Result<(), ProcessLedgerError> {
        let owner_id = reclaim_boot_owner_id();
        let bindings = MarkKilledBindings {
            process_uuid: process.process_uuid,
            claimed_at: process.reclaim_claimed_at,
            claim_reason: format!("{RECLAIM_CLAIM_STOP_REASON}:{owner_id}"),
            killed_reason: format!("{RECLAIM_KILLED_STOP_REASON}:{owner_id}"),
        };
        let updated: Vec<Uuid> = self
            .storage()
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(SURREAL_ACTIVE_RECLAIM_MARK_KILLED_QUERY, bindings)
                        .await
                })
            })
            .await
            .map_err(ProcessLedgerError::from)?;
        if updated == [process.process_uuid] {
            Ok(())
        } else {
            Err(ProcessLedgerError::Store(format!(
                "exact reclaim cleanup marker was not persisted for {}",
                process.process_uuid
            )))
        }
    }
}

fn os_pid_to_u32(value: i64) -> Result<u32, ProcessLedgerError> {
    u32::try_from(value)
        .map_err(|_| ProcessLedgerError::Store(format!("invalid os_pid in reclaim query: {value}")))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleSessionProcessSet {
    pub resource_scope: ReclaimResourceScope,
    pub session_id: String,
    pub authorized_process_uuids: Vec<Uuid>,
}

/// Whether the START itself proves that this adapter-less row was no process of its own:
/// it ran inside the Handshake runtime that wrote it. The markers are the ones that
/// `swarm_orchestration::production_factory`, `backend_runtime::genie_x` and
/// `llm::embedded_ledger` write. The engine name proves nothing, and an OS pid on a kind
/// that has none contradicts the marker.
pub(crate) fn ran_inside_its_runtime(os_pid: Option<i64>, metadata: &Value) -> bool {
    let text = |key: &str| metadata.get(key).and_then(Value::as_str);
    match text("lifecycle_kind") {
        Some(
            "in_process_cloud_session"
            | "in_process_genie_x_adapter_session"
            | "in_process_genie_x_configured_adapter",
        ) => os_pid.is_none(),
        // Its pid is the pid of the runtime. A CLI child has a row of its own.
        Some("official_cli_bridge_session") => os_pid.is_some(),
        Some(_) => false,
        None => {
            os_pid.is_none()
                && (text("no_os_process_reason")
                    == Some("runtime executes in-process; numeric handle is coordinator-local only")
                    || text("os_pid_absent_reason")
                        == Some("in_process_library_load_no_os_process"))
        }
    }
}

/// What one [`StaleSessionSource::close_ended_in_process_rows`] call did.
#[derive(Debug, Default)]
pub struct EndedInProcessRows {
    pub closed: usize,
    /// One text per malformed row and per row whose STOP failed. The row stays open for the next
    /// pass. The caller logs the texts.
    pub row_errors: Vec<String>,
}

/// What one [`StaleSessionSource::stop_ended_watchers`] call saw.
#[derive(Debug, Default)]
pub struct EndedWatchers {
    /// Watchers that are gone and got their STOP.
    pub stopped: usize,
    pub running: usize,
    /// Watchers of which the look said nothing certain. Their rows stay open.
    pub unknown: usize,
    /// One text per malformed row and per row whose STOP failed. The row stays open for the next pass.
    pub row_errors: Vec<String>,
}

#[async_trait]
pub trait StaleSessionSource: Send + Sync + 'static {
    async fn stale_sessions(&self, ttl: Duration) -> Result<Vec<String>, ProcessLedgerError>;

    async fn stale_session_process_sets(
        &self,
        _ttl: Duration,
    ) -> Result<Vec<StaleSessionProcessSet>, ProcessLedgerError> {
        Err(ProcessLedgerError::InvalidConfig(
            "STALE_RECLAIM_PROCESS_SET_REQUIRED".to_string(),
        ))
    }

    async fn restart_sessions(&self) -> Result<Vec<String>, ProcessLedgerError> {
        Ok(Vec::new())
    }

    async fn restart_session_process_sets(
        &self,
    ) -> Result<Vec<StaleSessionProcessSet>, ProcessLedgerError> {
        Err(ProcessLedgerError::InvalidConfig(
            "RESTART_RECLAIM_EXACT_SCOPE_PROCESS_SET_REQUIRED".to_owned(),
        ))
    }

    /// Writes the STOP of open rows, of a session or of a loaded model, that ran inside a
    /// runtime which is provably dead and that therefore leave no operating-system process to end. No adapter owns
    /// such a row, so no reclaim claim ever takes it. One row that cannot be closed does
    /// not keep the later rows open; `cancelled` is asked before every row.
    async fn close_ended_in_process_rows(
        &self,
        _cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<EndedInProcessRows, ProcessLedgerError> {
        Ok(EndedInProcessRows::default())
    }

    /// Records which other programs of this host are gone, for the clean-up of the lanes that they left open. One call
    /// looks at a part of them; the restart pass repeats it.
    async fn record_dead_owners(&self) -> Result<(), ProcessLedgerError> {
        Ok(())
    }

    /// Writes the STOP of the adopted crash watchers of this host that are gone. It looks and ends nothing: such a
    /// watcher outlives the backend on purpose, so no reclaim claim takes its row. `cancelled` is asked before every
    /// row.
    async fn stop_ended_watchers(
        &self,
        _cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<EndedWatchers, ProcessLedgerError> {
        Ok(EndedWatchers::default())
    }

    /// The runtime instance whose open rows a restart pass must never claim.
    ///
    /// MT-019 P-4(c): when a source knows its own instance identity, the restart
    /// reclaim binds it as an explicit `owner_runtime_instance_id <> self`
    /// predicate inside the claim statement instead of relying only on the
    /// surfacing-level veto in [`Self::restart_sessions`].
    fn self_runtime_instance_id(&self) -> Option<Uuid> {
        None
    }

    /// Exact owner boundary used by stale-session selection. Callers must carry
    /// both values into the atomic claim instead of widening back to session id.
    fn self_runtime_owner_scope(&self) -> Option<(Uuid, String)> {
        None
    }

    fn require_runtime_owner_scope(&self) -> Result<(Uuid, String), ProcessLedgerError> {
        self.self_runtime_owner_scope().ok_or_else(|| {
            ProcessLedgerError::InvalidConfig("STALE_RECLAIM_OWNER_SCOPE_REQUIRED".to_string())
        })
    }
}

/// Test-only override for the default dead-owner confirmation gap.
///
/// `ProcessReclaimRuntime::production_with_lease` composes its own stale-session
/// source internally, so a proof that must drive the REAL boot composition has no
/// other seam to shorten the corroboration window with. Only ever set to
/// `Duration::ZERO` (legacy single-sample) by proofs whose subject is not the
/// two-sample gate itself; the gate has its own dedicated proof that configures
/// the gap explicitly on the source instead of through this override.
#[cfg(feature = "test-utils")]
static DEAD_OWNER_CONFIRMATION_GAP_OVERRIDE_MS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(-1);

/// Set (or clear) the process-wide dead-owner confirmation gap override.
#[doc(hidden)]
#[cfg(feature = "test-utils")]
pub fn set_dead_owner_confirmation_gap_override_for_test(gap: Option<Duration>) {
    let encoded = gap
        .and_then(|gap| i64::try_from(gap.as_millis()).ok())
        .unwrap_or(-1);
    DEAD_OWNER_CONFIRMATION_GAP_OVERRIDE_MS.store(encoded, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn default_dead_owner_confirmation_gap() -> Duration {
    #[cfg(feature = "test-utils")]
    {
        let override_ms =
            DEAD_OWNER_CONFIRMATION_GAP_OVERRIDE_MS.load(std::sync::atomic::Ordering::SeqCst);
        if override_ms >= 0 {
            return Duration::from_millis(override_ms as u64);
        }
    }
    StalenessReclaimConfig::default().scan_interval
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StalenessReclaimConfig {
    pub ttl: Duration,
    pub scan_interval: Duration,
}

impl StalenessReclaimConfig {
    pub fn normalized(self) -> Self {
        Self {
            ttl: if self.ttl.is_zero() {
                Duration::from_secs(300)
            } else {
                self.ttl
            },
            scan_interval: if self.scan_interval.is_zero() {
                Duration::from_secs(30)
            } else {
                self.scan_interval
            },
        }
    }
}

impl Default for StalenessReclaimConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(300),
            scan_interval: Duration::from_secs(30),
        }
    }
}

/// Durable evidence produced by one composed restart-reconcile pass.
#[derive(Debug, Default, Clone)]
pub struct RestartOrphanBootReconcileReport {
    /// Sessions surfaced by [`StaleSessionSource::restart_sessions`] whose open
    /// process rows were reconciled this pass.
    pub sessions_reconciled: usize,
    /// Process rows this pass actually reclaimed: [`ScopedKillOutcome::Killed`] or
    /// [`ScopedKillOutcome::KilledPendingStop`] only.
    ///
    /// MT-019 F5: this previously counted every [`ScopedReclaimedProcess`], so a
    /// [`ScopedKillOutcome::Failed`] row — a process that is still running and whose
    /// START row is still OPEN — was reported as reclaimed.
    pub processes_reclaimed: usize,
    /// Process rows whose kill did NOT succeed. Their claim was released, their
    /// fence cleared, and no STOP was written, so they remain truthfully open and
    /// idempotently retryable by a later pass. Non-zero here means boot completed
    /// with known-unreaped processes (see the F3 resilient-boot contract).
    pub processes_kill_failed: usize,
    /// The per-session Restart reclaim reports, in surfaced order.
    pub reclaim_reports: Vec<ScopedReclaimReport>,
    /// MT-019 F6: reclaim errors observed INSIDE the in-progress kill-operation
    /// sweep ([`ReclaimKillOperationSweep::reclaim_error`]). The sweep returns
    /// `Ok` while carrying this field, so the boot call site used to drop it
    /// silently. It is recorded rather than escalated: escalating it would
    /// convert the recorded fail-open boot contract into a fail-closed one.
    /// Also names each process that the sweep left open and that is in no report of
    /// `reclaim_reports`.
    pub sweep_reclaim_errors: Vec<String>,
    /// Non-fatal per-session errors tolerated under
    /// [`RestartOrphanReconcileErrorPolicy::LogAndContinue`], and under either policy the
    /// in-process rows whose STOP failed: one such row must not stop every later start.
    pub session_errors: Vec<String>,
    /// The pass stopped early because the caller's cancellation hook fired.
    pub cancelled: bool,
}

impl RestartOrphanBootReconcileReport {
    fn record(&mut self, reclaim_report: ScopedReclaimReport) {
        self.sessions_reconciled += 1;
        for reclaimed in &reclaim_report.processes_reclaimed {
            match reclaimed.kill_result {
                ScopedKillOutcome::Killed | ScopedKillOutcome::KilledPendingStop { .. } => {
                    self.processes_reclaimed += 1
                }
                ScopedKillOutcome::Failed { .. } => self.processes_kill_failed += 1,
            }
        }
        self.reclaim_reports.push(reclaim_report);
    }
}

/// Why this process has no STOP yet, or `None` when it has one.
fn unfinished_cause(reclaimed: &ScopedReclaimedProcess) -> Option<String> {
    let process_uuid = reclaimed.process_uuid;
    match &reclaimed.kill_result {
        ScopedKillOutcome::Killed => None,
        ScopedKillOutcome::KilledPendingStop { error } => Some(format!(
            "process {process_uuid} was killed but has no proven STOP: {error}"
        )),
        ScopedKillOutcome::Failed { error } => {
            Some(format!("process {process_uuid} stays open: {error}"))
        }
    }
}

fn unfinished_reclaims(report: &ScopedReclaimReport) -> Vec<String> {
    report.processes_reclaimed.iter().filter_map(unfinished_cause).collect()
}

/// Why processes that the sweep left open are open still. `report` is of the run after the sweep and
/// decides for every process it names. It can name none: a claim needs the whole authorized set, which
/// a STOP of the sweep has changed, and a kill operation that did not advance keeps its lease.
fn left_open_by_sweep(
    sweep: &ScopedReclaimKillOperationSweep,
    report: &ScopedReclaimReport,
) -> Vec<String> {
    let mut last: BTreeMap<String, Option<String>> = BTreeMap::new();
    for entry in &sweep.operations {
        let process = match &entry.candidate {
            ReclaimKillOperationCandidate::Operation { operation } => {
                operation.process_uuid.to_string()
            }
            ReclaimKillOperationCandidate::Malformed {
                process_identity, ..
            } => process_identity.clone(),
        };
        let cause = match &entry.outcome {
            ReclaimKillOperationSweepOutcome::StateAdvanced { status } => format!(
                "its kill operation is recorded as {}, but no run claimed it",
                status.as_str()
            ),
            ReclaimKillOperationSweepOutcome::StateOpen { status } => {
                format!("its kill operation is {}", status.as_str())
            }
            ReclaimKillOperationSweepOutcome::StatusQueryFailed { error }
            | ReclaimKillOperationSweepOutcome::StateTransitionFailed { error, .. }
            | ReclaimKillOperationSweepOutcome::MalformedRecoveryRow { error } => error.clone(),
        };
        let cause = format!("process {process} stays open: {cause}");
        last.insert(process, Some(cause));
    }
    if let Some(swept) = &sweep.reclaim_report {
        for reclaimed in &swept.processes_reclaimed {
            last.insert(reclaimed.process_uuid.to_string(), unfinished_cause(reclaimed));
        }
    }
    for reclaimed in &report.processes_reclaimed {
        last.remove(&reclaimed.process_uuid.to_string());
    }
    last.into_values().flatten().collect()
}

/// One text for the same causes, whatever their order. `None` without a cause.
fn joined_causes(mut causes: Vec<String>) -> Option<String> {
    causes.sort();
    (!causes.is_empty()).then(|| causes.join("; "))
}

/// How one restart-reconcile pass treats a per-session error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartOrphanReconcileErrorPolicy {
    /// Boot semantics: the first surfacing-scan, in-progress-reconcile, or
    /// reclaim error aborts the pass and propagates so the caller can fail closed
    /// instead of continuing as if reconciliation completed.
    AbortOnFirstError,
    /// Periodic-task semantics: a single bad session must not silently retire the
    /// long-running reclaimer, so per-session errors are recorded and the pass
    /// continues with the next surfaced session.
    LogAndContinue,
}

/// Run the composed restart-reconcile pass: reclaim every restart-orphan session
/// the configured authoritative [`StaleSessionSource`] surfaces.
///
/// This is the exact composition [`ProcessReclaimRuntime`](crate::process_ledger::ProcessReclaimRuntime)
/// runs at boot AND the periodic restart tick runs afterwards — MT-019 F6 folds
/// the previously duplicated inline staleness-task loop into this one function so
/// the two cannot drift, with the caller choosing the error policy and supplying
/// a cancellation hook.
///
/// A generic spawned-process START row (for example an Official-CLI bridge child)
/// whose owning runtime instance is provably dead is killed via the composed
/// [`ScopedSandboxKill`] and given a durable STOP.
///
/// Kill failure is NOT an error here: [`ScopedReclaim::run_claimed`] releases the claim,
/// clears the fence, and writes no STOP, so the row stays truthfully open. Those
/// rows are counted in [`RestartOrphanBootReconcileReport::processes_kill_failed`]
/// for the caller to surface and retry.
///
/// When the source knows its own instance identity the reclaim binds an explicit
/// `owner_runtime_instance_id <> self` predicate (P-4c), so a restart pass cannot
/// claim the calling instance's own rows even if surfacing is ever wrong.
pub async fn reconcile_restart_orphans(
    reclaim: &ScopedReclaim,
    stale_source: &dyn StaleSessionSource,
    policy: RestartOrphanReconcileErrorPolicy,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Result<RestartOrphanBootReconcileReport, ProcessLedgerError> {
    // A single pass logs each of its errors once.
    let mut failures = LastingFailures::default();
    reconcile_restart_orphans_again(reclaim, stale_source, policy, cancelled, &mut failures).await
}

/// One pass of [`reconcile_restart_orphans`] in a series. `failures` holds what still fails since
/// the earlier passes, so that a lasting error is not logged by every pass. The report names it
/// every time.
async fn reconcile_restart_orphans_again(
    reclaim: &ScopedReclaim,
    stale_source: &dyn StaleSessionSource,
    policy: RestartOrphanReconcileErrorPolicy,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
    failures: &mut LastingFailures,
) -> Result<RestartOrphanBootReconcileReport, ProcessLedgerError> {
    const IN_PROCESS_ROWS: &str = "in-process rows";
    const DEAD_OWNERS: &str = "dead owners";
    const CRASH_WATCHERS: &str = "crash watchers";
    let sweep_key = |candidate: &StaleSessionProcessSet| format!("sweep {}", candidate_key(candidate));
    let reclaim_key = |candidate: &StaleSessionProcessSet| format!("reclaim {}", candidate_key(candidate));

    let mut report = RestartOrphanBootReconcileReport::default();
    let surfaced = match stale_source.restart_session_process_sets().await {
        Ok(surfaced) => surfaced,
        Err(error) => match policy {
            RestartOrphanReconcileErrorPolicy::AbortOnFirstError => return Err(error),
            RestartOrphanReconcileErrorPolicy::LogAndContinue => {
                if let Some(failure_count) = failures.note(None, &error.to_string()) {
                    tracing::error!(failure_count, error = %error, "process-ledger restart-session scan failed");
                }
                report.session_errors.push(error.to_string());
                return Ok(report);
            }
        },
    };
    let excluded_owner = stale_source.self_runtime_instance_id().ok_or_else(|| {
        ProcessLedgerError::InvalidConfig(
            "RESTART_RECLAIM_SELF_RUNTIME_INSTANCE_REQUIRED".to_owned(),
        )
    })?;
    let mut known = vec![IN_PROCESS_ROWS.to_owned(), DEAD_OWNERS.to_owned(), CRASH_WATCHERS.to_owned()];
    for candidate in &surfaced {
        known.extend([sweep_key(candidate), reclaim_key(candidate)]);
    }
    failures.scanned(&known);
    if !cancelled() {
        // This closes nothing. Its failure delays the clean-up of lanes, so it is logged, but it makes no pass fail.
        match stale_source.record_dead_owners().await {
            Ok(()) => failures.succeeded(DEAD_OWNERS),
            Err(error) => {
                if let Some(failure_count) = failures.note(Some(DEAD_OWNERS), &error.to_string()) {
                    tracing::error!(
                        target: "handshake::process_ledger::reclaim",
                        failure_count,
                        error = %error,
                        "the programs that are gone could not be recorded; their open lanes wait for a later pass"
                    );
                }
            }
        }
    }
    if !cancelled() {
        match stale_source.close_ended_in_process_rows(cancelled).await {
            Ok(rows) => {
                if rows.closed > 0 {
                    tracing::info!(
                        target: "handshake::process_ledger::reclaim",
                        closed = rows.closed,
                        "closed the in-process rows whose runtime is dead"
                    );
                }
                let mut causes = rows.row_errors.clone();
                causes.sort();
                if causes.is_empty() {
                    failures.succeeded(IN_PROCESS_ROWS);
                } else if let Some(failure_count) = failures.note(Some(IN_PROCESS_ROWS), &causes.join("; ")) {
                    tracing::error!(
                        target: "handshake::process_ledger::reclaim",
                        failure_count,
                        errors = ?causes,
                        "in-process rows could not be closed; they stay open for a later pass"
                    );
                }
                report.session_errors.extend(rows.row_errors);
            }
            Err(error) => match policy {
                RestartOrphanReconcileErrorPolicy::AbortOnFirstError => return Err(error),
                RestartOrphanReconcileErrorPolicy::LogAndContinue => {
                    if let Some(failure_count) = failures.note(Some(IN_PROCESS_ROWS), &error.to_string()) {
                        tracing::error!(failure_count, error = %error, "process-ledger in-process row closing failed");
                    }
                    report.session_errors.push(error.to_string());
                }
            },
        }
    }
    if !cancelled() {
        // An open watcher row holds back no other row. So a failure here is logged, but it makes no pass fail.
        let watchers = stale_source.stop_ended_watchers(cancelled).await.unwrap_or_else(|error| {
            EndedWatchers { row_errors: vec![error.to_string()], ..EndedWatchers::default() }
        });
        let EndedWatchers { stopped, running, unknown, row_errors: mut causes } = watchers;
        if stopped > 0 {
            tracing::info!(
                target: "handshake::process_ledger::reclaim",
                stopped,
                running,
                unknown,
                "wrote the STOP of the crash watchers that have ended"
            );
        }
        causes.sort();
        if unknown > 0 {
            causes.push(format!("{unknown} with an unknown state"));
        }
        if causes.is_empty() {
            failures.succeeded(CRASH_WATCHERS);
        } else if let Some(failure_count) = failures.note(Some(CRASH_WATCHERS), &causes.join("; ")) {
            tracing::warn!(
                target: "handshake::process_ledger::reclaim",
                failure_count,
                stopped,
                running,
                unknown,
                errors = ?causes,
                "the rows of some crash watchers stay open for a later pass"
            );
        }
    }
    if cancelled() {
        report.cancelled = true;
        return Ok(report);
    }
    for candidate in surfaced {
        let session_id = &candidate.session_id;
        let (sweep_key, reclaim_key) = (sweep_key(&candidate), reclaim_key(&candidate));
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        let sweep = match reclaim
            .reconcile_in_progress_for_session(
                &candidate.resource_scope,
                session_id,
                excluded_owner,
                &candidate.authorized_process_uuids,
            )
            .await
        {
            Ok(mut sweep) => {
                if let Some(sweep_error) = sweep.reclaim_error.take() {
                    if let Some(failure_count) = failures.note(Some(&sweep_key), &sweep_error) {
                        tracing::warn!(
                            session_id,
                            failure_count,
                            error = %sweep_error,
                            "in-progress kill-operation sweep advanced state but its follow-up reclaim failed; the row remains open for a later pass"
                        );
                    }
                    report.sweep_reclaim_errors.push(sweep_error);
                } else {
                    failures.succeeded(&sweep_key);
                }
                sweep
            }
            Err(error) => match policy {
                RestartOrphanReconcileErrorPolicy::AbortOnFirstError => return Err(error),
                RestartOrphanReconcileErrorPolicy::LogAndContinue => {
                    if let Some(failure_count) = failures.note(Some(&sweep_key), &error.to_string()) {
                        tracing::error!(session_id, failure_count, error = %error, "process-ledger restart kill reconciliation failed");
                    }
                    report.session_errors.push(error.to_string());
                    continue;
                }
            },
        };
        let reclaim_result = reclaim
            .run_restart_orphan_session(
                &candidate.resource_scope,
                session_id,
                excluded_owner,
                &candidate.authorized_process_uuids,
            )
            .await;
        match reclaim_result {
            Ok(reclaim_report) => {
                let mut causes = left_open_by_sweep(&sweep, &reclaim_report);
                report.sweep_reclaim_errors.extend(causes.iter().cloned());
                causes.extend(unfinished_reclaims(&reclaim_report));
                if let Some(causes) = joined_causes(causes) {
                    if let Some(failure_count) = failures.note(Some(&reclaim_key), &causes) {
                        tracing::warn!(
                            session_id,
                            failure_count,
                            error = %causes,
                            "restart-orphan reclaim left processes open for a later pass"
                        );
                    }
                } else {
                    failures.succeeded(&reclaim_key);
                }
                report.record(reclaim_report);
            }
            Err(error) => match policy {
                RestartOrphanReconcileErrorPolicy::AbortOnFirstError => return Err(error),
                RestartOrphanReconcileErrorPolicy::LogAndContinue => {
                    if let Some(failure_count) = failures.note(Some(&reclaim_key), &error.to_string()) {
                        tracing::error!(session_id, failure_count, error = %error, "process-ledger restart reclaim failed");
                    }
                    report.session_errors.push(error.to_string());
                }
            },
        }
    }
    Ok(report)
}

/// Boot entry point for [`reconcile_restart_orphans`]: fail closed on the first
/// error, no cancellation hook.
pub async fn reconcile_restart_orphans_at_boot(
    reclaim: &ScopedReclaim,
    stale_source: &dyn StaleSessionSource,
) -> Result<RestartOrphanBootReconcileReport, ProcessLedgerError> {
    reconcile_restart_orphans(
        reclaim,
        stale_source,
        RestartOrphanReconcileErrorPolicy::AbortOnFirstError,
        &|| false,
    )
    .await
}

/// The periodic pass tolerates every error, because the long-running task must not end with it.
async fn run_periodic_restart_pass(
    reclaim: &ScopedReclaim,
    stale_source: &dyn StaleSessionSource,
    shutdown_rx: &watch::Receiver<bool>,
    failures: &mut LastingFailures,
) {
    let cancelled = || *shutdown_rx.borrow();
    let pass = reconcile_restart_orphans_again(
        reclaim,
        stale_source,
        RestartOrphanReconcileErrorPolicy::LogAndContinue,
        &cancelled,
        failures,
    )
    .await;
    if let Err(error) = pass {
        if let Some(failure_count) = failures.note(None, &error.to_string()) {
            tracing::error!(failure_count, error = %error, "periodic restart-orphan reclaim pass failed");
        }
    }
}

/// `Ok` only when every process that the sweep or the run after it took up has its STOP.
async fn reconcile_and_reclaim_stale_session(
    reclaim: &ScopedReclaim,
    stale_source: &dyn StaleSessionSource,
    candidate: &StaleSessionProcessSet,
) -> Result<(), ProcessLedgerError> {
    let (owner_runtime_instance_id, owner_host_scope_id) =
        stale_source.require_runtime_owner_scope()?;
    let sweep = reclaim
        .reconcile_in_progress_for_stale_owner(
            &candidate.resource_scope,
            &candidate.session_id,
            owner_runtime_instance_id,
            &owner_host_scope_id,
            &candidate.authorized_process_uuids,
        )
        .await?;
    let report = reclaim
        .run_stale_owned_session(
            &candidate.resource_scope,
            &candidate.session_id,
            owner_runtime_instance_id,
            &owner_host_scope_id,
            &candidate.authorized_process_uuids,
        )
        .await?;
    let mut causes = left_open_by_sweep(&sweep, &report);
    causes.extend(unfinished_reclaims(&report));
    if report.processes_reclaimed.is_empty() {
        // Nothing took up again what the failed run of the sweep left.
        causes.extend(sweep.reclaim_error);
    }
    match joined_causes(causes) {
        Some(causes) => Err(ProcessLedgerError::Store(causes)),
        None => Ok(()),
    }
}

#[derive(Clone)]
pub struct ManagedStalenessReclaimTask {
    inner: Arc<ManagedStalenessReclaimTaskInner>,
}

struct ManagedStalenessReclaimTaskInner {
    shutdown: watch::Sender<bool>,
    join: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl ManagedStalenessReclaimTask {
    pub async fn shutdown_and_join(&self, timeout: Duration) -> bool {
        let _ = self.inner.shutdown.send(true);
        let join = self
            .inner
            .join
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let Some(mut join) = join else {
            return true;
        };
        match time::timeout(timeout, &mut join).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) if error.is_cancelled() => true,
            Ok(Err(error)) => {
                tracing::error!(error = %error, "managed process-reclaim task failed to join");
                false
            }
            Err(_) => {
                join.abort();
                let _ = join.await;
                false
            }
        }
    }

    pub fn abort_and_join_blocking(&self, timeout: Duration) -> bool {
        let _ = self.inner.shutdown.send(true);
        let join = self
            .inner
            .join
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let Some(join) = join else {
            return true;
        };
        join.abort();
        let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(1);
        let helper = std::thread::Builder::new()
            .name("handshake-reclaim-drop-join".to_string())
            .spawn(move || {
                let _ = futures::executor::block_on(join);
                let _ = completed_tx.send(());
            });
        let Ok(_helper) = helper else {
            return false;
        };
        completed_rx.recv_timeout(timeout).is_ok()
    }
}

pub fn spawn_managed_staleness_reclaim_task(
    reclaim: Arc<ScopedReclaim>,
    stale_source: Arc<dyn StaleSessionSource>,
    config: StalenessReclaimConfig,
) -> ManagedStalenessReclaimTask {
    spawn_managed_staleness_reclaim_task_internal(reclaim, stale_source, config, true)
}

/// Post-boot variant: the caller has ALREADY run the boot restart pass inline, so
/// this task skips the immediate restart pass and relies on its periodic tick
/// (MT-019 F2) to re-surface anything the boot pass skipped or timed out on.
pub fn spawn_managed_staleness_reclaim_task_after_boot(
    reclaim: Arc<ScopedReclaim>,
    stale_source: Arc<dyn StaleSessionSource>,
    config: StalenessReclaimConfig,
) -> ManagedStalenessReclaimTask {
    spawn_managed_staleness_reclaim_task_internal(reclaim, stale_source, config, false)
}

fn spawn_managed_staleness_reclaim_task_internal(
    reclaim: Arc<ScopedReclaim>,
    stale_source: Arc<dyn StaleSessionSource>,
    config: StalenessReclaimConfig,
    run_restart_pass: bool,
) -> ManagedStalenessReclaimTask {
    let config = config.normalized();
    let (shutdown, mut shutdown_rx) = watch::channel(false);
    let join = tokio::spawn(async move {
        // MT-019 F6: one shared implementation for the boot pass and every
        // periodic pass. The task can only tolerate errors, never abort, so it
        // always uses LogAndContinue plus its shutdown watch as the hook.
        let mut restart_failures = LastingFailures::default();
        if run_restart_pass {
            run_periodic_restart_pass(&reclaim, stale_source.as_ref(), &shutdown_rx, &mut restart_failures).await;
        }

        let mut interval = time::interval(config.scan_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut failures = LastingFailures::default();
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                }
                _ = interval.tick() => {
                    // MT-019 F2: the boot restart pass runs exactly once inline in
                    // `production_with_lease`, so a SKIPPED or timed-out boot pass
                    // used to leave restart orphans unreaped until the next boot.
                    // The periodic tick now re-surfaces them. This is safe to run
                    // continuously only because of P-4: a live instance never
                    // releases its loopback lease before process exit, a prior
                    // owner must be observed free twice at least one scan interval
                    // apart, and the claim itself excludes this instance's rows.
                    run_periodic_restart_pass(&reclaim, stale_source.as_ref(), &shutdown_rx, &mut restart_failures).await;
                    if *shutdown_rx.borrow() {
                        return;
                    }
                    let candidates = match stale_source.stale_session_process_sets(config.ttl).await {
                        Ok(candidates) => candidates,
                        Err(error) => {
                            if let Some(failure_count) = failures.note(None, &error.to_string()) {
                                tracing::error!(failure_count, error = %error, "process-ledger stale-session scan failed");
                            }
                            continue;
                        }
                    };
                    failures.scanned(&candidates.iter().map(candidate_key).collect::<Vec<_>>());
                    for candidate in candidates {
                        if *shutdown_rx.borrow() {
                            return;
                        }
                        let key = candidate_key(&candidate);
                        match reconcile_and_reclaim_stale_session(
                            reclaim.as_ref(),
                            stale_source.as_ref(),
                            &candidate,
                        )
                        .await
                        {
                            Ok(()) => failures.succeeded(&key),
                            Err(error) => {
                                if let Some(failure_count) = failures.note(Some(&key), &error.to_string()) {
                                    tracing::error!(session_id = %candidate.session_id, failure_count, error = %error, "process-ledger stale-session reclaim failed");
                                }
                            }
                        }
                    }
                }
            }
        }
    });
    ManagedStalenessReclaimTask {
        inner: Arc::new(ManagedStalenessReclaimTaskInner {
            shutdown,
            join: std::sync::Mutex::new(Some(join)),
        }),
    }
}

impl Drop for ManagedStalenessReclaimTaskInner {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        let join = self
            .join
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let Some(join) = join else {
            return;
        };
        join.abort();
        let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(1);
        let helper = std::thread::Builder::new()
            .name("handshake-reclaim-final-drop-join".to_string())
            .spawn(move || {
                let _ = futures::executor::block_on(join);
                let _ = completed_tx.send(());
            });
        if helper.is_ok() && completed_rx.recv_timeout(Duration::from_secs(2)).is_err() {
            tracing::error!(
                "managed process-reclaim task did not terminate within the bounded final-drop deadline"
            );
        }
    }
}

/// The failures of one kind of pass that still last, by session or by another key of the pass; `None`
/// is the scan itself.
#[derive(Default)]
pub(crate) struct LastingFailures(HashMap<Option<String>, (String, u64)>);

impl LastingFailures {
    /// Counts one failure. `Some(count)` when it must be logged: a new or changed error at once,
    /// the same error again only at every power-of-two repetition.
    pub(crate) fn note(&mut self, session_id: Option<&str>, error: &str) -> Option<u64> {
        let (known, count) = self.0.entry(session_id.map(str::to_owned)).or_default();
        if known != error {
            *known = error.to_owned();
            *count = 0;
        }
        *count += 1;
        count.is_power_of_two().then_some(*count)
    }

    /// The scan answered: its own failure is over, and so are those of sessions it no longer names.
    pub(crate) fn scanned(&mut self, session_ids: &[String]) {
        self.0.retain(|session_id, _| {
            session_id.as_ref().is_some_and(|session_id| session_ids.contains(session_id))
        });
    }

    fn succeeded(&mut self, session_id: &str) {
        self.0.remove(&Some(session_id.to_owned()));
    }
}

fn candidate_key(candidate: &StaleSessionProcessSet) -> String {
    format!("{} {:?}", candidate.session_id, candidate.resource_scope)
}

pub fn spawn_staleness_reclaim_task(
    reclaim: Arc<Reclaim>,
    stale_source: Arc<dyn StaleSessionSource>,
    config: StalenessReclaimConfig,
) -> JoinHandle<()> {
    let config = config.normalized();
    tokio::spawn(async move {
        let mut interval = time::interval(config.scan_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut failures = LastingFailures::default();
        loop {
            interval.tick().await;
            let session_ids = match stale_source.stale_sessions(config.ttl).await {
                Ok(session_ids) => session_ids,
                Err(error) => {
                    if let Some(failure_count) = failures.note(None, &error.to_string()) {
                        tracing::error!(failure_count, error = %error, "process-ledger stale-session scan failed");
                    }
                    continue;
                }
            };
            failures.scanned(&session_ids);
            for session_id in session_ids {
                match reclaim.run(&session_id, ReclaimTrigger::Stale).await {
                    Ok(_) => failures.succeeded(&session_id),
                    Err(error) => {
                        if let Some(failure_count) = failures.note(Some(&session_id), &error.to_string()) {
                            tracing::error!(session_id, failure_count, error = %error, "process-ledger stale-session reclaim failed");
                        }
                    }
                }
            }
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReclaimResourceScope {
    pub account_uuid: Uuid,
    pub actor_uuid: Uuid,
    pub session_uuid: Uuid,
    pub workspace_id: String,
    pub access_space_uuid: Uuid,
}

impl ReclaimResourceScope {
    pub fn try_from_stored(
        owner_account_id: &str,
        actor_principal_id: &str,
        authenticated_session_id: &str,
        workspace_id: &str,
        access_space_id: &str,
    ) -> Result<Self, ProcessLedgerError> {
        if workspace_id.trim().is_empty() {
            return Err(ProcessLedgerError::Store(
                "reclaim ResourceScope workspace_id is missing".to_owned(),
            ));
        }
        let parse = |name: &str, value: &str| {
            Uuid::parse_str(value).map_err(|_| {
                ProcessLedgerError::Store(format!(
                    "reclaim ResourceScope {name} is missing or invalid"
                ))
            })
        };
        Ok(Self {
            account_uuid: parse("owner_account_id", owner_account_id)?,
            actor_uuid: parse("actor_principal_id", actor_principal_id)?,
            session_uuid: parse("authenticated_session_id", authenticated_session_id)?,
            workspace_id: workspace_id.to_owned(),
            access_space_uuid: parse("access_space_id", access_space_id)?,
        })
    }

    /// Builds the reclaim scope from an exact five-field ResourceScope
    /// attribution. Reclaim never widens beyond the exact scope of the
    /// authority that owns the process rows.
    pub fn from_exact(
        exact: &crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    ) -> Result<Self, ProcessLedgerError> {
        Self::try_from_stored(
            &exact.owner_account_id.to_string(),
            &exact.actor_principal_id.to_string(),
            &exact.authenticated_session_id.to_string(),
            exact.workspace_id.as_str(),
            &exact.access_space_id.to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    };

    use super::*;

    #[test]
    fn mt172_a_lasting_staleness_failure_is_logged_at_first_when_it_changes_and_at_powers_of_two() {
        let mut failures = LastingFailures::default();
        let logged: Vec<_> = (0..9).filter_map(|_| failures.note(None, "store closed")).collect();
        assert_eq!(logged, [1, 2, 4, 8]);
        assert_eq!(failures.note(None, "other cause"), Some(1), "a changed error is new");
        assert_eq!(failures.note(Some("session-a"), "refused"), Some(1), "each session counts alone");
        assert_eq!(failures.note(Some("session-b"), "refused"), Some(1));

        failures.scanned(&["session-a".to_owned()]);
        assert_eq!(failures.0.len(), 1, "only the failure of the named session lasts");
        assert_eq!(failures.note(Some("session-a"), "refused"), Some(2));
        assert_eq!(failures.note(Some("session-a"), "refused"), None);
        failures.succeeded("session-a");
        assert_eq!(failures.note(Some("session-a"), "refused"), Some(1), "after a success it is new");
        assert_eq!(failures.note(None, "other cause"), Some(1), "after a good scan it is new");
    }

    /// WP-1 contract slice S5: an unknown state is an error of the query, never a kill that succeeded.
    #[test]
    fn mt172_only_a_proven_end_counts_as_a_kill_that_succeeded() {
        use crate::sandbox::{ProcessStatus, Signal};

        let process_uuid = Uuid::now_v7();
        for ended in [
            ProcessStatus::Exited { code: 1 },
            ProcessStatus::Killed { by_signal: Signal::Kill },
            ProcessStatus::Ended,
        ] {
            assert_eq!(
                kill_operation_status_from(process_uuid, ended).expect("a proven end"),
                ReclaimKillOperationStatus::Succeeded
            );
        }
        assert_eq!(
            kill_operation_status_from(process_uuid, ProcessStatus::Running).expect("a running process"),
            ReclaimKillOperationStatus::InProgress
        );
        let error = kill_operation_status_from(process_uuid, ProcessStatus::Orphaned)
            .expect_err("an unknown state is an error of the query");
        assert!(error.message().contains(&process_uuid.to_string()), "{error}");
        assert!(error.is_unproven_end(), "an answer without a proof is no failed query");
        assert!(!KillError::new("the adapter is unreachable").is_unproven_end());
    }

    /// One dead session with one process, and with a second one while `swept` holds it: its kill
    /// operation is in progress. The flags decide whether the kill, the STOP, the in-process rows and
    /// the scan fail.
    struct OneSession {
        candidate: StaleSessionProcessSet,
        process: ScopedReclaimableProcess,
        status: Result<ReclaimKillOperationStatus, KillError>,
        swept: Mutex<Option<ScopedReclaimableProcess>>,
        advanced: AtomicBool,
        list_is_old: AtomicBool,
        kill_fails: AtomicBool,
        stop_fails: AtomicBool,
        rows_fail: AtomicBool,
        scan_fails: AtomicBool,
    }

    impl OneSession {
        fn new(status: Result<ReclaimKillOperationStatus, KillError>, pending: bool) -> Arc<Self> {
            let resource_scope = ReclaimResourceScope {
                account_uuid: Uuid::now_v7(),
                actor_uuid: Uuid::now_v7(),
                session_uuid: Uuid::now_v7(),
                workspace_id: "workspace-a".to_owned(),
                access_space_uuid: Uuid::now_v7(),
            };
            let process_uuid = Uuid::now_v7();
            Arc::new(Self {
                candidate: StaleSessionProcessSet {
                    resource_scope: resource_scope.clone(),
                    session_id: "session-a".to_owned(),
                    authorized_process_uuids: vec![process_uuid],
                },
                process: ScopedReclaimableProcess {
                    resource_scope: resource_scope.clone(),
                    process_uuid,
                    os_pid: None,
                    parent_session_id: Some("session-a".to_owned()),
                    parent_process_id: None,
                    sandbox_adapter_id: Some("sandbox-adapter-a".to_owned()),
                    sandbox_internal_id: Some(process_uuid.to_string()),
                    engine_kind: ProcessEngineKind::SandboxContainer,
                    started_at: Utc::now(),
                    model_artifact_sha256: None,
                    work_profile_id: None,
                    owner_role: "kernel_builder".to_owned(),
                    owner_wp: None,
                    role_id: None,
                    wp_id: None,
                    mt_id: None,
                    runtime_owner: None,
                    sandbox_capabilities_snapshot: serde_json::json!({}),
                    metadata_jsonb: serde_json::json!({}),
                    reclaim_claim: ReclaimClaim {
                        resource_scope,
                        claimant_uuid: Uuid::now_v7(),
                        kill_operation_uuid: Uuid::now_v7(),
                        generation: 1,
                        claimed_at_unix_ms: 0,
                        lease_expires_at_unix_ms: 0,
                    },
                    kill_succeeded_pending_stop: pending,
                },
                status,
                swept: Mutex::new(None),
                advanced: AtomicBool::new(false),
                list_is_old: AtomicBool::new(false),
                kill_fails: AtomicBool::new(false),
                stop_fails: AtomicBool::new(false),
                rows_fail: AtomicBool::new(false),
                scan_fails: AtomicBool::new(false),
            })
        }

        fn reclaim(self: &Arc<Self>) -> ScopedReclaim {
            ScopedReclaim::new(Arc::clone(self), Arc::clone(self), Arc::clone(self))
        }

        /// Adds the second process, whose kill operation is in progress.
        fn sweep_one(&self) -> Uuid {
            let mut swept = self.process.clone();
            swept.process_uuid = Uuid::now_v7();
            swept.sandbox_internal_id = Some(swept.process_uuid.to_string());
            swept.reclaim_claim.kill_operation_uuid = Uuid::now_v7();
            swept.kill_succeeded_pending_stop = true;
            let process_uuid = swept.process_uuid;
            *self.swept.lock().unwrap() = Some(swept);
            process_uuid
        }

        fn in_progress(&self) -> Vec<ReclaimKillOperationCandidate> {
            self.swept
                .lock()
                .unwrap()
                .iter()
                .map(|swept| ReclaimKillOperationCandidate::Operation {
                    operation: ReclaimKillOperation {
                        resource_scope: swept.resource_scope.clone(),
                        process_uuid: swept.process_uuid,
                        kill_operation_uuid: swept.reclaim_claim.kill_operation_uuid,
                    },
                })
                .collect()
        }

        /// Like the store: a claim takes the whole authorized set or nothing. An operation in progress
        /// keeps its lease, and after a STOP the authorized set of the same pass is too large.
        fn claim(&self) -> Vec<ScopedReclaimableProcess> {
            let mut swept = self.swept.lock().unwrap();
            if swept.is_some() && !self.advanced.load(Ordering::SeqCst) {
                return Vec::new();
            }
            if let Some(swept) = swept.take() {
                self.list_is_old.store(true, Ordering::SeqCst);
                return vec![swept, self.process.clone()];
            }
            if self.list_is_old.swap(false, Ordering::SeqCst) {
                return Vec::new();
            }
            vec![self.process.clone()]
        }
    }

    #[async_trait]
    impl ScopedReclaimProcessStore for OneSession {
        async fn active_processes_for_session(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
        ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError> {
            unreachable!("neither pass claims a whole session")
        }

        async fn active_process_for_session(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
            _process_uuid: Uuid,
        ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
            unreachable!("neither pass claims a single process")
        }

        async fn active_owned_process(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _process_uuid: Uuid,
            _owner_runtime_instance_id: Uuid,
        ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
            unreachable!("neither pass claims a single process")
        }

        async fn active_foreign_owner_processes_for_session(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
            _excluded_owner_runtime_instance_id: Uuid,
            _authorized_process_uuids: &[Uuid],
        ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError> {
            Ok(self.claim())
        }

        async fn active_stale_owned_processes_for_session(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
            _owner_runtime_instance_id: Uuid,
            _owner_host_scope_id: &str,
            _authorized_process_uuids: &[Uuid],
        ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError> {
            Ok(self.claim())
        }

        async fn renew_reclaim_claim(
            &self,
            _process: &ScopedReclaimableProcess,
            claim: &ReclaimClaim,
        ) -> Result<ReclaimClaim, ProcessLedgerError> {
            Ok(claim.clone())
        }

        async fn mark_reclaim_kill_started(
            &self,
            _process: &ScopedReclaimableProcess,
            _claim: &ReclaimClaim,
        ) -> Result<(), ProcessLedgerError> {
            Ok(())
        }

        async fn mark_reclaim_kill_succeeded(
            &self,
            _process: &ScopedReclaimableProcess,
            _stop: &ProcessStop,
            _claim: &ReclaimClaim,
        ) -> Result<(), ProcessLedgerError> {
            Ok(())
        }

        async fn release_reclaim_claim(
            &self,
            _process: &ScopedReclaimableProcess,
            _claim: &ReclaimClaim,
        ) -> Result<(), ProcessLedgerError> {
            Ok(())
        }

        async fn resolve_reclaim_kill_operation(
            &self,
            _process: &ScopedReclaimableProcess,
            _authorized_process_uuids: &[Uuid],
            _excluded_owner_runtime_instance_id: Option<Uuid>,
            _status: ReclaimKillOperationStatus,
        ) -> Result<(), ProcessLedgerError> {
            self.advanced.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn in_progress_kill_operations_for_session(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
            _excluded_owner_runtime_instance_id: Uuid,
            _authorized_process_uuids: &[Uuid],
            _limit: usize,
        ) -> Result<Vec<ReclaimKillOperationCandidate>, ProcessLedgerError> {
            Ok(self.in_progress())
        }

        async fn in_progress_kill_operations_for_stale_owner(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
            _owner_runtime_instance_id: Uuid,
            _owner_host_scope_id: &str,
            _authorized_process_uuids: &[Uuid],
            _limit: usize,
        ) -> Result<Vec<ReclaimKillOperationCandidate>, ProcessLedgerError> {
            Ok(self.in_progress())
        }

        async fn claimed_recovery_process_for_session(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
            _excluded_owner_runtime_instance_id: Uuid,
            _authorized_process_uuids: &[Uuid],
            _process_uuid: Uuid,
            _kill_operation_uuid: Uuid,
        ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
            Ok(self.swept.lock().unwrap().clone())
        }

        async fn claimed_recovery_process_for_stale_owner(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _session_id: &str,
            _owner_runtime_instance_id: Uuid,
            _owner_host_scope_id: &str,
            _authorized_process_uuids: &[Uuid],
            _process_uuid: Uuid,
            _kill_operation_uuid: Uuid,
        ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
            Ok(self.swept.lock().unwrap().clone())
        }
    }

    #[async_trait]
    impl ScopedSandboxKill for OneSession {
        async fn kill(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _process_uuid: Uuid,
            _kill_operation_uuid: Uuid,
        ) -> Result<(), KillError> {
            if self.kill_fails.load(Ordering::SeqCst) {
                return Err(KillError::new("kill refused"));
            }
            Ok(())
        }

        async fn kill_operation_status(
            &self,
            _resource_scope: &ReclaimResourceScope,
            _process_uuid: Uuid,
            _kill_operation_uuid: Uuid,
        ) -> Result<ReclaimKillOperationStatus, KillError> {
            self.status.clone()
        }
    }

    struct OneStop {
        fails: bool,
    }

    #[async_trait]
    impl ScopedReclaimStopReservation for OneStop {
        async fn persist(
            self: Box<Self>,
            _stop: ProcessStop,
            _timeout: Duration,
        ) -> Result<(), ProcessLedgerError> {
            if self.fails {
                return Err(ProcessLedgerError::Store("STOP refused".to_owned()));
            }
            Ok(())
        }
    }

    impl ScopedReclaimStopWriter for OneSession {
        fn reserve_reclaim_stop(
            &self,
        ) -> Result<Box<dyn ScopedReclaimStopReservation>, ProcessLedgerError> {
            Ok(Box::new(OneStop {
                fails: self.stop_fails.load(Ordering::SeqCst),
            }))
        }
    }

    #[async_trait]
    impl StaleSessionSource for OneSession {
        async fn stale_sessions(&self, _ttl: Duration) -> Result<Vec<String>, ProcessLedgerError> {
            Ok(Vec::new())
        }

        async fn restart_session_process_sets(
            &self,
        ) -> Result<Vec<StaleSessionProcessSet>, ProcessLedgerError> {
            if self.scan_fails.load(Ordering::SeqCst) {
                return Err(ProcessLedgerError::Store("scan refused".to_owned()));
            }
            Ok(vec![self.candidate.clone()])
        }

        async fn close_ended_in_process_rows(
            &self,
            _cancelled: &(dyn Fn() -> bool + Send + Sync),
        ) -> Result<EndedInProcessRows, ProcessLedgerError> {
            let mut rows = EndedInProcessRows::default();
            if self.rows_fail.load(Ordering::SeqCst) {
                rows.row_errors.push("row refused".to_owned());
            }
            Ok(rows)
        }

        fn self_runtime_instance_id(&self) -> Option<Uuid> {
            Some(self.process.reclaim_claim.claimant_uuid)
        }

        fn self_runtime_owner_scope(&self) -> Option<(Uuid, String)> {
            Some((self.process.reclaim_claim.claimant_uuid, "host-a".to_owned()))
        }
    }

    /// A stale session whose process is still open, or was killed without its STOP, is a failure.
    #[tokio::test]
    async fn mt172_a_stale_session_succeeds_only_when_every_process_has_its_stop() {
        type Status = Result<ReclaimKillOperationStatus, KillError>;
        let proven: Status = Ok(ReclaimKillOperationStatus::Succeeded);
        let unproven: Status = Err(KillError::unproven_end("neither running nor ended"));
        for (status, pending, kill_fails, stop_fails, expected) in [
            (proven.clone(), false, false, false, None),
            (proven.clone(), false, true, false, Some("kill refused")),
            (proven.clone(), false, false, true, Some("STOP refused")),
            (proven, true, false, true, Some("STOP refused")),
            (unproven, true, false, false, Some("neither running nor ended")),
        ] {
            let session = OneSession::new(status, pending);
            session.kill_fails.store(kill_fails, Ordering::SeqCst);
            session.stop_fails.store(stop_fails, Ordering::SeqCst);
            let result = reconcile_and_reclaim_stale_session(
                &session.reclaim(),
                session.as_ref(),
                &session.candidate,
            )
            .await;
            match expected {
                None => assert!(result.is_ok(), "{result:?}"),
                Some(cause) => {
                    let error = result.expect_err(cause).to_string();
                    assert!(error.contains(cause), "{error}");
                    assert!(error.contains(&session.process.process_uuid.to_string()), "{error}");
                }
            }
        }
    }

    /// Without an answer of the adapter only a kill that was recorded with a proven end gets its STOP.
    #[tokio::test]
    async fn mt172_a_recorded_kill_without_an_answer_counts_only_with_a_proven_end() {
        for (same_operation, end_proven, expected) in [
            (true, None, None),
            (true, Some(false), None),
            (false, Some(true), None),
            (true, Some(true), Some(LedgerEventKind::Stop)),
        ] {
            let mut session = OneSession::new(Err(KillError::new("adapter unreachable")), true);
            let process = &mut Arc::get_mut(&mut session).expect("one owner").process;
            let mut operation = serde_json::json!({
                "kill_operation_uuid": process.reclaim_claim.kill_operation_uuid,
                "status": "succeeded",
            });
            if !same_operation {
                operation["kill_operation_uuid"] = serde_json::json!(Uuid::now_v7());
            }
            if let Some(end_proven) = end_proven {
                operation["end_proven"] = serde_json::json!(end_proven);
            }
            process.metadata_jsonb =
                serde_json::json!({ "reclaim_last_kill_operation": operation });

            let report = session
                .reclaim()
                .run_restart_orphan_session(
                    &session.candidate.resource_scope,
                    "session-a",
                    Uuid::now_v7(),
                    &session.candidate.authorized_process_uuids,
                )
                .await
                .expect("a pass without an answer completes");
            let reclaimed = &report.processes_reclaimed[0];
            let case = format!("same operation: {same_operation}, end proven: {end_proven:?}");
            assert_eq!(reclaimed.stop_event_kind, expected, "{case}");
            match (&reclaimed.kill_result, expected) {
                (ScopedKillOutcome::Killed, Some(_)) => {}
                (ScopedKillOutcome::Failed { error }, None) => assert!(
                    error.contains("not proven") && error.contains("adapter unreachable"),
                    "{case}: {error}"
                ),
                (other, _) => panic!("{case}: {other:?}"),
            }
        }
    }

    /// The sweep writes the STOP of one process and the kill of the other fails, or the sweep cannot
    /// advance. The run after it then claims nothing. Neither pass may call that a success.
    #[tokio::test]
    async fn mt172_a_process_left_open_by_the_sweep_is_a_failure_of_its_pass() {
        type Status = Result<ReclaimKillOperationStatus, KillError>;
        let succeeded: Status = Ok(ReclaimKillOperationStatus::Succeeded);
        let open: Status = Ok(ReclaimKillOperationStatus::Unknown);
        let refused: Status = Err(KillError::new("adapter unreachable"));
        for (status, kill_fails, expected) in [
            (succeeded.clone(), false, None),
            (succeeded, true, Some("kill refused")),
            (open, false, Some("its kill operation is unknown")),
            (refused, false, Some("adapter unreachable")),
        ] {
            let new_session = || {
                let session = OneSession::new(status.clone(), false);
                session.kill_fails.store(kill_fails, Ordering::SeqCst);
                let swept = session.sweep_one();
                let left_open = if kill_fails { session.process.process_uuid } else { swept };
                (session, left_open.to_string())
            };

            let (session, left_open) = new_session();
            let stale = reconcile_and_reclaim_stale_session(
                &session.reclaim(),
                session.as_ref(),
                &session.candidate,
            )
            .await;
            match expected {
                None => assert!(stale.is_ok(), "{stale:?}"),
                Some(cause) => {
                    let error = stale.expect_err(cause).to_string();
                    assert!(error.contains(cause) && error.contains(&left_open), "{error}");
                }
            }

            let (session, left_open) = new_session();
            let mut failures = LastingFailures::default();
            let report = reconcile_restart_orphans_again(
                &session.reclaim(),
                session.as_ref(),
                RestartOrphanReconcileErrorPolicy::AbortOnFirstError,
                &|| false,
                &mut failures,
            )
            .await
            .expect("an open process does not end the pass");
            let key = Some(format!("reclaim {}", candidate_key(&session.candidate)));
            match expected {
                None => {
                    assert!(report.sweep_reclaim_errors.is_empty(), "{report:?}");
                    assert!(failures.0.is_empty());
                }
                Some(cause) => {
                    assert_eq!(report.sweep_reclaim_errors.len(), 1, "{report:?}");
                    let error = &report.sweep_reclaim_errors[0];
                    assert!(error.contains(cause) && error.contains(&left_open), "{error}");
                    assert_eq!(failures.0.get(&key).map(|(_, count)| *count), Some(1));
                }
            }
            if kill_fails {
                // The next pass has a new list and claims the open process. Its failure is the same.
                let shutdown_rx = watch::channel(false).1;
                run_periodic_restart_pass(&session.reclaim(), session.as_ref(), &shutdown_rx, &mut failures)
                    .await;
                assert_eq!(failures.0.get(&key).map(|(_, count)| *count), Some(2));
            }
        }
    }

    /// The passes of the periodic task share one count, so a lasting error is logged at powers of two.
    #[tokio::test]
    async fn mt172_the_restart_passes_count_a_lasting_failure_until_it_is_over() {
        let session = OneSession::new(Ok(ReclaimKillOperationStatus::Succeeded), false);
        let reclaim = session.reclaim();
        let (_shutdown, shutdown_rx) = watch::channel(false);
        let mut failures = LastingFailures::default();
        let counts = |failures: &LastingFailures| {
            let mut counts: Vec<(Option<String>, u64)> =
                failures.0.iter().map(|(key, (_, count))| (key.clone(), *count)).collect();
            counts.sort();
            counts
        };
        let rows = Some("in-process rows".to_owned());
        let process = Some(format!("reclaim {}", candidate_key(&session.candidate)));

        session.kill_fails.store(true, Ordering::SeqCst);
        session.rows_fail.store(true, Ordering::SeqCst);
        for pass in 1..=3 {
            run_periodic_restart_pass(&reclaim, session.as_ref(), &shutdown_rx, &mut failures).await;
            assert_eq!(counts(&failures), [(rows.clone(), pass), (process.clone(), pass)]);
        }
        session.scan_fails.store(true, Ordering::SeqCst);
        run_periodic_restart_pass(&reclaim, session.as_ref(), &shutdown_rx, &mut failures).await;
        assert_eq!(
            counts(&failures),
            [(None, 1), (rows.clone(), 3), (process.clone(), 3)],
            "a failed scan ends no other failure"
        );
        session.scan_fails.store(false, Ordering::SeqCst);
        session.rows_fail.store(false, Ordering::SeqCst);
        run_periodic_restart_pass(&reclaim, session.as_ref(), &shutdown_rx, &mut failures).await;
        assert_eq!(counts(&failures), [(process, 4)]);
        session.kill_fails.store(false, Ordering::SeqCst);
        run_periodic_restart_pass(&reclaim, session.as_ref(), &shutdown_rx, &mut failures).await;
        assert!(failures.0.is_empty(), "every failure is over");
    }

    #[test]
    fn production_kill_identity_is_bound_to_all_five_scope_fields() {
        for predicate in [
            "owner_account_id = $owner_account_id",
            "actor_principal_id = $actor_principal_id",
            "authenticated_session_id = $authenticated_session_id",
            "access_space_id = $access_space_id",
            "workspace_id = $workspace_id",
        ] {
            assert!(
                LOAD_PRODUCTION_KILL_IDENTITY.contains(predicate),
                "the kill identity must be read with {predicate}"
            );
        }
        let statement =
            LOAD_PRODUCTION_KILL_IDENTITY.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            statement.ends_with(
                "FROM ONLY $record WHERE owner_account_id = $owner_account_id \
                 AND actor_principal_id = $actor_principal_id \
                 AND authenticated_session_id = $authenticated_session_id \
                 AND access_space_id = $access_space_id \
                 AND workspace_id = $workspace_id;"
            ),
            "all five conditions must hold together: {statement}"
        );
    }
}
