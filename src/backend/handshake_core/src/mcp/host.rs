//! The MCP client of one mounted backend. A workflow job names a configured server and one of its
//! listed tools; the host starts the server inside the sandbox when the first job needs it, calls
//! the tool through the Tool Gate, keeps the state of every request and ends what it started.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::client::McpClientHealth;
use super::config::{FileMcpServerStore, McpNetworkAccess, McpServerConfig, McpServerStore};
use super::errors::{McpError, McpResult};
use super::fr_events;
use super::gate::{
    canonical_mcp_tool_id, ConsentDecision, ConsentProvider, GateConfig, GatedMcpClient,
    McpContext, ToolPolicy, ToolRegistryEntry, ToolTransportBindings,
};
use super::transport::server_process::{
    McpServerObserver, McpServerProcessState, McpServerProcessStatus, ServerProcessTransport,
};
use super::transport::{DispatchCheck, McpConnectionState, McpLimits};
use crate::bundles::redactor::SecretRedactor;
use crate::bundles::schemas::RedactionMode;
use crate::capabilities::CapabilityRegistry;
use crate::diagnostics::{
    DiagnosticActor, DiagnosticInput, DiagnosticSeverity, DiagnosticSource, DiagnosticSurface,
    DiagnosticsStore, LinkConfidence,
};
use crate::flight_recorder::FlightRecorder;
use crate::process_ledger::{LedgerBatcher, ProcessReclaimRuntime, ReclaimResourceScope};
use crate::sandbox::{AdapterId, SandboxAdapter, HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID};
use crate::storage::surreal::resource_authority::{
    AuthorizationRequest, RecordUserScope, ResourceKind,
};
use crate::storage::surreal::SurrealStorage;
use crate::storage::{AiJob, JobState};
use crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution;
use crate::AppState;

/// The protocol of a `workflow_run` job that calls one MCP tool.
pub const MCP_TOOL_CALL_PROTOCOL_ID: &str = "mcp_tool_call_v1";
const MAX_REQUEST_RECORDS: usize = 256;
const CONSENT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpRequestState {
    Running,
    Completed,
    Failed,
    /// The local time limit passed. The server may still carry the request out.
    TimedOut,
    /// The server was asked to stop. Whether it did is not known.
    CancelRequested,
    /// The request was sent and no answer can arrive.
    OutcomeUnknown,
}

#[derive(Clone, Debug, Serialize)]
pub struct McpRequestRecord {
    pub request_id: Uuid,
    pub job_id: Uuid,
    pub server_id: String,
    pub tool: String,
    pub state: McpRequestState,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// The inputs of a tool call job. A job cannot name a program, its arguments or its environment.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct McpToolCallInputs {
    server_id: String,
    tool: String,
    #[serde(default)]
    arguments: Option<Value>,
}

/// Who runs the job, as the workflow engine authenticated it.
pub(crate) struct McpCaller {
    pub(crate) account_id: String,
    pub(crate) access_space_id: String,
    pub(crate) workspace_id: String,
    /// Asked again right before the call is sent.
    pub(crate) recheck: DispatchCheck,
}

/// Refuses a call when, while it waited to be sent, the login ended or the grant that the job was
/// started under stopped allowing the same action on the same workspace.
pub(crate) fn grant_recheck(
    surreal: SurrealStorage,
    registry: Arc<CapabilityRegistry>,
    scope: RecordUserScope,
) -> DispatchCheck {
    Arc::new(
        move || -> Pin<Box<dyn Future<Output = McpResult<()>> + Send>> {
            let surreal = surreal.clone();
            let registry = Arc::clone(&registry);
            let scope = scope.clone();
            Box::pin(async move {
                let denied = || {
                    McpError::CapabilityDenied(
                        "the grant of this job no longer allows the call".to_string(),
                    )
                };
                let decision = surreal
                    .authorize_profiled_resource(
                        &registry,
                        AuthorizationRequest {
                            session_token: scope.session_token.clone(),
                            channel_binding_hash: scope.channel_binding_hash.clone(),
                            capability_id: scope.capability_id.clone(),
                            resource_kind: ResourceKind::Workspace,
                            external_resource_id: scope.workspace_id.clone().ok_or_else(denied)?,
                            action: scope.action,
                        },
                    )
                    .await
                    .map_err(|_| denied())?;
                // The job stays bound to the grant it was started under.
                if decision.session_id == scope.session_id
                    && decision.resource_id == scope.resource_id
                    && scope.grant_id.as_ref() == Some(&decision.grant_id)
                {
                    Ok(())
                } else {
                    Err(denied())
                }
            })
        },
    )
}

pub(crate) struct McpJobOutcome {
    pub(crate) state: JobState,
    pub(crate) status_reason: String,
    pub(crate) output: Option<Value>,
    pub(crate) error_message: Option<String>,
}

impl McpJobOutcome {
    fn failed(reason: &str, message: impl Into<String>) -> Self {
        Self {
            state: JobState::Failed,
            status_reason: reason.to_string(),
            output: None,
            error_message: Some(message.into()),
        }
    }
}

/// Where the workflow engine finds the host of the mounted backend.
#[derive(Clone, Default)]
pub struct McpHostSlot(Arc<std::sync::OnceLock<Arc<McpHost>>>);

impl McpHostSlot {
    pub fn mount(&self, host: Arc<McpHost>) {
        // One backend mount has one host; a second one is dropped before it started anything.
        let _ = self.0.set(host);
    }

    pub(crate) fn get(&self) -> Option<&Arc<McpHost>> {
        self.0.get()
    }
}

impl std::fmt::Debug for McpHostSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("McpHostSlot")
            .field(&self.0.get().is_some())
            .finish()
    }
}

struct ServerSlot {
    observer: Arc<McpServerObserver>,
    /// Held while a server is started or stopped.
    start: tokio::sync::Mutex<()>,
    running: Mutex<Option<(McpServerConfig, Arc<GatedMcpClient>)>>,
}

struct TrackedRequest {
    record: McpRequestRecord,
    cancel: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct McpHost {
    store: Arc<dyn McpServerStore>,
    flight_recorder: Arc<dyn FlightRecorder>,
    diagnostics: Arc<dyn DiagnosticsStore>,
    capability_registry: Arc<CapabilityRegistry>,
    adapter: Option<Arc<dyn SandboxAdapter>>,
    ledger: LedgerBatcher,
    scope: ReclaimResourceScope,
    servers: Mutex<HashMap<String, Arc<ServerSlot>>>,
    requests: Mutex<VecDeque<TrackedRequest>>,
    /// The jobs a person stopped, so that a call tracked after the stop is stopped too. Locked only while
    /// `requests` is held.
    stopped_jobs: Mutex<HashSet<Uuid>>,
    closed: AtomicBool,
}

impl McpHost {
    /// Nothing is started here. `None` when the mounted scope cannot own processes.
    pub fn production(
        state: &AppState,
        process_runtime: &ProcessReclaimRuntime,
        scope: &ExactResourceScopeAttribution,
    ) -> Option<Arc<Self>> {
        let scope = match ReclaimResourceScope::from_exact(scope) {
            Ok(scope) => scope,
            Err(error) => {
                tracing::error!(target: "handshake_core::mcp", %error, "MCP host not created");
                return None;
            }
        };
        Some(Arc::new(Self {
            store: Arc::new(FileMcpServerStore::from_environment()),
            flight_recorder: state.flight_recorder.clone(),
            diagnostics: state.diagnostics.clone(),
            capability_registry: state.capability_registry.clone(),
            adapter: process_runtime
                .sandbox_registry()
                .get(&AdapterId::new(HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID)),
            ledger: process_runtime.ledger().ledger(),
            scope,
            servers: Mutex::new(HashMap::new()),
            requests: Mutex::new(VecDeque::new()),
            stopped_jobs: Mutex::default(),
            closed: AtomicBool::new(false),
        }))
    }

    fn owns(&self, account_id: &str, access_space_id: &str) -> bool {
        Uuid::parse_str(account_id).ok() == Some(self.scope.account_uuid)
            && Uuid::parse_str(access_space_id).ok() == Some(self.scope.access_space_uuid)
    }

    pub(crate) async fn run_tool_call(
        self: &Arc<Self>,
        job: &AiJob,
        workflow_run_id: Uuid,
        caller: McpCaller,
    ) -> McpJobOutcome {
        if !self.owns(&caller.account_id, &caller.access_space_id)
            || caller.workspace_id != self.scope.workspace_id
        {
            return McpJobOutcome::failed("mcp_denied", "HSK-403-PROTECTED-RESOURCE");
        }
        let Some(inputs) = job
            .job_inputs
            .clone()
            .and_then(|inputs| serde_json::from_value::<McpToolCallInputs>(inputs).ok())
        else {
            return McpJobOutcome::failed(
                "invalid_job_contract",
                "job_inputs takes server_id, tool and arguments only",
            );
        };
        let config = match self.store.load() {
            Ok(servers) => servers.into_iter().find(|s| s.id == inputs.server_id),
            Err(error) => return McpJobOutcome::failed("mcp_configuration", error.to_string()),
        };
        let Some(config) = config else {
            return McpJobOutcome::failed("unknown_server", "no such MCP server is configured");
        };
        if !config.tools.iter().any(|tool| tool.name == inputs.tool) {
            return McpJobOutcome::failed("unknown_tool", "the tool is not listed for this server");
        }
        let granted = match self
            .capability_registry
            .profile_by_id(&job.capability_profile_id)
        {
            Ok(profile) => profile.allowed.clone(),
            Err(error) => return McpJobOutcome::failed("capability_denied", error.to_string()),
        };

        let request_id = Uuid::now_v7();
        let cancel = self.track(McpRequestRecord {
            request_id,
            job_id: job.job_id,
            server_id: config.id.clone(),
            tool: inputs.tool.clone(),
            state: McpRequestState::Running,
            started_at: Utc::now(),
            finished_at: None,
        });
        // A caller that goes away while the call waits leaves a cancellation request behind.
        let abandoned = FinishOnDrop {
            host: self,
            request_id,
        };

        // In its own task, so that a caller that goes away never abandons a start half done.
        let host = Arc::clone(self);
        let start_config = config.clone();
        let started =
            tokio::spawn(async move { host.client_for(start_config).await }).await;
        let client = match started {
            Ok(Ok(client)) => client,
            Ok(Err(error)) => {
                self.finish(request_id, McpRequestState::Failed);
                return self.failure(job.job_id, &error);
            }
            Err(error) => {
                self.finish(request_id, McpRequestState::Failed);
                return McpJobOutcome::failed("mcp_server_start", error.to_string());
            }
        };

        let context = McpContext {
            job_id: Some(job.job_id),
            trace_id: job.trace_id,
            session_id: None,
            task_id: None,
            workflow_run_id: Some(workflow_run_id.to_string()),
            granted_capabilities: granted,
            access_mode: job.access_mode.clone(),
            human_consent_obtained: false,
            agentic_mode_enabled: false,
            allowed_roots: config
                .read_paths
                .iter()
                .chain(&config.write_paths)
                .cloned()
                .collect(),
        };
        let tool_id = canonical_mcp_tool_id(&config.id, &inputs.tool);
        let arguments = inputs.arguments.unwrap_or_else(|| json!({}));
        let answered = if cancel.is_cancelled() {
            None
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                answered = client.tools_call_checked(context, &tool_id, arguments, Some(caller.recheck)) => {
                    Some(answered)
                }
            }
        };

        let outcome = match answered {
            None => McpJobOutcome {
                state: JobState::Cancelled,
                status_reason: "cancel_requested".to_string(),
                output: Some(json!({
                    "server_id": config.id,
                    "tool": inputs.tool,
                    "mcp_request_id": request_id,
                    "remote_outcome": "unknown",
                })),
                error_message: None,
            },
            Some(Ok(result)) => {
                let tool_failed = result.get("isError").and_then(Value::as_bool) == Some(true);
                let (result, _) = SecretRedactor::new().redact_value(
                    &result,
                    RedactionMode::SafeDefault,
                    "mcp/host/result",
                );
                self.finish(
                    request_id,
                    if tool_failed {
                        McpRequestState::Failed
                    } else {
                        McpRequestState::Completed
                    },
                );
                McpJobOutcome {
                    state: if tool_failed {
                        JobState::Failed
                    } else {
                        JobState::Completed
                    },
                    status_reason: if tool_failed {
                        "tool_reported_error"
                    } else {
                        "completed"
                    }
                    .to_string(),
                    output: Some(json!({
                        "server_id": config.id,
                        "tool": inputs.tool,
                        "mcp_request_id": request_id,
                        "result": result,
                    })),
                    error_message: None,
                }
            }
            Some(Err(error)) => {
                let state = match &error {
                    McpError::Timeout(_) => McpRequestState::TimedOut,
                    McpError::OutcomeUnknown(_) => McpRequestState::OutcomeUnknown,
                    _ => McpRequestState::Failed,
                };
                self.finish(request_id, state);
                if state != McpRequestState::Failed {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "HSK-MCP-REQUEST-UNSETTLED",
                        format!("MCP server {}: a tool call has no known result", config.id),
                        Some(job.job_id),
                    );
                }
                self.failure(job.job_id, &error)
            }
        };
        drop(abandoned);
        outcome
    }

    fn failure(&self, job_id: Uuid, error: &McpError) -> McpJobOutcome {
        let reason = match error {
            McpError::Timeout(_) => "timeout",
            McpError::OutcomeUnknown(_) => "outcome_unknown",
            McpError::CapabilityDenied(_) => "capability_denied",
            McpError::ConsentDenied(_) => "consent_denied",
            McpError::SchemaValidation { .. } => "schema_validation_failed",
            McpError::SecurityViolation(_) => "security_violation",
            McpError::Overloaded(_) => "mcp_overloaded",
            McpError::Disconnected(_) | McpError::CircuitOpen(_) => "mcp_disconnected",
            _ => "mcp_error",
        };
        // A server can put anything into its error text.
        let (message, _) = SecretRedactor::new().redact_value(
            &json!(error.to_string()),
            RedactionMode::SafeDefault,
            "mcp/host/error",
        );
        tracing::warn!(target: "handshake_core::mcp", %job_id, reason, "MCP tool call failed");
        McpJobOutcome::failed(reason, message.as_str().unwrap_or(reason))
    }

    fn slot(&self, server_id: &str) -> Arc<ServerSlot> {
        let mut servers = lock(&self.servers);
        let slot = servers.entry(server_id.to_string()).or_insert_with(|| {
            Arc::new(ServerSlot {
                observer: Arc::new(self.observer(server_id.to_string())),
                start: tokio::sync::Mutex::new(()),
                running: Mutex::new(None),
            })
        });
        Arc::clone(slot)
    }

    /// Records every change of a server's process state.
    fn observer(&self, server_id: String) -> McpServerObserver {
        let flight_recorder = Arc::clone(&self.flight_recorder);
        let diagnostics = Arc::clone(&self.diagnostics);
        let workspace_id = self.scope.workspace_id.clone();
        let runtime = tokio::runtime::Handle::current();
        let last = Mutex::new(McpServerProcessState::NotStarted);
        McpServerObserver::new(Box::new(move |status: McpServerProcessStatus| {
            if std::mem::replace(&mut *lock(&last), status.state) == status.state {
                return;
            }
            let _ = fr_events::record_server_state(
                Arc::clone(&flight_recorder),
                &server_id,
                &status,
            );
            let (severity, code) = match status.state {
                McpServerProcessState::CleanupFailed => {
                    (DiagnosticSeverity::Error, "HSK-MCP-SERVER-CLEANUP")
                }
                McpServerProcessState::StartUnsettled => {
                    (DiagnosticSeverity::Error, "HSK-MCP-SERVER-START")
                }
                McpServerProcessState::StopUnrecorded => {
                    (DiagnosticSeverity::Warning, "HSK-MCP-SERVER-RECORD")
                }
                McpServerProcessState::Exited => {
                    (DiagnosticSeverity::Warning, "HSK-MCP-SERVER-EXITED")
                }
                McpServerProcessState::Stopped if status.problem.is_some() => {
                    (DiagnosticSeverity::Warning, "HSK-MCP-SERVER-START")
                }
                _ => return,
            };
            let title = format!(
                "MCP server {server_id}: {}",
                status.problem.unwrap_or("process problem")
            );
            record_diagnostic(
                &runtime,
                Arc::clone(&diagnostics),
                diagnostic(severity, code, title, workspace_id.clone(), None),
            );
        }))
    }

    fn diagnose(
        &self,
        severity: DiagnosticSeverity,
        code: &str,
        title: String,
        job_id: Option<Uuid>,
    ) {
        record_diagnostic(
            &tokio::runtime::Handle::current(),
            Arc::clone(&self.diagnostics),
            diagnostic(severity, code, title, self.scope.workspace_id.clone(), job_id),
        );
    }

    async fn client_for(
        self: Arc<Self>,
        config: McpServerConfig,
    ) -> Result<Arc<GatedMcpClient>, McpError> {
        let closed = || McpError::Disconnected("the MCP host is shutting down".to_string());
        let slot = self.slot(&config.id);
        let _starting = slot.start.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed());
        }
        let current = lock(&slot.running).clone();
        if let Some((used, client)) = current {
            if used == config && client.health().queue.state != McpConnectionState::Closed {
                return Ok(client);
            }
            lock(&slot.running).take();
            client.shutdown().await;
        }
        // No second process while the last one is not shown to be gone.
        if !matches!(
            slot.observer.status().state,
            McpServerProcessState::NotStarted
                | McpServerProcessState::Stopped
                | McpServerProcessState::StopUnrecorded
        ) {
            return Err(McpError::Disconnected(
                "the previous process of this server is not shown to be gone".to_string(),
            ));
        }
        let adapter = self.adapter.clone().ok_or_else(|| {
            McpError::Transport("no sandbox can run MCP servers on this system".to_string())
        })?;
        let limits = McpLimits::default();
        let transport = ServerProcessTransport::new(
            config.clone(),
            adapter,
            self.ledger.clone(),
            self.scope.clone(),
            limits.max_message_bytes,
            Arc::clone(&slot.observer),
        );
        let client = GatedMcpClient::connect(
            config.id.clone(),
            transport,
            Arc::clone(&self.flight_recorder),
            Arc::clone(&self.capability_registry),
            Arc::new(ListedConsent::new(&config)),
            gate_config(&config, limits),
            false,
        )
        .await?;
        if let Err(error) = client.initialize().await {
            client.shutdown().await;
            return Err(error);
        }
        let client = Arc::new(client);
        *lock(&slot.running) = Some((config, Arc::clone(&client)));
        Ok(client)
    }

    /// Fails what waits for the server and ends its process. `false` when it was not running.
    pub async fn stop_server(&self, server_id: &str) -> bool {
        let slot = lock(&self.servers).get(server_id).cloned();
        let Some(slot) = slot else {
            return false;
        };
        let _stopping = slot.start.lock().await;
        let running = lock(&slot.running).take();
        match running {
            Some((_, client)) => {
                client.shutdown().await;
                true
            }
            None => false,
        }
    }

    /// Ends every server before the process ledger is drained.
    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for tracked in lock(&self.requests).iter() {
            tracked.cancel.cancel();
        }
        let server_ids: Vec<String> = lock(&self.servers).keys().cloned().collect();
        for server_id in server_ids {
            self.stop_server(&server_id).await;
        }
    }

    fn track(&self, record: McpRequestRecord) -> CancellationToken {
        let cancel = CancellationToken::new();
        let mut requests = lock(&self.requests);
        if lock(&self.stopped_jobs).contains(&record.job_id) {
            cancel.cancel();
        }
        if requests.len() >= MAX_REQUEST_RECORDS {
            if let Some(oldest_finished) = requests
                .iter()
                .position(|tracked| tracked.record.finished_at.is_some())
            {
                requests.remove(oldest_finished);
            }
        }
        requests.push_back(TrackedRequest {
            record,
            cancel: cancel.clone(),
        });
        cancel
    }

    /// The first final state of a request stays.
    fn finish(&self, request_id: Uuid, state: McpRequestState) {
        let mut requests = lock(&self.requests);
        if let Some(tracked) = requests
            .iter_mut()
            .find(|tracked| tracked.record.request_id == request_id)
        {
            if tracked.record.finished_at.is_none() {
                tracked.record.state = state;
                tracked.record.finished_at = Some(Utc::now());
            }
        }
    }

    /// Asks the open calls of the job `job_id` to stop, and every call of it tracked from now on. `None`
    /// when no call of the job is open, else whether one had been asked before.
    pub(crate) fn cancel_job(&self, job_id: Uuid) -> Option<bool> {
        let requests = lock(&self.requests);
        lock(&self.stopped_jobs).insert(job_id);
        let mut asked_before = None;
        for tracked in requests.iter().filter(|tracked| {
            tracked.record.job_id == job_id && tracked.record.finished_at.is_none()
        }) {
            asked_before = Some(asked_before == Some(true) || tracked.cancel.is_cancelled());
            tracked.cancel.cancel();
        }
        asked_before
    }

    /// `false` when no running request has this id.
    pub fn cancel_request(&self, request_id: Uuid) -> bool {
        let requests = lock(&self.requests);
        match requests.iter().find(|tracked| {
            tracked.record.request_id == request_id && tracked.record.finished_at.is_none()
        }) {
            Some(tracked) => {
                tracked.cancel.cancel();
                true
            }
            None => false,
        }
    }

    pub fn status(&self) -> McpHostStatus {
        let (configured, configuration_problem) = match self.store.load() {
            Ok(servers) => (servers, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        let slots: HashMap<String, Arc<ServerSlot>> = lock(&self.servers).clone();
        let mut servers: Vec<McpServerStatus> = configured
            .iter()
            .map(|config| {
                let mut status = McpServerStatus::of(&config.id, slots.get(&config.id));
                status.configured = true;
                status.network = Some(config.network);
                status.tools = config.tools.iter().map(|tool| tool.name.clone()).collect();
                status
            })
            .collect();
        for (id, slot) in &slots {
            if !configured.iter().any(|config| &config.id == id) {
                servers.push(McpServerStatus::of(id, Some(slot)));
            }
        }
        McpHostStatus {
            configuration_problem,
            servers,
            requests: lock(&self.requests)
                .iter()
                .map(|tracked| tracked.record.clone())
                .collect(),
        }
    }
}

struct FinishOnDrop<'a> {
    host: &'a McpHost,
    request_id: Uuid,
}

impl Drop for FinishOnDrop<'_> {
    fn drop(&mut self) {
        // Only a request without a result is still open here.
        self.host
            .finish(self.request_id, McpRequestState::CancelRequested);
    }
}

#[derive(Debug, Serialize)]
pub struct McpHostStatus {
    pub configuration_problem: Option<String>,
    pub servers: Vec<McpServerStatus>,
    pub requests: Vec<McpRequestRecord>,
}

#[derive(Debug, Serialize)]
pub struct McpServerStatus {
    pub server_id: String,
    pub configured: bool,
    pub network: Option<McpNetworkAccess>,
    pub tools: Vec<String>,
    pub process: McpServerProcessStatus,
    pub connection: Option<McpConnectionState>,
    pub health: Option<McpClientHealth>,
}

impl McpServerStatus {
    fn of(server_id: &str, slot: Option<&Arc<ServerSlot>>) -> Self {
        let client = slot.and_then(|slot| {
            lock(&slot.running)
                .as_ref()
                .map(|(_, client)| Arc::clone(client))
        });
        Self {
            server_id: server_id.to_string(),
            configured: false,
            network: None,
            tools: Vec::new(),
            process: slot.map(|slot| slot.observer.status()).unwrap_or_default(),
            connection: client.as_ref().map(|client| client.health().queue.state),
            health: client.map(|client| client.health()),
        }
    }
}

/// Consent for exactly the tools that the person marked in the server list.
struct ListedConsent {
    approved: HashSet<String>,
}

impl ListedConsent {
    fn new(config: &McpServerConfig) -> Self {
        Self {
            approved: config
                .tools
                .iter()
                .filter(|tool| tool.approved_without_prompt)
                .map(|tool| canonical_mcp_tool_id(&config.id, &tool.name))
                .collect(),
        }
    }
}

#[async_trait]
impl ConsentProvider for ListedConsent {
    async fn request_consent(
        &self,
        _ctx: &McpContext,
        _server_id: &str,
        tool_name: &str,
        _capability_id: Option<&str>,
    ) -> ConsentDecision {
        if self.approved.contains(tool_name) {
            ConsentDecision::Allow
        } else {
            ConsentDecision::Deny
        }
    }
}

fn gate_config(config: &McpServerConfig, limits: McpLimits) -> GateConfig {
    let mut gate = GateConfig::minimal();
    gate.limits = limits;
    gate.request_timeout = Duration::from_millis(config.request_timeout_ms);
    gate.consent_timeout = CONSENT_TIMEOUT;
    let mut allowed = HashSet::new();
    for tool in &config.tools {
        let tool_id = canonical_mcp_tool_id(&config.id, &tool.name);
        allowed.insert(tool_id.clone());
        gate.tool_policies.insert(
            tool_id.clone(),
            ToolPolicy {
                required_capability: Some(tool.capability.clone()),
                // The gate on its own asks only for some capabilities; the server list decides
                // for every tool.
                requires_consent: true,
                path_argument: tool.path_argument.clone(),
            },
        );
        gate.tool_registry.push(ToolRegistryEntry {
            tool_id,
            tool_version: "1.0.0".to_string(),
            input_schema: tool.input_schema.clone(),
            output_schema: None,
            side_effect: tool.side_effect.clone(),
            idempotency: tool.idempotency.clone(),
            determinism: "NONDETERMINISTIC".to_string(),
            availability: "AVAILABLE".to_string(),
            required_capabilities: vec![tool.capability.clone()],
            transport_bindings: ToolTransportBindings {
                mcp_name: tool.name.clone(),
            },
        });
    }
    gate.allowed_tools = Some(allowed);
    gate
}

fn diagnostic(
    severity: DiagnosticSeverity,
    code: &str,
    title: String,
    workspace_id: String,
    job_id: Option<Uuid>,
) -> DiagnosticInput {
    DiagnosticInput {
        message: title.clone(),
        title,
        severity,
        source: DiagnosticSource::Connector,
        surface: DiagnosticSurface::Connector,
        tool: Some("mcp".to_string()),
        code: Some(code.to_string()),
        tags: None,
        wsid: Some(workspace_id),
        job_id: job_id.map(|id| id.to_string()),
        model_id: None,
        actor: Some(DiagnosticActor::System),
        capability_id: None,
        policy_decision_id: None,
        locations: None,
        evidence_refs: None,
        link_confidence: LinkConfidence::Unlinked,
        status: None,
        count: None,
        first_seen: None,
        last_seen: None,
        timestamp: None,
        updated_at: None,
    }
}

fn record_diagnostic(
    runtime: &tokio::runtime::Handle,
    diagnostics: Arc<dyn DiagnosticsStore>,
    input: DiagnosticInput,
) {
    let Ok(diagnostic) = input.into_diagnostic() else {
        return;
    };
    runtime.spawn(async move {
        if let Err(error) = diagnostics.record_diagnostic(diagnostic).await {
            tracing::error!(target: "handshake_core::mcp", %error, "MCP diagnostic not recorded");
        }
    });
}

#[derive(Clone)]
struct McpRoutes {
    host: Arc<McpHost>,
    state: AppState,
}

pub fn routes(host: Arc<McpHost>, state: AppState) -> Router {
    Router::new()
        .route("/mcp/status", get(mcp_status))
        .route("/mcp/requests/:request_id/cancel", post(cancel_mcp_request))
        .route("/mcp/servers/:server_id/stop", post(stop_mcp_server))
        .with_state(McpRoutes { host, state })
}

impl McpRoutes {
    /// Only the account that owns the server processes sees or ends them.
    async fn require_owner(&self, headers: &HeaderMap) -> Result<(), Response> {
        let session = crate::api::authority::authenticated_session(&self.state, headers)
            .await
            .map_err(|denial| denial.into_response())?;
        if !self.host.owns(
            &session.identity.account_id,
            &session.identity.access_space_id,
        ) {
            return Err(crate::api::authority::constant_denial().into_response());
        }
        Ok(())
    }
}

async fn mcp_status(State(routes): State<McpRoutes>, headers: HeaderMap) -> Response {
    if let Err(denial) = routes.require_owner(&headers).await {
        return denial;
    }
    Json(routes.host.status()).into_response()
}

async fn cancel_mcp_request(
    State(routes): State<McpRoutes>,
    Path(request_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    if let Err(denial) = routes.require_owner(&headers).await {
        return denial;
    }
    if routes.host.cancel_request(request_id) {
        StatusCode::ACCEPTED.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn stop_mcp_server(
    State(routes): State<McpRoutes>,
    Path(server_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(denial) = routes.require_owner(&headers).await {
        return denial;
    }
    if routes.host.stop_server(&server_id).await {
        Json(routes.host.status()).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[cfg(all(test, windows))]
pub(crate) mod tests {
    use super::*;
    use crate::flight_recorder::surreal::SurrealFlightRecorder;
    use crate::mcp::config::McpConfigError;
    use crate::mcp::transport::server_process::tests::{
        is_running, RecordingStore, PROBE_ENV, PROBE_TEST,
    };
    use crate::process_ledger::{LedgerBatcherConfig, NoopOverflowSink};
    use crate::sandbox::handshake_native::process_creation_time_100ns;
    use crate::sandbox::HandshakeNativeSandboxAdapter;
    use crate::storage::{AccessMode, JobKind, JobMetrics, SafetyMode};

    struct Listed(McpServerConfig);

    impl McpServerStore for Listed {
        fn load(&self) -> Result<Vec<McpServerConfig>, McpConfigError> {
            Ok(vec![self.0.clone()])
        }
    }

    async fn probe_host(approved: bool) -> (Arc<McpHost>, Arc<RecordingStore>) {
        probe_host_for(
            ReclaimResourceScope {
                account_uuid: Uuid::now_v7(),
                actor_uuid: Uuid::now_v7(),
                session_uuid: Uuid::now_v7(),
                workspace_id: "mcp-probe".to_string(),
                access_space_uuid: Uuid::now_v7(),
            },
            approved,
        ).await
    }

    /// The host of one owner with the native sandbox and a server that is this test program.
    pub(crate) async fn probe_host_for(
        scope: ReclaimResourceScope,
        approved: bool,
    ) -> (Arc<McpHost>, Arc<RecordingStore>) {
        let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await.expect("recorder"));
        let rows = Arc::new(RecordingStore::default());
        let (ledger, _writer) = LedgerBatcher::spawn(
            rows.clone(),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );
        let server: McpServerConfig = serde_json::from_value(json!({
            "id": "probe",
            "program": std::env::current_exe().expect("test executable"),
            "args": ["--ignored", "--exact", PROBE_TEST, "--nocapture"],
            "env": { PROBE_ENV: "mcp" },
            "startup_timeout_ms": 60_000,
            "tools": [{
                "name": "act",
                "input_schema": {"type": "object"},
                "side_effect": "EXECUTE",
                "capability": "doc.summarize",
                "approved_without_prompt": approved,
            }],
        }))
        .expect("probe configuration");
        let host = Arc::new(McpHost {
            store: Arc::new(Listed(server)),
            flight_recorder: recorder.clone(),
            diagnostics: recorder,
            capability_registry: Arc::new(CapabilityRegistry::new()),
            adapter: Some(Arc::new(HandshakeNativeSandboxAdapter::new())),
            ledger,
            scope,
            servers: Mutex::default(),
            requests: Mutex::default(),
            stopped_jobs: Mutex::default(),
            closed: AtomicBool::new(false),
        });
        (host, rows)
    }

    fn owner(host: &McpHost, allowed: bool) -> McpCaller {
        let recheck: DispatchCheck = Arc::new(
            move || -> Pin<Box<dyn Future<Output = McpResult<()>> + Send>> {
                Box::pin(async move {
                    if allowed {
                        Ok(())
                    } else {
                        Err(McpError::CapabilityDenied("revoked".to_string()))
                    }
                })
            },
        );
        McpCaller {
            account_id: host.scope.account_uuid.to_string(),
            access_space_id: host.scope.access_space_uuid.to_string(),
            workspace_id: host.scope.workspace_id.clone(),
            recheck,
        }
    }

    fn job(act: &str) -> AiJob {
        AiJob {
            job_id: Uuid::now_v7(),
            trace_id: Uuid::now_v7(),
            workflow_run_id: None,
            job_kind: JobKind::WorkflowRun,
            state: JobState::Running,
            error_message: None,
            protocol_id: MCP_TOOL_CALL_PROTOCOL_ID.to_string(),
            profile_id: "Analyst".to_string(),
            capability_profile_id: "Analyst".to_string(),
            access_mode: AccessMode::AnalysisOnly,
            safety_mode: SafetyMode::Normal,
            entity_refs: Vec::new(),
            planned_operations: Vec::new(),
            metrics: JobMetrics::zero(),
            status_reason: String::new(),
            job_inputs: Some(json!({"server_id": "probe", "tool": "act", "arguments": {"act": act}})),
            job_outputs: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// The call was handed to the server and waits for its answer.
    fn waits_for_the_server(host: &McpHost) -> bool {
        host.status().servers.first().is_some_and(|server| {
            server
                .health
                .as_ref()
                .is_some_and(|health| health.pending == 1 && health.queue.queued_requests == 0)
        })
    }

    fn server_identity(host: &McpHost) -> (u32, u64) {
        let pid = host.status().servers[0].process.pid.expect("pid");
        (pid, process_creation_time_100ns(pid).expect("creation time"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_call_of_another_account_or_workspace_starts_no_server() {
        let (host, rows) = probe_host(true).await;
        let mut others = [owner(&host, true), owner(&host, true), owner(&host, true)];
        others[0].account_id = Uuid::now_v7().to_string();
        others[1].access_space_id = Uuid::now_v7().to_string();
        others[2].workspace_id = "another-workspace".to_string();
        for caller in others {
            let outcome = host.run_tool_call(&job("answer"), Uuid::now_v7(), caller).await;
            assert_eq!(outcome.status_reason, "mcp_denied");
            assert!(outcome.output.is_none());
        }
        let status = host.status();
        assert_eq!(status.servers[0].process.state, McpServerProcessState::NotStarted);
        assert!(status.requests.is_empty());
        assert_eq!(rows.starts_and_stops(), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_tool_without_approval_is_refused() {
        let (host, _rows) = probe_host(false).await;
        let outcome = host
            .run_tool_call(&job("answer"), Uuid::now_v7(), owner(&host, true))
            .await;
        assert_eq!(outcome.status_reason, "consent_denied");
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_call_is_refused_when_the_dispatch_check_fails() {
        let (host, _rows) = probe_host(true).await;
        let outcome = host
            .run_tool_call(&job("answer"), Uuid::now_v7(), owner(&host, false))
            .await;
        assert_eq!(outcome.status_reason, "capability_denied");
        let allowed = host
            .run_tool_call(&job("answer"), Uuid::now_v7(), owner(&host, true))
            .await;
        assert_eq!(allowed.status_reason, "completed");
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_ignored_cancel_and_stop_leave_no_process() {
        let (host, rows) = probe_host(true).await;
        let running = {
            let (host, caller) = (Arc::clone(&host), owner(&host, true));
            tokio::spawn(async move {
                host.run_tool_call(&job("ignore"), Uuid::now_v7(), caller).await
            })
        };
        until("the call reaches the server", || waits_for_the_server(&host)).await;
        let (pid, created) = server_identity(&host);
        let request_id = host.status().requests[0].request_id;
        assert!(host.cancel_request(request_id));

        let outcome = running.await.expect("the job ends");
        assert_eq!(outcome.state, JobState::Cancelled);
        assert_eq!(outcome.output.expect("output")["remote_outcome"], "unknown");
        assert_eq!(host.status().requests[0].state, McpRequestState::CancelRequested);
        assert!(!host.cancel_request(request_id));

        assert!(host.stop_server("probe").await);
        assert!(!is_running(pid, created));
        assert_eq!(rows.starts_and_stops(), (1, 1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_stop_of_a_job_ends_its_open_call() {
        let (host, _rows) = probe_host(true).await;
        let running = {
            let (host, caller) = (Arc::clone(&host), owner(&host, true));
            tokio::spawn(async move {
                host.run_tool_call(&job("ignore"), Uuid::now_v7(), caller).await
            })
        };
        until("the call reaches the server", || waits_for_the_server(&host)).await;
        assert_eq!(host.cancel_job(Uuid::now_v7()), None);
        assert_eq!(host.cancel_job(host.status().requests[0].job_id), Some(false));

        let outcome = running.await.expect("the job ends");
        assert_eq!(outcome.state, JobState::Cancelled);
        assert_eq!(host.status().requests[0].state, McpRequestState::CancelRequested);
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_stop_told_between_calls_reaches_the_next_call() {
        let (host, _rows) = probe_host(true).await;
        let mut job = job("answer");
        let first = host.run_tool_call(&job, Uuid::now_v7(), owner(&host, true)).await;
        assert_eq!(first.state, JobState::Completed, "{:?}", first.error_message);

        // The job runs again and the stop lands before the host has the new call.
        assert_eq!(host.cancel_job(job.job_id), None);
        job.job_inputs = Some(json!({"server_id": "probe", "tool": "act", "arguments": {"act": "ignore"}}));
        let outcome = host.run_tool_call(&job, Uuid::now_v7(), owner(&host, true)).await;

        assert_eq!(outcome.state, JobState::Cancelled);
        assert_eq!(host.status().requests[1].state, McpRequestState::CancelRequested);
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_stop_ends_the_server_and_its_descendants() {
        let (host, _rows) = probe_host(true).await;
        let outcome = host
            .run_tool_call(&job("child"), Uuid::now_v7(), owner(&host, true))
            .await;
        assert_eq!(outcome.status_reason, "completed", "{:?}", outcome.error_message);
        let child = outcome.output.expect("output")["result"]["childPid"]
            .as_u64()
            .expect("child pid") as u32;
        let child_created = process_creation_time_100ns(child).expect("creation time");
        assert!(is_running(child, child_created));
        let (pid, created) = server_identity(&host);

        host.shutdown().await;

        assert!(!is_running(pid, created));
        until("the child of the server ends", || !is_running(child, child_created)).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_caller_that_goes_away_leaves_a_cancel_request() {
        let (host, _rows) = probe_host(true).await;
        let running = {
            let (host, caller) = (Arc::clone(&host), owner(&host, true));
            tokio::spawn(async move {
                host.run_tool_call(&job("ignore"), Uuid::now_v7(), caller).await
            })
        };
        until("the call reaches the server", || waits_for_the_server(&host)).await;
        running.abort();
        until("the call is given up", || {
            let status = host.status();
            status.requests[0].state == McpRequestState::CancelRequested
                && status.servers[0]
                    .health
                    .as_ref()
                    .is_some_and(|health| health.pending == 0)
        })
        .await;
        host.shutdown().await;
    }

    /// MT-204/MT-205 through the login: a job reaches a configured MCP server for the account that
    /// the host belongs to, only a signed-in request sees the servers, and the grant of the job is
    /// asked again before a call.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "signs in and writes Windows password-storage entries; needs the Operator's approval"]
    async fn mcp_tool_call_job_runs_for_its_login_and_not_after_the_grant_is_revoked(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::workspaces::tests::{
            create_owned_test_workspace, owned_route_json, workspace_test_principal,
            WorkspaceBindingFixture,
        };
        let backend = crate::storage::tests::embedded_test_backend().await?;
        let recorder = Arc::new(SurrealFlightRecorder::new(backend.storage.clone(), 7)?);
        let state = AppState {
            storage: backend.database.clone(),
            surreal: backend.storage.clone(),
            flight_recorder: recorder.clone(),
            diagnostics: recorder,
            llm_client: Arc::new(crate::llm::in_memory::InMemoryLlmClient::new("ok".into())),
            capability_registry: Arc::new(CapabilityRegistry::new()),
            session_registry: Arc::new(crate::workflows::SessionRegistry::new(
                crate::workflows::SessionSchedulerConfig::default(),
            )),
        };
        let binding = WorkspaceBindingFixture::new()?;
        let (_principal, headers) =
            workspace_test_principal(&state, &binding, "mcp-route-owner").await?;
        let workspace_id = create_owned_test_workspace(&state, &headers).await?.id;
        let session = crate::api::authority::authenticated_session(&state, &headers)
            .await
            .map_err(|_| "no session")?;
        let (host, _rows) = probe_host_for(
            ReclaimResourceScope {
                account_uuid: Uuid::parse_str(&session.identity.account_id)?,
                actor_uuid: Uuid::now_v7(),
                session_uuid: Uuid::now_v7(),
                workspace_id: workspace_id.clone(),
                access_space_uuid: Uuid::parse_str(&session.identity.access_space_id)?,
            },
            true,
        ).await;
        state.session_registry.mcp_host.mount(Arc::clone(&host));

        let body = json!({
            "job_kind": "workflow_run",
            "protocol_id": MCP_TOOL_CALL_PROTOCOL_ID,
            "workspace_id": workspace_id,
            "job_inputs": {"server_id": "probe", "tool": "act", "arguments": {"act": "answer"}},
        });
        owned_route_json(
            crate::api::jobs::routes(state.clone()),
            "POST",
            "/jobs",
            &headers,
            Some(body),
        )
        .await?;
        let jobs = state.storage.list_ai_jobs(Default::default()).await?;
        assert_eq!(jobs.len(), 1);
        assert!(
            matches!(jobs[0].state, JobState::Completed),
            "{:?} {:?}",
            jobs[0].state,
            jobs[0].error_message
        );
        assert_eq!(
            jobs[0].job_outputs.as_ref().ok_or("no output")?["server_id"],
            "probe"
        );

        let served = routes(Arc::clone(&host), state.clone());
        let (seen, _) =
            owned_route_json(served.clone(), "GET", "/mcp/status", &headers, None).await?;
        assert_eq!(seen, StatusCode::OK);
        let (denied, _) =
            owned_route_json(served, "GET", "/mcp/status", &HeaderMap::new(), None).await?;
        assert_ne!(denied, StatusCode::OK);

        let scope = crate::api::authority::authorize_request_or_fault(
            "jobs.workspace_rights",
            &state,
            &headers,
            "fs.write",
            ResourceKind::Workspace,
            &workspace_id,
            crate::storage::surreal::resource_authority::ResourceAction::Create,
        )
        .await
        .map_err(|_| "no rights on the workspace")?
        .record_user_scope;
        let grant_id = scope.grant_id.clone().ok_or("the scope names no grant")?;
        let recheck = grant_recheck(state.surreal.clone(), state.capability_registry.clone(), scope);
        assert!(recheck().await.is_ok());
        state.surreal.revoke_grant(&grant_id).await?;
        assert!(matches!(
            recheck().await,
            Err(McpError::CapabilityDenied(_))
        ));

        host.shutdown().await;
        Ok(())
    }
}
