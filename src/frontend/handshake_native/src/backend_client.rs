//! Backend HTTP client. Reuses the EXISTING handshake_core backend over its real HTTP API
//! (GET /health, GET/PUT /workspaces/:id/workbench/layout) — the native app never starts or embeds
//! the backend; it assumes it is running. Deserializes via serde_json::Value to avoid a build
//! dependency on the handshake_core crate.

use crate::error::AppError;
pub(crate) mod companion;
use crate::layout_persistence::{LayoutError, LayoutTransport};
use crate::settings_dialog::{
    CloudAccessSnapshot, CloudByokRow, CloudCliAuthStatus, CloudCliLoginState, CloudCliRow,
};
use crate::user_manual_pane::{
    UserManualNavigation, UserManualPageContent, UserManualResultCell,
    UserManualSearchResponse, UserManualTransport,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;

/// handshake_core listens here (hardcoded in handshake_core/src/main.rs).
pub const BACKEND_BASE_URL: &str = "http://127.0.0.1:37501";

#[derive(Clone)]
pub struct SwarmLaneDiagnosticsClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl SwarmLaneDiagnosticsClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            runtime,
            authenticated_context: None,
        }
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn latest_request(&self) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/swarm/model-lanes/diagnostics/latest", self.base_url),
            body: None,
        }
    }

    pub fn run_request(&self, run_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/swarm/model-lanes/diagnostics/{}", self.base_url, run_id),
            body: None,
        }
    }

    /// Construct an owned latest request without spawning it.
    pub fn latest_request_future(
        &self,
        cell: crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsCell,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.request_future(self.latest_request(), None, cell)
    }

    /// Construct an owned run request without borrowing the client or run identifier.
    pub fn run_request_future(
        &self,
        run_id: &str,
        cell: crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsCell,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.request_future(
            self.run_request(run_id),
            Some(run_id.to_owned()),
            cell,
        )
    }

    fn request_future(
        &self,
        spec: RequestSpec,
        requested_run: Option<String>,
        cell: crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsCell,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivery = Arc::downgrade(&cell);
        async move {
            use crate::diagnostics::gui_events::{
                record_gui_observation, GuiDiagnosticOperation, GuiDiagnosticPhase,
            };
            let result =
                fetch_swarm_lane_diagnostics(&client, account, &spec.url, requested_run.as_deref())
                    .await;
            let phase = match &result {
                Ok(_) => GuiDiagnosticPhase::Completed,
                Err((phase, _)) => *phase,
            };
            record_gui_observation(GuiDiagnosticOperation::SwarmLaneDiagnosticsFetch, phase);
            if let Some(cell) = delivery.upgrade() {
                if let Ok(mut slot) = cell.lock() {
                    *slot = Some(result.map_err(|(_, error)| error.to_string()));
                };
            }
        }
    }
}

impl crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsTransport for SwarmLaneDiagnosticsClient {
    fn fetch_latest(&self, cell: crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsCell) {
        self.runtime.spawn(self.latest_request_future(cell));
    }

    fn fetch_run(&self, run_id: &str, cell: crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsCell) {
        self.runtime.spawn(self.run_request_future(run_id, cell));
    }
}

async fn fetch_swarm_lane_diagnostics(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    requested_run: Option<&str>,
) -> Result<
    crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsProjection,
    (crate::diagnostics::gui_events::GuiDiagnosticPhase, AppError),
> {
    use crate::diagnostics::gui_events::GuiDiagnosticPhase::{Failed, Rejected};
    use crate::local_account::{AuthenticatedRequest, AuthenticatedRequestError};
    use crate::swarm_lane_diagnostics::{decode_projection_for_native_surface, validate_requested_run};

    let context = account
        .ok_or_else(|| (Rejected, AppError::Http("Account login required".to_owned())))?;
    let request = client.get(url).timeout(Duration::from_secs(5));
    let response = AuthenticatedRequest::new(client.clone(), Some(context.clone()), request)
        .send_classified()
        .await
        .map_err(|error| match error {
            AuthenticatedRequestError::Rejected(message) => (Rejected, AppError::Http(message)),
            AuthenticatedRequestError::Transport(message) => (Failed, AppError::Http(message)),
        })?;
    let status = response.status();
    if !status.is_success() {
        let phase = if matches!(status.as_u16(), 401 | 403) {
            Rejected
        } else {
            Failed
        };
        return Err((phase, AppError::Http(format!("GET non-success status {status}"))));
    }
    let value = canvas_response_json(&context, response)
        .await
        .map_err(|error| (Rejected, error))?;
    let projection = decode_projection_for_native_surface(value)
        .map_err(|error| (Rejected, AppError::Parse(error)))?;
    validate_requested_run(&projection, requested_run)
        .map_err(|error| (Rejected, AppError::Parse(error)))?;
    Ok(projection)
}

/// Retained unchanged across an unknown POST outcome and its canonical reconciliation.
#[derive(Clone, serde::Serialize)]
pub struct ArgusActionReceiptEnvelope {
    pub diagnostics_session_id: uuid::Uuid,
    pub action_id: String,
    pub action: String,
    pub connection_id: String,
    pub agent_id: String,
    pub agent_label: String,
    pub window_id: String,
    pub author_id: String,
    pub before_revision: u64,
    pub after_revision: Option<u64>,
    pub status: String,
    pub proof: String,
}

impl ArgusActionReceiptEnvelope {
    pub fn sign(&mut self, key: &[u8; 32]) -> Result<(), AppError> {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        self.validate()?;
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
            .map_err(|_| AppError::Parse("Invalid Argus signing key".to_owned()))?;
        for value in [
            self.diagnostics_session_id.to_string(),
            self.action_id.clone(),
            self.action.clone(),
            self.connection_id.clone(),
            self.agent_id.clone(),
            self.agent_label.clone(),
            self.window_id.clone(),
            self.author_id.clone(),
            self.before_revision.to_string(),
            self.after_revision.map(|value| value.to_string()).unwrap_or_default(),
            self.status.clone(),
        ] {
            mac.update(&(value.len() as u64).to_le_bytes());
            mac.update(value.as_bytes());
        }
        self.proof = hex::encode(mac.finalize().into_bytes());
        Ok(())
    }

    fn action_uuid(&self) -> Result<uuid::Uuid, AppError> {
        self.action_id
            .strip_prefix("argus-action-")
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            .ok_or_else(|| AppError::Parse("Invalid Argus action UUID".to_owned()))
    }

    fn validate(&self) -> Result<(), AppError> {
        let identifier = |value: &str, max: usize| {
            !value.is_empty() && value.len() <= max && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':')
            })
        };
        let graphic = |value: &str, max: usize| {
            !value.is_empty() && value.len() <= max && value.bytes().all(|byte| byte.is_ascii_graphic())
        };
        if self.diagnostics_session_id.is_nil()
            || !identifier(&self.action_id, 96)
            || !identifier(&self.connection_id, 96)
            || !identifier(&self.agent_id, 96)
            || !graphic(&self.agent_label, 96)
            || !graphic(&self.window_id, 96)
            || !graphic(&self.author_id, 256)
            || !matches!(self.action.as_str(), "argus.click" | "argus.set_value" | "argus.show_context_menu")
            || !matches!(self.status.as_str(), "applied" | "failed")
            || (self.status == "applied" && !self.after_revision.is_some_and(|after| after > self.before_revision))
            || self.after_revision.is_some_and(|after| after < self.before_revision)
        {
            return Err(AppError::Parse("Invalid sanitized Argus action receipt".to_owned()));
        }
        self.action_uuid()?;
        Ok(())
    }

    fn canonical_payload(&self) -> Value {
        serde_json::json!({
            "kind": "argus_action_receipt",
            "action_id": self.action_id,
            "action": self.action,
            "connection_id": self.connection_id,
            "agent_id": self.agent_id,
            "agent_label": self.agent_label,
            "diagnostics_session_id": self.diagnostics_session_id,
            "window_id": self.window_id,
            "author_id": self.author_id,
            "before_revision": self.before_revision,
            "after_revision": self.after_revision,
            "status": self.status,
            "authority_source": "embedded_surrealdb_kernel_event_ledger",
        })
    }
}

#[derive(Debug, Clone)]
pub struct ArgusActionDurabilityRecord {
    pub event_ledger_event_id: String,
    pub flight_recorder_event_id: Option<uuid::Uuid>,
    pub flight_recorder_mirrored: Option<bool>,
    pub durable: bool,
    pub reconciled: bool,
}

#[derive(serde::Deserialize)]
struct ArgusActionDurabilityAck {
    event_ledger_event_id: String,
    flight_recorder_event_id: Option<uuid::Uuid>,
    flight_recorder_mirrored: bool,
    durable: bool,
}

#[derive(Clone)]
pub struct ArgusActionReceiptClient {
    client: reqwest::Client,
    base_url: String,
    authenticated_context: AccountContext,
    workspace_id: Option<String>,
}

impl ArgusActionReceiptClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            authenticated_context: None,
            workspace_id: None,
        }
    }

    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn with_workspace_id(mut self, workspace_id: &str) -> Self {
        self.workspace_id = Some(workspace_id.to_owned());
        self
    }

    pub fn has_same_active_authority(&self, other: &Self) -> bool {
        self.base_url == other.base_url && self.workspace_id == other.workspace_id
            && self.authenticated_context.as_ref().zip(other.authenticated_context.as_ref())
                .is_some_and(|(left, right)| left.is_active() && right.is_active() && Arc::ptr_eq(left, right))
    }

    /// One POST only. An error may be an unknown outcome; retain the envelope and reconcile it.
    pub async fn persist(&self, envelope: &ArgusActionReceiptEnvelope) -> Result<ArgusActionDurabilityRecord, AppError> {
        envelope.validate()?;
        self.canonical_payload(envelope)?;
        if envelope.proof.len() != 64 || !envelope.proof.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(AppError::Parse("Invalid Argus receipt proof".to_owned()));
        }
        let account = self.authenticated_context.clone()
            .ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
        let response = send_canvas_request(
            &self.client,
            Some(account.clone()),
            self.client.post(format!("{}/internal-diagnostics/argus/action-receipt", self.base_url))
                .timeout(Duration::from_secs(5)).json(envelope),
        ).await?;
        let status = response.status();
        if !status.is_success() {
            // The words of the backend for a watcher that it does not know, as after its restart.
            if status == reqwest::StatusCode::BAD_REQUEST && response.text().await.is_ok_and(|text| {
                text.contains("Argus receipt is not bound to an active diagnostics session")
            }) {
                crate::internal_diagnostics::check_watcher_connection_now();
            }
            return Err(AppError::Http(format!("POST non-success status {status}")));
        }
        let value = canvas_response_json(&account, response).await?;
        let ack: ArgusActionDurabilityAck = serde_json::from_value(value)
            .map_err(|_| AppError::Parse("Invalid Argus durability acknowledgement".to_owned()))?;
        if !ack.durable || ack.event_ledger_event_id.is_empty()
            || ack.flight_recorder_mirrored != ack.flight_recorder_event_id.is_some()
            || ack.flight_recorder_event_id.is_some_and(|id| Some(id) != envelope.action_uuid().ok())
        {
            return Err(AppError::Parse("Inconsistent Argus durability acknowledgement".to_owned()));
        }
        let canonical = self.reconcile(envelope).await?
            .ok_or_else(|| AppError::Parse("Argus acknowledgement has no canonical receipt".to_owned()))?;
        if canonical.event_ledger_event_id != ack.event_ledger_event_id {
            return Err(AppError::Parse("Argus acknowledgement event ID mismatch".to_owned()));
        }
        Ok(ArgusActionDurabilityRecord {
            event_ledger_event_id: ack.event_ledger_event_id,
            flight_recorder_event_id: ack.flight_recorder_event_id,
            flight_recorder_mirrored: Some(ack.flight_recorder_mirrored),
            durable: ack.durable,
            reconciled: false,
        })
    }

    /// Read the exact authenticated aggregate before considering a retry; never re-enqueue the action.
    pub async fn reconcile(&self, envelope: &ArgusActionReceiptEnvelope) -> Result<Option<ArgusActionDurabilityRecord>, AppError> {
        envelope.validate()?;
        let expected = self.canonical_payload(envelope)?;
        let value = get_json(
            &self.client,
            self.authenticated_context.clone(),
            &format!("{}/kernel/events/aggregates/argus_action/{}", self.base_url, envelope.action_id),
            &[],
        ).await?;
        let rows = value.as_array()
            .ok_or_else(|| AppError::Parse("Invalid Argus aggregate response".to_owned()))?;
        let key = format!("argus-action-receipt:{}:{}", envelope.diagnostics_session_id, envelope.action_id);
        let mut matched = None;
        for row in rows {
            if row["aggregate_type"] != "argus_action" || row["aggregate_id"] != envelope.action_id {
                return Err(AppError::Parse("Argus aggregate identity mismatch".to_owned()));
            }
            if matched.is_some() || row["source_component"] != "handshake_native_argus"
                || row["correlation_id"] != envelope.action_id || row["payload"] != expected
                || row["idempotency_key"] != key
                || row["event_type"] != "TOOL_RESULT_RECORDED"
                || !canonical_argus_actor(&row["actor"])
                || row["kernel_task_run_id"] != format!("argus:{}", envelope.connection_id)
                || row["session_run_id"] != format!("argus:{}", envelope.connection_id)
            {
                return Err(AppError::Parse("Argus canonical receipt conflict".to_owned()));
            }
            let event_id = row["event_id"].as_str().filter(|id| !id.is_empty())
                .ok_or_else(|| AppError::Parse("Argus canonical event ID missing".to_owned()))?;
            matched = Some(ArgusActionDurabilityRecord {
                event_ledger_event_id: event_id.to_owned(),
                flight_recorder_event_id: None,
                flight_recorder_mirrored: None,
                durable: true,
                reconciled: true,
            });
        }
        Ok(matched)
    }

    fn canonical_payload(&self, envelope: &ArgusActionReceiptEnvelope) -> Result<Value, AppError> {
        let account = self.authenticated_context.as_ref()
            .filter(|account| account.is_active())
            .ok_or_else(|| AppError::Http("Active account login required".to_owned()))?;
        let workspace = self.workspace_id.as_deref().filter(|workspace| !workspace.is_empty())
            .ok_or_else(|| AppError::Parse("Argus receipt workspace is not bound".to_owned()))?;
        let mut payload = envelope.canonical_payload();
        payload["owner_account_id"] = Value::String(account.account_id.clone());
        payload["actor_principal_id"] = Value::String(account.principal_id.clone());
        payload["authenticated_session_id"] = Value::String(account.session_id.clone());
        payload["access_space_id"] = Value::String(account.access_space_id.clone());
        payload["workspace_id"] = Value::String(workspace.to_owned());
        Ok(payload)
    }
}

fn canonical_argus_actor(actor: &Value) -> bool {
    actor.as_object().is_some_and(|object| {
        object.len() == 2
            && matches!(actor["kind"].as_str(), Some("operator" | "tool_gate"))
            && actor["id"].as_str().is_some_and(|id| !id.is_empty())
    })
}

#[derive(Clone)]
pub struct UserManualClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl UserManualClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            runtime,
            authenticated_context: None,
        }
    }

    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    pub fn navigation_request(&self) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/usermanual/pages", self.base_url),
            body: None,
        }
    }

    pub fn page_request(&self, slug: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/usermanual/pages/{}", self.base_url, slug),
            body: None,
        }
    }

    pub fn search_request(&self, query: &str) -> RequestSpec {
        let mut url = reqwest::Url::parse(&format!("{}/usermanual/search", self.base_url))
            .expect("invalid UserManual base URL");
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("limit", "50");
        RequestSpec {
            method: HttpMethod::Get,
            url: url.into(),
            body: None,
        }
    }
}

impl UserManualTransport for UserManualClient {
    fn fetch_navigation(&self, cell: UserManualResultCell<UserManualNavigation>) {
        let spec = self.navigation_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account, &spec.url, &[])
                .await
                .and_then(|value| {
                    serde_json::from_value(value)
                        .map_err(|error| AppError::Parse(error.to_string()))
                })
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn fetch_page(&self, slug: &str, cell: UserManualResultCell<UserManualPageContent>) {
        let spec = self.page_request(slug);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account, &spec.url, &[])
                .await
                .and_then(|value| {
                    serde_json::from_value(value)
                        .map_err(|error| AppError::Parse(error.to_string()))
                })
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn fetch_search(&self, query: &str, cell: UserManualResultCell<UserManualSearchResponse>) {
        let spec = self.search_request(query);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account, &spec.url, &[])
                .await
                .and_then(|value| {
                    serde_json::from_value(value)
                        .map_err(|error| AppError::Parse(error.to_string()))
                })
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }
}

/// The process-wide shared backend [`reqwest::Client`]. `reqwest::Client` owns a connection pool and is
/// cheaply cloneable (an `Arc` internally), so the whole native app should share ONE pool rather than
/// minting an independent pool/TLS stack per sub-client. New `/knowledge/documents/*` transport (the
/// MT-037 consolidated client + the MT-029 find/replace `RichDocClient`, which now delegates to it)
/// resolves its client from here so there is exactly ONE document-transport pool. Lazily initialized on
/// first use; construction is proof-gated so an unbounded fallback client can never enter the app.
/// Client for the backend-owned ModelRuntime registry projection and its
/// explicit control receipts.
/// Every request is spawned on the app runtime; the egui frame thread only
/// drains the one-slot delivery cell.
#[derive(Clone)]
pub struct ModelRuntimeRegistryClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl ModelRuntimeRegistryClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            runtime,
            authenticated_context: None,
        }
    }

    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    pub fn registry_request(&self) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/model-runtime/registry", self.base_url),
            body: None,
        }
    }

    pub fn selection_request(
        &self,
        intent: &crate::model_runtime_panel::ModelRuntimeSelectionIntent,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/model-runtime/selection", self.base_url),
            body: Some(serde_json::json!({
                "request_id": intent.request_id,
                "expected_selection_revision": intent.expected_selection_revision,
                "target_model_id": intent.target_model_id,
                "actor": "native-model-runtime-panel",
                "reason": "operator selected a READY model from ModelRuntime Control Panel"
            })),
        }
    }

    pub fn quiesce_request(&self, model_id: &str, request_id: uuid::Uuid) -> RequestSpec {
        self.control_request(
            model_id,
            request_id,
            &crate::model_runtime_panel::ModelRuntimeControlAction::Quiesce,
            None,
            None,
        )
    }

    pub fn control_request(
        &self,
        model_id: &str,
        request_id: uuid::Uuid,
        action: &crate::model_runtime_panel::ModelRuntimeControlAction,
        expected_catalog_revision: Option<u64>,
        expected_selection_revision: Option<u64>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/model-runtime/control", self.base_url),
            body: Some(serde_json::json!({
                "schema_version": 1,
                "request_id": request_id,
                "model_id": model_id,
                "action": action,
                "timeout_ms": 5_000,
                "expected_catalog_revision": expected_catalog_revision,
                "expected_selection_revision": expected_selection_revision
            })),
        }
    }
}

impl crate::model_runtime_panel::ModelRuntimeRegistryTransport for ModelRuntimeRegistryClient {
    fn fetch_registry(&self, cell: crate::model_runtime_panel::ModelRuntimeRegistryCell) {
        let spec = self.registry_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_model_runtime_registry(&client, account, &spec.url)
                .await
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn fetch_process_ownership(
        &self,
        uri: String,
        cell: crate::model_runtime_panel::ProcessOwnershipCell,
    ) {
        let Some(process_uuid) = uri.strip_prefix("process-ownership-ledger://process/") else {
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(Err("ProcessOwnershipLedger URI is not canonical".to_owned()));
            }
            return;
        };
        let Ok(process_uuid) = uuid::Uuid::parse_str(process_uuid) else {
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(Err(
                    "ProcessOwnershipLedger URI has an invalid UUID".to_owned()
                ));
            }
            return;
        };
        let url = format!(
            "{}/model-runtime/process-ownership/{process_uuid}",
            self.base_url
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json_authenticated(&client, account, &url, &[])
                .await
                .and_then(|value| {
                    serde_json::from_value::<crate::model_runtime_panel::ModelRuntimeProcessOwnershipRecord>(value)
                        .map_err(|error| AppError::Parse(error.to_string()))
                })
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn select_model(
        &self,
        intent: crate::model_runtime_panel::ModelRuntimeSelectionIntent,
        cell: crate::model_runtime_panel::ModelRuntimeRegistryCell,
    ) {
        let spec = self.selection_request(&intent);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let body = spec.body.unwrap_or_default();
        self.runtime.spawn(async move {
            let result = post_json_expect_value_authenticated(&client, account, &spec.url, &body, Duration::from_secs(5))
                .await
                .and_then(|value| {
                    serde_json::from_value::<
                        crate::model_runtime_panel::ModelRuntimeRegistryProjection,
                    >(value)
                    .map_err(|error| AppError::Parse(error.to_string()))
                })
                .and_then(|projection| {
                    crate::model_runtime_panel::validate_projection_for_native_surface(&projection)
                        .map(|()| projection)
                        .map_err(AppError::Parse)
                })
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn control_model(
        &self,
        model_id: String,
        action: crate::model_runtime_panel::ModelRuntimeControlAction,
        expected_catalog_revision: Option<u64>,
        expected_selection_revision: Option<u64>,
        cell: crate::model_runtime_panel::ModelRuntimeControlCell,
    ) {
        let request_id = uuid::Uuid::now_v7();
        let spec = self.control_request(
            &model_id,
            request_id,
            &action,
            expected_catalog_revision,
            expected_selection_revision,
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let body = spec.body.unwrap_or_default();
        self.runtime.spawn(async move {
            let result = post_json_expect_value_authenticated(&client, account, &spec.url, &body, Duration::from_secs(5))
                .await
                .and_then(|value| {
                    serde_json::from_value::<
                            crate::model_runtime_panel::ModelRuntimeControlReceipt,
                        >(value)
                        .map_err(|error| AppError::Parse(error.to_string()))
                })
                .and_then(|receipt| {
                    let valid = receipt.schema_version == 1
                        && receipt.request_id == request_id
                        && receipt.model_id == model_id
                        && receipt.action == action;
                    if valid {
                        Ok(receipt)
                    } else {
                        Err(AppError::Parse(
                            "ModelRuntime control receipt does not match the submitted request"
                                .to_owned(),
                        ))
                    }
                })
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }
}

async fn fetch_model_runtime_registry(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<crate::model_runtime_panel::ModelRuntimeRegistryProjection, AppError> {
    let value = get_json_authenticated(client, account, url, &[]).await?;
    let projection =
        serde_json::from_value::<crate::model_runtime_panel::ModelRuntimeRegistryProjection>(value)
            .map_err(|error| AppError::Parse(error.to_string()))?;
    crate::model_runtime_panel::validate_projection_for_native_surface(&projection)
        .map_err(AppError::Parse)?;
    Ok(projection)
}

/// WP-1 live orchestration debug console SSE client. Tails
/// `GET /wp1/diagnostics/console/stream` (`text/event-stream`) on the app's tokio
/// runtime and appends each parsed `hsk.wp1_console_entry@1` entry into a shared
/// bounded delivery buffer the egui frame thread drains each frame. Reads the
/// stream via `Response::chunk()` (no `reqwest` `stream` feature needed) and
/// reconnects with a bounded backoff, so the UI thread is never blocked and a
/// transient backend restart self-heals. Speaks plain `serde` — never depends on
/// the `handshake_core` crate's types.
#[derive(Clone)]
pub struct ConsoleStreamClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl ConsoleStreamClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            runtime,
            authenticated_context: None,
        }
    }

    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn stream_url(&self) -> String {
        format!("{}/wp1/diagnostics/console/stream", self.base_url)
    }
}

/// Max entries retained in the delivery buffer before the oldest are dropped
/// (the egui frame drains it each frame; this only bounds a burst while the UI
/// is not drawing).
const CONSOLE_STREAM_BUFFER_CAP: usize = 4096;

impl crate::console_stream_pane::ConsoleStreamTransport for ConsoleStreamClient {
    fn start_tail(
        &self,
        buffer: crate::console_stream_pane::ConsoleStreamBuffer,
        status: crate::console_stream_pane::ConsoleStreamStatus,
        repaint: crate::console_stream_pane::ConsoleStreamRepaint,
    ) {
        let url = self.stream_url();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            loop {
                if !account.as_ref().is_some_and(|context| context.is_active()) {
                    if let Ok(mut current) = status.lock() {
                        *current = crate::console_stream_pane::ConsoleStreamConnectionState::Error(
                            "Account login required".to_owned(),
                        );
                    }
                    repaint();
                    return;
                }
                let response = crate::local_account::AuthenticatedRequest::new(
                    client.clone(),
                    account.clone(),
                    client.get(&url).header("accept", "text/event-stream"),
                ).send().await;
                let mut response = match response {
                    Ok(response) if response.status().is_success() => {
                        if let Ok(mut current) = status.lock() {
                            *current =
                                crate::console_stream_pane::ConsoleStreamConnectionState::Connected;
                        }
                        repaint();
                        response
                    }
                    Ok(response) => {
                        if let Ok(mut current) = status.lock() {
                            *current =
                                crate::console_stream_pane::ConsoleStreamConnectionState::Error(
                                    format!("HTTP {}", response.status()),
                                );
                        }
                        repaint();
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    Err(error) => {
                        if let Ok(mut current) = status.lock() {
                            *current =
                                crate::console_stream_pane::ConsoleStreamConnectionState::Error(
                                    error.to_string(),
                                );
                        }
                        repaint();
                        // Backend not up yet / transient error: bounded backoff, retry.
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                };

                let mut sse = String::new();
                loop {
                    if !account.as_ref().is_some_and(|context| context.is_active()) {
                        if let Ok(mut current) = status.lock() {
                            *current = crate::console_stream_pane::ConsoleStreamConnectionState::Error(
                                "Account session is no longer active".to_owned(),
                            );
                        }
                        repaint();
                        return;
                    }
                    match response.chunk().await {
                        Ok(Some(bytes)) => {
                            sse.push_str(&String::from_utf8_lossy(&bytes));
                            // SSE events are separated by a blank line.
                            while let Some(idx) = sse.find("\n\n") {
                                let raw: String = sse[..idx].to_string();
                                sse.drain(..idx + 2);
                                for line in raw.lines() {
                                    let Some(data) = line.strip_prefix("data:") else {
                                        continue; // event:/id:/comment/keep-alive lines
                                    };
                                    if let Ok(entry) =
                                        serde_json::from_str::<
                                            crate::console_stream_pane::ConsoleStreamEntry,
                                        >(data.trim())
                                    {
                                        if let Ok(mut buffer) = buffer.lock() {
                                            buffer.push_back(entry);
                                            while buffer.len() > CONSOLE_STREAM_BUFFER_CAP {
                                                buffer.pop_front();
                                            }
                                        }
                                        repaint();
                                    }
                                }
                            }
                        }
                        // Stream ended or errored: reconnect after a short delay.
                        Ok(None) => break,
                        Err(error) => {
                            if let Ok(mut current) = status.lock() {
                                *current =
                                    crate::console_stream_pane::ConsoleStreamConnectionState::Error(
                                        error.to_string(),
                                    );
                            }
                            repaint();
                            break;
                        }
                    }
                }
                if let Ok(mut current) = status.lock() {
                    if matches!(
                        *current,
                        crate::console_stream_pane::ConsoleStreamConnectionState::Connected
                    ) {
                        *current =
                            crate::console_stream_pane::ConsoleStreamConnectionState::Connecting;
                    }
                }
                repaint();
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }
}


static SHARED_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// WP-KERNEL-012 MT-088 (D2 internal_diagnostics — backend-down graceful degradation, Master Spec
/// v02.196 §5.8.5 "Backend-down graceful degradation (HARD)"). Connect timeout for every backend
/// reqwest client: a dead backend (nothing listening on `127.0.0.1:37501`) refuses the TCP connection
/// fast, but a HALF-OPEN backend (a host that accepts the SYN but never completes the handshake, e.g. a
/// firewalled/black-holed port) would otherwise hang the connect attempt for the OS default (tens of
/// seconds). A short connect timeout bounds that worst case so even a TCP-accepting-but-silent backend
/// cannot hang a worker indefinitely (AC-008-5 / defense in depth — the off-thread move in `app.rs`
/// already prevents a UI-thread stall; this prevents a leaked worker on a half-open socket).
pub const BACKEND_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

/// WP-KERNEL-012 MT-088: the overall per-request timeout floor applied to the shared backend client so a
/// request that connects but never sends a response body cannot hang a worker forever. Individual call
/// sites may set a tighter per-request `.timeout(..)` (e.g. the 5s layout/health probes); this is the
/// outer bound on the shared pool.
pub const BACKEND_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// WP-KERNEL-012 MT-101: model-session `/jobs` creation is a runtime launch path, not a health or
/// layout probe. The payload carries `timeout_ms=120000`, so the native request must stay alive long
/// enough for the backend to enqueue and return real workflow state instead of cancelling early and
/// risking an orphaned queued job.
pub const MODEL_SESSION_JOBS_REQUEST_TIMEOUT: Duration = Duration::from_secs(130);
/// MT-109 C2 (diagnosis d): a Canvas create (placement or text card) runs the record-user chain
/// (authorizations, RichDocument create + index, placement, block read); the text card exceeded the
/// generic 5 s request timeout (kb-c2 run 13: kind=timeout), so it gets its own bounded budget.
pub const CANVAS_CREATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// WP-KERNEL-012 MT-172: an operator-chat launch answers only after its model was loaded and has answered, for
/// which the backend allows 300 s. The rest is for the end of a launch that uses all of it.
pub const OPERATOR_CHAT_LAUNCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(330);
const OPERATOR_CHAT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// WP-KERNEL-012 MT-088: build a backend [`reqwest::Client`] carrying the backend-down timeouts
/// ([`BACKEND_CONNECT_TIMEOUT`] + [`BACKEND_REQUEST_TIMEOUT`]). Construction failure is fatal rather
/// than silently installing an unbounded client: every backend transport must retain these hard bounds.
/// Used by the shared pool, the `/health` probe, and the layout transport.
pub fn build_backend_client() -> reqwest::Client {
    build_backend_client_with_request_timeout(BACKEND_REQUEST_TIMEOUT)
}

fn build_backend_client_with_request_timeout(request_timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(BACKEND_CONNECT_TIMEOUT)
        .timeout(request_timeout)
        .build()
        .expect("bounded backend reqwest client construction must succeed")
}

fn build_model_session_backend_client() -> reqwest::Client {
    build_backend_client_with_request_timeout(MODEL_SESSION_JOBS_REQUEST_TIMEOUT)
}

/// Return a clone of the process-wide shared backend [`reqwest::Client`] (one connection pool for the
/// whole app). Cloning is cheap (the pool is shared behind an `Arc`); callers that need to own a client
/// should clone this rather than calling `reqwest::Client::new()` so they share the single pool and its
/// backend-down timeouts ([`build_backend_client`]).
pub fn shared_http_client() -> reqwest::Client {
    SHARED_HTTP_CLIENT.get_or_init(build_backend_client).clone()
}

/// WP-KERNEL-012 MT-100: planned native HTTP terminal-session route. The real PTY runtime exists today
/// in `handshake_core::terminal` and is exposed through legacy Tauri IPC
/// `kernel_terminal_create_session`, but the native Rust frontend is a separate process and has no HTTP
/// `/terminal/*` surface to call.
pub const TERMINAL_LAUNCH_PROBED_PATH: &str = "/terminal/sessions";

/// The existing terminal session spawn channel. This is evidence for the typed blocker: terminal launch
/// is built behind Tauri IPC, not behind a native-reachable HTTP route.
pub const TERMINAL_LAUNCH_IPC_CHANNEL: &str = "kernel_terminal_create_session";

/// Source owner of the currently reachable terminal runtime bridge.
pub const TERMINAL_LAUNCH_IPC_OWNER: &str = "app/src-tauri/src/commands/terminal.rs";

/// WP-KERNEL-012 MT-101: reachable native job-creation path for a model-session launch.
pub const MODEL_SESSION_JOBS_PATH: &str = "/jobs";

/// The protocol id used by existing handshake_core tests and default workflow creation. The native
/// frontend sends this through the real `POST /jobs` surface and keeps the repo-folder binding inside
/// `job_inputs`; the backend NOW enforces the native workspace model-launch contract
/// (`validate_native_workspace_model_launch_contract` in handshake_core `workflows.rs`): when
/// `launch_surface`/`launch_mode` are present it requires explicit `session_id`, `workspace_folder`,
/// `working_dir == workspace_folder`, `wrapper`, `model_provider == backend`, and `model_id` — so a
/// mis-scoped or folder-less launch is rejected server-side rather than silently defaulted.
pub const MODEL_SESSION_PROTOCOL_ID: &str = "protocol-default";

/// Native-declared direct-spawn route that does not exist today. The direct repo-folder session spawn
/// with wrapper is only exposed through Tauri IPC, so probing this path always returns EndpointMissing.
pub const MODEL_SESSION_DIRECT_SPAWN_PROBED_PATH: &str = "/swarm/sessions";

/// The existing direct session spawn channel in the legacy Tauri command layer.
pub const MODEL_SESSION_LAUNCH_IPC_CHANNEL: &str = "kernel_swarm_spawn_session";

/// Source owner of the reachable IPC command for direct repo-folder model session spawn.
pub const MODEL_SESSION_LAUNCH_IPC_OWNER: &str = "app/src-tauri/src/commands/swarm_runtime.rs";

/// The local GGUF/runtime load channel that exists only in the legacy Tauri command layer. A native
/// local-provider model-session launch must name this exact missing bridge until a native HTTP route
/// exists or a live operator-surface proof shows the model is loaded/running through another real path.
pub const MODEL_SESSION_LOCAL_MODEL_LOAD_IPC_CHANNEL: &str = "kernel_model_runtime_load";

/// Source owner of the reachable IPC command for local model runtime loading.
pub const MODEL_SESSION_LOCAL_MODEL_LOAD_IPC_OWNER: &str =
    "app/src-tauri/src/commands/model_runtime.rs";

#[cfg(target_os = "windows")]
const DEFAULT_TERMINAL_SHELL: &str = "pwsh.exe";
#[cfg(not(target_os = "windows"))]
const DEFAULT_TERMINAL_SHELL: &str = "sh";

/// The resolved request the native terminal-launch affordance would send if a native HTTP terminal
/// route existed. Keeping this typed prevents the UI from fabricating a terminal session while still
/// proving that the cwd and shell wrapper are carried explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLaunchRequest {
    pub cwd: String,
    pub shell: String,
    pub args: Vec<String>,
    pub rows: u16,
    pub cols: u16,
}

impl TerminalLaunchRequest {
    pub fn workspace_default(cwd: impl Into<String>) -> Self {
        let (shell, args) = platform_terminal_wrapper();
        Self {
            cwd: cwd.into(),
            shell,
            args,
            rows: 24,
            cols: 80,
        }
    }
}

/// Platform shell wrapper for a workspace terminal launch. Windows prefers `pwsh.exe`; the backend PTY
/// path still owns deeper fallback (`powershell.exe` -> `cmd.exe`) once a native route exists.
pub fn platform_terminal_wrapper() -> (String, Vec<String>) {
    (DEFAULT_TERMINAL_SHELL.to_owned(), Vec::new())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLaunchClient {
    base_url: String,
}

impl TerminalLaunchClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
        }
    }

    pub fn production() -> Self {
        Self::new(BACKEND_BASE_URL)
    }

    pub fn probed_url(&self) -> String {
        format!("{}{}", self.base_url, TERMINAL_LAUNCH_PROBED_PATH)
    }

    pub fn request_for_workspace(&self, cwd: impl Into<String>) -> TerminalLaunchRequest {
        TerminalLaunchRequest::workspace_default(cwd)
    }

    /// Attempt to open a terminal session in `cwd`. Today this returns the honest typed blocker because
    /// the PTY session runtime is reachable only through Tauri IPC, not through native HTTP.
    #[allow(clippy::result_large_err)]
    pub fn open_workspace_terminal(
        &self,
        cwd: impl Into<String>,
    ) -> Result<TerminalLaunchSession, TerminalLaunchError> {
        let request = self.request_for_workspace(cwd);
        Err(TerminalLaunchError::EndpointMissing {
            probed_path: TERMINAL_LAUNCH_PROBED_PATH.to_owned(),
            probed_url: self.probed_url(),
            ipc_channel: TERMINAL_LAUNCH_IPC_CHANNEL,
            ipc_owner: TERMINAL_LAUNCH_IPC_OWNER,
            request,
        })
    }
}

/// Placeholder for the future real native terminal-session response. It deliberately has no fake
/// constructor or fallback id; the current production path returns [`TerminalLaunchError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLaunchSession {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalLaunchError {
    EndpointMissing {
        probed_path: String,
        probed_url: String,
        ipc_channel: &'static str,
        ipc_owner: &'static str,
        request: TerminalLaunchRequest,
    },
}

impl TerminalLaunchError {
    pub fn is_endpoint_missing(&self) -> bool {
        matches!(self, Self::EndpointMissing { .. })
    }

    pub fn request(&self) -> &TerminalLaunchRequest {
        match self {
            Self::EndpointMissing { request, .. } => request,
        }
    }
}

impl fmt::Display for TerminalLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EndpointMissing {
                probed_path,
                ipc_channel,
                ipc_owner,
                ..
            } => write!(
                f,
                "EndpointMissing: native terminal launch needs HTTP {probed_path}; current PTY runtime terminal/** is IPC-only via {ipc_channel} in {ipc_owner}"
            ),
        }
    }
}

/// Which backend/provider lane the native model-session launch should request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSessionProvider {
    Local,
    Cloud,
}

impl ModelSessionProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Cloud => "Cloud",
        }
    }
}

impl fmt::Display for ModelSessionProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Operator-selected launch inputs. These are explicit because handshake_core's model_run defaults would
/// otherwise mask missing UI state with `default-model` / `default-backend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSessionLaunchRequest {
    pub provider: ModelSessionProvider,
    pub session_id: String,
    pub workspace_id: String,
    pub workspace_folder: String,
    pub model_id: String,
    pub wrapper: String,
    /// MT-101 REMEDIATION: OPTIONAL governed-work attribution. `None` for an operator launch (the
    /// default — an operator model session is NOT work-packet work and must not be misattributed);
    /// a governed/agent launch surface that really is executing a WP sets it explicitly.
    pub wp_id: Option<String>,
    /// MT-101 REMEDIATION: optional microtask attribution, same contract as `wp_id`.
    pub mt_id: Option<String>,
}

impl ModelSessionLaunchRequest {
    pub fn new(
        provider: ModelSessionProvider,
        workspace_id: impl Into<String>,
        workspace_folder: impl Into<String>,
        model_id: impl Into<String>,
        wrapper: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            session_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: workspace_id.into(),
            workspace_folder: workspace_folder.into(),
            model_id: model_id.into(),
            wrapper: wrapper.into(),
            wp_id: None,
            mt_id: None,
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }

    /// MT-101 REMEDIATION: attach governed-work attribution to this launch (a governed/agent surface
    /// executing a real WP/MT). Operator launches never call this — the fields stay absent.
    pub fn with_governed_work(
        mut self,
        wp_id: impl Into<String>,
        mt_id: impl Into<String>,
    ) -> Self {
        self.wp_id = Some(wp_id.into());
        self.mt_id = Some(mt_id.into());
        self
    }

    #[allow(clippy::result_large_err)]
    fn validate(&self) -> Result<(), ModelSessionLaunchError> {
        if self.session_id.trim().is_empty() {
            return Err(ModelSessionLaunchError::InvalidRequest {
                field: "session_id",
                reason: "session id is required".to_owned(),
            });
        }
        if self.workspace_folder.trim().is_empty() {
            return Err(ModelSessionLaunchError::InvalidRequest {
                field: "workspace_folder",
                reason: "workspace folder is required".to_owned(),
            });
        }
        if self.model_id.trim().is_empty() {
            return Err(ModelSessionLaunchError::InvalidRequest {
                field: "model_id",
                reason: "model id or cloud model name is required".to_owned(),
            });
        }
        if self.wrapper.trim().is_empty() {
            return Err(ModelSessionLaunchError::InvalidRequest {
                field: "wrapper",
                reason: "wrapper is required".to_owned(),
            });
        }
        Ok(())
    }

    fn trimmed(&self) -> Self {
        Self {
            provider: self.provider,
            session_id: self.session_id.trim().to_owned(),
            workspace_id: self.workspace_id.trim().to_owned(),
            workspace_folder: self.workspace_folder.trim().to_owned(),
            model_id: self.model_id.trim().to_owned(),
            wrapper: self.wrapper.trim().to_owned(),
            wp_id: self
                .wp_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            mt_id: self
                .mt_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }
    }
}

/// The direct-spawn request that would be passed to `kernel_swarm_spawn_session` if a native HTTP bridge
/// existed. It is preserved inside [`ModelSessionLaunchError::EndpointMissing`] for state recovery and
/// no-context model debugging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSessionDirectSpawnRequest {
    pub provider: ModelSessionProvider,
    pub session_id: String,
    pub workspace_id: String,
    pub worktree_id: Option<String>,
    pub working_dir: String,
    pub model_id: String,
    pub wrapper: String,
    pub artifact_path: Option<String>,
    pub sha256_expected: Option<String>,
    pub runtime_binding: Option<String>,
    pub local_model_id: Option<String>,
    pub cloud_model_name: Option<String>,
}

impl From<&ModelSessionLaunchRequest> for ModelSessionDirectSpawnRequest {
    fn from(request: &ModelSessionLaunchRequest) -> Self {
        let request = request.trimmed();
        Self {
            provider: request.provider,
            session_id: request.session_id,
            workspace_id: request.workspace_id,
            worktree_id: None,
            working_dir: request.workspace_folder,
            model_id: request.model_id.clone(),
            wrapper: request.wrapper,
            artifact_path: None,
            sha256_expected: None,
            runtime_binding: None,
            local_model_id: (request.provider == ModelSessionProvider::Local)
                .then_some(request.model_id.clone()),
            cloud_model_name: (request.provider == ModelSessionProvider::Cloud)
                .then_some(request.model_id),
        }
    }
}

/// Parsed result from the real `POST /jobs` path. This deliberately does not expose "model running":
/// creating a backend workflow job is not the same proof as a direct repo-folder-bound live session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSessionJobResult {
    pub job_id: String,
    pub workflow_run_id: Option<String>,
    pub status: Option<String>,
    pub raw: serde_json::Value,
}

impl ModelSessionJobResult {
    fn from_json(raw: serde_json::Value) -> Result<Self, String> {
        let Some(job_id) = raw
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return Err(
                "invalid /jobs response: missing required job_id; did not claim model session created"
                    .to_owned(),
            );
        };
        let workflow_run_id = raw
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let status = raw
            .get("status")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        Ok(Self {
            job_id,
            workflow_run_id,
            status,
            raw,
        })
    }
}

/// Delivery cell for the off-thread `POST /jobs` model-session request.
pub type ModelSessionLaunchCell = Arc<Mutex<Option<Result<ModelSessionJobResult, String>>>>;

/// Native client for MT-101 model-session launch. It owns the real reachable `POST /jobs` request and
/// separately exposes the typed blocker for direct repo-folder spawn, which is IPC-only today.
#[derive(Clone)]
pub struct ModelSessionLaunchClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl ModelSessionLaunchClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: build_model_session_backend_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-159: `POST /jobs` requires the account session and the launch workspace's write grant
    /// (the request names it in `job_inputs.workspace_id`). With a bound account context the request
    /// carries the session headers; without one it is sent as before and the backend answers the
    /// constant 403, which the launch surfaces as a failure.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    pub fn jobs_url(&self) -> String {
        format!("{}{}", self.base_url, MODEL_SESSION_JOBS_PATH)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn direct_spawn_probed_url(base_url: &str) -> String {
        format!("{base_url}{MODEL_SESSION_DIRECT_SPAWN_PROBED_PATH}")
    }

    #[allow(clippy::result_large_err)]
    pub fn jobs_request(
        &self,
        request: &ModelSessionLaunchRequest,
    ) -> Result<RequestSpec, ModelSessionLaunchError> {
        model_session_jobs_request(&self.base_url, request)
    }

    /// Enqueue the real reachable `POST /jobs` request off the UI thread. The returned [`RequestSpec`] is
    /// the exact request being sent, so the caller can report "POST /jobs issued" without duplicating
    /// serialization logic.
    #[allow(clippy::result_large_err)]
    pub fn launch_workspace_model_job(
        &self,
        request: ModelSessionLaunchRequest,
        cell: ModelSessionLaunchCell,
    ) -> Result<RequestSpec, ModelSessionLaunchError> {
        let spec = self.jobs_request(&request)?;
        let body = spec.body.clone().unwrap_or_else(|| serde_json::json!({}));
        let client = self.client.clone();
        let url = spec.url.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let sent = match account {
                Some(context) => {
                    post_json_expect_value_authenticated(
                        &client,
                        Some(context),
                        &url,
                        &body,
                        MODEL_SESSION_JOBS_REQUEST_TIMEOUT,
                    )
                    .await
                }
                None => {
                    post_json_expect_value(&client, &url, &body, MODEL_SESSION_JOBS_REQUEST_TIMEOUT)
                        .await
                }
            };
            let result = match sent {
                Ok(raw) => ModelSessionJobResult::from_json(raw),
                Err(e) => Err(e.to_string()),
            };
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
        Ok(spec)
    }

    /// The direct repo-folder-bound spawn remains IPC-only. This path intentionally never returns a fake
    /// session id.
    #[allow(clippy::result_large_err)]
    pub fn direct_spawn_workspace(
        base_url: &str,
        request: &ModelSessionLaunchRequest,
    ) -> Result<ModelSessionDirectSpawn, ModelSessionLaunchError> {
        request.validate()?;
        Err(ModelSessionLaunchError::EndpointMissing {
            probed_path: MODEL_SESSION_DIRECT_SPAWN_PROBED_PATH.to_owned(),
            probed_url: Self::direct_spawn_probed_url(base_url),
            ipc_channel: MODEL_SESSION_LAUNCH_IPC_CHANNEL,
            ipc_owner: MODEL_SESSION_LAUNCH_IPC_OWNER,
            request: ModelSessionDirectSpawnRequest::from(request),
        })
    }
}

/// Placeholder for a future native direct-spawn response. There is deliberately no fake constructor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSessionDirectSpawn {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
// EndpointMissing deliberately retains the full typed launch request for operator recovery.
#[allow(clippy::large_enum_variant)]
pub enum ModelSessionLaunchError {
    InvalidRequest {
        field: &'static str,
        reason: String,
    },
    EndpointMissing {
        probed_path: String,
        probed_url: String,
        ipc_channel: &'static str,
        ipc_owner: &'static str,
        request: ModelSessionDirectSpawnRequest,
    },
}

impl ModelSessionLaunchError {
    pub fn is_endpoint_missing(&self) -> bool {
        matches!(self, Self::EndpointMissing { .. })
    }
}

impl fmt::Display for ModelSessionLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest { field, reason } => {
                write!(f, "InvalidRequest: {field}: {reason}")
            }
            Self::EndpointMissing {
                ipc_channel,
                ipc_owner,
                request,
                ..
            } => {
                write!(
                    f,
                    "EndpointMissing: direct repo-folder model session spawn with wrapper is IPC-only via {ipc_channel} in {ipc_owner}"
                )?;
                if request.provider == ModelSessionProvider::Local {
                    write!(
                        f,
                        "; LocalModelLoadEndpointMissing: local model load is IPC-only via {} in {}; no native HTTP local-model load route is exposed to the Rust frontend",
                        MODEL_SESSION_LOCAL_MODEL_LOAD_IPC_CHANNEL,
                        MODEL_SESSION_LOCAL_MODEL_LOAD_IPC_OWNER
                    )?;
                }
                Ok(())
            }
        }
    }
}

#[allow(clippy::result_large_err)]
fn model_session_jobs_request(
    base_url: &str,
    request: &ModelSessionLaunchRequest,
) -> Result<RequestSpec, ModelSessionLaunchError> {
    request.validate()?;
    let request = request.trimmed();
    let backend = request.provider.as_str();
    // MT-101 REMEDIATION: an operator launch carries NO governed-work attribution (previously every
    // launch was hardcoded wp_id=WP-KERNEL-012/mt_id=MT-101 — misattributing operator sessions as WP
    // work), NO canned prompt (this is a promptless session bootstrap; operator messages must arrive
    // through a real follow-up message path, never a baked-in string), and NO `simulate_duration_ms` knob
    // (a simulation control has no place in a production launch). The backend treats all three as
    // optional (`string_opt`/`u64_opt`).
    let mut job_inputs = serde_json::json!({
        "launch_surface": "handshake_native",
        "launch_mode": "workspace_model_session",
        "session_id": request.session_id,
        "workspace_id": request.workspace_id,
        "workspace_folder": request.workspace_folder,
        "working_dir": request.workspace_folder,
        "model_provider": backend,
        "model_id": request.model_id,
        "backend": backend,
        "wrapper": request.wrapper,
        "role": "assistant",
        "lane": "PRIMARY",
        "priority": 50,
        "retry_backoff": "exponential",
        "timeout_ms": 120000,
        "max_tokens_budget": 4096,
        "max_retries": 3,
        "parameter_class": "default",
        "execution_mode": "STANDARD",
        "memory_policy": "EPHEMERAL",
        "capability_grants": [],
        "capability_token_ids": [],
        "session_messages": [],
    });
    if let Some(map) = job_inputs.as_object_mut() {
        if let Some(wp_id) = &request.wp_id {
            map.insert("wp_id".to_owned(), serde_json::json!(wp_id));
        }
        if let Some(mt_id) = &request.mt_id {
            map.insert("mt_id".to_owned(), serde_json::json!(mt_id));
        }
    }
    Ok(RequestSpec {
        method: HttpMethod::Post,
        url: format!("{base_url}{MODEL_SESSION_JOBS_PATH}"),
        body: Some(serde_json::json!({
            "job_kind": "model_run",
            "protocol_id": MODEL_SESSION_PROTOCOL_ID,
            "job_inputs": job_inputs,
        })),
    })
}

/// Health probe (CONTROL-2). Kept as a full URL for the existing MT-002 health wiring.
pub const HEALTH_URL: &str = "http://127.0.0.1:37501/health";

/// Per-request timeout for the layout endpoint. A save must not hang the UI thread; on timeout the
/// transport returns a TRANSIENT [`LayoutError::Transport`] the persistence manager retries.
const LAYOUT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct HealthInfo {
    pub status: String,
    pub db_status: String,
    pub migration_version: Option<i64>,
}

/// GET /health with a 5s request timeout (CONTROL-2) plus the MT-088 backend-down connect timeout
/// ([`build_backend_client`]). Non-success status, a refused connection (backend down), or a parse
/// failure is an error, never a panic. The connect timeout bounds a half-open backend; the off-thread
/// spawn (`HandshakeApp::new` / `poll_health`) keeps this off the egui UI thread.
pub async fn fetch_health(url: &str) -> Result<HealthInfo, AppError> {
    let client = build_backend_client();
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| AppError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(AppError::Http(format!(
            "non-success status {}",
            resp.status()
        )));
    }
    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| AppError::Parse(e.to_string()))?;
    let object = v
        .as_object()
        .ok_or_else(|| AppError::Parse("health response must be a JSON object".to_owned()))?;
    let status = object
        .get("status")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            AppError::Parse("health response requires non-empty string field `status`".to_owned())
        })?;
    if !matches!(status, "ok" | "error") {
        return Err(AppError::Parse(format!(
            "health response field `status` must be one of `ok` or `error`, got `{status}`"
        )));
    }
    let db_status = object
        .get("db_status")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            AppError::Parse(
                "health response requires non-empty string field `db_status`".to_owned(),
            )
        })?;
    if !matches!(db_status, "ok" | "error") {
        return Err(AppError::Parse(format!(
            "health response field `db_status` must be one of `ok` or `error`, got `{db_status}`"
        )));
    }
    let expected_status = if db_status == "ok" { "ok" } else { "error" };
    if status != expected_status {
        return Err(AppError::Parse(format!(
            "health response fields are inconsistent: `status` is `{status}` but producer semantics require `{expected_status}` when `db_status` is `{db_status}`"
        )));
    }
    let migration_version = match object.get("migration_version") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_i64().ok_or_else(|| {
            AppError::Parse(
                "health response field `migration_version` must be an integer or null".to_owned(),
            )
        })?),
    };
    Ok(HealthInfo {
        status: status.to_owned(),
        db_status: db_status.to_owned(),
        migration_version,
    })
}

/// REST client for the backend's SurrealDB-authoritative workbench-layout surface
/// (`GET`/`PUT /workspaces/:workspace_id/workbench/layout`, schema id
/// `hsk.native_worksurface_layout@1`, kept per person).
///
/// This is the REAL [`LayoutTransport`] the app wires into its [`LayoutPersistenceManager`]: the
/// native layout persists THROUGH this REST endpoint into the embedded SurrealDB store +
/// EventLedger `handshake_core` owns in-process — there is no local
/// file authority (CX-503S / Data Posture). The endpoint takes and returns the snapshot as the
/// `layout_state` JSON value, so this client speaks `serde_json::Value` directly and never depends on
/// the `handshake_core` crate's types.
///
/// ## Why a blocking transport over an async client
///
/// reqwest is async, but [`LayoutTransport`] is synchronous so the persistence manager stays a pure,
/// directly-unit-testable state machine. This client holds a tokio runtime [`Handle`] and bridges by
/// `Handle::block_on`. The app calls the transport from a short-lived tokio worker (NOT the egui UI
/// thread — see `HandshakeApp`'s save wiring), so the UI thread is never blocked on the network
/// (HBR-QUIET: background work must not stall the operator).
///
/// [`Handle`]: tokio::runtime::Handle
#[derive(Clone)]
pub struct WorkbenchLayoutClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
}

impl WorkbenchLayoutClient {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    ///
    /// WP-KERNEL-012 MT-088: the client carries the backend-down timeouts ([`build_backend_client`] —
    /// connect + request), so the `GET`/`PUT` layout round-trips this transport performs cannot hang a
    /// worker forever on a dead/half-open backend. This is the transport whose UI-thread-reachable
    /// `block_on` was the latent 2026-06-26 freeze; the freeze fix moves the call off the UI thread (in
    /// `app.rs`) AND bounds the network wait here (defense in depth).
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: build_backend_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn layout_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/workbench/layout",
            self.base_url, workspace_id
        )
    }
}

/// Which single flag a [`LoomBlockClient::set_flag`] call PATCHes (MT-021 AC#73). Exactly one flag is
/// sent per request, mapping to the verified flattened `LoomBlockUpdate` field, so a typo can never
/// reach the wrong backend field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoomBlockFlag {
    /// `{ "pinned": <bool> }`.
    Pinned,
    /// `{ "favorite": <bool> }`.
    Favorite,
}

/// The HTTP method a [`RequestSpec`] carries. Kept as a tiny typed enum (not a `reqwest::Method`) so a
/// unit test can assert the method without depending on reqwest internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Post,
    Patch,
    Delete,
    Get,
    /// MT-023: the daily-journal Agenda fetch is a get-or-create PUT (`open_daily_journal`).
    Put,
}

/// The fully-resolved `(method, url, body)` a client method is about to send. Returned by the pure
/// `*_request` builders so a unit test asserts the EXACT verified URL + JSON body (MT-021 MAJOR #1/#2/#3
/// proof) without a live backend. The real spawn paths route through these SAME builders, so the test
/// proves the production request construction, not a parallel reimplementation. `body` is `None` for a
/// bodyless request (DELETE / GET) and `query` carries GET query params.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestSpec {
    pub method: HttpMethod,
    pub url: String,
    pub body: Option<serde_json::Value>,
}

/// A `(method, url, query)` spec for a GET request (diff/blame), where the params live in the query
/// string rather than a JSON body. Separate from [`RequestSpec`] so the query is asserted as typed
/// pairs (order-stable) instead of being smuggled into the URL string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetRequestSpec {
    pub method: HttpMethod,
    pub url: String,
    pub query: Vec<(String, String)>,
}

/// Stable identity for one explorer rename dispatch. Both the monotonic id and backend entity key
/// must still match the open dialog before a completion is allowed to mutate UI state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameOperation {
    pub operation_id: u64,
    pub entity_key: String,
}

/// One correlated off-thread rename completion.
#[derive(Debug)]
pub struct RenameDelivery {
    pub operation: RenameOperation,
    pub result: Result<String, String>,
}

/// FIFO delivery queue for explorer rename results. A queue is required because cancel/reopen and
/// reverse completion may leave more than one worker alive; a one-slot cell loses or overwrites one.
pub type RenameDeliveryCell = Arc<Mutex<VecDeque<RenameDelivery>>>;

/// REST client for the Loom-block surface this shell mutates today: the rename PATCH on the VERIFIED
/// backend endpoint `PATCH /workspaces/:workspace_id/loom/blocks/:block_id` (handler
/// `handshake_core::api::loom::patch_loom_block`, body `LoomBlockPatchRequest` whose flattened
/// `LoomBlockUpdate.title` is the rename field). The body sent is `{ "title": "<new title>" }`.
///
/// ## Off-thread (HBR-QUIET)
///
/// The egui UI thread must never block on the network, so [`rename_block`](Self::rename_block) spawns
/// the PATCH on the app's tokio runtime and delivers the result into a [`RenameDeliveryCell`] the UI
/// drains next frame — the MT-009 off-thread + delivery-cell pattern (the same shape
/// `WorkbenchLayoutClient` + the settings cells use). It speaks `serde_json::Value` so it never depends
/// on the `handshake_core` crate's types.
#[derive(Clone)]
pub struct LoomBlockClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl LoomBlockClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn block_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}",
            self.base_url, workspace_id, block_id
        )
    }

    /// PATCH a single Loom-block FLAG (`pinned` or `favorite`) off the UI thread, delivering the result
    /// into `cell` (MT-021 AC#73). The body is `{ "pinned": <bool> }` or `{ "favorite": <bool> }` —
    /// exactly ONE flag per request, flattened into the verified `LoomBlockUpdate` (the same PATCH
    /// endpoint `rename_block` uses). `Ok(())` on a 2xx; `Err(msg)` on failure. This is what the
    /// `loom.pin` / `loom.favorite` menu actions invoke, so the toggled flag actually persists.
    pub fn set_flag(
        &self,
        workspace_id: &str,
        block_id: &str,
        flag: LoomBlockFlag,
        value: bool,
        cell: ScmReceiptCell,
    ) {
        let spec = self.set_flag_request(workspace_id, block_id, flag, value);
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = patch_expect_success(&client, account, &spec.url, &body).await;
            let delivered = result.map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(delivered);
            }
        });
    }

    /// Pure request builder for [`set_flag`](Self::set_flag): the `(PATCH, url, body)` it sends. Split
    /// out so a unit test asserts the EXACT verified URL + single-flag JSON body without a live backend
    /// (the spawn path above routes through this same builder, so the test proves the production path).
    pub fn set_flag_request(
        &self,
        workspace_id: &str,
        block_id: &str,
        flag: LoomBlockFlag,
        value: bool,
    ) -> RequestSpec {
        let body = match flag {
            LoomBlockFlag::Pinned => serde_json::json!({ "pinned": value }),
            LoomBlockFlag::Favorite => serde_json::json!({ "favorite": value }),
        };
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.block_url(workspace_id, block_id),
            body: Some(body),
        }
    }

    /// Pure request builder for [`rename_block`](Self::rename_block): the `(PATCH, url, body)` it sends.
    pub fn rename_request(
        &self,
        workspace_id: &str,
        block_id: &str,
        new_title: &str,
        expected_updated_at: Option<&str>,
    ) -> RequestSpec {
        let mut body = serde_json::json!({ "title": new_title });
        if let Some(expected) = expected_updated_at {
            body["expected_updated_at"] = serde_json::Value::String(expected.to_owned());
        }
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.block_url(workspace_id, block_id),
            body: Some(body),
        }
    }

    /// PATCH the block's title off the UI thread, delivering the result into `cell`. The egui UI thread
    /// returns immediately; the spawned task writes `Ok(new_title)` / `Err(msg)` into `cell` and the UI
    /// drains it next frame. The repaint is requested by the caller's normal frame loop (the cell is
    /// drained at the top of `update`).
    pub fn rename_block(
        &self,
        workspace_id: &str,
        block_id: &str,
        new_title: &str,
        expected_updated_at: Option<&str>,
        operation: RenameOperation,
        cell: RenameDeliveryCell,
    ) {
        let url = self.block_url(workspace_id, block_id);
        let client = self.client.clone();
        let new_title = new_title.to_owned();
        let expected_updated_at = expected_updated_at.map(str::to_owned);
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = patch_block_title(
                &client,
                account,
                &url,
                &new_title,
                expected_updated_at.as_deref(),
            )
            .await;
            let delivered = match result {
                Ok(title) => Ok(title),
                Err(e) => Err(e.to_string()),
            };
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(RenameDelivery {
                    operation,
                    result: delivered,
                });
            }
        });
    }
}

/// Off-thread client for the canvas title mutation route. The optional `expected_updated_at` token
/// provides optimistic concurrency: a stale explorer row receives HTTP 409 and stays open with the
/// backend error instead of overwriting another editor's rename.
#[derive(Clone)]
pub struct CanvasTitleClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl CanvasTitleClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    pub fn rename_request(
        &self,
        canvas_id: &str,
        new_title: &str,
        expected_updated_at: Option<&str>,
    ) -> RequestSpec {
        let mut body = serde_json::json!({ "title": new_title });
        if let Some(expected) = expected_updated_at {
            body["expected_updated_at"] = serde_json::Value::String(expected.to_owned());
        }
        RequestSpec {
            method: HttpMethod::Patch,
            url: format!("{}/canvases/{}", self.base_url, canvas_id),
            body: Some(body),
        }
    }

    pub fn rename_canvas(
        &self,
        canvas_id: &str,
        new_title: &str,
        expected_updated_at: Option<&str>,
        operation: RenameOperation,
        cell: RenameDeliveryCell,
    ) {
        let spec = self.rename_request(canvas_id, new_title, expected_updated_at);
        let client = self.client.clone();
        let fallback_title = new_title.to_owned();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = async {
                let context =
                    account.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
                let response = send_canvas_request(
                    &client,
                    Some(context.clone()),
                    client
                        .patch(&spec.url)
                        .timeout(Duration::from_secs(5))
                        .json(&spec.body.unwrap_or_default()),
                )
                .await?;
                let status = response.status();
                let value = canvas_response_json(&context, response).await?;
                if !status.is_success() {
                    let detail = value
                        .get("error")
                        .and_then(|value| value.as_str())
                        .unwrap_or("canvas rename failed");
                    return Err(AppError::Http(format!("HTTP {status}: {detail}")));
                }
                Ok(value
                    .get("title")
                    .and_then(|value| value.as_str())
                    .unwrap_or(&fallback_title)
                    .to_owned())
            }
            .await
            .map_err(|error| error.to_string());
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(RenameDelivery { operation, result });
            }
        });
    }
}

/// Send `PATCH {url}` with body `{ "title": <new_title> }` and return the renamed block's title from
/// the response (`LoomBlock.title`), falling back to the sent title if the response omits it. A
/// non-success status or a parse failure is an [`AppError`], never a panic.
async fn patch_block_title(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    new_title: &str,
    expected_updated_at: Option<&str>,
) -> Result<String, AppError> {
    let mut body = serde_json::json!({ "title": new_title });
    if let Some(expected) = expected_updated_at {
        body["expected_updated_at"] = serde_json::Value::String(expected.to_owned());
    }
    let v = authenticated_json_expect_success(
        client,
        account,
        "PATCH block",
        client
            .patch(url)
            .timeout(Duration::from_secs(5))
            .json(&body),
    )
    .await?;
    let title = v
        .get("title")
        .and_then(|x| x.as_str())
        .unwrap_or(new_title)
        .to_owned();
    Ok(title)
}

// ─────────────────────────────────────────────────────────────────────────────────────────────────
// MT-021 (C5 part 2) off-thread clients for the source-control + canvas surfaces.
//
// Every endpoint here was VERIFIED READ-ONLY against `src/backend/handshake_core` (the real running
// backend), NOT assumed from the contract body (whose URLs were partly stale):
//   - source-control routes are mounted at `/source-control/{status,diff,stage,unstage,discard,blame}`
//     with NO `/api` prefix (handshake_core::api::source_control::routes_with_event_recorder). The base
//     URL has no `/api` either (BACKEND_BASE_URL + "/source-control/..."), matching the existing health
//     + workbench-layout clients. `stage`/`unstage` POST `{repo_path, paths}` (PathsRequest); `discard`
//     POSTs `{repo_path, paths, confirmed}` (DiscardRequest — the field is `confirmed`, NOT the
//     contract's `force`, and `confirmed:false` returns HTTP 409 with NO mutation); `diff` is a GET with
//     query `repo_path`,`path`,`scope` (scope ∈ {worktree,staged}); `blame` is a GET with
//     `repo_path`,`path`.
//   - canvas placement routes are `PATCH`/`DELETE /workspaces/:ws/loom/canvas-placements/:placement_id`
//     (handshake_core::api::loom — NOT the contract's `.../loom/canvas/{cb}/placements/{p}`). The
//     placement body supports a real `z_index` field (migration 0334 `loom_canvas_placements.z_index`),
//     so canvas bring-to-front / send-to-back PERSIST (not local-only).
//   - canvas visual-edge delete is `DELETE /workspaces/:ws/loom/canvas-visual-edges/:visual_edge_id`
//     (visual-only edges; semantic Loom edges are a different surface and are NEVER touched here — the
//     red-team `remove_edges` control).
//
// All follow the MT-020 `LoomBlockClient` shape: spawn the request on the app's tokio runtime and
// deliver the outcome into an `Arc<Mutex<Option<Result<..>>>>` the egui UI thread drains next frame, so
// the render thread is NEVER blocked on the network (HBR-QUIET).

/// One-slot delivery cell for an off-thread source-control receipt result. `Ok(())` on a successful
/// stage/unstage/discard (the receipt body is not needed by the menu — the panel re-fetches status),
/// `Err(msg)` on failure (surfaced on the panel status row).
pub type ScmReceiptCell = Arc<Mutex<Option<Result<(), String>>>>;

/// One-slot delivery cell for an off-thread source-control diff/blame text result. `Ok(text)` carries
/// the patch (diff) or rendered blame the panel displays; `Err(msg)` the failure.
pub type ScmTextCell = Arc<Mutex<Option<Result<String, String>>>>;

/// One-slot delivery cell for an off-thread canvas placement mutation result. `Ok(())` on a successful
/// placement update/remove (the canvas re-fetches its board), `Err(msg)` the failure.
pub type CanvasOpCell = Arc<Mutex<Option<Result<(), String>>>>;

/// REST client for the VERIFIED Handshake-native source-control surface (MT-253 backend). Drives the
/// stage/unstage/discard write ops and the diff/blame read ops the MT-021 source-control change-row
/// context menu dispatches. Speaks `serde_json::Value` so it never depends on the `handshake_core`
/// crate's types.
#[derive(Clone)]
pub struct SourceControlClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
}

impl SourceControlClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-109 C2: every `/source-control/*` route requires an authenticated account session.
    pub fn with_authenticated_context(
        mut self,
        context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    /// `POST /source-control/{stage|unstage}` with `{repo_path, paths:[path]}`, off the UI thread.
    /// `op` is `"stage"` or `"unstage"` — the SAME path segment the verified backend route uses.
    pub fn stage_paths(&self, op: ScmWriteOp, repo_path: &str, path: &str, cell: ScmReceiptCell) {
        let spec = self.stage_request(op, repo_path, path);
        self.spawn_receipt(spec.url, spec.body.unwrap_or_default(), cell);
    }

    /// Pure request builder for [`stage_paths`](Self::stage_paths).
    pub fn stage_request(&self, op: ScmWriteOp, repo_path: &str, path: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/source-control/{}", self.base_url, op.path_segment()),
            body: Some(serde_json::json!({ "repo_path": repo_path, "paths": [path] })),
        }
    }

    /// `POST /source-control/discard` with `{repo_path, paths:[path], confirmed}`, off the UI thread.
    /// `confirmed` MUST be true to mutate: the verified backend returns HTTP 409 (no mutation) when
    /// `confirmed:false`. The MT-021 menu item is a STUB in V1 (no confirm dialog yet), so the panel
    /// passes `confirmed:false` until a real confirm dialog exists — making an accidental dispatch a
    /// safe 409 no-op, never a destructive discard (red-team discard control).
    pub fn discard_paths(
        &self,
        repo_path: &str,
        path: &str,
        confirmed: bool,
        cell: ScmReceiptCell,
    ) {
        let spec = self.discard_request(repo_path, path, confirmed);
        self.spawn_receipt(spec.url, spec.body.unwrap_or_default(), cell);
    }

    /// Pure request builder for [`discard_paths`](Self::discard_paths).
    pub fn discard_request(&self, repo_path: &str, path: &str, confirmed: bool) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/source-control/discard", self.base_url),
            body: Some(serde_json::json!({
                "repo_path": repo_path,
                "paths": [path],
                "confirmed": confirmed
            })),
        }
    }

    /// `GET /source-control/diff?repo_path&path&scope`, off the UI thread, delivering the patch text.
    pub fn diff(&self, repo_path: &str, path: &str, scope: ScmDiffScope, cell: ScmTextCell) {
        let spec = self.diff_request(repo_path, path, scope);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json_field(&client, account, &spec.url, &spec.query, "patch").await;
            deliver_text(&cell, result);
        });
    }

    /// Pure request builder for [`diff`](Self::diff).
    pub fn diff_request(&self, repo_path: &str, path: &str, scope: ScmDiffScope) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/source-control/diff", self.base_url),
            query: vec![
                ("repo_path".to_owned(), repo_path.to_owned()),
                ("path".to_owned(), path.to_owned()),
                ("scope".to_owned(), scope.query_value().to_owned()),
            ],
        }
    }

    /// `GET /source-control/blame?repo_path&path`, off the UI thread, delivering a rendered blame text
    /// (each line `"{short_commit}  {content}"`) for the V1 monospace blame display.
    pub fn blame(&self, repo_path: &str, path: &str, cell: ScmTextCell) {
        let spec = self.blame_request(repo_path, path);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_blame_text(&client, account, &spec.url, &spec.query).await;
            deliver_text(&cell, result);
        });
    }

    /// Pure request builder for [`blame`](Self::blame).
    pub fn blame_request(&self, repo_path: &str, path: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/source-control/blame", self.base_url),
            query: vec![
                ("repo_path".to_owned(), repo_path.to_owned()),
                ("path".to_owned(), path.to_owned()),
            ],
        }
    }

    /// Shared spawn for a write op (stage/unstage/discard): POST the body, deliver `Ok(())`/`Err(msg)`.
    fn spawn_receipt(&self, url: String, body: serde_json::Value, cell: ScmReceiptCell) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = send_canvas_request(&client, account, client.post(&url).json(&body))
                .await
                .and_then(|response| {
                    let status = response.status();
                    if status.is_success() {
                        Ok(())
                    } else {
                        Err(AppError::Http(format!(
                            "source-control write non-success status {status}"
                        )))
                    }
                });
            let delivered = result.map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(delivered);
            }
        });
    }
}

/// Which source-control write op a [`SourceControlClient::stage_paths`] call performs. The variant maps
/// to the verified backend route's path segment, so a typo can never reach a wrong endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmWriteOp {
    Stage,
    Unstage,
}

impl ScmWriteOp {
    fn path_segment(self) -> &'static str {
        match self {
            ScmWriteOp::Stage => "stage",
            ScmWriteOp::Unstage => "unstage",
        }
    }
}

/// The diff scope a [`SourceControlClient::diff`] call requests — the verified backend `DiffScope`
/// enum's two lowercase query values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmDiffScope {
    Worktree,
    Staged,
}

impl ScmDiffScope {
    fn query_value(self) -> &'static str {
        match self {
            ScmDiffScope::Worktree => "worktree",
            ScmDiffScope::Staged => "staged",
        }
    }
}

/// REST client for the VERIFIED canvas placement + visual-edge surface (MT-261 backend). Drives the
/// canvas-node context menu's `move_to_front`/`move_to_back` (PATCH `z_index`), `remove` (DELETE
/// placement), and `remove_edges` (DELETE visual edges) off the UI thread.
#[derive(Clone)]
pub struct CanvasClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl CanvasClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn placement_url(&self, workspace_id: &str, placement_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/canvas-placements/{}",
            self.base_url, workspace_id, placement_id
        )
    }

    fn visual_edge_url(&self, workspace_id: &str, visual_edge_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/canvas-visual-edges/{}",
            self.base_url, workspace_id, visual_edge_id
        )
    }

    /// `PATCH /workspaces/:ws/loom/canvas-placements/:placement_id` with `{z_index}`, off the UI thread.
    /// The verified backend persists `z_index`, so bring-to-front / send-to-back survives a reload (the
    /// red-team z-order-persistence concern is resolved by the real backend field, not a local list).
    pub fn set_z_index(
        &self,
        workspace_id: &str,
        placement_id: &str,
        z_index: i32,
        cell: CanvasOpCell,
    ) {
        let spec = self.set_z_index_request(workspace_id, placement_id, z_index);
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = patch_expect_success(&client, account, &spec.url, &body).await;
            deliver_op(&cell, result);
        });
    }

    /// Pure request builder for [`set_z_index`](Self::set_z_index).
    pub fn set_z_index_request(
        &self,
        workspace_id: &str,
        placement_id: &str,
        z_index: i32,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.placement_url(workspace_id, placement_id),
            body: Some(serde_json::json!({ "z_index": z_index })),
        }
    }

    /// `DELETE /workspaces/:ws/loom/canvas-placements/:placement_id`, off the UI thread. Removes the
    /// placement (the canvas reference), NOT the underlying LoomBlock (the contract's "Remove from
    /// Canvas, NOT the block").
    pub fn remove_placement(&self, workspace_id: &str, placement_id: &str, cell: CanvasOpCell) {
        let spec = self.remove_placement_request(workspace_id, placement_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = delete_expect_success(&client, account, &spec.url).await;
            deliver_op(&cell, result);
        });
    }

    /// Pure request builder for [`remove_placement`](Self::remove_placement).
    pub fn remove_placement_request(&self, workspace_id: &str, placement_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Delete,
            url: self.placement_url(workspace_id, placement_id),
            body: None,
        }
    }

    /// `DELETE /workspaces/:ws/loom/canvas-visual-edges/:visual_edge_id`, off the UI thread. ONLY a
    /// VISUAL-only edge is ever passed here — the canvas-node menu's `remove_edges` enumerates the
    /// board's `visual_edges` and never touches a semantic Loom edge (red-team `remove_edges` control).
    pub fn remove_visual_edge(&self, workspace_id: &str, visual_edge_id: &str, cell: CanvasOpCell) {
        let spec = self.remove_visual_edge_request(workspace_id, visual_edge_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = delete_expect_success(&client, account, &spec.url).await;
            deliver_op(&cell, result);
        });
    }

    /// Pure request builder for [`remove_visual_edge`](Self::remove_visual_edge).
    pub fn remove_visual_edge_request(
        &self,
        workspace_id: &str,
        visual_edge_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Delete,
            url: self.visual_edge_url(workspace_id, visual_edge_id),
            body: None,
        }
    }
}

/// Write the receipt result into a [`ScmReceiptCell`]/[`CanvasOpCell`]-shaped cell.
fn deliver_op(cell: &CanvasOpCell, result: Result<(), AppError>) {
    if let Ok(mut slot) = cell.lock() {
        *slot = Some(result.map_err(|e| e.to_string()));
    }
}

/// Write a text result into a [`ScmTextCell`].
fn deliver_text(cell: &ScmTextCell, result: Result<String, AppError>) {
    if let Ok(mut slot) = cell.lock() {
        *slot = Some(result.map_err(|e| e.to_string()));
    }
}

#[derive(Clone)]
pub struct CloudAccessBinding {
    pub account: AccountContext,
    pub epoch: u64,
    pub panel: u64,
    pub host: u64,
    pub provider: String,
    pub revision: u64,
    pub session: String,
}

/// One delivered cloud-access result, drained by the shell each frame.
pub enum CloudAccessDelivery {
    /// A fresh non-secret enumeration snapshot (provider statuses + CLI login commands).
    Snapshot(CloudAccessSnapshot),
    SnapshotUnavailable,
    /// The result of a BYOK save/remove op: a per-provider message + (on success) a refreshed snapshot.
    OpResult {
        provider: String,
        message: String,
        snapshot: Option<CloudAccessSnapshot>,
    },
    /// MT-015 v5: a fresh in-app official-CLI login session snapshot (start, poll,
    /// input, or cancel). Carries only the backend-owned session id, the typed
    /// status, and the provider's own terminal output.
    LoginSession {
        provider: String,
        snapshot: CliLoginSnapshot,
    },
    /// MT-015 v5: an in-app login request failed at the transport level.
    LoginError {
        provider: String,
        message: String,
    },
}

/// The single-writer async delivery queue for cloud-access results.
pub type CloudAccessCell = Arc<Mutex<Vec<(CloudAccessBinding, CloudAccessDelivery)>>>;

/// Off-thread client for the operator cloud-model access surface (MT-015).
#[derive(Clone)]
pub struct CloudAccessClient {
    client: reqwest::Client,
    base_url: String,
    authenticated_context: AccountContext,
}

impl CloudAccessClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: shared_http_client(),
            authenticated_context: None,
            base_url: base_url.into(),
        }
    }

    /// The production client against the hardcoded backend base URL.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production() -> Self {
        Self::new(BACKEND_BASE_URL)
    }

    /// `GET /model-access/providers` → the non-secret enumeration snapshot.
    pub async fn enumerate(&self) -> Result<CloudAccessSnapshot, AppError> {
        let url = format!("{}/model-access/providers", self.base_url);
        // Each provider-owned command has a five-second execution bound, but the authoritative route
        // also performs keychain access plus lifecycle attach/reap and bounded pipe cleanup.  A live
        // loaded-host probe measured above ten seconds, so twelve seconds could discard a valid complete
        // response and leave every CLI lane absent until Settings was reopened.  Keep the request
        // bounded while allowing the backend's complete fail-closed enumeration to arrive.
        let value = authenticated_json_expect_success(
            &self.client,
            self.authenticated_context.clone(),
            "GET",
            self.client.get(&url).timeout(Duration::from_secs(20)),
        )
        .await?;
        Ok(parse_cloud_access_snapshot(&value))
    }

    /// `PUT /model-access/byok/{provider}/key` with `{ "api_key": <key> }` → store the key in the OS
    /// keychain vault. The key travels in the body only; it is never logged by this client.
    pub async fn store_key(
        &self,
        provider: &str,
        api_key: zeroize::Zeroizing<String>,
    ) -> Result<(), AppError> {
        #[derive(serde::Serialize)]
        struct StoreKeyBody<'a> {
            api_key: &'a str,
        }

        if !matches!(provider, "anthropic" | "openai") {
            return Err(AppError::Parse("unsupported BYOK provider".to_owned()));
        }
        let url = format!("{}/model-access/byok/{}/key", self.base_url, provider);
        let body = StoreKeyBody {
            api_key: api_key.as_str(),
        };
        let request = self
            .client
            .put(&url)
            .timeout(Duration::from_secs(5))
            .json(&body);
        drop(body);
        drop(api_key);
        authenticated_expect_success(
            &self.client,
            self.authenticated_context.clone(),
            "PUT",
            request,
        )
        .await
    }

    /// `DELETE /model-access/byok/{provider}/key` → remove / rotate the key (idempotent).
    pub async fn remove_key(&self, provider: &str) -> Result<(), AppError> {
        if !matches!(provider, "anthropic" | "openai") {
            return Err(AppError::Parse("unsupported BYOK provider".to_owned()));
        }
        let url = format!("{}/model-access/byok/{}/key", self.base_url, provider);
        delete_expect_success(&self.client, self.authenticated_context.clone(), &url).await
    }

    /// Ask the backend to start the already-pinned provider login graph as an
    /// IN-APP pseudo-terminal session (no OS console window, no focus change).
    /// The response is a backend-owned session snapshot; executable paths, argv,
    /// and the child pid never cross into the GUI.
    pub async fn launch_cli_login(&self, provider: &str) -> Result<CliLoginSnapshot, AppError> {
        if !matches!(provider, "claude_code" | "codex") {
            return Err(AppError::Parse(
                "unsupported CLI login provider".to_string(),
            ));
        }
        let url = format!("{}/model-access/cli-bridge/{provider}/login", self.base_url);
        let value = post_json_expect_value_authenticated(
            &self.client,
            self.authenticated_context.clone(),
            &url,
            &serde_json::json!({}),
            Duration::from_secs(10),
        )
        .await?;
        if value.get("provider").and_then(Value::as_str) != Some(provider) {
            return Err(AppError::Parse(
                "CLI login receipt provider mismatch".to_string(),
            ));
        }
        parse_cli_login_snapshot(&value)
    }

    /// `GET /model-access/cli-bridge-login/{session}` — poll one in-app login
    /// session for the provider's prompt and the typed status.
    pub async fn poll_cli_login(&self, session_id: &str) -> Result<CliLoginSnapshot, AppError> {
        let url = format!(
            "{}/model-access/cli-bridge-login/{}",
            self.base_url,
            encode_path_segment(session_id)
        );
        let value = authenticated_json_expect_success(
            &self.client,
            self.authenticated_context.clone(),
            "GET",
            self.client.get(&url).timeout(Duration::from_secs(10)),
        )
        .await?;
        parse_cli_login_snapshot(&value)
    }

    /// `POST /model-access/cli-bridge-login/{session}/input` — deliver the
    /// operator's answer to the provider's prompt.
    pub async fn send_cli_login_input(
        &self,
        session_id: &str,
        input: &str,
    ) -> Result<CliLoginSnapshot, AppError> {
        let url = format!(
            "{}/model-access/cli-bridge-login/{}/input",
            self.base_url,
            encode_path_segment(session_id)
        );
        let value = post_json_expect_value_authenticated(
            &self.client,
            self.authenticated_context.clone(),
            &url,
            &serde_json::json!({ "input": input }),
            Duration::from_secs(10),
        )
        .await?;
        parse_cli_login_snapshot(&value)
    }

    /// `POST /model-access/cli-bridge-login/{session}/cancel` — stop the running
    /// login process.
    pub async fn cancel_cli_login(&self, session_id: &str) -> Result<CliLoginSnapshot, AppError> {
        let url = format!(
            "{}/model-access/cli-bridge-login/{}/cancel",
            self.base_url,
            encode_path_segment(session_id)
        );
        let value = post_json_expect_value_authenticated(
            &self.client,
            self.authenticated_context.clone(),
            &url,
            &serde_json::json!({}),
            Duration::from_secs(10),
        )
        .await?;
        parse_cli_login_snapshot(&value)
    }
}

/// One in-app official-CLI login session as the shell sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliLoginSnapshot {
    pub session_id: String,
    pub state: CloudCliLoginState,
    /// The provider's own terminal output (ANSI already stripped by the backend).
    pub transcript: String,
}

/// Percent-encode a path segment. The session id is a backend-generated UUID, so
/// this is defence in depth against a malformed id being pasted into a URL.
fn encode_path_segment(value: &str) -> String {
    value
        .bytes()
        .flat_map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~') {
                vec![c as char]
            } else {
                format!("%{:02X}", c).chars().collect()
            }
        })
        .collect()
}

fn parse_cli_login_snapshot(value: &Value) -> Result<CliLoginSnapshot, AppError> {
    let session_id = value
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| AppError::Parse("CLI login session id missing".to_string()))?
        .to_owned();
    let state = value
        .get("status")
        .and_then(Value::as_str)
        .and_then(CloudCliLoginState::from_wire)
        .ok_or_else(|| {
            AppError::Parse("CLI login session status missing or unknown".to_string())
        })?;
    Ok(CliLoginSnapshot {
        session_id,
        state,
        transcript: value
            .get("transcript")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

/// Parse the `GET /model-access/providers` JSON into the UI snapshot. Defensive:
/// only the exact compiled provider IDs and fixed official login command vectors
/// are accepted. A stale/spoofed response therefore cannot surface Gemini, case
/// variants, an unknown provider row, or substitute an executable/argv.
fn parse_cloud_access_snapshot(value: &Value) -> CloudAccessSnapshot {
    let is_allowed_byok = |provider: &str| matches!(provider, "anthropic" | "openai");
    let is_allowed_cli = |provider: &str| matches!(provider, "claude_code" | "codex");
    let expected_cli_login = |provider: &str| match provider {
        "claude_code" => Some(("claude", &["auth", "login"][..])),
        "codex" => Some(("codex", &["login"][..])),
        _ => None,
    };
    let byok = value
        .get("byok")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let provider = row.get("provider")?.as_str()?.to_owned();
                    if !is_allowed_byok(&provider) {
                        return None;
                    }
                    let label = row
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or(&provider)
                        .to_owned();
                    let configured =
                        row.get("status").and_then(Value::as_str) == Some("configured");
                    Some(CloudByokRow {
                        provider,
                        label,
                        configured,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let cli_bridge = value
        .get("cli_bridge")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let provider = row.get("provider")?.as_str()?.to_owned();
                    if !is_allowed_cli(&provider) {
                        return None;
                    }
                    let label = row
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or(&provider)
                        .to_owned();
                    let login = row.get("login");
                    let login_program = login
                        .and_then(|l| l.get("program"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let login_args_json = login
                        .and_then(|l| l.get("args"))
                        .and_then(Value::as_array)?;
                    let (expected_program, expected_args) = expected_cli_login(&provider)?;
                    if login_program != expected_program
                        || login_args_json.len() != expected_args.len()
                    {
                        return None;
                    }
                    let login_args = login_args_json
                        .iter()
                        .map(|arg| arg.as_str().map(str::to_owned))
                        .collect::<Option<Vec<_>>>()?;
                    if login_args
                        .iter()
                        .map(String::as_str)
                        .ne(expected_args.iter().copied())
                    {
                        return None;
                    }
                    let hint = login
                        .and_then(|l| l.get("hint"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let auth_status = CloudCliAuthStatus::from_wire(
                        row.get("auth_status")
                            .and_then(Value::as_str)
                            .unwrap_or("unavailable"),
                    );
                    Some(CloudCliRow {
                        provider,
                        label,
                        auth_status,
                        login_program,
                        login_args,
                        hint,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    CloudAccessSnapshot { byok, cli_bridge }
}

/// MT-153 C3: the immutable account context every account-scoped native client carries. `None` means no
/// account session is bound; the shared authenticated helpers below then fail with "Account login
/// required" BEFORE any socket is opened, so no unauthenticated request ever reaches the backend.
pub type AccountContext = Option<Arc<crate::local_account::AuthenticatedContext>>;

/// Send `request` through the canonical authenticated transport and, on a 2xx, decode its JSON body
/// only while the captured account context is still active. Non-2xx keeps the historical
/// `"{verb} non-success status {status}"` detail callers and panels already match on.
async fn authenticated_json_expect_success(
    client: &reqwest::Client,
    account: AccountContext,
    verb: &str,
    request: reqwest::RequestBuilder,
) -> Result<serde_json::Value, AppError> {
    authenticated_answer_expect_success(client, account, verb, request)
        .await
        .map(|(body, _)| body)
}

/// As [`authenticated_json_expect_success`], with the headers of the answer.
async fn authenticated_answer_expect_success(
    client: &reqwest::Client,
    account: AccountContext,
    verb: &str,
    request: reqwest::RequestBuilder,
) -> Result<(serde_json::Value, reqwest::header::HeaderMap), AppError> {
    let context = account.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let resp = send_canvas_request(client, Some(context.clone()), request).await?;
    if !resp.status().is_success() {
        return Err(AppError::Http(format!(
            "{verb} non-success status {}",
            resp.status()
        )));
    }
    let headers = resp.headers().clone();
    Ok((canvas_response_json(&context, resp).await?, headers))
}

/// Send `request` through the canonical authenticated transport and treat any 2xx as success.
async fn authenticated_expect_success(
    client: &reqwest::Client,
    account: AccountContext,
    verb: &str,
    request: reqwest::RequestBuilder,
) -> Result<(), AppError> {
    let resp = send_canvas_request(client, account, request).await?;
    if !resp.status().is_success() {
        return Err(AppError::Http(format!(
            "{verb} non-success status {}",
            resp.status()
        )));
    }
    Ok(())
}

/// POST `body` and treat any 2xx as success (the receipt body is not needed by the menu). A
/// non-success status (e.g. discard's 409 when not confirmed) is an [`AppError`], never a panic.
/// MT-153 C3: sent with the bound account session; no context => "Account login required".
async fn post_expect_success(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<(), AppError> {
    authenticated_expect_success(
        client,
        account,
        "POST",
        client.post(url).timeout(Duration::from_secs(5)).json(body),
    )
    .await
}

/// Authenticated counterpart of [`post_json_expect_value`] for account-scoped routes.
async fn post_json_expect_value_authenticated(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, AppError> {
    authenticated_json_expect_success(
        client,
        account,
        "POST",
        client.post(url).timeout(timeout).json(body),
    )
    .await
}

/// POST `body`, require a 2xx response, and return the JSON body. Used when a receipt body matters
/// (MT-101 model-session `/jobs` creation); non-2xx and parse failures are surfaced, never treated as a
/// successful launch.
async fn post_json_expect_value(
    client: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, AppError> {
    let resp = client
        .post(url)
        .timeout(timeout)
        .json(body)
        .send()
        .await
        .map_err(|e| AppError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(AppError::Http(format!(
            "POST non-success status {}",
            resp.status()
        )));
    }
    resp.json()
        .await
        .map_err(|e| AppError::Parse(e.to_string()))
}

/// PATCH `body` and treat any 2xx as success (MT-153 C3: authenticated account session).
async fn patch_expect_success(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<(), AppError> {
    authenticated_expect_success(
        client,
        account,
        "PATCH",
        client.patch(url).timeout(Duration::from_secs(5)).json(body),
    )
    .await
}

/// DELETE `url` and treat any 2xx as success (MT-153 C3: authenticated account session).
async fn delete_expect_success(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<(), AppError> {
    authenticated_expect_success(
        client,
        account,
        "DELETE",
        client.delete(url).timeout(Duration::from_secs(5)),
    )
    .await
}

/// GET `url?query` and return the string at top-level JSON `field` (e.g. the diff's `patch`).
async fn get_json_field(
    client: &reqwest::Client,
    account: Option<Arc<crate::local_account::AuthenticatedContext>>,
    url: &str,
    query: &[(String, String)],
    field: &str,
) -> Result<String, AppError> {
    let v = get_json_authenticated(client, account, url, query).await?;
    let text = v
        .get(field)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_owned();
    Ok(text)
}

/// GET `url?query` and render the verified `SourceControlBlame.lines[]` (`{commit_id, content}`) into a
/// monospace `"{short_commit}  {content}"` block for the V1 blame display.
async fn fetch_blame_text(
    client: &reqwest::Client,
    account: Option<Arc<crate::local_account::AuthenticatedContext>>,
    url: &str,
    query: &[(String, String)],
) -> Result<String, AppError> {
    let v = get_json_authenticated(client, account, url, query).await?;
    let mut out = String::new();
    if let Some(lines) = v.get("lines").and_then(|x| x.as_array()) {
        for line in lines {
            let commit = line.get("commit_id").and_then(|x| x.as_str()).unwrap_or("");
            let short = commit.chars().take(8).collect::<String>();
            let content = line.get("content").and_then(|x| x.as_str()).unwrap_or("");
            out.push_str(&format!("{short}  {content}\n"));
        }
    }
    Ok(out)
}

/// GET `url?query` and parse the JSON body. A non-success status or parse failure is an [`AppError`].
/// MT-153 C3: sent with the bound account session; no context => "Account login required".
async fn get_json(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<serde_json::Value, AppError> {
    authenticated_json_expect_success(
        client,
        account,
        "GET",
        client.get(url).query(query).timeout(Duration::from_secs(5)),
    )
    .await
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// MT-023 (C6) off-thread client for the bottom-drawer stash-shelf card data.
//
// Every endpoint here was VERIFIED READ-ONLY against `src/backend/handshake_core` (the real running
// backend), NOT taken from the MT-023 contract body (whose `binds_backend_api` was STALE, the MT-022
// lesson):
//   - The contract named `GET /workspaces/:ws/loom/views/table?content_type=list` and
//     `GET /workspaces/:ws/loom/views/calendar` returning `{ "blocks": [...], "total": N }`. NONE of
//     that exists. `parse_view_type` (handshake_core::api::loom) accepts ONLY
//     {all,unlinked,sorted,pins,favorites} — `table`/`calendar` return HTTP 400 HSK-400-LOOM-VIEW-TYPE.
//     `LoomViewResponse` is `#[serde(tag="view_type")]` with NO `total` field; the count is
//     `blocks.len()`. And `content_type=list` is invalid — `LoomBlockContentType` has no `list`
//     variant (valid: note,file,annotated_file,tag_hub,journal,canvas,view_def → HSK-400 otherwise).
//   - The REAL countable surface is `GET /workspaces/:ws/loom/views/all?content_type=<ct>` (handler
//     `query_loom_view`, `LoomViewQuery.content_type`), response `{ "view_type":"all","blocks":[...] }`.
//     Notes card → content_type=note (exists); the contract's "Lists" maps to the saved
//     block-collection views, whose real content_type is `view_def` (MT-262 BlockCollectionViews).
//   - Agenda has no calendar view to read; the contract's own `ports_from_react` directs the daily
//     journal as the data source: `PUT /workspaces/:ws/loom/journals/:date` (handler
//     `open_daily_journal`, returns a single `LoomBlock`). Badge = 1 if today's journal block has a
//     title/content, else 0; subtitle = its title.
//
// All follow the MT-020/021 off-thread shape: spawn on the app's tokio runtime, deliver the outcome
// into an `Arc<Mutex<Option<Result<..>>>>` the egui UI thread drains next frame (HBR-QUIET — the render
// thread is NEVER blocked on the network). Speaks `serde_json::Value` so it never depends on the
// `handshake_core` crate's types.

/// The four drawer card kinds whose badge data this client fetches. Mail makes NO backend call (the
/// contract: no mail backend exists yet), so it has no variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerDataKind {
    /// Today's daily journal (`PUT /loom/journals/{today}`): badge = has-content, subtitle = title.
    Agenda,
    /// Saved block-collection views (`GET /loom/views/all?content_type=view_def`): badge = count.
    Lists,
    /// Note blocks (`GET /loom/views/all?content_type=note`): badge = count.
    Notes,
}

impl DrawerDataKind {
    /// The verified `content_type` query value for the count fetch. `Agenda` uses the journal endpoint
    /// (not a view count), so it has no content_type and returns `None`.
    pub fn content_type(self) -> Option<&'static str> {
        match self {
            DrawerDataKind::Agenda => None,
            // The contract's "Lists" = saved block-collection views; their real content_type is
            // `view_def` (no `list` content_type exists — disclosed MT-023 deviation).
            DrawerDataKind::Lists => Some("view_def"),
            DrawerDataKind::Notes => Some("note"),
        }
    }
}

/// The externally-meaningful result of one drawer card fetch: the badge count plus a one-line subtitle.
/// `Ok` carries the live data; `Err(msg)` a failure the card surfaces without crashing the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerCardData {
    /// Badge count (CONTROL-023-D: a missing/empty result defaults to 0, never an error).
    pub badge_count: u32,
    /// One-line subtitle (e.g. the journal title, or a "N items" summary).
    pub subtitle: String,
}

/// One-slot delivery cell for an off-thread drawer-card fetch result, keyed by which card it is. The
/// spawned task writes `(kind, Ok(data))` / `(kind, Err(msg))`; the egui UI thread drains it next frame
/// and folds it into the matching card (same `Arc<Mutex<Option<..>>>` pattern as the SCM/rename cells).
pub type DrawerDataCell = Arc<Mutex<Option<(DrawerDataKind, Result<DrawerCardData, String>)>>>;

/// REST client for the VERIFIED Loom view-count + daily-journal surfaces the MT-023 bottom drawer reads.
#[derive(Clone)]
pub struct DrawerDataClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl DrawerDataClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn views_all_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/views/all",
            self.base_url, workspace_id
        )
    }

    fn journal_url(&self, workspace_id: &str, journal_date: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/journals/{}",
            self.base_url, workspace_id, journal_date
        )
    }

    /// Pure request builder for a view-count fetch: `GET /loom/views/all?content_type=<ct>`. Split out so
    /// a unit test asserts the EXACT verified URL + query without a live backend (the spawn path routes
    /// through this same builder). `kind` must be `Lists` or `Notes` (Agenda has no content_type).
    pub fn count_request(&self, workspace_id: &str, kind: DrawerDataKind) -> GetRequestSpec {
        let content_type = kind
            .content_type()
            .expect("count_request requires a content_type kind (Lists/Notes), not Agenda");
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.views_all_url(workspace_id),
            query: vec![("content_type".to_owned(), content_type.to_owned())],
        }
    }

    /// Pure request builder for the Agenda fetch: `PUT /loom/journals/{today}` (the journal endpoint is a
    /// PUT — `open_daily_journal` get-or-creates today's journal block). No body.
    pub fn journal_request(&self, workspace_id: &str, journal_date: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Put,
            url: self.journal_url(workspace_id, journal_date),
            body: None,
        }
    }

    /// Fetch the Lists/Notes badge count off the UI thread, delivering `(kind, Ok/Err)` into `cell`. The
    /// count is `blocks.len()` from the verified `{ "view_type":"all","blocks":[...] }` response
    /// (CONTROL-023-D: an absent/empty `blocks` array yields 0, never an error).
    pub fn fetch_count(&self, workspace_id: &str, kind: DrawerDataKind, cell: DrawerDataCell) {
        let spec = self.count_request(workspace_id, kind);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_view_count(&client, account, &spec.url, &spec.query).await;
            deliver_drawer(&cell, kind, result.map_err(|e| e.to_string()));
        });
    }

    /// Fetch today's Agenda data off the UI thread, delivering `(Agenda, Ok/Err)` into `cell`. Badge = 1
    /// if today's journal block has a non-empty title, else 0; subtitle = the title (or "No agenda today").
    pub fn fetch_agenda(&self, workspace_id: &str, journal_date: &str, cell: DrawerDataCell) {
        let spec = self.journal_request(workspace_id, journal_date);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_daily_journal(&client, account, &spec.url).await;
            deliver_drawer(
                &cell,
                DrawerDataKind::Agenda,
                result.map_err(|e| e.to_string()),
            );
        });
    }
}

/// Write a drawer fetch result into a [`DrawerDataCell`].
fn deliver_drawer(
    cell: &DrawerDataCell,
    kind: DrawerDataKind,
    result: Result<DrawerCardData, String>,
) {
    if let Ok(mut slot) = cell.lock() {
        *slot = Some((kind, result));
    }
}

/// `GET {url}?{query}` and count the `blocks` array length from the verified `LoomViewResponse::All`
/// shape `{ "view_type":"all", "blocks":[...] }`. A missing/null `blocks` field counts as 0
/// (CONTROL-023-D — never an error). A non-success status or parse failure is an [`AppError`].
async fn fetch_view_count(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<DrawerCardData, AppError> {
    let v = get_json(client, account, url, query).await?;
    let count = v
        .get("blocks")
        .and_then(|b| b.as_array())
        .map(|a| a.len())
        .unwrap_or(0) as u32;
    let subtitle = if count == 1 {
        "1 item".to_owned()
    } else {
        format!("{count} items")
    };
    Ok(DrawerCardData {
        badge_count: count,
        subtitle,
    })
}

/// `PUT {url}` (no body) and read today's daily-journal block (the verified `open_daily_journal`
/// response is a single `LoomBlock`). Badge = 1 if the block has a non-empty `title`, else 0; subtitle
/// is the title (or a "No agenda today" fallback). A non-success status or parse failure is an
/// [`AppError`], never a panic.
async fn fetch_daily_journal(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<DrawerCardData, AppError> {
    let v = authenticated_json_expect_success(
        client,
        account,
        "PUT journal",
        client.put(url).timeout(Duration::from_secs(5)),
    )
    .await?;
    let title = v
        .get("title")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty());
    match title {
        Some(t) => Ok(DrawerCardData {
            badge_count: 1,
            subtitle: t.to_owned(),
        }),
        None => Ok(DrawerCardData {
            badge_count: 0,
            subtitle: "No agenda today".to_owned(),
        }),
    }
}

impl LayoutTransport for WorkbenchLayoutClient {
    /// `GET /workspaces/:id/workbench/layout`. The backend's `WorkbenchLayoutResponse` carries the
    /// required `layout_state: Option<Value>` field — explicit `null` means first run (`Ok(None)`), while
    /// a missing field is a malformed response and therefore a transport error.
    /// A non-success status or a transport error is a TRANSIENT [`LayoutError::Transport`].
    fn load(&self, workspace_id: &str) -> Result<Option<Value>, LayoutError> {
        let url = self.layout_url(workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.block_on(async move {
            let resp = crate::local_account::AuthenticatedRequest::new(
                client.clone(),
                account.clone(),
                client
                    .get(&url)
                    .header("x-hsk-layout-schema", crate::layout_persistence::LAYOUT_SCHEMA_ID)
                    .timeout(LAYOUT_REQUEST_TIMEOUT),
            )
            .send()
            .await
            .map_err(|e| LayoutError::Transport(e.to_string()))?;
            if !resp.status().is_success() {
                return Err(LayoutError::Transport(format!(
                    "GET layout non-success status {}",
                    resp.status()
                )));
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| LayoutError::Transport(e.to_string()))?;
            // The response contract requires the field. Only an explicit null means first run; accepting
            // an absent field would misclassify a malformed/backend-incompatible response as success.
            match body.get("layout_state") {
                Some(Value::Null) => Ok(None),
                Some(v) => Ok(Some(v.clone())),
                None => Err(LayoutError::Transport(
                    "GET layout response missing required `layout_state` field".to_owned(),
                )),
            }
        })
    }

    /// `PUT /workspaces/:id/workbench/layout` with `SaveWorkbenchLayoutRequest { layout_state }`.
    /// A refusal of this layout or of this person is [`LayoutError::Refused`]. Any other non-success status
    /// or a transport error is a TRANSIENT [`LayoutError::Transport`] the manager retries; the in-memory
    /// layout is unaffected by a save failure.
    fn save(&self, workspace_id: &str, layout_state: Value) -> Result<(), LayoutError> {
        let url = self.layout_url(workspace_id);
        let client = self.client.clone();
        let request_body = serde_json::json!({ "layout_state": layout_state });
        let account = self.authenticated_context.clone();
        self.runtime.block_on(async move {
            let resp = crate::local_account::AuthenticatedRequest::new(
                client.clone(),
                account.clone(),
                client
                    .put(&url)
                    .timeout(LAYOUT_REQUEST_TIMEOUT)
                    .json(&request_body),
            )
            .send()
            .await
            .map_err(|e| LayoutError::Transport(e.to_string()))?;
            if !resp.status().is_success() {
                let message = format!("PUT layout non-success status {}", resp.status());
                return Err(match resp.status().as_u16() {
                    400 | 401 | 403 | 404 | 413 | 422 => LayoutError::Refused(message),
                    _ => LayoutError::Transport(message),
                });
            }
            Ok(())
        })
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// MT-024 (C6) off-thread client for the bottom-drawer CARD ACTION backend mutations.
//
// The MT-023 drawer renders four TYPE cards (Agenda/Mail/Lists/Notes). MT-024 wires the typed action
// menu the cards expose. The PERSISTING actions route through THIS client; every endpoint + body was
// VERIFIED READ-ONLY against `src/backend/handshake_core` (the real running backend), NOT taken from
// the MT-024 contract body (whose `binds_backend_api` was partly STALE — the MT-022/MT-023 lesson):
//
//   - PIN: `PUT /workspaces/:ws/loom/blocks/:block_id/pin-order` (handler `set_loom_block_pin_order`,
//     MT-183). VERIFIED body field is `{ "pin_order": <i32|null> }` (struct `SetPinOrderRequest`) —
//     NOT the contract's `{ "ordinal": 0 }`. To bring a card to the top we send `pin_order: 0`.
//   - DISCARD: `DELETE /workspaces/:ws/loom/blocks/:block_id` (handler `delete_loom_block`). Bodyless.
//   - STOW: the contract proposed `PATCH ... { metadata: { stash_state } }` OR `{ content_type }`.
//     NEITHER is patchable: the VERIFIED `LoomBlockUpdate` (storage/loom.rs) has ONLY
//     {title,pinned,favorite,journal_date,pin_order} — there is NO `metadata`, `stash_state`, or
//     `content_type` field on the PATCH. The contract's OWN implementation_note names the fallback:
//     the tag-edge approach. So STOW = `POST /workspaces/:ws/loom/edges` with
//     `{ source_block_id, target_block_id:<stash hub>, edge_type:"tag", created_by:"user",
//        target_title:"stash" }` (VERIFIED `CreateLoomEdgeRequest`; `ensure_edge_target_exists`
//     get-or-creates the `stash` TagHub on first use, so no separate hub-creation call is needed).
//   - ATTACH-EVIDENCE: `POST /diagnostics` (handler `create_diagnostic`, body `DiagnosticInput`).
//     VERIFIED enum values: `source` ∈ {lsp,terminal,validator,engine,connector,system,plugin:*,
//     matcher:*} and `surface` ∈ {monaco,canvas,sheet,terminal,connector,system} — the contract's
//     `source:"user"` + `surface:"drawer"` do NOT exist and would HTTP-400. We send the honest closest
//     valid values `source:"system"`, `surface:"system"`, severity `"info"`, and carry the stashed
//     block id in `evidence_refs.artifact_hashes` (the VERIFIED `EvidenceRefs.artifact_hashes` field).
//   - CONVERT-TO-ARTIFACT: there is NO backend surface to change a block's content_type (no PATCH
//     field, no dedicated endpoint). It therefore CANNOT be wired honestly and remains a disabled V1
//     menu item (same treatment as the existing MT-021 `convert_artifact` stub) — disclosed deviation.
//
// All follow the MT-020/021/023 off-thread shape: spawn on the app's tokio runtime, deliver the
// outcome into an `Arc<Mutex<Option<Result<..>>>>` the egui UI thread drains next frame (HBR-QUIET —
// the render thread is NEVER blocked on the network). Speaks `serde_json::Value` so it never depends on
// the `handshake_core` crate's types.

/// One-slot delivery cell for an off-thread drawer-card action result. `Ok(())` on a 2xx (the card
/// removes/refreshes optimistically AFTER the backend confirms), `Err(msg)` on failure (the card stays
/// and the drawer surfaces the error). Same shape as the SCM/canvas receipt cells.
pub type DrawerActionCell = Arc<Mutex<Option<Result<(), String>>>>;

/// The well-known title of the per-workspace "stash" TagHub a Stow action tags blocks into. The
/// backend `ensure_edge_target_exists` get-or-creates a TagHub with this title on first tag-edge
/// creation, so Stow never needs a separate hub-creation round-trip.
pub const STASH_TAG_TITLE: &str = "stash";

/// The deterministic block id of the per-workspace stash TagHub. A stable, content-addressable id
/// (`stash` hub is a singleton per workspace) so repeated Stows tag the SAME hub and a swarm reader can
/// address it. `ensure_edge_target_exists` creates it with `content_type=tag_hub` + `target_title` on
/// the first Stow if absent.
pub const STASH_TAG_HUB_BLOCK_ID: &str = "tag-hub-stash";

/// REST client for the VERIFIED Loom-block + diagnostics surfaces the MT-024 drawer card ACTIONS
/// mutate: pin-order (Pin), block delete (Discard), tag-edge (Stow), and diagnostic create
/// (Attach-evidence). Mirrors the `LoomBlockClient`/`CanvasClient` shape exactly.
#[derive(Clone)]
pub struct DrawerActionClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl DrawerActionClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn pin_order_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}/pin-order",
            self.base_url, workspace_id, block_id
        )
    }

    fn block_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}",
            self.base_url, workspace_id, block_id
        )
    }

    fn edges_url(&self, workspace_id: &str) -> String {
        format!("{}/workspaces/{}/loom/edges", self.base_url, workspace_id)
    }

    fn diagnostics_url(&self) -> String {
        format!("{}/diagnostics", self.base_url)
    }

    // ── Pin ─────────────────────────────────────────────────────────────────────────────────────────

    /// Pure request builder for [`pin_to_top`](Self::pin_to_top): `PUT /loom/blocks/:id/pin-order` with
    /// `{ "pin_order": <ordinal> }`. The field is `pin_order` (VERIFIED `SetPinOrderRequest`), NOT the
    /// contract's `ordinal`. Bring-to-top sends ordinal 0.
    pub fn pin_order_request(
        &self,
        workspace_id: &str,
        block_id: &str,
        ordinal: i32,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Put,
            url: self.pin_order_url(workspace_id, block_id),
            body: Some(serde_json::json!({ "pin_order": ordinal })),
        }
    }

    /// Bring a card's block to the top of the Pins grid (ordinal 0) off the UI thread, delivering the
    /// result into `cell`.
    pub fn pin_to_top(&self, workspace_id: &str, block_id: &str, cell: DrawerActionCell) {
        let spec = self.pin_order_request(workspace_id, block_id, 0);
        let body = spec.body.unwrap_or_default();
        self.spawn_put_receipt(spec.url, body, cell);
    }

    // ── Discard ─────────────────────────────────────────────────────────────────────────────────────

    /// Pure request builder for [`discard`](Self::discard): `DELETE /loom/blocks/:id`, bodyless.
    pub fn discard_request(&self, workspace_id: &str, block_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Delete,
            url: self.block_url(workspace_id, block_id),
            body: None,
        }
    }

    /// DELETE the card's block off the UI thread, delivering the result into `cell`. DESTRUCTIVE: the
    /// caller MUST only invoke this after the confirm-discard guard is `true` (HBR-STOP / RISK-024-A).
    pub fn discard(&self, workspace_id: &str, block_id: &str, cell: DrawerActionCell) {
        let spec = self.discard_request(workspace_id, block_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = delete_expect_success(&client, account, &spec.url).await;
            deliver_drawer_action(&cell, result);
        });
    }

    // ── Stow (tag-edge to the stash TagHub) ───────────────────────────────────────────────────────────

    /// Pure request builder for [`stow`](Self::stow): `POST /loom/edges` with a VERIFIED
    /// `CreateLoomEdgeRequest` that tags the card's block into the per-workspace `stash` TagHub. The
    /// `target_title` lets `ensure_edge_target_exists` get-or-create the hub on first use.
    pub fn stow_request(&self, workspace_id: &str, block_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: self.edges_url(workspace_id),
            body: Some(serde_json::json!({
                "source_block_id": block_id,
                "target_block_id": STASH_TAG_HUB_BLOCK_ID,
                "edge_type": "tag",
                "created_by": "user",
                "target_title": STASH_TAG_TITLE,
            })),
        }
    }

    /// Tag the card's block into the `stash` TagHub off the UI thread, delivering the result into `cell`.
    pub fn stow(&self, workspace_id: &str, block_id: &str, cell: DrawerActionCell) {
        let spec = self.stow_request(workspace_id, block_id);
        let body = spec.body.unwrap_or_default();
        self.spawn_post_receipt(spec.url, body, cell);
    }

    // ── Attach evidence (diagnostic create) ──────────────────────────────────────────────────────────

    /// Pure request builder for [`attach_evidence`](Self::attach_evidence): `POST /diagnostics` with a
    /// VERIFIED `DiagnosticInput`. `source:"system"` + `surface:"system"` are the honest closest valid
    /// enum values (the contract's `user`/`drawer` do not exist); the stashed block id is carried in
    /// `evidence_refs.artifact_hashes`. `job_id` is the active job when present (AC-024-9).
    pub fn attach_evidence_request(
        &self,
        workspace_id: &str,
        block_id: &str,
        block_title: &str,
        job_id: Option<&str>,
    ) -> RequestSpec {
        let mut body = serde_json::json!({
            "title": format!("Evidence: {block_title}"),
            "message": "Attached from drawer stash shelf",
            "severity": "info",
            "source": "system",
            "surface": "system",
            "wsid": workspace_id,
            "evidence_refs": { "artifact_hashes": { block_id: block_id } },
        });
        if let Some(job_id) = job_id {
            body["job_id"] = serde_json::Value::String(job_id.to_owned());
        }
        RequestSpec {
            method: HttpMethod::Post,
            url: self.diagnostics_url(),
            body: Some(body),
        }
    }

    /// Record the card's block as an evidence diagnostic off the UI thread, delivering the result into
    /// `cell`. The caller is responsible for the AC-024-9 "no active job" pre-check (it shows a tooltip
    /// and makes NO call when there is no active job).
    pub fn attach_evidence(
        &self,
        workspace_id: &str,
        block_id: &str,
        block_title: &str,
        job_id: Option<&str>,
        cell: DrawerActionCell,
    ) {
        let spec = self.attach_evidence_request(workspace_id, block_id, block_title, job_id);
        let body = spec.body.unwrap_or_default();
        self.spawn_post_receipt(spec.url, body, cell);
    }

    // ── Shared spawns ────────────────────────────────────────────────────────────────────────────────

    fn spawn_post_receipt(&self, url: String, body: serde_json::Value, cell: DrawerActionCell) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_expect_success(&client, account, &url, &body).await;
            deliver_drawer_action(&cell, result);
        });
    }

    fn spawn_put_receipt(&self, url: String, body: serde_json::Value, cell: DrawerActionCell) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = put_expect_success(&client, account, &url, &body).await;
            deliver_drawer_action(&cell, result);
        });
    }
}

/// Write a drawer-action receipt result into a [`DrawerActionCell`].
fn deliver_drawer_action(cell: &DrawerActionCell, result: Result<(), AppError>) {
    if let Ok(mut slot) = cell.lock() {
        *slot = Some(result.map_err(|e| e.to_string()));
    }
}

/// PUT `body` and treat any 2xx as success (the pin-order receipt body is not needed by the card).
async fn put_expect_success(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<(), AppError> {
    authenticated_expect_success(
        client,
        account,
        "PUT",
        client.put(url).timeout(Duration::from_secs(5)).json(body),
    )
    .await
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-021 Loom-graph transport (REUSE the existing reqwest/timeout/error shape).
//
// The native Loom GRAPH VIEW (`graph::graph_view::LoomGraphView`) binds the EXISTING handshake_core
// Loom read APIs through THIS client (NOT Tauri — the contract's "Tauri command" reference is the
// legacy React/webview stack; this is the native egui app, so it uses the same HTTP client every other
// MT-008/014/015 surface uses). Two modes, both VERIFIED READ-ONLY against `src/backend/handshake_core`:
//   - GLOBAL: `GET /workspaces/:ws/loom/graph/global?node_limit=5000&hub_degree_threshold=0` ->
//     `LoomGraph`. Disabling hub suppression is required for the MT-021 "all LoomBlocks" graph; a
//     valid backend-capped response remains renderable with an explicit truncation affordance.
//   - LOCAL: `GET /workspaces/:ws/loom/graph/local?start_block_id={id}&max_depth={depth}&node_limit=200`
//     -> `LoomGraph`, the authoritative undirected SurrealDB neighbourhood with real LoomEdges.
//
// `views/all` remains the independent count oracle used by the managed-SurrealDB proof. `graph-search` is a
// heterogeneous retrieval/search surface, not a graph projection, and MUST NOT be used to fabricate
// star edges for this view.
//
// Follows the MT-020/021/023 off-thread shape: spawn on the app's tokio runtime, deliver the parsed
// graph into a queued `Arc<Mutex<VecDeque<LoomGraphDelivery>>>` the UI drains next frame (HBR-QUIET — the
// render thread is NEVER blocked on the network). Speaks `serde_json::Value` so it never depends on the
// `handshake_core` crate's types; the parsed node/edge shapes are the widget's own
// `graph::graph_view::{GraphNode, GraphEdge}` (the field-correct reuse of the verified backend shapes).
// ═════════════════════════════════════════════════════════════════════════════════════════════════

use crate::graph::graph_view::{GraphEdge, GraphNode};

/// The externally-meaningful result of a Loom-graph fetch: the node + edge lists the
/// [`crate::graph::graph_view::LoomGraphView`] renders. `Ok` carries the live graph; `Err(msg)` a
/// failure the view surfaces as an error label (AC8) instead of crashing.
pub type LoomGraphCell = Arc<Mutex<VecDeque<LoomGraphDelivery>>>;

/// The exact graph projection a request targets. This is carried through the asynchronous transport so
/// the host can reject deliveries for a previous mode, focus block, depth, or workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoomGraphRequestMode {
    Global,
    Local { focus_block_id: String, depth: u32 },
}

/// Monotonic host generation plus every input that makes one graph response meaningful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoomGraphRequestIdentity {
    pub generation: u64,
    pub workspace_id: String,
    pub mode: LoomGraphRequestMode,
}

impl LoomGraphRequestIdentity {
    pub fn global(generation: u64, workspace_id: impl Into<String>) -> Self {
        Self {
            generation,
            workspace_id: workspace_id.into(),
            mode: LoomGraphRequestMode::Global,
        }
    }

    pub fn local(
        generation: u64,
        workspace_id: impl Into<String>,
        focus_block_id: impl Into<String>,
        depth: u32,
    ) -> Self {
        Self {
            generation,
            workspace_id: workspace_id.into(),
            mode: LoomGraphRequestMode::Local {
                focus_block_id: focus_block_id.into(),
                depth: depth.clamp(MIN_BACKLINK_DEPTH, MAX_BACKLINK_DEPTH),
            },
        }
    }
}

/// One completed graph request. A queue is required here: an older completion must never overwrite a
/// newer completion before the UI thread gets a chance to validate both identities.
#[derive(Debug)]
pub struct LoomGraphDelivery {
    pub request: LoomGraphRequestIdentity,
    pub result: Result<LoomGraphData, String>,
}

/// A parsed Loom graph (nodes + edges) plus the focus block id the fetch was for (so a stale delivery
/// for a previous mode/block can be detected by the host).
#[derive(Debug, Clone, PartialEq)]
pub struct LoomGraphData {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// The backend deliberately capped this projection. The graph remains valid and renderable, but the
    /// view must disclose that the returned node count is not the complete canonical set.
    pub truncated: bool,
    /// Hub ids deliberately excluded by the backend projection policy. Kept as metadata rather than
    /// converting a valid bounded graph into a fatal transport error.
    pub suppressed_hub_ids: Vec<String>,
}

/// REST client for the VERIFIED Loom graph read surfaces the MT-021 graph view binds: `graph/global`
/// and `graph/local`. Mirrors the `DrawerDataClient` off-thread delivery shape.
#[derive(Clone)]
pub struct LoomGraphClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl LoomGraphClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client().clone(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn global_graph_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/graph/global",
            self.base_url, workspace_id
        )
    }

    fn local_graph_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/graph/local",
            self.base_url, workspace_id
        )
    }

    /// Pure request builder for the GLOBAL graph fetch. Hub suppression is disabled so every block is
    /// present up to the backend's explicit hard ceiling; a capped projection remains visibly partial.
    pub fn global_request(&self, workspace_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.global_graph_url(workspace_id),
            query: vec![
                ("node_limit".to_owned(), "5000".to_owned()),
                ("hub_degree_threshold".to_owned(), "0".to_owned()),
            ],
        }
    }

    /// Pure request builder for the LOCAL neighbourhood fetch. The canonical route keys traversal by
    /// stable block id, never by a title search.
    pub fn local_request(&self, workspace_id: &str, block_id: &str) -> GetRequestSpec {
        self.local_request_with_depth(workspace_id, block_id, DEFAULT_BACKLINK_DEPTH)
    }

    /// WP-KERNEL-012 MT-080 (E11 host-mount, AC-080-3 / MT-060 deep wiring): the DEPTH-parameterized
    /// variant of [`local_request`](Self::local_request). The graph view's MT-060 link-depth slider fires
    /// `GraphEvent::DepthChanged { depth }`; the host re-fires the EXISTING `graph/local` endpoint with a
    /// new `max_depth` (NO new endpoint — only the verified query parameter changes). `depth` is
    /// clamped to `[MIN..=MAX]_BACKLINK_DEPTH` so a slider/agent value can never send an out-of-range or
    /// abusive depth to the backend. `local_request` delegates here with the default depth, so the two stay
    /// one builder (no second URL surface to drift).
    pub fn local_request_with_depth(
        &self,
        workspace_id: &str,
        block_id: &str,
        depth: u32,
    ) -> GetRequestSpec {
        let depth = depth.clamp(MIN_BACKLINK_DEPTH, MAX_BACKLINK_DEPTH);
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.local_graph_url(workspace_id),
            query: vec![
                ("start_block_id".to_owned(), block_id.to_owned()),
                ("max_depth".to_owned(), depth.to_string()),
                ("node_limit".to_owned(), "200".to_owned()),
            ],
        }
    }

    /// Fetch the GLOBAL graph (all blocks) off the UI thread, delivering the parsed graph into `cell`.
    pub fn fetch_global(&self, workspace_id: &str, generation: u64, cell: LoomGraphCell) {
        let spec = self.global_request(workspace_id);
        let request = LoomGraphRequestIdentity::global(generation, workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_graph_projection(&client, account, &spec.url, &spec.query).await;
            deliver_graph(&cell, request, result.map_err(|e| e.to_string()));
        });
    }

    /// Fetch the LOCAL neighbourhood of the focused block off the UI thread, delivering the parsed graph
    /// into `cell`. `focus_block_id` is the stable id the canonical local traversal requires.
    pub fn fetch_local(
        &self,
        workspace_id: &str,
        focus_block_id: &str,
        focus_title: &str,
        generation: u64,
        cell: LoomGraphCell,
    ) {
        self.fetch_local_with_depth(
            workspace_id,
            focus_block_id,
            focus_title,
            DEFAULT_BACKLINK_DEPTH,
            generation,
            cell,
        );
    }

    /// WP-KERNEL-012 MT-080 (AC-080-3 / MT-060): fetch the LOCAL neighbourhood at a specific
    /// `max_depth`, the re-query the host fires on `GraphEvent::DepthChanged`. Same off-thread spawn +
    /// parse path as [`fetch_local`](Self::fetch_local); only the query `max_depth` differs (the
    /// EXISTING endpoint, NO new route). `fetch_local` delegates here with the default depth.
    pub fn fetch_local_with_depth(
        &self,
        workspace_id: &str,
        focus_block_id: &str,
        _focus_title: &str,
        depth: u32,
        generation: u64,
        cell: LoomGraphCell,
    ) {
        let spec = self.local_request_with_depth(workspace_id, focus_block_id, depth);
        let request =
            LoomGraphRequestIdentity::local(generation, workspace_id, focus_block_id, depth);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_graph_projection(&client, account, &spec.url, &spec.query).await;
            deliver_graph(&cell, request, result.map_err(|e| e.to_string()));
        });
    }
}

/// WP-KERNEL-012 MT-080 (MT-060 link-depth): the default `max_depth` the local neighbourhood fetch
/// uses (the value `local_request` carried before the depth parameter was threaded — unchanged behavior
/// for the non-depth path).
pub const DEFAULT_BACKLINK_DEPTH: u32 = 2;
/// The minimum `max_depth` the depth-parameterized graph re-query will send. A depth of 1 is the
/// focused block plus its direct neighbours (the shallowest useful local view).
pub const MIN_BACKLINK_DEPTH: u32 = 1;
/// The maximum `max_depth` the depth-parameterized graph re-query will send. Clamps a slider/agent
/// value so an out-of-range depth can never reach the backend as an abusive traversal (RISK-080-3 — the
/// re-query stays inside the verified endpoint's safe envelope).
pub const MAX_BACKLINK_DEPTH: u32 = 5;

/// Write a graph fetch result into a [`LoomGraphCell`].
fn deliver_graph(
    cell: &LoomGraphCell,
    request: LoomGraphRequestIdentity,
    result: Result<LoomGraphData, String>,
) {
    if let Ok(mut queue) = cell.lock() {
        queue.push_back(LoomGraphDelivery { request, result });
    }
}

/// Parse one verified `LoomBlock` JSON object into a [`GraphNode`]. `title` falls back to the block id
/// when null/empty so a node is never label-less. `content_type` defaults to "other" (slate) when
/// absent. Returns `None` only when the block has no `block_id` (a malformed row is skipped, not faked).
fn block_to_node(block: &serde_json::Value) -> Option<GraphNode> {
    let block_id = block
        .get("block_id")
        .and_then(|x| x.as_str())
        .filter(|id| !id.trim().is_empty())?
        .to_owned();
    let title = block
        .get("title")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&block_id)
        .to_owned();
    let content_type = block
        .get("content_type")
        .and_then(|x| x.as_str())
        .unwrap_or("other")
        .to_owned();
    Some(GraphNode::new(block_id, title, content_type))
}

/// `GET {url}?{query}` and parse the canonical backend `LoomGraph` projection. Both local and global
/// routes return `{nodes:[{block,...}], edges:[{edge,...}], truncated, suppressed_hub_ids?}`. The
/// backend deliberately omits `suppressed_hub_ids` when it is empty, so absence decodes as an empty
/// list; when present it remains strictly typed. Empty node/edge arrays are a valid workspace (AC7).
async fn fetch_graph_projection(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<LoomGraphData, AppError> {
    let v = get_json(client, account, url, query).await?;
    parse_graph_projection(v)
}

fn parse_graph_projection(v: Value) -> Result<LoomGraphData, AppError> {
    let truncated = v
        .get("truncated")
        .and_then(Value::as_bool)
        .ok_or_else(|| AppError::Parse("LoomGraph.truncated must be a bool".to_owned()))?;
    let mut suppressed_hub_ids = Vec::new();
    if let Some(suppressed_value) = v.get("suppressed_hub_ids") {
        let suppressed_rows = suppressed_value.as_array().ok_or_else(|| {
            AppError::Parse("LoomGraph.suppressed_hub_ids must be an array".to_owned())
        })?;
        suppressed_hub_ids.reserve(suppressed_rows.len());
        for (index, id) in suppressed_rows.iter().enumerate() {
            let id = id
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    AppError::Parse(format!(
                        "LoomGraph.suppressed_hub_ids[{index}] must be a non-empty string"
                    ))
                })?;
            suppressed_hub_ids.push(id.to_owned());
        }
    }

    let node_rows = v
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Parse("LoomGraph.nodes must be an array".to_owned()))?;
    let mut nodes = Vec::with_capacity(node_rows.len());
    for (index, row) in node_rows.iter().enumerate() {
        let node = row.get("block").and_then(block_to_node).ok_or_else(|| {
            AppError::Parse(format!("LoomGraph.nodes[{index}].block is malformed"))
        })?;
        nodes.push(node);
    }

    let edge_rows = v
        .get("edges")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Parse("LoomGraph.edges must be an array".to_owned()))?;
    let mut edges = Vec::with_capacity(edge_rows.len());
    for (index, row) in edge_rows.iter().enumerate() {
        let edge = row
            .get("edge")
            .ok_or_else(|| AppError::Parse(format!("LoomGraph.edges[{index}].edge is missing")))?;
        let edge_id = edge
            .get("edge_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                AppError::Parse(format!(
                    "LoomGraph.edges[{index}].edge.edge_id is malformed"
                ))
            })?;
        let source = edge
            .get("source_block_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                AppError::Parse(format!(
                    "LoomGraph.edges[{index}].edge.source_block_id is malformed"
                ))
            })?;
        let target = edge
            .get("target_block_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                AppError::Parse(format!(
                    "LoomGraph.edges[{index}].edge.target_block_id is malformed"
                ))
            })?;
        let edge_type = edge
            .get("edge_type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.trim().is_empty())
            .ok_or_else(|| {
                AppError::Parse(format!(
                    "LoomGraph.edges[{index}].edge.edge_type is malformed"
                ))
            })?;
        edges.push(GraphEdge::with_id(edge_id, source, target, edge_type));
    }

    let node_ids: std::collections::HashSet<&str> =
        nodes.iter().map(|node| node.block_id.as_str()).collect();
    if let Some(edge) = edges.iter().find(|edge| {
        !node_ids.contains(edge.source.as_str()) || !node_ids.contains(edge.target.as_str())
    }) {
        return Err(AppError::Parse(format!(
            "LoomGraph edge {} -> {} references a node outside the projection",
            edge.source, edge.target
        )));
    }

    Ok(LoomGraphData {
        nodes,
        edges,
        truncated,
        suppressed_hub_ids,
    })
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-026 Loom CANVAS-BOARD transport (E3 — the Obsidian-Canvas-class surface).
//
// VERIFIED READ-ONLY against `src/backend/handshake_core/src/{api,storage}/loom.rs` (the running
// backend), NOT taken from the MT-026 contract body — whose `binds_backend_api` URLs were STALE
// (the contract named `.../loom/canvas/{cb}/...`; the REAL routes are `.../loom/canvas-boards/...`
// + the placement/visual-edge routes under `.../loom/canvas-placements` / `.../loom/canvas-visual-edges`,
// matching the existing CanvasClient that already verified the placement DELETE/PATCH shape). The
// MT-022/023/024 "verify, don't trust the contract" lesson. The nine routes this client binds:
//   - GET    /workspaces/:ws/loom/canvas-boards/:block_id              get_canvas_board -> LoomCanvasBoardView
//                                                                       { board{board_state{pan_x,pan_y,zoom}},
//                                                                         placements[], visual_edges[] }
//   - PUT    /workspaces/:ws/loom/canvas-boards/:block_id/viewport     update_canvas_board_state
//                                                                       body { board_state:{schema_id,pan_x,pan_y,zoom} }
//   - POST   /workspaces/:ws/loom/canvas-boards/:block_id/placements   place_block_on_canvas
//                                                                       body { placed_block_id,x,y,w,h }
//   - POST   /workspaces/:ws/loom/canvas-boards/:block_id/cards        create_canvas_card
//   - POST   /workspaces/:ws/loom/canvas-boards/:block_id/stage-cards/:placement_id/compensate
//                                                                       body { title,body,x,y,w,h }
//   - PATCH  /workspaces/:ws/loom/canvas-placements/:placement_id      update_canvas_placement
//                                                                       body { group_id } (NOT `.../canvas/{cb}/placements/{p}`)
//   - DELETE /workspaces/:ws/loom/canvas-placements/:placement_id      remove_canvas_placement (source block kept)
//   - POST   /workspaces/:ws/loom/edges                                create_loom_edge
//                                                                       body { source_block_id,target_block_id,
//                                                                              edge_type:"mention",created_by:"user" }
//   - POST   /workspaces/:ws/loom/canvas-boards/:block_id/visual-edges add_canvas_visual_edge
//                                                                       body { from_placement_id,to_placement_id }
//   - GET    /workspaces/:ws/loom/blocks/:block_id                     get_loom_block -> LoomBlock (live title resolve)
//
// Placement x/y/w/h are `f64` on the wire (the storage struct), so the request builders take f64.
// All follow the MT-020/021 off-thread shape: spawn on the app's tokio runtime, deliver the outcome
// into an `Arc<Mutex<Option<Result<..>>>>` the egui UI thread drains next frame (HBR-QUIET). Speaks
// `serde_json::Value` so it never depends on the `handshake_core` crate's types; the parsed board
// shape is the widget's own `graph::canvas_board::{CanvasPlacementCard, VisualEdge}`.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

use crate::graph::canvas_board::{CanvasCardKind, CanvasPlacementCard, VisualEdge};

/// The parsed canvas board: placements + visual edges + viewport (pan/zoom), plus the live-title resolve
/// map keyed by `placed_block_id` (filled by a follow-up `getLoomBlock` per distinct block). `Ok` carries
/// the projection; `Err(msg)` a failure the board surfaces as an error label instead of crashing.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasBoardData {
    pub placements: Vec<CanvasPlacementCard>,
    pub visual_edges: Vec<VisualEdge>,
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub updated_at: String,
    pub event_ledger_event_id: String,
}

pub const CANVAS_STAGE_CAPTURE_REF_SCHEMA: &str = "handshake.canvas-stage-capture-ref.v1";

/// Structured Stage reference persisted as the Canvas text-card document body. A reload validates this
/// exact schema instead of scraping display text, while the artifact id remains dereferenceable through
/// the authoritative Stage route for exact bytes and manifest verification.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CanvasStageCaptureReference {
    pub schema_id: String,
    pub artifact_id: String,
    pub sha256: String,
    pub manifest_ref: String,
    pub causal_action_id: String,
}

/// The created placement payload returned by the verified canvas creation routes:
/// `POST .../placements` returns a `LoomCanvasPlacement` directly, while `POST .../cards` wraps it under
/// `placement`. This compact DTO carries only the fields the native host needs to register the MT-035
/// compensating undo.
#[derive(Debug, Clone, PartialEq)]
pub struct CreatedCanvasPlacement {
    pub placement_id: String,
    pub placed_block_id: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// True only when this request has an unambiguous successful create receipt. A placement recovered
    /// from a preflight/fresh-board reconciliation is not owned by this request and must not register a
    /// compensating undo that could delete another action's durable placement.
    pub created_by_request: bool,
}

impl CreatedCanvasPlacement {
    pub fn geometry(&self) -> (f64, f64, f64, f64) {
        (self.x, self.y, self.w, self.h)
    }
}

/// Every input that makes a canvas-board projection meaningful. `pane_generation` changes whenever
/// the mounted `(workspace, canvas)` binding changes (including A -> B -> A), while
/// `request_sequence` changes for every refresh of the same binding. Both are required: workspace and
/// canvas ids alone cannot distinguish an old A response after returning to A, and generation alone
/// cannot distinguish overlapping retries for the same board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasBoardRequestIdentity {
    pub workspace_id: String,
    pub canvas_block_id: String,
    pub pane_generation: u64,
    pub request_sequence: u64,
}

impl CanvasBoardRequestIdentity {
    pub fn new(
        workspace_id: impl Into<String>,
        canvas_block_id: impl Into<String>,
        pane_generation: u64,
        request_sequence: u64,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            canvas_block_id: canvas_block_id.into(),
            pane_generation,
            request_sequence,
        }
    }
}

/// One completed board request. This is deliberately FIFO: a single Option lets an older completion
/// overwrite a newer one before the UI thread can validate either identity.
#[derive(Debug)]
pub struct CanvasBoardDelivery {
    pub request: CanvasBoardRequestIdentity,
    pub result: Result<CanvasBoardData, String>,
}

pub type CanvasBoardCell = Arc<Mutex<VecDeque<CanvasBoardDelivery>>>;

/// One-slot delivery cell for a canvas creation result whose response body carries the created
/// placement id. Mutations whose response body is irrelevant use [`CanvasBoardOpCell`]; placement
/// removal uses [`CanvasPlacementRemovalCell`] because its exact transaction receipt is required.
pub type CanvasBoardCreateCell = Arc<Mutex<Option<Result<CreatedCanvasPlacement, String>>>>;

/// Exact authoritative board revision returned by one successful viewport compare-and-swap. The
/// receipt is separate from [`CanvasBoardData`]: the PUT returns the mutated `LoomCanvasBoard`, while
/// the later GET returns the complete board projection. Completion is proven only when that GET
/// carries this exact EventLedger revision and the requested viewport.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasViewportMutationReceipt {
    pub workspace_id: String,
    pub block_id: String,
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub updated_at: String,
    pub event_ledger_event_id: String,
}

pub type CanvasViewportMutationCell =
    Arc<Mutex<Option<Result<CanvasViewportMutationReceipt, String>>>>;

/// Exact authoritative receipt returned by deleting one Canvas placement. The receipt binds the
/// deleted placement and preserved source block to the EventLedger row committed in the same SurrealDB
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasPlacementRemovalReceipt {
    pub workspace_id: String,
    pub canvas_block_id: String,
    pub placement_id: String,
    pub placed_block_id: String,
    pub event_id: String,
    pub event_sequence: i64,
    pub created_at: String,
}

pub type CanvasPlacementRemovalCell =
    Arc<Mutex<Option<Result<CanvasPlacementRemovalReceipt, String>>>>;

/// Exact authoritative receipt returned by `POST /loom/edges`. The backend mints `edge_id`; callers
/// must retain this identity and prove that the subsequent graph projection contains this exact edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedSemanticEdge {
    pub edge_id: String,
    pub workspace_id: String,
    pub source_block_id: String,
    pub target_block_id: String,
    pub edge_type: String,
}

pub type SemanticEdgeCreateCell = Arc<Mutex<Option<Result<CreatedSemanticEdge, String>>>>;

/// Typed outcome for a placement-creation receipt whose ownership matters to compensating redo.
/// Only `MalformedSuccess` proves the server accepted this exact POST; transport ambiguity and a known
/// non-success status are never safe grounds for claiming a placement discovered by reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasCreateReceiptError {
    Transport(String),
    Rejected(String),
    MalformedSuccess(String),
}

impl std::fmt::Display for CanvasCreateReceiptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "transport receipt unavailable: {error}"),
            Self::Rejected(error) => write!(f, "placement POST rejected: {error}"),
            Self::MalformedSuccess(error) => write!(
                f,
                "placement POST succeeded with malformed receipt: {error}"
            ),
        }
    }
}

/// One-slot delivery cell for an off-thread canvas mutation whose response body is not required
/// result. `Ok(())` on a 2xx (the board re-fetches), `Err(msg)` the failure. Same shape as
/// [`CanvasOpCell`].
pub type CanvasBoardOpCell = Arc<Mutex<Option<Result<(), String>>>>;

/// The resolved fields a `getLoomBlock` live-resolve carries: `(title, content_type, content_hash)`.
/// `title` is `Option<String>` (a block can be untitled); `content_hash` is `Option<String>`, the
/// backend-computed canonical-JSON SHA-256 the block carries (WP-KERNEL-012 MT-032 — READ-only, the
/// canvas never writes a hash). `None` content_hash means the backend block omitted it (honestly
/// absent, never fabricated).
pub type LiveBlock = (Option<String>, String, Option<String>);

/// A typed live-block lookup failure. Only [`Missing`](Self::Missing) is proof that the reference no
/// longer exists and may unlock the retained-title "Create note from link" recovery. Transport,
/// timeout, server, and decode failures remain unavailable and must not be presented as missing data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveBlockResolveError {
    Missing,
    Unavailable(String),
}

impl std::fmt::Display for LiveBlockResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "block not found"),
            Self::Unavailable(message) => write!(f, "block resolution unavailable: {message}"),
        }
    }
}

/// One-slot delivery cell for an off-thread `getLoomBlock` live-resolve. Delivers
/// `(placed_block_id, Ok(live_block))` / `(placed_block_id, Err(resolve_error))`. Only a confirmed
/// HTTP 404 is `Missing`; transport, timeout, server, and decode failures remain `Unavailable`.
pub type LiveBlockCell = Arc<Mutex<Option<(String, Result<LiveBlock, LiveBlockResolveError>)>>>;

/// REST client for the VERIFIED Loom canvas-board surface (MT-261 backend). Drives the board read +
/// all canvas mutations off the UI thread. Mirrors the `CanvasClient`/`LoomGraphClient` shape exactly.
#[derive(Clone)]
pub struct CanvasBoardClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
}

impl CanvasBoardClient {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// Build over an explicitly owned HTTP pool. Production uses [`Self::new`]
    /// and its one shared pool; integration proofs use this constructor to
    /// model independent native processes with no shared in-memory state.
    pub fn with_http_client(
        base_url: impl Into<String>,
        runtime: tokio::runtime::Handle,
        client: reqwest::Client,
    ) -> Self {
        Self {
            client,
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn board_url(&self, workspace_id: &str, canvas_block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/canvas-boards/{}",
            self.base_url, workspace_id, canvas_block_id
        )
    }

    fn placement_url(&self, workspace_id: &str, placement_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/canvas-placements/{}",
            self.base_url, workspace_id, placement_id
        )
    }

    fn edges_url(&self, workspace_id: &str) -> String {
        format!("{}/workspaces/{}/loom/edges", self.base_url, workspace_id)
    }

    fn block_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}",
            self.base_url, workspace_id, block_id
        )
    }

    /// Pure request builder for `GET .../canvas-boards/:block_id` (getCanvasBoard).
    pub fn get_board_request(&self, workspace_id: &str, canvas_block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.board_url(workspace_id, canvas_block_id),
            query: vec![],
        }
    }

    /// Pure request builder for `PUT .../canvas-boards/:block_id/viewport` (updateCanvasBoardViewport).
    /// The verified body is `{ board_state:{schema_id,pan_x,pan_y,zoom} }` — NOT a top-level
    /// `{pan_x,pan_y,zoom}` (the contract's stale shape).
    pub fn viewport_request(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        pan_x: f32,
        pan_y: f32,
        zoom: f32,
        expected_event_ledger_event_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Put,
            url: format!("{}/viewport", self.board_url(workspace_id, canvas_block_id)),
            body: Some(serde_json::json!({
                "board_state": {
                    "schema_id": LOOM_CANVAS_BOARD_SCHEMA_ID,
                    "pan_x": pan_x,
                    "pan_y": pan_y,
                    "zoom": zoom,
                },
                "expected_event_ledger_event_id": expected_event_ledger_event_id,
            })),
        }
    }

    /// Pure request builder for `POST .../canvas-boards/:block_id/placements` (placeBlockOnCanvas).
    #[allow(clippy::too_many_arguments)] // x/y/w/h geometry + ids — the verified placement body shape.
    pub fn place_block_request(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        placed_block_id: &str,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/placements",
                self.board_url(workspace_id, canvas_block_id)
            ),
            body: Some(serde_json::json!({
                "placed_block_id": placed_block_id,
                "x": x, "y": y, "w": w, "h": h,
            })),
        }
    }

    /// Pure request builder for `POST .../canvas-boards/:block_id/cards` (createCanvasCard).
    #[allow(clippy::too_many_arguments)] // x/y/w/h geometry + title + ids — the verified card body shape.
    pub fn create_card_request(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        title: &str,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/cards", self.board_url(workspace_id, canvas_block_id)),
            body: Some(serde_json::json!({
                "title": title,
                "body": "",
                "x": x, "y": y, "w": w, "h": h,
            })),
        }
    }

    /// Pure request builder for a Stage provenance card on a canvas. This reuses the canonical cards
    /// route while retaining the evidence tuple in the persisted markdown body.
    #[allow(clippy::too_many_arguments)]
    pub fn create_stage_capture_card_request(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        artifact_id: &str,
        sha256: &str,
        manifest_ref: &str,
        causal_action_id: &str,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) -> RequestSpec {
        let reference = CanvasStageCaptureReference {
            schema_id: CANVAS_STAGE_CAPTURE_REF_SCHEMA.to_owned(),
            artifact_id: artifact_id.to_owned(),
            sha256: sha256.to_owned(),
            manifest_ref: manifest_ref.to_owned(),
            causal_action_id: causal_action_id.to_owned(),
        };
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/cards", self.board_url(workspace_id, canvas_block_id)),
            body: Some(serde_json::json!({
                "title": format!("Stage capture {artifact_id}"),
                "body": serde_json::to_string(&reference)
                    .expect("Canvas Stage reference serialization is infallible"),
                "stage_provenance": reference,
                "x": x, "y": y, "w": w, "h": h,
            })),
        }
    }

    /// Exact owned-card compensation request. The backend re-verifies this
    /// placement/block/provenance tuple under the create advisory lock before
    /// removing any authority row.
    #[allow(clippy::too_many_arguments)]
    pub fn compensate_stage_capture_card_request(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        placement_id: &str,
        placed_block_id: &str,
        artifact_id: &str,
        sha256: &str,
        manifest_ref: &str,
        causal_action_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/stage-cards/{placement_id}/compensate",
                self.board_url(workspace_id, canvas_block_id)
            ),
            body: Some(serde_json::json!({
                "placed_block_id": placed_block_id,
                "stage_provenance": CanvasStageCaptureReference {
                    schema_id: CANVAS_STAGE_CAPTURE_REF_SCHEMA.to_owned(),
                    artifact_id: artifact_id.to_owned(),
                    sha256: sha256.to_owned(),
                    manifest_ref: manifest_ref.to_owned(),
                    causal_action_id: causal_action_id.to_owned(),
                }
            })),
        }
    }

    /// Pure request builder for `PATCH .../canvas-placements/:placement_id` (updateCanvasPlacement)
    /// with a `group_id` (grouping). The verified body uses `group_id`.
    pub fn group_request(
        &self,
        workspace_id: &str,
        placement_id: &str,
        group_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.placement_url(workspace_id, placement_id),
            body: Some(serde_json::json!({ "group_id": group_id })),
        }
    }

    /// Persist a completed canvas card drag in one placement PATCH. The backend accepts geometry and
    /// grouping in the same `UpdatePlacementRequest`; keeping them atomic prevents a refresh between
    /// two requests from exposing a half-applied move. `None` uses the backend's explicit
    /// `clear_group` flag because a JSON null group is intentionally a no-op there.
    pub fn move_request(
        &self,
        workspace_id: &str,
        placement_id: &str,
        x: f64,
        y: f64,
        group_id: Option<&str>,
    ) -> RequestSpec {
        let body = match group_id {
            Some(group_id) => serde_json::json!({
                "x": x,
                "y": y,
                "group_id": group_id,
            }),
            None => serde_json::json!({
                "x": x,
                "y": y,
                "clear_group": true,
            }),
        };
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.placement_url(workspace_id, placement_id),
            body: Some(body),
        }
    }

    /// WP-KERNEL-012 MT-080 (AC-080-2 / MT-061): pure request builder for
    /// `PATCH .../canvas-placements/:placement_id` (updateCanvasPlacement) with the new card `{w, h}`. The
    /// canvas `CanvasEvent::ResizePlacement { placement_id, w, h }` fires ONCE on resize drag-stop
    /// (debounced in the widget); the host maps it to this builder, sends it via [`dispatch`](Self::dispatch),
    /// then re-fetches the board so the persisted geometry replaces the optimistic in-flight size. Same
    /// placement URL + PATCH verb as [`group_request`](Self::group_request); only the body fields differ
    /// (`w`/`h` are the verified placement geometry fields — see [`placement_from_json`]).
    pub fn resize_request(
        &self,
        workspace_id: &str,
        placement_id: &str,
        w: f64,
        h: f64,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.placement_url(workspace_id, placement_id),
            body: Some(serde_json::json!({ "w": w, "h": h })),
        }
    }

    /// WP-KERNEL-012 MT-080 (AC-080-2 / MT-061): pure request builder for
    /// `PATCH .../canvas-placements/:placement_id` clearing the `group_id` (a card dropped OUTSIDE all
    /// section frames). Explicit section-assignment actions use this builder; completed move gestures use
    /// [`move_request`](Self::move_request) so their coordinates and cleared section persist atomically.
    ///
    /// Backend-shape note (verified against `update_canvas_placement` /
    /// `UpdatePlacementRequest` in `src/backend/handshake_core/src/api/loom.rs`): the handler clears the
    /// group ONLY when the separate boolean `clear_group: true` is present
    /// (`let group_id = if payload.clear_group { Some(None) } else { payload.group_id.map(Some) };`). A
    /// `{"group_id": null}` body deserializes to `group_id: None` (serde default) and the storage layer's
    /// `CASE WHEN $8 ...` (with `$8 = update.group_id.is_some() = false`) leaves the group UNCHANGED — i.e.
    /// `{"group_id": null}` is a silent no-op and the card re-snaps into its old section on the next board
    /// refresh. Sending `{"clear_group": true}` is the only body that actually clears the assignment. This
    /// matches the shape the widget already documents at `graph/canvas_board.rs` (`{clear_group:true}`).
    pub fn clear_group_request(&self, workspace_id: &str, placement_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.placement_url(workspace_id, placement_id),
            body: Some(serde_json::json!({ "clear_group": true })),
        }
    }

    /// Pure request builder for `DELETE .../canvas-placements/:placement_id` (removeCanvasPlacement).
    /// Removes the placement REFERENCE; the source block is KEPT (MC-4).
    pub fn remove_placement_request(&self, workspace_id: &str, placement_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Delete,
            url: self.placement_url(workspace_id, placement_id),
            body: None,
        }
    }

    /// Pure request builder for `POST /loom/edges` (createLoomEdge) — a real semantic `mention` edge.
    pub fn semantic_edge_request(
        &self,
        workspace_id: &str,
        source_block_id: &str,
        target_block_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: self.edges_url(workspace_id),
            body: Some(serde_json::json!({
                "source_block_id": source_block_id,
                "target_block_id": target_block_id,
                "edge_type": "mention",
                "created_by": "user",
            })),
        }
    }

    /// Pure request builder for `DELETE /loom/edges/:edge_id` (deleteLoomEdge) — removes a semantic
    /// Loom edge by id (WP-KERNEL-012 MT-042/021 REMEDIATION: the `GraphEvent::RemoveEdge` host route;
    /// the VERIFIED backend twin is `delete_loom_edge` in `handshake_core` `api/loom.rs`).
    pub fn remove_semantic_edge_request(&self, workspace_id: &str, edge_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Delete,
            url: format!("{}/{}", self.edges_url(workspace_id), edge_id),
            body: None,
        }
    }

    /// Pure request builder for `DELETE /loom/canvas-visual-edges/:visual_edge_id`
    /// (removeCanvasVisualEdge) — removes a BOARD-LOCAL visual edge by id (WP-KERNEL-012 W3 / MT-026
    /// remediation: the `CanvasEvent::RemoveEdge` host route for an edge id the board's `visual_edges`
    /// projection owns; the VERIFIED backend twin is `remove_canvas_visual_edge` in `handshake_core`
    /// `api/loom.rs`, route `/workspaces/:ws/loom/canvas-visual-edges/:visual_edge_id`). A RemoveEdge
    /// whose id is NOT a board visual edge routes to
    /// [`remove_semantic_edge_request`](Self::remove_semantic_edge_request) instead.
    pub fn remove_visual_edge_request(
        &self,
        workspace_id: &str,
        visual_edge_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Delete,
            url: format!(
                "{}/workspaces/{}/loom/canvas-visual-edges/{}",
                self.base_url, workspace_id, visual_edge_id
            ),
            body: None,
        }
    }

    /// Pure request builder for `POST .../canvas-boards/:block_id/visual-edges` (addCanvasVisualEdge).
    pub fn visual_edge_request(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        from_placement_id: &str,
        to_placement_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/visual-edges",
                self.board_url(workspace_id, canvas_block_id)
            ),
            body: Some(serde_json::json!({
                "from_placement_id": from_placement_id,
                "to_placement_id": to_placement_id,
            })),
        }
    }

    /// Pure request builder for `GET /loom/blocks/:block_id` (getLoomBlock) — live-title resolve.
    pub fn get_block_request(&self, workspace_id: &str, block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.block_url(workspace_id, block_id),
            query: vec![],
        }
    }

    /// Compatibility fetch for direct client consumers. Mounted hosts must use
    /// [`Self::fetch_board_with_identity`] so stale deliveries cannot cross pane bindings.
    pub fn fetch_board(&self, workspace_id: &str, canvas_block_id: &str, cell: CanvasBoardCell) {
        self.fetch_board_with_identity(
            CanvasBoardRequestIdentity::new(workspace_id, canvas_block_id, 0, 0),
            cell,
        );
    }

    /// Await one canonical board read inside an already-off-thread workflow. Canvas compensating
    /// undo/redo uses this after an ambiguous transport receipt to determine whether the mutation
    /// actually committed before it finalizes the provisional undo-ring transition.
    pub async fn fetch_board_now(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
    ) -> Result<CanvasBoardData, String> {
        fetch_canvas_board(
            &self.client,
            self.authenticated_context.clone(),
            &self.board_url(workspace_id, canvas_block_id),
        )
        .await
        .map_err(|error| error.to_string())
    }

    /// Find an already-persisted Stage capture card by its complete provenance tuple. This fresh-read
    /// reconciliation makes a repeated embed converge on the original Canvas placement instead of
    /// minting a second text-card block after a lost response or operator retry.
    pub async fn find_stage_capture_card_now(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        artifact_id: &str,
        sha256: &str,
        manifest_ref: &str,
        causal_action_id: &str,
    ) -> Result<Option<CreatedCanvasPlacement>, String> {
        let board = self.fetch_board_now(workspace_id, canvas_block_id).await?;
        let expected_title = format!("Stage capture {artifact_id}");
        let expected_reference = CanvasStageCaptureReference {
            schema_id: CANVAS_STAGE_CAPTURE_REF_SCHEMA.to_owned(),
            artifact_id: artifact_id.to_owned(),
            sha256: sha256.to_owned(),
            manifest_ref: manifest_ref.to_owned(),
            causal_action_id: causal_action_id.to_owned(),
        };

        for card in board.placements {
            let block_url = self.block_url(workspace_id, &card.placed_block_id);
            let block = get_json_authenticated(
                &self.client,
                self.authenticated_context.clone(),
                &block_url,
                &[],
            )
            .await
            .map_err(|error| error.to_string())?;
            if block.get("title").and_then(serde_json::Value::as_str)
                != Some(expected_title.as_str())
            {
                continue;
            }
            let document_id = block
                .get("document_id")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .or_else(|| {
                    // Imported Markdown notes use the RichDocument's id as the same-id Loom
                    // projection block id; their Loom `document_id` field is intentionally null.
                    // The canonical document route remains the authority for content readback.
                    block
                        .get("block_id")
                        .and_then(serde_json::Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                })
                .ok_or_else(|| {
                    "Stage capture Loom block has neither document_id nor same-id block_id"
                        .to_owned()
                })?;
            let document_client =
                crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_client(
                    self.client.clone(),
                    self.base_url.clone(),
                )
                .with_optional_authenticated_context(self.authenticated_context.clone());
            let headers = crate::backend::knowledge_documents::HskDocumentHeaders::for_read(
                format!("stage-canvas-reconcile-{canvas_block_id}"),
                document_id,
            );
            let document = document_client
                .load_document(&headers, document_id)
                .await
                .map_err(|error| error.to_string())?;
            if find_canvas_stage_capture_reference(&document.document).as_ref()
                == Some(&expected_reference)
            {
                return Ok(Some(CreatedCanvasPlacement {
                    placement_id: card.placement_id,
                    placed_block_id: card.placed_block_id,
                    x: card.x as f64,
                    y: card.y as f64,
                    w: card.w as f64,
                    h: card.h as f64,
                    created_by_request: false,
                }));
            }
        }
        Ok(None)
    }

    /// Converge one Stage capture tuple onto exactly one canonical Canvas placement. The card POST
    /// carries the structured provenance separately from its persisted body; handshake_core validates
    /// both representations and serializes preflight and creation inside a single backend
    /// transaction against its embedded SurrealDB store. Independent native processes therefore
    /// cannot both pass a read-before-create window.
    /// A transport-lost success is still reconciled from canonical board/document state before failure
    /// is exposed.
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_stage_capture_card_now(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        artifact_id: &str,
        sha256: &str,
        manifest_ref: &str,
        causal_action_id: &str,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) -> Result<CreatedCanvasPlacement, String> {
        if let Some(existing) = self
            .find_stage_capture_card_now(
                workspace_id,
                canvas_block_id,
                artifact_id,
                sha256,
                manifest_ref,
                causal_action_id,
            )
            .await?
        {
            return Ok(existing);
        }
        let spec = self.create_stage_capture_card_request(
            workspace_id,
            canvas_block_id,
            artifact_id,
            sha256,
            manifest_ref,
            causal_action_id,
            x,
            y,
            w,
            h,
        );
        match self.create_placement_now(spec).await {
            Ok(created) => Ok(created),
            Err(create_error) => match self
                .find_stage_capture_card_now(
                    workspace_id,
                    canvas_block_id,
                    artifact_id,
                    sha256,
                    manifest_ref,
                    causal_action_id,
                )
                .await
            {
                Ok(Some(existing)) => Ok(existing),
                Ok(None) => Err(create_error.to_string()),
                Err(reconcile_error) => Err(format!(
                    "{create_error}; post-create reconciliation also failed: {reconcile_error}"
                )),
            },
        }
    }

    /// Atomically remove a Stage-created Canvas card after the host discovers
    /// the embed target is gone. One retry is intentional: a lost successful
    /// response reaches the backend's idempotent all-absent reconciliation.
    #[allow(clippy::too_many_arguments)]
    pub async fn compensate_stage_capture_card_now(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        created: &CreatedCanvasPlacement,
        artifact_id: &str,
        sha256: &str,
        manifest_ref: &str,
        causal_action_id: &str,
    ) -> Result<bool, String> {
        if !created.created_by_request {
            return Err(
                "Stage Canvas compensation denied: this request did not create the placement"
                    .to_owned(),
            );
        }
        let spec = self.compensate_stage_capture_card_request(
            workspace_id,
            canvas_block_id,
            &created.placement_id,
            &created.placed_block_id,
            artifact_id,
            sha256,
            manifest_ref,
            causal_action_id,
        );
        let body = spec
            .body
            .as_ref()
            .expect("compensation request always has a body");
        let authenticated_context = self
            .authenticated_context
            .clone()
            .ok_or_else(|| "Account login required".to_owned())?;
        let mut first_ambiguous_error = None;
        for attempt in 0..2 {
            match send_canvas_request(
                &self.client,
                Some(authenticated_context.clone()),
                self.client
                    .post(&spec.url)
                    .timeout(Duration::from_secs(5))
                    .json(body),
            )
            .await
            {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        return Err(format!(
                            "Stage Canvas compensation rejected with status {status}"
                        ));
                    }
                    let value = match canvas_response_json(&authenticated_context, response).await {
                        Ok(value) => value,
                        Err(error) if attempt == 0 => {
                            first_ambiguous_error =
                                Some(format!("successful response decode failed: {error}"));
                            continue;
                        }
                        Err(error) => {
                            return Err(format!(
                                "Stage Canvas compensation response decode failed after retry: {error}"
                            ));
                        }
                    };
                    let removed = value
                        .get("removed_by_request")
                        .and_then(serde_json::Value::as_bool);
                    if let Some(removed) = removed {
                        return Ok(removed);
                    }
                    if attempt == 0 {
                        first_ambiguous_error =
                            Some("successful response missing removed_by_request".to_owned());
                        continue;
                    }
                    return Err(
                        "Stage Canvas compensation response missing removed_by_request after retry"
                            .to_owned(),
                    );
                }
                Err(error) if attempt == 0 => {
                    first_ambiguous_error = Some(format!("transport failed: {error}"))
                }
                Err(error) => {
                    return Err(format!(
                        "Stage Canvas compensation failed twice (first: {}; retry transport: {error})",
                        first_ambiguous_error.as_deref().unwrap_or("unknown")
                    ));
                }
            }
        }
        unreachable!("bounded compensation retry loop always returns")
    }

    /// Remove a placement synchronously inside an already-off-thread recovery workflow.
    pub async fn remove_placement_now(
        &self,
        workspace_id: &str,
        placement_id: &str,
    ) -> Result<(), String> {
        let spec = self.remove_placement_request(workspace_id, placement_id);
        send_canvas_mutation(&self.client, self.authenticated_context.clone(), &spec)
            .await
            .map_err(|error| error.to_string())
    }

    /// Fetch the board off the UI thread, preserving the exact host identity in the FIFO delivery.
    pub fn fetch_board_with_identity(
        &self,
        request: CanvasBoardRequestIdentity,
        cell: CanvasBoardCell,
    ) {
        let spec = self.get_board_request(&request.workspace_id, &request.canvas_block_id);
        let client = self.client.clone();
        let authenticated_context = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_canvas_board(&client, authenticated_context, &spec.url).await;
            if let Ok(mut slot) = cell.lock() {
                slot.push_back(CanvasBoardDelivery {
                    request,
                    result: result.map_err(|e| e.to_string()),
                });
            }
        });
    }

    /// Resolve a block's live title + content_type off the UI thread (`getLoomBlock`), delivering
    /// `(placed_block_id, Ok((title, content_type)))` / `(placed_block_id, Err))` into `cell`.
    pub fn resolve_block(&self, workspace_id: &str, placed_block_id: &str, cell: LiveBlockCell) {
        let spec = self.get_block_request(workspace_id, placed_block_id);
        let client = self.client.clone();
        let authenticated_context = self.authenticated_context.clone();
        let expected_workspace_id = workspace_id.to_owned();
        let id = placed_block_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_live_block_authenticated(
                &client,
                authenticated_context,
                &spec.url,
                &expected_workspace_id,
                &id,
            )
            .await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((id, result));
            }
        });
    }

    /// Send a prebuilt mutation [`RequestSpec`] whose response body is not required off the UI
    /// thread, delivering `Ok(())`/`Err(msg)` into `cell`. The host re-fetches the board after a 2xx.
    pub fn dispatch(&self, spec: RequestSpec, cell: CanvasBoardOpCell) {
        let client = self.client.clone();
        let authenticated_context = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = send_canvas_mutation(&client, authenticated_context, &spec).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|e| e.to_string()));
            }
        });
    }

    /// Persist a viewport compare-and-swap off-thread and retain the exact board/EventLedger revision
    /// returned by the backend. A 409, malformed success, wrong identity, unchanged EventLedger token,
    /// or response whose viewport differs from the request fails closed.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_viewport(
        &self,
        spec: RequestSpec,
        expected_workspace_id: &str,
        expected_block_id: &str,
        prior_event_ledger_event_id: &str,
        requested_pan_x: f32,
        requested_pan_y: f32,
        requested_zoom: f32,
        cell: CanvasViewportMutationCell,
    ) -> tokio::task::JoinHandle<()> {
        let client = self.client.clone();
        let authenticated_context = self.authenticated_context.clone();
        let expected_workspace_id = expected_workspace_id.to_owned();
        let expected_block_id = expected_block_id.to_owned();
        let prior_event_ledger_event_id = prior_event_ledger_event_id.to_owned();
        self.runtime.spawn(async move {
            let result = send_canvas_viewport_mutation(
                &client,
                authenticated_context,
                &spec,
                &expected_workspace_id,
                &expected_block_id,
                &prior_event_ledger_event_id,
                requested_pan_x,
                requested_pan_y,
                requested_zoom,
            )
            .await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|error| error.to_string()));
            }
        })
    }

    /// Delete one placement off-thread and retain the exact SurrealDB/EventLedger receipt returned by
    /// the backend. Successful-but-malformed or identity-mismatched bodies fail closed.
    pub fn dispatch_removed_placement(
        &self,
        spec: RequestSpec,
        expected_workspace_id: &str,
        expected_placement_id: &str,
        cell: CanvasPlacementRemovalCell,
    ) {
        let client = self.client.clone();
        let authenticated_context = self.authenticated_context.clone();
        let expected_workspace_id = expected_workspace_id.to_owned();
        let expected_placement_id = expected_placement_id.to_owned();
        self.runtime.spawn(async move {
            let result = send_canvas_placement_removal(
                &client,
                authenticated_context,
                &spec,
                &expected_workspace_id,
                &expected_placement_id,
            )
            .await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|error| error.to_string()));
            }
        });
    }

    /// Send a placement/card creation request off-thread and deliver the created placement payload.
    /// This is deliberately separate from [`dispatch`](Self::dispatch): only creation routes need the
    /// response body so the shell can register a precise compensating undo for the backend-minted id.
    pub fn dispatch_created_placement(&self, spec: RequestSpec, cell: CanvasBoardCreateCell) {
        let client = self.client.clone();
        let authenticated_context = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = send_canvas_created_placement(&client, authenticated_context, &spec).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|e| e.to_string()));
            }
        });
    }

    /// Send a semantic-edge POST and retain the backend-minted edge identity from its response body.
    pub fn dispatch_created_semantic_edge(&self, spec: RequestSpec, cell: SemanticEdgeCreateCell) {
        let client = self.client.clone();
        let authenticated_context = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result =
                send_created_semantic_edge_authenticated(&client, authenticated_context, &spec)
                    .await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|error| error.to_string()));
            }
        });
    }

    /// Await a placement creation while preserving whether failure happened before a response, at a
    /// known non-2xx response, or while decoding a successful receipt. Compensating redo uses this
    /// distinction to avoid claiming another actor's same-block placement after a conflict.
    pub async fn create_placement_now(
        &self,
        spec: RequestSpec,
    ) -> Result<CreatedCanvasPlacement, CanvasCreateReceiptError> {
        if spec.method != HttpMethod::Post {
            return Err(CanvasCreateReceiptError::Rejected(
                "created-placement dispatch only supports POST".to_owned(),
            ));
        }
        let authenticated_context = self.authenticated_context.clone().ok_or_else(|| {
            CanvasCreateReceiptError::Transport("Account login required".to_owned())
        })?;
        let empty = serde_json::json!({});
        let body = spec.body.as_ref().unwrap_or(&empty);
        let response = send_canvas_request(
            &self.client,
            Some(authenticated_context.clone()),
            self.client
                .post(&spec.url)
                .timeout(Duration::from_secs(5))
                .json(body),
        )
        .await
        .map_err(|error| CanvasCreateReceiptError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            return Err(CanvasCreateReceiptError::Rejected(format!(
                "POST non-success status {}",
                response.status()
            )));
        }
        let value = canvas_response_json(&authenticated_context, response)
            .await
            .map_err(|error| CanvasCreateReceiptError::MalformedSuccess(error.to_string()))?;
        let created = created_canvas_placement_from_response(&value)
            .map_err(|error| CanvasCreateReceiptError::MalformedSuccess(error.to_string()))?;
        validate_created_placement_receipt(&spec.url, body, &value, &created)
            .map_err(CanvasCreateReceiptError::MalformedSuccess)?;
        Ok(created)
    }

    /// Place an Atelier item on a canvas as a real Loom block reference. An item that already carries its
    /// `loom_block_id` is verified and placed; otherwise [`create_atelier_block`] makes the block first.
    /// Placement retries reconcile against the durable canvas uniqueness constraint, so no unsupported
    /// Atelier field is sent to the Loom placement route. A failure delivers one sentence for the person.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_atelier_and_place(
        &self,
        workspace_id: &str,
        canvas_block_id: &str,
        atelier_ref: &crate::interop::AtelierRef,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        cell: CanvasBoardCreateCell,
    ) {
        let client = self.client.clone();
        let base_url = self.base_url.clone();
        let authenticated_context = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        let canvas_block_id = canvas_block_id.to_owned();
        let atelier_ref = atelier_ref.clone();
        self.runtime.spawn(async move {
            let result = resolve_atelier_projection_and_place(
                &client,
                authenticated_context,
                &base_url,
                &workspace_id,
                &canvas_block_id,
                &atelier_ref,
                x,
                y,
                w,
                h,
            )
            .await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|reason| {
                    format!(
                        "\"{}\" was not put on the canvas: {reason}.",
                        atelier_ref.label
                    )
                }));
            }
        });
    }
}

fn find_canvas_stage_capture_reference(
    value: &serde_json::Value,
) -> Option<CanvasStageCaptureReference> {
    match value {
        serde_json::Value::String(text) => {
            serde_json::from_str::<CanvasStageCaptureReference>(text).ok()
        }
        serde_json::Value::Array(values) => {
            values.iter().find_map(find_canvas_stage_capture_reference)
        }
        serde_json::Value::Object(values) => values
            .values()
            .find_map(find_canvas_stage_capture_reference),
        _ => None,
    }
}

pub(crate) fn validate_created_placement_receipt(
    request_url: &str,
    request_body: &serde_json::Value,
    response: &serde_json::Value,
    created: &CreatedCanvasPlacement,
) -> Result<(), String> {
    if created.placement_id.trim().is_empty() {
        return Err("creation receipt has an empty placement_id".to_owned());
    }
    let expected_block = request_body
        .get("placed_block_id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            response
                .get("block")
                .and_then(|block| block.get("block_id"))
                .and_then(serde_json::Value::as_str)
        })
        .ok_or_else(|| "creation receipt cannot prove the requested block identity".to_owned())?;
    if created.placed_block_id != expected_block {
        return Err(format!(
            "creation receipt placed_block_id mismatch: expected {expected_block}, got {}",
            created.placed_block_id
        ));
    }
    let scope = request_url
        .split("/workspaces/")
        .nth(1)
        .map(|tail| tail.split('/').collect::<Vec<_>>())
        .filter(|parts| parts.len() >= 4 && parts[1] == "loom" && parts[2] == "canvas-boards")
        .ok_or_else(|| {
            "placement request URL has no canonical workspace/canvas scope".to_owned()
        })?;
    let placement = response.get("placement").unwrap_or(response);
    for (field, expected) in [("workspace_id", scope[0]), ("canvas_block_id", scope[3])] {
        let actual = placement
            .get(field)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("creation receipt missing {field}"))?;
        if actual != expected {
            return Err(format!(
                "creation receipt {field} mismatch: expected {expected}, got {actual}"
            ));
        }
    }
    if created.created_by_request {
        for (name, actual) in [
            ("x", created.x),
            ("y", created.y),
            ("w", created.w),
            ("h", created.h),
        ] {
            let expected = request_body
                .get(name)
                .and_then(serde_json::Value::as_f64)
                .ok_or_else(|| format!("placement request missing {name}"))?;
            if (actual - expected).abs() > 0.000_001 {
                return Err(format!(
                    "creation receipt {name} mismatch: expected {expected}, got {actual}"
                ));
            }
        }
    }
    Ok(())
}

fn canonical_atelier_projection_block_id(
    atelier_ref: &crate::interop::AtelierRef,
) -> Result<&str, AppError> {
    atelier_ref
        .loom_block_id
        .as_deref()
        .filter(|block_id| !block_id.trim().is_empty())
        .ok_or_else(|| {
            AppError::Parse(format!(
                "Atelier item {} has no canonical Loom projection relation; Canvas placement is unavailable until Atelier publishes loom_block_id",
                atelier_ref.item_id
            ))
        })
}

#[allow(clippy::too_many_arguments)]
async fn resolve_atelier_projection_and_place(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    base_url: &str,
    workspace_id: &str,
    canvas_block_id: &str,
    atelier_ref: &crate::interop::AtelierRef,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Result<CreatedCanvasPlacement, String> {
    const NOT_PLACED: &str = "the canvas did not accept it; try again";
    let authenticated_context = authenticated_context.ok_or("you are not signed in")?;
    // One at a time: a double click must find the first click's block and placement, not race it.
    let _one_at_a_time = ATELIER_PLACEMENT_LOCK.lock().await;
    let board_url =
        format!("{base_url}/workspaces/{workspace_id}/loom/canvas-boards/{canvas_block_id}");
    let stored_ref = atelier_ref.stored_ref();
    // The card that already stands for this item is the answer; nothing is imported again.
    if let Some((card, _)) = find_canvas_placement(
        client,
        Some(authenticated_context.clone()),
        &board_url,
        |placement| placement_atelier_refs(placement).contains(&stored_ref),
    )
    .await
    .map_err(atelier_step_failed(NOT_PLACED))?
    {
        return Ok(card);
    }
    let block_id = match atelier_ref.loom_block_id {
        Some(_) => {
            verify_published_atelier_block(
                client,
                &authenticated_context,
                base_url,
                workspace_id,
                atelier_ref,
            )
            .await?
        }
        None => {
            create_atelier_block(
                client,
                &authenticated_context,
                base_url,
                workspace_id,
                atelier_ref,
            )
            .await?
        }
    };

    // One block has one card on a board. A card of this block that does not name the item yet (another
    // item with the same bytes, or a card from before cards named their items) takes it on.
    if let Some((card, refs)) = find_canvas_placement(
        client,
        Some(authenticated_context.clone()),
        &board_url,
        |placement| placement_places_block(placement, &block_id),
    )
    .await
    .map_err(atelier_step_failed(NOT_PLACED))?
    {
        if !refs.contains(&stored_ref) {
            if refs.len() >= ATELIER_CARD_MAX_ITEMS {
                return Err("its card already names 32 Atelier items, the most one card holds"
                    .to_owned());
            }
            add_placement_atelier_ref(
                client,
                &authenticated_context,
                base_url,
                workspace_id,
                &card.placement_id,
                &stored_ref,
            )
            .await
            .map_err(atelier_step_failed(
                "its card is there, but the card could not record it; try again",
            ))?;
        }
        return Ok(card);
    }

    let placement_url = format!("{board_url}/placements");
    let run_id = uuid::Uuid::new_v4().to_string();
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .post(placement_url)
            .header(HSK_HEADER_ACTOR_ID, "handshake-native-atelier-drop")
            .header(HSK_HEADER_ACTOR_KIND, "operator")
            .header(HSK_HEADER_KERNEL_TASK_RUN_ID, &run_id)
            .header(HSK_HEADER_SESSION_RUN_ID, &run_id)
            .timeout(Duration::from_secs(5))
            .json(&serde_json::json!({
                "placed_block_id": block_id,
                "x": x,
                "y": y,
                "w": w,
                "h": h,
                "atelier_refs": [stored_ref],
            })),
    )
    .await;
    let unambiguous_create = response
        .as_ref()
        .map(|response| response.status().is_success())
        .unwrap_or(false);

    // The backend has a durable UNIQUE(canvas_block_id, placed_block_id) constraint. Always reconcile
    // from a fresh board after the POST, including conflict, transport loss, or a committed 2xx whose
    // receipt body is malformed. This makes a retry converge on the one canonical placement.
    if let Some((mut reconciled, _)) = find_canvas_placement(
        client,
        Some(authenticated_context),
        &board_url,
        |placement| placement_places_block(placement, &block_id),
    )
    .await
    .map_err(atelier_step_failed(NOT_PLACED))?
    {
        reconciled.created_by_request = unambiguous_create;
        return Ok(reconciled);
    }
    let error = match response {
        Ok(response) => AppError::Http(format!(
            "Atelier canvas placement did not appear in fresh board after POST status {}",
            response.status()
        )),
        Err(error) => AppError::Http(format!(
            "Atelier canvas placement receipt was lost and fresh-board reconciliation found no placement: {error}"
        )),
    };
    Err(atelier_step_failed(NOT_PLACED)(error))
}

static ATELIER_PLACEMENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The limit of the Loom import route (`LOOM_IMPORT_MAX_BYTES`); a larger file is not read into memory.
const ATELIER_IMPORT_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const ATELIER_IMPORT_TOO_LARGE: &str = "its file is larger than the 64 MiB import limit";
/// The limit of the `atelier_refs` field of a canvas card.
const ATELIER_CARD_MAX_ITEMS: usize = 32;

/// Log the technical cause and keep the clause the person reads.
fn atelier_step_failed(reason: &'static str) -> impl FnOnce(AppError) -> String {
    move |error| {
        tracing::warn!(%error, reason, "Atelier canvas placement failed");
        reason.to_owned()
    }
}

/// The existing path for an item whose Loom relation the Atelier API already returned.
async fn verify_published_atelier_block(
    client: &reqwest::Client,
    authenticated_context: &Arc<crate::local_account::AuthenticatedContext>,
    base_url: &str,
    workspace_id: &str,
    atelier_ref: &crate::interop::AtelierRef,
) -> Result<String, String> {
    const NOT_CHECKED: &str = "its Atelier block could not be checked; try again";
    let block_id = canonical_atelier_projection_block_id(atelier_ref)
        .map_err(atelier_step_failed(NOT_CHECKED))?
        .to_owned();
    let block_url = format!("{base_url}/workspaces/{workspace_id}/loom/blocks/{block_id}");
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client.get(&block_url).timeout(Duration::from_secs(5)),
    )
    .await
    .map_err(atelier_step_failed(NOT_CHECKED))?;
    let status = response.status();
    // The library belongs to the account, and an item keeps the block of the workspace where it was
    // first placed. Trying again cannot help there.
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(
            "it is already linked to a block in another workspace, or to one that no longer exists, \
             so it cannot be placed here"
                .to_owned(),
        );
    }
    if !status.is_success() {
        return Err(atelier_step_failed(NOT_CHECKED)(AppError::Http(format!(
            "Atelier Loom projection GET non-success status {status}"
        ))));
    }
    verify_atelier_projection_response(
        authenticated_context,
        response,
        &block_id,
        atelier_ref.item_kind,
    )
    .await
    .map_err(atelier_step_failed(NOT_CHECKED))?;
    Ok(block_id)
}

/// Give an Atelier item without a Loom block a real one and return its id. Running this again after any
/// failure finds what the earlier try made. Media is imported (the route returns the existing block for
/// identical bytes); a character or moodboard gets one note card, because a signed-in account cannot
/// create the `ckc_character` / `ckc_moodboard` block types.
async fn create_atelier_block(
    client: &reqwest::Client,
    authenticated_context: &Arc<crate::local_account::AuthenticatedContext>,
    base_url: &str,
    workspace_id: &str,
    atelier_ref: &crate::interop::AtelierRef,
) -> Result<String, String> {
    use crate::interop::AtelierItemKind;
    match atelier_ref.item_kind {
        AtelierItemKind::Media => {
            import_atelier_media(
                client,
                authenticated_context,
                base_url,
                workspace_id,
                atelier_ref,
            )
            .await
        }
        AtelierItemKind::Character | AtelierItemKind::Moodboard => ensure_atelier_card(
            client,
            authenticated_context,
            base_url,
            workspace_id,
            atelier_ref,
        )
        .await
        .map_err(atelier_step_failed(
            "its canvas card could not be created; try again",
        )),
        // A sheet has no card of its own: it lands on its character's card, which also records the
        // sheet version.
        AtelierItemKind::CharacterSheet => {
            let character = crate::interop::drag_payload::sheet_character_ref(&atelier_ref.item_id)
                .ok_or("its character could not be read from the sheet reference")?;
            // The card is the character's, so it is not titled after one sheet version.
            let label = atelier_ref
                .label
                .rsplit_once(" sheet v")
                .map_or(atelier_ref.label.as_str(), |(name, _)| name);
            let character = crate::interop::AtelierRef::new(
                character,
                AtelierItemKind::Character,
                label,
            );
            ensure_atelier_card(
                client,
                authenticated_context,
                base_url,
                workspace_id,
                &character,
            )
            .await
            .map_err(atelier_step_failed(
                "its canvas card could not be created; try again",
            ))
        }
        AtelierItemKind::MediaAlbum | AtelierItemKind::Folder | AtelierItemKind::SourceUrl => Err(
            "only media, characters, character sheets and moodboards can be placed on a canvas"
                .to_owned(),
        ),
    }
}

/// The image or video type of `bytes`, read from their signature. Other files are never uploaded.
fn atelier_media_mime(bytes: &[u8]) -> Option<&'static str> {
    if let Ok(format) = image::guess_format(bytes) {
        return Some(format.to_mime_type());
    }
    if bytes.get(4..8) == Some(b"ftyp".as_slice()) {
        return Some("video/mp4");
    }
    bytes
        .starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
        .then_some("video/webm")
}

/// The bytes of one media item: an album member (`atelier://media/{asset_id}`) is read from Atelier, an
/// intake item from the file its source path names.
async fn atelier_media_bytes(
    client: &reqwest::Client,
    authenticated_context: &Arc<crate::local_account::AuthenticatedContext>,
    base_url: &str,
    atelier_ref: &crate::interop::AtelierRef,
    album_asset: Option<uuid::Uuid>,
) -> Result<Vec<u8>, String> {
    if let Some(asset_id) = album_asset {
        let url = format!("{base_url}/atelier/media-assets/{asset_id}/bytes");
        return get_bytes(client, Some(authenticated_context.clone()), &url, &[])
            .await
            .map_err(atelier_step_failed(
                "its file could not be read from Atelier; try again",
            ));
    }
    let source = atelier_ref
        .source_path
        .as_deref()
        .ok_or("it has no file to import")?;
    let path = std::path::PathBuf::from(source);
    let read = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
        if std::fs::metadata(&path)?.len() > ATELIER_IMPORT_MAX_FILE_BYTES {
            return Ok(None);
        }
        std::fs::read(&path).map(Some)
    })
    .await;
    match read {
        Ok(Ok(Some(bytes))) => Ok(bytes),
        Ok(Ok(None)) => Err(ATELIER_IMPORT_TOO_LARGE.to_owned()),
        Ok(Err(_)) | Err(_) => Err("its file could not be read on this computer".to_owned()),
    }
}

/// Import a media item as a Loom asset block and, for an intake item, publish that identity with
/// `PUT /atelier/intake/items/{item_id}/loom-projection`.
async fn import_atelier_media(
    client: &reqwest::Client,
    authenticated_context: &Arc<crate::local_account::AuthenticatedContext>,
    base_url: &str,
    workspace_id: &str,
    atelier_ref: &crate::interop::AtelierRef,
) -> Result<String, String> {
    use base64::Engine as _;
    const NOT_IMPORTED: &str = "the import did not finish; try again";
    const NOT_LINKED: &str = "Atelier could not record its new block; try again";
    let album_asset = atelier_ref
        .item_id
        .strip_prefix("atelier://media/")
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    // A folder scan or recovered output records a `source://` or `artifact://` reference, not a path:
    // the backend then imports the copy Atelier holds for that item.
    let held_by_atelier = album_asset.is_none()
        && atelier_ref
            .source_path
            .as_deref()
            .is_some_and(|source| source.contains("://"));
    let body = if held_by_atelier {
        serde_json::json!({ "intake_item_id": atelier_ref.item_id })
    } else {
        let bytes = atelier_media_bytes(
            client,
            authenticated_context,
            base_url,
            atelier_ref,
            album_asset,
        )
        .await?;
        let mime = atelier_media_mime(&bytes).ok_or("its file is not an image or a video")?;
        serde_json::json!({
            "bytes_b64": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "original_filename": atelier_ref.label,
            "mime": mime,
        })
    };
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .post(format!("{base_url}/workspaces/{workspace_id}/loom/import"))
            // The answer waits for the preview of the picture.
            .timeout(Duration::from_secs(120))
            .json(&body),
    )
    .await
    .map_err(atelier_step_failed(NOT_IMPORTED))?;
    let status = response.status();
    if status == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        return Err(ATELIER_IMPORT_TOO_LARGE.to_owned());
    }
    if held_by_atelier && status == reqwest::StatusCode::NOT_FOUND {
        return Err("Atelier holds no copy of its file, only its checksum".to_owned());
    }
    if !status.is_success() {
        return Err(atelier_step_failed(NOT_IMPORTED)(AppError::Http(format!(
            "Loom import non-success status {status}"
        ))));
    }
    let imported = canvas_response_json(authenticated_context, response)
        .await
        .map_err(atelier_step_failed(NOT_IMPORTED))?;
    let block_id = imported
        .get("block_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or(NOT_IMPORTED)?
        .to_owned();
    // An album member is not an intake item, so there is no relation to publish for it.
    if album_asset.is_some() {
        return Ok(block_id);
    }
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .put(format!(
                "{base_url}/atelier/intake/items/{}/loom-projection",
                atelier_ref.item_id
            ))
            .timeout(Duration::from_secs(5))
            .json(&serde_json::json!({ "loom_block_id": block_id })),
    )
    .await
    .map_err(atelier_step_failed(NOT_LINKED))?;
    let status = response.status();
    let reused_block = imported
        .get("dedup_hit")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    // 409 on a block that already existed: another intake item with the same bytes owns the relation,
    // and that block shows exactly this file. 409 on a new block: this item points somewhere else.
    if status.is_success() || (status == reqwest::StatusCode::CONFLICT && reused_block) {
        return Ok(block_id);
    }
    if status == reqwest::StatusCode::CONFLICT {
        return Err(
            "Atelier already links it to another block; refresh the Atelier panel and place it again"
                .to_owned(),
        );
    }
    Err(atelier_step_failed(NOT_LINKED)(AppError::Http(format!(
        "loom-projection PUT non-success status {status}"
    ))))
}

/// Find or create the one note card that stands for a character or moodboard. The block id is derived
/// from the account, workspace and item. The lookup reads the note list and never asks for the id
/// itself: the backend answers a missing block, and a second create of the same id, with 403, which
/// ends the client's account session.
async fn ensure_atelier_card(
    client: &reqwest::Client,
    authenticated_context: &Arc<crate::local_account::AuthenticatedContext>,
    base_url: &str,
    workspace_id: &str,
    atelier_ref: &crate::interop::AtelierRef,
) -> Result<String, AppError> {
    use sha2::{Digest as _, Sha256};
    const PAGE: usize = 500;
    let digest = Sha256::digest(format!(
        "{}\n{workspace_id}\n{}\n{}",
        authenticated_context.account_id,
        atelier_ref.ref_kind(),
        atelier_ref.item_id
    ));
    let mut id_bytes = [0_u8; 16];
    id_bytes.copy_from_slice(&digest[..16]);
    let block_id = uuid::Builder::from_random_bytes(id_bytes)
        .into_uuid()
        .to_string();

    let list_url = format!("{base_url}/workspaces/{workspace_id}/loom/views/all");
    let mut offset = 0;
    loop {
        let query = [
            ("content_type".to_owned(), "note".to_owned()),
            ("limit".to_owned(), PAGE.to_string()),
            ("offset".to_owned(), offset.to_string()),
        ];
        let value = get_json_authenticated(
            client,
            Some(authenticated_context.clone()),
            &list_url,
            &query,
        )
        .await?;
        let blocks = value
            .get("blocks")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| AppError::Parse("note list response missing blocks".to_owned()))?;
        if blocks.iter().any(|block| {
            block.get("block_id").and_then(serde_json::Value::as_str) == Some(block_id.as_str())
        }) {
            return Ok(block_id);
        }
        if blocks.len() < PAGE {
            break;
        }
        offset += PAGE;
    }

    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .post(format!("{base_url}/workspaces/{workspace_id}/loom/blocks"))
            .timeout(Duration::from_secs(5))
            .json(&serde_json::json!({
                "block_id": block_id,
                "content_type": "note",
                "title": format!(
                    "{}: {} ({})",
                    atelier_ref.item_kind.badge(),
                    atelier_ref.label,
                    atelier_ref.item_id
                ),
            })),
    )
    .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::Http(format!(
            "Atelier card create non-success status {status}"
        )));
    }
    Ok(block_id)
}

async fn verify_atelier_projection_response(
    authenticated_context: &crate::local_account::AuthenticatedContext,
    response: reqwest::Response,
    expected_block_id: &str,
    item_kind: crate::interop::AtelierItemKind,
) -> Result<(), AppError> {
    let value = canvas_response_json(authenticated_context, response).await?;
    let actual_id = value
        .get("block_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| AppError::Parse("Atelier Loom projection missing block_id".to_owned()))?;
    let content_type = value
        .get("content_type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            AppError::Parse("Atelier Loom projection missing content_type".to_owned())
        })?;
    let has_source = value
        .get("document_id")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.trim().is_empty())
        || value
            .get("asset_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
    let expected_content_type = match item_kind {
        crate::interop::AtelierItemKind::Media => "file",
        crate::interop::AtelierItemKind::Character => "ckc_character",
        crate::interop::AtelierItemKind::Moodboard => "ckc_moodboard",
        crate::interop::AtelierItemKind::MediaAlbum => {
            return Err(AppError::Parse("canonical Loom projection unavailable for MediaAlbum".to_owned()));
        }
        crate::interop::AtelierItemKind::Folder => {
            return Err(AppError::Parse("canonical Loom projection unavailable for Folder".to_owned()));
        }
        crate::interop::AtelierItemKind::SourceUrl => {
            return Err(AppError::Parse("canonical Loom projection unavailable for SourceUrl".to_owned()));
        }
        crate::interop::AtelierItemKind::CharacterSheet => {
            return Err(AppError::Parse("canonical Loom projection unavailable for CharacterSheet".to_owned()));
        }
    };
    if actual_id != expected_block_id || content_type != expected_content_type || !has_source {
        return Err(AppError::Parse(format!(
            "Atelier Loom projection identity/source mismatch: expected {expected_block_id}/{expected_content_type} with document_id or asset_id, got {actual_id}/{content_type}"
        )));
    }
    Ok(())
}

fn placement_places_block(placement: &serde_json::Value, block_id: &str) -> bool {
    placement
        .get("placed_block_id")
        .and_then(serde_json::Value::as_str)
        == Some(block_id)
}

/// The Atelier items a placement's JSON names; empty for an ordinary card.
fn placement_atelier_refs(placement: &serde_json::Value) -> Vec<String> {
    placement
        .get("atelier_refs")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(ToOwned::to_owned))
        .collect()
}

async fn add_placement_atelier_ref(
    client: &reqwest::Client,
    authenticated_context: &Arc<crate::local_account::AuthenticatedContext>,
    base_url: &str,
    workspace_id: &str,
    placement_id: &str,
    stored_ref: &str,
) -> Result<(), AppError> {
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .patch(format!(
                "{base_url}/workspaces/{workspace_id}/loom/canvas-placements/{placement_id}"
            ))
            .timeout(Duration::from_secs(5))
            .json(&serde_json::json!({ "add_atelier_refs": [stored_ref] })),
    )
    .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::Http(format!(
            "card update non-success status {status}"
        )));
    }
    Ok(())
}

/// The first placement of the board that `matches`, with the Atelier items it already names.
async fn find_canvas_placement(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    board_url: &str,
    matches: impl Fn(&serde_json::Value) -> bool,
) -> Result<Option<(CreatedCanvasPlacement, Vec<String>)>, AppError> {
    let value = get_json_authenticated(client, authenticated_context, board_url, &[]).await?;
    let Some(placements) = value
        .get("placements")
        .and_then(serde_json::Value::as_array)
    else {
        return Err(AppError::Parse(
            "canvas board reconciliation response missing placements".to_owned(),
        ));
    };
    for placement in placements {
        if matches(placement) {
            let mut created = created_canvas_placement_from_response(placement)?;
            created.created_by_request = false;
            return Ok(Some((created, placement_atelier_refs(placement))));
        }
    }
    Ok(None)
}

/// The board-state schema id the backend stamps on the canvas viewport SurrealDB object value (mirrors
/// `handshake_core::storage::LOOM_CANVAS_BOARD_SCHEMA_ID`). Kept as a const here so the native client
/// never depends on the backend crate.
pub const LOOM_CANVAS_BOARD_SCHEMA_ID: &str = "hsk.loom_canvas_board@1";

/// Execute one Canvas request through the canonical native authenticated transport. It requires the
/// immutable account context, whose shared executor performs the backend-origin check, adds both the
/// account session and channel-binding credentials, and uses the bounded no-redirect backend client.
async fn send_canvas_request(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, AppError> {
    let context =
        authenticated_context.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    crate::local_account::AuthenticatedRequest::new(client.clone(), Some(context), request)
        .send()
        .await
        .map_err(AppError::Http)
}

async fn get_json_authenticated(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    url: &str,
    query: &[(String, String)],
) -> Result<serde_json::Value, AppError> {
    let context =
        authenticated_context.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    crate::local_account::AuthenticatedRequest::new(
        client.clone(),
        Some(context),
        client.get(url).query(query).timeout(Duration::from_secs(5)),
    )
    .json()
    .await
    .map_err(AppError::Http)
}

/// Decode a successful response only while the captured account context remains active. Status-sensitive
/// Canvas operations inspect their response status before consuming the body (notably block 404 and
/// receipt paths), so this keeps the canonical authenticated JSON executor's post-body logout gate.
async fn canvas_response_json(
    authenticated_context: &crate::local_account::AuthenticatedContext,
    response: reqwest::Response,
) -> Result<serde_json::Value, AppError> {
    let value = response
        .json::<serde_json::Value>()
        .await
        .map_err(|error| AppError::Parse(error.to_string()))?;
    if !authenticated_context.is_active() {
        return Err(AppError::Http(
            "Account session is no longer active".to_owned(),
        ));
    }
    Ok(value)
}

/// Send one canvas mutation by method, treating any 2xx as success (the board re-fetches for the body).
async fn send_canvas_mutation(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    spec: &RequestSpec,
) -> Result<(), AppError> {
    let empty = serde_json::json!({});
    let body = spec.body.as_ref().unwrap_or(&empty);
    let request = match spec.method {
        HttpMethod::Post => client.post(&spec.url).json(body),
        HttpMethod::Patch => client.patch(&spec.url).json(body),
        HttpMethod::Put => client.put(&spec.url).json(body),
        HttpMethod::Delete => client.delete(&spec.url),
        HttpMethod::Get => return Err(AppError::Http("GET is not a mutation".to_owned())),
    }
    .timeout(Duration::from_secs(5));
    let response = send_canvas_request(client, authenticated_context, request).await?;
    if !response.status().is_success() {
        return Err(AppError::Http(format!(
            "{} non-success status {}",
            match spec.method {
                HttpMethod::Post => "POST",
                HttpMethod::Patch => "PATCH",
                HttpMethod::Put => "PUT",
                HttpMethod::Delete => "DELETE",
                HttpMethod::Get => "GET",
            },
            response.status()
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn send_canvas_viewport_mutation(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    spec: &RequestSpec,
    expected_workspace_id: &str,
    expected_block_id: &str,
    prior_event_ledger_event_id: &str,
    requested_pan_x: f32,
    requested_pan_y: f32,
    requested_zoom: f32,
) -> Result<CanvasViewportMutationReceipt, AppError> {
    if spec.method != HttpMethod::Put {
        return Err(AppError::Http(
            "viewport dispatch only supports PUT".to_owned(),
        ));
    }
    let authenticated_context =
        authenticated_context.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let empty = serde_json::json!({});
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .put(&spec.url)
            .json(spec.body.as_ref().unwrap_or(&empty))
            .timeout(Duration::from_secs(5)),
    )
    .await?;
    if !response.status().is_success() {
        return Err(AppError::Http(format!(
            "PUT non-success status {}",
            response.status()
        )));
    }
    let value = canvas_response_json(&authenticated_context, response).await?;
    parse_canvas_viewport_mutation_receipt(
        &value,
        expected_workspace_id,
        expected_block_id,
        prior_event_ledger_event_id,
        requested_pan_x,
        requested_pan_y,
        requested_zoom,
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_canvas_viewport_mutation_receipt(
    value: &serde_json::Value,
    expected_workspace_id: &str,
    expected_block_id: &str,
    prior_event_ledger_event_id: &str,
    requested_pan_x: f32,
    requested_pan_y: f32,
    requested_zoom: f32,
) -> Result<CanvasViewportMutationReceipt, AppError> {
    let required = |field: &str| {
        value
            .get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| AppError::Parse(format!("viewport receipt missing {field}")))
    };
    let board_state = value
        .get("board_state")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| AppError::Parse("viewport receipt missing board_state".to_owned()))?;
    let schema_id = board_state
        .get("schema_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            AppError::Parse("viewport receipt missing board_state.schema_id".to_owned())
        })?;
    if schema_id != LOOM_CANVAS_BOARD_SCHEMA_ID {
        return Err(AppError::Parse(format!(
            "viewport receipt board_state.schema_id must be {LOOM_CANVAS_BOARD_SCHEMA_ID}, got {schema_id}"
        )));
    }
    let number = |field: &str| -> Result<f32, AppError> {
        let value = board_state
            .get(field)
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| {
                AppError::Parse(format!(
                    "viewport receipt board_state.{field} must be a number"
                ))
            })?;
        if !value.is_finite() {
            return Err(AppError::Parse(format!(
                "viewport receipt board_state.{field} must be finite"
            )));
        }
        Ok(value as f32)
    };
    let receipt = CanvasViewportMutationReceipt {
        workspace_id: required("workspace_id")?,
        block_id: required("block_id")?,
        pan_x: number("pan_x")?,
        pan_y: number("pan_y")?,
        zoom: number("zoom")?,
        updated_at: required("updated_at")?,
        event_ledger_event_id: required("event_ledger_event_id")?,
    };
    for (field, expected, actual) in [
        (
            "workspace_id",
            expected_workspace_id,
            receipt.workspace_id.as_str(),
        ),
        ("block_id", expected_block_id, receipt.block_id.as_str()),
    ] {
        if actual != expected {
            return Err(AppError::Parse(format!(
                "viewport receipt {field} mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    if receipt.event_ledger_event_id == prior_event_ledger_event_id {
        return Err(AppError::Parse(
            "viewport receipt did not advance event_ledger_event_id".to_owned(),
        ));
    }
    for (field, expected, actual) in [
        ("pan_x", requested_pan_x, receipt.pan_x),
        ("pan_y", requested_pan_y, receipt.pan_y),
        ("zoom", requested_zoom, receipt.zoom),
    ] {
        if (actual - expected).abs() > f32::EPSILON {
            return Err(AppError::Parse(format!(
                "viewport receipt {field} mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(receipt)
}

async fn send_canvas_placement_removal(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    spec: &RequestSpec,
    expected_workspace_id: &str,
    expected_placement_id: &str,
) -> Result<CanvasPlacementRemovalReceipt, AppError> {
    if spec.method != HttpMethod::Delete {
        return Err(AppError::Http(
            "placement-removal dispatch only supports DELETE".to_owned(),
        ));
    }
    let authenticated_context =
        authenticated_context.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client.delete(&spec.url).timeout(Duration::from_secs(5)),
    )
    .await?;
    if !response.status().is_success() {
        return Err(AppError::Http(format!(
            "DELETE non-success status {}",
            response.status()
        )));
    }
    let value = canvas_response_json(&authenticated_context, response).await?;
    parse_canvas_placement_removal_receipt(&value, expected_workspace_id, expected_placement_id)
}

fn parse_canvas_placement_removal_receipt(
    value: &serde_json::Value,
    expected_workspace_id: &str,
    expected_placement_id: &str,
) -> Result<CanvasPlacementRemovalReceipt, AppError> {
    let required = |source: &serde_json::Value, field: &str| {
        source
            .get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| AppError::Parse(format!("placement-removal receipt missing {field}")))
    };
    let event = value
        .get("event")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            AppError::Parse("placement-removal receipt missing event object".to_owned())
        })?;
    let event_value = serde_json::Value::Object(event.clone());
    let receipt = CanvasPlacementRemovalReceipt {
        workspace_id: required(value, "workspace_id")?,
        canvas_block_id: required(value, "canvas_block_id")?,
        placement_id: required(value, "placement_id")?,
        placed_block_id: required(value, "placed_block_id")?,
        event_id: required(&event_value, "event_id")?,
        event_sequence: event_value
            .get("event_sequence")
            .and_then(serde_json::Value::as_i64)
            .filter(|sequence| *sequence > 0)
            .ok_or_else(|| {
                AppError::Parse(
                    "placement-removal receipt event_sequence must be positive".to_owned(),
                )
            })?,
        created_at: required(&event_value, "created_at")?,
    };
    for (field, expected, actual) in [
        (
            "workspace_id",
            expected_workspace_id,
            receipt.workspace_id.as_str(),
        ),
        (
            "placement_id",
            expected_placement_id,
            receipt.placement_id.as_str(),
        ),
    ] {
        if actual != expected {
            return Err(AppError::Parse(format!(
                "placement-removal receipt {field} mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(receipt)
}

async fn send_canvas_created_placement(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    spec: &RequestSpec,
) -> Result<CreatedCanvasPlacement, AppError> {
    if spec.method != HttpMethod::Post {
        return Err(AppError::Http(
            "created-placement dispatch only supports POST".to_owned(),
        ));
    }
    let authenticated_context =
        authenticated_context.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let empty = serde_json::json!({});
    let body = spec.body.as_ref().unwrap_or(&empty);
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .post(&spec.url)
            .timeout(CANVAS_CREATE_REQUEST_TIMEOUT)
            .json(body),
    )
    .await?;
    if !response.status().is_success() {
        return Err(AppError::Http(format!(
            "POST non-success status {}",
            response.status()
        )));
    }
    let value = canvas_response_json(&authenticated_context, response).await?;
    let created = created_canvas_placement_from_response(&value)?;
    validate_created_placement_receipt(&spec.url, body, &value, &created)
        .map_err(AppError::Parse)?;
    Ok(created)
}

#[cfg(test)]
async fn send_created_semantic_edge(
    client: &reqwest::Client,
    spec: &RequestSpec,
) -> Result<CreatedSemanticEdge, AppError> {
    if spec.method != HttpMethod::Post {
        return Err(AppError::Http(
            "created-semantic-edge dispatch only supports POST".to_owned(),
        ));
    }
    let body = spec
        .body
        .as_ref()
        .ok_or_else(|| AppError::Parse("semantic-edge POST body is missing".to_owned()))?;
    let value = post_json_expect_value(client, &spec.url, body, Duration::from_secs(5)).await?;
    created_semantic_edge_from_response(spec, &value)
}

async fn send_created_semantic_edge_authenticated(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    spec: &RequestSpec,
) -> Result<CreatedSemanticEdge, AppError> {
    if spec.method != HttpMethod::Post {
        return Err(AppError::Http(
            "created-semantic-edge dispatch only supports POST".to_owned(),
        ));
    }
    let authenticated_context =
        authenticated_context.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let body = spec
        .body
        .as_ref()
        .ok_or_else(|| AppError::Parse("semantic-edge POST body is missing".to_owned()))?;
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client
            .post(&spec.url)
            .timeout(Duration::from_secs(5))
            .json(body),
    )
    .await?;
    if !response.status().is_success() {
        return Err(AppError::Http(format!(
            "POST non-success status {}",
            response.status()
        )));
    }
    let value = canvas_response_json(&authenticated_context, response).await?;
    created_semantic_edge_from_response(spec, &value)
}

fn created_semantic_edge_from_response(
    spec: &RequestSpec,
    value: &serde_json::Value,
) -> Result<CreatedSemanticEdge, AppError> {
    if spec.method != HttpMethod::Post {
        return Err(AppError::Http(
            "created-semantic-edge dispatch only supports POST".to_owned(),
        ));
    }
    let body = spec
        .body
        .as_ref()
        .ok_or_else(|| AppError::Parse("semantic-edge POST body is missing".to_owned()))?;
    let required = |source: &serde_json::Value, field: &str| {
        source
            .get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| AppError::Parse(format!("semantic-edge receipt missing {field}")))
    };
    let created = CreatedSemanticEdge {
        edge_id: required(value, "edge_id")?,
        workspace_id: required(value, "workspace_id")?,
        source_block_id: required(value, "source_block_id")?,
        target_block_id: required(value, "target_block_id")?,
        edge_type: required(value, "edge_type")?,
    };
    let workspace = spec
        .url
        .split("/workspaces/")
        .nth(1)
        .map(|tail| tail.split('/').collect::<Vec<_>>())
        .filter(|parts| {
            parts.len() == 3 && !parts[0].is_empty() && parts[1] == "loom" && parts[2] == "edges"
        })
        .map(|parts| parts[0])
        .ok_or_else(|| {
            AppError::Parse(
                "semantic-edge URL is not the canonical /workspaces/:id/loom/edges route"
                    .to_owned(),
            )
        })?;
    let expected_source = required(body, "source_block_id")?;
    let expected_target = required(body, "target_block_id")?;
    let expected_edge_type = required(body, "edge_type")?;
    for (field, expected, actual) in [
        ("workspace_id", workspace, created.workspace_id.as_str()),
        (
            "source_block_id",
            expected_source.as_str(),
            created.source_block_id.as_str(),
        ),
        (
            "target_block_id",
            expected_target.as_str(),
            created.target_block_id.as_str(),
        ),
        (
            "edge_type",
            expected_edge_type.as_str(),
            created.edge_type.as_str(),
        ),
    ] {
        if actual != expected {
            return Err(AppError::Parse(format!(
                "semantic-edge receipt {field} mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(created)
}

/// `GET {url}` and parse the verified `LoomCanvasBoardView` into a [`CanvasBoardData`]. Placements
/// arrive WITHOUT live titles (the host resolves each via `getLoomBlock` after this returns — reference,
/// not copy). A valid empty board has empty required arrays; malformed successful responses fail closed.
async fn fetch_canvas_board(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    url: &str,
) -> Result<CanvasBoardData, AppError> {
    let v = get_json_authenticated(client, authenticated_context, url, &[]).await?;
    parse_canvas_board_response(&v)
}

fn parse_canvas_board_response(v: &serde_json::Value) -> Result<CanvasBoardData, AppError> {
    let placements_value = v
        .get("placements")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| AppError::Parse("canvas board placements must be an array".to_owned()))?;
    let placements = placements_value
        .iter()
        .enumerate()
        .map(|(index, row)| strict_canvas_placement(row, index))
        .collect::<Result<Vec<_>, _>>()?;
    let visual_edges_value = v
        .get("visual_edges")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| AppError::Parse("canvas board visual_edges must be an array".to_owned()))?;
    let visual_edges = visual_edges_value
        .iter()
        .enumerate()
        .map(|(index, row)| {
            visual_edge_from_json(row).ok_or_else(|| {
                AppError::Parse(format!(
                    "canvas board visual_edges[{index}] is missing a required id"
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let board = v
        .get("board")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| AppError::Parse("canvas board.board must be an object".to_owned()))?;
    let updated_at = board
        .get("updated_at")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            AppError::Parse("canvas board.board.updated_at must be a string".to_owned())
        })?
        .to_owned();
    let event_ledger_event_id = board
        .get("event_ledger_event_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            AppError::Parse("canvas board.board.event_ledger_event_id must be a string".to_owned())
        })?
        .to_owned();
    let board_state = board
        .get("board_state")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| AppError::Parse("canvas board.board_state must be an object".to_owned()))?;
    let schema_id = board_state
        .get("schema_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            AppError::Parse("canvas board_state.schema_id must be a string".to_owned())
        })?;
    if schema_id != LOOM_CANVAS_BOARD_SCHEMA_ID {
        return Err(AppError::Parse(format!(
            "canvas board_state.schema_id must be {LOOM_CANVAS_BOARD_SCHEMA_ID}, got {schema_id}"
        )));
    }
    let required_finite = |field: &str| -> Result<f32, AppError> {
        let value = board_state
            .get(field)
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| {
                AppError::Parse(format!("canvas board_state.{field} must be a number"))
            })?;
        if !value.is_finite() {
            return Err(AppError::Parse(format!(
                "canvas board_state.{field} must be finite"
            )));
        }
        Ok(value as f32)
    };
    let pan_x = required_finite("pan_x")?;
    let pan_y = required_finite("pan_y")?;
    let zoom = required_finite("zoom")?;
    Ok(CanvasBoardData {
        placements,
        visual_edges,
        pan_x,
        pan_y,
        zoom,
        updated_at,
        event_ledger_event_id,
    })
}

fn strict_canvas_placement(
    row: &serde_json::Value,
    index: usize,
) -> Result<CanvasPlacementCard, AppError> {
    for field in [
        "placement_id",
        "canvas_block_id",
        "workspace_id",
        "placed_block_id",
    ] {
        if row.get(field).and_then(serde_json::Value::as_str).is_none() {
            return Err(AppError::Parse(format!(
                "canvas board placements[{index}].{field} must be a string"
            )));
        }
    }
    for field in ["x", "y", "w", "h"] {
        let value = row
            .get(field)
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| {
                AppError::Parse(format!(
                    "canvas board placements[{index}].{field} must be a number"
                ))
            })?;
        if !value.is_finite() {
            return Err(AppError::Parse(format!(
                "canvas board placements[{index}].{field} must be finite"
            )));
        }
    }
    if row
        .get("z_index")
        .and_then(serde_json::Value::as_i64)
        .is_none()
    {
        return Err(AppError::Parse(format!(
            "canvas board placements[{index}].z_index must be an integer"
        )));
    }
    placement_from_json(row).ok_or_else(|| {
        AppError::Parse(format!(
            "canvas board placements[{index}] is missing a required id"
        ))
    })
}

/// Parse one verified `LoomCanvasPlacement` JSON object into a [`CanvasPlacementCard`] (no live title
/// yet). Returns `None` only when `placement_id` or `placed_block_id` is missing (a malformed row is
/// skipped, not faked).
fn placement_from_json(p: &serde_json::Value) -> Option<CanvasPlacementCard> {
    let placement_id = p.get("placement_id").and_then(|x| x.as_str())?.to_owned();
    let placed_block_id = p
        .get("placed_block_id")
        .and_then(|x| x.as_str())?
        .to_owned();
    let x = p.get("x").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
    let y = p.get("y").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
    let w = p.get("w").and_then(|x| x.as_f64()).unwrap_or(200.0) as f32;
    let h = p.get("h").and_then(|x| x.as_f64()).unwrap_or(120.0) as f32;
    let mut card = CanvasPlacementCard::new(placement_id, placed_block_id, x, y, w, h);
    card.z_index = p.get("z_index").and_then(|x| x.as_i64()).unwrap_or(0) as i32;
    card.group_id = p
        .get("group_id")
        .and_then(|x| x.as_str())
        .map(ToOwned::to_owned);
    card.atelier_refs = placement_atelier_refs(p);
    // WP-KERNEL-012 MT-080: the backend now stamps each placement with a durable `is_text_card` flag
    // (`LoomCanvasPlacement.is_text_card`). When set, mark the card as a free-text [`CanvasCardKind::TextCard`]
    // so the inline editor stays REACHABLE across sessions — independent of the host-origin
    // `canvas_text_card_block_ids` tracking (which only knows about cards created THIS session). serde-style
    // default: an absent/non-bool field reads as `false` (a plain block reference). Reference-not-copy safe:
    // `live_body` is only seeded to an empty buffer so a double-click opens an editable (initially empty)
    // card — the backend field never carries block content.
    if p.get("is_text_card")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
    {
        card.card_kind = CanvasCardKind::TextCard;
        if card.live_body.is_none() {
            card.live_body = Some(String::new());
        }
    }
    Some(card)
}

/// Parse the response body of either canvas creation route into the placement payload the host needs for
/// compensating undo registration. Accepts both verified shapes:
/// - `POST .../placements` -> `LoomCanvasPlacement`
/// - `POST .../cards` -> `{ block, rich_document_id, placement: LoomCanvasPlacement }`
pub fn created_canvas_placement_from_response(
    value: &serde_json::Value,
) -> Result<CreatedCanvasPlacement, AppError> {
    let placement = value.get("placement").unwrap_or(value);
    let string_field = |field: &str| {
        placement
            .get(field)
            .and_then(|x| x.as_str())
            .map(ToOwned::to_owned)
            .ok_or_else(|| AppError::Parse(format!("canvas placement response missing {field}")))
    };
    let number_field = |field: &str| {
        placement
            .get(field)
            .and_then(|x| x.as_f64())
            .ok_or_else(|| AppError::Parse(format!("canvas placement response missing {field}")))
    };
    Ok(CreatedCanvasPlacement {
        placement_id: string_field("placement_id")?,
        placed_block_id: string_field("placed_block_id")?,
        x: number_field("x")?,
        y: number_field("y")?,
        w: number_field("w")?,
        h: number_field("h")?,
        created_by_request: value
            .get("created_by_request")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
    })
}

/// Parse one verified `LoomCanvasVisualEdge` JSON object into a [`VisualEdge`]. Returns `None` when any
/// required id is missing.
fn visual_edge_from_json(e: &serde_json::Value) -> Option<VisualEdge> {
    Some(VisualEdge {
        visual_edge_id: e.get("visual_edge_id").and_then(|x| x.as_str())?.to_owned(),
        from_placement_id: e
            .get("from_placement_id")
            .and_then(|x| x.as_str())?
            .to_owned(),
        to_placement_id: e
            .get("to_placement_id")
            .and_then(|x| x.as_str())?
            .to_owned(),
    })
}

/// `GET {url}` and read an identity-verified `LoomBlock`'s `(title, content_type, content_hash)` for
/// the live-resolve. The returned workspace/block identities and nonblank content type are required;
/// a 2xx with `{}` or another block is unavailable, never proof that the requested source survives.
/// `title` is `Option<String>` (a block can be untitled); `content_hash` is the backend-computed
/// canonical-JSON hash when present (MT-032, READ-only — `Option<String>`, honestly `None` when the
/// backend omits it). A 404 is [`LiveBlockResolveError::Missing`] so the host shows "(stale
/// reference)" — never a fabricated title.
#[cfg(test)]
async fn fetch_live_block(
    client: &reqwest::Client,
    url: &str,
    expected_workspace_id: &str,
    expected_block_id: &str,
) -> Result<LiveBlock, LiveBlockResolveError> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|error| LiveBlockResolveError::Unavailable(error.to_string()))?;
    parse_live_block_response(response, None, expected_workspace_id, expected_block_id).await
}

async fn fetch_live_block_authenticated(
    client: &reqwest::Client,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    url: &str,
    expected_workspace_id: &str,
    expected_block_id: &str,
) -> Result<LiveBlock, LiveBlockResolveError> {
    let authenticated_context = authenticated_context
        .ok_or_else(|| LiveBlockResolveError::Unavailable("Account login required".to_owned()))?;
    fetch_live_block_inner(
        client,
        authenticated_context,
        url,
        expected_workspace_id,
        expected_block_id,
    )
    .await
}

async fn fetch_live_block_inner(
    client: &reqwest::Client,
    authenticated_context: Arc<crate::local_account::AuthenticatedContext>,
    url: &str,
    expected_workspace_id: &str,
    expected_block_id: &str,
) -> Result<LiveBlock, LiveBlockResolveError> {
    let response = send_canvas_request(
        client,
        Some(authenticated_context.clone()),
        client.get(url).timeout(Duration::from_secs(5)),
    )
    .await
    .map_err(|error| LiveBlockResolveError::Unavailable(error.to_string()))?;
    parse_live_block_response(
        response,
        Some(&authenticated_context),
        expected_workspace_id,
        expected_block_id,
    )
    .await
}

async fn parse_live_block_response(
    response: reqwest::Response,
    authenticated_context: Option<&crate::local_account::AuthenticatedContext>,
    expected_workspace_id: &str,
    expected_block_id: &str,
) -> Result<LiveBlock, LiveBlockResolveError> {
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(LiveBlockResolveError::Missing);
    }
    if !response.status().is_success() {
        return Err(LiveBlockResolveError::Unavailable(format!(
            "GET non-success status {}",
            response.status()
        )));
    }
    let v = match authenticated_context {
        Some(context) => canvas_response_json(context, response)
            .await
            .map_err(|error| LiveBlockResolveError::Unavailable(format!("decode: {error}")))?,
        None => response
            .json::<serde_json::Value>()
            .await
            .map_err(|error| LiveBlockResolveError::Unavailable(format!("decode: {error}")))?,
    };
    let required = |field: &str| {
        v.get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                LiveBlockResolveError::Unavailable(format!(
                    "LoomBlock response missing nonblank {field}"
                ))
            })
    };
    let workspace_id = required("workspace_id")?;
    let block_id = required("block_id")?;
    for (field, expected, actual) in [
        ("workspace_id", expected_workspace_id, workspace_id),
        ("block_id", expected_block_id, block_id),
    ] {
        if actual != expected {
            return Err(LiveBlockResolveError::Unavailable(format!(
                "LoomBlock response {field} mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    let title = v
        .get("title")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned);
    let content_type = v
        .get("content_type")
        .and_then(|x| x.as_str())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            LiveBlockResolveError::Unavailable(
                "LoomBlock response missing nonblank content_type".to_owned(),
            )
        })?
        .to_owned();
    let content_hash = v
        .get("content_hash")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned);
    Ok((title, content_type, content_hash))
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-022 Loom FOLDER-TREE transport (REUSE — extends the MT-021 Loom read surface).
//
// VERIFIED READ-ONLY against `src/backend/handshake_core/src/{api,storage}/loom.rs` (the running
// backend), NOT taken from the MT-022 contract body — whose assumed surface (content_type='folder'
// LoomBlocks, color in content_json.metadata.color_label, children via views/sorted?tag_ids=) does NOT
// exist (the MT-022/023 "verify, don't trust the contract" lesson the LoomGraphClient + DrawerDataClient
// already embody). The REAL folder authority is the dedicated `loom_folders` subsystem (MT-181
// FolderTreeAndColorLabels, Master Spec §7.1.4.3), an organizational overlay over LoomBlocks with a
// first-class `color` column. The three routes this client binds (mounted in `loom::routes`):
//   - GET   /workspaces/:ws/loom/folders                    -> Vec<LoomFolder> (the tree rows; the
//     parent/child shape is `parent_folder_id`, so the tree is built CLIENT-side from the flat list).
//   - GET   /workspaces/:ws/loom/folders/:folder_id/blocks  -> Vec<LoomBlock> (the lazy child-block
//     load on expand; supports `limit`/`offset`, default limit 100, capped 500).
//   - PATCH /workspaces/:ws/loom/folders/:folder_id  body { "color": "#rrggbb" } -> LoomFolder (recolor).
//     `LoomFolderUpdate.color` is `Option<Option<String>>` server-side, i.e. a TRUE JSON merge-patch:
//     sending ONLY `color` leaves name/sort/parent untouched (RISK-2/MC-2: no whole-record clobber).
//
// Follows the MT-020/021/023 off-thread shape exactly: spawn on the app's tokio runtime, deliver the
// parsed result into an `Arc<Mutex<Option<Result<..>>>>` the egui UI thread drains next frame (HBR-QUIET
// — the render thread is NEVER blocked on the network). Speaks `serde_json::Value` so it never depends
// on the `handshake_core` crate's types; the parsed shapes are the widget's own
// `graph::folder_tree::{FolderRow, LeafBlock}` (the field-correct reuse of the verified backend shapes).
// ═════════════════════════════════════════════════════════════════════════════════════════════════

use crate::graph::folder_tree::{FolderRow, LeafBlock};

/// The externally-meaningful result of a folder-list fetch: the flat [`FolderRow`] list the
/// [`crate::graph::folder_tree::LoomFolderTree`] builds its forest from. `Ok` carries the rows (possibly
/// empty -> the "No folders" empty state, AC7); `Err(msg)` a failure the view surfaces as an error
/// banner + Retry (AC8) instead of crashing.
pub type FolderListDelivery = (String, u64, u64, Result<Vec<FolderRow>, String>);
pub type FolderListCell = Arc<Mutex<VecDeque<FolderListDelivery>>>;

/// The externally-meaningful result of a folder-children fetch: the leaf [`LeafBlock`] list for one
/// expanded folder. `Ok` carries the blocks (possibly empty); `Err(msg)` a failure the node surfaces.
/// The host clears the node's `loading` flag when this delivers (the bounded-spinner rule).
pub type FolderChildrenDelivery = (String, String, u64, u64, Result<Vec<LeafBlock>, String>);
pub type FolderChildrenCell = Arc<Mutex<Option<FolderChildrenDelivery>>>;

/// One folder create/update/delete delivery. Create/rename/move return the canonical row; delete
/// returns `None`. Every failure remains typed and visible to the mounted host.
pub type FolderWriteDelivery = (String, u64, u64, Result<Option<FolderRow>, String>);
pub type FolderWriteCell = Arc<Mutex<Option<FolderWriteDelivery>>>;

/// A recolor completion carries all context in-band. The host never couples a generic receipt to a
/// mutable side slot, so an old workspace/operation cannot color the currently mounted tree.
pub type FolderRecolorDelivery = (String, String, u64, u64, Result<(), String>);
pub type FolderRecolorCell = Arc<Mutex<Option<FolderRecolorDelivery>>>;

const FOLDER_CHILD_PAGE_SIZE: u32 = 500;
const MAX_FOLDER_CHILDREN: usize = 100_000;

/// REST client for the VERIFIED Loom folder-tree surface (MT-181 backend) the MT-022 folder tree binds:
/// list folders/children and create, rename, recolor, move, or delete a folder. Mirrors the `LoomGraphClient` /
/// `DrawerDataClient` shape exactly (off-thread + delivery cell). Speaks `serde_json::Value` so it never
/// depends on the `handshake_core` crate's types.
#[derive(Clone)]
pub struct LoomFolderClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl LoomFolderClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            // Reuse the process-wide pool and its hard connect/request deadlines. Timeout failures
            // flow through the typed result cells and become the folder pane's visible error.
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn folders_url(&self, workspace_id: &str) -> String {
        format!("{}/workspaces/{}/loom/folders", self.base_url, workspace_id)
    }

    fn folder_url(&self, workspace_id: &str, folder_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/folders/{}",
            self.base_url, workspace_id, folder_id
        )
    }

    fn folder_blocks_url(&self, workspace_id: &str, folder_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/folders/{}/blocks",
            self.base_url, workspace_id, folder_id
        )
    }

    /// Pure request builder for the folder-list fetch: `GET /loom/folders` (no query). Split out so a
    /// unit test asserts the EXACT verified URL without a live backend (the spawn path routes through
    /// this same builder, so the test proves the production request construction).
    pub fn list_folders_request(&self, workspace_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.folders_url(workspace_id),
            query: vec![],
        }
    }

    /// Pure request builder for the first child-block page. Production fetching continues with
    /// offset pages until the backend returns fewer than [`FOLDER_CHILD_PAGE_SIZE`] rows.
    pub fn list_folder_blocks_request(
        &self,
        workspace_id: &str,
        folder_id: &str,
    ) -> GetRequestSpec {
        self.list_folder_blocks_page_request(workspace_id, folder_id, 0)
    }

    pub fn list_folder_blocks_page_request(
        &self,
        workspace_id: &str,
        folder_id: &str,
        offset: u32,
    ) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.folder_blocks_url(workspace_id, folder_id),
            query: vec![
                ("limit".to_owned(), FOLDER_CHILD_PAGE_SIZE.to_string()),
                ("offset".to_owned(), offset.to_string()),
            ],
        }
    }

    /// Pure request builder for the recolor PATCH: `PATCH /loom/folders/{id}` body `{ "color": "#hex" }`.
    /// The body carries ONLY the `color` key — a true JSON merge-patch against the verified
    /// `LoomFolderUpdate` (whose `color: Option<Option<String>>` means "set color, leave everything
    /// else"), so a recolor can NEVER clobber the folder's name/sort/parent (RISK-2 / MC-2 / AC4).
    pub fn recolor_request(&self, workspace_id: &str, folder_id: &str, hex: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.folder_url(workspace_id, folder_id),
            body: Some(serde_json::json!({ "color": hex })),
        }
    }

    pub fn create_folder_request(
        &self,
        workspace_id: &str,
        name: &str,
        parent_folder_id: Option<&str>,
        sort_order: Option<i32>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: self.folders_url(workspace_id),
            body: Some(serde_json::json!({
                "name": name,
                "parent_folder_id": parent_folder_id,
                "sort_order": sort_order,
            })),
        }
    }

    pub fn rename_folder_request(
        &self,
        workspace_id: &str,
        folder_id: &str,
        name: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.folder_url(workspace_id, folder_id),
            body: Some(serde_json::json!({ "name": name })),
        }
    }

    pub fn move_folder_request(
        &self,
        workspace_id: &str,
        folder_id: &str,
        parent_folder_id: Option<&str>,
        sort_order: Option<i32>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.folder_url(workspace_id, folder_id),
            body: Some(serde_json::json!({
                "parent_folder_id": parent_folder_id,
                "sort_order": sort_order,
            })),
        }
    }

    pub fn delete_folder_request(&self, workspace_id: &str, folder_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Delete,
            url: self.folder_url(workspace_id, folder_id),
            body: None,
        }
    }

    /// Fetch the workspace's folder list off the UI thread, delivering the parsed rows into `cell` (the
    /// initial AC1 tree load). The host sets `loading=true` before calling and clears it on delivery.
    pub fn fetch_folders(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        request_sequence: u64,
        cell: FolderListCell,
    ) {
        let spec = self.list_folders_request(workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_folder_rows(&client, account, &spec.url).await;
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((
                    workspace_id,
                    workspace_epoch,
                    request_sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Fetch one folder's child blocks off the UI thread, delivering the parsed leaves into `cell` (the
    /// AC2 lazy child load on expand). The host sets the node's `loading=true` before calling (so the
    /// spinner animates ONLY during this genuine in-flight fetch) and clears it on delivery.
    pub fn fetch_folder_blocks(
        &self,
        workspace_id: &str,
        folder_id: &str,
        workspace_epoch: u64,
        request_sequence: u64,
        cell: FolderChildrenCell,
    ) {
        let url = self.folder_blocks_url(workspace_id, folder_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_all_folder_leaves(&client, account, &url).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((
                    workspace_id,
                    folder_id,
                    workspace_epoch,
                    request_sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Recolor a folder off the UI thread (AC4), delivering the outcome into `cell`. The PATCH body is
    /// the single-`color`-key merge-patch from [`recolor_request`](Self::recolor_request). `Ok(())` on a
    /// 2xx; `Err(msg)` on failure. The host applies the swatch only after this success delivery.
    pub fn recolor_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
        hex: &str,
        workspace_epoch: u64,
        request_sequence: u64,
        cell: FolderRecolorCell,
    ) {
        let spec = self.recolor_request(workspace_id, folder_id, hex);
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        let folder_id = folder_id.to_owned();
        self.runtime.spawn(async move {
            let result = patch_expect_success(&client, account, &spec.url, &body).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((
                    workspace_id,
                    folder_id,
                    workspace_epoch,
                    request_sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    fn send_folder_write(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        request_sequence: u64,
        spec: RequestSpec,
        cell: FolderWriteCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        self.runtime.spawn(async move {
            let result = match spec.method {
                HttpMethod::Post => {
                    let body = spec.body.as_ref().expect("folder POST body");
                    post_json_expect_value_authenticated(
                        &client,
                        account,
                        &spec.url,
                        body,
                        Duration::from_secs(5),
                    )
                    .await
                    .and_then(|value| folder_to_row(&value).map(Some))
                }
                HttpMethod::Patch => {
                    let body = spec.body.as_ref().expect("folder PATCH body");
                    patch_json_expect_value(&client, account, &spec.url, body)
                        .await
                        .and_then(|value| folder_to_row(&value).map(Some))
                }
                HttpMethod::Delete => delete_expect_success(&client, account, &spec.url)
                    .await
                    .map(|_| None),
                _ => Err(AppError::Http(
                    "folder write requires POST, PATCH, or DELETE".to_owned(),
                )),
            };
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((
                    workspace_id,
                    workspace_epoch,
                    request_sequence,
                    result.map_err(|error| error.to_string()),
                ));
            }
        });
    }

    // Folder mutations retain explicit workspace/generation/sequence authority at the call boundary.
    #[allow(clippy::too_many_arguments)]
    pub fn create_folder(
        &self,
        workspace_id: &str,
        name: &str,
        parent_folder_id: Option<&str>,
        sort_order: Option<i32>,
        workspace_epoch: u64,
        request_sequence: u64,
        cell: FolderWriteCell,
    ) {
        self.send_folder_write(
            workspace_id,
            workspace_epoch,
            request_sequence,
            self.create_folder_request(workspace_id, name, parent_folder_id, sort_order),
            cell,
        );
    }

    pub fn rename_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
        name: &str,
        workspace_epoch: u64,
        request_sequence: u64,
        cell: FolderWriteCell,
    ) {
        self.send_folder_write(
            workspace_id,
            workspace_epoch,
            request_sequence,
            self.rename_folder_request(workspace_id, folder_id, name),
            cell,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn move_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
        parent_folder_id: Option<&str>,
        sort_order: Option<i32>,
        workspace_epoch: u64,
        request_sequence: u64,
        cell: FolderWriteCell,
    ) {
        self.send_folder_write(
            workspace_id,
            workspace_epoch,
            request_sequence,
            self.move_folder_request(workspace_id, folder_id, parent_folder_id, sort_order),
            cell,
        );
    }

    pub fn delete_folder(
        &self,
        workspace_id: &str,
        folder_id: &str,
        workspace_epoch: u64,
        request_sequence: u64,
        cell: FolderWriteCell,
    ) {
        self.send_folder_write(
            workspace_id,
            workspace_epoch,
            request_sequence,
            self.delete_folder_request(workspace_id, folder_id),
            cell,
        );
    }
}

async fn patch_json_expect_value(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    authenticated_json_expect_success(
        client,
        account,
        "PATCH",
        client.patch(url).timeout(Duration::from_secs(5)).json(body),
    )
    .await
}

/// Parse one verified `LoomFolder` JSON object into a [`FolderRow`]. The complete canonical wire shape
/// is type-checked; malformed successful responses fail closed instead of being partially accepted.
fn folder_to_row(folder: &serde_json::Value) -> Result<FolderRow, AppError> {
    let folder_id = folder
        .get("folder_id")
        .and_then(|x| x.as_str())
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            AppError::Parse("LoomFolder.folder_id must be a non-empty string".to_owned())
        })?
        .to_owned();
    required_nonempty_string(folder, "workspace_id")?;
    let parent_folder_id = optional_nonempty_string(folder, "parent_folder_id")?;
    let name = folder
        .get("name")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| AppError::Parse("LoomFolder.name must be a non-empty string".to_owned()))?
        .to_owned();
    // `loom_folders.color` intentionally accepts CSS-style tokens (including short hex and names).
    // Preserve any non-empty backend value in the row; the widget resolves supported colors and uses
    // the theme-neutral swatch for an unknown token without rejecting every otherwise-valid folder.
    let color = optional_nonempty_string(folder, "color")?;
    if let Some(value) = folder.get("sort_order") {
        if !value.is_null() && value.as_i64().and_then(|n| i32::try_from(n).ok()).is_none() {
            return Err(AppError::Parse(
                "LoomFolder.sort_order must be a 32-bit integer or null".to_owned(),
            ));
        }
    }
    required_nonempty_string(folder, "sort_mode")?;
    optional_nonempty_string(folder, "project_ref")?;
    required_nonempty_string(folder, "created_at")?;
    required_nonempty_string(folder, "updated_at")?;
    Ok(FolderRow::new(folder_id, parent_folder_id, name, color))
}

fn required_nonempty_string<'a>(
    value: &'a serde_json::Value,
    field: &str,
) -> Result<&'a str, AppError> {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| AppError::Parse(format!("{field} must be a non-empty string")))
}

fn optional_nonempty_string(
    value: &serde_json::Value,
    field: &str,
) -> Result<Option<String>, AppError> {
    match value.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        _ => Err(AppError::Parse(format!(
            "{field} must be a non-empty string or null"
        ))),
    }
}

/// Parse one verified `LoomBlock` JSON object into a folder-tree [`LeafBlock`]. Mirrors the graph
/// view's `block_to_node` field reads (`block_id`/`title`/`content_type`) so the two surfaces agree on
/// the verified block shape. The complete wire shape is validated; only the optional title may fall
/// back to the block id.
fn block_to_leaf(block: &serde_json::Value) -> Result<LeafBlock, AppError> {
    let block_id = block
        .get("block_id")
        .and_then(|x| x.as_str())
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| AppError::Parse("LoomBlock.block_id must be a non-empty string".to_owned()))?
        .to_owned();
    required_nonempty_string(block, "workspace_id")?;
    for field in [
        "document_id",
        "asset_id",
        "original_filename",
        "content_hash",
        "journal_date",
        "imported_at",
    ] {
        optional_nonempty_string(block, field)?;
    }
    let title = match block.get("title") {
        None | Some(serde_json::Value::Null) => block_id.clone(),
        Some(serde_json::Value::String(text)) if text.trim().is_empty() => block_id.clone(),
        Some(serde_json::Value::String(text)) => text.clone(),
        _ => return Err(AppError::Parse("title must be a string or null".to_owned())),
    };
    let content_type = required_nonempty_string(block, "content_type")?.to_owned();
    for field in ["pinned", "favorite"] {
        if block
            .get(field)
            .and_then(serde_json::Value::as_bool)
            .is_none()
        {
            return Err(AppError::Parse(format!("{field} must be a bool")));
        }
    }
    if let Some(value) = block.get("pin_order") {
        if !value.is_null() && value.as_i64().and_then(|n| i32::try_from(n).ok()).is_none() {
            return Err(AppError::Parse(
                "pin_order must be a 32-bit integer or null".to_owned(),
            ));
        }
    }
    required_nonempty_string(block, "created_at")?;
    required_nonempty_string(block, "updated_at")?;
    if !block
        .get("derived")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(AppError::Parse("derived must be an object".to_owned()));
    }
    Ok(LeafBlock::new(block_id, title, content_type))
}

/// `GET {url}` and parse the verified `Vec<LoomFolder>` into [`FolderRow`]s. A valid empty array yields
/// the "No folders" state (AC7). A successful non-array body or malformed row is a typed parse error
/// (AC8), never silently reinterpreted as an empty workspace.
async fn fetch_folder_rows(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<FolderRow>, AppError> {
    let v = get_json(client, account, url, &[]).await?;
    let array = v
        .as_array()
        .ok_or_else(|| AppError::Parse("Loom folder list response must be an array".to_owned()))?;
    let mut rows = Vec::with_capacity(array.len());
    for (index, value) in array.iter().enumerate() {
        rows.push(
            folder_to_row(value).map_err(|error| {
                AppError::Parse(format!("Loom folder list row {index}: {error}"))
            })?,
        );
    }
    Ok(rows)
}

/// `GET {url}?{query}` and parse the verified `Vec<LoomBlock>` into folder-tree [`LeafBlock`]s. An
/// empty array yields an empty leaf list (the folder renders "(empty)"). A successful non-array body
/// or malformed block row is a typed parse error, never silently dropped.
async fn fetch_folder_leaves(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<Vec<LeafBlock>, AppError> {
    let v = get_json(client, account, url, query).await?;
    let array = v.as_array().ok_or_else(|| {
        AppError::Parse("Loom folder children response must be an array".to_owned())
    })?;
    let mut leaves = Vec::with_capacity(array.len());
    for (index, value) in array.iter().enumerate() {
        leaves.push(
            block_to_leaf(value).map_err(|error| {
                AppError::Parse(format!("Loom folder child row {index}: {error}"))
            })?,
        );
    }
    Ok(leaves)
}

/// Fetch every folder-member page without silently truncating large folders. Duplicate ids across
/// pages or a folder beyond the explicit safety ceiling fail closed as a typed pane error.
async fn fetch_all_folder_leaves(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<LeafBlock>, AppError> {
    let mut all = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut offset = 0u32;
    loop {
        let query = vec![
            ("limit".to_owned(), FOLDER_CHILD_PAGE_SIZE.to_string()),
            ("offset".to_owned(), offset.to_string()),
        ];
        let page = fetch_folder_leaves(client, account.clone(), url, &query).await?;
        let page_len = page.len();
        for leaf in page {
            if !seen.insert(leaf.block_id.clone()) {
                return Err(AppError::Parse(format!(
                    "Loom folder pagination repeated block_id {}",
                    leaf.block_id
                )));
            }
            all.push(leaf);
        }
        if page_len < FOLDER_CHILD_PAGE_SIZE as usize {
            return Ok(all);
        }
        if all.len() >= MAX_FOLDER_CHILDREN {
            return Err(AppError::Parse(format!(
                "Loom folder contains at least {MAX_FOLDER_CHILDREN} blocks; refusing an unbounded UI load"
            )));
        }
        offset = offset
            .checked_add(FOLDER_CHILD_PAGE_SIZE)
            .ok_or_else(|| AppError::Parse("Loom folder pagination offset overflow".to_owned()))?;
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-023 Loom TAG-HUB transport (REUSE — extends the MT-021/022 Loom read surface).
//
// VERIFIED READ-ONLY against `src/backend/handshake_core/src/{api,storage}/loom.rs` (the running
// backend), NOT taken from the MT-023 contract body. The generic `views/all?content_type=tag_hub` and
// `views/all?tag_ids={id}` filters exist, but the dedicated tag authority for this surface is the
// stronger MT-182 tag-hub API (tags as first-class blocks):
//   - GET  /workspaces/:ws/loom/tags                       -> Vec<LoomBlock> (every `tag_hub` block; the
//     flat list the panel renders. Because this route ALREADY returns only tag hubs, RISK-5's
//     client-side content_type fallback is unnecessary — there is no `content_type` filter to fall back
//     from). Supports `limit`/`offset` (default 100, capped 500).
//   - GET  /workspaces/:ws/loom/tags/:tag_block_id         -> LoomTagHub { block, sub_tags,
//     tagged_blocks, backlink_count } (the exact hub page/count source: title from block.title, members
//     from tagged_blocks).
//   - GET  /workspaces/:ws/loom/tags/:tag_block_id/blocks  -> Vec<LoomBlock> (members; supports
//     `include_subtags`/`limit`/`offset`; default 100, capped 500). Direct route/live proof source, not
//     the exact list badge count source.
//   - POST /workspaces/:ws/loom/edges  body { source_block_id, target_block_id, edge_type:"tag",
//     created_by:"user" } -> LoomEdge (tag a block with a hub). The backend HARD-rejects a non-tag_hub
//     target with HSK-400-LOOM-TAG-TARGET-MUST-BE-TAG_HUB, so the hub is ALWAYS the edge TARGET and the
//     tagged block the SOURCE (verified `create_loom_edge`). `created_by` is the verified
//     `LoomEdgeCreatedBy` enum ("user"/"ai"); "user" is the operator-initiated tag.
//
// Follows the MT-020/021/022 off-thread shape exactly: spawn on the app's tokio runtime, deliver the
// parsed result into an `Arc<Mutex<Option<Result<..>>>>` the egui UI thread drains next frame (HBR-QUIET
// — the render thread is NEVER blocked on the network). Speaks `serde_json::Value` so it never depends
// on the handshake_core crate; the parsed shapes are the widget's own graph::tags_panel types.
//
// AC6 / RISK-2 / MC-2 (the no-fixed-sleep correction): `tag_block` spawns the POST and delivers the
// outcome into a `TagEdgeReceiptCell`; the HOST awaits THAT delivery and only THEN re-queries the hub
// detail/members. There is NO 100ms sleep — the re-query is gated on the edge-create RESPONSE.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

use crate::graph::tags_panel::{AddTagCandidate, HubMember, TagEntry};

/// The externally-meaningful result of a tag-list fetch: the flat [`TagEntry`] list the
/// [`crate::graph::tags_panel::LoomTagsPanel`] renders. `Ok` carries the entries (possibly empty -> the
/// "No tags" empty state, AC8); `Err(msg)` a failure the panel surfaces as an error banner + Retry. The
/// leading workspace id and request sequence let the host discard stale async deliveries after a project
/// switch or retry.
pub type TagListDelivery = (String, u64, u64, Result<Vec<TagEntry>, String>);
pub type TagListCell = Arc<Mutex<VecDeque<TagListDelivery>>>;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum TagNameResolution {
    /// With braces, because serde lets unknown fields of a unit variant through.
    Missing {},
    Resolved { block_id: String },
    Ambiguous { block_ids: Vec<String> },
}

pub struct TagNameResolutionDelivery {
    pub workspace_id: String,
    pub workspace_epoch: u64,
    pub canonical_name: String,
    pub sequence: u64,
    pub account: AccountContext,
    pub result: Result<TagNameResolution, String>,
}

pub type TagNameResolutionCell = Arc<Mutex<VecDeque<TagNameResolutionDelivery>>>;

fn parse_tag_name_resolution(value: serde_json::Value) -> Result<TagNameResolution, AppError> {
    let result: TagNameResolution = serde_json::from_value(value)
        .map_err(|error| AppError::Parse(error.to_string()))?;
    let valid = match &result {
        TagNameResolution::Missing {} => true,
        TagNameResolution::Resolved { block_id } => !block_id.is_empty(),
        TagNameResolution::Ambiguous { block_ids } => block_ids.len() >= 2
            && block_ids.iter().all(|id| !id.is_empty())
            && block_ids.windows(2).all(|pair| pair[0] < pair[1]),
    };
    if !valid {
        return Err(AppError::Parse("Invalid canonical tag-name resolution".to_owned()));
    }
    Ok(result)
}

/// The externally-meaningful result of a hub-detail fetch: `(title, members)` for the hub page. `Ok`
/// carries the resolved title + member list; `Err(msg)` a failure the hub page surfaces. The workspace +
/// hub id + request sequence tuple lets the host reject stale responses from an older hub/page request.
pub type TagHubDetailDelivery = (
    String,
    u64,
    String,
    u64,
    Result<(String, Vec<HubMember>), String>,
);
pub type TagHubDetailCell = Arc<Mutex<VecDeque<TagHubDetailDelivery>>>;

/// The externally-meaningful result of an add-tag candidate search: the candidate blocks to tag. `Ok`
/// carries the candidates (possibly empty); `Err(msg)` a failure (the popup shows nothing rather than
/// crashing). The workspace + query + request sequence tuple lets the host reject stale candidate lists.
pub type AddTagCandidatesDelivery = (
    String,
    u64,
    String,
    u64,
    Result<Vec<AddTagCandidate>, String>,
);
pub type AddTagCandidatesCell = Arc<Mutex<VecDeque<AddTagCandidatesDelivery>>>;

/// The externally-meaningful result of a tag-edge POST. The workspace + hub id + request sequence live in
/// the same FIFO delivery as the receipt, so a stale POST can never consume a newer side-slot context.
pub type TagEdgeReceiptDelivery = (String, u64, String, u64, Result<(), String>);
pub type TagEdgeReceiptCell = Arc<Mutex<VecDeque<TagEdgeReceiptDelivery>>>;

/// The backend caps tag-hub list pages at 500 rows. Fetching pages until the backend returns a short
/// page prevents the Tags pane from silently omitting hubs beyond the route's default first 100 rows.
const TAG_HUB_PAGE_SIZE: u32 = 500;
/// Explicit UI safety ceiling. Reaching it is a typed error, never a successful truncated list.
const MAX_TAG_HUBS: usize = 100_000;

/// REST client for the VERIFIED Loom tag-hub surface (MT-182 backend) the MT-023 tags panel binds: list
/// tag hubs, load a hub's detail + members, search for taggable blocks, and create a `tag` edge. Mirrors
/// the `LoomFolderClient` / `LoomGraphClient` shape exactly (off-thread + delivery cell). Speaks
/// `serde_json::Value` so it never depends on the handshake_core crate's types.
#[derive(Clone)]
pub struct LoomTagClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl LoomTagClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client().clone(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn tags_url(&self, workspace_id: &str) -> String {
        format!("{}/workspaces/{}/loom/tags", self.base_url, workspace_id)
    }

    fn tag_url(&self, workspace_id: &str, tag_block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/tags/{}",
            self.base_url, workspace_id, tag_block_id
        )
    }

    fn tag_blocks_url(&self, workspace_id: &str, tag_block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/tags/{}/blocks",
            self.base_url, workspace_id, tag_block_id
        )
    }

    fn edges_url(&self, workspace_id: &str) -> String {
        format!("{}/workspaces/{}/loom/edges", self.base_url, workspace_id)
    }

    fn search_url(&self, workspace_id: &str) -> String {
        format!("{}/workspaces/{}/loom/search", self.base_url, workspace_id)
    }

    /// Pure request builder for the first tag-list page: `GET /loom/tags?limit=500&offset=0`.
    /// Split out so a unit test asserts the EXACT verified URL without a live backend (the spawn path
    /// routes through this same builder, so the test proves the production request construction).
    pub fn list_tags_request(&self, workspace_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.tags_url(workspace_id),
            query: vec![
                ("limit".to_owned(), TAG_HUB_PAGE_SIZE.to_string()),
                ("offset".to_owned(), "0".to_owned()),
            ],
        }
    }

    pub fn resolve_tag_name_request(
        &self,
        workspace_id: &str,
        canonical_name: &str,
    ) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/resolve-name", self.tags_url(workspace_id)),
            query: vec![("canonical_name".to_owned(), canonical_name.to_owned())],
        }
    }

    pub fn resolve_tag_name_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        canonical_name: &str,
        sequence: u64,
        cell: TagNameResolutionCell,
    ) {
        let spec = self.resolve_tag_name_request(workspace_id, canonical_name);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        let canonical_name = canonical_name.to_owned();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &spec.query)
                .await
                .and_then(parse_tag_name_resolution)
                .map_err(|error| error.to_string());
            if let Ok(mut deliveries) = cell.lock() {
                deliveries.push_back(TagNameResolutionDelivery {
                    workspace_id,
                    workspace_epoch,
                    canonical_name,
                    sequence,
                    account,
                    result,
                });
            }
        });
    }

    /// Pure request builder for the hub-detail fetch: `GET /loom/tags/{id}`.
    pub fn tag_detail_request(&self, workspace_id: &str, tag_block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.tag_url(workspace_id, tag_block_id),
            query: vec![],
        }
    }

    /// Pure request builder for the member-list fetch: `GET /loom/tags/{id}/blocks?limit=100`.
    pub fn list_members_request(&self, workspace_id: &str, tag_block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.tag_blocks_url(workspace_id, tag_block_id),
            query: vec![("limit".to_owned(), "100".to_owned())],
        }
    }

    /// Pure request builder for the add-tag candidate search: `GET /loom/search?q={q}&limit=20`. The
    /// verified workspace search route returns blocks matching `q` (the candidate blocks to tag).
    pub fn search_blocks_request(&self, workspace_id: &str, q: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.search_url(workspace_id),
            query: vec![
                ("q".to_owned(), q.to_owned()),
                ("limit".to_owned(), "20".to_owned()),
            ],
        }
    }

    /// Pure request builder for the tag-edge create: `POST /loom/edges` with the verified
    /// `CreateLoomEdgeRequest` body. The tagged block is the edge SOURCE; the hub is the TARGET (the
    /// backend rejects a non-tag_hub target). `created_by:"user"` is the operator-initiated tag (AC6).
    pub fn tag_block_request(
        &self,
        workspace_id: &str,
        source_block_id: &str,
        hub_block_id: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: self.edges_url(workspace_id),
            body: Some(serde_json::json!({
                "source_block_id": source_block_id,
                "target_block_id": hub_block_id,
                "edge_type": "tag",
                "created_by": "user",
            })),
        }
    }

    pub(crate) async fn completion_tags(&self, workspace_id: &str) -> Result<Vec<TagEntry>, AppError> {
        fetch_all_tag_entries(&self.client, self.authenticated_context.clone(),
            &self.tags_url(workspace_id)).await
    }

    /// Fetch the workspace's tag-hub list off the UI thread, delivering the parsed entries into `cell`
    /// (the initial AC1 load). The host sets `loading=true` before calling and clears it on delivery.
    pub fn fetch_tags(&self, workspace_id: &str, cell: TagListCell) {
        self.fetch_tags_with_identity(workspace_id, 0, 0, cell);
    }

    /// Sequence-attributed tag-list fetch for host-driven UI state. Older deliveries for the same
    /// workspace are dropped by the host when a retry or workspace rebound supersedes them.
    pub fn fetch_tags_with_sequence(&self, workspace_id: &str, sequence: u64, cell: TagListCell) {
        self.fetch_tags_with_identity(workspace_id, 0, sequence, cell);
    }

    /// Epoch + sequence attributed tag-list fetch. The epoch distinguishes A -> B -> A workspace
    /// generations even when an older A request resolves after the workspace returns to A.
    pub fn fetch_tags_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        sequence: u64,
        cell: TagListCell,
    ) {
        let spec = self.list_tags_request(workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_all_tag_entries(&client, account, &spec.url).await;
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Fetch one hub's detail (title + members) off the UI thread, delivering into `cell` (AC4). Parses
    /// the verified `LoomTagHub` shape: title from `block.title`, members from `tagged_blocks`.
    pub fn fetch_hub_detail(&self, workspace_id: &str, tag_block_id: &str, cell: TagHubDetailCell) {
        self.fetch_hub_detail_with_identity(workspace_id, 0, tag_block_id, 0, cell);
    }

    /// Sequence-attributed hub-detail fetch for host-driven UI state. The host tracks the latest
    /// sequence per `(workspace, hub)` so an older retry/open/count refresh cannot overwrite newer state.
    pub fn fetch_hub_detail_with_sequence(
        &self,
        workspace_id: &str,
        tag_block_id: &str,
        sequence: u64,
        cell: TagHubDetailCell,
    ) {
        self.fetch_hub_detail_with_identity(workspace_id, 0, tag_block_id, sequence, cell);
    }

    pub fn fetch_hub_detail_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        tag_block_id: &str,
        sequence: u64,
        cell: TagHubDetailCell,
    ) {
        let spec = self.tag_detail_request(workspace_id, tag_block_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_hub = tag_block_id.to_owned();
        let fallback_id = tag_block_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_tag_hub_detail(&client, account, &spec.url, &fallback_id).await;
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    delivered_hub,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Fetch a hub's members off the UI thread, delivering into `cell`. Used by live route proofs; the
    /// host uses `fetch_hub_detail_with_sequence` for list badge backfill because this route is capped.
    pub fn fetch_members(&self, workspace_id: &str, tag_block_id: &str, cell: TagHubDetailCell) {
        self.fetch_members_with_identity(workspace_id, 0, tag_block_id, 0, cell);
    }

    /// Sequence-attributed member-list fetch. This route is intentionally not used for exact list badge
    /// counts because the backend caps it; it remains useful for direct route verification.
    pub fn fetch_members_with_sequence(
        &self,
        workspace_id: &str,
        tag_block_id: &str,
        sequence: u64,
        cell: TagHubDetailCell,
    ) {
        self.fetch_members_with_identity(workspace_id, 0, tag_block_id, sequence, cell);
    }

    pub fn fetch_members_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        tag_block_id: &str,
        sequence: u64,
        cell: TagHubDetailCell,
    ) {
        let spec = self.list_members_request(workspace_id, tag_block_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_hub = tag_block_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_tag_members(&client, account, &spec.url, &spec.query).await;
            if let Ok(mut slot) = cell.lock() {
                // The member-list route carries no hub title; deliver an empty title so the host keeps
                // its existing title and replaces only the members.
                slot.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    delivered_hub,
                    sequence,
                    result
                        .map(|m| (String::new(), m))
                        .map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Search for candidate blocks to tag off the UI thread, delivering into `cell` (the add-tag popup).
    pub fn search_blocks(&self, workspace_id: &str, q: &str, cell: AddTagCandidatesCell) {
        self.search_blocks_with_identity(workspace_id, 0, q, 0, cell);
    }

    /// Sequence-attributed candidate search for host-driven UI state.
    pub fn search_blocks_with_sequence(
        &self,
        workspace_id: &str,
        q: &str,
        sequence: u64,
        cell: AddTagCandidatesCell,
    ) {
        self.search_blocks_with_identity(workspace_id, 0, q, sequence, cell);
    }

    pub fn search_blocks_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        q: &str,
        sequence: u64,
        cell: AddTagCandidatesCell,
    ) {
        let spec = self.search_blocks_request(workspace_id, q);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_query = q.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_add_tag_candidates(&client, account, &spec.url, &spec.query).await;
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    delivered_query,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Create a `tag` edge (tag `source_block_id` with the hub `hub_block_id`) off the UI thread,
    /// delivering the outcome into `cell` (AC6). The body is the verified `CreateLoomEdgeRequest`. The
    /// HOST awaits this delivery and only THEN re-queries the members (no fixed sleep — RISK-2/MC-2).
    pub fn tag_block(
        &self,
        workspace_id: &str,
        source_block_id: &str,
        hub_block_id: &str,
        cell: TagEdgeReceiptCell,
    ) {
        self.tag_block_with_identity(workspace_id, 0, source_block_id, hub_block_id, 0, cell);
    }

    /// Sequence-attributed tag-edge POST for host-driven UI state. The host suppresses stale error
    /// banners when a newer add-tag attempt for the same hub has superseded this request.
    pub fn tag_block_with_sequence(
        &self,
        workspace_id: &str,
        source_block_id: &str,
        hub_block_id: &str,
        sequence: u64,
        cell: TagEdgeReceiptCell,
    ) {
        self.tag_block_with_identity(
            workspace_id,
            0,
            source_block_id,
            hub_block_id,
            sequence,
            cell,
        );
    }

    pub fn tag_block_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        source_block_id: &str,
        hub_block_id: &str,
        sequence: u64,
        cell: TagEdgeReceiptCell,
    ) {
        let spec = self.tag_block_request(workspace_id, source_block_id, hub_block_id);
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_hub = hub_block_id.to_owned();
        self.runtime.spawn(async move {
            let result = post_expect_success(&client, account, &spec.url, &body).await;
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    delivered_hub,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }
}

/// Parse one verified `tag_hub` `LoomBlock` JSON object into a [`TagEntry`]. The canonical LoomBlock
/// shape is validated by the same parser the folder surface uses. A successful malformed row fails the
/// complete list instead of being dropped or converted into a fabricated fallback row.
fn block_to_tag_entry(block: &serde_json::Value) -> Result<TagEntry, AppError> {
    let leaf = block_to_leaf(block)?;
    if leaf.content_type != "tag_hub" {
        return Err(AppError::Parse(format!(
            "tag list row {} has content_type {}, expected tag_hub",
            leaf.block_id, leaf.content_type
        )));
    }
    let member_count = tag_member_count_hint(block)?;
    Ok(TagEntry::new(leaf.block_id, leaf.title, member_count))
}

fn count_value_to_u32(value: &serde_json::Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| value.as_i64().and_then(|n| u32::try_from(n).ok()))
}

fn optional_count_field(block: &serde_json::Value, key: &str) -> Result<Option<u32>, AppError> {
    let value = block
        .get("derived")
        .and_then(|derived| derived.get(key))
        .or_else(|| block.get(key));
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => count_value_to_u32(value).map(Some).ok_or_else(|| {
            AppError::Parse(format!("{key} must be an unsigned 32-bit integer or null"))
        }),
    }
}

fn tag_member_count_hint(block: &serde_json::Value) -> Result<Option<u32>, AppError> {
    if let Some(count) = optional_count_field(block, "member_count")? {
        return Ok(Some(count));
    }
    match block.get("tagged_blocks") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_array()
            .ok_or_else(|| AppError::Parse("tagged_blocks must be an array or null".to_owned()))
            .and_then(|blocks| {
                u32::try_from(blocks.len())
                    .map(Some)
                    .map_err(|_| AppError::Parse("tagged_blocks length exceeds u32".to_owned()))
            }),
    }
}

/// Parse one verified `LoomBlock` JSON object into a hub-page [`HubMember`]. Mirrors the folder-tree
/// `block_to_leaf` field reads so the surfaces agree on the verified block shape.
fn block_to_hub_member(block: &serde_json::Value) -> Result<HubMember, AppError> {
    let leaf = block_to_leaf(block)?;
    Ok(HubMember::new(leaf.block_id, leaf.title, leaf.content_type))
}

/// `GET {url}` and parse the verified `Vec<LoomBlock>` (tag hubs) into [`TagEntry`]s. An empty array
/// yields an empty list (the "No tags" empty state, AC8), never an error. A non-success status / parse
/// failure is an [`AppError`] (the error banner).
async fn fetch_tag_entries_page(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<Vec<TagEntry>, AppError> {
    let value = get_json(client, account, url, query).await?;
    parse_tag_entries_page(&value)
}

fn parse_tag_entries_page(value: &serde_json::Value) -> Result<Vec<TagEntry>, AppError> {
    let rows = value
        .as_array()
        .ok_or_else(|| AppError::Parse("Loom tag list response must be an array".to_owned()))?;
    let mut entries = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        entries.push(
            block_to_tag_entry(row)
                .map_err(|error| AppError::Parse(format!("Loom tag list row {index}: {error}")))?,
        );
    }
    Ok(entries)
}

/// Fetch every `/loom/tags` page. Duplicate ids, malformed pages, offset overflow, or reaching the
/// explicit safety ceiling fail closed rather than yielding a partial successful list.
async fn fetch_all_tag_entries(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<TagEntry>, AppError> {
    let mut all = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut offset = 0u32;
    loop {
        let query = vec![
            ("limit".to_owned(), TAG_HUB_PAGE_SIZE.to_string()),
            ("offset".to_owned(), offset.to_string()),
        ];
        let page = fetch_tag_entries_page(client, account.clone(), url, &query).await?;
        let page_len = page.len();
        for entry in page {
            if !seen.insert(entry.block_id.clone()) {
                return Err(AppError::Parse(format!(
                    "Loom tag pagination repeated block_id {}",
                    entry.block_id
                )));
            }
            all.push(entry);
        }
        if page_len < TAG_HUB_PAGE_SIZE as usize {
            return Ok(all);
        }
        if all.len() >= MAX_TAG_HUBS {
            return Err(AppError::Parse(format!(
                "workspace contains at least {MAX_TAG_HUBS} tag hubs; refusing an unbounded UI load"
            )));
        }
        offset = offset
            .checked_add(TAG_HUB_PAGE_SIZE)
            .ok_or_else(|| AppError::Parse("Loom tag pagination offset overflow".to_owned()))?;
    }
}

/// `GET {url}` and parse the verified `LoomTagHub` `{ block, tagged_blocks, .. }` into `(title,
/// members)`. The hub title is `block.title` (falling back to the block id); the members are the
/// `tagged_blocks` array. A non-success status / parse failure is an [`AppError`].
async fn fetch_tag_hub_detail(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    expected_id: &str,
) -> Result<(String, Vec<HubMember>), AppError> {
    let v = get_json(client, account, url, &[]).await?;
    parse_tag_hub_detail(&v, expected_id)
}

fn parse_tag_hub_detail(
    v: &serde_json::Value,
    expected_id: &str,
) -> Result<(String, Vec<HubMember>), AppError> {
    let block = v
        .get("block")
        .ok_or_else(|| AppError::Parse("LoomTagHub.block is missing".to_owned()))?;
    let hub = block_to_leaf(block)
        .map_err(|error| AppError::Parse(format!("LoomTagHub.block: {error}")))?;
    if hub.block_id != expected_id {
        return Err(AppError::Parse(format!(
            "LoomTagHub.block.block_id {} does not match requested hub {expected_id}",
            hub.block_id
        )));
    }
    if hub.content_type != "tag_hub" {
        return Err(AppError::Parse(format!(
            "LoomTagHub.block.content_type must be tag_hub, got {}",
            hub.content_type
        )));
    }
    let sub_tags = v
        .get("sub_tags")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| AppError::Parse("LoomTagHub.sub_tags must be an array".to_owned()))?;
    for (index, sub_tag) in sub_tags.iter().enumerate() {
        let parsed = block_to_leaf(sub_tag)
            .map_err(|error| AppError::Parse(format!("LoomTagHub.sub_tags[{index}]: {error}")))?;
        if parsed.content_type != "tag_hub" {
            return Err(AppError::Parse(format!(
                "LoomTagHub.sub_tags[{index}].content_type must be tag_hub"
            )));
        }
    }
    if v.get("backlink_count")
        .and_then(serde_json::Value::as_i64)
        .filter(|count| *count >= 0)
        .is_none()
    {
        return Err(AppError::Parse(
            "LoomTagHub.backlink_count must be a non-negative integer".to_owned(),
        ));
    }
    let member_rows = v
        .get("tagged_blocks")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| AppError::Parse("LoomTagHub.tagged_blocks must be an array".to_owned()))?;
    let mut members = Vec::with_capacity(member_rows.len());
    for (index, member) in member_rows.iter().enumerate() {
        members.push(block_to_hub_member(member).map_err(|error| {
            AppError::Parse(format!("LoomTagHub.tagged_blocks[{index}]: {error}"))
        })?);
    }
    Ok((hub.title, members))
}

/// `GET {url}?{query}` and parse the verified `Vec<LoomBlock>` (a hub's members) into [`HubMember`]s. An
/// empty array yields an empty member list, never an error.
async fn fetch_tag_members(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<Vec<HubMember>, AppError> {
    let v = get_json(client, account, url, query).await?;
    parse_tag_members(&v)
}

fn parse_tag_members(v: &serde_json::Value) -> Result<Vec<HubMember>, AppError> {
    let rows = v
        .as_array()
        .ok_or_else(|| AppError::Parse("Loom tag member response must be an array".to_owned()))?;
    let mut members = Vec::with_capacity(rows.len());
    for (index, member) in rows.iter().enumerate() {
        members.push(
            block_to_hub_member(member).map_err(|error| {
                AppError::Parse(format!("Loom tag member row {index}: {error}"))
            })?,
        );
    }
    Ok(members)
}

/// Pure parser: turn a verified `/loom/search` JSON response into add-tag [`AddTagCandidate`]s. Split out
/// (pure over `serde_json::Value`, no I/O) so the VERIFIED response shape is unit-testable without a live
/// backend — the gap that hid the wrong-shape bug (the only candidate-producing widget test injected
/// candidates directly, never exercising this parse).
///
/// VERIFIED shape (`api::loom::search_loom_blocks` -> `Json<Vec<LoomBlockSearchResult>>`, and
/// `storage::loom::LoomBlockSearchResult { block: LoomBlock, score: f64 }` — NO `#[serde(flatten)]`): each
/// array entry is `{ "block": { "block_id", "title", .. }, "score": f64 }`, so `block_id`/`title` live
/// UNDER the `block` key, NOT at the entry's top level. Parsing is deliberately fail-closed: only the
/// verified bare array of `{block:{block_id,title},score}` rows is accepted, and one malformed row rejects
/// the entire payload. An empty verified array is valid.
fn parse_add_tag_candidates(v: &serde_json::Value) -> Result<Vec<AddTagCandidate>, AppError> {
    let rows = v.as_array().ok_or_else(|| {
        AppError::Parse("Loom add-tag search response must be a bare array".to_owned())
    })?;
    rows.iter()
        .enumerate()
        .map(|(index, entry)| {
            let block = entry
                .get("block")
                .and_then(serde_json::Value::as_object)
                .ok_or_else(|| {
                    AppError::Parse(format!("Loom add-tag row {index}.block must be an object"))
                })?;
            let block_id = block
                .get("block_id")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    AppError::Parse(format!(
                        "Loom add-tag row {index}.block.block_id must be a nonblank string"
                    ))
                })?;
            let title = block
                .get("title")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    AppError::Parse(format!(
                        "Loom add-tag row {index}.block.title must be a string"
                    ))
                })?;
            entry
                .get("score")
                .and_then(serde_json::Value::as_f64)
                .ok_or_else(|| {
                    AppError::Parse(format!("Loom add-tag row {index}.score must be a number"))
                })?;
            Ok(AddTagCandidate::new(block_id, title))
        })
        .collect()
}

/// `GET {url}?{query}` against the verified workspace search route and parse the result blocks into
/// add-tag [`AddTagCandidate`]s via [`parse_add_tag_candidates`]. An empty result yields no candidates,
/// never an error.
async fn fetch_add_tag_candidates(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<Vec<AddTagCandidate>, AppError> {
    let v = get_json(client, account, url, query).await?;
    parse_add_tag_candidates(&v)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-024 Loom SIDEBAR transport (REUSE — extends the MT-021/022/023 Loom read surface).
//
// The native pins/favorites/backlinks/unlinked sidebar (`graph::sidebar_panel::LoomSidebarPanel`) binds
// the EXISTING handshake_core Loom read + mutation APIs through THIS client (NO Tauri — the same HTTP
// client every MT-008/014/021/022/023 surface uses). Every endpoint + body was VERIFIED READ-ONLY
// against `src/backend/handshake_core/src/{api,storage}/loom.rs` (the running backend), NOT taken from
// the MT-024 contract body (the MT-022/023 "verify, don't trust the contract" lesson):
//
//   - PINS:      `GET /workspaces/:ws/loom/views/pins?limit=100`      -> `LoomViewResponse::Pins
//     { blocks }`. `parse_view_type` accepts `pins` (CONFIRMED real this time, unlike the MT-022/023
//     stale view types). The count is `blocks.len()`; there is NO `total` field.
//   - FAVORITES: `GET /workspaces/:ws/loom/views/favorites?limit=100` -> `LoomViewResponse::Favorites
//     { blocks }` (`parse_view_type` accepts `favorites`).
//   - BACKLINKS (contract correction, disclosed): the contract named `graph-search?mention_ids={id}`.
//     That param IS real, but the DEDICATED `GET /workspaces/:ws/loom/blocks/:id/backlinks` ->
//     `Vec<LoomBacklink>` (MT-178 `get_backlinks_with_context`) is the field-correct surface: each
//     backlink carries the incoming `edge` (with `edge_type`) + the `source_block`. That is exactly the
//     AC4 "source block title + edge_type label", so this client binds THAT route (verified), not a
//     synthesized graph-search star.
//   - UNLINKED (contract correction, disclosed): the contract named `GET /loom/views/unlinked` (a
//     WORKSPACE unlinked view). For the *per-active-block* Unlinked section the correct verified surface
//     is the DEDICATED `GET /workspaces/:ws/loom/blocks/:id/unlinked-mentions` ->
//     `Vec<LoomUnlinkedMention>` (MT-178 `scan_loom_block_unlinked_mentions`): blocks whose text mentions
//     the active block's title with NO edge — exactly the AC5 semantics. The workspace `/views/unlinked`
//     is NOT scoped to the active block, so it would be the wrong list.
//   - REMOVE PIN: `POST /workspaces/:ws/loom/blocks/:id/remove-pin` atomically clears `pin_order`,
//     unpins the block, and returns the exact block + EventLedger receipt committed by that one
//     SurrealDB transaction. The client never reconstructs identity from a later aggregate scan.
//   - REMOVE FAVORITE: `PATCH /workspaces/:ws/loom/blocks/:id` body `{ "favorite": false }`.
//
// All follow the MT-020/021/023 off-thread shape: spawn on the app's tokio runtime, deliver the parsed
// result into an identity-stamped FIFO the egui UI thread drains next frame (HBR-QUIET — the render
// thread is NEVER blocked on the network). A FIFO completion carries workspace epoch, operation target,
// and sequence in the same value, so reordering cannot overwrite or misattribute another request. Speaks
// `serde_json::Value` so it never depends on the
// `handshake_core` crate's types; the parsed shapes are the widget's own
// `graph::sidebar_panel::{SidebarBlock, BacklinkRow, UnlinkedRow}` (field-correct reuse of the verified
// backend shapes).
// ═════════════════════════════════════════════════════════════════════════════════════════════════

use crate::graph::sidebar_panel::{BacklinkRow, SectionKind, SidebarBlock, UnlinkedRow};

/// The externally-meaningful result of a Pins/Favorites fetch: the [`SidebarBlock`] list the
/// [`crate::graph::sidebar_panel::LoomSidebarPanel`] renders. `Ok` carries the blocks (possibly empty ->
/// the section empty state); `Err(msg)` a failure the section surfaces as an inline banner + Retry (AC9).
pub type SidebarBlockListDelivery = (String, u64, u64, Result<Vec<SidebarBlock>, String>);
pub type SidebarBlockListCell = Arc<Mutex<VecDeque<SidebarBlockListDelivery>>>;

/// The externally-meaningful result of a backlinks fetch: the [`BacklinkRow`] list (source block + edge
/// type). Stamped with the generation the host bumped on dispatch so a stale delivery is dropped (RISK-2).
pub type SidebarBacklinksDelivery = (
    String,
    u64,
    String,
    u64,
    u64,
    Result<Vec<BacklinkRow>, String>,
);
pub type SidebarBacklinksCell = Arc<Mutex<VecDeque<SidebarBacklinksDelivery>>>;

/// The externally-meaningful result of an unlinked-mentions fetch: the [`UnlinkedRow`] list. Stamped with
/// the dispatch generation so a stale delivery is dropped (RISK-2).
pub type SidebarUnlinkedDelivery = (
    String,
    u64,
    String,
    u64,
    u64,
    Result<Vec<UnlinkedRow>, String>,
);
pub type SidebarUnlinkedCell = Arc<Mutex<VecDeque<SidebarUnlinkedDelivery>>>;

/// WP-KERNEL-012 MT-024 FAIL_V4: the SINGLE authoritative operation receipt for a sidebar bookmark
/// mutation.
///
/// `validation_v4` failed MT-024 because the proof "cannot distinguish a successful persisted removal
/// from a failed request, stale refresh, or target disappearance". This receipt is the authoritative
/// answer: it is built from the mutation route's own response body (never from UI state, never from a
/// row disappearing) and correlated to the durable EventLedger row the backend appended in the SAME
/// SurrealDB transaction as the write.
///
/// Fields required by the FAIL_V4 remediation plan:
/// - workspace ID + block ID: `workspace_id` / `block_id` (echoed by the backend, not by the caller).
/// - mutation/revision ID: `mutation_revision` — the block's post-write `updated_at` authority
///   timestamp, which is the same token `LoomBlockUpdate::expected_updated_at` uses for optimistic
///   concurrency, i.e. the real revision identity of this mutation.
/// - backend outcome: `outcome` + `http_status` (+ `failure` on the failing path).
/// - EventLedger correlation: `event_ledger_event_id` / `event_ledger_event_sequence` /
///   `event_ledger_operation` / `event_ledger_recorded_at`. Pin removal receives this exact identity
///   from the mutation response; other mutations may use an authoritative readback.
/// - final persisted pin-order revision: `persisted_pin_order` (`None` == cleared) plus
///   `pin_order_cleared`, both read from the authoritative post-write block.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SidebarMutationReceipt {
    pub schema_id: String,
    pub operation: String,
    pub workspace_id: String,
    pub block_id: String,
    /// `persisted` when the backend committed the mutation, `failed` otherwise. Never inferred.
    pub outcome: String,
    pub http_status: Option<u16>,
    pub mutation_revision: Option<String>,
    pub persisted_pinned: Option<bool>,
    pub persisted_favorite: Option<bool>,
    pub persisted_pin_order: Option<i64>,
    pub pin_order_cleared: Option<bool>,
    pub event_ledger_event_id: Option<String>,
    pub event_ledger_event_sequence: Option<i64>,
    pub event_ledger_operation: Option<String>,
    pub event_ledger_recorded_at: Option<String>,
    /// `resolved` | `absent` | `unavailable: {error}` | `not_attempted`.
    pub event_ledger_lookup: String,
    pub failure: Option<String>,
}

impl SidebarMutationReceipt {
    pub const SCHEMA_ID: &'static str = "hsk.wp_kernel_012.mt_024.sidebar_mutation_receipt@1";
    pub const OPERATION_REMOVE_PIN: &'static str = "sidebar.remove-pin";
    pub const OPERATION_REMOVE_FAVORITE: &'static str = "sidebar.remove-favorite";
    pub const OUTCOME_PERSISTED: &'static str = "persisted";
    pub const OUTCOME_FAILED: &'static str = "failed";

    fn new(operation: &str, workspace_id: &str, block_id: &str) -> Self {
        Self {
            schema_id: Self::SCHEMA_ID.to_owned(),
            operation: operation.to_owned(),
            workspace_id: workspace_id.to_owned(),
            block_id: block_id.to_owned(),
            outcome: Self::OUTCOME_FAILED.to_owned(),
            http_status: None,
            mutation_revision: None,
            persisted_pinned: None,
            persisted_favorite: None,
            persisted_pin_order: None,
            pin_order_cleared: None,
            event_ledger_event_id: None,
            event_ledger_event_sequence: None,
            event_ledger_operation: None,
            event_ledger_recorded_at: None,
            event_ledger_lookup: "not_attempted".to_owned(),
            failure: None,
        }
    }

    /// True only when the backend itself reported a committed removal AND the authoritative
    /// post-write block no longer carries the pin. A vanished UI row can never produce this.
    pub fn persisted_pin_removed(&self) -> bool {
        self.outcome == Self::OUTCOME_PERSISTED
            && self.persisted_pinned == Some(false)
            && self.pin_order_cleared == Some(true)
    }
}

/// A terminal sidebar mutation failure: the typed message the section surfaces PLUS the same
/// authoritative receipt shape, so the failing path is equally provable (never a bare string).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarMutationFailure {
    pub message: String,
    pub receipt: Box<SidebarMutationReceipt>,
}

/// The terminal result of one sidebar mutation. Both arms carry the authoritative receipt.
pub type SidebarActionResult = Result<SidebarMutationReceipt, SidebarMutationFailure>;

/// FIFO mutation result. Identity travels with the completion so a slow older action can never consume
/// a newer side-slot and emit/remove the wrong bookmark after workspace or operation reordering.
pub type SidebarActionDelivery = (String, u64, SectionKind, String, u64, SidebarActionResult);
pub type SidebarActionCell = Arc<Mutex<VecDeque<SidebarActionDelivery>>>;

/// REST client for the VERIFIED Loom sidebar surfaces the MT-024 sidebar panel binds: pins/favorites
/// view lists, per-block backlinks + unlinked-mentions, atomic pin removal, and favorite removal.
/// Mirrors the `LoomTagClient` / `LoomFolderClient` / `LoomGraphClient` shape exactly.
#[derive(Clone)]
pub struct LoomSidebarClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl LoomSidebarClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn view_url(&self, workspace_id: &str, view_type: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/views/{}",
            self.base_url, workspace_id, view_type
        )
    }

    fn block_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}",
            self.base_url, workspace_id, block_id
        )
    }

    /// WP-KERNEL-012 MT-024 FAIL_V2: the single atomic pin-removal endpoint.
    fn remove_pin_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}/remove-pin",
            self.base_url, workspace_id, block_id
        )
    }

    /// WP-KERNEL-012 MT-024 FAIL_V4: the read-only EventLedger correlation surface
    /// (`GET /kernel/events/aggregates/loom_block/{block_id}` -> `Vec<KernelEvent>`). The Loom block
    /// mutation events are appended with `aggregate("loom_block", block_id)` in the same SurrealDB
    /// transaction as the write, so this is the durable authority the operation receipt cites. Read
    /// only; no backend change.
    fn block_event_ledger_url(&self, block_id: &str) -> String {
        format!(
            "{}/kernel/events/aggregates/loom_block/{}",
            self.base_url, block_id
        )
    }

    fn backlinks_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}/backlinks",
            self.base_url, workspace_id, block_id
        )
    }

    fn unlinked_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}/unlinked-mentions",
            self.base_url, workspace_id, block_id
        )
    }

    /// Pure request builder for the Pins fetch: `GET /loom/views/pins?limit=100`. Split out so a unit
    /// test asserts the EXACT verified URL + query without a live backend (the spawn path routes through
    /// this same builder, so the test proves the production request construction).
    pub fn pins_request(&self, workspace_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.view_url(workspace_id, "pins"),
            query: vec![("limit".to_owned(), "100".to_owned())],
        }
    }

    /// Pure request builder for the Favorites fetch: `GET /loom/views/favorites?limit=100`.
    pub fn favorites_request(&self, workspace_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.view_url(workspace_id, "favorites"),
            query: vec![("limit".to_owned(), "100".to_owned())],
        }
    }

    /// Pure request builder for the MT-024 FAIL_V4 EventLedger correlation read.
    pub fn block_event_ledger_request(&self, block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.block_event_ledger_url(block_id),
            query: vec![],
        }
    }

    /// Pure request builder for the per-block Backlinks fetch: `GET /loom/blocks/{id}/backlinks` (the
    /// verified dedicated MT-178 route — see the module comment for the contract correction).
    pub fn backlinks_request(&self, workspace_id: &str, block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.backlinks_url(workspace_id, block_id),
            query: vec![],
        }
    }

    /// Pure request builder for the per-block Unlinked-mentions fetch: `GET
    /// /loom/blocks/{id}/unlinked-mentions` (the verified dedicated MT-178 route).
    pub fn unlinked_request(&self, workspace_id: &str, block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.unlinked_url(workspace_id, block_id),
            query: vec![],
        }
    }

    /// WP-KERNEL-012 MT-024 FAIL_V2: pure request builder for the SINGLE ATOMIC
    /// pin removal. `POST /loom/blocks/{id}/remove-pin` clears pin_order AND
    /// unpins the block in one server transaction alongside the durable
    /// EventLedger receipt, so the running app can never leave the partial
    /// `pin_order cleared but still pinned` state the old two-call flow risked.
    pub fn remove_pin_request(&self, workspace_id: &str, block_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: self.remove_pin_url(workspace_id, block_id),
            body: None,
        }
    }

    /// Pure request builder for the un-favorite PATCH: `PATCH /loom/blocks/{id}` body
    /// `{ "favorite": false }` (AC3).
    pub fn unfavorite_request(&self, workspace_id: &str, block_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.block_url(workspace_id, block_id),
            body: Some(serde_json::json!({ "favorite": false })),
        }
    }

    /// Fetch the Pins list off the UI thread, delivering the parsed blocks into `cell` (AC1). The host
    /// sets the section loading flag before calling and clears it on delivery.
    pub fn fetch_pins(&self, workspace_id: &str, cell: SidebarBlockListCell) {
        self.fetch_pins_with_identity(workspace_id, 0, 0, cell);
    }

    pub fn fetch_pins_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        sequence: u64,
        cell: SidebarBlockListCell,
    ) {
        let spec = self.pins_request(workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_view_blocks(&client, account, &spec.url, &spec.query).await;
            if let Ok(mut queue) = cell.lock() {
                queue.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Fetch the Favorites list off the UI thread, delivering into `cell` (AC3 load).
    pub fn fetch_favorites(&self, workspace_id: &str, cell: SidebarBlockListCell) {
        self.fetch_favorites_with_identity(workspace_id, 0, 0, cell);
    }

    pub fn fetch_favorites_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        sequence: u64,
        cell: SidebarBlockListCell,
    ) {
        let spec = self.favorites_request(workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_view_blocks(&client, account, &spec.url, &spec.query).await;
            if let Ok(mut queue) = cell.lock() {
                queue.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Fetch the active block's Backlinks off the UI thread, delivering `(generation, Ok/Err)` into
    /// `cell` (AC4). `generation` is the value the host bumped on dispatch; the host drops the delivery
    /// if its generation has since advanced (RISK-2 stale-response guard).
    pub fn fetch_backlinks(
        &self,
        workspace_id: &str,
        block_id: &str,
        generation: u64,
        cell: SidebarBacklinksCell,
    ) {
        self.fetch_backlinks_with_identity(workspace_id, 0, block_id, generation, 0, cell);
    }

    pub fn fetch_backlinks_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        block_id: &str,
        generation: u64,
        sequence: u64,
        cell: SidebarBacklinksCell,
    ) {
        let spec = self.backlinks_request(workspace_id, block_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_block = block_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_backlink_rows(&client, account, &spec.url).await;
            if let Ok(mut queue) = cell.lock() {
                queue.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    delivered_block,
                    generation,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Fetch the active block's Unlinked mentions off the UI thread, delivering `(generation, Ok/Err)`
    /// into `cell` (AC5). Generation-stamped for the same RISK-2 stale-drop guard.
    pub fn fetch_unlinked(
        &self,
        workspace_id: &str,
        block_id: &str,
        generation: u64,
        cell: SidebarUnlinkedCell,
    ) {
        self.fetch_unlinked_with_identity(workspace_id, 0, block_id, generation, 0, cell);
    }

    pub fn fetch_unlinked_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        block_id: &str,
        generation: u64,
        sequence: u64,
        cell: SidebarUnlinkedCell,
    ) {
        let spec = self.unlinked_request(workspace_id, block_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_block = block_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_unlinked_rows(&client, account, &spec.url).await;
            if let Ok(mut queue) = cell.lock() {
                queue.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    delivered_block,
                    generation,
                    sequence,
                    result.map_err(|e| e.to_string()),
                ));
            }
        });
    }

    /// Remove a pin off the UI thread with the atomic `POST .../remove-pin` route (RISK-1 / MC-1 /
    /// AC2). The server clears `pin_order`, unpins the block, and writes the EventLedger receipt in one
    /// SurrealDB transaction. The host rolls an optimistic row back and re-fetches on any failure.
    pub fn remove_pin(&self, workspace_id: &str, block_id: &str, cell: SidebarActionCell) {
        self.remove_pin_with_identity(workspace_id, 0, block_id, 0, cell);
    }

    pub fn remove_pin_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        block_id: &str,
        sequence: u64,
        cell: SidebarActionCell,
    ) {
        // WP-KERNEL-012 MT-024 FAIL_V2: ONE atomic POST /remove-pin. The server
        // clears pin_order AND unpins the block in a single transaction with its
        // durable EventLedger receipt, so there is no between-call window that can
        // persist the partial `pin_order cleared but still pinned` state the old
        // two-call PUT-then-PATCH flow risked. On failure the whole mutation rolls
        // back server-side and the host rolls the optimistic row back.
        //
        // WP-KERNEL-012 MT-024 FAIL_V4: the completion is no longer `Result<(), _>`.
        // The route returns the post-write block plus the exact EventLedger row
        // created by this request, so concurrent removals cannot steal each
        // other's newest matching event.
        let remove = self.remove_pin_request(workspace_id, block_id);
        let remove_body = remove.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_block = block_id.to_owned();
        self.runtime.spawn(async move {
            let result = sidebar_pin_mutation_receipt(
                &client,
                account,
                &remove.url,
                &remove_body,
                &delivered_workspace,
                &delivered_block,
            )
            .await;
            if let Ok(mut queue) = cell.lock() {
                queue.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    SectionKind::Pins,
                    delivered_block,
                    sequence,
                    result,
                ));
            }
        });
    }

    /// Remove a favorite off the UI thread: `PATCH {favorite:false}` (AC3). Single call.
    pub fn remove_favorite(&self, workspace_id: &str, block_id: &str, cell: SidebarActionCell) {
        self.remove_favorite_with_identity(workspace_id, 0, block_id, 0, cell);
    }

    pub fn remove_favorite_with_identity(
        &self,
        workspace_id: &str,
        workspace_epoch: u64,
        block_id: &str,
        sequence: u64,
        cell: SidebarActionCell,
    ) {
        let unfav = self.unfavorite_request(workspace_id, block_id);
        let body = unfav.body.unwrap_or_default();
        let ledger_url = self.block_event_ledger_url(block_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let delivered_workspace = workspace_id.to_owned();
        let delivered_block = block_id.to_owned();
        self.runtime.spawn(async move {
            let result = sidebar_mutation_receipt(
                &client,
                account,
                HttpMethod::Patch,
                &unfav.url,
                &body,
                &ledger_url,
                SidebarMutationReceipt::OPERATION_REMOVE_FAVORITE,
                "update",
                &delivered_workspace,
                &delivered_block,
            )
            .await;
            if let Ok(mut queue) = cell.lock() {
                queue.push_back((
                    delivered_workspace,
                    workspace_epoch,
                    SectionKind::Favorites,
                    delivered_block,
                    sequence,
                    result,
                ));
            }
        });
    }
}

/// Issue the atomic pin-removal mutation and consume the exact EventLedger identity returned by that
/// request. No aggregate scan or newest-event heuristic participates in this receipt.
async fn sidebar_pin_mutation_receipt(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
    workspace_id: &str,
    block_id: &str,
) -> SidebarActionResult {
    let mut receipt = SidebarMutationReceipt::new(
        SidebarMutationReceipt::OPERATION_REMOVE_PIN,
        workspace_id,
        block_id,
    );
    let response = match send_canvas_request(
        client,
        account,
        client.post(url).timeout(Duration::from_secs(5)).json(body),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            let message = error.to_string();
            receipt.failure = Some(message.clone());
            return Err(SidebarMutationFailure {
                message,
                receipt: Box::new(receipt),
            });
        }
    };
    let status = response.status();
    receipt.http_status = Some(status.as_u16());
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let message = AppError::Http(format!(
            "{} non-success status {status}: {text}",
            SidebarMutationReceipt::OPERATION_REMOVE_PIN
        ))
        .to_string();
        receipt.failure = Some(message.clone());
        return Err(SidebarMutationFailure {
            message,
            receipt: Box::new(receipt),
        });
    }
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            let message = AppError::Parse(format!(
                "{} response is not a mutation receipt: {error}",
                SidebarMutationReceipt::OPERATION_REMOVE_PIN
            ))
            .to_string();
            receipt.failure = Some(message.clone());
            return Err(SidebarMutationFailure {
                message,
                receipt: Box::new(receipt),
            });
        }
    };
    parse_pin_mutation_receipt(&value, receipt)
}

fn parse_pin_mutation_receipt(
    value: &serde_json::Value,
    mut receipt: SidebarMutationReceipt,
) -> SidebarActionResult {
    let fail = |mut receipt: SidebarMutationReceipt, message: String| {
        receipt.failure = Some(message.clone());
        Err(SidebarMutationFailure {
            message,
            receipt: Box::new(receipt),
        })
    };
    let block = match value.get("block").and_then(serde_json::Value::as_object) {
        Some(block) => block,
        None => {
            return fail(
                receipt,
                AppError::Parse("remove-pin response.block must be an object".to_owned())
                    .to_string(),
            )
        }
    };
    let event = match value.get("event").and_then(serde_json::Value::as_object) {
        Some(event) => event,
        None => {
            return fail(
                receipt,
                AppError::Parse("remove-pin response.event must be an object".to_owned())
                    .to_string(),
            )
        }
    };
    let echoed_workspace = block
        .get("workspace_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let echoed_block = block
        .get("block_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if echoed_workspace != receipt.workspace_id || echoed_block != receipt.block_id {
        let message = AppError::Parse(format!(
            "remove-pin response identity mismatch: expected {}/{}, got {echoed_workspace}/{echoed_block}",
            receipt.workspace_id, receipt.block_id
        ))
        .to_string();
        return fail(receipt, message);
    }

    let mutation_revision = block
        .get("updated_at")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned);
    let Some(mutation_revision) = mutation_revision else {
        return fail(
            receipt,
            AppError::Parse("remove-pin response.block.updated_at must not be blank".to_owned())
                .to_string(),
        );
    };
    receipt.mutation_revision = Some(mutation_revision);
    receipt.persisted_pinned = block.get("pinned").and_then(serde_json::Value::as_bool);
    receipt.persisted_favorite = block.get("favorite").and_then(serde_json::Value::as_bool);
    receipt.persisted_pin_order = block.get("pin_order").and_then(serde_json::Value::as_i64);
    receipt.pin_order_cleared = Some(receipt.persisted_pin_order.is_none());
    if receipt.persisted_pinned != Some(false) || receipt.persisted_pin_order.is_some() {
        return fail(
            receipt,
            AppError::Http("remove-pin returned 2xx without a persisted pin removal".to_owned())
                .to_string(),
        );
    }

    let event_id = event
        .get("event_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned);
    let event_sequence = event
        .get("event_sequence")
        .and_then(serde_json::Value::as_i64)
        .filter(|value| *value > 0);
    let recorded_at = event
        .get("created_at")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned);
    if event_id.is_none() || event_sequence.is_none() || recorded_at.is_none() {
        return fail(
            receipt,
            AppError::Parse(
                "remove-pin response.event requires event_id, positive event_sequence, and created_at"
                    .to_owned(),
            )
            .to_string(),
        );
    }
    receipt.event_ledger_event_id = event_id;
    receipt.event_ledger_event_sequence = event_sequence;
    receipt.event_ledger_operation = Some("pin_removed".to_owned());
    receipt.event_ledger_recorded_at = recorded_at;
    receipt.event_ledger_lookup = "response_exact".to_owned();
    receipt.outcome = SidebarMutationReceipt::OUTCOME_PERSISTED.to_owned();
    Ok(receipt)
}

/// Issue a sidebar bookmark mutation and build its authoritative [`SidebarMutationReceipt`]
/// (WP-KERNEL-012 MT-024 FAIL_V4).
///
/// The receipt is derived only from authoritative backend state:
///   1. the mutation route's HTTP status and its returned `LoomBlock` body (post-write `pinned`,
///      `favorite`, `pin_order`, `updated_at`), and
///   2. the durable EventLedger row for `loom_block/{block_id}` appended inside the same SurrealDB
///      transaction as the write.
///
/// A non-2xx status, an unparseable body, or a body that still reports the mutation as unapplied all
/// produce a terminal typed failure carrying the same receipt shape — never a silent success.
#[allow(clippy::too_many_arguments)]
async fn sidebar_mutation_receipt(
    client: &reqwest::Client,
    account: AccountContext,
    method: HttpMethod,
    url: &str,
    body: &serde_json::Value,
    ledger_url: &str,
    operation: &str,
    ledger_operation: &str,
    workspace_id: &str,
    block_id: &str,
) -> SidebarActionResult {
    let mut receipt = SidebarMutationReceipt::new(operation, workspace_id, block_id);
    let request = match method {
        HttpMethod::Patch => client.patch(url),
        _ => client.post(url),
    };
    let response = match send_canvas_request(
        client,
        account.clone(),
        request.timeout(Duration::from_secs(5)).json(body),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            let message = error.to_string();
            receipt.failure = Some(message.clone());
            return Err(SidebarMutationFailure {
                message,
                receipt: Box::new(receipt),
            });
        }
    };
    let status = response.status();
    receipt.http_status = Some(status.as_u16());
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let message =
            AppError::Http(format!("{operation} non-success status {status}: {text}")).to_string();
        receipt.failure = Some(message.clone());
        return Err(SidebarMutationFailure {
            message,
            receipt: Box::new(receipt),
        });
    }
    let block: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            let message =
                AppError::Parse(format!("{operation} response is not a LoomBlock: {error}"))
                    .to_string();
            receipt.failure = Some(message.clone());
            return Err(SidebarMutationFailure {
                message,
                receipt: Box::new(receipt),
            });
        }
    };
    receipt.mutation_revision = block
        .get("updated_at")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    receipt.persisted_pinned = block.get("pinned").and_then(serde_json::Value::as_bool);
    receipt.persisted_favorite = block.get("favorite").and_then(serde_json::Value::as_bool);
    // `pin_order` is `skip_serializing_if = "Option::is_none"`, so an absent field IS the cleared
    // ordinal. Both the value and the cleared flag are recorded as the final persisted pin-order
    // revision the FAIL_V4 remediation names.
    receipt.persisted_pin_order = block.get("pin_order").and_then(serde_json::Value::as_i64);
    receipt.pin_order_cleared = Some(receipt.persisted_pin_order.is_none());
    // Authoritative echo check: the mutated block must be the exact block that was addressed.
    let echoed_block = block
        .get("block_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if echoed_block != block_id {
        let message = AppError::Parse(format!(
            "{operation} response echoed block_id {echoed_block:?} instead of {block_id:?}"
        ))
        .to_string();
        receipt.failure = Some(message.clone());
        return Err(SidebarMutationFailure {
            message,
            receipt: Box::new(receipt),
        });
    }
    let applied = match operation {
        SidebarMutationReceipt::OPERATION_REMOVE_PIN => {
            receipt.persisted_pinned == Some(false) && receipt.persisted_pin_order.is_none()
        }
        SidebarMutationReceipt::OPERATION_REMOVE_FAVORITE => {
            receipt.persisted_favorite == Some(false)
        }
        _ => false,
    };
    if !applied {
        let message = AppError::Http(format!(
            "{operation} returned 2xx but the authoritative block still reports \
             pinned={:?} favorite={:?} pin_order={:?}",
            receipt.persisted_pinned, receipt.persisted_favorite, receipt.persisted_pin_order
        ))
        .to_string();
        receipt.failure = Some(message.clone());
        return Err(SidebarMutationFailure {
            message,
            receipt: Box::new(receipt),
        });
    }
    receipt.outcome = SidebarMutationReceipt::OUTCOME_PERSISTED.to_owned();
    correlate_block_event_ledger(client, account, ledger_url, ledger_operation, &mut receipt).await;
    Ok(receipt)
}

/// Read the durable EventLedger rows for `loom_block/{block_id}` and bind the newest row whose
/// payload declares `operation == ledger_operation` into `receipt`. Read-only; a lookup failure is
/// recorded as a typed `event_ledger_lookup` state and never silently dropped.
async fn correlate_block_event_ledger(
    client: &reqwest::Client,
    account: AccountContext,
    ledger_url: &str,
    ledger_operation: &str,
    receipt: &mut SidebarMutationReceipt,
) {
    let events = match send_canvas_request(
        client,
        account,
        client.get(ledger_url).timeout(Duration::from_secs(5)),
    )
    .await
    {
        Ok(response) if response.status().is_success() => {
            match response.json::<Vec<serde_json::Value>>().await {
                Ok(events) => events,
                Err(error) => {
                    receipt.event_ledger_lookup = format!("unavailable: parse {error}");
                    return;
                }
            }
        }
        Ok(response) => {
            receipt.event_ledger_lookup = format!("unavailable: status {}", response.status());
            return;
        }
        Err(error) => {
            receipt.event_ledger_lookup = format!("unavailable: {error}");
            return;
        }
    };
    let matched = events
        .iter()
        .filter(|event| {
            event
                .pointer("/payload/operation")
                .and_then(serde_json::Value::as_str)
                == Some(ledger_operation)
                && event
                    .pointer("/payload/block_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(receipt.block_id.as_str())
        })
        .max_by_key(|event| {
            event
                .get("event_sequence")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or_default()
        });
    match matched {
        Some(event) => {
            receipt.event_ledger_event_id = event
                .get("event_id")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned);
            receipt.event_ledger_event_sequence = event
                .get("event_sequence")
                .and_then(serde_json::Value::as_i64);
            receipt.event_ledger_operation = Some(ledger_operation.to_owned());
            receipt.event_ledger_recorded_at = event
                .get("created_at")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned);
            receipt.event_ledger_lookup = if receipt.event_ledger_event_id.is_some() {
                "resolved".to_owned()
            } else {
                "absent".to_owned()
            };
        }
        None => receipt.event_ledger_lookup = "absent".to_owned(),
    }
}

/// Parse one verified `LoomBlock` JSON object into a [`SidebarBlock`]. Identity, title, and content type
/// are required and nonblank; malformed rows fail the whole delivery so corrupt backend state cannot be
/// presented as a legitimate partial list.
fn required_sidebar_string(
    value: &serde_json::Value,
    field: &str,
    context: &str,
) -> Result<String, AppError> {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|candidate| !candidate.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            AppError::Parse(format!(
                "{context} requires nonblank string field '{field}'"
            ))
        })
}

fn block_to_sidebar_block(
    block: &serde_json::Value,
    context: &str,
) -> Result<SidebarBlock, AppError> {
    let block_id = required_sidebar_string(block, "block_id", context)?;
    let optional_nonblank = |field: &str| -> Result<Option<String>, AppError> {
        match block.get(field) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => {
                let candidate = value.as_str().ok_or_else(|| {
                    AppError::Parse(format!(
                        "{context} field '{field}' must be null or a string"
                    ))
                })?;
                let candidate = candidate.trim();
                Ok((!candidate.is_empty()).then(|| candidate.to_owned()))
            }
        }
    };
    let title = optional_nonblank("title")?
        .or(optional_nonblank("original_filename")?)
        .unwrap_or_else(|| block_id.clone());
    let content_type = required_sidebar_string(block, "content_type", context)?;
    Ok(SidebarBlock::new(block_id, title, content_type))
}

/// Strict parser for the canonical Loom Pins/Favorites view envelope. An empty `blocks` array is a
/// valid empty state; a missing envelope, mismatched view type, malformed row, or duplicate block id is
/// a typed error rather than a false empty list.
pub fn parse_sidebar_view_blocks(
    value: &serde_json::Value,
    expected_view_type: &str,
) -> Result<Vec<SidebarBlock>, AppError> {
    let view_type = required_sidebar_string(value, "view_type", "sidebar view envelope")?;
    if view_type != expected_view_type {
        return Err(AppError::Parse(format!(
            "sidebar view expected view_type '{expected_view_type}', got '{view_type}'"
        )));
    }
    let rows = value
        .get("blocks")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| AppError::Parse("sidebar view requires array field 'blocks'".to_owned()))?;
    let mut seen = std::collections::HashSet::with_capacity(rows.len());
    let mut parsed = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let block = block_to_sidebar_block(row, &format!("sidebar view row[{index}]"))?;
        if !seen.insert(block.block_id.clone()) {
            return Err(AppError::Parse(format!(
                "sidebar view contains duplicate block_id '{}'",
                block.block_id
            )));
        }
        parsed.push(block);
    }
    Ok(parsed)
}

/// `GET {url}?{query}` and parse the verified `LoomViewResponse::{Pins,Favorites} { blocks }` shape into
/// [`SidebarBlock`]s. A present empty `blocks` array is the empty state; a missing/mismatched envelope is
/// an [`AppError`] surfaced by the AC9 error banner.
async fn fetch_view_blocks(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<Vec<SidebarBlock>, AppError> {
    let v = get_json(client, account, url, query).await?;
    let expected_view_type = if url.ends_with("/pins") {
        "pins"
    } else if url.ends_with("/favorites") {
        "favorites"
    } else {
        return Err(AppError::Parse(format!(
            "unsupported sidebar view URL '{url}'"
        )));
    };
    parse_sidebar_view_blocks(&v, expected_view_type)
}

/// `GET {url}` and parse the verified `Vec<LoomBacklink>` shape into [`BacklinkRow`]s. Each backlink is
/// `{ edge:{ edge_type, source_block_id, .. }, source_block:{ block_id, title, .. }, context_snippet }`.
/// The row's open key + title come from `source_block`; the label is `edge.edge_type` (AC4), and the
/// optional context snippet is retained. A present empty array is valid; malformed rows fail closed.
async fn fetch_backlink_rows(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<BacklinkRow>, AppError> {
    let v = get_json(client, account, url, &[]).await?;
    parse_sidebar_backlinks(&v)
}

/// Strict parser for the dedicated `Vec<LoomBacklink>` response. Missing rows are not silently
/// skipped, and duplicate source ids are rejected because they would collide in the AccessKit row
/// namespace and make a model action ambiguous.
pub fn parse_sidebar_backlinks(value: &serde_json::Value) -> Result<Vec<BacklinkRow>, AppError> {
    let rows = value
        .as_array()
        .ok_or_else(|| AppError::Parse("sidebar backlinks response must be an array".to_owned()))?;
    let mut seen = std::collections::HashSet::with_capacity(rows.len());
    let mut parsed = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let context = format!("sidebar backlink row[{index}]");
        let source = row.get("source_block").ok_or_else(|| {
            AppError::Parse(format!("{context} requires object field 'source_block'"))
        })?;
        let block_id = required_sidebar_string(source, "block_id", &context)?;
        if !seen.insert(block_id.clone()) {
            return Err(AppError::Parse(format!(
                "sidebar backlinks contains duplicate source block_id '{block_id}'"
            )));
        }
        let source_block = block_to_sidebar_block(source, &context)?;
        let title = source_block.title;
        let edge = row
            .get("edge")
            .ok_or_else(|| AppError::Parse(format!("{context} requires object field 'edge'")))?;
        let edge_type = required_sidebar_string(edge, "edge_type", &context)?;
        let edge_source_block_id = required_sidebar_string(edge, "source_block_id", &context)?;
        let _target_block_id = required_sidebar_string(edge, "target_block_id", &context)?;
        if edge_source_block_id != block_id {
            return Err(AppError::Parse(format!(
                "{context} edge.source_block_id '{edge_source_block_id}' does not match source_block.block_id '{block_id}'"
            )));
        }
        let context_snippet = match row.get("context_snippet") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .filter(|snippet| !snippet.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        AppError::Parse(format!(
                            "{context} field 'context_snippet' must be null or nonblank string"
                        ))
                    })?,
            ),
        };
        parsed.push(BacklinkRow::new(block_id, title, edge_type).with_context(context_snippet));
    }
    Ok(parsed)
}

/// `GET {url}` and parse the verified `Vec<LoomUnlinkedMention>` shape into [`UnlinkedRow`]s. Each mention
/// is `{ source_block:{ block_id, title, .. }, matched_term, snippet, match_offset }`; the row's open key
/// The row's open key and title come from `source_block` (AC5); matched term and snippet are retained.
/// A present empty array
/// is valid; malformed rows fail closed.
async fn fetch_unlinked_rows(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<UnlinkedRow>, AppError> {
    let v = get_json(client, account, url, &[]).await?;
    parse_sidebar_unlinked(&v)
}

/// Strict parser for `Vec<LoomUnlinkedMention>`, retaining the matched term and context snippet the
/// operator needs to judge whether to promote the textual mention to a real edge.
pub fn parse_sidebar_unlinked(value: &serde_json::Value) -> Result<Vec<UnlinkedRow>, AppError> {
    let rows = value
        .as_array()
        .ok_or_else(|| AppError::Parse("sidebar unlinked response must be an array".to_owned()))?;
    let mut seen = std::collections::HashSet::with_capacity(rows.len());
    let mut parsed = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let context = format!("sidebar unlinked row[{index}]");
        let source = row.get("source_block").ok_or_else(|| {
            AppError::Parse(format!("{context} requires object field 'source_block'"))
        })?;
        let block_id = required_sidebar_string(source, "block_id", &context)?;
        if !seen.insert(block_id.clone()) {
            return Err(AppError::Parse(format!(
                "sidebar unlinked response contains duplicate source block_id '{block_id}'"
            )));
        }
        let title = block_to_sidebar_block(source, &context)?.title;
        let matched_term = required_sidebar_string(row, "matched_term", &context)?;
        let snippet = required_sidebar_string(row, "snippet", &context)?;
        let match_offset = row
            .get("match_offset")
            .and_then(serde_json::Value::as_i64)
            .filter(|offset| *offset >= 0)
            .ok_or_else(|| {
                AppError::Parse(format!(
                    "{context} requires nonnegative integer field 'match_offset'"
                ))
            })?;
        let _ = match_offset;
        parsed.push(UnlinkedRow::new(block_id, title).with_match(matched_term, snippet));
    }
    Ok(parsed)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-008 code-navigation transport (REUSE — not a second HTTP stack).
//
// The native code-editor's CodeNavClient (`code_editor::code_nav`) binds the EXISTING handshake_core
// code-nav GET routes. Those routes (`api::knowledge_code_nav`) require four backend-navigation
// identity headers on EVERY request, verified READ-ONLY against the running backend:
//   x-hsk-actor-id, x-hsk-kernel-task-run-id, x-hsk-session-run-id, x-hsk-actor-kind.
// A missing header is a deterministic HTTP 400 ("<header> header is required"), so the transport must
// attach them or the bind silently 400s. `actor-kind: system` is the verified valid kind for an
// automated UI nav (the same kind the backend's own quiet-nav lane uses). The shared `code_nav_get`
// helper below adds the headers + parses the JSON body via `serde_json::Value`, reusing the SAME
// `reqwest`/timeout/error shape as every other client in this module (NO new HTTP stack, NO dependency
// on the handshake_core crate). CodeNavClient calls THIS helper for all four routes.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

/// The backend-navigation identity headers required on every code-nav GET (verified against
/// `handshake_core::api::knowledge_code_nav::nav_context`) AND on every knowledge-document request
/// (verified against `handshake_core::api::knowledge_documents::doc_context`). A missing header is a
/// hard 400 ("<header> header is required"). `pub` so the rich-editor save/draft transport reuses the
/// SAME canonical header names rather than re-deriving the strings (the MT-020 missing-headers fix).
pub const HSK_HEADER_ACTOR_ID: &str = "x-hsk-actor-id";
pub const HSK_HEADER_KERNEL_TASK_RUN_ID: &str = "x-hsk-kernel-task-run-id";
pub const HSK_HEADER_SESSION_RUN_ID: &str = "x-hsk-session-run-id";
pub const HSK_HEADER_ACTOR_KIND: &str = "x-hsk-actor-kind";

/// WP-KERNEL-012 MT-120: the OPTIONAL native-MCP session credential header.
///
/// Distinct from the four identity headers above in kind, not just in name: those are
/// client-DECLARED attribution and are required, while this one is a credential the backend
/// VERIFIES through `stage::capture_context` to derive the principal it stamps into the save
/// receipt as `minted_by_principal`. Absent, the document routes take their optional-session
/// branch and behave exactly as they did before MT-120. Present but invalid or stale is a hard
/// 401 `HSK-401-DOC-SESSION` that never downgrades to the declared header identity.
///
/// Must stay byte-identical to `handshake_core::api::knowledge_documents::HSK_HEADER_SESSION_TOKEN`.
pub const HSK_HEADER_SESSION_TOKEN: &str = "x-hsk-session-token";

/// The stable actor identity the native editor presents to the backend code-nav API. `system` is the
/// verified-valid `x-hsk-actor-kind` for an automated UI navigation (the backend maps it to
/// `KernelActor::System`); the actor id names the native editor surface so the nav receipts are
/// attributable to it (HBR-SWARM attribution).
pub const CODE_NAV_ACTOR_ID: &str = "handshake-native-editor";
pub const CODE_NAV_ACTOR_KIND: &str = "system";

/// The stable identity the native editor presents to the backend KNOWLEDGE-DOCUMENT API (save +
/// draft). `operator` is the verified-valid `x-hsk-actor-kind` for an operator-initiated document
/// edit: the MT-158 permission matrix (`knowledge_document::permission`) grants `operator` the
/// `Write` action, so a save (`PUT /save`), a draft upsert (`PUT /draft`), and a draft clear
/// (`DELETE /draft`) are permitted. A MISSING `x-hsk-actor-kind` defaults to the least-privileged
/// (read-only) kind server-side and a write then 403s — so the kind MUST be asserted. The actor id
/// names the native editor surface so the document receipts are attributable to it (HBR-SWARM).
pub const DOC_ACTOR_ID: &str = "handshake-native-editor";
pub const DOC_ACTOR_KIND: &str = "operator";

/// Stable attributable identity for saved block-collection reads and writes. The Loom routes accept
/// the same canonical `x-hsk-*` identity vocabulary as the adjacent knowledge surfaces; using an
/// operator actor kind keeps create/update/card-move actions write-capable without changing the pure
/// request-builder test seam.
pub const BLOCK_VIEW_ACTOR_ID: &str = "handshake-native-block-collection-view";
pub const BLOCK_VIEW_ACTOR_KIND: &str = "operator";

/// `GET {url}?{query}` against the code-nav API with the four required backend-nav identity headers
/// attached, returning the parsed JSON body. `run_id` is folded into the per-request run ids so each
/// editor nav action is individually traceable (it never reaches the wrong field — the headers are
/// fixed names). A non-success status or a parse failure is an [`AppError`], never a panic — the
/// CodeNavClient turns that into graceful empty results (no completion / no hover), so the editor keeps
/// working when the backend is down (AC-004 graceful-degradation analog for the code-nav path).
///
/// REUSE: the process-wide bounded backend pool. The editor calls this from a spawned tokio task
/// (HBR-QUIET — never the egui UI thread), so a slow request never stalls the operator.
pub async fn code_nav_get(
    url: &str,
    query: &[(String, String)],
    run_id: &str,
) -> Result<serde_json::Value, AppError> {
    code_nav_get_authenticated(url, query, run_id, None).await
}

pub async fn code_nav_get_authenticated(
    url: &str,
    query: &[(String, String)],
    run_id: &str,
    context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
) -> Result<serde_json::Value, AppError> {
    let client = shared_http_client();
    let context = context.ok_or_else(|| AppError::Http("Account login required".into()))?;
    let request = context
        .authorize(
            client
                .get(url)
                .query(query)
                .header(HSK_HEADER_ACTOR_ID, CODE_NAV_ACTOR_ID)
                .header(HSK_HEADER_ACTOR_KIND, CODE_NAV_ACTOR_KIND)
                .header(
                    HSK_HEADER_KERNEL_TASK_RUN_ID,
                    format!("native-editor-{run_id}"),
                )
                .header(
                    HSK_HEADER_SESSION_RUN_ID,
                    format!("native-editor-session-{run_id}"),
                )
                .timeout(Duration::from_secs(5)),
        )
        .map_err(AppError::Http)?;
    let resp = client
        .execute(request)
        .await
        .map_err(|e| AppError::Http(e.to_string()))?;
    context.observe_status(resp.status());
    if !resp.status().is_success() {
        return Err(AppError::Http(format!(
            "GET code-nav non-success status {}",
            resp.status()
        )));
    }
    let value = resp
        .json()
        .await
        .map_err(|e| AppError::Parse(e.to_string()))?;
    if !context.is_active() {
        return Err(AppError::Http("Account session is no longer active".into()));
    }
    Ok(value)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-025 Loom WIKI-PROJECTION transport (REUSE — extends the MT-021/022/024 Loom read
// surface; mirrors the `LoomGraphClient` / `LoomFolderClient` / `LoomSidebarClient` shape exactly:
// off-thread spawn + one-slot delivery cell, speaks `serde_json::Value`, NEVER depends on the
// `handshake_core` crate types).
//
// SPEC-REALISM GATE (the MT-025 KERNEL_BUILDER gate + the MT-008/021/022/023/024 "verify, don't trust
// the contract" rule). VERIFIED READ-ONLY against the running backend
// `src/backend/handshake_core/src/{api,storage}/loom.rs`:
//   - `GET    /workspaces/{ws}/loom/wiki/{projection_id}`            -> `ServedWikiPage` =
//       `LoomWikiProjection { projection_id, workspace_id, title, source_block_ids[], rendered_content,
//       staleness_hash, rebuild_status, page_type?, compile_stamp?, page_links, created_at, updated_at }`
//       FLATTENED with `staleness_verdict` (the MT-242 LM-PWIKI-008 fail-closed verdict). CONFIRMED real
//       — the field shape the MT assumed EXISTS (handler `get_loom_wiki_projection` -> `ServedWikiPage`).
//   - `POST   /workspaces/{ws}/loom/wiki/{projection_id}/regenerate` -> `ServedWikiPage` (handler
//       `regenerate_loom_wiki_projection`). This is the REAL "rebuild" route — NOT the contract's assumed
//       `.../rebuild`. A regenerate recompiles `rendered_content` FROM `source_block_ids` and re-stamps.
//   - `POST   /workspaces/{ws}/loom/wiki/{projection_id}/overlays`   body `{ "annotation", "anchor"? }`
//       -> `LoomWikiOverlay { overlay_id, projection_id, workspace_id, annotation, anchor?, .. }` (handler
//       `add_loom_wiki_overlay`). This is the REAL, PERSISTED, CANONICAL write surface for a wiki page.
//
// THE CRITICAL FINDING (MC-1 / RISK-1, the contract's own doubt confirmed): there is **NO PATCH or PUT
// route that edits `rendered_content`**. The backend storage comment is explicit — `rendered_content` is
// "The rendered wiki markdown (regenerable; never authority)"; it is a DERIVED projection compiled FROM
// `source_block_ids` and is OVERWRITTEN on every regenerate. The ONLY canonical write is an OVERLAY
// annotation, stored in its OWN authority row precisely so "editing it never makes the projection
// canonical" (storage::LoomWikiOverlay doc). Therefore the native panel ships the "Edit overlay" as the
// REAL overlay-annotation write (POST .../overlays) and keeps `rendered_content` READ-ONLY — never a fake
// PATCH that would 404 or be silently clobbered on the next rebuild (Spec-Realism: no silently-broken
// write). The contract's PATCH/PUT-on-rendered_content path is a TYPED LIMITATION, surfaced in the widget.

/// A parsed Loom wiki projection (the `ServedWikiPage` GET/regenerate body), holding ONLY the fields the
/// native panel reads. `staleness_verdict` is the raw flattened verdict object (`serde_json::Value`,
/// typed `unknown` in the React API + `serde_json::Value` here per the MT note) so the "stale" display
/// logic can treat any non-null/non-`{"state":"fresh"}` value as stale without coupling to the verdict
/// schema. Parsing is strict: the response must contain every required projection field and its
/// workspace/projection identity must match the request. A malformed or cross-resource response is an
/// error, never a fabricated page.
#[derive(Debug, Clone, PartialEq)]
pub struct WikiProjection {
    pub projection_id: String,
    pub workspace_id: String,
    pub title: String,
    pub source_block_ids: Vec<String>,
    pub rendered_content: String,
    pub staleness_hash: String,
    pub rebuild_status: String,
    /// Canonical projection-row timestamps. `updated_at` is the source-projection revision bound into
    /// wiki action receipts; it is not inferred from a render or local clock.
    pub created_at: String,
    pub updated_at: String,
    pub page_type: Option<String>,
    /// Persisted operator annotations loaded from the canonical overlay-list route after every
    /// projection GET/regenerate. Keeping them on the delivered snapshot makes the mounted panel—not a
    /// test-only HTTP client—the product surface that proves a saved overlay survived reload.
    pub overlays: Vec<WikiOverlay>,
    /// The raw flattened `staleness_verdict` object (or `Null` when absent). The display treats any
    /// non-null value whose `state` is not `"fresh"` as STALE (the MT RISK-5/MC-5 "treat any non-null
    /// non-fresh verdict as stale" rule; the React type is `unknown`).
    pub staleness_verdict: serde_json::Value,
}

impl WikiProjection {
    fn from_json(
        v: &serde_json::Value,
        requested_workspace_id: &str,
        requested_projection_id: &str,
    ) -> Result<Self, AppError> {
        let required_string = |key: &str| -> Result<String, AppError> {
            v.get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| AppError::Parse(format!("WikiProjection.{key} must be a string")))
        };
        let projection_id = required_string("projection_id")?;
        let workspace_id = required_string("workspace_id")?;
        if projection_id != requested_projection_id || workspace_id != requested_workspace_id {
            return Err(AppError::Parse(format!(
                "wiki response identity mismatch: requested {requested_workspace_id}/{requested_projection_id}, received {workspace_id}/{projection_id}"
            )));
        }
        let source_rows = v
            .get("source_block_ids")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                AppError::Parse("WikiProjection.source_block_ids must be an array".to_owned())
            })?;
        let mut source_block_ids = Vec::with_capacity(source_rows.len());
        for (index, value) in source_rows.iter().enumerate() {
            source_block_ids.push(
                value
                    .as_str()
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| {
                        AppError::Parse(format!(
                            "WikiProjection.source_block_ids[{index}] must be a non-empty string"
                        ))
                    })?
                    .to_owned(),
            );
        }
        let page_type = match v.get("page_type") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
            _ => {
                return Err(AppError::Parse(
                    "WikiProjection.page_type must be null or a non-empty string".to_owned(),
                ));
            }
        };
        let staleness_verdict = v.get("staleness_verdict").cloned().ok_or_else(|| {
            AppError::Parse("WikiProjection.staleness_verdict is required".to_owned())
        })?;
        Ok(WikiProjection {
            projection_id,
            workspace_id,
            title: required_string("title")?,
            source_block_ids,
            rendered_content: required_string("rendered_content")?,
            staleness_hash: required_string("staleness_hash")?,
            rebuild_status: required_string("rebuild_status")?,
            created_at: required_string("created_at")?,
            updated_at: required_string("updated_at")?,
            page_type,
            overlays: Vec::new(),
            staleness_verdict,
        })
    }
}

/// One persisted annotation returned by `GET .../overlays`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiOverlay {
    pub overlay_id: String,
    pub projection_id: String,
    pub workspace_id: String,
    pub annotation: String,
    pub anchor: Option<String>,
    /// Canonical persisted overlay-row revision returned by POST and confirmed by GET readback.
    pub created_at: String,
    pub updated_at: String,
}

fn parse_wiki_overlay(
    row: &Value,
    requested_workspace_id: &str,
    requested_projection_id: &str,
    location: &str,
) -> Result<WikiOverlay, AppError> {
    let required = |key: &str| -> Result<String, AppError> {
        row.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| AppError::Parse(format!("{location}.{key} must be a string")))
    };
    let overlay_id = required("overlay_id")?;
    let projection_id = required("projection_id")?;
    let workspace_id = required("workspace_id")?;
    if projection_id != requested_projection_id || workspace_id != requested_workspace_id {
        return Err(AppError::Parse(format!(
            "wiki overlay identity mismatch at {location}: requested {requested_workspace_id}/{requested_projection_id}, received {workspace_id}/{projection_id}"
        )));
    }
    let anchor = match row.get("anchor") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        _ => {
            return Err(AppError::Parse(format!(
                "{location}.anchor must be null or a string"
            )))
        }
    };
    Ok(WikiOverlay {
        overlay_id,
        projection_id,
        workspace_id,
        annotation: required("annotation")?,
        anchor,
        created_at: required("created_at")?,
        updated_at: required("updated_at")?,
    })
}

fn parse_wiki_overlays(
    value: &Value,
    requested_workspace_id: &str,
    requested_projection_id: &str,
) -> Result<Vec<WikiOverlay>, AppError> {
    let rows = value
        .as_array()
        .ok_or_else(|| AppError::Parse("wiki overlays response must be an array".to_owned()))?;
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            parse_wiki_overlay(
                row,
                requested_workspace_id,
                requested_projection_id,
                &format!("WikiOverlay[{index}]"),
            )
        })
        .collect()
}

/// One-slot delivery cell for an off-thread wiki-projection GET/regenerate result. `Ok(projection)`
/// carries the parsed page the panel renders; `Err(msg)` the failure the panel surfaces (AC8).
pub type WikiProjectionCell = Arc<Mutex<Option<Result<WikiProjection, String>>>>;

/// Identity stamped by the mounted wiki pane onto every asynchronous load/save/regenerate request.
/// The workspace and projection prevent cross-resource delivery; `pane_generation` also rejects an
/// older A completion after the operator navigates A -> B -> A.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiPaneIdentity {
    pub workspace_id: String,
    pub projection_id: String,
    pub pane_generation: u64,
}

/// Which projection operation produced a delivery. A post-save reload is distinct because the edit
/// buffer must not be cleared until that reload succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WikiProjectionOperation {
    Load,
    Regenerate,
    ReloadAfterSave { action_generation: u64 },
}

#[derive(Debug)]
pub struct WikiProjectionDelivery {
    pub identity: WikiPaneIdentity,
    pub operation: WikiProjectionOperation,
    pub result: Result<WikiProjection, String>,
}

pub type WikiProjectionDeliveryCell = Arc<Mutex<VecDeque<WikiProjectionDelivery>>>;

#[derive(Debug)]
pub struct WikiSaveDelivery {
    pub identity: WikiPaneIdentity,
    pub action_generation: u64,
    pub result: Result<WikiOverlay, String>,
}

pub type WikiSaveDeliveryCell = Arc<Mutex<VecDeque<WikiSaveDelivery>>>;

/// REST client for the VERIFIED Loom wiki-projection surface the MT-025 wiki page panel binds:
/// `GET /loom/wiki/{id}` (load), `POST /loom/wiki/{id}/regenerate` (rebuild), and
/// `POST /loom/wiki/{id}/overlays` (the REAL persisted overlay-annotation write — the "Edit overlay"
/// mechanism, since `rendered_content` itself has NO edit route). Mirrors the `LoomGraphClient` shape.
#[derive(Clone)]
pub struct LoomWikiClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl LoomWikiClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: every route this client calls runs as the account record user and returns the
    /// constant 403 without the account session headers. Bind the immutable account context; with none,
    /// every request fails with "Account login required" before any socket is opened.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn wiki_url(&self, workspace_id: &str, projection_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/wiki/{}",
            self.base_url, workspace_id, projection_id
        )
    }

    fn overlays_url(&self, workspace_id: &str, projection_id: &str) -> String {
        format!("{}/overlays", self.wiki_url(workspace_id, projection_id))
    }

    /// Pure request builder for the wiki-page LOAD: `GET /loom/wiki/{id}` (no query). Split out so a unit
    /// test asserts the EXACT verified URL without a live backend (the spawn path routes through this same
    /// builder, so the test proves the production request construction — PROOF2 request-shape layer).
    pub fn load_request(&self, workspace_id: &str, projection_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.wiki_url(workspace_id, projection_id),
            query: vec![],
        }
    }

    /// Pure request builder for the REBUILD: `POST /loom/wiki/{id}/regenerate` (no body). This is the REAL
    /// route (`regenerate_loom_wiki_projection`) — the contract's assumed `.../rebuild` does NOT exist.
    pub fn regenerate_request(&self, workspace_id: &str, projection_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/regenerate", self.wiki_url(workspace_id, projection_id)),
            body: None,
        }
    }

    /// Pure request builder for the OVERLAY-ANNOTATION write (the REAL "Edit overlay" persistence):
    /// `POST /loom/wiki/{id}/overlays` body `{ "annotation": <text> }` (+ optional `anchor`). This is the
    /// ONLY canonical wiki-page write (`add_loom_wiki_overlay`); `rendered_content` itself is read-only.
    /// PROOF3 asserts this exact `(POST, url, body)` is what the Save spawn path sends.
    pub fn add_overlay_request(
        &self,
        workspace_id: &str,
        projection_id: &str,
        annotation: &str,
        anchor: Option<&str>,
    ) -> RequestSpec {
        let mut body = serde_json::Map::new();
        body.insert(
            "annotation".to_owned(),
            serde_json::Value::String(annotation.to_owned()),
        );
        if let Some(anchor) = anchor.filter(|a| !a.is_empty()) {
            body.insert(
                "anchor".to_owned(),
                serde_json::Value::String(anchor.to_owned()),
            );
        }
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/overlays", self.wiki_url(workspace_id, projection_id)),
            body: Some(serde_json::Value::Object(body)),
        }
    }

    /// Fetch one wiki projection off the UI thread, delivering the parsed page into `cell` (AC1 load). The
    /// host sets `loading=true` before calling (so the spinner animates ONLY during this genuine in-flight
    /// fetch — the MT-015 idle-repaint rule) and clears it on delivery.
    pub fn fetch_projection(
        &self,
        workspace_id: &str,
        projection_id: &str,
        cell: WikiProjectionCell,
    ) {
        let spec = self.load_request(workspace_id, projection_id);
        let overlays_url = self.overlays_url(workspace_id, projection_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        let pid = projection_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_wiki_projection(
                &client,
                account,
                &spec.url,
                &overlays_url,
                &workspace_id,
                &pid,
            )
            .await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|e| e.to_string()));
            }
        });
    }

    /// Mounted-host load with complete response identity. Unlike the compatibility one-slot method,
    /// this FIFO cannot let an older completion overwrite a newer one before host filtering runs.
    pub fn fetch_projection_stamped(
        &self,
        identity: WikiPaneIdentity,
        operation: WikiProjectionOperation,
        cell: WikiProjectionDeliveryCell,
    ) {
        let spec = self.load_request(&identity.workspace_id, &identity.projection_id);
        let overlays_url = self.overlays_url(&identity.workspace_id, &identity.projection_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let requested_workspace_id = identity.workspace_id.clone();
        let requested_id = identity.projection_id.clone();
        self.runtime.spawn(async move {
            let result = fetch_wiki_projection(
                &client,
                account,
                &spec.url,
                &overlays_url,
                &requested_workspace_id,
                &requested_id,
            )
            .await
            .map_err(|e| e.to_string());
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(WikiProjectionDelivery {
                    identity,
                    operation,
                    result,
                });
            }
        });
    }

    /// Regenerate (rebuild) the projection off the UI thread, delivering the REBUILT page into `cell`
    /// (the optional Rebuild button). The POST returns the fresh `ServedWikiPage`, parsed like the GET.
    pub fn regenerate_projection(
        &self,
        workspace_id: &str,
        projection_id: &str,
        cell: WikiProjectionCell,
    ) {
        let spec = self.regenerate_request(workspace_id, projection_id);
        let overlays_url = self.overlays_url(workspace_id, projection_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        let pid = projection_id.to_owned();
        self.runtime.spawn(async move {
            let result = post_wiki_regenerate(
                &client,
                account,
                &spec.url,
                &overlays_url,
                &workspace_id,
                &pid,
            )
            .await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|e| e.to_string()));
            }
        });
    }

    /// Mounted-host regenerate with complete response identity and FIFO delivery.
    pub fn regenerate_projection_stamped(
        &self,
        identity: WikiPaneIdentity,
        cell: WikiProjectionDeliveryCell,
    ) {
        let spec = self.regenerate_request(&identity.workspace_id, &identity.projection_id);
        let overlays_url = self.overlays_url(&identity.workspace_id, &identity.projection_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let requested_workspace_id = identity.workspace_id.clone();
        let requested_id = identity.projection_id.clone();
        self.runtime.spawn(async move {
            let result = post_wiki_regenerate(
                &client,
                account,
                &spec.url,
                &overlays_url,
                &requested_workspace_id,
                &requested_id,
            )
            .await
            .map_err(|e| e.to_string());
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(WikiProjectionDelivery {
                    identity,
                    operation: WikiProjectionOperation::Regenerate,
                    result,
                });
            }
        });
    }

    /// Add an overlay annotation off the UI thread (the REAL "Save" of the Edit overlay), delivering the
    /// outcome into `cell`. `Ok(())` on a 2xx; `Err(msg)` on failure (AC5/PROOF5 — the host keeps the edit
    /// buffer and shows the error inline). The host re-fetches the projection on success (AC3).
    pub fn add_overlay(
        &self,
        workspace_id: &str,
        projection_id: &str,
        annotation: &str,
        anchor: Option<&str>,
        cell: ScmReceiptCell,
    ) {
        let spec = self.add_overlay_request(workspace_id, projection_id, annotation, anchor);
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_expect_success(&client, account, &spec.url, &body).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|e| e.to_string()));
            }
        });
    }

    /// Mounted-host overlay save with complete response identity and FIFO delivery.
    pub fn add_overlay_stamped(
        &self,
        identity: WikiPaneIdentity,
        action_generation: u64,
        annotation: &str,
        anchor: Option<&str>,
        cell: WikiSaveDeliveryCell,
    ) {
        let spec = self.add_overlay_request(
            &identity.workspace_id,
            &identity.projection_id,
            annotation,
            anchor,
        );
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_expect_value_authenticated(
                &client,
                account,
                &spec.url,
                &body,
                Duration::from_secs(5),
            )
            .await
            .and_then(|value| {
                parse_wiki_overlay(
                    &value,
                    &identity.workspace_id,
                    &identity.projection_id,
                    "WikiOverlay.POST",
                )
            })
            .map_err(|e| e.to_string());
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(WikiSaveDelivery {
                    identity,
                    action_generation,
                    result,
                });
            }
        });
    }
}

/// `GET {url}` and parse the verified `ServedWikiPage` into a [`WikiProjection`]. A non-success status or
/// parse failure is an [`AppError`] (AC8). `requested_id` is the GET's projection id (the parse fallback).
async fn fetch_wiki_projection(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    overlays_url: &str,
    requested_workspace_id: &str,
    requested_projection_id: &str,
) -> Result<WikiProjection, AppError> {
    let v = get_json(client, account.clone(), url, &[]).await?;
    let mut projection =
        WikiProjection::from_json(&v, requested_workspace_id, requested_projection_id)?;
    let overlays = get_json(client, account, overlays_url, &[]).await?;
    projection.overlays =
        parse_wiki_overlays(&overlays, requested_workspace_id, requested_projection_id)?;
    Ok(projection)
}

/// `POST {url}` (no body) for the regenerate route and parse the rebuilt `ServedWikiPage`. A non-success
/// status or parse failure is an [`AppError`].
async fn post_wiki_regenerate(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    overlays_url: &str,
    requested_workspace_id: &str,
    requested_projection_id: &str,
) -> Result<WikiProjection, AppError> {
    let v = authenticated_json_expect_success(
        client,
        account.clone(),
        "POST regenerate",
        client.post(url).timeout(Duration::from_secs(5)),
    )
    .await?;
    let mut projection =
        WikiProjection::from_json(&v, requested_workspace_id, requested_projection_id)?;
    let overlays = get_json(client, account, overlays_url, &[]).await?;
    projection.overlays =
        parse_wiki_overlays(&overlays, requested_workspace_id, requested_projection_id)?;
    Ok(projection)
}

#[cfg(test)]
mod wiki_client_tests {
    use super::*;

    fn client() -> LoomWikiClient {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        // Leak the runtime handle for the test's lifetime (the builders are pure; no task is spawned).
        let handle = rt.handle().clone();
        std::mem::forget(rt);
        LoomWikiClient::new("http://test.local:1234", handle)
    }

    /// PROOF2 (request layer) / AC1: the LOAD hits the verified `GET /loom/wiki/{id}` route.
    #[test]
    fn load_request_hits_verified_get_route() {
        let spec = client().load_request("ws1", "proj-001");
        assert_eq!(spec.method, HttpMethod::Get);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/wiki/proj-001"
        );
        assert!(spec.query.is_empty());
    }

    /// AC: the REBUILD hits the verified `POST /loom/wiki/{id}/regenerate` (NOT the contract's
    /// non-existent `.../rebuild`), bodyless.
    #[test]
    fn regenerate_request_hits_verified_regenerate_route() {
        let spec = client().regenerate_request("ws1", "proj-001");
        assert_eq!(spec.method, HttpMethod::Post);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/wiki/proj-001/regenerate"
        );
        assert_eq!(spec.body, None);
    }

    /// PROOF3 (request layer) / AC3: the overlay-annotation SAVE hits the verified
    /// `POST /loom/wiki/{id}/overlays` route with the verified `{ "annotation": <text> }` body — the REAL
    /// persisted wiki-page write (NOT a fake PATCH on rendered_content).
    #[test]
    fn add_overlay_request_hits_verified_overlays_route() {
        let spec = client().add_overlay_request("ws1", "proj-001", "NEW CONTENT", None);
        assert_eq!(spec.method, HttpMethod::Post);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/wiki/proj-001/overlays"
        );
        assert_eq!(
            spec.body,
            Some(serde_json::json!({ "annotation": "NEW CONTENT" }))
        );
    }

    /// The optional anchor is included only when non-empty (a true merge — never sends `anchor:""`).
    #[test]
    fn add_overlay_request_includes_anchor_when_present() {
        let spec = client().add_overlay_request("ws1", "proj-001", "note", Some("block-7"));
        assert_eq!(
            spec.body,
            Some(serde_json::json!({ "annotation": "note", "anchor": "block-7" }))
        );
        let spec_empty = client().add_overlay_request("ws1", "proj-001", "note", Some(""));
        assert_eq!(
            spec_empty.body,
            Some(serde_json::json!({ "annotation": "note" }))
        );
    }

    /// AC1 parse: the verified `ServedWikiPage` shape parses strictly into [`WikiProjection`], including
    /// the flattened `staleness_verdict` and request identity.
    #[test]
    fn parses_served_wiki_page_shape() {
        let body = serde_json::json!({
            "projection_id": "proj-001",
            "workspace_id": "ws1",
            "title": "Ownership model",
            "source_block_ids": ["blk-1", "blk-2", "blk-3"],
            "rendered_content": "# Ownership\nBorrow checker notes.",
            "staleness_hash": "abc123",
            "rebuild_status": "fresh",
            "page_type": "concept",
            "page_links": [],
            "created_at": "2026-06-19T00:00:00Z",
            "updated_at": "2026-06-19T00:00:00Z",
            "staleness_verdict": { "state": "fresh", "stamp_ledger_version": 7 }
        });
        let p = WikiProjection::from_json(&body, "ws1", "proj-001").unwrap();
        assert_eq!(p.projection_id, "proj-001");
        assert_eq!(p.title, "Ownership model");
        assert_eq!(p.source_block_ids.len(), 3);
        assert_eq!(p.rendered_content, "# Ownership\nBorrow checker notes.");
        assert_eq!(p.rebuild_status, "fresh");
        assert_eq!(p.created_at, "2026-06-19T00:00:00Z");
        assert_eq!(p.updated_at, "2026-06-19T00:00:00Z");
        assert_eq!(p.page_type.as_deref(), Some("concept"));
        assert_eq!(p.staleness_verdict["state"], "fresh");
    }

    /// Missing fields are rejected instead of fabricating an accepted projection.
    #[test]
    fn parse_rejects_missing_fields() {
        let error = WikiProjection::from_json(&serde_json::json!({}), "ws1", "proj-xyz")
            .unwrap_err()
            .to_string();
        assert!(error.contains("projection_id"));
    }

    #[test]
    fn parse_rejects_mismatched_projection_identity() {
        let body = serde_json::json!({
            "projection_id": "proj-other",
            "workspace_id": "ws1",
            "title": "Wrong page",
            "source_block_ids": [],
            "rendered_content": "wrong",
            "staleness_hash": "hash",
            "rebuild_status": "fresh",
            "page_type": null,
            "staleness_verdict": { "state": "fresh" }
        });
        let error = WikiProjection::from_json(&body, "ws1", "proj-xyz")
            .unwrap_err()
            .to_string();
        assert!(error.contains("identity mismatch"));
    }

    #[test]
    fn parse_rejects_mismatched_workspace_identity() {
        let body = serde_json::json!({
            "projection_id": "proj-xyz",
            "workspace_id": "ws-other",
            "title": "Wrong workspace",
            "source_block_ids": [],
            "rendered_content": "wrong",
            "staleness_hash": "hash",
            "rebuild_status": "fresh",
            "page_type": null,
            "staleness_verdict": { "state": "fresh" }
        });
        let error = WikiProjection::from_json(&body, "ws1", "proj-xyz")
            .unwrap_err()
            .to_string();
        assert!(error.contains("identity mismatch"));
    }

    #[test]
    fn overlay_parse_rejects_mismatched_projection_identity() {
        let value = serde_json::json!([{
            "overlay_id": "ov-1",
            "projection_id": "proj-other",
            "workspace_id": "ws1",
            "annotation": "must not cross projections",
            "anchor": null
        }]);
        let error = parse_wiki_overlays(&value, "ws1", "proj-001")
            .unwrap_err()
            .to_string();
        assert!(error.contains("overlay identity mismatch"));
    }

    #[test]
    fn overlay_parse_retains_canonical_persisted_revision() {
        let value = serde_json::json!([{
            "overlay_id": "ov-1",
            "projection_id": "proj-001",
            "workspace_id": "ws1",
            "annotation": "persisted note",
            "anchor": null,
            "created_at": "2026-06-19T01:00:00Z",
            "updated_at": "2026-06-19T01:00:01Z"
        }]);
        let parsed = parse_wiki_overlays(&value, "ws1", "proj-001").unwrap();
        assert_eq!(parsed[0].overlay_id, "ov-1");
        assert_eq!(parsed[0].created_at, "2026-06-19T01:00:00Z");
        assert_eq!(parsed[0].updated_at, "2026-06-19T01:00:01Z");
    }

    #[test]
    fn overlay_parse_rejects_mismatched_workspace_identity() {
        let value = serde_json::json!([{
            "overlay_id": "ov-1",
            "projection_id": "proj-001",
            "workspace_id": "ws-other",
            "annotation": "must not cross workspaces",
            "anchor": null
        }]);
        let error = parse_wiki_overlays(&value, "ws1", "proj-001")
            .unwrap_err()
            .to_string();
        assert!(error.contains("overlay identity mismatch"));
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// MT-027 BlockCollectionViews client: the VERIFIED saved-view surface (table / Kanban / calendar).
//
// Verified READ-ONLY against `src/backend/handshake_core/src/{api,storage}/loom.rs` + `app/src/lib/
// api.ts` (the MT-022/023/024/026 lesson — bind only confirmed shapes):
//   - GET    /workspaces/:ws/loom/views/definitions/:block_id          getBlockView -> BlockViewRecord
//   - POST   /workspaces/:ws/loom/views/definitions/:block_id/results  queryBlockViewResults
//       body {limit,offset} -> BlockViewResults{kind,blocks,groups,total_returned}  (POST, RISK-1)
//   - PATCH  /workspaces/:ws/loom/views/definitions/:block_id          updateBlockView body {definition}
//   - PATCH  /workspaces/:ws/loom/blocks/:block_id                     updateLoomBlock body
//       {add_tags,remove_tags} (top-level alongside the flattened update) — Kanban lane move
//   - POST   /workspaces/:ws/loom/views/definitions                    createBlockView body
//       {block_id?,title?,definition}
//
// Mirrors the `CanvasBoardClient` shape: pure `*_request` builders return a [`RequestSpec`] /
// [`GetRequestSpec`] (unit-testable WITHOUT a backend), and the off-thread fetch/dispatch methods
// deliver into `Arc<Mutex<Option<..>>>` cells the egui UI drains next frame (HBR-QUIET). Speaks
// `serde_json::Value` so it never depends on the `handshake_core` crate.
//
// FIELD-TYPE VERIFICATION (adversarial-review hardening, must-fix #1/#2/#3 — the route+method match
// was not enough; the query field VALUE TYPES and the group_by lane dependency had drifted):
//   - `BlockViewQuery.date_from/date_to` are backend type `Option<DateTime<Utc>>` with the DEFAULT
//     chrono serde (RFC3339, full timestamp). `definition_to_json` EXPANDS the calendar `YYYY-MM-DD`
//     to `<date>T00:00:00Z` / `<date>T23:59:59Z` so the PATCH body actually deserializes (a bare date
//     would 400/422). `date_serializes_as_rfc3339_*` prove the produced strings parse as `DateTime<Utc>`
//     (the SAME type+serde the backend field uses) — an adapter-boundary check, not a self-tautology.
//   - The native `BlockViewDefinition`/`BlockViewQuery` now model the FULL backend query
//     (content_type/mime/tag_ids/mention_ids) + `group_by` ({"kind":"tag"} | {"kind":"field","field"}),
//     so a sort/kind/date `updateBlockView` — which the backend persists as a FULL overwrite of
//     `view_definition_json` — never silently drops a server-side filter or a Kanban lane grouping.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

use crate::graph::block_collection_view::{
    BlockViewDefinition, BlockViewField, BlockViewGroupBy, BlockViewKind, BlockViewLane,
    BlockViewQuery, BlockViewResults, BlockViewSort, BlockViewSortDirection, LoomBlockRow,
};

/// The parsed result of a `getBlockView` fetch: the loaded definition + the view block id (so the host
/// can confirm identity). The block's own fields are not modeled here — only the definition the
/// sub-views need (the full `LoomBlock` is not required by the MT-027 surfaces).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockViewRecordData {
    pub view_block_id: String,
    pub definition: BlockViewDefinition,
}

/// One-slot delivery cell for an off-thread `getBlockView` result.
pub type BlockViewRecordCell = Arc<Mutex<Option<Result<BlockViewRecordData, String>>>>;

/// One-slot delivery cell for an off-thread `queryBlockViewResults` result.
pub type BlockViewResultsCell = Arc<Mutex<Option<Result<BlockViewResults, String>>>>;

/// One-slot delivery cell for an off-thread view MUTATION (updateBlockView / updateLoomBlock /
/// createBlockView). `Ok(view_block_id)` carries the (possibly new) view block id the host should be
/// on after the mutation; `Err(msg)` the failure. For a create, this is the NEW block id (so the host
/// switches to it); for update/card-move it echoes the current id.
/// Identity-stamped completion for a block-view mutation or create operation. A mutation names the
/// view that was bound when it started; create uses `None` because success intentionally switches to a
/// newly minted id. The mounted host accepts a delivery only while workspace + generation + intended
/// binding are still current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockViewOpDelivery {
    pub workspace_id: String,
    pub generation: u64,
    pub expected_bound_view_id: Option<String>,
    pub result: Result<String, String>,
}

pub type BlockViewOpCell = Arc<Mutex<Option<BlockViewOpDelivery>>>;

/// REST client for the VERIFIED MT-262 block-collection-view surface. Drives the definition read, the
/// query (POST!), the sort/kind/date persist, the Kanban card-move tag mutation, and view creation off
/// the UI thread.
/// Generation-bound destination for a view creation result.
pub struct BlockViewOperationSink {
    pub generation: Arc<AtomicU64>,
    pub expected_generation: u64,
    pub cell: BlockViewOpCell,
}

#[derive(Clone)]
pub struct BlockViewClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
}

impl BlockViewClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-109 C2 (diagnosis c): carry the account session so every saved-view request, including the
    /// Kanban card move (`PATCH .../loom/blocks/:id`, a record-user route), is authenticated.
    pub fn with_authenticated_context(
        mut self,
        context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn definitions_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/views/definitions",
            self.base_url, workspace_id
        )
    }

    fn definition_url(&self, workspace_id: &str, view_block_id: &str) -> String {
        format!("{}/{}", self.definitions_url(workspace_id), view_block_id)
    }

    fn block_url(&self, workspace_id: &str, block_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}",
            self.base_url, workspace_id, block_id
        )
    }

    /// Pure request builder for `GET .../views/definitions/:block_id` (getBlockView).
    pub fn get_view_request(&self, workspace_id: &str, view_block_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: self.definition_url(workspace_id, view_block_id),
            query: vec![],
        }
    }

    /// Pure request builder for `POST .../views/definitions/:block_id/results` (queryBlockViewResults).
    /// The VERIFIED method is POST with a JSON body `{limit, offset}` — NOT a GET with query params
    /// (RISK-1 / MC-1: a GET would 405 or silently send params as a query string).
    pub fn query_results_request(
        &self,
        workspace_id: &str,
        view_block_id: &str,
        limit: u32,
        offset: u32,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/results",
                self.definition_url(workspace_id, view_block_id)
            ),
            body: Some(serde_json::json!({ "limit": limit, "offset": offset })),
        }
    }

    /// Pure request builder for `PATCH .../views/definitions/:block_id` (updateBlockView). The VERIFIED
    /// body is `{definition: <BlockViewDefinition JSON>}` (NOT the bare definition at top level).
    pub fn update_view_request(
        &self,
        workspace_id: &str,
        view_block_id: &str,
        definition: &BlockViewDefinition,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.definition_url(workspace_id, view_block_id),
            body: Some(serde_json::json!({ "definition": definition_to_json(definition) })),
        }
    }

    /// Pure request builder for `PATCH .../loom/blocks/:block_id` (updateLoomBlock) carrying the Kanban
    /// lane-move tag mutation. The VERIFIED body has `add_tags`/`remove_tags` at the TOP level (the
    /// backend `LoomBlockPatchRequest` reads them alongside the flattened update).
    pub fn card_move_request(
        &self,
        workspace_id: &str,
        block_id: &str,
        add_tags: &[String],
        remove_tags: &[String],
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: self.block_url(workspace_id, block_id),
            body: Some(serde_json::json!({
                "add_tags": add_tags,
                "remove_tags": remove_tags,
            })),
        }
    }

    /// Pure request builder for `POST .../views/definitions` (createBlockView). The stable
    /// client-generated `block_id` is retained across ambiguous retries, so response loss cannot
    /// create duplicate saved views.
    pub fn create_view_request(
        &self,
        workspace_id: &str,
        block_id: &str,
        title: &str,
        definition: &BlockViewDefinition,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: self.definitions_url(workspace_id),
            body: Some(serde_json::json!({
                "block_id": block_id,
                "title": title,
                "definition": definition_to_json(definition),
            })),
        }
    }

    /// Fetch the view definition off the UI thread, delivering the parsed [`BlockViewRecordData`] into
    /// `cell`.
    pub fn fetch_view(&self, workspace_id: &str, view_block_id: &str, cell: BlockViewRecordCell) {
        self.fetch_view_inner(workspace_id, view_block_id, cell, None);
    }

    /// Fetch only if `generation` is still current when the response resolves. The mounted host uses
    /// this for initial loads, mutation re-queries, and Retry so an older slow request can never publish
    /// over a newer binding.
    pub fn fetch_view_for_generation(
        &self,
        workspace_id: &str,
        view_block_id: &str,
        generation: Arc<AtomicU64>,
        expected_generation: u64,
        cell: BlockViewRecordCell,
    ) {
        self.fetch_view_inner(
            workspace_id,
            view_block_id,
            cell,
            Some((generation, expected_generation)),
        );
    }

    fn fetch_view_inner(
        &self,
        workspace_id: &str,
        view_block_id: &str,
        cell: BlockViewRecordCell,
        generation_guard: Option<(Arc<AtomicU64>, u64)>,
    ) {
        let spec = self.get_view_request(workspace_id, view_block_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let id = view_block_id.to_owned();
        self.runtime.spawn(async move {
            let result = fetch_block_view(&client, &account, &spec.url, &id)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                // Check while holding the publication lock. A rebind either increments first and this
                // stale delivery is discarded, or waits for this publication and then clears it.
                if generation_guard
                    .as_ref()
                    .is_some_and(|(generation, expected)| {
                        generation.load(Ordering::Acquire) != *expected
                    })
                {
                    return;
                }
                *slot = Some(result);
            }
        });
    }

    /// Run the view query (POST!) off the UI thread, delivering the parsed [`BlockViewResults`] into
    /// `cell`.
    pub fn query_results(
        &self,
        workspace_id: &str,
        view_block_id: &str,
        limit: u32,
        offset: u32,
        cell: BlockViewResultsCell,
    ) {
        self.query_results_inner(workspace_id, view_block_id, limit, offset, cell, None);
    }

    /// Query only if `generation` remains current at delivery time. See
    /// [`Self::fetch_view_for_generation`] for the mounted-host race this closes.
    #[allow(clippy::too_many_arguments)]
    pub fn query_results_for_generation(
        &self,
        workspace_id: &str,
        view_block_id: &str,
        limit: u32,
        offset: u32,
        generation: Arc<AtomicU64>,
        expected_generation: u64,
        cell: BlockViewResultsCell,
    ) {
        self.query_results_inner(
            workspace_id,
            view_block_id,
            limit,
            offset,
            cell,
            Some((generation, expected_generation)),
        );
    }

    fn query_results_inner(
        &self,
        workspace_id: &str,
        view_block_id: &str,
        limit: u32,
        offset: u32,
        cell: BlockViewResultsCell,
        generation_guard: Option<(Arc<AtomicU64>, u64)>,
    ) {
        let spec = self.query_results_request(workspace_id, view_block_id, limit, offset);
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_block_view_results(&client, &account, &spec.url, &body)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                if generation_guard
                    .as_ref()
                    .is_some_and(|(generation, expected)| {
                        generation.load(Ordering::Acquire) != *expected
                    })
                {
                    return;
                }
                *slot = Some(result);
            }
        });
    }

    /// Send a prebuilt update/card-move [`RequestSpec`] off the UI thread, delivering `Ok(echo_id)` /
    /// `Err(msg)` into `cell`. `echo_id` is the view block id the host stays on (the host passes its
    /// current id). The host re-queries after a 2xx.
    pub fn dispatch(
        &self,
        spec: RequestSpec,
        workspace_id: &str,
        echo_id: String,
        generation: Arc<AtomicU64>,
        expected_generation: u64,
        cell: BlockViewOpCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let workspace_id = workspace_id.to_owned();
        let expected_bound_view_id = echo_id.clone();
        self.runtime.spawn(async move {
            let result = send_block_view_mutation(&client, &account, &spec)
                .await
                .map(|_| echo_id);
            if let Ok(mut slot) = cell.lock() {
                if generation.load(Ordering::Acquire) != expected_generation {
                    return;
                }
                *slot = Some(BlockViewOpDelivery {
                    workspace_id,
                    generation: expected_generation,
                    expected_bound_view_id: Some(expected_bound_view_id),
                    result: result.map_err(|e| e.to_string()),
                });
            }
        });
    }

    /// Create a new view off the UI thread, delivering the NEW view block id into `cell` (so the host
    /// switches to it). The body is `createBlockView`'s `{title, definition}`.
    pub fn create_view(
        &self,
        workspace_id: &str,
        block_id: &str,
        title: &str,
        definition: &BlockViewDefinition,
        delivery: BlockViewOperationSink,
    ) {
        let BlockViewOperationSink {
            generation,
            expected_generation,
            cell,
        } = delivery;
        let spec = self.create_view_request(workspace_id, block_id, title, definition);
        let body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let url = spec.url.clone();
        let workspace_id = workspace_id.to_owned();
        self.runtime.spawn(async move {
            let result = post_create_block_view(&client, &account, &url, &body)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                if generation.load(Ordering::Acquire) != expected_generation {
                    return;
                }
                *slot = Some(BlockViewOpDelivery {
                    workspace_id,
                    generation: expected_generation,
                    expected_bound_view_id: None,
                    result,
                });
            }
        });
    }
}

/// Expand a calendar `YYYY-MM-DD` bound to the full RFC3339 instant the backend's
/// `BlockViewQuery.date_from/date_to: Option<DateTime<Utc>>` (default chrono serde) ACCEPTS. The backend
/// REJECTS a bare date-only string (must-fix #1 / backend-shape #4 — `updateBlockView` would 400/422),
/// so `date_from` becomes the start-of-day `<date>T00:00:00Z` and `date_to` the INCLUSIVE end-of-day
/// `<date>T23:59:59Z`. A value already carrying a time component (`T`) is passed through unchanged (so a
/// future full-timestamp input still round-trips). `end_of_day=false` => 00:00:00, `true` => 23:59:59.
fn expand_iso_date_to_rfc3339(date: &str, end_of_day: bool) -> String {
    let trimmed = date.trim();
    if trimmed.contains('T') {
        // Already a full timestamp — leave it (the read path slices, but a caller may pass full).
        return trimmed.to_owned();
    }
    let time = if end_of_day { "23:59:59" } else { "00:00:00" };
    format!("{trimmed}T{time}Z")
}

/// Serialize a [`BlockViewDefinition`] to the VERIFIED wire JSON the backend `BlockViewDefinition`
/// deserializes (snake_case kind/field/direction strings). The FULL query (date window expanded to
/// RFC3339, content_type, mime, tag_ids, mention_ids) and `group_by` are written so a sort/kind/date
/// `updateBlockView` round-trip — which the backend persists as a FULL overwrite of
/// `view_definition_json` — never silently drops a server-side filter or a Kanban grouping (must-fix
/// #1/#2/#3). The backend defaults only genuinely-absent fields (serde `#[serde(default)]`).
fn definition_to_json(def: &BlockViewDefinition) -> serde_json::Value {
    let q = &def.query;
    let mut query = serde_json::Map::new();
    // date_from/date_to: EXPAND the calendar `YYYY-MM-DD` to a full RFC3339 instant — the backend field
    // is `Option<DateTime<Utc>>` and rejects a bare date (must-fix #1).
    if let Some(from) = &q.date_from {
        query.insert(
            "date_from".to_owned(),
            serde_json::Value::String(expand_iso_date_to_rfc3339(from, false)),
        );
    }
    if let Some(to) = &q.date_to {
        query.insert(
            "date_to".to_owned(),
            serde_json::Value::String(expand_iso_date_to_rfc3339(to, true)),
        );
    }
    if let Some(ct) = &q.content_type {
        query.insert(
            "content_type".to_owned(),
            serde_json::Value::String(ct.clone()),
        );
    }
    if let Some(mime) = &q.mime {
        query.insert("mime".to_owned(), serde_json::Value::String(mime.clone()));
    }
    if !q.tag_ids.is_empty() {
        query.insert(
            "tag_ids".to_owned(),
            serde_json::Value::Array(
                q.tag_ids
                    .iter()
                    .map(|t| serde_json::Value::String(t.clone()))
                    .collect(),
            ),
        );
    }
    if !q.mention_ids.is_empty() {
        query.insert(
            "mention_ids".to_owned(),
            serde_json::Value::Array(
                q.mention_ids
                    .iter()
                    .map(|m| serde_json::Value::String(m.clone()))
                    .collect(),
            ),
        );
    }
    let mut obj = serde_json::Map::new();
    obj.insert(
        "kind".to_owned(),
        serde_json::Value::String(def.kind.as_str().to_owned()),
    );
    if !query.is_empty() {
        obj.insert("query".to_owned(), serde_json::Value::Object(query));
    }
    if !def.columns.is_empty() {
        obj.insert(
            "columns".to_owned(),
            serde_json::Value::Array(
                def.columns
                    .iter()
                    .map(|f| serde_json::Value::String(f.as_str().to_owned()))
                    .collect(),
            ),
        );
    }
    // group_by: serialize the verified tagged-enum shape ({"kind":"tag"} | {"kind":"field","field":..})
    // so a Kanban view's lane grouping survives the full-overwrite persist (must-fix #3).
    if let Some(group_by) = &def.group_by {
        obj.insert("group_by".to_owned(), group_by_to_json(group_by));
    }
    if let Some(sort) = def.sort {
        obj.insert(
            "sort".to_owned(),
            serde_json::json!({
                "field": sort.field.as_str(),
                "direction": sort.direction.as_str(),
            }),
        );
    }
    if let Some(field) = def.calendar_date_field {
        obj.insert(
            "calendar_date_field".to_owned(),
            serde_json::Value::String(field.as_str().to_owned()),
        );
    }
    serde_json::Value::Object(obj)
}

/// Serialize the verified `BlockViewGroupBy` tagged-enum wire shape (`#[serde(tag="kind",
/// rename_all="snake_case")]`): `{"kind":"tag"}` or `{"kind":"field","field":"<field>"}`.
fn group_by_to_json(group_by: &BlockViewGroupBy) -> serde_json::Value {
    match group_by {
        BlockViewGroupBy::Tag => serde_json::json!({ "kind": "tag" }),
        BlockViewGroupBy::Field { field } => {
            serde_json::json!({ "kind": "field", "field": field.as_str() })
        }
    }
}

fn block_view_required_string(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    path: &str,
) -> Result<String, String> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("{path}.{key} must be a non-empty string"))
}

fn parse_block_view_kind(value: &str, path: &str) -> Result<BlockViewKind, String> {
    match value {
        "table" => Ok(BlockViewKind::Table),
        "kanban" => Ok(BlockViewKind::Kanban),
        "calendar" => Ok(BlockViewKind::Calendar),
        other => Err(format!("{path} has unknown block-view kind `{other}`")),
    }
}

fn parse_block_view_field(value: &serde_json::Value, path: &str) -> Result<BlockViewField, String> {
    let raw = value
        .as_str()
        .ok_or_else(|| format!("{path} must be a string"))?;
    BlockViewField::parse_str(raw)
        .ok_or_else(|| format!("{path} has unknown block-view field `{raw}`"))
}

/// Parse the verified `BlockViewGroupBy` tagged-enum JSON and reject the entire definition on any
/// malformed or unknown member.
fn group_by_from_json(v: &serde_json::Value) -> Result<BlockViewGroupBy, String> {
    let object = v
        .as_object()
        .ok_or_else(|| "definition.group_by must be an object".to_owned())?;
    match block_view_required_string(object, "kind", "definition.group_by")?.as_str() {
        "tag" => Ok(BlockViewGroupBy::Tag),
        "field" => Ok(BlockViewGroupBy::Field {
            field: parse_block_view_field(
                object
                    .get("field")
                    .ok_or_else(|| "definition.group_by.field is required".to_owned())?,
                "definition.group_by.field",
            )?,
        }),
        other => Err(format!(
            "definition.group_by.kind has unknown value `{other}`"
        )),
    }
}

/// Parse the VERIFIED `BlockViewDefinition` JSON into the native projection. Fields omitted by the
/// backend's explicit `skip_serializing_if` rules remain optional; every present field is strict.
pub fn definition_from_json(v: &serde_json::Value) -> Result<BlockViewDefinition, String> {
    let object = v
        .as_object()
        .ok_or_else(|| "definition must be an object".to_owned())?;
    let kind = parse_block_view_kind(
        &block_view_required_string(object, "kind", "definition")?,
        "definition.kind",
    )?;
    let mut seen_columns = std::collections::HashSet::new();
    let columns = match object.get("columns") {
        None => Vec::new(),
        Some(value) => value
            .as_array()
            .ok_or_else(|| "definition.columns must be an array".to_owned())?
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let field = parse_block_view_field(value, &format!("definition.columns[{index}]"))?;
                if !seen_columns.insert(field.as_str()) {
                    return Err(format!(
                        "definition.columns contains duplicate `{}`",
                        field.as_str()
                    ));
                }
                Ok(field)
            })
            .collect::<Result<Vec<_>, String>>()?,
    };
    let sort = match object.get("sort") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let sort = value
                .as_object()
                .ok_or_else(|| "definition.sort must be an object or null".to_owned())?;
            let field = parse_block_view_field(
                sort.get("field")
                    .ok_or_else(|| "definition.sort.field is required".to_owned())?,
                "definition.sort.field",
            )?;
            let direction =
                match block_view_required_string(sort, "direction", "definition.sort")?.as_str() {
                    "asc" => BlockViewSortDirection::Asc,
                    "desc" => BlockViewSortDirection::Desc,
                    other => {
                        return Err(format!(
                            "definition.sort.direction has unknown value `{other}`"
                        ));
                    }
                };
            Some(BlockViewSort { field, direction })
        }
    };
    let group_by = match object.get("group_by") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(group_by_from_json(value)?),
    };
    let calendar_date_field = match object.get("calendar_date_field") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(parse_block_view_field(
            value,
            "definition.calendar_date_field",
        )?),
    };
    let query = parse_block_view_query(
        object
            .get("query")
            .ok_or_else(|| "definition.query is required".to_owned())?,
    )?;
    Ok(BlockViewDefinition {
        kind,
        query,
        columns,
        group_by,
        sort,
        calendar_date_field,
    })
}

/// Parse the FULL VERIFIED `BlockViewQuery` JSON into the native projection. The backend stores
/// `date_from`/`date_to` as ISO datetimes; the calendar surface only needs the `YYYY-MM-DD` prefix, so
/// the native projection slices it (the write path re-expands it to RFC3339). `content_type`/`mime`/
/// `tag_ids`/`mention_ids` are carried verbatim so a later `updateBlockView` round-trip never drops the
/// user's server-side filters (must-fix #2).
fn parse_block_view_query(v: &serde_json::Value) -> Result<BlockViewQuery, String> {
    let object = v
        .as_object()
        .ok_or_else(|| "definition.query must be an object".to_owned())?;
    let date = |key: &str| -> Result<Option<String>, String> {
        match object.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => {
                let raw = value
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        format!("definition.query.{key} must be a non-empty RFC3339 string or null")
                    })?;
                chrono::DateTime::parse_from_rfc3339(raw)
                    .map_err(|error| format!("definition.query.{key} is not RFC3339: {error}"))?;
                Ok(Some(raw.chars().take(10).collect()))
            }
        }
    };
    let string_array = |key: &str| -> Result<Vec<String>, String> {
        let Some(value) = object.get(key) else {
            return Ok(Vec::new());
        };
        let array = value
            .as_array()
            .ok_or_else(|| format!("definition.query.{key} must be an array"))?;
        let mut seen = std::collections::HashSet::new();
        array
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let item = value
                    .as_str()
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .ok_or_else(|| {
                        format!("definition.query.{key}[{index}] must be a non-empty string")
                    })?
                    .to_owned();
                if !seen.insert(item.clone()) {
                    return Err(format!(
                        "definition.query.{key} contains duplicate `{item}`"
                    ));
                }
                Ok(item)
            })
            .collect()
    };
    let optional_string = |key: &str| -> Result<Option<String>, String> {
        match object.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => value
                .as_str()
                .map(ToOwned::to_owned)
                .map(Some)
                .ok_or_else(|| format!("definition.query.{key} must be a string or null")),
        }
    };
    let content_type = optional_string("content_type")?;
    if let Some(value) = content_type.as_deref() {
        if !matches!(
            value,
            "note"
                | "file"
                | "annotated_file"
                | "tag_hub"
                | "journal"
                | "canvas"
                | "view_def"
                | "ckc_moodboard"
                | "ckc_character"
        ) {
            return Err(format!(
                "definition.query.content_type has unknown value `{value}`"
            ));
        }
    }
    Ok(BlockViewQuery {
        date_from: date("date_from")?,
        date_to: date("date_to")?,
        content_type,
        mime: optional_string("mime")?,
        tag_ids: string_array("tag_ids")?,
        mention_ids: string_array("mention_ids")?,
    })
}

/// Parse one VERIFIED `LoomBlock` JSON object into a [`LoomBlockRow`] (the cell-value + bucket-key +
/// title fields the sub-views read). Any malformed row rejects the complete delivery; rows are never
/// skipped or completed with invented defaults.
pub fn loom_block_row_from_json(b: &serde_json::Value) -> Result<LoomBlockRow, String> {
    let object = b
        .as_object()
        .ok_or_else(|| "block row must be an object".to_owned())?;
    let block_id = block_view_required_string(object, "block_id", "block")?;
    let _workspace_id = block_view_required_string(object, "workspace_id", "block")?;
    let content_type = block_view_required_string(object, "content_type", "block")?;
    if !matches!(
        content_type.as_str(),
        "note"
            | "file"
            | "annotated_file"
            | "tag_hub"
            | "journal"
            | "canvas"
            | "view_def"
            | "ckc_moodboard"
            | "ckc_character"
    ) {
        return Err(format!(
            "block.content_type has unknown value `{content_type}`"
        ));
    }
    let nullable_string = |key: &str| -> Result<Option<String>, String> {
        match object.get(key) {
            Some(serde_json::Value::Null) => Ok(None),
            Some(value) => value
                .as_str()
                .map(ToOwned::to_owned)
                .map(Some)
                .ok_or_else(|| format!("block.{key} must be a string or null")),
            None => Err(format!("block.{key} is required (string or null)")),
        }
    };
    let timestamp = |key: &str| -> Result<String, String> {
        let raw = block_view_required_string(object, key, "block")?;
        chrono::DateTime::parse_from_rfc3339(&raw)
            .map_err(|error| format!("block.{key} is not RFC3339: {error}"))?;
        Ok(raw)
    };
    let derived = object
        .get("derived")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "block.derived must be an object".to_owned())?;
    let count = |key: &str| -> Result<i64, String> {
        let value = derived
            .get(key)
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| format!("block.derived.{key} must be an integer"))?;
        if value < 0 {
            return Err(format!("block.derived.{key} must be non-negative"));
        }
        Ok(value)
    };
    Ok(LoomBlockRow {
        title: nullable_string("title")?,
        original_filename: nullable_string("original_filename")?,
        content_type,
        journal_date: nullable_string("journal_date")?,
        created_at: timestamp("created_at")?,
        updated_at: timestamp("updated_at")?,
        pinned: object
            .get("pinned")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| "block.pinned must be a boolean".to_owned())?,
        favorite: object
            .get("favorite")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| "block.favorite must be a boolean".to_owned())?,
        backlink_count: count("backlink_count")?,
        mention_count: count("mention_count")?,
        tag_count: count("tag_count")?,
        block_id,
    })
}

/// Parse the VERIFIED `BlockViewResults` JSON (`{kind, blocks, groups?, total_returned}`) into the
/// native projection. `blocks: []` is the canonical empty state; a missing/wrong-typed array is a
/// malformed success and therefore an error. `groups` may be omitted only because the backend
/// explicitly skips serialization for an empty vector.
pub fn results_from_json(v: &serde_json::Value) -> Result<BlockViewResults, String> {
    let object = v
        .as_object()
        .ok_or_else(|| "block-view results must be an object".to_owned())?;
    let kind_str = block_view_required_string(object, "kind", "results")?;
    parse_block_view_kind(&kind_str, "results.kind")?;
    let block_values = object
        .get("blocks")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "results.blocks must be an array".to_owned())?;
    let mut block_ids = std::collections::HashSet::new();
    let blocks = block_values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let block = loom_block_row_from_json(value)
                .map_err(|error| format!("results.blocks[{index}]: {error}"))?;
            if !block_ids.insert(block.block_id.clone()) {
                return Err(format!(
                    "results.blocks contains duplicate id `{}`",
                    block.block_id
                ));
            }
            Ok(block)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut lane_keys = std::collections::HashSet::new();
    let groups = match object.get("groups") {
        None => Vec::new(),
        Some(value) => value
            .as_array()
            .ok_or_else(|| "results.groups must be an array when present".to_owned())?
            .iter()
            .enumerate()
            .map(|(lane_index, lane)| {
                let lane = lane
                    .as_object()
                    .ok_or_else(|| format!("results.groups[{lane_index}] must be an object"))?;
                let key = block_view_required_string(
                    lane,
                    "key",
                    &format!("results.groups[{lane_index}]"),
                )?;
                if !lane_keys.insert(key.clone()) {
                    return Err(format!(
                        "results.groups contains duplicate lane key `{key}`"
                    ));
                }
                let values = lane
                    .get("blocks")
                    .and_then(serde_json::Value::as_array)
                    .ok_or_else(|| {
                        format!("results.groups[{lane_index}].blocks must be an array")
                    })?;
                let mut ids = std::collections::HashSet::new();
                let blocks = values
                    .iter()
                    .enumerate()
                    .map(|(block_index, value)| {
                        let block = loom_block_row_from_json(value).map_err(|error| {
                            format!("results.groups[{lane_index}].blocks[{block_index}]: {error}")
                        })?;
                        if !ids.insert(block.block_id.clone()) {
                            return Err(format!(
                                "results.groups[{lane_index}].blocks contains duplicate id `{}`",
                                block.block_id
                            ));
                        }
                        Ok(block)
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                Ok(BlockViewLane { key, blocks })
            })
            .collect::<Result<Vec<_>, String>>()?,
    };
    let total = object
        .get("total_returned")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "results.total_returned must be a non-negative integer".to_owned())?;
    let total_returned =
        u32::try_from(total).map_err(|_| "results.total_returned exceeds u32".to_owned())?;
    Ok(BlockViewResults {
        kind_str,
        blocks,
        groups,
        total_returned,
    })
}

/// `GET {url}` and parse the verified `BlockViewRecord` (`{block, definition}`) into a
/// [`BlockViewRecordData`]. The `block.block_id` (or the requested id) identifies the view.
async fn fetch_block_view(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    url: &str,
    requested_id: &str,
) -> Result<BlockViewRecordData, AppError> {
    let v = block_view_get_json(client, account, url).await?;
    let definition = v
        .get("definition")
        .ok_or_else(|| AppError::Parse("getBlockView response missing definition".to_owned()))
        .and_then(|value| definition_from_json(value).map_err(AppError::Parse))?;
    let view_block_id = v
        .get("block")
        .and_then(|b| b.get("block_id"))
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::Parse("getBlockView response missing block.block_id".to_owned()))?
        .to_owned();
    if view_block_id != requested_id {
        return Err(AppError::Parse(format!(
            "getBlockView identity mismatch: requested `{requested_id}`, received `{view_block_id}`"
        )));
    }
    let content_type = v
        .get("block")
        .and_then(|block| block.get("content_type"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            AppError::Parse("getBlockView response missing block.content_type".to_owned())
        })?;
    if content_type != "view_def" {
        return Err(AppError::Parse(format!(
            "getBlockView response block.content_type must be `view_def`, got `{content_type}`"
        )));
    }
    Ok(BlockViewRecordData {
        view_block_id,
        definition,
    })
}

/// `POST {url}` (body `{limit,offset}`) and parse the verified `BlockViewResults` (RISK-1: POST not GET).
async fn post_block_view_results(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    url: &str,
    body: &serde_json::Value,
) -> Result<BlockViewResults, AppError> {
    let v = block_view_post_json(client, account, url, body).await?;
    results_from_json(&v).map_err(AppError::Parse)
}

/// `POST {url}` (createBlockView body) and read the NEW view block id from the returned `BlockViewRecord`.
async fn post_create_block_view(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    url: &str,
    body: &serde_json::Value,
) -> Result<String, AppError> {
    let v = block_view_post_json(client, account, url, body).await?;
    create_block_view_id_from_json(&v).map_err(AppError::Parse)
}

/// Parse the successful create response as the same canonical `BlockViewRecord` shape used by GET.
/// A 2xx response is not success when it cannot identify a real saved-view definition.
pub fn create_block_view_id_from_json(v: &serde_json::Value) -> Result<String, String> {
    let id = v
        .get("block")
        .and_then(|b| b.get("block_id"))
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "createBlockView response missing non-empty block.block_id".to_owned())?
        .to_owned();
    let content_type = v
        .get("block")
        .and_then(|block| block.get("content_type"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "createBlockView response missing block.content_type".to_owned())?;
    if content_type != "view_def" {
        return Err(format!(
            "createBlockView response block.content_type must be `view_def`, got `{content_type}`"
        ));
    }
    let definition = v
        .get("definition")
        .ok_or_else(|| "createBlockView response missing definition".to_owned())?;
    definition_from_json(definition)
        .map_err(|error| format!("createBlockView response malformed definition: {error}"))?;
    Ok(id)
}

/// Send one block-view mutation (update/card-move) by method, treating any 2xx as success (the host
/// re-queries for the body).
async fn send_block_view_mutation(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    spec: &RequestSpec,
) -> Result<(), AppError> {
    let empty = serde_json::json!({});
    let body = spec.body.as_ref().unwrap_or(&empty);
    match spec.method {
        HttpMethod::Post => block_view_post_expect_success(client, account, &spec.url, body).await,
        HttpMethod::Patch => {
            block_view_patch_expect_success(client, account, &spec.url, body).await
        }
        _ => Err(AppError::Http(
            "block-view mutation must be POST or PATCH".to_owned(),
        )),
    }
}

/// Attach the canonical attributable identity to every saved-view request. Keeping this at the
/// execution seam preserves the pure `RequestSpec` builders used by unit/kittest proofs while the real
/// product transport is never anonymous.
fn block_view_identity(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request
        .header(HSK_HEADER_ACTOR_ID, BLOCK_VIEW_ACTOR_ID)
        .header(HSK_HEADER_ACTOR_KIND, BLOCK_VIEW_ACTOR_KIND)
        .header(
            HSK_HEADER_KERNEL_TASK_RUN_ID,
            "block-collection-view-runtime",
        )
        .header(HSK_HEADER_SESSION_RUN_ID, "block-collection-view-session")
}

/// The account session a saved-view request carries, when the client is bound to one.
type BlockViewAccount = Option<Arc<crate::local_account::AuthenticatedContext>>;

/// Execute one saved-view request with its attributable identity and bounded timeout; a bound
/// account session sends it through the canonical [`crate::local_account::AuthenticatedRequest`].
async fn block_view_send(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, AppError> {
    let request = block_view_identity(request).timeout(Duration::from_secs(5));
    match account {
        Some(context) => crate::local_account::AuthenticatedRequest::new(
            client.clone(),
            Some(context.clone()),
            request,
        )
        .send()
        .await
        .map_err(AppError::Http),
        // MT-153 C3: never send an unauthenticated Loom request.
        None => Err(AppError::Http("Account login required".to_owned())),
    }
}

async fn block_view_get_json(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    url: &str,
) -> Result<serde_json::Value, AppError> {
    let resp = block_view_send(client, account, client.get(url)).await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Http(format!(
            "GET block view non-success status {status}: {body}"
        )));
    }
    resp.json()
        .await
        .map_err(|e| AppError::Parse(e.to_string()))
}

async fn block_view_post_json(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    let resp = block_view_send(client, account, client.post(url).json(body)).await?;
    let status = resp.status();
    if !status.is_success() {
        let response_body = resp.text().await.unwrap_or_default();
        return Err(AppError::Http(format!(
            "POST block view non-success status {status}: {response_body}"
        )));
    }
    resp.json()
        .await
        .map_err(|e| AppError::Parse(e.to_string()))
}

async fn block_view_post_expect_success(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    url: &str,
    body: &serde_json::Value,
) -> Result<(), AppError> {
    let resp = block_view_send(client, account, client.post(url).json(body)).await?;
    let status = resp.status();
    if !status.is_success() {
        let response_body = resp.text().await.unwrap_or_default();
        return Err(AppError::Http(format!(
            "POST block-view mutation non-success status {status}: {response_body}"
        )));
    }
    Ok(())
}

async fn block_view_patch_expect_success(
    client: &reqwest::Client,
    account: &BlockViewAccount,
    url: &str,
    body: &serde_json::Value,
) -> Result<(), AppError> {
    let resp = block_view_send(client, account, client.patch(url).json(body)).await?;
    let status = resp.status();
    if !status.is_success() {
        let response_body = resp.text().await.unwrap_or_default();
        return Err(AppError::Http(format!(
            "PATCH block-view mutation non-success status {status}: {response_body}"
        )));
    }
    Ok(())
}

/// `POST {url}` with a JSON body and return the parsed JSON response. A non-success status or a parse
/// failure is an [`AppError`]. Used by the block-view query + create (both POST + read a body).
async fn post_json(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    post_json_expect_value_authenticated(client, account, url, body, Duration::from_secs(5)).await
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// MT-028 LoomSearchV2 client: the VERIFIED hybrid-search + save-as-view surface.
//
// Verified READ-ONLY against `src/backend/handshake_core/src/{api,storage}/loom.rs` (the MT-022..027
// lesson — bind only confirmed shapes; do NOT guess a route):
//   - POST /workspaces/:ws/loom/search-v2  (api/loom.rs route table line 294 + handler `loom_search_v2`)
//       body  `LoomSearchV2Body {query, content_type?, tag_ids?, graph_boost, limit, offset?}`
//       reply `LoomSearchV2Response {hits:[LoomSearchV2Hit{block,score,fts_rank,trgm_sim,vector_sim,
//              edge_degree,highlight}], content_type_facets: {ct->count}, semantic_available, total}`
//       (storage/loom.rs 637-712; LoomBlockContentType serializes `snake_case`, e.g. `tag_hub`).
//   - SAVE-AS-VIEW reuses the MT-027 VERIFIED createBlockView route:
//       POST /workspaces/:ws/loom/views/definitions  body `{title, definition}` -> `{block:{block_id}}`
//     The MT-028 contract's bare `/loom/views` is STALE (RISK-3 / MC-3); MT-027 proved the real route is
//     `/loom/views/definitions` and the body is `{title, definition}` (NOT `{kind, query, columns}` at
//     top level — the React `createBlockView(ws, definition, {title})` flattens to the SAME wire shape).
//     The save-as-view `definition` carries `{kind:"table", query:{content_type?}, columns:[...]}`.
//
// Mirrors the `BlockViewClient` shape: pure `*_request` builders return a [`RequestSpec`] (unit-testable
// WITHOUT a backend), and the off-thread methods deliver into `Arc<Mutex<Option<..>>>` cells the egui UI
// drains next frame (HBR-QUIET: the search HTTP call is NEVER on the UI thread). The deserialized result
// types are local serde structs whose field names match the snake_case backend JSON EXACTLY (RISK-6: a
// rename would silently null a field), modelling only the fields the panel displays.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

/// A Loom block REFERENCE returned in a search hit (open-in-place, never a content copy). Only the
/// display fields the panel renders are modelled; the backend `LoomBlock` carries more (workspace_id,
/// timestamps, derived counts) that the search surface does not need. `content_type` is a plain
/// `String` (the backend serializes the `LoomBlockContentType` enum as a `snake_case` string, e.g.
/// `"note"`, `"tag_hub"`), so the native struct never re-encodes the enum and an unknown future
/// content_type degrades to its raw string instead of a deserialize error.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct LoomSearchBlock {
    pub block_id: String,
    pub content_type: String,
    #[serde(default)]
    pub document_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

impl LoomSearchBlock {
    /// The display title: the block's own `title`, or the `block_id` as a fallback (the React parity
    /// reference renders `hit.block.title ?? hit.block.block_id`).
    pub fn display_title(&self) -> &str {
        self.title
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or(&self.block_id)
    }
}

/// One hybrid-search hit. Field names match the backend `storage::LoomSearchV2Hit` snake_case JSON
/// EXACTLY. The per-modality sub-scores (fts_rank/trgm_sim/vector_sim/edge_degree) are retained so a
/// later MT or test can prove which modality matched; the panel itself renders `score` + `highlight`.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LoomSearchV2Hit {
    pub block: LoomSearchBlock,
    pub score: f64,
    #[serde(default)]
    pub fts_rank: f64,
    #[serde(default)]
    pub trgm_sim: f64,
    #[serde(default)]
    pub vector_sim: f64,
    #[serde(default)]
    pub edge_degree: i64,
    /// ts_headline highlight with literal `<mark>…</mark>` markers; rendered as colored runs (NOT raw
    /// HTML) by [`crate::loom_search_v2::parse_highlight_segments`].
    #[serde(default)]
    pub highlight: String,
}

/// A faceted, ranked LoomSearchV2 result set. Field names match the backend `storage::LoomSearchV2Response`
/// snake_case JSON EXACTLY. `content_type_facets` keeps the backend's `BTreeMap<String,i64>` shape so the
/// facet order is deterministic before the panel re-sorts by count.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LoomSearchV2Response {
    pub hits: Vec<LoomSearchV2Hit>,
    #[serde(default)]
    pub content_type_facets: std::collections::BTreeMap<String, i64>,
    /// `true` => the semantic (pgvector kNN) modality contributed; `false` => typed keyword/trigram
    /// fallback (no embedding model configured). The status line reads this to show `(semantic on)`
    /// vs `(keyword/fuzzy only)` HONESTLY (RISK-7: never claim semantic when it is off).
    #[serde(default)]
    pub semantic_available: bool,
    #[serde(default)]
    pub total: i64,
}

/// The request body for `POST /loom/search-v2`. Matches the backend `LoomSearchV2Body` (snake_case).
/// `graph_boost` is always `1.0` and `limit` `25` for the MT-028 baseline (the React parity reference
/// sends exactly these); `content_type` is the active facet filter (omitted via `skip_serializing_if`
/// when `None`, exactly as the backend's `#[serde(default)] Option` accepts).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LoomSearchV2Body {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub graph_boost: f64,
    pub limit: u32,
    /// Backend-authoritative result offset. The baseline UI request omits zero, while callers that
    /// must exhaust an exact candidate set advance this by `limit` for each subsequent page.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub offset: u32,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

impl LoomSearchV2Body {
    /// The MT-028 baseline body: graph_boost 1.0, limit 25 (the React parity defaults), with the active
    /// facet (if any) as the `content_type` filter.
    pub fn baseline(query: impl Into<String>, content_type: Option<String>) -> Self {
        Self {
            query: query.into(),
            content_type,
            graph_boost: 1.0,
            limit: 25,
            offset: 0,
        }
    }
}

/// One-slot delivery cell for an off-thread LoomSearchV2 result (the egui UI drains it next frame).
pub type LoomSearchCell = Arc<Mutex<Option<Result<LoomSearchV2Response, String>>>>;

/// One-slot delivery cell for an off-thread save-as-view result. `Ok(block_id)` is the NEW view block
/// id (shown in the panel's view-status label); `Err(msg)` the failure string.
pub type SaveViewCell = Arc<Mutex<Option<Result<String, String>>>>;

/// REST client for the VERIFIED MT-264 LoomSearchV2 surface: the hybrid search POST and the save-results
/// -as-view POST (reusing the MT-027 createBlockView route). Drives both off the UI thread, delivering
/// into the delivery cells the egui panel drains. Speaks `serde_json` so it never depends on the
/// `handshake_core` crate.
#[derive(Clone)]
pub struct LoomSearchV2Client {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
}

impl LoomSearchV2Client {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    /// MT-153 C3: Loom search and saved-view routes run as the account record user. Bind the
    /// immutable account context; with none, every request fails with "Account login required".
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn search_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/search-v2",
            self.base_url, workspace_id
        )
    }

    fn views_definitions_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/views/definitions",
            self.base_url, workspace_id
        )
    }

    /// Pure request builder for `POST .../loom/search-v2`. The VERIFIED body is the snake_case
    /// `LoomSearchV2Body`; asserting it proves the production request construction (the spawn path below
    /// routes through this SAME builder) without a live backend.
    pub fn search_request(&self, workspace_id: &str, body: &LoomSearchV2Body) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: self.search_url(workspace_id),
            body: Some(serde_json::to_value(body).unwrap_or_default()),
        }
    }

    /// Pure request builder for the save-as-view `POST .../loom/views/definitions` (createBlockView).
    /// The VERIFIED body is `{block_id, title, definition}` where `block_id` is caller-stable across
    /// ambiguous retries and `definition = {kind:"table", query, columns}`
    /// (MT-027's proven shape; the MT-028 contract's bare `/loom/views` is stale). `active_content_type`
    /// becomes the saved view's `query.content_type` filter (omitted when `None`).
    pub fn save_view_request(
        &self,
        workspace_id: &str,
        block_id: &str,
        query_text: &str,
        active_content_type: Option<&str>,
    ) -> RequestSpec {
        let query = match active_content_type {
            Some(ct) => serde_json::json!({ "content_type": ct }),
            None => serde_json::json!({}),
        };
        let definition = serde_json::json!({
            "kind": "table",
            "query": query,
            "columns": ["title", "content_type", "updated"],
        });
        RequestSpec {
            method: HttpMethod::Post,
            url: self.views_definitions_url(workspace_id),
            body: Some(serde_json::json!({
                "block_id": block_id,
                "title": format!("Search: {}", query_text.trim()),
                "definition": definition,
            })),
        }
    }

    /// Run the hybrid search (POST) off the UI thread, delivering the parsed [`LoomSearchV2Response`]
    /// into `cell`. The egui UI thread returns immediately; the spawned tokio task does the network I/O
    /// and writes the result, which the UI drains next frame (HBR-QUIET — no UI-thread network block).
    pub fn search(&self, workspace_id: &str, body: &LoomSearchV2Body, cell: LoomSearchCell) {
        let spec = self.search_request(workspace_id, body);
        let req_body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let url = spec.url;
        self.runtime.spawn(async move {
            let result = post_loom_search_v2(&client, account, &url, &req_body)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Create the saved view (POST) off the UI thread, delivering the NEW view block id into `cell`.
    pub fn save_view(
        &self,
        workspace_id: &str,
        block_id: &str,
        query_text: &str,
        active_content_type: Option<&str>,
        cell: SaveViewCell,
    ) {
        let spec = self.save_view_request(workspace_id, block_id, query_text, active_content_type);
        let req_body = spec.body.unwrap_or_default();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let url = spec.url;
        self.runtime.spawn(async move {
            let result = post_create_block_view(&client, &account, &url, &req_body)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }
}

/// `POST {url}` (LoomSearchV2 body) and parse the verified [`LoomSearchV2Response`]. A non-success
/// status or a parse failure is an [`AppError`] (NEVER a panic; the panel shows the error string).
async fn post_loom_search_v2(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<LoomSearchV2Response, AppError> {
    let v = post_json(client, account, url, body).await?;
    serde_json::from_value(v).map_err(|e| AppError::Parse(e.to_string()))
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-029 Find-in-Files + Replace-in-Files transport (E4 Search).
//
// Three clients drive the native WorkspaceSearchPanel port, each binding a backend route VERIFIED
// READ-ONLY against the running `src/backend/handshake_core` + the React reference (api.ts / loom.rs /
// workspaces.rs / knowledge_documents.rs), NOT the MT-029 contract body (whose route names were partly
// stale — the recurring backend-shape lesson):
//
//   - SEARCH binds `GET /workspaces/{ws}/loom/graph-search` (handler `search_loom_graph` ->
//     `Vec<LoomGraphSearchResult>` carrying source_kind/result_kind/ref_id/title/excerpt/metadata/block).
//     This is what the React `searchLoomGraph()` actually calls (api.ts:1320-1341) — NOT the plain
//     `/loom/search` (handler `search_loom_blocks` -> `Vec<{block,score}>` with NO source_kind/ref_id,
//     so it cannot satisfy documentIdFromHit). Verified params (loom.rs `LoomSearchQueryParams` +
//     api.test.ts:771): q, source_kinds (comma-joined), tag_ids, mention_ids, case_sensitive,
//     whole_word, `regex` (NOT isRegex), path, limit (server-capped at 500), offset.
//   - BOOKMARKS bind `GET/PUT /workspaces/{ws}/search-bookmarks` (api/workspaces.rs:61-62,806-869). GET
//     returns `{workspace_id, bookmark_state:Option<Value>, ..}`; PUT body is `{bookmark_state:Value}`.
//     The bookmark blob (carried INSIDE bookmark_state) is `{schema_id:"hsk.workspace_search_bookmark_
//     state@1", bookmarks:[..]}` — the schema_id lives in the blob (RISK-6).
//   - RICH-DOC load binds `GET /knowledge/documents/{id}` -> `{document:{rich_document_id,doc_version,
//     title,content_json,crdt_document_id,..}, tree, code_nodes}`; save binds `PUT /knowledge/documents/
//     {id}/save` `{expected_version, content_json}` -> `{document:{doc_version,..}, save_receipt_event_id}`;
//     409 = optimistic-concurrency conflict (the MT-017/020 VERIFIED routes — NOT the contract's
//     /knowledge/rich-documents PATCH). The four `x-hsk-*` document identity headers are REQUIRED (a
//     missing one is a hard 400 / read-only 403), reusing the canonical DOC_* constants above.
//
// All follow the MT-020/028 off-thread shape: spawn on the app runtime, deliver into an
// `Arc<Mutex<Option<..>>>` cell the egui UI drains next frame (HBR-QUIET). Speaks `serde_json::Value`
// so it never depends on the `handshake_core` crate types.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

/// One graph-search hit, the native projection of the backend `LoomGraphSearchResult`. Field names
/// match the snake_case JSON EXACTLY. `metadata`/`block` are raw `serde_json::Value` so the
/// documentId-from-hit logic can read whatever keys the backend attaches without coupling to a schema.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LoomGraphSearchHit {
    pub source_kind: String,
    pub result_kind: String,
    pub ref_id: String,
    pub title: String,
    pub excerpt: String,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub block: Option<serde_json::Value>,
}

/// Identity attached to every MT-029 asynchronous completion. `epoch` changes on workspace rebind and
/// `sequence` changes per operation, so an A→B→A workspace cycle cannot accept a completion from the
/// earlier A binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindInFilesOperation {
    Search,
    Preview,
    Apply,
    BookmarkLoad,
    BookmarkSave,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindInFilesStamp {
    pub workspace_id: String,
    pub operation: FindInFilesOperation,
    pub epoch: u64,
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FindInFilesDelivery<T> {
    pub stamp: FindInFilesStamp,
    pub outcome: T,
}

pub type FindInFilesDeliveryQueue<T> =
    Arc<Mutex<std::collections::VecDeque<FindInFilesDelivery<T>>>>;

/// One-slot delivery cell for an off-thread paginated search: `Ok((hits, result_set_key, unreadable))` carries the
/// fully-paginated hit set tagged with the search-plan key it was fetched under (the stale-result
/// guard) and the number of damaged entries that are missing in it; `Err(msg)` the failure.
pub type GraphSearchCell =
    FindInFilesDeliveryQueue<Result<(Vec<LoomGraphSearchHit>, String, u64), String>>;

/// How many entries a search left out because their stored form is damaged. A backend without the number says nothing.
pub(crate) fn unreadable_entries(headers: &reqwest::header::HeaderMap) -> u64 {
    headers
        .get("x-hsk-unreadable-entries")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// The line above the results when entries are missing in them.
pub(crate) fn unreadable_entries_line(count: u64) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 entry could not be read and is not in the results.".to_owned()),
        _ => Some(format!(
            "{count} entries could not be read and are not in the results."
        )),
    }
}

/// One-slot delivery cell for an off-thread bookmark op:
/// `Ok((bookmark_state_blob, status?, event_ledger_event_id?))` carries the saved/loaded
/// `bookmark_state` blob (re-parsed by the panel), an optional operator status string, and the
/// producer-issued durable receipt. Empty-state GETs legitimately carry no receipt; successful saves
/// always carry the nonblank event-ledger id validated by [`parse_bookmark_response`].
pub type BookmarkStateCell =
    FindInFilesDeliveryQueue<Result<(serde_json::Value, Option<String>, Option<String>), String>>;

/// The match options the search transport forwards as query params (a copy of the panel's toggles, kept
/// here so backend_client does not depend on the find_in_files module).
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchMatchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub is_regex: bool,
}

/// The page size for the paginated workspace search (the React `SEARCH_PAGE_SIZE`). The backend caps a
/// single page at 500, so requesting 500 and looping until a short page is the find-all contract.
pub const SEARCH_PAGE_SIZE: u32 = 500;

/// One page of a search and the number of damaged entries that the backend left out.
async fn get_search_page(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<(serde_json::Value, u64), AppError> {
    let request = client.get(url).query(query).timeout(Duration::from_secs(5));
    let (page, headers) =
        authenticated_answer_expect_success(client, account, "GET", request).await?;
    Ok((page, unreadable_entries(&headers)))
}

fn parse_graph_search_page(v: &serde_json::Value) -> Result<Vec<LoomGraphSearchHit>, String> {
    const SOURCE_KINDS: &[&str] = &[
        "loom_block",
        "file",
        "tag_hub",
        "document",
        "symbol",
        "work_packet",
        "micro_task",
        "user_manual_page",
        "wiki_page",
    ];
    const RESULT_KINDS: &[&str] = &[
        "loom_block",
        "knowledge_entity",
        "user_manual_page",
        "wiki_page",
    ];
    let rows = v
        .as_array()
        .ok_or_else(|| "graph-search response must be an array".to_owned())?;
    rows.iter()
        .enumerate()
        .map(|(index, hit)| {
            let object = hit
                .as_object()
                .ok_or_else(|| format!("graph-search hit[{index}] must be an object"))?;
            let source_kind = object
                .get("source_kind")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    format!("graph-search hit[{index}].source_kind missing or not a string")
                })?;
            if !SOURCE_KINDS.contains(&source_kind) {
                return Err(format!(
                    "graph-search hit[{index}].source_kind is not a producer enum value"
                ));
            }
            let result_kind = object
                .get("result_kind")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    format!("graph-search hit[{index}].result_kind missing or not a string")
                })?;
            if !RESULT_KINDS.contains(&result_kind) {
                return Err(format!(
                    "graph-search hit[{index}].result_kind is not a producer enum value"
                ));
            }
            if !object
                .get("excerpt")
                .is_some_and(serde_json::Value::is_string)
            {
                return Err(format!(
                    "graph-search hit[{index}].excerpt missing or not a string"
                ));
            }
            let score = object
                .get("score")
                .and_then(serde_json::Value::as_f64)
                .ok_or_else(|| {
                    format!("graph-search hit[{index}].score missing or not a finite number")
                })?;
            if !score.is_finite() {
                return Err(format!("graph-search hit[{index}].score must be finite"));
            }
            if let Some(block) = object.get("block") {
                if !block.is_null() {
                    if !block.is_object() {
                        return Err(format!(
                            "graph-search hit[{index}].block must be absent, null, or a canonical LoomBlock object"
                        ));
                    }
                    block_to_leaf(block).map_err(|error| {
                        format!("graph-search hit[{index}].block is not canonical: {error}")
                    })?;
                }
            }
            serde_json::from_value::<LoomGraphSearchHit>(hit.clone())
                .map_err(|error| format!("graph-search hit[{index}] malformed: {error}"))
                .and_then(|parsed| {
                    if parsed.source_kind.trim().is_empty()
                        || parsed.result_kind.trim().is_empty()
                        || parsed.ref_id.trim().is_empty()
                    {
                        Err(format!(
                            "graph-search hit[{index}] has an empty identity field"
                        ))
                    } else {
                        Ok(parsed)
                    }
                })
        })
        .collect()
}

fn parse_bookmark_response(
    value: &serde_json::Value,
    expected_workspace_id: &str,
    allow_absent_state: bool,
) -> Result<(serde_json::Value, Option<String>), String> {
    let object = value
        .as_object()
        .ok_or_else(|| "search-bookmarks response must be an object".to_owned())?;
    let workspace_id = object
        .get("workspace_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            "search-bookmarks response.workspace_id missing or not a string".to_owned()
        })?;
    if workspace_id != expected_workspace_id {
        return Err(format!(
            "search-bookmarks response workspace mismatch: expected {expected_workspace_id}, got {workspace_id}"
        ));
    }
    let bookmark_state = object
        .get("bookmark_state")
        .ok_or_else(|| "search-bookmarks response.bookmark_state is missing".to_owned())?;
    if bookmark_state.is_null() {
        if !allow_absent_state {
            return Err("search-bookmarks save response.bookmark_state is null".to_owned());
        }
        for field in ["updated_at", "event_ledger_event_id"] {
            if !object.get(field).is_some_and(serde_json::Value::is_null) {
                return Err(format!(
                    "search-bookmarks empty response.{field} must be present and null"
                ));
            }
        }
        return Ok((serde_json::json!({}), None));
    }
    if !bookmark_state.is_object() {
        return Err(
            "search-bookmarks response.bookmark_state must be an object or null".to_owned(),
        );
    }
    let updated_at = object
        .get("updated_at")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "search-bookmarks response.updated_at missing or not a string".to_owned())?;
    if updated_at.trim().is_empty() {
        return Err("search-bookmarks response.updated_at must not be blank".to_owned());
    }
    let event_ledger_event_id = object
        .get("event_ledger_event_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            "search-bookmarks response.event_ledger_event_id missing or not a string".to_owned()
        })?;
    if event_ledger_event_id.trim().is_empty() {
        return Err("search-bookmarks response.event_ledger_event_id must not be blank".to_owned());
    }
    Ok((
        bookmark_state.clone(),
        Some(event_ledger_event_id.trim().to_owned()),
    ))
}

/// REST client for the VERIFIED workspace search + search-bookmark surfaces the MT-029 Find-in-Files
/// panel binds: `GET /loom/graph-search` (paginated) and `GET/PUT /search-bookmarks`.
#[derive(Clone)]
pub struct WorkspaceSearchClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
}

impl WorkspaceSearchClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
        }
    }

    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    fn graph_search_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/graph-search",
            self.base_url, workspace_id
        )
    }

    fn bookmarks_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/search-bookmarks",
            self.base_url, workspace_id
        )
    }

    /// Build the query params for ONE search page (the VERIFIED `LoomSearchQueryParams` names; note the
    /// regex param is `regex`, NOT `isRegex`). `source_kind` is omitted for the All filter (AC-4); empty
    /// tag/path filters are omitted. Split out so a unit test asserts the EXACT wire params without a
    /// backend (the spawn path routes through this same builder).
    #[allow(clippy::too_many_arguments)]
    pub fn search_page_query(
        &self,
        query: &str,
        source_kind: Option<&str>,
        tag_filter: &str,
        path_filter: &str,
        opts: SearchMatchOptions,
        offset: u32,
    ) -> Vec<(String, String)> {
        let mut params: Vec<(String, String)> = vec![
            ("q".to_owned(), query.to_owned()),
            ("limit".to_owned(), SEARCH_PAGE_SIZE.to_string()),
            ("offset".to_owned(), offset.to_string()),
        ];
        if let Some(sk) = source_kind {
            params.push(("source_kinds".to_owned(), sk.to_owned()));
        }
        let tags: Vec<&str> = tag_filter
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !tags.is_empty() {
            params.push(("tag_ids".to_owned(), tags.join(",")));
        }
        if !path_filter.trim().is_empty() {
            params.push(("path".to_owned(), path_filter.trim().to_owned()));
        }
        if opts.case_sensitive {
            params.push(("case_sensitive".to_owned(), "true".to_owned()));
        }
        if opts.whole_word {
            params.push(("whole_word".to_owned(), "true".to_owned()));
        }
        if opts.is_regex {
            params.push(("regex".to_owned(), "true".to_owned()));
        }
        params
    }

    /// Run the paginated workspace search off the UI thread, delivering `(all_hits, result_set_key, unreadable)`
    /// into `cell`. Loops `offset += 500` until a page returns `< 500` hits (the find-all contract), so
    /// a large workspace returns the WHOLE result set (the React pagination — a partial first page would
    /// silently truncate replace-all, RISK-7).
    #[allow(clippy::too_many_arguments)]
    pub fn search_paginated(
        &self,
        workspace_id: &str,
        query: &str,
        source_kind: Option<&str>,
        tag_filter: &str,
        path_filter: &str,
        opts: SearchMatchOptions,
        result_set_key: String,
        stamp: FindInFilesStamp,
        cell: GraphSearchCell,
    ) {
        let url = self.graph_search_url(workspace_id);
        let client = self.client.clone();
        let query = query.to_owned();
        let source_kind = source_kind.map(str::to_owned);
        let tag_filter = tag_filter.to_owned();
        let path_filter = path_filter.to_owned();
        let this = self.clone();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            let mut all: Vec<LoomGraphSearchHit> = Vec::new();
            let mut unreadable = 0;
            let mut offset = 0u32;
            let result = loop {
                let params = this.search_page_query(
                    &query,
                    source_kind.as_deref(),
                    &tag_filter,
                    &path_filter,
                    opts,
                    offset,
                );
                match get_search_page(&client, this.authenticated_context.clone(), &url, &params)
                    .await
                {
                    Ok((v, left_out)) => {
                        // Every page is made from the whole workspace, so the numbers are not added up.
                        unreadable = left_out.max(unreadable);
                        let page = match parse_graph_search_page(&v) {
                            Ok(page) => page,
                            Err(error) => break Err(error),
                        };
                        let page_len = page.len();
                        all.extend(page);
                        operation_handle.tick();
                        if page_len < SEARCH_PAGE_SIZE as usize {
                            break Ok((all, result_set_key, unreadable));
                        }
                        let Some(next_offset) = offset.checked_add(SEARCH_PAGE_SIZE) else {
                            break Err("graph-search pagination offset overflow".to_owned());
                        };
                        offset = next_offset;
                    }
                    Err(e) => break Err(e.to_string()),
                }
            };
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(FindInFilesDelivery {
                    stamp,
                    outcome: result,
                });
            }
        });
    }

    /// Load the saved-search bookmark state off the UI thread, delivering
    /// `(bookmark_state_blob, None, producer_receipt?)` into `cell`. An absent `bookmark_state` (no
    /// bookmarks saved yet) yields an empty blob with no receipt, never an error.
    pub fn load_bookmarks(
        &self,
        workspace_id: &str,
        stamp: FindInFilesStamp,
        cell: BookmarkStateCell,
    ) {
        let url = self.bookmarks_url(workspace_id);
        let expected_workspace_id = workspace_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            let result = crate::local_account::AuthenticatedRequest::new(
                client.clone(),
                account,
                client.get(&url),
            )
            .json()
            .await
            .map_err(|e| e.to_string())
            .and_then(|v| {
                parse_bookmark_response(&v, &expected_workspace_id, true)
                    .map(|(blob, receipt)| (blob, None, receipt))
            });
            operation_handle.tick();
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(FindInFilesDelivery {
                    stamp,
                    outcome: result,
                });
            }
        });
    }

    /// Build the bookmark-save request (`PUT /search-bookmarks` with `{bookmark_state: <blob>}`). Split
    /// out so a unit test asserts the EXACT wrapper without a backend.
    pub fn save_bookmarks_request(
        &self,
        workspace_id: &str,
        bookmark_state: serde_json::Value,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Put,
            url: self.bookmarks_url(workspace_id),
            body: Some(serde_json::json!({ "bookmark_state": bookmark_state })),
        }
    }

    /// Save the bookmark state off the UI thread, delivering
    /// `(saved_blob, Some(status), Some(event_ledger_event_id))` into `cell`. The saved blob and durable
    /// receipt are re-read from the PUT response so the panel renders canonical persisted state and can
    /// attribute the terminal mutation after a workspace rebind.
    pub fn save_bookmarks(
        &self,
        workspace_id: &str,
        bookmark_state: serde_json::Value,
        status: String,
        stamp: FindInFilesStamp,
        cell: BookmarkStateCell,
    ) {
        let spec = self.save_bookmarks_request(workspace_id, bookmark_state.clone());
        let body = spec.body.unwrap_or_default();
        let expected_workspace_id = workspace_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            let result = crate::local_account::AuthenticatedRequest::new(
                client.clone(),
                account,
                client.put(&spec.url).json(&body),
            )
            .json()
            .await
            .map_err(|e| e.to_string())
            .and_then(|v| {
                parse_bookmark_response(&v, &expected_workspace_id, false)
                    .map(|(blob, receipt)| (blob, Some(status), receipt))
            });
            operation_handle.tick();
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(FindInFilesDelivery {
                    stamp,
                    outcome: result,
                });
            }
        });
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// MT-029 rich-document load + save transport for the replace pipeline. Reuses the MT-020 VERIFIED
// `/knowledge/documents/{id}` + `/save` routes + the four required identity headers. The preview +
// apply orchestration (load each doc, walk content_json, save with expected_version, 409-no-overwrite,
// partial-failure receipts) is owned by the find_in_files module; this client provides the raw load +
// save primitives the module's off-thread pipeline calls.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

/// A loaded rich document's verified fields the native editor consumes.
#[derive(Debug, Clone, PartialEq)]
pub struct RichDocBody {
    pub document_id: String,
    pub block_id: Option<String>,
    pub workspace_id: String,
    pub doc_version: u64,
    pub title: String,
    pub content_json: serde_json::Value,
    pub crdt_document_id: Option<String>,
    pub authority_label: String,
    pub owner_actor_kind: Option<String>,
    pub owner_actor_id: Option<String>,
    pub project_ref: Option<String>,
    pub folder_ref: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl RichDocBody {
    /// Read the fields of a `document` the server answered with.
    pub fn from_document(doc: &serde_json::Value) -> Result<Self, AppError> {
        Ok(Self {
            document_id: required_doc_string(doc, "rich_document_id")?,
            block_id: optional_doc_string(doc, "block_id")?,
            workspace_id: required_doc_string(doc, "workspace_id")?,
            doc_version: required_doc_u64(doc, "doc_version")?,
            title: required_doc_string(doc, "title")?,
            content_json: required_doc_value(doc, "content_json")?,
            crdt_document_id: optional_doc_string(doc, "crdt_document_id")?,
            authority_label: required_doc_string(doc, "authority_label")?,
            owner_actor_kind: optional_doc_string(doc, "owner_actor_kind")?,
            owner_actor_id: optional_doc_string(doc, "owner_actor_id")?,
            project_ref: optional_doc_string(doc, "project_ref")?,
            folder_ref: optional_doc_string(doc, "folder_ref")?,
            created_at: required_doc_string(doc, "created_at")?,
            updated_at: required_doc_string(doc, "updated_at")?,
        })
    }
}

fn required_doc_string(doc: &serde_json::Value, field: &str) -> Result<String, AppError> {
    doc.get(field)
        .and_then(|x| x.as_str())
        .map(str::to_owned)
        .ok_or_else(|| AppError::Parse(format!("document.{field} missing or not a string")))
}

fn optional_doc_string(doc: &serde_json::Value, field: &str) -> Result<Option<String>, AppError> {
    match doc.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| AppError::Parse(format!("document.{field} is not a string/null"))),
    }
}

fn required_doc_u64(doc: &serde_json::Value, field: &str) -> Result<u64, AppError> {
    doc.get(field)
        .and_then(|x| x.as_u64())
        .ok_or_else(|| AppError::Parse(format!("document.{field} missing or not a u64")))
}

fn required_doc_value(doc: &serde_json::Value, field: &str) -> Result<serde_json::Value, AppError> {
    doc.get(field)
        .cloned()
        .ok_or_else(|| AppError::Parse(format!("document.{field} missing")))
}

/// The outcome of one document save: the receipt event id, or a typed conflict / error.
#[derive(Debug, Clone, PartialEq)]
pub enum DocSaveOutcome {
    /// 200: the save committed; carries the `save_receipt_event_id`.
    Saved(String),
    /// 200: content committed, but EventLedger receipt append failed or returned no usable id.
    CommittedWithoutReceipt { receipt_error: Option<String> },
    /// 409: the document changed since preview — NOT overwritten (RISK-2 data-loss control).
    Conflict,
    /// A non-409 failure (network / server / schema).
    Failed(String),
}

/// Fold the per-document `(document_id, outcome)` results of the apply pipeline into the typed
/// [`crate::find_in_files::ReplaceDelivery`] (RISK-1/MC-1). PURE so the partial-failure receipt-
/// preservation control is unit-provable without a live backend: every `Saved` receipt seen BEFORE the
/// first `Conflict`/`Failed` is preserved in `AppliedPartial`; an all-`Saved` run yields `Applied`.
/// `plan_count` is the original number of plans (carried for the success status line).
pub fn fold_apply_outcomes(
    outcomes: &[(String, DocSaveOutcome)],
    plans: &[crate::find_in_files::ReplacementPlan],
) -> crate::find_in_files::ReplaceDelivery {
    let mut receipts: Vec<String> = Vec::new();
    let mut audit_receipts = Vec::new();
    let mut failure: Option<String> = None;
    for (index, (document_id, outcome)) in outcomes.iter().enumerate() {
        let plan = plans
            .get(index)
            .filter(|plan| plan.document_id == *document_id);
        let before_sha256 = plan
            .map(|plan| plan.before_sha256.clone())
            .unwrap_or_default();
        let after_sha256 = plan
            .map(|plan| plan.after_sha256.clone())
            .unwrap_or_default();
        match outcome {
            DocSaveOutcome::Saved(receipt) => {
                receipts.push(receipt.clone());
                audit_receipts.push(crate::find_in_files::ReplaceAuditReceipt {
                    document_id: document_id.clone(),
                    before_sha256,
                    after_sha256,
                    outcome: crate::find_in_files::ReplaceAuditOutcome::Saved,
                    save_receipt_event_id: Some(receipt.clone()),
                    error: None,
                });
            }
            DocSaveOutcome::CommittedWithoutReceipt { receipt_error } => {
                audit_receipts.push(crate::find_in_files::ReplaceAuditReceipt {
                    document_id: document_id.clone(),
                    before_sha256,
                    after_sha256,
                    outcome: crate::find_in_files::ReplaceAuditOutcome::CommittedWithoutReceipt,
                    save_receipt_event_id: None,
                    error: receipt_error.clone().or_else(|| {
                        Some("document committed without a save receipt event id".to_owned())
                    }),
                });
            }
            DocSaveOutcome::Conflict => {
                let error = format!(
                    "Document {document_id} changed since preview (version conflict); not overwritten."
                );
                audit_receipts.push(crate::find_in_files::ReplaceAuditReceipt {
                    document_id: document_id.clone(),
                    before_sha256,
                    after_sha256,
                    outcome: crate::find_in_files::ReplaceAuditOutcome::Conflict,
                    save_receipt_event_id: None,
                    error: Some(error.clone()),
                });
                failure = Some(error);
                break;
            }
            DocSaveOutcome::Failed(msg) => {
                let error = format!("Save of {document_id} failed: {msg}");
                audit_receipts.push(crate::find_in_files::ReplaceAuditReceipt {
                    document_id: document_id.clone(),
                    before_sha256,
                    after_sha256,
                    outcome: crate::find_in_files::ReplaceAuditOutcome::Failed,
                    save_receipt_event_id: None,
                    error: Some(error.clone()),
                });
                failure = Some(error);
                break;
            }
        }
    }
    match failure {
        // RISK-1/MC-1: a partial failure preserves the receipts already collected.
        Some(error) => crate::find_in_files::ReplaceDelivery::AppliedPartial {
            receipts,
            audit_receipts,
            error,
        },
        None => crate::find_in_files::ReplaceDelivery::Applied {
            receipts,
            audit_receipts,
            plan_count: plans.len(),
        },
    }
}

/// Convert a cooperatively cancelled prefix into its truthful delivery. Every completed outcome is
/// folded first, so committed saves and committed-without-receipt rows remain visible; a terminal
/// conflict/failure still wins over a concurrent cancel request.
fn fold_cancelled_apply_outcomes(
    outcomes: &[(String, DocSaveOutcome)],
    plans: &[crate::find_in_files::ReplacementPlan],
) -> crate::find_in_files::ReplaceDelivery {
    let processed_plan_count = outcomes.len().min(plans.len());
    let folded = fold_apply_outcomes(outcomes, &plans[..processed_plan_count]);
    match folded {
        crate::find_in_files::ReplaceDelivery::Applied {
            receipts,
            audit_receipts,
            ..
        } => crate::find_in_files::ReplaceDelivery::Cancelled {
            receipts,
            audit_receipts,
            skipped_plan_count: plans.len().saturating_sub(processed_plan_count),
        },
        terminal => terminal,
    }
}

/// The typed delivery the find_in_files replace pipeline emits. Kept as a `serde_json::Value`-free
/// enum so the module's `ReplaceDelivery` can be built from it without backend_client depending on the
/// module. (The module defines its own `ReplaceDelivery`; this is the transport-level result feeding it
/// via the closure the module passes — see `RichDocClient::preview_replace`/`apply_plans`.)
pub type FindReplaceCell = FindInFilesDeliveryQueue<crate::find_in_files::ReplaceDelivery>;

/// REST client for the VERIFIED rich-document load + save routes the MT-029 replace pipeline drives.
#[derive(Clone)]
pub struct RichDocClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    session_run_id: String,
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
}

impl RichDocClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            // Share the ONE process-wide pool rather than minting an independent connection pool/TLS
            // stack: load/save now delegate to the consolidated MT-037 client (see `load_document` /
            // `save_document`), so the find/replace pipeline and the editor client share one transport.
            authenticated_context: None,
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            session_run_id: format!("native-editor-fif-{}", std::process::id()),
        }
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The consolidated MT-037 client bound to the SAME shared pool + base URL. load/save delegate
    /// through this so there is exactly ONE document load/save wire path with ONE conflict semantic
    /// (the REUSE-NOT-DUPLICATE gate): `RichDocClient` no longer forks its own load/save transport.
    fn consolidated(&self) -> crate::backend::knowledge_documents::KnowledgeDocumentsClient {
        crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_client(
            self.client.clone(),
            self.base_url.clone(),
        )
        .with_optional_authenticated_context(self.authenticated_context.clone())
    }

    /// Run the PREVIEW pipeline off the UI thread: for each `document_id`, load the doc, walk its
    /// content_json with `regex`/`replacement`/`opts`, and accumulate a [`crate::find_in_files::
    /// ReplacementPlan`] for every doc with >= 1 match. Delivers a `ReplaceDelivery::Preview{plans,key}`
    /// (or `PreviewError`) into `cell`. A load failure aborts with `PreviewError` (no partial preview).
    #[allow(clippy::too_many_arguments)]
    pub fn preview_replace(
        &self,
        workspace_id: &str,
        document_ids: Vec<String>,
        regex: regex::Regex,
        replacement: String,
        opts: crate::find_in_files::MatchOptions,
        key: String,
        stamp: FindInFilesStamp,
        cell: FindReplaceCell,
    ) {
        let workspace_id = workspace_id.to_owned();
        let this = self.clone();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            let mut plans = Vec::new();
            let mut error: Option<String> = None;
            for document_id in &document_ids {
                match this.load_document(document_id).await {
                    Ok(doc) => {
                        operation_handle.tick();
                        if doc.document_id != *document_id {
                            error = Some(format!(
                                "Replace preview rejected document identity mismatch: requested {document_id}, loaded {}",
                                doc.document_id
                            ));
                            break;
                        }
                        if doc.workspace_id != workspace_id {
                            error = Some(format!(
                                "Replace preview rejected cross-workspace document {document_id}: expected workspace {workspace_id}, loaded {}",
                                doc.workspace_id
                            ));
                            break;
                        }
                        let replaced = crate::find_in_files::replace_in_content(
                            &doc.content_json,
                            &regex,
                            &replacement,
                            opts,
                        );
                        if replaced.count == 0 {
                            continue;
                        }
                        let before_sha256 =
                            crate::find_in_files::content_json_sha256(&doc.content_json);
                        let after_sha256 =
                            crate::find_in_files::content_json_sha256(&replaced.content);
                        plans.push(crate::find_in_files::ReplacementPlan {
                            workspace_id: doc.workspace_id,
                            document_id: doc.document_id,
                            title: doc.title,
                            expected_version: doc.doc_version,
                            content_json_after: replaced.content,
                            before_sha256,
                            after_sha256,
                            crdt_document_id: doc.crdt_document_id,
                            match_count: replaced.count,
                            before_preview: replaced.before_preview,
                            after_preview: replaced.after_preview,
                            match_previews: replaced.match_previews,
                        });
                    }
                    Err(e) => {
                        error = Some(format!("Replace preview failed: {e}"));
                        break;
                    }
                }
            }
            let delivery = match error {
                Some(msg) => crate::find_in_files::ReplaceDelivery::PreviewError(msg),
                None => crate::find_in_files::ReplaceDelivery::Preview { plans, key },
            };
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(FindInFilesDelivery {
                    stamp,
                    outcome: delivery,
                });
            }
        });
    }

    /// Run the APPLY pipeline off the UI thread: save each plan with its captured `expected_version`
    /// (optimistic concurrency). On a 409 or error, STOP but PRESERVE the receipts already collected
    /// (RISK-1/MC-1 — never a silent partial loss): delivers `AppliedPartial{receipts,error}`. On full
    /// success delivers `Applied{receipts,plan_count}`. The fold from per-document outcomes to the typed
    /// delivery lives in the pure [`fold_apply_outcomes`] so MC-1 is unit-provable without a backend.
    pub fn apply_plans(
        &self,
        workspace_id: &str,
        plans: Vec<crate::find_in_files::ReplacementPlan>,
        stamp: FindInFilesStamp,
        cell: FindReplaceCell,
        cancel: Arc<AtomicBool>,
    ) {
        let workspace_id = workspace_id.to_owned();
        let this = self.clone();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            // Save sequentially, capturing each (document_id, outcome) and STOPPING at the first
            // non-success so a since-edited later doc is never overwritten on a stale plan. The break is
            // realized inside the pure fold below by feeding outcomes only up to (and including) the first
            // failure.
            let mut outcomes: Vec<(String, DocSaveOutcome)> = Vec::with_capacity(plans.len());
            for plan in &plans {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                if plan.workspace_id != workspace_id {
                    outcomes.push((
                        plan.document_id.clone(),
                        DocSaveOutcome::Failed(format!(
                            "replacement plan workspace mismatch: expected {workspace_id}, plan carries {}",
                            plan.workspace_id
                        )),
                    ));
                    break;
                }
                let loaded = match this.load_document(&plan.document_id).await {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        outcomes.push((
                            plan.document_id.clone(),
                            DocSaveOutcome::Failed(format!(
                                "pre-save workspace revalidation failed: {error}"
                            )),
                        ));
                        break;
                    }
                };
                operation_handle.tick();
                if loaded.document_id != plan.document_id || loaded.workspace_id != workspace_id {
                    outcomes.push((
                        plan.document_id.clone(),
                        DocSaveOutcome::Failed(format!(
                            "pre-save authority mismatch: expected {workspace_id}/{}, loaded {}/{}",
                            plan.document_id,
                            loaded.workspace_id,
                            loaded.document_id
                        )),
                    ));
                    break;
                }
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let outcome = this
                    .save_document(
                        &plan.document_id,
                        &plan.content_json_after,
                        plan.expected_version,
                    )
                    .await;
                operation_handle.tick();
                let is_terminal = matches!(
                    outcome,
                    DocSaveOutcome::Conflict | DocSaveOutcome::Failed(_)
                );
                outcomes.push((plan.document_id.clone(), outcome));
                if is_terminal {
                    break;
                }
            }
            let delivery = if cancel.load(Ordering::Acquire) && outcomes.len() < plans.len() {
                fold_cancelled_apply_outcomes(&outcomes, &plans)
            } else {
                fold_apply_outcomes(&outcomes, &plans)
            };
            if let Ok(mut queue) = cell.lock() {
                queue.push_back(FindInFilesDelivery {
                    stamp,
                    outcome: delivery,
                });
            }
        });
    }

    /// `GET /knowledge/documents/{id}` -> the verified `{document:{..}}` body, narrowed into a
    /// [`RichDocBody`] for the native editor. DELEGATES to the consolidated MT-037 client (ONE wire
    /// load path — the REUSE-NOT-DUPLICATE gate); the rich [`crate::backend::knowledge_documents::
    /// DocumentLoadResponse`] is narrowed here to the fields the editor/runtime consumes. A non-success
    /// status or parse failure is an [`AppError`].
    pub async fn load_document(&self, document_id: &str) -> Result<RichDocBody, AppError> {
        let headers = crate::backend::knowledge_documents::HskDocumentHeaders::for_operator(
            self.session_run_id.clone(),
            document_id,
        );
        let resp = self
            .consolidated()
            .load_document(&headers, document_id)
            .await
            .map_err(|e| AppError::Http(e.to_string()))?;
        RichDocBody::from_document(&resp.document)
    }

    /// Whether the backend says that this document does not exist or may not be read. Any other failure
    /// says nothing about the document, and neither does a refusal of a login that has ended.
    pub async fn document_is_gone(&self, document_id: &str) -> bool {
        use crate::backend::knowledge_documents::{HskDocumentHeaders, KnowledgeDocumentsError};
        let headers = HskDocumentHeaders::for_operator(self.session_run_id.clone(), document_id);
        match self.consolidated().load_document(&headers, document_id).await {
            Err(KnowledgeDocumentsError::NotFound(_)) => true,
            Err(KnowledgeDocumentsError::Forbidden(_)) => match &self.authenticated_context {
                Some(login) => {
                    crate::local_account::current_session(&self.client, &self.base_url, login).await == Ok(true)
                }
                None => false,
            },
            _ => false,
        }
    }

    /// `PUT /knowledge/documents/{id}/save` with `{expected_version, content_json}` -> the
    /// [`DocSaveOutcome`]. DELEGATES to the consolidated MT-037 client (ONE wire save path with ONE
    /// conflict semantic — the REUSE-NOT-DUPLICATE gate): a 200 returns the `save_receipt_event_id`;
    /// the consolidated [`crate::backend::knowledge_documents::KnowledgeDocumentsError::SaveConflict`]
    /// (409) maps to [`DocSaveOutcome::Conflict`] (NEVER an overwrite — so the find/replace pipeline's
    /// `AppliedPartial` / [`fold_apply_outcomes`] receipt-preservation control is unchanged); any other
    /// failure is [`DocSaveOutcome::Failed`].
    pub async fn save_document(
        &self,
        document_id: &str,
        content_json: &serde_json::Value,
        expected_version: u64,
    ) -> DocSaveOutcome {
        let headers = crate::backend::knowledge_documents::HskDocumentHeaders::for_operator(
            self.session_run_id.clone(),
            document_id,
        );
        let body = crate::backend::knowledge_documents::SaveDocumentRequest {
            // The replace pipeline carries `expected_version` as a u64; the backend optimistic-
            // concurrency token is an i64. Versions are small non-negative monotone counters, so the
            // saturating cast is lossless in practice and never produces a negative token.
            expected_version: i64::try_from(expected_version).unwrap_or(i64::MAX),
            content_json: content_json.clone(),
            crdt_document_id: None,
            crdt_snapshot_id: None,
            promotion_receipt_event_id: None,
        };
        match self
            .consolidated()
            .save_document(&headers, document_id, &body)
            .await
        {
            Ok(saved) => match saved
                .save_receipt_event_id
                .filter(|receipt| !receipt.trim().is_empty())
            {
                Some(receipt) => DocSaveOutcome::Saved(receipt),
                None => DocSaveOutcome::CommittedWithoutReceipt {
                    receipt_error: saved.receipt_error,
                },
            },
            Err(crate::backend::knowledge_documents::KnowledgeDocumentsError::SaveConflict {
                ..
            }) => DocSaveOutcome::Conflict,
            Err(e) => DocSaveOutcome::Failed(e.to_string()),
        }
    }
}

/// Save backend used by the mounted Notes editor when a document has been opened through the running
/// shell. It adapts the MT-020 [`SaveBackend`](crate::rich_editor::save::save_manager::SaveBackend)
/// state machine onto the consolidated MT-037 `/knowledge/documents/*` client, so the app path and the
/// find/replace `RichDocClient` path share the same route/header construction instead of drifting.
#[derive(Clone)]
pub struct RichDocSaveBackend {
    client: crate::backend::knowledge_documents::KnowledgeDocumentsClient,
    session_run_id: String,
    /// The server-issued session identity that the canonical receipt persists.  The request keeps
    /// its per-save run id, while a native `document_saved` claim must carry this immutable receipt
    /// identity for the Flight Recorder's receipt check.
    receipt_session_id: Option<String>,
    actor_id: String,
}

impl RichDocSaveBackend {
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        Self {
            // This constructor is mounted by `HandshakeApp` with its configured backend URL, so it is a
            // production transport even though the URL is injectable. Keep the injectable URL while
            // retaining the process-wide bounded pool; `KnowledgeDocumentsClient::with_base_url` remains
            // the isolated fresh-pool seam for its direct HTTP tests.
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_client(
                shared_http_client(),
                base_url,
            ),
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
            receipt_session_id: None,
            actor_id: crate::backend_client::DOC_ACTOR_ID.to_owned(),
        }
    }

    pub fn production() -> Self {
        Self {
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::production(),
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
            receipt_session_id: None,
            actor_id: crate::backend_client::DOC_ACTOR_ID.to_owned(),
        }
    }

    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.receipt_session_id = context.as_ref().map(|context| context.session_id.clone());
        self.client = self.client.with_optional_authenticated_context(context);
        self
    }

    /// Production transport with an explicit operator/agent identity. Parallel mounted hosts use this
    /// so canonical save receipts remain attributable instead of collapsing onto one process constant.
    pub fn new_with_actor(base_url: impl Into<String>, actor_id: impl Into<String>) -> Self {
        let mut backend = Self::new(base_url);
        backend.actor_id = actor_id.into();
        backend
    }

    fn headers(
        &self,
        document_id: &str,
    ) -> crate::backend::knowledge_documents::HskDocumentHeaders {
        crate::backend::knowledge_documents::HskDocumentHeaders {
            actor_id: self.actor_id.clone(),
            kernel_task_run_id: format!("native-editor-doc-{document_id}"),
            session_run_id: self.session_run_id.clone(),
            actor_kind: Some(crate::backend_client::DOC_ACTOR_KIND.to_owned()),
            correlation_id: Some(format!(
                "native-editor-save-{document_id}-{}",
                self.session_run_id
            )),
        }
    }
}

impl crate::rich_editor::save::save_manager::SaveBackend for RichDocSaveBackend {
    fn load_document(
        &self,
        document_id: &str,
    ) -> crate::rich_editor::save::save_manager::RecoveryLoadFuture {
        let client = self.client.clone();
        let headers = self.headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            client
                .load_document(&headers, &document_id)
                .await
                .map_err(doc_error_to_save_error)
        })
    }

    fn save_document(
        &self,
        document_id: &str,
        content_json: serde_json::Value,
        expected_version: u64,
    ) -> crate::rich_editor::save::save_manager::SaveFuture {
        let fallback_client = self.client.clone();
        let headers = self.headers(document_id);
        let receipt_session_id = self.receipt_session_id.clone();
        let read_headers = headers.clone();
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let client = fallback_client;
            let body = crate::backend::knowledge_documents::SaveDocumentRequest {
                expected_version: i64::try_from(expected_version).unwrap_or(i64::MAX),
                content_json,
                crdt_document_id: None,
                crdt_snapshot_id: None,
                promotion_receipt_event_id: None,
            };
            match client.save_document(&headers, &document_id, &body).await {
                Ok(resp) => {
                    let document = rich_doc_load_from_value(
                        resp.document,
                        &document_id,
                        expected_version.saturating_add(1),
                    );
                    Ok(crate::rich_editor::save::save_manager::RichDocSaveResult {
                        document,
                        backlinks_persisted: resp.backlinks_persisted,
                        backlinks_error: resp.backlinks_error,
                        backlinks_skipped_reason: resp.backlinks_skipped_reason,
                        save_receipt_event_id: resp.save_receipt_event_id,
                        attribution: Some(
                            crate::rich_editor::save::save_manager::SaveAttribution {
                                actor_id: headers.actor_id,
                                actor_kind: headers.actor_kind.unwrap_or_default(),
                                kernel_task_run_id: headers.kernel_task_run_id,
                                session_run_id: receipt_session_id
                                    .unwrap_or(headers.session_run_id),
                                correlation_id: headers.correlation_id,
                            },
                        ),
                    })
                }
                Err(
                    crate::backend::knowledge_documents::KnowledgeDocumentsError::SaveConflict {
                        ..
                    },
                ) => {
                    let server = match client.load_document(&read_headers, &document_id).await {
                        Ok(resp) => rich_doc_load_from_value(
                            resp.document,
                            &document_id,
                            expected_version.saturating_add(1),
                        ),
                        Err(_) => crate::rich_editor::save::save_manager::RichDocLoad {
                            rich_document_id: document_id.clone(),
                            doc_version: expected_version.saturating_add(1),
                            title: String::new(),
                            content_json: None,
                            updated_at: None,
                        },
                    };
                    Err(
                        crate::rich_editor::save::save_manager::SaveError::VersionConflict(
                            Box::new(server),
                        ),
                    )
                }
                Err(e) => Err(doc_error_to_save_error(e)),
            }
        })
    }
}

fn rich_doc_load_from_value(
    value: serde_json::Value,
    fallback_document_id: &str,
    fallback_version: u64,
) -> crate::rich_editor::save::save_manager::RichDocLoad {
    serde_json::from_value(value).unwrap_or_else(|_| {
        crate::rich_editor::save::save_manager::RichDocLoad {
            rich_document_id: fallback_document_id.to_owned(),
            doc_version: fallback_version,
            title: String::new(),
            content_json: None,
            updated_at: None,
        }
    })
}

fn doc_error_to_save_error(
    error: crate::backend::knowledge_documents::KnowledgeDocumentsError,
) -> crate::rich_editor::save::save_manager::SaveError {
    use crate::backend::knowledge_documents::KnowledgeDocumentsError as E;
    use crate::rich_editor::save::save_manager::SaveError;
    match error {
        E::Transport(msg) => SaveError::Network(msg),
        E::BadRequest(msg) => SaveError::SchemaRejected(msg),
        E::Forbidden(msg) => SaveError::Server(403, msg),
        E::NotFound(msg) => SaveError::Server(404, msg),
        E::Server(msg) => SaveError::Server(500, msg),
        E::UnexpectedStatus { status, body } => SaveError::Server(status, body),
        E::Parse(msg) => SaveError::Server(200, msg),
        E::BatchTooLarge { len, max } => {
            SaveError::SchemaRejected(format!("batch too large: {len} operations (max {max})"))
        }
        E::BatchEmpty => SaveError::SchemaRejected("batch is empty".to_owned()),
        E::TitleAmbiguous { detail } => SaveError::Server(409, detail),
        E::SaveConflict { .. } => SaveError::Server(409, "unexpected save conflict".to_owned()),
    }
}

/// Draft backend paired with [`RichDocSaveBackend`]. It reuses the same consolidated document client
/// for `GET`/`PUT`/`DELETE /draft`, preserving MT-020 recovery while keeping MT-099's authoritative
/// save proof distinct from draft writes.
#[derive(Clone)]
pub struct RichDocDraftBackend {
    client: crate::backend::knowledge_documents::KnowledgeDocumentsClient,
    session_run_id: String,
}

impl RichDocDraftBackend {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            // Draft autosave is mounted beside `RichDocSaveBackend`; it must carry the same bounded
            // connect/request policy instead of turning an injectable production URL into an unbounded
            // private client.
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_client(
                shared_http_client(),
                base_url,
            ),
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
        }
    }

    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.client = self.client.with_optional_authenticated_context(context);
        self
    }

    fn headers(
        &self,
        document_id: &str,
    ) -> crate::backend::knowledge_documents::HskDocumentHeaders {
        crate::backend::knowledge_documents::HskDocumentHeaders::for_operator(
            self.session_run_id.clone(),
            document_id,
        )
    }
}

impl crate::rich_editor::save::draft_manager::DraftBackend for RichDocDraftBackend {
    fn load_draft(
        &self,
        document_id: &str,
    ) -> crate::rich_editor::save::draft_manager::DraftLoadFuture {
        let client = self.client.clone();
        let headers = self.headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let resp = client
                .load_document_draft(&headers, &document_id)
                .await
                .map_err(doc_error_to_draft_error)?;
            let draft = match resp.draft {
                Some(value) if !value.is_null() => serde_json::from_value(value).ok(),
                _ => None,
            };
            Ok(
                crate::rich_editor::save::draft_manager::RichDocumentDraftLoad {
                    current_doc_version: u64::try_from(resp.current_doc_version).unwrap_or(0),
                    draft,
                },
            )
        })
    }

    fn upsert_draft(
        &self,
        document_id: &str,
        base_doc_version: u64,
        base_content_sha256: String,
        content_json: serde_json::Value,
    ) -> crate::rich_editor::save::draft_manager::DraftWriteFuture {
        let client = self.client.clone();
        let headers = self.headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let body = crate::backend::knowledge_documents::UpsertDraftRequest {
                base_doc_version: i64::try_from(base_doc_version).unwrap_or(i64::MAX),
                base_content_sha256,
                content_json,
            };
            client
                .upsert_document_draft(&headers, &document_id, &body)
                .await
                .map(|_| ())
                .map_err(doc_error_to_draft_error)
        })
    }

    fn clear_draft(
        &self,
        document_id: &str,
    ) -> crate::rich_editor::save::draft_manager::DraftWriteFuture {
        let client = self.client.clone();
        let headers = self.headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            client
                .clear_document_draft(&headers, &document_id)
                .await
                .map(|_| ())
                .map_err(doc_error_to_draft_error)
        })
    }
}

fn doc_error_to_draft_error(
    error: crate::backend::knowledge_documents::KnowledgeDocumentsError,
) -> crate::rich_editor::save::draft_manager::DraftError {
    use crate::backend::knowledge_documents::KnowledgeDocumentsError as E;
    use crate::rich_editor::save::draft_manager::DraftError;
    match error {
        E::Transport(msg) => DraftError::Network(msg),
        E::BadRequest(msg) => DraftError::Server(400, msg),
        E::Forbidden(msg) => DraftError::Server(403, msg),
        E::NotFound(msg) => DraftError::Server(404, msg),
        E::SaveConflict { .. } => DraftError::Server(409, "draft conflict".to_owned()),
        E::Server(msg) => DraftError::Server(500, msg),
        E::UnexpectedStatus { status, body } => DraftError::Server(status, body),
        E::Parse(msg) => DraftError::Server(200, msg),
        E::BatchTooLarge { len, max } => DraftError::Server(
            400,
            format!("batch too large: {len} operations (max {max})"),
        ),
        E::BatchEmpty => DraftError::Server(400, "batch is empty".to_owned()),
        E::TitleAmbiguous { detail } => DraftError::Server(409, detail),
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-033 (E5 — CKC embeds / drag-in): the atelier read surface the AtelierSidePanel loads.
//
// VERIFIED READ-ONLY against the REAL running backend (`src/backend/handshake_core/src/api/atelier.rs`,
// WP-KERNEL-005), NOT taken from the MT contract body:
//   - GET /atelier/intake/batches                 -> Vec<{batch_id(uuid), source_label, source_ref,
//                                                          mode, status, created_at_utc, ...}>
//   - GET /atelier/intake/batches/{batch_id}/items -> { lane_counts, items:[{item_id(uuid), file_name,
//                                                          source_path, lane, byte_len}] }
//   - GET /atelier/command-corpus                  -> Vec<{entry_id(uuid), action_id, owner,
//                                                          execution_class, foreground_flag,
//                                                          manual_anchor}>
// These three reads are the ONLY atelier endpoints the side panel needs (the contract's two list reads +
// the per-batch items read used to expand a batch into draggable item rows). No backend edit; a gap is a
// typed blocker. Follows the MT-020/021/023/026 off-thread shape: spawn on the app's tokio runtime,
// deliver the parsed projection into an `Arc<Mutex<Option<Result<..>>>>` the egui UI thread drains next
// frame (HBR-QUIET — the render thread is NEVER blocked on the network). Speaks `serde_json::Value` so it
// never depends on the `handshake_core` crate's types.
// ═════════════════════════════════════════════════════════════════════════════════════════════════

/// One intake batch row the AtelierSidePanel lists (the verified subset of `IntakeBatchResponse`). The
/// `batch_id` is the path arg for the items read; `source_label` is the row label; `status` is a muted
/// chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierBatchRow {
    pub batch_id: String,
    pub source_label: String,
    pub status: String,
}

/// One intake item row inside an expanded batch (the verified subset of `IntakeItemResponse`). The
/// `item_id` is the atelier item id used as the embed `refValue`; `file_name` is the draggable row label;
/// `source_path` is the thumbnail/path hint the contract asks the row to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierItemRow {
    pub item_id: String,
    pub file_name: String,
    pub source_path: String,
    pub lane: String,
    pub loom_block_id: Option<String>,
}

/// One command-corpus entry row (the verified subset of `CommandCorpusEntryResponse`). `action_id` is the
/// row label; `owner` + `execution_class` are muted detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCorpusRow {
    pub entry_id: String,
    pub action_id: String,
    pub owner: String,
    pub execution_class: String,
}

/// The externally-meaningful result of one atelier side-panel load: the batches + the command corpus
/// (the two top-level sections). Items are loaded per-batch on demand via [`AtelierClient::fetch_items`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierSidePanelData {
    pub batches: Vec<AtelierBatchRow>,
    pub corpus: Vec<AtelierCorpusRow>,
    /// Loaded on its own: an error here leaves the batches and the corpus usable.
    pub characters: Result<Vec<AtelierCharacterRow>, String>,
}

/// FIFO deliveries for off-thread side-panel loads. A queue is required because a slower stale request
/// may finish after the newest request but before the UI polls; a one-slot cell would let it overwrite
/// the newer completion before generation filtering can run.
pub type AtelierSidePanelCell =
    Arc<Mutex<std::collections::VecDeque<(u64, Result<AtelierSidePanelData, String>)>>>;

/// FIFO deliveries for off-thread per-batch item loads, keyed by generation + batch id so reordered
/// completions are all observed and stale ones discarded without overwriting a newer result.
pub type AtelierItemsCell =
    Arc<Mutex<std::collections::VecDeque<(u64, String, Result<AtelierBatchItemsProjection, String>)>>>;

/// FIFO deliveries for one character's moodboard documents, keyed by the character's internal id.
pub type AtelierMoodboardsCell = Arc<
    Mutex<
        std::collections::VecDeque<(String, Result<Vec<AtelierCkcCharacterDocumentRow>, String>)>,
    >,
>;

/// REST client for the VERIFIED atelier read surface the MT-033 AtelierSidePanel consumes.
#[derive(Clone)]
pub struct AtelierClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    actor_id: String,
    authenticated_context: AccountContext,
}

impl AtelierClient {
    /// Build a client against `base_url` (e.g. [`BACKEND_BASE_URL`]) bridging onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            actor_id: default_atelier_actor_id(),
            authenticated_context: None,
        }
    }

    /// MT-156: every `/atelier/*` route requires the account session. Bind the immutable account
    /// context; with none, every read fails with "Account login required" before any socket.
    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    /// Pure request builder for `GET /atelier/intake/batches`.
    pub fn batches_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/intake/batches", self.base_url),
            query: vec![],
        }
    }

    /// Pure request builder for `GET /atelier/command-corpus`.
    pub fn corpus_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/command-corpus", self.base_url),
            query: vec![],
        }
    }

    /// Pure request builder for `GET /atelier/intake/batches/{batch_id}/items`.
    pub fn items_request(&self, batch_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/intake/batches/{}/items",
                self.base_url, batch_id
            ),
            query: vec![],
        }
    }

    /// Load the batches, command corpus and characters off the UI thread, delivering the parsed
    /// projection into `cell`. A failure of ANY read fails the whole load (the panel surfaces the error
    /// text, never a blank half-loaded panel). The reads run concurrently on the runtime.
    pub fn fetch_side_panel(&self, generation: u64, cell: AtelierSidePanelCell) {
        let batches_url = self.batches_request().url;
        let corpus_url = self.corpus_request().url;
        let characters_url = format!("{}/atelier/characters", self.base_url);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            let result = load_atelier_side_panel(
                &client,
                account,
                &batches_url,
                &corpus_url,
                &characters_url,
            )
            .await;
            operation_handle.tick();
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((generation, result.map_err(|e| e.to_string())));
            }
        });
    }

    /// Load one character's moodboard documents off the UI thread.
    pub fn fetch_moodboards(&self, character_internal_id: &str, cell: AtelierMoodboardsCell) {
        let url = format!(
            "{}/atelier/characters/{character_internal_id}/documents",
            self.base_url
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let id = character_internal_id.to_owned();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            let query = [("doc_type".to_owned(), "moodboard".to_owned())];
            let result = fetch_atelier_character_documents(&client, account, &url, &query)
                .await
                .map_err(|e| e.to_string());
            operation_handle.tick();
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((id, result));
            }
        });
    }

    /// Load one batch's items off the UI thread, delivering `(batch_id, Ok(items))` / `(batch_id, Err)`
    /// into `cell`. The host matches the delivered `batch_id` against the currently-expanded batch so a
    /// stale response for a since-collapsed batch is discarded.
    pub fn fetch_items(&self, generation: u64, batch_id: &str, cell: AtelierItemsCell) {
        let url = self.items_request(batch_id).url;
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let id = batch_id.to_owned();
        let operation_handle = crate::diagnostics::register_backend_operation();
        self.runtime.spawn(async move {
            let result = fetch_atelier_items(&client, account, &url)
                .await
                .map_err(|e| e.to_string());
            operation_handle.tick();
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((generation, id, result));
            }
        });
    }
}

/// GET the side-panel reads and assemble the projection. Any read failing fails the whole load.
async fn load_atelier_side_panel(
    client: &reqwest::Client,
    account: AccountContext,
    batches_url: &str,
    corpus_url: &str,
    characters_url: &str,
) -> Result<AtelierSidePanelData, AppError> {
    let (shell, characters) = tokio::join!(
        async {
            tokio::try_join!(
                fetch_atelier_batches(client, account.clone(), batches_url),
                fetch_atelier_corpus(client, account.clone(), corpus_url)
            )
        },
        fetch_atelier_characters(client, account.clone(), characters_url)
    );
    let (batches, corpus) = shell?;
    Ok(AtelierSidePanelData {
        batches,
        corpus,
        characters: characters.map_err(|error| error.to_string()),
    })
}

#[derive(serde::Deserialize)]
struct AtelierBatchWire {
    batch_id: String,
    source_label: String,
    status: String,
}

/// `GET {url}` and strictly parse the required `IntakeBatchResponse` identity/display fields. A malformed
/// row fails the load visibly instead of silently disappearing or acquiring a fabricated default.
async fn fetch_atelier_batches(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<AtelierBatchRow>, AppError> {
    let wire: Vec<AtelierBatchWire> =
        serde_json::from_value(get_json(client, account, url, &[]).await?).map_err(|error| {
            AppError::Parse(format!("atelier batches response malformed: {error}"))
        })?;
    let rows: Vec<AtelierBatchRow> = wire
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            if row.batch_id.trim().is_empty()
                || row.source_label.trim().is_empty()
                || row.status.trim().is_empty()
            {
                return Err(AppError::Parse(format!(
                    "atelier batches row[{index}] has an empty required field"
                )));
            }
            uuid::Uuid::parse_str(&row.batch_id).map_err(|error| {
                AppError::Parse(format!(
                    "atelier batches row[{index}] has invalid batch_id: {error}"
                ))
            })?;
            Ok(AtelierBatchRow {
                batch_id: row.batch_id,
                source_label: row.source_label,
                status: row.status,
            })
        })
        .collect::<Result<_, _>>()?;
    let mut seen = std::collections::HashSet::with_capacity(rows.len());
    if let Some(duplicate) = rows
        .iter()
        .map(|row| row.batch_id.as_str())
        .find(|id| !seen.insert((*id).to_owned()))
    {
        return Err(AppError::Parse(format!(
            "atelier batches response contains duplicate batch_id {duplicate}"
        )));
    }
    Ok(rows)
}

#[derive(serde::Deserialize)]
struct AtelierCorpusWire {
    entry_id: String,
    action_id: String,
    owner: String,
    execution_class: String,
}

/// `GET {url}` and parse the `Vec<CommandCorpusEntryResponse>` into [`AtelierCorpusRow`]s.
async fn fetch_atelier_corpus(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<AtelierCorpusRow>, AppError> {
    let wire: Vec<AtelierCorpusWire> =
        serde_json::from_value(get_json(client, account, url, &[]).await?).map_err(|error| {
            AppError::Parse(format!(
                "atelier command-corpus response malformed: {error}"
            ))
        })?;
    let rows: Vec<AtelierCorpusRow> = wire
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            if row.entry_id.trim().is_empty()
                || row.action_id.trim().is_empty()
                || row.owner.trim().is_empty()
                || row.execution_class.trim().is_empty()
            {
                return Err(AppError::Parse(format!(
                    "atelier command-corpus row[{index}] has an empty required field"
                )));
            }
            uuid::Uuid::parse_str(&row.entry_id).map_err(|error| {
                AppError::Parse(format!(
                    "atelier command-corpus row[{index}] has invalid entry_id: {error}"
                ))
            })?;
            Ok(AtelierCorpusRow {
                entry_id: row.entry_id,
                action_id: row.action_id,
                owner: row.owner,
                execution_class: row.execution_class,
            })
        })
        .collect::<Result<_, _>>()?;
    let mut seen = std::collections::HashSet::with_capacity(rows.len());
    if let Some(duplicate) = rows
        .iter()
        .map(|row| row.entry_id.as_str())
        .find(|id| !seen.insert((*id).to_owned()))
    {
        return Err(AppError::Parse(format!(
            "atelier command-corpus response contains duplicate entry_id {duplicate}"
        )));
    }
    Ok(rows)
}

#[derive(serde::Deserialize)]
struct AtelierItemsEnvelopeWire {
    items: Vec<AtelierItemWire>,
}

#[derive(serde::Deserialize)]
struct AtelierItemWire {
    item_id: String,
    file_name: String,
    source_path: String,
    lane: String,
    #[serde(default)]
    loom_block_id: Option<String>,
}

/// `GET {url}` once for canonical full-batch counts and strict preview rows.
async fn fetch_atelier_items(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<AtelierBatchItemsProjection, AppError> {
    let value = get_json(client, account, url, &[]).await?;
    parse_atelier_batch_items_projection(&value)
}

fn parse_atelier_items(value: serde_json::Value) -> Result<Vec<AtelierItemRow>, AppError> {
    let envelope: AtelierItemsEnvelopeWire = serde_json::from_value(value).map_err(|error| {
        AppError::Parse(format!("atelier batch-items response malformed: {error}"))
    })?;
    let rows: Vec<AtelierItemRow> = envelope
        .items
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            if row.item_id.trim().is_empty()
                || row.file_name.trim().is_empty()
                || row.source_path.trim().is_empty()
                || row.lane.trim().is_empty()
            {
                return Err(AppError::Parse(format!(
                    "atelier batch-items row[{index}] has an empty required field"
                )));
            }
            uuid::Uuid::parse_str(&row.item_id).map_err(|error| {
                AppError::Parse(format!(
                    "atelier batch-items row[{index}] has invalid item_id: {error}"
                ))
            })?;
            if row.loom_block_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
                return Err(AppError::Parse(format!(
                    "atelier batch-items row[{index}] has an empty loom_block_id"
                )));
            }
            Ok(AtelierItemRow {
                item_id: row.item_id,
                file_name: row.file_name,
                source_path: row.source_path,
                lane: row.lane,
                loom_block_id: row.loom_block_id,
            })
        })
        .collect::<Result<_, _>>()?;
    let mut seen = std::collections::HashSet::with_capacity(rows.len());
    if let Some(duplicate) = rows
        .iter()
        .map(|row| row.item_id.as_str())
        .find(|id| !seen.insert((*id).to_owned()))
    {
        return Err(AppError::Parse(format!(
            "atelier batch-items response contains duplicate item_id {duplicate}"
        )));
    }
    Ok(rows)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════════
// MT-021 hardening tests (MAJOR #1/#2/#3): prove every menu-action backend call constructs the EXACT
// verified URL + JSON body. Two layers:
//   1. Pure request-builder assertions (`*_request`) — deterministic, no port flakiness. Because the
//      real spawn methods (`stage_paths`, `set_z_index`, `set_flag`, …) route through these SAME
//      builders, asserting the builder asserts the production request construction.
//   2. A live in-process HTTP CAPTURE server (std::net::TcpListener, no new deps) that the REAL spawn
//      path of one representative write op (stage) actually sends to — proving the client is genuinely
//      CONSUMED end-to-end (the dispatch -> client -> reqwest -> wire path is real, not just arithmetic).
// ═════════════════════════════════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod tests {
    use super::*;

    /// A current-thread runtime whose handle the clients bridge onto. Kept alive for the test scope.
    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread runtime")
    }

    const BASE: &str = "http://test.local:1234";

    #[test]
    fn model_selection_request_preserves_supplied_intent_and_revision_on_retry() {
        let runtime = rt();
        let client = ModelRuntimeRegistryClient::new(BASE, runtime.handle().clone());
        let request_id = uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000041").unwrap();
        let target_model_id = "01900000-0000-7000-8000-000000000042";
        for expected_selection_revision in [0, 7, u64::MAX] {
            let intent = crate::model_runtime_panel::ModelRuntimeSelectionIntent {
                request_id,
                expected_selection_revision,
                target_model_id: target_model_id.to_owned(),
            };
            let request = client.selection_request(&intent);
            assert_eq!(request.method, HttpMethod::Post);
            assert_eq!(request.url, format!("{BASE}/model-runtime/selection"));
            assert_eq!(request.body, Some(serde_json::json!({
                "request_id": request_id,
                "expected_selection_revision": expected_selection_revision,
                "target_model_id": target_model_id,
                "actor": "native-model-runtime-panel",
                "reason": "operator selected a READY model from ModelRuntime Control Panel"
            })));
            assert_eq!(client.selection_request(&intent), request,
                "retry must preserve the entire supplied selection intent");
        }
    }

    const CKC_SELECTED_ID: &str = "01900000-0000-7000-8000-000000000033";
    const CKC_SELECTED_VERSION: &str = "01900000-0000-7000-8000-000000000034";

    fn selected_ckc_character() -> serde_json::Value {
        serde_json::json!({"internal_id":CKC_SELECTED_ID,"public_id":"selected","display_name":"Selected",
            "character_ref":format!("atelier://character/{CKC_SELECTED_ID}")})
    }

    fn selected_ckc_sheet(id: &str, seq: i64) -> serde_json::Value {
        serde_json::json!({"version_id":id,"character_internal_id":CKC_SELECTED_ID,
            "parent_version_id":null,"seq":seq,"raw_text":"sheet body","author":"operator","tool":null,
            "character_ref":format!("atelier://character/{CKC_SELECTED_ID}"),
            "sheet_version_ref":format!("atelier://sheet/{CKC_SELECTED_ID}/{id}")})
    }

    #[test]
    fn selected_ckc_head_uses_actual_maximum_sequence_and_valid_empty_history() {
        let character = parse_atelier_selected_character(CKC_SELECTED_ID, &selected_ckc_character()).unwrap();
        let highest = "01900000-0000-7000-8000-000000000035";
        let history = serde_json::json!([selected_ckc_sheet(highest, 9), selected_ckc_sheet(CKC_SELECTED_VERSION, 1)]);
        let selected = parse_atelier_selected_sheet_head(character.clone(), &history).unwrap();
        assert_eq!(selected.latest_sheet.unwrap().version_id, highest);
        assert_eq!(parse_atelier_selected_sheet_head(character.clone(), &serde_json::json!([])).unwrap().latest_sheet, None);
        assert!(parse_atelier_selected_sheet_head(character, &serde_json::json!({"versions":[]})).is_err());
    }

    #[test]
    fn selected_ckc_head_rejects_wrong_or_malformed_identity_and_every_bad_history_row() {
        let identity = selected_ckc_character();
        assert!(parse_atelier_selected_character("../characters", &identity).is_err());
        assert!(parse_atelier_selected_character(CKC_SELECTED_VERSION, &identity).is_err());
        let mut bad_identity = identity.clone();
        bad_identity["character_ref"] = serde_json::json!("atelier://character/foreign");
        assert!(parse_atelier_selected_character(CKC_SELECTED_ID, &bad_identity).is_err());
        let character = parse_atelier_selected_character(CKC_SELECTED_ID, &identity).unwrap();
        let valid = selected_ckc_sheet(CKC_SELECTED_VERSION, 1);
        let mut invalid_rows = Vec::new();
        for key in ["version_id", "seq", "raw_text", "author", "parent_version_id", "tool"] {
            let mut row = valid.clone(); row.as_object_mut().unwrap().remove(key); invalid_rows.push(row);
        }
        for (key, value) in [("seq", serde_json::json!("9")), ("seq", serde_json::json!(0)),
            ("character_internal_id", serde_json::json!(CKC_SELECTED_VERSION)),
            ("version_id", serde_json::json!("bad-id")), ("tool", serde_json::json!(3)),
            ("parent_version_id", serde_json::json!("bad-id")),
            ("sheet_version_ref", serde_json::json!("atelier://sheet/foreign"))] {
            let mut row = valid.clone(); row[key] = value; invalid_rows.push(row);
        }
        for bad in invalid_rows {
            assert!(parse_atelier_selected_sheet_head(character.clone(), &serde_json::json!([
                selected_ckc_sheet("01900000-0000-7000-8000-000000000035",9), bad])).is_err());
        }
        assert!(parse_atelier_selected_sheet_head(character.clone(), &serde_json::json!([valid.clone(),valid])).is_err());
        assert!(parse_atelier_selected_sheet_head(character, &serde_json::json!([
            selected_ckc_sheet(CKC_SELECTED_VERSION,1),selected_ckc_sheet("01900000-0000-7000-8000-000000000035",1)])).is_err());
    }

    async fn selected_ckc_delivery(cell: AtelierCkcSelectedHeadCell) -> Result<AtelierCkcSelectedHeadRow, String> {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(result) = cell.lock().unwrap().take() { return result; }
                tokio::task::yield_now().await;
            }
        }).await.expect("selected CKC request must retire")
    }

    #[test]
    fn selected_ckc_public_fetch_requires_captured_active_account() {
        let rt = rt();
        let client = AtelierClient::new(BASE, rt.handle().clone());
        let cell: AtelierCkcSelectedHeadCell = Arc::new(Mutex::new(None));
        client.fetch_ckc_selected_head(CKC_SELECTED_ID, cell.clone());
        assert!(rt.block_on(selected_ckc_delivery(cell)).unwrap_err().contains("Account login required"));
        let context = crate::local_account::mock_account_context(BASE);
        context.invalidate();
        let client = client.with_authenticated_context(Some(context));
        let cell: AtelierCkcSelectedHeadCell = Arc::new(Mutex::new(None));
        client.fetch_ckc_selected_head(CKC_SELECTED_ID, cell.clone());
        assert!(rt.block_on(selected_ckc_delivery(cell)).is_err());
    }

    #[test]
    fn selected_ckc_public_fetch_uses_direct_identity_and_history_gets() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}",listener.local_addr().unwrap());
        let client = AtelierClient::new(base.clone(),rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: AtelierCkcSelectedHeadCell = Arc::new(Mutex::new(None));
        client.fetch_ckc_selected_head(CKC_SELECTED_ID,cell.clone());
        let first = capture_one_request_reply(listener.try_clone().unwrap(),&selected_ckc_character().to_string());
        let highest = "01900000-0000-7000-8000-000000000035";
        let second = capture_one_request_reply(listener,&serde_json::json!([
            selected_ckc_sheet(highest,9),selected_ckc_sheet(CKC_SELECTED_VERSION,1)]).to_string());
        assert_eq!(first,format!("GET /atelier/characters/{CKC_SELECTED_ID} HTTP/1.1"));
        assert_eq!(second,format!("GET /atelier/characters/{CKC_SELECTED_ID}/sheet-versions HTTP/1.1"));
        let selected = rt.block_on(selected_ckc_delivery(cell)).unwrap();
        assert_eq!(selected.character.internal_id,CKC_SELECTED_ID);
        assert_eq!(selected.latest_sheet.unwrap().version_id,highest);
    }

    #[test]
    fn atelier_items_malformed_response_fails_then_valid_response_recovers() {
        let malformed = parse_atelier_items(serde_json::json!({
            "items": [{"item_id": "not-a-uuid", "file_name": "x.png"}]
        }));
        assert!(
            malformed.is_err(),
            "missing required fields and an invalid id must fail loudly"
        );

        let rows = parse_atelier_items(serde_json::json!({
            "items": [{
                "item_id": "01900000-0000-7000-8000-000000000033",
                "file_name": "recovered.png",
                "source_path": "/atelier/recovered.png",
                "lane": "accept"
            }]
        }))
        .expect("a later valid response must recover independently");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file_name, "recovered.png");
    }

    fn batch_items_payload() -> serde_json::Value {
        serde_json::json!({
            "lane_counts": {
                "pending": 20, "accepted": 2, "rejected": 1,
                "deferred": 1, "skipped": 1, "failed": 1
            },
            "items": [{
                "item_id": "01900000-0000-7000-8000-000000000033",
                "file_name": "preview.png", "source_path": "/atelier/preview.png",
                "lane": "pending", "loom_block_id": "canonical-block"
            }]
        })
    }

    #[test]
    fn atelier_batch_projection_keeps_full_counts_and_real_optional_relation() {
        let mut value = batch_items_payload();
        let projection = parse_atelier_batch_items_projection(&value).unwrap();
        assert_eq!(projection.items.len(), 1);
        assert_eq!(projection.lane_counts.total(), Some(26));
        assert_eq!(projection.items[0].loom_block_id.as_deref(), Some("canonical-block"));
        assert_eq!(parse_atelier_intake_item_row(&value["items"][0]).unwrap().loom_block_id,
            projection.items[0].loom_block_id);
        value["items"][0].as_object_mut().unwrap().remove("loom_block_id");
        assert!(parse_atelier_batch_items_projection(&value).unwrap().items[0].loom_block_id.is_none());
        value["items"][0]["loom_block_id"] = serde_json::Value::Null;
        assert!(parse_atelier_batch_items_projection(&value).unwrap().items[0].loom_block_id.is_none());
        for malformed in [serde_json::json!(" "), serde_json::json!(12), serde_json::json!({})] {
            value["items"][0]["loom_block_id"] = malformed;
            assert!(parse_atelier_batch_items_projection(&value).is_err());
            assert!(parse_atelier_intake_item_row(&value["items"][0]).is_none());
        }
    }

    #[test]
    fn atelier_batch_projection_rejects_missing_malformed_and_overflowing_counts() {
        for field in ["pending", "accepted", "rejected", "deferred", "skipped", "failed"] {
            let mut value = batch_items_payload();
            value["lane_counts"].as_object_mut().unwrap().remove(field);
            assert!(parse_atelier_batch_items_projection(&value).is_err(), "missing {field}");
            for malformed in [serde_json::json!(-1), serde_json::json!(1.5),
                serde_json::json!("1"), serde_json::json!(null), serde_json::json!(1e30)] {
                value["lane_counts"][field] = malformed;
                assert!(parse_atelier_batch_items_projection(&value).is_err(), "malformed {field}");
            }
        }
        let mut value = batch_items_payload();
        value.as_object_mut().unwrap().remove("lane_counts");
        assert!(parse_atelier_batch_items_projection(&value).is_err());
        value["lane_counts"] = serde_json::json!({
            "pending": usize::MAX, "accepted": 1, "rejected": 0,
            "deferred": 0, "skipped": 0, "failed": 0
        });
        assert!(parse_atelier_batch_items_projection(&value).is_err());
        assert_eq!(AtelierLaneCounts { pending: usize::MAX, accepted: 1,
            ..Default::default() }.total(), None);
        if usize::BITS < 64 {
            value["lane_counts"]["pending"] = serde_json::json!(u64::MAX);
            assert!(parse_atelier_batch_items_projection(&value).is_err());
        }
    }

    #[test]
    fn atelier_batch_projection_rejects_invalid_preview_without_partial_rows() {
        let valid = batch_items_payload();
        for field in ["item_id", "file_name", "source_path", "lane"] {
            let mut value = valid.clone();
            value["items"][0].as_object_mut().unwrap().remove(field);
            assert!(parse_atelier_batch_items_projection(&value).is_err());
            value["items"][0][field] = serde_json::json!(" ");
            assert!(parse_atelier_batch_items_projection(&value).is_err());
        }
        let mut value = valid.clone();
        value["items"][0]["item_id"] = serde_json::json!("invalid-uuid");
        assert!(parse_atelier_batch_items_projection(&value).is_err());
        value = valid.clone();
        let duplicate = value["items"][0].clone();
        value["items"].as_array_mut().unwrap().push(duplicate);
        assert!(parse_atelier_batch_items_projection(&value).is_err());
        value = valid;
        value.as_object_mut().unwrap().remove("items");
        assert!(parse_atelier_batch_items_projection(&value).is_err());
    }

    #[test]
    fn atelier_projection_requires_canonical_backend_relation() {
        let unresolved = crate::interop::AtelierRef::new(
            "item-without-relation",
            crate::interop::AtelierItemKind::Media,
            "Unresolved",
        );
        let error = canonical_atelier_projection_block_id(&unresolved)
            .expect_err("a frontend must not invent canonical Loom identity");
        assert!(error
            .to_string()
            .contains("no canonical Loom projection relation"));

        let mut resolved = unresolved;
        resolved.loom_block_id = Some("loom-canonical-1".to_owned());
        assert_eq!(
            canonical_atelier_projection_block_id(&resolved).unwrap(),
            "loom-canonical-1"
        );
    }

    // ── SourceControlClient: stage / unstage / discard / diff / blame ────────────────────────────────

    #[test]
    fn scm_stage_request_url_and_body() {
        let rt = rt();
        let c = SourceControlClient::new(BASE, rt.handle().clone());
        let spec = c.stage_request(ScmWriteOp::Stage, "/repo", "src/x.rs");
        assert_eq!(spec.method, HttpMethod::Post);
        assert_eq!(spec.url, "http://test.local:1234/source-control/stage");
        assert_eq!(
            spec.body.unwrap(),
            serde_json::json!({ "repo_path": "/repo", "paths": ["src/x.rs"] })
        );
    }

    #[test]
    fn scm_unstage_request_uses_unstage_segment() {
        let rt = rt();
        let c = SourceControlClient::new(BASE, rt.handle().clone());
        let spec = c.stage_request(ScmWriteOp::Unstage, "/repo", "src/x.rs");
        assert_eq!(spec.url, "http://test.local:1234/source-control/unstage");
        assert_eq!(
            spec.body.unwrap(),
            serde_json::json!({ "repo_path": "/repo", "paths": ["src/x.rs"] })
        );
    }

    #[test]
    fn scm_discard_request_carries_confirmed_flag() {
        let rt = rt();
        let c = SourceControlClient::new(BASE, rt.handle().clone());
        // confirmed:false is the V1 stub default — a safe 409 no-op, never a destructive discard.
        let spec = c.discard_request("/repo", "src/x.rs", false);
        assert_eq!(spec.url, "http://test.local:1234/source-control/discard");
        assert_eq!(
            spec.body.unwrap(),
            serde_json::json!({ "repo_path": "/repo", "paths": ["src/x.rs"], "confirmed": false })
        );
    }

    #[test]
    fn scm_diff_request_query_carries_scope() {
        let rt = rt();
        let c = SourceControlClient::new(BASE, rt.handle().clone());
        let worktree = c.diff_request("/repo", "src/x.rs", ScmDiffScope::Worktree);
        assert_eq!(worktree.method, HttpMethod::Get);
        assert_eq!(worktree.url, "http://test.local:1234/source-control/diff");
        assert_eq!(
            worktree.query,
            vec![
                ("repo_path".to_owned(), "/repo".to_owned()),
                ("path".to_owned(), "src/x.rs".to_owned()),
                ("scope".to_owned(), "worktree".to_owned()),
            ]
        );
        let staged = c.diff_request("/repo", "src/x.rs", ScmDiffScope::Staged);
        assert_eq!(staged.query.last().unwrap().1, "staged");
    }

    #[test]
    fn scm_blame_request_url_and_query() {
        let rt = rt();
        let c = SourceControlClient::new(BASE, rt.handle().clone());
        let spec = c.blame_request("/repo", "src/x.rs");
        assert_eq!(spec.url, "http://test.local:1234/source-control/blame");
        assert_eq!(
            spec.query,
            vec![
                ("repo_path".to_owned(), "/repo".to_owned()),
                ("path".to_owned(), "src/x.rs".to_owned()),
            ]
        );
    }

    // ── CanvasClient: set_z_index (front/back) / remove placement / remove visual edge ───────────────

    #[test]
    fn canvas_set_z_index_request_url_and_body() {
        let rt = rt();
        let c = CanvasClient::new(BASE, rt.handle().clone());
        let spec = c.set_z_index_request("ws1", "p9", 1_000_000);
        assert_eq!(spec.method, HttpMethod::Patch);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/canvas-placements/p9"
        );
        assert_eq!(
            spec.body.unwrap(),
            serde_json::json!({ "z_index": 1_000_000 })
        );
    }

    #[test]
    fn canvas_remove_placement_request_is_delete_no_body() {
        let rt = rt();
        let c = CanvasClient::new(BASE, rt.handle().clone());
        let spec = c.remove_placement_request("ws1", "p9");
        assert_eq!(spec.method, HttpMethod::Delete);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/canvas-placements/p9"
        );
        assert!(spec.body.is_none());
    }

    #[test]
    fn canvas_remove_visual_edge_request_targets_visual_edge_endpoint() {
        let rt = rt();
        let c = CanvasClient::new(BASE, rt.handle().clone());
        let spec = c.remove_visual_edge_request("ws1", "ve7");
        assert_eq!(spec.method, HttpMethod::Delete);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/canvas-visual-edges/ve7"
        );
        assert!(spec.body.is_none());
    }

    // ── LoomBlockClient: set_flag (AC#73) + rename ───────────────────────────────────────────────────

    #[test]
    fn loom_set_flag_pinned_body_contains_pinned() {
        let rt = rt();
        let c = LoomBlockClient::new(BASE, rt.handle().clone());
        let spec = c.set_flag_request("ws1", "b3", LoomBlockFlag::Pinned, true);
        assert_eq!(spec.method, HttpMethod::Patch);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/blocks/b3"
        );
        let body = spec.body.unwrap();
        // AC#73: the serialized body contains the `pinned` flag, and ONLY that flag (not favorite).
        assert_eq!(body, serde_json::json!({ "pinned": true }));
        assert!(body.get("favorite").is_none());
    }

    #[test]
    fn loom_set_flag_favorite_body_contains_favorite() {
        let rt = rt();
        let c = LoomBlockClient::new(BASE, rt.handle().clone());
        let spec = c.set_flag_request("ws1", "b3", LoomBlockFlag::Favorite, false);
        let body = spec.body.unwrap();
        assert_eq!(body, serde_json::json!({ "favorite": false }));
        assert!(body.get("pinned").is_none());
    }

    #[test]
    fn loom_rename_request_body_contains_title() {
        let rt = rt();
        let c = LoomBlockClient::new(BASE, rt.handle().clone());
        let spec = c.rename_request("ws1", "b3", "New Title", Some("2026-07-16T10:20:30Z"));
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/blocks/b3"
        );
        assert_eq!(
            spec.body.unwrap(),
            serde_json::json!({
                "title": "New Title",
                "expected_updated_at": "2026-07-16T10:20:30Z"
            })
        );
    }

    #[test]
    fn canvas_title_rename_request_carries_concurrency_token() {
        let rt = rt();
        let client = CanvasTitleClient::new(BASE, rt.handle().clone());
        let spec =
            client.rename_request("canvas-7", "Architecture map", Some("2026-07-16T10:20:30Z"));
        assert_eq!(spec.method, HttpMethod::Patch);
        assert_eq!(spec.url, "http://test.local:1234/canvases/canvas-7");
        assert_eq!(
            spec.body.unwrap(),
            serde_json::json!({
                "title": "Architecture map",
                "expected_updated_at": "2026-07-16T10:20:30Z",
            })
        );
    }

    // ── MT-023 DrawerDataClient: verified view-count + daily-journal requests ────────────────────────

    #[test]
    fn drawer_notes_count_request_targets_views_all_with_note_content_type() {
        let rt = rt();
        let c = DrawerDataClient::new(BASE, rt.handle().clone());
        let spec = c.count_request("ws1", DrawerDataKind::Notes);
        assert_eq!(spec.method, HttpMethod::Get);
        // VERIFIED endpoint: /loom/views/all (NOT the contract's stale /loom/views/table).
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/views/all"
        );
        // VERIFIED content_type: note (the contract's `list` does not exist as a content_type).
        assert_eq!(
            spec.query,
            vec![("content_type".to_owned(), "note".to_owned())]
        );
    }

    #[test]
    fn drawer_lists_count_request_maps_to_view_def_content_type() {
        let rt = rt();
        let c = DrawerDataClient::new(BASE, rt.handle().clone());
        let spec = c.count_request("ws1", DrawerDataKind::Lists);
        // The contract's "Lists" maps to saved block-collection views → content_type=view_def (the
        // real, countable surface; `list` is not a valid LoomBlockContentType — disclosed deviation).
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/views/all"
        );
        assert_eq!(
            spec.query,
            vec![("content_type".to_owned(), "view_def".to_owned())]
        );
    }

    #[test]
    fn drawer_agenda_request_is_put_to_daily_journal() {
        let rt = rt();
        let c = DrawerDataClient::new(BASE, rt.handle().clone());
        let spec = c.journal_request("ws1", "2026-06-20");
        // VERIFIED endpoint: PUT /loom/journals/{date} (open_daily_journal, get-or-create, no body).
        assert_eq!(spec.method, HttpMethod::Put);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/journals/2026-06-20"
        );
        assert!(spec.body.is_none());
    }

    #[test]
    #[should_panic(expected = "count_request requires a content_type")]
    fn drawer_count_request_rejects_agenda_kind() {
        let rt = rt();
        let c = DrawerDataClient::new(BASE, rt.handle().clone());
        // Agenda has no content_type (it uses the journal PUT); building a count request for it is a
        // programmer error, caught loudly rather than silently sending a malformed query.
        let _ = c.count_request("ws1", DrawerDataKind::Agenda);
    }

    // ── End-to-end live capture: the REAL spawn path sends the real request on the wire ─────────────

    /// Captured raw HTTP request: the request line (`METHOD path HTTP/1.1`) + the body after the blank
    /// line. Proves the client genuinely CONSTRUCTED and SENT the request (not just built a spec).
    struct Captured {
        request_line: String,
        head: String,
        body: String,
    }

    /// Bind an ephemeral localhost port, accept ONE connection, read the request, reply `200 {}`, and
    /// return the captured request line + body. No new deps — raw std::net + a tiny manual HTTP read.
    fn capture_one_request(listener: std::net::TcpListener) -> Captured {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().expect("accept connection");
        let mut buf = [0u8; 8192];
        let mut data = Vec::new();
        // Read until we have headers + the (small) JSON body. One read is enough for these tiny bodies,
        // but loop until a blank line is seen and the declared Content-Length is satisfied.
        loop {
            let n = stream.read(&mut buf).expect("read request");
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data);
            if let Some(hdr_end) = text.find("\r\n\r\n") {
                let header = &text[..hdr_end];
                let body_so_far = &text[hdr_end + 4..];
                let content_len = header
                    .lines()
                    .find_map(|l| {
                        let l = l.to_ascii_lowercase();
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().ok())
                    })
                    .flatten()
                    .unwrap_or(0);
                if body_so_far.len() >= content_len {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&data).into_owned();
        let request_line = text.lines().next().unwrap_or("").to_owned();
        let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        let _ = stream.flush();
        let head = text.split("\r\n\r\n").next().unwrap_or("").to_owned();
        Captured { request_line, head, body }
    }

    #[test]
    fn atelier_write_names_the_signed_in_person_and_leaves_a_model_its_own_name() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let send = |method: HttpMethod, path: &str, actor: &str, lease: bool, principal: &str| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
            let base = format!("http://{}", listener.local_addr().unwrap());
            let mut account = (*crate::local_account::mock_account_context(&base)).clone();
            account.principal_id = principal.to_owned();
            let spec = ActorRequestSpec {
                method,
                url: format!("{base}{path}"),
                body: Some(serde_json::json!({})),
                headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor.to_owned())],
            }
            .with_model_operation_context(
                lease
                    .then(|| ModelOperationContext::new_with_thread("model-session", "lease", "thread"))
                    .as_ref(),
            );
            let request = rt.spawn(async move {
                let client = reqwest::Client::new();
                let account = Some(Arc::new(account));
                match spec.method {
                    HttpMethod::Post => post_json_with_actor(&client, account, &spec).await,
                    HttpMethod::Delete => delete_json_with_actor(&client, account, &spec).await,
                    _ => send_json_with_actor(&client, account, &spec).await,
                }
            });
            let head = capture_one_request(listener).head;
            rt.block_on(request).expect("request task").expect("accepted request");
            head.lines()
                .find_map(|line| line.strip_prefix("x-hsk-actor-id: "))
                .expect("actor header")
                .to_owned()
        };
        for method in [HttpMethod::Post, HttpMethod::Put, HttpMethod::Delete] {
            for principal in ["first-person", "second-person"] {
                assert_eq!(send(method, "/atelier/characters", "operator", false, principal), principal);
            }
            assert_eq!(send(method, "/atelier/characters", "model-a", false, "person"), "model-a");
            assert_eq!(send(method, "/atelier/characters", "operator", true, "person"), "operator");
        }
        let lease_claim = send(HttpMethod::Post, "/atelier/model-ops/leases", "operator", false, "person");
        assert_eq!(lease_claim, "operator");
    }

    #[test]
    fn atelier_write_without_a_session_says_so_and_sends_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let ended = crate::local_account::mock_account_context(&base);
        ended.invalidate();
        let spec = ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{base}/atelier/characters"),
            body: Some(serde_json::json!({})),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), "operator".to_owned())],
        };
        for (account, message) in [
            (None, "Account login required"),
            (Some(ended), "Account session is no longer active"),
        ] {
            let error = rt()
                .block_on(post_json_with_actor(&reqwest::Client::new(), account, &spec))
                .expect_err("no session")
                .to_string();
            assert!(error.contains(message), "{error}");
        }
        assert!(listener.accept().is_err(), "nothing was sent");
    }

    #[test]
    fn scm_stage_spawn_sends_real_request_on_the_wire() {
        // Real multi-thread runtime so the spawned task actually runs while the test thread blocks on
        // the capture server (the production off-thread path).
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let client = SourceControlClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: ScmReceiptCell = Arc::new(Mutex::new(None));
        // Drive the REAL spawn path (the same call apply_source_control_event makes).
        client.stage_paths(ScmWriteOp::Stage, "/repo", "src/x.rs", cell.clone());

        // Capture the request the spawned task sends on the wire.
        let captured = capture_one_request(listener);
        assert_eq!(captured.request_line, "POST /source-control/stage HTTP/1.1");
        let body: serde_json::Value =
            serde_json::from_str(captured.body.trim()).expect("json body");
        assert_eq!(
            body,
            serde_json::json!({ "repo_path": "/repo", "paths": ["src/x.rs"] })
        );

        // The delivery cell receives Ok(()) after the 200 — proving the full round-trip is consumed.
        rt.block_on(async {
            for _ in 0..50 {
                if cell.lock().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let delivered = cell.lock().unwrap().take();
        assert_eq!(delivered, Some(Ok(())), "stage round-trip delivered Ok(())");
    }

    /// Accept ONE connection, read the request, reply `200` with `reply_body`, and return the captured
    /// request line. Variant of [`capture_one_request`] that lets the test control the response body so
    /// the client's parse path (e.g. counting `blocks`) is proven end-to-end, not just the request line.
    fn capture_one_request_reply(listener: std::net::TcpListener, reply_body: &str) -> String {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().expect("accept connection");
        let mut buf = [0u8; 8192];
        let mut data = Vec::new();
        loop {
            let n = stream.read(&mut buf).expect("read request");
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data);
            if let Some(hdr_end) = text.find("\r\n\r\n") {
                let header = &text[..hdr_end];
                let body_so_far = &text[hdr_end + 4..];
                let content_len = header
                    .lines()
                    .find_map(|l| {
                        let l = l.to_ascii_lowercase();
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().ok())
                    })
                    .flatten()
                    .unwrap_or(0);
                if body_so_far.len() >= content_len {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&data).into_owned();
        let request_line = text.lines().next().unwrap_or("").to_owned();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            reply_body.len(),
            reply_body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        request_line
    }

    #[test]
    fn operator_chat_launch_waits_for_an_answer_that_takes_longer_than_15_s() {
        use crate::operator_chat_pane::OperatorChatBackend as _;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = OperatorChatClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: crate::operator_chat_pane::LaunchCell = Arc::new(Mutex::new(None));
        client.launch(
            crate::operator_chat_pane::OperatorChatLaunchSelection {
                lane_kind: "local".to_owned(),
                model_id: "slow-model".to_owned(),
                cloud_provider: None,
                cli_provider: None,
                engine_profile: None,
            },
            "owner",
            "/work",
            "prompt",
            cell.clone(),
        );
        // The request is only accepted, and so answered, once the former limit has passed.
        std::thread::sleep(std::time::Duration::from_secs(17));
        assert!(cell.lock().unwrap().is_none(), "the client still waits");
        let request_line = capture_one_request_reply(
            listener,
            r#"{"instance_id":"i","run_id":"r","lane_id":"l"}"#,
        );
        assert_eq!(request_line, "POST /operator-chat/launch HTTP/1.1");
        for _ in 0..500 {
            if cell.lock().unwrap().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let launched = cell
            .lock()
            .unwrap()
            .take()
            .expect("the answer is delivered")
            .expect("the launch is accepted");
        assert_eq!(launched.run_id, "r");
    }

    #[test]
    fn drawer_count_spawn_sends_real_get_and_parses_blocks_len() {
        // The REAL fetch_count spawn path: it must GET /loom/views/all?content_type=note on the wire,
        // parse `blocks.len()` from the verified LoomViewResponse::All shape, and deliver the count. This
        // proves the client is genuinely CONSUMED end-to-end (dispatch → spawn → reqwest → parse → cell),
        // not just that the request builder is correct.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let client = DrawerDataClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: DrawerDataCell = Arc::new(Mutex::new(None));
        client.fetch_count("ws1", DrawerDataKind::Notes, cell.clone());

        // The verified response shape: two note blocks → badge_count 2.
        let reply = r#"{"view_type":"all","blocks":[{"block_id":"b1"},{"block_id":"b2"}]}"#;
        let request_line = capture_one_request_reply(listener, reply);
        assert_eq!(
            request_line, "GET /workspaces/ws1/loom/views/all?content_type=note HTTP/1.1",
            "REAL spawn path hits the VERIFIED /loom/views/all endpoint with content_type=note"
        );

        rt.block_on(async {
            for _ in 0..50 {
                if cell.lock().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let delivered = cell.lock().unwrap().take().expect("drawer count delivered");
        assert_eq!(
            delivered,
            (
                DrawerDataKind::Notes,
                Ok(DrawerCardData {
                    badge_count: 2,
                    subtitle: "2 items".to_owned()
                })
            ),
            "blocks.len() parsed as the badge count from the verified response shape"
        );
    }

    // ── MT-024 DrawerActionClient: verified pin / discard / stow / attach-evidence requests ──────────

    #[test]
    fn drawer_action_pin_request_uses_pin_order_field_not_ordinal() {
        let rt = rt();
        let c = DrawerActionClient::new(BASE, rt.handle().clone());
        let spec = c.pin_order_request("ws1", "b3", 0);
        assert_eq!(spec.method, HttpMethod::Put);
        // VERIFIED endpoint: /pin-order (MT-183 set_loom_block_pin_order).
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/blocks/b3/pin-order"
        );
        // VERIFIED body field: pin_order (NOT the contract's `ordinal`).
        assert_eq!(spec.body.unwrap(), serde_json::json!({ "pin_order": 0 }));
    }

    #[test]
    fn drawer_action_discard_request_is_delete_no_body() {
        let rt = rt();
        let c = DrawerActionClient::new(BASE, rt.handle().clone());
        let spec = c.discard_request("ws1", "b3");
        assert_eq!(spec.method, HttpMethod::Delete);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws1/loom/blocks/b3"
        );
        assert!(spec.body.is_none(), "DELETE carries no body");
    }

    #[test]
    fn drawer_action_stow_request_posts_a_tag_edge_to_the_stash_hub() {
        let rt = rt();
        let c = DrawerActionClient::new(BASE, rt.handle().clone());
        let spec = c.stow_request("ws1", "b3");
        assert_eq!(spec.method, HttpMethod::Post);
        // VERIFIED endpoint: /loom/edges (the contract's metadata/content_type PATCH does not exist).
        assert_eq!(spec.url, "http://test.local:1234/workspaces/ws1/loom/edges");
        assert_eq!(
            spec.body.unwrap(),
            serde_json::json!({
                "source_block_id": "b3",
                "target_block_id": STASH_TAG_HUB_BLOCK_ID,
                "edge_type": "tag",
                "created_by": "user",
                "target_title": STASH_TAG_TITLE,
            })
        );
    }

    #[test]
    fn drawer_action_attach_evidence_request_uses_valid_enums_and_carries_block_id() {
        let rt = rt();
        let c = DrawerActionClient::new(BASE, rt.handle().clone());
        let spec = c.attach_evidence_request("ws1", "b3", "My Note", Some("job-9"));
        assert_eq!(spec.method, HttpMethod::Post);
        assert_eq!(spec.url, "http://test.local:1234/diagnostics");
        let body = spec.body.unwrap();
        assert_eq!(body["title"], serde_json::json!("Evidence: My Note"));
        // VERIFIED enums: source/surface "user"/"drawer" do not exist; "system" is the honest valid value.
        assert_eq!(body["source"], serde_json::json!("system"));
        assert_eq!(body["surface"], serde_json::json!("system"));
        assert_eq!(body["severity"], serde_json::json!("info"));
        assert_eq!(body["job_id"], serde_json::json!("job-9"));
        // The stashed block id is carried in the VERIFIED evidence_refs.artifact_hashes map.
        assert_eq!(
            body["evidence_refs"]["artifact_hashes"]["b3"],
            serde_json::json!("b3")
        );
    }

    #[test]
    fn drawer_action_attach_evidence_omits_job_id_when_none() {
        let rt = rt();
        let c = DrawerActionClient::new(BASE, rt.handle().clone());
        let spec = c.attach_evidence_request("ws1", "b3", "My Note", None);
        let body = spec.body.unwrap();
        assert!(
            body.get("job_id").is_none(),
            "no job_id key when there is no active job"
        );
    }

    #[test]
    fn drawer_action_discard_spawn_sends_real_delete_on_the_wire() {
        // The REAL discard spawn path: it must DELETE /workspaces/ws1/loom/blocks/b3 on the wire and
        // deliver Ok(()) after the 200. Proves the client is genuinely CONSUMED end-to-end (the
        // dispatch -> spawn -> reqwest -> wire -> cell path is real), the MT-021 capture pattern.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let client = DrawerActionClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: DrawerActionCell = Arc::new(Mutex::new(None));
        client.discard("ws1", "b3", cell.clone());

        let captured = capture_one_request(listener);
        assert_eq!(
            captured.request_line,
            "DELETE /workspaces/ws1/loom/blocks/b3 HTTP/1.1"
        );

        rt.block_on(async {
            for _ in 0..50 {
                if cell.lock().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        assert_eq!(
            cell.lock().unwrap().take(),
            Some(Ok(())),
            "discard round-trip delivered Ok(())"
        );
    }

    #[test]
    fn drawer_action_stow_spawn_sends_real_tag_edge_post_on_the_wire() {
        // The REAL stow spawn path: POST /workspaces/ws1/loom/edges with the verified tag-edge body.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let client = DrawerActionClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: DrawerActionCell = Arc::new(Mutex::new(None));
        client.stow("ws1", "b3", cell.clone());

        let captured = capture_one_request(listener);
        assert_eq!(
            captured.request_line,
            "POST /workspaces/ws1/loom/edges HTTP/1.1"
        );
        let body: serde_json::Value =
            serde_json::from_str(captured.body.trim()).expect("json body");
        assert_eq!(body["source_block_id"], serde_json::json!("b3"));
        assert_eq!(body["edge_type"], serde_json::json!("tag"));
        assert_eq!(
            body["target_block_id"],
            serde_json::json!(STASH_TAG_HUB_BLOCK_ID)
        );

        rt.block_on(async {
            for _ in 0..50 {
                if cell.lock().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        assert_eq!(
            cell.lock().unwrap().take(),
            Some(Ok(())),
            "stow round-trip delivered Ok(())"
        );
    }

    #[test]
    fn drawer_count_missing_blocks_field_defaults_to_zero() {
        // CONTROL-023-D: a response that omits `blocks` (or has it null) must default the count to 0
        // without erroring the card. Proven through the REAL spawn + parse path.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let client = DrawerDataClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: DrawerDataCell = Arc::new(Mutex::new(None));
        client.fetch_count("ws1", DrawerDataKind::Lists, cell.clone());

        // A response with NO blocks field (the red-team "API omits the field" case).
        let _ = capture_one_request_reply(listener, r#"{"view_type":"all"}"#);

        rt.block_on(async {
            for _ in 0..50 {
                if cell.lock().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let delivered = cell.lock().unwrap().take().expect("drawer count delivered");
        assert_eq!(
            delivered,
            (
                DrawerDataKind::Lists,
                Ok(DrawerCardData {
                    badge_count: 0,
                    subtitle: "0 items".to_owned()
                })
            ),
            "missing blocks field defaults to 0 (CONTROL-023-D), never an error"
        );
    }

    // ── MT-022 LoomFolderClient: malformed-success responses fail closed ───────────────────────────

    #[test]
    fn loom_folder_list_rejects_successful_non_array_body() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("bounded folder client runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let client = LoomFolderClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: FolderListCell = Arc::new(Mutex::new(VecDeque::new()));
        client.fetch_folders("ws-malformed", 7, 11, Arc::clone(&cell));
        let _ = capture_one_request_reply(listener, r#"{"folders":[]}"#);
        rt.block_on(async {
            for _ in 0..100 {
                if !cell.lock().unwrap().is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("folder-list malformed response was not delivered within 1 second");
        });
        let (workspace, epoch, sequence, result) = cell
            .lock()
            .unwrap()
            .pop_front()
            .expect("folder list delivery");
        assert_eq!(
            (workspace.as_str(), epoch, sequence),
            ("ws-malformed", 7, 11)
        );
        assert!(result
            .expect_err("successful non-array folder body must fail closed")
            .contains("must be an array"));
    }

    #[test]
    fn loom_folder_list_rejects_malformed_array_row() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("bounded folder client runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let client = LoomFolderClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: FolderListCell = Arc::new(Mutex::new(VecDeque::new()));
        client.fetch_folders("ws-malformed", 8, 12, Arc::clone(&cell));
        let _ = capture_one_request_reply(listener, r#"[{"folder_id":"", "name":"empty id"}]"#);
        rt.block_on(async {
            for _ in 0..100 {
                if !cell.lock().unwrap().is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("folder-list malformed row was not delivered within 1 second");
        });
        let (_, _, _, result) = cell
            .lock()
            .unwrap()
            .pop_front()
            .expect("folder list delivery");
        assert!(result
            .expect_err("malformed folder row must fail closed")
            .contains("folder_id must be a non-empty string"));
    }

    #[test]
    fn loom_folder_children_fetches_every_offset_page_without_truncation() {
        fn wire_block(index: usize) -> serde_json::Value {
            serde_json::json!({
                "block_id": format!("block-{index:04}"),
                "workspace_id": "ws-paged",
                "content_type": "note",
                "title": format!("Block {index}"),
                "pinned": false,
                "favorite": false,
                "pin_order": null,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "derived": {}
            })
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("bounded folder client runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let first_listener = listener.try_clone().expect("clone page listener");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let client = LoomFolderClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: FolderChildrenCell = Arc::new(Mutex::new(None));
        client.fetch_folder_blocks("ws-paged", "folder-paged", 3, 7, Arc::clone(&cell));

        let first_page = serde_json::to_string(&(0..500).map(wire_block).collect::<Vec<_>>())
            .expect("encode full first page");
        let first_request = capture_one_request_reply(first_listener, &first_page);
        let second_page = serde_json::to_string(&vec![wire_block(500)]).expect("encode final page");
        let second_request = capture_one_request_reply(listener, &second_page);

        rt.block_on(async {
            for _ in 0..100 {
                if cell.lock().unwrap().is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("paged folder children were not delivered within 1 second");
        });
        assert!(
            first_request.contains("limit=500&offset=0"),
            "{first_request}"
        );
        assert!(
            second_request.contains("limit=500&offset=500"),
            "{second_request}"
        );
        let (_, _, epoch, sequence, result) = cell.lock().unwrap().take().expect("paged delivery");
        assert_eq!((epoch, sequence), (3, 7));
        let leaves = result.expect("all pages parse");
        assert_eq!(leaves.len(), 501);
        assert_eq!(
            leaves.first().map(|leaf| leaf.block_id.as_str()),
            Some("block-0000")
        );
        assert_eq!(
            leaves.last().map(|leaf| leaf.block_id.as_str()),
            Some("block-0500")
        );
    }

    #[test]
    fn loom_folder_children_rejects_malformed_array_row() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("bounded folder client runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let client = LoomFolderClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: FolderChildrenCell = Arc::new(Mutex::new(None));
        client.fetch_folder_blocks("ws-malformed", "folder-1", 9, 13, Arc::clone(&cell));
        let _ = capture_one_request_reply(listener, r#"[{"title":"missing id"}]"#);
        rt.block_on(async {
            for _ in 0..100 {
                if cell.lock().unwrap().is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("folder-children malformed response was not delivered within 1 second");
        });
        let (workspace, folder, epoch, sequence, result) = cell
            .lock()
            .unwrap()
            .take()
            .expect("folder children delivery");
        assert_eq!(
            (workspace.as_str(), folder.as_str(), epoch, sequence),
            ("ws-malformed", "folder-1", 9, 13)
        );
        assert!(result
            .expect_err("malformed folder child row must fail closed")
            .contains("block_id must be a non-empty string"));
    }

    #[test]
    fn loom_folder_parsers_reject_wrong_types_but_allow_absent_optional_fields() {
        let row = folder_to_row(&serde_json::json!({
            "folder_id": "folder-1",
            "workspace_id": "ws-1",
            "name": "Inbox",
            "sort_mode": "manual",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .expect("absent optional folder fields are legitimate");
        assert_eq!(row.parent_folder_id, None);
        assert_eq!(row.color, None);

        for (field, bad) in [
            ("name", serde_json::json!(7)),
            ("parent_folder_id", serde_json::json!(7)),
            ("color", serde_json::json!(false)),
            ("sort_order", serde_json::json!("first")),
            ("project_ref", serde_json::json!([])),
            ("created_at", serde_json::json!(false)),
        ] {
            let mut malformed = serde_json::json!({
                "folder_id":"folder-1", "workspace_id":"ws-1", "name":"Inbox",
                "sort_mode":"manual", "created_at":"2026-01-01T00:00:00Z",
                "updated_at":"2026-01-01T00:00:00Z"
            });
            malformed[field] = bad;
            assert!(
                folder_to_row(&malformed).is_err(),
                "must fail closed: {malformed}"
            );
        }

        let named_color = folder_to_row(&serde_json::json!({
            "folder_id":"folder-color", "workspace_id":"ws-1", "name":"Color",
            "color":"red", "sort_mode":"manual", "created_at":"2026-01-01T00:00:00Z",
            "updated_at":"2026-01-01T00:00:00Z"
        }))
        .expect("named colors are legal backend values");
        assert_eq!(named_color.color.as_deref(), Some("red"));

        let leaf = block_to_leaf(&serde_json::json!({
            "block_id": "block-1",
            "workspace_id": "ws-1",
            "title": null,
            "content_type": "note",
            "pinned": false,
            "favorite": false,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "derived": {}
        }))
        .expect("nullable optional title is legitimate");
        assert_eq!(leaf.title, "block-1");
        for (field, bad) in [
            ("title", serde_json::json!(9)),
            ("content_type", serde_json::json!(false)),
            ("pinned", serde_json::json!("false")),
            ("pin_order", serde_json::json!([])),
            ("derived", serde_json::json!(null)),
            ("document_id", serde_json::json!({})),
        ] {
            let mut malformed = serde_json::json!({
                "block_id":"block-1", "workspace_id":"ws-1", "title":"Note",
                "content_type":"note", "pinned":false, "favorite":false,
                "created_at":"2026-01-01T00:00:00Z", "updated_at":"2026-01-01T00:00:00Z",
                "derived":{}
            });
            malformed[field] = bad;
            assert!(
                block_to_leaf(&malformed).is_err(),
                "must fail closed: {malformed}"
            );
        }
    }

    #[test]
    fn loom_folder_crud_builders_match_verified_routes_and_partial_bodies() {
        let rt = rt();
        let client = LoomFolderClient::new(BASE, rt.handle().clone());
        let create = client.create_folder_request("ws-7", "Child", Some("parent-1"), Some(4));
        assert_eq!(create.method, HttpMethod::Post);
        assert_eq!(
            create.url,
            "http://test.local:1234/workspaces/ws-7/loom/folders"
        );
        assert_eq!(
            create.body,
            Some(serde_json::json!({"name":"Child","parent_folder_id":"parent-1","sort_order":4}))
        );

        let rename = client.rename_folder_request("ws-7", "folder-1", "Renamed");
        assert_eq!(rename.method, HttpMethod::Patch);
        assert_eq!(rename.body, Some(serde_json::json!({"name":"Renamed"})));

        let move_root = client.move_folder_request("ws-7", "folder-1", None, None);
        assert_eq!(move_root.method, HttpMethod::Patch);
        assert_eq!(
            move_root.body,
            Some(serde_json::json!({"parent_folder_id":null,"sort_order":null}))
        );

        let delete = client.delete_folder_request("ws-7", "folder-1");
        assert_eq!(delete.method, HttpMethod::Delete);
        assert_eq!(delete.body, None);
    }

    // ── MT-021 LoomGraphClient: verified URL/query builders + a live round-trip parse ────────────────

    #[test]
    fn loom_graph_global_request_url() {
        let rt = rt();
        let c = LoomGraphClient::new(BASE, rt.handle().clone());
        let spec = c.global_request("ws-7");
        assert_eq!(spec.method, HttpMethod::Get);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws-7/loom/graph/global"
        );
        assert_eq!(
            spec.query,
            vec![
                ("node_limit".to_owned(), "5000".to_owned()),
                ("hub_degree_threshold".to_owned(), "0".to_owned()),
            ],
            "global graph disables hub suppression and requests the backend hard ceiling"
        );
    }

    #[test]
    fn loom_graph_local_request_url_and_query() {
        let rt = rt();
        let c = LoomGraphClient::new(BASE, rt.handle().clone());
        let spec = c.local_request("ws-7", "block-42");
        assert_eq!(spec.method, HttpMethod::Get);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws-7/loom/graph/local"
        );
        // The focused block's stable id drives canonical traversal; title search is not involved.
        assert_eq!(
            spec.query,
            vec![
                ("start_block_id".to_owned(), "block-42".to_owned()),
                ("max_depth".to_owned(), "2".to_owned()),
                ("node_limit".to_owned(), "200".to_owned()),
            ]
        );
    }

    /// WP-KERNEL-012 MT-080 (AC-080-3 / MT-060): the depth-parameterized builder carries the NEW
    /// `max_depth` (the re-query the host fires on `GraphEvent::DepthChanged`) on the SAME verified
    /// endpoint, and clamps an out-of-range depth into `[MIN..=MAX]_BACKLINK_DEPTH` (RISK-080-3).
    #[test]
    fn loom_graph_local_request_with_depth_carries_and_clamps_max_depth() {
        let rt = rt();
        let c = LoomGraphClient::new(BASE, rt.handle().clone());

        // A valid in-range depth is carried verbatim on the SAME graph/local URL (NO new endpoint).
        let spec = c.local_request_with_depth("ws-7", "block-42", 4);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws-7/loom/graph/local"
        );
        assert_eq!(
            spec.query,
            vec![
                ("start_block_id".to_owned(), "block-42".to_owned()),
                ("max_depth".to_owned(), "4".to_owned()),
                ("node_limit".to_owned(), "200".to_owned()),
            ],
            "the new depth replaces the default max_depth on the verified endpoint"
        );

        // An abusive over-range depth clamps DOWN to MAX (never reaches the backend as an abusive
        // traversal); a zero/under-range depth clamps UP to MIN.
        let too_deep = c.local_request_with_depth("ws-7", "T", 99);
        assert_eq!(
            too_deep.query[1],
            ("max_depth".to_owned(), MAX_BACKLINK_DEPTH.to_string())
        );
        let too_shallow = c.local_request_with_depth("ws-7", "T", 0);
        assert_eq!(
            too_shallow.query[1],
            ("max_depth".to_owned(), MIN_BACKLINK_DEPTH.to_string())
        );

        // The non-depth `local_request` still equals the default-depth path (one builder, no drift).
        assert_eq!(
            c.local_request("ws-7", "X").query,
            c.local_request_with_depth("ws-7", "X", DEFAULT_BACKLINK_DEPTH)
                .query
        );
    }

    #[test]
    fn loom_graph_projection_requires_truncation_and_accepts_omitted_empty_suppression() {
        let projection = parse_graph_projection(serde_json::json!({
            "nodes": [], "edges": [], "truncated": false
        }))
        .expect("the backend omits an empty suppressed_hub_ids list");
        assert!(projection.suppressed_hub_ids.is_empty());

        for (value, expected) in [
            (
                serde_json::json!({
                    "nodes": [], "edges": [], "suppressed_hub_ids": []
                }),
                "LoomGraph.truncated must be a bool",
            ),
            (
                serde_json::json!({
                    "nodes": [], "edges": [], "truncated": "false", "suppressed_hub_ids": []
                }),
                "LoomGraph.truncated must be a bool",
            ),
            (
                serde_json::json!({
                    "nodes": [], "edges": [], "truncated": false,
                    "suppressed_hub_ids": "hub-1"
                }),
                "LoomGraph.suppressed_hub_ids must be an array",
            ),
        ] {
            let error = parse_graph_projection(value).expect_err("malformed metadata must fail");
            assert!(
                error.to_string().contains(expected),
                "expected '{expected}', got '{error}'"
            );
        }
    }

    #[test]
    fn loom_graph_projection_rejects_non_string_suppressed_hub_ids() {
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!(7),
            serde_json::json!(""),
            serde_json::json!("   "),
        ] {
            let error = parse_graph_projection(serde_json::json!({
                "nodes": [],
                "edges": [],
                "truncated": false,
                "suppressed_hub_ids": [invalid]
            }))
            .expect_err("every suppressed hub id must be a non-empty string");
            assert!(error
                .to_string()
                .contains("suppressed_hub_ids[0] must be a non-empty string"));
        }
    }

    #[test]
    fn loom_graph_projection_rejects_whitespace_node_and_edge_identities() {
        let nodes = serde_json::json!([
            {"block":{"block_id":"b1","title":"One","content_type":"note"}},
            {"block":{"block_id":"b2","title":"Two","content_type":"note"}}
        ]);
        let edge = |source: &str, target: &str, edge_type: &str| {
            serde_json::json!({
                "edge": {
                    "source_block_id": source,
                    "target_block_id": target,
                    "edge_type": edge_type
                }
            })
        };

        let malformed = [
            serde_json::json!({
                "nodes": [{"block":{"block_id":"   ","title":"Blank","content_type":"note"}}],
                "edges": [],
                "truncated": false
            }),
            serde_json::json!({
                "nodes": nodes,
                "edges": [edge("   ", "b2", "mention")],
                "truncated": false
            }),
            serde_json::json!({
                "nodes": nodes,
                "edges": [edge("b1", "\t", "mention")],
                "truncated": false
            }),
            serde_json::json!({
                "nodes": nodes,
                "edges": [edge("b1", "b2", "   ")],
                "truncated": false
            }),
        ];

        for projection in malformed {
            parse_graph_projection(projection)
                .expect_err("blank/whitespace graph identities must fail closed");
        }
    }

    /// WP-KERNEL-012 MT-080 (AC-080-2 / MT-061): the canvas resize + clear-group request builders PATCH the
    /// SAME verified placement URL the `group_request` uses; only the body differs (`{w,h}` for a resize,
    /// `{clear_group: true}` for a clear). The clear body is asserted against the REAL backend's accepted
    /// contract (`UpdatePlacementRequest.clear_group` in `src/backend/handshake_core/src/api/loom.rs`),
    /// NOT the serializer's own historical output: `{"group_id": null}` is a verified backend no-op (it
    /// deserializes to `group_id: None` and leaves the group unchanged), so only `{"clear_group": true}`
    /// actually clears the section assignment end-to-end.
    #[test]
    fn canvas_board_resize_move_and_clear_group_requests() {
        let rt = rt();
        let c = CanvasBoardClient::new(BASE, rt.handle().clone());

        let resize = c.resize_request("ws-7", "p-9", 320.0, 180.0);
        assert_eq!(resize.method, HttpMethod::Patch);
        assert_eq!(
            resize.url,
            "http://test.local:1234/workspaces/ws-7/loom/canvas-placements/p-9"
        );
        assert_eq!(
            resize.body,
            Some(serde_json::json!({ "w": 320.0, "h": 180.0 }))
        );

        let clear = c.clear_group_request("ws-7", "p-9");
        assert_eq!(clear.method, HttpMethod::Patch);
        assert_eq!(
            clear.url,
            "http://test.local:1234/workspaces/ws-7/loom/canvas-placements/p-9"
        );
        // The backend clears the group ONLY on `clear_group: true`; `{"group_id": null}` is a no-op.
        assert_eq!(clear.body, Some(serde_json::json!({ "clear_group": true })));

        // The assign (Some group) arm reuses the existing verified group_request (same URL + verb).
        let assign = c.group_request("ws-7", "p-9", "section-2");
        assert_eq!(
            assign.url, resize.url,
            "assign-section reuses the same placement PATCH URL"
        );
        assert_eq!(
            assign.body,
            Some(serde_json::json!({ "group_id": "section-2" }))
        );

        let moved_into = c.move_request("ws-7", "p-9", 85.0, 110.0, Some("section-2"));
        assert_eq!(moved_into.method, HttpMethod::Patch);
        assert_eq!(moved_into.url, resize.url);
        assert_eq!(
            moved_into.body,
            Some(serde_json::json!({
                "x": 85.0,
                "y": 110.0,
                "group_id": "section-2"
            }))
        );

        let moved_out = c.move_request("ws-7", "p-9", 12.0, -4.0, None);
        assert_eq!(moved_out.method, HttpMethod::Patch);
        assert_eq!(moved_out.url, resize.url);
        assert_eq!(
            moved_out.body,
            Some(serde_json::json!({
                "x": 12.0,
                "y": -4.0,
                "clear_group": true
            }))
        );
    }

    #[test]
    fn stage_capture_canvas_card_persists_complete_provenance() {
        let rt = rt();
        let client = CanvasBoardClient::new(BASE, rt.handle().clone());
        let spec = client.create_stage_capture_card_request(
            "ws-7",
            "canvas-2",
            "artifact-9",
            "abc123",
            "artifact://sha256/abc123",
            "stage-route-node-canvas-2-node-9",
            40.0,
            50.0,
            320.0,
            180.0,
        );

        assert_eq!(spec.method, HttpMethod::Post);
        assert_eq!(
            spec.url,
            "http://test.local:1234/workspaces/ws-7/loom/canvas-boards/canvas-2/cards"
        );
        let body = spec.body.as_ref().expect("stage card request has a body");
        let encoded_reference = body["body"]
            .as_str()
            .expect("stage card body carries the encoded provenance reference");
        let decoded_reference: CanvasStageCaptureReference =
            serde_json::from_str(encoded_reference).expect("stage provenance decodes");
        let expected_reference = CanvasStageCaptureReference {
            schema_id: CANVAS_STAGE_CAPTURE_REF_SCHEMA.to_owned(),
            artifact_id: "artifact-9".to_owned(),
            sha256: "abc123".to_owned(),
            manifest_ref: "artifact://sha256/abc123".to_owned(),
            causal_action_id: "stage-route-node-canvas-2-node-9".to_owned(),
        };
        assert_eq!(decoded_reference, expected_reference);
        let expected_wire = serde_json::json!({
            "schema_id": CANVAS_STAGE_CAPTURE_REF_SCHEMA,
            "artifact_id": "artifact-9",
            "sha256": "abc123",
            "manifest_ref": "artifact://sha256/abc123",
            "causal_action_id": "stage-route-node-canvas-2-node-9",
        });
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(encoded_reference)
                .expect("encoded provenance is JSON"),
            expected_wire,
            "the nested persisted reference pins the external wire keys"
        );
        assert_eq!(
            body["stage_provenance"], expected_wire,
            "the structured mirror pins the same external wire keys"
        );
        assert_eq!(
            (
                &body["title"],
                &body["x"],
                &body["y"],
                &body["w"],
                &body["h"]
            ),
            (
                &serde_json::json!("Stage capture artifact-9"),
                &serde_json::json!(40.0),
                &serde_json::json!(50.0),
                &serde_json::json!(320.0),
                &serde_json::json!(180.0),
            )
        );

        let compensate = client.compensate_stage_capture_card_request(
            "ws-7",
            "canvas-2",
            "placement-3",
            "block-4",
            "artifact-9",
            "abc123",
            "artifact://sha256/abc123",
            "stage-route-node-canvas-2-node-9",
        );
        assert_eq!(compensate.method, HttpMethod::Post);
        assert_eq!(
            compensate.url,
            "http://test.local:1234/workspaces/ws-7/loom/canvas-boards/canvas-2/stage-cards/placement-3/compensate"
        );
        assert_eq!(
            compensate.body,
            Some(serde_json::json!({
                "placed_block_id": "block-4",
                "stage_provenance": {
                    "schema_id": CANVAS_STAGE_CAPTURE_REF_SCHEMA,
                    "artifact_id": "artifact-9",
                    "sha256": "abc123",
                    "manifest_ref": "artifact://sha256/abc123",
                    "causal_action_id": "stage-route-node-canvas-2-node-9",
                }
            }))
        );
    }

    /// WP-KERNEL-012 MT-080: `placement_from_json` reads the backend's durable `is_text_card` flag.
    /// `true` yields a [`CanvasCardKind::TextCard`] (inline-editable across sessions), `false`/absent a
    /// [`CanvasCardKind::BlockRef`] — so a reloaded text card no longer depends on same-session host-origin
    /// tracking to stay inline-editable.
    #[test]
    fn placement_from_json_reads_is_text_card_flag() {
        let text = placement_from_json(&serde_json::json!({
            "placement_id": "p-text",
            "placed_block_id": "blk-text",
            "x": 10.0, "y": 20.0, "w": 200.0, "h": 120.0,
            "is_text_card": true
        }))
        .expect("text placement parses");
        assert_eq!(
            text.card_kind,
            CanvasCardKind::TextCard,
            "is_text_card:true marks a TextCard"
        );
        assert!(
            text.card_kind.is_text_card(),
            "TextCard is inline-editable across sessions"
        );
        // The editor buffer is seeded (empty) so a double-click opens an editable card — never block content.
        assert_eq!(text.live_body.as_deref(), Some(""));

        let block_ref = placement_from_json(&serde_json::json!({
            "placement_id": "p-ref",
            "placed_block_id": "blk-ref",
            "x": 0.0, "y": 0.0, "w": 200.0, "h": 120.0,
            "is_text_card": false
        }))
        .expect("block-ref placement parses");
        assert_eq!(
            block_ref.card_kind,
            CanvasCardKind::BlockRef,
            "is_text_card:false stays a BlockRef"
        );

        // Absent field is the serde-default false -> BlockRef (never a fabricated TextCard).
        let defaulted = placement_from_json(&serde_json::json!({
            "placement_id": "p-none",
            "placed_block_id": "blk-none",
            "x": 0.0, "y": 0.0, "w": 200.0, "h": 120.0
        }))
        .expect("defaulted placement parses");
        assert_eq!(defaulted.card_kind, CanvasCardKind::BlockRef);
        assert!(!defaulted.card_kind.is_text_card());
    }

    /// End-to-end: the REAL `fetch_global` spawn path hits a live capture server and parses the verified
    /// canonical `LoomGraph` payload into real nodes + edges (proves the client is genuinely CONSUMED —
    /// dispatch -> reqwest -> wire -> parse — not just arithmetic).
    #[test]
    fn loom_graph_global_fetch_parses_blocks() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let client = LoomGraphClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: LoomGraphCell = Arc::new(Mutex::new(VecDeque::new()));
        client.fetch_global("ws1", 41, cell.clone());

        let body = r#"{"nodes":[
            {"block":{"block_id":"b1","title":"Alpha","content_type":"note"},"depth":0,"degree":1,"stale":false},
            {"block":{"block_id":"b2","title":"Beta","content_type":"file"},"depth":0,"degree":2,"stale":false},
            {"block":{"block_id":"b3","title":null,"content_type":"tag_hub"},"depth":0,"degree":1,"stale":false}
        ],"edges":[
            {"edge":{"edge_id":"e1","source_block_id":"b1","target_block_id":"b2","edge_type":"mention"},"stale":false},
            {"edge":{"edge_id":"e2","source_block_id":"b2","target_block_id":"b3","edge_type":"tag"},"stale":false}
        ],"truncated":true,"suppressed_hub_ids":["hub-capped"]}"#;
        let request_line = capture_one_request_reply(listener, body);
        assert!(
            request_line.contains("GET /workspaces/ws1/loom/graph/global?"),
            "global fetch hits graph/global (got '{request_line}')"
        );

        rt.block_on(async {
            for _ in 0..50 {
                if !cell.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let delivery = cell.lock().unwrap().pop_front().expect("graph delivered");
        assert_eq!(
            delivery.request,
            LoomGraphRequestIdentity::global(41, "ws1"),
            "the completion preserves its host generation and workspace identity"
        );
        let data = delivery.result.expect("parse ok");
        assert_eq!(data.nodes.len(), 3, "3 seeded blocks -> 3 nodes");
        assert_eq!(data.nodes[0].block_id, "b1");
        assert_eq!(data.nodes[0].content_type, "note");
        // A null title falls back to the block id (never label-less).
        assert_eq!(
            data.nodes[2].title, "b3",
            "null title falls back to block_id"
        );
        assert_eq!(
            data.edges.len(),
            2,
            "canonical projection carries real edges"
        );
        assert_eq!(data.edges[0].source, "b1");
        assert_eq!(data.edges[0].target, "b2");
        assert_eq!(data.edges[0].edge_type, "mention");
        assert!(
            data.truncated,
            "a valid capped projection remains renderable and carries honest truncation metadata"
        );
        assert_eq!(data.suppressed_hub_ids, vec!["hub-capped"]);
    }

    /// AC8 binding: a backend 5xx (non-success status) delivers Err, NOT a panic and NOT a fake graph.
    #[test]
    fn loom_graph_global_fetch_error_on_5xx() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let client = LoomGraphClient::new(base.clone(), rt.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(&base)));
        let cell: LoomGraphCell = Arc::new(Mutex::new(VecDeque::new()));
        client.fetch_global("ws1", 42, cell.clone());

        // Reply 503 (backend unreachable analog).
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        rt.block_on(async {
            for _ in 0..50 {
                if !cell.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let delivery = cell.lock().unwrap().pop_front().expect("graph delivered");
        assert_eq!(
            delivery.request,
            LoomGraphRequestIdentity::global(42, "ws1")
        );
        let delivered = delivery.result;
        assert!(
            delivered.is_err(),
            "AC8: a 5xx must deliver Err (got {delivered:?}), never a fake graph"
        );
    }

    // ── LoomTagClient: tag-list and add-tag parsers (verified backend response shapes) ────────────────

    #[test]
    fn tag_name_request_preserves_the_complete_canonical_key() {
        let runtime = rt();
        let client = LoomTagClient::new(BASE, runtime.handle().clone());
        let request = client.resolve_tag_name_request("ws1", "area/rust");
        assert_eq!(request.url, format!("{BASE}/workspaces/ws1/loom/tags/resolve-name"));
        assert_eq!(request.query, vec![("canonical_name".to_owned(), "area/rust".to_owned())]);
        let invalid = client.resolve_tag_name_request("ws1", " #Rüst & exact ");
        assert_eq!(invalid.query[0].1, " #Rüst & exact ", "the server validates; the client never repairs identity");
    }

    #[test]
    fn tag_name_resolution_parser_preserves_outcomes_and_rejects_malformed_identity() {
        assert_eq!(parse_tag_name_resolution(serde_json::json!({"status":"missing"})).unwrap(),
            TagNameResolution::Missing {});
        assert_eq!(parse_tag_name_resolution(serde_json::json!({"status":"resolved","block_id":"exact-id"})).unwrap(),
            TagNameResolution::Resolved { block_id: "exact-id".into() });
        assert_eq!(parse_tag_name_resolution(serde_json::json!({"status":"ambiguous","block_ids":["a","b"]})).unwrap(),
            TagNameResolution::Ambiguous { block_ids: vec!["a".into(), "b".into()] });
        for malformed in [
            serde_json::json!({"status":"resolved","block_id":""}),
            serde_json::json!({"status":"resolved","title":"Rust"}),
            serde_json::json!({"status":"missing","block_id":"hidden-id"}),
            serde_json::json!({"status":"ambiguous","block_ids":["a"]}),
            serde_json::json!({"status":"ambiguous","block_ids":["a","a"]}),
            serde_json::json!({"status":"ambiguous","block_ids":["b","a"]}),
            serde_json::json!({"status":"denied"}),
        ] { assert!(parse_tag_name_resolution(malformed).is_err()); }
    }

    #[test]
    fn tag_name_transport_without_account_delivers_error_without_network() {
        let runtime = rt();
        let client = LoomTagClient::new(BASE, runtime.handle().clone());
        let cell: TagNameResolutionCell = Arc::new(Mutex::new(VecDeque::new()));
        client.resolve_tag_name_with_identity("ws1", 7, "rust", 9, cell.clone());
        runtime.block_on(async {
            for _ in 0..20 {
                if !cell.lock().unwrap().is_empty() { break; }
                tokio::task::yield_now().await;
            }
        });
        let delivery = cell.lock().unwrap().pop_front().expect("attributed login failure");
        assert_eq!((delivery.workspace_id.as_str(), delivery.workspace_epoch,
            delivery.canonical_name.as_str(), delivery.sequence), ("ws1", 7, "rust", 9));
        assert!(delivery.account.is_none());
        assert!(delivery.result.unwrap_err().contains("Account login required"));
    }

    #[test]
    fn tag_name_transport_preserves_exact_identity_and_http_denial() {
        use std::io::{Read, Write};
        for denied in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline, "tag-name request never arrived");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("tag-name accept: {error}"),
                    }
                };
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0 && request.len() < 8192);
                    request.extend_from_slice(&buffer[..count]);
                }
                let body = if denied { "{}" } else { r#"{"status":"resolved","block_id":"canonical-id"}"# };
                let status = if denied { "403 Forbidden" } else { "200 OK" };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
                String::from_utf8(request).unwrap()
            });
            let runtime = rt();
            let account = crate::local_account::mock_account_context(&base);
            let client = LoomTagClient::new(&base, runtime.handle().clone())
                .with_authenticated_context(Some(account.clone()));
            let cell: TagNameResolutionCell = Arc::new(Mutex::new(VecDeque::new()));
            client.resolve_tag_name_with_identity("ws1", 17, "area/rust", 23, cell.clone());
            runtime.block_on(async {
                for _ in 0..300 {
                    if !cell.lock().unwrap().is_empty() { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            let request = server.join().expect("owned tag-name peer joins");
            let target = request.lines().next().unwrap().split_whitespace().nth(1).unwrap();
            let url = reqwest::Url::parse(&format!("{base}{target}")).unwrap();
            assert_eq!(url.path(), "/workspaces/ws1/loom/tags/resolve-name");
            assert_eq!(url.query_pairs().map(|(key, value)| (key.into_owned(), value.into_owned())).collect::<Vec<_>>(),
                vec![("canonical_name".to_owned(), "area/rust".to_owned())]);
            assert!(request.to_ascii_lowercase().contains("x-hsk-session-token:"));
            let delivery = cell.lock().unwrap().pop_front().expect("tag-name result delivered");
            assert_eq!((delivery.workspace_id.as_str(), delivery.workspace_epoch,
                delivery.canonical_name.as_str(), delivery.sequence), ("ws1", 17, "area/rust", 23));
            assert!(Arc::ptr_eq(delivery.account.as_ref().unwrap(), &account));
            if denied {
                assert!(delivery.result.unwrap_err().contains("403"), "denial never becomes missing");
            } else {
                assert_eq!(delivery.result.unwrap(), TagNameResolution::Resolved { block_id: "canonical-id".into() });
            }
        }
    }

    fn valid_tag_test_block(id: &str, title: &str, content_type: &str) -> serde_json::Value {
        serde_json::json!({
            "block_id": id,
            "workspace_id": "ws1",
            "document_id": null,
            "asset_id": null,
            "original_filename": null,
            "content_hash": null,
            "journal_date": null,
            "imported_at": null,
            "title": title,
            "content_type": content_type,
            "pinned": false,
            "favorite": false,
            "pin_order": null,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "derived": {}
        })
    }

    #[test]
    fn tag_entries_do_not_label_backlink_count_as_member_count() {
        let mut row = valid_tag_test_block("tag-rust", "Rust", "tag_hub");
        row["derived"]["backlink_count"] = serde_json::json!(4);
        let entry = block_to_tag_entry(&row).expect("tag row parses");

        assert_eq!(
            entry.member_count, None,
            "AC1: backlink_count includes non-member backlinks and must not be labeled as member_count"
        );
    }

    #[test]
    fn tag_entries_parse_member_count_from_explicit_member_evidence() {
        let mut explicit_json = valid_tag_test_block("tag-rust", "Rust", "tag_hub");
        explicit_json["member_count"] = serde_json::json!(4);
        let explicit = block_to_tag_entry(&explicit_json).expect("tag row parses");
        assert_eq!(explicit.member_count, Some(4));

        let mut tagged_json = valid_tag_test_block("tag-design", "Design", "tag_hub");
        tagged_json["tagged_blocks"] = serde_json::json!([{}, {}]);
        let tagged_blocks = block_to_tag_entry(&tagged_json).expect("tag row parses");
        assert_eq!(
            tagged_blocks.member_count,
            Some(2),
            "tagged_blocks.len() is exact member evidence"
        );
    }

    #[test]
    fn tag_transport_parsers_fail_closed_on_malformed_success_payloads() {
        assert!(parse_tag_entries_page(&serde_json::json!({})).is_err());

        let mut valid = valid_tag_test_block("tag-valid", "Valid", "tag_hub");
        let malformed = serde_json::json!([valid.clone(), { "block_id": "partial" }]);
        assert!(
            parse_tag_entries_page(&malformed).is_err(),
            "one malformed successful row rejects the complete list"
        );

        valid["member_count"] = serde_json::json!("four");
        assert!(
            block_to_tag_entry(&valid).is_err(),
            "wrong-typed explicit counts fail closed"
        );

        let hub_block = valid_tag_test_block("tag-valid", "Valid", "tag_hub");
        let member = valid_tag_test_block("member-1", "Member", "note");
        let valid_detail = serde_json::json!({
            "block": hub_block,
            "sub_tags": [],
            "tagged_blocks": [member],
            "backlink_count": 0
        });
        assert_eq!(
            parse_tag_hub_detail(&valid_detail, "tag-valid")
                .expect("canonical detail parses")
                .1
                .len(),
            1
        );
        let mut malformed_detail = valid_detail;
        malformed_detail["tagged_blocks"] = serde_json::json!([{"block_id":"partial"}]);
        assert!(
            parse_tag_hub_detail(&malformed_detail, "tag-valid").is_err(),
            "malformed detail members are not silently dropped"
        );
        assert!(
            parse_tag_members(&serde_json::json!({"blocks": []})).is_err(),
            "wrong top-level member shape is not reinterpreted as empty"
        );
    }

    #[test]
    fn tag_list_fetches_complete_pagination_beyond_first_hundred() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind tag paging server");
        let base = format!("http://{}", listener.local_addr().expect("server address"));
        let server = std::thread::spawn(move || {
            let mut request_lines = Vec::new();
            for (page_index, count) in [(0usize, 500usize), (1usize, 1usize)] {
                let (mut stream, _) = listener.accept().expect("accept tag page request");
                let mut bytes = [0u8; 4096];
                let read = stream.read(&mut bytes).expect("read tag page request");
                let request = String::from_utf8_lossy(&bytes[..read]);
                request_lines.push(request.lines().next().unwrap_or_default().to_owned());
                let rows: Vec<_> = (0..count)
                    .map(|index| {
                        let id = format!("tag-{:04}", page_index * 500 + index);
                        valid_tag_test_block(&id, &id, "tag_hub")
                    })
                    .collect();
                let body = serde_json::to_string(&rows).expect("serialize tag page");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write tag page response");
            }
            request_lines
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tag paging runtime");
        let client = reqwest::Client::new();
        let tags = rt
            .block_on(fetch_all_tag_entries(
                &client,
                Some(crate::local_account::mock_account_context(&base)),
                &format!("{base}/workspaces/ws1/loom/tags"),
            ))
            .expect("all tag pages parse");
        assert_eq!(
            tags.len(),
            501,
            "every tag beyond the first 100 is retained"
        );
        assert_eq!(tags[500].block_id, "tag-0500");
        let request_lines = server.join().expect("tag paging server joins");
        assert!(request_lines[0].contains("limit=500&offset=0"));
        assert!(request_lines[1].contains("limit=500&offset=500"));
    }

    /// AC6 / Spec-Realism Gate: the add-tag candidate parser MUST read the VERIFIED `/loom/search` shape
    /// `Vec<LoomBlockSearchResult>` = `[{ "block": { "block_id", "title" }, "score" }]` — `block_id`/`title`
    /// are nested UNDER `block`, not at the entry top level. This feeds the exact wrapper shape and asserts
    /// a candidate is produced; a top-level-only read (the prior bug) would yield ZERO candidates and an
    /// always-empty add-tag popup against the real backend. This exercises the parse directly (NOT the
    /// widget's own `AddTagCandidate::new`, which the existing PROOF5 test injects).
    #[test]
    fn add_tag_candidates_parse_verified_search_result_shape() {
        // The verified LoomBlockSearchResult wrapper: { block: {...}, score }.
        let response = serde_json::json!([
            { "block": { "block_id": "blk-1", "title": "Rust notes" }, "score": 0.9 },
            { "block": { "block_id": "blk-2", "title": "" }, "score": 0.4 },
        ]);
        let candidates = parse_add_tag_candidates(&response).expect("verified shape parses");
        assert_eq!(
            candidates.len(),
            2,
            "verified [{{block,score}}] shape must yield one candidate per entry (got {candidates:?})"
        );
        assert_eq!(candidates[0].block_id, "blk-1");
        assert_eq!(candidates[0].title, "Rust notes");
        // The backend-provided title is preserved exactly.
        assert_eq!(candidates[1].block_id, "blk-2");
        assert_eq!(candidates[1].title, "");
    }

    #[test]
    fn graph_search_page_parser_rejects_partial_or_wrapped_payloads() {
        let valid = serde_json::json!([{
            "source_kind": "document", "result_kind": "knowledge_entity", "ref_id": "KRD-1",
            "title": "A", "excerpt": "B", "score": 1.0, "metadata": {}
        }]);
        assert_eq!(parse_graph_search_page(&valid).unwrap().len(), 1);
        assert!(parse_graph_search_page(&serde_json::json!({"results": valid})).is_err());
        assert!(
            parse_graph_search_page(&serde_json::json!([
                {"source_kind":"document","result_kind":"knowledge_entity","ref_id":"KRD-1","title":"A","excerpt":"B","score":1.0},
                {"source_kind":"document","result_kind":"knowledge_entity","title":"A","excerpt":"B","score":1.0}
            ]))
            .is_err(),
            "one malformed row rejects the whole page"
        );
        assert!(parse_graph_search_page(&serde_json::json!([{
            "source_kind":"unknown", "result_kind":"knowledge_entity", "ref_id":"KRD-1",
            "title":"A", "excerpt":"B", "score":1.0
        }]))
        .is_err());
        assert!(
            parse_graph_search_page(&serde_json::json!([{
                "result_kind":"knowledge_entity", "ref_id":"KRD-1",
                "title":"A", "excerpt":"B", "score":1.0
            }]))
            .is_err(),
            "producer-required source_kind must not be defaulted"
        );
        assert!(
            parse_graph_search_page(&serde_json::json!([{
                "source_kind":"document", "result_kind":"knowledge_entity", "ref_id":"KRD-1",
                "excerpt":"B", "score":1.0
            }]))
            .is_err(),
            "producer-required title must not be defaulted by the consumer"
        );
        assert!(
            parse_graph_search_page(&serde_json::json!([{
                "source_kind":"document", "result_kind":"knowledge_entity", "ref_id":"KRD-1",
                "title":"A", "score":1.0
            }]))
            .is_err(),
            "producer-required excerpt must not be defaulted by the consumer"
        );
        assert!(
            parse_graph_search_page(&serde_json::json!([{
                "source_kind":"document", "result_kind":"knowledge_entity", "ref_id":"KRD-1",
                "title":"A", "excerpt":42, "score":1.0
            }]))
            .is_err(),
            "non-string excerpt fails closed"
        );
        assert!(
            parse_graph_search_page(&serde_json::json!([{
                "source_kind":"document", "result_kind":"knowledge_entity", "ref_id":"KRD-1",
                "title":"A", "excerpt":"B"
            }]))
            .is_err(),
            "producer-required score must not be defaulted by the consumer"
        );
        assert!(
            parse_graph_search_page(&serde_json::json!([{
                "source_kind":"document", "result_kind":"knowledge_entity", "ref_id":"KRD-1",
                "title":"A", "excerpt":"B", "score":"NaN"
            }]))
            .is_err(),
            "non-numeric/non-finite score spellings fail closed"
        );
        for invalid_block in [serde_json::json!(7), serde_json::json!([{}])] {
            assert!(
                parse_graph_search_page(&serde_json::json!([{
                    "source_kind":"loom_block", "result_kind":"loom_block", "ref_id":"blk-1",
                    "title":"A", "excerpt":"B", "score":1.0, "block": invalid_block
                }]))
                .is_err(),
                "primitive/array optional block must fail closed"
            );
        }
        let canonical_block = serde_json::json!({
            "block_id":"blk-1", "workspace_id":"WS-1", "content_type":"note",
            "title":"A", "pinned":false, "favorite":false, "pin_order":null,
            "created_at":"2026-07-15T00:00:00Z", "updated_at":"2026-07-15T00:00:00Z",
            "derived":{}
        });
        assert!(parse_graph_search_page(&serde_json::json!([{
            "source_kind":"loom_block", "result_kind":"loom_block", "ref_id":"blk-1",
            "title":"A", "excerpt":"B", "score":1.0, "block": canonical_block
        }]))
        .is_ok());
        assert!(parse_graph_search_page(&serde_json::json!([{
            "source_kind":"document", "result_kind":"knowledge_entity", "ref_id":"KRD-1",
            "title":"A", "excerpt":"B", "score":1.0, "block":null
        }]))
        .is_ok());
    }

    #[test]
    fn bookmark_response_parser_rejects_wrong_or_partial_producer_shapes() {
        let valid = serde_json::json!({
            "workspace_id": "WS-1",
            "bookmark_state": {"schema_id":"hsk.workspace_search_bookmark_state@1","bookmarks":[]},
            "updated_at": "2026-07-15T00:00:00Z",
            "event_ledger_event_id": "evt-1"
        });
        let (parsed_state, receipt) =
            parse_bookmark_response(&valid, "WS-1", false).expect("valid producer response");
        assert_eq!(parsed_state, valid["bookmark_state"]);
        assert_eq!(receipt.as_deref(), Some("evt-1"));
        assert!(
            parse_bookmark_response(&serde_json::json!({"bookmark_state": {}}), "WS-1", true)
                .is_err()
        );
        assert!(parse_bookmark_response(
            &serde_json::json!({"workspace_id":"WS-2","bookmark_state":{}}),
            "WS-1",
            true
        )
        .is_err());
        assert!(
            parse_bookmark_response(&serde_json::json!({"workspace_id":"WS-1"}), "WS-1", true)
                .is_err()
        );
        let (empty_state, empty_receipt) = parse_bookmark_response(
            &serde_json::json!({
                "workspace_id":"WS-1",
                "bookmark_state":null,
                "updated_at":null,
                "event_ledger_event_id":null
            }),
            "WS-1",
            true,
        )
        .expect("absent GET state");
        assert_eq!(empty_state, serde_json::json!({}));
        assert_eq!(empty_receipt, None);
        assert!(parse_bookmark_response(
            &serde_json::json!({"workspace_id":"WS-1","bookmark_state":null}),
            "WS-1",
            false
        )
        .is_err());
    }

    #[test]
    fn add_tag_candidates_reject_unverified_wrappers_and_malformed_rows() {
        let bare = serde_json::json!([{ "block_id": "b9", "title": "Bare", "score": 1.0 }]);
        assert!(parse_add_tag_candidates(&bare).is_err());
        let wrapped = serde_json::json!({
            "results": [{ "block": { "block_id": "b10", "title": "Wrapped" }, "score": 1.0 }]
        });
        assert!(parse_add_tag_candidates(&wrapped).is_err());
        assert!(parse_add_tag_candidates(&serde_json::json!([
            { "block": { "block_id": "", "title": "Bad" }, "score": 1.0 }
        ]))
        .is_err());
        assert!(parse_add_tag_candidates(&serde_json::json!([
            { "block": { "block_id": "b1", "title": "Bad" }, "score": "high" }
        ]))
        .is_err());
        assert_eq!(
            parse_add_tag_candidates(&serde_json::json!([])).unwrap(),
            Vec::new()
        );
    }

    // ── Apply pipeline partial-failure fold (RISK-1/MC-1) ─────────────────────────────────────────────

    fn audit_plans(ids: &[&str]) -> Vec<crate::find_in_files::ReplacementPlan> {
        ids.iter()
            .enumerate()
            .map(|(index, id)| crate::find_in_files::ReplacementPlan {
                workspace_id: "WS-1".to_owned(),
                document_id: (*id).to_owned(),
                title: (*id).to_owned(),
                expected_version: 1,
                content_json_after: serde_json::json!({"index": index, "state": "after"}),
                before_sha256: format!("{:064x}", index + 1),
                after_sha256: format!("{:064x}", index + 101),
                crdt_document_id: None,
                match_count: 1,
                before_preview: String::new(),
                after_preview: String::new(),
                match_previews: Vec::new(),
            })
            .collect()
    }

    /// MC-1: a SECOND document save returning 409 (Conflict) must PRESERVE the first document's receipt
    /// and STOP — `AppliedPartial{receipts:[r1], ..}`, never a silent loss of the first receipt. This is
    /// the red_team-named control that previously had no standalone (un-ignored) coverage.
    #[test]
    fn apply_fold_preserves_first_receipt_on_second_doc_conflict() {
        let outcomes = vec![
            (
                "KRD-1".to_owned(),
                DocSaveOutcome::Saved("evt-1".to_owned()),
            ),
            ("KRD-2".to_owned(), DocSaveOutcome::Conflict),
        ];
        let plans = audit_plans(&["KRD-1", "KRD-2"]);
        match fold_apply_outcomes(&outcomes, &plans) {
            crate::find_in_files::ReplaceDelivery::AppliedPartial {
                receipts,
                audit_receipts,
                error,
            } => {
                assert_eq!(
                    receipts,
                    vec!["evt-1".to_owned()],
                    "first receipt must survive the conflict"
                );
                assert!(
                    error.contains("KRD-2"),
                    "error names the conflicting doc: {error}"
                );
                assert!(
                    error.contains("conflict"),
                    "error states the version conflict: {error}"
                );
                assert_eq!(audit_receipts.len(), 2);
                assert_eq!(audit_receipts[0].before_sha256, plans[0].before_sha256);
                assert_eq!(audit_receipts[1].after_sha256, plans[1].after_sha256);
                assert_eq!(
                    audit_receipts[1].outcome,
                    crate::find_in_files::ReplaceAuditOutcome::Conflict
                );
            }
            other => panic!("expected AppliedPartial preserving the first receipt, got {other:?}"),
        }
    }

    /// MC-1 (Failed variant): a non-409 failure on the second doc also preserves the first receipt.
    #[test]
    fn apply_fold_preserves_first_receipt_on_second_doc_failure() {
        let outcomes = vec![
            (
                "KRD-1".to_owned(),
                DocSaveOutcome::Saved("evt-1".to_owned()),
            ),
            (
                "KRD-2".to_owned(),
                DocSaveOutcome::Failed("status 500".to_owned()),
            ),
        ];
        let plans = audit_plans(&["KRD-1", "KRD-2"]);
        match fold_apply_outcomes(&outcomes, &plans) {
            crate::find_in_files::ReplaceDelivery::AppliedPartial {
                receipts, error, ..
            } => {
                assert_eq!(receipts, vec!["evt-1".to_owned()]);
                assert!(
                    error.contains("status 500"),
                    "error carries the failure detail: {error}"
                );
            }
            other => panic!("expected AppliedPartial, got {other:?}"),
        }
    }

    /// An all-success run folds to `Applied{receipts, plan_count}` with every receipt.
    #[test]
    fn apply_fold_all_success_yields_applied_with_all_receipts() {
        let outcomes = vec![
            (
                "KRD-1".to_owned(),
                DocSaveOutcome::Saved("evt-1".to_owned()),
            ),
            (
                "KRD-2".to_owned(),
                DocSaveOutcome::Saved("evt-2".to_owned()),
            ),
        ];
        let plans = audit_plans(&["KRD-1", "KRD-2"]);
        match fold_apply_outcomes(&outcomes, &plans) {
            crate::find_in_files::ReplaceDelivery::Applied {
                receipts,
                plan_count,
                audit_receipts,
            } => {
                assert_eq!(receipts, vec!["evt-1".to_owned(), "evt-2".to_owned()]);
                assert_eq!(plan_count, 2);
                assert_eq!(audit_receipts.len(), 2);
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[test]
    fn apply_fold_keeps_committed_without_receipt_explicit_and_never_invents_blank_id() {
        let outcomes = vec![
            (
                "KRD-1".to_owned(),
                DocSaveOutcome::CommittedWithoutReceipt {
                    receipt_error: Some("event ledger unavailable".to_owned()),
                },
            ),
            (
                "KRD-2".to_owned(),
                DocSaveOutcome::Saved("evt-2".to_owned()),
            ),
        ];
        let plans = audit_plans(&["KRD-1", "KRD-2"]);
        match fold_apply_outcomes(&outcomes, &plans) {
            crate::find_in_files::ReplaceDelivery::Applied {
                receipts,
                audit_receipts,
                plan_count,
            } => {
                assert_eq!(receipts, vec!["evt-2".to_owned()]);
                assert!(receipts.iter().all(|receipt| !receipt.trim().is_empty()));
                assert_eq!(plan_count, 2);
                assert_eq!(
                    audit_receipts[0].outcome,
                    crate::find_in_files::ReplaceAuditOutcome::CommittedWithoutReceipt
                );
                assert_eq!(audit_receipts[0].save_receipt_event_id, None);
                assert_eq!(
                    audit_receipts[0].error.as_deref(),
                    Some("event ledger unavailable")
                );
            }
            other => panic!("expected committed-without-receipt Applied outcome, got {other:?}"),
        }
    }

    #[test]
    fn cancelled_apply_fold_preserves_every_committed_outcome_and_counts_unsent_plans() {
        let outcomes = vec![
            (
                "KRD-1".to_owned(),
                DocSaveOutcome::Saved("evt-1".to_owned()),
            ),
            (
                "KRD-2".to_owned(),
                DocSaveOutcome::CommittedWithoutReceipt {
                    receipt_error: Some("event ledger unavailable".to_owned()),
                },
            ),
        ];
        let plans = audit_plans(&["KRD-1", "KRD-2", "KRD-3"]);
        match fold_cancelled_apply_outcomes(&outcomes, &plans) {
            crate::find_in_files::ReplaceDelivery::Cancelled {
                receipts,
                audit_receipts,
                skipped_plan_count,
            } => {
                assert_eq!(receipts, vec!["evt-1".to_owned()]);
                assert!(receipts.iter().all(|receipt| !receipt.trim().is_empty()));
                assert_eq!(audit_receipts.len(), 2);
                assert_eq!(
                    audit_receipts[1].outcome,
                    crate::find_in_files::ReplaceAuditOutcome::CommittedWithoutReceipt
                );
                assert_eq!(
                    audit_receipts[1].error.as_deref(),
                    Some("event ledger unavailable")
                );
                assert_eq!(skipped_plan_count, 1);
            }
            other => panic!("expected truthful Cancelled delivery, got {other:?}"),
        }
    }

    #[test]
    fn apply_worker_rejects_plan_workspace_mismatch_before_any_http() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let client = RichDocClient::new("http://127.0.0.1:9", runtime.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(
                "http://127.0.0.1:9",
            )));
        let cell: FindReplaceCell = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        client.apply_plans(
            "WS-2",
            audit_plans(&["KRD-1"]),
            FindInFilesStamp {
                workspace_id: "WS-2".to_owned(),
                operation: FindInFilesOperation::Apply,
                epoch: 1,
                sequence: 1,
            },
            Arc::clone(&cell),
            Arc::new(AtomicBool::new(false)),
        );
        let delivery = runtime.block_on(async {
            for _ in 0..100 {
                if let Some(delivery) = cell.lock().unwrap().pop_front() {
                    return delivery.outcome;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("workspace mismatch Apply did not complete")
        });
        match delivery {
            crate::find_in_files::ReplaceDelivery::AppliedPartial {
                receipts,
                audit_receipts,
                error,
            } => {
                assert!(receipts.is_empty());
                assert_eq!(audit_receipts.len(), 1);
                assert_eq!(
                    audit_receipts[0].outcome,
                    crate::find_in_files::ReplaceAuditOutcome::Failed
                );
                assert!(error.contains("workspace mismatch"));
            }
            other => panic!("workspace mismatch must fail before HTTP, got {other:?}"),
        }
    }

    #[test]
    fn rich_doc_body_required_metadata_is_not_defaulted_blank() {
        let doc = serde_json::json!({
            "rich_document_id": "KRD-1",
            "workspace_id": "WS-1",
            "title": "T",
            "doc_version": 1,
            "content_json": {"type": "doc", "content": []},
            "created_at": "2026-06-29T09:00:00Z",
            "updated_at": "2026-06-29T10:00:00Z"
        });

        let error = required_doc_string(&doc, "authority_label")
            .expect_err("missing required metadata must fail instead of rendering a blank badge");
        assert!(
            error.to_string().contains("authority_label"),
            "parse error names the missing field: {error}"
        );
    }

    #[test]
    fn created_semantic_edge_receipt_is_exact_and_fails_closed() {
        let spec = RequestSpec {
            method: HttpMethod::Post,
            url: "http://test.local/workspaces/ws-a/loom/edges".to_owned(),
            body: Some(serde_json::json!({
                "source_block_id": "source-a",
                "target_block_id": "target-a",
                "edge_type": "mention",
                "created_by": "user",
            })),
        };
        let receipt = serde_json::json!({
            "edge_id": "edge-minted-a",
            "workspace_id": "ws-a",
            "source_block_id": "source-a",
            "target_block_id": "target-a",
            "edge_type": "mention",
        });
        assert_eq!(
            created_semantic_edge_from_response(&spec, &receipt).unwrap(),
            CreatedSemanticEdge {
                edge_id: "edge-minted-a".to_owned(),
                workspace_id: "ws-a".to_owned(),
                source_block_id: "source-a".to_owned(),
                target_block_id: "target-a".to_owned(),
                edge_type: "mention".to_owned(),
            }
        );

        for field in [
            "edge_id",
            "workspace_id",
            "source_block_id",
            "target_block_id",
            "edge_type",
        ] {
            let mut malformed = receipt.clone();
            malformed.as_object_mut().unwrap().remove(field);
            assert!(
                created_semantic_edge_from_response(&spec, &malformed).is_err(),
                "missing receipt field {field} must fail closed"
            );
            malformed[field] = serde_json::json!("   ");
            assert!(
                created_semantic_edge_from_response(&spec, &malformed).is_err(),
                "blank receipt field {field} must fail closed"
            );
            malformed[field] = serde_json::json!(42);
            assert!(
                created_semantic_edge_from_response(&spec, &malformed).is_err(),
                "non-string receipt field {field} must fail closed"
            );
        }
        for (field, wrong) in [
            ("workspace_id", "ws-b"),
            ("source_block_id", "source-b"),
            ("target_block_id", "target-b"),
            ("edge_type", "tag"),
        ] {
            let mut mismatched = receipt.clone();
            mismatched[field] = serde_json::json!(wrong);
            assert!(
                created_semantic_edge_from_response(&spec, &mismatched).is_err(),
                "receipt {field} mismatch must fail closed"
            );
        }

        let mut invalid_url = spec.clone();
        invalid_url.url = "http://test.local/loom/edges".to_owned();
        assert!(created_semantic_edge_from_response(&invalid_url, &receipt).is_err());
        let mut unrelated_url = spec.clone();
        unrelated_url.url = "http://test.local/workspaces/ws-a/unrelated".to_owned();
        assert!(created_semantic_edge_from_response(&unrelated_url, &receipt).is_err());
        let mut no_body = spec.clone();
        no_body.body = None;
        assert!(created_semantic_edge_from_response(&no_body, &receipt).is_err());
        let mut wrong_method = spec.clone();
        wrong_method.method = HttpMethod::Patch;
        assert!(created_semantic_edge_from_response(&wrong_method, &receipt).is_err());
        for field in ["source_block_id", "target_block_id", "edge_type"] {
            let mut missing_request_field = spec.clone();
            missing_request_field
                .body
                .as_mut()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                created_semantic_edge_from_response(&missing_request_field, &receipt).is_err(),
                "missing request field {field} must fail closed"
            );
            for invalid in [serde_json::json!("   "), serde_json::json!(42)] {
                let mut invalid_request_field = spec.clone();
                invalid_request_field.body.as_mut().unwrap()[field] = invalid;
                assert!(
                    created_semantic_edge_from_response(&invalid_request_field, &receipt).is_err(),
                    "blank/non-string request field {field} must fail closed"
                );
            }
        }
    }

    #[test]
    fn created_semantic_edge_transport_never_mints_identity_on_error_or_malformed_json() {
        fn serve_once(status: &str, body: &str) -> (String, std::thread::JoinHandle<()>) {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let status = status.to_owned();
            let body = body.to_owned();
            let join = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            });
            (format!("http://{address}"), join)
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = shared_http_client();
        for (status, body) in [
            (
                "500 Internal Server Error",
                r#"{"error":"database unavailable"}"#,
            ),
            ("200 OK", "not-json"),
        ] {
            let (base_url, join) = serve_once(status, body);
            let spec = RequestSpec {
                method: HttpMethod::Post,
                url: format!("{base_url}/workspaces/ws-a/loom/edges"),
                body: Some(serde_json::json!({
                    "source_block_id": "source-a",
                    "target_block_id": "target-a",
                    "edge_type": "mention",
                    "created_by": "user",
                })),
            };
            assert!(
                runtime
                    .block_on(send_created_semantic_edge(&client, &spec))
                    .is_err(),
                "{status} must never yield a created edge identity"
            );
            join.join().unwrap();
        }
    }

    #[test]
    fn live_block_resolution_classifies_only_404_as_missing() {
        fn serve(
            status: &str,
            body: &str,
            delay: std::time::Duration,
        ) -> (String, std::thread::JoinHandle<()>) {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let status = status.to_owned();
            let body = body.to_owned();
            let join = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request);
                std::thread::sleep(delay);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
            (format!("http://{address}/block"), join)
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = shared_http_client();

        let (url, join) = serve("404 Not Found", "{}", std::time::Duration::ZERO);
        assert_eq!(
            runtime.block_on(fetch_live_block(&client, &url, "ws-a", "block-a")),
            Err(LiveBlockResolveError::Missing)
        );
        join.join().unwrap();

        let (url, join) = serve("500 Internal Server Error", "{}", std::time::Duration::ZERO);
        assert!(
            matches!(runtime.block_on(fetch_live_block(&client, &url, "ws-a", "block-a")),
            Err(LiveBlockResolveError::Unavailable(message)) if message.contains("500"))
        );
        join.join().unwrap();

        let (url, join) = serve("200 OK", "not-json", std::time::Duration::ZERO);
        assert!(
            matches!(runtime.block_on(fetch_live_block(&client, &url, "ws-a", "block-a")),
            Err(LiveBlockResolveError::Unavailable(message)) if message.contains("decode"))
        );
        join.join().unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused = listener.local_addr().unwrap();
        drop(listener);
        assert!(matches!(
            runtime.block_on(fetch_live_block(
                &client,
                &format!("http://{refused}/block"),
                "ws-a",
                "block-a",
            )),
            Err(LiveBlockResolveError::Unavailable(_))
        ));

        let (url, join) = serve("200 OK", "{}", std::time::Duration::from_millis(5_100));
        assert!(matches!(
            runtime.block_on(fetch_live_block(&client, &url, "ws-a", "block-a")),
            Err(LiveBlockResolveError::Unavailable(_))
        ));
        join.join().unwrap();

        for (body, expected_fragment) in [
            ("{}", "missing nonblank workspace_id"),
            (
                r#"{"workspace_id":"ws-a","block_id":"block-other","content_type":"note"}"#,
                "block_id mismatch",
            ),
            (
                r#"{"workspace_id":"ws-a","block_id":"block-a","content_type":""}"#,
                "missing nonblank content_type",
            ),
        ] {
            let (url, join) = serve("200 OK", body, std::time::Duration::ZERO);
            assert!(matches!(
                runtime.block_on(fetch_live_block(&client, &url, "ws-a", "block-a")),
                Err(LiveBlockResolveError::Unavailable(message)) if message.contains(expected_fragment)
            ));
            join.join().unwrap();
        }

        let (url, join) = serve(
            "200 OK",
            r#"{"workspace_id":"ws-a","block_id":"block-a","content_type":"note","title":null}"#,
            std::time::Duration::ZERO,
        );
        assert_eq!(
            runtime.block_on(fetch_live_block(&client, &url, "ws-a", "block-a")),
            Ok((None, "note".to_owned(), None))
        );
        join.join().unwrap();
    }

    #[test]
    fn canvas_response_json_rejects_body_completed_after_logout() {
        use std::io::{Read, Write};
        use std::sync::mpsc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let body = r#"{"workspace_id":"ws-a","block_id":"block-a","content_type":"note"}"#;
        let (release_body, body_release) = mpsc::sync_channel(1);
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "client did not connect before delayed-body test deadline"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(error) => panic!("delayed-body listener failed: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::with_capacity(1024);
            loop {
                let mut chunk = [0_u8; 512];
                let count = stream.read(&mut chunk).unwrap();
                assert!(
                    count > 0,
                    "client closed before completing HTTP request headers"
                );
                request.extend_from_slice(&chunk[..count]);
                assert!(
                    request.len() <= 4096,
                    "HTTP request headers exceeded delayed-body test bound"
                );
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).unwrap();
            stream.flush().unwrap();
            body_release
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("test must release delayed response body");
            stream.write_all(body.as_bytes()).unwrap();
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let context = crate::local_account::mock_account_context(&base);
        let client = shared_http_client();
        let url = format!("{base}/workspaces/ws-a/loom/blocks/block-a");
        let response = runtime.block_on(
            crate::local_account::AuthenticatedRequest::new(
                client.clone(),
                Some(context.clone()),
                client.get(url).timeout(Duration::from_secs(2)),
            )
            .send(),
        );
        context.invalidate();
        let release_result = release_body.try_send(());
        let server_result = server.join();
        let result = response.and_then(|response| {
            runtime
                .block_on(canvas_response_json(&context, response))
                .map_err(|error| error.to_string())
        });
        assert!(
            release_result.is_ok(),
            "delayed body release channel must remain available"
        );
        assert!(
            server_result.is_ok(),
            "delayed-body server must terminate cleanly"
        );
        assert!(matches!(
            result,
            Err(message)
                if message.contains("Account session is no longer active")
        ));
    }

    #[test]
    fn pin_removal_receipt_uses_exact_response_event_identity() {
        let mut receipt = SidebarMutationReceipt::new(
            SidebarMutationReceipt::OPERATION_REMOVE_PIN,
            "ws-1",
            "block-1",
        );
        receipt.http_status = Some(200);
        let parsed = parse_pin_mutation_receipt(
            &serde_json::json!({
                "block": {
                    "workspace_id": "ws-1",
                    "block_id": "block-1",
                    "updated_at": "2026-08-27T05:00:00Z",
                    "pinned": false,
                    "favorite": false
                },
                "event": {
                    "event_id": "KE-exact-first",
                    "event_sequence": 41,
                    "created_at": "2026-08-27T05:00:00Z"
                }
            }),
            receipt,
        )
        .expect("exact mutation response is authoritative");

        assert!(parsed.persisted_pin_removed());
        assert_eq!(
            parsed.event_ledger_event_id.as_deref(),
            Some("KE-exact-first")
        );
        assert_eq!(parsed.event_ledger_event_sequence, Some(41));
        assert_eq!(parsed.event_ledger_lookup, "response_exact");
    }

    #[test]
    fn pin_removal_receipt_rejects_missing_exact_event_sequence() {
        let parsed = parse_pin_mutation_receipt(
            &serde_json::json!({
                "block": {
                    "workspace_id": "ws-1",
                    "block_id": "block-1",
                    "updated_at": "2026-08-27T05:00:00Z",
                    "pinned": false
                },
                "event": {
                    "event_id": "KE-ambiguous",
                    "created_at": "2026-08-27T05:00:00Z"
                }
            }),
            SidebarMutationReceipt::new(
                SidebarMutationReceipt::OPERATION_REMOVE_PIN,
                "ws-1",
                "block-1",
            ),
        );

        assert!(matches!(
            parsed,
            Err(SidebarMutationFailure { message, .. })
                if message.contains("positive event_sequence")
        ));
    }

    #[test]
    fn pin_removal_receipt_rejects_missing_block_revision() {
        let parsed = parse_pin_mutation_receipt(
            &serde_json::json!({
                "block": {
                    "workspace_id": "ws-1",
                    "block_id": "block-1",
                    "updated_at": "   ",
                    "pinned": false,
                    "pin_order": null
                },
                "event": {
                    "event_id": "KE-exact-without-revision",
                    "event_sequence": 42,
                    "created_at": "2026-08-27T05:00:00Z"
                }
            }),
            SidebarMutationReceipt::new(
                SidebarMutationReceipt::OPERATION_REMOVE_PIN,
                "ws-1",
                "block-1",
            ),
        );

        assert!(matches!(
            parsed,
            Err(SidebarMutationFailure { message, .. })
                if message.contains("updated_at must not be blank")
        ));
    }

    #[test]
    fn viewport_receipt_accepts_exact_advanced_board_revision() {
        let receipt = parse_canvas_viewport_mutation_receipt(
            &serde_json::json!({
                "block_id": "canvas-1",
                "workspace_id": "ws-1",
                "board_state": {
                    "schema_id": LOOM_CANVAS_BOARD_SCHEMA_ID,
                    "pan_x": 40.0,
                    "pan_y": -8.0,
                    "zoom": 1.25
                },
                "updated_at": "2026-08-27T06:02:00Z",
                "event_ledger_event_id": "KE-viewport-new"
            }),
            "ws-1",
            "canvas-1",
            "KE-viewport-prior",
            40.0,
            -8.0,
            1.25,
        )
        .expect("exact advanced viewport receipt");

        assert_eq!(receipt.workspace_id, "ws-1");
        assert_eq!(receipt.block_id, "canvas-1");
        assert_eq!(receipt.event_ledger_event_id, "KE-viewport-new");
        assert_eq!(
            (receipt.pan_x, receipt.pan_y, receipt.zoom),
            (40.0, -8.0, 1.25)
        );
    }

    #[test]
    fn viewport_receipt_rejects_wrong_identity_or_unadvanced_revision() {
        let response = serde_json::json!({
            "block_id": "canvas-other",
            "workspace_id": "ws-1",
            "board_state": {
                "schema_id": LOOM_CANVAS_BOARD_SCHEMA_ID,
                "pan_x": 0.0,
                "pan_y": 0.0,
                "zoom": 1.25
            },
            "updated_at": "2026-08-27T06:02:00Z",
            "event_ledger_event_id": "KE-viewport-prior"
        });
        let wrong_identity = parse_canvas_viewport_mutation_receipt(
            &response,
            "ws-1",
            "canvas-1",
            "KE-viewport-prior",
            0.0,
            0.0,
            1.25,
        )
        .expect_err("wrong board identity must fail closed");
        assert!(wrong_identity.to_string().contains("block_id mismatch"));

        let mut same_revision = response;
        same_revision["block_id"] = serde_json::json!("canvas-1");
        let unadvanced = parse_canvas_viewport_mutation_receipt(
            &same_revision,
            "ws-1",
            "canvas-1",
            "KE-viewport-prior",
            0.0,
            0.0,
            1.25,
        )
        .expect_err("the prior revision cannot be returned as a successful mutation receipt");
        assert!(unadvanced.to_string().contains("did not advance"));
    }

    #[test]
    fn placement_removal_receipt_accepts_exact_transaction_event() {
        let receipt = parse_canvas_placement_removal_receipt(
            &serde_json::json!({
                "workspace_id": "ws-1",
                "canvas_block_id": "canvas-1",
                "placement_id": "p-1",
                "placed_block_id": "block-1",
                "event": {
                    "event_id": "KE-placement-1",
                    "event_sequence": 81,
                    "created_at": "2026-08-27T06:03:00Z"
                }
            }),
            "ws-1",
            "p-1",
        )
        .expect("exact placement-removal receipt");

        assert_eq!(receipt.canvas_block_id, "canvas-1");
        assert_eq!(receipt.placed_block_id, "block-1");
        assert_eq!(receipt.event_id, "KE-placement-1");
        assert_eq!(receipt.event_sequence, 81);
    }

    #[test]
    fn placement_removal_receipt_rejects_wrong_requested_identity() {
        let error = parse_canvas_placement_removal_receipt(
            &serde_json::json!({
                "workspace_id": "ws-1",
                "canvas_block_id": "canvas-1",
                "placement_id": "p-other",
                "placed_block_id": "block-1",
                "event": {
                    "event_id": "KE-placement-wrong",
                    "event_sequence": 82,
                    "created_at": "2026-08-27T06:04:00Z"
                }
            }),
            "ws-1",
            "p-1",
        )
        .expect_err("wrong placement identity must fail closed");

        assert!(error.to_string().contains("placement_id mismatch"));
    }

    #[test]
    fn canvas_board_response_propagates_exact_authoritative_revision() {
        let board = parse_canvas_board_response(&serde_json::json!({
            "board": {
                "updated_at": "2026-08-27T06:06:00Z",
                "event_ledger_event_id": "KE-board-12",
                "board_state": {
                    "schema_id": LOOM_CANVAS_BOARD_SCHEMA_ID,
                    "pan_x": 3.0,
                    "pan_y": -4.0,
                    "zoom": 1.25
                }
            },
            "placements": [],
            "visual_edges": []
        }))
        .expect("authoritative board response");

        assert_eq!(board.updated_at, "2026-08-27T06:06:00Z");
        assert_eq!(board.event_ledger_event_id, "KE-board-12");
        assert_eq!((board.pan_x, board.pan_y, board.zoom), (3.0, -4.0, 1.25));
    }

    #[test]
    fn canvas_board_response_rejects_missing_event_revision() {
        let error = parse_canvas_board_response(&serde_json::json!({
            "board": {
                "updated_at": "2026-08-27T06:06:00Z",
                "board_state": {
                    "schema_id": LOOM_CANVAS_BOARD_SCHEMA_ID,
                    "pan_x": 0.0,
                    "pan_y": 0.0,
                    "zoom": 1.0
                }
            },
            "placements": [],
            "visual_edges": []
        }))
        .expect_err("missing EventLedger revision must fail closed");

        assert!(error.to_string().contains("event_ledger_event_id"));
    }
}

pub const HSK_HEADER_MODEL_LEASE_ID: &str = "x-hsk-model-lease-id";
pub const HSK_HEADER_SESSION_ID: &str = "x-hsk-session-id";

#[cfg(feature = "integration")]
type RoutingTaskReceipt = tokio::sync::oneshot::Sender<tokio::task::JoinHandle<()>>;

/// WP-1 MT-012: client for the native Operator Chat / Launch pane. Enumerates
/// the picker inventory (`GET /operator-chat/models`) and launches a session
/// (`POST /operator-chat/launch`, which resolves through spawn_session and stores
/// the audit of the selected model with the run). Results
/// are delivered off the UI thread into one-slot cells the pane drains per frame.
#[derive(Clone)]
pub struct OperatorChatClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: AccountContext,
    #[cfg(feature = "integration")]
    next_routing_task: Option<Arc<Mutex<Option<RoutingTaskReceipt>>>>,
}

/// Truth returned by the production SwarmCoordinator concurrency authority. `max_concurrent` is the
/// cap currently in force; while a cooperative lowering drains existing sessions it can differ from
/// `requested`, and the native Settings surface must expose that difference rather than inventing an
/// optimistic value.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct SwarmConcurrencySnapshot {
    pub requested: usize,
    pub max_concurrent: usize,
    pub fully_applied: bool,
    pub live_sessions: usize,
}

/// Off-thread delivery queue for GET/PUT `/operator-chat/swarm/max-concurrent` results.
pub type SwarmConcurrencyCell = Arc<Mutex<Vec<Result<SwarmConcurrencySnapshot, String>>>>;

impl OperatorChatClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
            #[cfg(feature = "integration")]
            next_routing_task: None,
        }
    }

    /// Hand the next dispatched routing task to its owner so the original request can be joined.
    #[cfg(feature = "integration")]
    pub fn with_next_routing_task(mut self) -> (Self, tokio::sync::oneshot::Receiver<tokio::task::JoinHandle<()>>) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.next_routing_task = Some(Arc::new(Mutex::new(Some(sender))));
        (self, receiver)
    }

    pub fn with_authenticated_context(mut self, context: AccountContext) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(BACKEND_BASE_URL, runtime)
    }

    pub fn models_request(&self) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/operator-chat/models", self.base_url),
            body: None,
        }
    }

    pub fn swarm_concurrency_get_request(&self) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/operator-chat/swarm/max-concurrent", self.base_url),
            body: None,
        }
    }

    pub fn swarm_concurrency_put_request(&self, max_concurrent: usize) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Put,
            url: format!("{}/operator-chat/swarm/max-concurrent", self.base_url),
            body: Some(serde_json::json!({ "max_concurrent": max_concurrent })),
        }
    }

    /// Read the coordinator's actual requested/in-force/live truth off the egui thread.
    pub fn fetch_swarm_concurrency(&self, cell: SwarmConcurrencyCell) {
        let spec = self.swarm_concurrency_get_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .and_then(|value| {
                    serde_json::from_value(value)
                        .map_err(|error| AppError::Parse(error.to_string()))
                })
                .map_err(|error| error.to_string());
            if let Ok(mut queue) = cell.lock() {
                queue.push(result);
            }
        });
    }

    /// Change the real coordinator cap through its existing authority and deliver only its returned
    /// truth. The caller never synthesizes `fully_applied` or the in-force value.
    pub fn set_swarm_concurrency(&self, max_concurrent: usize, cell: SwarmConcurrencyCell) {
        let spec = self.swarm_concurrency_put_request(max_concurrent.max(1));
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let body = spec.body.unwrap_or_default();
        self.runtime.spawn(async move {
            let result = put_json(&client, account.clone(), &spec.url, &body)
                .await
                .and_then(|value| {
                    serde_json::from_value(value)
                        .map_err(|error| AppError::Parse(error.to_string()))
                })
                .map_err(|error| error.to_string());
            if let Ok(mut queue) = cell.lock() {
                queue.push(result);
            }
        });
    }

    pub fn launch_request(
        &self,
        selection: &crate::operator_chat_pane::OperatorChatLaunchSelection,
        owner_session_id: &str,
        working_dir: &str,
        prompt: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/operator-chat/launch", self.base_url),
            body: Some(serde_json::json!({
                "lane_kind": &selection.lane_kind,
                "model_id": &selection.model_id,
                "cloud_provider": &selection.cloud_provider,
                "cli_provider": &selection.cli_provider,
                "working_dir": working_dir,
                "prompt": prompt,
                "owner_session_id": owner_session_id,
                "engine_profile": &selection.engine_profile
            })),
        }
    }

    pub fn transcript_request(&self, run_id: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/operator-chat/transcript/{}", self.base_url, run_id),
            body: None,
        }
    }

    pub fn routing_request(
        &self,
        action: crate::operator_chat_pane::OperatorChatRoutingAction,
        body: serde_json::Value,
    ) -> RequestSpec {
        let suffix = match action {
            crate::operator_chat_pane::OperatorChatRoutingAction::Lifecycle => "lifecycle",
            crate::operator_chat_pane::OperatorChatRoutingAction::Recover => "recover",
            crate::operator_chat_pane::OperatorChatRoutingAction::Cancel => "cancel",
            crate::operator_chat_pane::OperatorChatRoutingAction::Authority => "authority",
        };
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/operator-chat/routing/{suffix}", self.base_url),
            body: Some(body),
        }
    }
}

/// One captured transcript row as returned by `GET /operator-chat/transcript/:id`.
#[derive(Debug, Clone, serde::Deserialize, Default)]
struct OperatorChatTranscriptRowDto {
    #[serde(default)]
    role: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    ordered_index: Option<u64>,
}

#[derive(serde::Deserialize, Default)]
struct EarlierChatsResponse {
    chats: Vec<crate::operator_chat_pane::EarlierChat>,
    next: Option<i64>,
}

#[derive(serde::Deserialize, Default)]
struct EarlierRunsResponse {
    runs: Vec<crate::operator_chat_pane::EarlierRun>,
    next: Option<i64>,
}

/// One page of an earlier list. `None` for `place` asks for the first page, `Some(None)` is the end of the list.
async fn get_earlier_page<T: Default + serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    account: AccountContext,
    url: String,
    place: Option<Option<i64>>,
) -> Result<T, AppError> {
    let query = match place {
        None => Vec::new(),
        Some(Some(before)) => vec![("before".to_owned(), before.to_string())],
        Some(None) => return Ok(T::default()),
    };
    let page = get_json(client, account, &url, &query).await?;
    serde_json::from_value(page).map_err(|error| AppError::Parse(error.to_string()))
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
struct OperatorChatTranscriptResponse {
    #[serde(default)]
    rows: Vec<OperatorChatTranscriptRowDto>,
}

fn sanitize_operator_chat_inventory(
    mut inventory: crate::operator_chat_pane::OperatorChatModelInventory,
) -> Result<crate::operator_chat_pane::OperatorChatModelInventory, AppError> {
    if inventory.inventory_source != "operator_chat_backend" {
        return Err(AppError::Parse(
            "operator-chat inventory authority is unavailable".to_owned(),
        ));
    }

    let mut providers = std::collections::BTreeSet::new();
    for row in &mut inventory.cloud_byok {
        let (model_id, label) = match row.provider.as_str() {
            "anthropic" => ("claude-sonnet-4", "Anthropic API key"),
            "openai" => ("gpt-4o", "OpenAI API key"),
            _ => {
                return Err(AppError::Parse(
                    "operator-chat inventory contains an unsupported BYOK provider".to_owned(),
                ));
            }
        };
        if !providers.insert(row.provider.clone()) {
            return Err(AppError::Parse(
                "operator-chat inventory contains a duplicate BYOK provider".to_owned(),
            ));
        }
        row.model_id = model_id.to_owned();
        row.label = label.to_owned();
        if row.status != "configured" {
            row.status = "unavailable".to_owned();
        }
    }

    providers.clear();
    for row in &mut inventory.cloud_cli_bridge {
        let (model_id, label) = match row.provider.as_str() {
            "claude_code" => ("claude-sonnet-4", "Claude Code subscription"),
            "codex" => ("gpt-5-codex", "GPT/Codex subscription"),
            _ => {
                return Err(AppError::Parse(
                    "operator-chat inventory contains an unsupported CLI provider".to_owned(),
                ));
            }
        };
        if !providers.insert(row.provider.clone()) {
            return Err(AppError::Parse(
                "operator-chat inventory contains a duplicate CLI provider".to_owned(),
            ));
        }
        row.model_id = model_id.to_owned();
        row.label = label.to_owned();
        if !matches!(
            row.status.as_str(),
            "logged_in" | "logged_out" | "expired" | "unavailable"
        ) {
            row.status = "unavailable".to_owned();
        }
    }

    let mut session_ids = std::collections::BTreeSet::new();
    for row in &mut inventory.sessions {
        let has_governed_lineage = !row.session_id.trim().is_empty()
            && row
                .parent_session_id
                .as_deref()
                .is_some_and(|parent| !parent.trim().is_empty());
        if !session_ids.insert(row.session_id.clone()) {
            return Err(AppError::Parse(
                "operator-chat inventory contains a duplicate governed session".to_owned(),
            ));
        }
        if row.status != "available" || !has_governed_lineage {
            row.status = "unavailable".to_owned();
        }
    }
    // The person's own chat session has no parent. The backend opens it at the first launch.
    if let Some(own) = inventory.own_session_id.clone() {
        if own.trim().is_empty() || !session_ids.insert(own.clone()) {
            return Err(AppError::Parse(
                "operator-chat inventory contains an invalid own chat session".to_owned(),
            ));
        }
        inventory.sessions.insert(0, crate::operator_chat_pane::OperatorChatSessionRow {
            session_id: own,
            parent_session_id: None,
            label: "Your chat in this workspace".to_owned(),
            status: "available".to_owned(),
        });
    }

    let mut profiles = std::collections::BTreeSet::new();
    let mut unavailable_models = std::collections::BTreeSet::new();
    for row in &mut inventory.local {
        let Some(snapshot) = row.engine_profile.as_ref() else {
            row.ready = false;
            // The offer is only what the backend can accept again.
            row.standard_engine_profile = row.standard_engine_profile.take().filter(|offer|
                handshake_dexterity::Registry::new(vec![offer.profile.clone()])
                    .and_then(|registry| registry.resolve(&offer.profile.id))
                    .is_ok_and(|canonical| canonical.fingerprint() == offer.fingerprint));
            if row.model_id.trim().is_empty()
                || !unavailable_models.insert(row.model_id.clone())
            {
                return Err(AppError::Parse(
                    "operator-chat inventory contains an invalid unavailable model".to_owned(),
                ));
            }
            continue;
        };
        let canonical = handshake_dexterity::Registry::new(vec![snapshot.profile.clone()])
            .and_then(|registry| registry.resolve(&snapshot.profile.id))
            .map_err(|_| AppError::Parse("operator-chat profile is invalid".to_owned()))?;
        let identity = (snapshot.profile.id.clone(), snapshot.profile.revision,
            snapshot.fingerprint.clone());
        if row.model_id != snapshot.profile.model.id
            || canonical.fingerprint() != snapshot.fingerprint
            || !profiles.insert(identity)
        {
            return Err(AppError::Parse(
                "operator-chat inventory contains an invalid profile identity".to_owned(),
            ));
        }
    }

    let mut subagent_model_ids = std::collections::BTreeSet::new();
    for row in &mut inventory.subagents {
        if row.role != "subagent_coder" || row.model_id != "subagent://operator-chat/coder" {
            return Err(AppError::Parse(
                "operator-chat inventory contains an unsupported subagent".to_owned(),
            ));
        }
        if !subagent_model_ids.insert(row.model_id.clone()) {
            return Err(AppError::Parse(
                "operator-chat inventory contains a duplicate subagent".to_owned(),
            ));
        }
        row.label = "Subagent Manager / Coder".to_owned();
        if row.status != "available" {
            row.status = "unavailable".to_owned();
        }
    }

    inventory.excluded = vec!["gemini".to_owned()];
    Ok(inventory)
}

/// Mechanical routing failure categories; backend bodies and provider details never enter GUI errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorChatRoutingFailure {
    AuthenticationRequired,
    AuthenticationRejected,
    PermissionDenied,
    RequestInvalid,
    TransportUncertain,
    ResponseInvalid,
    SessionChanged,
    HttpFailure(u16),
}

impl OperatorChatRoutingFailure {
    pub(crate) fn safe_message(self) -> String {
        match self {
            Self::AuthenticationRequired => "An active authenticated backend is required; no request was sent.".to_owned(),
            Self::AuthenticationRejected => "Backend rejected authentication (HTTP 401). Restore the authenticated session before another action.".to_owned(),
            Self::PermissionDenied => "Backend denied the routing request (HTTP 403). Check its original scoped authority before another action.".to_owned(),
            Self::RequestInvalid => "Invalid routing request; nothing was dispatched.".to_owned(),
            Self::TransportUncertain => "Routing transport failed; execution outcome is unconfirmed. Inspect the original execution before retrying.".to_owned(),
            Self::ResponseInvalid => "Routing response is invalid or does not match the requested execution; outcome is unconfirmed. Inspect the original execution before retrying.".to_owned(),
            Self::SessionChanged => "Account session changed; the prior execution outcome is unconfirmed. Restore its original authenticated context before reconciliation.".to_owned(),
            Self::HttpFailure(status) => format!("Backend returned HTTP {status}; execution outcome remains unconfirmed. Inspect the original execution before retrying."),
        }
    }
}

impl crate::operator_chat_pane::OperatorChatBackend for OperatorChatClient {
    fn launch_recovery_scope_is_active(&self) -> bool {
        self.authenticated_context.as_ref().is_some_and(|context| context.is_active())
    }
    /// Fetch the picker inventory into `cell`.
    fn fetch_models(&self, cell: crate::operator_chat_pane::ModelsCell) {
        let spec = self.models_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .and_then(|v| {
                    serde_json::from_value::<crate::operator_chat_pane::OperatorChatModelInventory>(
                        v,
                    )
                    .map_err(|e| AppError::Parse(e.to_string()))
                })
                .and_then(sanitize_operator_chat_inventory)
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn make_engine_profile(
        &self,
        workspace_id: &str,
        profile: EngineProfileSnapshotV1,
        cell: crate::operator_chat_pane::MadeProfileCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let url = format!("{}/workspaces/{}/engine-profiles", self.base_url, encode_path_segment(workspace_id));
        self.runtime.spawn(async move {
            let result = async {
                let known: EngineProfileRegistryV1 = serde_json::from_value(authenticated_json_expect_success(
                    &client, account.clone(), "GET", client.get(&url).timeout(Duration::from_secs(5)),
                ).await?).map_err(|error| AppError::Parse(error.to_string()))?;
                // Another window can have made the same profile in the meantime.
                if known.profiles.iter().any(|definition| !definition.tombstoned
                    && definition.revisions.last() == Some(&profile))
                {
                    return Ok(());
                }
                let request = EngineProfileMutationRequestV1 {
                    request_id: uuid::Uuid::new_v4(),
                    reason: "operator_standard_engine_profile".to_owned(),
                    expected_registry_generation: known.registry_generation,
                    expected_active_generation: known.active_generation,
                    mutation: EngineProfileMutationV1::Create { snapshot: profile },
                };
                authenticated_json_expect_success(
                    &client, account, "POST",
                    client.post(&url).timeout(Duration::from_secs(5)).json(&request),
                ).await.map(|_| ())
            }.await;
            if let Err(error) = &result {
                tracing::warn!(%error, "the standard engine profile was not made");
            }
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|_: AppError| ()));
            }
        });
    }

    /// Accepts the choice at once. The audit of a selection (F6) belongs to a run, and a run exists only after
    /// the launch, so `POST /operator-chat/launch` stores it.
    fn record_selection(
        &self,
        _selection: crate::operator_chat_pane::OperatorChatLaunchSelection,
        _working_dir: Option<String>,
        cell: crate::operator_chat_pane::SelectionCell,
    ) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Ok(()));
        }
    }

    /// Launch a CLI session for the operator selection; deliver the launched ids
    /// (or the fail-closed error) into `cell`.
    fn launch(
        &self,
        selection: crate::operator_chat_pane::OperatorChatLaunchSelection,
        owner_session_id: &str,
        working_dir: &str,
        prompt: &str,
        cell: crate::operator_chat_pane::LaunchCell,
    ) {
        let spec = self.launch_request(&selection, owner_session_id, working_dir, prompt);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let body = spec.body.unwrap_or_default();
        self.runtime.spawn(async move {
            let result = post_operator_chat_json(&client, account.clone(), &spec.url, &body, OPERATOR_CHAT_LAUNCH_REQUEST_TIMEOUT)
                .await
                .and_then(|v| {
                    serde_json::from_value::<crate::operator_chat_pane::OperatorChatLaunched>(v)
                        .map_err(|e| AppError::Parse(e.to_string()))
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Fetch the captured transcript rows for a launched run into `cell` (F8).
    fn fetch_transcript(&self, run_id: &str, cell: crate::operator_chat_pane::TranscriptCell) {
        let spec = self.transcript_request(run_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .and_then(|v| {
                    serde_json::from_value::<OperatorChatTranscriptResponse>(v)
                        .map_err(|e| AppError::Parse(e.to_string()))
                })
                .map(|resp| {
                    resp.rows
                        .into_iter()
                        .map(|r| crate::operator_chat_pane::TranscriptRow {
                            role: r.role,
                            text: r.text,
                            message_id: r.message_id,
                            ordered_index: r.ordered_index,
                        })
                        .collect::<Vec<_>>()
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn fetch_waiting_work(&self, item: (String, String), cell: crate::operator_chat_pane::WaitingCell) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let url = format!("{}/operator-chat/routing/waiting", self.base_url);
        let query = [("execution_id".to_owned(), item.0), ("stage_id".to_owned(), item.1)];
        self.runtime.spawn(async move {
            // One answer can hold the whole text of a long work.
            let request = client.get(&url).query(&query).timeout(Duration::from_secs(30));
            let result = match authenticated_json_expect_success(&client, account, "GET", request).await {
                Ok(page) => serde_json::from_value(page).map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn answer_waiting_work(
        &self,
        act: crate::operator_chat_pane::WaitingAct,
        request: serde_json::Value,
        cell: crate::operator_chat_pane::WaitingAnswerCell,
    ) {
        use crate::operator_chat_pane::WaitingAct;
        let route = match act {
            WaitingAct::Approve => "authority",
            WaitingAct::Refuse => "cancel",
            WaitingAct::Review => "validator-review",
        };
        let url = format!("{}/operator-chat/routing/{route}", self.base_url);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_waiting_answer(&client, account, &url, &request).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn fetch_earlier_work(
        &self,
        before: Option<crate::operator_chat_pane::EarlierNext>,
        cell: crate::operator_chat_pane::EarlierCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let chats_url = format!("{}/operator-chat/earlier-chats", self.base_url);
        let runs_url = format!("{}/swarm/model-lanes/navigation/earlier-runs", self.base_url);
        self.runtime.spawn(async move {
            let result = tokio::try_join!(
                get_earlier_page::<EarlierChatsResponse>(
                    &client, account.clone(), chats_url, before.map(|next| next.chats)),
                get_earlier_page::<EarlierRunsResponse>(
                    &client, account.clone(), runs_url, before.map(|next| next.runs)),
            )
            .map(|(chats, runs)| crate::operator_chat_pane::EarlierPage {
                chats: chats.chats,
                runs: runs.runs,
                next: crate::operator_chat_pane::EarlierNext { chats: chats.next, runs: runs.next },
            })
            .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    fn record_diagnostic_observation(&self, run_id: &str, lane_id: &str) {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        const BEHAVIOR_ID: &str = "HBR-INT-009";
        let Some(provenance) = crate::internal_diagnostics::emit_behavior_observation_open(
            BEHAVIOR_ID,
            run_id,
            lane_id,
        ) else {
            return;
        };
        let mut mac = match Hmac::<Sha256>::new_from_slice(provenance.signing_secret.as_ref()) {
            Ok(mac) => mac,
            Err(_) => return,
        };
        for value in [
            provenance.session_id.to_string(),
            BEHAVIOR_ID.to_owned(),
            run_id.to_owned(),
            lane_id.to_owned(),
            provenance.heartbeat_counter.to_string(),
        ] {
            mac.update(&(value.len() as u64).to_le_bytes());
            mac.update(value.as_bytes());
        }
        let proof = mac.finalize().into_bytes();
        let proof = proof
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let url = format!("{}/internal-diagnostics/model-lane/observe", self.base_url);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let body = serde_json::json!({
            "diagnostics_session_id": provenance.session_id,
            "behavior_id": BEHAVIOR_ID,
            "run_id": run_id,
            "lane_id": lane_id,
            "heartbeat_counter": provenance.heartbeat_counter,
            "proof": proof,
        });
        self.runtime.spawn(async move {
            let mut last_error = None;
            for _ in 0..10 {
                match post_operator_chat_json(&client, account.clone(), &url, &body, OPERATOR_CHAT_REQUEST_TIMEOUT).await {
                    Ok(_) => return,
                    Err(error) => last_error = Some(error),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if let Some(error) = last_error {
                tracing::warn!(error = %error, "correlated diagnostics observation was not recorded after bounded Palmistry readback retries");
            }
        });
    }

    fn routing_action(
        &self,
        action: crate::operator_chat_pane::OperatorChatRoutingAction,
        request_json: String,
        cell: crate::operator_chat_pane::RoutingCell,
    ) {
        let body = match serde_json::from_str::<serde_json::Value>(&request_json) {
            Ok(body) => body,
            Err(_) => {
                if let Ok(mut slot) = cell.lock() {
                    *slot = Some(Err(OperatorChatRoutingFailure::RequestInvalid));
                }
                return;
            }
        };
        let spec = self.routing_request(action, body);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let body = spec.body.unwrap_or_default();
        #[cfg(feature = "integration")]
        let owner = self.next_routing_task.as_ref().and_then(|next| {
            next.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
        });
        let _task = self.runtime.spawn(async move {
            let result = post_operator_chat_routing_json(&client, account, &spec.url, &body).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
        #[cfg(feature = "integration")]
        if let Some(owner) = owner {
            let _ = owner.send(_task);
        }
    }
}

async fn post_operator_chat_routing_json(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, OperatorChatRoutingFailure> {
    use OperatorChatRoutingFailure as Failure;
    let context = account.filter(|context| context.is_active()).ok_or(Failure::AuthenticationRequired)?;
    let response = send_canvas_request(client, Some(context.clone()),
        client.post(url).timeout(Duration::from_secs(15)).json(body)).await
        .map_err(|_| if context.is_active() { Failure::TransportUncertain } else { Failure::SessionChanged })?;
    if !context.is_active() { return Err(Failure::SessionChanged); }
    match response.status().as_u16() {
        401 => return Err(Failure::AuthenticationRejected),
        403 => return Err(Failure::PermissionDenied),
        status if !response.status().is_success() => return Err(Failure::HttpFailure(status)),
        _ => {}
    }
    let value = response.json().await.map_err(|_| Failure::ResponseInvalid)?;
    if !context.is_active() { return Err(Failure::SessionChanged); }
    Ok(value)
}

/// Sends an answer to waiting work. Of a refusal it keeps the status and the code word of the backend.
async fn post_waiting_answer(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, crate::operator_chat_pane::WaitingFailure> {
    use crate::operator_chat_pane::WaitingFailure as Failure;
    let context = account.filter(|context| context.is_active()).ok_or(Failure::NotSent)?;
    let request = client.post(url).timeout(OPERATOR_CHAT_LAUNCH_REQUEST_TIMEOUT).json(body);
    let response = send_canvas_request(client, Some(context), request).await.map_err(|_| Failure::Unclear)?;
    let status = response.status();
    let answer = response.json::<serde_json::Value>().await;
    if status.is_success() {
        return answer.map_err(|_| Failure::Unclear);
    }
    let answer = answer.unwrap_or_default();
    let code = answer["code"].as_str().or(answer["error"].as_str()).unwrap_or_default().to_owned();
    Err(Failure::Refused { status: status.as_u16(), code })
}

/// POST an operator-chat request without exposing response bodies in native
/// status, errors, diagnostics, or UI. Provider-side details remain backend-only.
/// Of a refusal the error names the status and the code word of the backend, `(code)` at its end.
async fn post_operator_chat_json(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, AppError> {
    let context = account.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let resp = send_canvas_request(
        client,
        Some(context.clone()),
        client.post(url).timeout(timeout).json(body),
    ).await.map_err(|_| AppError::Http("operator-chat request transport failed".to_owned()))?;
    let status = resp.status();
    if !status.is_success() {
        let answer = resp.json::<serde_json::Value>().await.unwrap_or_default();
        let code = answer["error"].as_str().or(answer["code"].as_str()).filter(|code| {
            (1..=64).contains(&code.len())
                && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        });
        return Err(AppError::Http(format!(
            "operator-chat request failed with status {status}{}",
            code.map(|code| format!(" ({code})")).unwrap_or_default()
        )));
    }
    let value = resp.json().await
        .map_err(|_| AppError::Parse("operator-chat response was invalid".to_owned()))?;
    if !context.is_active() {
        return Err(AppError::Http("Account session is no longer active".to_owned()));
    }
    Ok(value)
}

/// PUT `body` and return the parsed JSON response. Used by the live SwarmCoordinator cap control;
/// non-success responses remain visible errors and are never converted into an optimistic snapshot.
async fn put_json(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    let context = account.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let resp = send_canvas_request(
        client,
        Some(context.clone()),
        client.put(url).timeout(Duration::from_secs(15)).json(body),
    ).await?;
    let status = resp.status();
    let value = canvas_response_json(&context, resp).await?;
    if !status.is_success() {
        let detail = value
            .get("detail")
            .and_then(|d| d.as_str())
            .or_else(|| value.get("error").and_then(|d| d.as_str()))
            .unwrap_or("request failed");
        return Err(AppError::Http(format!("{status}: {detail}")));
    }
    Ok(value)
}

// ═══════════════════════════════════════════════════════════════════════════════════════════
// WP-CKC-posekit-overhaul MT-065 — actor-attributed request specs + Model Ops lease context.
// Ported from feat/WP-CKC-posekit-overhaul:src/frontend/handshake_native/src/backend_client.rs.
// ═══════════════════════════════════════════════════════════════════════════════════════════

/// A request spec for endpoints that require backend actor attribution headers.
/// Kept separate from [`RequestSpec`] to avoid widening every older route builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorRequestSpec {
    pub method: HttpMethod,
    pub url: String,
    pub body: Option<serde_json::Value>,
    pub headers: Vec<(String, String)>,
}

/// Optional semantic lease context for model-agent mutations. Native operator
/// flows can keep actor-only requests, while model-agent paths can opt into the
/// same backend lease/session gate without duplicating header construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOperationContext {
    pub session_id: String,
    pub lease_claim_id: String,
    pub thread_id: String,
}

impl ModelOperationContext {
    pub fn new_with_thread(
        session_id: impl Into<String>,
        lease_claim_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            lease_claim_id: lease_claim_id.into(),
            thread_id: thread_id.into(),
        }
    }

    pub fn is_complete(&self) -> bool {
        !self.session_id.trim().is_empty()
            && !self.lease_claim_id.trim().is_empty()
            && !self.thread_id.trim().is_empty()
    }

    pub fn matches_thread(&self, expected_thread_id: &str) -> bool {
        self.thread_id.trim() == expected_thread_id.trim()
    }
}

impl ActorRequestSpec {
    pub fn with_model_operation_context(mut self, context: Option<&ModelOperationContext>) -> Self {
        let Some(context) = context.filter(|value| value.is_complete()) else {
            return self;
        };
        self.headers
            .retain(|(name, _)| name != HSK_HEADER_MODEL_LEASE_ID && name != HSK_HEADER_SESSION_ID);
        self.headers.push((
            HSK_HEADER_MODEL_LEASE_ID.to_owned(),
            context.lease_claim_id.trim().to_owned(),
        ));
        self.headers.push((
            HSK_HEADER_SESSION_ID.to_owned(),
            context.session_id.trim().to_owned(),
        ));
        self
    }
}

fn actor_request_has_header(spec: &ActorRequestSpec, header_name: &str) -> bool {
    spec.headers.iter().any(|(name, _)| name == header_name)
}

/// WP-CKC MT-065 TARGET-ROUTER DEVIATION. The SurrealDB-port routers enforce
/// `x-hsk-actor-kind: operator` ONLY for `x-hsk-actor-id: operator`
/// (`api/atelier_ckc_sheets.rs`: "x-hsk-actor-kind=operator is reserved for x-hsk-actor-id=operator").
/// The reference branch attached the operator kind to every lease-less actor request regardless of the
/// actor id, which on this tree turns any non-`operator` actor (e.g. an operator-typed agent id in the
/// panel's actor field) into a hard 400. So the kind is attached only when the request's own actor id is
/// literally `operator`; any other actor must carry a Model Ops lease instead, which is exactly what the
/// backend asks for.
fn actor_request_needs_operator_kind(spec: &ActorRequestSpec) -> bool {
    !actor_request_has_header(spec, HSK_HEADER_ACTOR_KIND)
        && !actor_request_has_header(spec, HSK_HEADER_MODEL_LEASE_ID)
        && actor_request_actor_id(spec) == Some(ATELIER_OPERATOR_ACTOR_ID)
}

/// Whether the signed-in person makes this request. A model's request is about its lease or carries it,
/// and keeps the actor it names.
fn actor_request_is_from_the_person(spec: &ActorRequestSpec) -> bool {
    actor_request_actor_id(spec) == Some(ATELIER_OPERATOR_ACTOR_ID)
        && !actor_request_has_header(spec, HSK_HEADER_MODEL_LEASE_ID)
        && !actor_request_has_header(spec, HSK_HEADER_SESSION_ID)
        && !spec.url.contains("/atelier/model-ops/")
}

/// Adds the headers of `spec` and returns the account the request goes out for. The panel calls the
/// person at the screen "operator"; the backend knows only the principal of the session.
fn with_actor_headers(
    mut request: reqwest::RequestBuilder,
    account: AccountContext,
    spec: &ActorRequestSpec,
) -> Result<
    (
        Arc<crate::local_account::AuthenticatedContext>,
        reqwest::RequestBuilder,
    ),
    AppError,
> {
    let context = account.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let from_the_person = actor_request_is_from_the_person(spec);
    for (name, value) in &spec.headers {
        let value = if from_the_person && name == HSK_HEADER_ACTOR_ID {
            &context.principal_id
        } else {
            value
        };
        request = request.header(name.as_str(), value.as_str());
    }
    if actor_request_needs_operator_kind(spec) {
        request = request.header(HSK_HEADER_ACTOR_KIND, "operator");
    }
    Ok((context, request))
}

/// The `x-hsk-actor-id` this request declares, if any.
fn actor_request_actor_id(spec: &ActorRequestSpec) -> Option<&str> {
    spec.headers
        .iter()
        .find(|(name, _)| name == HSK_HEADER_ACTOR_ID)
        .map(|(_, value)| value.trim())
}

/// Response header naming the artifact a byte read resolved to.
const HSK_HEADER_ARTIFACT_REF: &str = "x-hsk-artifact-ref";
/// Response header carrying the bare lowercase 64-hex sha256 of the returned payload.
const HSK_HEADER_CONTENT_SHA256: &str = "x-hsk-content-sha256";

/// `GET {url}?{query}` returning the raw response body.
///
/// WP-CKC MT-065. The SurrealDB-port byte routes
/// (`GET /atelier/media-assets/{asset_id}/bytes`, `GET /atelier/posekit/openpose-png/bytes`) promise a
/// whole, hash-verified payload and never a partial body, and they declare that promise in the
/// response: `Content-Length`, `ETag: "sha256-<hex>"`, and `x-hsk-content-sha256` (bare lowercase hex).
/// The reference branch's helper threw those headers away, so a truncated or substituted body would
/// have been decoded and painted as if it were the asset. This verifies the declared length and digest
/// before returning, turning a corrupt read into a typed error the viewer surfaces as an explicit
/// failure state instead of a wrong image.
async fn get_bytes(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<Vec<u8>, AppError> {
    let context = account.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let resp = send_canvas_request(
        client,
        Some(context.clone()),
        client.get(url).query(query).timeout(Duration::from_secs(10)),
    ).await?;
    let status = resp.status();
    if !status.is_success() {
        // The atelier byte routes answer with a typed `{"error": ...}` JSON body on 400/404/500; keep
        // it in the message so the panel's status node names the real cause.
        let detail = resp.text().await.unwrap_or_default();
        if !context.is_active() {
            return Err(AppError::Http("Account session is no longer active".to_owned()));
        }
        let detail = detail.trim();
        return Err(AppError::Http(if detail.is_empty() {
            format!("GET non-success status {status}")
        } else {
            format!("GET non-success status {status}: {detail}")
        }));
    }
    let declared_len = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    let declared_sha = resp
        .headers()
        .get(HSK_HEADER_CONTENT_SHA256)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()));
    let artifact_ref = resp
        .headers()
        .get(HSK_HEADER_ARTIFACT_REF)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = resp
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|e| AppError::Http(e.to_string()))?;
    if !context.is_active() {
        return Err(AppError::Http("Account session is no longer active".to_owned()));
    }
    if let Some(expected) = declared_len {
        if bytes.len() != expected {
            return Err(AppError::Parse(format!(
                "byte read returned a partial body: Content-Length {expected}, got {} bytes (artifact {artifact_ref})",
                bytes.len()
            )));
        }
    }
    if let Some(expected) = declared_sha {
        use sha2::{Digest as _, Sha256};
        let actual = format!("{:x}", Sha256::digest(&bytes));
        if actual != expected {
            return Err(AppError::Parse(format!(
                "byte read failed integrity: {HSK_HEADER_CONTENT_SHA256} {expected}, computed {actual} (artifact {artifact_ref})"
            )));
        }
    }
    Ok(bytes)
}

// ═══════════════════════════════════════════════════════════════════════════════════════════
// WP-CKC-posekit-overhaul MT-065 — CKC/Atelier actor identity + album paging bounds.
// ═══════════════════════════════════════════════════════════════════════════════════════════

/// Legacy explicit actor id for native Atelier/CKC writes. Model-specific or
/// surface-specific actor ids must attach Model Ops context on guarded writes.
pub const ATELIER_CKC_ACTOR_ID: &str = "handshake-native-atelier-ckc";

pub const ATELIER_OPERATOR_ACTOR_ID: &str = "operator";

const CKC_ALBUM_LIST_PAGE_LIMIT: i64 = 50;

const CKC_ALBUM_MEMBER_PREVIEW_LIMIT: i64 = 50;

const CKC_ALBUM_MEMBER_PAGE_LIMIT: i64 = 200;

fn default_atelier_actor_id() -> String {
    ATELIER_OPERATOR_ACTOR_ID.to_owned()
}

fn normalize_atelier_actor_id(actor_id: impl Into<String>) -> String {
    let actor_id = actor_id.into();
    let actor_id = actor_id.trim();
    if actor_id.is_empty() {
        ATELIER_OPERATOR_ACTOR_ID.to_owned()
    } else {
        actor_id.to_owned()
    }
}

// ═══════════════════════════════════════════════════════════════════════════════════════════
// WP-CKC-posekit-overhaul MT-065 — the CKC / Posekit / Ingest / Facial / Prompt-Feedback /
// Model-Ops / Preferences read+write surface the native Atelier panel consumes. Route paths are
// the SurrealDB-port routers `api/atelier_ckc_{sheets,media,intake_facial,ops,prompt_feedback}.rs`.
// ═══════════════════════════════════════════════════════════════════════════════════════════

/// Canonical lane counts returned by the backend for a full intake batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtelierLaneCounts {
    pub pending: usize,
    pub accepted: usize,
    pub rejected: usize,
    pub deferred: usize,
    pub skipped: usize,
    pub failed: usize,
}

impl AtelierLaneCounts {
    pub fn total(&self) -> Option<usize> {
        self.pending
            .checked_add(self.accepted)?
            .checked_add(self.rejected)?
            .checked_add(self.deferred)?
            .checked_add(self.skipped)?
            .checked_add(self.failed)
    }
}

/// Expanded batch projection: canonical full-batch lane counts plus the currently loaded preview rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierBatchItemsProjection {
    pub lane_counts: AtelierLaneCounts,
    pub items: Vec<AtelierItemRow>,
}

/// Result from applying one durable intake item classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierIntakeClassificationRow {
    pub item: AtelierItemRow,
    pub asset_id: Option<String>,
    pub media_ref: Option<String>,
    pub collection_id: Option<String>,
    pub collection_ref: Option<String>,
    pub collection_inserted: bool,
    pub requested_by: String,
}

/// Structured failure for a multi-row intake classification apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierIntakeClassificationFailure {
    pub item_id: String,
    pub index: usize,
    pub error: String,
}

/// Delivery result for one model/operator apply request. This preserves partial
/// success so Argus and parallel agents can recover without guessing which rows
/// were already written before a backend error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierIntakeClassificationOutcome {
    pub request_id: String,
    pub batch_id: Option<String>,
    pub total_item_count: Option<usize>,
    pub applied_count: usize,
    pub requested_by: String,
    pub applied: Vec<AtelierIntakeClassificationRow>,
    pub failed: Option<AtelierIntakeClassificationFailure>,
}

/// One row decision to send to the backend classification route.
#[derive(Debug, Clone, PartialEq)]
pub struct AtelierIntakeClassificationDecision {
    pub item_id: String,
    pub lane: String,
    pub reason: Option<String>,
    pub metadata: serde_json::Value,
}

/// One CKC character row from `GET /atelier/characters`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCharacterRow {
    pub internal_id: String,
    pub public_id: String,
    pub display_name: String,
    pub character_ref: String,
}

/// One append-only CKC sheet version row from the character sheet-version routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierSheetVersionRow {
    pub version_id: String,
    pub character_internal_id: String,
    pub parent_version_id: Option<String>,
    pub seq: i64,
    pub raw_text: String,
    pub author: String,
    pub tool: Option<String>,
    pub character_ref: String,
    pub sheet_version_ref: String,
}

/// One media asset linked through a CKC character album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcMediaMemberRow {
    pub asset_id: String,
    pub media_ref: String,
    pub file_name: String,
    pub content_type: String,
    pub sort_order: i64,
    pub source_path: Option<String>,
    pub source_url: Option<String>,
    pub source_path_ref: Option<String>,
    pub source_url_ref: Option<String>,
    pub link_source_path_ref: Option<String>,
    pub link_source_url_ref: Option<String>,
    pub link_source_path_ref_status: String,
    pub link_source_url_ref_status: String,
    pub asset_source_path_ref_status: String,
    pub asset_source_url_ref_status: String,
    pub source_path_ref_origin: String,
    pub source_url_ref_origin: String,
    pub linked_by: String,
    pub member_updated_by: String,
    pub member_updated_at_utc: Option<String>,
    pub notes_updated_by: Option<String>,
    pub notes_updated_at_utc: Option<String>,
    pub notes: Option<String>,
    pub review_status: Option<String>,
    pub tags: Vec<String>,
}

/// One CKC media album/collection attached to a character and optionally a sheet version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcMediaAlbumRow {
    pub collection_id: String,
    pub collection_ref: String,
    pub name: String,
    pub description: Option<String>,
    pub character_internal_id: String,
    pub character_ref: String,
    pub sheet_version_id: Option<String>,
    pub sheet_version_ref: Option<String>,
    pub tags: Vec<String>,
    pub member_count: usize,
    pub members_next_offset: Option<i64>,
    pub members: Vec<AtelierCkcMediaMemberRow>,
    pub created_by: String,
    pub updated_by: String,
}

/// Result from appending existing media assets to a CKC album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcMediaAlbumItemsRow {
    pub collection_id: String,
    pub collection_ref: String,
    pub mutation: Option<String>,
    pub concurrency_policy: Option<String>,
    pub actor_id: Option<String>,
    pub removed_by: Option<String>,
    pub unlink_receipt_id: Option<String>,
    pub unlinked_at_utc: Option<String>,
    pub asset_id: Option<String>,
    pub media_ref: Option<String>,
    pub requested: usize,
    pub inserted: usize,
    pub removed: usize,
    pub updated: usize,
    pub reordered: usize,
    pub offset: i64,
    pub limit: i64,
    pub member_count: usize,
    pub members_next_offset: Option<i64>,
    pub members: Vec<AtelierCkcMediaMemberRow>,
}

/// First-page CKC media album list state for one character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcMediaAlbumListPageRow {
    pub offset: i64,
    pub limit: i64,
    pub member_limit: i64,
    pub album_count: usize,
    pub albums_next_offset: Option<i64>,
    pub albums: Vec<AtelierCkcMediaAlbumRow>,
}

/// One reusable Posekit/OpenPose or ComfyUI artifact linked to a CKC sheet version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcSheetArtifactLinkRow {
    pub link_id: String,
    pub character_internal_id: String,
    pub character_ref: String,
    pub sheet_version_id: String,
    pub sheet_version_ref: String,
    pub typed_ref: String,
    pub artifact_kind: String,
    pub artifact_ref: String,
    pub manifest_ref: Option<String>,
    pub source_ref: Option<String>,
    pub label: Option<String>,
    pub reuse_role: Option<String>,
    pub linked_by: String,
    pub metadata: serde_json::Value,
}

/// Media note/tag write result for one asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcMediaNotesTagsRow {
    pub asset_id: String,
    pub media_ref: String,
    pub notes: Option<String>,
    pub review_status: Option<String>,
    pub tags: Vec<String>,
    pub source_path_ref: Option<String>,
    pub source_url_ref: Option<String>,
    pub updated_by: Option<String>,
    pub updated_at_utc: Option<String>,
}

/// One append-only version of a CKC character document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcDocumentVersionRow {
    pub version_id: String,
    pub document_id: String,
    pub document_ref: String,
    pub version_seq: i64,
    pub title: String,
    pub body_raw_text: String,
    pub tags: Vec<String>,
    pub author: String,
}

/// One CKC story/note/moodboard character document with its current version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcCharacterDocumentRow {
    pub document_id: String,
    pub document_ref: String,
    pub character_internal_id: String,
    pub character_ref: String,
    pub doc_type: String,
    pub title: String,
    pub tags: Vec<String>,
    pub current_version_id: String,
    pub current_version_seq: i64,
    pub current_version: Option<AtelierCkcDocumentVersionRow>,
    pub story_cards: Vec<AtelierCkcStoryCardRow>,
    pub story_beats: Vec<AtelierCkcStoryBeatRow>,
}

/// One reusable story card inside a CKC story document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcStoryCardRow {
    pub card_id: String,
    pub card_ref: String,
    pub story_document_id: String,
    pub story_document_ref: String,
    pub seq: i64,
    pub title: String,
    pub body_raw_text: String,
    pub tags: Vec<String>,
}

/// One reusable story beat inside a CKC story document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcStoryBeatRow {
    pub beat_id: String,
    pub beat_ref: String,
    pub story_document_id: String,
    pub story_document_ref: String,
    pub card_id: Option<String>,
    pub card_ref: Option<String>,
    pub seq: i64,
    pub beat_text: String,
}

/// Latest native Handshake moodboard snapshot for one CKC moodboard document.
#[derive(Debug, Clone, PartialEq)]
pub struct AtelierCkcMoodboardSnapshotRow {
    pub snapshot_id: String,
    pub moodboard_ref: String,
    pub document_id: String,
    pub document_ref: String,
    pub document_version_id: String,
    pub schema_id: String,
    pub schema_version: i64,
    pub raw_json_text: String,
    pub moodboard_name: String,
    pub moodboard_json: serde_json::Value,
    pub content_sha256: String,
    pub author: String,
}

/// One rich tag note attached to a CKC tag and optionally scoped to a character/sheet/album/media ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcTagNoteRow {
    pub tag_ref: String,
    pub tag_text: String,
    pub scope_ref: Option<String>,
    pub note: String,
}

/// One native CKC search hit. Refs are stable `atelier://...` handles so models can pass results to
/// Posekit, Ingest, ComfyUI workflows, or future native Atelier tools without scraping labels.
#[derive(Debug, Clone, PartialEq)]
pub struct AtelierCkcSearchResultRow {
    pub target_kind: String,
    pub target_ref: String,
    pub title: String,
    pub snippet: String,
    pub character_ref: Option<String>,
    pub sheet_version_ref: Option<String>,
    pub collection_ref: Option<String>,
    pub media_ref: Option<String>,
    pub tag_ref: Option<String>,
    pub tags: Vec<String>,
    pub tag_notes: Vec<AtelierCkcTagNoteRow>,
    pub match_modes: Vec<String>,
    pub fuzzy_score: f64,
    pub vector_score: f64,
}

/// Search response from `POST /atelier/ckc/search`.
#[derive(Debug, Clone, PartialEq)]
pub struct AtelierCkcSearchResponse {
    pub query: String,
    pub modes: Vec<String>,
    pub semantic_available: bool,
    pub vector_source: Option<String>,
    pub result_count: usize,
    pub results: Vec<AtelierCkcSearchResultRow>,
}

/// One CKC character plus its current/latest sheet version, as the native panel needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct AtelierCkcCharacterSheetRow {
    pub character: AtelierCharacterRow,
    pub latest_sheet: Option<AtelierSheetVersionRow>,
    pub sheet_artifact_links: Vec<AtelierCkcSheetArtifactLinkRow>,
    pub media_album_offset: i64,
    pub media_album_limit: i64,
    pub media_album_member_limit: i64,
    pub media_album_count: usize,
    pub media_albums_next_offset: Option<i64>,
    pub media_albums: Vec<AtelierCkcMediaAlbumRow>,
    pub story_documents: Vec<AtelierCkcCharacterDocumentRow>,
    pub moodboard_documents: Vec<AtelierCkcCharacterDocumentRow>,
    pub moodboard_snapshots: Vec<AtelierCkcMoodboardSnapshotRow>,
}

/// CKC character database projection loaded for the native Castkit Codex tab.
#[derive(Debug, Clone, PartialEq)]
pub struct AtelierCkcData {
    pub characters: Vec<AtelierCkcCharacterSheetRow>,
}

/// Bundled CKC character sheet template metadata + raw text from the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierSheetTemplateRow {
    pub template_id: String,
    pub template_version: String,
    pub file_name: String,
    pub template_hash: String,
    pub field_count: usize,
    pub section_count: usize,
    pub raw_text: String,
}

/// Original CKC LLM-safe v2.00 subset whitelist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierSafeSubsetRow {
    pub template_id: String,
    pub template_version: String,
    pub file_name: String,
    pub field_ids: Vec<String>,
}

/// One prior saved value for a CKC Field ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierSheetFieldSuggestionRow {
    pub field_id: String,
    pub value: String,
    pub occurrences: i64,
}

/// Deterministic CKC sheet export payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierSheetExportRow {
    pub version_id: String,
    pub format: String,
    pub file_name: String,
    pub content_hash: String,
    pub content: String,
    pub character_ref: String,
    pub sheet_version_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPosekitMarkerLayersRow {
    pub face: bool,
    pub body: bool,
    pub hands: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPosekitArtifactRow {
    pub artifact_ref: String,
    pub manifest_ref: String,
    pub content_hash: String,
    pub byte_len: u64,
    pub mime: String,
    pub file_name: String,
}

/// Native Posekit OpenPose export generated by the backend and materialized as ArtifactStore files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPosekitExportRow {
    pub schema_id: String,
    pub source_ref: String,
    pub rig_id: Option<String>,
    pub yaw_deg: i32,
    pub pitch_deg: i32,
    pub zoom_percent: i32,
    pub framing: serde_json::Value,
    pub marker_layers: AtelierPosekitMarkerLayersRow,
    pub applied_marker_edit_count: usize,
    pub width: i32,
    pub height: i32,
    pub openpose_json: serde_json::Value,
    pub openpose_json_sha256: String,
    pub openpose_png_sha256: String,
    pub content_hash: String,
    pub receipt_ref: String,
    pub openpose_png_artifact: AtelierPosekitArtifactRow,
    pub openpose_json_artifact: AtelierPosekitArtifactRow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierContactSheetItem {
    pub item_id: String,
    pub label: String,
    pub source_ref: String,
    pub media_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierContactSheetArtifactRow {
    pub artifact_ref: String,
    pub manifest_ref: String,
    pub content_hash: String,
    pub byte_len: u64,
    pub mime: String,
    pub file_name: String,
}

/// Native contact-sheet export generated by the backend and materialized as ArtifactStore files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierContactSheetExportRow {
    pub schema_id: String,
    pub source_kind: String,
    pub source_ref: String,
    pub thumbnail_fit: String,
    pub output_path: Option<String>,
    pub layout: serde_json::Value,
    pub source_items: Vec<AtelierContactSheetItem>,
    pub item_count: usize,
    pub rendered_item_count: usize,
    pub omitted_item_count: usize,
    pub include_labels: bool,
    pub svg_sha256: String,
    pub receipt_sha256: String,
    pub content_hash: String,
    pub receipt_ref: String,
    pub svg_artifact: AtelierContactSheetArtifactRow,
    pub receipt_artifact: AtelierContactSheetArtifactRow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierFacialIngestArtifactRow {
    pub artifact_ref: String,
    pub manifest_ref: String,
    pub content_hash: String,
    pub byte_len: u64,
    pub mime: String,
    pub file_name: String,
}

/// Native Facial-derived Ingest analysis generated by the backend and stored as JSON artifacts.
#[derive(Debug, Clone, PartialEq)]
pub struct AtelierFacialIngestAnalysisRow {
    pub schema_id: String,
    pub batch_id: String,
    pub profile: String,
    pub profile_tokens: Vec<String>,
    pub item_count: usize,
    pub summary: serde_json::Value,
    pub analysis_sha256: String,
    pub receipt_sha256: String,
    pub content_hash: String,
    pub receipt_ref: String,
    pub analysis_artifact: AtelierFacialIngestArtifactRow,
    pub receipt_artifact: AtelierFacialIngestArtifactRow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierFacialCommandRouteRow {
    pub command: String,
    pub method: String,
    pub path: String,
    pub response_schema_id: String,
    pub result_schema_id: Option<String>,
    pub output_schema_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AtelierFacialFeatureListRow {
    pub schema_id: String,
    pub registry_schema_id: String,
    pub feature_count: usize,
    pub features: serde_json::Value,
    pub command_routes: Vec<AtelierFacialCommandRouteRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AtelierFacialArtifactReadRow {
    pub schema_id: String,
    pub artifact_ref: String,
    pub manifest_ref: String,
    pub content_hash: String,
    pub byte_len: u64,
    pub mime: String,
    pub file_name: Option<String>,
    pub payload_schema_id: Option<String>,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierFacialCommandArtifactRow {
    pub artifact_ref: String,
    pub manifest_ref: String,
    pub content_hash: String,
    pub byte_len: u64,
    pub mime: String,
    pub file_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AtelierFacialCommandResponseRow {
    pub schema_id: String,
    pub command: String,
    pub status: String,
    pub actor: String,
    pub result: serde_json::Value,
    pub result_artifact: Option<AtelierFacialCommandArtifactRow>,
    pub receipt_ref: Option<String>,
    pub receipt_artifact: Option<AtelierFacialCommandArtifactRow>,
    pub error: Option<String>,
    pub degraded_reasons: Vec<String>,
    pub recovery_hint: Option<String>,
}

/// One-slot delivery cell for off-thread intake classification writes.
pub type AtelierIntakeClassificationCell = Arc<Mutex<Option<AtelierIntakeClassificationOutcome>>>;

/// One-slot delivery cell for off-thread CKC character/sheet loads.
pub type AtelierCkcCell = Arc<Mutex<Option<Result<AtelierCkcData, String>>>>;

/// A directly fetched character identity and the highest sequence in its validated history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierCkcSelectedHeadRow {
    pub character: AtelierCharacterRow,
    pub latest_sheet: Option<AtelierSheetVersionRow>,
}

/// A request-owned cell; the GUI fences selection, refresh and account rebinding.
pub type AtelierCkcSelectedHeadCell =
    Arc<Mutex<Option<Result<AtelierCkcSelectedHeadRow, String>>>>;

/// One-slot delivery cell for off-thread CKC character creation.
pub type AtelierCkcCreateCell = Arc<Mutex<Option<Result<AtelierCharacterRow, String>>>>;

/// One-slot delivery cell for off-thread CKC sheet-version appends.
pub type AtelierCkcAppendCell = Arc<Mutex<Option<Result<AtelierSheetVersionRow, String>>>>;

/// One-slot delivery cell for off-thread CKC media notes/tags saves.
pub type AtelierCkcMediaNotesCell = Arc<Mutex<Option<Result<AtelierCkcMediaNotesTagsRow, String>>>>;

/// One-slot delivery cell for off-thread CKC media album creation.
pub type AtelierCkcMediaAlbumCreateCell =
    Arc<Mutex<Option<Result<AtelierCkcMediaAlbumRow, String>>>>;

/// One-slot delivery cell for off-thread CKC media album item linking.
pub type AtelierCkcMediaAlbumItemsCell =
    Arc<Mutex<Option<Result<AtelierCkcMediaAlbumItemsRow, String>>>>;

/// One-slot delivery cell for off-thread CKC character media album-list paging.
pub type AtelierCkcMediaAlbumListPageCell =
    Arc<Mutex<Option<Result<AtelierCkcMediaAlbumListPageRow, String>>>>;

/// One-slot delivery cell for off-thread CKC sheet artifact attach/detach/list operations.
pub type AtelierCkcSheetArtifactLinksCell =
    Arc<Mutex<Option<(String, Result<Vec<AtelierCkcSheetArtifactLinkRow>, String>)>>>;

/// One-slot delivery cell for off-thread CKC story document/list operations.
pub type AtelierCkcDocumentsCell =
    Arc<Mutex<Option<Result<Vec<AtelierCkcCharacterDocumentRow>, String>>>>;

/// One-slot delivery cell for off-thread CKC character-document write operations.
pub type AtelierCkcCharacterDocumentCell =
    Arc<Mutex<Option<Result<AtelierCkcCharacterDocumentRow, String>>>>;

/// One-slot delivery cell for off-thread CKC story-card operations.
pub type AtelierCkcStoryCardsCell = Arc<Mutex<Option<Result<Vec<AtelierCkcStoryCardRow>, String>>>>;

/// One-slot delivery cell for one off-thread CKC story-card write.
pub type AtelierCkcStoryCardCell = Arc<Mutex<Option<Result<AtelierCkcStoryCardRow, String>>>>;

/// One-slot delivery cell for off-thread CKC story-beat operations.
pub type AtelierCkcStoryBeatsCell = Arc<Mutex<Option<Result<Vec<AtelierCkcStoryBeatRow>, String>>>>;

/// One-slot delivery cell for one off-thread CKC story-beat write.
pub type AtelierCkcStoryBeatCell = Arc<Mutex<Option<Result<AtelierCkcStoryBeatRow, String>>>>;

/// One-slot delivery cell for off-thread CKC moodboard snapshot operations.
pub type AtelierCkcMoodboardSnapshotCell =
    Arc<Mutex<Option<Result<AtelierCkcMoodboardSnapshotRow, String>>>>;

/// One-slot delivery cell for off-thread CKC fuzzy/vector/combined search.
pub type AtelierCkcSearchCell = Arc<Mutex<Option<Result<AtelierCkcSearchResponse, String>>>>;

/// One-slot delivery cell for off-thread CKC rich tag-note saves.
pub type AtelierCkcTagNoteCell = Arc<Mutex<Option<Result<AtelierCkcTagNoteRow, String>>>>;

/// One-slot delivery cell for the bundled CKC full character-sheet template.
pub type AtelierCkcTemplateCell = Arc<Mutex<Option<Result<AtelierSheetTemplateRow, String>>>>;

/// One-slot delivery cell for the bundled CKC short/SFW-safe field subset.
pub type AtelierCkcSafeSubsetCell = Arc<Mutex<Option<Result<AtelierSafeSubsetRow, String>>>>;

/// One-slot delivery cell for guarded CKC sheet imports.
pub type AtelierCkcImportCell = Arc<Mutex<Option<Result<AtelierSheetVersionRow, String>>>>;

/// One-slot delivery cell for deterministic CKC sheet exports.
pub type AtelierCkcExportCell = Arc<Mutex<Option<Result<AtelierSheetExportRow, String>>>>;

/// One-slot delivery cell for backend-generated Posekit OpenPose exports.
pub type AtelierPosekitExportCell =
    Arc<Mutex<Option<(u64, Result<AtelierPosekitExportRow, String>)>>>;

/// FIFO delivery cell for fetched image byte payloads. Spawned tasks push
/// `(request_id, Ok(bytes))` on success or `(request_id, Err(detail))` on failure; the egui UI thread
/// drains queued deliveries and ignores stale request ids. This avoids a late stale response overwriting
/// a newer response before the UI can drain it.
pub type AtelierPoseSourceBytesCell = Arc<Mutex<VecDeque<(u64, Result<Vec<u8>, String>)>>>;

/// One-slot delivery cell for backend-generated contact-sheet SVG exports.
pub type AtelierContactSheetExportCell =
    Arc<Mutex<Option<(u64, Result<AtelierContactSheetExportRow, String>)>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPromptFeedbackCaseRow {
    pub case_id: String,
    pub project_id: String,
    pub source_system: String,
    pub adapter_id: String,
    pub source_iteration_id: Option<String>,
    pub source_case_id: String,
    pub segment: String,
    pub cell: String,
    pub render_stack: String,
    pub identity_judgement_allowed: bool,
    pub prompt_quality_review_allowed: bool,
    pub positive_prompt: String,
    pub negative_prompt: String,
    pub failure_tags: Vec<String>,
    pub imported_by: String,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPromptFeedbackRulePackRow {
    pub rule_pack_id: String,
    pub version: i64,
    pub title: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPromptFeedbackImportRow {
    pub imported_count: i64,
    pub cases: Vec<AtelierPromptFeedbackCaseRow>,
    pub seed_rule_pack: AtelierPromptFeedbackRulePackRow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPromptFeedbackRewriteRow {
    pub rewrite_id: String,
    pub case_id: String,
    pub source_case_id: String,
    pub rule_pack_id: String,
    pub rule_pack_version: i64,
    pub input_hash: String,
    pub output_hash: String,
    pub changed_fields: Vec<String>,
    pub rewritten_positive_prompt: String,
    pub rewritten_negative_prompt: String,
    pub outcome: serde_json::Value,
    pub planned_by: String,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPromptFeedbackExportRow {
    pub export_id: String,
    pub rule_pack_id: String,
    pub rule_pack_version: i64,
    pub artifact_ref: String,
    pub manifest_ref: Option<String>,
    pub content_hash: String,
    pub byte_len: i64,
    pub row_count: i64,
    pub source_case_ids: Vec<String>,
    pub rewrite_ids: Vec<String>,
    pub exported_by: String,
    pub created_at_utc: String,
}

pub type AtelierPromptFeedbackImportCell =
    Arc<Mutex<Option<(u64, Result<AtelierPromptFeedbackImportRow, String>)>>>;

pub type AtelierPromptFeedbackRewriteCell =
    Arc<Mutex<Option<(u64, Result<AtelierPromptFeedbackRewriteRow, String>)>>>;

pub type AtelierPromptFeedbackExportCell =
    Arc<Mutex<Option<(u64, Result<AtelierPromptFeedbackExportRow, String>)>>>;

/// One-slot delivery cell for backend-generated Facial Ingest analysis artifacts.
pub type AtelierFacialIngestAnalysisCell =
    Arc<Mutex<Option<(u64, Result<AtelierFacialIngestAnalysisRow, String>)>>>;

/// One-slot delivery cell for the self-describing Facial feature/command-route registry read
/// (`GET /atelier/facial/features`). `Ok(row)` on a live parse, `Err(detail)` on a transport/parse
/// failure so the panel can render an honest degraded readout instead of a silent no-op.
pub type AtelierFacialFeatureListCell =
    Arc<Mutex<Option<(u64, Result<AtelierFacialFeatureListRow, String>)>>>;

/// One-slot delivery cell for ANY Facial review command response (session/claim/decision/status/
/// montage/export). All six routes return the shared `hsk.atelier.facial_api.command_response@1`
/// envelope, so one cell type + one dispatch method carries every review command. `Ok(row)` is a
/// parsed command *outcome* envelope: `status` is one of `succeeded`/`degraded`/`blocked`/`error`,
/// each carrying a durable `receipt_ref`. As of MT-055 all review commands return durable
/// blocked/degraded/error outcome envelopes at HTTP 200 after request context is established
/// (failures are parser-visible with a read-backable receipt + recovery_hint, not scraped from
/// transport errors). `Err(detail)` is a transport/parse failure, including the pre-context HTTP 4xx
/// cases (missing actor, bad body, unresolvable artifact ref).
pub type AtelierFacialCommandCell =
    Arc<Mutex<Option<(u64, Result<AtelierFacialCommandResponseRow, String>)>>>;

/// One-slot delivery cell for CKC per-field prior-value suggestions.
pub type AtelierCkcFieldSuggestionsCell =
    Arc<Mutex<Option<Result<Vec<AtelierSheetFieldSuggestionRow>, String>>>>;

/// WP-CKC MT-042: one effective Atelier default-preference row, parsed from an
/// `EffectivePreference` JSON projection returned by `/atelier/preferences*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierPreferenceRow {
    pub key: String,
    pub namespace: String,
    pub name: String,
    pub value: String,
    pub value_type: String,
    pub default_value: Option<String>,
    /// "operator" when an operator row overrides the default, else "default".
    pub source: String,
    pub revision: i64,
}

/// One-slot delivery cell for the effective Atelier default-preferences list
/// (load + save-result reload). Mirrors the CKC delivery-cell shape.
pub type AtelierPreferencesCell = Arc<Mutex<Option<Result<Vec<AtelierPreferenceRow>, String>>>>;

/// One-slot delivery cell for a single reset-to-default preference mutation.
pub type AtelierPreferenceMutationCell = Arc<Mutex<Option<Result<AtelierPreferenceRow, String>>>>;

/// WP-CKC MT-042 (F1): the result of a sequential multi-key save. Because the save
/// PUTs one key at a time and stops on the first backend error, this carries the rows
/// that DID persist plus the exact key + detail that failed, so the UI can report which
/// key failed (not a bare "save failed") and re-sync from the DB.
#[derive(Debug, Clone, Default)]
pub struct AtelierPreferenceSaveOutcome {
    pub saved: Vec<AtelierPreferenceRow>,
    pub failed_key: Option<String>,
    pub error: Option<String>,
}

/// One-slot delivery cell for a multi-key save outcome.
pub type AtelierPreferenceSaveCell = Arc<Mutex<Option<AtelierPreferenceSaveOutcome>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierModelOperationLeaseRow {
    pub claim_id: String,
    pub thread_id: String,
    pub executor_kind: String,
    pub actor_id: String,
    pub session_id: String,
    pub claim_mode: String,
    pub stored_state: String,
    pub effective_state: String,
    pub claimed_at_utc: String,
    pub ttl_seconds: i64,
    pub lease_expires_at_utc: String,
    pub released_at_utc: Option<String>,
    pub taken_over_at_utc: Option<String>,
    pub takeover_reason: Option<String>,
    pub prior_claim_id: Option<String>,
    pub linked_work_packet_id: String,
    pub linked_micro_task_id: String,
    pub lease_age_seconds: i64,
    pub lease_expired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierModelOperationStateRow {
    pub thread_id: String,
    pub leases: Vec<AtelierModelOperationLeaseRow>,
    pub required_headers_for_mutation: Vec<String>,
    pub recovery_hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtelierModelOperationActionReceiptRow {
    pub receipt_id: String,
    pub action_id: String,
    pub params_sha256: String,
    pub actor_kind: String,
    pub actor_id: String,
    pub session_id: String,
    pub thread_id: String,
    pub lease_claim_id: String,
    pub started_at_utc: String,
    pub completed_at_utc: String,
    pub status: String,
    pub target_refs: Vec<String>,
    pub evidence_refs: Vec<String>,
    pub result_refs: Vec<String>,
    pub error_class: Option<String>,
    pub recovery_hint: Option<String>,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtelierModelOperationResult {
    Lease(AtelierModelOperationLeaseRow),
    Leases(Vec<AtelierModelOperationLeaseRow>),
    State(AtelierModelOperationStateRow),
    ActionReceipt(AtelierModelOperationActionReceiptRow),
}

pub type AtelierModelOperationCell =
    Arc<Mutex<Option<(u64, Result<AtelierModelOperationResult, String>)>>>;

fn parse_atelier_lane_count(value: &serde_json::Value, field: &str) -> Result<usize, AppError> {
    value
        .get(field)
        .and_then(|x| x.as_u64())
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| AppError::Parse(format!("missing intake lane_counts.{field}")))
}

fn parse_atelier_lane_counts(value: &serde_json::Value) -> Result<AtelierLaneCounts, AppError> {
    let counts = value
        .get("lane_counts")
        .ok_or_else(|| AppError::Parse("missing intake items lane_counts".to_owned()))?;
    let counts = AtelierLaneCounts {
        pending: parse_atelier_lane_count(counts, "pending")?,
        accepted: parse_atelier_lane_count(counts, "accepted")?,
        rejected: parse_atelier_lane_count(counts, "rejected")?,
        deferred: parse_atelier_lane_count(counts, "deferred")?,
        skipped: parse_atelier_lane_count(counts, "skipped")?,
        failed: parse_atelier_lane_count(counts, "failed")?,
    };
    counts.total().ok_or_else(|| {
        AppError::Parse("intake lane_counts total exceeds usize".to_owned())
    })?;
    Ok(counts)
}

fn parse_atelier_batch_items_projection(
    v: &serde_json::Value,
) -> Result<AtelierBatchItemsProjection, AppError> {
    let lane_counts = parse_atelier_lane_counts(v)?;
    let items = parse_atelier_items(v.clone())?;
    Ok(AtelierBatchItemsProjection { lane_counts, items })
}

fn parse_atelier_intake_item_row(row: &serde_json::Value) -> Option<AtelierItemRow> {
    let item_id = row.get("item_id").and_then(|x| x.as_str())?.to_owned();
    if item_id.is_empty() {
        return None;
    }
    let loom_block_id = match row.get("loom_block_id") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(id)) if !id.trim().is_empty() => Some(id.clone()),
        Some(_) => return None,
    };
    Some(AtelierItemRow {
        loom_block_id,
        item_id,
        file_name: row
            .get("file_name")
            .and_then(|x| x.as_str())
            .unwrap_or("(unnamed item)")
            .to_owned(),
        source_path: row
            .get("source_path")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
        lane: row
            .get("lane")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
    })
}

fn parse_atelier_intake_classification_row(
    value: &serde_json::Value,
) -> Option<AtelierIntakeClassificationRow> {
    let item = parse_atelier_intake_item_row(value.get("item")?)?;
    if !matches!(
        item.lane.as_str(),
        "pending" | "accepted" | "rejected" | "deferred" | "skipped" | "failed"
    ) {
        return None;
    }
    let collection_inserted = value.get("collection_inserted")?.as_bool()?;
    let requested_by = value.get("requested_by")?.as_str()?.trim();
    if requested_by.is_empty() {
        return None;
    }
    let asset_id = value
        .get("asset_id")
        .and_then(|x| x.as_str())
        .map(ToOwned::to_owned);
    let media_ref = value
        .get("media_ref")
        .and_then(|x| x.as_str())
        .map(ToOwned::to_owned);
    let collection_id = value
        .get("collection_id")
        .and_then(|x| x.as_str())
        .map(ToOwned::to_owned);
    let collection_ref = value
        .get("collection_ref")
        .and_then(|x| x.as_str())
        .map(ToOwned::to_owned);
    if item.lane == "accepted" && (asset_id.is_none() || media_ref.is_none()) {
        return None;
    }
    if collection_inserted && (collection_id.is_none() || collection_ref.is_none()) {
        return None;
    }
    Some(AtelierIntakeClassificationRow {
        item,
        asset_id,
        media_ref,
        collection_id,
        collection_ref,
        collection_inserted,
        requested_by: requested_by.to_owned(),
    })
}

fn parse_atelier_intake_batch_classification_outcome(
    request_id: String,
    expected_batch_id: &str,
    expected_requested_by: &str,
    value: &serde_json::Value,
) -> Result<AtelierIntakeClassificationOutcome, AppError> {
    let batch_id = value
        .get("batch_id")
        .and_then(|x| x.as_str())
        .ok_or_else(|| AppError::Parse("missing intake batch apply batch_id".to_owned()))?;
    if batch_id != expected_batch_id {
        return Err(AppError::Parse(format!(
            "intake batch apply response batch_id mismatch: expected {expected_batch_id}, got {batch_id}"
        )));
    }
    let total_item_count = value
        .get("total_item_count")
        .and_then(|x| x.as_u64())
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| AppError::Parse("missing intake batch apply total_item_count".to_owned()))?;
    let requested_by = value
        .get("requested_by")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .ok_or_else(|| AppError::Parse("missing intake batch apply requested_by".to_owned()))?;
    if requested_by != expected_requested_by {
        return Err(AppError::Parse(format!(
            "intake batch apply requested_by mismatch: expected {expected_requested_by}, got {requested_by}"
        )));
    }
    let applied_count = value
        .get("applied_count")
        .and_then(|x| x.as_u64())
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| AppError::Parse("missing intake batch apply applied_count".to_owned()))?;
    let applied_values = value
        .get("applied")
        .and_then(|x| x.as_array())
        .ok_or_else(|| AppError::Parse("missing intake batch apply rows".to_owned()))?;
    let mut applied = Vec::with_capacity(applied_values.len());
    for row in applied_values {
        let parsed = parse_atelier_intake_classification_row(row)
            .ok_or_else(|| AppError::Parse("invalid intake batch classification row".to_owned()))?;
        if parsed.requested_by != requested_by {
            return Err(AppError::Parse(
                "intake batch apply row requested_by mismatch".to_owned(),
            ));
        }
        applied.push(parsed);
    }
    let failed = match value.get("failed") {
        Some(serde_json::Value::Null) | None => None,
        Some(raw) => {
            let item_id = raw
                .get("item_id")
                .and_then(|x| x.as_str())
                .filter(|x| !x.trim().is_empty())
                .ok_or_else(|| AppError::Parse("missing intake batch failed item_id".to_owned()))?
                .to_owned();
            let index = raw
                .get("index")
                .and_then(|x| x.as_u64())
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| AppError::Parse("missing intake batch failed index".to_owned()))?;
            let error = raw
                .get("error")
                .and_then(|x| x.as_str())
                .filter(|x| !x.trim().is_empty())
                .ok_or_else(|| AppError::Parse("missing intake batch failed error".to_owned()))?
                .to_owned();
            Some(AtelierIntakeClassificationFailure {
                item_id,
                index,
                error,
            })
        }
    };
    if applied.len() > applied_count {
        return Err(AppError::Parse(format!(
            "intake batch apply preview exceeds applied_count: preview={} applied_count={applied_count}",
            applied.len()
        )));
    }
    if applied_count > total_item_count {
        return Err(AppError::Parse(format!(
            "intake batch apply count mismatch: applied_count={applied_count} total={total_item_count}"
        )));
    }
    if failed.is_none() && applied_count != total_item_count {
        return Err(AppError::Parse(format!(
            "intake batch apply count mismatch: applied_count={applied_count} total={total_item_count}"
        )));
    }
    Ok(AtelierIntakeClassificationOutcome {
        request_id,
        batch_id: Some(batch_id.to_owned()),
        total_item_count: Some(total_item_count),
        applied_count,
        requested_by: requested_by.to_owned(),
        applied,
        failed,
    })
}

fn actor_post_error_detail(text: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return text.to_owned();
    };
    let Some(error) = value.get("error").and_then(|error| error.as_str()) else {
        return text.to_owned();
    };
    if error == "stale_sheet_version"
        || error == "stale_character_document_version"
        || error == "stale_moodboard_document_version"
    {
        let mut detail = vec![error.to_owned()];
        let keys: &[&str] = match error {
            "stale_sheet_version" => &[
                "character_ref",
                "expected_parent_version_id",
                "expected_parent_sheet_version_ref",
                "current_head_version_id",
                "current_head_sheet_version_ref",
            ],
            "stale_character_document_version" => &[
                "document_ref",
                "expected_parent_version_id",
                "expected_parent_document_version_ref",
                "current_head_version_id",
                "current_head_document_version_ref",
            ],
            "stale_moodboard_document_version" => &[
                "document_ref",
                "expected_document_version_id",
                "expected_document_version_ref",
                "current_head_version_id",
                "current_head_document_version_ref",
            ],
            _ => &[],
        };
        for key in keys {
            if let Some(raw) = value.get(key) {
                if raw.is_null() {
                    continue;
                }
                let rendered = raw
                    .as_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| raw.to_string());
                detail.push(format!("{key}={rendered}"));
            }
        }
        return detail.join("; ");
    }
    error.to_owned()
}

async fn post_json_with_actor(
    client: &reqwest::Client,
    account: AccountContext,
    spec: &ActorRequestSpec,
) -> Result<serde_json::Value, AppError> {
    let body = spec
        .body
        .as_ref()
        .ok_or_else(|| AppError::Parse("actor POST request missing JSON body".to_owned()))?;
    let request = client
        .post(&spec.url)
        .timeout(Duration::from_secs(5))
        .json(body);
    let (context, request) = with_actor_headers(request, account, spec)?;
    let resp = send_canvas_request(client, Some(context.clone()), request).await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !context.is_active() {
            return Err(AppError::Http("Account session is no longer active".to_owned()));
        }
        let detail = actor_post_error_detail(&text);
        return Err(AppError::Http(format!(
            "POST non-success status {status}: {detail}"
        )));
    }
    canvas_response_json(&context, resp).await
}

/// WP-CKC MT-042 / MT-034: send an actor-attributed JSON request whose HTTP verb is taken
/// from `spec.method` (PUT, PATCH, or POST). Mirrors [`post_json_with_actor`] but honors the
/// method so preference writes and CKC album link edits/reorders share one worker path.
/// Fail-closed: a non-success status is a typed error carrying the backend detail.
async fn send_json_with_actor(
    client: &reqwest::Client,
    account: AccountContext,
    spec: &ActorRequestSpec,
) -> Result<serde_json::Value, AppError> {
    let body = spec
        .body
        .as_ref()
        .ok_or_else(|| AppError::Parse("actor request missing JSON body".to_owned()))?;
    let builder = match spec.method {
        HttpMethod::Put => client.put(&spec.url),
        HttpMethod::Patch => client.patch(&spec.url),
        HttpMethod::Post => client.post(&spec.url),
        _ => {
            return Err(AppError::Parse(
                "send_json_with_actor only supports PUT/PATCH/POST".to_owned(),
            ));
        }
    };
    let request = builder.timeout(Duration::from_secs(5)).json(body);
    let (context, request) = with_actor_headers(request, account, spec)?;
    let resp = send_canvas_request(client, Some(context.clone()), request).await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !context.is_active() {
            return Err(AppError::Http("Account session is no longer active".to_owned()));
        }
        let detail = actor_post_error_detail(&text);
        return Err(AppError::Http(format!(
            "{} non-success status {status}: {detail}",
            match spec.method {
                HttpMethod::Put => "PUT",
                HttpMethod::Patch => "PATCH",
                _ => "POST",
            }
        )));
    }
    canvas_response_json(&context, resp).await
}

async fn delete_json_with_actor(
    client: &reqwest::Client,
    account: AccountContext,
    spec: &ActorRequestSpec,
) -> Result<serde_json::Value, AppError> {
    let request = client.delete(&spec.url).timeout(Duration::from_secs(5));
    let (context, request) = with_actor_headers(request, account, spec)?;
    let resp = send_canvas_request(client, Some(context.clone()), request).await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !context.is_active() {
            return Err(AppError::Http("Account session is no longer active".to_owned()));
        }
        let detail = actor_post_error_detail(&text);
        return Err(AppError::Http(format!(
            "DELETE non-success status {status}: {detail}"
        )));
    }
    canvas_response_json(&context, resp).await
}

async fn load_atelier_ckc(
    client: &reqwest::Client,
    account: AccountContext,
    characters_url: &str,
    base_url: &str,
) -> Result<AtelierCkcData, AppError> {
    let characters = fetch_atelier_characters(client, account.clone(), characters_url).await?;
    let mut rows = Vec::with_capacity(characters.len());
    for character in characters {
        let sheet_url = format!(
            "{}/atelier/characters/{}/sheet-versions",
            base_url, character.internal_id
        );
        let latest_sheet = fetch_atelier_sheet_versions(client, account.clone(), &sheet_url)
            .await?
            .into_iter()
            .max_by_key(|row| row.seq);
        let sheet_artifact_links = if let Some(sheet) = latest_sheet.as_ref() {
            let links_url = format!(
                "{}/atelier/sheet-versions/{}/artifact-links",
                base_url, sheet.version_id
            );
            fetch_atelier_sheet_artifact_links(client, account.clone(), &links_url).await?
        } else {
            Vec::new()
        };
        let albums_url = format!(
            "{}/atelier/characters/{}/media-albums",
            base_url, character.internal_id
        );
        let media_album_page = fetch_atelier_media_albums(client, account.clone(), &albums_url).await?;
        let story_url = format!(
            "{}/atelier/characters/{}/documents",
            base_url, character.internal_id
        );
        let story_query = vec![("doc_type".to_owned(), "story".to_owned())];
        let mut story_documents =
            fetch_atelier_character_documents(client, account.clone(), &story_url, &story_query).await?;
        for document in &mut story_documents {
            let cards_url = format!(
                "{}/atelier/character-documents/{}/story-cards",
                base_url, document.document_id
            );
            document.story_cards = fetch_atelier_story_cards(client, account.clone(), &cards_url).await?;
            let beats_url = format!(
                "{}/atelier/character-documents/{}/story-beats",
                base_url, document.document_id
            );
            document.story_beats = fetch_atelier_story_beats(client, account.clone(), &beats_url).await?;
        }
        let moodboard_url = format!(
            "{}/atelier/characters/{}/documents",
            base_url, character.internal_id
        );
        let moodboard_query = vec![("doc_type".to_owned(), "moodboard".to_owned())];
        let moodboard_documents =
            fetch_atelier_character_documents(client, account.clone(), &moodboard_url, &moodboard_query).await?;
        let mut moodboard_snapshots = Vec::new();
        for document in &moodboard_documents {
            let snapshot_url = format!(
                "{}/atelier/character-documents/{}/moodboard/latest",
                base_url, document.document_id
            );
            match fetch_atelier_moodboard_snapshot(client, account.clone(), &snapshot_url).await? {
                Some(snapshot) => moodboard_snapshots.push(snapshot),
                None => {}
            }
        }
        rows.push(AtelierCkcCharacterSheetRow {
            character,
            latest_sheet,
            sheet_artifact_links,
            media_album_offset: media_album_page.offset,
            media_album_limit: media_album_page.limit,
            media_album_member_limit: media_album_page.member_limit,
            media_album_count: media_album_page.album_count,
            media_albums_next_offset: media_album_page.albums_next_offset,
            media_albums: media_album_page.albums,
            story_documents,
            moodboard_documents,
            moodboard_snapshots,
        });
    }
    Ok(AtelierCkcData { characters: rows })
}

fn parse_atelier_selected_character(
    requested_id: &str,
    value: &serde_json::Value,
) -> Result<AtelierCharacterRow, AppError> {
    let invalid = || AppError::Parse("Invalid selected CastKit character identity".to_owned());
    let requested = uuid::Uuid::parse_str(requested_id).map_err(|_| invalid())?;
    if requested.is_nil() { return Err(invalid()); }
    let character = parse_atelier_character_row(value).ok_or_else(invalid)?;
    if uuid::Uuid::parse_str(&character.internal_id).ok() != Some(requested)
        || character.character_ref != format!("atelier://character/{requested}")
        || ["public_id", "display_name", "character_ref"].iter().any(|key|
            value.get(*key).and_then(|field| field.as_str()).is_none_or(|field| field.trim().is_empty()))
    {
        return Err(invalid());
    }
    Ok(character)
}

fn parse_atelier_selected_sheet_head(
    character: AtelierCharacterRow,
    value: &serde_json::Value,
) -> Result<AtelierCkcSelectedHeadRow, AppError> {
    let invalid = || AppError::Parse("Invalid selected CastKit sheet history".to_owned());
    let rows = value.as_array().ok_or_else(invalid)?;
    let target = uuid::Uuid::parse_str(&character.internal_id).map_err(|_| invalid())?;
    let mut versions = std::collections::HashSet::new();
    let mut sequences = std::collections::HashSet::new();
    let mut latest: Option<AtelierSheetVersionRow> = None;
    for value in rows {
        let row = parse_atelier_sheet_version_row(value).ok_or_else(invalid)?;
        let version_id = uuid::Uuid::parse_str(&row.version_id).map_err(|_| invalid())?;
        let seq = value.get("seq").and_then(|field| field.as_i64()).ok_or_else(invalid)?;
        if version_id.is_nil()
            || uuid::Uuid::parse_str(&row.character_internal_id).ok() != Some(target)
            || seq <= 0 || !versions.insert(version_id) || !sequences.insert(seq)
            || value.get("raw_text").and_then(|field| field.as_str()).is_none()
            || value.get("author").and_then(|field| field.as_str()).is_none_or(|field| field.trim().is_empty())
            || row.character_ref != character.character_ref
            || row.sheet_version_ref != format!("atelier://sheet/{target}/{version_id}")
        {
            return Err(invalid());
        }
        for key in ["parent_version_id", "tool"] {
            match value.get(key) {
                Some(serde_json::Value::Null) => {}
                Some(serde_json::Value::String(text)) => {
                    if key == "parent_version_id" && uuid::Uuid::parse_str(text).map_or(true, |id| id.is_nil()) {
                        return Err(invalid());
                    }
                }
                _ => return Err(invalid()),
            }
        }
        if latest.as_ref().is_none_or(|head| row.seq > head.seq) { latest = Some(row); }
    }
    Ok(AtelierCkcSelectedHeadRow { character, latest_sheet: latest })
}

async fn fetch_atelier_characters(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<AtelierCharacterRow>, AppError> {
    let value = get_json(client, account.clone(), url, &[]).await?;
    let arr = value.as_array().cloned().unwrap_or_default();
    Ok(arr.iter().filter_map(parse_atelier_character_row).collect())
}

async fn fetch_atelier_sheet_versions(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<AtelierSheetVersionRow>, AppError> {
    let value = get_json(client, account.clone(), url, &[]).await?;
    let arr = value.as_array().cloned().unwrap_or_default();
    Ok(arr
        .iter()
        .filter_map(parse_atelier_sheet_version_row)
        .collect())
}

async fn fetch_atelier_media_albums(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<AtelierCkcMediaAlbumListPageRow, AppError> {
    let query = vec![
        ("offset".to_owned(), "0".to_owned()),
        ("limit".to_owned(), CKC_ALBUM_LIST_PAGE_LIMIT.to_string()),
        (
            "member_limit".to_owned(),
            CKC_ALBUM_MEMBER_PREVIEW_LIMIT.to_string(),
        ),
    ];
    let value = get_json(client, account.clone(), url, &query).await?;
    parse_atelier_media_album_list_page(&value)
}

fn parse_atelier_media_album_list_page(
    value: &serde_json::Value,
) -> Result<AtelierCkcMediaAlbumListPageRow, AppError> {
    let page_offset = value.get("offset").and_then(|x| x.as_i64()).unwrap_or(0);
    let page_limit = value
        .get("limit")
        .and_then(|x| x.as_i64())
        .unwrap_or(CKC_ALBUM_LIST_PAGE_LIMIT);
    let page_member_limit = value
        .get("member_limit")
        .and_then(|x| x.as_i64())
        .unwrap_or(CKC_ALBUM_MEMBER_PREVIEW_LIMIT);
    let albums_next_offset = value.get("albums_next_offset").and_then(|x| x.as_i64());
    let arr = value
        .get("albums")
        .and_then(|albums| albums.as_array())
        .cloned()
        .or_else(|| value.as_array().cloned())
        .unwrap_or_default();
    let albums = arr
        .iter()
        .filter_map(parse_atelier_media_album_row)
        .collect::<Vec<_>>();
    let album_count = value
        .get("album_count")
        .and_then(|x| x.as_u64())
        .map(|count| count as usize)
        .unwrap_or(albums.len());
    Ok(AtelierCkcMediaAlbumListPageRow {
        offset: page_offset,
        limit: page_limit,
        member_limit: page_member_limit,
        album_count,
        albums_next_offset,
        albums,
    })
}

async fn fetch_atelier_sheet_artifact_links(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<AtelierCkcSheetArtifactLinkRow>, AppError> {
    let value = get_json(client, account.clone(), url, &[]).await?;
    parse_atelier_sheet_artifact_link_rows(&value)
}

fn parse_atelier_sheet_artifact_link_rows(
    value: &serde_json::Value,
) -> Result<Vec<AtelierCkcSheetArtifactLinkRow>, AppError> {
    let arr = value.as_array().ok_or_else(|| {
        AppError::Parse("CastKit sheet artifact links response was not an array".to_owned())
    })?;
    arr.iter()
        .enumerate()
        .map(|(idx, row)| {
            parse_atelier_sheet_artifact_link_row(row).ok_or_else(|| {
                AppError::Parse(format!(
                    "malformed CastKit sheet artifact link row at index {idx}"
                ))
            })
        })
        .collect()
}

async fn fetch_atelier_character_documents(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
    query: &[(String, String)],
) -> Result<Vec<AtelierCkcCharacterDocumentRow>, AppError> {
    let value = get_json(client, account.clone(), url, query).await?;
    let arr = value.as_array().ok_or_else(|| {
        AppError::Parse("CastKit character documents response was not an array".to_owned())
    })?;
    arr.iter()
        .enumerate()
        .map(|(idx, row)| {
            parse_atelier_ckc_document_row(row).ok_or_else(|| {
                AppError::Parse(format!(
                    "malformed CastKit character document row at index {idx}"
                ))
            })
        })
        .collect()
}

async fn fetch_atelier_story_cards(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<AtelierCkcStoryCardRow>, AppError> {
    let value = get_json(client, account.clone(), url, &[]).await?;
    let arr = value.as_array().ok_or_else(|| {
        AppError::Parse("CastKit story cards response was not an array".to_owned())
    })?;
    arr.iter()
        .enumerate()
        .map(|(idx, row)| {
            parse_atelier_ckc_story_card_row(row).ok_or_else(|| {
                AppError::Parse(format!("malformed CastKit story-card row at index {idx}"))
            })
        })
        .collect()
}

async fn fetch_atelier_story_beats(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Vec<AtelierCkcStoryBeatRow>, AppError> {
    let value = get_json(client, account.clone(), url, &[]).await?;
    let arr = value.as_array().ok_or_else(|| {
        AppError::Parse("CastKit story beats response was not an array".to_owned())
    })?;
    arr.iter()
        .enumerate()
        .map(|(idx, row)| {
            parse_atelier_ckc_story_beat_row(row).ok_or_else(|| {
                AppError::Parse(format!("malformed CastKit story-beat row at index {idx}"))
            })
        })
        .collect()
}

async fn fetch_atelier_moodboard_snapshot(
    client: &reqwest::Client,
    account: AccountContext,
    url: &str,
) -> Result<Option<AtelierCkcMoodboardSnapshotRow>, AppError> {
    let context = account.ok_or_else(|| AppError::Http("Account login required".to_owned()))?;
    let resp = send_canvas_request(
        client,
        Some(context.clone()),
        client.get(url).timeout(Duration::from_secs(5)),
    ).await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !context.is_active() {
        return Err(AppError::Http("Account session is no longer active".to_owned()));
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        let value = serde_json::from_str::<serde_json::Value>(&text).ok();
        let expected_not_found = value
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(|value| value.as_str())
            == Some("not_found");
        if expected_not_found {
            return Ok(None);
        }
        return Err(AppError::Http(format!(
            "GET latest CastKit moodboard snapshot unexpected 404 body: {text}"
        )));
    }
    if !status.is_success() {
        return Err(AppError::Http(format!(
            "GET latest CastKit moodboard snapshot non-success status {status}: {text}"
        )));
    }
    let value = serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|e| AppError::Parse(e.to_string()))?;
    parse_atelier_ckc_moodboard_snapshot_row(&value)
        .map(Some)
        .ok_or_else(|| {
            AppError::Parse(
                "malformed CastKit moodboard snapshot row in latest response".to_owned(),
            )
        })
}

fn json_string(row: &serde_json::Value, field: &str) -> Option<String> {
    row.get(field)
        .and_then(|x| x.as_str())
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn json_string_field(row: &serde_json::Value, field: &str) -> Option<String> {
    row.get(field)
        .and_then(|x| x.as_str())
        .map(ToOwned::to_owned)
}

fn json_required_nonempty_string(row: &serde_json::Value, field: &str) -> Option<String> {
    json_string_field(row, field).filter(|value| !value.is_empty())
}

fn json_required_i64(row: &serde_json::Value, field: &str) -> Option<i64> {
    row.get(field).and_then(|x| x.as_i64())
}

fn json_string_vec(row: &serde_json::Value, field: &str) -> Vec<String> {
    row.get(field)
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn json_required_string_vec(row: &serde_json::Value, field: &str) -> Option<Vec<String>> {
    row.get(field).and_then(|x| x.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
}

fn parse_atelier_character_row(row: &serde_json::Value) -> Option<AtelierCharacterRow> {
    let internal_id = row.get("internal_id").and_then(|x| x.as_str())?.to_owned();
    if internal_id.is_empty() {
        return None;
    }
    Some(AtelierCharacterRow {
        internal_id,
        public_id: row
            .get("public_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
        display_name: row
            .get("display_name")
            .and_then(|x| x.as_str())
            .unwrap_or("(unnamed character)")
            .to_owned(),
        character_ref: row
            .get("character_ref")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
    })
}

fn parse_atelier_sheet_version_row(row: &serde_json::Value) -> Option<AtelierSheetVersionRow> {
    let version_id = row.get("version_id").and_then(|x| x.as_str())?.to_owned();
    let character_internal_id = row
        .get("character_internal_id")
        .and_then(|x| x.as_str())?
        .to_owned();
    if version_id.is_empty() || character_internal_id.is_empty() {
        return None;
    }
    Some(AtelierSheetVersionRow {
        version_id,
        character_internal_id,
        parent_version_id: row
            .get("parent_version_id")
            .and_then(|x| x.as_str())
            .map(ToOwned::to_owned),
        seq: row.get("seq").and_then(|x| x.as_i64()).unwrap_or(0),
        raw_text: row
            .get("raw_text")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
        author: row
            .get("author")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
        tool: row
            .get("tool")
            .and_then(|x| x.as_str())
            .map(ToOwned::to_owned),
        character_ref: row
            .get("character_ref")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
        sheet_version_ref: row
            .get("sheet_version_ref")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
    })
}

fn parse_atelier_ckc_document_version_row(
    row: &serde_json::Value,
) -> Option<AtelierCkcDocumentVersionRow> {
    let version_id = json_required_nonempty_string(row, "version_id")?;
    let document_id = json_required_nonempty_string(row, "document_id")?;
    Some(AtelierCkcDocumentVersionRow {
        version_id,
        document_id: document_id.clone(),
        document_ref: json_required_nonempty_string(row, "document_ref")?,
        version_seq: json_required_i64(row, "version_seq")?,
        title: json_string_field(row, "title")?,
        body_raw_text: json_string_field(row, "body_raw_text")?,
        tags: json_required_string_vec(row, "tags")?,
        author: json_string_field(row, "author")?,
    })
}

fn parse_atelier_ckc_document_row(
    row: &serde_json::Value,
) -> Option<AtelierCkcCharacterDocumentRow> {
    let document_id = json_required_nonempty_string(row, "document_id")?;
    Some(AtelierCkcCharacterDocumentRow {
        document_id: document_id.clone(),
        document_ref: json_required_nonempty_string(row, "document_ref")?,
        character_internal_id: json_required_nonempty_string(row, "character_internal_id")?,
        character_ref: json_required_nonempty_string(row, "character_ref")?,
        doc_type: json_required_nonempty_string(row, "doc_type")?,
        title: json_string_field(row, "title")?,
        tags: json_required_string_vec(row, "tags")?,
        current_version_id: json_required_nonempty_string(row, "current_version_id")?,
        current_version_seq: json_required_i64(row, "current_version_seq")?,
        // WP-CKC MT-065 TARGET-ROUTER DEVIATION. `CharacterDocumentResponse.current_version` is
        // `Option<CharacterDocumentVersionResponse>` (`api/atelier_ckc_sheets.rs`
        // `character_document_response` -> `latest_character_document_version(..)` may be `None`), so a
        // document whose versions have not materialised serialises `"current_version": null`. The
        // reference parser made it mandatory with `?`, which discarded the WHOLE row and, through
        // `fetch_atelier_character_documents`, failed the entire document list on one version-less doc.
        // A missing latest version is a legitimate state, so it stays `None` here.
        current_version: row
            .get("current_version")
            .and_then(parse_atelier_ckc_document_version_row),
        story_cards: Vec::new(),
        story_beats: Vec::new(),
    })
}

fn parse_atelier_ckc_story_card_row(row: &serde_json::Value) -> Option<AtelierCkcStoryCardRow> {
    let card_id = json_required_nonempty_string(row, "card_id")?;
    let story_document_id = json_required_nonempty_string(row, "story_document_id")?;
    Some(AtelierCkcStoryCardRow {
        card_id: card_id.clone(),
        card_ref: json_required_nonempty_string(row, "card_ref")?,
        story_document_id: story_document_id.clone(),
        story_document_ref: json_required_nonempty_string(row, "story_document_ref")?,
        seq: json_required_i64(row, "seq")?,
        title: json_string_field(row, "title")?,
        body_raw_text: json_string_field(row, "body_raw_text")?,
        tags: json_required_string_vec(row, "tags")?,
    })
}

fn parse_atelier_ckc_story_beat_row(row: &serde_json::Value) -> Option<AtelierCkcStoryBeatRow> {
    let beat_id = json_required_nonempty_string(row, "beat_id")?;
    let story_document_id = json_required_nonempty_string(row, "story_document_id")?;
    Some(AtelierCkcStoryBeatRow {
        beat_id: beat_id.clone(),
        beat_ref: json_required_nonempty_string(row, "beat_ref")?,
        story_document_id: story_document_id.clone(),
        story_document_ref: json_required_nonempty_string(row, "story_document_ref")?,
        card_id: json_string(row, "card_id"),
        card_ref: json_string(row, "card_ref"),
        seq: json_required_i64(row, "seq")?,
        beat_text: json_string_field(row, "beat_text")?,
    })
}

fn parse_atelier_ckc_moodboard_snapshot_row(
    row: &serde_json::Value,
) -> Option<AtelierCkcMoodboardSnapshotRow> {
    let snapshot_id = json_required_nonempty_string(row, "snapshot_id")?;
    let document_id = json_required_nonempty_string(row, "document_id")?;
    let moodboard_json = row.get("moodboard_json")?.clone();
    if !moodboard_json.is_object() {
        return None;
    }
    let moodboard_name = row
        .get("moodboard")
        .and_then(|value| value.get("name"))
        .and_then(|value| value.as_str())
        .or_else(|| moodboard_json.get("name").and_then(|value| value.as_str()))
        .map(ToOwned::to_owned)?;
    Some(AtelierCkcMoodboardSnapshotRow {
        snapshot_id: snapshot_id.clone(),
        moodboard_ref: json_required_nonempty_string(row, "moodboard_ref")?,
        document_id: document_id.clone(),
        document_ref: json_required_nonempty_string(row, "document_ref")?,
        document_version_id: json_required_nonempty_string(row, "document_version_id")?,
        schema_id: json_required_nonempty_string(row, "schema_id")?,
        schema_version: json_required_i64(row, "schema_version")?,
        raw_json_text: json_string_field(row, "raw_json_text")?,
        moodboard_name,
        moodboard_json,
        content_sha256: json_required_nonempty_string(row, "content_sha256")?,
        author: json_string_field(row, "author")?,
    })
}

fn parse_atelier_media_album_row(row: &serde_json::Value) -> Option<AtelierCkcMediaAlbumRow> {
    let collection_id = json_string(row, "collection_id")?;
    if collection_id.is_empty() {
        return None;
    }
    let members = row
        .get("members")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(parse_atelier_media_member_row)
                .collect()
        })
        .unwrap_or_default();
    Some(AtelierCkcMediaAlbumRow {
        collection_id: collection_id.clone(),
        collection_ref: json_string(row, "collection_ref")
            .unwrap_or_else(|| format!("atelier://collection/{collection_id}")),
        name: row
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("(unnamed album)")
            .to_owned(),
        description: json_string(row, "notes"),
        character_internal_id: json_string(row, "character_internal_id").unwrap_or_default(),
        character_ref: json_string(row, "character_ref").unwrap_or_default(),
        sheet_version_id: json_string(row, "sheet_version_id"),
        sheet_version_ref: json_string(row, "sheet_version_ref"),
        tags: json_string_vec(row, "tags"),
        member_count: row
            .get("member_count")
            .and_then(|x| x.as_u64())
            .unwrap_or(0) as usize,
        members_next_offset: row.get("members_next_offset").and_then(|x| x.as_i64()),
        members,
        created_by: json_string(row, "created_by").unwrap_or_else(|| "unknown".to_owned()),
        updated_by: json_string(row, "updated_by").unwrap_or_else(|| "unknown".to_owned()),
    })
}

fn parse_atelier_media_album_items_row(
    row: &serde_json::Value,
) -> Option<AtelierCkcMediaAlbumItemsRow> {
    let collection_id = json_string(row, "collection_id")?;
    if collection_id.is_empty() {
        return None;
    }
    let members = row
        .get("members")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(parse_atelier_media_member_row)
                .collect()
        })
        .unwrap_or_default();
    Some(AtelierCkcMediaAlbumItemsRow {
        collection_id: collection_id.clone(),
        collection_ref: json_string(row, "collection_ref")
            .unwrap_or_else(|| format!("atelier://collection/{collection_id}")),
        mutation: json_string(row, "mutation"),
        concurrency_policy: json_string(row, "concurrency_policy"),
        actor_id: json_string(row, "actor_id"),
        removed_by: json_string(row, "removed_by"),
        unlink_receipt_id: json_string(row, "unlink_receipt_id"),
        unlinked_at_utc: json_string(row, "unlinked_at_utc"),
        asset_id: json_string(row, "asset_id"),
        media_ref: json_string(row, "media_ref"),
        requested: row.get("requested").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        inserted: row.get("inserted").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        removed: row.get("removed").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        updated: row.get("updated").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        reordered: row.get("reordered").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        offset: row.get("offset").and_then(|x| x.as_i64()).unwrap_or(0),
        limit: row
            .get("limit")
            .and_then(|x| x.as_i64())
            .unwrap_or(CKC_ALBUM_MEMBER_PAGE_LIMIT),
        member_count: row
            .get("member_count")
            .and_then(|x| x.as_u64())
            .unwrap_or(0) as usize,
        members_next_offset: row.get("members_next_offset").and_then(|x| x.as_i64()),
        members,
    })
}

fn parse_atelier_sheet_artifact_link_row(
    row: &serde_json::Value,
) -> Option<AtelierCkcSheetArtifactLinkRow> {
    let link_id = json_required_nonempty_string(row, "link_id")?;
    Some(AtelierCkcSheetArtifactLinkRow {
        link_id,
        character_internal_id: json_required_nonempty_string(row, "character_internal_id")?,
        character_ref: json_required_nonempty_string(row, "character_ref")?,
        sheet_version_id: json_required_nonempty_string(row, "sheet_version_id")?,
        sheet_version_ref: json_required_nonempty_string(row, "sheet_version_ref")?,
        typed_ref: json_required_nonempty_string(row, "typed_ref")?,
        artifact_kind: json_required_nonempty_string(row, "artifact_kind")?,
        artifact_ref: json_required_nonempty_string(row, "artifact_ref")?,
        manifest_ref: json_string(row, "manifest_ref"),
        source_ref: json_string(row, "source_ref"),
        label: json_string(row, "label"),
        reuse_role: json_string(row, "reuse_role"),
        linked_by: json_required_nonempty_string(row, "linked_by")?,
        metadata: row
            .get("metadata")
            .cloned()
            .filter(|value| value.is_object())
            .unwrap_or_else(|| serde_json::json!({})),
    })
}

fn parse_atelier_media_member_row(row: &serde_json::Value) -> Option<AtelierCkcMediaMemberRow> {
    let asset_id = json_string(row, "asset_id")?;
    if asset_id.is_empty() {
        return None;
    }
    let content_hash = json_string(row, "content_hash").unwrap_or_default();
    Some(AtelierCkcMediaMemberRow {
        asset_id: asset_id.clone(),
        media_ref: json_string(row, "media_ref")
            .unwrap_or_else(|| format!("atelier://media/{asset_id}")),
        file_name: json_string(row, "file_name")
            .or_else(|| {
                if content_hash.len() > 12 {
                    Some(format!("media {}", &content_hash[..12]))
                } else if content_hash.is_empty() {
                    None
                } else {
                    Some(format!("media {content_hash}"))
                }
            })
            .unwrap_or_else(|| "(unnamed media)".to_owned()),
        content_type: json_string(row, "content_type").unwrap_or_else(|| "image".to_owned()),
        sort_order: row.get("sort_order").and_then(|x| x.as_i64()).unwrap_or(0),
        source_path: json_string(row, "source_path"),
        source_url: json_string(row, "source_url"),
        source_path_ref: json_string(row, "source_path_ref"),
        source_url_ref: json_string(row, "source_url_ref"),
        link_source_path_ref: json_string(row, "link_source_path_ref"),
        link_source_url_ref: json_string(row, "link_source_url_ref"),
        link_source_path_ref_status: json_string(row, "link_source_path_ref_status")
            .unwrap_or_else(|| "unknown".to_owned()),
        link_source_url_ref_status: json_string(row, "link_source_url_ref_status")
            .unwrap_or_else(|| "unknown".to_owned()),
        asset_source_path_ref_status: json_string(row, "asset_source_path_ref_status")
            .unwrap_or_else(|| "unknown".to_owned()),
        asset_source_url_ref_status: json_string(row, "asset_source_url_ref_status")
            .unwrap_or_else(|| "unknown".to_owned()),
        source_path_ref_origin: json_string(row, "source_path_ref_origin")
            .unwrap_or_else(|| "unknown".to_owned()),
        source_url_ref_origin: json_string(row, "source_url_ref_origin")
            .unwrap_or_else(|| "unknown".to_owned()),
        linked_by: json_string(row, "linked_by").unwrap_or_else(|| "unknown".to_owned()),
        member_updated_by: json_string(row, "member_updated_by")
            .unwrap_or_else(|| "unknown".to_owned()),
        member_updated_at_utc: json_string(row, "member_updated_at_utc"),
        notes_updated_by: json_string(row, "notes_updated_by"),
        notes_updated_at_utc: json_string(row, "notes_updated_at_utc"),
        notes: json_string(row, "notes"),
        review_status: json_string(row, "review_status"),
        tags: json_string_vec(row, "tags"),
    })
}

fn parse_atelier_media_notes_tags_row(
    row: &serde_json::Value,
) -> Option<AtelierCkcMediaNotesTagsRow> {
    let asset_id = json_string(row, "asset_id")?;
    if asset_id.is_empty() {
        return None;
    }
    Some(AtelierCkcMediaNotesTagsRow {
        asset_id: asset_id.clone(),
        media_ref: json_string(row, "media_ref")
            .unwrap_or_else(|| format!("atelier://media/{asset_id}")),
        notes: json_string(row, "notes"),
        review_status: json_string(row, "review_status"),
        tags: json_string_vec(row, "tags"),
        source_path_ref: json_string(row, "source_path_ref"),
        source_url_ref: json_string(row, "source_url_ref"),
        updated_by: json_string(row, "updated_by"),
        updated_at_utc: json_string(row, "updated_at_utc"),
    })
}

fn parse_atelier_ckc_tag_note_row(row: &serde_json::Value) -> Option<AtelierCkcTagNoteRow> {
    let tag_text = json_string(row, "tag_text")?;
    if tag_text.is_empty() {
        return None;
    }
    Some(AtelierCkcTagNoteRow {
        tag_ref: json_string(row, "tag_ref").unwrap_or_default(),
        tag_text,
        scope_ref: json_string(row, "scope_ref"),
        note: json_string(row, "note").unwrap_or_default(),
    })
}

fn parse_atelier_ckc_search_result(row: &serde_json::Value) -> Option<AtelierCkcSearchResultRow> {
    let target_ref = json_string(row, "target_ref")?;
    if target_ref.is_empty() {
        return None;
    }
    let tag_notes = row
        .get("tag_notes")
        .and_then(|value| value.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(parse_atelier_ckc_tag_note_row)
                .collect()
        })
        .unwrap_or_default();
    Some(AtelierCkcSearchResultRow {
        target_kind: json_string(row, "target_kind").unwrap_or_else(|| "unknown".to_owned()),
        target_ref,
        title: json_string(row, "title").unwrap_or_else(|| "(untitled CastKit result)".to_owned()),
        snippet: json_string(row, "snippet").unwrap_or_default(),
        character_ref: json_string(row, "character_ref"),
        sheet_version_ref: json_string(row, "sheet_version_ref"),
        collection_ref: json_string(row, "collection_ref"),
        media_ref: json_string(row, "media_ref"),
        tag_ref: json_string(row, "tag_ref"),
        tags: json_string_vec(row, "tags"),
        tag_notes,
        match_modes: json_string_vec(row, "match_modes"),
        fuzzy_score: row
            .get("fuzzy_score")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0),
        vector_score: row
            .get("vector_score")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0),
    })
}

fn parse_atelier_ckc_search_response(row: &serde_json::Value) -> Option<AtelierCkcSearchResponse> {
    let results = row
        .get("results")
        .and_then(|value| value.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(parse_atelier_ckc_search_result)
                .collect::<Vec<_>>()
        })?;
    let mut modes = json_string_vec(row, "search_modes");
    if modes.is_empty() {
        modes = json_string_vec(row, "modes");
    }
    Some(AtelierCkcSearchResponse {
        query: json_string(row, "query").unwrap_or_default(),
        modes,
        semantic_available: row
            .get("semantic_available")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        vector_source: json_string(row, "vector_source"),
        result_count: row
            .get("result_count")
            .and_then(|value| value.as_u64())
            .unwrap_or(results.len() as u64) as usize,
        results,
    })
}

fn parse_atelier_sheet_template_row(row: &serde_json::Value) -> Option<AtelierSheetTemplateRow> {
    Some(AtelierSheetTemplateRow {
        template_id: json_string(row, "template_id")?,
        template_version: json_string(row, "template_version")?,
        file_name: json_string(row, "file_name")?,
        template_hash: json_string(row, "template_hash")?,
        field_count: row.get("field_count").and_then(|value| value.as_u64())? as usize,
        section_count: row.get("section_count").and_then(|value| value.as_u64())? as usize,
        raw_text: json_string(row, "raw_text")?,
    })
}

fn parse_atelier_model_operation_lease_row(
    row: &serde_json::Value,
) -> Option<AtelierModelOperationLeaseRow> {
    Some(AtelierModelOperationLeaseRow {
        claim_id: json_string(row, "claim_id")?,
        thread_id: json_string(row, "thread_id")?,
        executor_kind: json_string(row, "executor_kind")?,
        actor_id: json_string(row, "actor_id")?,
        session_id: json_string(row, "session_id")?,
        claim_mode: json_string(row, "claim_mode")?,
        stored_state: json_string(row, "stored_state")?,
        effective_state: json_string(row, "effective_state")?,
        claimed_at_utc: json_string(row, "claimed_at_utc")?,
        ttl_seconds: json_required_i64(row, "ttl_seconds")?,
        lease_expires_at_utc: json_string(row, "lease_expires_at_utc")?,
        released_at_utc: json_string_field(row, "released_at_utc"),
        taken_over_at_utc: json_string_field(row, "taken_over_at_utc"),
        takeover_reason: json_string_field(row, "takeover_reason"),
        prior_claim_id: json_string_field(row, "prior_claim_id"),
        linked_work_packet_id: json_string(row, "linked_work_packet_id")?,
        linked_micro_task_id: json_string(row, "linked_micro_task_id")?,
        lease_age_seconds: json_required_i64(row, "lease_age_seconds")?,
        lease_expired: row.get("lease_expired").and_then(|value| value.as_bool())?,
    })
}

fn parse_atelier_model_operation_state_row(
    row: &serde_json::Value,
) -> Option<AtelierModelOperationStateRow> {
    let leases = row
        .get("leases")
        .and_then(|value| value.as_array())?
        .iter()
        .filter_map(parse_atelier_model_operation_lease_row)
        .collect::<Vec<_>>();
    Some(AtelierModelOperationStateRow {
        thread_id: json_string(row, "thread_id")?,
        leases,
        required_headers_for_mutation: json_string_vec(row, "required_headers_for_mutation"),
        recovery_hint: json_string(row, "recovery_hint")?,
    })
}

fn parse_atelier_model_operation_action_receipt_row(
    row: &serde_json::Value,
) -> Option<AtelierModelOperationActionReceiptRow> {
    Some(AtelierModelOperationActionReceiptRow {
        receipt_id: json_string(row, "receipt_id")?,
        action_id: json_string(row, "action_id")?,
        params_sha256: json_string(row, "params_sha256")?,
        actor_kind: json_string(row, "actor_kind")?,
        actor_id: json_string(row, "actor_id")?,
        session_id: json_string(row, "session_id")?,
        thread_id: json_string(row, "thread_id")?,
        lease_claim_id: json_string(row, "lease_claim_id")?,
        started_at_utc: json_string(row, "started_at_utc")?,
        completed_at_utc: json_string(row, "completed_at_utc")?,
        status: json_string(row, "status")?,
        target_refs: json_string_vec(row, "target_refs"),
        evidence_refs: json_string_vec(row, "evidence_refs"),
        result_refs: json_string_vec(row, "result_refs"),
        error_class: json_string_field(row, "error_class"),
        recovery_hint: json_string_field(row, "recovery_hint"),
        created_at_utc: json_string(row, "created_at_utc")?,
    })
}

/// WP-CKC MT-042: parse one `EffectivePreference` JSON projection into an
/// [`AtelierPreferenceRow`]. `value` and `default_value` may be empty/absent, so
/// they use the empty-tolerant field readers.
fn parse_atelier_preference_row(row: &serde_json::Value) -> Option<AtelierPreferenceRow> {
    Some(AtelierPreferenceRow {
        key: json_string(row, "key")?,
        namespace: json_string(row, "namespace")?,
        name: json_string(row, "name")?,
        value: json_string_field(row, "value")?,
        value_type: json_string(row, "value_type")?,
        default_value: json_string_field(row, "default_value"),
        source: json_string(row, "source")?,
        revision: json_required_i64(row, "revision").unwrap_or(0),
    })
}

/// Parse a JSON array of `EffectivePreference` projections, skipping malformed rows.
fn parse_atelier_preference_rows(value: &serde_json::Value) -> Vec<AtelierPreferenceRow> {
    value
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(parse_atelier_preference_row)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_prompt_feedback_failure_tags(row: &serde_json::Value) -> Vec<String> {
    let direct = json_string_vec(row, "failure_tags");
    if !direct.is_empty() {
        return direct;
    }
    row.get("hardcore_fields")
        .and_then(|fields| fields.get("failure_tags"))
        .and_then(|value| value.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_atelier_prompt_feedback_case_row(
    row: &serde_json::Value,
) -> Option<AtelierPromptFeedbackCaseRow> {
    Some(AtelierPromptFeedbackCaseRow {
        case_id: json_required_nonempty_string(row, "case_id")?,
        project_id: json_required_nonempty_string(row, "project_id")?,
        source_system: json_required_nonempty_string(row, "source_system")?,
        adapter_id: json_required_nonempty_string(row, "adapter_id")?,
        source_iteration_id: json_string(row, "source_iteration_id"),
        source_case_id: json_required_nonempty_string(row, "source_case_id")?,
        segment: json_required_nonempty_string(row, "segment")?,
        cell: json_required_nonempty_string(row, "cell")?,
        render_stack: json_required_nonempty_string(row, "render_stack")?,
        identity_judgement_allowed: row
            .get("identity_judgement_allowed")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        prompt_quality_review_allowed: row
            .get("prompt_quality_review_allowed")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        positive_prompt: json_string_field(row, "positive_prompt")?,
        negative_prompt: json_string_field(row, "negative_prompt")?,
        failure_tags: parse_prompt_feedback_failure_tags(row),
        imported_by: json_string_field(row, "imported_by").unwrap_or_default(),
        created_at_utc: json_string_field(row, "created_at_utc").unwrap_or_default(),
    })
}

fn parse_atelier_prompt_feedback_case_rows(
    value: &serde_json::Value,
) -> Result<Vec<AtelierPromptFeedbackCaseRow>, AppError> {
    let rows = value.as_array().ok_or_else(|| {
        AppError::Parse("prompt-feedback cases response was not an array".to_owned())
    })?;
    rows.iter()
        .enumerate()
        .map(|(idx, row)| {
            parse_atelier_prompt_feedback_case_row(row).ok_or_else(|| {
                AppError::Parse(format!("malformed prompt-feedback case row at index {idx}"))
            })
        })
        .collect()
}

fn parse_atelier_prompt_feedback_rule_pack_row(
    row: &serde_json::Value,
) -> Option<AtelierPromptFeedbackRulePackRow> {
    Some(AtelierPromptFeedbackRulePackRow {
        rule_pack_id: json_required_nonempty_string(row, "rule_pack_id")?,
        version: json_required_i64(row, "version")?,
        title: json_string_field(row, "title").unwrap_or_default(),
        content_hash: json_string_field(row, "content_hash").unwrap_or_default(),
    })
}

fn parse_atelier_prompt_feedback_import_row(
    row: &serde_json::Value,
) -> Result<AtelierPromptFeedbackImportRow, AppError> {
    let cases = row
        .get("cases")
        .ok_or_else(|| AppError::Parse("prompt-feedback import response missing cases".to_owned()))
        .and_then(parse_atelier_prompt_feedback_case_rows)?;
    let seed_rule_pack = row
        .get("seed_rule_pack")
        .and_then(parse_atelier_prompt_feedback_rule_pack_row)
        .ok_or_else(|| {
            AppError::Parse("prompt-feedback import response missing seed rule pack".to_owned())
        })?;
    Ok(AtelierPromptFeedbackImportRow {
        imported_count: json_required_i64(row, "imported_count").unwrap_or(cases.len() as i64),
        cases,
        seed_rule_pack,
    })
}

fn parse_atelier_prompt_feedback_rewrite_row(
    row: &serde_json::Value,
) -> Result<AtelierPromptFeedbackRewriteRow, AppError> {
    Ok(AtelierPromptFeedbackRewriteRow {
        rewrite_id: json_required_nonempty_string(row, "rewrite_id").ok_or_else(|| {
            AppError::Parse("prompt-feedback rewrite response missing rewrite_id".to_owned())
        })?,
        case_id: json_required_nonempty_string(row, "case_id").ok_or_else(|| {
            AppError::Parse("prompt-feedback rewrite response missing case_id".to_owned())
        })?,
        source_case_id: json_required_nonempty_string(row, "source_case_id").ok_or_else(|| {
            AppError::Parse("prompt-feedback rewrite response missing source_case_id".to_owned())
        })?,
        rule_pack_id: json_required_nonempty_string(row, "rule_pack_id").ok_or_else(|| {
            AppError::Parse("prompt-feedback rewrite response missing rule_pack_id".to_owned())
        })?,
        rule_pack_version: json_required_i64(row, "rule_pack_version").ok_or_else(|| {
            AppError::Parse("prompt-feedback rewrite response missing rule_pack_version".to_owned())
        })?,
        input_hash: json_string_field(row, "input_hash").unwrap_or_default(),
        output_hash: json_string_field(row, "output_hash").unwrap_or_default(),
        changed_fields: json_string_vec(row, "changed_fields"),
        rewritten_positive_prompt: json_string_field(row, "rewritten_positive_prompt")
            .unwrap_or_default(),
        rewritten_negative_prompt: json_string_field(row, "rewritten_negative_prompt")
            .unwrap_or_default(),
        outcome: row
            .get("outcome")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        planned_by: json_string_field(row, "planned_by").unwrap_or_default(),
        created_at_utc: json_string_field(row, "created_at_utc").unwrap_or_default(),
    })
}

fn parse_atelier_prompt_feedback_export_row(
    row: &serde_json::Value,
) -> Result<AtelierPromptFeedbackExportRow, AppError> {
    Ok(AtelierPromptFeedbackExportRow {
        export_id: json_required_nonempty_string(row, "export_id").ok_or_else(|| {
            AppError::Parse("prompt-feedback export response missing export_id".to_owned())
        })?,
        rule_pack_id: json_required_nonempty_string(row, "rule_pack_id").ok_or_else(|| {
            AppError::Parse("prompt-feedback export response missing rule_pack_id".to_owned())
        })?,
        rule_pack_version: json_required_i64(row, "rule_pack_version").ok_or_else(|| {
            AppError::Parse("prompt-feedback export response missing rule_pack_version".to_owned())
        })?,
        artifact_ref: json_required_nonempty_string(row, "artifact_ref").ok_or_else(|| {
            AppError::Parse("prompt-feedback export response missing artifact_ref".to_owned())
        })?,
        manifest_ref: json_string(row, "manifest_ref"),
        content_hash: json_required_nonempty_string(row, "content_hash").ok_or_else(|| {
            AppError::Parse("prompt-feedback export response missing content_hash".to_owned())
        })?,
        byte_len: json_required_i64(row, "byte_len").unwrap_or(0),
        row_count: json_required_i64(row, "row_count").unwrap_or(0),
        source_case_ids: json_string_vec(row, "source_case_ids"),
        rewrite_ids: json_string_vec(row, "rewrite_ids"),
        exported_by: json_string_field(row, "exported_by").unwrap_or_default(),
        created_at_utc: json_string_field(row, "created_at_utc").unwrap_or_default(),
    })
}

fn parse_atelier_safe_subset_row(row: &serde_json::Value) -> Option<AtelierSafeSubsetRow> {
    let field_ids = json_string_vec(row, "field_ids");
    if field_ids.is_empty() {
        return None;
    }
    Some(AtelierSafeSubsetRow {
        template_id: json_string(row, "template_id")?,
        template_version: json_string(row, "template_version")?,
        file_name: json_string(row, "file_name")?,
        field_ids,
    })
}

fn parse_atelier_sheet_field_suggestion_row(
    row: &serde_json::Value,
) -> Option<AtelierSheetFieldSuggestionRow> {
    Some(AtelierSheetFieldSuggestionRow {
        field_id: json_string(row, "field_id")?,
        value: json_string(row, "value")?,
        occurrences: row
            .get("occurrences")
            .and_then(|value| value.as_i64())
            .unwrap_or(1),
    })
}

fn parse_atelier_sheet_export_row(row: &serde_json::Value) -> Option<AtelierSheetExportRow> {
    Some(AtelierSheetExportRow {
        version_id: json_string(row, "version_id")?,
        format: json_string(row, "format")?,
        file_name: json_string(row, "file_name")?,
        content_hash: json_string(row, "content_hash")?,
        content: json_string(row, "content")?,
        character_ref: json_string(row, "character_ref")?,
        sheet_version_ref: json_string(row, "sheet_version_ref")?,
    })
}

fn parse_atelier_posekit_artifact_row(
    row: &serde_json::Value,
) -> Option<AtelierPosekitArtifactRow> {
    Some(AtelierPosekitArtifactRow {
        artifact_ref: json_string(row, "artifact_ref")?,
        manifest_ref: json_string(row, "manifest_ref")?,
        content_hash: json_string(row, "content_hash")?,
        byte_len: row.get("byte_len").and_then(|value| value.as_u64())?,
        mime: json_string(row, "mime")?,
        file_name: json_string(row, "file_name")?,
    })
}

fn parse_atelier_posekit_marker_layers_row(
    row: &serde_json::Value,
) -> Option<AtelierPosekitMarkerLayersRow> {
    Some(AtelierPosekitMarkerLayersRow {
        face: row.get("face").and_then(|value| value.as_bool())?,
        body: row.get("body").and_then(|value| value.as_bool())?,
        hands: row.get("hands").and_then(|value| value.as_bool())?,
    })
}

fn parse_atelier_posekit_export_row(row: &serde_json::Value) -> Option<AtelierPosekitExportRow> {
    Some(AtelierPosekitExportRow {
        schema_id: json_string(row, "schema_id")?,
        source_ref: json_string(row, "source_ref")?,
        rig_id: row
            .get("rig_id")
            .and_then(|value| value.as_str())
            .map(str::to_owned),
        yaw_deg: row.get("yaw_deg").and_then(|value| value.as_i64())? as i32,
        pitch_deg: row.get("pitch_deg").and_then(|value| value.as_i64())? as i32,
        zoom_percent: row.get("zoom_percent").and_then(|value| value.as_i64())? as i32,
        framing: row.get("framing")?.clone(),
        marker_layers: parse_atelier_posekit_marker_layers_row(row.get("marker_layers")?)?,
        applied_marker_edit_count: row
            .get("applied_marker_edit_count")
            .and_then(|value| value.as_u64())? as usize,
        width: row.get("width").and_then(|value| value.as_i64())? as i32,
        height: row.get("height").and_then(|value| value.as_i64())? as i32,
        openpose_json: row.get("openpose_json")?.clone(),
        openpose_json_sha256: json_string(row, "openpose_json_sha256")?,
        openpose_png_sha256: json_string(row, "openpose_png_sha256")?,
        content_hash: json_string(row, "content_hash")?,
        receipt_ref: json_string(row, "receipt_ref")?,
        openpose_png_artifact: parse_atelier_posekit_artifact_row(
            row.get("openpose_png_artifact")?,
        )?,
        openpose_json_artifact: parse_atelier_posekit_artifact_row(
            row.get("openpose_json_artifact")?,
        )?,
    })
}

fn parse_atelier_contact_sheet_artifact_row(
    row: &serde_json::Value,
) -> Option<AtelierContactSheetArtifactRow> {
    Some(AtelierContactSheetArtifactRow {
        artifact_ref: json_string(row, "artifact_ref")?,
        manifest_ref: json_string(row, "manifest_ref")?,
        content_hash: json_string(row, "content_hash")?,
        byte_len: row.get("byte_len").and_then(|value| value.as_u64())?,
        mime: json_string(row, "mime")?,
        file_name: json_string(row, "file_name")?,
    })
}

fn parse_atelier_contact_sheet_export_row(
    row: &serde_json::Value,
) -> Option<AtelierContactSheetExportRow> {
    let schema_id = json_string(row, "schema_id")?;
    if schema_id != "hsk.atelier.contact_sheet_export@1" {
        return None;
    }
    let layout = row.get("layout")?;
    let rows = layout.get("rows").and_then(|value| value.as_u64())? as usize;
    let columns = layout.get("columns").and_then(|value| value.as_u64())? as usize;
    layout.get("dpi").and_then(|value| value.as_u64())?;
    let cell_count = layout.get("cell_count").and_then(|value| value.as_u64())? as usize;
    if cell_count != rows.saturating_mul(columns) {
        return None;
    }
    let source_items = row
        .get("source_items")?
        .as_array()?
        .iter()
        .map(|item| {
            Some(AtelierContactSheetItem {
                item_id: json_string(item, "item_id")?,
                label: json_string(item, "label")?,
                source_ref: json_string(item, "source_ref")?,
                media_ref: item
                    .get("media_ref")
                    .and_then(|value| value.as_str())
                    .map(ToOwned::to_owned),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let item_count = row.get("item_count").and_then(|value| value.as_u64())? as usize;
    let rendered_item_count = row
        .get("rendered_item_count")
        .and_then(|value| value.as_u64())? as usize;
    let omitted_item_count = row
        .get("omitted_item_count")
        .and_then(|value| value.as_u64())? as usize;
    if rendered_item_count > item_count
        || omitted_item_count != item_count.saturating_sub(rendered_item_count)
        || rendered_item_count > cell_count
        || item_count != source_items.len()
    {
        return None;
    }
    let svg_artifact = parse_atelier_contact_sheet_artifact_row(row.get("svg_artifact")?)?;
    let receipt_artifact = parse_atelier_contact_sheet_artifact_row(row.get("receipt_artifact")?)?;
    if svg_artifact.mime != "image/svg+xml" || receipt_artifact.mime != "application/json" {
        return None;
    }
    Some(AtelierContactSheetExportRow {
        schema_id,
        source_kind: json_string(row, "source_kind")?,
        source_ref: json_string(row, "source_ref")?,
        thumbnail_fit: json_string(row, "thumbnail_fit")?,
        output_path: row
            .get("output_path")
            .and_then(|value| value.as_str())
            .map(ToOwned::to_owned),
        layout: layout.clone(),
        source_items,
        item_count,
        rendered_item_count,
        omitted_item_count,
        include_labels: row
            .get("include_labels")
            .and_then(|value| value.as_bool())?,
        svg_sha256: json_string(row, "svg_sha256")?,
        receipt_sha256: json_string(row, "receipt_sha256")?,
        content_hash: json_string(row, "content_hash")?,
        receipt_ref: json_string(row, "receipt_ref")?,
        svg_artifact,
        receipt_artifact,
    })
}

fn parse_atelier_facial_ingest_artifact_row(
    row: &serde_json::Value,
) -> Option<AtelierFacialIngestArtifactRow> {
    Some(AtelierFacialIngestArtifactRow {
        artifact_ref: json_string(row, "artifact_ref")?,
        manifest_ref: json_string(row, "manifest_ref")?,
        content_hash: json_string(row, "content_hash")?,
        byte_len: row.get("byte_len").and_then(|value| value.as_u64())?,
        mime: json_string(row, "mime")?,
        file_name: json_string(row, "file_name")?,
    })
}

fn parse_atelier_facial_ingest_analysis_row(
    row: &serde_json::Value,
) -> Option<AtelierFacialIngestAnalysisRow> {
    let schema_id = json_string(row, "schema_id")?;
    if schema_id != "hsk.atelier.facial_ingest_analysis@1" {
        return None;
    }
    let batch_id = json_string(row, "batch_id")?;
    let profile = json_string(row, "profile")?;
    let profile_tokens = row
        .get("profile_tokens")?
        .as_array()?
        .iter()
        .map(|value| value.as_str().map(ToOwned::to_owned))
        .collect::<Option<Vec<_>>>()?;
    if profile_tokens.is_empty() {
        return None;
    }
    let item_count = row.get("item_count").and_then(|value| value.as_u64())? as usize;
    let summary = row.get("summary")?.clone();
    if summary
        .get("item_count")
        .and_then(|value| value.as_u64())
        .map(|count| count as usize)
        != Some(item_count)
    {
        return None;
    }
    if summary.get("profile").and_then(|value| value.as_str()) != Some(profile.as_str()) {
        return None;
    }
    for field in [
        "decoded_count",
        "duplicate_group_count",
        "duplicate_item_count",
    ] {
        summary.get(field)?.as_u64()?;
    }
    for field in ["quality_source", "identity_source", "dedupe_source"] {
        let value = summary.get(field)?.as_str()?.trim();
        if value.is_empty() {
            return None;
        }
    }
    summary.get("quality_band_counts")?.as_object()?;
    summary.get("review_recommendation_counts")?.as_object()?;
    let native_run = summary.get("native_run")?.as_object()?;
    for field in [
        "schema_id",
        "registry_schema_id",
        "run_id",
        "batch_id",
        "profile",
        "requested_by",
        "run_status",
        "run_hash",
    ] {
        let value = native_run.get(field)?.as_str()?.trim();
        if value.is_empty() {
            return None;
        }
    }
    if native_run.get("schema_id")?.as_str()? != "hsk.atelier.facial_native.run@1"
        || native_run.get("registry_schema_id")?.as_str()? != "hsk.atelier.facial_native.registry@1"
        || native_run.get("batch_id")?.as_str()? != batch_id.as_str()
        || native_run.get("profile")?.as_str()? != profile.as_str()
    {
        return None;
    }
    if native_run.get("item_count")?.as_u64()? as usize != item_count {
        return None;
    }
    native_run.get("decoded_count")?.as_u64()?;
    native_run.get("status_counts")?.as_object()?;
    for field in [
        "profile_tokens",
        "selected_feature_ids",
        "degraded_reasons",
        "feature_records",
    ] {
        let values = native_run.get(field)?.as_array()?;
        if matches!(
            field,
            "profile_tokens" | "selected_feature_ids" | "feature_records"
        ) && values.is_empty()
        {
            return None;
        }
    }
    let capability_map = summary.get("capability_map")?.as_array()?;
    if capability_map.is_empty() {
        return None;
    }
    for capability in capability_map {
        for field in [
            "capability",
            "source_feature_key",
            "facial_source_family",
            "native_field",
            "artifact_contract",
            "handshake_status",
            "native_route",
            "provenance_note",
        ] {
            let value = capability.get(field)?.as_str()?.trim();
            if value.is_empty() {
                return None;
            }
        }
        capability.get("required_config_keys")?.as_array()?;
    }
    let analysis_artifact =
        parse_atelier_facial_ingest_artifact_row(row.get("analysis_artifact")?)?;
    let receipt_artifact = parse_atelier_facial_ingest_artifact_row(row.get("receipt_artifact")?)?;
    if analysis_artifact.mime != "application/json" || receipt_artifact.mime != "application/json" {
        return None;
    }
    let analysis_sha256 = json_string(row, "analysis_sha256")?;
    let receipt_sha256 = json_string(row, "receipt_sha256")?;
    if analysis_artifact.content_hash != analysis_sha256
        || receipt_artifact.content_hash != receipt_sha256
    {
        return None;
    }
    let receipt_ref = json_string(row, "receipt_ref")?;
    if receipt_ref != receipt_artifact.artifact_ref {
        return None;
    }
    Some(AtelierFacialIngestAnalysisRow {
        schema_id,
        batch_id,
        profile,
        profile_tokens,
        item_count,
        summary,
        analysis_sha256,
        receipt_sha256,
        content_hash: json_string(row, "content_hash")?,
        receipt_ref,
        analysis_artifact,
        receipt_artifact,
    })
}

fn parse_atelier_facial_command_artifact_row(
    row: &serde_json::Value,
) -> Option<AtelierFacialCommandArtifactRow> {
    Some(AtelierFacialCommandArtifactRow {
        artifact_ref: json_required_nonempty_string(row, "artifact_ref")?,
        manifest_ref: json_required_nonempty_string(row, "manifest_ref")?,
        content_hash: json_required_nonempty_string(row, "content_hash")?,
        byte_len: row.get("byte_len").and_then(|value| value.as_u64())?,
        mime: json_required_nonempty_string(row, "mime")?,
        file_name: json_required_nonempty_string(row, "file_name")?,
    })
}

fn parse_atelier_facial_command_route_row(
    row: &serde_json::Value,
) -> Option<AtelierFacialCommandRouteRow> {
    Some(AtelierFacialCommandRouteRow {
        command: json_required_nonempty_string(row, "command")?,
        method: json_required_nonempty_string(row, "method")?,
        path: json_required_nonempty_string(row, "path")?,
        response_schema_id: json_required_nonempty_string(row, "response_schema_id")?,
        result_schema_id: row
            .get("result_schema_id")
            .and_then(|value| value.as_str())
            .map(ToOwned::to_owned),
        output_schema_id: json_required_nonempty_string(row, "output_schema_id")?,
    })
}

fn parse_atelier_facial_feature_list_row(
    row: &serde_json::Value,
) -> Option<AtelierFacialFeatureListRow> {
    let schema_id = json_required_nonempty_string(row, "schema_id")?;
    if schema_id != "hsk.atelier.facial.features@1" {
        return None;
    }
    let registry_schema_id = json_required_nonempty_string(row, "registry_schema_id")?;
    let feature_count = row.get("feature_count").and_then(|value| value.as_u64())? as usize;
    let features = row.get("features")?.as_array()?;
    if features.len() != feature_count || features.is_empty() {
        return None;
    }
    let command_routes = row
        .get("command_routes")?
        .as_array()?
        .iter()
        .map(parse_atelier_facial_command_route_row)
        .collect::<Option<Vec<_>>>()?;
    if command_routes.is_empty() {
        return None;
    }
    Some(AtelierFacialFeatureListRow {
        schema_id,
        registry_schema_id,
        feature_count,
        features: row.get("features")?.clone(),
        command_routes,
    })
}

fn parse_atelier_facial_artifact_read_row(
    row: &serde_json::Value,
) -> Option<AtelierFacialArtifactReadRow> {
    let schema_id = json_required_nonempty_string(row, "schema_id")?;
    if schema_id != "hsk.atelier.facial.artifact_read@1" {
        return None;
    }
    Some(AtelierFacialArtifactReadRow {
        schema_id,
        artifact_ref: json_required_nonempty_string(row, "artifact_ref")?,
        manifest_ref: json_required_nonempty_string(row, "manifest_ref")?,
        content_hash: json_required_nonempty_string(row, "content_hash")?,
        byte_len: row.get("byte_len").and_then(|value| value.as_u64())?,
        mime: json_required_nonempty_string(row, "mime")?,
        file_name: row
            .get("file_name")
            .and_then(|value| value.as_str())
            .map(ToOwned::to_owned),
        payload_schema_id: row
            .get("payload_schema_id")
            .and_then(|value| value.as_str())
            .map(ToOwned::to_owned),
        payload: row.get("payload")?.clone(),
    })
}

fn parse_atelier_facial_command_response_row(
    row: &serde_json::Value,
) -> Result<AtelierFacialCommandResponseRow, AppError> {
    let schema_id = json_required_nonempty_string(row, "schema_id")
        .ok_or_else(|| AppError::Parse("Facial command response missing schema_id".to_owned()))?;
    if schema_id != "hsk.atelier.facial_api.command_response@1" {
        return Err(AppError::Parse(format!(
            "unexpected Facial command response schema {schema_id}"
        )));
    }
    let command = json_required_nonempty_string(row, "command")
        .ok_or_else(|| AppError::Parse("Facial command response missing command".to_owned()))?;
    let status = json_required_nonempty_string(row, "status")
        .ok_or_else(|| AppError::Parse("Facial command response missing status".to_owned()))?;
    // MT-031: the backend now returns durable command *outcome* envelopes at HTTP 200
    // for every post-context status. Accept the four backend-produced statuses and
    // reject any unknown status so the parser can never invent a status the backend
    // cannot produce.
    if !matches!(
        status.as_str(),
        "succeeded" | "degraded" | "blocked" | "error"
    ) {
        return Err(AppError::Parse(format!(
            "unsupported Facial command response status {status}; backend produces succeeded/degraded/blocked/error envelopes"
        )));
    }
    let actor = json_required_nonempty_string(row, "actor")
        .ok_or_else(|| AppError::Parse("Facial command response missing actor".to_owned()))?;
    let result = row
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let result_artifact = row
        .get("result_artifact")
        .filter(|value| value.is_object())
        .and_then(parse_atelier_facial_command_artifact_row);
    let receipt_ref = row
        .get("receipt_ref")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let receipt_artifact = row
        .get("receipt_artifact")
        .filter(|value| value.is_object())
        .and_then(parse_atelier_facial_command_artifact_row);
    let degraded_reasons = row
        .get("degraded_reasons")
        .and_then(|value| value.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|value| {
                    value
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToOwned::to_owned)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let error = row
        .get("error")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let recovery_hint = row
        .get("recovery_hint")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    // A durable receipt is promised for EVERY backend-produced status, so
    // receipt_ref + receipt_artifact are always required. Result artifacts are only
    // promised for succeeded/degraded; blocked/error instead carry a non-empty stable
    // error code (their result is optional / JSON null).
    if receipt_ref.is_none() || receipt_artifact.is_none() {
        return Err(AppError::Parse(format!(
            "Facial command response status {status} missing durable receipt_ref/receipt_artifact"
        )));
    }
    match status.as_str() {
        "succeeded" | "degraded" => {
            if result_artifact.is_none() {
                return Err(AppError::Parse(format!(
                    "Facial command response status {status} missing result_artifact"
                )));
            }
            if status == "degraded" && degraded_reasons.is_empty() {
                return Err(AppError::Parse(
                    "Facial command response status degraded missing degraded_reasons".to_owned(),
                ));
            }
        }
        "blocked" | "error" => {
            if error.is_none() {
                return Err(AppError::Parse(format!(
                    "Facial command response status {status} missing stable error code"
                )));
            }
        }
        _ => unreachable!("status validated to the four backend outcomes above"),
    }
    if status != "succeeded" && recovery_hint.is_none() {
        return Err(AppError::Parse(format!(
            "Facial command response status {status} missing recovery_hint"
        )));
    }
    Ok(AtelierFacialCommandResponseRow {
        schema_id,
        command,
        status,
        actor,
        result,
        result_artifact,
        receipt_ref,
        receipt_artifact,
        error,
        degraded_reasons,
        recovery_hint,
    })
}

impl AtelierClient {
    /// Build a client with an explicit actor id for agent/operator-attributed writes.
    pub fn new_with_actor_id(
        base_url: impl Into<String>,
        runtime: tokio::runtime::Handle,
        actor_id: impl Into<String>,
    ) -> Self {
        Self {
            client: shared_http_client(),
            base_url: base_url.into(),
            runtime,
            actor_id: normalize_atelier_actor_id(actor_id),
            authenticated_context: None,
        }
    }


    /// Actor id used for CKC/Atelier write routes when the caller does not pass a narrower id.
    pub fn actor_id(&self) -> &str {
        &self.actor_id
    }



    /// WP-CKC MT-042 pure request builder for `GET /atelier/preferences`.
    pub fn preferences_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/preferences", self.base_url),
            query: vec![],
        }
    }

    pub fn model_operation_state_request(&self, thread_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/model-ops/state", self.base_url),
            query: vec![("thread_id".to_owned(), thread_id.to_owned())],
        }
    }

    pub fn model_operation_leases_request(&self, thread_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/model-ops/leases", self.base_url),
            query: vec![("thread_id".to_owned(), thread_id.to_owned())],
        }
    }

    pub fn model_operation_lease_request(&self, claim_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/model-ops/leases/{}", self.base_url, claim_id),
            query: vec![],
        }
    }

    pub fn model_operation_claim_lease_actor_request(
        &self,
        thread_id: &str,
        executor_kind: &str,
        session_id: &str,
        claim_mode: &str,
        ttl_seconds: i64,
        linked_work_packet_id: &str,
        linked_micro_task_id: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/model-ops/leases", self.base_url),
            body: Some(serde_json::json!({
                "thread_id": thread_id,
                "executor_kind": executor_kind,
                "session_id": session_id,
                "claim_mode": claim_mode,
                "ttl_seconds": ttl_seconds,
                "linked_work_packet_id": linked_work_packet_id,
                "linked_micro_task_id": linked_micro_task_id,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    pub fn model_operation_renew_lease_actor_request(
        &self,
        claim_id: &str,
        session_id: &str,
        extend_seconds: i64,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/model-ops/leases/{}/renew",
                self.base_url, claim_id
            ),
            body: Some(serde_json::json!({
                "session_id": session_id,
                "extend_seconds": extend_seconds,
            })),
            headers: vec![
                (HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned()),
                (HSK_HEADER_SESSION_ID.to_owned(), session_id.to_owned()),
            ],
        }
    }

    pub fn model_operation_release_lease_actor_request(
        &self,
        claim_id: &str,
        session_id: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/model-ops/leases/{}/release",
                self.base_url, claim_id
            ),
            body: Some(serde_json::json!({ "session_id": session_id })),
            headers: vec![
                (HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned()),
                (HSK_HEADER_SESSION_ID.to_owned(), session_id.to_owned()),
            ],
        }
    }

    pub fn model_operation_action_receipt_actor_request(
        &self,
        action_id: &str,
        session_id: &str,
        params: serde_json::Value,
        status: &str,
        target_refs: &[String],
        evidence_refs: &[String],
        result_refs: &[String],
        error_class: Option<&str>,
        recovery_hint: Option<&str>,
        model_ops_context: Option<&ModelOperationContext>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let now = chrono::Utc::now().to_rfc3339();
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/model-ops/action-receipts", self.base_url),
            body: Some(serde_json::json!({
                "action_id": action_id,
                "session_id": session_id,
                "params": params,
                "started_at_utc": now,
                "completed_at_utc": now,
                "status": status,
                "target_refs": target_refs,
                "evidence_refs": evidence_refs,
                "result_refs": result_refs,
                "error_class": error_class,
                "recovery_hint": recovery_hint,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
        .with_model_operation_context(model_ops_context)
    }

    pub fn model_operation_action_receipt_request(&self, receipt_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/model-ops/action-receipts/{}",
                self.base_url, receipt_id
            ),
            query: vec![],
        }
    }

    /// MT-020 pure actor-attributed builder for
    /// `POST /atelier/prompt-feedback/import` (import CUIPP/prompt-stress rows).
    pub fn prompt_feedback_import_actor_request(
        &self,
        project_id: &str,
        source_system: &str,
        adapter_id: &str,
        source_iteration_id: Option<&str>,
        rows: serde_json::Value,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/prompt-feedback/import", self.base_url),
            body: Some(serde_json::json!({
                "project_id": project_id,
                "source_system": source_system,
                "adapter_id": adapter_id,
                "source_iteration_id": source_iteration_id,
                "rows": rows,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// MT-020 pure builder for `GET /atelier/prompt-feedback/cases` with optional
    /// project/segment/cell/render-stack/limit filters.
    pub fn prompt_feedback_cases_request(
        &self,
        project_id: Option<&str>,
        segment: Option<&str>,
        cell: Option<&str>,
        render_stack: Option<&str>,
        limit: Option<i64>,
    ) -> GetRequestSpec {
        let mut query: Vec<(String, String)> = Vec::new();
        if let Some(project_id) = project_id {
            query.push(("project_id".to_owned(), project_id.to_owned()));
        }
        if let Some(segment) = segment {
            query.push(("segment".to_owned(), segment.to_owned()));
        }
        if let Some(cell) = cell {
            query.push(("cell".to_owned(), cell.to_owned()));
        }
        if let Some(render_stack) = render_stack {
            query.push(("render_stack".to_owned(), render_stack.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit".to_owned(), limit.to_string()));
        }
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/prompt-feedback/cases", self.base_url),
            query,
        }
    }

    /// MT-020 pure actor-attributed builder for
    /// `POST /atelier/prompt-feedback/verdicts`.
    pub fn prompt_feedback_verdict_actor_request(
        &self,
        case_id: &str,
        reviewer_kind: &str,
        verdict_kind: &str,
        failure_class: Option<&str>,
        failure_tags: &[String],
        is_identity_judgement: bool,
        note: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/prompt-feedback/verdicts", self.base_url),
            body: Some(serde_json::json!({
                "case_id": case_id,
                "reviewer_kind": reviewer_kind,
                "verdict_kind": verdict_kind,
                "failure_class": failure_class,
                "failure_tags": failure_tags,
                "is_identity_judgement": is_identity_judgement,
                "note": note,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// MT-020 pure actor-attributed builder for
    /// `POST /atelier/prompt-feedback/rewrite` (deterministic preview vs a rule
    /// pack). The backend rejects a rewrite with an empty `rule_pack_id`.
    pub fn prompt_feedback_rewrite_actor_request(
        &self,
        case_id: &str,
        rule_pack_id: &str,
        rule_pack_version: Option<i32>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/prompt-feedback/rewrite", self.base_url),
            body: Some(serde_json::json!({
                "case_id": case_id,
                "rule_pack_id": rule_pack_id,
                "rule_pack_version": rule_pack_version,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// MT-020 pure actor-attributed builder for
    /// `POST /atelier/prompt-feedback/export` (materialize a hashed JSONL artifact).
    pub fn prompt_feedback_export_actor_request(
        &self,
        rule_pack_id: &str,
        rule_pack_version: Option<i32>,
        case_ids: &[String],
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/prompt-feedback/export", self.base_url),
            body: Some(serde_json::json!({
                "rule_pack_id": rule_pack_id,
                "rule_pack_version": rule_pack_version,
                "case_ids": case_ids,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// MT-020 pure builder for `GET /atelier/prompt-feedback/rulepacks`.
    pub fn prompt_feedback_rulepacks_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/prompt-feedback/rulepacks", self.base_url),
            query: vec![],
        }
    }

    /// WP-CKC MT-042 pure actor-attributed request builder for
    /// `PUT /atelier/preferences` (set one operator default).
    pub fn set_preference_actor_request(
        &self,
        key: &str,
        value: &str,
        value_type: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Put,
            url: format!("{}/atelier/preferences", self.base_url),
            body: Some(serde_json::json!({
                "key": key,
                "value": value,
                "value_type": value_type,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// WP-CKC MT-042 pure actor-attributed request builder for
    /// `POST /atelier/preferences/reset` (reset one default).
    pub fn reset_preference_actor_request(&self, key: &str, actor_id: &str) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/preferences/reset", self.base_url),
            body: Some(serde_json::json!({ "key": key })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }


    /// Pure actor-attributed request builder for `POST /atelier/intake/items/{item_id}/classification`.
    pub fn apply_intake_classification_actor_request(
        &self,
        item_id: &str,
        lane: &str,
        reason: Option<&str>,
        metadata: serde_json::Value,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/intake/items/{}/classification",
                self.base_url, item_id
            ),
            body: Some(serde_json::json!({
                "lane": lane,
                "reason": reason,
                "metadata": metadata,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for canonical full-batch intake apply.
    pub fn apply_intake_batch_classifications_actor_request(
        &self,
        batch_id: &str,
        default_lane: &str,
        default_reason: Option<&str>,
        metadata: serde_json::Value,
        overrides: &[AtelierIntakeClassificationDecision],
        actor_id: &str,
    ) -> ActorRequestSpec {
        let overrides_json = overrides
            .iter()
            .map(|override_row| {
                serde_json::json!({
                    "item_id": override_row.item_id.as_str(),
                    "lane": override_row.lane.as_str(),
                    "reason": override_row.reason.as_deref(),
                })
            })
            .collect::<Vec<_>>();
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/intake/batches/{}/classifications",
                self.base_url, batch_id
            ),
            body: Some(serde_json::json!({
                "default_lane": default_lane,
                "default_reason": default_reason,
                "metadata": metadata,
                "overrides": overrides_json,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for `GET /atelier/characters`.
    pub fn characters_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/characters", self.base_url),
            query: vec![],
        }
    }

    /// Pure request builder for `GET /atelier/sheet-templates/default`.
    pub fn default_sheet_template_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/sheet-templates/default", self.base_url),
            query: vec![],
        }
    }

    /// Pure request builder for `GET /atelier/sheet-templates/default/safe-subset`.
    pub fn safe_sheet_subset_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/sheet-templates/default/safe-subset",
                self.base_url
            ),
            query: vec![],
        }
    }

    /// Pure request builder for `POST /atelier/characters`.
    pub fn create_character_request(&self, public_id: &str, display_name: &str) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/characters", self.base_url),
            body: Some(serde_json::json!({
                "public_id": public_id,
                "display_name": display_name,
            })),
        }
    }

    /// Pure request builder for template-first CKC character creation.
    pub fn create_character_with_default_sheet_request(
        &self,
        public_id: &str,
        display_name: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/characters", self.base_url),
            body: Some(serde_json::json!({
                "public_id": public_id,
                "display_name": display_name,
                "create_default_sheet": true,
            })),
        }
    }

    /// Pure actor-attributed request builder for `POST /atelier/characters`.
    pub fn create_character_actor_request(
        &self,
        public_id: &str,
        display_name: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.create_character_request(public_id, display_name);
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for template-first CKC character creation.
    pub fn create_character_with_default_sheet_actor_request(
        &self,
        public_id: &str,
        display_name: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.create_character_with_default_sheet_request(public_id, display_name);
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for `GET /atelier/characters/{id}`.
    pub fn character_request(&self, character_internal_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/characters/{}",
                self.base_url, character_internal_id
            ),
            query: vec![],
        }
    }

    /// Pure request builder for `GET /atelier/characters/{id}/sheet-versions`.
    pub fn sheet_versions_request(&self, character_internal_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/characters/{}/sheet-versions",
                self.base_url, character_internal_id
            ),
            query: vec![],
        }
    }

    /// Pure request builder for append-only CKC sheet edits. The expected parent
    /// id is the optimistic-concurrency guard; `None` means first version.
    pub fn append_sheet_version_request(
        &self,
        character_internal_id: &str,
        raw_text: &str,
        expected_parent_version_id: Option<&str>,
        tool: Option<&str>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/characters/{}/sheet-versions",
                self.base_url, character_internal_id
            ),
            body: Some(serde_json::json!({
                "raw_text": raw_text,
                "expected_parent_version_id": expected_parent_version_id,
                "tool": tool,
            })),
        }
    }

    /// Pure actor-attributed request builder for guarded CKC sheet appends.
    pub fn append_sheet_version_actor_request(
        &self,
        character_internal_id: &str,
        raw_text: &str,
        expected_parent_version_id: Option<&str>,
        tool: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.append_sheet_version_request(
            character_internal_id,
            raw_text,
            expected_parent_version_id,
            tool,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for import as a semantic guarded append.
    pub fn import_sheet_version_request(
        &self,
        character_internal_id: &str,
        raw_text: &str,
        expected_parent_version_id: Option<&str>,
        tool: Option<&str>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/characters/{}/sheet-versions/import",
                self.base_url, character_internal_id
            ),
            body: Some(serde_json::json!({
                "raw_text": raw_text,
                "expected_parent_version_id": expected_parent_version_id,
                "tool": tool,
            })),
        }
    }

    /// Pure actor-attributed request builder for CKC sheet import.
    pub fn import_sheet_version_actor_request(
        &self,
        character_internal_id: &str,
        raw_text: &str,
        expected_parent_version_id: Option<&str>,
        tool: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.import_sheet_version_request(
            character_internal_id,
            raw_text,
            expected_parent_version_id,
            tool,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for `GET /atelier/sheet-versions/{version_id}`.
    pub fn sheet_version_request(&self, version_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/sheet-versions/{}", self.base_url, version_id),
            query: vec![],
        }
    }

    /// Pure request builder for active reusable artifact links on one CKC sheet version.
    pub fn sheet_artifact_links_request(&self, version_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/sheet-versions/{}/artifact-links",
                self.base_url, version_id
            ),
            query: vec![],
        }
    }

    /// Pure request builder for resolving one reusable sheet artifact typed ref.
    pub fn sheet_artifact_link_request(&self, link_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/sheet-artifact-links/{}", self.base_url, link_id),
            query: vec![],
        }
    }

    /// Pure actor-attributed request builder for attaching a reusable artifact to a CKC sheet version.
    pub fn attach_sheet_artifact_link_actor_request(
        &self,
        version_id: &str,
        artifact_kind: &str,
        artifact_ref: &str,
        manifest_ref: Option<&str>,
        source_ref: Option<&str>,
        label: Option<&str>,
        reuse_role: Option<&str>,
        metadata: serde_json::Value,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/sheet-versions/{}/artifact-links",
                self.base_url, version_id
            ),
            body: Some(serde_json::json!({
                "artifact_kind": artifact_kind,
                "artifact_ref": artifact_ref,
                "manifest_ref": manifest_ref,
                "source_ref": source_ref,
                "label": label,
                "reuse_role": reuse_role,
                "metadata": metadata,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for soft-detaching a reusable sheet artifact link.
    pub fn detach_sheet_artifact_link_actor_request(
        &self,
        link_id: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Delete,
            url: format!("{}/atelier/sheet-artifact-links/{}", self.base_url, link_id),
            body: None,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for deterministic CKC sheet export.
    pub fn export_sheet_version_request(&self, version_id: &str, format: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/sheet-versions/{}/export?format={}",
                self.base_url, version_id, format
            ),
            query: vec![("format".to_owned(), format.to_owned())],
        }
    }

    /// Pure request builder for prior values attached to one CKC Field ID.
    pub fn field_suggestions_request(&self, field_id: &str, limit: usize) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/sheet-field-suggestions?field_id={}&limit={}",
                self.base_url, field_id, limit
            ),
            query: vec![
                ("field_id".to_owned(), field_id.to_owned()),
                ("limit".to_owned(), limit.to_string()),
            ],
        }
    }

    /// Pure actor-attributed request builder for native Posekit OpenPose export.
    pub fn posekit_openpose_export_actor_request(
        &self,
        source_ref: &str,
        yaw_deg: f32,
        pitch_deg: f32,
        zoom: f32,
        include_face: bool,
        include_body: bool,
        include_hands: bool,
        rig_id: Option<&str>,
        marker_edits: &[serde_json::Value],
        framing: &serde_json::Value,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/posekit/openpose-export", self.base_url),
            body: Some(serde_json::json!({
                "source_ref": source_ref,
                "rig_id": rig_id,
                "yaw_deg": yaw_deg,
                "pitch_deg": pitch_deg,
                "zoom": zoom,
                "include_face": include_face,
                "include_body": include_body,
                "include_hands": include_hands,
                "marker_edits": marker_edits,
                "framing": framing,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for native contact-sheet export.
    pub fn contact_sheet_export_actor_request(
        &self,
        source_kind: &str,
        source_ref: &str,
        rows: usize,
        columns: usize,
        dpi: usize,
        include_labels: bool,
        thumbnail_fit: &str,
        output_path: Option<&str>,
        items: &[AtelierContactSheetItem],
        actor_id: &str,
    ) -> ActorRequestSpec {
        let items = items
            .iter()
            .map(|item| {
                serde_json::json!({
                    "item_id": item.item_id,
                    "label": item.label,
                    "source_ref": item.source_ref,
                    "media_ref": item.media_ref,
                })
            })
            .collect::<Vec<_>>();
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/contact-sheets/export", self.base_url),
            body: Some(serde_json::json!({
                "source_kind": source_kind,
                "source_ref": source_ref,
                "rows": rows,
                "columns": columns,
                "dpi": dpi,
                "include_labels": include_labels,
                "thumbnail_fit": thumbnail_fit,
                "output_path": output_path,
                "items": items,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for native Facial Ingest analysis.
    pub fn facial_ingest_analysis_actor_request(
        &self,
        batch_id: &str,
        profile: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/intake/batches/{}/facial/analyze",
                self.base_url, batch_id
            ),
            body: Some(serde_json::json!({
                "profile": profile,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for `GET /atelier/facial/features`.
    pub fn facial_features_request(&self) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/facial/features", self.base_url),
            query: vec![],
        }
    }

    /// Pure request builder for reading a JSON Facial ArtifactStore payload by ref.
    pub fn facial_artifact_read_request(&self, artifact_ref: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/facial/artifacts/read", self.base_url),
            query: vec![("artifact_ref".to_owned(), artifact_ref.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for review session creation over a canonical intake batch.
    pub fn facial_review_session_actor_request(
        &self,
        batch_id: &str,
        profile: Option<&str>,
        shard_count: Option<usize>,
        claim_ttl_seconds: Option<u64>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/intake/batches/{}/facial/review/session",
                self.base_url, batch_id
            ),
            body: Some(serde_json::json!({
                "profile": profile,
                "shard_count": shard_count,
                "claim_ttl_seconds": claim_ttl_seconds,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for claiming a review shard.
    pub fn facial_review_claim_actor_request(
        &self,
        session_artifact_ref: &str,
        existing_claim_artifact_refs: &[String],
        decision_artifact_refs: &[String],
        shard: Option<usize>,
        steal_expired: bool,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/facial/review/claims", self.base_url),
            body: Some(serde_json::json!({
                "session_artifact_ref": session_artifact_ref,
                "existing_claim_artifact_refs": existing_claim_artifact_refs,
                "decision_artifact_refs": decision_artifact_refs,
                "shard": shard,
                "steal_expired": steal_expired,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for recording one review decision.
    pub fn facial_review_decision_actor_request(
        &self,
        session_artifact_ref: &str,
        claim_artifact_ref: &str,
        item_id: &str,
        decision: &str,
        reason: &str,
        tags: &[String],
        notes: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/facial/review/decisions", self.base_url),
            body: Some(serde_json::json!({
                "session_artifact_ref": session_artifact_ref,
                "claim_artifact_ref": claim_artifact_ref,
                "item_id": item_id,
                "decision": decision,
                "reason": reason,
                "tags": tags,
                "notes": notes,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for replaying review status from persisted refs.
    pub fn facial_review_status_actor_request(
        &self,
        session_artifact_ref: &str,
        claim_artifact_refs: &[String],
        decision_artifact_refs: &[String],
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/facial/review/status", self.base_url),
            body: Some(serde_json::json!({
                "session_artifact_ref": session_artifact_ref,
                "claim_artifact_refs": claim_artifact_refs,
                "decision_artifact_refs": decision_artifact_refs,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for an Argus-addressable review montage tile map.
    pub fn facial_review_montage_actor_request(
        &self,
        session_artifact_ref: &str,
        decision_artifact_refs: &[String],
        page: usize,
        columns: usize,
        rows: usize,
        decision_filter: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/facial/review/montage", self.base_url),
            body: Some(serde_json::json!({
                "session_artifact_ref": session_artifact_ref,
                "decision_artifact_refs": decision_artifact_refs,
                "page": page,
                "columns": columns,
                "rows": rows,
                "decision_filter": decision_filter,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure actor-attributed request builder for non-destructive Facial review export manifests.
    pub fn facial_review_export_actor_request(
        &self,
        session_artifact_ref: &str,
        decision_artifact_refs: &[String],
        dataset_name: &str,
        repeats: u32,
        allow_partial: bool,
        output_root_ref: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/facial/review/export", self.base_url),
            body: Some(serde_json::json!({
                "session_artifact_ref": session_artifact_ref,
                "decision_artifact_refs": decision_artifact_refs,
                "dataset_name": dataset_name,
                "repeats": repeats,
                "allow_partial": allow_partial,
                "output_root_ref": output_root_ref,
            })),
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for `GET /atelier/characters/{id}/documents`.
    pub fn character_documents_request(
        &self,
        character_internal_id: &str,
        doc_type: Option<&str>,
    ) -> GetRequestSpec {
        let query = doc_type
            .filter(|value| !value.trim().is_empty())
            .map(|value| vec![("doc_type".to_owned(), value.trim().to_owned())])
            .unwrap_or_default();
        let url = format!(
            "{}/atelier/characters/{}/documents",
            self.base_url, character_internal_id
        );
        GetRequestSpec {
            method: HttpMethod::Get,
            url,
            query,
        }
    }

    /// Pure request builder for CKC story/moodboard character-document creation.
    pub fn create_character_document_request(
        &self,
        character_internal_id: &str,
        doc_type: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/characters/{}/documents",
                self.base_url, character_internal_id
            ),
            body: Some(serde_json::json!({
                "doc_type": doc_type,
                "title": title,
                "body_raw_text": body_raw_text,
                "tags": tags,
            })),
        }
    }

    /// Actor-attributed request builder for CKC story/moodboard document creation.
    pub fn create_character_document_actor_request(
        &self,
        character_internal_id: &str,
        doc_type: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.create_character_document_request(
            character_internal_id,
            doc_type,
            title,
            body_raw_text,
            tags,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for appending one CKC character-document version.
    pub fn append_character_document_version_request(
        &self,
        document_id: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
        expected_parent_version_id: Option<&str>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/character-documents/{}/versions",
                self.base_url, document_id
            ),
            body: Some(serde_json::json!({
                "title": title,
                "body_raw_text": body_raw_text,
                "tags": tags,
                "expected_parent_version_id": expected_parent_version_id,
            })),
        }
    }

    /// Actor-attributed request builder for appending one CKC character-document version.
    pub fn append_character_document_version_actor_request(
        &self,
        document_id: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
        expected_parent_version_id: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.append_character_document_version_request(
            document_id,
            title,
            body_raw_text,
            tags,
            expected_parent_version_id,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for CKC story-card list.
    pub fn story_cards_request(&self, document_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/character-documents/{}/story-cards",
                self.base_url, document_id
            ),
            query: vec![],
        }
    }

    /// Pure request builder for CKC story-card creation.
    pub fn add_story_card_request(
        &self,
        document_id: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/character-documents/{}/story-cards",
                self.base_url, document_id
            ),
            body: Some(serde_json::json!({
                "title": title,
                "body_raw_text": body_raw_text,
                "tags": tags,
            })),
        }
    }

    /// Actor-attributed request builder for CKC story-card creation.
    pub fn add_story_card_actor_request(
        &self,
        document_id: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.add_story_card_request(document_id, title, body_raw_text, tags);
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for CKC story-beat list.
    pub fn story_beats_request(&self, document_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/character-documents/{}/story-beats",
                self.base_url, document_id
            ),
            query: vec![],
        }
    }

    /// Pure request builder for CKC story-beat creation.
    pub fn add_story_beat_request(
        &self,
        document_id: &str,
        card_id: Option<&str>,
        beat_text: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/character-documents/{}/story-beats",
                self.base_url, document_id
            ),
            body: Some(serde_json::json!({
                "card_id": card_id,
                "beat_text": beat_text,
            })),
        }
    }

    /// Actor-attributed request builder for CKC story-beat creation.
    pub fn add_story_beat_actor_request(
        &self,
        document_id: &str,
        card_id: Option<&str>,
        beat_text: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.add_story_beat_request(document_id, card_id, beat_text);
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for `GET /atelier/character-documents/{id}/moodboard/latest`.
    pub fn latest_moodboard_snapshot_request(&self, document_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/character-documents/{}/moodboard/latest",
                self.base_url, document_id
            ),
            query: vec![],
        }
    }

    /// Pure request builder for native CKC moodboard snapshot recording.
    pub fn record_moodboard_snapshot_request(
        &self,
        document_id: &str,
        raw_json_text: &str,
        expected_document_version_id: Option<&str>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/character-documents/{}/moodboard/snapshots",
                self.base_url, document_id
            ),
            body: Some(serde_json::json!({
                "raw_json_text": raw_json_text,
                "expected_document_version_id": expected_document_version_id,
            })),
        }
    }

    /// Actor-attributed request builder for native CKC moodboard snapshot recording.
    pub fn record_moodboard_snapshot_actor_request(
        &self,
        document_id: &str,
        raw_json_text: &str,
        expected_document_version_id: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.record_moodboard_snapshot_request(
            document_id,
            raw_json_text,
            expected_document_version_id,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Create a CKC character document off the UI thread.
    pub fn create_ckc_character_document(
        &self,
        character_internal_id: &str,
        doc_type: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcCharacterDocumentCell,
    ) {
        let spec = self
            .create_character_document_actor_request(
                character_internal_id,
                doc_type,
                title,
                body_raw_text,
                tags,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_ckc_document_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit document row in create response".to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Create a pending CKC moodboard document, then record its first native
    /// moodboard snapshot against the exact version returned by the create call.
    pub fn create_ckc_moodboard_document_snapshot(
        &self,
        character_internal_id: &str,
        title: &str,
        raw_json_text: &str,
        tags: &[String],
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        document_cell: AtelierCkcCharacterDocumentCell,
        snapshot_cell: AtelierCkcMoodboardSnapshotCell,
    ) {
        let create_spec = self
            .create_character_document_actor_request(
                character_internal_id,
                "moodboard",
                title,
                raw_json_text,
                tags,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let base_url = self.base_url.clone();
        let raw_json_text = raw_json_text.to_owned();
        let actor_id = actor_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let document_result = post_json_with_actor(&client, account.clone(), &create_spec)
                .await
                .and_then(|value| {
                    parse_atelier_ckc_document_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit moodboard document row in create response".to_owned(),
                        )
                    })
                });

            match document_result {
                Ok(document_row) => {
                    let document_id = document_row.document_id.clone();
                    let expected_document_version_id = document_row.current_version_id.clone();
                    if let Ok(mut slot) = document_cell.lock() {
                        *slot = Some(Ok(document_row));
                    }
                    let snapshot_spec = ActorRequestSpec {
                        method: HttpMethod::Post,
                        url: format!(
                            "{base_url}/atelier/character-documents/{document_id}/moodboard/snapshots"
                        ),
                        body: Some(serde_json::json!({
                            "raw_json_text": raw_json_text,
                            "expected_document_version_id": expected_document_version_id,
                        })),
                        headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id)],
                    }
                    .with_model_operation_context(model_ops_context.as_ref());
                    let snapshot_result = post_json_with_actor(&client, account.clone(), &snapshot_spec)
                        .await
                        .and_then(|value| {
                            parse_atelier_ckc_moodboard_snapshot_row(&value).ok_or_else(|| {
                                AppError::Parse(
                                    "missing CastKit moodboard snapshot row in create response"
                                        .to_owned(),
                                )
                            })
                        })
                        .map_err(|e| e.to_string());
                    if let Ok(mut slot) = snapshot_cell.lock() {
                        *slot = Some(snapshot_result);
                    }
                }
                Err(err) => {
                    let message = err.to_string();
                    if let Ok(mut slot) = document_cell.lock() {
                        *slot = Some(Err(message.clone()));
                    }
                    if let Ok(mut slot) = snapshot_cell.lock() {
                        *slot = Some(Err(format!(
                            "CastKit moodboard snapshot create skipped because document create failed: {message}"
                        )));
                    }
                }
            }
        });
    }

    /// Append a CKC character-document version off the UI thread.
    pub fn append_ckc_character_document_version(
        &self,
        document_id: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
        expected_parent_version_id: Option<&str>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcCharacterDocumentCell,
    ) {
        let spec = self
            .append_character_document_version_actor_request(
                document_id,
                title,
                body_raw_text,
                tags,
                expected_parent_version_id,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_ckc_document_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit document row in append response".to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Add a CKC story card off the UI thread.
    pub fn add_ckc_story_card(
        &self,
        document_id: &str,
        title: &str,
        body_raw_text: &str,
        tags: &[String],
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcStoryCardCell,
    ) {
        let spec = self
            .add_story_card_actor_request(document_id, title, body_raw_text, tags, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_ckc_story_card_row(&value).ok_or_else(|| {
                        AppError::Parse("missing CastKit story-card row in add response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Add a CKC story beat off the UI thread.
    pub fn add_ckc_story_beat(
        &self,
        document_id: &str,
        card_id: Option<&str>,
        beat_text: &str,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcStoryBeatCell,
    ) {
        let spec = self
            .add_story_beat_actor_request(document_id, card_id, beat_text, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_ckc_story_beat_row(&value).ok_or_else(|| {
                        AppError::Parse("missing CastKit story-beat row in add response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Fetch the latest CKC moodboard snapshot off the UI thread.
    pub fn fetch_ckc_latest_moodboard_snapshot(
        &self,
        document_id: &str,
        cell: AtelierCkcMoodboardSnapshotCell,
    ) {
        let spec = self.latest_moodboard_snapshot_request(document_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = fetch_atelier_moodboard_snapshot(&client, account.clone(), &spec.url)
                .await
                .map_err(|e| e.to_string())
                .and_then(|snapshot| {
                    snapshot
                        .ok_or_else(|| "CastKit moodboard has no native snapshot yet".to_owned())
                });
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Append the moodboard document body, then record a native moodboard snapshot
    /// against the new backend head. The sequence keeps snapshot refs tied to the
    /// version Argus just saved instead of racing the append.
    pub fn save_ckc_moodboard_document_snapshot(
        &self,
        document_id: &str,
        title: &str,
        raw_json_text: &str,
        tags: &[String],
        expected_parent_version_id: Option<&str>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        document_cell: AtelierCkcCharacterDocumentCell,
        snapshot_cell: AtelierCkcMoodboardSnapshotCell,
    ) {
        let append_spec = self
            .append_character_document_version_actor_request(
                document_id,
                title,
                raw_json_text,
                tags,
                expected_parent_version_id,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let base_url = self.base_url.clone();
        let document_id = document_id.to_owned();
        let raw_json_text = raw_json_text.to_owned();
        let actor_id = actor_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let document_result = post_json_with_actor(&client, account.clone(), &append_spec)
                .await
                .and_then(|value| {
                    parse_atelier_ckc_document_row(&value).ok_or_else(|| {
                        AppError::Parse("missing CastKit moodboard document row in save response".to_owned())
                    })
                });

            match document_result {
                Ok(document_row) => {
                    let expected_document_version_id = document_row.current_version_id.clone();
                    if let Ok(mut slot) = document_cell.lock() {
                        *slot = Some(Ok(document_row));
                    }
                    let snapshot_spec = ActorRequestSpec {
                        method: HttpMethod::Post,
                        url: format!(
                            "{base_url}/atelier/character-documents/{document_id}/moodboard/snapshots"
                        ),
                        body: Some(serde_json::json!({
                            "raw_json_text": raw_json_text,
                            "expected_document_version_id": expected_document_version_id,
                        })),
                        headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id)],
                    }
                    .with_model_operation_context(model_ops_context.as_ref());
                    let snapshot_result = post_json_with_actor(&client, account.clone(), &snapshot_spec)
                        .await
                        .and_then(|value| {
                            parse_atelier_ckc_moodboard_snapshot_row(&value).ok_or_else(|| {
                                AppError::Parse(
                                    "missing CastKit moodboard snapshot row in save response"
                                        .to_owned(),
                                )
                            })
                        })
                        .map_err(|e| e.to_string());
                    if let Ok(mut slot) = snapshot_cell.lock() {
                        *slot = Some(snapshot_result);
                    }
                }
                Err(err) => {
                    let message = err.to_string();
                    if let Ok(mut slot) = document_cell.lock() {
                        *slot = Some(Err(message.clone()));
                    }
                    if let Ok(mut slot) = snapshot_cell.lock() {
                        *slot = Some(Err(format!(
                            "CastKit moodboard snapshot save skipped because document append failed: {message}"
                        )));
                    }
                }
            }
        });
    }

    /// Pure request builder for `GET /atelier/characters/{id}/media-albums`.
    pub fn media_albums_request(&self, character_internal_id: &str) -> GetRequestSpec {
        self.media_albums_page_request(
            character_internal_id,
            0,
            CKC_ALBUM_LIST_PAGE_LIMIT,
            CKC_ALBUM_MEMBER_PREVIEW_LIMIT,
        )
    }

    /// Pure request builder for one bounded `GET /atelier/characters/{id}/media-albums` page.
    pub fn media_albums_page_request(
        &self,
        character_internal_id: &str,
        offset: i64,
        limit: i64,
        member_limit: i64,
    ) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/characters/{}/media-albums",
                self.base_url, character_internal_id
            ),
            query: vec![
                ("offset".to_owned(), offset.max(0).to_string()),
                ("limit".to_owned(), limit.max(1).to_string()),
                ("member_limit".to_owned(), member_limit.max(1).to_string()),
            ],
        }
    }

    /// Pure request builder for character-scoped CKC media album creation.
    pub fn create_media_album_request(
        &self,
        character_internal_id: &str,
        name: &str,
        notes: Option<&str>,
        sheet_version_id: Option<&str>,
        tags: &[String],
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/characters/{}/media-albums",
                self.base_url, character_internal_id
            ),
            body: Some(serde_json::json!({
                "name": name,
                "notes": notes,
                "sheet_version_id": sheet_version_id,
                "tags": tags,
            })),
        }
    }

    /// Fetch a page of CKC media albums for one character off the UI thread.
    pub fn fetch_ckc_media_album_list_page(
        &self,
        character_internal_id: &str,
        offset: i64,
        cell: AtelierCkcMediaAlbumListPageCell,
    ) {
        let spec = self.media_albums_page_request(
            character_internal_id,
            offset,
            CKC_ALBUM_LIST_PAGE_LIMIT,
            CKC_ALBUM_MEMBER_PREVIEW_LIMIT,
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &spec.query)
                .await
                .and_then(|value| parse_atelier_media_album_list_page(&value))
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Actor-attributed request builder for CKC media album creation.
    pub fn create_media_album_actor_request(
        &self,
        character_internal_id: &str,
        name: &str,
        notes: Option<&str>,
        sheet_version_id: Option<&str>,
        tags: &[String],
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.create_media_album_request(
            character_internal_id,
            name,
            notes,
            sheet_version_id,
            tags,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for fetching a page of CKC media album items.
    pub fn media_album_items_page_request(
        &self,
        collection_id: &str,
        offset: i64,
        limit: i64,
    ) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!(
                "{}/atelier/media-albums/{}/items",
                self.base_url, collection_id
            ),
            query: vec![
                ("offset".to_owned(), offset.max(0).to_string()),
                ("limit".to_owned(), limit.max(1).to_string()),
            ],
        }
    }

    /// Pure request builder for adding existing media assets to a CKC album.
    pub fn add_media_album_items_request(
        &self,
        collection_id: &str,
        asset_ids: &[String],
        source_path_ref: Option<&str>,
        source_url_ref: Option<&str>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/media-albums/{}/items",
                self.base_url, collection_id
            ),
            body: Some(serde_json::json!({
                "asset_ids": asset_ids,
                "source_path_ref": source_path_ref,
                "source_url_ref": source_url_ref,
            })),
        }
    }

    /// Actor-attributed request builder for adding existing media assets to a CKC album.
    pub fn add_media_album_items_actor_request(
        &self,
        collection_id: &str,
        asset_ids: &[String],
        source_path_ref: Option<&str>,
        source_url_ref: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.add_media_album_items_request(
            collection_id,
            asset_ids,
            source_path_ref,
            source_url_ref,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Actor-attributed request builder for unlinking one media asset from a CKC album.
    pub fn unlink_media_album_item_actor_request(
        &self,
        collection_id: &str,
        asset_id: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        ActorRequestSpec {
            method: HttpMethod::Delete,
            url: format!(
                "{}/atelier/media-albums/{}/items/{}",
                self.base_url, collection_id, asset_id
            ),
            body: None,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for editing link-scoped CKC album provenance.
    pub fn update_media_album_item_link_request(
        &self,
        collection_id: &str,
        asset_id: &str,
        source_path_ref: Option<&str>,
        source_url_ref: Option<&str>,
        clear_source_path_ref: bool,
        clear_source_url_ref: bool,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Patch,
            url: format!(
                "{}/atelier/media-albums/{}/items/{}",
                self.base_url, collection_id, asset_id
            ),
            body: Some(serde_json::json!({
                "source_path_ref": source_path_ref,
                "source_url_ref": source_url_ref,
                "clear_source_path_ref": clear_source_path_ref,
                "clear_source_url_ref": clear_source_url_ref,
            })),
        }
    }

    /// Actor-attributed request builder for editing link-scoped CKC album provenance.
    pub fn update_media_album_item_link_actor_request(
        &self,
        collection_id: &str,
        asset_id: &str,
        source_path_ref: Option<&str>,
        source_url_ref: Option<&str>,
        clear_source_path_ref: bool,
        clear_source_url_ref: bool,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.update_media_album_item_link_request(
            collection_id,
            asset_id,
            source_path_ref,
            source_url_ref,
            clear_source_path_ref,
            clear_source_url_ref,
        );
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for setting a full dense CKC album member order.
    pub fn reorder_media_album_items_request(
        &self,
        collection_id: &str,
        items: &[(String, i64)],
    ) -> RequestSpec {
        let items = items
            .iter()
            .map(|(asset_id, sort_order)| {
                serde_json::json!({
                    "asset_id": asset_id,
                    "sort_order": sort_order,
                })
            })
            .collect::<Vec<_>>();
        RequestSpec {
            method: HttpMethod::Patch,
            url: format!(
                "{}/atelier/media-albums/{}/items/reorder",
                self.base_url, collection_id
            ),
            body: Some(serde_json::json!({ "items": items })),
        }
    }

    /// Actor-attributed request builder for setting a full dense CKC album member order.
    pub fn reorder_media_album_items_actor_request(
        &self,
        collection_id: &str,
        items: &[(String, i64)],
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.reorder_media_album_items_request(collection_id, items);
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Create a character-scoped CKC media album off the UI thread.
    pub fn create_ckc_media_album(
        &self,
        character_internal_id: &str,
        name: &str,
        notes: Option<&str>,
        sheet_version_id: Option<&str>,
        tags: &[String],
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcMediaAlbumCreateCell,
    ) {
        let spec = self
            .create_media_album_actor_request(
                character_internal_id,
                name,
                notes,
                sheet_version_id,
                tags,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_media_album_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit media album row in create response".to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Fetch a page of CKC media album items off the UI thread.
    pub fn fetch_ckc_media_album_items(
        &self,
        collection_id: &str,
        offset: i64,
        limit: i64,
        cell: AtelierCkcMediaAlbumItemsCell,
    ) {
        let spec = self.media_album_items_page_request(collection_id, offset, limit);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &spec.query)
                .await
                .and_then(|value| {
                    parse_atelier_media_album_items_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit media album items row in page response".to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Link existing media assets to a CKC album off the UI thread.
    pub fn add_ckc_media_album_items(
        &self,
        collection_id: &str,
        asset_ids: &[String],
        source_path_ref: Option<&str>,
        source_url_ref: Option<&str>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcMediaAlbumItemsCell,
    ) {
        let spec = self
            .add_media_album_items_actor_request(
                collection_id,
                asset_ids,
                source_path_ref,
                source_url_ref,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_media_album_items_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit media album items row in add-items response"
                                .to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Unlink one media asset from a CKC album off the UI thread. The backend preserves the asset.
    pub fn unlink_ckc_media_album_item(
        &self,
        collection_id: &str,
        asset_id: &str,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcMediaAlbumItemsCell,
    ) {
        let spec = self
            .unlink_media_album_item_actor_request(collection_id, asset_id, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = delete_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_media_album_items_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit media album items row in unlink response".to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Edit link-scoped CKC album provenance off the UI thread.
    pub fn update_ckc_media_album_item_link(
        &self,
        collection_id: &str,
        asset_id: &str,
        source_path_ref: Option<&str>,
        source_url_ref: Option<&str>,
        clear_source_path_ref: bool,
        clear_source_url_ref: bool,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcMediaAlbumItemsCell,
    ) {
        let spec = self
            .update_media_album_item_link_actor_request(
                collection_id,
                asset_id,
                source_path_ref,
                source_url_ref,
                clear_source_path_ref,
                clear_source_url_ref,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = send_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_media_album_items_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit media album items row in link-edit response"
                                .to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Set a full dense CKC album member order off the UI thread.
    pub fn reorder_ckc_media_album_items(
        &self,
        collection_id: &str,
        items: &[(String, i64)],
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcMediaAlbumItemsCell,
    ) {
        let spec = self
            .reorder_media_album_items_actor_request(collection_id, items, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = send_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_media_album_items_row(&value).ok_or_else(|| {
                        AppError::Parse(
                            "missing CastKit media album items row in reorder response".to_owned(),
                        )
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Pure request builder for image-level CKC notes/tags.
    pub fn media_notes_tags_request(
        &self,
        asset_id: &str,
        notes: Option<&str>,
        tags: Option<&[String]>,
        review_status: Option<&str>,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!(
                "{}/atelier/media-assets/{}/notes-tags",
                self.base_url, asset_id
            ),
            body: Some(serde_json::json!({
                "notes": notes,
                "tags": tags,
                "review_status": review_status,
            })),
        }
    }

    /// Actor-attributed request builder for image-level CKC notes/tags.
    pub fn media_notes_tags_actor_request(
        &self,
        asset_id: &str,
        notes: Option<&str>,
        tags: Option<&[String]>,
        review_status: Option<&str>,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.media_notes_tags_request(asset_id, notes, tags, review_status);
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }

    /// Pure request builder for native CKC fuzzy/vector/combined search.
    pub fn ckc_search_request(
        &self,
        query: &str,
        modes: &[String],
        tags: &[String],
        character_internal_id: Option<&str>,
        collection_id: Option<&str>,
        media_asset_id: Option<&str>,
        similar_to_asset_id: Option<&str>,
        similar_to_dhash_hex: Option<&str>,
        limit: usize,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/ckc/search", self.base_url),
            body: Some(serde_json::json!({
                "query": query,
                "modes": modes,
                "tags": tags,
                "character_internal_id": character_internal_id,
                "collection_id": collection_id,
                "media_asset_id": media_asset_id,
                "similar_to_asset_id": similar_to_asset_id,
                "similar_to_dhash_hex": similar_to_dhash_hex,
                "limit": limit,
            })),
        }
    }

    /// Pure request builder for rich CKC tag-note upserts.
    pub fn ckc_tag_note_request(
        &self,
        tag_text: &str,
        scope_ref: Option<&str>,
        note: &str,
    ) -> RequestSpec {
        RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/atelier/ckc/tag-notes", self.base_url),
            body: Some(serde_json::json!({
                "tag_text": tag_text,
                "scope_ref": scope_ref,
                "note": note,
            })),
        }
    }

    /// Actor-attributed request builder for rich CKC tag-note upserts.
    pub fn ckc_tag_note_actor_request(
        &self,
        tag_text: &str,
        scope_ref: Option<&str>,
        note: &str,
        actor_id: &str,
    ) -> ActorRequestSpec {
        let spec = self.ckc_tag_note_request(tag_text, scope_ref, note);
        ActorRequestSpec {
            method: spec.method,
            url: spec.url,
            body: spec.body,
            headers: vec![(HSK_HEADER_ACTOR_ID.to_owned(), actor_id.to_owned())],
        }
    }



    /// Apply visible intake item classifications with backend actor attribution.
    pub fn apply_intake_classifications(
        &self,
        request_id: String,
        batch_id: Option<String>,
        decisions: Vec<AtelierIntakeClassificationDecision>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierIntakeClassificationCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let client_for_specs = self.clone();
        let actor = actor_id.to_owned();
        self.runtime.spawn(async move {
            let mut applied = Vec::with_capacity(decisions.len());
            let mut failed = None;
            for (index, decision) in decisions.into_iter().enumerate() {
                let spec = client_for_specs
                    .apply_intake_classification_actor_request(
                        &decision.item_id,
                        &decision.lane,
                        decision.reason.as_deref(),
                        decision.metadata,
                        &actor,
                    )
                    .with_model_operation_context(model_ops_context.as_ref());
                match post_json_with_actor(&client, account.clone(), &spec)
                    .await
                    .and_then(|value| {
                        parse_atelier_intake_classification_row(&value).ok_or_else(|| {
                            AppError::Parse(
                                "missing intake classification row in apply response".to_owned(),
                            )
                        })
                    }) {
                    Ok(row) => applied.push(row),
                    Err(err) => {
                        failed = Some(AtelierIntakeClassificationFailure {
                            item_id: decision.item_id,
                            index,
                            error: err.to_string(),
                        });
                        break;
                    }
                }
            }
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(AtelierIntakeClassificationOutcome {
                    request_id,
                    batch_id,
                    total_item_count: None,
                    applied_count: applied.len(),
                    requested_by: actor,
                    applied,
                    failed,
                });
            }
        });
    }

    /// Apply the canonical persisted item set for a batch with optional visible-row overrides.
    pub fn apply_intake_batch_classifications(
        &self,
        request_id: String,
        batch_id: String,
        default_lane: String,
        default_reason: Option<String>,
        metadata: serde_json::Value,
        overrides: Vec<AtelierIntakeClassificationDecision>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierIntakeClassificationCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let client_for_specs = self.clone();
        let actor = actor_id.to_owned();
        self.runtime.spawn(async move {
            let spec = client_for_specs
                .apply_intake_batch_classifications_actor_request(
                    &batch_id,
                    &default_lane,
                    default_reason.as_deref(),
                    metadata,
                    &overrides,
                    &actor,
                )
                .with_model_operation_context(model_ops_context.as_ref());
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_intake_batch_classification_outcome(
                        request_id.clone(),
                        &batch_id,
                        &actor,
                        &value,
                    )
                });
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(err) => AtelierIntakeClassificationOutcome {
                    request_id,
                    batch_id: Some(batch_id),
                    total_item_count: None,
                    applied_count: 0,
                    requested_by: actor,
                    applied: Vec::new(),
                    failed: Some(AtelierIntakeClassificationFailure {
                        item_id: "<batch-request>".to_owned(),
                        index: 0,
                        error: err.to_string(),
                    }),
                },
            };
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(outcome);
            }
        });
    }

    /// Load CKC characters plus each character's latest sheet version off the UI thread.
    pub fn fetch_ckc(&self, cell: AtelierCkcCell) {
        let characters_url = self.characters_request().url;
        let base_url = self.base_url.clone();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = load_atelier_ckc(&client, account.clone(), &characters_url, &base_url).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result.map_err(|e| e.to_string()));
            }
        });
    }

    /// Fetch a selected CKC identity and its actual head without the character-list cap.
    /// The captured immutable account context is reused for both authenticated GETs.
    pub fn fetch_ckc_selected_head(
        &self,
        character_internal_id: &str,
        cell: AtelierCkcSelectedHeadCell,
    ) {
        let character_spec = self.character_request(character_internal_id);
        let sheets_spec = self.sheet_versions_request(character_internal_id);
        let target = character_internal_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = async {
                let requested = uuid::Uuid::parse_str(&target).map_err(|_| {
                    AppError::Parse("Invalid selected CastKit character identity".to_owned())
                })?;
                if requested.is_nil() {
                    return Err(AppError::Parse(
                        "Invalid selected CastKit character identity".to_owned(),
                    ));
                }
                let identity = get_json(&client, account.clone(), &character_spec.url, &character_spec.query).await?;
                let character = parse_atelier_selected_character(&target, &identity)?;
                let history = get_json(&client, account.clone(), &sheets_spec.url, &sheets_spec.query).await?;
                parse_atelier_selected_sheet_head(character, &history)
            }.await.map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(if result.is_ok() && !account.as_ref().is_some_and(|context| context.is_active()) {
                    Err("Account session is no longer active".to_owned())
                } else { result });
            }
        });
    }

    /// WP-CKC MT-042: load the effective Atelier default preferences off the UI
    /// thread and deliver them into `cell` (HBR-QUIET). Fail-closed: a non-success
    /// status is delivered as an `Err`, never a fabricated default set.
    pub fn fetch_preferences(&self, cell: AtelierPreferencesCell) {
        let spec = self.preferences_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .map(|value| parse_atelier_preference_rows(&value))
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// WP-CKC MT-042 (F1/F5): persist a batch of CHANGED operator defaults
    /// sequentially (one `PUT /atelier/preferences` per entry) and deliver an
    /// [`AtelierPreferenceSaveOutcome`] into `cell`. Each entry is
    /// `(key, value, value_type)`. On the first backend error the batch stops and
    /// records the exact failing key + detail, alongside the rows that DID persist,
    /// so the panel can report which key failed and re-sync the UI from the DB.
    pub fn save_preferences(
        &self,
        entries: Vec<(String, String, String)>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierPreferenceSaveCell,
    ) {
        let planned: Vec<(String, ActorRequestSpec)> = entries
            .iter()
            .map(|(key, value, value_type)| {
                (
                    key.clone(),
                    self.set_preference_actor_request(key, value, value_type, actor_id)
                        .with_model_operation_context(model_ops_context.as_ref()),
                )
            })
            .collect();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let mut outcome = AtelierPreferenceSaveOutcome::default();
            for (key, spec) in &planned {
                match send_json_with_actor(&client, account.clone(), spec).await {
                    Ok(value) => match parse_atelier_preference_row(&value) {
                        Some(row) => outcome.saved.push(row),
                        None => {
                            outcome.failed_key = Some(key.clone());
                            outcome.error =
                                Some("missing preference row in set response".to_owned());
                            break;
                        }
                    },
                    Err(e) => {
                        outcome.failed_key = Some(key.clone());
                        outcome.error = Some(e.to_string());
                        break;
                    }
                }
            }
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(outcome);
            }
        });
    }

    /// WP-CKC MT-042: reset one operator default to its registry default off the
    /// UI thread and deliver the resulting effective row into `cell`.
    pub fn reset_preference(
        &self,
        key: &str,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierPreferenceMutationCell,
    ) {
        let spec = self
            .reset_preference_actor_request(key, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = send_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_preference_row(&value).ok_or_else(|| {
                        AppError::Parse("missing preference row in reset response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    pub fn dispatch_model_operation_state(
        &self,
        request_id: u64,
        thread_id: &str,
        cell: AtelierModelOperationCell,
    ) {
        let spec = self.model_operation_state_request(thread_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &spec.query)
                .await
                .and_then(|value| {
                    parse_atelier_model_operation_state_row(&value)
                        .map(AtelierModelOperationResult::State)
                        .ok_or_else(|| {
                            AppError::Parse("missing model-operation state row".to_owned())
                        })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    pub fn dispatch_model_operation_claim_lease(
        &self,
        request_id: u64,
        thread_id: &str,
        executor_kind: &str,
        session_id: &str,
        claim_mode: &str,
        ttl_seconds: i64,
        linked_work_packet_id: &str,
        linked_micro_task_id: &str,
        actor_id: &str,
        cell: AtelierModelOperationCell,
    ) {
        let spec = self.model_operation_claim_lease_actor_request(
            thread_id,
            executor_kind,
            session_id,
            claim_mode,
            ttl_seconds,
            linked_work_packet_id,
            linked_micro_task_id,
            actor_id,
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_model_operation_lease_row(&value)
                        .map(AtelierModelOperationResult::Lease)
                        .ok_or_else(|| {
                            AppError::Parse("missing model-operation lease row".to_owned())
                        })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    pub fn dispatch_model_operation_release_lease(
        &self,
        request_id: u64,
        claim_id: &str,
        session_id: &str,
        actor_id: &str,
        cell: AtelierModelOperationCell,
    ) {
        let spec = self.model_operation_release_lease_actor_request(claim_id, session_id, actor_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_model_operation_lease_row(&value)
                        .map(AtelierModelOperationResult::Lease)
                        .ok_or_else(|| {
                            AppError::Parse("missing model-operation release row".to_owned())
                        })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    pub fn dispatch_model_operation_action_receipt(
        &self,
        request_id: u64,
        spec: ActorRequestSpec,
        cell: AtelierModelOperationCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_model_operation_action_receipt_row(&value)
                        .map(AtelierModelOperationResult::ActionReceipt)
                        .ok_or_else(|| {
                            AppError::Parse("missing model-operation action receipt row".to_owned())
                        })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    /// Create a CKC character with backend actor attribution.
    pub fn create_ckc_character(
        &self,
        public_id: &str,
        display_name: &str,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcCreateCell,
    ) {
        let spec = self
            .create_character_with_default_sheet_actor_request(public_id, display_name, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_character_row(&value).ok_or_else(|| {
                        AppError::Parse("missing character row in create response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Load the bundled CKC v2.00 full character-sheet template off the UI thread.
    pub fn fetch_ckc_template(&self, cell: AtelierCkcTemplateCell) {
        let spec = self.default_sheet_template_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .and_then(|value| {
                    parse_atelier_sheet_template_row(&value).ok_or_else(|| {
                        AppError::Parse("missing CastKit sheet template row".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Load the bundled CKC short/SFW-safe field subset off the UI thread.
    pub fn fetch_ckc_safe_subset(&self, cell: AtelierCkcSafeSubsetCell) {
        let spec = self.safe_sheet_subset_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .and_then(|value| {
                    parse_atelier_safe_subset_row(&value).ok_or_else(|| {
                        AppError::Parse("missing CastKit safe subset row".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Append a guarded CKC sheet version with backend actor attribution.
    pub fn append_ckc_sheet_version(
        &self,
        character_internal_id: &str,
        raw_text: &str,
        expected_parent_version_id: Option<&str>,
        tool: Option<&str>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcAppendCell,
    ) {
        let spec = self
            .append_sheet_version_actor_request(
                character_internal_id,
                raw_text,
                expected_parent_version_id,
                tool,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_sheet_version_row(&value).ok_or_else(|| {
                        AppError::Parse("missing sheet version row in append response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Import raw CKC sheet text as a guarded append-only version.
    pub fn import_ckc_sheet_version(
        &self,
        character_internal_id: &str,
        raw_text: &str,
        expected_parent_version_id: Option<&str>,
        tool: Option<&str>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcImportCell,
    ) {
        let spec = self
            .import_sheet_version_actor_request(
                character_internal_id,
                raw_text,
                expected_parent_version_id,
                tool,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_sheet_version_row(&value).ok_or_else(|| {
                        AppError::Parse("missing sheet version row in import response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Export the current CKC sheet version as deterministic txt/json content.
    pub fn export_ckc_sheet_version(
        &self,
        version_id: &str,
        format: &str,
        cell: AtelierCkcExportCell,
    ) {
        let spec = self.export_sheet_version_request(version_id, format);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .and_then(|value| {
                    parse_atelier_sheet_export_row(&value).ok_or_else(|| {
                        AppError::Parse("missing CastKit sheet export row".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Export the current Posekit state through the backend Rust generator and ArtifactStore writer.
    /// Pure request builder for `GET /atelier/media-assets/{asset_id}/bytes` (MT-043 Posekit source
    /// image). `asset_id` is a media-asset UUID string (the `PoseRig.source_asset_id` the Posekit left
    /// viewport resolves from `atelier://media/<uuid>`). Kept as a pure builder so a unit test can assert
    /// the exact URL without a live backend, matching the other `*_request` builders.
    pub fn media_asset_bytes_request(&self, asset_id: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/media-assets/{}/bytes", self.base_url, asset_id),
            query: vec![],
        }
    }

    /// Pure request builder for `GET /atelier/posekit/openpose-png/bytes?artifact_ref=...` (MT-050
    /// exported OpenPose PNG bytes). `artifact_ref` is the `png_artifact_ref` returned by the backend
    /// Posekit export. The backend route is Posekit-specific and fail-closed; this builder only handles
    /// deterministic URL/query construction for tests and the off-thread fetcher.
    pub fn posekit_openpose_png_bytes_request(&self, artifact_ref: &str) -> GetRequestSpec {
        GetRequestSpec {
            method: HttpMethod::Get,
            url: format!("{}/atelier/posekit/openpose-png/bytes", self.base_url),
            query: vec![("artifact_ref".to_owned(), artifact_ref.to_owned())],
        }
    }

    /// Fetch the raw source-image bytes for a media asset off-thread and deliver them into `cell`. On
    /// success the cell carries `(request_id, Ok(bytes))`; on any transport/status failure it carries
    /// `(request_id, Err(detail))` so the Posekit viewport keeps its explicit empty/error state rather
    /// than a fabricated placeholder. Follows the MT-020 off-thread shape: spawn on the app runtime,
    /// never block the egui render thread (HBR-QUIET).
    pub fn fetch_media_asset_bytes(
        &self,
        asset_id: &str,
        request_id: u64,
        cell: AtelierPoseSourceBytesCell,
    ) {
        let spec = self.media_asset_bytes_request(asset_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_bytes(&client, account.clone(), &spec.url, &spec.query)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((request_id, result));
            }
        });
    }

    /// Fetch the literal exported OpenPose PNG ArtifactStore bytes off-thread and deliver them into
    /// `cell`. Same delivery shape as source-image bytes so the egui render path remains non-blocking
    /// and stale responses can be ignored by request id.
    pub fn fetch_posekit_openpose_png_bytes(
        &self,
        artifact_ref: &str,
        request_id: u64,
        cell: AtelierPoseSourceBytesCell,
    ) {
        let spec = self.posekit_openpose_png_bytes_request(artifact_ref);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_bytes(&client, account.clone(), &spec.url, &spec.query)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((request_id, result));
            }
        });
    }

    pub fn export_posekit_openpose(
        &self,
        source_ref: &str,
        yaw_deg: f32,
        pitch_deg: f32,
        zoom: f32,
        include_face: bool,
        include_body: bool,
        include_hands: bool,
        rig_id: Option<&str>,
        marker_edits: Vec<serde_json::Value>,
        framing: serde_json::Value,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        request_id: u64,
        cell: AtelierPosekitExportCell,
    ) {
        let spec = self
            .posekit_openpose_export_actor_request(
                source_ref,
                yaw_deg,
                pitch_deg,
                zoom,
                include_face,
                include_body,
                include_hands,
                rig_id,
                &marker_edits,
                &framing,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_posekit_export_row(&value)
                        .ok_or_else(|| AppError::Parse("missing Posekit export row".to_owned()))
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    /// Export a native contact sheet through the backend Rust generator and ArtifactStore writer.
    pub fn export_contact_sheet(
        &self,
        source_kind: &str,
        source_ref: &str,
        rows: usize,
        columns: usize,
        dpi: usize,
        include_labels: bool,
        thumbnail_fit: &str,
        output_path: Option<&str>,
        items: Vec<AtelierContactSheetItem>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        request_id: u64,
        cell: AtelierContactSheetExportCell,
    ) {
        let spec = self
            .contact_sheet_export_actor_request(
                source_kind,
                source_ref,
                rows,
                columns,
                dpi,
                include_labels,
                thumbnail_fit,
                output_path,
                &items,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_contact_sheet_export_row(&value).ok_or_else(|| {
                        AppError::Parse("missing contact sheet export row".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    /// Run native Facial-derived analysis for the canonical persisted item set of one intake batch.
    pub fn analyze_ingest_facial(
        &self,
        batch_id: &str,
        profile: &str,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        request_id: u64,
        cell: AtelierFacialIngestAnalysisCell,
    ) {
        let spec = self
            .facial_ingest_analysis_actor_request(batch_id, profile, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_facial_ingest_analysis_row(&value).ok_or_else(|| {
                        AppError::Parse("missing Facial Ingest analysis row".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    /// Load the self-describing Facial feature/command-route registry off the UI thread
    /// (`GET /atelier/facial/features`). Delivers the parsed [`AtelierFacialFeatureListRow`] (feature
    /// count + capability families + command routes) so a no-context model can inspect which Facial
    /// capabilities are live before driving any command. Never fabricates a registry on failure.
    pub fn load_facial_features(&self, request_id: u64, cell: AtelierFacialFeatureListCell) {
        let spec = self.facial_features_request();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &spec.query)
                .await
                .and_then(|value| {
                    parse_atelier_facial_feature_list_row(&value).ok_or_else(|| {
                        AppError::Parse("missing Facial feature registry row".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    pub fn import_prompt_feedback(
        &self,
        project_id: &str,
        source_system: &str,
        adapter_id: &str,
        source_iteration_id: Option<&str>,
        rows: serde_json::Value,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        request_id: u64,
        cell: AtelierPromptFeedbackImportCell,
    ) {
        let spec = self
            .prompt_feedback_import_actor_request(
                project_id,
                source_system,
                adapter_id,
                source_iteration_id,
                rows,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| parse_atelier_prompt_feedback_import_row(&value))
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    pub fn fetch_prompt_feedback_cases(
        &self,
        project_id: Option<&str>,
        segment: Option<&str>,
        cell_filter: Option<&str>,
        render_stack: Option<&str>,
        limit: Option<i64>,
        request_id: u64,
        cell: AtelierPromptFeedbackImportCell,
    ) {
        let spec = self.prompt_feedback_cases_request(
            project_id,
            segment,
            cell_filter,
            render_stack,
            limit,
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &spec.query)
                .await
                .and_then(|value| {
                    parse_atelier_prompt_feedback_case_rows(&value).map(|cases| {
                        AtelierPromptFeedbackImportRow {
                            imported_count: cases.len() as i64,
                            cases,
                            seed_rule_pack: AtelierPromptFeedbackRulePackRow {
                                rule_pack_id: String::new(),
                                version: 0,
                                title: String::new(),
                                content_hash: String::new(),
                            },
                        }
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    pub fn rewrite_prompt_feedback_case(
        &self,
        case_id: &str,
        rule_pack_id: &str,
        rule_pack_version: Option<i32>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        request_id: u64,
        cell: AtelierPromptFeedbackRewriteCell,
    ) {
        let spec = self
            .prompt_feedback_rewrite_actor_request(
                case_id,
                rule_pack_id,
                rule_pack_version,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| parse_atelier_prompt_feedback_rewrite_row(&value))
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    pub fn export_prompt_feedback(
        &self,
        rule_pack_id: &str,
        rule_pack_version: Option<i32>,
        case_ids: &[String],
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        request_id: u64,
        cell: AtelierPromptFeedbackExportCell,
    ) {
        let spec = self
            .prompt_feedback_export_actor_request(
                rule_pack_id,
                rule_pack_version,
                case_ids,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| parse_atelier_prompt_feedback_export_row(&value))
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    /// Dispatch ONE prebuilt Facial review command [`ActorRequestSpec`] (session/claim/decision/status/
    /// montage/export) off the UI thread and deliver the shared command-response envelope. The panel
    /// builds the spec with the matching `facial_review_*_actor_request` builder (so the exact verified
    /// route + actor header + body are asserted in the builder tests), then hands it here. A parsed
    /// command *outcome* envelope delivers `Ok(row)` with `status` one of succeeded/degraded/blocked/
    /// error and a durable `receipt_ref` (MT-055: every post-context review command failure is
    /// parser-visible with a read-backable receipt and recovery_hint rather than a scraped error).
    /// `Err(detail)` is a transport/parse failure, including the pre-context HTTP 4xx cases (missing
    /// actor header, bad body, unresolvable artifact ref).
    pub fn dispatch_facial_review_command(
        &self,
        spec: ActorRequestSpec,
        request_id: u64,
        cell: AtelierFacialCommandCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| parse_atelier_facial_command_response_row(&value))
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((request_id, result));
            }
        });
    }

    /// Load active reusable artifacts for one CKC sheet version.
    pub fn fetch_ckc_sheet_artifact_links(
        &self,
        version_id: &str,
        cell: AtelierCkcSheetArtifactLinksCell,
    ) {
        let spec = self.sheet_artifact_links_request(version_id);
        let version_id = version_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = match get_json(&client, account.clone(), &spec.url, &[]).await {
                Ok(value) => parse_atelier_sheet_artifact_link_rows(&value),
                Err(err) => Err(err),
            }
            .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((version_id, result));
            }
        });
    }

    /// Attach a reusable artifact ref to a CKC sheet version.
    pub fn attach_ckc_sheet_artifact_link(
        &self,
        version_id: &str,
        artifact_kind: &str,
        artifact_ref: &str,
        manifest_ref: Option<&str>,
        source_ref: Option<&str>,
        label: Option<&str>,
        reuse_role: Option<&str>,
        metadata: serde_json::Value,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcSheetArtifactLinksCell,
    ) {
        let spec = self
            .attach_sheet_artifact_link_actor_request(
                version_id,
                artifact_kind,
                artifact_ref,
                manifest_ref,
                source_ref,
                label,
                reuse_role,
                metadata,
                actor_id,
            )
            .with_model_operation_context(model_ops_context.as_ref());
        let list_spec = self.sheet_artifact_links_request(version_id);
        let version_id = version_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = match post_json_with_actor(&client, account.clone(), &spec).await {
                Ok(_) => fetch_atelier_sheet_artifact_links(&client, account.clone(), &list_spec.url).await,
                Err(err) => Err(err),
            }
            .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((version_id, result));
            }
        });
    }

    /// Soft-detach a reusable CKC sheet artifact link, then reload the sheet-version link list.
    pub fn detach_ckc_sheet_artifact_link(
        &self,
        sheet_version_id: &str,
        link_id: &str,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcSheetArtifactLinksCell,
    ) {
        let spec = self
            .detach_sheet_artifact_link_actor_request(link_id, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let list_spec = self.sheet_artifact_links_request(sheet_version_id);
        let sheet_version_id = sheet_version_id.to_owned();
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = match delete_json_with_actor(&client, account.clone(), &spec).await {
                Ok(_) => fetch_atelier_sheet_artifact_links(&client, account.clone(), &list_spec.url).await,
                Err(err) => Err(err),
            }
            .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((sheet_version_id, result));
            }
        });
    }

    /// Load prior values for one exact CKC Field ID.
    pub fn fetch_ckc_field_suggestions(
        &self,
        field_id: &str,
        limit: usize,
        cell: AtelierCkcFieldSuggestionsCell,
    ) {
        let spec = self.field_suggestions_request(field_id, limit);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = get_json(&client, account.clone(), &spec.url, &[])
                .await
                .map(|value| {
                    value
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .filter_map(parse_atelier_sheet_field_suggestion_row)
                        .collect::<Vec<_>>()
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Save image-level CKC notes/tags off the UI thread.
    pub fn save_ckc_media_notes_tags(
        &self,
        asset_id: &str,
        notes: Option<&str>,
        tags: Option<&[String]>,
        review_status: Option<&str>,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcMediaNotesCell,
    ) {
        let spec = self
            .media_notes_tags_actor_request(asset_id, notes, tags, review_status, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_media_notes_tags_row(&value).ok_or_else(|| {
                        AppError::Parse("missing media notes/tags row in save response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Run CKC fuzzy/vector/combined search off the UI thread.
    pub fn search_ckc(
        &self,
        query: &str,
        modes: &[String],
        tags: &[String],
        character_internal_id: Option<&str>,
        collection_id: Option<&str>,
        media_asset_id: Option<&str>,
        similar_to_asset_id: Option<&str>,
        similar_to_dhash_hex: Option<&str>,
        limit: usize,
        cell: AtelierCkcSearchCell,
    ) {
        let spec = self.ckc_search_request(
            query,
            modes,
            tags,
            character_internal_id,
            collection_id,
            media_asset_id,
            similar_to_asset_id,
            similar_to_dhash_hex,
            limit,
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = match spec.body.as_ref() {
                Some(body) => post_json(&client, account.clone(), &spec.url, body)
                    .await
                    .and_then(|value| {
                        parse_atelier_ckc_search_response(&value).ok_or_else(|| {
                            AppError::Parse("missing CastKit search response".to_owned())
                        })
                    }),
                None => Err(AppError::Parse(
                    "CastKit search request missing JSON body".to_owned(),
                )),
            }
            .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }

    /// Save a rich CKC tag note off the UI thread.
    pub fn save_ckc_tag_note(
        &self,
        tag_text: &str,
        scope_ref: Option<&str>,
        note: &str,
        actor_id: &str,
        model_ops_context: Option<ModelOperationContext>,
        cell: AtelierCkcTagNoteCell,
    ) {
        let spec = self
            .ckc_tag_note_actor_request(tag_text, scope_ref, note, actor_id)
            .with_model_operation_context(model_ops_context.as_ref());
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.spawn(async move {
            let result = post_json_with_actor(&client, account.clone(), &spec)
                .await
                .and_then(|value| {
                    parse_atelier_ckc_tag_note_row(&value).ok_or_else(|| {
                        AppError::Parse("missing CastKit tag note row in save response".to_owned())
                    })
                })
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(result);
            }
        });
    }
}


#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineProfileSnapshotV1 {
    pub profile: handshake_dexterity::EngineProfile,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineProfileIdentityV1 {
    pub profile_id: String,
    pub revision: u64,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineProfileDefinitionV1 {
    pub profile_id: String,
    pub revisions: Vec<EngineProfileSnapshotV1>,
    pub head_generation: u64,
    pub tombstoned: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineProfileRegistryV1 {
    pub registry_generation: u64,
    pub profiles: Vec<EngineProfileDefinitionV1>,
    pub active_generation: u64,
    pub active: Option<EngineProfileIdentityV1>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum EngineProfileMutationV1 {
    Create { snapshot: EngineProfileSnapshotV1 },
    NewRevision {
        expected_head: EngineProfileIdentityV1,
        expected_head_generation: u64,
        snapshot: EngineProfileSnapshotV1,
    },
    Tombstone {
        expected_head: EngineProfileIdentityV1,
        expected_head_generation: u64,
    },
    Activate {
        expected_head: EngineProfileIdentityV1,
        expected_head_generation: u64,
    },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineProfileMutationRequestV1 {
    pub request_id: uuid::Uuid,
    pub reason: String,
    pub expected_registry_generation: u64,
    pub expected_active_generation: u64,
    pub mutation: EngineProfileMutationV1,
}

pub type EngineProfileRegistryCell =
    Arc<Mutex<Option<Result<EngineProfileRegistryV1, String>>>>;

impl ModelRuntimeRegistryClient {
    pub fn fetch_engine_profiles(&self, workspace_id: &str, cell: EngineProfileRegistryCell) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let url = format!("{}/workspaces/{}/engine-profiles",
            self.base_url, encode_path_segment(workspace_id));
        self.runtime.spawn(async move {
            let result = authenticated_json_expect_success(
                &client, account, "GET",
                client.get(&url).timeout(Duration::from_secs(5)),
            ).await
                .and_then(|value| serde_json::from_value(value)
                    .map_err(|error| AppError::Parse(error.to_string())))
                .map_err(|_| "Engine profile registry could not be loaded.".to_owned());
            if let Ok(mut slot) = cell.lock() { *slot = Some(result); }
        });
    }

    pub fn mutate_engine_profiles(
        &self,
        workspace_id: &str,
        request: &EngineProfileMutationRequestV1,
        cell: EngineProfileRegistryCell,
    ) {
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let url = format!("{}/workspaces/{}/engine-profiles",
            self.base_url, encode_path_segment(workspace_id));
        let request = request.clone();
        self.runtime.spawn(async move {
            let result = authenticated_json_expect_success(
                &client, account, "POST",
                client.post(&url).timeout(Duration::from_secs(5)).json(&request),
            ).await
                .and_then(|value| serde_json::from_value(value)
                    .map_err(|error| AppError::Parse(error.to_string())))
                .map_err(|_| "Engine profile change was not accepted. Refresh before retrying."
                    .to_owned());
            if let Ok(mut slot) = cell.lock() { *slot = Some(result); }
        });
    }
}

#[cfg(test)]
mod atelier_canvas_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    /// A backend that remembers what was created: every request line, the note blocks and the placements.
    #[derive(Default)]
    struct Stored {
        requests: Vec<String>,
        notes: Vec<serde_json::Value>,
        placements: Vec<serde_json::Value>,
    }

    fn serve() -> (String, Arc<Mutex<Stored>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let stored = Arc::new(Mutex::new(Stored::default()));
        let state = Arc::clone(&stored);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.expect("accept"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("request line");
                let request = line.trim_end().trim_end_matches(" HTTP/1.1").to_owned();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).expect("header");
                    if header == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().expect("content length");
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("body");
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let mut state = state.lock().unwrap();
                let imports = state
                    .requests
                    .iter()
                    .filter(|seen| seen.ends_with("/loom/import"))
                    .count();
                let reply = if request.ends_with("/loom/import") {
                    serde_json::json!({ "block_id": "block-1", "dedup_hit": imports > 0 })
                } else if request.contains("/loom/views/all?") {
                    serde_json::json!({ "view_type": "all", "blocks": state.notes })
                } else if request.starts_with("POST ") && request.ends_with("/loom/blocks") {
                    state.notes.push(body.clone());
                    body
                } else if request.ends_with("/placements") {
                    let placement = serde_json::json!({
                        "placement_id": format!("placement-{}", state.placements.len() + 1),
                        "placed_block_id": body["placed_block_id"],
                        "x": body["x"], "y": body["y"], "w": body["w"], "h": body["h"],
                    });
                    state.placements.push(placement.clone());
                    placement
                } else if request.ends_with("/canvas-boards/canvas") {
                    serde_json::json!({ "placements": state.placements })
                } else {
                    serde_json::json!({})
                };
                state.requests.push(request);
                let reply = reply.to_string();
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (base, stored)
    }

    /// Drop the same item twice through the production spawn path.
    fn drop_twice(base: &str, item: &crate::interop::AtelierRef) -> [CreatedCanvasPlacement; 2] {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build multi-thread runtime");
        let client = CanvasBoardClient::new(base, runtime.handle().clone())
            .with_authenticated_context(Some(crate::local_account::mock_account_context(base)));
        [(), ()].map(|()| {
            let cell: CanvasBoardCreateCell = Arc::new(Mutex::new(None));
            client.resolve_atelier_and_place(
                "ws",
                "canvas",
                item,
                40.0,
                40.0,
                200.0,
                120.0,
                Arc::clone(&cell),
            );
            for _ in 0..500 {
                if let Some(result) = cell.lock().unwrap().take() {
                    return result.expect("the item reaches the canvas");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no canvas delivery within five seconds");
        })
    }

    #[test]
    fn atelier_item_without_a_block_lands_on_the_canvas_and_stays_one_block_at_the_second_drop() {
        let (base, stored) = serve();
        let file = tempfile::NamedTempFile::new().expect("source file");
        std::fs::write(file.path(), b"\x89PNG\r\n\x1a\n").expect("write image signature");
        let item = crate::interop::AtelierRef::new(
            "item-1",
            crate::interop::AtelierItemKind::Media,
            "sunset.png",
        )
        .with_source_path(file.path().to_string_lossy());

        let [first, second] = drop_twice(&base, &item);

        assert_eq!(first.placed_block_id, "block-1");
        assert!(first.created_by_request);
        assert_eq!(second.placement_id, first.placement_id);
        assert!(!second.created_by_request);
        let stored = stored.lock().unwrap();
        assert_eq!(stored.placements.len(), 1);
        assert!(stored
            .requests
            .iter()
            .any(|request| request == "PUT /atelier/intake/items/item-1/loom-projection"));
    }

    /// A missing block, or a second create of one id, answers 403 and ends the session, so the card
    /// lookup must go through the note list.
    #[test]
    fn atelier_character_placed_twice_is_one_card() {
        let (base, stored) = serve();
        let item = crate::interop::AtelierRef::new(
            "atelier://character/char-1",
            crate::interop::AtelierItemKind::Character,
            "Aria",
        );

        let [first, second] = drop_twice(&base, &item);

        assert_eq!(second.placement_id, first.placement_id);
        let stored = stored.lock().unwrap();
        assert_eq!(stored.notes.len(), 1);
        assert_eq!(stored.placements.len(), 1);
        assert_eq!(
            stored.notes[0]["title"],
            "Character: Aria (atelier://character/char-1)"
        );
        assert!(!stored
            .requests
            .iter()
            .any(|request| request.starts_with("GET /workspaces/ws/loom/blocks/")));
    }
}
