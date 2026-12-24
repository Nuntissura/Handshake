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
    let mut mounted = routes(state.clone())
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

use axum::{routing::get, Router};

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
pub mod canvases;
pub mod code_nav_index;
pub mod console_stream;
pub mod debug_adapter;
pub mod diagnostics;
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
pub mod logs;
pub mod loom;
pub mod memory;
pub mod model_access;
pub mod model_lane_navigation;
pub mod model_runtime_registry;
pub mod operator_chat;
mod own_chat_session;
pub mod palmistry;
pub mod paths;
pub mod preferences;
pub mod role_mailbox;
pub mod source_control;
pub mod stage;
pub mod terminal;
pub mod user_manual;
pub mod workspace_activation_readiness;
pub mod workspaces;

pub fn routes(state: AppState) -> Router {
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
    let canvas_routes = canvases::routes(state.clone());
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
    let source_control_routes = source_control::routes(state.clone());
    let stage_routes = stage::routes(state.clone());
    let terminal_routes = terminal::routes(state.clone());
    let debug_adapter_routes = debug_adapter::routes(state.clone());
    let log_routes = Router::new()
        .route(
            "/logs/tail",
            authority::mounted_caller_only(
                Some(crate::AccountBootstrapState::from(&state)),
                "fs.read",
                crate::storage::surreal::resource_authority::ResourceAction::Read,
                get(logs::tail_logs),
            ),
        )
        .with_state(state.clone());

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
        .merge(canvas_routes)
        .merge(log_routes)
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
        .merge(source_control_routes)
        .merge(stage_routes)
        .merge(terminal_routes)
        .merge(debug_adapter_routes)
        .layer(axum::middleware::from_fn_with_state(state, authority::configured_registry_context))
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) trait MountedRequestExt {
    fn oneshot(self, request: axum::http::Request<axum::body::Body>)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<axum::response::Response, std::convert::Infallible>> + Send>>;
}

#[cfg(any(test, feature = "test-utils"))]
impl MountedRequestExt for axum::Router {
    fn oneshot(self, request: axum::http::Request<axum::body::Body>)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<axum::response::Response, std::convert::Infallible>> + Send>> {
        async fn invoke<S>(mut service: S, request: axum::http::Request<axum::body::Body>)
            -> Result<S::Response, S::Error>
        where S: axum::ServiceExt<axum::http::Request<axum::body::Body>> {
            std::future::poll_fn(|context| service.poll_ready(context)).await?;
            service.call(request).await
        }
        Box::pin(invoke(self, request))
    }
}

#[cfg(test)]
mod coordinator_failure_tests {
    use super::ApiRouteRuntime;
    use crate::flight_recorder::{EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError};
    use crate::process_ledger::{
        acquire_embedded_runtime_instance_lease, LedgerBatcherConfig, LedgerEvent, LedgerEventKind, NoopOverflowSink,
        ProcessEngineKind, ProcessLedgerError, ProcessLedgerStore, ProcessStart, ProcessStop, RetainedLedgerBatcher,
    };
    use crate::storage::surreal::SurrealSwarmOutboxStore;
    use crate::storage::tests::{embedded_test_backend, EmbeddedTestBackend};
    use crate::swarm_orchestration::{
        operator_chat::OperatorChatLaunchService,
        resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution, OwnerAccountId,
            WorkspaceScopeRef,
        },
        DurableSwarmFrBridge, FlightRecorderSwarmSink,
        LiveSession, ModelInstanceId, ModelSessionFactory, RecordingSwarmSink, RunBudget, SpawnRequest, SwarmConfig,
        SwarmCoordinator, SwarmError, SwarmEvent, SwarmEventSink, SwarmResult,
    };
    use std::{net::UdpSocket, sync::{Arc, Mutex}, time::{Duration, Instant}};
    use uuid::Uuid;

    /// Recorder and ledger store in one. Nothing is stored before `open` has a permit.
    struct Target {
        open: tokio::sync::Semaphore,
        events: Mutex<Vec<FlightRecorderEvent>>,
        rows: Mutex<Vec<(Uuid, LedgerEventKind)>>,
    }

    impl Target {
        async fn opened(&self) { drop(self.open.acquire().await.expect("the gate is never closed")); }
        fn stored(&self) -> (usize, Vec<(Uuid, LedgerEventKind)>) {
            (self.events.lock().unwrap().len(), self.rows.lock().unwrap().clone())
        }
    }

    #[async_trait::async_trait]
    impl FlightRecorder for Target {
        async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
            self.opened().await;
            self.events.lock().unwrap().push(event);
            Ok(())
        }
        async fn enforce_retention(&self) -> Result<u64, RecorderError> { Ok(0) }
        async fn list_events(&self, _filter: EventFilter) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
            Ok(self.events.lock().unwrap().clone())
        }
    }

    #[async_trait::async_trait]
    impl ProcessLedgerStore for Target {
        async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
            self.opened().await;
            self.rows.lock().unwrap().extend(events.iter().map(|event| (event.process_uuid(), event.kind())));
            Ok(())
        }
    }

    /// Unless `settled`, its unfinished work cannot be settled, so the real coordinator does not stop.
    struct IdleFactory { settled: bool }

    #[async_trait::async_trait]
    impl ModelSessionFactory for IdleFactory {
        async fn create(&self, _request: &SpawnRequest) -> SwarmResult<LiveSession> {
            Err(SwarmError::LedgerFailed("this test starts no session".into()))
        }
        async fn drain_pending_creates(&self) -> SwarmResult<()> {
            if self.settled { return Ok(()); }
            Err(SwarmError::LedgerFailed("injected: a pending create is not settled".into()))
        }
    }

    fn instance() -> ModelInstanceId { ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 1) }

    struct Fixture {
        backend: EmbeddedTestBackend,
        runtime: ApiRouteRuntime,
        ledger: RetainedLedgerBatcher,
        events: Box<dyn SwarmEventSink>,
        target: Arc<Target>,
        lease_address: std::net::SocketAddr,
        start: ProcessStart,
    }

    impl Fixture {
        /// One event and one START wait. The ledger writer does not flush by itself during a test.
        async fn open() -> Self { Self::with_factory(IdleFactory { settled: false }).await }

        async fn with_factory(factory: IdleFactory) -> Self {
            let backend = embedded_test_backend().await.expect("isolated store");
            let target = Arc::new(Target {
                open: tokio::sync::Semaphore::new(0), events: Mutex::default(), rows: Mutex::default(),
            });
            let scope = ExactResourceScopeAttribution {
                owner_account_id: OwnerAccountId::mint(),
                actor_principal_id: ActorPrincipalId::mint(),
                authenticated_session_id: AuthenticatedSessionRef::mint(),
                access_space_id: AccessSpaceRef::mint(),
                workspace_id: WorkspaceScopeRef::new("workspace-coordinator-failure").expect("valid workspace scope"),
            };
            let outbox = SurrealSwarmOutboxStore::new_exact(backend.storage.clone(), scope.clone());
            outbox.prepare().await.expect("prepare the outbox before its worker starts");
            let (bridge, drain) = DurableSwarmFrBridge::spawn_with_surreal_outbox(target.clone(), outbox, 8);
            let events = Box::new(FlightRecorderSwarmSink::new_scoped(
                Uuid::now_v7(), scope, move |event| bridge.emit(event),
            ));
            events.emit(SwarmEvent::SessionReady { instance_id: instance() }).expect("the event is accepted");
            let ledger = RetainedLedgerBatcher::spawn(target.clone(), Arc::new(NoopOverflowSink), LedgerBatcherConfig {
                flush_interval: Duration::from_secs(3600), ..LedgerBatcherConfig::default()
            });
            let start = ProcessStart::new(ProcessEngineKind::SandboxContainer, "CODER".to_owned(), None);
            ledger.ledger().record_start_lossless(start.clone()).expect("the START is accepted");
            let coordinator = Arc::new(SwarmCoordinator::new(
                SwarmConfig::new(RunBudget::defaulted(1)), Arc::new(factory),
                Arc::new(RecordingSwarmSink::new()), ledger.ledger(),
            ));
            let lease = acquire_embedded_runtime_instance_lease(Uuid::now_v7(), "coordinator-failure-test")
                .expect("liveness lease");
            let lease_address = (lease.descriptor().loopback_address, lease.descriptor().loopback_port).into();
            let runtime = ApiRouteRuntime {
                mcp_host: None,
                shared_process_runtime: None,
                operator_chat_process_ledger: Some(ledger.clone()),
                process_reclaim_task: None,
                swarm_event_drain: Some(drain),
                operator_chat_launch_service: Some(Arc::new(
                    OperatorChatLaunchService::new(
                        coordinator, None::<Arc<crate::model_runtime::ModelCatalog>>, target.clone(),
                    ),
                )),
                coordinator_shutdown: Arc::new(tokio::sync::OnceCell::new()),
                streams_end: Arc::new(tokio::sync::watch::channel(false).0),
                _standalone_runtime_lease: Some(Arc::new(lease)),
            };
            Self { backend, runtime, ledger, events, target, lease_address, start }
        }

        fn started(&self) -> (Uuid, LedgerEventKind) { (self.start.process_uuid, LedgerEventKind::Start) }

        async fn close(self) {
            let Self { backend, runtime, ledger, events: sink, .. } = self;
            let events = runtime.swarm_event_drain.as_ref().expect("the event drain");
            assert!(events.drain_and_join(Duration::from_secs(30)).await, "the event worker ends");
            ledger.drain_and_join(Duration::from_secs(30)).await;
            drop((runtime, ledger, sink));
            backend.close_and_remove().await.expect("close and remove the store");
        }
    }

    /// Red at the state before this change: the drain returned at once and stored neither. Also red if the flush
    /// closes a writer: the late event or the late row is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_coordinator_that_does_not_stop_leaves_no_waiting_event_or_row_unstored() {
        let fixture = Fixture::open().await;
        let target = fixture.target.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            target.open.add_permits(1);
        });
        let report = fixture.runtime.drain_and_join(Duration::from_secs(30)).await;
        assert_eq!(fixture.target.stored(), (1, vec![fixture.started()]), "{report:?}");
        assert!(!report.coordinator_quiesced && report.coordinator_error.is_some(), "{report:?}");
        assert!(report.swarm_events_flushed && !report.lease_released, "{report:?}");
        assert!(report.operator_chat_process_ledger.is_none(), "the ledger was not closed: {report:?}");
        UdpSocket::bind(fixture.lease_address).expect_err("the lease is still held");

        // The coordinator may still end a session and a process.
        fixture.events.emit(SwarmEvent::SessionCancelled {
            instance_id: instance(), reason: "ended after the flush".to_owned(), event_id: None,
        }).expect("the bridge still accepts the end of a session");
        fixture.ledger.ledger().record_stop_lossless(ProcessStop::from_start(&fixture.start, Some(0)))
            .expect("the ledger still accepts a STOP");
        assert_eq!(fixture.runtime.store_queued_within(Duration::from_secs(20)).await, (true, true));
        assert_eq!(fixture.target.stored(), (2, vec![
            fixture.started(), (fixture.start.process_uuid, LedgerEventKind::Stop),
        ]));
        fixture.close().await;
    }

    /// The writers are not aborted at the limit: they store everything once the target answers again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_store_that_hangs_does_not_hold_the_failed_shutdown() {
        let fixture = Fixture::open().await;
        fixture.runtime.quiesce_swarm(Duration::from_secs(30)).await.expect_err("the coordinator does not stop");
        let began = Instant::now();
        let flushed = fixture.runtime.store_queued_within(Duration::from_secs(1)).await;
        assert!(began.elapsed() < Duration::from_secs(5), "took {:?}", began.elapsed());
        assert_eq!(flushed, (false, false));
        assert_eq!(fixture.target.stored(), (0, Vec::new()));

        fixture.target.open.add_permits(1);
        assert!(fixture.ledger.flush_queued(Duration::from_secs(10)).await);
        assert_eq!(fixture.target.stored().1, [fixture.started()], "stored once");
        fixture.close().await;
    }

    #[cfg(feature = "app-runtime")]
    mod model_runtime_end {
        use super::*;
        use crate::backend_runtime::end_model_runtime;
        #[cfg(feature = "os-keychain")]
        use crate::backend_runtime::retire_enrollment;
        use crate::llm::{CompletionRequest, CompletionResponse, LlmClient, LlmError, ModelProfile};
        use crate::process_ledger::{ActiveProcessLifecycle, StopRecordOutcome};

        /// A model runtime with a real reserved STOP. It ends in order, or it hangs before it can.
        struct ModelRuntimeClient { profile: ModelProfile, lifecycle: ActiveProcessLifecycle, hangs: bool }

        #[async_trait::async_trait]
        impl LlmClient for ModelRuntimeClient {
            async fn completion(&self, _request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
                Err(LlmError::ProviderError("this test asks for no completion".to_owned()))
            }
            fn profile(&self) -> &ModelProfile { &self.profile }
            fn leave_open_for_reconciliation(&self) { self.lifecycle.leave_open_for_reconciliation(); }
            async fn shutdown_gracefully(&self) -> Result<(), LlmError> {
                if self.hangs { std::future::pending::<()>().await; }
                self.lifecycle.stop(Some(0), "llm-client-shutdown").map(|_| ())
                    .map_err(|error| LlmError::ProviderError(error.to_string()))
            }
        }

        impl Fixture {
            fn model_runtime(&self, hangs: bool) -> (Arc<ModelRuntimeClient>, Uuid) {
                let start = ProcessStart::new(ProcessEngineKind::LlamaCpp, "handshake-embedded-default", None);
                let process_uuid = start.process_uuid;
                let lifecycle = self.ledger.ledger().try_reserve_lifecycles(1).expect("capacity for one lifecycle")
                    .pop().expect("one lifecycle").begin(start).expect("the START of the model is accepted");
                let profile = ModelProfile::new(process_uuid.to_string(), 1);
                (Arc::new(ModelRuntimeClient { profile, lifecycle, hangs }), process_uuid)
            }
        }

        /// Red if the model runtime is only left open, as before this change. Red without the second flush too, because
        /// the ledger writer does not flush by itself here.
        #[cfg(feature = "os-keychain")]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_failed_enrollment_still_ends_the_model_runtime_and_stores_its_stop() {
            let fixture = Fixture::with_factory(IdleFactory { settled: true }).await;
            fixture.target.open.add_permits(1);
            let (client, model) = fixture.model_runtime(false);
            retire_enrollment(async { false }, Duration::from_secs(30), Some(&fixture.runtime)).await
                .expect_err("the enrollment did not end");
            let started = vec![fixture.started(), (model, LedgerEventKind::Start)];
            assert_eq!(fixture.target.stored(), (1, started.clone()), "stored before the model runtime is asked");

            let ending: Arc<dyn LlmClient> = client;
            end_model_runtime(&fixture.runtime, &ending, Duration::from_secs(30)).await;
            assert_eq!(fixture.target.stored(), (1, [started, vec![(model, LedgerEventKind::Stop)]].concat()));
            UdpSocket::bind(fixture.lease_address).expect_err("the lease is still held");
            drop(ending);
            fixture.close().await;
        }

        /// Red without the limit, and red if a model runtime without a proven end gets a STOP.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_model_runtime_that_hangs_does_not_hold_the_failed_shutdown() {
            let fixture = Fixture::open().await;
            fixture.target.open.add_permits(1);
            let (client, model) = fixture.model_runtime(true);
            fixture.runtime.quiesce_swarm(Duration::from_secs(30)).await.expect_err("the coordinator does not stop");
            fixture.runtime.store_queued_before_retention().await;

            let ending: Arc<dyn LlmClient> = client.clone();
            let began = Instant::now();
            tokio::time::timeout(
                Duration::from_secs(20), end_model_runtime(&fixture.runtime, &ending, Duration::from_secs(1)),
            ).await.expect("the end stays inside its limit");
            assert!(began.elapsed() >= Duration::from_secs(1), "the model runtime got its time");
            let late = client.lifecycle.stop(Some(0), "too late").expect("the lifecycle answers");
            assert_eq!(late, StopRecordOutcome::LeftOpenForReconciliation);
            assert!(fixture.ledger.flush_queued(Duration::from_secs(10)).await);
            assert_eq!(fixture.target.stored().1, [fixture.started(), (model, LedgerEventKind::Start)], "no STOP");
            drop((client, ending));
            fixture.close().await;
        }
    }

    /// Red at the state before this change: the runtime was retained without a word to its coordinator, and nothing
    /// was stored.
    #[cfg(all(feature = "app-runtime", feature = "os-keychain"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_enrollment_that_stays_unsettled_leaves_no_waiting_event_or_row_unstored() {
        use crate::backend_runtime::retire_enrollment;

        for coordinator_stops in [true, false] {
            let fixture = Fixture::with_factory(IdleFactory { settled: coordinator_stops }).await;
            fixture.target.open.add_permits(1);
            retire_enrollment(async { true }, Duration::from_secs(30), Some(&fixture.runtime)).await
                .expect("a settled enrollment");
            assert!(fixture.runtime.coordinator_shutdown.get().is_none(), "the orderly shutdown goes on by itself");

            let (reason, expected) = if coordinator_stops {
                (retire_enrollment(async { false }, Duration::from_secs(30), Some(&fixture.runtime)).await, "unproven")
            } else {
                (retire_enrollment(std::future::pending(), Duration::from_millis(50), Some(&fixture.runtime)).await, "deadline")
            };
            assert!(reason.expect_err("the failure stays the answer").contains(expected));
            assert_eq!(fixture.target.stored(), (1, vec![fixture.started()]));
            let stopped = fixture.runtime.coordinator_shutdown.get().expect("the coordinator was asked to stop");
            assert_eq!(stopped.is_ok(), coordinator_stops, "{stopped:?}");
            UdpSocket::bind(fixture.lease_address).expect_err("the lease is still held");
            fixture.close().await;
        }
    }
}
