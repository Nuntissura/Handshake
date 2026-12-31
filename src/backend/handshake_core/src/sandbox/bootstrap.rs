use std::sync::Arc;

use futures::future::BoxFuture;
#[cfg(any(test, feature = "app-runtime"))]
use tokio_util::sync::CancellationToken;
#[cfg(any(test, feature = "app-runtime"))]
use tracing::info;
use tracing::warn;

use crate::process_ledger::LedgerBatcher;

#[cfg(any(test, feature = "app-runtime"))]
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
#[cfg(any(test, feature = "app-runtime"))]
pub(crate) struct ProbedSandboxes(Vec<Arc<dyn SandboxAdapter>>);

#[cfg(any(test, feature = "app-runtime"))]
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
#[cfg(any(test, feature = "app-runtime"))]
pub(crate) struct SandboxCheck {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(any(test, feature = "app-runtime"))]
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

    /// A round in which only podman is available, after `answer` is notified. It starts no program.
    #[cfg(test)]
    pub(crate) fn waiting_for(
        answer: Arc<tokio::sync::Notify>,
    ) -> (Self, SandboxAdapterRegistry, SandboxAdapterRegistry) {
        let absent = |adapter_id: &'static str| -> SandboxProbe {
            Box::new(move || {
                Box::pin(async move {
                    Err(SandboxAdapterError::AdapterUnavailable {
                        adapter_id: AdapterId::new(adapter_id),
                        reason: "not on this host".to_owned(),
                    })
                })
            })
        };
        Self::start_with(SandboxProbes {
            podman: Box::new(move || {
                let answer = Arc::clone(&answer);
                Box::pin(async move {
                    answer.notified().await;
                    Ok(Arc::new(Wsl2PodmanAdapter::with_config_and_gpu_for_tests(
                        Wsl2PodmanConfig::default(),
                        super::GpuPassthrough::None,
                    )) as Arc<dyn SandboxAdapter>)
                })
            }),
            windows_native_jail: absent(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
            docker: absent(DOCKER_ADAPTER_ID),
            gvisor: absent(GVISOR_ADAPTER_ID),
            cloud_hypervisor: absent(CLOUD_HYPERVISOR_ADAPTER_ID),
        })
    }
}

#[cfg(any(test, feature = "app-runtime"))]
impl Drop for SandboxCheck {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Tells both registries of a [`SandboxCheck`] that its task ended.
#[cfg(any(test, feature = "app-runtime"))]
struct EndOfCheck([Arc<SandboxCheckResult>; 2]);

#[cfg(any(test, feature = "app-runtime"))]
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::GpuPassthrough;
    use std::sync::Mutex;

    #[test]
    fn empty_adapter_registry_bootstraps_without_outside_app_dependency() {
        let registry =
            build_registry_from_adapters(AdapterId::new(WSL2_PODMAN_ADAPTER_ID), Vec::new(), false)
                .expect("empty registry should not block app startup");

        assert!(registry.list().is_empty());
        assert_eq!(
            registry.default_adapter_id().as_str(),
            WSL2_PODMAN_ADAPTER_ID
        );
        assert!(registry.get(registry.default_adapter_id()).is_none());
    }

    #[test]
    fn attached_native_adapter_is_registered_but_never_becomes_implicit_default() {
        let registry = build_registry_from_adapters(
            AdapterId::new(WSL2_PODMAN_ADAPTER_ID),
            vec![Arc::new(HandshakeNativeSandboxAdapter::new())],
            false,
        )
        .expect("explicit-selection attached adapter should not block bootstrap");

        assert!(registry
            .get(&AdapterId::new(HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID))
            .is_some());
        assert_eq!(
            registry.default_adapter_id().as_str(),
            WSL2_PODMAN_ADAPTER_ID
        );
    }

    fn not_available(adapter_id: &str, reason: &str) -> SandboxAdapterError {
        SandboxAdapterError::AdapterUnavailable {
            adapter_id: AdapterId::new(adapter_id),
            reason: reason.to_owned(),
        }
    }

    /// A probe that writes down that it was asked and then fails with `reason`.
    fn asked_probe(
        adapter_id: &'static str,
        asked: &Arc<Mutex<Vec<&'static str>>>,
        reason: &'static str,
    ) -> SandboxProbe {
        let asked = Arc::clone(asked);
        Box::new(move || {
            asked.lock().expect("asked").push(adapter_id);
            Box::pin(async move { Err(not_available(adapter_id, reason)) })
        })
    }

    /// Podman is late once and then waits for Docker, gVisor is late twice, the others are absent.
    #[tokio::test]
    async fn sandboxes_are_probed_side_by_side_once_more_when_late_and_listed_in_a_fixed_order() {
        let asked: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let docker_answered = Arc::new(tokio::sync::Notify::new());
        let probes = SandboxProbes {
            podman: {
                let asked = Arc::clone(&asked);
                let docker_answered = Arc::clone(&docker_answered);
                Box::new(move || {
                    let mut asked = asked.lock().expect("asked");
                    let late = !asked.contains(&WSL2_PODMAN_ADAPTER_ID);
                    asked.push(WSL2_PODMAN_ADAPTER_ID);
                    let docker_answered = Arc::clone(&docker_answered);
                    Box::pin(async move {
                        if late {
                            let reason = "command timed out after 30000ms";
                            return Err(not_available(WSL2_PODMAN_ADAPTER_ID, reason));
                        }
                        docker_answered.notified().await;
                        Ok(Arc::new(Wsl2PodmanAdapter::with_config_and_gpu_for_tests(
                            Wsl2PodmanConfig::default(),
                            GpuPassthrough::None,
                        )) as Arc<dyn SandboxAdapter>)
                    })
                })
            },
            windows_native_jail: asked_probe(
                WINDOWS_NATIVE_JAIL_ADAPTER_ID,
                &asked,
                "not on this host",
            ),
            docker: Box::new(move || {
                docker_answered.notify_one();
                Box::pin(async {
                    Ok(Arc::new(DockerAdapter::with_config_and_gpu_for_tests(
                        DockerConfig::default(),
                        GpuPassthrough::None,
                    )) as Arc<dyn SandboxAdapter>)
                })
            }),
            gvisor: asked_probe(
                GVISOR_ADAPTER_ID,
                &asked,
                "wsl runsc binary probe failed: gvisor sandbox exec timed out after 20000ms",
            ),
            cloud_hypervisor: asked_probe(CLOUD_HYPERVISOR_ADAPTER_ID, &asked, "not on this host"),
        };
        let adapters = tokio::time::timeout(std::time::Duration::from_secs(10), probes.run())
            .await
            .expect("the docker probe does not wait for the podman probe");
        let found: Vec<AdapterId> = adapters
            .iter()
            .map(|adapter| adapter.capabilities().adapter_id)
            .collect();
        assert_eq!(
            found,
            [
                HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID,
                WSL2_PODMAN_ADAPTER_ID,
                DOCKER_ADAPTER_ID
            ]
            .map(AdapterId::new)
        );

        let mut asked = asked.lock().expect("asked").clone();
        let jail_asked = asked.len();
        asked.retain(|adapter_id| *adapter_id != WINDOWS_NATIVE_JAIL_ADAPTER_ID);
        assert_eq!(jail_asked - asked.len(), 1, "an absent jail is asked once");
        assert_eq!(
            asked,
            [
                WSL2_PODMAN_ADAPTER_ID,
                WSL2_PODMAN_ADAPTER_ID,
                GVISOR_ADAPTER_ID,
                GVISOR_ADAPTER_ID,
                CLOUD_HYPERVISOR_ADAPTER_ID
            ]
        );
    }

    /// Red when a request with a sandbox runs on what is known before the end of the check, or when the
    /// result of the check reaches a registry that was given out before not at all.
    #[tokio::test]
    async fn a_sandboxed_request_is_refused_until_the_check_of_the_sandboxes_ends() {
        use crate::sandbox::{
            select, ImageRef, NetPolicy, ProcessSpec, ResourceLimits, SandboxSelectionFailure,
            TrustClass,
        };
        let answer = Arc::new(tokio::sync::Notify::new());
        let (_check, recovery, processes) = SandboxCheck::waiting_for(Arc::clone(&answer));
        let podman = AdapterId::new(WSL2_PODMAN_ADAPTER_ID);
        let native = AdapterId::new(HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID);
        let spec = |trust_class| ProcessSpec {
            id: AdapterId::new("check"),
            image_or_root: ImageRef::new("check"),
            cmd: Vec::new(),
            env: Default::default(),
            cwd: None,
            binds: Vec::new(),
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: None,
            required_capabilities: Default::default(),
            trust_class,
            metadata: Default::default(),
        };

        for (trust_class, by_name) in [
            (TrustClass::Trusted, None),
            (TrustClass::UntrustedAgent, None),
            (TrustClass::Trusted, Some(&podman)),
        ] {
            let refused = select(&processes, &spec(trust_class), by_name).err();
            assert_eq!(refused, Some(SandboxSelectionFailure::SandboxesStillBeingChecked));
        }
        // The adapter without a probe serves whoever asks for it by name, as before.
        assert!(select(&processes, &spec(TrustClass::Trusted), Some(&native)).is_ok());

        answer.notify_one();
        let found = recovery.get_after_check(&podman).await.expect("podman for recovery");
        processes.check_ended().await;
        assert!(Arc::ptr_eq(&found, &processes.get(&podman).expect("podman for processes")));
        let chosen = select(&processes, &spec(TrustClass::Trusted), None).expect("the default");
        assert_eq!(chosen.capabilities().adapter_id, podman);
    }

    /// The program of the probe holds a file open that nobody else can open while it runs.
    #[cfg(windows)]
    #[tokio::test]
    async fn stopping_the_check_ends_the_program_of_a_running_probe_and_every_wait_for_it() {
        let directory = tempfile::tempdir().expect("test directory");
        let held = directory.path().join("held");
        let script = format!(
            "$file = [IO.File]::Open('{}', 'Create', 'Write', 'None'); Start-Sleep 120",
            held.display()
        );
        let asked = Arc::default();
        let absent = |adapter_id| asked_probe(adapter_id, &asked, "not on this host");
        let (check, _, processes) = SandboxCheck::start_with(SandboxProbes {
            podman: Box::new(move || {
                let args = ["-NoProfile", "-NonInteractive", "-Command", script.as_str()].map(str::to_owned);
                Box::pin(async move {
                    let powershell = std::path::Path::new("powershell.exe");
                    crate::sandbox::wsl2_podman::run_host_command(powershell, &args, None, Some(120_000)).await?;
                    Err(not_available(WSL2_PODMAN_ADAPTER_ID, "the program ended by itself"))
                })
            }),
            windows_native_jail: absent(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
            docker: absent(DOCKER_ADAPTER_ID),
            gvisor: absent(GVISOR_ADAPTER_ID),
            cloud_hypervisor: absent(CLOUD_HYPERVISOR_ADAPTER_ID),
        });
        let within = |what: &'static str, reached: &dyn Fn() -> bool| {
            let started = std::time::Instant::now();
            while !reached() {
                assert!(started.elapsed().as_secs() < 30, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        tokio::task::yield_now().await;
        within("the program holds the file", &|| {
            held.exists() && std::fs::File::open(&held).is_err()
        });

        let podman = AdapterId::new(WSL2_PODMAN_ADAPTER_ID);
        let stopped = async { tokio::join!(check.stop(), processes.get_after_check(&podman)).1 };
        let found = tokio::time::timeout(std::time::Duration::from_secs(10), stopped)
            .await
            .expect("the stop does not wait for the probe");
        assert!(found.is_none());
        within("the program ended", &|| std::fs::File::open(&held).is_ok());
    }

    #[test]
    fn both_registries_of_an_opening_use_the_adapters_of_one_probe() {
        let sandboxes = ProbedSandboxes(vec![Arc::new(
            Wsl2PodmanAdapter::with_config_and_gpu_for_tests(
                Wsl2PodmanConfig::default(),
                GpuPassthrough::None,
            ),
        )]);
        let recovery = sandboxes.startup_recovery_registry();
        let process = sandboxes.into_process_registry().expect("process registry");

        let podman = AdapterId::new(WSL2_PODMAN_ADAPTER_ID);
        assert!(Arc::ptr_eq(
            &recovery.get(&podman).expect("podman for recovery"),
            &process.get(&podman).expect("podman for new processes"),
        ));
        let docker = AdapterId::new(DOCKER_ADAPTER_ID);
        assert!(recovery.get(&docker).is_none() && process.get(&docker).is_none());
        let watcher =
            AdapterId::new(crate::sandbox::palmistry_watcher::PALMISTRY_WATCHER_ADAPTER_ID);
        assert!(process.get(&watcher).is_some());
    }
}
