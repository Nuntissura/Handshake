//! Per-registry keyed async locks: an OPTIONAL in-process contention shaper
//! for embedded SurrealDB writers (MT-142 Lane A1, AC-142-8 / AC-142-10).
//!
//! Correctness never depends on these locks. The atomic `BEGIN ... COMMIT`
//! query string and its in-transaction guards (compare-and-set, `THROW`
//! codes, `UNIQUE` indexes, idempotency receipts) own correctness; RocksDB
//! optimistic transactions detect every write-write race at commit
//! (research basis
//! `Handshake_Artifacts/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1/MT-142/kb01/research/research_basis.json`,
//! `selected_design.principle` and `selected_design.keyed_lock_registry`;
//! `surrealdb-core-3.2.0/src/kvs/rocksdb/mod.rs:462-470,2133-2138`). A
//! registry in [`LockMode::Disabled`] hands out no-op guards so the
//! independent-client proof runs the same store code with the database
//! transactions alone.
//!
//! Ownership: NOT a process-global. One registry per owner; the integrating
//! lane attaches one to each `SurrealDatabase` value so two wrappers over one
//! engine can hold separate registries (recon
//! `Handshake_Artifacts/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1/MT-142/kb01/recon/lock_inventory.json`,
//! `client_handle_model.implication_for_keyed_lock_registry`, open question
//! Q3). Clones of a registry share its map.
//!
//! Why hand-rolled: `lockable`, `key-mutex` and `dashmap` are not direct
//! dependencies (`Cargo.toml` `[dependencies]`; research basis
//! `rejected_alternatives`). The `Weak`-reclamation map follows the key-mutex
//! 0.1.3 auto-deallocation pattern and its idle bound (zero entries once every
//! guard is dropped) is directly provable.
//!
//! Reclamation: every waiter and holder owns one strong reference to the
//! key's [`LockCell`]; dropping the LAST strong reference removes the map
//! entry under the map lock, whichever party drops it and in whichever order
//! guards and wait futures are dropped. A strong-count snapshot taken by the
//! releasing guard is NOT used: on a multi-thread runtime two guards of one key
//! releasing in parallel could each observe the other's still-live reference,
//! both skip removal, and leave a dangling entry (Lane B run
//! `mt142-surreal_swarm_semantics_tests-20260910T184953Z`: one entry survived
//! 10 000-key concurrent churn).
//!
//! Deadlock freedom: [`KeyedLockRegistry::acquire_many`] sorts and dedups keys
//! before acquiring, so two callers holding overlapping key sets in opposite
//! input order cannot wait on each other (lockable 0.2.0 warns that arbitrary
//! acquisition order "can easily lead to deadlocks"; research basis
//! `selected_design.keyed_lock_registry.multi_key`). Callers must not nest
//! separate `acquire` calls in arbitrary order.
//!
//! Lock-wait samples: every keyed acquire that obtains its permit records its
//! wait in an always-on bounded sink ([`LOCK_WAIT_SAMPLE_CAP`] most recent
//! samples, oldest dropped and counted by
//! [`KeyedLockRegistry::lock_wait_samples_dropped`]) so the swarm report can
//! fill `lock_wait_ms_p50_p95_p99`; [`KeyedLockRegistry::take_lock_wait_samples`]
//! drains it. Disabled mode records nothing.
//!
//! Never call this from a read-only path: reads are served from the
//! transaction snapshot and gain nothing from serialization (research basis
//! `selected_design.keyed_lock_registry.key_taxonomy`). Nothing in this module
//! touches the database.
//!
//! Visibility: `pub` because the MT-142 `tests/` swarm target (validation plan
//! `lock_registry_tests`, `how_independent_clients_are_modelled`) constructs
//! registries and asserts the idle bound from outside the crate.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Maximum retained lock-wait samples per registry; older samples are dropped
/// and counted.
pub const LOCK_WAIT_SAMPLE_CAP: usize = 65_536;

/// Lock identity. `Ord` gives the deterministic acquisition order used by
/// [`KeyedLockRegistry::acquire_many`] (variant order, then field order).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LockKey {
    /// One record mutation.
    Record { table: &'static str, id: String },
    /// A uniqueness / upsert race on a natural key discovered before the
    /// record id exists. `workspace_id` is the scope; document-scoped natural
    /// keys carry the owning document id there.
    NaturalKey {
        workspace_id: String,
        kind: &'static str,
        key: String,
    },
    /// Only for invariants that genuinely span a workspace.
    Workspace { workspace_id: String },
}

impl LockKey {
    pub fn record(table: &'static str, id: impl Into<String>) -> Self {
        Self::Record {
            table,
            id: id.into(),
        }
    }

    pub fn natural_key(
        workspace_id: impl Into<String>,
        kind: &'static str,
        key: impl Into<String>,
    ) -> Self {
        Self::NaturalKey {
            workspace_id: workspace_id.into(),
            kind,
            key: key.into(),
        }
    }

    pub fn workspace(workspace_id: impl Into<String>) -> Self {
        Self::Workspace {
            workspace_id: workspace_id.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    /// Same key serialises; different keys proceed concurrently.
    Keyed,
    /// Every acquire returns immediately with a no-op guard.
    Disabled,
}

/// Returned instead of hanging when a deadline passes while waiting.
#[derive(Debug, Error)]
#[error("keyed lock wait timed out after {} ms for {key:?}", waited.as_millis())]
pub struct LockWaitTimeout {
    pub key: LockKey,
    pub waited: Duration,
}

/// One key's cell. The outer `Arc` counts holders and waiters (one per
/// [`HeldLock`]); the inner mutex `Arc` is what `lock_owned` needs. Dropping
/// the last outer reference removes the map entry (see the module doc).
#[derive(Debug)]
struct LockCell {
    mutex: Arc<AsyncMutex<()>>,
    key: LockKey,
    registry: Weak<RegistryInner>,
}

impl Drop for LockCell {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.remove_dead_entry(&self.key);
        }
    }
}

type LockCellRef = Arc<LockCell>;

#[derive(Debug)]
struct RegistryInner {
    mode: LockMode,
    entries: StdMutex<HashMap<LockKey, Weak<LockCell>>>,
    wait_samples: StdMutex<VecDeque<Duration>>,
    dropped_samples: AtomicU64,
}

impl RegistryInner {
    fn lock_entries(&self) -> MutexGuard<'_, HashMap<LockKey, Weak<LockCell>>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_samples(&self) -> MutexGuard<'_, VecDeque<Duration>> {
        self.wait_samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record_wait(&self, wait: Duration) {
        let mut samples = self.lock_samples();
        if samples.len() >= LOCK_WAIT_SAMPLE_CAP {
            samples.pop_front();
            self.dropped_samples.fetch_add(1, Ordering::Relaxed);
        }
        samples.push_back(wait);
    }

    /// Upgrades the live cell or installs a fresh one (replacing a dangling
    /// entry whose last holder is mid-drop; that holder's removal then sees a
    /// live entry and leaves it).
    fn cell_for(self: &Arc<Self>, key: &LockKey) -> LockCellRef {
        let mut entries = self.lock_entries();
        if let Some(cell) = entries.get(key).and_then(Weak::upgrade) {
            return cell;
        }
        let cell = Arc::new(LockCell {
            mutex: Arc::new(AsyncMutex::new(())),
            key: key.clone(),
            registry: Arc::downgrade(self),
        });
        entries.insert(key.clone(), Arc::downgrade(&cell));
        cell
    }

    /// Runs from the last strong holder's drop: removes the entry unless a
    /// concurrent acquirer already installed a live cell for the key.
    fn remove_dead_entry(&self, key: &LockKey) {
        let mut entries = self.lock_entries();
        if entries
            .get(key)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            entries.remove(key);
        }
    }
}

/// Registry of keyed locks; `Clone` shares the underlying map.
#[derive(Clone, Debug)]
pub struct KeyedLockRegistry {
    inner: Arc<RegistryInner>,
}

impl KeyedLockRegistry {
    pub fn new(mode: LockMode) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                mode,
                entries: StdMutex::new(HashMap::new()),
                wait_samples: StdMutex::new(VecDeque::new()),
                dropped_samples: AtomicU64::new(0),
            }),
        }
    }

    pub fn keyed() -> Self {
        Self::new(LockMode::Keyed)
    }

    pub fn disabled() -> Self {
        Self::new(LockMode::Disabled)
    }

    pub fn mode(&self) -> LockMode {
        self.inner.mode
    }

    /// Number of map entries (held or awaited). Documented idle bound: 0.
    pub fn entry_count(&self) -> usize {
        self.inner.lock_entries().len()
    }

    /// Entries whose cell no longer has a strong holder. Documented bound once
    /// every guard and wait future is gone: 0 (the last holder's drop removes
    /// the entry; a reader racing that drop can transiently see 1).
    pub fn idle_entry_count(&self) -> usize {
        self.inner
            .lock_entries()
            .values()
            .filter(|weak| weak.strong_count() == 0)
            .count()
    }

    /// Drains the recorded lock-wait samples (most recent
    /// [`LOCK_WAIT_SAMPLE_CAP`] keyed acquires), oldest first, and resets the
    /// dropped-sample counter.
    pub fn take_lock_wait_samples(&self) -> Vec<Duration> {
        let samples = self.inner.lock_samples().drain(..).collect();
        self.inner.dropped_samples.store(0, Ordering::Relaxed);
        samples
    }

    /// Number of lock-wait samples currently retained.
    pub fn lock_wait_sample_count(&self) -> usize {
        self.inner.lock_samples().len()
    }

    /// Samples evicted by the cap since the last drain; a non-zero value means
    /// the retained percentiles describe only the most recent acquires.
    pub fn lock_wait_samples_dropped(&self) -> u64 {
        self.inner.dropped_samples.load(Ordering::Relaxed)
    }

    /// Waits without bound. Cancel-safe: dropping the future drops the
    /// waiter's cell reference, and the last reference removes the entry.
    pub async fn acquire(&self, key: LockKey) -> KeyedLockGuard {
        let Some(mut held) = self.begin(key) else {
            return KeyedLockGuard::noop();
        };
        let started = Instant::now();
        let permit = Arc::clone(&held.cell.mutex).lock_owned().await;
        held.permit = Some(permit);
        let lock_wait = started.elapsed();
        self.inner.record_wait(lock_wait);
        KeyedLockGuard::held(held, lock_wait)
    }

    /// Like [`Self::acquire`] but returns [`LockWaitTimeout`] once `deadline`
    /// passes instead of hanging.
    pub async fn acquire_with_deadline(
        &self,
        key: LockKey,
        deadline: Option<Instant>,
    ) -> Result<KeyedLockGuard, LockWaitTimeout> {
        let Some(deadline) = deadline else {
            return Ok(self.acquire(key).await);
        };
        let Some(mut held) = self.begin(key) else {
            return Ok(KeyedLockGuard::noop());
        };
        let started = Instant::now();
        let outcome = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            Arc::clone(&held.cell.mutex).lock_owned(),
        )
        .await;
        match outcome {
            Ok(permit) => {
                held.permit = Some(permit);
                let lock_wait = started.elapsed();
                self.inner.record_wait(lock_wait);
                Ok(KeyedLockGuard::held(held, lock_wait))
            }
            Err(_elapsed) => Err(LockWaitTimeout {
                key: held.cell.key.clone(),
                waited: started.elapsed(),
            }),
        }
    }

    /// Acquires every distinct key in ascending [`LockKey`] order.
    pub async fn acquire_many(&self, keys: Vec<LockKey>) -> Vec<KeyedLockGuard> {
        let mut guards = Vec::new();
        for key in ordered_unique(keys) {
            guards.push(self.acquire(key).await);
        }
        guards
    }

    /// [`Self::acquire_many`] with a shared deadline; on timeout every guard
    /// acquired so far is released before the error is returned.
    pub async fn acquire_many_with_deadline(
        &self,
        keys: Vec<LockKey>,
        deadline: Option<Instant>,
    ) -> Result<Vec<KeyedLockGuard>, LockWaitTimeout> {
        let mut guards = Vec::new();
        for key in ordered_unique(keys) {
            guards.push(self.acquire_with_deadline(key, deadline).await?);
        }
        Ok(guards)
    }

    /// Registers a strong holder for `key`; `None` in [`LockMode::Disabled`].
    fn begin(&self, key: LockKey) -> Option<HeldLock> {
        if self.inner.mode == LockMode::Disabled {
            return None;
        }
        Some(HeldLock {
            permit: None,
            cell: self.inner.cell_for(&key),
            _registry: Arc::clone(&self.inner),
        })
    }
}

fn ordered_unique(mut keys: Vec<LockKey>) -> Vec<LockKey> {
    keys.sort();
    keys.dedup();
    keys
}

/// Strong holder of a registry cell from the moment a key is looked up until
/// the guard drops. Fields drop in declaration order: the permit is released
/// first so waiters proceed, then the cell reference, whose last drop removes
/// the map entry.
#[derive(Debug)]
struct HeldLock {
    permit: Option<OwnedMutexGuard<()>>,
    cell: LockCellRef,
    _registry: Arc<RegistryInner>,
}

/// Holds one keyed lock (or nothing in [`LockMode::Disabled`]).
#[derive(Debug)]
pub struct KeyedLockGuard {
    held: Option<HeldLock>,
    lock_wait: Duration,
}

impl KeyedLockGuard {
    fn noop() -> Self {
        Self {
            held: None,
            lock_wait: Duration::ZERO,
        }
    }

    fn held(held: HeldLock, lock_wait: Duration) -> Self {
        Self {
            held: Some(held),
            lock_wait,
        }
    }

    /// Time spent waiting for the permit (zero for no-op guards); feeds the
    /// `lock_wait_ms_p50_p95_p99` report field.
    pub fn lock_wait(&self) -> Duration {
        self.lock_wait
    }

    pub fn key(&self) -> Option<&LockKey> {
        self.held.as_ref().map(|held| &held.cell.key)
    }

    pub fn is_noop(&self) -> bool {
        self.held.is_none()
    }
}
