//! Stealth Reference Window IPC.
//!
//! Read commands are backed by the shared embedded SurrealDB AtelierStore and
//! EventLedger handle. There is no in-memory success path: if the authority
//! cannot initialize, commands return a typed error instead of
//! pretending that stealth-ref state is durable.

use handshake_core::atelier::{
    stealth_window::{ContentRef, ResolvedContentRef, StealthRefStatus, StealthReferenceWindow},
    AtelierStore,
};
use tauri::State;
use uuid::Uuid;

const STEALTH_REF_DENIED: &str = "stealth_ref_denied";

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StealthRefListWindowsRequest {
    pub session_token: Option<String>,
    pub status: Option<StealthRefStatus>,
    pub limit: Option<i64>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StealthRefListRefsRequest {
    pub session_token: Option<String>,
    pub window_ref_id: Uuid,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StealthRefResolveRefRequest {
    pub session_token: Option<String>,
    pub window_ref_id: Uuid,
    pub ref_id: Uuid,
}

enum StealthRefBackend {
    Unavailable { reason: String },
    Surreal { store: AtelierStore },
}

pub struct StealthRefIpcState {
    backend: StealthRefBackend,
}

impl Default for StealthRefIpcState {
    fn default() -> Self {
        Self {
            backend: StealthRefBackend::Unavailable {
                reason: "embedded SurrealDB stealth-ref authority has not initialized".to_string(),
            },
        }
    }
}

impl StealthRefIpcState {
    pub fn with_store(store: AtelierStore) -> Self {
        Self {
            backend: StealthRefBackend::Surreal { store },
        }
    }

    fn store(&self) -> Result<AtelierStore, String> {
        match &self.backend {
            StealthRefBackend::Unavailable { reason } => {
                Err(format!("stealth_ref_surreal_unavailable: {reason}"))
            }
            StealthRefBackend::Surreal { store } => Ok(store.clone()),
        }
    }

    fn authenticated_actor(session_token: Option<&str>) -> Result<String, String> {
        handshake_core::api::stage::authenticate_native_session_token(session_token)
            .map(|session| session.actor_id)
            .map_err(|_| STEALTH_REF_DENIED.to_owned())
    }

    async fn assert_window_owner(
        store: &AtelierStore,
        actor_id: &str,
        window_ref_id: Uuid,
    ) -> Result<(), String> {
        let window = store
            .get_stealth_window(window_ref_id)
            .await
            .map_err(|_| STEALTH_REF_DENIED.to_owned())?;
        if window.owner_actor != actor_id {
            return Err(STEALTH_REF_DENIED.to_owned());
        }
        Ok(())
    }

    async fn list_windows(
        &self,
        session_token: Option<&str>,
        status: Option<StealthRefStatus>,
        limit: Option<i64>,
    ) -> Result<Vec<StealthReferenceWindow>, String> {
        let actor_id = Self::authenticated_actor(session_token)?;
        let store = self.store()?;
        store
            .list_stealth_windows(&actor_id, status, limit.unwrap_or(100))
            .await
            .map_err(|error| error.to_string())
    }

    async fn list_refs(
        &self,
        session_token: Option<&str>,
        window_ref_id: Uuid,
    ) -> Result<Vec<ContentRef>, String> {
        let actor_id = Self::authenticated_actor(session_token)?;
        let store = self.store()?;
        Self::assert_window_owner(&store, &actor_id, window_ref_id).await?;
        store
            .list_stealth_refs(window_ref_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn resolve_ref(
        &self,
        session_token: Option<&str>,
        window_ref_id: Uuid,
        ref_id: Uuid,
    ) -> Result<ResolvedContentRef, String> {
        let actor_id = Self::authenticated_actor(session_token)?;
        let store = self.store()?;
        Self::assert_window_owner(&store, &actor_id, window_ref_id).await?;
        store
            .resolve_stealth_ref(window_ref_id, ref_id)
            .await
            .map_err(|error| error.to_string())
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_stealth_ref_list_windows(
    request: StealthRefListWindowsRequest,
    state: State<'_, StealthRefIpcState>,
) -> Result<Vec<StealthReferenceWindow>, String> {
    state
        .list_windows(
            request.session_token.as_deref(),
            request.status,
            request.limit,
        )
        .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_stealth_ref_list_refs(
    request: StealthRefListRefsRequest,
    state: State<'_, StealthRefIpcState>,
) -> Result<Vec<ContentRef>, String> {
    state
        .list_refs(request.session_token.as_deref(), request.window_ref_id)
        .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_stealth_ref_resolve_ref(
    request: StealthRefResolveRefRequest,
    state: State<'_, StealthRefIpcState>,
) -> Result<ResolvedContentRef, String> {
    state
        .resolve_ref(
            request.session_token.as_deref(),
            request.window_ref_id,
            request.ref_id,
        )
        .await
}
