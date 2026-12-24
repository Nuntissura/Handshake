//! WP-KERNEL-004 wave 1: per-worktree microVM binding + snapshot/restore STATE
//! RECOVERY seam.
//!
//! [`WorktreeVmRegistry`] binds a `worktree_id` to a PERSISTENT Cloud Hypervisor
//! microVM (booted with `hsk.sandbox.mode=persistent` so it stays live with an
//! API socket for `ch-remote pause` + `snapshot`), and exposes
//! [`WorktreeVmRegistry::snapshot`] / [`WorktreeVmRegistry::restore`] so a
//! worktree VM's full live state can be checkpointed and resumed across app
//! restarts. The TOCTOU clone-safety the adapter already enforces (single live
//! clone per snapshot; reservation released on every failure path) is REUSED
//! unchanged — this seam adds no new clone-safety code.
//!
//! ## Wave 1 boundary
//!
//! This now lands a REACHABLE, fake-adapter-tested snapshot/restore seam plus
//! warm-start manifests that bind a snapshot to the warm-agent protocol version,
//! ready nonce, guest model path, and model artifact hash. Serving `generate()`
//! from a restored warm VM with no model reload still requires the live
//! serial/vsock guest transport and a model-bearing guest image; the registry
//! prevents stale snapshot reuse but does not fake live token generation.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use surrealdb::types::SurrealValue;
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::kernel::context_bundle::{canonical_json_bytes, sha256_hex};
use crate::model_runtime::{
    validate_ready_frame, CancellationToken, WarmAgentGuestFrame, WarmAgentProtocolError,
    WarmVmSnapshotManifest, WarmVmSnapshotResourceScope,
};
use crate::sandbox::{
    AdapterId, DetachedProcessIdentity, ImageRef, NetPolicy, PlannedStart, ProcessHandle,
    ProcessSpec, ProcessStatus, ResourceLimits, SandboxAdapter, SandboxAdapterError, Signal,
    SnapshotRef, TrustClass, SANDBOX_MODE_METADATA_KEY, SANDBOX_MODE_PERSISTENT,
};
use crate::storage::surreal::{
    configured_capability_registry, current_model_lane_subject, current_record_user_scope,
    resource_authority::{
        AuthorizationRequest, RecordUserScope, ResourceAction, ResourceAuthorityError, ResourceKind,
    },
    SurrealStorage, SurrealStorageError,
};
use crate::swarm_orchestration::resource_scope::{
    ResourceAccessContext, ResourceScope, ScopeDenied,
};

/// Error type for the worktree VM registry. Wraps the adapter error plus the
/// "no VM bound for this worktree" lookup miss.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeVmError {
    #[error("no microVM is bound to worktree `{worktree_id}`; call ensure_worktree_vm first")]
    NotBound { worktree_id: String },
    #[error(transparent)]
    WarmAgent(#[from] WarmAgentProtocolError),
    #[error(transparent)]
    Sandbox(#[from] SandboxAdapterError),
    #[error(transparent)]
    Storage(#[from] SurrealStorageError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    ScopeDenied(#[from] ScopeDenied),
    #[error("durable worktree VM binding requires an account-scoped write context")]
    ScopeRequired,
    #[error("durable worktree VM binding requires a workspace-scoped write context")]
    WorkspaceScopeRequired,
    #[error("durable worktree VM binding requires an authenticated-session write context")]
    AuthenticatedSessionScopeRequired,
    #[error("durable worktree VM binding requires an AccessSpace-scoped write context")]
    AccessSpaceScopeRequired,
    #[error(
        "durable microVM handle for worktree `{worktree_id}` cannot be adopted by adapter `{adapter_id}`: {reason}"
    )]
    DurableHandleUnavailable {
        worktree_id: String,
        adapter_id: String,
        reason: String,
    },
    #[error("worktree VM spec for `{worktree_id}` is not persistent")]
    NonPersistentSpec { worktree_id: String },
    #[error("worktree `{worktree_id}` is already bound to a live microVM")]
    AlreadyBound { worktree_id: String },
    #[error("durable warm snapshot manifest is missing canonical source binding provenance")]
    SnapshotSourceMissing,
    #[error("durable warm snapshot source is outside the caller's exact `{dimension}` scope")]
    SnapshotScopeMismatch { dimension: &'static str },
    #[error("durable warm snapshot source does not match its canonical binding record")]
    SnapshotSourceMismatch,
    #[error("durable worktree VM binding is outside the caller's exact `{dimension}` scope")]
    BindingScopeMismatch { dimension: &'static str },
    #[error("persisted worktree VM binding has unknown state `{state}`")]
    InvalidPersistedState { state: String },
    #[error("persisted worktree VM binding is malformed: {reason}")]
    InvalidPersistedBinding { reason: String },
    #[error("the signed-in caller has no current right to work with microVMs of this workspace: {reason}")]
    CallerNotAuthorized { reason: &'static str },
    #[error(
        "the binding of worktree `{worktree_id}` is missing, so its end is not recorded; {local}"
    )]
    BindingMissing {
        worktree_id: String,
        local: &'static str,
    },
    #[error("the end of the microVM of worktree `{worktree_id}` is not recorded: its row is in state {state}")]
    BindingStillOpen { worktree_id: String, state: String },
    #[error("durable worktree VM binding has no valid canonical EventLedger receipt")]
    EventLedgerReceiptMissing,
    #[error("durable worktree VM binding has ambiguous canonical EventLedger authority")]
    EventLedgerReceiptAmbiguous,
    #[error("durable worktree VM binding canonical EventLedger receipt is inconsistent")]
    EventLedgerReceiptMismatch,
    #[error("worktree VM binding for `{worktree_id}` changed while `{operation}` was in progress")]
    StaleBinding {
        worktree_id: String,
        operation: &'static str,
    },
    #[error(
        "worktree VM `{operation}` failed for `{worktree_id}` ({primary}); compensating cleanup also failed ({cleanup})"
    )]
    CompensationFailed {
        worktree_id: String,
        operation: &'static str,
        primary: String,
        cleanup: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeVmBindingState {
    Active,
    Snapshotted,
    Terminated,
    Failed,
}

impl WorktreeVmBindingState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Snapshotted => "snapshotted",
            Self::Terminated => "terminated",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Result<Self, WorktreeVmError> {
        match value {
            "active" => Ok(Self::Active),
            "snapshotted" => Ok(Self::Snapshotted),
            "terminated" => Ok(Self::Terminated),
            "failed" => Ok(Self::Failed),
            other => Err(WorktreeVmError::InvalidPersistedState {
                state: other.to_string(),
            }),
        }
    }

    fn is_live(self) -> bool {
        matches!(self, Self::Active | Self::Snapshotted)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeVmBindingRecord {
    pub binding_id: Uuid,
    pub worktree_id: String,
    pub adapter_id: String,
    pub process_handle: ProcessHandle,
    pub latest_snapshot: Option<SnapshotRef>,
    pub binding_state: WorktreeVmBindingState,
    pub generation: i64,
    pub failure_reason: Option<String>,
}

/// Exact durable ownership fence captured when a create/restore attempt binds
/// its VM. Compensation must present this identity so a delayed attempt cannot
/// tear down a later binding for the same worktree key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeVmBindingIdentity {
    pub binding_id: Uuid,
    pub generation: i64,
    pub process_handle: ProcessHandle,
}

/// Result of an idempotent worktree-VM ensure. `created` distinguishes the
/// caller that crossed the VM side-effect boundary from a caller that merely
/// adopted an existing binding, so pending-create compensation never tears
/// down a VM it did not create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeVmEnsureOutcome {
    pub handle: ProcessHandle,
    pub created: bool,
    pub binding_identity: Option<WorktreeVmBindingIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeVmRestoreOutcome {
    pub handle: ProcessHandle,
    pub binding_identity: Option<WorktreeVmBindingIdentity>,
}

/// What a signed-in caller needs a right for. The end of a VM and the reads need none: an end
/// must also work after the right is gone, and both see only rows of the exact scope.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VmAction {
    Start,
    Snapshot,
}

#[derive(Clone)]
struct WorktreeVmDurableStore {
    storage: SurrealStorage,
    access: ResourceAccessContext,
}

static DURABLE_SERIALIZERS: OnceLock<std::sync::Mutex<HashMap<String, Weak<Mutex<()>>>>> =
    OnceLock::new();

/// Binds `worktree_id` -> a persistent microVM handle, with snapshot/restore.
pub struct WorktreeVmRegistry {
    adapter: Arc<dyn SandboxAdapter>,
    persistent: Mutex<HashMap<String, ProcessHandle>>,
    /// Handles that crossed the adapter spawn boundary but have not yet
    /// committed their durable binding. Keeping this separate from
    /// `persistent` prevents an aborted INSERT from making a live VM both
    /// undiscoverable to teardown and falsely adoptable as a committed bind.
    pending: Mutex<HashMap<String, ProcessHandle>>,
    durable: Option<WorktreeVmDurableStore>,
    /// Ends the check of an earlier start or VM. Its row then stays unproven.
    shutdown: CancellationToken,
    /// How many questions for the right of a caller are still answered; the later ones hang.
    #[cfg(any(test, feature = "test-utils"))]
    answered_caller_checks: std::sync::atomic::AtomicUsize,
}

impl WorktreeVmRegistry {
    /// Construct a registry over an injected sandbox adapter (the real
    /// `CloudHypervisorAdapter` in production, a fake in tests).
    pub fn new(adapter: Arc<dyn SandboxAdapter>) -> Self {
        Self {
            adapter,
            persistent: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            durable: None,
            shutdown: CancellationToken::new(),
            #[cfg(any(test, feature = "test-utils"))]
            answered_caller_checks: std::sync::atomic::AtomicUsize::new(usize::MAX),
        }
    }

    /// The signal of an orderly shutdown. A check that proves the end of an earlier VM stops
    /// at it, and the next start of Handshake checks again.
    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    /// Construct a registry whose binding authority survives a registry/app
    /// component restart in Handshake's embedded SurrealDB. The composed
    /// schema defines the binding table. Every durable read and mutation
    /// predicates the complete five-field scope and every returned row is
    /// authorized again after deserialization. The one exception is a new VM:
    /// it may replace a binding, and use a snapshot, that the same person made
    /// under an earlier login.
    pub fn new_durable(
        adapter: Arc<dyn SandboxAdapter>,
        storage: SurrealStorage,
        access: ResourceAccessContext,
    ) -> Self {
        Self {
            adapter,
            persistent: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            durable: Some(WorktreeVmDurableStore {
                storage,
                access,
            }),
            shutdown: CancellationToken::new(),
            #[cfg(any(test, feature = "test-utils"))]
            answered_caller_checks: std::sync::atomic::AtomicUsize::new(usize::MAX),
        }
    }

    /// The persistent-VM [`ProcessSpec`] for a worktree: marks
    /// `hsk.sandbox.mode=persistent` so `spawn` boots a long-lived idle VM with
    /// an API socket (the only mode `snapshot`/`restore` accept). DenyAll net
    /// (CH microVMs have no network device); `UntrustedAgent` trust forces the
    /// Tier-3 minimum at selection.
    fn worktree_spec(worktree_id: &str) -> ProcessSpec {
        let mut metadata = std::collections::BTreeMap::new();
        metadata.insert(
            SANDBOX_MODE_METADATA_KEY.to_string(),
            SANDBOX_MODE_PERSISTENT.to_string(),
        );
        ProcessSpec {
            id: AdapterId::new(format!("worktree-vm:{worktree_id}")),
            image_or_root: ImageRef::new("worktree_idle"),
            cmd: vec![],
            env: std::collections::BTreeMap::new(),
            cwd: None,
            binds: vec![],
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: None,
            required_capabilities: std::collections::BTreeSet::new(),
            trust_class: TrustClass::UntrustedAgent,
            metadata,
        }
    }

    /// Boot (or return the already-bound) persistent microVM for `worktree_id`.
    /// Idempotent: a second call for the same worktree returns the existing
    /// handle rather than booting a second VM.
    pub async fn ensure_worktree_vm(
        &self,
        worktree_id: &str,
    ) -> Result<ProcessHandle, WorktreeVmError> {
        let spec = Self::worktree_spec(worktree_id);
        self.ensure_worktree_vm_with_spec(worktree_id, spec).await
    }

    /// Boot the exact production VM specification and make this registry the
    /// owner of its lifecycle. The per-worktree mutex remains held across the
    /// spawn + durable write so concurrent local callers cannot create two VMs.
    pub async fn ensure_worktree_vm_with_spec(
        &self,
        worktree_id: &str,
        spec: ProcessSpec,
    ) -> Result<ProcessHandle, WorktreeVmError> {
        Ok(self
            .ensure_worktree_vm_with_spec_outcome(worktree_id, spec)
            .await?
            .handle)
    }

    pub(crate) async fn ensure_worktree_vm_with_spec_outcome(
        &self,
        worktree_id: &str,
        spec: ProcessSpec,
    ) -> Result<WorktreeVmEnsureOutcome, WorktreeVmError> {
        if spec
            .metadata
            .get(SANDBOX_MODE_METADATA_KEY)
            .map(String::as_str)
            != Some(SANDBOX_MODE_PERSISTENT)
        {
            return Err(WorktreeVmError::NonPersistentSpec {
                worktree_id: worktree_id.to_string(),
            });
        }
        let _worktree_guard = self.worktree_guard(worktree_id).await?;
        self.authorize_caller(VmAction::Start).await?;
        let planned = self
            .durable
            .as_ref()
            .and_then(|_| self.adapter.plan_start(None));
        let prior = self
            .prior_binding(worktree_id, None, planned.as_ref())
            .await;
        let mut map = self.persistent.lock().await;
        if self.durable.is_none() {
            if let Some(handle) = map.get(worktree_id) {
                return Ok(WorktreeVmEnsureOutcome {
                    handle: handle.clone(),
                    created: false,
                    binding_identity: Some(transient_binding_identity(handle)),
                });
            }
        }
        if let Some(handle) = self.pending.lock().await.get(worktree_id).cloned() {
            return Err(WorktreeVmError::DurableHandleUnavailable {
                worktree_id: worktree_id.to_string(),
                adapter_id: handle.adapter_id.to_string(),
                reason: "adapter spawn completed but durable binding did not commit; pending VM must be torn down before retry"
                    .to_string(),
            });
        }

        let reservation_id = if let Some(durable) = &self.durable {
            if let Some(binding) = durable.load_before_start(worktree_id).await? {
                let binding_id = binding.binding_id;
                let generation = binding.generation;
                match self.adopt_durable_binding(&mut map, binding).await {
                    Ok(adopted) => {
                        return Ok(WorktreeVmEnsureOutcome {
                            handle: adopted.clone(),
                            created: false,
                            binding_identity: Some(WorktreeVmBindingIdentity {
                                binding_id,
                                generation,
                                process_handle: adopted,
                            }),
                        });
                    }
                    // The VM is not known to run. The reservation below proves its end or refuses.
                    Err(WorktreeVmError::DurableHandleUnavailable { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
            Some(
                durable
                    .reserve(worktree_id, prior?.as_ref(), planned.as_ref())
                    .await?,
            )
        } else {
            None
        };

        if let (Some(durable), Some(reservation_id)) = (&self.durable, reservation_id) {
            if let Err(refused) = self.authorize_caller(VmAction::Start).await {
                // Other worktrees need not wait for this.
                drop(map);
                return Err(durable
                    .release_unstarted(worktree_id, reservation_id, refused)
                    .await);
            }
        }

        let handle = match self
            .adapter
            .spawn_planned(spec, planned.as_ref().map(|planned| &planned.handle))
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                if let (Some(durable), Some(reservation_id)) = (&self.durable, reservation_id) {
                    // Other worktrees need not wait for this.
                    drop(map);
                    let released = self.end_refused_start(planned.as_ref(), &error).await;
                    if let Err(compensation) = durable
                        .release_reservation(worktree_id, reservation_id, released)
                        .await
                    {
                        return Err(WorktreeVmError::CompensationFailed {
                            worktree_id: worktree_id.to_string(),
                            operation: "spawn failure reservation compensation",
                            primary: error.to_string(),
                            cleanup: compensation.to_string(),
                        });
                    }
                }
                return Err(error.into());
            }
        };
        self.pending
            .lock()
            .await
            .insert(worktree_id.to_string(), handle.clone());
        let mut binding_identity = None;
        if let (Some(durable), Some(reservation_id)) = (&self.durable, reservation_id) {
            match durable
                .persist_reserved_handle(
                    worktree_id,
                    &handle,
                    planned.as_ref(),
                    None,
                    WorktreeVmBindingState::Active,
                    reservation_id,
                )
                .await
            {
                Ok(identity) => binding_identity = Some(identity),
                Err(error) => {
                    let cleanup = self.adapter.kill(&handle, Signal::Kill).await;
                    return match cleanup {
                        Ok(()) => {
                            self.pending.lock().await.remove(worktree_id);
                            if let Err(compensation) = durable
                                .release_reservation(worktree_id, reservation_id, RELEASED_VM_ENDED)
                                .await
                            {
                                return Err(WorktreeVmError::CompensationFailed {
                                    worktree_id: worktree_id.to_string(),
                                    operation: "binding failure reservation compensation",
                                    primary: error.to_string(),
                                    cleanup: compensation.to_string(),
                                });
                            }
                            Err(error)
                        }
                        Err(cleanup_error) => Err(WorktreeVmError::DurableHandleUnavailable {
                            worktree_id: worktree_id.to_string(),
                            adapter_id: handle.adapter_id.to_string(),
                            reason: format!(
                                "durable binding write failed ({error}); rollback kill also failed ({cleanup_error})"
                            ),
                        }),
                    };
                }
            }
        }
        self.pending.lock().await.remove(worktree_id);
        map.insert(worktree_id.to_string(), handle.clone());
        if binding_identity.is_none() {
            binding_identity = Some(transient_binding_identity(&handle));
        }
        Ok(WorktreeVmEnsureOutcome {
            handle,
            created: true,
            binding_identity,
        })
    }

    /// Snapshot the worktree's persistent VM (Master Spec §3.5.7 #7). Looks up
    /// the bound handle and calls `adapter.snapshot`, returning the
    /// [`SnapshotRef`] (config.json + state.json + memory dir; carries the
    /// serial `observe_path` for resume confirmation).
    pub async fn snapshot(&self, worktree_id: &str) -> Result<SnapshotRef, WorktreeVmError> {
        let _worktree_guard = self.worktree_guard(worktree_id).await?;
        self.authorize_caller(VmAction::Snapshot).await?;
        let mut map = self.persistent.lock().await;
        let Some(durable) = &self.durable else {
            let handle =
                map.get(worktree_id)
                    .cloned()
                    .ok_or_else(|| WorktreeVmError::NotBound {
                        worktree_id: worktree_id.to_string(),
                    })?;
            return Ok(self.adapter.snapshot(&handle).await?);
        };

        let binding =
            durable
                .load(worktree_id, true)
                .await?
                .ok_or_else(|| WorktreeVmError::NotBound {
                    worktree_id: worktree_id.to_string(),
                })?;
        let snapshot = self.adapter.snapshot(&binding.process_handle).await?;
        if let Err(primary) = durable.record_snapshot(&binding, &snapshot).await {
            return Err(match self.adapter.delete_snapshot(&snapshot).await {
                Ok(()) => primary,
                Err(cleanup) => WorktreeVmError::CompensationFailed {
                    worktree_id: worktree_id.to_string(),
                    operation: "snapshot persistence",
                    primary: primary.to_string(),
                    cleanup: cleanup.to_string(),
                },
            });
        }
        map.insert(worktree_id.to_string(), binding.process_handle);
        Ok(snapshot)
    }

    /// Restore a previously captured snapshot into a fresh microVM and REBIND
    /// the worktree to the restored handle. Durable registries must use
    /// [`Self::restore_warm_model`] so the snapshot's persisted binding,
    /// generation, and complete resource scope are authorized before restore.
    /// The raw snapshot seam remains available only to non-durable registries.
    pub async fn restore(
        &self,
        worktree_id: &str,
        snapshot: &SnapshotRef,
    ) -> Result<ProcessHandle, WorktreeVmError> {
        if self.durable.is_some() {
            return Err(WorktreeVmError::SnapshotSourceMissing);
        }
        Ok(self
            .restore_serialized(worktree_id, snapshot, None)
            .await?
            .handle)
    }

    async fn restore_serialized(
        &self,
        worktree_id: &str,
        snapshot: &SnapshotRef,
        manifest: Option<&WarmVmSnapshotManifest>,
    ) -> Result<WorktreeVmRestoreOutcome, WorktreeVmError> {
        let _worktree_guard = self.worktree_guard(worktree_id).await?;
        self.authorize_caller(VmAction::Start).await?;
        let planned = self
            .durable
            .as_ref()
            .and_then(|_| self.adapter.plan_start(Some(snapshot)));
        let prior = self
            .prior_binding(worktree_id, manifest, planned.as_ref())
            .await;
        let mut map = self.persistent.lock().await;
        if map.contains_key(worktree_id) {
            return Err(WorktreeVmError::AlreadyBound {
                worktree_id: worktree_id.to_string(),
            });
        }
        if let Some(handle) = self.pending.lock().await.get(worktree_id).cloned() {
            return Err(WorktreeVmError::DurableHandleUnavailable {
                worktree_id: worktree_id.to_string(),
                adapter_id: handle.adapter_id.to_string(),
                reason: "adapter restore completed but durable binding did not commit; pending VM must be torn down before retry".to_string(),
            });
        }

        let reservation_id = if let Some(durable) = &self.durable {
            if let Some(manifest) = manifest {
                durable.authorize_snapshot_source(manifest).await?;
            }
            if let Some(binding) = durable.load_before_start(worktree_id).await? {
                if matches!(
                    self.adapter.status(&binding.process_handle).await,
                    Ok(ProcessStatus::Running)
                ) {
                    return Err(WorktreeVmError::AlreadyBound {
                        worktree_id: worktree_id.to_string(),
                    });
                }
            }
            Some(
                durable
                    .reserve(worktree_id, prior?.as_ref(), planned.as_ref())
                    .await?,
            )
        } else {
            None
        };

        if let (Some(durable), Some(reservation_id)) = (&self.durable, reservation_id) {
            if let Err(refused) = self.authorize_caller(VmAction::Start).await {
                // Other worktrees need not wait for this.
                drop(map);
                return Err(durable
                    .release_unstarted(worktree_id, reservation_id, refused)
                    .await);
            }
        }

        let handle = match self
            .adapter
            .restore_planned(snapshot, planned.as_ref().map(|planned| &planned.handle))
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                if let (Some(durable), Some(reservation_id)) = (&self.durable, reservation_id) {
                    // Other worktrees need not wait for this.
                    drop(map);
                    let released = self.end_refused_start(planned.as_ref(), &error).await;
                    if let Err(compensation) = durable
                        .release_reservation(worktree_id, reservation_id, released)
                        .await
                    {
                        return Err(WorktreeVmError::CompensationFailed {
                            worktree_id: worktree_id.to_string(),
                            operation: "restore failure reservation compensation",
                            primary: error.to_string(),
                            cleanup: compensation.to_string(),
                        });
                    }
                }
                return Err(error.into());
            }
        };
        self.pending
            .lock()
            .await
            .insert(worktree_id.to_string(), handle.clone());
        let mut binding_identity = None;
        if let (Some(durable), Some(reservation_id)) = (&self.durable, reservation_id) {
            match durable
                .persist_reserved_handle(
                    worktree_id,
                    &handle,
                    planned.as_ref(),
                    Some(snapshot),
                    WorktreeVmBindingState::Snapshotted,
                    reservation_id,
                )
                .await
            {
                Ok(identity) => binding_identity = Some(identity),
                Err(primary) => {
                    // The kill comes first: only its success lets the reservation say that the
                    // VM has ended.
                    let killed = self.adapter.kill(&handle, Signal::Kill).await;
                    let released = if killed.is_ok() {
                        RELEASED_VM_ENDED
                    } else {
                        RELEASED_END_NOT_PROVEN
                    };
                    let primary = match durable
                        .release_reservation(worktree_id, reservation_id, released)
                        .await
                    {
                        Ok(()) => primary,
                        Err(compensation) => WorktreeVmError::CompensationFailed {
                            worktree_id: worktree_id.to_string(),
                            operation: "restore binding reservation compensation",
                            primary: primary.to_string(),
                            cleanup: compensation.to_string(),
                        },
                    };
                    return Err(match killed {
                        Ok(()) => {
                            self.pending.lock().await.remove(worktree_id);
                            primary
                        }
                        Err(cleanup) => WorktreeVmError::CompensationFailed {
                            worktree_id: worktree_id.to_string(),
                            operation: "restore persistence",
                            primary: primary.to_string(),
                            cleanup: cleanup.to_string(),
                        },
                    });
                }
            }
        }
        self.pending.lock().await.remove(worktree_id);
        map.insert(worktree_id.to_string(), handle.clone());
        if binding_identity.is_none() {
            binding_identity = Some(transient_binding_identity(&handle));
        }
        Ok(WorktreeVmRestoreOutcome {
            handle,
            binding_identity,
        })
    }

    /// Whether the caller may do this now. A registry without a store has no callers to tell apart.
    /// No answer in time is a refusal: the second question of a start holds the registry lock.
    async fn authorize_caller(&self, action: VmAction) -> Result<(), WorktreeVmError> {
        let Some(durable) = &self.durable else {
            return Ok(());
        };
        let question = async {
            #[cfg(any(test, feature = "test-utils"))]
            {
                use std::sync::atomic::Ordering::SeqCst;
                let left = &self.answered_caller_checks;
                if left
                    .fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                    .is_err()
                {
                    std::future::pending::<()>().await;
                }
            }
            Box::pin(durable.authorize_caller(action)).await
        };
        tokio::time::timeout(CALLER_CHECK_LIMIT, question)
            .await
            .unwrap_or(Err(WorktreeVmError::CallerNotAuthorized {
                reason: "the database did not answer in time",
            }))
    }

    /// The database answers `answered` more questions for the right of a caller, then none.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn stall_caller_checks_for_test(&self, answered: usize) {
        self.answered_caller_checks
            .store(answered, std::sync::atomic::Ordering::SeqCst);
    }

    /// The process-local lock of one worktree, shared by all registries of this process. It
    /// prevents duplicate side effects. Embedded SurrealDB remains the authority: a durable
    /// reservation record closes the cross-process load -> spawn -> bind race and fails closed
    /// when another process owns the reservation.
    ///
    /// Lock order: this guard, then `persistent`, then `pending`. Whoever waits here may wait
    /// for a whole check, and must hold no lock that other worktrees need.
    async fn worktree_guard(
        &self,
        worktree_id: &str,
    ) -> Result<Option<OwnedMutexGuard<()>>, WorktreeVmError> {
        match &self.durable {
            Some(durable) => Ok(Some(durable.serializer(worktree_id)?.lock_owned().await)),
            None => Ok(None),
        }
    }

    /// The binding that a new VM would replace, with the proof that its VM has ended. A
    /// binding of this person, also one of an earlier login, gives way only then.
    ///
    /// The caller holds the guard of the worktree, but not the registry lock yet: the adapter
    /// may need minutes, and other worktrees must not wait for it. `None`: there is no row, or
    /// its VM runs and the caller decides about it.
    async fn prior_binding(
        &self,
        worktree_id: &str,
        source: Option<&WarmVmSnapshotManifest>,
        planned: Option<&PlannedStart>,
    ) -> Result<Option<ReplaceableBinding>, WorktreeVmError> {
        let Some(durable) = &self.durable else {
            return Ok(None);
        };
        if self.pending.lock().await.contains_key(worktree_id) {
            return Ok(None);
        }
        if let Some(manifest) = source {
            durable.authorize_snapshot_source(manifest).await?;
        }
        if let Some(binding) = durable.load_before_start(worktree_id).await? {
            if matches!(
                self.adapter.status(&binding.process_handle).await,
                Ok(ProcessStatus::Running)
            ) {
                return Ok(None);
            }
        }
        match durable.select_own_row(worktree_id).await? {
            Some(row) => Ok(Some(self.replaceable_binding(durable, row, planned).await?)),
            None => Ok(None),
        }
    }

    /// The caller holds the guard of the worktree and the database admits one backend, so no
    /// start for this row runs any more. A row with a handle leads to its own VM alone: it is
    /// ended when it was never bound, and only asked for when it was. A row without a handle
    /// leads to a search that ends every VM whose recorded owner is proven dead, also one
    /// that was bound to another worktree; the sweep after a restart ends the same ones.
    async fn replaceable_binding(
        &self,
        durable: &WorktreeVmDurableStore,
        row: StoredBindingRow,
        planned: Option<&PlannedStart>,
    ) -> Result<ReplaceableBinding, WorktreeVmError> {
        let same_login =
            row.authenticated_session_id == durable.scope_strings()?.authenticated_session_id;
        let state = row.binding_state.as_str();
        if state == "terminated"
            || (state == "failed" && row.failure_reason.as_deref() == Some(RELEASED_VM_ENDED))
        {
            return Ok(ReplaceableBinding { row, ended: None });
        }
        let Some(stored) = StoredHandle::of(&row)? else {
            return match state {
                "failed" if same_login => Ok(ReplaceableBinding { row, ended: None }),
                // A build that did not record the handle before the start wrote this row.
                "reserved" | "failed" => {
                    match self
                        .check_step(RECLAIM_LIMIT, self.adapter.prove_no_unowned_vm())
                        .await
                    {
                        Ok(()) => Ok(ReplaceableBinding { row, ended: None }),
                        Err(detail) => Err(end_not_proven(&row, detail)),
                    }
                }
                state => Err(end_not_proven(
                    &row,
                    format!("its binding is in state {state} and names no VM"),
                )),
            };
        };
        let handle = stored.handle;
        let bound = matches!(state, "active" | "snapshotted");
        if (bound && handle.id.to_string() != row.binding_id)
            || handle.adapter_id.as_str() != row.adapter_id
            || handle.adapter_id != self.adapter.capabilities().adapter_id
        {
            return Err(end_not_proven(&row, "this adapter does not own the VM"));
        }
        let place = planned.map(|planned| planned.place.as_str());
        if let Some(stored) = stored
            .place
            .as_deref()
            .filter(|stored| Some(*stored) != place)
        {
            return Err(end_not_proven(
                &row,
                format!(
                    "it was started in `{stored}`, but Handshake now works in `{}`; set the \
                     earlier WSL distribution and work folder again",
                    place.unwrap_or("another place")
                ),
            ));
        }
        let ended = match state {
            "active" | "snapshotted" => self.prove_vm_ended(&handle).await,
            "reserved" | "failed" => self.end_unbound_vm(&handle).await,
            state => Err(format!("its binding is in state {state}")),
        };
        match ended {
            Ok(()) => Ok(ReplaceableBinding {
                row,
                ended: Some(handle),
            }),
            Err(detail) => Err(end_not_proven(&row, detail)),
        }
    }

    /// Ends the VM of a start that was planned under this handle and never bound.
    async fn end_unbound_vm(&self, handle: &ProcessHandle) -> Result<(), String> {
        self.check_step(RECLAIM_LIMIT, self.adapter.reclaim_planned(handle))
            .await?;
        self.prove_vm_ended(handle).await
    }

    /// The `failure_reason` for a start that the adapter refused. It waits for the rollback
    /// of the adapter. Without a proven end the next request checks the handle again.
    async fn end_refused_start(
        &self,
        planned: Option<&PlannedStart>,
        refused: &SandboxAdapterError,
    ) -> &'static str {
        // The caller gets this error only after the wait, or never if it gives up before.
        tracing::warn!(
            vm = planned.map(|planned| planned.handle.sandbox_internal_id.as_str()),
            error = %refused,
            "the adapter refused a VM start"
        );
        let Some(planned) = planned else {
            return RELEASED_END_NOT_PROVEN;
        };
        match self.end_unbound_vm(&planned.handle).await {
            Ok(()) => RELEASED_VM_ENDED,
            Err(detail) => {
                tracing::warn!(
                    vm = %planned.handle.sandbox_internal_id,
                    %detail,
                    "the end of a refused VM start is not proven"
                );
                RELEASED_END_NOT_PROVEN
            }
        }
    }

    /// One question of a check to the adapter. The shutdown ends the wait for the answer.
    async fn check_step<T>(
        &self,
        limit: Duration,
        answer: impl std::future::Future<Output = Result<T, SandboxAdapterError>>,
    ) -> Result<T, String> {
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => Err("Handshake is shutting down".to_owned()),
            answer = tokio::time::timeout(limit, answer) => match answer {
                Ok(answer) => answer.map_err(|error| error.to_string()),
                Err(_) => Err("the adapter did not answer in time".to_owned()),
            },
        }
    }

    /// Asks the owning adapter anew for exactly this VM. The process ledger is no
    /// proof: a dropped holder writes a STOP there as well.
    async fn prove_vm_ended(&self, handle: &ProcessHandle) -> Result<(), String> {
        let identity = DetachedProcessIdentity {
            process_uuid: handle.id,
            handle: handle.clone(),
            executable_sha256: None,
            os_creation_time_100ns: None,
        };
        match self
            .check_step(END_PROOF_LIMIT, self.adapter.detached_status(&identity))
            .await?
        {
            ProcessStatus::Exited { .. } | ProcessStatus::Killed { .. } | ProcessStatus::Ended => {
                Ok(())
            }
            status => Err(format!("the adapter answers {status:?}")),
        }
    }

    /// Snapshot a worktree VM after its in-guest warm agent has reported a
    /// loaded model. The returned manifest binds the raw VM snapshot to the
    /// warm-agent protocol version, ready nonce, guest model path, and model
    /// artifact hash. A later restore validates this manifest before rebinding
    /// the worktree so stale snapshots cannot masquerade as usable warm model
    /// state.
    pub async fn snapshot_warm_model(
        &self,
        worktree_id: &str,
        model_artifact_sha256: &str,
        model_guest_path: &str,
        ready: &WarmAgentGuestFrame,
    ) -> Result<WarmVmSnapshotManifest, WorktreeVmError> {
        validate_ready_frame(ready)?;
        let (ready_nonce, loaded_model_sha256, loaded_model_guest_path) = match ready {
            WarmAgentGuestFrame::Ready {
                ready_nonce,
                loaded_model_sha256,
                loaded_model_guest_path,
                ..
            } => (
                ready_nonce.as_str(),
                loaded_model_sha256.as_deref(),
                loaded_model_guest_path.as_deref(),
            ),
            _ => unreachable!("validate_ready_frame rejects non-ready frames"),
        };
        if loaded_model_sha256 != Some(model_artifact_sha256) {
            return Err(WarmAgentProtocolError::ModelHashMismatch {
                expected: model_artifact_sha256.to_string(),
                actual: loaded_model_sha256.unwrap_or("<missing>").to_string(),
            }
            .into());
        }
        if loaded_model_guest_path != Some(model_guest_path) {
            return Err(WarmAgentProtocolError::ModelGuestPathMismatch {
                expected: model_guest_path.to_string(),
                actual: loaded_model_guest_path.unwrap_or("<missing>").to_string(),
            }
            .into());
        }
        let snapshot = self.snapshot(worktree_id).await?;
        let mut manifest = WarmVmSnapshotManifest::new(
            worktree_id,
            model_artifact_sha256,
            model_guest_path,
            ready_nonce,
            snapshot.clone(),
        );
        if let Some(durable) = &self.durable {
            let stamp = async {
                let binding = durable.load(worktree_id, false).await?.ok_or_else(|| {
                    WorktreeVmError::NotBound {
                        worktree_id: worktree_id.to_string(),
                    }
                })?;
                if binding.binding_state != WorktreeVmBindingState::Snapshotted
                    || binding.latest_snapshot.as_ref() != Some(&snapshot)
                {
                    return Err(WorktreeVmError::StaleBinding {
                        worktree_id: worktree_id.to_string(),
                        operation: "warm snapshot provenance stamp",
                    });
                }
                let scope = durable.require_scope()?;
                Ok::<_, WorktreeVmError>(manifest.with_durable_source(
                    binding.binding_id,
                    binding.generation,
                    snapshot_resource_scope(scope),
                ))
            }
            .await;
            manifest = match stamp {
                Ok(manifest) => manifest,
                Err(error) => {
                    let _ = self.adapter.delete_snapshot(&snapshot).await;
                    return Err(error);
                }
            };
        }
        Ok(manifest)
    }

    /// Restore a warm-model snapshot only when its protocol, model hash, and
    /// guest model path still match the requested artifact. This is the
    /// warm-start guardrail: restored process state is usable only after the
    /// manifest proves it was captured from the same model identity and guest
    /// location that the caller is about to serve.
    pub async fn restore_warm_model(
        &self,
        manifest: &WarmVmSnapshotManifest,
        expected_model_artifact_sha256: &str,
        expected_model_guest_path: &str,
    ) -> Result<ProcessHandle, WorktreeVmError> {
        Ok(self
            .restore_warm_model_with_identity(
                manifest,
                expected_model_artifact_sha256,
                expected_model_guest_path,
            )
            .await?
            .handle)
    }

    pub(crate) async fn restore_warm_model_with_identity(
        &self,
        manifest: &WarmVmSnapshotManifest,
        expected_model_artifact_sha256: &str,
        expected_model_guest_path: &str,
    ) -> Result<WorktreeVmRestoreOutcome, WorktreeVmError> {
        manifest.validate_for_restore(expected_model_artifact_sha256, expected_model_guest_path)?;
        self.restore_serialized(&manifest.worktree_id, &manifest.snapshot, Some(manifest))
            .await
    }

    /// Tear down the worktree's bound VM (best-effort kill) and unbind it.
    pub async fn teardown_worktree_vm(&self, worktree_id: &str) -> Result<(), WorktreeVmError> {
        self.teardown_worktree_vm_inner(worktree_id, None).await
    }

    pub async fn teardown_worktree_vm_if_current(
        &self,
        worktree_id: &str,
        expected: &WorktreeVmBindingIdentity,
    ) -> Result<(), WorktreeVmError> {
        self.teardown_worktree_vm_inner(worktree_id, Some(expected))
            .await
    }

    /// Reconcile adapter-local ownership after another registry/process has
    /// already terminalized the canonical durable row. A terminal database row
    /// proves the external VM should be gone; it does not release an exact local
    /// adapter handle or its process-global committed-memory reservation.
    async fn reconcile_terminal_local_binding(
        &self,
        map: &mut HashMap<String, ProcessHandle>,
        worktree_id: &str,
        binding: &WorktreeVmBindingRecord,
    ) -> Result<(), WorktreeVmError> {
        debug_assert!(!binding.binding_state.is_live());
        let local = map.get(worktree_id).cloned();
        let pending = self.pending.lock().await.get(worktree_id).cloned();

        // Validate every local candidate before touching either one. A mismatch
        // is an ABA successor or state drift and must fail closed without a
        // partial kill.
        for candidate in [local.as_ref(), pending.as_ref()].into_iter().flatten() {
            if candidate != &binding.process_handle {
                return Err(WorktreeVmError::StaleBinding {
                    worktree_id: worktree_id.to_string(),
                    operation: "terminal local reconciliation",
                });
            }
        }

        if local.as_ref() == Some(&binding.process_handle) {
            self.adapter
                .kill(&binding.process_handle, Signal::Term)
                .await?;
        } else if pending.as_ref() == Some(&binding.process_handle) {
            self.adapter
                .kill(&binding.process_handle, Signal::Term)
                .await?;
        }
        if pending.as_ref() == Some(&binding.process_handle) {
            self.pending.lock().await.remove(worktree_id);
        }
        Ok(())
    }

    async fn teardown_worktree_vm_inner(
        &self,
        worktree_id: &str,
        expected: Option<&WorktreeVmBindingIdentity>,
    ) -> Result<(), WorktreeVmError> {
        let _worktree_guard = self.worktree_guard(worktree_id).await?;
        let mut map = self.persistent.lock().await;
        if let Some(durable) = &self.durable {
            let binding = durable.load(worktree_id, false).await?;
            if binding.is_none() {
                let local = map.get(worktree_id).cloned();
                let pending = self.pending.lock().await.get(worktree_id).cloned();

                // A missing canonical row is idempotent only when this registry
                // owns no local candidate. Validate BOTH maps before touching a
                // process: cancelled replacement creation can legitimately leave
                // an old committed local handle plus a different pending handle.
                // Choosing one by map order would orphan the other or destroy an
                // ABA successor while falsely reporting successful cleanup.
                let cleanup = if let Some(expected) = expected {
                    for candidate in [local.as_ref(), pending.as_ref()].into_iter().flatten() {
                        if candidate != &expected.process_handle {
                            return Err(WorktreeVmError::StaleBinding {
                                worktree_id: worktree_id.to_string(),
                                operation: "owned teardown",
                            });
                        }
                    }
                    (local.is_some() || pending.is_some())
                        .then(|| (expected.process_handle.clone(), expected.binding_id))
                } else {
                    match (local.as_ref(), pending.as_ref()) {
                        (Some(local), Some(pending)) if local != pending => {
                            return Err(WorktreeVmError::StaleBinding {
                                worktree_id: worktree_id.to_string(),
                                operation: "absent-row teardown",
                            });
                        }
                        (Some(handle), _) | (None, Some(handle)) => {
                            Some((handle.clone(), handle.id))
                        }
                        (None, None) => None,
                    }
                };

                if let Some((handle, process_uuid)) = cleanup.as_ref() {
                    let detached = !matches!(
                        self.adapter.status(handle).await,
                        Ok(crate::sandbox::ProcessStatus::Running)
                    );
                    if detached {
                        self.adapter
                            .reclaim_detached(
                                &DetachedProcessIdentity {
                                    process_uuid: *process_uuid,
                                    handle: handle.clone(),
                                    executable_sha256: None,
                                    os_creation_time_100ns: None,
                                },
                                Signal::Term,
                            )
                            .await?;
                    } else {
                        self.adapter.kill(handle, Signal::Term).await?;
                    }
                }
                let ended = cleanup.map(|(handle, _)| handle);
                if let Some(handle) = &ended {
                    if map.get(worktree_id) == Some(handle) {
                        map.remove(worktree_id);
                    }
                    let mut pending = self.pending.lock().await;
                    if pending.get(worktree_id) == Some(handle) {
                        pending.remove(worktree_id);
                    }
                }
                // Success needs a row that tells about the end, or that nothing was ever there.
                // This person may have a row under another login, which `load` does not show.
                let row = durable.select_own_row(worktree_id).await?;
                let still_open = match (&row, expected, &ended) {
                    (None, None, None) => return Ok(()),
                    (Some(row), Some(expected), _) if row.generation > expected.generation => {
                        return Ok(());
                    }
                    (None, _, _) | (_, Some(_), _) => {
                        return Err(WorktreeVmError::BindingMissing {
                            worktree_id: worktree_id.to_string(),
                            local: if ended.is_some() {
                                "the microVM that this registry held was ended"
                            } else {
                                "this registry holds no microVM for it"
                            },
                        });
                    }
                    // Another VM of a later login is not the business of this teardown.
                    (Some(row), None, Some(ended)) => {
                        row.is_open()
                            && StoredHandle::of(row)?.is_some_and(|stored| &stored.handle == ended)
                    }
                    (Some(row), None, None) => row.is_open() || row.end_is_unproven()?,
                };
                return match row {
                    Some(row) if still_open => Err(WorktreeVmError::BindingStillOpen {
                        worktree_id: worktree_id.to_string(),
                        state: row.binding_state,
                    }),
                    _ => Ok(()),
                };
            }
            if let Some(expected) = expected {
                let binding = binding
                    .as_ref()
                    .expect("absent durable binding returned through the reconciliation branch");
                if binding.binding_id != expected.binding_id
                    || binding.generation != expected.generation
                    || binding.process_handle != expected.process_handle
                {
                    return Err(WorktreeVmError::StaleBinding {
                        worktree_id: worktree_id.to_string(),
                        operation: "owned teardown",
                    });
                }
            }
            if let Some(binding) = binding
                .as_ref()
                .filter(|binding| binding.binding_state.is_live())
            {
                let detached = !matches!(
                    self.adapter.status(&binding.process_handle).await,
                    Ok(crate::sandbox::ProcessStatus::Running)
                );
                if detached {
                    self.adapter
                        .reclaim_detached(
                            &DetachedProcessIdentity {
                                process_uuid: binding.binding_id,
                                handle: binding.process_handle.clone(),
                                executable_sha256: None,
                                os_creation_time_100ns: None,
                            },
                            Signal::Term,
                        )
                        .await?;
                } else {
                    self.adapter
                        .kill(&binding.process_handle, Signal::Term)
                        .await?;
                }
                durable.mark_terminated(&binding).await?;
                map.remove(worktree_id);
                self.pending.lock().await.remove(worktree_id);
                return Ok(());
            }

            let binding = binding
                .as_ref()
                .expect("absent durable binding returned through the reconciliation branch");
            self.reconcile_terminal_local_binding(&mut map, worktree_id, binding)
                .await?;
            map.remove(worktree_id);
            return Ok(());
        }

        let handle =
            map.get(worktree_id)
                .cloned()
                .or(self.pending.lock().await.get(worktree_id).cloned());
        let Some(handle) = handle else {
            return Ok(());
        };
        if let Some(expected) = expected {
            let current = transient_binding_identity(&handle);
            if &current != expected {
                return Err(WorktreeVmError::StaleBinding {
                    worktree_id: worktree_id.to_string(),
                    operation: "owned teardown",
                });
            }
        }
        self.adapter.kill(&handle, Signal::Term).await?;
        map.remove(worktree_id);
        self.pending.lock().await.remove(worktree_id);
        Ok(())
    }

    /// Whether a microVM is currently bound to `worktree_id`.
    pub async fn is_bound(&self, worktree_id: &str) -> bool {
        self.resolve_worktree_vm(worktree_id).await.is_ok()
    }

    /// Resolve the currently bound VM. A fresh registry instance consults the
    /// durable row and asks the adapter to prove that exact handle is still
    /// running. An adapter that cannot adopt it produces a named fail-closed
    /// error instead of silently booting a replacement.
    pub async fn resolve_worktree_vm(
        &self,
        worktree_id: &str,
    ) -> Result<ProcessHandle, WorktreeVmError> {
        let mut map = self.persistent.lock().await;
        let Some(durable) = &self.durable else {
            return map
                .get(worktree_id)
                .cloned()
                .ok_or_else(|| WorktreeVmError::NotBound {
                    worktree_id: worktree_id.to_string(),
                });
        };
        let binding =
            durable
                .load(worktree_id, true)
                .await?
                .ok_or_else(|| WorktreeVmError::NotBound {
                    worktree_id: worktree_id.to_string(),
                })?;
        self.adopt_durable_binding(&mut map, binding).await
    }

    /// Read this caller's durable binding, including terminal state, for
    /// diagnostics and independent embedded-SurrealDB verification.
    pub async fn durable_binding(
        &self,
        worktree_id: &str,
    ) -> Result<Option<WorktreeVmBindingRecord>, WorktreeVmError> {
        match &self.durable {
            Some(durable) => durable.load(worktree_id, false).await,
            None => Ok(None),
        }
    }

    async fn adopt_durable_binding(
        &self,
        map: &mut HashMap<String, ProcessHandle>,
        binding: WorktreeVmBindingRecord,
    ) -> Result<ProcessHandle, WorktreeVmError> {
        if map
            .get(&binding.worktree_id)
            .is_some_and(|local| local != &binding.process_handle)
        {
            return Err(WorktreeVmError::StaleBinding {
                worktree_id: binding.worktree_id,
                operation: "durable handle adoption",
            });
        }
        match self.adapter.status(&binding.process_handle).await {
            Ok(crate::sandbox::ProcessStatus::Running) => {
                map.insert(binding.worktree_id.clone(), binding.process_handle.clone());
                Ok(binding.process_handle)
            }
            Ok(status) => Err(WorktreeVmError::DurableHandleUnavailable {
                worktree_id: binding.worktree_id,
                adapter_id: binding.adapter_id,
                reason: format!("persisted handle is not running: {status:?}"),
            }),
            Err(error) => Err(WorktreeVmError::DurableHandleUnavailable {
                worktree_id: binding.worktree_id,
                adapter_id: binding.adapter_id,
                reason: error.to_string(),
            }),
        }
    }
}

const EVENT_RESERVED: &str = "TASK_INTENT_RECORDED";
const EVENT_STARTED: &str = "SESSION_STARTED";
const EVENT_RESTORED: &str = "TRACE_REPLAYED";
const EVENT_SNAPSHOTTED: &str = "ARTIFACT_STORED";
const EVENT_TERMINATED: &str = "SESSION_COMPLETED";
const EVENT_COMPENSATED: &str = "SESSION_FAILED";

/// `failure_reason` of a released reservation whose VM was killed with proof or never started.
const RELEASED_VM_ENDED: &str = "reservation_released_vm_ended";
/// `failure_reason` of every other release. The refusal of a start or a restore alone, and
/// a reservation that got too old, do not prove that nothing runs.
const RELEASED_END_NOT_PROVEN: &str = "reservation_released";

/// For all database questions about the right of one caller. Much shorter than the statement limit of
/// the storage (300 s), because every worktree of the registry waits for the question before a start.
/// The coordinator waits as long for the workspace Create of a caller.
const CALLER_CHECK_LIMIT: Duration = Duration::from_secs(5);
const END_PROOF_LIMIT: Duration = Duration::from_secs(60);
/// Covers the rollback of a failed start, which the adapter waits for, and the reclaim.
const RECLAIM_LIMIT: Duration = Duration::from_secs(150);

/// What `process_handle_json` holds. Rows of earlier builds hold the bare handle.
#[derive(Debug, Serialize, Deserialize)]
struct StoredHandle {
    #[serde(flatten)]
    handle: ProcessHandle,
    /// [`PlannedStart::place`]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<String>,
}

impl StoredHandle {
    fn of(row: &StoredBindingRow) -> Result<Option<Self>, serde_json::Error> {
        if row.process_handle_json.is_empty() {
            return Ok(None);
        }
        serde_json::from_str(&row.process_handle_json).map(Some)
    }
}

impl StoredBindingRow {
    fn is_open(&self) -> bool {
        matches!(
            self.binding_state.as_str(),
            "reserved" | "active" | "snapshotted"
        )
    }

    /// A released start whose planned VM may still run.
    fn end_is_unproven(&self) -> Result<bool, serde_json::Error> {
        Ok(self.binding_state == "failed"
            && self.failure_reason.as_deref() != Some(RELEASED_VM_ENDED)
            && StoredHandle::of(self)?.is_some())
    }
}

/// A binding that a new reservation may replace, as it was read.
struct ReplaceableBinding {
    row: StoredBindingRow,
    /// The VM whose end the adapter just proved. `None` when the row itself says
    /// that no VM is left.
    ended: Option<ProcessHandle>,
}

fn end_not_proven(row: &StoredBindingRow, detail: impl std::fmt::Display) -> WorktreeVmError {
    WorktreeVmError::DurableHandleUnavailable {
        worktree_id: row.worktree_id.clone(),
        adapter_id: row.adapter_id.clone(),
        reason: format!(
            "the end of the VM that was bound before is not proven: {detail}. A later request \
             checks it again"
        ),
    }
}

#[derive(Clone, Debug)]
struct DurableScopeStrings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct RecordIdBindings {
    record_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct ReserveBindingBindings {
    record_id: String,
    reservation_id: String,
    worktree_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    updated_at_unix_ms: i64,
    event_id: String,
    event_type: String,
    event_payload_hash: String,
    prior_binding_id: Option<String>,
    prior_binding_state: Option<String>,
    prior_generation: Option<i64>,
    prior_process_handle_json: Option<String>,
    prior_authenticated_session_id: Option<String>,
    planned_adapter_id: String,
    planned_process_handle_json: String,
    ended_handle_id: Option<String>,
    ended_adapter_id: Option<String>,
    ended_sandbox_internal_id: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct PersistReservedBindingBindings {
    record_id: String,
    reservation_id: String,
    binding_id: String,
    adapter_id: String,
    process_handle_json: String,
    latest_snapshot_json: Option<String>,
    binding_state: String,
    updated_at_unix_ms: i64,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    event_id: String,
    event_type: String,
    event_payload_hash: String,
}

#[derive(Debug, SurrealValue)]
struct FencedBindingMutationBindings {
    record_id: String,
    binding_id: String,
    generation: i64,
    latest_snapshot_json: Option<String>,
    updated_at_unix_ms: i64,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    event_id: String,
    event_type: String,
    event_payload_hash: String,
}

#[derive(Debug, SurrealValue)]
struct ReleaseReservationBindings {
    record_id: String,
    reservation_id: String,
    failure_reason: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    updated_at_unix_ms: i64,
    event_id: String,
    event_type: String,
    event_payload_hash: String,
}

#[derive(Debug, SurrealValue)]
struct StoredBindingRow {
    binding_id: String,
    worktree_id: String,
    adapter_id: String,
    process_handle_json: String,
    latest_snapshot_json: Option<String>,
    binding_state: String,
    generation: i64,
    failure_reason: Option<String>,
    reservation_id: Option<String>,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    updated_at_unix_ms: i64,
    event_ledger_event_id: String,
    event_ledger_event_type: String,
    event_ledger_payload_hash: String,
}

#[derive(Debug, SurrealValue)]
struct ReceiptBindings {
    event_id: String,
    record_id: String,
    worktree_id: String,
    binding_id: String,
    binding_state: String,
    event_type: String,
    event_payload_hash: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct StoredReceiptRow {
    event_id: String,
    event_sequence: i64,
}

impl WorktreeVmDurableStore {
    fn require_scope(&self) -> Result<&ResourceScope, WorktreeVmError> {
        let scope = self
            .access
            .write_scope()
            .ok_or(WorktreeVmError::ScopeRequired)?;
        if scope.authenticated_session.is_none() {
            return Err(WorktreeVmError::AuthenticatedSessionScopeRequired);
        }
        if scope.access_space.is_none() {
            return Err(WorktreeVmError::AccessSpaceScopeRequired);
        }
        if scope.workspace.is_none() {
            return Err(WorktreeVmError::WorkspaceScopeRequired);
        }
        Ok(scope)
    }

    /// The statements of this store run as the system, so the right of a signed-in caller is
    /// asked for here, with the open operation of the caller. Without a signed-in user the
    /// caller is Handshake itself.
    ///
    /// The answer holds for the moment of the question. A right that is revoked between it and
    /// the next step does not stop that step.
    async fn authorize_caller(&self, action: VmAction) -> Result<(), WorktreeVmError> {
        let Some(caller) = current_record_user_scope() else {
            return Ok(());
        };
        let scope = self.scope_strings()?;
        let fits = current_model_lane_subject().is_some_and(|subject| {
            subject.kind == ResourceKind::Workspace && subject.external_id == scope.workspace_id
        }) && caller.capability_id == "fs.write"
            && matches!(
                caller.action,
                ResourceAction::Create | ResourceAction::Update
            )
            && caller.workspace_id.as_deref() == Some(scope.workspace_id.as_str())
            && caller.session_id == scope.authenticated_session_id;
        if !fits {
            return Err(WorktreeVmError::CallerNotAuthorized {
                reason: "its open operation is not a change of this workspace under this login",
            });
        }
        let grant_id = self
            .current_workspace_grant(&caller, &scope, caller.action)
            .await?;
        if caller.grant_id.as_deref() != Some(grant_id.as_str()) {
            return Err(WorktreeVmError::CallerNotAuthorized {
                reason: "the right of its open operation was replaced",
            });
        }
        // A recovery or a later wave runs under the Update of its request. A new VM needs the
        // right to create as well; any Create right of this login on the workspace will do.
        if action == VmAction::Start && caller.action == ResourceAction::Update {
            self.current_workspace_grant(&caller, &scope, ResourceAction::Create)
                .await?;
        }
        Ok(())
    }

    /// Asks the database for the right of this login to `action` on the workspace of `scope`.
    async fn current_workspace_grant(
        &self,
        caller: &RecordUserScope,
        scope: &DurableScopeStrings,
        action: ResourceAction,
    ) -> Result<String, WorktreeVmError> {
        let request = AuthorizationRequest {
            session_token: caller.session_token.clone(),
            channel_binding_hash: caller.channel_binding_hash.clone(),
            capability_id: caller.capability_id.clone(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: scope.workspace_id.clone(),
            action,
        };
        let decision = match configured_capability_registry() {
            Some(registry) => {
                self.storage
                    .authorize_profiled_resource(&registry, request)
                    .await
            }
            None => self.storage.authorize_protected_resource(request).await,
        };
        let decision = match decision {
            Ok(decision) => decision,
            Err(ResourceAuthorityError::Storage(error)) => return Err(error.into()),
            Err(_) => {
                return Err(WorktreeVmError::CallerNotAuthorized {
                    reason: "the database gives this login no such right",
                })
            }
        };
        if decision.resource_id != caller.resource_id
            || decision.account_id != scope.owner_account_id
            || decision.principal_id != scope.actor_principal_id
            || decision.session_id != scope.authenticated_session_id
            || decision.access_space_id != scope.access_space_id
        {
            return Err(WorktreeVmError::CallerNotAuthorized {
                reason: "the right belongs to another person or place",
            });
        }
        Ok(decision.grant_id)
    }

    /// Gives a reservation back for which nothing was started, and returns why.
    async fn release_unstarted(
        &self,
        worktree_id: &str,
        reservation_id: Uuid,
        refused: WorktreeVmError,
    ) -> WorktreeVmError {
        match self
            .release_reservation(worktree_id, reservation_id, RELEASED_VM_ENDED)
            .await
        {
            Ok(()) => refused,
            Err(compensation) => WorktreeVmError::CompensationFailed {
                worktree_id: worktree_id.to_string(),
                operation: "refused start reservation compensation",
                primary: refused.to_string(),
                cleanup: compensation.to_string(),
            },
        }
    }

    fn serialization_key(&self, worktree_id: &str) -> Result<String, WorktreeVmError> {
        self.require_scope()?;
        Ok(format!("worktree-vm:{worktree_id}"))
    }

    fn serializer(&self, worktree_id: &str) -> Result<Arc<Mutex<()>>, WorktreeVmError> {
        let key = self.serialization_key(worktree_id)?;
        let serializers = DURABLE_SERIALIZERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
        let mut serializers = serializers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        serializers.retain(|_, serializer| serializer.strong_count() > 0);
        if let Some(serializer) = serializers.get(&key).and_then(Weak::upgrade) {
            return Ok(serializer);
        }
        let serializer = Arc::new(Mutex::new(()));
        serializers.insert(key, Arc::downgrade(&serializer));
        Ok(serializer)
    }

    fn scope_strings(&self) -> Result<DurableScopeStrings, WorktreeVmError> {
        let scope = self.require_scope()?;
        Ok(DurableScopeStrings {
            owner_account_id: scope.owner_account_id.as_uuid().to_string(),
            actor_principal_id: scope.actor_principal_id.as_uuid().to_string(),
            authenticated_session_id: scope
                .authenticated_session
                .ok_or(WorktreeVmError::AuthenticatedSessionScopeRequired)?
                .as_uuid()
                .to_string(),
            access_space_id: scope
                .access_space
                .ok_or(WorktreeVmError::AccessSpaceScopeRequired)?
                .as_uuid()
                .to_string(),
            workspace_id: scope
                .workspace
                .as_ref()
                .ok_or(WorktreeVmError::WorkspaceScopeRequired)?
                .as_str()
                .to_owned(),
        })
    }

    fn record_id(&self, worktree_id: &str) -> Result<String, WorktreeVmError> {
        let mut digest = Sha256::new();
        digest.update(b"handshake.worktree-vm-binding.v1\0");
        digest.update(self.serialization_key(worktree_id)?.as_bytes());
        Ok(hex::encode(digest.finalize()))
    }

    fn event_digest(&self, domain: &[u8], values: &[&str]) -> Result<String, WorktreeVmError> {
        let login = self.scope_strings()?.authenticated_session_id;
        self.event_digest_of_login(&login, domain, values)
    }

    fn event_digest_of_login(
        &self,
        login: &str,
        domain: &[u8],
        values: &[&str],
    ) -> Result<String, WorktreeVmError> {
        let scope = self.scope_strings()?;
        let mut digest = Sha256::new();
        digest.update(domain);
        for value in [
            scope.owner_account_id.as_str(),
            scope.actor_principal_id.as_str(),
            login,
            scope.access_space_id.as_str(),
            scope.workspace_id.as_str(),
        ]
        .into_iter()
        .chain(values.iter().copied())
        {
            digest.update([0]);
            digest.update(value.as_bytes());
        }
        Ok(hex::encode(digest.finalize()))
    }

    fn event_id(
        &self,
        record_id: &str,
        event_type: &str,
        operation_identity: &str,
    ) -> Result<String, WorktreeVmError> {
        Ok(format!(
            "wvm-{}",
            self.event_digest(
                b"handshake.worktree-vm-event-id.v1",
                &[record_id, event_type, operation_identity],
            )?
        ))
    }

    /// The id of the receipt that `login` got for exactly this snapshot of this
    /// binding.
    fn snapshot_event_id(
        &self,
        login: &str,
        record_id: &str,
        binding_id: &str,
        snapshot_json: &str,
    ) -> Result<String, WorktreeVmError> {
        let operation_identity = self.event_digest_of_login(
            login,
            b"handshake.worktree-vm-snapshot-operation.v1",
            &[binding_id, snapshot_json],
        )?;
        Ok(format!(
            "wvm-{}",
            self.event_digest_of_login(
                login,
                b"handshake.worktree-vm-event-id.v1",
                &[record_id, EVENT_SNAPSHOTTED, &operation_identity],
            )?
        ))
    }

    fn event_payload_hash(
        &self,
        record_id: &str,
        row: &StoredBindingRow,
    ) -> Result<String, WorktreeVmError> {
        Ok(Self::event_payload_hash_for_values(
            record_id,
            &row.worktree_id,
            &row.binding_id,
            &row.binding_state,
            &row.event_ledger_event_type,
        ))
    }

    fn event_payload_hash_for_values(
        record_id: &str,
        worktree_id: &str,
        binding_id: &str,
        binding_state: &str,
        event_type: &str,
    ) -> String {
        let payload = serde_json::json!({
            "binding_id": binding_id,
            "binding_state": binding_state,
            "record_id": record_id,
            "transition_event_type": event_type,
            "worktree_id": worktree_id,
        });
        sha256_hex(&canonical_json_bytes(&payload))
    }

    fn validate_receipt_type(row: &StoredBindingRow) -> Result<(), WorktreeVmError> {
        let valid = match row.binding_state.as_str() {
            "reserved" => row.event_ledger_event_type == EVENT_RESERVED,
            "active" => row.event_ledger_event_type == EVENT_STARTED,
            "snapshotted" => matches!(
                row.event_ledger_event_type.as_str(),
                EVENT_RESTORED | EVENT_SNAPSHOTTED
            ),
            "terminated" => row.event_ledger_event_type == EVENT_TERMINATED,
            "failed" => row.event_ledger_event_type == EVENT_COMPENSATED,
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(WorktreeVmError::EventLedgerReceiptMismatch)
        }
    }

    fn scoped_record_bindings(
        &self,
        worktree_id: &str,
    ) -> Result<RecordIdBindings, WorktreeVmError> {
        let scope = self.scope_strings()?;
        Ok(RecordIdBindings {
            record_id: self.record_id(worktree_id)?,
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
        })
    }

    async fn verify_receipt_linkage(
        &self,
        worktree_id: &str,
        row: &StoredBindingRow,
    ) -> Result<(), WorktreeVmError> {
        Self::validate_receipt_type(row)?;
        let record_id = self.record_id(worktree_id)?;
        let expected_hash = self.event_payload_hash(&record_id, row)?;
        if row.worktree_id != worktree_id || row.event_ledger_payload_hash != expected_hash {
            return Err(WorktreeVmError::EventLedgerReceiptMismatch);
        }
        let scope = self.scope_strings()?;
        self.verify_receipt(ReceiptBindings {
            event_id: row.event_ledger_event_id.clone(),
            record_id,
            worktree_id: worktree_id.to_owned(),
            binding_id: row.binding_id.clone(),
            binding_state: row.binding_state.clone(),
            event_type: row.event_ledger_event_type.clone(),
            event_payload_hash: expected_hash,
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            // The row was authorized before; its receipt was written by its own login.
            authenticated_session_id: row.authenticated_session_id.clone(),
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
        })
        .await
    }

    async fn verify_receipt(&self, bindings: ReceiptBindings) -> Result<(), WorktreeVmError> {
        let event_id = bindings.event_id.clone();
        let rows = self
            .storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<StoredReceiptRow, _>(
                            r#"
                            SELECT event_id, event_sequence
                            FROM kernel_event_ledger
                            WHERE id = type::record('kernel_event_ledger', $event_id)
                              AND event_id = $event_id
                              AND idempotency_key = $event_id
                              AND event_version = 'kernel_event_v1'
                              AND kernel_task_run_id = $workspace_id
                              AND session_run_id = $authenticated_session_id
                              AND aggregate_type = 'worktree_vm_binding'
                              AND aggregate_id = $record_id
                              AND event_type = $event_type
                              AND actor_kind = 'operator'
                              AND actor_id = $actor_principal_id
                              AND payload_hash = $event_payload_hash
                              AND source_component = 'worktree_vm_registry'
                              AND payload.transition_event_type = $event_type
                              AND payload.record_id = $record_id
                              AND payload.worktree_id = $worktree_id
                              AND payload.binding_id = $binding_id
                              AND payload.binding_state = $binding_state
                              AND owner_account_id = $owner_account_id
                              AND actor_principal_id = $actor_principal_id
                              AND authenticated_session_id = $authenticated_session_id
                              AND access_space_id = $access_space_id
                              AND workspace_id = $workspace_id
                              AND event_sequence > 0
                            LIMIT 2;
                            "#,
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        match rows.as_slice() {
            [receipt] if receipt.event_id == event_id && receipt.event_sequence > 0 => Ok(()),
            [] => Err(WorktreeVmError::EventLedgerReceiptMissing),
            [_] => Err(WorktreeVmError::EventLedgerReceiptMismatch),
            _ => Err(WorktreeVmError::EventLedgerReceiptAmbiguous),
        }
    }

    /// `prior` is the binding that this reservation may replace. The transaction
    /// replaces it only when it is still exactly as it was read. `planned` is stored before
    /// anything starts, so that a later request finds the VM of a start that was cut off.
    async fn reserve(
        &self,
        worktree_id: &str,
        prior: Option<&ReplaceableBinding>,
        planned: Option<&PlannedStart>,
    ) -> Result<Uuid, WorktreeVmError> {
        let scope = self.scope_strings()?;
        let planned_process_handle_json = planned
            .map(|planned| {
                serde_json::to_string(&StoredHandle {
                    handle: planned.handle.clone(),
                    place: Some(planned.place.clone()),
                })
            })
            .transpose()?
            .unwrap_or_default();
        let reservation_id = Uuid::now_v7();
        let reservation_text = reservation_id.to_string();
        let record_id = self.record_id(worktree_id)?;
        let event_type = EVENT_RESERVED.to_owned();
        let event_id = self.event_id(&record_id, &event_type, &reservation_text)?;
        let event_payload_hash = Self::event_payload_hash_for_values(
            &record_id,
            worktree_id,
            &reservation_text,
            "reserved",
            &event_type,
        );
        let ended = prior.and_then(|prior| prior.ended.as_ref());
        let bindings = ReserveBindingBindings {
            record_id,
            reservation_id: reservation_text.clone(),
            worktree_id: worktree_id.to_owned(),
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
            updated_at_unix_ms: chrono::Utc::now().timestamp_millis(),
            event_id,
            event_type,
            event_payload_hash,
            prior_binding_id: prior.map(|prior| prior.row.binding_id.clone()),
            prior_binding_state: prior.map(|prior| prior.row.binding_state.clone()),
            prior_generation: prior.map(|prior| prior.row.generation),
            prior_process_handle_json: prior.map(|prior| prior.row.process_handle_json.clone()),
            prior_authenticated_session_id: prior
                .map(|prior| prior.row.authenticated_session_id.clone()),
            planned_adapter_id: planned
                .map(|planned| planned.handle.adapter_id.as_str().to_owned())
                .unwrap_or_default(),
            planned_process_handle_json,
            ended_handle_id: ended.map(|handle| handle.id.to_string()),
            ended_adapter_id: ended.map(|handle| handle.adapter_id.as_str().to_owned()),
            ended_sandbox_internal_id: ended.map(|handle| handle.sandbox_internal_id.clone()),
        };
        let rows = self
            .storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredBindingRow, _>(
                            r#"
                            BEGIN TRANSACTION;
                            LET $record = type::record('worktree_vm_bindings', $record_id);
                            LET $existing = (SELECT binding_id, worktree_id, adapter_id,
                                process_handle_json, latest_snapshot_json, binding_state,
                                generation, failure_reason, reservation_id, owner_account_id,
                                actor_principal_id, authenticated_session_id, access_space_id,
                                workspace_id, updated_at_unix_ms,
                                record::id(event_ledger_event_id) AS event_ledger_event_id,
                                event_ledger_event_type, event_ledger_payload_hash FROM $record
                                WHERE owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                  AND event_ledger_event_id.owner_account_id = $owner_account_id
                                  AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                  AND event_ledger_event_id.authenticated_session_id = authenticated_session_id
                                  AND event_ledger_event_id.access_space_id = $access_space_id
                                  AND event_ledger_event_id.workspace_id = $workspace_id
                                  AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                  AND event_ledger_event_id.aggregate_id = $record_id
                                  AND event_ledger_event_id.event_type = event_ledger_event_type
                                  AND event_ledger_event_id.payload.transition_event_type = event_ledger_event_type
                                  AND event_ledger_event_id.payload_hash = event_ledger_payload_hash
                                  AND event_ledger_event_id.payload.record_id = $record_id
                                  AND event_ledger_event_id.payload.worktree_id = worktree_id
                                  AND event_ledger_event_id.payload.binding_id = binding_id
                                  AND event_ledger_event_id.payload.binding_state = binding_state);
                            IF array::len($existing) = 0
                               OR ($existing[0].binding_id = $prior_binding_id
                                   AND $existing[0].binding_state = $prior_binding_state
                                   AND $existing[0].generation = $prior_generation
                                   AND $existing[0].process_handle_json = $prior_process_handle_json
                                   AND $existing[0].authenticated_session_id = $prior_authenticated_session_id) {
                                IF array::len($existing) = 0 AND record::exists($record) { THROW 'HSK-WORKTREE-VM-SCOPE-DENIED'; };
                                IF $ended_handle_id != NONE {
                                    LET $other_starts = (SELECT VALUE process_uuid FROM kernel_process_lifecycle
                                        WHERE (metadata.sandbox_handle_id = $ended_handle_id
                                               OR sandbox_internal_id = $ended_sandbox_internal_id)
                                          AND (metadata.sandbox_handle_id != $ended_handle_id
                                               OR sandbox_internal_id != $ended_sandbox_internal_id
                                               OR sandbox_adapter_id != $ended_adapter_id
                                               OR owner_account_id != $owner_account_id
                                               OR actor_principal_id != $actor_principal_id
                                               OR access_space_id != $access_space_id
                                               OR workspace_id != $workspace_id));
                                    IF array::len($other_starts) != 0 { THROW 'HSK-WORKTREE-VM-END-NOT-PROVEN'; };
                                };
                                LET $next_generation = IF array::len($existing) = 0 { 1 } ELSE { $existing[0].generation + 1 };
                                LET $prior = (SELECT event_id FROM kernel_event_ledger
                                    WHERE idempotency_key = $event_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id LIMIT 2);
                                IF array::len($prior) != 0 { THROW 'worktree VM reservation EventLedger receipt is orphaned or ambiguous'; };
                                LET $ledger = CREATE type::record('kernel_event_ledger', $event_id) CONTENT {
                                    event_id: $event_id, event_version: 'kernel_event_v1',
                                    kernel_task_run_id: $workspace_id,
                                    session_run_id: $authenticated_session_id,
                                    aggregate_type: 'worktree_vm_binding', aggregate_id: $record_id,
                                    idempotency_key: $event_id, event_type: $event_type,
                                    actor_kind: 'operator', actor_id: $actor_principal_id,
                                    causation_id: IF array::len($existing) = 0 { NONE } ELSE { $existing[0].event_ledger_event_id },
                                    correlation_id: $record_id, payload_hash: $event_payload_hash,
                                    source_component: 'worktree_vm_registry',
                                    payload: { transition_event_type: $event_type,
                                        record_id: $record_id, worktree_id: $worktree_id,
                                        binding_id: $reservation_id,
                                        binding_state: 'reserved' },
                                    wsids: [$workspace_id],
                                    owner_account_id: $owner_account_id,
                                    actor_principal_id: $actor_principal_id,
                                    authenticated_session_id: $authenticated_session_id,
                                    access_space_id: $access_space_id, workspace_id: $workspace_id,
                                    created_at: time::now()
                                };
                                LET $stored = IF array::len($existing) = 0 {
                                  CREATE $record CONTENT {
                                    binding_id: $reservation_id, worktree_id: $worktree_id,
                                    adapter_id: $planned_adapter_id,
                                    process_handle_json: $planned_process_handle_json,
                                    latest_snapshot_json: NONE, binding_state: 'reserved',
                                    generation: $next_generation, failure_reason: NONE,
                                    reservation_id: $reservation_id,
                                    owner_account_id: $owner_account_id,
                                    actor_principal_id: $actor_principal_id,
                                    authenticated_session_id: $authenticated_session_id,
                                    access_space_id: $access_space_id,
                                    workspace_id: $workspace_id,
                                    updated_at_unix_ms: $updated_at_unix_ms,
                                    event_ledger_event_id: type::record('kernel_event_ledger', $event_id),
                                    event_ledger_event_type: $event_type,
                                    event_ledger_payload_hash: $event_payload_hash
                                  }
                                } ELSE {
                                  UPDATE $record CONTENT {
                                    binding_id: $reservation_id, worktree_id: $worktree_id,
                                    adapter_id: $planned_adapter_id,
                                    process_handle_json: $planned_process_handle_json,
                                    latest_snapshot_json: $existing[0].latest_snapshot_json, binding_state: 'reserved',
                                    generation: $next_generation,
                                    failure_reason: NONE, reservation_id: $reservation_id,
                                    owner_account_id: $owner_account_id,
                                    actor_principal_id: $actor_principal_id,
                                    authenticated_session_id: $authenticated_session_id,
                                    access_space_id: $access_space_id,
                                    workspace_id: $workspace_id,
                                    updated_at_unix_ms: $updated_at_unix_ms,
                                    event_ledger_event_id: type::record('kernel_event_ledger', $event_id),
                                    event_ledger_event_type: $event_type,
                                    event_ledger_payload_hash: $event_payload_hash
                                }
                                WHERE binding_id = $prior_binding_id
                                  AND binding_state = $prior_binding_state
                                  AND generation = $prior_generation
                                  AND process_handle_json = $prior_process_handle_json
                                  AND authenticated_session_id = $prior_authenticated_session_id
                                  AND owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                };
                                LET $verified = (SELECT binding_id, worktree_id, adapter_id,
                                    process_handle_json, latest_snapshot_json, binding_state,
                                    generation, failure_reason, reservation_id, owner_account_id,
                                    actor_principal_id, authenticated_session_id, access_space_id,
                                    workspace_id, updated_at_unix_ms,
                                    record::id(event_ledger_event_id) AS event_ledger_event_id,
                                    event_ledger_event_type, event_ledger_payload_hash FROM $record
                                    WHERE owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id
                                      AND event_ledger_event_id = type::record('kernel_event_ledger', $event_id)
                                      AND event_ledger_event_id.owner_account_id = $owner_account_id
                                      AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                      AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                      AND event_ledger_event_id.access_space_id = $access_space_id
                                      AND event_ledger_event_id.workspace_id = $workspace_id
                                      AND event_ledger_event_id.event_id = $event_id
                                      AND event_ledger_event_id.idempotency_key = $event_id
                                      AND event_ledger_event_id.event_version = 'kernel_event_v1'
                                      AND event_ledger_event_id.kernel_task_run_id = $workspace_id
                                      AND event_ledger_event_id.session_run_id = $authenticated_session_id
                                      AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                      AND event_ledger_event_id.aggregate_id = $record_id
                                      AND event_ledger_event_id.event_type = $event_type
                                      AND event_ledger_event_id.payload.transition_event_type = $event_type
                                      AND event_ledger_event_id.actor_kind = 'operator'
                                      AND event_ledger_event_id.actor_id = $actor_principal_id
                                      AND event_ledger_event_id.source_component = 'worktree_vm_registry'
                                      AND event_ledger_event_id.payload_hash = $event_payload_hash
                                    LIMIT 2);
                                IF array::len($verified) != 1 { THROW 'worktree VM reservation receipt verification failed'; };
                                RETURN $verified;
                            } ELSE {
                                RETURN $existing;
                            };
                            COMMIT TRANSACTION;
                            "#,
                            bindings,
                            3,
                        )
                        .await
                })
            })
            .await;
        let rows = match rows {
            Ok(rows) => rows,
            // DX-172-VM-SCOPE-SENTINEL-01: the ensure transaction throws one fixed sentinel before
            // any write when the scoped SELECT is empty but the deterministic record id is taken
            // (a foreign or incomplete-scope row). It and the non-LET Record collision take the
            // same path: the caller's own scoped row, else the constant scope denial.
            Err(SurrealStorageError::Database(error))
                if matches!(
                    error.already_exists_details(),
                    Some(surrealdb::types::AlreadyExistsError::Record { .. })
                ) || (error.is_thrown() && error.message() == WORKTREE_VM_SCOPE_DENIED_THROWN) =>
            {
                match self.select_own_row(worktree_id).await? {
                    Some(row) => vec![row],
                    None => {
                        return Err(WorktreeVmError::ScopeDenied(
                            ScopeDenied::ExactAttributionMismatch,
                        ));
                    }
                }
            }
            // A START of this VM names another adapter, VM or person: the answer of the
            // adapter does not cover it.
            Err(SurrealStorageError::Database(error))
                if error.is_thrown() && error.message() == WORKTREE_VM_END_NOT_PROVEN_THROWN =>
            {
                return Err(WorktreeVmError::DurableHandleUnavailable {
                    worktree_id: worktree_id.to_owned(),
                    adapter_id: prior
                        .map_or_else(String::new, |prior| prior.row.adapter_id.clone()),
                    reason: "the end of the VM that was bound before is not proven: the process \
                             ledger has a START of it that does not fit the binding"
                        .to_owned(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let row = rows.into_iter().next().ok_or(WorktreeVmError::ScopeDenied(
            ScopeDenied::ExactAttributionMismatch,
        ))?;
        self.authorize_row_owner(&row)?;
        self.verify_receipt_linkage(worktree_id, &row).await?;
        if row.binding_state == "reserved"
            && row.reservation_id.as_deref() == Some(reservation_text.as_str())
        {
            self.authorize_row_scope(&row)?;
            if let Some(prior) = prior {
                tracing::info!(
                    worktree_id,
                    prior_binding_id = %prior.row.binding_id,
                    prior_state = %prior.row.binding_state,
                    generation = row.generation,
                    "a new VM reservation replaced an ended binding"
                );
            }
            return Ok(reservation_id);
        }
        Err(WorktreeVmError::DurableHandleUnavailable {
            worktree_id: worktree_id.to_owned(),
            adapter_id: row.adapter_id,
            reason: format!(
                "embedded SurrealDB binding is already owned in state {}",
                row.binding_state
            ),
        })
    }

    async fn release_reservation(
        &self,
        worktree_id: &str,
        reservation_id: Uuid,
        failure_reason: &str,
    ) -> Result<(), WorktreeVmError> {
        let scope = self.scope_strings()?;
        let record_id = self.record_id(worktree_id)?;
        let reservation_text = reservation_id.to_string();
        let event_type = EVENT_COMPENSATED.to_owned();
        let event_id = self.event_id(&record_id, &event_type, &reservation_text)?;
        let event_payload_hash = Self::event_payload_hash_for_values(
            &record_id,
            worktree_id,
            &reservation_text,
            "failed",
            &event_type,
        );
        let bindings = ReleaseReservationBindings {
            record_id,
            reservation_id: reservation_text,
            failure_reason: failure_reason.to_owned(),
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
            updated_at_unix_ms: chrono::Utc::now().timestamp_millis(),
            event_id,
            event_type,
            event_payload_hash,
        };
        let rows = self.storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredBindingRow, _>(
                            r#"
                            BEGIN TRANSACTION;
                            LET $record = type::record('worktree_vm_bindings', $record_id);
                            LET $current = (SELECT binding_id, worktree_id, adapter_id,
                                process_handle_json, latest_snapshot_json, binding_state,
                                generation, failure_reason, reservation_id, owner_account_id,
                                actor_principal_id, authenticated_session_id, access_space_id,
                                workspace_id, updated_at_unix_ms,
                                record::id(event_ledger_event_id) AS event_ledger_event_id,
                                event_ledger_event_type, event_ledger_payload_hash FROM $record
                                WHERE owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                  AND event_ledger_event_id.owner_account_id = $owner_account_id
                                  AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                  AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                  AND event_ledger_event_id.access_space_id = $access_space_id
                                  AND event_ledger_event_id.workspace_id = $workspace_id
                                  AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                  AND event_ledger_event_id.aggregate_id = $record_id
                                  AND event_ledger_event_id.event_type = event_ledger_event_type
                                  AND event_ledger_event_id.payload_hash = event_ledger_payload_hash
                                  AND event_ledger_event_id.payload.record_id = $record_id
                                  AND event_ledger_event_id.payload.worktree_id = worktree_id
                                  AND event_ledger_event_id.payload.binding_id = binding_id
                                  AND event_ledger_event_id.payload.binding_state = binding_state);
                            IF array::len($current) = 1
                               AND $current[0].binding_state = 'failed'
                               AND $current[0].event_ledger_event_id = $event_id {
                                RETURN $current;
                            } ELSE IF array::len($current) = 1
                               AND $current[0].binding_state = 'reserved'
                               AND $current[0].reservation_id = $reservation_id {
                                LET $prior = (SELECT event_id FROM kernel_event_ledger
                                    WHERE idempotency_key = $event_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id LIMIT 2);
                                IF array::len($prior) != 0 { THROW 'worktree VM compensation EventLedger receipt is orphaned or ambiguous'; };
                                LET $ledger = CREATE type::record('kernel_event_ledger', $event_id) CONTENT {
                                    event_id: $event_id, event_version: 'kernel_event_v1',
                                    kernel_task_run_id: $workspace_id,
                                    session_run_id: $authenticated_session_id,
                                    aggregate_type: 'worktree_vm_binding', aggregate_id: $record_id,
                                    idempotency_key: $event_id, event_type: $event_type,
                                    actor_kind: 'operator', actor_id: $actor_principal_id,
                                    causation_id: $current[0].event_ledger_event_id,
                                    correlation_id: $record_id, payload_hash: $event_payload_hash,
                                    source_component: 'worktree_vm_registry',
                                    payload: { transition_event_type: $event_type,
                                        record_id: $record_id, worktree_id: $current[0].worktree_id,
                                        binding_id: $reservation_id,
                                        binding_state: 'failed' },
                                    wsids: [$workspace_id],
                                    owner_account_id: $owner_account_id,
                                    actor_principal_id: $actor_principal_id,
                                    authenticated_session_id: $authenticated_session_id,
                                    access_space_id: $access_space_id, workspace_id: $workspace_id,
                                    created_at: time::now()
                                };
                                LET $stored = UPDATE $record SET
                                    binding_state = 'failed', failure_reason = $failure_reason,
                                    reservation_id = NONE, updated_at_unix_ms = $updated_at_unix_ms,
                                    event_ledger_event_id = type::record('kernel_event_ledger', $event_id),
                                    event_ledger_event_type = $event_type,
                                    event_ledger_payload_hash = $event_payload_hash
                                    WHERE binding_state = 'reserved'
                                      AND reservation_id = $reservation_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id;
                                LET $verified = (SELECT binding_id, worktree_id, adapter_id,
                                    process_handle_json, latest_snapshot_json, binding_state,
                                    generation, failure_reason, reservation_id, owner_account_id,
                                    actor_principal_id, authenticated_session_id, access_space_id,
                                    workspace_id, updated_at_unix_ms,
                                    record::id(event_ledger_event_id) AS event_ledger_event_id,
                                    event_ledger_event_type, event_ledger_payload_hash FROM $record
                                    WHERE owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id
                                      AND event_ledger_event_id = type::record('kernel_event_ledger', $event_id)
                                      AND event_ledger_event_id.owner_account_id = $owner_account_id
                                      AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                      AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                      AND event_ledger_event_id.access_space_id = $access_space_id
                                      AND event_ledger_event_id.workspace_id = $workspace_id
                                      AND event_ledger_event_id.event_id = $event_id
                                      AND event_ledger_event_id.idempotency_key = $event_id
                                      AND event_ledger_event_id.event_version = 'kernel_event_v1'
                                      AND event_ledger_event_id.kernel_task_run_id = $workspace_id
                                      AND event_ledger_event_id.session_run_id = $authenticated_session_id
                                      AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                      AND event_ledger_event_id.aggregate_id = $record_id
                                      AND event_ledger_event_id.event_type = $event_type
                                      AND event_ledger_event_id.actor_kind = 'operator'
                                      AND event_ledger_event_id.actor_id = $actor_principal_id
                                      AND event_ledger_event_id.source_component = 'worktree_vm_registry'
                                      AND event_ledger_event_id.payload_hash = $event_payload_hash
                                    LIMIT 2);
                                IF array::len($verified) != 1 { THROW 'worktree VM compensation receipt verification failed'; };
                                RETURN $verified;
                            } ELSE {
                                RETURN [];
                            };
                            COMMIT TRANSACTION;
                            "#,
                            bindings,
                            3,
                        )
                        .await
                })
            })
            .await?;
        let row = rows
            .into_iter()
            .next()
            .ok_or_else(|| WorktreeVmError::StaleBinding {
                worktree_id: worktree_id.to_owned(),
                operation: "reservation compensation",
            })?;
        self.authorize_row_scope(&row)?;
        self.verify_receipt_linkage(worktree_id, &row).await?;
        Ok(())
    }

    async fn persist_reserved_handle(
        &self,
        worktree_id: &str,
        handle: &ProcessHandle,
        planned: Option<&PlannedStart>,
        snapshot: Option<&SnapshotRef>,
        state: WorktreeVmBindingState,
        reservation_id: Uuid,
    ) -> Result<WorktreeVmBindingIdentity, WorktreeVmError> {
        let scope = self.scope_strings()?;
        // The canonical binding identity is the immutable sandbox process UUID.
        // Replaying the same reservation/handle therefore reuses the same
        // mutation and EventLedger idempotency identity after an uncertain reply.
        let binding_id = handle.id;
        let binding_text = binding_id.to_string();
        let record_id = self.record_id(worktree_id)?;
        let process_handle_json = serde_json::to_string(&StoredHandle {
            handle: handle.clone(),
            place: planned.map(|planned| planned.place.clone()),
        })?;
        let latest_snapshot_json = snapshot.map(serde_json::to_string).transpose()?;
        let event_type = match state {
            WorktreeVmBindingState::Active => EVENT_STARTED,
            WorktreeVmBindingState::Snapshotted => EVENT_RESTORED,
            _ => {
                return Err(WorktreeVmError::InvalidPersistedBinding {
                    reason: "reserved binding may only transition to active or restored".to_owned(),
                });
            }
        }
        .to_owned();
        let event_id = self.event_id(&record_id, &event_type, &binding_text)?;
        let event_payload_hash = Self::event_payload_hash_for_values(
            &record_id,
            worktree_id,
            &binding_text,
            state.as_str(),
            &event_type,
        );
        let bindings = PersistReservedBindingBindings {
            record_id,
            reservation_id: reservation_id.to_string(),
            binding_id: binding_text,
            adapter_id: handle.adapter_id.as_str().to_owned(),
            process_handle_json,
            latest_snapshot_json,
            binding_state: state.as_str().to_owned(),
            updated_at_unix_ms: chrono::Utc::now().timestamp_millis(),
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
            event_id,
            event_type,
            event_payload_hash,
        };
        let rows = self
            .storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredBindingRow, _>(
                            r#"
                            BEGIN TRANSACTION;
                            LET $record = type::record('worktree_vm_bindings', $record_id);
                            LET $current = (SELECT binding_id, worktree_id, adapter_id,
                                process_handle_json, latest_snapshot_json, binding_state,
                                generation, failure_reason, reservation_id, owner_account_id,
                                actor_principal_id, authenticated_session_id, access_space_id,
                                workspace_id, updated_at_unix_ms,
                                record::id(event_ledger_event_id) AS event_ledger_event_id,
                                event_ledger_event_type, event_ledger_payload_hash FROM $record
                                WHERE owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                  AND event_ledger_event_id.owner_account_id = $owner_account_id
                                  AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                  AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                  AND event_ledger_event_id.access_space_id = $access_space_id
                                  AND event_ledger_event_id.workspace_id = $workspace_id
                                  AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                  AND event_ledger_event_id.aggregate_id = $record_id
                                  AND event_ledger_event_id.event_type = event_ledger_event_type
                                  AND event_ledger_event_id.payload_hash = event_ledger_payload_hash
                                  AND event_ledger_event_id.payload.record_id = $record_id
                                  AND event_ledger_event_id.payload.worktree_id = worktree_id
                                  AND event_ledger_event_id.payload.binding_id = binding_id
                                  AND event_ledger_event_id.payload.binding_state = binding_state);
                            IF array::len($current) = 1
                               AND $current[0].binding_state = $binding_state
                               AND $current[0].binding_id = $binding_id
                               AND $current[0].event_ledger_event_id = $event_id {
                                RETURN $current;
                            } ELSE IF array::len($current) = 1
                               AND $current[0].binding_state = 'reserved'
                               AND $current[0].reservation_id = $reservation_id {
                                LET $prior = (SELECT event_id FROM kernel_event_ledger
                                    WHERE idempotency_key = $event_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id LIMIT 2);
                                IF array::len($prior) != 0 { THROW 'worktree VM bind EventLedger receipt is orphaned or ambiguous'; };
                                LET $ledger = CREATE type::record('kernel_event_ledger', $event_id) CONTENT {
                                    event_id: $event_id, event_version: 'kernel_event_v1',
                                    kernel_task_run_id: $workspace_id,
                                    session_run_id: $authenticated_session_id,
                                    aggregate_type: 'worktree_vm_binding', aggregate_id: $record_id,
                                    idempotency_key: $event_id, event_type: $event_type,
                                    actor_kind: 'operator', actor_id: $actor_principal_id,
                                    causation_id: $current[0].event_ledger_event_id,
                                    correlation_id: $record_id, payload_hash: $event_payload_hash,
                                    source_component: 'worktree_vm_registry',
                                    payload: { transition_event_type: $event_type,
                                        record_id: $record_id, worktree_id: $current[0].worktree_id,
                                        binding_id: $binding_id,
                                        binding_state: $binding_state },
                                    wsids: [$workspace_id],
                                    owner_account_id: $owner_account_id,
                                    actor_principal_id: $actor_principal_id,
                                    authenticated_session_id: $authenticated_session_id,
                                    access_space_id: $access_space_id, workspace_id: $workspace_id,
                                    created_at: time::now()
                                };
                                LET $stored = UPDATE $record SET
                                    binding_id = $binding_id, adapter_id = $adapter_id,
                                    process_handle_json = $process_handle_json,
                                    latest_snapshot_json = $latest_snapshot_json ?? $current[0].latest_snapshot_json,
                                    binding_state = $binding_state, failure_reason = NONE,
                                    reservation_id = NONE, updated_at_unix_ms = $updated_at_unix_ms,
                                    event_ledger_event_id = type::record('kernel_event_ledger', $event_id),
                                    event_ledger_event_type = $event_type,
                                    event_ledger_payload_hash = $event_payload_hash
                                    WHERE binding_state = 'reserved'
                                      AND reservation_id = $reservation_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id;
                                LET $verified = (SELECT binding_id, worktree_id, adapter_id,
                                    process_handle_json, latest_snapshot_json, binding_state,
                                    generation, failure_reason, reservation_id, owner_account_id,
                                    actor_principal_id, authenticated_session_id, access_space_id,
                                    workspace_id, updated_at_unix_ms,
                                    record::id(event_ledger_event_id) AS event_ledger_event_id,
                                    event_ledger_event_type, event_ledger_payload_hash FROM $record
                                    WHERE binding_id = $binding_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id
                                      AND event_ledger_event_id = type::record('kernel_event_ledger', $event_id)
                                      AND event_ledger_event_id.owner_account_id = $owner_account_id
                                      AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                      AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                      AND event_ledger_event_id.access_space_id = $access_space_id
                                      AND event_ledger_event_id.workspace_id = $workspace_id
                                      AND event_ledger_event_id.event_id = $event_id
                                      AND event_ledger_event_id.idempotency_key = $event_id
                                      AND event_ledger_event_id.event_version = 'kernel_event_v1'
                                      AND event_ledger_event_id.kernel_task_run_id = $workspace_id
                                      AND event_ledger_event_id.session_run_id = $authenticated_session_id
                                      AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                      AND event_ledger_event_id.aggregate_id = $record_id
                                      AND event_ledger_event_id.event_type = $event_type
                                      AND event_ledger_event_id.actor_kind = 'operator'
                                      AND event_ledger_event_id.actor_id = $actor_principal_id
                                      AND event_ledger_event_id.source_component = 'worktree_vm_registry'
                                      AND event_ledger_event_id.payload_hash = $event_payload_hash
                                    LIMIT 2);
                                IF array::len($verified) != 1 { THROW 'worktree VM bind receipt verification failed'; };
                                RETURN $verified;
                            } ELSE {
                                RETURN [];
                            };
                            COMMIT TRANSACTION;
                            "#,
                            bindings,
                            3,
                        )
                        .await
                })
            })
            .await?;
        let row = rows
            .into_iter()
            .next()
            .ok_or_else(|| WorktreeVmError::StaleBinding {
                worktree_id: worktree_id.to_owned(),
                operation: "durable SurrealDB bind",
            })?;
        self.authorize_row_scope(&row)?;
        self.verify_receipt_linkage(worktree_id, &row).await?;
        Ok(WorktreeVmBindingIdentity {
            binding_id,
            generation: row.generation,
            process_handle: handle.clone(),
        })
    }
    async fn record_snapshot(
        &self,
        binding: &WorktreeVmBindingRecord,
        snapshot: &SnapshotRef,
    ) -> Result<(), WorktreeVmError> {
        let scope = self.scope_strings()?;
        let record_id = self.record_id(&binding.worktree_id)?;
        let binding_text = binding.binding_id.to_string();
        let latest_snapshot_json = serde_json::to_string(snapshot)?;
        let event_type = EVENT_SNAPSHOTTED.to_owned();
        let event_id = self.snapshot_event_id(
            &scope.authenticated_session_id,
            &record_id,
            &binding_text,
            &latest_snapshot_json,
        )?;
        let event_payload_hash = Self::event_payload_hash_for_values(
            &record_id,
            &binding.worktree_id,
            &binding_text,
            "snapshotted",
            &event_type,
        );
        let bindings = FencedBindingMutationBindings {
            record_id,
            binding_id: binding_text,
            generation: binding.generation,
            latest_snapshot_json: Some(latest_snapshot_json),
            updated_at_unix_ms: chrono::Utc::now().timestamp_millis(),
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
            event_id,
            event_type,
            event_payload_hash,
        };
        let rows = self
            .storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredBindingRow, _>(
                            r#"
                            BEGIN TRANSACTION;
                            LET $record = type::record('worktree_vm_bindings', $record_id);
                            LET $current = (SELECT binding_id, worktree_id, adapter_id,
                                process_handle_json, latest_snapshot_json, binding_state,
                                generation, failure_reason, reservation_id, owner_account_id,
                                actor_principal_id, authenticated_session_id, access_space_id,
                                workspace_id, updated_at_unix_ms,
                                record::id(event_ledger_event_id) AS event_ledger_event_id,
                                event_ledger_event_type, event_ledger_payload_hash FROM $record
                                WHERE binding_id = $binding_id
                                  AND generation = $generation
                                  AND binding_state IN ['active', 'snapshotted']
                                  AND owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                  AND event_ledger_event_id.owner_account_id = $owner_account_id
                                  AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                  AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                  AND event_ledger_event_id.access_space_id = $access_space_id
                                  AND event_ledger_event_id.workspace_id = $workspace_id
                                  AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                  AND event_ledger_event_id.aggregate_id = $record_id
                                  AND event_ledger_event_id.event_type = event_ledger_event_type
                                  AND event_ledger_event_id.payload_hash = event_ledger_payload_hash
                                  AND event_ledger_event_id.payload.record_id = $record_id
                                  AND event_ledger_event_id.payload.worktree_id = worktree_id
                                  AND event_ledger_event_id.payload.binding_id = binding_id
                                  AND event_ledger_event_id.payload.binding_state = binding_state);
                            IF array::len($current) = 1
                               AND $current[0].event_ledger_event_id = $event_id {
                                RETURN $current;
                            } ELSE IF array::len($current) = 1 {
                                LET $prior = (SELECT event_id FROM kernel_event_ledger
                                    WHERE idempotency_key = $event_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id LIMIT 2);
                                IF array::len($prior) != 0 { THROW 'worktree VM snapshot EventLedger receipt is orphaned or ambiguous'; };
                                LET $ledger = CREATE type::record('kernel_event_ledger', $event_id) CONTENT {
                                    event_id: $event_id, event_version: 'kernel_event_v1',
                                    kernel_task_run_id: $workspace_id,
                                    session_run_id: $authenticated_session_id,
                                    aggregate_type: 'worktree_vm_binding', aggregate_id: $record_id,
                                    idempotency_key: $event_id, event_type: $event_type,
                                    actor_kind: 'operator', actor_id: $actor_principal_id,
                                    causation_id: $current[0].event_ledger_event_id,
                                    correlation_id: $record_id, payload_hash: $event_payload_hash,
                                    source_component: 'worktree_vm_registry',
                                    payload: { transition_event_type: $event_type,
                                        record_id: $record_id, worktree_id: $current[0].worktree_id,
                                        binding_id: $binding_id,
                                        binding_state: 'snapshotted' },
                                    wsids: [$workspace_id],
                                    owner_account_id: $owner_account_id,
                                    actor_principal_id: $actor_principal_id,
                                    authenticated_session_id: $authenticated_session_id,
                                    access_space_id: $access_space_id, workspace_id: $workspace_id,
                                    created_at: time::now()
                                };
                                LET $stored = UPDATE $record SET
                                    latest_snapshot_json = $latest_snapshot_json,
                                    binding_state = 'snapshotted',
                                    updated_at_unix_ms = $updated_at_unix_ms,
                                    event_ledger_event_id = type::record('kernel_event_ledger', $event_id),
                                    event_ledger_event_type = $event_type,
                                    event_ledger_payload_hash = $event_payload_hash
                                    WHERE binding_id = $binding_id
                                      AND generation = $generation
                                      AND binding_state IN ['active', 'snapshotted']
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id;
                                LET $verified = (SELECT binding_id, worktree_id, adapter_id,
                                    process_handle_json, latest_snapshot_json, binding_state,
                                    generation, failure_reason, reservation_id, owner_account_id,
                                    actor_principal_id, authenticated_session_id, access_space_id,
                                    workspace_id, updated_at_unix_ms,
                                    record::id(event_ledger_event_id) AS event_ledger_event_id,
                                    event_ledger_event_type, event_ledger_payload_hash FROM $record
                                    WHERE binding_id = $binding_id
                                      AND generation = $generation
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id
                                      AND event_ledger_event_id = type::record('kernel_event_ledger', $event_id)
                                      AND event_ledger_event_id.owner_account_id = $owner_account_id
                                      AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                      AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                      AND event_ledger_event_id.access_space_id = $access_space_id
                                      AND event_ledger_event_id.workspace_id = $workspace_id
                                      AND event_ledger_event_id.event_id = $event_id
                                      AND event_ledger_event_id.idempotency_key = $event_id
                                      AND event_ledger_event_id.event_version = 'kernel_event_v1'
                                      AND event_ledger_event_id.kernel_task_run_id = $workspace_id
                                      AND event_ledger_event_id.session_run_id = $authenticated_session_id
                                      AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                      AND event_ledger_event_id.aggregate_id = $record_id
                                      AND event_ledger_event_id.event_type = $event_type
                                      AND event_ledger_event_id.actor_kind = 'operator'
                                      AND event_ledger_event_id.actor_id = $actor_principal_id
                                      AND event_ledger_event_id.source_component = 'worktree_vm_registry'
                                      AND event_ledger_event_id.payload_hash = $event_payload_hash
                                    LIMIT 2);
                                IF array::len($verified) != 1 { THROW 'worktree VM snapshot receipt verification failed'; };
                                RETURN $verified;
                            } ELSE {
                                RETURN [];
                            };
                            COMMIT TRANSACTION;
                            "#,
                            bindings,
                            3,
                        )
                        .await
                })
            })
            .await?;
        let row = rows
            .into_iter()
            .next()
            .ok_or_else(|| WorktreeVmError::StaleBinding {
                worktree_id: binding.worktree_id.clone(),
                operation: "snapshot",
            })?;
        self.authorize_row_scope(&row)?;
        self.verify_receipt_linkage(&binding.worktree_id, &row)
            .await?;
        Ok(())
    }
    async fn mark_terminated(
        &self,
        binding: &WorktreeVmBindingRecord,
    ) -> Result<(), WorktreeVmError> {
        let scope = self.scope_strings()?;
        let record_id = self.record_id(&binding.worktree_id)?;
        let binding_text = binding.binding_id.to_string();
        let latest_snapshot_json = binding
            .latest_snapshot
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let event_type = EVENT_TERMINATED.to_owned();
        let operation_identity = format!("{}:{}", binding.binding_id, binding.generation);
        let event_id = self.event_id(&record_id, &event_type, &operation_identity)?;
        let event_payload_hash = Self::event_payload_hash_for_values(
            &record_id,
            &binding.worktree_id,
            &binding_text,
            "terminated",
            &event_type,
        );
        let bindings = FencedBindingMutationBindings {
            record_id,
            binding_id: binding_text,
            generation: binding.generation,
            latest_snapshot_json,
            updated_at_unix_ms: chrono::Utc::now().timestamp_millis(),
            owner_account_id: scope.owner_account_id,
            actor_principal_id: scope.actor_principal_id,
            authenticated_session_id: scope.authenticated_session_id,
            access_space_id: scope.access_space_id,
            workspace_id: scope.workspace_id,
            event_id,
            event_type,
            event_payload_hash,
        };
        let rows = self
            .storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredBindingRow, _>(
                            r#"
                            BEGIN TRANSACTION;
                            LET $record = type::record('worktree_vm_bindings', $record_id);
                            LET $current = (SELECT binding_id, worktree_id, adapter_id,
                                process_handle_json, latest_snapshot_json, binding_state,
                                generation, failure_reason, reservation_id, owner_account_id,
                                actor_principal_id, authenticated_session_id, access_space_id,
                                workspace_id, updated_at_unix_ms,
                                record::id(event_ledger_event_id) AS event_ledger_event_id,
                                event_ledger_event_type, event_ledger_payload_hash FROM $record
                                WHERE binding_id = $binding_id
                                  AND generation = $generation
                                  AND owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                  AND event_ledger_event_id.owner_account_id = $owner_account_id
                                  AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                  AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                  AND event_ledger_event_id.access_space_id = $access_space_id
                                  AND event_ledger_event_id.workspace_id = $workspace_id
                                  AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                  AND event_ledger_event_id.aggregate_id = $record_id
                                  AND event_ledger_event_id.event_type = event_ledger_event_type
                                  AND event_ledger_event_id.payload_hash = event_ledger_payload_hash
                                  AND event_ledger_event_id.payload.record_id = $record_id
                                  AND event_ledger_event_id.payload.worktree_id = worktree_id
                                  AND event_ledger_event_id.payload.binding_id = binding_id
                                  AND event_ledger_event_id.payload.binding_state = binding_state);
                            IF array::len($current) = 1
                               AND $current[0].binding_state = 'terminated'
                               AND $current[0].event_ledger_event_id = $event_id {
                                RETURN $current;
                            } ELSE IF array::len($current) = 1
                               AND $current[0].binding_state IN ['active', 'snapshotted'] {
                                LET $prior = (SELECT event_id FROM kernel_event_ledger
                                    WHERE idempotency_key = $event_id
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id LIMIT 2);
                                IF array::len($prior) != 0 { THROW 'worktree VM teardown EventLedger receipt is orphaned or ambiguous'; };
                                LET $ledger = CREATE type::record('kernel_event_ledger', $event_id) CONTENT {
                                    event_id: $event_id, event_version: 'kernel_event_v1',
                                    kernel_task_run_id: $workspace_id,
                                    session_run_id: $authenticated_session_id,
                                    aggregate_type: 'worktree_vm_binding', aggregate_id: $record_id,
                                    idempotency_key: $event_id, event_type: $event_type,
                                    actor_kind: 'operator', actor_id: $actor_principal_id,
                                    causation_id: $current[0].event_ledger_event_id,
                                    correlation_id: $record_id, payload_hash: $event_payload_hash,
                                    source_component: 'worktree_vm_registry',
                                    payload: { transition_event_type: $event_type,
                                        record_id: $record_id, worktree_id: $current[0].worktree_id,
                                        binding_id: $binding_id,
                                        binding_state: 'terminated' },
                                    wsids: [$workspace_id],
                                    owner_account_id: $owner_account_id,
                                    actor_principal_id: $actor_principal_id,
                                    authenticated_session_id: $authenticated_session_id,
                                    access_space_id: $access_space_id, workspace_id: $workspace_id,
                                    created_at: time::now()
                                };
                                LET $stored = UPDATE $record SET
                                    binding_state = 'terminated', reservation_id = NONE,
                                    updated_at_unix_ms = $updated_at_unix_ms,
                                    event_ledger_event_id = type::record('kernel_event_ledger', $event_id),
                                    event_ledger_event_type = $event_type,
                                    event_ledger_payload_hash = $event_payload_hash
                                    WHERE binding_id = $binding_id
                                      AND generation = $generation
                                      AND binding_state IN ['active', 'snapshotted']
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id;
                                LET $verified = (SELECT binding_id, worktree_id, adapter_id,
                                    process_handle_json, latest_snapshot_json, binding_state,
                                    generation, failure_reason, reservation_id, owner_account_id,
                                    actor_principal_id, authenticated_session_id, access_space_id,
                                    workspace_id, updated_at_unix_ms,
                                    record::id(event_ledger_event_id) AS event_ledger_event_id,
                                    event_ledger_event_type, event_ledger_payload_hash FROM $record
                                    WHERE binding_id = $binding_id
                                      AND generation = $generation
                                      AND owner_account_id = $owner_account_id
                                      AND actor_principal_id = $actor_principal_id
                                      AND authenticated_session_id = $authenticated_session_id
                                      AND access_space_id = $access_space_id
                                      AND workspace_id = $workspace_id
                                      AND event_ledger_event_id = type::record('kernel_event_ledger', $event_id)
                                      AND event_ledger_event_id.owner_account_id = $owner_account_id
                                      AND event_ledger_event_id.actor_principal_id = $actor_principal_id
                                      AND event_ledger_event_id.authenticated_session_id = $authenticated_session_id
                                      AND event_ledger_event_id.access_space_id = $access_space_id
                                      AND event_ledger_event_id.workspace_id = $workspace_id
                                      AND event_ledger_event_id.event_id = $event_id
                                      AND event_ledger_event_id.idempotency_key = $event_id
                                      AND event_ledger_event_id.event_version = 'kernel_event_v1'
                                      AND event_ledger_event_id.kernel_task_run_id = $workspace_id
                                      AND event_ledger_event_id.session_run_id = $authenticated_session_id
                                      AND event_ledger_event_id.aggregate_type = 'worktree_vm_binding'
                                      AND event_ledger_event_id.aggregate_id = $record_id
                                      AND event_ledger_event_id.event_type = $event_type
                                      AND event_ledger_event_id.actor_kind = 'operator'
                                      AND event_ledger_event_id.actor_id = $actor_principal_id
                                      AND event_ledger_event_id.source_component = 'worktree_vm_registry'
                                      AND event_ledger_event_id.payload_hash = $event_payload_hash
                                    LIMIT 2);
                                IF array::len($verified) != 1 { THROW 'worktree VM teardown receipt verification failed'; };
                                RETURN $verified;
                            } ELSE {
                                RETURN [];
                            };
                            COMMIT TRANSACTION;
                            "#,
                            bindings,
                            3,
                        )
                        .await
                })
            })
            .await?;
        let row = rows
            .into_iter()
            .next()
            .ok_or_else(|| WorktreeVmError::StaleBinding {
                worktree_id: binding.worktree_id.clone(),
                operation: "teardown",
            })?;
        self.authorize_row_scope(&row)?;
        self.verify_receipt_linkage(&binding.worktree_id, &row)
            .await?;
        Ok(())
    }
    async fn load(
        &self,
        worktree_id: &str,
        live_only: bool,
    ) -> Result<Option<WorktreeVmBindingRecord>, WorktreeVmError> {
        self.load_physical_key(worktree_id, live_only).await
    }

    async fn select_scoped_row(
        &self,
        worktree_id: &str,
    ) -> Result<Option<StoredBindingRow>, WorktreeVmError> {
        let bindings = self.scoped_record_bindings(worktree_id)?;
        let rows = self
            .storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<StoredBindingRow, _>(
                            r#"
                            SELECT binding_id, worktree_id, adapter_id,
                                   process_handle_json, latest_snapshot_json,
                                   binding_state, generation, failure_reason,
                                   reservation_id, owner_account_id,
                                   actor_principal_id, authenticated_session_id,
                                   access_space_id, workspace_id, updated_at_unix_ms,
                                   record::id(event_ledger_event_id) AS event_ledger_event_id,
                                   event_ledger_event_type, event_ledger_payload_hash
                            FROM type::record('worktree_vm_bindings', $record_id)
                            WHERE owner_account_id = $owner_account_id
                              AND actor_principal_id = $actor_principal_id
                              AND authenticated_session_id = $authenticated_session_id
                              AND access_space_id = $access_space_id
                              AND workspace_id = $workspace_id;
                            "#,
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        let row = rows.into_iter().next();
        if let Some(row) = row.as_ref() {
            self.authorize_row_scope(row)?;
            self.verify_receipt_linkage(worktree_id, row).await?;
        }
        Ok(row)
    }

    /// The binding of this worktree if this person made it, under whichever login.
    /// It only serves a decision about a new VM. It gives no access to the old one.
    async fn select_own_row(
        &self,
        worktree_id: &str,
    ) -> Result<Option<StoredBindingRow>, WorktreeVmError> {
        let bindings = self.scoped_record_bindings(worktree_id)?;
        let rows = self
            .storage
            .with_worktree_vm_system_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<StoredBindingRow, _>(
                            r#"
                            SELECT binding_id, worktree_id, adapter_id,
                                   process_handle_json, latest_snapshot_json,
                                   binding_state, generation, failure_reason,
                                   reservation_id, owner_account_id,
                                   actor_principal_id, authenticated_session_id,
                                   access_space_id, workspace_id, updated_at_unix_ms,
                                   record::id(event_ledger_event_id) AS event_ledger_event_id,
                                   event_ledger_event_type, event_ledger_payload_hash
                            FROM type::record('worktree_vm_bindings', $record_id)
                            WHERE owner_account_id = $owner_account_id
                              AND actor_principal_id = $actor_principal_id
                              AND access_space_id = $access_space_id
                              AND workspace_id = $workspace_id;
                            "#,
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        let row = rows.into_iter().next();
        if let Some(row) = row.as_ref() {
            self.authorize_row_owner(row)?;
            self.verify_receipt_linkage(worktree_id, row).await?;
        }
        Ok(row)
    }

    /// As `load_physical_key` for the live binding, but a reservation that names its VM does
    /// not block: `replaceable_binding` decides about that VM at once.
    async fn load_before_start(
        &self,
        worktree_id: &str,
    ) -> Result<Option<WorktreeVmBindingRecord>, WorktreeVmError> {
        match self.select_scoped_row(worktree_id).await? {
            Some(row) if row.binding_state == "reserved" && !row.process_handle_json.is_empty() => {
                Ok(None)
            }
            _ => self.load_physical_key(worktree_id, true).await,
        }
    }

    async fn load_physical_key(
        &self,
        worktree_id: &str,
        live_only: bool,
    ) -> Result<Option<WorktreeVmBindingRecord>, WorktreeVmError> {
        let Some(row) = self.select_scoped_row(worktree_id).await? else {
            return Ok(None);
        };
        if row.binding_state == "reserved" {
            let age_ms = chrono::Utc::now()
                .timestamp_millis()
                .saturating_sub(row.updated_at_unix_ms);
            if age_ms >= 10 * 60 * 1000 {
                let reservation_id = row
                    .reservation_id
                    .as_deref()
                    .ok_or_else(|| WorktreeVmError::InvalidPersistedBinding {
                        reason: "reserved row has no reservation_id".to_owned(),
                    })
                    .and_then(|value| {
                        Uuid::parse_str(value).map_err(|error| {
                            WorktreeVmError::InvalidPersistedBinding {
                                reason: format!("reservation_id is not a UUID: {error}"),
                            }
                        })
                    })?;
                self.release_reservation(worktree_id, reservation_id, RELEASED_END_NOT_PROVEN)
                    .await?;
                return Ok(None);
            }
            return Err(WorktreeVmError::DurableHandleUnavailable {
                worktree_id: worktree_id.to_owned(),
                adapter_id: row.adapter_id,
                reason:
                    "embedded SurrealDB binding is reserved by another create/restore operation"
                        .to_owned(),
            });
        }
        let state = WorktreeVmBindingState::parse(&row.binding_state)?;
        if live_only && !state.is_live() {
            return Ok(None);
        }
        // Only a released reservation is failed. A handle in it was planned, never bound.
        if state == WorktreeVmBindingState::Failed {
            return Ok(None);
        }
        Ok(Some(self.row_to_record(row, state)?))
    }
    async fn authorize_snapshot_source(
        &self,
        manifest: &WarmVmSnapshotManifest,
    ) -> Result<(), WorktreeVmError> {
        let expected_scope = snapshot_resource_scope(self.require_scope()?);
        let manifest_scope = manifest
            .resource_scope
            .as_ref()
            .ok_or(WorktreeVmError::SnapshotSourceMissing)?;
        authorize_snapshot_scope(&expected_scope, manifest_scope)?;
        let binding_id = manifest
            .source_binding_id
            .ok_or(WorktreeVmError::SnapshotSourceMissing)?;
        let generation = manifest
            .source_binding_generation
            .ok_or(WorktreeVmError::SnapshotSourceMissing)?;
        let source_login = manifest_scope
            .authenticated_session_id
            .ok_or(WorktreeVmError::SnapshotSourceMissing)?
            .to_string();
        let Some(row) = self.select_own_row(&manifest.worktree_id).await? else {
            return Err(WorktreeVmError::SnapshotSourceMismatch);
        };
        let stored_snapshot = row
            .latest_snapshot_json
            .as_deref()
            .map(serde_json::from_str::<SnapshotRef>)
            .transpose()?;
        if stored_snapshot.as_ref() != Some(&manifest.snapshot) {
            return Err(WorktreeVmError::SnapshotSourceMismatch);
        }
        let binding_id = binding_id.to_string();
        if row.binding_id == binding_id && row.generation == generation {
            return if row.authenticated_session_id == source_login {
                Ok(())
            } else {
                Err(WorktreeVmError::SnapshotScopeMismatch {
                    dimension: "authenticated_session_id",
                })
            };
        }
        if row.generation <= generation {
            return Err(WorktreeVmError::SnapshotSourceMismatch);
        }
        // A later VM took the binding over and kept the snapshot. The receipt of the
        // snapshot then proves the source; its id covers login, binding and snapshot.
        let record_id = self.record_id(&manifest.worktree_id)?;
        let event_id = self.snapshot_event_id(
            &source_login,
            &record_id,
            &binding_id,
            &serde_json::to_string(&manifest.snapshot)?,
        )?;
        let event_payload_hash = Self::event_payload_hash_for_values(
            &record_id,
            &manifest.worktree_id,
            &binding_id,
            "snapshotted",
            EVENT_SNAPSHOTTED,
        );
        let scope = self.scope_strings()?;
        match self
            .verify_receipt(ReceiptBindings {
                event_id,
                record_id,
                worktree_id: manifest.worktree_id.clone(),
                binding_id,
                binding_state: "snapshotted".to_owned(),
                event_type: EVENT_SNAPSHOTTED.to_owned(),
                event_payload_hash,
                owner_account_id: scope.owner_account_id,
                actor_principal_id: scope.actor_principal_id,
                authenticated_session_id: source_login,
                access_space_id: scope.access_space_id,
                workspace_id: scope.workspace_id,
            })
            .await
        {
            Err(WorktreeVmError::EventLedgerReceiptMissing) => {
                Err(WorktreeVmError::SnapshotSourceMismatch)
            }
            result => result,
        }
    }

    fn authorize_row_scope(&self, row: &StoredBindingRow) -> Result<(), WorktreeVmError> {
        self.authorize_row_owner(row)?;
        if row.authenticated_session_id != self.scope_strings()?.authenticated_session_id {
            return Err(WorktreeVmError::BindingScopeMismatch {
                dimension: "authenticated_session_id",
            });
        }
        Ok(())
    }

    /// The scope without the login: the same person in the same place.
    fn authorize_row_owner(&self, row: &StoredBindingRow) -> Result<(), WorktreeVmError> {
        let expected = self.scope_strings()?;
        for (dimension, actual, expected) in [
            (
                "owner_account_id",
                row.owner_account_id.as_str(),
                expected.owner_account_id.as_str(),
            ),
            (
                "actor_principal_id",
                row.actor_principal_id.as_str(),
                expected.actor_principal_id.as_str(),
            ),
            (
                "access_space_id",
                row.access_space_id.as_str(),
                expected.access_space_id.as_str(),
            ),
            (
                "workspace_id",
                row.workspace_id.as_str(),
                expected.workspace_id.as_str(),
            ),
        ] {
            if actual != expected {
                return Err(WorktreeVmError::BindingScopeMismatch { dimension });
            }
        }
        Ok(())
    }

    fn row_to_record(
        &self,
        row: StoredBindingRow,
        state: WorktreeVmBindingState,
    ) -> Result<WorktreeVmBindingRecord, WorktreeVmError> {
        let binding_id = Uuid::parse_str(&row.binding_id).map_err(|error| {
            WorktreeVmError::InvalidPersistedBinding {
                reason: format!("binding_id is not a UUID: {error}"),
            }
        })?;
        let process_handle = serde_json::from_str(&row.process_handle_json)?;
        let latest_snapshot = row
            .latest_snapshot_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        Ok(WorktreeVmBindingRecord {
            binding_id,
            worktree_id: row.worktree_id,
            adapter_id: row.adapter_id,
            process_handle,
            latest_snapshot,
            binding_state: state,
            generation: row.generation,
            failure_reason: row.failure_reason,
        })
    }
}
fn transient_binding_identity(handle: &ProcessHandle) -> WorktreeVmBindingIdentity {
    WorktreeVmBindingIdentity {
        binding_id: handle.id,
        generation: 0,
        process_handle: handle.clone(),
    }
}

fn snapshot_resource_scope(scope: &ResourceScope) -> WarmVmSnapshotResourceScope {
    WarmVmSnapshotResourceScope {
        owner_account_id: scope.owner_account_id.as_uuid(),
        actor_principal_id: scope.actor_principal_id.as_uuid(),
        authenticated_session_id: scope.authenticated_session.map(|value| value.as_uuid()),
        access_space_id: scope.access_space.map(|value| value.as_uuid()),
        workspace_id: scope
            .workspace
            .as_ref()
            .map(|value| value.as_str().to_string()),
    }
}

/// The login is compared with the source binding, see `authorize_snapshot_source`.
fn authorize_snapshot_scope(
    expected: &WarmVmSnapshotResourceScope,
    actual: &WarmVmSnapshotResourceScope,
) -> Result<(), WorktreeVmError> {
    if expected.owner_account_id != actual.owner_account_id {
        return Err(WorktreeVmError::SnapshotScopeMismatch {
            dimension: "owner_account_id",
        });
    }
    if expected.actor_principal_id != actual.actor_principal_id {
        return Err(WorktreeVmError::SnapshotScopeMismatch {
            dimension: "actor_principal_id",
        });
    }
    if expected.access_space_id != actual.access_space_id {
        return Err(WorktreeVmError::SnapshotScopeMismatch {
            dimension: "access_space_id",
        });
    }
    if expected.workspace_id != actual.workspace_id {
        return Err(WorktreeVmError::SnapshotScopeMismatch {
            dimension: "workspace_id",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_runtime::{WARM_AGENT_PROTOCOL_ID, WARM_AGENT_PROTOCOL_VERSION};
    use crate::sandbox::{
        AdapterCapabilities, BindMode, Command, ExecResult, GpuPassthrough, IsolationStrength,
        IsolationTier, ProcessStatus, ThroughputClass,
    };
    use async_trait::async_trait;
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct Obs {
        spawn_count: usize,
        snapshot_called: bool,
        restore_called: bool,
        kill_called: bool,
        status: Option<ProcessStatus>,
        committed_memory_mib: u32,
        last_persistent_marker: Option<String>,
    }

    struct FakeVmAdapter {
        obs: Arc<StdMutex<Obs>>,
    }

    #[async_trait]
    impl SandboxAdapter for FakeVmAdapter {
        async fn spawn(&self, spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
            let mut o = self.obs.lock().unwrap();
            o.spawn_count += 1;
            o.status = Some(ProcessStatus::Running);
            o.last_persistent_marker = spec.metadata.get(SANDBOX_MODE_METADATA_KEY).cloned();
            Ok(ProcessHandle::new(
                AdapterId::new("cloud_hypervisor"),
                None,
                format!("hsk-ch-persistent-{}", o.spawn_count),
            ))
        }
        async fn exec(
            &self,
            _handle: &ProcessHandle,
            _cmd: Command,
        ) -> Result<ExecResult, SandboxAdapterError> {
            Ok(ExecResult {
                exit_code: 0,
                stdout: bytes::Bytes::new(),
                stderr: bytes::Bytes::new(),
                duration_ms: 0,
            })
        }
        async fn fs_bind(
            &self,
            _handle: &ProcessHandle,
            _host_path: PathBuf,
            _guest_path: PathBuf,
            _mode: BindMode,
        ) -> Result<(), SandboxAdapterError> {
            Ok(())
        }
        async fn net_policy(
            &self,
            _handle: &ProcessHandle,
            _policy: NetPolicy,
        ) -> Result<(), SandboxAdapterError> {
            Ok(())
        }
        async fn kill(
            &self,
            _handle: &ProcessHandle,
            signal: Signal,
        ) -> Result<(), SandboxAdapterError> {
            let mut observation = self.obs.lock().unwrap();
            observation.kill_called = true;
            observation.status = Some(ProcessStatus::Killed { by_signal: signal });
            observation.committed_memory_mib = 0;
            Ok(())
        }
        async fn status(
            &self,
            _handle: &ProcessHandle,
        ) -> Result<ProcessStatus, SandboxAdapterError> {
            Ok(self
                .obs
                .lock()
                .unwrap()
                .status
                .clone()
                .unwrap_or(ProcessStatus::Running))
        }
        async fn exit_code(
            &self,
            _handle: &ProcessHandle,
        ) -> Result<Option<i32>, SandboxAdapterError> {
            Ok(None)
        }
        async fn snapshot(
            &self,
            _handle: &ProcessHandle,
        ) -> Result<SnapshotRef, SandboxAdapterError> {
            self.obs.lock().unwrap().snapshot_called = true;
            Ok(
                SnapshotRef::new(AdapterId::new("cloud_hypervisor"), "/fake/snap")
                    .with_observe_path("/fake/serial.log"),
            )
        }
        async fn restore(
            &self,
            _snapshot: &SnapshotRef,
        ) -> Result<ProcessHandle, SandboxAdapterError> {
            self.obs.lock().unwrap().restore_called = true;
            Ok(ProcessHandle::new(
                AdapterId::new("cloud_hypervisor"),
                None,
                "hsk-ch-restored",
            ))
        }
        fn capabilities(&self) -> AdapterCapabilities {
            AdapterCapabilities {
                adapter_id: AdapterId::new("cloud_hypervisor"),
                runtime_available: true,
                filesystem_isolation_strength: IsolationStrength::VeryStrong,
                network_isolation_strength: IsolationStrength::VeryStrong,
                gpu_passthrough: GpuPassthrough::None,
                stdio_throughput_class: ThroughputClass::Low,
                win32_native_fidelity: false,
                cross_machine_portable: true,
                isolation_tier: IsolationTier::Tier3Microvm,
                requires_nested_virt: true,
                supports_snapshot: true,
                supports_persistent_exec: false,
                supports_warm_agent: false,
                supports_live_token_stream: false,
            }
        }
    }

    fn registry() -> (WorktreeVmRegistry, Arc<StdMutex<Obs>>) {
        let obs = Arc::new(StdMutex::new(Obs::default()));
        let adapter = Arc::new(FakeVmAdapter { obs: obs.clone() });
        (WorktreeVmRegistry::new(adapter), obs)
    }

    fn ready_frame(model_hash: &str, model_guest_path: &str) -> WarmAgentGuestFrame {
        WarmAgentGuestFrame::Ready {
            protocol_id: WARM_AGENT_PROTOCOL_ID.to_string(),
            protocol_version: WARM_AGENT_PROTOCOL_VERSION,
            agent_id: "warm-agent-1".to_string(),
            ready_nonce: "nonce-1".to_string(),
            loaded_model_sha256: Some(model_hash.to_string()),
            loaded_model_guest_path: Some(model_guest_path.to_string()),
        }
    }

    #[tokio::test]
    async fn ensure_boots_persistent_vm_and_is_idempotent() {
        let (reg, obs) = registry();
        let h1 = reg.ensure_worktree_vm("wt-1").await.expect("boot");
        let h2 = reg.ensure_worktree_vm("wt-1").await.expect("idempotent");
        assert_eq!(h1, h2, "second ensure returns the same handle");
        let o = obs.lock().unwrap();
        assert_eq!(o.spawn_count, 1, "exactly one VM booted for the worktree");
        assert_eq!(
            o.last_persistent_marker.as_deref(),
            Some(SANDBOX_MODE_PERSISTENT),
            "the spec carried the persistent-mode marker"
        );
    }

    #[tokio::test]
    async fn snapshot_then_restore_drives_adapter_and_rebinds() {
        let (reg, obs) = registry();
        reg.ensure_worktree_vm("wt-1").await.expect("boot");
        let snap = reg.snapshot("wt-1").await.expect("snapshot");
        assert!(
            obs.lock().unwrap().snapshot_called,
            "adapter.snapshot driven"
        );
        assert_eq!(snap.observe_path.as_deref(), Some("/fake/serial.log"));

        reg.teardown_worktree_vm("wt-1")
            .await
            .expect("source VM must be torn down before restoring a successor");
        let restored = reg.restore("wt-1", &snap).await.expect("restore");
        assert!(obs.lock().unwrap().restore_called, "adapter.restore driven");
        assert_eq!(restored.sandbox_internal_id, "hsk-ch-restored");
        // The worktree is rebound to the restored handle.
        assert!(reg.is_bound("wt-1").await);
    }

    #[tokio::test]
    async fn warm_snapshot_manifest_restores_only_matching_model_hash() {
        let (reg, obs) = registry();
        reg.ensure_worktree_vm("wt-warm").await.expect("boot");
        let ready = ready_frame("sha-warm", "/models/model.gguf");
        let manifest = reg
            .snapshot_warm_model("wt-warm", "sha-warm", "/models/model.gguf", &ready)
            .await
            .expect("warm snapshot manifest");
        assert_eq!(manifest.worktree_id, "wt-warm");
        assert_eq!(manifest.model_artifact_sha256, "sha-warm");
        assert_eq!(manifest.model_guest_path, "/models/model.gguf");

        reg.teardown_worktree_vm("wt-warm")
            .await
            .expect("source VM must be torn down before warm restore");
        let restored = reg
            .restore_warm_model(&manifest, "sha-warm", "/models/model.gguf")
            .await
            .expect("matching hash restores");
        assert_eq!(restored.sandbox_internal_id, "hsk-ch-restored");
        assert!(obs.lock().unwrap().restore_called);

        obs.lock().unwrap().restore_called = false;
        let stale = reg
            .restore_warm_model(&manifest, "sha-new", "/models/model.gguf")
            .await
            .expect_err("stale model hash fails before restore");
        assert!(matches!(
            stale,
            WorktreeVmError::WarmAgent(WarmAgentProtocolError::ModelHashMismatch { .. })
        ));
        assert!(
            !obs.lock().unwrap().restore_called,
            "stale manifest must not call adapter.restore"
        );

        let stale_path = reg
            .restore_warm_model(&manifest, "sha-warm", "/models/other.gguf")
            .await
            .expect_err("stale guest path fails before restore");
        assert!(matches!(
            stale_path,
            WorktreeVmError::WarmAgent(WarmAgentProtocolError::ModelGuestPathMismatch { .. })
        ));
        assert!(
            !obs.lock().unwrap().restore_called,
            "stale guest path must not call adapter.restore"
        );
    }

    #[tokio::test]
    async fn warm_snapshot_rejects_ready_frame_mismatch_before_snapshot() {
        let (reg, obs) = registry();
        reg.ensure_worktree_vm("wt-warm").await.expect("boot");

        let stale_hash = ready_frame("sha-old", "/models/model.gguf");
        let err = reg
            .snapshot_warm_model("wt-warm", "sha-warm", "/models/model.gguf", &stale_hash)
            .await
            .expect_err("hash mismatch fails before snapshot");
        assert!(matches!(
            err,
            WorktreeVmError::WarmAgent(WarmAgentProtocolError::ModelHashMismatch { .. })
        ));
        assert!(
            !obs.lock().unwrap().snapshot_called,
            "hash mismatch must not capture a VM snapshot"
        );

        let stale_path = ready_frame("sha-warm", "/models/other.gguf");
        let err = reg
            .snapshot_warm_model("wt-warm", "sha-warm", "/models/model.gguf", &stale_path)
            .await
            .expect_err("guest path mismatch fails before snapshot");
        assert!(matches!(
            err,
            WorktreeVmError::WarmAgent(WarmAgentProtocolError::ModelGuestPathMismatch { .. })
        ));
        assert!(
            !obs.lock().unwrap().snapshot_called,
            "path mismatch must not capture a VM snapshot"
        );
    }

    #[tokio::test]
    async fn snapshot_without_bound_vm_is_typed_not_bound() {
        let (reg, _obs) = registry();
        let err = reg.snapshot("wt-missing").await.expect_err("not bound");
        assert!(matches!(err, WorktreeVmError::NotBound { .. }));
    }

    #[tokio::test]
    async fn production_spec_spawn_is_registry_owned_and_requires_persistent_mode() {
        let (reg, obs) = registry();
        let mut spec = WorktreeVmRegistry::worktree_spec("wt-production");
        spec.image_or_root = ImageRef::new("llama_cpp");
        let handle = reg
            .ensure_worktree_vm_with_spec("wt-production", spec.clone())
            .await
            .expect("production spec spawn");
        assert_eq!(handle.sandbox_internal_id, "hsk-ch-persistent-1");
        assert!(reg.is_bound("wt-production").await);
        assert_eq!(obs.lock().unwrap().spawn_count, 1);

        spec.metadata.remove(SANDBOX_MODE_METADATA_KEY);
        let error = reg
            .ensure_worktree_vm_with_spec("wt-non-persistent", spec)
            .await
            .expect_err("non-persistent spec must fail before adapter spawn");
        assert!(matches!(error, WorktreeVmError::NonPersistentSpec { .. }));
        assert_eq!(obs.lock().unwrap().spawn_count, 1);
    }

    #[tokio::test]
    async fn teardown_kills_and_unbinds() {
        let (reg, obs) = registry();
        reg.ensure_worktree_vm("wt-1").await.expect("boot");
        reg.teardown_worktree_vm("wt-1").await.expect("teardown");
        assert!(obs.lock().unwrap().kill_called, "adapter.kill driven");
        assert!(
            !reg.is_bound("wt-1").await,
            "worktree unbound after teardown"
        );
    }

    #[tokio::test]
    async fn terminal_durable_binding_reconciles_exact_local_handle_and_memory() {
        let (reg, obs) = registry();
        let handle = reg
            .ensure_worktree_vm("wt-terminal-reconcile")
            .await
            .expect("create local VM handle");
        {
            let mut observation = obs.lock().unwrap();
            observation.status = Some(ProcessStatus::Running);
            observation.committed_memory_mib = 512;
        }
        let terminal = WorktreeVmBindingRecord {
            binding_id: handle.id,
            worktree_id: "wt-terminal-reconcile".to_string(),
            adapter_id: handle.adapter_id.as_str().to_string(),
            process_handle: handle.clone(),
            latest_snapshot: None,
            binding_state: WorktreeVmBindingState::Terminated,
            generation: 1,
            failure_reason: None,
        };

        let mut map = reg.persistent.lock().await;
        reg.reconcile_terminal_local_binding(&mut map, "wt-terminal-reconcile", &terminal)
            .await
            .expect("terminal durable row must reconcile exact local ownership");
        map.remove("wt-terminal-reconcile");
        drop(map);

        let observation = obs.lock().unwrap();
        assert!(observation.kill_called, "exact local handle must be killed");
        assert!(matches!(
            observation.status.as_ref(),
            Some(ProcessStatus::Killed {
                by_signal: Signal::Term
            })
        ));
        assert_eq!(
            observation.committed_memory_mib, 0,
            "terminal-row reconciliation must release adapter-local committed memory"
        );
    }

    #[tokio::test]
    async fn terminal_durable_binding_refuses_mismatched_local_successor() {
        let (reg, obs) = registry();
        let successor = reg
            .ensure_worktree_vm("wt-terminal-stale")
            .await
            .expect("create local successor");
        {
            let mut observation = obs.lock().unwrap();
            observation.status = Some(ProcessStatus::Running);
            observation.committed_memory_mib = 512;
        }
        let stale = WorktreeVmBindingRecord {
            binding_id: Uuid::now_v7(),
            worktree_id: "wt-terminal-stale".to_string(),
            adapter_id: successor.adapter_id.as_str().to_string(),
            process_handle: ProcessHandle::new(
                successor.adapter_id.clone(),
                None,
                "hsk-ch-persistent-stale",
            ),
            latest_snapshot: None,
            binding_state: WorktreeVmBindingState::Terminated,
            generation: 1,
            failure_reason: None,
        };

        let mut map = reg.persistent.lock().await;
        assert!(matches!(
            reg.reconcile_terminal_local_binding(&mut map, "wt-terminal-stale", &stale)
                .await,
            Err(WorktreeVmError::StaleBinding {
                operation: "terminal local reconciliation",
                ..
            })
        ));
        assert_eq!(map.get("wt-terminal-stale"), Some(&successor));
        drop(map);

        let observation = obs.lock().unwrap();
        assert!(
            !observation.kill_called,
            "stale row must not kill successor"
        );
        assert!(matches!(
            observation.status.as_ref(),
            Some(ProcessStatus::Running)
        ));
        assert_eq!(observation.committed_memory_mib, 512);
    }

    #[tokio::test]
    async fn fenced_transient_teardown_is_idempotent_after_owned_cleanup() {
        let (reg, _obs) = registry();
        let outcome = reg
            .ensure_worktree_vm_with_spec_outcome(
                "wt-fenced-idempotent",
                WorktreeVmRegistry::worktree_spec("wt-fenced-idempotent"),
            )
            .await
            .expect("create fenced transient binding");
        let identity = outcome
            .binding_identity
            .expect("transient create returns an ownership identity");
        reg.teardown_worktree_vm_if_current("wt-fenced-idempotent", &identity)
            .await
            .expect("first owned teardown succeeds");
        reg.teardown_worktree_vm_if_current("wt-fenced-idempotent", &identity)
            .await
            .expect("already-cleaned owned teardown is idempotent");
    }

    #[tokio::test]
    async fn stale_transient_teardown_identity_refuses_successor() {
        let (reg, _obs) = registry();
        let first = reg
            .ensure_worktree_vm_with_spec_outcome(
                "wt-fenced-successor",
                WorktreeVmRegistry::worktree_spec("wt-fenced-successor"),
            )
            .await
            .expect("create first transient binding");
        let stale_identity = first
            .binding_identity
            .expect("first create returns an ownership identity");
        reg.teardown_worktree_vm_if_current("wt-fenced-successor", &stale_identity)
            .await
            .expect("clean first transient binding");
        let successor = reg
            .ensure_worktree_vm_with_spec_outcome(
                "wt-fenced-successor",
                WorktreeVmRegistry::worktree_spec("wt-fenced-successor"),
            )
            .await
            .expect("create successor transient binding");

        assert!(matches!(
            reg.teardown_worktree_vm_if_current("wt-fenced-successor", &stale_identity)
                .await,
            Err(WorktreeVmError::StaleBinding {
                operation: "owned teardown",
                ..
            })
        ));
        assert_eq!(
            reg.resolve_worktree_vm("wt-fenced-successor")
                .await
                .expect("successor remains bound"),
            successor.handle
        );
        reg.teardown_worktree_vm_if_current(
            "wt-fenced-successor",
            &successor.binding_identity.expect("successor identity"),
        )
        .await
        .expect("clean successor transient binding");
    }

    /// A caller inside its own open transaction must not get a statement of the system.
    #[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
    #[tokio::test]
    async fn the_system_operation_refuses_inside_an_open_transaction_of_a_user() {
        use crate::storage::surreal::ContextOperationCancellation;
        use crate::test_harness::{
            crdt_workspace::AuthenticatedModelLaneFixture,
            surreal_test_store_support::IsolatedSurrealTestStore,
        };

        #[derive(SurrealValue)]
        struct Question {
            answer: String,
        }
        async fn asks(storage: SurrealStorage) -> Result<Vec<String>, SurrealStorageError> {
            storage
                .with_worktree_vm_system_operation(|database| {
                    Box::pin(async move {
                        let question = Question {
                            answer: "reached".to_owned(),
                        };
                        database.query_values("RETURN [$answer];", question).await
                    })
                })
                .await
        }

        let isolated = IsolatedSurrealTestStore::create()
            .await
            .expect("isolated database");
        let owner = AuthenticatedModelLaneFixture::create(isolated.storage(), "vm-system", &[])
            .await
            .expect("sign in the owner");
        let create = owner.workspace_create().await.expect("open the operation");
        let storage = owner.storage.clone();
        let (outside, inside) = create
            .run_with_configured_registry(owner.capabilities.clone(), async move {
                let outside = asks(storage.clone()).await;
                let inner = storage.clone();
                let inside = storage
                    .with_owned_authenticated_transaction::<_, SurrealStorageError, _>(
                        Uuid::now_v7(),
                        ContextOperationCancellation::new(),
                        move |_transaction| Box::pin(async move { Ok(asks(inner).await) }),
                    )
                    .await;
                Ok((outside, inside))
            })
            .await
            .expect("run as the signed-in owner");
        assert_eq!(
            outside.expect("a signed-in caller outside one"),
            ["reached"]
        );
        assert!(matches!(
            inside.expect("the transaction itself ends well"),
            Err(SurrealStorageError::TransactionAuthorityRequired)
        ));
    }
}

/// DX-172-VM-SCOPE-SENTINEL-01: the engine message of the ensure transaction's fixed THROW.
const WORKTREE_VM_SCOPE_DENIED_THROWN: &str = "An error occurred: HSK-WORKTREE-VM-SCOPE-DENIED";
/// The same for a START that does not fit the VM whose end was proven.
const WORKTREE_VM_END_NOT_PROVEN_THROWN: &str = "An error occurred: HSK-WORKTREE-VM-END-NOT-PROVEN";
