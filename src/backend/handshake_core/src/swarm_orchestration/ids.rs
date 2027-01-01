//! Identity, spawn-request, and budget value types for the swarm coordinator.
//!
//! These are pure data: no async, no locks. They are the inputs the operator
//! / upstream scheduler hands to [`super::coordinator::SwarmCoordinator`].

use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};

use crate::model_runtime::ModelId;
use crate::model_runtime::ProviderKind;
use crate::model_runtime::{registry::RuntimeBinding, WarmVmSnapshotManifest};

use super::model_lane::DexterityLaunchContract;

/// Specific BYOK provider under the coarse `ProviderKind::ByokCloud` lane.
/// Kept optional on [`SpawnRequest`] for backward compatibility: old callers
/// that only say "byok_cloud" keep the existing production fallback order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByokCloudProvider {
    Anthropic,
    #[serde(rename = "openai", alias = "open_ai")]
    OpenAi,
}

/// Optional execution mode for a local model spawn.
///
/// This stays separate from [`RuntimeBinding`] so the model engine remains
/// `LlamaCpp`/`Candle` while the execution substrate can be selected explicitly.
/// The warm VM mode is opt-in only; cold Tier-3 sandbox routing remains the
/// default for `Local + LlamaCpp + Tier3Microvm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalExecutionMode {
    Cold,
    WarmVm,
}

/// Identifies one *instance* of a model in the swarm. The same `ModelId` may
/// run as multiple concurrent instances (e.g. two llama.cpp workers of the
/// same artifact for throughput), so the coordinator keys its registry on
/// `(model_id, instance)` rather than `ModelId` alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelInstanceId {
    pub model_id: ModelId,
    pub instance: u32,
}

impl ModelInstanceId {
    pub fn new(model_id: ModelId, instance: u32) -> Self {
        Self { model_id, instance }
    }
}

impl fmt::Display for ModelInstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.model_id, self.instance)
    }
}

/// Fenced coordinator-owned checkout lease attached before factory creation.
/// The token is attribution data; the corresponding OS lock remains owned by
/// the coordinator until terminal teardown and durable STOP complete.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutLeaseRef {
    pub lease_id: uuid::Uuid,
    pub owner_generation: u64,
    pub owner_instance_id: ModelInstanceId,
    pub worktree_id: Option<String>,
    pub canonical_working_dir: Option<String>,
}

/// Exact routing-stage incarnation that owns a spawned runtime. Stable model
/// instance IDs are intentionally reusable across routing retries, so they are
/// not sufficient authority for cancellation or completion on their own.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RoutingAttemptIdentity {
    pub execution_id: String,
    pub stage_id: String,
    pub attempt: u32,
}

/// A request to spawn a single model session into the swarm. The factory turns
/// this into a live session; the coordinator enforces the bounds before the
/// factory is ever called.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpawnRequest {
    #[serde(skip)]
    pub(crate) local_execution_authority: Option<LocalExecutionInvocationAuthority>,
    pub instance_id: ModelInstanceId,
    pub runtime_binding: RuntimeBinding,
    /// Provider lane the production factory dispatches on. `None` means a local
    /// runtime selected by `runtime_binding` (candle / llama.cpp). `Some(Local)`
    /// is equivalent. `Some(ByokCloud | OfficialCli)` routes to the cloud
    /// adapters; `runtime_binding` is then ignored for runtime selection (cloud
    /// has no local engine). Kept optional so existing local-only callers and
    /// the `new` constructor stay source-compatible.
    pub provider: Option<ProviderKind>,
    /// Cloud-lane model name (e.g. `claude-sonnet-4`, `gpt-4o`) the factory
    /// passes to the cloud adapter's allowlisted `load`. Required for cloud
    /// providers; ignored for local.
    pub cloud_model_name: Option<String>,
    /// Exact official CLI provider selected under `ProviderKind::OfficialCli`
    /// (`claude_code` | `codex`). Without this, legacy callers fall back to the
    /// single configured CLI bridge, but operator-chat launches must preserve
    /// the row the operator clicked.
    pub official_cli_provider: Option<String>,
    /// Optional provider flavor for `ProviderKind::ByokCloud`. Without this the
    /// production factory uses its legacy configured-lane fallback; with it, the
    /// requested Anthropic/OpenAI lane must be configured and is honored exactly.
    pub byok_cloud_provider: Option<ByokCloudProvider>,
    /// Role that owns the spawned process (recorded in the process ledger).
    pub owner_role: String,
    /// Optional governance attribution carried into the ledger.
    pub owner_wp: Option<String>,
    pub role_id: Option<String>,
    pub wp_id: Option<String>,
    pub mt_id: Option<String>,
    /// Parent session that requested this spawn (ledger lineage + reclaim key).
    pub parent_session_id: String,
    /// Filesystem path to the local model artifact (safetensors / GGUF) the
    /// production factory loads for a local runtime. Optional because a
    /// cloud-backed or test session has no local artifact.
    pub model_artifact_path: Option<String>,
    /// SHA-256 of the model artifact, for ledger + audit + the candle/llama
    /// integrity gate. Optional because a cloud-backed or test session may not
    /// have a local artifact.
    pub model_artifact_sha256: Option<String>,
    /// Board/lineage grouping (rank-2 structural unlock): the swarm this session
    /// belongs to. Becomes a swimlane on the operator board, a per-swarm budget
    /// scope, a Flight-Recorder drill-down join key, and a calendar schedule
    /// target. `None` for an ungrouped/ad-hoc session. Carried in the ledger
    /// `metadata_jsonb` (no schema change) and on every `SwarmEvent`.
    pub swarm_id: Option<String>,
    /// Board/lineage grouping (rank-2): the VM/sandbox worktree this session runs
    /// inside. Ties a session to its isolated worktree for per-worktree state
    /// recovery and board grouping. `None` for a session not bound to a worktree.
    pub worktree_id: Option<String>,
    /// Operator-assigned on-disk place for this session (absolute OR repo-relative,
    /// disk-agnostic). For CLI-bridge lanes (`ProviderKind::OfficialCli`) this is
    /// LOAD-BEARING as of WP-1 MT-012: the production factory plumbs it into
    /// `CliBridgeConfig.working_dir`, which `LiveCliSpawner` applies as the real
    /// subprocess cwd (`cmd.current_dir`). For warm Tier-3 local model lanes it
    /// is also LOAD-BEARING: the coordinator canonicalizes and fences it, then
    /// the production factory binds that exact checkout read-only at `/worktree`
    /// inside the microVM. For other in-process local/BYOK lanes it remains
    /// RECORDED ATTRIBUTION ONLY because those lanes have no local subprocess.
    /// `None` for a session with no assigned disk location.
    pub working_dir: Option<String>,
    /// Coordinator-minted authority. Callers cannot supply this; spawn_session
    /// overwrites it after acquiring both OS-backed checkout lease keys. Launches
    /// that start no program on this host can hold one checkout together.
    pub checkout_lease: Option<CheckoutLeaseRef>,
    /// Operator-intended isolation tier for this session (mirrors
    /// [`crate::sandbox::adapter::IsolationTier`]).
    ///
    /// WP-KERNEL-004 wave 1 made this LOAD-BEARING for exactly ONE route: a
    /// `Local`+`LlamaCpp` Tier3 dispatches into a Cloud Hypervisor microVM.
    /// Official-CLI dispatch also treats this as a load-bearing minimum and
    /// rejects any adapter whose effective tier is weaker. Other local lanes
    /// continue to record non-Tier3 values without changing substrate.
    /// `None` for no recorded tier.
    pub isolation_tier: Option<crate::sandbox::adapter::IsolationTier>,
    /// Explicit trust decision for sandboxed execution. Official-CLI launches
    /// require this field and never infer trust from spawner construction.
    pub requested_trust_class: Option<crate::sandbox::TrustClass>,
    /// Explicit adapter capabilities required by this request. `None` means no
    /// posture was supplied; `Some(empty)` is an explicit no-extra-capabilities
    /// request and remains distinguishable from missing authority.
    pub requested_sandbox_capabilities: Option<BTreeSet<crate::sandbox::RequiredCapability>>,
    /// Requested network policy for the actual sandbox invocation.
    pub requested_net_policy: Option<crate::sandbox::NetPolicy>,
    /// Durable execution-policy authority reference applied to this request.
    pub requested_execution_policy_ref: Option<String>,
    /// rank-7 time-boxing: an optional per-spawn lease lifetime. When set, the
    /// session's claim lease expires after this duration instead of the
    /// coordinator's configured `lease_ttl`; with no lease renewal the EXISTING
    /// reaper reclaims it at expiry -- a time-boxed (e.g. calendar-scheduled)
    /// session needs NO new teardown code. `None` uses the configured lease_ttl.
    pub time_box: Option<std::time::Duration>,
    /// Rank-6 committed-memory admission estimate for this session, in bytes.
    /// For local provider lanes, the coordinator reserves this amount before
    /// factory/model/VM creation and releases it only after terminal teardown.
    /// When a run configures a committed-memory ceiling, local `None` is
    /// rejected fail-closed as an unestimated request. Cloud/external provider
    /// lanes do not reserve host committed memory, so their estimates are
    /// ignored by admission and remain backward-compatible.
    pub committed_memory_bytes: Option<u64>,
    /// Explicit local execution substrate. `None` and `Some(Cold)` preserve the
    /// existing behavior. `Some(WarmVm)` requires `Local + LlamaCpp +
    /// Tier3Microvm` plus a resident warm-agent transport; it must fail closed
    /// instead of silently falling back to cold sandbox stdout chunking.
    pub local_execution_mode: Option<LocalExecutionMode>,
    /// Optional restored warm-VM snapshot manifest. Only valid with
    /// `local_execution_mode == Some(WarmVm)`. The production factory validates
    /// this against the request's model hash, guest model path, and worktree
    /// before calling the adapter's snapshot restore path.
    pub warm_vm_restore_manifest: Option<WarmVmSnapshotManifest>,
    /// Typed Dexterity launch-recording contract. When present, the coordinator
    /// must persist the model-lane run/lane rows after the factory creates a
    /// real LiveSession and before returning spawn success.
    pub dexterity_launch: Option<DexterityLaunchContract>,
    /// Exact routing attempt that owns this spawn. Non-routing callers leave
    /// this unset. The coordinator copies it into pending and live registries
    /// so stale routing workers cannot act on a replacement with the same
    /// stable [`ModelInstanceId`].
    pub routing_attempt: Option<RoutingAttemptIdentity>,
}

impl SpawnRequest {
    pub fn new(
        instance_id: ModelInstanceId,
        runtime_binding: RuntimeBinding,
        owner_role: impl Into<String>,
        parent_session_id: impl Into<String>,
    ) -> Self {
        Self {
            instance_id,
            runtime_binding,
            provider: None,
            cloud_model_name: None,
            official_cli_provider: None,
            byok_cloud_provider: None,
            owner_role: owner_role.into(),
            owner_wp: None,
            role_id: None,
            wp_id: None,
            mt_id: None,
            parent_session_id: parent_session_id.into(),
            model_artifact_path: None,
            model_artifact_sha256: None,
            swarm_id: None,
            worktree_id: None,
            working_dir: None,
            checkout_lease: None,
            isolation_tier: None,
            requested_trust_class: None,
            requested_sandbox_capabilities: None,
            requested_net_policy: None,
            requested_execution_policy_ref: None,
            time_box: None,
            committed_memory_bytes: None,
            local_execution_mode: None,
            warm_vm_restore_manifest: None,
            dexterity_launch: None,
            routing_attempt: None,
            local_execution_authority: None,
        }
    }

    /// Set the local model artifact path + its expected sha256 (the integrity
    /// gate). Required for a local spawn (candle / llama.cpp).
    pub fn with_local_artifact(
        mut self,
        path: impl Into<String>,
        sha256: impl Into<String>,
    ) -> Self {
        self.model_artifact_path = Some(path.into());
        self.model_artifact_sha256 = Some(sha256.into());
        self
    }

    /// The local model artifact path, if set.
    pub fn model_artifact_path(&self) -> Option<&str> {
        self.model_artifact_path.as_deref()
    }

    /// Route this request to a cloud provider lane (BYOK cloud / official CLI).
    /// `model_name` is the allowlisted cloud model the adapter `load`s.
    pub fn with_cloud_provider(
        mut self,
        provider: ProviderKind,
        model_name: impl Into<String>,
    ) -> Self {
        self.provider = Some(provider);
        self.cloud_model_name = Some(model_name.into());
        self
    }

    /// Select the exact official CLI bridge provider under
    /// `ProviderKind::OfficialCli`.
    pub fn with_official_cli_provider(mut self, provider: impl Into<String>) -> Self {
        self.official_cli_provider = Some(provider.into());
        self
    }

    /// Select the exact BYOK provider under `ProviderKind::ByokCloud`.
    pub fn with_byok_cloud_provider(mut self, provider: ByokCloudProvider) -> Self {
        self.byok_cloud_provider = Some(provider);
        self
    }

    pub fn with_wp(mut self, wp_id: impl Into<String>) -> Self {
        self.wp_id = Some(wp_id.into());
        self
    }

    pub fn with_mt(mut self, mt_id: impl Into<String>) -> Self {
        self.mt_id = Some(mt_id.into());
        self
    }

    /// Group this session under a swarm (board swimlane / per-swarm scope).
    pub fn with_swarm(mut self, swarm_id: impl Into<String>) -> Self {
        self.swarm_id = Some(swarm_id.into());
        self
    }

    /// Bind this session to a VM/sandbox worktree (per-worktree recovery + board).
    pub fn with_worktree(mut self, worktree_id: impl Into<String>) -> Self {
        self.worktree_id = Some(worktree_id.into());
        self
    }

    /// Record the operator-assigned on-disk place for this session. Official-CLI
    /// production dispatch uses it as the validated attached-process cwd; warm
    /// Tier-3 local dispatch binds its coordinator-canonicalized form at
    /// `/worktree`; other lanes follow the field documentation above.
    pub fn with_working_dir(mut self, working_dir: impl Into<String>) -> Self {
        self.working_dir = Some(working_dir.into());
        self
    }

    /// Record the operator-intended isolation tier. This is load-bearing for
    /// Official-CLI and local Tier3 routes; see the field documentation.
    pub fn with_isolation_tier(mut self, tier: crate::sandbox::adapter::IsolationTier) -> Self {
        self.isolation_tier = Some(tier);
        self
    }

    /// Supply the complete sandbox posture atomically. Official-CLI production
    /// dispatch fails closed when this posture is absent or partial.
    pub fn with_sandbox_posture(
        mut self,
        trust_class: crate::sandbox::TrustClass,
        isolation_tier: crate::sandbox::adapter::IsolationTier,
        required_capabilities: BTreeSet<crate::sandbox::RequiredCapability>,
        net_policy: crate::sandbox::NetPolicy,
        execution_policy_ref: impl Into<String>,
    ) -> Self {
        self.requested_trust_class = Some(trust_class);
        self.isolation_tier = Some(isolation_tier);
        self.requested_sandbox_capabilities = Some(required_capabilities);
        self.requested_net_policy = Some(net_policy);
        self.requested_execution_policy_ref = Some(execution_policy_ref.into());
        self
    }

    /// rank-7: time-box this session -- its lease expires after `ttl` and the
    /// existing reaper reclaims it (no renewal). For calendar-scheduled / bounded
    /// runs; reuses the lease+reaper teardown path (no new teardown code).
    pub fn with_time_box(mut self, ttl: std::time::Duration) -> Self {
        self.time_box = Some(ttl);
        self
    }

    /// Rank-6: reserve committed memory for this session before load/VM boot.
    /// A zero estimate is treated as no reservation so callers can pass through
    /// optional estimates without creating a permanent zero-valued field.
    pub fn with_committed_memory_bytes(mut self, bytes: u64) -> Self {
        self.committed_memory_bytes = (bytes > 0).then_some(bytes);
        self
    }

    /// Explicitly request the resident warm-VM local execution path. Callers
    /// must still set `RuntimeBinding::LlamaCpp`, `ProviderKind::Local`, and
    /// `IsolationTier::Tier3Microvm`; the production factory enforces that
    /// contract before any sandbox is spawned.
    pub fn with_warm_vm_execution(mut self) -> Self {
        self.local_execution_mode = Some(LocalExecutionMode::WarmVm);
        self
    }

    pub fn with_warm_vm_restore_manifest(mut self, manifest: WarmVmSnapshotManifest) -> Self {
        self.local_execution_mode = Some(LocalExecutionMode::WarmVm);
        self.warm_vm_restore_manifest = Some(manifest);
        self
    }

    pub fn with_dexterity_launch(mut self, launch: DexterityLaunchContract) -> Self {
        self.dexterity_launch = Some(launch);
        self
    }

    pub fn with_routing_attempt(mut self, routing_attempt: RoutingAttemptIdentity) -> Self {
        self.routing_attempt = Some(routing_attempt);
        self
    }

    pub fn wants_warm_vm_execution(&self) -> bool {
        self.local_execution_mode == Some(LocalExecutionMode::WarmVm)
    }

    pub fn swarm_id(&self) -> Option<&str> {
        self.swarm_id.as_deref()
    }

    pub fn worktree_id(&self) -> Option<&str> {
        self.worktree_id.as_deref()
    }

    /// The operator-assigned on-disk place, if supplied.
    pub fn working_dir(&self) -> Option<&str> {
        self.working_dir.as_deref()
    }

    pub fn checkout_lease(&self) -> Option<&CheckoutLeaseRef> {
        self.checkout_lease.as_ref()
    }

    /// The operator-intended isolation tier, if supplied.
    pub fn isolation_tier(&self) -> Option<crate::sandbox::adapter::IsolationTier> {
        self.isolation_tier
    }

    pub fn with_artifact_sha256(mut self, sha256: impl Into<String>) -> Self {
        self.model_artifact_sha256 = Some(sha256.into());
        self
    }
}

/// Budget for an entire swarm run, expressed as plain data so it can be
/// snapshotted, serialised into the ledger, and asserted against in tests.
///
/// Two of the dimensions are hard structural bounds enforced on the spawn
/// path: `max_concurrent` (semaphore permits) and `max_lifetime_spawns`
/// (monotonic ceiling, HBR-SWARM-002 loop-cap semantics). The optional
/// token/cost ceilings are accounting dimensions the coordinator decrements as
/// work reports usage; when any reaches zero the coordinator stops spawning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBudget {
    pub max_concurrent: usize,
    /// rank-6 admission: max concurrent COLD STARTS (factory.create / model+VM
    /// boot), bounded SEPARATELY from `max_concurrent`. VM/sandbox boot (TAP/CNI
    /// setup) is the scale wall at high parallelism, so the number of SIMULTANEOUS
    /// boots is throttled independently from the number of RUNNING sessions: an
    /// admitted spawn waits for a boot slot, then releases it once booted so a
    /// running session never holds a boot slot. Defaults to `max_concurrent` (no
    /// extra throttle) until set lower via `with_cold_start_concurrency`.
    pub max_concurrent_cold_starts: usize,
    pub max_lifetime_spawns: u64,
    pub max_total_tokens: Option<u64>,
    pub max_total_cost_micros: Option<u64>,
    /// Rank-6 no-overcommit cap for total live committed memory, in bytes.
    /// Reservations are charged before factory.create()/VM boot and released
    /// after terminal teardown, so the admitted set cannot exceed this ceiling.
    #[serde(default)]
    pub max_committed_memory_bytes: Option<u64>,
    /// Most distinct work units (work packet and microtask) with a live launch at once (Master Spec 4.3.9.5.2).
    /// `None` adds no limit of its own: a session has at most one work unit.
    #[serde(default)]
    pub max_concurrent_work_units: Option<usize>,
    /// A launch that finds no free cold-start slot is refused instead of waiting for one.
    /// Set when the person set the cold-start limit.
    #[serde(default)]
    pub refuse_saturated_cold_start: bool,
}

/// HBR-SWARM-002: most model starts in one run.
pub const HBR_SWARM_002_LOOP_CAP: usize = 1000;

impl RunBudget {
    /// Default fan-out bound: concurrency capped at `min(cpus, n)` and a
    /// generous-but-finite lifetime ceiling drawn from the HBR-SWARM-002 loop
    /// cap so a runaway spawn loop cannot drain the host.
    pub fn defaulted(n: usize) -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1);
        let max_concurrent = n.min(cpus).max(1);
        Self {
            max_concurrent,
            max_concurrent_cold_starts: max_concurrent,
            max_lifetime_spawns: HBR_SWARM_002_LOOP_CAP as u64,
            max_total_tokens: None,
            max_total_cost_micros: None,
            max_committed_memory_bytes: None,
            max_concurrent_work_units: None,
            refuse_saturated_cold_start: false,
        }
    }

    pub fn with_concurrency(mut self, max_concurrent: usize) -> Self {
        self.max_concurrent = max_concurrent.max(1);
        self
    }

    /// rank-6 admission: bound the number of SIMULTANEOUS cold starts (model/VM
    /// boots) below the run-concurrency, so a burst of admitted spawns does not
    /// stampede the boot/networking layer (TAP/CNI is the scale wall). Clamped >= 1.
    pub fn with_cold_start_concurrency(mut self, max_concurrent_cold_starts: usize) -> Self {
        self.max_concurrent_cold_starts = max_concurrent_cold_starts.max(1);
        self
    }

    pub fn with_lifetime_spawns(mut self, max_lifetime_spawns: u64) -> Self {
        self.max_lifetime_spawns = max_lifetime_spawns;
        self
    }

    pub fn with_token_ceiling(mut self, max_total_tokens: u64) -> Self {
        self.max_total_tokens = Some(max_total_tokens);
        self
    }

    pub fn with_cost_ceiling(mut self, max_total_cost_micros: u64) -> Self {
        self.max_total_cost_micros = Some(max_total_cost_micros);
        self
    }

    pub fn with_work_unit_ceiling(mut self, max_concurrent_work_units: usize) -> Self {
        self.max_concurrent_work_units = Some(max_concurrent_work_units.max(1));
        self
    }

    /// Rank-6: cap total committed memory of live sessions, in bytes.
    pub fn with_committed_memory_ceiling(mut self, max_committed_memory_bytes: u64) -> Self {
        self.max_committed_memory_bytes = Some(max_committed_memory_bytes);
        self
    }
}

impl Default for RunBudget {
    fn default() -> Self {
        Self::defaulted(1)
    }
}

/// The limits that the person set, read from `settings` of the stored workspace settings.
/// A limit that is not set keeps the value that the coordinator was built with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PersonRunLimits {
    pub max_concurrent: Option<usize>,
    pub max_concurrent_work_units: Option<usize>,
    pub max_concurrent_cold_starts: Option<usize>,
    pub max_lifetime_spawns: Option<u64>,
    pub max_total_tokens: Option<u64>,
    pub max_total_cost_micros: Option<u64>,
    pub max_committed_memory_bytes: Option<u64>,
}

impl PersonRunLimits {
    pub const MAX_CONCURRENT_KEY: &'static str = "swarm_model_sessions_max_concurrent";
    pub const MAX_WORK_UNITS_KEY: &'static str = "swarm_max_concurrent_work_units";
    pub const MAX_COLD_STARTS_KEY: &'static str = "swarm_max_concurrent_cold_starts";
    pub const MAX_LIFETIME_SPAWNS_KEY: &'static str = "swarm_max_lifetime_spawns";
    pub const MAX_TOKENS_KEY: &'static str = "swarm_max_total_tokens";
    pub const MAX_COST_MICROS_KEY: &'static str = "swarm_max_total_cost_micros";
    pub const MAX_MEMORY_BYTES_KEY: &'static str = "swarm_max_committed_memory_bytes";

    /// An absent or `null` key is not set. Any other value that is not a whole number of at least zero is an
    /// error that names the key: a limit that the person wrote is never dropped silently.
    pub fn from_settings_state(settings_state: &serde_json::Value) -> Result<Self, &'static str> {
        let settings = settings_state.get("settings");
        let read = |key: &'static str| -> Result<Option<u64>, &'static str> {
            match settings.and_then(|settings| settings.get(key)) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(value) => value.as_u64().map(Some).ok_or(key),
            }
        };
        let count = |key: &'static str| -> Result<Option<usize>, &'static str> {
            Ok(read(key)?.map(|value| usize::try_from(value).unwrap_or(usize::MAX).clamp(1, tokio::sync::Semaphore::MAX_PERMITS)))
        };
        Ok(Self {
            max_concurrent: count(Self::MAX_CONCURRENT_KEY)?,
            max_concurrent_work_units: count(Self::MAX_WORK_UNITS_KEY)?,
            max_concurrent_cold_starts: count(Self::MAX_COLD_STARTS_KEY)?,
            max_lifetime_spawns: read(Self::MAX_LIFETIME_SPAWNS_KEY)?,
            max_total_tokens: read(Self::MAX_TOKENS_KEY)?,
            max_total_cost_micros: read(Self::MAX_COST_MICROS_KEY)?,
            max_committed_memory_bytes: read(Self::MAX_MEMORY_BYTES_KEY)?,
        })
    }

    /// The budget in force: `built` with the set limits. A set limit never raises a token, cost, memory,
    /// work-unit or loop cap that `built` already has.
    pub fn applied_to(self, built: RunBudget) -> RunBudget {
        fn tighter<T: Ord>(set: Option<T>, built: Option<T>) -> Option<T> {
            set.into_iter().chain(built).min()
        }
        let max_concurrent = self.max_concurrent.unwrap_or(built.max_concurrent);
        RunBudget {
            max_concurrent,
            max_concurrent_cold_starts: self
                .max_concurrent_cold_starts
                .unwrap_or(built.max_concurrent_cold_starts),
            max_lifetime_spawns: self
                .max_lifetime_spawns
                .map_or(built.max_lifetime_spawns, |set| set.min(built.max_lifetime_spawns)),
            max_total_tokens: tighter(self.max_total_tokens, built.max_total_tokens),
            max_total_cost_micros: tighter(self.max_total_cost_micros, built.max_total_cost_micros),
            max_committed_memory_bytes: tighter(
                self.max_committed_memory_bytes,
                built.max_committed_memory_bytes,
            ),
            max_concurrent_work_units: tighter(
                self.max_concurrent_work_units,
                built.max_concurrent_work_units,
            ),
            refuse_saturated_cold_start: self.max_concurrent_cold_starts.is_some()
                || built.refuse_saturated_cold_start,
        }
    }
}

/// Live snapshot of what remains of a [`RunBudget`] mid-run. Returned by
/// `SwarmCoordinator::remaining()` so an operator dashboard / scheduler can see
/// headroom without reaching into coordinator internals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetRemaining {
    pub concurrency_permits_available: usize,
    pub lifetime_spawns_remaining: u64,
    pub tokens_remaining: Option<u64>,
    pub cost_micros_remaining: Option<u64>,
    /// A cost limit is set and no cost was ever reported, so `cost_micros_remaining` is the whole limit and
    /// not a measurement.
    #[serde(default)]
    pub cost_usage_unknown: bool,
    #[serde(default)]
    pub committed_memory_bytes_remaining: Option<u64>,
    pub exhausted: bool,
}

#[derive(Clone)]
pub(crate) struct LocalExecutionInvocationAuthority {
    scope: super::resource_scope::ExactResourceScopeAttribution,
    record_user: std::sync::Arc<crate::storage::surreal::resource_authority::RecordUserScope>,
    expected_registry_revision: i64,
    expected_selection_revision: i64,
    capability_profile_ref: String,
    create_record_user: std::sync::Arc<crate::storage::surreal::resource_authority::RecordUserScope>,
}
impl LocalExecutionInvocationAuthority {
    pub(super) fn authenticated(
        scope: super::resource_scope::ExactResourceScopeAttribution,
        record_user: crate::storage::surreal::resource_authority::RecordUserScope,
        create_record_user: crate::storage::surreal::resource_authority::RecordUserScope,
        expected_registry_revision: i64, expected_selection_revision: i64,
        capability_profile_ref: String,
    ) -> Result<Self, &'static str> {
        if expected_registry_revision <= 0 || expected_selection_revision <= 0 || capability_profile_ref.is_empty() {
            return Err("explicit current WorkProfile revisions and capability required");
        }
        Ok(Self { scope, record_user: std::sync::Arc::new(record_user), expected_registry_revision,
            expected_selection_revision, capability_profile_ref, create_record_user: std::sync::Arc::new(create_record_user) })
    }
    pub(super) fn create_record_user(&self) -> crate::storage::surreal::resource_authority::RecordUserScope { self.create_record_user.as_ref().clone() }
    pub(super) fn capability_profile_ref(&self) -> &str { &self.capability_profile_ref }
    pub(super) fn record_user(&self) -> crate::storage::surreal::resource_authority::RecordUserScope { self.record_user.as_ref().clone() }
    pub(super) fn scope(&self) -> &super::resource_scope::ExactResourceScopeAttribution { &self.scope }
    pub(super) fn request(&self) -> crate::preferences::LocalExecutionAuthorityRequest {
        crate::preferences::LocalExecutionAuthorityRequest {
            workspace_id: self.scope.workspace_id.to_string(),
            expected_registry_revision: self.expected_registry_revision,
            expected_selection_revision: self.expected_selection_revision,
        }
    }
}

impl std::fmt::Debug for LocalExecutionInvocationAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalExecutionInvocationAuthority").field("scope", &self.scope).finish_non_exhaustive()
    }
}
impl PartialEq for LocalExecutionInvocationAuthority {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope && self.expected_registry_revision == other.expected_registry_revision
            && self.expected_selection_revision == other.expected_selection_revision
            && self.capability_profile_ref == other.capability_profile_ref
            && std::sync::Arc::ptr_eq(&self.record_user, &other.record_user)
            && std::sync::Arc::ptr_eq(&self.create_record_user, &other.create_record_user)
    }
}