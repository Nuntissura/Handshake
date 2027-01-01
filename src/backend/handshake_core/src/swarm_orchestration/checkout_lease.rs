//! Cross-process exclusive ownership for a declared worktree/checkout.
//!
//! The coordinator acquires these non-blocking OS file locks before a factory
//! can create any runtime resource. A guard moves from pending-spawn state into
//! the live session and is dropped only after teardown, ProcessOwnershipLedger
//! STOP, and the completed cleanup receipt all succeed.
//!
//! A launch that may start a program on this host locks its checkout against
//! every other launch. Launches that start none hold it together, and still
//! keep out every launch that may write to it, see [`starts_no_program`]. The
//! lanes of a SingleRun cloud batch share one exclusive lock, see
//! [`CloudBatchCheckout`].

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fs2::FileExt;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::error::{SwarmError, SwarmResult};
use super::ids::{ByokCloudProvider, CheckoutLeaseRef, SpawnRequest};
use crate::model_runtime::{registry::RuntimeBinding, ProviderKind};

/// What a request locks: its canonical checkout and its worktree id.
#[derive(Debug, Clone)]
struct CheckoutKeys {
    worktree_id: Option<String>,
    canonical_working_dir: Option<String>,
    locks: Vec<CheckoutKey>,
}

#[derive(Debug, Clone)]
struct CheckoutKey {
    kind: &'static str,
    normalized: String,
    display: String,
}

impl CheckoutKey {
    fn is_same_lock(&self, other: &Self) -> bool {
        self.kind == other.kind && self.normalized == other.normalized
    }

    fn conflict(&self) -> SwarmError {
        SwarmError::CheckoutLeaseConflict {
            key_kind: self.kind.to_string(),
            key: self.display.clone(),
        }
    }
}

impl CheckoutKeys {
    /// `None` when the request has no host checkout to protect.
    fn of(request: &SpawnRequest) -> SwarmResult<Option<Self>> {
        let worktree_id = request
            .worktree_id()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let canonical_working_dir = request
            .working_dir()
            .map(canonical_checkout_root)
            .transpose()?
            .map(|path| path.display().to_string());

        // A grouping-only worktree id has no host checkout to protect. Warm VM
        // requests are the exception: their remote worktree identity is itself
        // the exclusive substrate key even when no host cwd exists.
        if canonical_working_dir.is_none() && !request.wants_warm_vm_execution() {
            return Ok(None);
        }

        let mut locks = Vec::with_capacity(2);
        for (kind, value) in [
            ("canonical_path", canonical_working_dir.as_ref()),
            ("worktree_id", worktree_id.as_ref()),
        ] {
            if let Some(value) = value {
                locks.push(CheckoutKey {
                    kind,
                    normalized: normalized_identity(value),
                    display: value.clone(),
                });
            }
        }
        Ok(Some(Self {
            worktree_id,
            canonical_working_dir,
            locks,
        }))
    }

    fn is_same_checkout(&self, other: &Self) -> bool {
        self.locks.len() == other.locks.len()
            && self
                .locks
                .iter()
                .zip(&other.locks)
                .all(|(left, right)| left.is_same_lock(right))
    }

    /// A lock that both would take.
    fn shared_lock(&self, other: &Self) -> Option<&CheckoutKey> {
        self.locks
            .iter()
            .find(|key| other.locks.iter().any(|held| key.is_same_lock(held)))
    }
}

/// The locked files of one checkout. Dropping the last share unlocks them.
#[derive(Debug)]
struct LockedCheckout {
    lease_id: Uuid,
    keys: CheckoutKeys,
    locked_files: Vec<File>,
}

impl LockedCheckout {
    /// `together`: other holders that also lock it together are let in, and nobody else.
    fn lock(keys: CheckoutKeys, together: bool) -> SwarmResult<Self> {
        let lock_root = std::env::temp_dir()
            .join("handshake")
            .join("worktree_checkout_leases");
        std::fs::create_dir_all(&lock_root).map_err(|error| {
            SwarmError::CheckoutLeaseFailed(format!(
                "cannot create checkout lease root {}: {error}",
                lock_root.display()
            ))
        })?;

        // The locks taken before a refusal are released with `locked`.
        let mut locked = Self {
            lease_id: Uuid::now_v7(),
            locked_files: Vec::with_capacity(keys.locks.len()),
            keys,
        };
        for key in &locked.keys.locks {
            let key_kind = key.kind;
            let lock_path = lock_path(&lock_root, key_kind, &key.normalized);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&lock_path)
                .map_err(|error| {
                    SwarmError::CheckoutLeaseFailed(format!(
                        "cannot open {key_kind} checkout lease {}: {error}",
                        lock_path.display()
                    ))
                })?;
            let taken = if together {
                FileExt::try_lock_shared(&file)
            } else {
                FileExt::try_lock_exclusive(&file)
            };
            if let Err(error) = taken {
                if error.kind() == fs2::lock_contended_error().kind() {
                    return Err(key.conflict());
                }
                return Err(SwarmError::CheckoutLeaseFailed(format!(
                    "cannot acquire {key_kind} checkout lease {}: {error}",
                    lock_path.display()
                )));
            }
            locked.locked_files.push(file);
        }
        Ok(locked)
    }
}

impl Drop for LockedCheckout {
    fn drop(&mut self) {
        for file in self.locked_files.iter().rev() {
            let _ = FileExt::unlock(file);
        }
    }
}

/// One owner of a locked checkout. The lanes of one cloud batch hold the same
/// lock, each with its own guard and lease reference.
#[derive(Debug)]
pub(crate) struct CheckoutLeaseGuard {
    lease_ref: CheckoutLeaseRef,
    _locked: Arc<LockedCheckout>,
}

impl CheckoutLeaseGuard {
    pub(crate) fn acquire(
        request: &SpawnRequest,
        owner_generation: u64,
    ) -> SwarmResult<Option<Self>> {
        let Some(keys) = CheckoutKeys::of(request)? else {
            return Ok(None);
        };
        let locked = Arc::new(LockedCheckout::lock(keys.clone(), starts_no_program(request))?);
        Ok(Some(Self::of(request, owner_generation, keys, locked)))
    }

    fn of(
        request: &SpawnRequest,
        owner_generation: u64,
        keys: CheckoutKeys,
        locked: Arc<LockedCheckout>,
    ) -> Self {
        Self {
            lease_ref: CheckoutLeaseRef {
                lease_id: locked.lease_id,
                owner_generation,
                owner_instance_id: request.instance_id,
                worktree_id: keys.worktree_id,
                canonical_working_dir: keys.canonical_working_dir,
            },
            _locked: locked,
        }
    }

    pub(crate) fn lease_ref(&self) -> &CheckoutLeaseRef {
        &self.lease_ref
    }
}

/// The checkouts of one approved SingleRun cloud batch, locked before its
/// consent is stored.
///
/// Its lanes run no program on this host, so they may work for one checkout
/// together. Only a holder of this value can share it: no run id or consent id
/// gives a right to it. The batch holds its own share until its last handover
/// or, after a failure, until its cleanup ended; every lane holds one until its
/// cleanup receipt. The checkout is free when the last share is gone.
#[derive(Debug)]
pub(crate) struct CloudBatchCheckout {
    locked: Vec<Arc<LockedCheckout>>,
}

impl CloudBatchCheckout {
    /// Lanes share a lock only when both keys are equal. Any other overlap of
    /// two lanes is refused like that of two separate launches.
    pub(crate) fn reserve(requests: &[SpawnRequest]) -> SwarmResult<Self> {
        let mut batch = Self { locked: Vec::new() };
        for request in requests {
            require_no_local_program(request)?;
            let Some(keys) = CheckoutKeys::of(request)? else {
                continue;
            };
            if batch.find(&keys).is_some() {
                continue;
            }
            if let Some(key) = batch
                .locked
                .iter()
                .find_map(|held| keys.shared_lock(&held.keys))
            {
                return Err(key.conflict());
            }
            batch.locked.push(Arc::new(LockedCheckout::lock(keys, false)?));
        }
        Ok(batch)
    }

    /// The share of one lane, checked again at its launch.
    pub(crate) fn share_for(
        &self,
        request: &SpawnRequest,
        owner_generation: u64,
    ) -> SwarmResult<Option<CheckoutLeaseGuard>> {
        require_no_local_program(request)?;
        let Some(keys) = CheckoutKeys::of(request)? else {
            return Ok(None);
        };
        let locked = self.find(&keys).cloned().ok_or_else(|| {
            SwarmError::CheckoutLeaseFailed(
                "the approved cloud batch did not reserve the checkout of this lane".to_string(),
            )
        })?;
        Ok(Some(CheckoutLeaseGuard::of(
            request,
            owner_generation,
            keys,
            locked,
        )))
    }

    fn find(&self, keys: &CheckoutKeys) -> Option<&Arc<LockedCheckout>> {
        self.locked
            .iter()
            .find(|held| held.keys.is_same_checkout(keys))
    }
}

/// An API-key lane of a known provider outside a warm VM.
fn is_cloud_api(request: &SpawnRequest) -> bool {
    let known_cloud_api = request.provider == Some(ProviderKind::ByokCloud)
        && match request.byok_cloud_provider {
            Some(ByokCloudProvider::Anthropic | ByokCloudProvider::OpenAi) => true,
            None => false,
        };
    known_cloud_api && !request.wants_warm_vm_execution()
}

/// Whether two of these may use one checkout at the same time: they have no
/// program on this host that could write to it, and their folder is only
/// recorded. Every other launch may write, so a new kind of launch stays
/// exclusive until it is added here.
fn starts_no_program(request: &SpawnRequest) -> bool {
    let engine = request
        .dexterity_launch
        .as_ref()
        .and_then(|launch| launch.engine_profile.as_ref())
        .map(|snapshot| snapshot.profile.engine);
    let local = matches!(request.provider, None | Some(ProviderKind::Local))
        && !request.wants_warm_vm_execution()
        && request.isolation_tier != Some(crate::sandbox::adapter::IsolationTier::Tier3Microvm);
    is_cloud_api(request) || (local && answers_inside_the_backend(request.runtime_binding, engine))
}

/// A model that this backend itself has loaded, with an engine profile that says so.
fn answers_inside_the_backend(
    binding: RuntimeBinding,
    engine: Option<handshake_dexterity::Engine>,
) -> bool {
    use handshake_dexterity::Engine;
    matches!(
        (binding, engine),
        (RuntimeBinding::Candle, Some(Engine::BuiltInCandle))
            | (RuntimeBinding::LlamaCpp, Some(Engine::BuiltInLlamaCpp))
    )
}

/// The lanes of a batch share one lock, so each is checked by itself.
fn require_no_local_program(request: &SpawnRequest) -> SwarmResult<()> {
    if is_cloud_api(request) {
        return Ok(());
    }
    Err(SwarmError::CheckoutLeaseFailed(
        "only cloud API lanes that start no local program can share a checkout".to_string(),
    ))
}

pub(crate) fn canonical_checkout_root(raw: &str) -> SwarmResult<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SwarmError::CheckoutLeaseFailed(
            "working_dir is blank".to_string(),
        ));
    }
    let canonical = std::fs::canonicalize(trimmed).map_err(|error| {
        SwarmError::CheckoutLeaseFailed(format!(
            "cannot canonicalize checkout working_dir {trimmed}: {error}"
        ))
    })?;
    if !canonical.is_dir() {
        return Err(SwarmError::CheckoutLeaseFailed(format!(
            "checkout working_dir is not a directory: {}",
            canonical.display()
        )));
    }

    Ok(canonical
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .unwrap_or(canonical.as_path())
        .to_path_buf())
}

fn normalized_identity(value: &str) -> String {
    let normalized = value.trim().replace('\\', "/");
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn lock_path(root: &Path, key_kind: &str, normalized_identity: &str) -> PathBuf {
    let digest = Sha256::digest(normalized_identity.as_bytes());
    root.join(format!("{key_kind}-{}.lock", hex::encode(digest)))
}
