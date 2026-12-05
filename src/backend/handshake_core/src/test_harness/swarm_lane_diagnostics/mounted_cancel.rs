use super::*;
use crate::flight_recorder::duckdb::DuckDbFlightRecorder;
use crate::model_runtime::cloud::secrets_vault::{
    OsKeychainSecretsVault, SecretsVault, SecretsVaultError,
};
use crate::process_ledger::{
    production_process_sandbox_registry, EmbeddedRuntimeInstanceDescriptor, LedgerDrainJoinOutcome,
    ProcessReclaimRuntime, ReclaimResourceScope,
};
use crate::storage::surreal::SurrealSwarmOutboxStore;
use crate::swarm_orchestration::events::DurableSwarmFrDrain;
use crate::swarm_orchestration::operator_chat::OperatorChatLaunchService;
use crate::swarm_orchestration::production_factory::{
    build_scoped_operator_chat_launch_service_with_outbox, CloudLaneFactoryConfig,
};
use std::time::Duration;

pub struct MountedCancelInputs {
    pub origin: String,
    pub issued_auth_context: Value,
    pub channel: String,
    pub scope: ExactResourceScopeAttribution,
    pub execution_id: String,
    pub original_deadline: Instant,
    pub requests: NativeRequestTasks,
}

const DRAIN: Duration = Duration::from_secs(30);

#[derive(Default)]
struct RoutingOwners {
    opening_process: Option<EmbeddedRuntimeInstanceDescriptor>,
    process: Option<ProcessReclaimRuntime>,
    opening_service: bool,
    service: Option<Arc<OperatorChatLaunchService>>,
    events: Option<DurableSwarmFrDrain>,
}

impl RoutingOwners {
    async fn publish(
        &mut self,
        fixture: &mut DiagnosticsFixture,
        execution_id: &str,
        observed: Arc<Mutex<Vec<bool>>>,
    ) -> Result<ExactResourceScopeAttribution, String> {
        fixture.open_authenticated_workspace(true).await;
        observe_issued_session(fixture, false).await?;
        let scope = fixture
            .authenticated
            .as_ref()
            .and_then(|owner| owner.scope.as_ref())
            .ok_or("public first-run workspace is missing")?;
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope)
            .map_err(|error| error.to_string())?;
        let reclaim =
            ReclaimResourceScope::from_exact(&exact).map_err(|error| error.to_string())?;
        let storage = fixture.isolated.storage().clone();
        let outbox = SurrealSwarmOutboxStore::new_exact(storage.clone(), exact.clone());
        // Prepare the full production schema before ProcessLedger opens its module tables.
        outbox
            .prepare()
            .await
            .map_err(|error| format!("prepare mounted routing outbox: {error}"))?;
        let bootstrap = fixture
            .bootstrap
            .as_ref()
            .ok_or("account bootstrap was retired")?
            .clone();
        let recorder_path = fixture
            .native_channel
            .as_ref()
            .ok_or("native channel was retired")?
            .directory_path
            .join("routing.duckdb");
        let recorder = Arc::new(
            DuckDbFlightRecorder::new_on_path(&recorder_path, 7)
                .map_err(|error| error.to_string())?,
        );
        fixture.recorders.push(RecorderOwner::new(recorder.clone()));
        let registry = production_process_sandbox_registry();
        let lease = fixture
            .runtime_lease
            .take()
            .ok_or("original activation lease was retired")?;
        let descriptor = lease.descriptor().clone();
        self.opening_process = Some(descriptor.clone());
        self.process = Some(
            ProcessReclaimRuntime::production_with_lease(
                storage.clone(),
                reclaim,
                None,
                registry.clone(),
                lease,
                DRAIN,
            )
            .await
            .map_err(|error| error.to_string())?,
        );
        self.opening_process = None;
        let process = self.process.as_ref().expect("retain original runtime");
        if process.runtime_instance() != &descriptor {
            return Err("scoped runtime lost its original publication lease".into());
        }
        let boot = process.boot_reconcile_report();
        if boot.sessions_reconciled != 0
            || boot.processes_reclaimed != 0
            || boot.processes_kill_failed != 0
            || !boot.sweep_reclaim_errors.is_empty()
            || !boot.session_errors.is_empty()
            || boot.cancelled
        {
            return Err("fresh isolated routing store had existing process work".into());
        }
        self.opening_service = true;
        let (service, events) = build_scoped_operator_chat_launch_service_with_outbox(
            outbox,
            recorder.clone(),
            None,
            process.ledger(),
            process.reclaim(),
            CloudLaneFactoryConfig::unconfigured(),
            Some(registry),
            None,
            Some(storage.resource_access_lifecycle()),
            Uuid::now_v7(),
        );
        self.service = Some(service.clone());
        self.events = Some(events);
        self.opening_service = false;
        let state = crate::api::operator_chat::OperatorChatState::production()
            .with_launch_service(service)
            .with_account_bootstrap(bootstrap)
            .with_recorder(recorder);
        let scope = ProductLocalResourceScope::from_exact(exact.clone())
            .map_err(|error| error.to_string())?;
        let router = crate::api::operator_chat::scoped_routes(state)
            .layer(axum::Extension(scope))
            .layer(axum::Extension(storage.resource_access_lifecycle()));
        let account = fixture
            .authenticated
            .as_ref()
            .expect("retained public login")
            .session_token
            .clone();
        let channel = fixture
            .native_channel
            .as_ref()
            .expect("retained binding")
            .token
            .clone();
        let expected = json!({"execution_id":execution_id,"reason":"cancel selected execution"});
        let router = router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let observed = observed.clone();
                let expected = expected.clone();
                let signed = request
                    .headers()
                    .get("x-hsk-session-token")
                    .is_some_and(|v| v.as_bytes() == account.as_bytes())
                    && request
                        .headers()
                        .get("x-hsk-channel-binding-token")
                        .is_some_and(|v| v.as_bytes() == channel.as_bytes());
                async move {
                    use axum::response::IntoResponse;
                    if request.method() != axum::http::Method::POST
                        || request.uri().path() != "/operator-chat/routing/cancel"
                    {
                        return next.run(request).await;
                    }
                    let (parts, original_body) = request.into_parts();
                    let Ok(bytes) = to_bytes(original_body, 4096).await else {
                        return StatusCode::BAD_REQUEST.into_response();
                    };
                    let expected_body =
                        serde_json::from_slice::<Value>(&bytes).ok().as_ref() == Some(&expected);
                    let response = next
                        .run(axum::http::Request::from_parts(parts, Body::from(bytes)))
                        .await;
                    observed.lock().unwrap_or_else(|e| e.into_inner()).push(
                        signed
                            && expected_body
                            && response.status() == StatusCode::INTERNAL_SERVER_ERROR,
                    );
                    response
                }
            },
        ));
        fixture.publish_workspace_router(router, &descriptor).await;
        Ok(exact)
    }

    async fn retire_step(&mut self, failures: &mut Vec<String>) -> bool {
        if self.opening_service {
            record_failure(
                failures,
                "scoped factory unwound before returning its writer handle; original join unknown"
                    .into(),
            );
            // The unpublished bridge senders dropped on unwind. The fixture retains the actual
            // recorder until its wrapper/connection close; that cannot turn this case into a pass.
            self.opening_service = false;
        }
        if let Some(descriptor) = &self.opening_process {
            if !handshake_runtime_instance::runtime_owner_loopback_lease_is_free(
                &descriptor.process_runtime_owner(),
            ) {
                record_failure(
                    failures,
                    "waiting for the original failed-start runtime lease to retire".into(),
                );
                return false;
            }
            self.opening_process.take();
        }
        if let Some(service) = &self.service {
            if let Err(error) = service.coordinator().drain_all().await {
                record_failure(
                    failures,
                    format!("original coordinator retirement: {error}"),
                );
                return false;
            }
            self.service.take();
        }
        if let Some(events) = &self.events {
            if !events.drain_and_join(Duration::MAX).await {
                record_failure(
                    failures,
                    "original outbox writer did not report a clean terminal result".into(),
                );
                return false;
            }
            self.events.take();
        }
        if let Some(process) = &self.process {
            // The acceptance timer observes this independent cleanup future. Never use its timeout
            // to abort the underlying reclaim/ledger handles: they must finish their original work.
            let drain = process.shutdown_and_drain(Duration::MAX).await;
            if !drain.reclaim_task_quiesced
                || !matches!(&drain.ledger, LedgerDrainJoinOutcome::Flushed)
            {
                record_failure(
                    failures,
                    format!("initial reclaim/ledger completion was not clean: {drain:?}"),
                );
            }
            let released = drain.lease_released
                || (drain.lease_retained_reason.as_deref() == Some("lease was already released")
                    && handshake_runtime_instance::runtime_owner_loopback_lease_is_free(
                        &process.runtime_instance().process_runtime_owner(),
                    ));
            if !released
                || !drain.reclaim_task_quiesced
                || !matches!(
                    drain.ledger,
                    LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained
                )
            {
                record_failure(
                    failures,
                    format!("reobserving original runtime custody: {drain:?}"),
                );
                return false;
            }
            self.process.take();
        }
        true
    }
}

// Observe only the key created by this run's public session exchange.
async fn observe_issued_session(fixture: &DiagnosticsFixture, retired: bool) -> Result<(), String> {
    let issued = fixture
        .issued_auth_context
        .as_ref()
        .ok_or("missing issued session")?;
    let id = issued["session_id"]
        .as_str()
        .ok_or("missing issued session ID")?;
    Uuid::parse_str(id).map_err(|_| "invalid issued session ID")?;
    let token = issued["session_token"]
        .as_str()
        .ok_or("missing issued session bearer")?;
    let channel = fixture
        .native_channel
        .as_ref()
        .ok_or("missing original channel binding")?;
    let storage = fixture.isolated.storage();
    let revoked = storage
        .retired_session_cleanup_id(
            token,
            &hex::encode(Sha256::digest(channel.token.as_bytes())),
        )
        .await
        .map_err(|_| "could not read original session retirement")?;
    if revoked.as_deref() != retired.then_some(id) {
        return Err(
            "original session retirement does not match the observed lifecycle phase".into(),
        );
    }
    let config = storage.config();
    let identity = serde_json::to_vec(&(
        config.path().to_string_lossy(),
        config.namespace(),
        config.database(),
    ))
    .map_err(|_| "could not serialize this store's session vault identity")?;
    let namespace = format!(
        "handshake-local-accounts-{}",
        hex::encode(Sha256::digest(identity))
    );
    let id = id.to_owned();
    let expected = Sha256::digest(token.as_bytes());
    tokio::task::spawn_blocking(
        move || match OsKeychainSecretsVault::new(namespace).get(&id) {
            Ok(value) if !retired && Sha256::digest(value.as_bytes()) == expected => Ok(()),
            Err(SecretsVaultError::NoSecretForLane(key)) if retired && key == id => Ok(()),
            _ => Err(
                "original session vault slot does not match the observed lifecycle phase".into(),
            ),
        },
    )
    .await
    .map_err(|_| "session vault observer did not finish normally")?
}

async fn retire_mounted_fixture(frame: &mut NativeLiveFrame, failures: &mut Vec<String>) {
    // POST /logout revokes and then deletes the key. Its first failure must remain a failure.
    if let Err(cause) = std::panic::AssertUnwindSafe(frame.fixture.logout())
        .catch_unwind()
        .await
    {
        record_failure(failures, panic_message("original public logout", &cause));
    }
    if frame.fixture.issued_auth_context.is_some() || frame.fixture.authenticated.is_some() {
        loop {
            match std::panic::AssertUnwindSafe(observe_issued_session(&frame.fixture, true))
                .catch_unwind()
                .await
            {
                Ok(Ok(())) => {
                    frame.fixture.authenticated.take();
                    break;
                }
                Ok(Err(reason)) => record_failure(failures, reason),
                Err(cause) => record_failure(
                    failures,
                    panic_message("original session retirement observation", &cause),
                ),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    loop {
        let mut observed = Vec::new();
        let settled = retire_mounted_resources(frame, &mut observed).await;
        for error in observed {
            record_failure(failures, error);
        }
        if settled {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn retire_mounted_resources(frame: &mut NativeLiveFrame, failures: &mut Vec<String>) -> bool {
    let mut cleanup_pending = false;
    for recorder in &mut frame.fixture.recorders {
        if let Err(error) = recorder.close_retaining() {
            cleanup_pending = true;
            failures.push(error);
        }
    }
    if let Some(lease) = frame.fixture.runtime_lease.take() {
        frame.fixture.lease_release_unknown = Some(lease.descriptor().clone());
        match std::panic::AssertUnwindSafe(lease.release())
            .catch_unwind()
            .await
        {
            Ok(Ok(())) => {
                frame.fixture.lease_release_unknown = None;
            }
            Ok(Err(error)) => {
                cleanup_pending = true;
                failures.push(error.to_string());
            }
            Err(cause) => {
                cleanup_pending = true;
                failures.push(panic_message(
                    "runtime lease release outcome Unknown",
                    &cause,
                ));
            }
        }
    }
    if let Some(descriptor) = frame.fixture.lease_release_unknown.as_ref() {
        if handshake_runtime_instance::runtime_owner_loopback_lease_is_free(
            &descriptor.process_runtime_owner(),
        ) {
            frame.fixture.lease_release_unknown.take();
        } else {
            cleanup_pending = true;
            failures.push("awaiting release of the original embedded runtime lease".into());
        }
    }
    if !cleanup_pending {
        if let Some(channel) = frame.fixture.native_channel.as_mut() {
            if let Err(error) = channel.close_directory() {
                cleanup_pending = true;
                failures.push(error);
            }
        }
    }
    if !cleanup_pending {
        frame.fixture.native_channel.take();
        frame.fixture.bootstrap.take();
        frame.fixture.database.take();
        match std::panic::AssertUnwindSafe(frame.fixture.isolated.cleanup())
            .catch_unwind()
            .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                cleanup_pending = true;
                failures.push(error.to_string());
            }
            Err(cause) => {
                cleanup_pending = true;
                failures.push(panic_message("isolated store cleanup", &cause));
            }
        }
    }
    !cleanup_pending
}

fn record_failure(failures: &mut Vec<String>, error: String) {
    if !failures.contains(&error) {
        eprintln!("mounted Cancel: {error}");
        failures.push(error);
    }
}

async fn require_absent(fixture: &DiagnosticsFixture, id: &str) -> Result<(), String> {
    let read = fixture
        .authorized_operation(ResourceAction::Read, "fs.read")
        .await;
    let store = fixture.model_lane_store();
    let snapshot = read
        .run_with_configured_registry(
            fixture.capabilities.clone(),
            store.routing_execution_snapshot(id),
        )
        .await
        .map_err(|error| error.to_string())?;
    if snapshot.is_some()
        || !fixture
            .account_events("model_lane_routing_execution", id)
            .await
            .is_empty()
    {
        return Err(
            "unexpected execution or execution EventLedger receipt for the selected target".into(),
        );
    }
    Ok(())
}

pub async fn with_mounted_cancel<F, Fut>(
    original_deadline: Instant,
    callback: F,
) -> Result<(), String>
where
    F: FnOnce(MountedCancelInputs) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let root = surreal_test_store_support::canonical_artifacts_root_for_proof()
        .map_err(|error| error.to_string())?;
    let wp = root.join("WP-KERNEL-012");
    let mt = wp.join("MT-212");
    for path in [&root, &wp, &mt] {
        CheckedArtifactOwner::check_directory(path)?;
    }
    let scratch = mt.join(format!("mounted-cancel-{}", Uuid::new_v4()));
    std::fs::create_dir(&scratch).map_err(|error| error.to_string())?;
    CheckedArtifactOwner::check_directory(&scratch)?;
    let mut frame = NativeLiveFrame::create(
        FixtureInputs {
            original_deadline,
            artifact_owner: scratch.clone(),
        },
        Some(&scratch),
    )
    .await?;
    let mut owners = RoutingOwners::default();
    let id = Uuid::new_v4().to_string();
    let mut dispatched = false;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let case = std::panic::AssertUnwindSafe(async {
        if let Some(error) = frame.fixture.startup_failure.take() {
            return Err(error);
        }
        let scope = owners
            .publish(&mut frame.fixture, &id, observed.clone())
            .await?;
        require_absent(&frame.fixture, &id).await?;
        if Instant::now() >= original_deadline {
            return Err("original deadline elapsed before listening".into());
        }
        let origin = frame.start_server().await?;
        let inputs = MountedCancelInputs {
            origin,
            issued_auth_context: frame
                .fixture
                .issued_auth_context
                .clone()
                .ok_or("initial session exchange is missing")?,
            channel: frame
                .fixture
                .native_channel
                .as_ref()
                .ok_or("native channel was retired")?
                .token
                .clone(),
            scope,
            execution_id: id.clone(),
            requests: frame.requests.tasks.clone(),
            original_deadline,
        };
        dispatched = true;
        frame.call_native(callback, inputs).await
    })
    .catch_unwind()
    .await;
    let mut failures = match case {
        Ok(Ok(())) => Vec::new(),
        Ok(Err(message)) => vec![message],
        Err(cause) => vec![panic_message("mounted Cancel", &cause)],
    };
    failures.extend(frame.settle_requests_and_server().await);
    if dispatched {
        if observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_slice()
            != [true]
        {
            failures.push("expected one original signed Cancel request, exact input, and real router HTTP 500".into());
        }
        match std::panic::AssertUnwindSafe(require_absent(&frame.fixture, &id))
            .catch_unwind()
            .await
        {
            Ok(Ok(())) => (),
            Ok(Err(message)) => failures.push(message),
            Err(cause) => failures.push(panic_message("post-dispatch canonical read", &cause)),
        }
    }
    frame.fixture.published_router.take();
    let exceeded = {
        let cleanup = async {
            loop {
                match std::panic::AssertUnwindSafe(owners.retire_step(&mut failures))
                    .catch_unwind()
                    .await
                {
                    Ok(true) => break,
                    Ok(false) => (),
                    Err(cause) => record_failure(
                        &mut failures,
                        panic_message("original routing retirement", &cause),
                    ),
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            retire_mounted_fixture(&mut frame, &mut failures).await;
        };
        tokio::pin!(cleanup);
        tokio::select! {
            () = &mut cleanup => false,
            _ = tokio::time::sleep_until(original_deadline) => {
                eprintln!("mounted Cancel deadline elapsed; observing original retirement");
                cleanup.await;
                true
            }
        }
    };
    if let Err(error) = std::fs::remove_dir(&scratch) {
        failures.push(format!(
            "private scratch was not empty or removable: {error}"
        ));
    }
    if exceeded || Instant::now() >= original_deadline {
        failures.push("mounted Cancel exceeded its original deadline".into());
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}
