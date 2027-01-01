//! MT-121: Tauri IPC surface for the per-session distillation flag.
//!
//! Two commands:
//!   - kernel_session_mark_for_distillation(session_id, flag,
//!     operator_signature)
//!   - kernel_session_get_distill_flag(session_id)
//!
//! Both commands dispatch through a Tauri-managed
//! [`SessionDistillState`] that holds the production
//! `handshake_core::distillation::session_flag::InMemorySessionFlagStore`
//! (the in-module SessionFlagStore impl declared by MT-121). Operator
//! marks are durable for the lifetime of the Tauri process; default-deny
//! is preserved (read returns `false` for sessions that have never been
//! marked).

use std::sync::Arc;

use handshake_core::distillation::session_flag::{
    get_distill_flag, mark_for_distillation, InMemorySessionFlagStore, SessionFlagError,
    SessionFlagStore,
};
use serde::{Deserialize, Serialize};
use tauri::State;

pub const KERNEL_SESSION_MARK_FOR_DISTILLATION_IPC_CHANNEL: &str =
    "kernel_session_mark_for_distillation";
pub const KERNEL_SESSION_GET_DISTILL_FLAG_IPC_CHANNEL: &str = "kernel_session_get_distill_flag";

/// Tauri-managed state holding the active `SessionFlagStore`. The
/// process-level default uses `InMemorySessionFlagStore`; the field
/// type is `Arc<dyn SessionFlagStore + Send + Sync>` so callers can
/// substitute a Postgres-backed store at app construction time without
/// modifying this module.
pub struct SessionDistillState {
    store: Arc<dyn SessionFlagStore + Send + Sync>,
}

impl SessionDistillState {
    pub fn new(store: Arc<dyn SessionFlagStore + Send + Sync>) -> Self {
        Self { store }
    }

    pub fn in_memory() -> Self {
        Self {
            store: Arc::new(InMemorySessionFlagStore::default()),
        }
    }

    pub fn store(&self) -> &(dyn SessionFlagStore + Send + Sync) {
        self.store.as_ref()
    }
}

impl Default for SessionDistillState {
    fn default() -> Self {
        Self::in_memory()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMarkForDistillationRequestIpc {
    pub session_id: String,
    pub flag: bool,
    pub operator_signature: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFlagWriteReceiptIpc {
    pub session_id: String,
    pub previous_flag: bool,
    pub new_flag: bool,
    pub operator_signature: String,
    pub event_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionGetDistillFlagRequestIpc {
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDistillFlagResultIpc {
    pub session_id: String,
    pub distill_corpus: bool,
    pub event_type: String,
}

#[tauri::command]
pub async fn kernel_session_mark_for_distillation(
    request: SessionMarkForDistillationRequestIpc,
    state: State<'_, SessionDistillState>,
) -> Result<SessionFlagWriteReceiptIpc, String> {
    let _ = KERNEL_SESSION_MARK_FOR_DISTILLATION_IPC_CHANNEL;
    session_mark_for_distillation(request, state.store())
}

#[tauri::command]
pub async fn kernel_session_get_distill_flag(
    request: SessionGetDistillFlagRequestIpc,
    state: State<'_, SessionDistillState>,
) -> Result<SessionDistillFlagResultIpc, String> {
    let _ = KERNEL_SESSION_GET_DISTILL_FLAG_IPC_CHANNEL;
    session_get_distill_flag(request, state.store())
}

pub fn session_mark_for_distillation(
    request: SessionMarkForDistillationRequestIpc,
    store: &(dyn SessionFlagStore + Send + Sync),
) -> Result<SessionFlagWriteReceiptIpc, String> {
    if request.session_id.trim().is_empty() {
        return Err(map_err(SessionFlagError::EmptySessionId));
    }
    if request.operator_signature.trim().is_empty() {
        return Err(map_err(SessionFlagError::EmptySignature));
    }
    let now_utc = chrono::Utc::now().to_rfc3339();
    let record = mark_for_distillation(
        store,
        request.session_id.trim(),
        request.flag,
        request.operator_signature.trim(),
        &now_utc,
    )
    .map_err(map_err)?;
    Ok(SessionFlagWriteReceiptIpc {
        session_id: record.session_id,
        previous_flag: record.previous_flag,
        new_flag: record.new_flag,
        operator_signature: record.operator_signature,
        event_type: "FR-EVT-DISTILL-SESSION-FLAG-WRITE".to_string(),
    })
}

pub fn session_get_distill_flag(
    request: SessionGetDistillFlagRequestIpc,
    store: &(dyn SessionFlagStore + Send + Sync),
) -> Result<SessionDistillFlagResultIpc, String> {
    if request.session_id.trim().is_empty() {
        return Err(map_err(SessionFlagError::EmptySessionId));
    }
    let flag = get_distill_flag(store, request.session_id.trim()).map_err(map_err)?;
    Ok(SessionDistillFlagResultIpc {
        session_id: request.session_id,
        distill_corpus: flag,
        event_type: "FR-EVT-DISTILL-SESSION-FLAG-READ".to_string(),
    })
}

fn map_err(error: SessionFlagError) -> String {
    error.to_string()
}
