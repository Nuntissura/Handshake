use super::*;
use crate::models::FlightRecorderLoss;

pub(super) fn backend_listen_addr() -> Result<SocketAddr, io::Error> {
    let value = std::env::var("HANDSHAKE_BACKEND_LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:37501".to_owned());
    let addr = value.parse::<SocketAddr>().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid HANDSHAKE_BACKEND_LISTEN_ADDR={value:?}: {error}"),
        )
    })?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("HANDSHAKE_BACKEND_LISTEN_ADDR must be loopback-only, got {addr}"),
        ));
    }
    Ok(addr)
}

pub(super) fn write_backend_listen_report(addr: SocketAddr) -> Result<(), io::Error> {
    let Some(path) = std::env::var_os("HANDSHAKE_BACKEND_LISTEN_REPORT_FILE").map(PathBuf::from)
    else {
        return Ok(());
    };
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HANDSHAKE_BACKEND_LISTEN_REPORT_FILE must be absolute",
        ));
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut report = options.open(&path)?;
    serde_json::to_writer(
        &mut report,
        &serde_json::json!({
            "schema_id": "handshake.backend-listen-report.v1",
            "pid": std::process::id(),
            "listen_addr": addr.to_string(),
        }),
    )
    .map_err(io::Error::other)?;
    report.write_all(b"\n")?;
    report.sync_all()?;
    Ok(())
}

/// Initialize Janitor configuration from environment variables.
///
/// Environment variables:
/// - `JANITOR_DRY_RUN`: Set to "true" to enable dry-run mode (default: false)
/// - `JANITOR_INTERVAL_SECS`: Prune interval in seconds (default: 3600)
/// - `JANITOR_RETENTION_DAYS`: Days to retain AI job results (default: 30)
pub(super) fn init_janitor_config() -> JanitorConfig {
    use crate::storage::{ArtifactKind, RetentionPolicy};

    let dry_run = std::env::var("JANITOR_DRY_RUN")
        .map(|v| v.to_lowercase() == "true")
        .unwrap_or(false);

    let interval_secs = std::env::var("JANITOR_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600);

    let retention_days = std::env::var("JANITOR_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);

    let policy = RetentionPolicy {
        kind: ArtifactKind::Result,
        window_days: retention_days,
        min_versions: 3,
    };

    tracing::info!(
        target: "handshake_core::janitor",
        dry_run,
        interval_secs,
        retention_days,
        "Janitor config initialized"
    );

    JanitorConfig {
        policies: vec![policy],
        dry_run,
        interval_secs,
        batch_size: 1000,
    }
}

/// The days that the Flight Recorder keeps its rows: `HANDSHAKE_FLIGHT_RECORDER_RETENTION_DAYS`,
/// whole days from 1 to 36500 (default: 7).
fn flight_recorder_retention_days() -> u32 {
    const NAME: &str = "HANDSHAKE_FLIGHT_RECORDER_RETENTION_DAYS";
    let Some(value) = std::env::var_os(NAME) else {
        return FLIGHT_RECORDER_RETENTION_DAYS;
    };
    match value.to_str().and_then(|value| value.trim().parse().ok()) {
        Some(days @ 1..=36_500) => days,
        _ => {
            tracing::warn!(
                target: "handshake_core",
                setting = NAME,
                default_days = FLIGHT_RECORDER_RETENTION_DAYS,
                "the setting is not a number of days from 1 to 36500; the default is used"
            );
            FLIGHT_RECORDER_RETENTION_DAYS
        }
    }
}

/// The Flight Recorder in the control-plane store. Files that an earlier build wrote below the data
/// directory stay where they are and are not read.
pub(super) fn init_flight_recorder(
    storage: SurrealStorage,
) -> Result<Arc<SurrealFlightRecorder>, Box<dyn std::error::Error>> {
    let recorder = SurrealFlightRecorder::new(storage, flight_recorder_retention_days())?;
    tracing::info!(
        target: "handshake_core",
        retention_days = recorder.retention_days(),
        "flight recorder ready"
    );

    Ok(Arc::new(recorder))
}

pub(super) async fn init_llm_client(
    flight_recorder: Arc<dyn FlightRecorder>,
    ledger: Option<LedgerBatcher>,
    model_registry_authority: Option<ScopedModelRegistryAuthority>,
    runtime_instance: Option<crate::process_ledger::EmbeddedRuntimeInstanceDescriptor>,
) -> Arc<dyn LlmClient> {
    resolve_default_llm_client(
        flight_recorder,
        ledger,
        model_registry_authority,
        runtime_instance,
    )
    .await
}

pub(super) fn model_access_state(
    runtime: &ProcessReclaimRuntime,
    scope: &api::account_scope::ProductLocalResourceScope,
    flight_recorder: Arc<dyn FlightRecorder>,
) -> Result<(
    api::model_access::ModelAccessState,
    crate::swarm_orchestration::production_factory::CloudLaneFactoryConfig,
    Arc<dyn crate::model_runtime::cloud::ProviderAccessRegistry>,
    Vec<String>,
), Box<dyn std::error::Error>> {
    use crate::model_runtime::cloud::{
        CloudLaneObservability, LiveCliSpawner,
        ProductionCliBridgeAuthStatusProbe,
    };
    use crate::model_runtime::cloud::official_cli_bridge::CliSubprocessSpawner;
    let spawner = Arc::new(LiveCliSpawner::new(
        Arc::new(runtime.ledger().ledger()), runtime.sandbox_registry(),
    ).with_reclaim(runtime.reclaim(), ReclaimResourceScope::from_exact(scope.exact())?));
    let mut launches = Vec::new();
    let mut launch_configs = Vec::new();
    match std::env::var_os(api::model_access::HANDSHAKE_OFFICIAL_CLI_CONFIG_PATH) {
        Some(path) => {
            let path = PathBuf::from(path);
            for (provider, config) in api::model_access::load_official_cli_configs_from_path(&path)? {
                let (launch, _) = config.clone().into_parts();
                launch_configs.push((provider.id().to_owned(), config));
                spawner.pin_config(&launch).map_err(|_| io::Error::new(
                    io::ErrorKind::InvalidInput, "official CLI launch graph rejected",
                ))?;
                launches.push((provider, launch));
            }
        }
        None => tracing::warn!(
            target: "handshake_core::model_access",
            code = "official_cli_configuration_unavailable",
            "CLI access remains unavailable without the explicit configuration record",
        ),
    }
    let probe = Arc::new(ProductionCliBridgeAuthStatusProbe::from_canonical_launches(
        spawner.clone(), launches,
    ));
    let state = api::model_access::ModelAccessState::production_for_owner(
        scope.exact().clone(), probe.clone(), probe,
    );
    let (mut cloud, registry) = match state.production_cloud_dependencies() {
        Ok(dependencies) => dependencies,
        Err(api::model_access::ModelAccessProductionError::CloudAccess(
            crate::model_runtime::cloud::AccessConfigError::KeychainUnavailable,
        )) => (
            crate::swarm_orchestration::production_factory::CloudLaneFactoryConfig::unconfigured(),
            state.production_provider_registry()?,
        ),
        Err(error) => return Err(error.into()),
    };
    let mut providers = Vec::new();
    for (provider, config) in launch_configs {
        providers.push(provider.clone());
        cloud = cloud.with_official_cli_provider_replay_captured(
            provider, spawner.clone(), config, Some(Arc::new(CloudLaneObservability {
                flight_recorder: flight_recorder.clone(), consent: None,
            })),
        );
    }
    Ok((state, cloud, registry, providers))
}

pub(super) async fn bootstrap_health(
    State(state): State<crate::AccountBootstrapState>,
    axum::Extension(recorder): axum::Extension<Arc<SurrealFlightRecorder>>,
) -> Json<HealthResponse> {
    let (status, version) = match state.storage.ping().await {
        Ok(()) => match state.storage.migration_version().await {
            Ok(version) => ("ok", Some(version)),
            Err(_) => ("error", None),
        },
        Err(_) => ("error", None),
    };
    let mut response = build_health_response(status, version);
    response.flight_recorder_loss = Some(recorder_loss(&recorder));
    Json(response)
}

fn recorder_loss(recorder: &SurrealFlightRecorder) -> FlightRecorderLoss {
    let health = recorder.health();
    FlightRecorderLoss {
        dropped: health.dropped,
        failed: health.failed,
        conflicts: health.conflicts,
    }
}

pub(super) async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let (db_status, migration_version) = match state.storage.ping().await {
        Ok(_) => match state.storage.migration_version().await {
            Ok(version) => ("ok", Some(version)),
            Err(err) => {
                tracing::error!(target: "handshake_core", route = "/health", error = %err, "db migration version check error");
                ("error", None)
            }
        },
        Err(err) => {
            tracing::error!(target: "handshake_core", route = "/health", error = %err, "db check error");
            ("error", None)
        }
    };

    let mut response = build_health_response(db_status, migration_version);
    response.flight_recorder_loss = state
        .flight_recorder
        .recorder_store()
        .map(|recorder| recorder_loss(&recorder));
    tracing::info!(
        target: "handshake_core",
        route = "/health",
        status = response.status,
        db_status = db_status,
        "health check"
    );

    Json(response)
}

fn build_health_response(db_status: &str, migration_version: Option<i64>) -> HealthResponse {
    let overall_status = if db_status == "ok" { "ok" } else { "error" };

    HealthResponse {
        status: overall_status.to_string(),
        component: "handshake_core",
        version: env!("CARGO_PKG_VERSION"),
        db_status: db_status.to_string(),
        migration_version,
        flight_recorder_loss: None,
    }
}
