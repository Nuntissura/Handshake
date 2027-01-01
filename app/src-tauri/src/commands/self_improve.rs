//! MT-155 Tauri IPC for the self-improvement loop.
//!
//! The IPC surface delegates to `handshake_core::self_improve::ipc::LoopIpcState`
//! and exposes:
//!
//! - `kernel_self_improve_status`        — read-only projection
//! - `kernel_self_improve_pause`         — operator-driven pause (typed receipt)
//! - `kernel_self_improve_unpause`       — clear an existing pause (rationale required)
//! - `kernel_self_improve_review_pending` — list pending promotion-review tickets
//! - `kernel_self_improve_approve_promotion` — operator approve via gate
//! - `kernel_self_improve_reject_promotion` — operator reject via gate
//!
//! All mutating commands flow through `LoopIpcState` which records typed
//! `FR-EVT-LOOP-*` / `FR-EVT-PROMOTION-DECISION` receipts. Pause + unpause
//! semantics are sticky and cross-thread safe (the underlying state uses
//! `RwLock`). Errors are surfaced as JSON strings so the frontend can render
//! them.

use std::sync::Arc;

use handshake_core::self_improve::ipc::{
    LoopIpcError, LoopIpcState, LoopStatusSnapshot, PauseReceipt, UnpauseReceipt,
};
use handshake_core::self_improve::iteration::OperatorId;
use handshake_core::self_improve::promotion_gate_adapter::{
    GateError, PromotionApproval, PromotionGateSubmitter, PromotionRejection, PromotionRequest,
    PromotionStatus, PromotionTicket,
};
use tauri::State;
use uuid::Uuid;

pub const KERNEL_SELF_IMPROVE_STATUS_IPC_CHANNEL: &str = "kernel_self_improve_status";
pub const KERNEL_SELF_IMPROVE_PAUSE_IPC_CHANNEL: &str = "kernel_self_improve_pause";
pub const KERNEL_SELF_IMPROVE_UNPAUSE_IPC_CHANNEL: &str = "kernel_self_improve_unpause";
pub const KERNEL_SELF_IMPROVE_REVIEW_PENDING_IPC_CHANNEL: &str =
    "kernel_self_improve_review_pending";
pub const KERNEL_SELF_IMPROVE_APPROVE_PROMOTION_IPC_CHANNEL: &str =
    "kernel_self_improve_approve_promotion";
pub const KERNEL_SELF_IMPROVE_REJECT_PROMOTION_IPC_CHANNEL: &str =
    "kernel_self_improve_reject_promotion";

/// Tauri-managed state for the self-improvement loop. Holds the
/// `LoopIpcState` (typed pause/unpause/review surface) plus an optional
/// `PromotionGateSubmitter` binding. When the gate binding is absent the
/// approve command returns a typed `GateUnavailable` error; the loop is
/// still inspectable + pausable.
pub struct SelfImproveIpcState {
    pub loop_state: Arc<LoopIpcState>,
    pub gate: Option<Arc<dyn PromotionGateSubmitter + Send + Sync>>,
}

impl Default for SelfImproveIpcState {
    fn default() -> Self {
        Self {
            loop_state: Arc::new(LoopIpcState::new(25)),
            gate: None,
        }
    }
}

impl SelfImproveIpcState {
    /// Construct from an explicit `LoopIpcState` so production wiring can
    /// share the same instance the scheduler holds. `initial_budget` is the
    /// 24h iteration cap (HBR-SWARM-002).
    pub fn new(loop_state: Arc<LoopIpcState>) -> Self {
        Self {
            loop_state,
            gate: None,
        }
    }

    /// Bind the production `PromotionGateSubmitter`. When absent the
    /// approve command returns `GateUnavailable`.
    pub fn with_gate(mut self, gate: Arc<dyn PromotionGateSubmitter + Send + Sync>) -> Self {
        self.gate = Some(gate);
        self
    }
}

fn ipc_error_to_string(err: LoopIpcError) -> String {
    serde_json::to_string(&err).unwrap_or_else(|_| err.to_string())
}

fn gate_error_to_string(err: GateError) -> String {
    serde_json::to_string(&err).unwrap_or_else(|_| err.to_string())
}

#[tauri::command]
pub async fn kernel_self_improve_status(
    state: State<'_, SelfImproveIpcState>,
) -> Result<LoopStatusSnapshot, String> {
    let _ = KERNEL_SELF_IMPROVE_STATUS_IPC_CHANNEL;
    Ok(state.loop_state.status())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_self_improve_pause(
    rationale: String,
    state: State<'_, SelfImproveIpcState>,
) -> Result<PauseReceipt, String> {
    let _ = KERNEL_SELF_IMPROVE_PAUSE_IPC_CHANNEL;
    state
        .loop_state
        .pause(rationale)
        .map_err(ipc_error_to_string)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_self_improve_unpause(
    rationale: String,
    state: State<'_, SelfImproveIpcState>,
) -> Result<UnpauseReceipt, String> {
    let _ = KERNEL_SELF_IMPROVE_UNPAUSE_IPC_CHANNEL;
    state
        .loop_state
        .unpause(rationale)
        .map_err(ipc_error_to_string)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_self_improve_review_pending(
    limit: u32,
    state: State<'_, SelfImproveIpcState>,
) -> Result<Vec<PromotionRequest>, String> {
    let _ = KERNEL_SELF_IMPROVE_REVIEW_PENDING_IPC_CHANNEL;
    Ok(state.loop_state.list_pending_reviews(limit))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_self_improve_approve_promotion(
    iteration_id: Uuid,
    operator_id: String,
    rationale: String,
    state: State<'_, SelfImproveIpcState>,
) -> Result<PromotionApproval, String> {
    let _ = KERNEL_SELF_IMPROVE_APPROVE_PROMOTION_IPC_CHANNEL;
    let Some(gate) = state.gate.clone() else {
        return Err(serde_json::to_string(&GateError::Io {
            message: "promotion gate unavailable; bind a PromotionGateSubmitter on boot"
                .to_string(),
        })
        .unwrap_or_else(|_| "promotion gate unavailable".to_string()));
    };
    state
        .loop_state
        .approve_promotion(gate, iteration_id, OperatorId::new(operator_id), rationale)
        .map_err(ipc_error_to_string)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_self_improve_reject_promotion(
    iteration_id: Uuid,
    operator_id: String,
    rationale: String,
    state: State<'_, SelfImproveIpcState>,
) -> Result<PromotionRejection, String> {
    let _ = KERNEL_SELF_IMPROVE_REJECT_PROMOTION_IPC_CHANNEL;
    state
        .loop_state
        .reject_promotion(iteration_id, OperatorId::new(operator_id), rationale)
        .map_err(ipc_error_to_string)
}

/// Production helper exposed so the orchestrator can register a pending
/// review without going through a Tauri command. Used by the loop scheduler
/// (MT-156) once a `PromotionRequest` has been submitted to the gate.
pub fn submit_for_review(
    state: &SelfImproveIpcState,
    request: PromotionRequest,
    ticket: PromotionTicket,
) -> Result<(), String> {
    state
        .loop_state
        .submit_for_review(request, ticket)
        .map_err(ipc_error_to_string)
}

/// Production helper that lets the scheduler emit a Goodhart-driven pause
/// receipt directly (it carries `PauseReason::MonotonicGapWidening`).
pub fn pause_with_reason(
    state: &SelfImproveIpcState,
    reason: handshake_core::self_improve::goodhart_sentinel::PauseReason,
) -> Result<PauseReceipt, String> {
    state
        .loop_state
        .pause_with_reason(reason)
        .map_err(ipc_error_to_string)
}
