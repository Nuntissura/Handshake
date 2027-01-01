use std::sync::Arc;

use futures::future::BoxFuture;
#[cfg(feature = "app-runtime")]
use tokio_util::sync::CancellationToken;
#[cfg(feature = "app-runtime")]
use tracing::info;
use tracing::warn;

use crate::process_ledger::LedgerBatcher;

#[cfg(feature = "app-runtime")]
use super::registry::SandboxCheckResult;
use super::{
    AdapterId, CloudHypervisorAdapter, CloudHypervisorConfig, DockerAdapter, DockerConfig,
    GvisorAdapter, GvisorConfig, HandshakeNativeSandboxAdapter, LedgerDecorator, SandboxAdapter,
    SandboxAdapterError, SandboxAdapterRegistry, SandboxSettings, Wsl2PodmanAdapter,
    Wsl2PodmanConfig, CLOUD_HYPERVISOR_ADAPTER_ID, DOCKER_ADAPTER_ID, GVISOR_ADAPTER_ID,
    HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID, WINDOWS_NATIVE_JAIL_ADAPTER_ID, WSL2_PODMAN_ADAPTER_ID,
};

pub const WINDOWS_NATIVE_JAIL_MT045_DECISION_RECORD: &str =
    ".GOV/roles_shared/records/sandbox/WP-KERNEL-004-windows-native-jail-crate-license-audit.json";

pub fn build_default_registry() -> Result<SandboxAdapterRegistry, SandboxAdapterError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| SandboxAdapterError::AdapterUnavailable {
            adapter_id: AdapterId::new(WSL2_PODMAN_ADAPTER_ID),
            reason: format!("sandbox bootstrap runtime unavailable: {error}"),
        })?;
    runtime.block_on(build_default_registry_async())
}

pub async fn build_default_registry_async() -> Result<SandboxAdapterRegistry, SandboxAdapterError> {
    default_registry_from(probe_available_adapters().await)
}

fn default_registry_from(
    adapters: Vec<Arc<dyn SandboxAdapter>>,
) -> Result<SandboxAdapterRegistry, SandboxAdapterError> {
    let settings = SandboxSettings {
        docker_explicit_opt_in: docker_explicit_opt_in_from_env(),
        ..SandboxSettings::default()
    };

    build_registry_from_adapters(
        settings.default_adapter.adapter_id(),
        adapters,
        settings.docker_explicit_opt_in,
    )
}

/// The sandboxes found by one round of probes. Opening a workspace probes once, in the background
/// ([`SandboxCheck`]), and both of its registries are built from this value.
///
/// The registries share the adapters. Recovery only calls `cleanup_after_restart`, which works from
/// the stored process row and records nothing in the adapter. An adapter that is no longer available
/// when it is used refuses there, as it does later in the life of a registry.
#[cfg(feature = "app-runtime")]
pub(crate) struct ProbedSandboxes(Vec<Arc<dyn SandboxAdapter>>);

#[cfg(feature = "app-runtime")]
impl ProbedSandboxes {
    #[cfg(feature = "app-runtime")]
    pub(crate) async fn probe() -> Self {
        Self(probe_available_adapters().await)
    }

    /// The adapter lookup used only by restart recovery.
    ///
    /// Recovery resolves the adapter recorded on each durable process row. It does
    /// not select an execution default, so a host whose only available adapter is
    /// explicit-only must still be able to recover its matching prior processes.
    /// Normal execution uses [`ProbedSandboxes::into_process_registry`] and its
    /// default-selection restrictions.
    pub(crate) fn startup_recovery_registry(&self) -> SandboxAdapterRegistry {
        build_startup_recovery_registry_from_adapters(
            self.0.clone(),
            docker_explicit_opt_in_from_env(),
        )
    }

    /// What `production_process_sandbox_registry_async` builds, without probing again.
    ///
    /// Takes the probed set, so that afterwards only the registry keeps the adapters alive.
    pub(crate) fn into_process_registry(
        self,
    ) -> Result<SandboxAdapterRegistry, SandboxAdapterError> {
        let mut registry = default_registry_from(self.0)?;
        registry.register(Arc::new(super::palmistry_watcher::PalmistryWatcherAdapter));
        Ok(registry)
    }
}

/// The one round of probes of an opening. It runs in the background, so that a sandbox that is slow
/// or absent does not hold up the opening. Dropping this value stops it too, without the wait.
#[cfg(feature = "app-runtime")]
pub(crate) struct SandboxCheck {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "app-runtime")]
impl SandboxCheck {
    /// Starts the round. Gives the lookup of restart recovery and the registry of new processes. Both
    /// know the adapters that need no probe at once, and the others when the round ends.
    #[cfg(feature = "app-runtime")]
    pub(crate) fn start() -> (Self, SandboxAdapterRegistry, SandboxAdapterRegistry) {
        Self::start_with(SandboxProbes::of_this_host())
    }

    fn start_with(probes: SandboxProbes) -> (Self, SandboxAdapterRegistry, SandboxAdapterRegistry) {
        let without_probe = || {
            build_startup_recovery_registry_from_adapters(
                vec![Arc::new(HandshakeNativeSandboxAdapter::new())],
                docker_explicit_opt_in_from_env(),
            )
        };
        let for_recovery = Arc::new(SandboxCheckResult::default());
        let for_processes = Arc::new(SandboxCheckResult::default());
        let recovery = without_probe().completed_by(Arc::clone(&for_recovery));
        let mut processes = without_probe();
        processes.register(Arc::new(super::palmistry_watcher::PalmistryWatcherAdapter));
        let processes = processes.completed_by(Arc::clone(&for_processes));

        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            // Whoever waits goes on after every end of this task, also after a panic.
            let _ended = EndOfCheck([Arc::clone(&for_recovery), Arc::clone(&for_processes)]);
            let started = std::time::Instant::now();
            // Giving up the probes ends the programs that they started.
            let adapters = tokio::select! {
                _ = stopped.cancelled() => {
                    info!("sandbox check stopped before its end");
                    return;
                }
                adapters = probes.run() => adapters,
            };
            let sandboxes = ProbedSandboxes(adapters);
            for_recovery.publish(sandboxes.startup_recovery_registry());
            match sandboxes.into_process_registry() {
                Ok(registry) => {
                    let found = registry
                        .list()
                        .into_iter()
                        .map(|found| found.adapter_id.to_string())
                        .collect::<Vec<_>>();
                    info!(
                        adapters = ?found,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "sandbox check finished"
                    );
                    for_processes.publish(registry);
                }
                Err(error) => {
                    tracing::error!(%error, "no sandbox registry; sandboxed requests stay refused")
                }
            }
        });
        (Self { stop, task }, recovery, processes)
    }

    /// Ends the round, if it still runs, and the programs that its probes started.
    pub(crate) async fn stop(mut self) {
        self.stop.cancel();
        let _ = (&mut self.task).await;
    }

}

#[cfg(feature = "app-runtime")]
impl Drop for SandboxCheck {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Tells both registries of a [`SandboxCheck`] that its task ended.
#[cfg(feature = "app-runtime")]
struct EndOfCheck([Arc<SandboxCheckResult>; 2]);

#[cfg(feature = "app-runtime")]
impl Drop for EndOfCheck {
    fn drop(&mut self) {
        for result in &self.0 {
            result.end();
        }
    }
}

/// Probes the sandboxes and builds only the lookup of restart recovery. Opening a workspace uses
/// [`SandboxCheck`] instead, so that it probes once for both registries.
pub async fn build_startup_recovery_registry_async() -> SandboxAdapterRegistry {
    build_startup_recovery_registry_from_adapters(
        probe_available_adapters().await,
        docker_explicit_opt_in_from_env(),
    )
}

pub fn build_startup_recovery_registry_from_adapters(
    adapters: Vec<Arc<dyn SandboxAdapter>>,
    docker_explicit_opt_in: bool,
) -> SandboxAdapterRegistry {
    // The registry type requires a default ID, but restart recovery never uses
    // it: RegistryStartupProcessCleanup performs exact durable adapter lookup.
    // Keep the ordinary configured default identity as an inert sentinel so no
    // explicit-only adapter is accidentally promoted to an execution default.
    let mut registry = SandboxAdapterRegistry::new(AdapterId::new(WSL2_PODMAN_ADAPTER_ID));
    registry.set_docker_explicit_opt_in(docker_explicit_opt_in);
    for adapter in adapters {
        registry.register(adapter);
    }
    registry
}

/// Every sandbox that is available, each probed once, or twice when its first probe was late.
async fn probe_available_adapters() -> Vec<Arc<dyn SandboxAdapter>> {
    SandboxProbes::of_this_host().run().await
}

type ProbeResult = Result<Arc<dyn SandboxAdapter>, SandboxAdapterError>;

/// Starts one availability probe. A late probe is started a second time.
type SandboxProbe = Box<dyn Fn() -> BoxFuture<'static, ProbeResult> + Send + Sync>;

/// The availability probes. None of them starts before [`SandboxProbes::run`].
struct SandboxProbes {
    podman: SandboxProbe,
    windows_native_jail: SandboxProbe,
    docker: SandboxProbe,
    gvisor: SandboxProbe,
    cloud_hypervisor: SandboxProbe,
}

impl SandboxProbes {
    fn of_this_host() -> Self {
        Self {
            podman: Box::new(|| {
                Box::pin(async {
                    let adapter = Wsl2PodmanAdapter::try_new(Wsl2PodmanConfig::default()).await?;
                    Ok(Arc::new(adapter) as Arc<dyn SandboxAdapter>)
                })
            }),
            // This probe blocks its thread while it waits for the file rights lock. On a thread of
            // its own it does not hold up the others.
            windows_native_jail: Box::new(|| {
                Box::pin(async {
                    let runtime = tokio::runtime::Handle::current();
                    let adapter = tokio::task::spawn_blocking(move || {
                        runtime.block_on(super::WindowsNativeJailAdapter::try_new())
                    })
                    .await
                    .map_err(|error| {
                        SandboxAdapterError::AdapterUnavailable {
                            adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
                            reason: format!("the probe ended without a result: {error}"),
                        }
                    })??;
                    Ok(Arc::new(adapter) as Arc<dyn SandboxAdapter>)
                })
            }),
            docker: Box::new(|| {
                Box::pin(async {
                    let adapter = DockerAdapter::try_new(DockerConfig::default()).await?;
                    Ok(Arc::new(adapter) as Arc<dyn SandboxAdapter>)
                })
            }),
            // Tier-2 syscall-isolation (gVisor / runsc) sandbox. Available only on WSL2
            // hosts where runsc can actually start a sandbox; try_new performs a real
            // availability probe (binary present + a live smoke sandbox) and returns
            // AdapterUnavailable elsewhere. It is never the implicit default adapter;
            // selection reaches it only via a Tier-2 isolation requirement.
            gvisor: Box::new(|| {
                Box::pin(async {
                    let adapter = GvisorAdapter::try_new(GvisorConfig::default()).await?;
                    Ok(Arc::new(adapter) as Arc<dyn SandboxAdapter>)
                })
            }),
            // Tier-3 hardware-virtualized microVM. Available only on WSL2 + KVM hosts;
            // try_new performs a real availability probe and returns AdapterUnavailable
            // elsewhere. It is never the default adapter; selection reaches it only via
            // a Tier-3 isolation requirement.
            cloud_hypervisor: Box::new(|| {
                Box::pin(async {
                    let adapter =
                        CloudHypervisorAdapter::try_new(CloudHypervisorConfig::default()).await?;
                    Ok(Arc::new(adapter) as Arc<dyn SandboxAdapter>)
                })
            }),
        }
    }

    /// Runs the probes and returns the available adapters in one fixed order, whichever probe
    /// answers first: the default falls back to the first one that is allowed.
    ///
    /// The three probes inside WSL run one after another. The first can have to start WSL. Side by
    /// side, the shorter time limit of the gVisor probe would also have to cover that start, and an
    /// installed gVisor could be reported as unavailable.
    async fn run(self) -> Vec<Arc<dyn SandboxAdapter>> {
        let Self {
            podman,
            windows_native_jail,
            docker,
            gvisor,
            cloud_hypervisor,
        } = self;
        let in_wsl = async {
            let podman = probed(WSL2_PODMAN_ADAPTER_ID, &podman).await;
            let gvisor = probed(GVISOR_ADAPTER_ID, &gvisor).await;
            let cloud_hypervisor = probed(CLOUD_HYPERVISOR_ADAPTER_ID, &cloud_hypervisor).await;
            (podman, gvisor, cloud_hypervisor)
        };
        let windows_native_jail =
            async { probed(WINDOWS_NATIVE_JAIL_ADAPTER_ID, &windows_native_jail).await };
        let docker = async { probed(DOCKER_ADAPTER_ID, &docker).await };
        let ((podman, gvisor, cloud_hypervisor), windows_native_jail, docker) =
            tokio::join!(in_wsl, windows_native_jail, docker);

        // Attached Official-CLI execution is a distinct capability from the
        // detached Windows-native jail. Register the Handshake-owned attached
        // adapter in the process-wide registry; request routing still selects it
        // explicitly and never changes the configured default adapter.
        let attached: Arc<dyn SandboxAdapter> = Arc::new(HandshakeNativeSandboxAdapter::new());
        [
            Some(attached),
            podman,
            windows_native_jail,
            docker,
            gvisor,
            cloud_hypervisor,
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// The adapter of a probe that succeeded. Every other result is logged and counts as unavailable.
/// Only a probe that ran into its time limit is made once more, with the same limit.
async fn probed(adapter_id: &'static str, probe: &SandboxProbe) -> Option<Arc<dyn SandboxAdapter>> {
    let mut result = probe().await;
    let late = result.as_ref().err().filter(|error| ran_out_of_time(error));
    if let Some(error) = late {
        warn!(adapter_id, error = %error, "sandbox probe ran out of time; probing once more");
        result = probe().await;
    }
    let error = match result {
        Ok(adapter) => return Some(adapter),
        Err(error) => error,
    };
    if adapter_id == WINDOWS_NATIVE_JAIL_ADAPTER_ID {
        warn!(
            adapter_id,
            decision_record = WINDOWS_NATIVE_JAIL_MT045_DECISION_RECORD,
            error = %error,
            "skipping unavailable sandbox adapter during bootstrap"
        );
    } else {
        warn!(
            adapter_id,
            error = %error,
            "skipping unavailable sandbox adapter during bootstrap"
        );
    }
    None
}

/// The adapters report a passed time limit only in the text of their error: `timed out after` for a
/// command, `mutex exceeded` for the locks of the Windows jail.
fn ran_out_of_time(error: &SandboxAdapterError) -> bool {
    let error = error.to_string();
    error.contains("timed out after ") || error.contains("mutex exceeded ")
}

pub fn build_registry_from_adapters(
    preferred_default_adapter_id: AdapterId,
    adapters: Vec<Arc<dyn SandboxAdapter>>,
    docker_explicit_opt_in: bool,
) -> Result<SandboxAdapterRegistry, SandboxAdapterError> {
    build_registry_from_adapters_with_ledger(
        preferred_default_adapter_id,
        adapters,
        docker_explicit_opt_in,
        None,
    )
}

pub fn build_registry_from_adapters_with_ledger(
    preferred_default_adapter_id: AdapterId,
    adapters: Vec<Arc<dyn SandboxAdapter>>,
    docker_explicit_opt_in: bool,
    ledger_batcher: Option<LedgerBatcher>,
) -> Result<SandboxAdapterRegistry, SandboxAdapterError> {
    if let Some(reason) = disallowed_default_adapter_reason(&preferred_default_adapter_id) {
        return Err(SandboxAdapterError::AdapterUnavailable {
            adapter_id: preferred_default_adapter_id,
            reason,
        });
    }

    let available_adapter_ids = adapters
        .iter()
        .map(|adapter| adapter.capabilities().adapter_id)
        .collect::<Vec<_>>();

    let default_adapter_id = if available_adapter_ids
        .iter()
        .any(|adapter_id| adapter_id == &preferred_default_adapter_id)
    {
        preferred_default_adapter_id
    } else if available_adapter_ids.is_empty() {
        warn!(
            adapter_id = %preferred_default_adapter_id,
            "no sandbox adapters available during bootstrap; app startup continues and sandbox jobs fail closed when selected"
        );
        preferred_default_adapter_id
    } else {
        let fallback = available_adapter_ids
            .iter()
            .find(|adapter_id| implicit_default_fallback_allowed(adapter_id))
            .cloned();
        match fallback {
            Some(fallback) => {
                warn!(
                    adapter_id = %fallback,
                    "preferred sandbox adapter unavailable; using first available fallback as registry default"
                );
                fallback
            }
            None => {
                warn!(
                    adapter_id = %preferred_default_adapter_id,
                    "only explicit-selection sandbox adapters are available; preserving the unavailable preferred default so implicit jobs fail closed"
                );
                preferred_default_adapter_id
            }
        }
    };

    let mut registry = SandboxAdapterRegistry::new(default_adapter_id);
    registry.set_docker_explicit_opt_in(docker_explicit_opt_in);
    for adapter in adapters {
        let adapter: Arc<dyn SandboxAdapter> = match &ledger_batcher {
            Some(ledger_batcher) => Arc::new(LedgerDecorator::new(adapter, ledger_batcher.clone())),
            None => adapter,
        };
        registry.register(adapter);
    }
    Ok(registry)
}

fn implicit_default_fallback_allowed(adapter_id: &AdapterId) -> bool {
    // cloud_hypervisor (Tier-3 microVM) and gvisor (Tier-2 syscall isolation)
    // are reached only via an explicit isolation-tier requirement; neither must
    // ever be silently chosen as the everyday implicit default, alongside docker
    // (compat-only) and the Win32-native jail (requires explicit selection).
    !matches!(
        adapter_id.as_str(),
        DOCKER_ADAPTER_ID
            | HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID
            | WINDOWS_NATIVE_JAIL_ADAPTER_ID
            | CLOUD_HYPERVISOR_ADAPTER_ID
            | GVISOR_ADAPTER_ID
    )
}

fn disallowed_default_adapter_reason(adapter_id: &AdapterId) -> Option<String> {
    match adapter_id.as_str() {
        DOCKER_ADAPTER_ID => Some(
            "docker cannot be the default sandbox adapter; select docker only through an explicit override plus opt-in"
                .to_string(),
        ),
        WINDOWS_NATIVE_JAIL_ADAPTER_ID => Some(format!(
            "{WINDOWS_NATIVE_JAIL_ADAPTER_ID} cannot be the default sandbox adapter; select it only through a Win32-native requirement or explicit work-profile override after MT-045 approval"
        )),
        _ => None,
    }
}

fn docker_explicit_opt_in_from_env() -> bool {
    std::env::var("HANDSHAKE_SANDBOX_DOCKER_EXPLICIT_OPT_IN")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            )
        })
        .unwrap_or(false)
}
