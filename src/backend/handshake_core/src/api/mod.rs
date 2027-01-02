use std::sync::Arc;
use account_scope::ProductLocalResourceScope;

pub struct ApiRoutes {
    pub router: Router,
    pub runtime: ApiRouteRuntime,
}

#[derive(Clone)]
pub struct ApiRouteRuntime {
    mcp_host: Option<Arc<crate::mcp::host::McpHost>>,
    shared_process_runtime: Option<crate::process_ledger::ProcessReclaimRuntime>,
    operator_chat_process_ledger: Option<crate::process_ledger::RetainedLedgerBatcher>,
    process_reclaim_task: Option<crate::process_ledger::ManagedStalenessReclaimTask>,
    swarm_event_drain: Option<crate::swarm_orchestration::events::DurableSwarmFrDrain>,
    operator_chat_launch_service: Option<Arc<crate::swarm_orchestration::operator_chat::OperatorChatLaunchService>>,
    coordinator_shutdown: Arc<tokio::sync::OnceCell<Result<(), String>>>,
    streams_end: Arc<tokio::sync::watch::Sender<bool>>,
    terminals: terminal::OpenTerminals,
    _standalone_runtime_lease: Option<Arc<crate::process_ledger::EmbeddedRuntimeInstanceLease>>,
}

/// Tells the open response streams of one mount that the mount ends. A dropped sender means the same.
#[derive(Clone)]
pub(crate) struct MountedStreamsEnd(tokio::sync::watch::Receiver<bool>);

impl MountedStreamsEnd {
    pub(crate) async fn reached(mut self) {
        let _ = self.0.wait_for(|ended| *ended).await;
    }
}

#[derive(Debug)]
pub struct ApiRouteRuntimeDrainReport {
    pub operator_chat_process_ledger: Option<crate::process_ledger::LedgerDrainJoinOutcome>,
    pub process_reclaim_quiesced: bool,
    pub swarm_events_flushed: bool,
    pub coordinator_quiesced: bool,
    pub coordinator_error: Option<String>,
    pub lease_released: bool,
    pub lease_retained_reason: Option<String>,
}

/// The events and the ledger rows share this time in each flush before a runtime is retained.
const RETENTION_FLUSH_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

impl ApiRouteRuntime {
    /// Ends every open response stream of this mount. Whoever replaces the mount or waits for its
    /// connections has to call this first, because an open stream holds both.
    pub fn end_open_streams(&self) {
        self.streams_end.send_replace(true);
    }

    /// Ends the terminals of this mount, when no request can open another one.
    pub async fn end_terminals(&self, limit: std::time::Duration) {
        if tokio::time::timeout(limit, self.terminals.end_all()).await.is_err() {
            tracing::warn!(target: "handshake_core::terminal", "terminals did not end in time; the next start notes their end");
        }
    }

    pub async fn quiesce_swarm(&self, timeout: std::time::Duration) -> Result<(), String> {
        self.end_open_streams();
        self.coordinator_shutdown.get_or_init(|| async {
            match &self.operator_chat_launch_service {
                Some(service) => match tokio::time::timeout(timeout, service.coordinator().drain_all()).await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(_) => Err("coordinator drain deadline elapsed; retirement is unproven".to_owned()),
                },
                None => Ok(()),
            }
        }).await.clone()
    }

    /// For a runtime that is retained: its coordinator or the member enrollment did not end. A coordinator may
    /// still write, so both writers only store what waits now: neither is closed, and the liveness lease stays.
    /// Returns whether the events were flushed.
    pub(crate) async fn store_queued_before_retention(&self) -> bool {
        self.store_queued_within(RETENTION_FLUSH_LIMIT).await.0
    }

    /// Events, then ledger rows. The events get at most half of the time, so a recorder that hangs leaves
    /// the rest to the ledger.
    async fn store_queued_within(&self, limit: std::time::Duration) -> (bool, bool) {
        let deadline = tokio::time::Instant::now() + limit;
        let events_flushed = match &self.swarm_event_drain {
            Some(drain) => drain.flush_queued(limit / 2).await,
            None => true,
        };
        let ledger = match &self.shared_process_runtime {
            Some(runtime) => Some(runtime.ledger()),
            None => self.operator_chat_process_ledger.clone(),
        };
        let rows_stored = match ledger {
            Some(ledger) => ledger
                .flush_queued(deadline.saturating_duration_since(tokio::time::Instant::now())).await,
            None => true,
        };
        tracing::warn!(target: "handshake_core::swarm_orchestration", events_flushed, rows_stored,
            "flushed the waiting events and ledger rows before the runtime is retained");
        (events_flushed, rows_stored)
    }

    pub async fn drain_and_join(&self, timeout: std::time::Duration) -> ApiRouteRuntimeDrainReport {
        // MCP server processes end, and their stops are recorded, before the ledger closes.
        if let Some(host) = &self.mcp_host {
            if tokio::time::timeout(timeout, host.shutdown()).await.is_err() {
                tracing::error!(target: "handshake_core::mcp", "MCP servers did not end in time");
            }
        }
        let coordinator_error = self.quiesce_swarm(timeout).await.err();
        if coordinator_error.is_some() {
            let swarm_events_flushed = self.store_queued_before_retention().await;
            return ApiRouteRuntimeDrainReport {
                operator_chat_process_ledger: None,
                process_reclaim_quiesced: false,
                swarm_events_flushed,
                coordinator_quiesced: false,
                coordinator_error,
                lease_released: false,
                lease_retained_reason: Some("coordinator retirement is unproven; the process ledger stays open".to_owned()),
            };
        }
        let swarm_events_flushed = match &self.swarm_event_drain {
            Some(drain) => drain.drain_and_join(timeout).await,
            None => true,
        };
        if let Some(runtime) = &self.shared_process_runtime {
            let report = runtime.shutdown_and_drain(timeout).await;
            return ApiRouteRuntimeDrainReport {
                process_reclaim_quiesced: report.reclaim_task_quiesced,
                operator_chat_process_ledger: Some(report.ledger),
                swarm_events_flushed,
                coordinator_quiesced: true,
                coordinator_error: None,
                lease_released: report.lease_released,
                lease_retained_reason: report.lease_retained_reason,
            };
        }
        let process_reclaim_quiesced = match &self.process_reclaim_task {
            Some(task) => task.shutdown_and_join(timeout).await,
            None => true,
        };
        ApiRouteRuntimeDrainReport {
            process_reclaim_quiesced,
            swarm_events_flushed,
            coordinator_quiesced: true,
            coordinator_error: None,
            lease_released: false,
            lease_retained_reason: Some("shared runtime lease-release proof is unavailable".to_owned()),
            operator_chat_process_ledger: Some(self
                .operator_chat_process_ledger
                .as_ref()
                .map(|ledger| ledger.clone())
                .expect("standalone API runtime must retain its process ledger")
                .drain_and_join(timeout)
                .await),
        }
    }
}

pub fn routes_with_process_reclaim_runtime(
    state: AppState,
    process_runtime: crate::process_ledger::ProcessReclaimRuntime,
    product_scope: ProductLocalResourceScope,
    model_access_state: model_access::ModelAccessState,
) -> ApiRoutes {
    let palmistry_state = palmistry::PalmistryLaunchState::new(
        process_runtime.ledger().ledger(),
        state.flight_recorder.clone(),
        state.surreal.clone(),
        product_scope.exact().clone(),
        process_runtime.reclaim(),
    ).with_capability_registry(state.capability_registry.clone());
    let (streams_end, streams_ended) = tokio::sync::watch::channel(false);
    let mcp_host =
        crate::mcp::host::McpHost::production(&state, &process_runtime, product_scope.exact());
    let terminals = terminal::OpenTerminals::on(crate::terminal::runtime::TerminalRuntime::new(
        state.capability_registry.clone(),
        state.flight_recorder.clone(),
    ));
    let mut mounted = routes(state.clone(), terminals.clone())
        .merge(model_access::authenticated_routes(model_access_state, state.clone()))
        .merge(palmistry::receipt_routes(palmistry_state));
    if let Some(host) = &mcp_host {
        state.session_registry.mcp_host.mount(Arc::clone(host));
        mounted = mounted.merge(crate::mcp::host::routes(Arc::clone(host), state.clone()));
    }
    ApiRoutes {
        router: mounted
            .layer(axum::Extension(MountedStreamsEnd(streams_ended)))
            .layer(axum::Extension(product_scope))
            .layer(axum::Extension(state.surreal.resource_access_lifecycle()))
            .layer(axum::middleware::from_fn_with_state(state.clone(), authority::configured_registry_context)),
        runtime: ApiRouteRuntime {
            mcp_host,
            shared_process_runtime: Some(process_runtime),
            operator_chat_process_ledger: None,
            process_reclaim_task: None,
            swarm_event_drain: None,
            operator_chat_launch_service: None,
            coordinator_shutdown: Arc::new(tokio::sync::OnceCell::new()),
            streams_end: Arc::new(streams_end),
            terminals,
            _standalone_runtime_lease: None,
        },
    }
}

/// Compose the real scoped launch service and retain its paired durable drain.
pub fn routes_with_scoped_operator_chat(
    state: AppState,
    process_runtime: crate::process_ledger::ProcessReclaimRuntime,
    product_scope: ProductLocalResourceScope,
    model_access_state: model_access::ModelAccessState,
    operator_chat_state: operator_chat::OperatorChatState,
    launch_service: Arc<crate::swarm_orchestration::operator_chat::OperatorChatLaunchService>,
    swarm_event_drain: crate::swarm_orchestration::events::DurableSwarmFrDrain,
) -> ApiRoutes {
    let operator_chat_state = operator_chat_state
        .with_account_bootstrap(crate::AccountBootstrapState::from(&state));
    let operator_routes = operator_chat::scoped_routes(operator_chat_state)
        .layer(axum::Extension(product_scope.clone()))
        .layer(axum::Extension(state.surreal.resource_access_lifecycle()))
        .layer(axum::middleware::from_fn_with_state(state.clone(), authority::configured_registry_context));
    let mut routes = routes_with_process_reclaim_runtime(
        state, process_runtime, product_scope, model_access_state,
    );
    routes.router = routes.router.merge(operator_routes);
    routes.runtime.swarm_event_drain = Some(swarm_event_drain);
    routes.runtime.operator_chat_launch_service = Some(launch_service);
    routes
}

use axum::Router;

use crate::AppState;

pub mod account_scope;
pub mod atelier;
pub mod atelier_ckc_intake_facial;
pub mod atelier_ckc_media;
pub mod atelier_ckc_prompt_feedback;
pub mod atelier_ckc_ops;
pub mod atelier_ckc_sheets;
pub mod authority;
pub mod bundles;
pub mod calendar;
pub mod code_nav_index;
pub mod console_stream;
pub mod debug_adapter;
pub mod diagnostics;
pub mod editor_store;
pub mod flight_recorder;
pub mod governance_pack;
pub mod jobs;
pub mod kernel;
pub mod knowledge_code_nav;
pub mod knowledge_crdt;
pub mod knowledge_documents;
pub mod knowledge_ingestion;
pub mod companion;
pub mod knowledge_memory;
pub mod knowledge_retrieval;
pub mod locus;
pub mod loom;
pub mod memory;
pub mod model_access;
pub mod model_lane_navigation;
pub mod model_runtime_registry;
pub mod notes;
pub mod account_settings;
pub mod opened_folders;
pub mod operator_chat;
mod own_chat_session;
pub mod palmistry;
pub mod paths;
pub mod preferences;
pub mod remarks;
pub mod role_mailbox;
pub mod source_control;
pub mod stage;
pub mod terminal;
pub mod user_manual;
pub mod workspace_activation_readiness;
pub mod workspaces;

pub fn routes(state: AppState, terminals: terminal::OpenTerminals) -> Router {
    let authority_routes = authority::routes(state.clone());
    let navigation_routes = model_lane_navigation::routes(state.clone());
    let model_runtime_routes = model_runtime_registry::routes(
        model_runtime_registry::ModelRuntimeRegistryApiState::new(
            state.surreal.clone(),
            state.llm_client.clone(),
        ).with_account_bootstrap(crate::AccountBootstrapState::from(&state)),
    );
    let engine_profile_routes = model_runtime_registry::engine_profile_routes(state.clone());
    let workspace_routes = workspaces::routes(state.clone());
    let preferences_routes = preferences::routes(state.clone());
    let calendar_routes = calendar::routes(state.clone());
    let code_nav_index_routes = code_nav_index::routes(state.clone());
    let console_stream_routes = console_stream::routes(
        crate::console_stream::ConsoleBroadcast::shared(),
        crate::AccountBootstrapState::from(&state),
    );
    let locus_routes = locus::routes(state.clone());
    let job_routes = jobs::routes(state.clone());
    let loom_routes = loom::routes(state.clone());
    let flight_recorder_routes = flight_recorder::routes(state.clone());
    let diagnostics_routes = diagnostics::routes(state.clone());
    let bundle_routes = bundles::routes(state.clone());
    let governance_pack_routes = governance_pack::routes(state.clone());
    let role_mailbox_routes = role_mailbox::routes(state.clone());
    let kernel_routes = kernel::routes(state.clone());
    let knowledge_code_nav_routes = knowledge_code_nav::routes(state.clone());
    let knowledge_crdt_routes = knowledge_crdt::routes(state.clone());
    let knowledge_documents_routes = knowledge_documents::routes(state.clone());
    let knowledge_ingestion_routes = knowledge_ingestion::routes(state.clone());
    let companion_routes = companion::routes(state.clone());
    let knowledge_memory_routes = knowledge_memory::routes(state.clone());
    let knowledge_retrieval_routes = knowledge_retrieval::routes(state.clone());
    let memory_routes = memory::routes(state.clone());
    let user_manual_routes = user_manual::routes(state.clone());
    let atelier_routes = atelier::routes(state.clone())
        .merge(atelier_ckc_media::routes(state.clone()))
        .merge(atelier_ckc_intake_facial::routes(state.clone()))
        .merge(atelier_ckc_prompt_feedback::routes(state.clone()))
        .merge(atelier_ckc_ops::routes(state.clone()))
        .merge(atelier_ckc_sheets::routes(state.clone()));
    let account_settings_routes = account_settings::routes(state.clone());
    let editor_store_routes = editor_store::routes(state.clone());
    let notes_routes = notes::routes(state.clone());
    let opened_folders_routes = opened_folders::routes(state.clone());
    let remarks_routes = remarks::routes(state.clone());
    let source_control_routes = source_control::routes(state.clone());
    let stage_routes = stage::routes(state.clone());
    let terminal_routes = terminal::routes(state.clone(), terminals);
    let debug_adapter_routes = debug_adapter::routes(state.clone());

    authority_routes
        .merge(navigation_routes)
        .merge(model_runtime_routes)
        .merge(engine_profile_routes)
        .merge(workspace_routes)
        .merge(preferences_routes)
        .merge(calendar_routes)
        .merge(code_nav_index_routes)
        .merge(console_stream_routes)
        .merge(locus_routes)
        .merge(job_routes)
        .merge(loom_routes)
        .merge(diagnostics_routes)
        .merge(flight_recorder_routes)
        .merge(bundle_routes)
        .merge(governance_pack_routes)
        .merge(role_mailbox_routes)
        .merge(kernel_routes)
        .merge(knowledge_code_nav_routes)
        .merge(knowledge_crdt_routes)
        .merge(knowledge_documents_routes)
        .merge(knowledge_ingestion_routes)
        .merge(companion_routes)
        .merge(knowledge_memory_routes)
        .merge(knowledge_retrieval_routes)
        .merge(memory_routes)
        .merge(user_manual_routes)
        .merge(atelier_routes)
        .merge(account_settings_routes)
        .merge(editor_store_routes)
        .merge(notes_routes)
        .merge(opened_folders_routes)
        .merge(remarks_routes)
        .merge(source_control_routes)
        .merge(stage_routes)
        .merge(terminal_routes)
        .merge(debug_adapter_routes)
        .layer(axum::middleware::from_fn_with_state(state, authority::configured_registry_context))
}
