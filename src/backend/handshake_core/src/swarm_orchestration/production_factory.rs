//! The PRODUCTION [`ModelSessionFactory`] (MT-204).
//!
//! This is the concrete runtime/process seam the coordinator drives in
//! production. It dispatches on [`SpawnRequest::provider`] /
//! [`SpawnRequest::runtime_binding`]:
//!
//! - **Local candle** (the provable path): reuses the EXACT proven load logic
//!   from `kernel_model_runtime_load` via
//!   [`crate::model_runtime::candle::load_local_candle_model`], records a real
//!   process-ledger START, and returns a [`LiveSession`] whose `teardown`
//!   actually FREES the model by dropping the sole owning `Arc<CandleRuntime>`
//!   (the same detach-drop the single-load unload proved — D1 contract) AND
//!   writing the matching ledger STOP via the coordinator.
//! - **Local llama.cpp**: same shape via [`crate::model_runtime::llama_cpp`].
//!   If the GGUF artifact is absent the real `load` returns a typed
//!   [`ModelRuntimeError`] which is surfaced honestly at `create`, not faked.
//! - **Cloud** (anthropic / openai BYOK, official CLI): dispatches to the real
//!   cloud adapters. If the operator has not configured credentials (no API key
//!   in the secrets vault) or the CLI is absent, `create` returns a typed
//!   [`SwarmError::ProviderNotConfigured`] — a genuine runtime condition, never
//!   a placeholder. Live cloud generation routing/policy is MT-206; this MT
//!   wires the dispatch + the honest not-configured failure.
//!
//! ## Teardown frees the model (D1)
//!
//! For the candle path the owning `CandleRuntime` is moved into the teardown
//! closure. The `LiveSession::runtime` handed to the coordinator is a SEPARATE
//! `Arc` clone used only for cancellation/observation; the OWNING `Arc` lives
//! solely inside the teardown closure, so when the coordinator invokes teardown
//! exactly once on every terminal path it drops the last strong reference and
//! the `CandleRuntime` (with its loaded weights) is freed — mirroring
//! `kernel_model_runtime_unload`'s detach-drop. The teardown also calls the
//! runtime's async `unload(model_id)` first so the model map entry is removed
//! deterministically before the drop, matching the single-load contract.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use crate::model_runtime::candle::{
    load_local_candle_model, load_local_candle_model_on, CandleDeviceKind, CandleDevicePreference, LoadedCandleModel,
};
use crate::model_runtime::chat_models::{ChatModelKey, ChatModels, FreshModel};
use crate::model_runtime::registry::RuntimeBinding;
use crate::model_runtime::{CancellationToken, ModelId, ModelRuntime, ProviderKind};
use crate::process_ledger::{
    spawn_start, ActiveProcessLifecycle, LedgerBatcher, ProcessEngineKind,
    ProcessOwnershipRecordId, ProcessStart, ReservedProcessLifecycle, RetainedLedgerBatcher,
    SpawnMeta,
};
use crate::sandbox::{
    validate_warm_agent_package_candidate_with_runtime_probe, BindMode, BindSpec,
    SandboxAdapterRegistry, WarmAgentGuestPackageManifest, WarmAgentPackageError,
    CLOUD_HYPERVISOR_WARM_AGENT_GUEST_PATH_METADATA_KEY, CLOUD_HYPERVISOR_WARM_AGENT_GUEST_ROOT,
    CLOUD_HYPERVISOR_WARM_AGENT_HOST_PATH_ENV, DEFAULT_WSL_DISTRO,
};

use super::error::{SwarmError, SwarmResult};
use super::factory::{LiveSession, ModelSessionFactory, SessionTeardown};
use super::ids::{ModelInstanceId, SpawnRequest};
use super::resource_scope::{ExactResourceScopeAttribution, ResourceAccessLifecycleRegistry};

use super::coordinator::{SwarmConfig, SwarmCoordinator};
use super::events::FlightRecorderSwarmSink;
use super::ids::RunBudget;
use super::model_lane::ModelLaneStore;
use crate::flight_recorder::FlightRecorderEvent;

const SANDBOX_LLAMA_CLI_HOST_PATH_ENV: &str = "HANDSHAKE_SANDBOX_LLAMA_CLI_HOST_PATH";
const WARM_VM_WORKTREE_GUEST_ROOT: &str = "/worktree";
/// Bounded wait for a durable START acknowledgement before a pidless session is published.
///
/// This is a liveness bound, not a correctness gate: on expiry the caller still fails closed,
/// the lifecycle and STOP reservation are retained, and a late commit is closed with a matching
/// STOP rather than being fabricated or dropped. Only the trigger point moves.
///
/// 5s was tuned against an idle machine. Measured 2026-09-05 on a loaded host, an embedded
/// SurrealDB write can take far longer than that under concurrent proof stores: scope allocate,
/// remove and close were exceeding a 10s bound for the same reason, and a launch that is denied
/// correctly then fails while *recording* its denial is a false negative, not a real defect.
/// 30s keeps the wait bounded while leaving room for a contended local disk.
const PIDLESS_SESSION_START_DURABILITY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one drain of the factory waits for all its GenieX sessions and children together. The
/// shutdown gives the whole coordinator drain 35 s, and the steps after the factory need their part.
const GENIE_X_DRAIN_LIMIT: Duration = Duration::from_secs(10);

fn warm_agent_bind_from_env() -> Result<Option<(BindSpec, String)>, SwarmError> {
    let Some(path) = std::env::var_os(CLOUD_HYPERVISOR_WARM_AGENT_HOST_PATH_ENV) else {
        return Ok(None);
    };
    let host_path = std::path::PathBuf::from(path);
    validate_warm_agent_package_for_factory(&host_path).map_err(|error| {
        SwarmError::FactoryFailed(format!(
            "warm VM local execution requires {CLOUD_HYPERVISOR_WARM_AGENT_HOST_PATH_ENV} \
             to point at a complete packaged Linux guest warm-agent artifact: {error}"
        ))
    })?;
    let file_name = host_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            SwarmError::FactoryFailed(format!(
                "warm VM local execution: {CLOUD_HYPERVISOR_WARM_AGENT_HOST_PATH_ENV} \
                 must have a UTF-8 file name"
            ))
        })?;
    if file_name.chars().any(char::is_whitespace) {
        return Err(SwarmError::FactoryFailed(format!(
            "warm VM local execution: warm-agent file name must not contain whitespace: {file_name}"
        )));
    }
    let parent = host_path
        .parent()
        .map(|path| path.to_path_buf())
        .ok_or_else(|| {
            SwarmError::FactoryFailed(format!(
            "warm VM local execution: {CLOUD_HYPERVISOR_WARM_AGENT_HOST_PATH_ENV} has no parent \
             directory to bind"
        ))
        })?;
    let guest_path = format!(
        "{}/{}",
        CLOUD_HYPERVISOR_WARM_AGENT_GUEST_ROOT.trim_end_matches('/'),
        file_name
    );
    Ok(Some((
        BindSpec {
            host_path: parent,
            guest_path: std::path::PathBuf::from(CLOUD_HYPERVISOR_WARM_AGENT_GUEST_ROOT),
            mode: BindMode::ReadOnly,
        },
        guest_path,
    )))
}

fn validate_warm_agent_package_for_factory(
    host_path: &std::path::Path,
) -> Result<WarmAgentGuestPackageManifest, WarmAgentPackageError> {

    let distro = warm_agent_runtime_probe_distro();
    let wsl_exe = warm_agent_runtime_probe_wsl_exe();
    validate_warm_agent_package_candidate_with_runtime_probe(host_path, &distro, &wsl_exe)
}

fn warm_agent_runtime_probe_distro() -> String {
    std::env::var("HANDSHAKE_CH_DISTRO")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_WSL_DISTRO.to_string())
}

fn warm_agent_runtime_probe_wsl_exe() -> std::path::PathBuf {
    std::env::var_os("HANDSHAKE_CH_WSL_EXE")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("wsl.exe"))
}

/// Default per-run concurrency cap when the caller does not specify one: the
/// available CPU parallelism, clamped to at least 1. GPU-bound deployments
/// should pass an explicit smaller cap (one swarm session per GPU) via
/// [`build_production_swarm_coordinator`].
pub fn default_swarm_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(1)
        .max(1)
}

/// Build a fully-wired PRODUCTION [`SwarmCoordinator`]: the production factory
/// (local candle/llama + cloud dispatch), the real [`LedgerBatcher`], and a
/// [`FlightRecorderSwarmSink`] forwarding each swarm event through `emit_fn`.
///
/// - `concurrency` is the semaphore cap (defaults to [`default_swarm_concurrency`]
///   when `None`); the lifetime spawn ceiling is HBR-SWARM-002's
///   `HBR_SWARM_002_LOOP_CAP` (the `RunBudget::defaulted` default).
/// - `trace_id` is the flight-recorder trace the sink stamps onto every event.
/// - `model_lane_store` is Dexterity's embedded-SurrealDB-backed launch
///   authority. Production construction reuses its exact database handle so
///   adjacent durable stores cannot drift to another namespace/database.
///
/// The reaper is NOT started here; the owner (app state) calls
/// [`SwarmCoordinator::start_reaper`] after `.manage` so the TTL/lease reaper
/// runs for the app's lifetime.
pub fn build_production_swarm_coordinator<F>(
    ledger: LedgerBatcher,
    cloud: CloudLaneFactoryConfig,
    model_lane_store: ModelLaneStore,
    concurrency: Option<usize>,
    trace_id: uuid::Uuid,
    emit_fn: F,
) -> SwarmCoordinator
where
    F: Fn(FlightRecorderEvent) -> Result<(), String> + Send + Sync + 'static,
{
    build_production_swarm_coordinator_with_sandbox_registry(
        ledger,
        cloud,
        model_lane_store,
        None,
        None,
        concurrency,
        trace_id,
        emit_fn,
    )
}

/// Production coordinator construction with an explicit sandbox registry.
/// Warm Tier-3 model lanes use this path so the same coordinator-owned
/// [`ModelLaneStore`] becomes durable WorktreeVmRegistry authority.
pub fn build_production_swarm_coordinator_with_sandbox_registry<F>(
    ledger: LedgerBatcher,
    cloud: CloudLaneFactoryConfig,
    model_lane_store: ModelLaneStore,
    sandbox_registry: Option<Arc<SandboxAdapterRegistry>>,
    genie_x: Option<GenieXFactoryConfig>,
    concurrency: Option<usize>,
    trace_id: uuid::Uuid,
    emit_fn: F,
) -> SwarmCoordinator
where
    F: Fn(FlightRecorderEvent) -> Result<(), String> + Send + Sync + 'static,
{
    build_recorded_swarm_coordinator(
        ledger, cloud, model_lane_store, sandbox_registry, genie_x, None, concurrency, trace_id, emit_fn,
    )
}

/// `recorder` receives the inference events of the built-in engines that run with an Engine Profile.
#[allow(clippy::too_many_arguments)]
fn build_recorded_swarm_coordinator<F>(
    ledger: LedgerBatcher,
    cloud: CloudLaneFactoryConfig,
    model_lane_store: ModelLaneStore,
    sandbox_registry: Option<Arc<SandboxAdapterRegistry>>,
    genie_x: Option<GenieXFactoryConfig>,
    recorder: Option<Arc<dyn crate::flight_recorder::FlightRecorder>>,
    concurrency: Option<usize>,
    trace_id: uuid::Uuid,
    emit_fn: F,
) -> SwarmCoordinator
where
    F: Fn(FlightRecorderEvent) -> Result<(), String> + Send + Sync + 'static,
{
    let concurrency = concurrency.unwrap_or_else(default_swarm_concurrency).max(1);
    let budget = RunBudget::defaulted(concurrency).with_concurrency(concurrency);
    let config = SwarmConfig::new(budget);
    let projection_scope = model_lane_store
        .write_scope()
        .map(super::resource_scope::ExactResourceScopeAttribution::try_from_resource_scope)
        .transpose()
        .unwrap_or_else(|error| {
            panic!("production ModelLaneStore has incomplete projection scope: {error}")
        });
    let mut factory = ProductionModelSessionFactory::new(ledger.clone(), cloud, sandbox_registry)
        .with_durable_worktree_vm_store(&model_lane_store);
    factory.recorder = recorder;
    let factory = Arc::new(match genie_x {
        Some(config) => factory.with_genie_x_worker(config),
        None => factory,
    });
    // The durable Flight Recorder sink runs FIRST so its terminal-persistence
    // rejection still propagates to the lifecycle producer (the fanout returns the
    // first child error, after every child got the event). The NON-AUTHORITATIVE
    // console tee runs AFTER, also when the recorder refused the event: it mirrors
    // each event into the process-wide live debug-console hub
    // (`GET /wp1/diagnostics/console/stream`), shows an event that is sent again
    // once, and can never fail the coordinator — a full broadcast ring or absent
    // subscribers is a silent no-op.
    let flight_sink: Arc<dyn super::events::SwarmEventSink> = match projection_scope.clone() {
        Some(scope) => Arc::new(FlightRecorderSwarmSink::new_scoped(
            trace_id, scope, emit_fn,
        )),
        None => Arc::new(FlightRecorderSwarmSink::new(trace_id, emit_fn)),
    };
    let console_sink: Arc<dyn super::events::SwarmEventSink> = match projection_scope {
        Some(scope) => Arc::new(crate::console_stream::ConsoleSwarmSink::new_scoped(
            crate::console_stream::ConsoleBroadcast::shared(),
            scope,
        )),
        None => Arc::new(crate::console_stream::ConsoleSwarmSink::shared()),
    };
    let sink: Arc<dyn super::events::SwarmEventSink> =
        Arc::new(super::events::FanoutSwarmSink::new(vec![
            flight_sink,
            console_sink,
        ]));
    SwarmCoordinator::new_with_model_lane_store(config, factory, sink, ledger, model_lane_store)
}

/// High-level production routing entrypoint. The executor is deliberately not
/// supplied by the caller: it is owned by the coordinator built above and uses
/// the same embedded authority namespace as Dexterity ModelLane persistence.
pub async fn execute_production_routing_wave(
    coordinator: &SwarmCoordinator,
    execution_id: &str,
    selecting_decision_id: &str,
    authority: &super::routing::ModelLaneRoutingAuthority,
    context: super::routing_execution::ModelLaneRoutingExecutionContext,
    launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
) -> super::error::SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
    coordinator
        .execute_routing_wave(
            execution_id,
            selecting_decision_id,
            authority,
            context,
            launches,
        )
        .await
}

pub async fn execute_production_routing_lifecycle(
    coordinator: &SwarmCoordinator,
    execution_id: &str,
    selecting_decision_id: &str,
    authority: &super::routing::ModelLaneRoutingAuthority,
    context: super::routing_execution::ModelLaneRoutingExecutionContext,
    launches: Vec<super::routing_execution::ModelLaneRoutingStageLaunch>,
) -> super::error::SwarmResult<super::routing_execution::ModelLaneRoutingDispatchBatch> {
    coordinator
        .execute_routing_lifecycle(
            execution_id,
            selecting_decision_id,
            authority,
            context,
            launches,
        )
        .await
}

/// Shipped product-local operator-chat construction. Every lane write and
/// navigation/diagnostic read is stamped from the exact server-owned scope.
pub fn build_scoped_operator_chat_launch_service_with_sandbox_registry(
    surreal_storage: crate::storage::surreal::SurrealStorage,
    recorder: Arc<dyn crate::flight_recorder::FlightRecorder>,
    catalog: impl Into<Option<Arc<crate::model_runtime::catalog::ModelCatalog>>>,
    process_ledger_runtime: RetainedLedgerBatcher,
    process_reclaimer: Arc<crate::process_ledger::ScopedReclaim>,
    cloud: CloudLaneFactoryConfig,
    sandbox_registry: Option<Arc<SandboxAdapterRegistry>>,
    exact_scope: super::resource_scope::ExactResourceScopeAttribution,
    trace_id: uuid::Uuid,
) -> (
    Arc<super::operator_chat::OperatorChatLaunchService>,
    super::events::DurableSwarmFrDrain,
) {
    let outbox = crate::storage::surreal::SurrealSwarmOutboxStore::new_exact(
        surreal_storage,
        exact_scope,
    );
    build_scoped_operator_chat_launch_service_with_outbox(
        outbox,
        recorder,
        catalog.into(),
        process_ledger_runtime,
        process_reclaimer,
        cloud,
        sandbox_registry,
        None,
        None,
        trace_id,
    )
}

/// Lifecycle-aware production composition. The caller owns authentication and
/// must register `exact_scope` active in the same shared registry before this
/// service can enumerate, audit, launch, recover, cancel, or read diagnostics.
/// The compatibility entrypoint above uses an explicit legacy context and the
/// protected ModelLane boundary therefore fails closed until composition is
/// migrated; it does not mint a private lifecycle authority.
pub fn build_scoped_operator_chat_launch_service_with_sandbox_registry_and_lifecycle(
    surreal_storage: crate::storage::surreal::SurrealStorage,
    recorder: Arc<dyn crate::flight_recorder::FlightRecorder>,
    catalog: impl Into<Option<Arc<crate::model_runtime::catalog::ModelCatalog>>>,
    process_ledger_runtime: RetainedLedgerBatcher,
    process_reclaimer: Arc<crate::process_ledger::ScopedReclaim>,
    cloud: CloudLaneFactoryConfig,
    sandbox_registry: Option<Arc<SandboxAdapterRegistry>>,
    genie_x_resolver: Option<Arc<dyn GenieXHostBindingResolver>>,
    lifecycle: ResourceAccessLifecycleRegistry,
    exact_scope: ExactResourceScopeAttribution,
    trace_id: uuid::Uuid,
) -> (
    Arc<super::operator_chat::OperatorChatLaunchService>,
    super::events::DurableSwarmFrDrain,
) {
    let outbox = crate::storage::surreal::SurrealSwarmOutboxStore::new_exact(
        surreal_storage,
        exact_scope,
    );
    build_scoped_operator_chat_launch_service_with_outbox(
        outbox,
        recorder,
        catalog.into(),
        process_ledger_runtime,
        process_reclaimer,
        cloud,
        sandbox_registry,
        genie_x_resolver,
        Some(lifecycle),
        trace_id,
    )
}

pub(crate) fn build_scoped_operator_chat_launch_service_with_outbox(
    outbox: crate::storage::surreal::SurrealSwarmOutboxStore,
    recorder: Arc<dyn crate::flight_recorder::FlightRecorder>,
    catalog: Option<Arc<crate::model_runtime::catalog::ModelCatalog>>,
    process_ledger_runtime: RetainedLedgerBatcher,
    process_reclaimer: Arc<crate::process_ledger::ScopedReclaim>,
    cloud: CloudLaneFactoryConfig,
    sandbox_registry: Option<Arc<SandboxAdapterRegistry>>,
    genie_x_resolver: Option<Arc<dyn GenieXHostBindingResolver>>,
    lifecycle: Option<ResourceAccessLifecycleRegistry>,
    trace_id: uuid::Uuid,
) -> (
    Arc<super::operator_chat::OperatorChatLaunchService>,
    super::events::DurableSwarmFrDrain,
) {
    let (surreal_storage, exact_scope) = outbox.storage_and_scope();
    let surreal_storage = surreal_storage.clone();
    let resource_scope = super::resource_scope::ResourceScope::new(
        exact_scope.owner_account_id,
        exact_scope.actor_principal_id,
    )
    .with_session(exact_scope.authenticated_session_id)
    .with_access_space(exact_scope.access_space_id)
    .with_workspace(exact_scope.workspace_id.clone());
    // The person who owns this coordinator sets its limits in the settings of this workspace.
    let (settings_storage, settings_scope) = (surreal_storage.clone(), resource_scope.clone());
    let model_lane_store = match lifecycle {
        Some(lifecycle) => {
            ModelLaneStore::new_scoped_with_lifecycle(surreal_storage, resource_scope, lifecycle)
        }
        None => ModelLaneStore::new_scoped(surreal_storage, resource_scope),
    };
    let model_lane_store = match catalog.as_ref() {
        Some(catalog) => model_lane_store.with_model_catalog(Arc::clone(catalog)),
        None => model_lane_store,
    };
    let ledger = process_ledger_runtime.ledger();
    let (terminal_bridge, terminal_drain) =
        super::events::DurableSwarmFrBridge::spawn_with_surreal_outbox(
            recorder.clone(),
            outbox,
            1024,
        );
    let genie_x = genie_x_resolver.map(|resolver| GenieXFactoryConfig::new(resolver, recorder.clone()));
    let coordinator = build_recorded_swarm_coordinator(
        ledger,
        cloud,
        model_lane_store,
        sandbox_registry,
        genie_x,
        Some(recorder.clone()),
        None,
        trace_id,
        move |event| terminal_bridge.emit(event),
    )
    .with_process_reclaimer(process_reclaimer)
    .with_person_limits(settings_storage, settings_scope);
    let service = Arc::new(
        super::operator_chat::OperatorChatLaunchService::new_with_process_ledger_runtime(
            Arc::new(coordinator),
            catalog,
            recorder,
            process_ledger_runtime,
        ),
    );
    (service, terminal_drain)
}

/// Optional cloud-lane configuration the production factory needs to dispatch
/// cloud spawns. When absent, a cloud spawn returns
/// [`SwarmError::ProviderNotConfigured`] (the lane is not wired by the
/// operator). Construction of the concrete cloud adapters + credential vault is
/// owned by the app wiring (MT-205/MT-206); this struct is the seam.
#[derive(Clone)]
pub struct CloudLaneFactoryConfig {
    /// Builder for an anthropic BYOK runtime. Returns `Ok(runtime)` only when
    /// the operator has configured the lane (api key present in the vault);
    /// otherwise returns a typed not-configured reason string.
    pub anthropic: Option<Arc<dyn CloudRuntimeBuilder>>,
    /// Builder for an openai BYOK runtime (same contract as `anthropic`).
    pub openai: Option<Arc<dyn CloudRuntimeBuilder>>,
    /// Builder for the official-CLI bridge runtime (claude/codex/gemini CLI).
    /// Wired for [`ProviderKind::OfficialCli`] spawns; when `None` an
    /// OfficialCli spawn returns [`SwarmError::ProviderNotConfigured`] until the
    /// operator configures the CLI bridge.
    pub official_cli: Option<Arc<dyn CloudRuntimeBuilder>>,
    /// Provider-specific official CLI builders keyed by the picker provider id
    /// (`claude_code`, `codex`). Operator Chat uses this so selecting one CLI
    /// row does not accidentally launch through another configured template.
    pub official_cli_by_provider: HashMap<String, Arc<dyn CloudRuntimeBuilder>>,
}

impl CloudLaneFactoryConfig {
    /// A config with NO cloud lanes wired: every cloud spawn returns
    /// `ProviderNotConfigured`. This is the honest default until the operator
    /// configures BYOK credentials (MT-206).
    pub fn unconfigured() -> Self {
        Self {
            anthropic: None,
            openai: None,
            official_cli: None,
            official_cli_by_provider: HashMap::new(),
        }
    }

    /// Build a cloud-lane config from a real operator secrets vault (the same
    /// [`SecretsVault`] the cloud-lane control panel writes BYOK keys into).
    /// Each provider is wired to a [`VaultCloudRuntimeBuilder`] keyed by the
    /// lane id the operator stored the key under, so a cloud spawn actually
    /// constructs a live BYOK runtime when the operator has configured the lane.
    /// If a key is absent at spawn time the builder returns an honest
    /// not-configured reason which the factory surfaces as
    /// [`SwarmError::ProviderNotConfigured`] — never a placeholder.
    ///
    /// `anthropic_lane` / `openai_lane` are the vault lane ids (the same lane
    /// ids the cloud-lane registration uses). Pass `None` for a provider the
    /// operator has not registered; that provider then reports not-configured.
    pub fn from_vault(
        vault: Arc<dyn crate::model_runtime::cloud::SecretsVault>,
        anthropic_lane: Option<String>,
        openai_lane: Option<String>,
    ) -> Self {
        let anthropic = anthropic_lane.map(|lane| {
            Arc::new(VaultCloudRuntimeBuilder::new(
                CloudProviderFlavor::Anthropic,
                vault.clone(),
                lane,
            )) as Arc<dyn CloudRuntimeBuilder>
        });
        let openai = openai_lane.map(|lane| {
            Arc::new(VaultCloudRuntimeBuilder::new(
                CloudProviderFlavor::OpenAi,
                vault.clone(),
                lane,
            )) as Arc<dyn CloudRuntimeBuilder>
        });
        // The vault path is BYOK-only; the official-CLI lane is configured via
        // [`CloudLaneFactoryConfig::with_official_cli`].
        Self {
            anthropic,
            openai,
            official_cli: None,
            official_cli_by_provider: HashMap::new(),
        }
    }

    /// Configure (or override) the official-CLI bridge lane on this config.
    /// `spawner` is the live byte source (`LiveCliSpawner` in production) and
    /// `config_template` is the operator CLI config every cloud `load()`
    /// registers. After this call an [`ProviderKind::OfficialCli`] spawn
    /// dispatches to a [`CliBridgeCloudRuntimeBuilder`] which builds a real
    /// [`crate::model_runtime::cloud::CliBridgeModelRuntime`] when the CLI is
    /// present and returns an honest not-configured reason when it is absent.
    pub fn with_official_cli(
        self,
        spawner: Arc<dyn crate::model_runtime::cloud::CliSubprocessSpawner>,
        config: crate::model_runtime::cloud::AllowlistedCliBridgeConfig,
    ) -> Self {
        self.with_official_cli_observed(spawner, config, None)
    }

    /// Like [`Self::with_official_cli`] but threads a
    /// [`crate::model_runtime::cloud::CloudLaneObservability`] into the CLI lane
    /// so the built runtime emits `FR-EVT-LLM-INFER-{START,TOKEN,END}` (the
    /// recorder-carrying production constructors pass `Some(..)`; `None` keeps
    /// the lane FR-INFER-silent but otherwise identical).
    pub fn with_official_cli_observed(
        mut self,
        spawner: Arc<dyn crate::model_runtime::cloud::CliSubprocessSpawner>,
        config: crate::model_runtime::cloud::AllowlistedCliBridgeConfig,
        observability: Option<Arc<crate::model_runtime::cloud::CloudLaneObservability>>,
    ) -> Self {
        let mut builder = CliBridgeCloudRuntimeBuilder::new(spawner, config);
        if let Some(obs) = observability {
            builder = builder.with_observability(obs);
        }
        self.official_cli = Some(Arc::new(builder) as Arc<dyn CloudRuntimeBuilder>);
        self
    }

    /// Configure one exact official CLI provider. This is the Operator Chat path:
    /// each provider row (`claude_code`, `codex`) gets its own template so the
    /// spawn request's selected provider is load-bearing.
    pub fn with_official_cli_provider_observed(
        mut self,
        provider_id: impl Into<String>,
        spawner: Arc<dyn crate::model_runtime::cloud::CliSubprocessSpawner>,
        config: crate::model_runtime::cloud::AllowlistedCliBridgeConfig,
        observability: Option<Arc<crate::model_runtime::cloud::CloudLaneObservability>>,
    ) -> Self {
        let mut builder = CliBridgeCloudRuntimeBuilder::new(spawner, config);
        if let Some(obs) = observability {
            builder = builder.with_observability(obs);
        }
        self.official_cli_by_provider.insert(
            provider_id.into(),
            Arc::new(builder) as Arc<dyn CloudRuntimeBuilder>,
        );
        self
    }

    /// Operator Chat variant for exact official CLI providers. The launch
    /// service replays the same JSONL stdout into canonical lane messages and
    /// emits `FR-EVT-AGENT-*` evidence there, so this builder keeps LLM infer
    /// telemetry but disables the runtime's duplicate agent-activity producer.
    pub fn with_official_cli_provider_replay_captured(
        mut self,
        provider_id: impl Into<String>,
        spawner: Arc<dyn crate::model_runtime::cloud::CliSubprocessSpawner>,
        config: crate::model_runtime::cloud::AllowlistedCliBridgeConfig,
        observability: Option<Arc<crate::model_runtime::cloud::CloudLaneObservability>>,
    ) -> Self {
        let mut builder =
            CliBridgeCloudRuntimeBuilder::new(spawner, config).without_agent_activity_events();
        if let Some(obs) = observability {
            builder = builder.with_observability(obs);
        }
        self.official_cli_by_provider.insert(
            provider_id.into(),
            Arc::new(builder) as Arc<dyn CloudRuntimeBuilder>,
        );
        self
    }

    /// `from_vault` + the official-CLI lane in one shot. `cli` is `Some((spawner,
    /// config))` when the operator has configured the CLI bridge (the lane goes
    /// live), and `None` when they have not (the lane stays `None` → an honest
    /// `ProviderNotConfigured` on an OfficialCli spawn). Reuses
    /// [`Self::from_vault`] + [`Self::with_official_cli`] verbatim — no new
    /// builder logic. `spawner` is the `LiveCliSpawner` in production.
    pub fn from_vault_with_cli(
        vault: Arc<dyn crate::model_runtime::cloud::SecretsVault>,
        anthropic_lane: Option<String>,
        openai_lane: Option<String>,
        cli: Option<(
            Arc<dyn crate::model_runtime::cloud::CliSubprocessSpawner>,
            crate::model_runtime::cloud::AllowlistedCliBridgeConfig,
        )>,
    ) -> Self {
        let base = Self::from_vault(vault, anthropic_lane, openai_lane);
        match cli {
            Some((spawner, cfg)) => base.with_official_cli(spawner, cfg),
            None => base,
        }
    }
}

/// A real cloud-runtime builder for the official-CLI bridge lane. Mirrors
/// [`VaultCloudRuntimeBuilder`] but the "credential preflight" becomes a
/// CLI-executable-exists / configured-bridge preflight: a missing/unconfigured
/// CLI yields an honest not-configured reason that the factory surfaces as
/// [`SwarmError::ProviderNotConfigured`]. On success it drives the real
/// [`CliBridgeModelRuntime::load`] (which re-validates the config and mints the
/// runtime-keyed [`ModelId`]) and hands the swarm an `Arc<dyn ModelRuntime>`
/// whose `generate` streams the CLI's live stdout as tokens — auto-captured by
/// the swarm capture seam into the in-app terminal panel.
/// WP-1 MT-012: apply the operator-selected on-disk location to a CLI bridge
/// config so a CLI lane truly runs in that directory. This is the real cwd
/// plumbing that closes the F10 gap (`SpawnRequest.working_dir` was
/// recorded-attribution-only; `CliBridgeConfig.working_dir` is the real
/// subprocess cwd via `LiveCliSpawner`). A blank/absent selection keeps the
/// template's configured `working_dir` unchanged.
pub fn cli_bridge_config_with_working_dir(
    template: crate::model_runtime::cloud::CliBridgeConfig,
    working_dir: Option<&str>,
) -> crate::model_runtime::cloud::CliBridgeConfig {
    match working_dir {
        Some(dir) if !dir.trim().is_empty() => crate::model_runtime::cloud::CliBridgeConfig {
            working_dir: Some(std::path::PathBuf::from(dir)),
            ..template
        },
        _ => template,
    }
}

pub struct CliBridgeCloudRuntimeBuilder {
    spawner: Arc<dyn crate::model_runtime::cloud::CliSubprocessSpawner>,
    config_template: crate::model_runtime::cloud::CliBridgeConfig,
    model_allowlist: crate::model_runtime::cloud::CliModelAllowlist,
    /// Optional cloud-lane observability threaded into the built
    /// [`crate::model_runtime::cloud::CliBridgeModelRuntime`] so its `generate`
    /// emits `FR-EVT-LLM-INFER-{START,TOKEN,END}`. `None` => no FR-INFER events
    /// (e.g. a recorder-less wiring); generation is identical either way.
    lane_obs: Option<Arc<crate::model_runtime::cloud::CloudLaneObservability>>,
    /// Whether JSON-stream CLI output should be converted into runtime-level
    /// structured `FR-EVT-AGENT-*` evidence. Defaults to true; replay-captured
    /// callers disable it and emit agent evidence from their canonical capture
    /// path instead.
    emit_agent_activity_events: bool,
}

impl CliBridgeCloudRuntimeBuilder {
    pub fn new(
        spawner: Arc<dyn crate::model_runtime::cloud::CliSubprocessSpawner>,
        config: crate::model_runtime::cloud::AllowlistedCliBridgeConfig,
    ) -> Self {
        let (config_template, model_allowlist) = config.into_parts();
        Self {
            spawner,
            config_template,
            model_allowlist,
            lane_obs: None,
            emit_agent_activity_events: true,
        }
    }

    /// Attach cloud-lane observability so the built CLI runtime emits
    /// `FR-EVT-LLM-INFER-*` events.
    pub fn with_observability(
        mut self,
        lane_obs: Arc<crate::model_runtime::cloud::CloudLaneObservability>,
    ) -> Self {
        self.lane_obs = Some(lane_obs);
        self
    }

    pub fn without_agent_activity_events(mut self) -> Self {
        self.emit_agent_activity_events = false;
        self
    }

    /// Build the OfficialCli `LoadSpec`: provider=OfficialCli, engine_origin
    /// carries the allowlisted CLI model name. Mirrors
    /// [`VaultCloudRuntimeBuilder::cloud_load_spec`] but on the OfficialCli lane.
    fn cli_load_spec(&self, model_name: &str) -> crate::model_runtime::LoadSpec {
        use crate::model_runtime::{
            KvCachePolicy, LoadSpec, ModelCapabilities, RuntimeKind, SamplingParams,
        };
        LoadSpec {
            artifact_path: std::path::PathBuf::new(),
            sha256_expected: String::new(),
            runtime_kind: RuntimeKind::Candle, // unused by the CLI bridge load
            sampling_defaults: SamplingParams::default(),
            kv_cache_policy: KvCachePolicy::default(),
            declared_capabilities: ModelCapabilities::default(),
            provider: ProviderKind::OfficialCli,
            engine_origin: Some(model_name.to_string()),
            external_engine_import: None,
        }
    }
}

#[async_trait]
impl CloudRuntimeBuilder for CliBridgeCloudRuntimeBuilder {
    fn provider(&self) -> ProviderKind {
        ProviderKind::OfficialCli
    }

    async fn build_loaded(
        &self,
        model_name: &str,
        invocation_context: Option<crate::model_runtime::cloud::CliInvocationContext>,
        working_dir: Option<&str>,
    ) -> Result<CloudLiveRuntime, String> {
        // Honest CLI-executable preflight: a missing/unconfigured CLI is the
        // genuine not-configured runtime condition (the factory turns this into
        // ProviderNotConfigured). `register_bridge`'s own exe-exists check at
        // load() is the second, redundant honest guard.
        if !self.config_template.executable_path.exists() {
            return Err(format!(
                "official CLI executable not found at '{}'; configure the CLI bridge \
                 (claude/codex/gemini) path to enable the official_cli lane",
                self.config_template.executable_path.display()
            ));
        }

        // WP-1 MT-012: plumb the operator-selected working_dir onto THIS session's
        // CLI config so the launched subprocess truly runs in that directory
        // (`CliBridgeConfig.working_dir` -> `LiveCliSpawner` `cmd.current_dir`).
        // Before MT-012 the config_template's working_dir was the only source and
        // SpawnRequest.working_dir was recorded-attribution-only.
        let session_config =
            cli_bridge_config_with_working_dir(self.config_template.clone(), working_dir);
        let mut rt = crate::model_runtime::cloud::CliBridgeModelRuntime::new(
            self.spawner.clone(),
            crate::model_runtime::cloud::AllowlistedCliBridgeConfig::new(
                session_config,
                self.model_allowlist.clone(),
            ),
        );
        let invocation_context = invocation_context.ok_or_else(|| {
            "official CLI bridge requires authoritative SpawnRequest invocation context".to_string()
        })?;
        let missing = [
            (
                invocation_context.requested_trust_class.is_none(),
                "requested_trust_class",
            ),
            (
                invocation_context.requested_isolation_tier.is_none(),
                "requested_isolation_tier",
            ),
            (
                invocation_context.requested_sandbox_capabilities.is_none(),
                "requested_sandbox_capabilities",
            ),
            (
                invocation_context.requested_net_policy.is_none(),
                "requested_net_policy",
            ),
            (
                invocation_context
                    .requested_execution_policy_ref
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .is_none(),
                "requested_execution_policy_ref",
            ),
        ]
        .into_iter()
        .filter_map(|(is_missing, field)| is_missing.then_some(field))
        .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(format!(
                "official CLI bridge missing authoritative sandbox posture fields: {}",
                missing.join(", ")
            ));
        }
        rt = rt.with_invocation_context(invocation_context);
        if !self.emit_agent_activity_events {
            rt = rt.without_agent_activity_events();
        }
        // Thread the cloud-lane observability so the CLI lane emits
        // FR-EVT-LLM-INFER-{START,TOKEN,END} like the BYOK siblings, when a
        // recorder was wired (production_with_*_recorder).
        if let Some(obs) = self.lane_obs.clone() {
            rt = rt.with_lane_observability(obs);
        }
        let model_id = rt.load(self.cli_load_spec(model_name)).await.map_err(|e| {
            format!("official CLI bridge load for model '{model_name}' failed: {e}")
        })?;
        Ok(CloudLiveRuntime {
            runtime: Arc::new(rt),
            model_id,
        })
    }
}

/// Which concrete BYOK adapter a [`VaultCloudRuntimeBuilder`] constructs. Both
/// adapters already implement [`ModelRuntime`] (load / generate / score / embed
/// / cancel) so the swarm factory wraps them with no further glue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudProviderFlavor {
    Anthropic,
    OpenAi,
}

impl CloudProviderFlavor {
    fn provider_kind(self) -> ProviderKind {
        // Both BYOK flavors live on the ByokCloud provider lane; the flavor
        // selects which concrete adapter/wire-protocol is constructed.
        ProviderKind::ByokCloud
    }

    fn default_api_base(self) -> &'static str {
        match self {
            // Bare host (no `/v1`); the adapters append their documented paths.
            CloudProviderFlavor::Anthropic => "https://api.anthropic.com",
            CloudProviderFlavor::OpenAi => "https://api.openai.com/v1",
        }
    }

    fn adapter_label(self) -> &'static str {
        match self {
            CloudProviderFlavor::Anthropic => "anthropic_byok",
            CloudProviderFlavor::OpenAi => "openai_byok",
        }
    }
}

/// A real cloud-runtime builder backed by the operator [`SecretsVault`] and the
/// shipped BYOK adapters. On `build_loaded` it:
///
/// 1. Fetches the operator API key for its lane from the vault. If the key is
///    absent (`NoSecretForLane`) it returns an honest not-configured reason —
///    the factory turns that into [`SwarmError::ProviderNotConfigured`]. The
///    key is fetched on demand per `build` and never stored on the builder.
/// 2. Constructs the concrete BYOK adapter ([`AnthropicByokRuntime`] /
///    [`OpenAiByokRuntime`]) with a [`VaultApiKeyProvider`] (so the live
///    generate path re-fetches the key per call) + a real tracing audit sink.
/// 3. Drives the adapter's real `load(LoadSpec{provider: ByokCloud,
///    engine_origin: model_name})`, which allowlist-gates the model name and
///    mints the runtime-keyed [`ModelId`]. A non-allowlisted model name or a
///    load failure surfaces as a not-configured reason (genuine runtime
///    condition).
///
/// The returned [`CloudLiveRuntime`] hands the swarm an `Arc<dyn ModelRuntime>`
/// whose `generate` is the adapter's real HTTP/SSE streaming path — so a cloud
/// session spawned through the coordinator runs the real provider when the
/// operator has stored a key, and fails honestly when they have not.
pub struct VaultCloudRuntimeBuilder {
    flavor: CloudProviderFlavor,
    vault: Arc<dyn crate::model_runtime::cloud::SecretsVault>,
    lane: String,
    api_base: String,
}

impl VaultCloudRuntimeBuilder {
    pub fn new(
        flavor: CloudProviderFlavor,
        vault: Arc<dyn crate::model_runtime::cloud::SecretsVault>,
        lane: impl Into<String>,
    ) -> Self {
        Self {
            flavor,
            vault,
            lane: lane.into(),
            api_base: flavor.default_api_base().to_string(),
        }
    }

    /// Override the provider API base (e.g. an Azure/OpenAI-compatible gateway
    /// or a test server). Defaults to the official provider host.
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    /// Construct the BYOK adapter's `ApiKeyProvider` bound to this lane. The
    /// provider re-fetches the secret from the vault on every call, so the key
    /// is never cached in the adapter struct (matches the BYOK redaction
    /// contract).
    ///
    /// We use a local `DynVaultApiKeyProvider` rather than the crate's
    /// `VaultApiKeyProvider<V>` because the latter is generic over a sized
    /// concrete vault, whereas the swarm wiring carries an erased
    /// `Arc<dyn SecretsVault>` (one config can mix vault impls). The local
    /// provider holds the trait object and dispatches dynamically.
    fn key_provider(&self) -> Arc<dyn crate::model_runtime::cloud::ApiKeyProvider> {
        Arc::new(DynVaultApiKeyProvider {
            vault: self.vault.clone(),
            lane: self.lane.clone(),
        })
    }

    /// Build the cloud `LoadSpec` for the BYOK adapters: provider=ByokCloud,
    /// engine_origin carries the allowlisted cloud model name. The local-only
    /// fields (artifact_path / sha256) are unused by the cloud adapters' load
    /// (they read only `provider` + `engine_origin`), so a synthetic empty
    /// artifact path + empty sha is the honest no-local-artifact shape.
    fn cloud_load_spec(&self, model_name: &str) -> crate::model_runtime::LoadSpec {
        use crate::model_runtime::{
            KvCachePolicy, LoadSpec, ModelCapabilities, RuntimeKind, SamplingParams,
        };
        LoadSpec {
            artifact_path: std::path::PathBuf::new(),
            sha256_expected: String::new(),
            runtime_kind: RuntimeKind::Candle, // unused by cloud load; placeholder
            sampling_defaults: SamplingParams::default(),
            kv_cache_policy: KvCachePolicy::default(),
            declared_capabilities: ModelCapabilities::default(),
            provider: ProviderKind::ByokCloud,
            engine_origin: Some(model_name.to_string()),
            external_engine_import: None,
        }
    }
}

#[async_trait]
impl CloudRuntimeBuilder for VaultCloudRuntimeBuilder {
    fn provider(&self) -> ProviderKind {
        self.flavor.provider_kind()
    }

    async fn build_loaded(
        &self,
        model_name: &str,
        // BYOK adapters do not spawn a local child, so the process invocation
        // context is unused here; accepted to satisfy the uniform trait.
        _invocation_context: Option<crate::model_runtime::cloud::CliInvocationContext>,
        // BYOK/remote lanes run over HTTP with no local subprocess, so the
        // operator working_dir has no cwd meaning here (MT-012).
        _working_dir: Option<&str>,
    ) -> Result<CloudLiveRuntime, String> {
        // (1) Honest credential preflight: a missing key is the genuine
        // not-configured runtime condition. We fetch through the SAME vault
        // lane the live generate path will use so there is no divergence
        // between "configured" here and "usable" at generate time.
        if let Err(err) = self.vault.get(&self.lane) {
            return Err(format!(
                "no API key in the operator secrets vault for lane '{}' ({}); store a key via the \
                 cloud-lane control panel to enable the {} lane",
                self.lane,
                err,
                self.flavor.adapter_label(),
            ));
        }

        let key_provider = self.key_provider();
        let audit_sink: Arc<dyn crate::model_runtime::cloud::CloudInvocationAuditSink> =
            Arc::new(TracingCloudAuditSink::new(self.flavor.adapter_label()));

        // (2)+(3): construct the concrete BYOK adapter and drive its REAL
        // allowlist-gated load to mint the runtime-keyed ModelId. A
        // non-allowlisted model name or any load failure is a genuine runtime
        // condition surfaced as a not-configured reason.
        let (runtime, model_id): (Arc<dyn ModelRuntime>, ModelId) = match self.flavor {
            CloudProviderFlavor::Anthropic => {
                let mut rt = crate::model_runtime::cloud::AnthropicByokRuntime::new(
                    self.api_base.clone(),
                    key_provider,
                    audit_sink,
                );
                let id = rt
                    .load(self.cloud_load_spec(model_name))
                    .await
                    .map_err(|e| {
                        format!("anthropic BYOK load for model '{model_name}' failed: {e}")
                    })?;
                (Arc::new(rt), id)
            }
            CloudProviderFlavor::OpenAi => {
                let mut rt = crate::model_runtime::cloud::OpenAiByokRuntime::new(
                    self.api_base.clone(),
                    key_provider,
                    audit_sink,
                );
                let id = rt
                    .load(self.cloud_load_spec(model_name))
                    .await
                    .map_err(|e| {
                        format!("openai BYOK load for model '{model_name}' failed: {e}")
                    })?;
                (Arc::new(rt), id)
            }
        };

        Ok(CloudLiveRuntime { runtime, model_id })
    }
}

/// Erased-vault [`ApiKeyProvider`] for the swarm cloud lane. Holds an
/// `Arc<dyn SecretsVault>` + a lane id and re-fetches the secret on every call,
/// so the key is never cached in the adapter struct (BYOK redaction contract).
/// Zeroizing ownership transfers directly from the vault to the adapter.
struct DynVaultApiKeyProvider {
    vault: Arc<dyn crate::model_runtime::cloud::SecretsVault>,
    lane: String,
}

impl crate::model_runtime::cloud::ApiKeyProvider for DynVaultApiKeyProvider {
    fn fetch_api_key(
        &self,
    ) -> Result<
        crate::model_runtime::cloud::TransientApiKey,
        crate::model_runtime::cloud::OpenAiByokError,
    > {
        self.vault
            .get(&self.lane)
            .map(crate::model_runtime::cloud::TransientApiKey::from_zeroizing)
            .map_err(|err| {
                use crate::model_runtime::cloud::{ApiKeyFetchCode, SecretsVaultError};
                let code = match err {
                    SecretsVaultError::EmptyLaneId => ApiKeyFetchCode::VaultEmptyLaneId,
                    SecretsVaultError::EmptySecretValue => ApiKeyFetchCode::VaultEmptySecretValue,
                    SecretsVaultError::NoSecretForLane(_) => ApiKeyFetchCode::VaultNoSecretForLane,
                    SecretsVaultError::LockPoisoned(_) => ApiKeyFetchCode::VaultLockPoisoned,
                    SecretsVaultError::KeychainBackend(_) => ApiKeyFetchCode::VaultKeychainBackend,
                };
                crate::model_runtime::cloud::OpenAiByokError::ApiKeyFetch { code }
            })
    }
}

/// Real cloud-invocation audit sink: emits each [`CloudInvocationAuditRow`]
/// through `tracing` at INFO with the adapter label. This is a genuine,
/// leak-free observability sink (the API key is never part of the row), not a
/// mock — every BYOK lifecycle row (Started/Succeeded/Failed/Cancelled) is
/// recorded to the structured log. A durable sink can replace this
/// without touching the adapters (the runtime is sink-agnostic).
struct TracingCloudAuditSink {
    adapter: &'static str,
}

impl TracingCloudAuditSink {
    fn new(adapter: &'static str) -> Self {
        Self { adapter }
    }
}

impl crate::model_runtime::cloud::CloudInvocationAuditSink for TracingCloudAuditSink {
    fn record(
        &self,
        row: crate::model_runtime::cloud::CloudInvocationAuditRow,
    ) -> Result<(), crate::model_runtime::cloud::OpenAiByokError> {
        tracing::info!(
            target: "handshake_core::swarm_orchestration::cloud_audit",
            adapter = self.adapter,
            model_id = %row.model_id,
            model_name = %row.openai_model_name,
            status = ?row.status,
            started_at = %row.started_at_utc,
            finished_at = ?row.finished_at_utc,
            "cloud BYOK invocation audit row"
        );
        Ok(())
    }
}

/// Seam that builds a live cloud `ModelRuntime` for a given allowlisted model
/// name, or reports that the lane is not configured. The app supplies a real
/// implementation backed by the secrets vault + the BYOK adapters (MT-206); the
/// factory only consumes this trait so it carries no reqwest/keychain specifics.
#[async_trait]
pub trait CloudRuntimeBuilder: Send + Sync + 'static {
    /// Provider this builder serves (for error reporting).
    fn provider(&self) -> ProviderKind;

    /// Build a loaded cloud runtime for `model_name`. Returns
    /// `Err(not_configured_reason)` when credentials/prereqs are absent — a
    /// real runtime condition, surfaced by the factory as
    /// [`SwarmError::ProviderNotConfigured`].
    ///
    /// `invocation_context` carries the authoritative owner, WP/MT, role,
    /// parent/session, trace, and selected-model attribution composed from the
    /// spawn request. Official-CLI builders require it and pass it verbatim into
    /// every child invocation; remote BYOK builders accept and ignore it because
    /// they do not spawn a local process.
    /// `working_dir` is the operator-selected on-disk location for this session
    /// (WP-1 MT-012). For the official-CLI bridge lane it becomes the REAL
    /// subprocess cwd (`CliBridgeConfig.working_dir`); BYOK/remote lanes have no
    /// local cwd and ignore it. `None` uses the builder's configured default.
    async fn build_loaded(
        &self,
        model_name: &str,
        invocation_context: Option<crate::model_runtime::cloud::CliInvocationContext>,
        working_dir: Option<&str>,
    ) -> Result<CloudLiveRuntime, String>;
}

/// A built, loaded cloud runtime plus the model id its `load` minted. The
/// factory wraps this into a [`LiveSession`] whose teardown unloads the cloud
/// model handle.
pub struct CloudLiveRuntime {
    pub runtime: Arc<dyn ModelRuntime>,
    pub model_id: ModelId,
}

#[derive(Clone)]
struct DurableWorktreeVmStore {
    storage: crate::storage::surreal::SurrealStorage,
    access: super::resource_scope::ResourceAccessContext,
}

#[derive(Clone)]
struct PendingWarmVmCreate {
    registry: Arc<super::worktree_vm_registry::WorktreeVmRegistry>,
    worktree_id: String,
    /// Exact durable/in-memory binding fence created by this factory attempt. A
    /// worktree id or ProcessHandle alone is routing identity, not cleanup
    /// ownership: an ABA successor may reuse either key after this attempt.
    binding_identity: super::worktree_vm_registry::WorktreeVmBindingIdentity,
}

/// The production model session factory.
pub struct ProductionModelSessionFactory {
    ledger: LedgerBatcher,
    cloud: CloudLaneFactoryConfig,
    /// Optional sandbox adapter registry (WP-KERNEL-004 wave 1). When present, a
    /// Local+LlamaCpp spawn whose `isolation_tier == Some(Tier3Microvm)` routes
    /// to [`Self::create_sandboxed_local`], which selects the microVM adapter
    /// and runs the boxed model inside it. `None` => sandbox routing is
    /// unavailable and a Tier-3 request fails loud with a typed error (never
    /// silently downgraded to an in-process spawn). Threaded by the app at
    /// startup (Integrate phase); the handshake_core change compiles with `None`.
    sandbox_registry: Option<Arc<SandboxAdapterRegistry>>,
    /// Embedded SurrealDB + account authority shared with the coordinator's
    /// ModelLaneStore. When present, every worktree -> microVM binding survives
    /// factory/registry reconstruction and is filtered to the same account.
    durable_worktree_vm_store: Option<DurableWorktreeVmStore>,
    /// One lifecycle registry per selected adapter. Keeping this map inside the
    /// factory makes every warm session for the same worktree converge on the
    /// same in-process serialization point while embedded SurrealDB remains canonical
    /// across component restarts.
    worktree_vm_registries:
        Mutex<HashMap<String, Arc<super::worktree_vm_registry::WorktreeVmRegistry>>>,
    /// Ends the checks of earlier VMs in all of these registries.
    shutdown: CancellationToken,
    /// VM resources that crossed their durable bind boundary but whose
    /// `LiveSession` has not yet been returned. Entries intentionally survive
    /// cancellation of the async create future so the coordinator can await
    /// exact compensation even though no ProcessLedger START exists yet.
    pending_warm_vm_creates: Mutex<HashMap<ModelInstanceId, PendingWarmVmCreate>>,
    /// Synthetic pid base for in-process sessions (candle / cloud run in-process
    /// — there is no separate OS process). A monotonic offset keeps ledger pids
    /// distinct per instance so START/STOP rows correlate one-to-one.
    pid_base: u32,
    genie_x: Option<GenieXFactoryConfig>,
    genie_x_creates: Mutex<HashMap<ModelInstanceId, Arc<PendingGenieXCreate>>>,
    /// The loaded models that an Engine Profile of a built-in engine can name.
    model_catalog: Option<Arc<crate::model_runtime::ModelCatalog>>,
    recorder: Option<Arc<dyn crate::flight_recorder::FlightRecorder>>,
}

/// The Engine Profile of a launch on a built-in engine, checked against the catalog before the model is loaded.
struct PinnedLocalLaunch {
    profile: handshake_dexterity::ResolvedProfile,
    /// What the loader compares. The digest of the profile covers more for safetensors.
    weights_sha256: String,
    /// The model of the catalog. The backend loaded it when it started and may hold it still.
    at_start: ModelId,
    chat_models: Arc<ChatModels>,
}

impl PinnedLocalLaunch {
    fn context_limit(&self) -> u32 {
        self.profile.profile().preset.context_limit
    }

    /// Binds the profile to what the runtime reports after the load. Another device than the CPU is an error and is
    /// never reported as the CPU.
    fn observed(
        self,
        runtime: &dyn ModelRuntime,
        model_id: ModelId,
        on_cpu: bool,
        count_prompt: Arc<dyn Fn(&str) -> Result<u64, crate::model_runtime::ModelRuntimeError> + Send + Sync>,
    ) -> SwarmResult<crate::llm::PinnedInProcessRun> {
        let failed = |error: String| SwarmError::FactoryFailed(error);
        if !on_cpu {
            return Err(failed("the engine did not load the model on the CPU, as its engine profile asks".into()));
        }
        let content_sha256 = runtime.artifact_integrity(model_id)
            .map_err(|error| failed(error.to_string()))?.profile_content_sha256().to_owned();
        let model = &self.profile.profile().model;
        if content_sha256 != model.content_sha256 {
            return Err(failed("the files of the model have changed since its engine profile was made".into()));
        }
        let context_tokens = runtime.execution_profile(model_id)
            .map_err(|error| failed(error.to_string()))?.max_context_tokens;
        let engine = self.profile.profile().engine;
        Ok(crate::llm::PinnedInProcessRun {
            profile: self.profile,
            content_sha256,
            runtime: handshake_dexterity::RuntimeCapability { engine, device: handshake_dexterity::Device::Cpu },
            context_tokens,
            count_prompt,
        })
    }
}

impl ProductionModelSessionFactory {
    /// Build a factory that supports the local candle + llama.cpp paths, the
    /// supplied cloud-lane config, and (when `sandbox_registry` is `Some`) the
    /// Tier-3 microVM sandbox route. Pass [`CloudLaneFactoryConfig::unconfigured`]
    /// for a local-only deployment and `None` for the registry when sandbox
    /// routing is not wired.
    pub fn new(
        ledger: LedgerBatcher,
        cloud: CloudLaneFactoryConfig,
        sandbox_registry: Option<Arc<SandboxAdapterRegistry>>,
    ) -> Self {
        Self {
            ledger,
            cloud,
            sandbox_registry,
            durable_worktree_vm_store: None,
            worktree_vm_registries: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            pending_warm_vm_creates: Mutex::new(HashMap::new()),
            pid_base: 50_000,
            genie_x: None,
            genie_x_creates: Mutex::new(HashMap::new()),
            model_catalog: None,
            recorder: None,
        }
    }

    /// Convenience: local-only factory (no cloud lanes, no sandbox registry).
    /// Cloud spawns return `ProviderNotConfigured`; Tier-3 sandbox spawns return
    /// a typed `FactoryFailed` (no registry to select a microVM adapter).
    pub fn local_only(ledger: LedgerBatcher) -> Self {
        Self::new(ledger, CloudLaneFactoryConfig::unconfigured(), None)
    }

    /// Thread a sandbox adapter registry so Tier-3 microVM routing is available.
    pub fn with_sandbox_registry(mut self, registry: Arc<SandboxAdapterRegistry>) -> Self {
        self.sandbox_registry = Some(registry);
        self
    }

    /// Bind warm worktree-VM lifecycle persistence to the exact store authority
    /// the coordinator uses for its ModelLane records.
    pub fn with_durable_worktree_vm_store(mut self, store: &ModelLaneStore) -> Self {
        self.durable_worktree_vm_store = Some(DurableWorktreeVmStore {
            storage: store.surreal_storage().clone(),
            access: store.access().clone(),
        });
        self.model_catalog = store.model_catalog();
        self
    }

    /// The Engine Profile of a launch on `engine`, or `None` when the launch has none.
    fn pinned_local_launch(
        &self,
        request: &SpawnRequest,
        engine: handshake_dexterity::Engine,
    ) -> SwarmResult<Option<PinnedLocalLaunch>> {
        let Some(snapshot) = request.dexterity_launch.as_ref().and_then(|launch| launch.engine_profile.as_ref()) else {
            return Ok(None);
        };
        let refused = |reason: &str| SwarmError::FactoryFailed(format!("engine profile: {reason}"));
        snapshot.validate().map_err(|_| refused("the fingerprint differs"))?;
        if snapshot.profile.engine != engine
            || request.model_artifact_sha256.as_deref() != Some(snapshot.profile.model.content_sha256.as_str())
        {
            return Err(refused("the launch names another engine or model"));
        }
        let (catalog, entry) = self.model_catalog.as_ref()
            .and_then(|catalog| Some((catalog, catalog.entry_for_engine_profile(&snapshot.profile)?)))
            .filter(|(_, entry)| request.model_artifact_path() == Some(entry.artifact_path.as_str()))
            .ok_or_else(|| refused("its model is not loaded in this backend"))?;
        let profile = handshake_dexterity::Registry::new(vec![snapshot.profile.clone()])
            .and_then(|registry| registry.resolve(&snapshot.profile.id))
            .map_err(|error| refused(&error.to_string()))?;
        let at_start = uuid::Uuid::parse_str(&entry.model_id).map_err(|error| refused(&error.to_string()))?.into();
        Ok(Some(PinnedLocalLaunch {
            profile,
            weights_sha256: entry.artifact_sha256,
            at_start,
            chat_models: catalog.chat_models().clone(),
        }))
    }

    /// The session of a launch that an Engine Profile of a built-in engine pins. The loading policy decides whether
    /// `load` runs, and whether the model stays loaded after the session.
    async fn create_on_chat_model<F>(
        &self,
        request: &SpawnRequest,
        pinned: PinnedLocalLaunch,
        context_tokens: Option<u32>,
        engine: ProcessEngineKind,
        load: impl FnOnce() -> F,
    ) -> SwarmResult<LiveSession>
    where
        F: std::future::Future<Output = Result<FreshModel, crate::model_runtime::ModelRuntimeError>>,
    {
        let resource_scope = self.require_exact_resource_scope("local model launch")?;
        let key = ChatModelKey {
            engine: request.runtime_binding,
            content_sha256: pinned.profile.profile().model.content_sha256.clone(),
            context_tokens,
        };
        let chat_models = pinned.chat_models.clone();
        let model = chat_models.take(key, pinned.at_start, self.recorder.clone(), load).await
            .map_err(|error| SwarmError::FactoryFailed(error.to_string()))?;
        let model_id = model.id();
        let ending = model.clone();
        let teardown: SessionTeardown = Arc::new(move || {
            let model = ending.clone();
            Box::pin(async move {
                model.end().await
                    .map_err(|error| SwarmError::Internal(format!("the model of the run was not unloaded: {error}")))
            })
        });
        let counting = model.clone();
        let count_prompt = Arc::new(move |prompt: &str| counting.count_prompt_tokens(model_id, prompt));
        let run = match pinned.observed(&*model, model_id, model.on_cpu(), count_prompt) {
            Ok(run) => run,
            Err(error) => return Err(end_unrecorded_runtime(error, &teardown).await),
        };
        // Record the START only AFTER the load succeeded so a load failure never
        // leaves an orphan START (C7).
        let os_pid = self.synthetic_pid(request);
        let record_id = match self.record_start(request, &resource_scope, model_id, os_pid, engine) {
            Ok(record_id) => record_id,
            Err(error) => return Err(end_unrecorded_runtime(error, &teardown).await),
        };
        let client = self.pinned_client(model.clone(), model_id, run);
        let mut live = LiveSession::new(model, model_id, CancellationToken::new(), teardown, record_id, os_pid);
        // The START carries no OS pid. The cleanup compares the two exactly and refuses the
        // STOP of a session that claims one.
        live.ledger_os_pid = None;
        Ok(live.with_llm_client(client))
    }

    /// The client that holds every request of a session to its Engine Profile.
    fn pinned_client(
        &self,
        runtime: Arc<dyn ModelRuntime>,
        model_id: ModelId,
        run: crate::llm::PinnedInProcessRun,
    ) -> Arc<dyn crate::llm::LlmClient> {
        use crate::llm::ModelRuntimeLlmClient;
        let client = match &self.recorder {
            Some(recorder) => ModelRuntimeLlmClient::new_recorded(runtime, model_id, recorder.clone()),
            None => ModelRuntimeLlmClient::new(runtime, model_id),
        };
        Arc::new(client.pinned_to(run))
    }

    /// Fail closed before any provider, process-ledger, or sandbox side effect
    /// when this factory is coordinator-bound to a protected ModelLane scope.
    /// Standalone factories intentionally have no ModelLane boundary and retain
    /// their existing behavior.
    fn require_active_model_lane_lifecycle(&self) -> SwarmResult<()> {
        let Some(store) = &self.durable_worktree_vm_store else {
            return Ok(());
        };
        store.access.require_lifecycle_active().map_err(|denied| {
            SwarmError::FactoryFailed(format!(
                "{}: authenticated resource context is not active",
                denied.reason_code()
            ))
        })
    }

    fn require_cloud_resource_scope(&self) -> SwarmResult<ExactResourceScopeAttribution> {
        self.require_exact_resource_scope("cloud provider dispatch")
    }

    /// The complete scope of the server-owned access this factory is bound to. The
    /// process ledger accepts no row without it, so a launch asks before it opens or
    /// loads anything.
    fn require_exact_resource_scope(
        &self,
        action: &str,
    ) -> SwarmResult<ExactResourceScopeAttribution> {
        self.durable_worktree_vm_store
            .as_ref()
            .and_then(|store| store.access.write_scope())
            .and_then(|scope| ExactResourceScopeAttribution::try_from_resource_scope(scope).ok())
            .ok_or_else(|| {
                SwarmError::FactoryFailed(format!(
                    "RESOURCE_SCOPE_EXACT_REQUIRED: {action} requires complete server-owned scope"
                ))
            })
    }

    /// The scope for the START of a microVM session, read before the VM exists so that
    /// an access that ends during the load cannot leave the row without a scope. Only a
    /// standalone factory without a ModelLane store has none; a ledger that checks the
    /// scope then refuses the START.
    fn sandbox_start_scope(&self) -> SwarmResult<Option<ExactResourceScopeAttribution>> {
        match &self.durable_worktree_vm_store {
            Some(_) => self
                .require_exact_resource_scope("sandboxed model launch")
                .map(Some),
            None => Ok(None),
        }
    }

    fn worktree_vm_registry_for(
        &self,
        adapter: Arc<dyn crate::sandbox::SandboxAdapter>,
    ) -> SwarmResult<Arc<super::worktree_vm_registry::WorktreeVmRegistry>> {
        let adapter_id = adapter.capabilities().adapter_id.to_string();
        let mut registries = self.worktree_vm_registries.lock().map_err(|error| {
            SwarmError::FactoryFailed(format!(
                "warm VM worktree registry map is poisoned: {error}"
            ))
        })?;
        if let Some(registry) = registries.get(&adapter_id) {
            return Ok(Arc::clone(registry));
        }
        let registry = match &self.durable_worktree_vm_store {
            Some(store) => {
                let storage = store.storage.clone();
                Arc::new(
                    super::worktree_vm_registry::WorktreeVmRegistry::new_durable(
                        adapter,
                        storage,
                        store.access.clone(),
                    )
                    .with_shutdown(self.shutdown.clone()),
                )
            }
            None => Arc::new(super::worktree_vm_registry::WorktreeVmRegistry::new(
                adapter,
            )),
        };
        registries.insert(adapter_id, Arc::clone(&registry));
        Ok(registry)
    }

    fn synthetic_pid(&self, request: &SpawnRequest) -> u32 {
        self.pid_base.wrapping_add(request.instance_id.instance)
    }

    fn register_pending_warm_vm_create(
        &self,
        request: &SpawnRequest,
        registry: Arc<super::worktree_vm_registry::WorktreeVmRegistry>,
        worktree_id: &str,
        binding_identity: super::worktree_vm_registry::WorktreeVmBindingIdentity,
    ) -> SwarmResult<()> {
        let mut pending = self.pending_warm_vm_creates.lock().map_err(|error| {
            SwarmError::FactoryFailed(format!("pending warm VM create map is poisoned: {error}"))
        })?;
        pending.insert(
            request.instance_id,
            PendingWarmVmCreate {
                registry,
                worktree_id: worktree_id.to_string(),
                binding_identity,
            },
        );
        Ok(())
    }

    fn clear_pending_warm_vm_create(&self, instance_id: ModelInstanceId) {
        if let Ok(mut pending) = self.pending_warm_vm_creates.lock() {
            pending.remove(&instance_id);
        }
    }

    /// Record a real process-ledger START row for an in-process model session,
    /// returning the record id the teardown STOP must match (C7). On a ledger
    /// failure returns a typed [`SwarmError::LedgerFailed`] so the spawn fails
    /// loud rather than leaving a phantom session. A full or closed queue is such a
    /// failure. Success means that the ledger accepted the row, not that it is stored.
    fn record_start(
        &self,
        request: &SpawnRequest,
        resource_scope: &ExactResourceScopeAttribution,
        model_id: ModelId,
        os_pid: u32,
        engine_kind: ProcessEngineKind,
    ) -> SwarmResult<ProcessOwnershipRecordId> {
        let mut meta =
            SpawnMeta::new(os_pid, engine_kind, request.owner_role.clone()).without_os_pid();
        meta.model_id = Some(model_id.to_string());
        meta.runtime_binding = Some(request.runtime_binding.adapter_id().to_string());
        meta.parent_session_id = Some(request.parent_session_id.clone());
        meta.model_artifact_sha256 = request.model_artifact_sha256.clone();
        meta.owner_wp = request.owner_wp.clone();
        meta.role_id = request.role_id.clone();
        meta.wp_id = request.wp_id.clone();
        meta.mt_id = request.mt_id.clone();
        meta.metadata_blob = json!({
            "no_os_process_reason": "runtime executes in-process; numeric handle is coordinator-local only",
            "synthetic_coordinator_id": os_pid,
            "checkout_lease_id": request.checkout_lease().map(|lease| lease.lease_id),
            "checkout_lease_owner_generation": request.checkout_lease().map(|lease| lease.owner_generation),
            "checkout_lease_owner_instance_id": request.checkout_lease().map(|lease| lease.owner_instance_id.to_string()),
            "checkout_lease_worktree_id": request.checkout_lease().and_then(|lease| lease.worktree_id.clone()),
            "checkout_lease_canonical_working_dir": request.checkout_lease().and_then(|lease| lease.canonical_working_dir.clone()),
            "owner_account_id": resource_scope.owner_account_id.as_uuid(),
            "actor_principal_id": resource_scope.actor_principal_id.as_uuid(),
            "authenticated_session_id": resource_scope.authenticated_session_id.as_uuid(),
            "access_space_id": resource_scope.access_space_id.as_uuid(),
            "workspace_id": resource_scope.workspace_id.as_str(),
        });
        let (record_id, start) = spawn_start(meta);
        self.ledger
            .record_start_lossless(start)
            .map_err(|e| SwarmError::LedgerFailed(e.to_string()))?;
        Ok(record_id)
    }

    async fn record_cloud_session_start(
        &self,
        reservation: ReservedProcessLifecycle,
        request: &SpawnRequest,
        resource_scope: &ExactResourceScopeAttribution,
        model_id: ModelId,
        provider: ProviderKind,
        engine_kind: ProcessEngineKind,
        os_pid: Option<u32>,
    ) -> SwarmResult<(
        ProcessOwnershipRecordId,
        ProcessStart,
        Arc<ActiveProcessLifecycle>,
    )> {
        let record_id = ProcessOwnershipRecordId::new_v7();
        let mut start = ProcessStart::new(
            engine_kind,
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(record_id.as_uuid())
        .with_parent_session_id(request.parent_session_id.clone())
        .with_metadata_jsonb(json!({
            "instance_id": request.instance_id.to_string(),
            "lifecycle_kind": if provider == ProviderKind::OfficialCli {
                "official_cli_bridge_session"
            } else {
                "in_process_cloud_session"
            },
            "no_os_process_reason": (provider == ProviderKind::ByokCloud).then_some(
                "BYOK cloud runtime session is in-process and has no Handshake-owned OS process"
            ),
            "provider": provider_str(provider),
            "model_id": model_id.to_string(),
            "runtime_binding": request.runtime_binding.adapter_id(),
            "synthetic_coordinator_id": self.synthetic_pid(request),
            "checkout_lease_id": request.checkout_lease().map(|lease| lease.lease_id),
            "checkout_lease_owner_generation": request.checkout_lease().map(|lease| lease.owner_generation),
            "checkout_lease_owner_instance_id": request.checkout_lease().map(|lease| lease.owner_instance_id.to_string()),
            "checkout_lease_worktree_id": request.checkout_lease().and_then(|lease| lease.worktree_id.clone()),
            "checkout_lease_canonical_working_dir": request.checkout_lease().and_then(|lease| lease.canonical_working_dir.clone()),
            "owner_account_id": resource_scope.owner_account_id.as_uuid(),
            "actor_principal_id": resource_scope.actor_principal_id.as_uuid(),
            "authenticated_session_id": resource_scope.authenticated_session_id.as_uuid(),
            "access_space_id": resource_scope.access_space_id.as_uuid(),
            "workspace_id": resource_scope.workspace_id.as_str(),
        }));
        if let Some(os_pid) = os_pid {
            start = start.with_os_pid(os_pid);
        }
        if let Some(role_id) = request.role_id.clone() {
            start = start.with_role_id(role_id);
        }
        if let Some(wp_id) = request.wp_id.clone() {
            start = start.with_wp_id(wp_id);
        }
        if let Some(mt_id) = request.mt_id.clone() {
            start = start.with_mt_id(mt_id);
        }
        let (lifecycle, durable_ack) = reservation
            .begin_with_durable_ack(start.clone())
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
        let lifecycle = Arc::new(lifecycle);
        let mut durable_wait = tokio::spawn(durable_ack.wait_unbounded());
        match tokio::time::timeout(PIDLESS_SESSION_START_DURABILITY_TIMEOUT, &mut durable_wait)
            .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => return Err(SwarmError::LedgerFailed(error.to_string())),
            Ok(Err(join_error)) => {
                return Err(SwarmError::LedgerFailed(format!(
                    "pidless START durability task failed: {join_error}"
                )))
            }
            Err(_elapsed) => {
                // The store write may still succeed after the caller's bounded
                // wait. Retain the lifecycle/STOP reservation until that result
                // is known. A late success is an aborted unpublished session,
                // so close it with a matching STOP; rejection releases the
                // unused STOP authority without fabricating a row.
                let late_lifecycle = Arc::clone(&lifecycle);
                tokio::spawn(async move {
                    if let Ok(Ok(())) = durable_wait.await {
                        if let Err(error) = late_lifecycle
                            .stop(None, "pidless-session-start-durability-timeout-aborted")
                        {
                            eprintln!(
                                "pidless late START committed but aborted STOP enqueue failed: {error}"
                            );
                        }
                    }
                });
                let error = crate::process_ledger::ProcessLedgerError::DurabilityAckTimeout {
                    event_kind: "START".to_string(),
                    process_uuid: record_id.as_uuid(),
                    timeout_ms: PIDLESS_SESSION_START_DURABILITY_TIMEOUT.as_millis(),
                };
                return Err(SwarmError::LedgerFailed(error.to_string()));
            }
        }
        // The supplied START is the one the lifecycle wrote: `begin_with_durable_ack` attaches the
        // writer's runtime owner, and the coordinator compares the supplied START with the recorded one
        // exactly (DX-172 batch-07: the pre-reservation copy lacked `runtime_owner`).
        let start = lifecycle.start().clone();
        Ok((record_id, start, lifecycle))
    }

    /// Record a START row for a SANDBOXED (microVM-routed) session, populating
    /// the ledger sandbox fields from the selected adapter + the ephemeral
    /// handle (WP-KERNEL-004 wave 1 §6). Mirrors [`Self::record_start`] but adds
    /// `sandbox_adapter_id` (e.g. `cloud_hypervisor`) and `sandbox_internal_id`
    /// (e.g. `hsk-ch-<uuid>`) so the START/STOP rows carry the microVM identity.
    #[allow(clippy::too_many_arguments)]
    fn record_start_sandboxed(
        &self,
        request: &SpawnRequest,
        model_id: ModelId,
        engine_kind: ProcessEngineKind,
        handle: &crate::sandbox::ProcessHandle,
        resource_scope: Option<&ExactResourceScopeAttribution>,
    ) -> SwarmResult<(ProcessOwnershipRecordId, ProcessStart)> {
        let record_id = ProcessOwnershipRecordId::new_v7();
        let owner_account_id = resource_scope.map(|scope| scope.owner_account_id.as_uuid());
        let actor_principal_id = resource_scope.map(|scope| scope.actor_principal_id.as_uuid());
        let authenticated_session_id =
            resource_scope.map(|scope| scope.authenticated_session_id.as_uuid());
        let access_space_id = resource_scope.map(|scope| scope.access_space_id.as_uuid());
        let workspace_id = resource_scope.map(|scope| scope.workspace_id.as_str());
        let mut start = ProcessStart::new(
            engine_kind,
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(record_id.as_uuid())
        .with_parent_session_id(request.parent_session_id.clone())
        .with_sandbox_adapter_id(handle.adapter_id.to_string())
        .with_sandbox_internal_id(handle.sandbox_internal_id.clone())
        .with_metadata_jsonb(json!({
            "instance_id": request.instance_id.to_string(),
            "model_id": model_id.to_string(),
            "runtime_binding": request.runtime_binding.adapter_id(),
            "sandbox_handle_id": handle.id,
            "no_os_process_reason": handle.pid.is_none().then_some(
                "sandbox adapter did not expose a host OS PID; reclaim uses the persisted owning adapter handle"
            ),
            "checkout_lease_id": request.checkout_lease().map(|lease| lease.lease_id),
            "checkout_lease_owner_generation": request.checkout_lease().map(|lease| lease.owner_generation),
            "checkout_lease_owner_instance_id": request.checkout_lease().map(|lease| lease.owner_instance_id.to_string()),
            "checkout_lease_worktree_id": request.checkout_lease().and_then(|lease| lease.worktree_id.clone()),
            "checkout_lease_canonical_working_dir": request.checkout_lease().and_then(|lease| lease.canonical_working_dir.clone()),
            "owner_account_id": owner_account_id,
            "actor_principal_id": actor_principal_id,
            "authenticated_session_id": authenticated_session_id,
            "access_space_id": access_space_id,
            "workspace_id": workspace_id,
        }));
        start.started_at = handle.spawned_at_utc;
        if let Some(os_pid) = handle.pid {
            start = start.with_os_pid(os_pid);
        }
        if let Some(model_artifact_sha256) = request.model_artifact_sha256.clone() {
            start = start.with_model_artifact_sha256(model_artifact_sha256);
        }
        if let Some(role_id) = request.role_id.clone() {
            start = start.with_role_id(role_id);
        }
        if let Some(wp_id) = request.wp_id.clone() {
            start = start.with_wp_id(wp_id);
        }
        if let Some(mt_id) = request.mt_id.clone() {
            start = start.with_mt_id(mt_id);
        }
        self.ledger
            .record_start_lossless(start.clone())
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
        // The coordinator compares the supplied START with the recorded one exactly, and the ledger
        // adds its runtime owner while recording. So the recorded START is handed over, as for a
        // cloud session.
        let start = self
            .ledger
            .recorded_start(record_id.as_uuid())
            .unwrap_or(start);
        Ok((record_id, start))
    }

    /// MT-207: explicit warm-VM local execution. This is intentionally a
    /// separate opt-in route from the cold Tier-3 sandbox runtime: if the
    /// selected adapter cannot provide a resident warm-agent transport with live
    /// token frames, the request fails closed instead of falling back to stdout
    /// chunking.
    async fn create_warm_vm_local(&self, request: &SpawnRequest) -> SwarmResult<LiveSession> {
        use crate::model_runtime::{
            try_inference_process_spec, LoadSpec, ModelCapabilities, RuntimeKind, SamplingParams,
            SandboxModelConfig, WarmVmModelConfig, WarmVmModelRuntime,
        };
        use crate::sandbox::cloud_hypervisor::{
            SANDBOX_MODE_METADATA_KEY, SANDBOX_MODE_PERSISTENT,
        };
        use crate::sandbox::{select, TrustClass};

        if request.runtime_binding != RuntimeBinding::LlamaCpp {
            return Err(SwarmError::FactoryFailed(
                "warm VM local execution currently requires runtime_binding=llama_cpp".to_string(),
            ));
        }
        if request.isolation_tier != Some(crate::sandbox::adapter::IsolationTier::Tier3Microvm) {
            return Err(SwarmError::FactoryFailed(
                "warm VM local execution requires isolation_tier=tier3_microvm".to_string(),
            ));
        }
        let worktree_id = request.worktree_id().ok_or_else(|| {
            SwarmError::FactoryFailed(
                "warm VM local execution requires worktree_id for snapshot/restore attribution"
                    .to_string(),
            )
        })?;
        let worktree_host_path = request
            .checkout_lease()
            .and_then(|lease| lease.canonical_working_dir.as_deref())
            .or_else(|| request.working_dir())
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .ok_or_else(|| {
                SwarmError::FactoryFailed(
                    "warm VM model-lane execution requires a worktree-scoped working_dir; the \
                     coordinator must provide its canonical checkout path before VM creation"
                        .to_string(),
                )
            })?;

        let registry = self.sandbox_registry.as_ref().ok_or_else(|| {
            SwarmError::FactoryFailed(
                "warm VM local execution requires a sandbox adapter registry; none is wired into \
                 the production factory"
                    .to_string(),
            )
        })?;

        let gguf_host =
            std::path::PathBuf::from(request.model_artifact_path().ok_or_else(|| {
                SwarmError::FactoryFailed(
                    "warm VM local execution requires a model artifact path (the GGUF)".to_string(),
                )
            })?);
        let model_artifact_sha256 = request.model_artifact_sha256.clone().ok_or_else(|| {
            SwarmError::FactoryFailed(
                "warm VM local execution requires model_artifact_sha256 for restore/load gating"
                    .to_string(),
            )
        })?;
        let restoring_warm_snapshot = request.warm_vm_restore_manifest.is_some();
        let gguf_root = gguf_host.parent().map(|p| p.to_path_buf()).ok_or_else(|| {
            SwarmError::FactoryFailed(
                "warm VM local execution: the GGUF path has no parent directory to bind"
                    .to_string(),
            )
        })?;

        let mut sandbox_cfg = SandboxModelConfig::new(gguf_host, gguf_root, "llama-cli")
            .with_trust_class(TrustClass::UntrustedAgent);
        if restoring_warm_snapshot {
            if let Some(runner_host) = std::env::var_os(SANDBOX_LLAMA_CLI_HOST_PATH_ENV) {
                sandbox_cfg =
                    sandbox_cfg.with_runner_host_path(std::path::PathBuf::from(runner_host));
            }
        } else {
            let runner_host =
                std::env::var_os(SANDBOX_LLAMA_CLI_HOST_PATH_ENV).ok_or_else(|| {
                    SwarmError::FactoryFailed(format!(
                    "warm VM local execution requires {SANDBOX_LLAMA_CLI_HOST_PATH_ENV} to point \
                     at the host llama.cpp runner binary"
                ))
                })?;
            sandbox_cfg = sandbox_cfg.with_runner_host_path(std::path::PathBuf::from(runner_host));
        }
        if let Some(bytes) = request.committed_memory_bytes {
            sandbox_cfg = sandbox_cfg.with_memory_bytes(bytes);
        }

        let model_id_for_spec = ModelId::new_v7();
        let mut spec = try_inference_process_spec(model_id_for_spec, &sandbox_cfg)
            .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
        spec.metadata.insert(
            SANDBOX_MODE_METADATA_KEY.to_string(),
            SANDBOX_MODE_PERSISTENT.to_string(),
        );
        let adapter = select(registry, &spec, None)
            .map_err(|e| SwarmError::FactoryFailed(format!("sandbox selection failed: {e}")))?;
        let caps = adapter.capabilities();
        if !caps.supports_snapshot {
            return Err(SwarmError::FactoryFailed(format!(
                "adapter {} cannot satisfy warm VM execution: supports_snapshot=false; refusing \
                 non-resumable warm sessions",
                caps.adapter_id
            )));
        }
        if !restoring_warm_snapshot
            && (!caps.supports_warm_agent || !caps.supports_live_token_stream)
        {
            return Err(SwarmError::FactoryFailed(format!(
                "adapter {} cannot satisfy fresh warm VM execution: supports_warm_agent={}, \
                 supports_live_token_stream={}; refusing fallback to cold sandbox stdout chunking",
                caps.adapter_id, caps.supports_warm_agent, caps.supports_live_token_stream
            )));
        }
        if !restoring_warm_snapshot {
            if let Some((bind, guest_path)) = warm_agent_bind_from_env()? {
                spec.binds.push(bind);
                spec.metadata.insert(
                    CLOUD_HYPERVISOR_WARM_AGENT_GUEST_PATH_METADATA_KEY.to_string(),
                    guest_path,
                );
            }
        }
        spec.binds.push(BindSpec {
            host_path: worktree_host_path,
            guest_path: std::path::PathBuf::from(WARM_VM_WORKTREE_GUEST_ROOT),
            mode: BindMode::ReadOnly,
        });
        let resource_scope = self.sandbox_start_scope()?;
        let worktree_vm_registry = self.worktree_vm_registry_for(Arc::clone(&adapter))?;

        let warm_cfg = WarmVmModelConfig::new(
            worktree_id.to_string(),
            sandbox_cfg.guest_gguf_path(),
            model_artifact_sha256.clone(),
        );
        if let Some(manifest) = request.warm_vm_restore_manifest.as_ref() {
            if manifest.worktree_id != worktree_id {
                return Err(SwarmError::FactoryFailed(format!(
                    "warm snapshot worktree mismatch: expected {}, got {}",
                    worktree_id, manifest.worktree_id
                )));
            }
            manifest
                .validate_for_restore(&model_artifact_sha256, &warm_cfg.model_guest_path)
                .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
        }

        let (handle, created_by_attempt, binding_identity) =
            if let Some(manifest) = request.warm_vm_restore_manifest.as_ref() {
                let outcome = worktree_vm_registry
                    .restore_warm_model_with_identity(
                        manifest,
                        &model_artifact_sha256,
                        &warm_cfg.model_guest_path,
                    )
                    .await
                    .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
                (outcome.handle, true, outcome.binding_identity)
            } else {
                let outcome = worktree_vm_registry
                    .ensure_worktree_vm_with_spec_outcome(worktree_id, spec)
                    .await
                    .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
                (outcome.handle, outcome.created, outcome.binding_identity)
            };
        let binding_identity = binding_identity.ok_or_else(|| {
            SwarmError::FactoryFailed(format!(
                "warm VM binding for worktree {worktree_id} did not return an exact ownership fence"
            ))
        })?;

        if created_by_attempt {
            self.register_pending_warm_vm_create(
                request,
                Arc::clone(&worktree_vm_registry),
                worktree_id,
                binding_identity.clone(),
            )?;
        }

        let completion = async {

        let transport = match adapter.warm_agent_transport(&handle).await {
            Ok(transport) => transport,
            Err(error) => {
                let cleanup = teardown_worktree_after_factory_failure_if_owned(
                    &worktree_vm_registry,
                    worktree_id,
                    created_by_attempt,
                    &binding_identity,
                )
                .await;
                return Err(factory_error_with_cleanup(error.to_string(), cleanup));
            }
        };

        let mut runtime = if let Some(manifest) = request.warm_vm_restore_manifest.as_ref() {
            match WarmVmModelRuntime::from_restored_manifest(transport, warm_cfg.clone(), manifest) {
                Ok(runtime) => runtime,
                Err(error) => {
                    let cleanup = teardown_worktree_after_factory_failure_if_owned(
                        &worktree_vm_registry,
                        worktree_id,
                        created_by_attempt,
                        &binding_identity,
                    )
                    .await;
                    return Err(factory_error_with_cleanup(error.to_string(), cleanup));
                }
            }
        } else {
            WarmVmModelRuntime::new(transport, warm_cfg.clone())
        };
        let loaded_model_id = if request.warm_vm_restore_manifest.is_some() {
            runtime.model_id()
        } else {
            let spec_load = LoadSpec {
                artifact_path: std::path::PathBuf::new(),
                sha256_expected: model_artifact_sha256.clone(),
                runtime_kind: RuntimeKind::LlamaCpp,
                sampling_defaults: SamplingParams::default(),
                kv_cache_policy: crate::model_runtime::KvCachePolicy::default(),
                declared_capabilities: ModelCapabilities::default(),
                provider: ProviderKind::Local,
                engine_origin: Some("llama_cpp".to_string()),
                external_engine_import: None,
            };
            match runtime.load(spec_load).await {
                Ok(model_id) => model_id,
                Err(error) => {
                    let cleanup = teardown_worktree_after_factory_failure_if_owned(
                        &worktree_vm_registry,
                        worktree_id,
                        created_by_attempt,
                        &binding_identity,
                    )
                    .await;
                    return Err(factory_error_with_cleanup(error.to_string(), cleanup));
                }
            }
        };
        let ready = match runtime.ready_frame() {
            Ok(ready) => ready,
            Err(error) => {
                let cleanup = teardown_worktree_after_factory_failure_if_owned(
                    &worktree_vm_registry,
                    worktree_id,
                    created_by_attempt,
                    &binding_identity,
                )
                .await;
                return Err(factory_error_with_cleanup(error.to_string(), cleanup));
            }
        };
        let warm_vm_restore_manifest = match worktree_vm_registry
            .snapshot_warm_model(
                worktree_id,
                &model_artifact_sha256,
                &warm_cfg.model_guest_path,
                &ready,
            )
            .await
        {
            Ok(manifest) => manifest,
            Err(error) => {
                let cleanup = teardown_worktree_after_factory_failure_if_owned(
                    &worktree_vm_registry,
                    worktree_id,
                    created_by_attempt,
                    &binding_identity,
                )
                .await;
                return Err(factory_error_with_cleanup(
                    format!(
                        "warm VM snapshot capture failed after successful load/restore; refusing to \
                         return a non-resumable warm session: {error}"
                    ),
                    cleanup,
                ));
            }
        };
        let os_pid = self.synthetic_pid(request);
        let (record_id, ledger_start) = match self.record_start_sandboxed(
            request,
            loaded_model_id,
            ProcessEngineKind::LlamaCpp,
            &handle,
            resource_scope.as_ref(),
        ) {
            Ok(record_id) => record_id,
            Err(error) => {
                let cleanup = adapter
                    .delete_snapshot(&warm_vm_restore_manifest.snapshot)
                    .await;
                let kill_cleanup = teardown_worktree_after_factory_failure_if_owned(
                    &worktree_vm_registry,
                    worktree_id,
                    created_by_attempt,
                    &binding_identity,
                )
                .await;
                if let Err(cleanup_error) = cleanup {
                    return Err(SwarmError::FactoryFailed(format!(
                        "warm VM ledger START failed after successful snapshot capture and \
                         snapshot cleanup also failed; refusing to return a session: \
                         ledger_error={error}; cleanup_error={cleanup_error}"
                    )));
                }
                if let Err(cleanup_error) = kill_cleanup {
                    return Err(SwarmError::FactoryFailed(format!(
                        "warm VM ledger START failed and sandbox cleanup failed; \
                         ledger_error={error}; cleanup_error={cleanup_error}"
                    )));
                }
                return Err(error);
            }
        };

        let owning = Arc::new(tokio::sync::Mutex::new(runtime));
        let shared: Arc<dyn ModelRuntime> = Arc::new(SharedRuntimeHandle {
            inner: owning.clone(),
            model_id: loaded_model_id,
        });
        let cancel = CancellationToken::new();
        let teardown = worktree_warm_runtime_teardown(
            owning,
            loaded_model_id,
            Arc::clone(&worktree_vm_registry),
            worktree_id.to_string(),
            binding_identity,
        );

        let mut live =
            LiveSession::new(shared, loaded_model_id, cancel, teardown, record_id, os_pid);
        live = if ledger_start.os_pid.is_some() {
            live.with_ledger_start(ProcessEngineKind::LlamaCpp, ledger_start)
        } else {
            live.with_pidless_ledger(ProcessEngineKind::LlamaCpp, ledger_start)
        };
        live = live.with_warm_vm_restore_manifest(warm_vm_restore_manifest);
        Ok(live)
        }
        .await;

        if created_by_attempt && completion.is_ok() {
            self.clear_pending_warm_vm_create(request.instance_id);
        }
        completion
    }

    /// WP-KERNEL-004 wave 1: route a Local+LlamaCpp+Tier3 spawn into a Cloud
    /// Hypervisor microVM. Builds the inference [`ProcessSpec`], selects the
    /// microVM adapter via the registry (the `UntrustedAgent` trust class forces
    /// the Tier-3 minimum), builds + `load`s a [`SandboxModelRuntime`] (which
    /// mints the ephemeral handle + binds the GGUF), records the ledger START
    /// with the sandbox fields populated, and returns a [`LiveSession`] whose
    /// teardown kills the microVM handle + closes the ledger.
    async fn create_sandboxed_local(&self, request: &SpawnRequest) -> SwarmResult<LiveSession> {
        use crate::model_runtime::{
            try_inference_process_spec, SandboxModelConfig, SandboxModelRuntime,
        };
        use crate::sandbox::{select, TrustClass};

        let registry = self.sandbox_registry.as_ref().ok_or_else(|| {
            SwarmError::FactoryFailed(
                "Tier3 microVM spawn requires a sandbox adapter registry; none is wired into the \
                 production factory (Integrate phase threads it at app startup)"
                    .to_string(),
            )
        })?;

        let gguf_host =
            std::path::PathBuf::from(request.model_artifact_path().ok_or_else(|| {
                SwarmError::FactoryFailed(
                    "Tier3 sandboxed local spawn requires a model artifact path (the GGUF)"
                        .to_string(),
                )
            })?);
        let gguf_root = gguf_host.parent().map(|p| p.to_path_buf()).ok_or_else(|| {
            SwarmError::FactoryFailed(
                "Tier3 sandboxed local spawn: the GGUF path has no parent directory to bind"
                    .to_string(),
            )
        })?;

        let runner_host = std::env::var_os(SANDBOX_LLAMA_CLI_HOST_PATH_ENV).ok_or_else(|| {
            SwarmError::FactoryFailed(format!(
                "Tier3 sandboxed local spawn requires {SANDBOX_LLAMA_CLI_HOST_PATH_ENV} to \
                     point at the host llama.cpp runner binary; the microVM guest path is derived \
                     from that bind instead of assuming `llama-cli` exists in the guest"
            ))
        })?;
        let mut cfg = SandboxModelConfig::new(gguf_host, gguf_root, "llama-cli")
            .with_runner_host_path(std::path::PathBuf::from(runner_host))
            .with_trust_class(TrustClass::UntrustedAgent);
        if let Some(bytes) = request.committed_memory_bytes {
            cfg = cfg.with_memory_bytes(bytes);
        }

        // Select the microVM adapter for this spec (enforces the Tier-3 minimum).
        let model_id = ModelId::new_v7();
        let spec = try_inference_process_spec(model_id, &cfg)
            .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;
        let adapter = select(registry, &spec, None)
            .map_err(|e| SwarmError::FactoryFailed(format!("sandbox selection failed: {e}")))?;

        let resource_scope = self.sandbox_start_scope()?;
        // Build + load the runtime around the SELECTED adapter (mints the
        // ephemeral handle + binds the GGUF; honest typed error on failure).
        let mut runtime = SandboxModelRuntime::new(Arc::clone(&adapter), cfg);
        let spec_load = crate::model_runtime::LoadSpec {
            artifact_path: std::path::PathBuf::new(),
            sha256_expected: request.model_artifact_sha256.clone().unwrap_or_default(),
            runtime_kind: crate::model_runtime::RuntimeKind::LlamaCpp,
            sampling_defaults: crate::model_runtime::SamplingParams::default(),
            kv_cache_policy: crate::model_runtime::KvCachePolicy::default(),
            declared_capabilities: crate::model_runtime::ModelCapabilities::default(),
            provider: ProviderKind::Local,
            engine_origin: Some("llama_cpp".to_string()),
            external_engine_import: None,
        };
        let loaded_model_id = runtime
            .load(spec_load)
            .await
            .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;

        // Read the sandbox identity for the ledger BEFORE moving the runtime.
        let ledger_handle = runtime.handle().cloned().ok_or_else(|| {
            SwarmError::FactoryFailed(
                "sandbox runtime loaded without a microVM handle (no sandbox_internal_id)"
                    .to_string(),
            )
        })?;
        // The adapter handle for teardown kill (clone before the runtime moves).
        let teardown_adapter = runtime.adapter();
        let teardown_handle = runtime.handle().cloned();

        let owning = Arc::new(tokio::sync::Mutex::new(runtime));
        let shared: Arc<dyn ModelRuntime> = Arc::new(SharedRuntimeHandle {
            inner: owning.clone(),
            model_id: loaded_model_id,
        });
        let cancel = CancellationToken::new();
        let teardown =
            sandboxed_runtime_teardown(owning, loaded_model_id, teardown_adapter, teardown_handle);

        let os_pid = self.synthetic_pid(request);
        // Record the START only AFTER load succeeded (C7) with the sandbox fields. A refused
        // START leaves no owner for the microVM, so end it here.
        let (record_id, ledger_start) = match self.record_start_sandboxed(
            request,
            loaded_model_id,
            ProcessEngineKind::LlamaCpp,
            &ledger_handle,
            resource_scope.as_ref(),
        ) {
            Ok(recorded) => recorded,
            Err(error) => return Err(end_unrecorded_runtime(error, &teardown).await),
        };

        let live = LiveSession::new(shared, loaded_model_id, cancel, teardown, record_id, os_pid);
        Ok(if ledger_start.os_pid.is_some() {
            live.with_ledger_start(ProcessEngineKind::LlamaCpp, ledger_start)
        } else {
            live.with_pidless_ledger(ProcessEngineKind::LlamaCpp, ledger_start)
        })
    }

    async fn create_local_candle(&self, request: &SpawnRequest) -> SwarmResult<LiveSession> {
        let artifact_path =
            std::path::PathBuf::from(request.model_artifact_path().ok_or_else(|| {
                SwarmError::FactoryFailed(
                    "local candle spawn requires a model artifact path".to_string(),
                )
            })?);
        let sha256 = request.model_artifact_sha256.clone().ok_or_else(|| {
            SwarmError::FactoryFailed(
                "local candle spawn requires model_artifact_sha256 for the integrity gate"
                    .to_string(),
            )
        })?;

        let resource_scope = self.require_exact_resource_scope("local model launch")?;

        if let Some(pinned) = self.pinned_local_launch(request, handshake_dexterity::Engine::BuiltInCandle)? {
            let sha256 = pinned.weights_sha256.clone();
            return self.create_on_chat_model(request, pinned, None, ProcessEngineKind::Candle, move || async move {
                // A profile for a built-in engine always names the CPU. `Auto` would take a graphics card.
                let loaded = load_local_candle_model_on(artifact_path, sha256, CandleDevicePreference::Cpu).await?;
                let on_cpu = loaded.runtime.device_selection().selected() == CandleDeviceKind::Cpu;
                Ok(FreshModel { runtime: Box::new(loaded.runtime), model_id: loaded.model_id, on_cpu })
            })
            .await;
        }

        // REAL load via the exact shared helper the single-load IPC uses.
        let LoadedCandleModel {
            runtime,
            model_id,
            capabilities: _capabilities,
        } = load_local_candle_model(artifact_path, sha256)
            .await
            .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;

        // Wrap the owning runtime in a shared Mutex so the coordinator's
        // `Arc<dyn ModelRuntime>` (used for cancel + the real generate path) and
        // the teardown closure (which needs &mut for the async `unload`) agree on
        // ONE engine. Teardown deterministically unloads then drops the last Arc
        // — the D1 free, mirroring `kernel_model_runtime_unload`'s detach-drop.
        let owning = Arc::new(tokio::sync::Mutex::new(runtime));
        let shared: Arc<dyn ModelRuntime> = Arc::new(SharedRuntimeHandle {
            inner: owning.clone(),
            model_id,
        });
        let cancel = CancellationToken::new();
        let teardown = shared_runtime_teardown(owning, model_id);

        // Record the START only AFTER the load succeeded so a load failure never
        // leaves an orphan START (C7).
        let os_pid = self.synthetic_pid(request);
        let record_id = match self.record_start(
            request,
            &resource_scope,
            model_id,
            os_pid,
            ProcessEngineKind::Candle,
        ) {
            Ok(record_id) => record_id,
            Err(error) => return Err(end_unrecorded_runtime(error, &teardown).await),
        };
        let mut live = LiveSession::new(shared, model_id, cancel, teardown, record_id, os_pid);
        // The START carries no OS pid. The cleanup compares the two exactly and refuses the
        // STOP of a session that claims one.
        live.ledger_os_pid = None;
        Ok(live)
    }

    async fn create_local_llama(&self, request: &SpawnRequest) -> SwarmResult<LiveSession> {
        use crate::model_runtime::llama_cpp::gguf_loader::{GpuLayerOffload, LlamaCppLoadConfig};
        use crate::model_runtime::llama_cpp::LlamaCppRuntime;
        use crate::model_runtime::{KvCachePolicy, LoadSpec, RuntimeKind, SamplingParams};

        let artifact_path =
            std::path::PathBuf::from(request.model_artifact_path().ok_or_else(|| {
                SwarmError::FactoryFailed(
                    "local llama.cpp spawn requires a model artifact path".to_string(),
                )
            })?);
        let sha256 = request.model_artifact_sha256.clone().ok_or_else(|| {
            SwarmError::FactoryFailed(
                "local llama.cpp spawn requires model_artifact_sha256 for the integrity gate"
                    .to_string(),
            )
        })?;

        let resource_scope = self.require_exact_resource_scope("local model launch")?;

        let pinned = self.pinned_local_launch(request, handshake_dexterity::Engine::BuiltInLlamaCpp)?;
        let mut load_config = LlamaCppLoadConfig::default();
        let spec = LoadSpec {
            artifact_path,
            sha256_expected: pinned.as_ref().map_or(sha256, |pinned| pinned.weights_sha256.clone()),
            runtime_kind: RuntimeKind::LlamaCpp,
            sampling_defaults: SamplingParams::default(),
            kv_cache_policy: KvCachePolicy::default(),
            declared_capabilities: llama_base_capabilities(),
            provider: ProviderKind::Local,
            engine_origin: Some("llama_cpp".to_string()),
            external_engine_import: None,
        };
        if let Some(pinned) = pinned {
            let context = pinned.context_limit();
            load_config.model.gpu_layers = GpuLayerOffload::CpuOnly;
            load_config.context.n_ctx = context;
            return self
                .create_on_chat_model(request, pinned, Some(context), ProcessEngineKind::LlamaCpp, move || async move {
                    let mut runtime = LlamaCppRuntime::with_load_config(KvCachePolicy::default(), load_config);
                    let model_id = runtime.load(spec).await?;
                    Ok(FreshModel { runtime: Box::new(runtime), model_id, on_cpu: true })
                })
                .await;
        }

        let mut runtime = LlamaCppRuntime::with_load_config(KvCachePolicy::default(), load_config);
        // REAL load. If the GGUF is absent / unreadable the adapter returns a
        // typed ModelRuntimeError, surfaced honestly here (not a placeholder).
        let model_id = runtime
            .load(spec)
            .await
            .map_err(|e| SwarmError::FactoryFailed(e.to_string()))?;

        let owning = Arc::new(tokio::sync::Mutex::new(runtime));
        let shared: Arc<dyn ModelRuntime> = Arc::new(SharedRuntimeHandle {
            inner: owning.clone(),
            model_id,
        });
        let cancel = CancellationToken::new();
        let teardown = shared_runtime_teardown(owning, model_id);

        // Record the START only AFTER the load succeeded so a load failure never
        // leaves an orphan START (C7).
        let os_pid = self.synthetic_pid(request);
        let record_id = match self.record_start(
            request,
            &resource_scope,
            model_id,
            os_pid,
            ProcessEngineKind::LlamaCpp,
        ) {
            Ok(record_id) => record_id,
            Err(error) => return Err(end_unrecorded_runtime(error, &teardown).await),
        };
        let mut live = LiveSession::new(shared, model_id, cancel, teardown, record_id, os_pid);
        // The START carries no OS pid. The cleanup compares the two exactly and refuses the
        // STOP of a session that claims one.
        live.ledger_os_pid = None;
        Ok(live)
    }

    async fn create_cloud(
        &self,
        request: &SpawnRequest,
        provider: ProviderKind,
    ) -> SwarmResult<LiveSession> {
        // Deny before any provider/session resource is opened unless the same
        // complete server-owned authority can protect its durable lifecycle.
        let resource_scope = self.require_cloud_resource_scope()?;
        let model_name =
            request
                .cloud_model_name
                .clone()
                .ok_or_else(|| SwarmError::ProviderNotConfigured {
                    provider: provider_str(provider).to_string(),
                    detail: "cloud spawn requires cloud_model_name".to_string(),
                })?;

        let builder = match provider {
            ProviderKind::ByokCloud => match request.byok_cloud_provider {
                Some(super::ids::ByokCloudProvider::Anthropic) => self.cloud.anthropic.as_ref(),
                Some(super::ids::ByokCloudProvider::OpenAi) => self.cloud.openai.as_ref(),
                None => self.cloud.openai.as_ref().or(self.cloud.anthropic.as_ref()),
            },
            ProviderKind::OfficialCli => match request.official_cli_provider.as_deref() {
                Some(provider) => self.cloud.official_cli_by_provider.get(provider),
                None => self.cloud.official_cli.as_ref(),
            },
            _ => None,
        };
        let Some(builder) = builder else {
            let flavor_detail = match (provider, request.byok_cloud_provider) {
                (ProviderKind::ByokCloud, Some(flavor)) => {
                    format!("requested BYOK provider {flavor:?} is not configured")
                }
                (ProviderKind::OfficialCli, _) => match request.official_cli_provider.as_deref() {
                    Some(cli_provider) => format!(
                        "requested official CLI provider {cli_provider} is not configured"
                    ),
                    None => "no official CLI provider was selected and no fallback CLI bridge is configured"
                        .to_string(),
                },
                _ => "no cloud-lane builder configured for this provider (operator has not \
                         set up BYOK credentials / CLI)"
                    .to_string(),
            };
            return Err(SwarmError::ProviderNotConfigured {
                provider: provider_str(provider).to_string(),
                detail: flavor_detail,
            });
        };

        if provider == ProviderKind::OfficialCli {
            let missing = [
                (
                    request.requested_trust_class.is_none(),
                    "requested_trust_class",
                ),
                (request.isolation_tier.is_none(), "isolation_tier"),
                (
                    request.requested_sandbox_capabilities.is_none(),
                    "requested_sandbox_capabilities",
                ),
                (
                    request.requested_net_policy.is_none(),
                    "requested_net_policy",
                ),
                (
                    request
                        .requested_execution_policy_ref
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .is_none(),
                    "requested_execution_policy_ref",
                ),
            ]
            .into_iter()
            .filter_map(|(is_missing, field)| is_missing.then_some(field))
            .collect::<Vec<_>>();
            if !missing.is_empty() {
                return Err(SwarmError::FactoryFailed(format!(
                    "official CLI spawn missing authoritative sandbox posture fields: {}",
                    missing.join(", ")
                )));
            }
        }

        let session_id = request.instance_id.to_string();
        let mut invocation_context = crate::model_runtime::cloud::CliInvocationContext::new(
            request.owner_role.clone(),
            model_name.clone(),
        );
        invocation_context.owner_wp = request.owner_wp.clone();
        invocation_context.role_id = request.role_id.clone();
        invocation_context.wp_id = request.wp_id.clone();
        invocation_context.mt_id = request.mt_id.clone();
        invocation_context.session_id = Some(session_id.clone());
        invocation_context.parent_session_id = Some(request.parent_session_id.clone());
        invocation_context.trace_id = Some(request.parent_session_id.clone());
        invocation_context.span_id = Some(session_id);
        invocation_context.requested_trust_class = request.requested_trust_class;
        invocation_context.requested_isolation_tier = request.isolation_tier;
        invocation_context.requested_sandbox_capabilities =
            request.requested_sandbox_capabilities.clone();
        invocation_context.requested_net_policy = request.requested_net_policy.clone();
        invocation_context.requested_execution_policy_ref =
            request.requested_execution_policy_ref.clone();
        invocation_context.swarm_id = request.swarm_id.clone();
        invocation_context.worktree_id = request.worktree_id.clone();
        invocation_context.working_dir = request.working_dir.clone();
        invocation_context.checkout_lease_id = request.checkout_lease().map(|lease| lease.lease_id);
        invocation_context.checkout_lease_owner_generation =
            request.checkout_lease().map(|lease| lease.owner_generation);
        invocation_context.checkout_lease_canonical_working_dir = request
            .checkout_lease()
            .and_then(|lease| lease.canonical_working_dir.clone());

        // Reserve the complete cloud-session START/STOP lifecycle before the cloud
        // runtime opens any session resource. A full or closed writer therefore
        // fails the spawn before `build_loaded`, never after publication.
        let reservation = self
            .ledger
            .try_reserve_lifecycles(1)
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?
            .pop()
            .ok_or_else(|| {
                SwarmError::LedgerFailed(
                    "single pidless session lifecycle reservation was empty".to_string(),
                )
            })?;
        let CloudLiveRuntime { runtime, model_id } = builder
            .build_loaded(&model_name, Some(invocation_context), request.working_dir())
            .await
            .map_err(|reason| SwarmError::ProviderNotConfigured {
                provider: provider_str(provider).to_string(),
                detail: reason,
            })?;

        // A BYOK cloud session is genuinely in-process with no Handshake-owned
        // OS process, so its session-level START stays pidless (os_pid = None).
        // The Official-CLI bridge is different: it runs inside a HandshakeNative
        // attached sandbox HOSTED BY THIS coordinator process (see seed.rs
        // UserManual "HandshakeNative attached-sandbox" contract), so the
        // session-level START carries the REAL coordinator/host OS PID
        // (`std::process::id()`). That is a genuine host PID, not a fabricated
        // child pid, so it does not violate the MT-013 synthetic-pid-forbidden
        // invariant (which forbids inventing a fake child pid for a process that
        // truly has none). The coordinator-local synthetic scheduling id remains
        // in `LiveSession::os_pid` for scheduling only and is never written to
        // the ledger: `with_pidless_reserved_ledger` sets `ledger_os_pid` to the
        // START's own os_pid (see factory.rs), so the coordinator's exact
        // START identity check compares against the PID actually recorded.
        let os_pid = self.synthetic_pid(request);
        let session_engine_kind = match provider {
            ProviderKind::ByokCloud => ProcessEngineKind::ExternalCompat,
            ProviderKind::OfficialCli => ProcessEngineKind::OfficialCliBridge,
            _ => {
                return Err(SwarmError::FactoryFailed(format!(
                    "unsupported pidless cloud session provider: {}",
                    provider_str(provider)
                )))
            }
        };
        let session_start_os_pid = match provider {
            ProviderKind::OfficialCli => Some(std::process::id()),
            _ => None,
        };
        let (record_id, ledger_start, ledger_lifecycle) = self
            .record_cloud_session_start(
                reservation,
                request,
                &resource_scope,
                model_id,
                provider,
                session_engine_kind,
                session_start_os_pid,
            )
            .await?;
        let cancel = CancellationToken::new();
        let teardown = cloud_teardown(runtime.clone(), model_id);

        Ok(
            LiveSession::new(runtime, model_id, cancel, teardown, record_id, os_pid)
                .with_pidless_reserved_ledger(session_engine_kind, ledger_start, ledger_lifecycle),
        )
    }
}

#[async_trait]
impl ModelSessionFactory for ProductionModelSessionFactory {
    async fn create(&self, request: &SpawnRequest) -> SwarmResult<LiveSession> {
        self.require_active_model_lane_lifecycle()?;
        if request.runtime_binding == RuntimeBinding::GenieX {
            return self.create_genie_x(request).await;
        }
        match request.provider {
            None | Some(ProviderKind::Local) if request.wants_warm_vm_execution() => {
                self.create_warm_vm_local(request).await
            }
            // WP-KERNEL-004 wave 1: a Local+LlamaCpp spawn that EXPLICITLY
            // requests Tier-3 microVM isolation routes into a Cloud Hypervisor
            // microVM. Keyed strictly on the three conditions so every other
            // local spawn (incl. plain Local+LlamaCpp with no Tier-3) falls
            // through unchanged to `create_local_llama` (regression guard).
            None | Some(ProviderKind::Local)
                if request.runtime_binding == RuntimeBinding::LlamaCpp
                    && request.isolation_tier
                        == Some(crate::sandbox::adapter::IsolationTier::Tier3Microvm) =>
            {
                self.create_sandboxed_local(request).await
            }
            None | Some(ProviderKind::Local) => match request.runtime_binding {
                RuntimeBinding::Candle => self.create_local_candle(request).await,
                RuntimeBinding::LlamaCpp => self.create_local_llama(request).await,
                RuntimeBinding::GenieX => self.create_genie_x(request).await,
            },
            Some(ProviderKind::ExternalCompat) => Err(SwarmError::ProviderNotConfigured {
                provider: "external_compat".to_string(),
                detail: "external-compat imports are offline registrations, not swarm-spawnable \
                         runtimes"
                    .to_string(),
            }),
            Some(provider @ (ProviderKind::ByokCloud | ProviderKind::OfficialCli)) => {
                self.create_cloud(request, provider).await
            }
        }
    }

    fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    async fn drain_pending_creates(&self) -> SwarmResult<()> {
        self.drain_genie_x_creates().await
    }

    async fn cancel_pending_create(&self, request: &SpawnRequest) -> SwarmResult<()> {
        if request.runtime_binding == RuntimeBinding::GenieX {
            let pending = self.genie_x_creates.lock().map_err(|_| {
                SwarmError::FactoryFailed("GenieX session owner is poisoned".into())
            })?.get(&request.instance_id).filter(|pending| pending.request == *request).cloned();
            return match pending {
                Some(pending) => pending.compensate().await,
                None => Ok(()),
            };
        }
        let pending = self
            .pending_warm_vm_creates
            .lock()
            .map_err(|error| {
                SwarmError::FactoryFailed(format!(
                    "pending warm VM create map is poisoned: {error}"
                ))
            })?
            .get(&request.instance_id)
            .cloned();
        let Some(target) = pending else {
            // No exact attempt record means no cleanup authority. In
            // particular, a failed adopter has a worktree id but did not create
            // the existing binding and must never tear it down.
            return Ok(());
        };
        target
            .registry
            .teardown_worktree_vm_if_current(&target.worktree_id, &target.binding_identity)
            .await
            .map_err(|error| {
                SwarmError::FactoryFailed(format!(
                    "pending warm VM create compensation refused a stale binding or failed for {}: {error}",
                    request.instance_id,
                ))
            })?;
        self.clear_pending_warm_vm_create(request.instance_id);
        Ok(())
    }
}

fn provider_str(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Local => "local",
        ProviderKind::ExternalCompat => "external_compat",
        ProviderKind::ByokCloud => "byok_cloud",
        ProviderKind::OfficialCli => "official_cli",
    }
}

fn llama_base_capabilities() -> crate::model_runtime::ModelCapabilities {
    crate::model_runtime::ModelCapabilities {
        supports_lora: true,
        supports_kv_prefix_cache: true,
        supports_kv_quantization: crate::model_runtime::KvQuantSupport::None,
        // llama.cpp binding must NOT declare activation steering (registry gate).
        supports_activation_steering: false,
        supports_subquadratic: false,
        supports_speculative_draft: false,
        supports_eagle3: false,
        ..Default::default()
    }
}

/// Teardown for a local runtime wrapped in a shared `Arc<Mutex<R>>`: it
/// deterministically `unload`s the model behind the Mutex (mirroring
/// `kernel_model_runtime_unload`'s detach), then drops the owning Arc so the
/// runtime's `Drop` frees the engine weights when the last reference goes away.
/// This is the D1 free for both the candle and llama.cpp local paths.
async fn kill_created_sandbox_after_factory_failure(
    adapter: &Arc<dyn crate::sandbox::SandboxAdapter>,
    handle: &crate::sandbox::ProcessHandle,
) -> Result<(), String> {
    let mut last_error = None;
    for _ in 0..3 {
        match adapter.kill(handle, crate::sandbox::Signal::Kill).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error.to_string());
                tokio::task::yield_now().await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "sandbox kill failed without a diagnostic".into()))
}

async fn teardown_created_worktree_after_factory_failure(
    registry: &Arc<super::worktree_vm_registry::WorktreeVmRegistry>,
    worktree_id: &str,
    binding_identity: &super::worktree_vm_registry::WorktreeVmBindingIdentity,
) -> Result<(), String> {
    let mut last_error = None;
    for _ in 0..3 {
        match registry
            .teardown_worktree_vm_if_current(worktree_id, binding_identity)
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error.to_string());
                tokio::task::yield_now().await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        format!("worktree VM teardown failed without a diagnostic for {worktree_id}")
    }))
}

async fn teardown_worktree_after_factory_failure_if_owned(
    registry: &Arc<super::worktree_vm_registry::WorktreeVmRegistry>,
    worktree_id: &str,
    created_by_attempt: bool,
    binding_identity: &super::worktree_vm_registry::WorktreeVmBindingIdentity,
) -> Result<(), String> {
    if !created_by_attempt {
        return Ok(());
    }
    teardown_created_worktree_after_factory_failure(registry, worktree_id, binding_identity).await
}

fn factory_error_with_cleanup(primary_error: String, cleanup: Result<(), String>) -> SwarmError {
    match cleanup {
        Ok(()) => SwarmError::FactoryFailed(primary_error),
        Err(cleanup_error) => SwarmError::FactoryFailed(format!(
            "{primary_error}; sandbox cleanup failed after three attempts: {cleanup_error}"
        )),
    }
}

/// Warm worktree-VM teardown unloads the resident model and always asks the
/// WorktreeVmRegistry to terminalize the exact durable binding. Either failure
/// keeps the coordinator's retryable teardown closure pending.
fn worktree_warm_runtime_teardown<R>(
    owning: Arc<tokio::sync::Mutex<R>>,
    model_id: ModelId,
    registry: Arc<super::worktree_vm_registry::WorktreeVmRegistry>,
    worktree_id: String,
    binding_identity: super::worktree_vm_registry::WorktreeVmBindingIdentity,
) -> SessionTeardown
where
    R: ModelRuntime + 'static,
{
    #[derive(Default)]
    struct Progress {
        unload_succeeded: bool,
        registry_teardown_succeeded: bool,
    }

    let progress = Arc::new(tokio::sync::Mutex::new(Progress::default()));
    Arc::new(move || {
        let owning = Arc::clone(&owning);
        let registry = Arc::clone(&registry);
        let worktree_id = worktree_id.clone();
        let binding_identity = binding_identity.clone();
        let progress = Arc::clone(&progress);
        Box::pin(async move {
            // Serialize retries and retain success independently for both
            // side-effects. A transient failure must not repeat a completed
            // unload or terminalize the same VM binding twice.
            let mut progress = progress.lock().await;
            let unload_error = if progress.unload_succeeded {
                None
            } else {
                let result = {
                    let mut guard = owning.lock().await;
                    guard.unload(model_id).await
                };
                match result {
                    Ok(()) => {
                        progress.unload_succeeded = true;
                        None
                    }
                    Err(error) => Some(error),
                }
            };
            let teardown_error = if progress.registry_teardown_succeeded {
                None
            } else {
                match registry
                    .teardown_worktree_vm_if_current(&worktree_id, &binding_identity)
                    .await
                {
                    Ok(()) => {
                        progress.registry_teardown_succeeded = true;
                        // Killing the owning VM terminalizes the in-guest model
                        // even when the warm-agent shutdown RPC failed. Treat
                        // unload as complete so a retry never sends RPCs to a
                        // transport whose VM is already gone.
                        progress.unload_succeeded = true;
                        None
                    }
                    Err(error) => Some(error),
                }
            };
            if unload_error.is_some() || teardown_error.is_some() {
                return Err(SwarmError::Internal(format!(
                    "warm worktree VM teardown failed: unload={unload_error:?}; registry={teardown_error:?}"
                )));
            }
            Ok(())
        })
    })
}

/// Ends a loaded runtime whose START the ledger did not accept. No session owns it, so
/// nothing else would unload it. Returns the error for the caller of the launch.
async fn end_unrecorded_runtime(error: SwarmError, teardown: &SessionTeardown) -> SwarmError {
    match teardown().await {
        Ok(()) => error,
        Err(cleanup_error) => SwarmError::FactoryFailed(format!(
            "ledger START failed and runtime cleanup failed; \
             ledger_error={error}; cleanup_error={cleanup_error}"
        )),
    }
}

fn shared_runtime_teardown<R>(
    owning: Arc<tokio::sync::Mutex<R>>,
    model_id: ModelId,
) -> SessionTeardown
where
    R: ModelRuntime + 'static,
{
    Arc::new(move || {
        let owning = Arc::clone(&owning);
        Box::pin(async move {
            {
                let mut guard = owning.lock().await;
                guard.unload(model_id).await.map_err(|error| {
                    SwarmError::Internal(format!("shared runtime teardown unload failed: {error}"))
                })?;
            }
            // Drop our owning reference. When the coordinator also drops its
            // shared `Arc<dyn ModelRuntime>` (on terminal eviction) the last
            // reference goes away and `R::Drop` frees the weights.
            Ok(())
        })
    })
}

/// Sandboxed (microVM) teardown (WP-KERNEL-004 wave 1): unload the boxed model
/// behind the Mutex (best-effort, which also kills the ephemeral handle via the
/// runtime's `unload`), THEN explicitly `kill` the microVM handle through the
/// adapter so the in-VM boot is torn down even if the runtime was already
/// unloaded, then drop the owning Arc. The ledger STOP is written by the
/// coordinator against the START record this session carries.
fn sandboxed_runtime_teardown<R>(
    owning: Arc<tokio::sync::Mutex<R>>,
    model_id: ModelId,
    adapter: Arc<dyn crate::sandbox::SandboxAdapter>,
    handle: Option<crate::sandbox::ProcessHandle>,
) -> SessionTeardown
where
    R: ModelRuntime + 'static,
{
    Arc::new(move || {
        let owning = Arc::clone(&owning);
        let adapter = Arc::clone(&adapter);
        let handle = handle.clone();
        Box::pin(async move {
            let unload_error = {
                let mut guard = owning.lock().await;
                guard.unload(model_id).await.err()
            };
            // Always attempt explicit microVM teardown even when model unload
            // fails. Either error keeps the coordinator cleanup receipt pending
            // and retains this retryable closure.
            let kill_error = if let Some(handle) = handle {
                adapter
                    .kill(&handle, crate::sandbox::Signal::Term)
                    .await
                    .err()
            } else {
                None
            };
            if unload_error.is_some() || kill_error.is_some() {
                return Err(SwarmError::Internal(format!(
                    "sandbox runtime teardown failed: unload={:?}; kill={:?}",
                    unload_error, kill_error
                )));
            }
            Ok(())
        })
    })
}

/// Cloud teardown: unload the model handle from the cloud runtime so its audit
/// trail closes; the runtime Arc drops with the session.
fn cloud_teardown(runtime: Arc<dyn ModelRuntime>, _model_id: ModelId) -> SessionTeardown {
    Arc::new(move || {
        let runtime = Arc::clone(&runtime);
        Box::pin(async move {
            // The cloud adapter's `unload` takes &mut self; the trait object is
            // shared, so we cannot call it directly. Dropping the last Arc is
            // the free for a cloud handle (no local weights to release). The
            // per-call audit rows already close each invocation. MT-206 wires
            // an explicit cloud-handle unload when the lane gains a mutable
            // registry; until then dropping the shared handle is the honest,
            // leak-free teardown for an in-memory cloud session.
            drop(runtime);
            Ok(())
        })
    })
}

/// Shared view over an owning local runtime `Arc<Mutex<R>>` so the coordinator's
/// `Arc<dyn ModelRuntime>` (cancel + the real generate path) and the teardown
/// (which needs `&mut` for the async `unload`) agree on ONE engine. Generic over
/// the concrete local runtime (`CandleRuntime` or `LlamaCppRuntime`).
///
/// `generate` acquires the Mutex via `try_lock` so the coordinator never blocks
/// on a busy single instance; a contended generate returns a typed error stream
/// rather than deadlocking. (One instance serves one generate at a time; run a
/// SECOND `ModelInstanceId` of the same artifact for concurrent generation.)
struct SharedRuntimeHandle<R: ModelRuntime> {
    inner: Arc<tokio::sync::Mutex<R>>,
    model_id: ModelId,
}

#[async_trait]
impl<R: ModelRuntime + 'static> ModelRuntime for SharedRuntimeHandle<R> {
    fn adapter_name(&self) -> &'static str {
        "swarm_shared_runtime"
    }

    async fn load(
        &mut self,
        _spec: crate::model_runtime::LoadSpec,
    ) -> Result<ModelId, crate::model_runtime::ModelRuntimeError> {
        Err(crate::model_runtime::ModelRuntimeError::LoadError(
            "swarm shared handle does not load; the session is already loaded".to_string(),
        ))
    }

    async fn unload(&mut self, id: ModelId) -> Result<(), crate::model_runtime::ModelRuntimeError> {
        let mut guard = self.inner.lock().await;
        guard.unload(id).await
    }

    fn generate(
        &self,
        req: crate::model_runtime::GenerateRequest,
    ) -> crate::model_runtime::TokenStream {
        match self.inner.try_lock() {
            Ok(guard) => guard.generate(req),
            Err(_) => Box::pin(futures::stream::once(async {
                Err(crate::model_runtime::ModelRuntimeError::GenerateError(
                    "swarm runtime instance is busy (a single instance serves one generate at a \
                     time; spawn another ModelInstanceId for concurrency)"
                        .to_string(),
                ))
            })),
        }
    }

    fn answer_from_output(
        &self,
        output: String,
    ) -> Result<String, crate::model_runtime::ModelRuntimeError> {
        match self.inner.try_lock() {
            Ok(guard) => guard.answer_from_output(output),
            Err(_) => Err(crate::model_runtime::ModelRuntimeError::GenerateError(
                "swarm runtime instance is busy; the answer of its generation was not read"
                    .to_string(),
            )),
        }
    }

    async fn score(
        &self,
        id: ModelId,
        sequence: Vec<u32>,
    ) -> Result<crate::model_runtime::Score, crate::model_runtime::ModelRuntimeError> {
        let guard = self.inner.lock().await;
        guard.score(id, sequence).await
    }

    async fn embed(
        &self,
        id: ModelId,
        text: &str,
    ) -> Result<crate::model_runtime::Embedding, crate::model_runtime::ModelRuntimeError> {
        let guard = self.inner.lock().await;
        guard.embed(id, text).await
    }

    fn capabilities(
        &self,
        _id: ModelId,
    ) -> Result<&crate::model_runtime::ModelCapabilities, crate::model_runtime::ModelRuntimeError>
    {
        // A `&` capability ref cannot escape the Mutex guard; the coordinator
        // reads capabilities from the registry, not the shared handle. Surface a
        // typed redirect rather than panicking.
        Err(
            crate::model_runtime::ModelRuntimeError::CapabilityNotSupported {
                capability: "capabilities via swarm shared handle (use the registry record)"
                    .to_string(),
                adapter: "swarm_shared_runtime".to_string(),
            },
        )
    }

    fn kv_cache(
        &self,
        _id: ModelId,
    ) -> Result<crate::model_runtime::KvCacheHandle, crate::model_runtime::ModelRuntimeError> {
        Err(crate::model_runtime::ModelRuntimeError::KvCacheError(
            "kv_cache via swarm shared handle is not exposed".to_string(),
        ))
    }

    fn lora_stack(
        &self,
        _id: ModelId,
    ) -> Result<crate::model_runtime::LoraStackHandle, crate::model_runtime::ModelRuntimeError>
    {
        Err(crate::model_runtime::ModelRuntimeError::LoraStackError(
            "lora_stack via swarm shared handle is not exposed".to_string(),
        ))
    }

    fn steering_hooks(
        &self,
        _id: ModelId,
    ) -> Result<crate::model_runtime::SteeringHookHandle, crate::model_runtime::ModelRuntimeError>
    {
        Err(crate::model_runtime::ModelRuntimeError::SteeringHookError(
            "steering via swarm shared handle is not exposed".to_string(),
        ))
    }

    fn cancel(&self, token: CancellationToken) {
        let _ = self.model_id;
        token.cancel();
    }
}

// External integration fragment only. Primary owns source pins and entrypoint integration.
// This does not implement ModelRuntime, LiveSession, readiness or token decoding.

#[derive(Clone, Copy, Debug)]
struct RawExecutionControl {
    bounds: hsk_studio_worker::OutputBounds,
    deadline: std::time::Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawExecutionFailure {
    InvalidOutputBounds,
    CleanupPending,
    Canceled,
    Deadline,
    OutputLimit(hsk_studio_worker::OutputStream),
    Io,
    NonzeroExit { code: Option<i32> },
    InconsistentTerminal,
}

impl RawExecutionControl {
    fn new(
        chunk_bytes: std::num::NonZeroUsize,
        stdout_bytes: std::num::NonZeroU64,
        stderr_bytes: std::num::NonZeroU64,
        deadline: std::time::Instant,
    ) -> Result<Self, RawExecutionFailure> {
        if chunk_bytes.get() > 65_536 {
            return Err(RawExecutionFailure::InvalidOutputBounds);
        }
        if std::time::Instant::now() >= deadline {
            return Err(RawExecutionFailure::Deadline);
        }
        Ok(Self {
            bounds: hsk_studio_worker::OutputBounds {
                chunk_bytes,
                stdout_bytes: stdout_bytes.get(),
                stderr_bytes: stderr_bytes.get(),
            },
            deadline,
        })
    }
}

// The caller retains this same immutable plan for fingerprint attribution through cleanup.
// No configuration, model lookup, environment merge or profile reconstruction occurs here.
fn worker_request<'a>(
    plan: &'a handshake_dexterity::LaunchPlan,
    owner_session: &'a str,
    control: RawExecutionControl,
    keepalive: Option<Box<dyn Send>>,
) -> hsk_studio_worker::OneShotRequest<'a> {
    let binding = plan.binding();
    hsk_studio_worker::OneShotRequest {
        owner_session,
        launch: hsk_studio_worker::ExactLaunch {
            executable: &binding.executable,
            cwd: &binding.cwd,
            args: plan.arguments(),
            env: &binding.environment,
        },
        bounds: control.bounds,
        keepalive,
    }
}

// Proof of a successful raw child exit only. It carries no token or inference-completion claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReapedRawExit {
    exit_code: i32,
}

fn validate_worker_terminal(
    terminal: hsk_studio_worker::OneShotTerminal,
) -> Result<ReapedRawExit, RawExecutionFailure> {
    use hsk_studio_worker::OneShotReason;
    if !terminal.cleanup.reaped {
        return Err(RawExecutionFailure::CleanupPending);
    }
    match terminal.reason {
        OneShotReason::Exited { success: true, code: Some(0) }
            if !terminal.cleanup.killed && terminal.cleanup.exit_code == Some(0) => {
                Ok(ReapedRawExit { exit_code: 0 })
            }
        OneShotReason::Exited { success: false, code }
            if code != Some(0) && terminal.cleanup.exit_code == code => {
                Err(RawExecutionFailure::NonzeroExit { code })
            }
        OneShotReason::Canceled => Err(RawExecutionFailure::Canceled),
        OneShotReason::Deadline => Err(RawExecutionFailure::Deadline),
        OneShotReason::OutputLimit(stream) => Err(RawExecutionFailure::OutputLimit(stream)),
        OneShotReason::Io => Err(RawExecutionFailure::Io),
        OneShotReason::ReclamationPending | OneShotReason::Exited { .. } => {
            Err(RawExecutionFailure::InconsistentTerminal)
        }
    }
}

// External same-factory execution fragment. Primary owns integration and source pins.
// Prospective Sandbox owned-start/file/bounded-cleanup APIs must land before integration.

#[derive(Clone)]
pub struct GenieXSandboxLaunchBinding {
    adapter: std::sync::Arc<dyn crate::sandbox::adapter::SandboxAdapter>,
    template: crate::sandbox::adapter::AttachedProcessSpec,
}

impl GenieXSandboxLaunchBinding {
    pub fn new(
        adapter: std::sync::Arc<dyn crate::sandbox::adapter::SandboxAdapter>,
        template: crate::sandbox::adapter::AttachedProcessSpec,
    ) -> Result<Self, &'static str> {
        let binding = Self { adapter, template };
        binding.validate(&binding.template)?;
        Ok(binding)
    }

    pub fn validate_request(&self, request: &crate::swarm_orchestration::ids::SpawnRequest)
        -> Result<(), &'static str> {
        self.validate(&self.template)?;
        let policy = self.template.resolved_execution_policy.as_ref()
            .ok_or("GenieX resolved Sandbox policy missing")?;
        // None remains unsupplied request authority; the checked configured template still applies.
        if request.isolation_tier.is_some_and(|tier| self.template.requested_isolation_tier.rank() < tier.rank()) {
            return Err("GenieX Sandbox template is weaker than requested isolation tier");
        }
        if request.requested_trust_class.is_some_and(|trust| trust != self.template.trust_class) {
            return Err("GenieX requested trust does not match Sandbox template");
        }
        if request.requested_sandbox_capabilities.as_ref()
            .is_some_and(|required| required != &self.template.required_capabilities) {
            return Err("GenieX requested capabilities do not match Sandbox template");
        }
        if request.requested_net_policy.as_ref()
            .is_some_and(|network| network != &self.template.requested_net_policy) {
            return Err("GenieX requested network policy does not match Sandbox template");
        }
        if request.requested_execution_policy_ref.as_deref()
            .is_some_and(|reference| reference != policy.requested_ref) {
            return Err("GenieX requested execution policy does not match resolved Sandbox policy");
        }
        Ok(())
    }

    fn validate(&self, spec: &crate::sandbox::adapter::AttachedProcessSpec) -> Result<(), &'static str> {
        // A cloneable launch template cannot assign the same cleanup-owned paths to concurrent children.
        if !spec.ephemeral_cleanup_paths.is_empty() {
            return Err("GenieX reusable Sandbox template cannot own ephemeral cleanup paths");
        }
        let policy = spec.resolved_execution_policy.as_ref().ok_or("GenieX resolved Sandbox policy missing")?;
        policy.validate_adapter_capabilities(&self.adapter.capabilities())
            .map_err(|_| "GenieX Sandbox capabilities do not satisfy policy")?;
        policy.validate_attached_spec(spec).map_err(|_| "GenieX Sandbox policy/spec mismatch")?;
        self.adapter.validate_attached_network_mode(spec.network_mode)
            .map_err(|_| "GenieX Sandbox attached network contract unavailable")
    }

    fn launch_spec(&self, launch: hsk_studio_worker::ExactLaunch<'_>)
        -> Result<crate::sandbox::adapter::AttachedProcessSpec, ()> {
        let mut spec = self.template.clone();
        spec.executable_path = launch.executable.to_path_buf();
        spec.cwd = Some(launch.cwd.to_path_buf());
        // The current attached Sandbox spec is String-based; reject unsupported native data.
        spec.args = launch.args.iter().map(|arg| arg.to_str().map(str::to_owned).ok_or(())).collect::<Result<_, _>>()?;
        spec.env = launch.env.iter().map(|(key, value)| {
            Ok((key.to_str().ok_or(())?.to_owned(), value.to_str().ok_or(())?.to_owned()))
        }).collect::<Result<_, ()>>()?;
        self.validate(&spec).map_err(|_| ())?;
        Ok(spec)
    }

    fn validate_receipt(&self, receipt: &crate::sandbox::adapter::AttachedSandboxReceipt) -> bool {
        !receipt.sandbox_internal_id.is_empty()
            && receipt.adapter_id == receipt.capabilities.adapter_id
            && receipt.adapter_id == self.adapter.capabilities().adapter_id
            && self.template.resolved_execution_policy.as_ref()
                .is_some_and(|policy| policy.validate_adapter_capabilities(&receipt.capabilities).is_ok())
    }
}

#[cfg(windows)]
struct GenieXSandboxProcess {
    process: Box<dyn crate::sandbox::adapter::AttachedSandboxProcess>,
    stdout: Option<std::fs::File>,
    stderr: Option<std::fs::File>,
    observed_exit: Option<std::process::ExitStatus>,
    confirmed_killed: bool,
}

#[cfg(windows)]
impl hsk_studio_worker::OneShotProcess for GenieXSandboxProcess {
    fn pid(&self) -> u32 { self.process.pid() }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let status = self.process.try_wait().map_err(|_| std::io::Error::other("Sandbox exit observation failed"))?;
        if status.is_some() { self.observed_exit = status; }
        Ok(status)
    }

    fn terminate(&mut self, patience: std::time::Duration) -> hsk_studio_worker::Terminated {
        self.stdout.take();
        self.stderr.take();
        // This additive Sandbox method must retain native/tree custody on Err. A clean-up of ACL
        // or ephemeral folders that is not done yet goes on in the background and gives Ok.
        match self.process.terminate_tree_and_wait_with_timeout(patience) {
            Ok(outcome) => {
                self.observed_exit = Some(outcome.status);
                self.confirmed_killed |= outcome.killed;
                hsk_studio_worker::Terminated {
                    killed: self.confirmed_killed, reaped: true, exit_code: outcome.status.code(),
                }
            }
            Err(_) => hsk_studio_worker::Terminated {
                killed: self.confirmed_killed, reaped: false,
                exit_code: self.observed_exit.and_then(|status| status.code()),
            },
        }
    }

    fn try_read(&mut self, stream: hsk_studio_worker::OutputStream, buffer: &mut [u8]) -> std::io::Result<usize> {
        let pipe = match stream {
            hsk_studio_worker::OutputStream::Stdout => &mut self.stdout,
            hsk_studio_worker::OutputStream::Stderr => &mut self.stderr,
        };
        match pipe.as_mut() {
            Some(pipe) => hsk_studio_worker::try_read_native_pipe(pipe, buffer),
            None => Ok(0),
        }
    }
}

fn genie_x_sandbox_spawn(
    binding: &GenieXSandboxLaunchBinding,
    runtime: &tokio::runtime::Handle,
    launch: hsk_studio_worker::ExactLaunch<'_>,
    cancel: &hsk_studio_accord::CancellationToken,
    host_cancel: &crate::model_runtime::CancellationToken,
    receipt_slot: &std::sync::Mutex<Option<crate::sandbox::adapter::AttachedSandboxReceipt>>,
    start_state: &GenieXStartState,
    deadline: std::time::Instant,
) -> Result<Box<dyn hsk_studio_worker::OneShotProcess>, hsk_studio_worker::OneShotLaunchError> {
    #[cfg(not(windows))]
    { let _ = (binding, runtime, launch, cancel, host_cancel, receipt_slot, start_state, deadline); Err(hsk_studio_worker::OneShotLaunchError::BeforeSpawn) }
    #[cfg(windows)]
    {
        if cancel.check().is_err() { host_cancel.cancel(); }
        let spec = binding.launch_spec(launch).map_err(|_| hsk_studio_worker::OneShotLaunchError::BeforeSpawn)?;
        // The already-owned invocation blocking task waits through startup cancellation. The
        // adapter preserves any created child in AfterSpawn, or says that its start is still open.
        let (mut process, failed) = match runtime.block_on(binding.adapter.spawn_attached_owned_with_stdio(
            spec, crate::sandbox::adapter::AttachedStdioContract::null_stdin_piped_output(),
            host_cancel.clone(), deadline,
        )) {
            Ok(process) => (process, false),
            Err(crate::sandbox::adapter::OwnedAttachedSpawnError::BeforeSpawn(error)) => {
                *genie_x_lock(&start_state.refusal) = Some(error.to_string());
                return Err(hsk_studio_worker::OneShotLaunchError::BeforeSpawn);
            }
            Err(crate::sandbox::adapter::OwnedAttachedSpawnError::AfterSpawn { process, .. }) => (process, true),
            // An open start is never "no child". This thread keeps the place of the model until the
            // true end; the caller gets its error meanwhile.
            Err(crate::sandbox::adapter::OwnedAttachedSpawnError::Unsettled { error, step, settlement }) => {
                let reason = error.to_string();
                let model = &start_state.model;
                tracing::error!(%model, %reason, "GenieX start is not proven ended; its model place stays taken");
                start_state.set_open(&reason, step, false);
                let settled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                    runtime.block_on(settlement))).unwrap_or(None);
                match settled {
                    Some(settled) => {
                        start_state.open.send_replace(None);
                        match settled {
                            crate::sandbox::adapter::SettledAttachedStart::NoChild =>
                                return Err(hsk_studio_worker::OneShotLaunchError::BeforeSpawn),
                            crate::sandbox::adapter::SettledAttachedStart::Ended(process) => (process, true),
                        }
                    }
                    None => {
                        tracing::error!(%model, %reason,
                            "the owner of an open GenieX start went away; its model place stays taken until Handshake restarts");
                        start_state.set_open(&reason, step, true);
                        loop { std::thread::park(); }
                    }
                }
            }
        };
        let receipt = process.receipt();
        let receipt_valid = receipt.as_ref().is_some_and(|receipt| binding.validate_receipt(receipt));
        *genie_x_lock(receipt_slot) = receipt;
        let stdout = process.take_stdout_file();
        let stderr = process.take_stderr_file();
        let failed = failed || !receipt_valid || stdout.is_none() || stderr.is_none();
        let process: Box<dyn hsk_studio_worker::OneShotProcess> = Box::new(GenieXSandboxProcess {
            process, stdout, stderr, observed_exit: None, confirmed_killed: false,
        });
        if failed { Err(hsk_studio_worker::OneShotLaunchError::AfterSpawn(process)) } else { Ok(process) }
    }
}

/// What the thread of a start tells its caller and later starts.
struct GenieXStartState {
    model: String,
    begun: std::time::Instant,
    /// Set while nobody can say whether a child of this start exists.
    open: tokio::sync::watch::Sender<Option<GenieXOpenStart>>,
    /// Why the sandbox created no child.
    refusal: std::sync::Mutex<Option<String>>,
}

struct GenieXOpenStart {
    /// The full reason, only for the caller of this start and for the log.
    reason: String,
    step: &'static str,
    owner_lost: bool,
}

impl GenieXStartState {
    fn new(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            begun: std::time::Instant::now(),
            open: tokio::sync::watch::channel(None).0,
            refusal: std::sync::Mutex::new(None),
        }
    }

    fn set_open(&self, reason: &str, step: &'static str, owner_lost: bool) {
        self.open.send_replace(Some(GenieXOpenStart { reason: reason.to_owned(), step, owner_lost }));
    }

    /// The open start for its own caller.
    fn describe(&self) -> Option<String> {
        self.open.borrow().as_ref().map(|open| format!(
            "the start of GenieX model {} is open for {} s and not proven ended: {}{}",
            self.model, self.begun.elapsed().as_secs(), open.reason, open.place()))
    }

    /// The open start for every other caller. It may belong to somebody else, so neither its model
    /// nor its reason is named.
    fn describe_to_others(&self) -> Option<String> {
        self.open.borrow().as_ref().map(|open| format!(
            "; an earlier GenieX start is open for {} s and not proven ended, step: {}{}",
            self.begun.elapsed().as_secs(), open.step, open.place()))
    }
}

impl GenieXOpenStart {
    fn place(&self) -> &'static str {
        if self.owner_lost { "; its owner went away, so its place stays taken until Handshake restarts" } else { "" }
    }
}

struct GenieXRawCompletion {
    plan: std::sync::Arc<handshake_dexterity::LaunchPlan>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    terminal: hsk_studio_worker::OneShotTerminal,
}

type GenieXExecutionResult = Result<GenieXRawCompletion, crate::llm::LlmError>;

fn genie_x_execution_error() -> crate::llm::LlmError {
    crate::llm::LlmError::ProviderError("GenieX execution or durable cleanup failed".into())
}

fn genie_x_lock<T>(value: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn genie_x_launch_binding_sha256(plan: &handshake_dexterity::LaunchPlan) -> String {
    use sha2::Digest;
    fn field(hash: &mut sha2::Sha256, bytes: &[u8]) {
        hash.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
        hash.update(bytes);
    }
    let mut hash = sha2::Sha256::new();
    let binding = plan.binding();
    field(&mut hash, b"genie_x_native_launch_v1");
    field(&mut hash, plan.resolved().fingerprint().as_bytes());
    field(&mut hash, binding.executable.as_os_str().as_encoded_bytes());
    field(&mut hash, binding.cwd.as_os_str().as_encoded_bytes());
    field(&mut hash, binding.data.as_os_str().as_encoded_bytes());
    field(&mut hash, binding.model_selector.as_bytes());
    field(&mut hash, binding.content_sha256.as_bytes());
    field(&mut hash, b"argv");
    hash.update(u64::try_from(plan.arguments().len()).unwrap_or(u64::MAX).to_le_bytes());
    for argument in plan.arguments() { field(&mut hash, argument.as_encoded_bytes()); }
    field(&mut hash, b"environment");
    hash.update(u64::try_from(binding.environment.len()).unwrap_or(u64::MAX).to_le_bytes());
    for (key, value) in &binding.environment {
        field(&mut hash, key.as_encoded_bytes());
        field(&mut hash, value.as_encoded_bytes());
    }
    format!("{:x}", hash.finalize())
}

struct GenieXLedgerLifecycle {
    os_pid: Option<u32>,
    /// Missing when the ledger refused the START before its queue.
    active: Option<std::sync::Arc<crate::process_ledger::ActiveProcessLifecycle>>,
    start_ack: Option<crate::process_ledger::ProcessLedgerDurabilityAck>,
    start_result: Option<Result<(), GenieXStartFailure>>,
}

impl GenieXLedgerLifecycle {
    fn begin(
        reservation: crate::process_ledger::ReservedProcessLifecycle,
        start: crate::process_ledger::ProcessStart,
    ) -> Self {
        let os_pid = start.os_pid;
        match reservation.begin_with_durable_ack(start) {
            Ok((active, ack)) => Self {
                os_pid, active: Some(std::sync::Arc::new(active)), start_ack: Some(ack), start_result: None,
            },
            // Nothing was queued, so this START can never become a row.
            Err(error) => Self {
                os_pid, active: None, start_ack: None,
                start_result: Some(Err(GenieXStartFailure::Rejected(error.to_string()))),
            },
        }
    }
}

struct GenieXBlockingOutcome {
    result: GenieXExecutionResult,
    reaped: bool,
    ledger_identity_missing: bool,
}

struct GenieXSpawnObservation {
    pid: u32,
    birth_100ns: Option<u64>,
    failure: Option<hsk_studio_worker::OneShotObservedFailure>,
    cleanup: Option<hsk_studio_worker::Terminated>,
    birth_query_failed: bool,
    worker_ledger_identity: Option<GenieXWorkerLedgerIdentity>,
}

#[derive(Clone)]
struct GenieXWorkerLedgerIdentity {
    index: usize,
    owner_session: String,
    started_unix_ms: u64,
    pid: u32,
}

struct GenieXOperationInner {
    _verified: Arc<crate::kernel::local_execution_authority::VerifiedLocalExecutionInvocation>,
    plan: std::sync::Arc<handshake_dexterity::LaunchPlan>,
    host_cancel: crate::model_runtime::CancellationToken,
    worker_cancel: hsk_studio_accord::CancellationToken,
    deadline: std::time::Instant,
    supervisor: hsk_studio_worker::Supervisor,
    cleanup_gate: std::sync::Arc<std::sync::Mutex<()>>,
    blocking: tokio::sync::Mutex<Option<tokio::task::JoinHandle<GenieXBlockingOutcome>>>,
    lifecycle: std::sync::Mutex<Option<GenieXLedgerLifecycle>>,
    ledger: crate::process_ledger::LedgerBatcher,
    store: Option<DurableWorktreeVmStore>,
    stop_timeout: std::time::Duration,
    start_state: GenieXStartState,
    spawn_observation: std::sync::Mutex<Option<GenieXSpawnObservation>>,
    sandbox_receipt: std::sync::Mutex<Option<crate::sandbox::adapter::AttachedSandboxReceipt>>,
    activity: std::sync::Mutex<Option<crate::model_runtime::activity::RuntimeActivityGuard>>,
    result: std::sync::Mutex<Option<GenieXExecutionResult>>,
    cleanup_confirmed: std::sync::atomic::AtomicBool,
    settled: std::sync::atomic::AtomicBool,
}

// The driver captures Inner only. Inner contains neither this entry nor its driver handle.
struct GenieXOperationEntry {
    inner: std::sync::Arc<GenieXOperationInner>,
    driver: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Default)]
struct GenieXPendingOperations {
    entries: std::sync::Mutex<Vec<std::sync::Arc<GenieXOperationEntry>>>,
    /// Every start of this host, so that an error can name the ones that are still open.
    starts: std::sync::Mutex<Vec<std::sync::Weak<GenieXOperationInner>>>,
}

impl GenieXPendingOperations {
    fn register(&self, inner: &std::sync::Arc<GenieXOperationInner>) {
        let mut starts = genie_x_lock(&self.starts);
        starts.retain(|start| start.strong_count() > 0);
        starts.push(std::sync::Arc::downgrade(inner));
    }

    /// The open starts as the end of the error text of another caller; empty without one.
    fn open_starts(&self) -> String {
        genie_x_lock(&self.starts).iter().filter_map(std::sync::Weak::upgrade)
            .filter_map(|start| start.start_state.describe_to_others()).collect()
    }

    fn retain(&self, entry: std::sync::Arc<GenieXOperationEntry>) {
        entry.inner.worker_cancel.cancel();
        entry.inner.host_cancel.cancel();
        if !entry.inner.settled.load(std::sync::atomic::Ordering::Acquire) {
            genie_x_lock(&self.entries).push(entry);
        }
    }

    // The factory retains this registry through its actual drain_pending_creates hook.
    fn drain(&self) -> impl std::future::Future<Output = super::error::SwarmResult<()>> + Send + '_ {
        let entries = genie_x_lock(&self.entries).clone();
        for entry in &entries { entry.inner.worker_cancel.cancel(); entry.inner.host_cancel.cancel(); }
        async move {
        // At the limit only the wait ends. A cleanup runs on in its own task, and the next drain
        // finds its result.
        let settled = futures::future::join_all(entries.iter().map(|entry| genie_x_settle_entry(entry)));
        let _ = tokio::time::timeout(GENIE_X_DRAIN_LIMIT, settled).await;
        genie_x_lock(&self.entries).retain(|entry| !entry.inner.settled.load(std::sync::atomic::Ordering::Acquire));
        let held = entries.iter()
            .filter(|entry| !entry.inner.settled.load(std::sync::atomic::Ordering::Acquire)).count();
        if held == 0 { Ok(()) } else {
            Err(super::error::SwarmError::FactoryFailed(format!(
                "GenieX pending process or ledger cleanup remains owned for {held} of {} children{}",
                entries.len(), self.open_starts())))
        }
        }
    }
}

struct GenieXOperationGate {
    accepting: bool,
    entries: Vec<std::sync::Arc<GenieXOperationEntry>>,
}

fn genie_x_live_decision_matches(
    scope: &ExactResourceScopeAttribution,
    record: &crate::storage::surreal::resource_authority::RecordUserScope,
    decision: &crate::storage::surreal::resource_authority::AuthorizationDecision,
    capability_profile_ref: &str,
) -> bool {
    decision.account_id == scope.owner_account_id.to_string()
        && decision.principal_id == scope.actor_principal_id.to_string()
        && decision.session_id == scope.authenticated_session_id.to_string()
        && decision.access_space_id == scope.access_space_id.to_string()
        && decision.resource_id == record.resource_id
        && record.grant_id.as_deref() == Some(decision.grant_id.as_str())
        && !decision.grant_id.is_empty()
        && (record.action != crate::storage::surreal::resource_authority::ResourceAction::Create
            || decision.capability_profile_id == capability_profile_ref)
}
#[derive(Clone)]
struct GenieXLiveAuthority {
    store: DurableWorktreeVmStore,
    authentication: super::ids::LocalExecutionInvocationAuthority,
}

struct GenieXInvocationPreflight {
    owner: Arc<GenieXOperationOwner>,
    plan: Arc<handshake_dexterity::LaunchPlan>,
    publication: tokio::sync::OwnedRwLockReadGuard<()>,
}
struct GenieXOperationOwner {
    supervisor: hsk_studio_worker::Supervisor,
    cleanup_gate: std::sync::Arc<std::sync::Mutex<()>>,
    ledger: crate::process_ledger::LedgerBatcher,
    owner_session: String,
    child_start_template: crate::process_ledger::ProcessStart,
    pending: std::sync::Arc<GenieXPendingOperations>,
    bounds: hsk_studio_worker::OutputBounds,
    admission_bytes: u64,
    sandbox: Option<GenieXSandboxLaunchBinding>,
    verified: Option<Arc<crate::kernel::local_execution_authority::VerifiedLocalExecutionInvocation>>,
    live_authority: Option<GenieXLiveAuthority>,
    gate: std::sync::Mutex<GenieXOperationGate>,
}

impl GenieXOperationOwner {
    fn new(
        supervisor: hsk_studio_worker::Supervisor,
        ledger: crate::process_ledger::LedgerBatcher,
        owner_session: String,
        child_start_template: crate::process_ledger::ProcessStart,
        pending: std::sync::Arc<GenieXPendingOperations>,
        bounds: hsk_studio_worker::OutputBounds,
        admission_bytes: u64,
        sandbox: Option<GenieXSandboxLaunchBinding>,
        verified: Option<crate::kernel::local_execution_authority::VerifiedLocalExecutionInvocation>,
        live_authority: Option<GenieXLiveAuthority>,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            supervisor, ledger, owner_session, child_start_template, pending, bounds, admission_bytes, sandbox,
            verified: verified.map(Arc::new), live_authority,
            cleanup_gate: std::sync::Arc::new(std::sync::Mutex::new(())),
            gate: std::sync::Mutex::new(GenieXOperationGate { accepting: true, entries: Vec::new() }),
        })
    }

    /// A place for one child. The refusal names the open starts that may hold it.
    fn admit(&self) -> Result<hsk_studio_worker::Permit, crate::llm::LlmError> {
        self.supervisor.admit(self.admission_bytes).map_err(|_| {
            let open = self.pending.open_starts();
            if open.is_empty() { return genie_x_execution_error(); }
            crate::llm::LlmError::ProviderError(format!("GenieX has no free place for this start{open}"))
        })
    }

    /// Runs the child on a thread of its own: the end of the runtime waits for blocking tasks, and
    /// an open start may never return.
    fn start_child(
        &self,
        inner: std::sync::Arc<GenieXOperationInner>,
        permit: hsk_studio_worker::Permit,
        reservation: crate::process_ledger::ReservedProcessLifecycle,
        sandbox: GenieXSandboxLaunchBinding,
    ) -> Result<std::sync::Arc<GenieXOperationEntry>, crate::llm::LlmError> {
        let operation = inner.clone();
        let start_template = self.child_start_template.clone();
        let owner_session = self.owner_session.clone();
        let bounds = self.bounds;
        let runtime = tokio::runtime::Handle::current();
        let (answer, answered) = tokio::sync::oneshot::channel();
        // No await can interrupt installing either handle in its owner.
        let mut blocking_slot = inner.blocking.try_lock().map_err(|_| genie_x_execution_error())?;
        std::thread::Builder::new().name("handshake-genie-x".into()).spawn(move || {
            let _context = runtime.enter();
            let _ = answer.send(genie_x_run_child(&operation, permit, reservation, start_template,
                owner_session, bounds, sandbox, runtime.clone()));
        }).map_err(|_| genie_x_execution_error())?;
        self.pending.register(&inner);
        let observed = inner.clone();
        *blocking_slot = Some(tokio::spawn(async move {
            // A thread that ended without an answer has proven nothing.
            answered.await.unwrap_or_else(|_| GenieXBlockingOutcome {
                result: Err(genie_x_execution_error()), reaped: false,
                ledger_identity_missing: !genie_x_identity_captured(&observed),
            })
        }));
        drop(blocking_slot);
        let driver_inner = inner.clone();
        let driver = tokio::spawn(async move { genie_x_drive(driver_inner).await; });
        Ok(std::sync::Arc::new(GenieXOperationEntry {
            inner, driver: tokio::sync::Mutex::new(Some(driver)),
        }))
    }

    async fn preflight(self: &Arc<Self>, plan: Arc<handshake_dexterity::LaunchPlan>)
        -> Result<GenieXInvocationPreflight, crate::llm::LlmError> {
        use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceKind};
        let live = self.live_authority.as_ref().ok_or_else(genie_x_execution_error)?;
        let verified = self.verified.as_ref().ok_or_else(genie_x_execution_error)?;
        let scope = live.authentication.scope();
        if scope != verified.scope() { return Err(genie_x_execution_error()); }
        live.store.access.authorize_exact_request(scope).map_err(|_| genie_x_execution_error())?;
        let request = live.authentication.request();
        let lease = live.store.storage.with_record_user_scope(live.authentication.record_user(),
            live.store.storage.local_execution_authority_snapshot(&request)).await.map_err(|_| genie_x_execution_error())?;
        let registry = crate::storage::surreal::SurrealModelRegistryStore::new(live.store.storage.clone());
        let current = live.store.storage.with_record_user_scope(live.authentication.record_user(),
            registry.list_engine_profiles(scope)).await.map_err(|_| genie_x_execution_error())?;
        let definition = current.profiles.iter().find(|definition| definition.profile_id == verified.engine().profile.id)
            .ok_or_else(genie_x_execution_error)?;
        if definition.tombstoned || !verified.matches_current_canonical(lease.snapshot(),
            definition.head().map_err(|_| genie_x_execution_error())?) { return Err(genie_x_execution_error()); }
        drop(lease.release());
        // This distinct guard protects the final canonical permission validation.
        let publication = live.store.storage.authority_publication_read().await.map_err(|_| genie_x_execution_error())?;
        for record in [live.authentication.record_user(), live.authentication.create_record_user()] {
            let decision = live.store.storage.authorize_protected_resource(AuthorizationRequest {
                session_token: record.session_token.clone(), channel_binding_hash: record.channel_binding_hash.clone(),
                capability_id: record.capability_id.clone(), resource_kind: ResourceKind::Workspace,
                external_resource_id: scope.workspace_id.to_string(), action: record.action,
            }).await.map_err(|_| genie_x_execution_error())?;
            if !genie_x_live_decision_matches(scope, &record, &decision,
                live.authentication.capability_profile_ref()) { return Err(genie_x_execution_error()); }
        }
        live.store.access.authorize_exact_request(scope).map_err(|_| genie_x_execution_error())?;
        Ok(GenieXInvocationPreflight { owner: Arc::clone(self), plan, publication })
    }
    fn execute(
        self: &std::sync::Arc<Self>,
        preflight: GenieXInvocationPreflight,
        plan: std::sync::Arc<handshake_dexterity::LaunchPlan>,
        expected_input: String,
        cancel: crate::model_runtime::CancellationToken,
        activity_guard: crate::model_runtime::activity::RuntimeActivityGuard,
        deadline: std::time::Instant,
    ) -> impl std::future::Future<Output = GenieXExecutionResult> + Send + 'static {
        let worker_cancel = hsk_studio_accord::CancellationToken::default();
        let cancel_on_drop = GenieXFutureCancellation(worker_cancel.clone(), cancel.clone());
        let entry = (|| {
            if !Arc::ptr_eq(&preflight.owner, self) || !Arc::ptr_eq(&preflight.plan, &plan) {
                return Err(genie_x_execution_error());
            }
            let sandbox = self.sandbox.clone().ok_or_else(genie_x_execution_error)?;
            let verified = self.verified.as_ref().ok_or_else(genie_x_execution_error)?.clone();
            let policy = sandbox.template.resolved_execution_policy.as_ref().ok_or_else(genie_x_execution_error)?;
            if !verified.validates_execution(&self.owner_session, policy, &sandbox.adapter.capabilities(), &plan) {
                return Err(genie_x_execution_error());
            }
            // One-use last-pre-effect handoff. Later revocation is not atomic with physical spawn;
            // this invocation keeps the existing cancellation and cleanup contract.
            drop(preflight.publication);
            let mut gate = genie_x_lock(&self.gate);
            if !gate.accepting || cancel.is_cancelled() || std::time::Instant::now() >= deadline {
                return Err(genie_x_execution_error());
            }
            // Reserve both ledger events and worker admission before the only spawn boundary.
            let mut reservations = self.ledger.try_reserve_lifecycles(1).map_err(|_| genie_x_execution_error())?;
            let reservation = reservations.pop().ok_or_else(genie_x_execution_error)?;
            let permit = self.admit()?;
            let inner = std::sync::Arc::new(GenieXOperationInner {
                _verified: verified,
                plan: plan.clone(), host_cancel: cancel, worker_cancel: worker_cancel.clone(), deadline,
                supervisor: self.supervisor.clone(), cleanup_gate: self.cleanup_gate.clone(),
                blocking: tokio::sync::Mutex::new(None),
                lifecycle: std::sync::Mutex::new(None),
                ledger: self.ledger.clone(),
                store: self.live_authority.as_ref().map(|live| live.store.clone()),
                stop_timeout: PIDLESS_SESSION_START_DURABILITY_TIMEOUT,
                start_state: GenieXStartState::new(&plan.binding().model_selector),
                spawn_observation: std::sync::Mutex::new(None),
                sandbox_receipt: std::sync::Mutex::new(None),
                activity: std::sync::Mutex::new(Some(activity_guard)),
                result: std::sync::Mutex::new(None),
                cleanup_confirmed: std::sync::atomic::AtomicBool::new(false),
                settled: std::sync::atomic::AtomicBool::new(false),
            });
            let entry = self.start_child(inner, permit, reservation, sandbox)?;
            gate.entries.retain(|entry| !entry.inner.settled.load(std::sync::atomic::Ordering::Acquire));
            gate.entries.push(entry.clone());
            Ok(entry)
        })();
        async move {
            // Captured synchronously, including when this returned future is never polled.
            let _cancel_on_drop = cancel_on_drop;
            let _expected_input = expected_input;
            genie_x_answer(entry?).await
        }
    }

    fn stop_admission(&self) {
        let mut gate = genie_x_lock(&self.gate);
        gate.accepting = false;
        for entry in &gate.entries { entry.inner.worker_cancel.cancel(); entry.inner.host_cancel.cancel(); }
    }

    fn drain(&self, timeout: std::time::Duration)
        -> impl std::future::Future<Output = Result<(), crate::model_runtime::activity::RuntimeQuiesceError>> + Send + '_ {
        self.stop_admission();
        let entries = genie_x_lock(&self.gate).entries.clone();
        async move {
            let drain = async {
                let mut complete = true;
                for entry in &entries { complete &= genie_x_settle_entry(entry).await; }
                complete
            };
            if matches!(tokio::time::timeout(timeout, drain).await, Ok(true)) {
                genie_x_lock(&self.gate).entries.retain(|entry| !entry.inner.settled.load(std::sync::atomic::Ordering::Acquire));
                Ok(())
            } else {
                Err(crate::model_runtime::activity::RuntimeQuiesceError::Unsupported {
                    adapter: format!("genie_x: process or durable ledger cleanup remains pending{}",
                        self.pending.open_starts()),
                })
            }
        }
    }

    fn resume(&self) -> Result<(), crate::model_runtime::activity::RuntimeQuiesceError> {
        let mut gate = genie_x_lock(&self.gate);
        if gate.entries.iter().any(|entry| !entry.inner.settled.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(crate::model_runtime::activity::RuntimeQuiesceError::Unsupported {
                adapter: format!("genie_x: unsettled native generation{}", self.pending.open_starts()),
            });
        }
        gate.entries.clear();
        gate.accepting = true;
        Ok(())
    }
}

impl Drop for GenieXOperationOwner {
    fn drop(&mut self) {
        let gate = self.gate.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in gate.entries.drain(..) { self.pending.retain(entry); }
    }
}

struct GenieXFutureCancellation(hsk_studio_accord::CancellationToken, crate::model_runtime::CancellationToken);
impl Drop for GenieXFutureCancellation {
    fn drop(&mut self) { self.0.cancel(); self.1.cancel(); }
}

fn genie_x_run_child(
    inner: &GenieXOperationInner,
    permit: hsk_studio_worker::Permit,
    reservation: crate::process_ledger::ReservedProcessLifecycle,
    mut start: crate::process_ledger::ProcessStart,
    owner_session: String,
    bounds: hsk_studio_worker::OutputBounds,
    sandbox: GenieXSandboxLaunchBinding,
    runtime: tokio::runtime::Handle,
) -> GenieXBlockingOutcome {
    if inner.host_cancel.is_cancelled() { inner.worker_cancel.cancel(); }
    let child_id = uuid::Uuid::now_v7();
    let worker_owner_session = child_id.to_string();
    start.process_uuid = child_id;
    let binding = inner.plan.binding();
    let request = hsk_studio_worker::OneShotRequest {
        owner_session: &worker_owner_session,
        launch: hsk_studio_worker::ExactLaunch {
            executable: &binding.executable, cwd: &binding.cwd,
            args: inner.plan.arguments(), env: &binding.environment,
        },
        bounds, keepalive: Some(Box::new(inner.plan.clone())),
    };
    let observer = |pid: u32| -> Result<(), ()> {
        *genie_x_lock(&inner.spawn_observation) = Some(GenieXSpawnObservation {
            pid, birth_100ns: None, failure: None, cleanup: None, birth_query_failed: false,
            worker_ledger_identity: None,
        });
        let ledger = inner.supervisor.ledger();
        let mut matches = ledger.iter().enumerate().filter(|(_, row)| row.owner_session == worker_owner_session);
        let Some((index, row)) = matches.next() else { return Err(()); };
        if matches.next().is_some() || row.pid != pid { return Err(()); }
        if let Some(observation) = genie_x_lock(&inner.spawn_observation).as_mut() {
            observation.worker_ledger_identity = Some(GenieXWorkerLedgerIdentity {
                index, owner_session: row.owner_session.clone(), started_unix_ms: row.started_unix_ms, pid,
            });
        }
        let birth = match crate::sandbox::handshake_native::process_creation_time_100ns(pid) {
            Ok(birth) => birth,
            Err(_) => {
                if let Some(observation) = genie_x_lock(&inner.spawn_observation).as_mut() {
                    observation.birth_query_failed = true;
                }
                return Err(());
            }
        };
        if let Some(observation) = genie_x_lock(&inner.spawn_observation).as_mut() {
            observation.birth_100ns = Some(birth);
        }
        start.engine_kind = crate::process_ledger::ProcessEngineKind::GenieX;
        let receipt = genie_x_lock(&inner.sandbox_receipt);
        let receipt_valid = receipt.as_ref().is_some_and(|receipt| sandbox.validate_receipt(receipt));
        start.sandbox_adapter_id = receipt.as_ref().map(|receipt| receipt.adapter_id.to_string());
        start.sandbox_internal_id = receipt.as_ref().map(|receipt| receipt.sandbox_internal_id.clone());
        start.os_pid = Some(pid);
        start.started_at = chrono::Utc::now();
        start.model_artifact_sha256 = Some(binding.content_sha256.clone());
        if !start.metadata_jsonb.is_object() { start.metadata_jsonb = serde_json::json!({}); }
        start.metadata_jsonb["os_creation_time_100ns"] = serde_json::json!(birth);
        start.metadata_jsonb["session_id"] = serde_json::json!(owner_session);
        start.metadata_jsonb["worker_owner_session"] = serde_json::json!(worker_owner_session);
        start.metadata_jsonb["profile_fingerprint"] = serde_json::json!(inner.plan.resolved().fingerprint());
        start.metadata_jsonb["launch_binding_sha256"] = serde_json::json!(genie_x_launch_binding_sha256(&inner.plan));
        start.metadata_jsonb["sandbox_receipt_valid"] = serde_json::json!(receipt_valid);
        if let Some(receipt) = receipt.as_ref() {
            start.metadata_jsonb["sandbox_capabilities"] = serde_json::json!(receipt.capabilities);
        }
        drop(receipt);
        let lifecycle = GenieXLedgerLifecycle::begin(reservation, start);
        let start_queued = lifecycle.active.is_some();
        *genie_x_lock(&inner.lifecycle) = Some(lifecycle);
        // Even a missing receipt records the real adopted PID/birth before rejection.
        if start_queued && receipt_valid { Ok(()) } else { Err(()) }
    };
    let mut session = match inner.supervisor.start_one_shot_with_spawner(
        permit, request, inner.worker_cancel.clone(), inner.deadline,
        |launch, cancel, deadline| genie_x_sandbox_spawn(&sandbox, &runtime, launch, cancel,
            &inner.host_cancel, &inner.sandbox_receipt, &inner.start_state, deadline), observer,
    ) {
        Ok(session) => session,
        Err(hsk_studio_worker::OneShotObservedStartError::BeforeSpawn(_)) => {
            let error = genie_x_lock(&inner.start_state.refusal).take().map_or_else(genie_x_execution_error,
                |refusal| crate::llm::LlmError::ProviderError(format!("GenieX did not start: {refusal}")));
            return GenieXBlockingOutcome { result: Err(error), reaped: true, ledger_identity_missing: false };
        }
        Err(hsk_studio_worker::OneShotObservedStartError::AfterSpawn { pid, cause, cleanup }) => {
            inner.worker_cancel.cancel();
            let mut observation = genie_x_lock(&inner.spawn_observation);
            let observation = observation.get_or_insert(GenieXSpawnObservation {
                pid, birth_100ns: None, failure: None, cleanup: None, birth_query_failed: false,
                worker_ledger_identity: None,
            });
            let identity_mismatch = observation.pid != pid;
            observation.failure = Some(cause);
            observation.cleanup = Some(cleanup);
            let birth_missing = observation.birth_100ns.is_none();
            let error = if observation.birth_query_failed {
                crate::llm::LlmError::ProviderError("GenieX OS process birth query failed; exact child identity needs reconciliation".into())
            } else { genie_x_execution_error() };
            return GenieXBlockingOutcome {
                result: Err(error), reaped: cleanup.reaped,
                ledger_identity_missing: identity_mismatch || birth_missing || observation.worker_ledger_identity.is_none()
                    || genie_x_lock(&inner.lifecycle).is_none(),
            };
        }
    };
    let identity_missing = genie_x_lock(&inner.lifecycle).is_none();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for event in &mut session {
        match event {
            hsk_studio_worker::OneShotEvent::Output { stream, mut bytes } => match stream {
                hsk_studio_worker::OutputStream::Stdout => stdout.append(&mut bytes),
                hsk_studio_worker::OutputStream::Stderr => stderr.append(&mut bytes),
            },
            hsk_studio_worker::OneShotEvent::Terminal(terminal) => {
                drop(session);
                if let Some(observation) = genie_x_lock(&inner.spawn_observation).as_mut() {
                    observation.cleanup = Some(terminal.cleanup);
                }
                return GenieXBlockingOutcome {
                    reaped: terminal.cleanup.reaped, ledger_identity_missing: identity_missing,
                    result: if identity_missing { Err(genie_x_execution_error()) } else {
                        Ok(GenieXRawCompletion { plan: inner.plan.clone(), stdout, stderr, terminal })
                    },
                };
            }
        }
    }
    drop(session);
    GenieXBlockingOutcome { result: Err(genie_x_execution_error()), reaped: false, ledger_identity_missing: identity_missing }
}

async fn genie_x_drive(inner: std::sync::Arc<GenieXOperationInner>) {
    let mut slot = inner.blocking.lock().await;
    let Some(task) = slot.as_mut() else { return; };
    let mut canceled = false;
    let mut expired = false;
    let deadline = tokio::time::Instant::from_std(inner.deadline);
    let mut outcome = loop {
        tokio::select! {
            result = &mut *task => break match result {
                Ok(outcome) => outcome,
                Err(_) => GenieXBlockingOutcome {
                    result: Err(genie_x_execution_error()), reaped: false,
                    ledger_identity_missing: !genie_x_identity_captured(&inner),
                },
            },
            _ = inner.host_cancel.cancelled(), if !canceled => {
                canceled = true;
                inner.worker_cancel.cancel();
            }
            _ = tokio::time::sleep_until(deadline), if !expired => {
                expired = true;
                inner.worker_cancel.cancel();
                inner.host_cancel.cancel();
            }
        }
    };
    slot.take();
    if !outcome.reaped {
        let supervisor = inner.supervisor.clone();
        let cleanup_gate = inner.cleanup_gate.clone();
        *slot = Some(tokio::task::spawn_blocking(move || {
            let _cleanup = genie_x_lock(&cleanup_gate);
            let _ = supervisor.retry_cleanup();
            GenieXBlockingOutcome {
                result: Err(genie_x_execution_error()), reaped: false,
                ledger_identity_missing: false,
            }
        }));
        if let Some(task) = slot.as_mut() {
            let _ = task.await;
        }
        // The aggregate result drives cleanup only. Recovery rereads the exact adopted row.
        slot.take();
    }
    drop(slot);
    let recovered_cleanup = if !outcome.reaped { genie_x_exact_reap(&inner) } else { None };
    outcome.reaped |= recovered_cleanup.is_some();
    let clean = if outcome.ledger_identity_missing || !outcome.reaped {
        false
    } else {
        let exit_code = match recovered_cleanup {
            Some(cleanup) => cleanup.exit_code,
            None => match &outcome.result {
                Ok(raw) => raw.terminal.cleanup.exit_code,
                Err(_) => genie_x_lock(&inner.spawn_observation).as_ref().and_then(|observation| observation.cleanup).and_then(|cleanup| cleanup.exit_code),
            },
        };
        genie_x_close_ledger(&inner, exit_code).await
    };
    // Without a stored START the answer is refused, although its cleanup can be complete.
    let recorded = genie_x_lock(&inner.lifecycle).as_ref()
        .is_some_and(|lifecycle| matches!(lifecycle.start_result, Some(Ok(()))));
    if !(clean && recorded) && outcome.result.is_ok() {
        outcome.result = Err(if !outcome.reaped {
            crate::llm::LlmError::ProviderError("GenieX exact child reap is unconfirmed; canonical reconciliation remains pending".into())
        } else { genie_x_execution_error() });
    }
    *genie_x_lock(&inner.result) = Some(outcome.result);
    inner.cleanup_confirmed.store(clean, std::sync::atomic::Ordering::Release);
}

/// Ends the ledger row of a reaped child. After a failed STOP a later call goes on from there.
async fn genie_x_close_ledger(inner: &GenieXOperationInner, exit_code: Option<i32>) -> bool {
    let start_ack = genie_x_lock(&inner.lifecycle).as_mut().and_then(|lifecycle| lifecycle.start_ack.take());
    if let Some(ack) = start_ack {
        let result = ack.wait_unbounded().await.map_err(GenieXStartFailure::from_ledger);
        if let Some(lifecycle) = genie_x_lock(&inner.lifecycle).as_mut() { lifecycle.start_result = Some(result); }
    }
    let active = match genie_x_lock(&inner.lifecycle).as_ref() {
        // No child was spawned, so there is no START/STOP to manufacture.
        None => return true,
        Some(lifecycle) => match (&lifecycle.start_result, &lifecycle.active) {
            (Some(Ok(())), Some(active)) => active.clone(),
            // A refused START stored nothing. If the store has a row with this identity all the same,
            // something else has ended it, and it needs no STOP from here. An unconfirmed START may
            // still have left an open row.
            (start, _) => return matches!(start, Some(Err(GenieXStartFailure::Rejected(_)))),
        },
    };
    let Some(stop) = active.queued_stop() else {
        return matches!(active.stop_with_durable_ack(exit_code, "genie_x_child_reaped", inner.stop_timeout).await,
            Ok(crate::process_ledger::StopRecordOutcome::Recorded));
    };
    // An earlier STOP was refused, or its acknowledgement did not come. It may be stored by now;
    // otherwise exactly the same STOP is sent again, which the store accepts without a second event.
    if genie_x_process_is_closed(inner, stop.process_uuid).await { return true; }
    let ack = inner.ledger.try_reserve_reclaim_stop()
        .and_then(|reservation| reservation.commit_with_durable_ack(stop));
    match ack {
        Ok(ack) => ack.wait(inner.stop_timeout).await.is_ok(),
        Err(_) => false,
    }
}

/// Whether the store holds a durable STOP of the child. A failed or late read counts as no.
async fn genie_x_process_is_closed(inner: &GenieXOperationInner, process_uuid: uuid::Uuid) -> bool {
    let Some(store) = inner.store.as_ref() else { return false; };
    let store = ModelLaneStore::new(store.storage.clone(), store.access.clone());
    let error = match tokio::time::timeout(inner.stop_timeout,
        store.cleanup_process_is_durably_closed(process_uuid)).await {
        Ok(Ok(closed)) => return closed,
        Ok(Err(error)) => error.to_string(),
        Err(_) => format!("the read exceeded {:?}", inner.stop_timeout),
    };
    tracing::warn!(target: "handshake_core::swarm_orchestration", %process_uuid, %error,
        "could not read whether the process of a GenieX child is already closed");
    false
}

/// Joins the entry and repeats an unfinished cleanup once.
async fn genie_x_settle_entry(entry: &GenieXOperationEntry) -> bool {
    if genie_x_join_entry(entry).await { return true; }
    genie_x_retry_entry(entry).await;
    genie_x_join_entry(entry).await
}

async fn genie_x_retry_entry(entry: &GenieXOperationEntry) {
    let mut driver_slot = entry.driver.lock().await;
    if driver_slot.is_some() || entry.inner.cleanup_confirmed.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    // Without an identity, or while it is unknown whether the START was stored, there is no row that
    // a STOP could name: retain the entry and report failure. A STOP that was refused or not
    // acknowledged can be repeated, because the ledger keeps exactly the STOP that was sent.
    if !genie_x_lock(&entry.inner.lifecycle).as_ref().is_some_and(|lifecycle|
        !matches!(lifecycle.start_result, Some(Err(GenieXStartFailure::Unconfirmed(_))))) {
        return;
    }
    let inner = entry.inner.clone();
    *driver_slot = Some(tokio::spawn(async move {
        let mut slot = inner.blocking.lock().await;
        let mut cleanup = genie_x_exact_reap(&inner);
        if let Some(task) = slot.as_mut() {
            let _ = task.await;
            slot.take();
            cleanup = genie_x_exact_reap(&inner);
        }
        if cleanup.is_none() {
        let supervisor = inner.supervisor.clone();
        let cleanup_gate = inner.cleanup_gate.clone();
        *slot = Some(tokio::task::spawn_blocking(move || {
            let _cleanup = genie_x_lock(&cleanup_gate);
            let _ = supervisor.retry_cleanup();
            GenieXBlockingOutcome {
                result: Err(genie_x_execution_error()), reaped: false,
                ledger_identity_missing: false,
            }
        }));
        if let Some(task) = slot.as_mut() { let _ = task.await; }
        slot.take();
        cleanup = genie_x_exact_reap(&inner);
        }
        drop(slot);
        if let Some(cleanup) = cleanup {
        if genie_x_close_ledger(&inner, cleanup.exit_code).await {
            inner.cleanup_confirmed.store(true, std::sync::atomic::Ordering::Release);
        }
        }
    }));
}

fn genie_x_identity_captured(inner: &GenieXOperationInner) -> bool {
    let observation = genie_x_lock(&inner.spawn_observation);
    let Some(observation) = observation.as_ref() else { return false; };
    if observation.birth_100ns.is_none() || observation.worker_ledger_identity.is_none() { return false; }
    genie_x_lock(&inner.lifecycle).as_ref()
        .is_some_and(|lifecycle| lifecycle.os_pid == Some(observation.pid))
}

fn genie_x_exact_reap(inner: &GenieXOperationInner) -> Option<hsk_studio_worker::Terminated> {
    let identity = {
        let observation = genie_x_lock(&inner.spawn_observation);
        let observation = observation.as_ref()?;
        if observation.birth_100ns.is_none() { return None; }
        let identity = observation.worker_ledger_identity.clone()?;
        if identity.pid != observation.pid { return None; }
        identity
    };
    if !genie_x_lock(&inner.lifecycle).as_ref()
        .is_some_and(|lifecycle| lifecycle.os_pid == Some(identity.pid)) { return None; }
    let ledger = inner.supervisor.ledger();
    let row = ledger.get(identity.index)?;
    if row.owner_session != identity.owner_session || row.started_unix_ms != identity.started_unix_ms
        || row.pid != identity.pid || !row.reaped
        || ledger.iter().filter(|candidate| candidate.owner_session == identity.owner_session).count() != 1 {
        return None;
    }
    Some(hsk_studio_worker::Terminated { killed: row.killed, reaped: true, exit_code: row.exit_code })
}

/// The one answer of a start: its end, or the error of a start that is still open. The end of an
/// open start is joined in the background and is not published a second time.
async fn genie_x_answer(entry: std::sync::Arc<GenieXOperationEntry>) -> GenieXExecutionResult {
    let mut open = entry.inner.start_state.open.subscribe();
    let settled = tokio::select! {
        biased;
        settled = genie_x_join_entry(&entry) => Some(settled),
        true = async { open.wait_for(Option::is_some).await.is_ok() } => None,
    };
    let Some(settled) = settled else {
        let open = entry.inner.start_state.describe().unwrap_or_else(|| "a GenieX start has ended late".to_string());
        drop(tokio::spawn(async move { genie_x_join_entry(&entry).await }));
        return Err(crate::llm::LlmError::ProviderError(open));
    };
    let result = genie_x_lock(&entry.inner.result).take().unwrap_or_else(|| Err(genie_x_execution_error()));
    match result {
        Ok(_) if !settled => Err(genie_x_execution_error()),
        result => result,
    }
}

async fn genie_x_join_entry(entry: &GenieXOperationEntry) -> bool {
    let mut slot = entry.driver.lock().await;
    if let Some(driver) = slot.as_mut() {
        let joined = driver.await.is_ok();
        slot.take();
        if !joined { return false; }
    }
    if entry.inner.cleanup_confirmed.load(std::sync::atomic::Ordering::Acquire) {
        // Only this join boundary releases the actual activity guard, never the raw exit path.
        genie_x_lock(&entry.inner.activity).take();
        entry.inner.settled.store(true, std::sync::atomic::Ordering::Release);
        true
    } else { false }
}

// External same-factory fragment. Integrate only with the independently pinned planner API
// providing TestModeJsonV1 and the concrete GenieXOperationOwner from the IO fragment.
// Registration is an in-process adapter handle. It never claims a resident engine process.

fn genie_x_registration_error() -> crate::model_runtime::ModelRuntimeError {
    crate::model_runtime::ModelRuntimeError::LoadError("invalid GenieX adapter registration".into())
}

fn genie_x_unsupported(capability: &str) -> crate::model_runtime::ModelRuntimeError {
    crate::model_runtime::ModelRuntimeError::CapabilityNotSupported {
        capability: capability.to_owned(), adapter: "genie_x".into(),
    }
}

fn validate_genie_x_registration(
    spec: &crate::model_runtime::LoadSpec,
    content_sha256: &str,
    capabilities: &crate::model_runtime::ModelCapabilities,
) -> Result<(), crate::model_runtime::ModelRuntimeError> {
    if spec.runtime_kind != crate::model_runtime::RuntimeKind::GenieX
        || spec.provider != crate::model_runtime::ProviderKind::Local
        || spec.engine_origin.as_deref()
            != Some(crate::model_runtime::invariant::GENIE_X_LOCAL_ENGINE_ORIGIN)
        || spec.sha256_expected != content_sha256
        || &spec.declared_capabilities != capabilities
        || spec.sampling_defaults != crate::model_runtime::SamplingParams::default() {
        return Err(genie_x_registration_error());
    }
    Ok(())
}

// Boot registration precedes profile authoring. This type deliberately has no profile, preset,
// completion client or engine-load operation. The root owns catalog/registry publication.
struct GenieXModelRegistrationRuntime {
    state: std::sync::Arc<GenieXModelRegistrationState>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GenieXModelRegistrationStatus {
    Unregistered,
    Registered(crate::model_runtime::ModelId),
    Retiring(crate::model_runtime::ModelId),
    Retired(crate::model_runtime::ModelId),
}

struct GenieXModelRegistrationState {
    binding: handshake_dexterity::HostBinding,
    operations: std::sync::Arc<GenieXOperationOwner>,
    operation_timeout: std::time::Duration,
    status: std::sync::Mutex<GenieXModelRegistrationStatus>,
    retirement: tokio::sync::Mutex<()>,
    capabilities: crate::model_runtime::ModelCapabilities,
}

impl GenieXModelRegistrationRuntime {
    fn new(
        binding: handshake_dexterity::HostBinding,
        operations: std::sync::Arc<GenieXOperationOwner>,
        operation_timeout: std::time::Duration,
    ) -> Result<Self, crate::model_runtime::ModelRuntimeError> {
        let digest = &binding.content_sha256;
        if operation_timeout.is_zero()
            || digest.len() != 64
            || !digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || !digest.bytes().any(|byte| byte != b'0') {
            return Err(genie_x_registration_error());
        }
        Ok(Self { state: std::sync::Arc::new(GenieXModelRegistrationState {
            binding, operations, operation_timeout,
            status: std::sync::Mutex::new(GenieXModelRegistrationStatus::Unregistered),
            retirement: tokio::sync::Mutex::new(()),
            capabilities: crate::model_runtime::ModelCapabilities::default(),
        }) })
    }
}

impl GenieXModelRegistrationState {
    fn ensure_registered(&self, id: crate::model_runtime::ModelId)
        -> Result<(), crate::model_runtime::ModelRuntimeError> {
        let status = self.status.lock().map_err(|_| genie_x_registration_error())?;
        if *status == GenieXModelRegistrationStatus::Registered(id) {
            Ok(())
        } else { Err(genie_x_registration_error()) }
    }

    fn retire(&self, id: crate::model_runtime::ModelId)
        -> impl std::future::Future<Output = Result<(), crate::model_runtime::ModelRuntimeError>> + Send + '_ {
        // Close admission before returning the future, including a future never polled by its caller.
        let preparation = (|| {
            let mut status = self.status.lock().map_err(|_| genie_x_registration_error())?;
            match *status {
                GenieXModelRegistrationStatus::Registered(current)
                    | GenieXModelRegistrationStatus::Retiring(current) if current == id => {
                    *status = GenieXModelRegistrationStatus::Retiring(id);
                    self.operations.stop_admission();
                    Ok(())
                }
                GenieXModelRegistrationStatus::Retired(current) if current == id => Ok(()),
                _ => Err(genie_x_registration_error()),
            }
        })();
        async move {
            preparation?;
            let _retirement = self.retirement.lock().await;
            {
                let status = self.status.lock().map_err(|_| genie_x_registration_error())?;
                match *status {
                    GenieXModelRegistrationStatus::Retired(current) if current == id => return Ok(()),
                    GenieXModelRegistrationStatus::Retiring(current) if current == id => {},
                    _ => return Err(genie_x_registration_error()),
                }
            }
            self.operations.drain(self.operation_timeout).await.map_err(|_|
                crate::model_runtime::ModelRuntimeError::UnloadError(format!(
                    "GenieX registration cleanup remains pending{}", self.operations.pending.open_starts())))?;
            let mut status = self.status.lock().map_err(|_| genie_x_registration_error())?;
            if *status != GenieXModelRegistrationStatus::Retiring(id) {
                return Err(genie_x_registration_error());
            }
            *status = GenieXModelRegistrationStatus::Retired(id);
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl crate::model_runtime::ModelRuntime for GenieXModelRegistrationRuntime {
    async fn load(&mut self, spec: crate::model_runtime::LoadSpec)
        -> Result<crate::model_runtime::ModelId, crate::model_runtime::ModelRuntimeError> {
        validate_genie_x_registration(&spec, &self.state.binding.content_sha256, &self.state.capabilities)?;
        let mut status = self.state.status.lock().map_err(|_| genie_x_registration_error())?;
        if *status != GenieXModelRegistrationStatus::Unregistered { return Err(genie_x_registration_error()); }
        self.state.operations.resume().map_err(|_| genie_x_registration_error())?;
        let id = crate::model_runtime::ModelId::new_v7();
        *status = GenieXModelRegistrationStatus::Registered(id);
        Ok(id)
    }

    async fn unload(&mut self, id: crate::model_runtime::ModelId)
        -> Result<(), crate::model_runtime::ModelRuntimeError> {
        self.state.retire(id).await
    }

    fn generate(&self, req: crate::model_runtime::GenerateRequest) -> crate::model_runtime::TokenStream {
        let result = if req.cancel.is_cancelled() {
            Err(crate::model_runtime::ModelRuntimeError::Cancelled)
        } else {
            Err(genie_x_unsupported("profile_required_completion"))
        };
        Box::pin(futures::stream::once(async move { result }))
    }
    async fn score(&self, _id: crate::model_runtime::ModelId, _sequence: Vec<u32>)
        -> Result<crate::model_runtime::Score, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("score"))
    }
    async fn embed(&self, _id: crate::model_runtime::ModelId, _text: &str)
        -> Result<crate::model_runtime::Embedding, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("embedding"))
    }
    async fn quiesce(&self, timeout: std::time::Duration)
        -> Result<(), crate::model_runtime::activity::RuntimeQuiesceError> {
        self.state.operations.stop_admission();
        self.state.operations.drain(timeout).await
    }
    async fn quiesce_model(&self, id: crate::model_runtime::ModelId, timeout: std::time::Duration)
        -> Result<(), crate::model_runtime::activity::RuntimeQuiesceError> {
        self.state.ensure_registered(id).map_err(|_|
            crate::model_runtime::activity::RuntimeQuiesceError::Unsupported { adapter: "genie_x".into() })?;
        self.state.operations.stop_admission();
        self.state.operations.drain(timeout).await
    }
    fn resume_model_admission(&self, id: crate::model_runtime::ModelId)
        -> Result<(), crate::model_runtime::activity::RuntimeQuiesceError> {
        let status = self.state.status.lock().map_err(|_|
            crate::model_runtime::activity::RuntimeQuiesceError::Unsupported { adapter: "genie_x".into() })?;
        if *status != GenieXModelRegistrationStatus::Registered(id) {
            return Err(crate::model_runtime::activity::RuntimeQuiesceError::Unsupported { adapter: "genie_x".into() });
        }
        self.state.operations.resume()
    }
    fn capabilities(&self, id: crate::model_runtime::ModelId)
        -> Result<&crate::model_runtime::ModelCapabilities, crate::model_runtime::ModelRuntimeError> {
        self.state.ensure_registered(id)?;
        Ok(&self.state.capabilities)
    }
    fn kv_cache(&self, _id: crate::model_runtime::ModelId)
        -> Result<crate::model_runtime::KvCacheHandle, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("kv_cache"))
    }
    fn lora_stack(&self, _id: crate::model_runtime::ModelId)
        -> Result<crate::model_runtime::LoraStackHandle, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("lora_stack"))
    }
    fn steering_hooks(&self, _id: crate::model_runtime::ModelId)
        -> Result<crate::model_runtime::SteeringHookHandle, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("steering_hooks"))
    }
    fn cancel(&self, token: crate::model_runtime::CancellationToken) { token.cancel(); }
}

struct GenieXRuntimeState {
    resolved: handshake_dexterity::ResolvedProfile,
    binding: handshake_dexterity::HostBinding,
    operations: std::sync::Arc<GenieXOperationOwner>,
    registration: std::sync::Mutex<Option<crate::model_runtime::ModelId>>,
    capabilities: crate::model_runtime::ModelCapabilities,
    operation_timeout: std::time::Duration,
    activity: crate::model_runtime::activity::RuntimeActivityTracker,
}

impl GenieXRuntimeState {
    fn new(
        resolved: handshake_dexterity::ResolvedProfile,
        binding: handshake_dexterity::HostBinding,
        operations: std::sync::Arc<GenieXOperationOwner>,
        operation_timeout: std::time::Duration,
    ) -> Result<std::sync::Arc<Self>, crate::model_runtime::ModelRuntimeError> {
        resolved.profile().validate().map_err(|_| Self::load_error())?;
        if operation_timeout.is_zero() { return Err(Self::load_error()); }
        Ok(std::sync::Arc::new(Self {
            resolved, binding, operations,
            registration: std::sync::Mutex::new(None),
            capabilities: crate::model_runtime::ModelCapabilities::default(),
            operation_timeout,
            activity: crate::model_runtime::activity::RuntimeActivityTracker::new(),
        }))
    }

    fn load_error() -> crate::model_runtime::ModelRuntimeError {
        genie_x_registration_error()
    }

    fn ensure_model(&self, id: crate::model_runtime::ModelId)
        -> Result<(), crate::model_runtime::ModelRuntimeError> {
        let slot = self.registration.lock().map_err(|_| Self::load_error())?;
        if *slot == Some(id) { Ok(()) } else { Err(Self::load_error()) }
    }

    fn unsupported(capability: &str) -> crate::model_runtime::ModelRuntimeError {
        genie_x_unsupported(capability)
    }
}

struct GenieXRuntime {
    state: std::sync::Arc<GenieXRuntimeState>,
}

#[async_trait::async_trait]
impl crate::model_runtime::ModelRuntime for GenieXRuntime {
    async fn load(&mut self, spec: crate::model_runtime::LoadSpec)
        -> Result<crate::model_runtime::ModelId, crate::model_runtime::ModelRuntimeError> {
        validate_genie_x_registration(&spec, &self.state.resolved.profile().model.content_sha256,
            &self.state.capabilities)?;
        let mut slot = self.state.registration.lock().map_err(|_| genie_x_registration_error())?;
        if slot.is_some() { return Err(genie_x_registration_error()); }
        self.state.operations.resume().map_err(|_| genie_x_registration_error())?;
        let id = crate::model_runtime::ModelId::new_v7();
        *slot = Some(id);
        Ok(id)
    }

    async fn unload(&mut self, id: crate::model_runtime::ModelId)
        -> Result<(), crate::model_runtime::ModelRuntimeError> {
        self.state.ensure_model(id)?;
        self.state.operations.stop_admission();
        self.state.operations.drain(self.state.operation_timeout).await.map_err(|_|
            crate::model_runtime::ModelRuntimeError::UnloadError(format!(
                "GenieX cleanup remains pending{}", self.state.operations.pending.open_starts())))?;
        self.state.activity.quiesce_model(id, std::time::Duration::ZERO).await.map_err(|_|
            crate::model_runtime::ModelRuntimeError::UnloadError("GenieX activity remains pending".into()))?;
        let mut slot = self.state.registration.lock().map_err(|_| genie_x_registration_error())?;
        if *slot != Some(id) { return Err(genie_x_registration_error()); }
        *slot = None;
        Ok(())
    }

    fn generate(&self, req: crate::model_runtime::GenerateRequest) -> crate::model_runtime::TokenStream {
        let result = if req.cancel.is_cancelled() {
            Err(crate::model_runtime::ModelRuntimeError::Cancelled)
        } else {
            Err(genie_x_unsupported("engine_token_id_stream"))
        };
        Box::pin(futures::stream::once(async move { result }))
    }

    async fn score(&self, _id: crate::model_runtime::ModelId, _sequence: Vec<u32>)
        -> Result<crate::model_runtime::Score, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("score"))
    }
    async fn embed(&self, _id: crate::model_runtime::ModelId, _text: &str)
        -> Result<crate::model_runtime::Embedding, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("embedding"))
    }
    async fn quiesce(&self, timeout: std::time::Duration)
        -> Result<(), crate::model_runtime::activity::RuntimeQuiesceError> {
        self.state.operations.stop_admission();
        self.state.operations.drain(timeout).await?;
        let id = *self.state.registration.lock().map_err(|_|
            crate::model_runtime::activity::RuntimeQuiesceError::Unsupported { adapter: "genie_x".into() })?;
        if let Some(id) = id {
            self.state.activity.quiesce_model(id, std::time::Duration::ZERO).await?;
        }
        Ok(())
    }
    async fn quiesce_model(&self, id: crate::model_runtime::ModelId, timeout: std::time::Duration)
        -> Result<(), crate::model_runtime::activity::RuntimeQuiesceError> {
        self.state.ensure_model(id).map_err(|_|
            crate::model_runtime::activity::RuntimeQuiesceError::Unsupported { adapter: "genie_x".into() })?;
        self.state.operations.stop_admission();
        self.state.operations.drain(timeout).await?;
        self.state.activity.quiesce_model(id, std::time::Duration::ZERO).await
    }
    fn resume_model_admission(&self, id: crate::model_runtime::ModelId)
        -> Result<(), crate::model_runtime::activity::RuntimeQuiesceError> {
        self.state.ensure_model(id).map_err(|_|
            crate::model_runtime::activity::RuntimeQuiesceError::Unsupported { adapter: "genie_x".into() })?;
        self.state.operations.resume()?;
        self.state.activity.resume_model(id);
        Ok(())
    }
    fn capabilities(&self, id: crate::model_runtime::ModelId)
        -> Result<&crate::model_runtime::ModelCapabilities, crate::model_runtime::ModelRuntimeError> {
        self.state.ensure_model(id)?;
        Ok(&self.state.capabilities)
    }
    fn kv_cache(&self, _id: crate::model_runtime::ModelId)
        -> Result<crate::model_runtime::KvCacheHandle, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("kv_cache"))
    }
    fn lora_stack(&self, _id: crate::model_runtime::ModelId)
        -> Result<crate::model_runtime::LoraStackHandle, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("lora_stack"))
    }
    fn steering_hooks(&self, _id: crate::model_runtime::ModelId)
        -> Result<crate::model_runtime::SteeringHookHandle, crate::model_runtime::ModelRuntimeError> {
        Err(genie_x_unsupported("steering_hooks"))
    }
    fn cancel(&self, token: crate::model_runtime::CancellationToken) { token.cancel(); }
}

// Exact Go ProfileData from GenieX commit 7b234f6c2f75c64b64bcbfd24eb47e6dec4028dd,
// bindings/go/common.go:16–28. Required fields have no defaults or case aliases.
#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct GenieXTestProfile {
    #[serde(rename = "TTFT")] ttft: i64,
    media_time: i64,
    prompt_time: i64,
    decode_time: i64,
    prompt_tokens: i64,
    generated_tokens: i64,
    prefill_speed: f64,
    decoding_speed: f64,
    draft_n_total: i64,
    draft_n_accepted: i64,
    stop_reason: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct GenieXTestRecord {
    input: String,
    output: String,
    profile: GenieXTestProfile,
    error: serde_json::Value,
}

fn genie_x_error() -> crate::llm::LlmError {
    crate::llm::LlmError::ProviderError("GenieX execution or output contract failed".into())
}

fn parse_genie_x_completion(
    stderr: &[u8],
    expected_input: &str,
    terminal: hsk_studio_worker::OneShotTerminal,
) -> Result<(String, crate::llm::TokenUsage), crate::llm::LlmError> {
    validate_worker_terminal(terminal).map_err(|_| genie_x_error())?;
    let mut record = None;
    // Logs and human hints share stderr. Only complete JSON object lines are candidates.
    for line in stderr.split(|byte| *byte == b'\n') {
        let line = line.trim_ascii();
        if line.first() != Some(&b'{') { continue; }
        let value: serde_json::Value = serde_json::from_slice(line).map_err(|_| genie_x_error())?;
        let Some(object) = value.as_object() else { continue; };
        if !["Input", "Output", "Profile", "Error"].iter().any(|key| object.contains_key(*key)) {
            continue;
        }
        if record.is_some() { return Err(genie_x_error()); }
        // Deserialize the original bytes, so duplicate required fields cannot be normalized away.
        record = Some(serde_json::from_slice::<GenieXTestRecord>(line).map_err(|_| genie_x_error())?);
    }
    let record = record.ok_or_else(genie_x_error)?;
    if record.input != expected_input || !record.error.is_null() { return Err(genie_x_error()); }
    let profile = record.profile;
    // Metadata remains typed and required, without inventing host limits or rewriting its values.
    let _engine_metadata = (profile.ttft, profile.media_time, profile.prompt_time, profile.decode_time,
        profile.prefill_speed, profile.decoding_speed, profile.draft_n_total,
        profile.draft_n_accepted, profile.stop_reason);
    // Preserve engine-reported EOS accounting; callback chunks and text are not token IDs.
    let prompt_tokens = u32::try_from(profile.prompt_tokens).map_err(|_| genie_x_error())?;
    let completion_tokens = u32::try_from(profile.generated_tokens).map_err(|_| genie_x_error())?;
    let total_tokens = prompt_tokens.checked_add(completion_tokens).ok_or_else(genie_x_error)?;
    Ok((record.output, crate::llm::TokenUsage { prompt_tokens, completion_tokens, total_tokens }))
}

struct GenieXLlmClient {
    state: std::sync::Arc<GenieXRuntimeState>,
    model_id: crate::model_runtime::ModelId,
    profile: crate::llm::ModelProfile,
    recorder: std::sync::Arc<dyn crate::flight_recorder::FlightRecorder>,
}

impl GenieXLlmClient {
    fn new(
        state: std::sync::Arc<GenieXRuntimeState>,
        model_id: crate::model_runtime::ModelId,
        recorder: std::sync::Arc<dyn crate::flight_recorder::FlightRecorder>,
    ) -> Result<Self, crate::llm::LlmError> {
        state.ensure_model(model_id).map_err(|_| genie_x_error())?;
        let profile = crate::llm::ModelProfile::new(model_id.to_string(),
            state.resolved.profile().preset.context_limit);
        Ok(Self { state, model_id, profile, recorder })
    }

    async fn execute_completion(&self, req: crate::llm::CompletionRequest,
        cancel: crate::model_runtime::CancellationToken,
        activity_guard: crate::model_runtime::activity::RuntimeActivityGuard,
        invocation_deadline: std::time::Instant)
        -> Result<crate::llm::CompletionResponse, crate::llm::LlmError> {
        self.state.ensure_model(self.model_id).map_err(|_| genie_x_error())?;
        let pinned = self.state.resolved.profile();
        let temperature = match &pinned.preset.sampling {
            handshake_dexterity::Sampling::Qairt { temperature, .. }
                | handshake_dexterity::Sampling::LlamaCpp { temperature, .. } => *temperature as f32,
            // GenieX never runs a profile of a built-in engine.
            handshake_dexterity::Sampling::BuiltInCandle { .. }
                | handshake_dexterity::Sampling::BuiltInLlamaCpp { .. } => return Err(genie_x_error()),
        };
        if req.model_id != self.profile.model_id
            || req.max_tokens.is_some_and(|limit| limit != pinned.preset.max_tokens)
            || !req.temperature.is_finite() || req.temperature != temperature
            || !req.stop_sequences.is_empty() || req.cloud_escalation.is_some() {
            return Err(genie_x_error());
        }
        let started = std::time::Instant::now();
        let deadline = started.checked_add(self.state.operation_timeout)
            .ok_or_else(genie_x_error)?.min(invocation_deadline);
        let plan = self.state.resolved.plan_with_output_contract(self.state.binding.clone(), &req.prompt,
            handshake_dexterity::OutputContract::TestModeJsonV1).map_err(|_| genie_x_error())?;
        let expected_profile = self.state.resolved.fingerprint();
        if plan.resolved().fingerprint() != expected_profile { return Err(genie_x_error()); }
        let plan = std::sync::Arc::new(plan);
        let preflight = self.state.operations.preflight(plan.clone()).await?;
        let raw = self.state.operations.execute(preflight, plan.clone(), req.prompt.clone(),
            cancel, activity_guard, deadline).await?;
        if !std::sync::Arc::ptr_eq(&raw.plan, &plan)
            || raw.plan.output_contract_fingerprint() != plan.output_contract_fingerprint()
            || raw.plan.output_contract() != handshake_dexterity::OutputContract::TestModeJsonV1 {
            return Err(genie_x_error());
        }
        let (text, usage) = parse_genie_x_completion(&raw.stderr, &req.prompt, raw.terminal)?;
        if usage.total_tokens > pinned.preset.context_limit {
            return Err(crate::llm::LlmError::BudgetExceeded(
                usage.total_tokens.saturating_sub(pinned.preset.context_limit)));
        }
        let latency_ms = u64::try_from(started.elapsed().as_millis()).map_err(|_| genie_x_error())?;
        let payload = crate::flight_recorder::LlmInferenceEvent {
            event_type: "llm_inference".into(), trace_id: req.trace_id, model_id: req.model_id.clone(),
            token_usage: crate::flight_recorder::LlmInferenceTokenUsage {
                prompt_tokens: u64::from(usage.prompt_tokens),
                completion_tokens: u64::from(usage.completion_tokens),
                total_tokens: u64::from(usage.total_tokens),
            },
            prompt_hash: None, response_hash: None, latency_ms: Some(latency_ms),
        };
        let event = crate::flight_recorder::FlightRecorderEvent::new(
            crate::flight_recorder::FlightRecorderEventType::LlmInference,
            crate::flight_recorder::FlightRecorderActor::Agent, req.trace_id,
            serde_json::to_value(payload).map_err(|_| genie_x_error())?,
        ).with_model_id(&req.model_id);
        self.recorder.record_event(event).await.map_err(|_| genie_x_error())?;
        Ok(crate::llm::CompletionResponse { text, usage, latency_ms })
    }
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for GenieXLlmClient {
    async fn completion(&self, req: crate::llm::CompletionRequest)
        -> Result<crate::llm::CompletionResponse, crate::llm::LlmError> {
        let deadline = std::time::Instant::now().checked_add(self.state.operation_timeout)
            .ok_or_else(genie_x_error)?;
        let cancel = crate::model_runtime::CancellationToken::new();
        let guard = self.state.activity.try_register(self.model_id,
            crate::model_runtime::activity::RuntimeActivityKind::Generate, Some(cancel.clone()))
            .map_err(|_| genie_x_error())?;
        self.execute_completion(req, cancel, guard, deadline).await
    }

    async fn completion_with_control(&self, req: crate::llm::CompletionRequest,
        control: crate::llm::LlmInvocationControl)
        -> Result<crate::llm::CompletionResponse, crate::llm::LlmError> {
        let (cancel, guard) = control.register_native_generation(&self.state.activity, self.model_id)
            .map_err(|_| genie_x_error())?;
        self.execute_completion(req, cancel, guard, control.deadline().into_std()).await
    }

    fn profile(&self) -> &crate::llm::ModelProfile { &self.profile }
    fn shutdown(&self) { self.state.operations.stop_admission(); }
}

pub trait GenieXHostBindingResolver: Send + Sync {
    fn resource_scope(&self) -> &ExactResourceScopeAttribution;

    fn resolve(
        &self,
        request: &SpawnRequest,
        snapshot: &crate::model_runtime::EngineProfileSnapshotV1,
    ) -> SwarmResult<handshake_dexterity::HostBinding>;

    fn execution_policy(&self) -> GenieXExecutionPolicy;
    fn local_execution_policy_source(&self) -> &crate::kernel::local_execution_authority::LocalExecutionPolicySource;
    fn sandbox_adapter(&self) -> Arc<dyn crate::sandbox::SandboxAdapter>;
    fn sandbox_binds(&self, request: &SpawnRequest, snapshot: &crate::model_runtime::EngineProfileSnapshotV1) -> SwarmResult<Vec<crate::sandbox::BindSpec>>;
}

#[derive(Clone)]
pub struct GenieXExecutionPolicy {
    supervisor: hsk_studio_worker::Supervisor,
    bounds: hsk_studio_worker::OutputBounds,
    operation_timeout: Duration,
}

impl GenieXExecutionPolicy {
    pub fn new(
        supervisor: hsk_studio_worker::Supervisor,
        bounds: hsk_studio_worker::OutputBounds,
        operation_timeout: Duration,
        ) -> SwarmResult<Self> {
        if bounds.chunk_bytes.get() > 65_536 || bounds.stdout_bytes == 0
            || bounds.stderr_bytes == 0 || operation_timeout.is_zero()
        {
            return Err(SwarmError::FactoryFailed("invalid GenieX execution bounds".into()));
        }
        Ok(Self { supervisor, bounds, operation_timeout })
    }
}

#[derive(Clone)]
pub struct GenieXFactoryConfig {
    resolver: Arc<dyn GenieXHostBindingResolver>,
    supervisor: hsk_studio_worker::Supervisor,
    bounds: hsk_studio_worker::OutputBounds,
    operation_timeout: Duration,
    recorder: Arc<dyn crate::flight_recorder::FlightRecorder>,
    pending: Arc<GenieXPendingOperations>,
}

impl GenieXFactoryConfig {
    pub fn new(
        resolver: Arc<dyn GenieXHostBindingResolver>,
        recorder: Arc<dyn crate::flight_recorder::FlightRecorder>,
    ) -> Self {
        let policy = resolver.execution_policy();
        Self { resolver, supervisor: policy.supervisor, bounds: policy.bounds,
            operation_timeout: policy.operation_timeout, recorder,
            pending: Arc::new(GenieXPendingOperations::default()) }
    }

    pub async fn drain_pending_operations(&self) -> SwarmResult<()> {
        self.pending.drain().await
    }

    pub async fn load_configured_model(
        &self,
        binding: handshake_dexterity::HostBinding,
        spec: crate::model_runtime::LoadSpec,
        ledger: LedgerBatcher,
        owner_session: String,
        child_start: ProcessStart,
        admission_bytes: u64,
    ) -> SwarmResult<GenieXConfiguredModel> {
        let operations = GenieXOperationOwner::new(self.supervisor.clone(), ledger,
            owner_session, child_start, self.pending.clone(), self.bounds, admission_bytes, None, None, None);
        let mut runtime = GenieXModelRegistrationRuntime::new(binding, operations,
            self.operation_timeout).map_err(|_| {
                SwarmError::FactoryFailed("GenieX model registration configuration failed".into())
            })?;
        let model_id = runtime.load(spec).await.map_err(|_| {
            SwarmError::FactoryFailed("GenieX model registration failed".into())
        })?;
        let registration = runtime.state.clone();
        Ok(GenieXConfiguredModel { model_id, runtime: Arc::new(runtime), registration, retirement_model_id: model_id })
    }
}

pub struct GenieXConfiguredModel {
    pub model_id: ModelId,
    pub runtime: Arc<dyn ModelRuntime>,
    registration: Arc<GenieXModelRegistrationState>,
    retirement_model_id: ModelId,
}

impl GenieXConfiguredModel {
    /// Retain this owner on failure; registration clears only after successful drainage.
    pub fn retire(&self) -> impl std::future::Future<
        Output = Result<(), crate::model_runtime::ModelRuntimeError>,
    > + Send + '_ {
        self.registration.retire(self.retirement_model_id)
    }
}

#[derive(Clone)]
enum GenieXStartFailure {
    Rejected(String),
    Unconfirmed(String),
}

impl GenieXStartFailure {
    fn from_ledger(error: crate::process_ledger::ProcessLedgerError) -> Self {
        match error {
            crate::process_ledger::ProcessLedgerError::DurabilityRejected { .. } => Self::Rejected(error.to_string()),
            _ => Self::Unconfirmed(error.to_string()),
        }
    }

    fn into_swarm(self) -> SwarmError {
        match self { Self::Rejected(message) | Self::Unconfirmed(message) =>
            SwarmError::LedgerFailed(message) }
    }
}

type GenieXStartAck = std::pin::Pin<Box<dyn std::future::Future<
    Output = Result<(), crate::process_ledger::ProcessLedgerError>,
> + Send>>;

type GenieXCloseFuture = std::pin::Pin<Box<dyn std::future::Future<
    Output = SwarmResult<()>,
> + Send>>;

/// Decides who writes the STOP of a session. Both facts are under one lock, so a creation that was
/// canceled is never handed over.
#[derive(Default)]
struct GenieXSessionOwnership {
    canceled: bool,
    handed_over: bool,
}

struct PendingGenieXCreate {
    request: SpawnRequest,
    runtime: Arc<GenieXRuntimeState>,
    model_id: ModelId,
    lifecycle: Arc<ActiveProcessLifecycle>,
    start_ack: tokio::sync::Mutex<Option<GenieXStartAck>>,
    start_result: Mutex<Option<Result<(), GenieXStartFailure>>>,
    close: tokio::sync::Mutex<Option<GenieXCloseFuture>>,
    unloaded: Arc<std::sync::atomic::AtomicBool>,
    ownership: Arc<Mutex<GenieXSessionOwnership>>,
    closed: std::sync::atomic::AtomicBool,
}

impl PendingGenieXCreate {
    async fn await_start(&self) -> SwarmResult<()> {
        let mut slot = self.start_ack.lock().await;
        if let Some(result) = self.start_result.lock().map_err(|_| {
            SwarmError::FactoryFailed("GenieX START result is poisoned".into())
        })?.as_ref() {
            return result.clone().map_err(GenieXStartFailure::into_swarm);
        }
        let ack = slot.as_mut().ok_or_else(|| {
            SwarmError::LedgerFailed("GenieX START acknowledgement is missing".into())
        })?;
        let result = ack.await.map_err(GenieXStartFailure::from_ledger);
        slot.take();
        *self.start_result.lock().map_err(|_| {
            SwarmError::FactoryFailed("GenieX START result is poisoned".into())
        })? = Some(result.clone());
        result.map_err(GenieXStartFailure::into_swarm)
    }

    fn cancel(&self) {
        genie_x_lock(&self.ownership).canceled = true;
        self.runtime.operations.stop_admission();
    }

    /// From here on the holder of the session writes its STOP, with its own exit code and reason.
    fn hand_over(self: &Arc<Self>) -> SwarmResult<HandedOverGenieXSession> {
        let mut ownership = genie_x_lock(&self.ownership);
        if ownership.canceled {
            return Err(SwarmError::FactoryFailed("GenieX creation was canceled".into()));
        }
        ownership.handed_over = true;
        Ok(HandedOverGenieXSession { pending: Arc::clone(self) })
    }

    /// Ends the session's resources. Its STOP is written here only while nobody holds the session:
    /// the coordinator accepts no STOP but its own, so one from here would keep it pending forever.
    async fn compensate(&self) -> SwarmResult<()> {
        self.cancel();
        if self.closed.load(std::sync::atomic::Ordering::Acquire) { return Ok(()); }
        let start_result = self.await_start().await;
        let start_rejected = matches!(self.start_result.lock().map_err(|_| {
            SwarmError::FactoryFailed("GenieX START result is poisoned".into())
        })?.as_ref(), Some(Err(GenieXStartFailure::Rejected(_))));
        let mut slot = self.close.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::Acquire) { return Ok(()); }
        if slot.is_none() {
            let runtime = self.runtime.clone();
            let model_id = self.model_id;
            let lifecycle = self.lifecycle.clone();
            let unloaded = self.unloaded.clone();
            let ownership = self.ownership.clone();
            let start_accepted = start_result.is_ok();
            *slot = Some(Box::pin(async move {
                if !unloaded.load(std::sync::atomic::Ordering::Acquire) {
                    let mut facade = GenieXRuntime { state: runtime };
                    facade.unload(model_id).await.map_err(|error| {
                        SwarmError::FactoryFailed(format!("GenieX resource cleanup remains pending: {error}"))
                    })?;
                    unloaded.store(true, std::sync::atomic::Ordering::Release);
                }
                if !start_accepted && !start_rejected {
                    return Err(SwarmError::LedgerFailed(
                        "GenieX START durability requires authoritative reconciliation".into()));
                }
                let handed_over = genie_x_lock(&ownership).handed_over;
                if start_accepted && !handed_over {
                    let outcome = lifecycle.stop_with_durable_ack(None, "genie-x-session-closed",
                        PIDLESS_SESSION_START_DURABILITY_TIMEOUT).await
                        .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
                    if !matches!(outcome, crate::process_ledger::StopRecordOutcome::Recorded
                        | crate::process_ledger::StopRecordOutcome::AlreadyStopped)
                    {
                        return Err(SwarmError::LedgerFailed("GenieX STOP durability is unconfirmed".into()));
                    }
                }
                Ok(())
            }));
        }
        let result = slot.as_mut().ok_or_else(|| {
            SwarmError::FactoryFailed("GenieX cleanup future is missing".into())
        })?.await;
        slot.take();
        if result.is_ok() { self.closed.store(true, std::sync::atomic::Ordering::Release); }
        result
    }
}

/// Held by the teardown of a handed-over session. When it is dropped while the session still has
/// its resources, the factory owns the session again and ends it with its next drain. Once the
/// resources are ended, only the holder can write the STOP: a drain forgets the session, and
/// without its holder the START stays open.
struct HandedOverGenieXSession {
    pending: Arc<PendingGenieXCreate>,
}

impl HandedOverGenieXSession {
    fn teardown(&self) -> futures::future::BoxFuture<'static, SwarmResult<()>> {
        let pending = Arc::clone(&self.pending);
        Box::pin(async move { pending.compensate().await })
    }
}

impl Drop for HandedOverGenieXSession {
    fn drop(&mut self) {
        genie_x_lock(&self.pending.ownership).handed_over = false;
    }
}

struct GenieXCreateCancellation {
    pending: Arc<PendingGenieXCreate>,
    armed: bool,
}

impl Drop for GenieXCreateCancellation {
    fn drop(&mut self) {
        if self.armed { self.pending.cancel(); }
    }
}

impl ProductionModelSessionFactory {
    pub fn with_genie_x_worker(mut self, config: GenieXFactoryConfig) -> Self {
        self.genie_x = Some(config);
        self
    }

    async fn create_genie_x(&self, request: &SpawnRequest) -> SwarmResult<LiveSession> {
        self.require_active_model_lane_lifecycle()?;
        if request.runtime_binding != RuntimeBinding::GenieX
            || !matches!(request.provider, None | Some(ProviderKind::Local))
            || request.wants_warm_vm_execution()
            || request.isolation_tier.is_some_and(|tier|
                tier == crate::sandbox::adapter::IsolationTier::Tier3Microvm)
        {
            return Err(SwarmError::FactoryFailed("GenieX execution posture mismatch".into()));
        }
        let snapshot = request.dexterity_launch.as_ref()
            .and_then(|launch| launch.engine_profile.as_ref())
            .ok_or_else(|| SwarmError::FactoryFailed("GenieX requires a pinned Engine Profile".into()))?;
        snapshot.validate().map_err(|_| {
            SwarmError::FactoryFailed("GenieX Engine Profile fingerprint mismatch".into())
        })?;
        if request.model_artifact_sha256.as_deref() != Some(snapshot.profile.model.content_sha256.as_str()) {
            return Err(SwarmError::FactoryFailed("GenieX artifact identity mismatch".into()));
        }
        let config = self.genie_x.as_ref().ok_or_else(|| {
            SwarmError::FactoryFailed("GenieX host binding is not configured".into())
        })?;
        let scope = self.require_cloud_resource_scope().map_err(|_| {
            SwarmError::FactoryFailed("RESOURCE_SCOPE_EXACT_REQUIRED: GenieX dispatch".into())
        })?;
        if config.resolver.resource_scope() != &scope {
            return Err(SwarmError::FactoryFailed("RESOURCE_SCOPE_MISMATCH: GenieX resolver".into()));
        }
        let denied = |message: &str| SwarmError::FactoryFailed(message.to_owned());
        let authority = request.local_execution_authority.as_ref()
            .ok_or_else(|| denied("authenticated WorkProfile invocation authority required"))?;
        if authority.scope() != &scope { return Err(denied("WorkProfile invocation scope mismatch")); }
        let store = self.durable_worktree_vm_store.as_ref()
            .ok_or_else(|| denied("canonical WorkProfile storage required"))?;
        store.access.authorize_exact_request(&scope).map_err(|_| denied("WorkProfile access denied"))?;
        let lease = store.storage.with_record_user_scope(authority.record_user(),
            store.storage.local_execution_authority_snapshot(&authority.request())).await
            .map_err(|_| denied("canonical WorkProfile snapshot rejected"))?;
        let registry_store = crate::storage::surreal::SurrealModelRegistryStore::new(store.storage.clone());
        let current_registry = store.storage.with_record_user_scope(authority.record_user(),
            registry_store.list_engine_profiles(&scope)).await.map_err(|_| denied("current Engine Profile registry unavailable"))?;
        let current = current_registry.profiles.iter().find(|profile| profile.profile_id == snapshot.profile.id)
            .ok_or_else(|| denied("current Engine Profile missing"))?;
        if current.tombstoned || current.head().map_err(|_| denied("current Engine Profile invalid"))? != snapshot {
            return Err(denied("current Engine Profile deleted or stale"));
        }
        let adapter = config.resolver.sandbox_adapter();
        let verified = config.resolver.local_execution_policy_source()
            .resolve_invocation(&scope, lease.snapshot(), snapshot, &adapter.capabilities(), authority.capability_profile_ref(), request)
            .map_err(denied)?;
        let policy = verified.policy().clone();
        let binding = config.resolver.resolve(request, snapshot)?;
        let policy_memory = policy.resource_limits.memory_bytes.ok_or_else(|| denied("explicit policy memory required"))?;
        if !policy.resource_limits.timeout_ms.is_some_and(|timeout| u128::from(timeout) <= config.operation_timeout.as_millis()) {
            return Err(denied("local execution policy exceeds host operation timeout"));
        }
        let sandbox = GenieXSandboxLaunchBinding::new(adapter, crate::sandbox::AttachedProcessSpec {
            executable_path: std::path::PathBuf::new(), args: Vec::new(), env: Default::default(), cwd: None,
            binds: config.resolver.sandbox_binds(request, snapshot)?, network_mode: policy.effective_attached_network_mode,
            trust_class: policy.trust_class, required_capabilities: policy.required_capabilities.clone(),
            requested_isolation_tier: policy.isolation_tier, requested_net_policy: policy.requested_net_policy.clone(),
            resource_limits: policy.resource_limits.clone(), startup_timeout_ms: policy.startup_timeout_ms,
            ephemeral_cleanup_paths: Vec::new(), execution_policy_ref: policy.effective_ref.clone(),
            resolved_execution_policy: Some(policy), swarm_id: request.swarm_id.clone(),
            worktree_id: request.worktree_id.clone(), checkout_lease_id: None,
            checkout_lease_owner_generation: None, checkout_lease_canonical_working_dir: None,
        }).map_err(denied)?;
        sandbox.validate_request(request).map_err(denied)?;

        if binding.content_sha256 != snapshot.profile.model.content_sha256
            || !binding.capabilities.contains(&handshake_dexterity::RuntimeCapability {
                engine: snapshot.profile.engine, device: snapshot.profile.device,
            })
        {
            return Err(SwarmError::FactoryFailed("GenieX configured capability mismatch".into()));
        }
        let resolved = handshake_dexterity::Registry::new(vec![snapshot.profile.clone()])
            .and_then(|registry| registry.resolve(&snapshot.profile.id))
            .map_err(|_| SwarmError::FactoryFailed("GenieX profile resolution failed".into()))?;
        let admission_bytes = request.committed_memory_bytes.ok_or_else(|| {
            SwarmError::FactoryFailed("GenieX requires committed-memory admission".into())
        })?;
        if admission_bytes == 0 || policy_memory > admission_bytes {
            return Err(denied("local execution policy exceeds admitted memory"));
        }
        // execute() starts blocking work synchronously. Release before create effects.
        drop(lease.release());
        store.access.authorize_exact_request(&scope).map_err(|_| denied("WorkProfile access revoked"))?;
        let reservation = self.ledger.try_reserve_lifecycles(1)
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?.pop()
            .ok_or_else(|| SwarmError::LedgerFailed("GenieX session reservation is empty".into()))?;
        let session_id = ProcessOwnershipRecordId::new_v7();
        let mut child_start = genie_x_process_start(request, snapshot, &scope);
        child_start.parent_process_id = Some(session_id.as_uuid());
        let operations = GenieXOperationOwner::new(
            config.supervisor.clone(), self.ledger.clone(), request.instance_id.to_string(),
            child_start, config.pending.clone(), config.bounds, admission_bytes,
            Some(sandbox), Some(verified),
            Some(GenieXLiveAuthority { store: store.clone(), authentication: authority.clone() }),
        );
        let runtime = GenieXRuntimeState::new(resolved, binding, operations, config.operation_timeout)
            .map_err(|_| SwarmError::FactoryFailed("GenieX adapter configuration failed".into()))?;
        let mut facade = GenieXRuntime { state: runtime };
        let model_id = facade.load(crate::model_runtime::LoadSpec {
            artifact_path: request.model_artifact_path.clone().ok_or_else(|| {
                SwarmError::FactoryFailed("GenieX registered artifact path is missing".into())
            })?.into(),
            sha256_expected: snapshot.profile.model.content_sha256.clone(),
            runtime_kind: crate::model_runtime::RuntimeKind::GenieX,
            sampling_defaults: crate::model_runtime::SamplingParams::default(),
            kv_cache_policy: crate::model_runtime::KvCachePolicy::default(),
            declared_capabilities: crate::model_runtime::ModelCapabilities::default(),
            provider: ProviderKind::Local,
            engine_origin: Some(crate::model_runtime::invariant::GENIE_X_LOCAL_ENGINE_ORIGIN.into()),
            external_engine_import: None,
        }).await.map_err(|_| SwarmError::FactoryFailed("GenieX adapter registration failed".into()))?;
        let mut start = genie_x_process_start(request, snapshot, &scope)
            .with_process_uuid(session_id.as_uuid());
        start.metadata_jsonb["lifecycle_kind"] = json!("in_process_genie_x_adapter_session");
        start.metadata_jsonb["execution_model"] = json!("on_demand_one_shot_no_residency_claim");
        start.metadata_jsonb["model_id"] = json!(model_id.to_string());
        self.open_genie_x_session(request, facade, model_id, session_id, start, reservation,
            config.recorder.clone()).await
    }

    /// Records the START of a loaded session and hands the session over once it is durable.
    #[allow(clippy::too_many_arguments)]
    async fn open_genie_x_session(
        &self,
        request: &SpawnRequest,
        facade: GenieXRuntime,
        model_id: ModelId,
        session_id: ProcessOwnershipRecordId,
        start: ProcessStart,
        reservation: ReservedProcessLifecycle,
        recorder: Arc<dyn crate::flight_recorder::FlightRecorder>,
    ) -> SwarmResult<LiveSession> {
        let runtime = facade.state.clone();
        let pending = {
            let mut sessions = self.genie_x_creates.lock().map_err(|_| {
                SwarmError::FactoryFailed("GenieX session owner is poisoned".into())
            })?;
            if sessions.get(&request.instance_id).is_some_and(|session|
                !session.closed.load(std::sync::atomic::Ordering::Acquire))
            {
                return Err(SwarmError::FactoryFailed("GenieX session attempt already exists".into()));
            }
            let (lifecycle, ack) = reservation.begin_with_durable_ack(start)
                .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
            let pending = Arc::new(PendingGenieXCreate {
            request: request.clone(), runtime: runtime.clone(), model_id,
            lifecycle: Arc::new(lifecycle),
            start_ack: tokio::sync::Mutex::new(Some(Box::pin(ack.wait_unbounded()))),
            start_result: Mutex::new(None), close: tokio::sync::Mutex::new(None),
            unloaded: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ownership: Arc::default(),
            closed: std::sync::atomic::AtomicBool::new(false),
            });
            sessions.insert(request.instance_id, pending.clone());
            pending
        };
        let mut cancellation = GenieXCreateCancellation { pending: pending.clone(), armed: true };
        tokio::time::timeout(PIDLESS_SESSION_START_DURABILITY_TIMEOUT, pending.await_start()).await
            .map_err(|_| SwarmError::LedgerFailed("GenieX START acknowledgement remains pending".into()))??;
        let session = pending.hand_over()?;
        let client = Arc::new(GenieXLlmClient::new(runtime, model_id, recorder)
            .map_err(|_| SwarmError::FactoryFailed("GenieX completion client registration failed".into()))?);
        let teardown: SessionTeardown = Arc::new(move || session.teardown());
        let runtime_facade: Arc<dyn ModelRuntime> = Arc::new(facade);
        // The START with the runtime owner that the ledger added, as for a cloud session.
        let start = pending.lifecycle.start().clone();
        let live = LiveSession::new(runtime_facade, model_id, CancellationToken::new(),
            teardown, session_id, self.synthetic_pid(request))
            .with_pidless_reserved_ledger(ProcessEngineKind::GenieX, start, pending.lifecycle.clone())
            .with_llm_client(client);
        cancellation.armed = false;
        Ok(live)
    }

    async fn drain_genie_x_creates(&self) -> SwarmResult<()> {
        let sessions: Vec<_> = self.genie_x_creates.lock().map_err(|_| {
            SwarmError::FactoryFailed("GenieX session owner is poisoned".into())
        })?.values().cloned().collect();
        for session in &sessions { session.cancel(); }
        let cleanup = async {
            let sessions = futures::future::join_all(sessions.iter().map(|session| session.compensate()));
            let children = async {
                match &self.genie_x { Some(config) => config.pending.drain().await, None => Ok(()) }
            };
            let (sessions, children) = tokio::join!(sessions, children);
            children.err().or_else(|| sessions.into_iter().find_map(Result::err))
        };
        let failure = tokio::time::timeout(GENIE_X_DRAIN_LIMIT, cleanup).await.unwrap_or_else(|_| {
            Some(SwarmError::FactoryFailed(format!(
                "GenieX session or child cleanup remains owned after {GENIE_X_DRAIN_LIMIT:?}{}",
                self.genie_x.as_ref().map(|config| config.pending.open_starts()).unwrap_or_default())))
        });
        self.genie_x_creates.lock().map_err(|_| {
            SwarmError::FactoryFailed("GenieX session owner is poisoned".into())
        })?.retain(|_, session| !session.closed.load(std::sync::atomic::Ordering::Acquire));
        match failure { Some(error) => Err(error), None => Ok(()) }
    }
}

fn genie_x_process_start(
    request: &SpawnRequest,
    snapshot: &crate::model_runtime::EngineProfileSnapshotV1,
    scope: &ExactResourceScopeAttribution,
) -> ProcessStart {
    let mut start = ProcessStart::new(ProcessEngineKind::GenieX, request.owner_role.clone(),
        request.owner_wp.clone())
        .with_parent_session_id(request.parent_session_id.clone())
        .with_model_artifact_sha256(snapshot.profile.model.content_sha256.clone())
        .with_metadata_jsonb(json!({
            "instance_id": request.instance_id.to_string(),
            "engine_profile": snapshot,
            "runtime_binding": "genie_x",
            "owner_account_id": scope.owner_account_id.as_uuid(),
            "actor_principal_id": scope.actor_principal_id.as_uuid(),
            "authenticated_session_id": scope.authenticated_session_id.as_uuid(),
            "access_space_id": scope.access_space_id.as_uuid(),
            "workspace_id": scope.workspace_id.as_str(),
            "checkout_lease_id": request.checkout_lease().map(|lease| lease.lease_id),
            "checkout_lease_owner_generation": request.checkout_lease().map(|lease| lease.owner_generation),
        }));
    if let Some(value) = request.role_id.clone() { start = start.with_role_id(value); }
    if let Some(value) = request.wp_id.clone() { start = start.with_wp_id(value); }
    if let Some(value) = request.mt_id.clone() { start = start.with_mt_id(value); }
    start
}
