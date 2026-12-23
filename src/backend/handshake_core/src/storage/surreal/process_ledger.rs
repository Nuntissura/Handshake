use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use surrealdb::types::{RecordId, SurrealValue};
use uuid::Uuid;

use crate::process_ledger::reclaim::{
    default_dead_owner_confirmation_gap, ran_inside_its_runtime,
    runtime_owner_loopback_lease_is_free,
    EndedInProcessRows, EndedWatchers, LastingFailures, ReclaimResourceScope, ScopedReclaimProcessStore,
    ScopedReclaimableProcess, StaleSessionProcessSet,
};
use crate::process_ledger::{
    EmbeddedRuntimeInstanceDescriptor, LedgerEvent, LedgerEventKind, ProcessEngineKind,
    ProcessLedgerError, ProcessLedgerStore, ProcessRuntimeOwner, ProcessStop, ReclaimClaim,
    ReclaimKillOperation, ReclaimKillOperationCandidate, ReclaimKillOperationStatus,
    RowAdmissionCheck, StaleSessionSource, EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID,
    EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL, PROCESS_LEDGER_TABLE_NAME,
};
use crate::sandbox::palmistry_watcher::{look_at_process, ProcessLook};

use super::{retry::retry_transaction_conflicts, SurrealStorage, SurrealStorageError};

const SCHEMA: &str = include_str!("process_ledger_schema.surql");

#[derive(Clone)]
pub struct SurrealProcessLedgerStore {
    storage: SurrealStorage,
}

/// Read-only, exact-scope projection of one durable ProcessLedger lifecycle.
///
/// The canonical EventLedger link is verified before this projection is
/// returned. Both open and stopped rows are inspectable so registry recovery
/// does not lose the ownership evidence for an unloaded artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOwnershipInspection {
    pub process_uuid: Uuid,
    pub os_pid: Option<u32>,
    pub model_artifact_sha256: Option<String>,
    pub engine_kind: ProcessEngineKind,
    pub owner_role: String,
    pub owner_wp: Option<String>,
    pub sandbox_adapter_id: Option<String>,
    pub lifecycle_state: LedgerEventKind,
    pub started_at: DateTime<Utc>,
    pub stopped_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i64>,
    pub stop_reason: Option<String>,
    pub runtime_owner: Option<ProcessRuntimeOwner>,
    pub resource_scope: ReclaimResourceScope,
    pub event_ledger_event_id: RecordId,
}

#[derive(Clone)]
pub struct SurrealModelLaneStaleSessionSource {
    storage: SurrealStorage,
    runtime_instance: EmbeddedRuntimeInstanceDescriptor,
    dead_owner_confirmation_gap: Duration,
    dead_owner_first_observed_free: Arc<Mutex<HashMap<ProcessRuntimeOwner, Instant>>>,
    /// The vetoes of the restart scan that still last, so that not every scan logs them again.
    lasting_vetoes: Arc<Mutex<LastingFailures>>,
    dead_owner_walk: Arc<Mutex<DeadOwnerWalk>>,
}

/// Where the walk of `record_dead_owners` over the other programs of this host stands.
#[derive(Debug, Clone, Default)]
struct DeadOwnerWalk {
    /// The owners of the last page whose lease was free once. They need a second look.
    waiting: Vec<ProcessRuntimeOwner>,
    /// Where the next page starts. `None` is the newest owner.
    next: Option<Uuid>,
}

impl SurrealModelLaneStaleSessionSource {
    pub fn new(
        storage: SurrealStorage,
        runtime_instance: EmbeddedRuntimeInstanceDescriptor,
    ) -> Self {
        Self {
            storage,
            runtime_instance,
            dead_owner_confirmation_gap: default_dead_owner_confirmation_gap(),
            dead_owner_first_observed_free: Arc::new(Mutex::new(HashMap::new())),
            lasting_vetoes: Arc::default(),
            dead_owner_walk: Arc::default(),
        }
    }

    /// Counts the veto `key` once per scan. `Some(count)` when it must be logged.
    fn note_veto(&self, vetoed: &mut Vec<String>, key: String, cause: &str) -> Option<u64> {
        if vetoed.contains(&key) {
            return None;
        }
        let logged = self
            .lasting_vetoes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .note(Some(&key), cause);
        vetoed.push(key);
        logged
    }

    pub fn with_dead_owner_confirmation_gap(mut self, gap: Duration) -> Self {
        self.dead_owner_confirmation_gap = gap;
        self
    }

    /// Whether the program that owned the process is gone: its lease was free twice, at least the confirmation gap
    /// apart. The first look only starts the gap and answers `false`.
    pub(crate) fn owner_is_confirmed_dead(&self, owner: &ProcessRuntimeOwner) -> bool {
        let observed_free = runtime_owner_loopback_lease_is_free(owner);
        let mut observations = self
            .dead_owner_first_observed_free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !observed_free {
            observations.remove(owner);
            return false;
        }
        if self.dead_owner_confirmation_gap.is_zero() {
            return true;
        }
        let now = Instant::now();
        match observations.get(owner) {
            Some(first_observed)
                if now.duration_since(*first_observed) >= self.dead_owner_confirmation_gap =>
            {
                true
            }
            Some(_) => false,
            None => {
                observations.insert(owner.clone(), now);
                tracing::info!(
                    target: "handshake::process_ledger::reclaim",
                    runtime_instance_id = %owner.runtime_instance_id,
                    lease_port = owner.lease_port,
                    confirmation_gap_ms = self.dead_owner_confirmation_gap.as_millis(),
                    "prior runtime-owner loopback lease observed free for the first time; restart reclaim is withheld until a second corroborating observation"
                );
                false
            }
        }
    }

    async fn restart_lifecycle_rows(
        &self,
        complete_scope: bool,
    ) -> Result<Vec<RestartLifecycleRow>, ProcessLedgerError> {
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<RestartLifecycleRow, _>(
                            RESTART_LIFECYCLE_ROWS,
                            RestartLifecycleBindings { complete_scope },
                        )
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)
    }

    async fn stale_lifecycle_rows(
        &self,
        complete_scope: bool,
    ) -> Result<Vec<StaleLifecycleRow>, ProcessLedgerError> {
        let bindings = StaleLifecycleBindings { complete_scope };
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<StaleLifecycleRow, _>(STALE_LIFECYCLE_ROWS, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)
    }

    async fn model_lane_authority_rows(
        &self,
        scope: &ExactResourceScope,
    ) -> Result<Vec<ModelLaneAuthorityRow>, ProcessLedgerError> {
        let bindings = ModelLaneAuthorityBindings {
            owner_account_id: scope.owner_account_id.clone(),
            actor_principal_id: scope.actor_principal_id.clone(),
            authenticated_session_id: scope.authenticated_session_id.clone(),
            access_space_id: scope.access_space_id.clone(),
            workspace_id: scope.workspace_id.clone(),
        };
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<ModelLaneAuthorityRow, _>(
                            MODEL_LANE_AUTHORITY_ROWS_FOR_SCOPE,
                            bindings,
                        )
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)
    }

    async fn restart_process_sets(
        &self,
    ) -> Result<Vec<StaleSessionProcessSet>, ProcessLedgerError> {
        let complete_rows = self.restart_lifecycle_rows(true).await?;
        let incomplete_rows = self.restart_lifecycle_rows(false).await?;
        let mut parsed_rows = Vec::with_capacity(complete_rows.len() + incomplete_rows.len());
        let mut canonical_descriptors = HashMap::<Uuid, ProcessRuntimeOwner>::new();
        let mut conflicting_instance_ids = BTreeSet::<Uuid>::new();
        let mut vetoed = Vec::new();

        for (row, complete_scope) in complete_rows
            .into_iter()
            .map(|row| (row, true))
            .chain(incomplete_rows.into_iter().map(|row| (row, false)))
        {
            // A row from the incomplete-attribution query may carry a PARTIAL
            // ResourceScope. Such a row cannot participate in a scope-keyed
            // reclaim decision, so it must VETO its session (handled below) and
            // must NOT abort the whole scan: one legacy unattributed row may not
            // suppress every genuinely reclaimable sibling session (MT-019 P-1).
            // A complete-scope row with partial attribution is still fail-closed.
            let scope = match restart_lifecycle_scope(&row) {
                Ok(scope) => scope,
                Err(error) if !complete_scope => {
                    let key = format!("partial scope {}", row.process_uuid);
                    if let Some(failure_count) = self.note_veto(&mut vetoed, key, &error.to_string()) {
                        tracing::warn!(
                            target: "handshake::process_ledger::reclaim",
                            process_uuid = %row.process_uuid,
                            failure_count,
                            error = %error,
                            "restart-orphan row carries partial ResourceScope attribution; vetoing its session instead of aborting the scan"
                        );
                    }
                    None
                }
                Err(error) => return Err(error),
            };
            if complete_scope && scope.is_none() {
                return Err(ProcessLedgerError::Store(
                    "complete-scope Surreal restart row has no ResourceScope".to_owned(),
                ));
            }
            let owner = runtime_owner_from_restart_row(&row)?;
            if let Some(owner) = &owner {
                match canonical_descriptors.get(&owner.runtime_instance_id) {
                    Some(canonical) if canonical != owner => {
                        conflicting_instance_ids.insert(owner.runtime_instance_id);
                    }
                    None => {
                        canonical_descriptors.insert(owner.runtime_instance_id, owner.clone());
                    }
                    Some(_) => {}
                }
            }
            if row.parent_session_id.is_some() && row.sandbox_adapter_id.is_some() {
                parsed_rows.push((
                    row.parent_session_id.expect("candidate checked"),
                    row.process_uuid,
                    scope,
                    owner,
                    complete_scope,
                ));
            }
        }

        let mut veto_sessions = BTreeSet::<String>::new();
        let mut session_scopes = BTreeMap::<String, BTreeSet<ExactResourceScope>>::new();
        let mut session_safe =
            BTreeMap::<(ExactResourceScope, String), (bool, BTreeSet<Uuid>)>::new();
        let mut descriptor_state = HashMap::<ProcessRuntimeOwner, bool>::new();
        for (session_id, process_uuid, scope, owner, complete_scope) in parsed_rows {
            let Some(scope) = scope.filter(|_| complete_scope) else {
                veto_sessions.insert(session_id);
                continue;
            };
            session_scopes
                .entry(session_id.clone())
                .or_default()
                .insert(scope.clone());
            let safely_dead = match owner {
                Some(owner) if conflicting_instance_ids.contains(&owner.runtime_instance_id) => {
                    let key = format!("conflicting owner {} {session_id}", owner.runtime_instance_id);
                    if let Some(failure_count) = self.note_veto(&mut vetoed, key, "conflict") {
                        tracing::error!(
                            runtime_instance_id = %owner.runtime_instance_id,
                            session_id,
                            failure_count,
                            "conflicting typed runtime-owner descriptors veto Surreal restart reclaim"
                        );
                    }
                    false
                }
                Some(owner)
                    if owner.host_scope_id == self.runtime_instance.host_scope_id
                        && owner.runtime_instance_id != self.runtime_instance.instance_id
                        && owner.lease_schema_id == EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID
                        && owner.lease_protocol == EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL =>
                {
                    if let Some(dead) = descriptor_state.get(&owner) {
                        *dead
                    } else {
                        let dead = self.owner_is_confirmed_dead(&owner);
                        descriptor_state.insert(owner, dead);
                        dead
                    }
                }
                _ => false,
            };
            session_safe
                .entry((scope, session_id))
                .and_modify(|(safe, process_uuids)| {
                    *safe &= safely_dead;
                    process_uuids.insert(process_uuid);
                })
                .or_insert_with(|| (safely_dead, BTreeSet::from([process_uuid])));
        }
        self.lasting_vetoes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scanned(&vetoed);

        let mut candidates = Vec::new();
        for ((scope, session_id), (safe, process_uuids)) in session_safe {
            let single_scope = session_scopes
                .get(&session_id)
                .is_some_and(|scopes| scopes.len() == 1);
            if safe && single_scope && !veto_sessions.contains(&session_id) {
                candidates.push(StaleSessionProcessSet {
                    resource_scope: reclaim_resource_scope(&scope)?,
                    session_id,
                    authorized_process_uuids: process_uuids.into_iter().collect(),
                });
            }
        }
        Ok(candidates)
    }

    /// The other runtime instances of this host that own process rows, open or ended, at most [`OWNERS_PER_PASS`] at
    /// a time, the newest first: the ids begin with the time of their start. `before` is the `next` of the page before.
    /// An instance that is named by more than one descriptor is left out, because its lease proves nothing. This
    /// only reads: it looks at no lease and says nothing about an end. The same `before` gives the same group again,
    /// which a caller needs, because an owner counts as dead only after two looks.
    pub(crate) async fn other_owners_of_this_host(
        &self,
        before: Option<Uuid>,
    ) -> Result<RuntimeOwnerPage, ProcessLedgerError> {
        self.owner_page(before, OWNERS_PER_PASS).await
    }

    async fn owner_page(
        &self,
        before: Option<Uuid>,
        limit: usize,
    ) -> Result<RuntimeOwnerPage, ProcessLedgerError> {
        refuse_signed_in_reader("the walk over runtime owners")?;
        let bindings = OwnerPageBindings {
            before: before.unwrap_or(Uuid::max()),
            own_instance_id: self.runtime_instance.instance_id,
            // One more than a page, to see whether another page follows.
            row_limit: i64::try_from(limit + 1)
                .map_err(|_| ProcessLedgerError::InvalidConfig("owner page is too large".to_owned()))?,
        };
        let mut rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<OwnerDescriptorRow, _>(OWNER_DESCRIPTORS_BEFORE, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        let mut next = None;
        if rows.len() > limit {
            // The last instance may have more descriptors than were read, so the next page starts with it. An instance
            // that fills a whole page has too many of them and is passed over.
            let cut = rows[limit].owner_runtime_instance_id;
            if rows[0].owner_runtime_instance_id != cut {
                rows.retain(|row| row.owner_runtime_instance_id != cut);
            }
            next = rows.last().map(|row| row.owner_runtime_instance_id);
        }
        let mut owners = Vec::new();
        for descriptors in rows.chunk_by(|a, b| a.owner_runtime_instance_id == b.owner_runtime_instance_id) {
            let [descriptor] = descriptors else {
                tracing::warn!(
                    target: "handshake::process_ledger::reclaim",
                    runtime_instance_id = %descriptors[0].owner_runtime_instance_id,
                    descriptors = descriptors.len(),
                    "a runtime instance is named by more than one lease and is left out"
                );
                continue;
            };
            // Another host, an older kind of lease or an incomplete row: nothing here could look at that lease.
            owners.extend(descriptor.lease_on(&self.runtime_instance.host_scope_id));
        }
        Ok(RuntimeOwnerPage { owners, next })
    }

    /// Looks at the lease of each owner. Records those that were free twice and returns those that need a second look.
    async fn record_dead_among(
        &self,
        owners: Vec<ProcessRuntimeOwner>,
    ) -> Result<Vec<ProcessRuntimeOwner>, ProcessLedgerError> {
        let (dead, mut others): (Vec<_>, Vec<_>) =
            owners.into_iter().partition(|owner| self.owner_is_confirmed_dead(owner));
        if !dead.is_empty() {
            let bindings = SeenDeadBindings {
                owners: dead
                    .iter()
                    .map(|owner| SeenDeadOwner {
                        runtime_instance_id: owner.runtime_instance_id.to_string(),
                        host_scope_id: owner.host_scope_id.clone(),
                    })
                    .collect(),
            };
            self.storage
                .with_data_operation(|database| {
                    Box::pin(async move { database.query_bound(RECORD_SEEN_DEAD_OWNERS, bindings).await })
                })
                .await
                .map_err(surreal_store_error)?;
        }
        let observed = self
            .dead_owner_first_observed_free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // An owner whose lease is taken lives, or another program has its port. The next walk asks again.
        others.retain(|owner| observed.contains_key(owner));
        Ok(others)
    }

    /// The owners of the page that are not recorded as dead yet.
    async fn not_recorded_as_dead(
        &self,
        mut owners: Vec<ProcessRuntimeOwner>,
    ) -> Result<Vec<ProcessRuntimeOwner>, ProcessLedgerError> {
        let ids = || owners.iter().map(|owner| owner.runtime_instance_id);
        let (Some(oldest), Some(newest)) = (ids().min(), ids().max()) else {
            return Ok(owners);
        };
        let bindings = SeenDeadRangeBindings { oldest: oldest.to_string(), newest: newest.to_string() };
        let recorded = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move { database.query_values::<Uuid, _>(SEEN_DEAD_BETWEEN, bindings).await })
            })
            .await
            .map_err(surreal_store_error)?
            .into_iter()
            .collect::<HashSet<_>>();
        owners.retain(|owner| !recorded.contains(&owner.runtime_instance_id));
        Ok(owners)
    }

    /// The descriptors of all open rows by runtime instance. An instance that is named
    /// by more than one descriptor proves nothing about its death.
    async fn open_owner_descriptors(
        &self,
    ) -> Result<HashMap<Uuid, HashSet<ProcessRuntimeOwner>>, ProcessLedgerError> {
        let mut descriptors = HashMap::<Uuid, HashSet<ProcessRuntimeOwner>>::new();
        for complete_scope in [true, false] {
            for row in self.restart_lifecycle_rows(complete_scope).await? {
                if let Some(owner) = runtime_owner_from_restart_row(&row)? {
                    descriptors
                        .entry(owner.runtime_instance_id)
                        .or_default()
                        .insert(owner);
                }
            }
        }
        Ok(descriptors)
    }

    async fn restart_session_ids(&self) -> Result<Vec<String>, ProcessLedgerError> {
        Ok(self
            .restart_process_sets()
            .await?
            .into_iter()
            .map(|candidate| candidate.session_id)
            .collect())
    }

    async fn stale_process_sets(
        &self,
        ttl: Duration,
    ) -> Result<Vec<StaleSessionProcessSet>, ProcessLedgerError> {
        let incomplete_rows = self.stale_lifecycle_rows(false).await?;
        let mut veto_sessions = BTreeSet::<String>::new();
        for row in incomplete_rows {
            if let Some(session_id) = row.parent_session_id {
                veto_sessions.insert(session_id);
            }
        }

        let complete_rows = self.stale_lifecycle_rows(true).await?;
        let mut rows_by_scope = BTreeMap::<ExactResourceScope, Vec<(String, Uuid, bool)>>::new();
        for row in complete_rows {
            let Some(session_id) = row.parent_session_id.clone() else {
                continue;
            };
            let scope = stale_lifecycle_scope(&row)?.ok_or_else(|| {
                ProcessLedgerError::Store(
                    "complete-scope Surreal stale-session row has no ResourceScope".to_owned(),
                )
            })?;
            let owned_by_self = row.owner_runtime_instance_id
                == Some(self.runtime_instance.instance_id)
                && row.owner_host_scope_id.as_deref()
                    == Some(self.runtime_instance.host_scope_id.as_str());
            rows_by_scope.entry(scope).or_default().push((
                session_id,
                row.process_uuid,
                owned_by_self,
            ));
        }

        let now = Utc::now();
        let ttl = chrono::Duration::from_std(ttl).map_err(|error| {
            ProcessLedgerError::InvalidConfig(format!("invalid stale-session TTL: {error}"))
        })?;
        let mut session_scopes = BTreeMap::<String, BTreeSet<ExactResourceScope>>::new();
        let mut session_reclaimable =
            BTreeMap::<(ExactResourceScope, String), (bool, BTreeSet<Uuid>)>::new();

        for (scope, lifecycle_rows) in rows_by_scope {
            let authority_rows = self.model_lane_authority_rows(&scope).await?;
            let mut lane_records = Vec::with_capacity(authority_rows.len());
            for authority_row in authority_rows {
                if model_lane_authority_scope(&authority_row)? != scope {
                    return Err(ProcessLedgerError::Store(
                        "Surreal model-lane authority escaped its bound ResourceScope".to_owned(),
                    ));
                }
                let record =
                    serde_json::from_str::<Value>(&authority_row.record_json).map_err(|error| {
                        ProcessLedgerError::Store(format!(
                            "model lane stale-session record is invalid JSON: {error}"
                        ))
                    })?;
                lane_records.push(record);
            }

            for (session_id, process_uuid, owned_by_self) in lifecycle_rows {
                session_scopes
                    .entry(session_id.clone())
                    .or_default()
                    .insert(scope.clone());
                let mut exact_matches = 0usize;
                let mut row_reclaimable = owned_by_self;
                for record in &lane_records {
                    if let Some(reclaimable) = exact_model_lane_reclaimability(
                        record,
                        &session_id,
                        process_uuid,
                        now,
                        ttl,
                    )? {
                        exact_matches += 1;
                        row_reclaimable &= reclaimable;
                    }
                }
                row_reclaimable &= exact_matches == 1;
                session_reclaimable
                    .entry((scope.clone(), session_id))
                    .and_modify(|(all_reclaimable, process_uuids)| {
                        *all_reclaimable &= row_reclaimable;
                        process_uuids.insert(process_uuid);
                    })
                    .or_insert_with(|| (row_reclaimable, BTreeSet::from([process_uuid])));
            }
        }

        let mut candidates = Vec::new();
        for ((scope, session_id), (all_reclaimable, process_uuids)) in session_reclaimable {
            let single_scope = session_scopes
                .get(&session_id)
                .is_some_and(|scopes| scopes.len() == 1);
            if all_reclaimable && single_scope && !veto_sessions.contains(&session_id) {
                candidates.push(StaleSessionProcessSet {
                    resource_scope: reclaim_resource_scope(&scope)?,
                    session_id,
                    authorized_process_uuids: process_uuids.into_iter().collect(),
                });
            }
        }
        Ok(candidates)
    }
}

#[async_trait]
impl StaleSessionSource for SurrealModelLaneStaleSessionSource {
    fn self_runtime_instance_id(&self) -> Option<Uuid> {
        Some(self.runtime_instance.instance_id)
    }

    fn self_runtime_owner_scope(&self) -> Option<(Uuid, String)> {
        Some((
            self.runtime_instance.instance_id,
            self.runtime_instance.host_scope_id.clone(),
        ))
    }

    async fn restart_sessions(&self) -> Result<Vec<String>, ProcessLedgerError> {
        self.restart_session_ids().await
    }

    async fn close_ended_in_process_rows(
        &self,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<EndedInProcessRows, ProcessLedgerError> {
        let bindings = OpenAdapterlessBindings {
            runtime_instance_id: self.runtime_instance.instance_id,
            host_scope_id: self.runtime_instance.host_scope_id.clone(),
            lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
            lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
        };
        let mut rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<LifecycleRow, _>(OPEN_ADAPTERLESS_ROWS, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        rows.retain(|row| ran_inside_its_runtime(row.os_pid, &row.metadata));
        let mut outcome = EndedInProcessRows::default();
        if rows.is_empty() {
            return Ok(outcome);
        }

        let descriptors = self.open_owner_descriptors().await?;
        let store = SurrealProcessLedgerStore::new(self.storage.clone());
        for row in rows {
            if cancelled() {
                break;
            }
            let (owner, stop) = match stop_without_exit_code(row, "in_process_runtime_ended") {
                Ok(parts) => parts,
                Err(error) => {
                    outcome
                        .row_errors
                        .push(format!("a malformed in-process row stays open: {error}"));
                    continue;
                }
            };
            let one_descriptor = descriptors
                .get(&owner.runtime_instance_id)
                .is_some_and(|known| known.len() == 1);
            if !one_descriptor || !self.owner_is_confirmed_dead(&owner) {
                continue;
            }
            match store.write_batch(vec![LedgerEvent::Stop(stop)]).await {
                Ok(()) => outcome.closed += 1,
                // The row was closed or claimed since the read; it is not ours to change.
                Err(ProcessLedgerError::StopIdentityConflict { .. }) => tracing::warn!(
                    target: "handshake::process_ledger::reclaim",
                    "an in-process row changed before its STOP; it is left as it is"
                ),
                // A closed store refuses every later write as well.
                Err(error) if !self.storage.is_accepting_operations() => return Err(error),
                Err(error) => {
                    outcome
                        .row_errors
                        .push(format!("the STOP of an in-process row failed: {error}"));
                }
            }
        }
        Ok(outcome)
    }

    /// The newest owner comes first, so a program that crashed just now is recorded by the second pass after the start.
    async fn record_dead_owners(&self) -> Result<(), ProcessLedgerError> {
        refuse_signed_in_reader("the record of dead runtime owners")?;
        let walk = || self.dead_owner_walk.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut state = walk().clone();
        state.waiting = self.record_dead_among(std::mem::take(&mut state.waiting)).await?;
        if state.waiting.is_empty() {
            // This read also refuses a store without the table, before anything is written.
            let page = self.other_owners_of_this_host(state.next).await?;
            let owners = self.not_recorded_as_dead(page.owners).await?;
            state = DeadOwnerWalk { waiting: self.record_dead_among(owners).await?, next: page.next };
        }
        // An error above leaves the walk where it was.
        *walk() = state;
        Ok(())
    }

    async fn stop_ended_watchers(
        &self,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<EndedWatchers, ProcessLedgerError> {
        SurrealProcessLedgerStore::new(self.storage.clone())
            .stop_ended_watchers(&self.runtime_instance.host_scope_id, cancelled)
            .await
    }

    async fn restart_session_process_sets(
        &self,
    ) -> Result<Vec<StaleSessionProcessSet>, ProcessLedgerError> {
        self.restart_process_sets().await
    }

    async fn stale_sessions(&self, ttl: Duration) -> Result<Vec<String>, ProcessLedgerError> {
        Ok(self
            .stale_process_sets(ttl)
            .await?
            .into_iter()
            .map(|candidate| candidate.session_id)
            .collect())
    }

    async fn stale_session_process_sets(
        &self,
        ttl: Duration,
    ) -> Result<Vec<StaleSessionProcessSet>, ProcessLedgerError> {
        self.stale_process_sets(ttl).await
    }
}

impl SurrealProcessLedgerStore {
    pub fn new(storage: SurrealStorage) -> Self {
        Self { storage }
    }

    pub async fn open(storage: SurrealStorage) -> Result<Self, ProcessLedgerError> {
        let store = Self::new(storage);
        store.preflight().await?;
        Ok(store)
    }

    pub fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    /// Looks once at every adopted crash watcher of the host and writes the STOP of those that are gone.
    ///
    /// This is an observation of the program for the watchers of every person, so it must not run inside a login. It
    /// ends no process. One row that cannot be closed does not keep the later rows open.
    pub(crate) async fn stop_ended_watchers(
        &self,
        host_scope_id: &str,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<EndedWatchers, ProcessLedgerError> {
        refuse_signed_in_reader("the look at the crash watchers")?;
        let bindings = OpenWatcherBindings { host_scope_id: host_scope_id.to_owned() };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<LifecycleRow, _>(OPEN_ADOPTED_WATCHERS, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        let mut outcome = EndedWatchers::default();
        for row in rows {
            if cancelled() {
                break;
            }
            let process_uuid = row.process_uuid;
            let pid = row.os_pid.and_then(|pid| u32::try_from(pid).ok());
            let birth = row.metadata.get("os_creation_time_100ns").and_then(Value::as_u64);
            let (Some(pid), Some(birth)) = (pid, birth) else {
                outcome
                    .row_errors
                    .push(format!("the row of the watcher {process_uuid} names no exact process"));
                continue;
            };
            let program = row.metadata.get("executable_sha256").and_then(Value::as_str).map(str::to_owned);
            match look_at_process(pid, birth, program).await {
                ProcessLook::Gone => {}
                ProcessLook::Running => {
                    outcome.running += 1;
                    continue;
                }
                ProcessLook::Unknown => {
                    outcome.unknown += 1;
                    continue;
                }
            }
            let written = match stop_without_exit_code(row, "observed_ended") {
                Ok((_, stop)) => self.write_batch(vec![LedgerEvent::Stop(stop)]).await,
                Err(error) => Err(error),
            };
            match written {
                Ok(()) => outcome.stopped += 1,
                // The row was changed since the read; it is not ours to change.
                Err(ProcessLedgerError::StopIdentityConflict { .. }) => tracing::warn!(
                    target: "handshake::process_ledger::reclaim",
                    %process_uuid,
                    "the row of a crash watcher changed before its STOP; it is left as it is"
                ),
                // A closed store refuses every later write as well.
                Err(error) if !self.storage.is_accepting_operations() => return Err(error),
                Err(error) => outcome
                    .row_errors
                    .push(format!("the STOP of the watcher {process_uuid} failed: {error}")),
            }
        }
        Ok(outcome)
    }

    /// What the process rows say about the lane `lane_id` of `scope`, for the clean-up after a crash. The inner `Err`
    /// holds the word for the log.
    ///
    /// It reads as the program and not as a login, so its caller must check first who may know the answer, and of the
    /// other rows it tells only whether one is open. It writes nothing. Its reads do not share one snapshot, so a
    /// caller that acts on the answer compares it again in the transaction that writes.
    #[allow(dead_code)] // MT-172 part A2a: the clean-up after a crash, which calls this, comes with part A2b.
    pub(crate) async fn lane_process_state(
        &self,
        scope: &ReclaimResourceScope,
        lane_id: &str,
    ) -> Result<Result<LaneProcessState, &'static str>, ProcessLedgerError> {
        refuse_signed_in_reader("the supervision read of a lane")?;
        validate_inspection_scope(scope)?;
        let bindings = LaneRecordBindings {
            lane_id: lane_id.to_owned(),
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        };
        let lanes = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<LaneRecordRow, _>(LANE_RECORD_FOR_SUPERVISION, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        let lane = match lanes.as_slice() {
            [] => return Ok(Err("lane_missing")),
            [lane] => lane,
            _ => return Ok(Err("row_damaged")),
        };
        let (process_uuid, instance) = match lane_process_reference(&lane.record_json) {
            Ok(reference) => reference,
            Err(word) => return Ok(Err(word)),
        };
        let bindings = InspectionProcessBindings::new(
            scope,
            process_uuid,
            RecordId::new(PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string()),
        );
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<InspectionLifecycleRow, _>(INSPECT_EXACT_PROCESS_ROWS, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        let row = match rows.as_slice() {
            [] => return Ok(Err("process_row_missing")),
            [row] => row,
            _ => return Ok(Err("row_damaged")),
        };
        let Ok(owner) = inspection_runtime_owner(row) else {
            return Ok(Err("row_damaged"));
        };
        let sibling_open = match &owner {
            Some(owner) => self.sibling_is_open(owner, process_uuid, instance).await?,
            // Without an owner nobody can ask for the other rows of the same program.
            None => true,
        };
        Ok(Ok(LaneProcessState {
            process_uuid,
            started_at: row.started_at,
            stopped_at: row.stopped_at,
            stop_reason: row.stop_reason.clone(),
            exit_code: row.exit_code,
            owner,
            sibling_open,
        }))
    }

    /// Whether another process of the same session, started by the same program, has no proven end. A crash watcher
    /// does not count: it does no work for a lane, and it outlives the program on purpose.
    async fn sibling_is_open(
        &self,
        owner: &ProcessRuntimeOwner,
        process_uuid: Uuid,
        instance: String,
    ) -> Result<bool, ProcessLedgerError> {
        let bindings = SiblingBindings {
            runtime_instance_id: owner.runtime_instance_id,
            host_scope_id: owner.host_scope_id.clone(),
            process_uuid,
            instance,
            watcher_adapters: CRASH_WATCHER_ADAPTERS.map(str::to_owned).to_vec(),
        };
        let siblings = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<SiblingStopRow, _>(SIBLING_STOPS, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        Ok(siblings.iter().any(|row| {
            stop_proves_process_end(row.started_at, row.stopped_at, row.exit_code, row.stop_reason.as_deref()).is_err()
        }))
    }

    pub async fn inspect_ownership_by_process_uuid(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
    ) -> Result<Option<ProcessOwnershipInspection>, ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let canonical_record = RecordId::new(PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string());
        let canonical = self
            .storage
            .with_data_operation(|database| {
                let bindings =
                    InspectionProcessBindings::new(resource_scope, process_uuid, canonical_record);
                Box::pin(async move {
                    database
                        .query_first::<InspectionLifecycleRow, _>(
                            INSPECT_CANONICAL_PROCESS_RECORD,
                            bindings,
                        )
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        let exact_rows = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionProcessBindings::new(
                    resource_scope,
                    process_uuid,
                    RecordId::new(PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string()),
                );
                Box::pin(async move {
                    database
                        .query_values::<InspectionLifecycleRow, _>(
                            INSPECT_EXACT_PROCESS_ROWS,
                            bindings,
                        )
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;

        if exact_rows.len() > 1 {
            return Err(inspection_error("duplicate canonical process identity"));
        }
        let Some(canonical) = canonical else {
            return if exact_rows.is_empty() {
                Ok(None)
            } else {
                Err(inspection_error("noncanonical process record identity"))
            };
        };
        if canonical.process_uuid != process_uuid {
            return Err(inspection_error("canonical process identity mismatch"));
        }
        let stored_scope = inspection_scope(&canonical)?;
        if canonical.exact_scope_match != (&stored_scope == resource_scope) {
            return Err(inspection_error("scope predicate verification mismatch"));
        }
        if &stored_scope != resource_scope {
            return if exact_rows.is_empty() {
                Ok(None)
            } else {
                Err(inspection_error("duplicate cross-scope process identity"))
            };
        }
        if exact_rows.len() != 1 || exact_rows[0].id != canonical.id {
            return Err(inspection_error("duplicate canonical process identity"));
        }
        self.verify_and_project_inspection(resource_scope, canonical)
            .await
            .map(Some)
    }

    pub async fn inspect_latest_ownership_by_artifact(
        &self,
        resource_scope: &ReclaimResourceScope,
        model_artifact_sha256: &str,
    ) -> Result<Option<ProcessOwnershipInspection>, ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let model_artifact_sha256 = model_artifact_sha256.trim();
        if model_artifact_sha256.is_empty() {
            return Err(ProcessLedgerError::InvalidConfig(
                "ProcessLedger inspection artifact hash is missing".to_owned(),
            ));
        }
        let rows = self
            .storage
            .with_data_operation(|database| {
                let bindings =
                    InspectionArtifactBindings::new(resource_scope, model_artifact_sha256);
                Box::pin(async move {
                    database
                        .query_values::<InspectionLifecycleRow, _>(
                            INSPECT_EXACT_ARTIFACT_ROWS,
                            bindings,
                        )
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if rows.is_empty() {
            return Ok(None);
        }

        let mut identities = HashSet::with_capacity(rows.len());
        for row in &rows {
            if !row.exact_scope_match || inspection_scope(row)? != *resource_scope {
                return Err(inspection_error("artifact ownership escaped exact scope"));
            }
            if !identities.insert(row.process_uuid) {
                return Err(inspection_error("duplicate artifact process identity"));
            }
            if row.id != RecordId::new(PROCESS_LEDGER_TABLE_NAME, row.process_uuid.to_string()) {
                return Err(inspection_error("noncanonical artifact process identity"));
            }
        }
        if rows
            .get(1)
            .is_some_and(|next| next.started_at == rows[0].started_at)
        {
            return Err(inspection_error("ambiguous latest artifact ownership"));
        }
        self.verify_and_project_inspection(resource_scope, rows.into_iter().next().unwrap())
            .await
            .map(Some)
    }

    async fn verify_and_project_inspection(
        &self,
        resource_scope: &ReclaimResourceScope,
        row: InspectionLifecycleRow,
    ) -> Result<ProcessOwnershipInspection, ProcessLedgerError> {
        let event_record = row
            .event_ledger_event_id
            .clone()
            .ok_or_else(|| inspection_error("missing canonical EventLedger receipt"))?;
        let expected_kind = if row.stopped_at.is_some() {
            LedgerEventKind::Stop
        } else {
            LedgerEventKind::Start
        };
        let expected_event_id = format!(
            "process-lifecycle-{}-{}",
            row.process_uuid,
            expected_kind.as_str().to_ascii_lowercase()
        );
        let expected_record = RecordId::new("kernel_event_ledger", expected_event_id.clone());
        if event_record != expected_record {
            return Err(inspection_error("canonical EventLedger linkage mismatch"));
        }
        let receipt = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionReceiptBindings::new(resource_scope, event_record.clone());
                Box::pin(async move {
                    database
                        .query_first::<InspectionEventRow, _>(INSPECT_EXACT_RECEIPT, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?
            .ok_or_else(|| inspection_error("missing or foreign canonical EventLedger receipt"))?;
        verify_inspection_receipt(&row, &receipt, expected_kind, &expected_event_id)?;
        inspection_from_row(row, event_record)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_set_inspection_event_link(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        event_ledger_event_id: Option<RecordId>,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let affected = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionLinkTamperBindings::new(
                    resource_scope,
                    process_uuid,
                    event_ledger_event_id,
                );
                Box::pin(async move {
                    database
                        .execute_returning(TEST_SET_INSPECTION_EVENT_LINK, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error(
                "test event-link tamper escaped exact scope",
            ));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_clear_inspection_scope_field(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        field: &str,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let statement = match field {
            "owner_account_id" => TEST_CLEAR_OWNER_ACCOUNT_ID,
            "actor_principal_id" => TEST_CLEAR_ACTOR_PRINCIPAL_ID,
            "authenticated_session_id" => TEST_CLEAR_AUTHENTICATED_SESSION_ID,
            "access_space_id" => TEST_CLEAR_ACCESS_SPACE_ID,
            "workspace_id" => TEST_CLEAR_WORKSPACE_ID,
            _ => {
                return Err(ProcessLedgerError::InvalidConfig(
                    "unsupported ProcessLedger inspection scope field".to_owned(),
                ))
            }
        };
        let affected = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionScopeTamperBindings::new(resource_scope, process_uuid);
                Box::pin(async move { database.execute_returning(statement, bindings).await })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error("test scope tamper escaped exact scope"));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_set_inspection_identity_field(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        field: &str,
        value: Option<&str>,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let statement = match field {
            "engine_kind" => TEST_SET_INSPECTION_ENGINE_KIND,
            "owner_role" => TEST_SET_INSPECTION_OWNER_ROLE,
            "owner_wp" => TEST_SET_INSPECTION_OWNER_WP,
            "sandbox_adapter_id" => TEST_SET_INSPECTION_SANDBOX_ADAPTER_ID,
            _ => {
                return Err(ProcessLedgerError::InvalidConfig(
                    "unsupported ProcessLedger inspection identity field".to_owned(),
                ))
            }
        };
        let affected = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionIdentityTamperBindings::new(
                    resource_scope,
                    process_uuid,
                    value.map(str::to_owned),
                );
                Box::pin(async move { database.execute_returning(statement, bindings).await })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error("test identity tamper escaped exact scope"));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_replace_inspection_runtime_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        runtime_owner: &ProcessRuntimeOwner,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let affected = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionRuntimeOwnerTamperBindings::new(
                    resource_scope,
                    process_uuid,
                    runtime_owner,
                );
                Box::pin(async move {
                    database
                        .execute_returning(TEST_REPLACE_INSPECTION_RUNTIME_OWNER, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error(
                "test runtime-owner tamper escaped exact scope",
            ));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_clear_inspection_runtime_owner_host_scope(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let affected = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionScopeTamperBindings::new(resource_scope, process_uuid);
                Box::pin(async move {
                    database
                        .execute_returning(TEST_CLEAR_INSPECTION_RUNTIME_OWNER_HOST_SCOPE, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error(
                "test partial runtime-owner tamper escaped exact scope",
            ));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_delete_inspection_lifecycle_projection(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let affected = self
            .storage
            .with_data_operation(|database| {
                let bindings = InspectionScopeTamperBindings::new(resource_scope, process_uuid);
                Box::pin(async move {
                    database
                        .execute_returning(TEST_DELETE_INSPECTION_LIFECYCLE, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error(
                "test lifecycle deletion escaped exact scope",
            ));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_delete_inspection_receipt(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        kind: LedgerEventKind,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let bindings = InspectionReceiptDeleteBindings::new(
            resource_scope,
            RecordId::new(
                "kernel_event_ledger",
                format!(
                    "process-lifecycle-{process_uuid}-{}",
                    kind.as_str().to_ascii_lowercase()
                ),
            ),
        );
        let affected = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .execute_returning(TEST_DELETE_INSPECTION_RECEIPT, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error(
                "test receipt deletion escaped exact scope",
            ));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_move_inspection_receipt_to_scope(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        kind: LedgerEventKind,
        foreign_scope: &ReclaimResourceScope,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        validate_inspection_scope(foreign_scope)?;
        let bindings = InspectionReceiptScopeTamperBindings::new(
            resource_scope,
            foreign_scope,
            RecordId::new(
                "kernel_event_ledger",
                format!(
                    "process-lifecycle-{process_uuid}-{}",
                    kind.as_str().to_ascii_lowercase()
                ),
            ),
        );
        let affected = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .execute_returning(TEST_MOVE_INSPECTION_RECEIPT_SCOPE, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if affected != 1 {
            return Err(inspection_error(
                "test receipt scope tamper escaped exact scope",
            ));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_duplicate_inspection_identity(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
    ) -> Result<(), ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        let bindings = InspectionDuplicateBindings::new(resource_scope, process_uuid);
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<surrealdb::types::Value, _>(
                            TEST_DUPLICATE_INSPECTION_IDENTITY,
                            bindings,
                            2,
                        )
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if rows.len() != 1 {
            return Err(inspection_error(
                "test duplicate identity setup escaped exact scope",
            ));
        }
        Ok(())
    }

    async fn claim_rows(
        &self,
        statement: &'static str,
        bindings: ClaimBindings,
    ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError> {
        // A concurrent claimant that commits a write to the same row first makes this
        // claim's transaction fail with a retryable conflict, and none of it commits.
        // The retry re-runs the same claim on fresh state: rows the other claimant now
        // holds no longer match, so no row is returned to two claimants. Same bounded
        // shared retry as the unscoped claim in process_ledger/reclaim.rs.
        let storage = &self.storage;
        let rows = retry_transaction_conflicts(
            storage,
            format!("scoped-reclaim-claim:{}", bindings.session_id),
            || {
                let attempt_bindings = bindings.clone();
                async move {
                    storage
                        .with_data_operation(move |database| {
                            Box::pin(async move {
                                database
                                    .query_values::<ReclaimRow, _>(statement, attempt_bindings)
                                    .await
                            })
                        })
                        .await
                }
            },
        )
        .await
        .map_err(surreal_store_error)?;
        rows.into_iter()
            .map(ScopedReclaimableProcess::try_from)
            .collect()
    }

    fn claim_bindings(
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        process_uuid: Uuid,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        mut authorized_process_uuids: Vec<Uuid>,
    ) -> ClaimBindings {
        authorized_process_uuids.sort_unstable();
        let now_unix_ms = Utc::now().timestamp_millis();
        ClaimBindings {
            owner_account_id: resource_scope.account_uuid.to_string(),
            actor_principal_id: resource_scope.actor_uuid.to_string(),
            authenticated_session_id: resource_scope.session_uuid.to_string(),
            access_space_id: resource_scope.access_space_uuid.to_string(),
            workspace_id: resource_scope.workspace_id.clone(),
            session_id: session_id.to_owned(),
            process_uuid,
            owner_runtime_instance_id,
            owner_host_scope_id: owner_host_scope_id.to_owned(),
            excluded_owner_runtime_instance_id,
            authorized_process_uuids,
            claimant_uuid: Uuid::now_v7(),
            kill_operation_uuid: Uuid::now_v7(),
            now_unix_ms,
            lease_expires_at_unix_ms: now_unix_ms + 30_000,
        }
    }

    fn fence_bindings(
        process: &ScopedReclaimableProcess,
        claim: &ReclaimClaim,
        metadata: Value,
        resolution_status: &str,
    ) -> Result<ClaimFenceBindings, ProcessLedgerError> {
        if process.reclaim_claim != *claim || process.resource_scope != claim.resource_scope {
            return Err(ProcessLedgerError::Store(
                "reclaim fence does not match original returned claim".to_owned(),
            ));
        }
        if let Some(owner) = process.runtime_owner.as_ref() {
            validate_runtime_owner_for_write(owner)?;
        }
        let owner = process.runtime_owner.as_ref();
        let generation = i64::try_from(claim.generation).map_err(|_| {
            ProcessLedgerError::Store("reclaim claim generation exceeds Surreal int".to_owned())
        })?;
        let now_unix_ms = Utc::now().timestamp_millis();
        Ok(ClaimFenceBindings {
            owner_account_id: claim.resource_scope.account_uuid.to_string(),
            actor_principal_id: claim.resource_scope.actor_uuid.to_string(),
            authenticated_session_id: claim.resource_scope.session_uuid.to_string(),
            access_space_id: claim.resource_scope.access_space_uuid.to_string(),
            workspace_id: claim.resource_scope.workspace_id.clone(),
            process_uuid: process.process_uuid,
            parent_session_id: process.parent_session_id.clone(),
            sandbox_adapter_id: process.sandbox_adapter_id.clone(),
            sandbox_internal_id: process.sandbox_internal_id.clone(),
            owner_runtime_instance_id: owner.map(|v| v.runtime_instance_id),
            owner_host_scope_id: owner.map(|v| v.host_scope_id.clone()),
            owner_lease_schema_id: owner.map(|v| v.lease_schema_id.clone()),
            owner_lease_protocol: owner.map(|v| v.lease_protocol.clone()),
            owner_lease_address: owner.map(|v| v.lease_address.clone()),
            owner_lease_port: owner.map(|v| i64::from(v.lease_port)),
            claimant_uuid: claim.claimant_uuid,
            kill_operation_uuid: claim.kill_operation_uuid,
            generation,
            now_unix_ms,
            lease_expires_at_unix_ms: now_unix_ms + 30_000,
            metadata,
            claim_metadata: serde_json::to_value(claim)
                .map_err(|e| ProcessLedgerError::Store(e.to_string()))?,
            resolution_status: resolution_status.to_owned(),
            authorized_process_uuids: Vec::new(),
            excluded_owner_runtime_instance_id: None,
        })
    }

    async fn fenced_update(
        &self,
        statement: &'static str,
        bindings: ClaimFenceBindings,
        failure: String,
    ) -> Result<ReclaimRow, ProcessLedgerError> {
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<ReclaimRow, _>(statement, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if rows.len() != 1 {
            return Err(ProcessLedgerError::Store(failure));
        }
        Ok(rows.into_iter().next().expect("one row checked"))
    }

    #[allow(clippy::too_many_arguments)]
    async fn claimed_recovery_row(
        &self,
        statement: &'static str,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Option<Uuid>,
        stale_owner: Option<(Uuid, &str)>,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
        validate_inspection_scope(resource_scope)?;
        if session_id.trim().is_empty()
            || process_uuid.is_nil()
            || kill_operation_uuid.is_nil()
            || excluded_owner_runtime_instance_id.is_some() == stale_owner.is_some()
            || !authorized_process_uuids.contains(&process_uuid)
        {
            return Err(ProcessLedgerError::InvalidConfig("recovery acquisition requires original exact scope/session/owner and complete authorized set".to_owned()));
        }
        if excluded_owner_runtime_instance_id.is_some_and(|id| id.is_nil())
            || stale_owner.is_some_and(|(id, host)| {
                id.is_nil() || host.trim().is_empty() || host.trim() != host
            })
        {
            return Err(ProcessLedgerError::InvalidConfig(
                "recovery owner context is malformed".to_owned(),
            ));
        }
        let mut authorized_process_uuids = authorized_process_uuids.to_vec();
        authorized_process_uuids.sort_unstable();
        let bindings = RecoveryClaimBindings {
            owner_account_id: resource_scope.account_uuid.to_string(),
            actor_principal_id: resource_scope.actor_uuid.to_string(),
            authenticated_session_id: resource_scope.session_uuid.to_string(),
            access_space_id: resource_scope.access_space_uuid.to_string(),
            workspace_id: resource_scope.workspace_id.clone(),
            session_id: session_id.to_owned(),
            excluded_owner_runtime_instance_id,
            owner_runtime_instance_id: stale_owner.map(|v| v.0),
            owner_host_scope_id: stale_owner.map(|v| v.1.to_owned()),
            authorized_process_uuids,
            process_uuid,
            kill_operation_uuid,
        };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<ReclaimRow, _>(statement, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        if rows.len() > 1 {
            return Err(ProcessLedgerError::Store(
                "ambiguous canonical recovery process".to_owned(),
            ));
        }
        rows.into_iter()
            .next()
            .map(ScopedReclaimableProcess::try_from)
            .transpose()
    }

    async fn recovery_rows(
        &self,
        statement: &'static str,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        mut authorized_process_uuids: Vec<Uuid>,
        limit: usize,
    ) -> Result<Vec<ReclaimKillOperationCandidate>, ProcessLedgerError> {
        if limit == 0 || limit > 64 {
            return Err(ProcessLedgerError::InvalidConfig(
                "in-progress reclaim recovery limit must be 1..=64".to_owned(),
            ));
        }
        authorized_process_uuids.sort_unstable();
        let bindings = RecoveryBindings {
            owner_account_id: resource_scope.account_uuid.to_string(),
            actor_principal_id: resource_scope.actor_uuid.to_string(),
            authenticated_session_id: resource_scope.session_uuid.to_string(),
            access_space_id: resource_scope.access_space_uuid.to_string(),
            workspace_id: resource_scope.workspace_id.clone(),
            session_id: session_id.to_owned(),
            excluded_owner_runtime_instance_id,
            owner_runtime_instance_id,
            owner_host_scope_id: owner_host_scope_id.to_owned(),
            authorized_process_uuids,
            limit: i64::try_from(limit).expect("recovery limit is at most 64"),
        };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<RecoveryRow, _>(statement, bindings)
                        .await
                })
            })
            .await
            .map_err(surreal_store_error)?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let row_scope = ReclaimResourceScope::try_from_stored(
                    &row.owner_account_id,
                    &row.actor_principal_id,
                    &row.authenticated_session_id,
                    &row.workspace_id,
                    &row.access_space_id,
                );
                if !matches!(row_scope, Ok(ref scope) if scope == resource_scope) {
                    return ReclaimKillOperationCandidate::Malformed {
                        process_identity: row.process_uuid.to_string(),
                        kill_operation_identity: row
                            .reclaim_kill_operation_uuid
                            .map(|value| value.to_string()),
                        error: "in-progress Surreal reclaim row escaped its exact ResourceScope"
                            .to_owned(),
                    };
                }
                match row.reclaim_kill_operation_uuid {
                    Some(kill_operation_uuid) => ReclaimKillOperationCandidate::Operation {
                        operation: ReclaimKillOperation {
                            resource_scope: resource_scope.clone(),
                            process_uuid: row.process_uuid,
                            kill_operation_uuid,
                        },
                    },
                    None => ReclaimKillOperationCandidate::Malformed {
                        process_identity: row.process_uuid.to_string(),
                        kill_operation_identity: None,
                        error: format!(
                            "in-progress process {} is missing kill_operation_uuid",
                            row.process_uuid
                        ),
                    },
                }
            })
            .collect())
    }
}

pub(crate) async fn bootstrap_process_ledger_schema(
    storage: &SurrealStorage,
) -> Result<(), SurrealStorageError> {
    storage
        .with_admin_operation(|database| {
            Box::pin(async move { database.query(SCHEMA).await.map(|_| ()) })
        })
        .await
}

fn surreal_store_error(error: SurrealStorageError) -> ProcessLedgerError {
    ProcessLedgerError::Store(error.to_string())
}

fn exact_resource_scope_from_parts(
    values: [Option<&str>; 5],
) -> Result<Option<ExactResourceScope>, ProcessLedgerError> {
    if values.iter().all(Option::is_none) {
        return Ok(None);
    }
    if values.iter().any(Option::is_none) {
        return Err(ProcessLedgerError::Store(
            "partial ResourceScope attribution in Surreal stale-session row".to_owned(),
        ));
    }
    let values = values.map(Option::unwrap);
    if values.iter().any(|value| value.trim().is_empty()) {
        return Err(ProcessLedgerError::Store(
            "empty ResourceScope attribution in Surreal stale-session row".to_owned(),
        ));
    }
    for value in values.iter().take(4) {
        Uuid::parse_str(value).map_err(|_| {
            ProcessLedgerError::Store(
                "invalid ResourceScope UUID in Surreal stale-session row".to_owned(),
            )
        })?;
    }
    Ok(Some(ExactResourceScope {
        owner_account_id: values[0].to_owned(),
        actor_principal_id: values[1].to_owned(),
        authenticated_session_id: values[2].to_owned(),
        access_space_id: values[3].to_owned(),
        workspace_id: values[4].to_owned(),
    }))
}

fn stale_lifecycle_scope(
    row: &StaleLifecycleRow,
) -> Result<Option<ExactResourceScope>, ProcessLedgerError> {
    exact_resource_scope_from_parts([
        row.owner_account_id.as_deref(),
        row.actor_principal_id.as_deref(),
        row.authenticated_session_id.as_deref(),
        row.access_space_id.as_deref(),
        row.workspace_id.as_deref(),
    ])
}

fn restart_lifecycle_scope(
    row: &RestartLifecycleRow,
) -> Result<Option<ExactResourceScope>, ProcessLedgerError> {
    exact_resource_scope_from_parts([
        row.owner_account_id.as_deref(),
        row.actor_principal_id.as_deref(),
        row.authenticated_session_id.as_deref(),
        row.access_space_id.as_deref(),
        row.workspace_id.as_deref(),
    ])
}

/// Reasons of a STOP without an exit code that still prove the end of the process. `kill:term` and `kill:int` are
/// missing on purpose: they only say that the process was asked to end. The two reasons of GenieX are written after the
/// child was reaped, and after the session, which has no process of its own, was unloaded. `observed_ended` is written
/// only by `stop_ended_watchers`, after the look at the exact process said that it is gone.
const STOP_REASONS_OF_A_PROVEN_END: [&str; 10] = [
    "in_process_runtime_ended",
    "status:ended",
    "status:killed:kill",
    "status:killed:term",
    "status:killed:int",
    "kill:kill",
    "pidless-session-start-durability-timeout-aborted",
    "genie_x_child_reaped",
    "genie-x-session-closed",
    "observed_ended",
];

/// The CLI bridge writes a STOP only after its whole process tree ended.
const STOP_REASON_PREFIX_OF_A_PROVEN_END: &str = "official_cli_bridge_";

/// Reasons that a claim of the reclaim pass or a dropped holder leaves behind. They say nothing about the process.
const STOP_REASONS_WITHOUT_AN_END: [&str; 2] =
    ["kill_succeeded_pending_stop", "reserved-lifecycle-holder-dropped"];

/// Whether the stored STOP of a process row proves that the process ended. `Err` holds the word for the log. The reason
/// decides and not `reclaim_state`, because a STOP written by the holder of a claim leaves that field set.
///
/// An exit code counts as a proof although it is not always the real one: every writer that gives a code writes after
/// a proven end. The reclaim pass writes `reclaim` with an invented -1, but only after a confirmed kill. The swarm
/// coordinator stores codes that it did not measure, that of its caller or -1 for an orphan, but only after the
/// teardown succeeded. `every_place_that_ends_a_process_row_is_known` lists the writers.
#[allow(dead_code)] // MT-172 part A0: the clean-up after a crash, which calls this, comes with part A2.
pub(crate) fn stop_proves_process_end(
    started_at: DateTime<Utc>,
    stopped_at: Option<DateTime<Utc>>,
    exit_code: Option<i64>,
    stop_reason: Option<&str>,
) -> Result<(), &'static str> {
    let Some(stopped_at) = stopped_at else {
        return Err("no_stop");
    };
    let reason = stop_reason.unwrap_or_default();
    if reason.starts_with("reclaim_") || STOP_REASONS_WITHOUT_AN_END.contains(&reason) {
        return Err("no_stop");
    }
    if stopped_at < started_at {
        return Err("stop_before_start");
    }
    if reason.trim().is_empty()
        || (exit_code.is_none()
            && !STOP_REASONS_OF_A_PROVEN_END.contains(&reason)
            && !reason.starts_with(STOP_REASON_PREFIX_OF_A_PROVEN_END))
    {
        return Err("stop_reason_unknown");
    }
    Ok(())
}

/// The adapter names of the crash watcher. Rows of an earlier version may have the second.
const CRASH_WATCHER_ADAPTERS: [&str; 2] =
    [crate::sandbox::palmistry_watcher::PALMISTRY_WATCHER_ADAPTER_ID, "palmistry-watcher"];

/// How many runtime owners [`SurrealModelLaneStaleSessionSource::other_owners_of_this_host`] returns at most.
const OWNERS_PER_PASS: usize = 64;

/// The stored process of a lane. See [`SurrealProcessLedgerStore::lane_process_state`].
#[allow(dead_code)] // MT-172 part A2a: the clean-up after a crash, which reads this, comes with part A2b.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneProcessState {
    /// The process that the lane names now. After a restart this is the newer one.
    pub(crate) process_uuid: Uuid,
    pub(crate) started_at: DateTime<Utc>,
    pub(crate) stopped_at: Option<DateTime<Utc>>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) exit_code: Option<i64>,
    pub(crate) owner: Option<ProcessRuntimeOwner>,
    /// Also `true` when the row has no owner, because then nobody can ask.
    pub(crate) sibling_open: bool,
}

/// One page of runtime owners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeOwnerPage {
    pub(crate) owners: Vec<ProcessRuntimeOwner>,
    /// Where the next page starts. `None` after the last one.
    pub(crate) next: Option<Uuid>,
}

/// These reads need the rights of the program. A login would get no rows and no error, and an empty answer would look
/// like "nothing is open".
fn refuse_signed_in_reader(what: &str) -> Result<(), ProcessLedgerError> {
    if super::current_record_user_scope().is_some() {
        return Err(ProcessLedgerError::InvalidConfig(format!("{what} must not run inside a login")));
    }
    Ok(())
}

/// The process and the session instance that a stored lane names.
fn lane_process_reference(record_json: &str) -> Result<(Uuid, String), &'static str> {
    let record: Value = serde_json::from_str(record_json).map_err(|_| "row_damaged")?;
    let process = match record.get("process_ownership_ref") {
        None | Some(Value::Null) => return Err("no_process"),
        Some(process) => process
            .as_str()
            .and_then(|process| process.strip_prefix("process-ledger://"))
            .and_then(|process| Uuid::parse_str(process).ok())
            .ok_or("row_damaged")?,
    };
    let instance = record
        .get("model_session_id")
        .and_then(Value::as_str)
        .and_then(|session| session.strip_prefix("swarm-session:"))
        .filter(|instance| !instance.is_empty())
        .ok_or("row_damaged")?;
    Ok((process, instance.to_owned()))
}

/// The STOP, at this moment, of a row that ended without the backend: nothing is killed, no exit
/// code is known, and the identity and metadata stay those of the START.
fn stop_without_exit_code(
    row: LifecycleRow,
    stop_reason: &str,
) -> Result<(ProcessRuntimeOwner, ProcessStop), ProcessLedgerError> {
    let missing =
        |field: &str| ProcessLedgerError::Store(format!("process row has no valid {field}"));
    let owner = ProcessRuntimeOwner {
        runtime_instance_id: row
            .owner_runtime_instance_id
            .ok_or_else(|| missing("owner_runtime_instance_id"))?,
        host_scope_id: row
            .owner_host_scope_id
            .ok_or_else(|| missing("owner_host_scope_id"))?,
        lease_schema_id: row
            .owner_lease_schema_id
            .ok_or_else(|| missing("owner_lease_schema_id"))?,
        lease_protocol: row
            .owner_lease_protocol
            .ok_or_else(|| missing("owner_lease_protocol"))?,
        lease_address: row
            .owner_lease_address
            .ok_or_else(|| missing("owner_lease_address"))?,
        lease_port: row
            .owner_lease_port
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .ok_or_else(|| missing("owner_lease_port"))?,
    };
    let stop = ProcessStop {
        process_uuid: row.process_uuid,
        os_pid: row
            .os_pid
            .map(|pid| u32::try_from(pid).map_err(|_| missing("os_pid")))
            .transpose()?,
        parent_session_id: row.parent_session_id,
        parent_process_id: row.parent_process_id,
        sandbox_adapter_id: row.sandbox_adapter_id,
        sandbox_internal_id: row.sandbox_internal_id,
        engine_kind: ProcessEngineKind::try_from(row.engine_kind.as_str())
            .map_err(|_| missing("engine_kind"))?,
        started_at: row.started_at,
        stopped_at: Utc::now(),
        exit_code: None,
        stop_reason: Some(stop_reason.to_owned()),
        model_artifact_sha256: row.model_artifact_sha256,
        work_profile_id: row.work_profile_id,
        owner_role: row.owner_role,
        owner_wp: row.owner_wp,
        role_id: row.role_id,
        wp_id: row.wp_id,
        mt_id: row.mt_id,
        runtime_owner: Some(owner.clone()),
        sandbox_capabilities_snapshot: row.sandbox_capabilities_snapshot,
        metadata_jsonb: row.metadata,
        reclaim_claimed_at: None,
        reclaim_expected_reason: None,
        reclaim_expected_killed_reason: None,
    };
    Ok((owner, stop))
}

fn runtime_owner_from_restart_row(
    row: &RestartLifecycleRow,
) -> Result<Option<ProcessRuntimeOwner>, ProcessLedgerError> {
    match (
        row.owner_runtime_instance_id,
        row.owner_host_scope_id.as_ref(),
        row.owner_lease_schema_id.as_ref(),
        row.owner_lease_protocol.as_ref(),
        row.owner_lease_address.as_ref(),
        row.owner_lease_port,
    ) {
        (None, None, None, None, None, None) => Ok(None),
        (
            Some(runtime_instance_id),
            Some(host_scope_id),
            Some(lease_schema_id),
            Some(lease_protocol),
            Some(lease_address),
            Some(lease_port),
        ) => {
            let lease_port = u16::try_from(lease_port).map_err(|_| {
                ProcessLedgerError::Store(
                    "owner_lease_port in Surreal restart row is outside 1..=65535".to_owned(),
                )
            })?;
            if lease_port == 0 {
                return Err(ProcessLedgerError::Store(
                    "owner_lease_port in Surreal restart row must not be zero".to_owned(),
                ));
            }
            Ok(Some(ProcessRuntimeOwner {
                runtime_instance_id,
                host_scope_id: host_scope_id.clone(),
                lease_schema_id: lease_schema_id.clone(),
                lease_protocol: lease_protocol.clone(),
                lease_address: lease_address.clone(),
                lease_port,
            }))
        }
        _ => Err(ProcessLedgerError::Store(
            "partial typed runtime-owner identity in Surreal restart row".to_owned(),
        )),
    }
}

fn model_lane_authority_scope(
    row: &ModelLaneAuthorityRow,
) -> Result<ExactResourceScope, ProcessLedgerError> {
    exact_resource_scope_from_parts([
        Some(row.owner_account_id.as_str()),
        Some(row.actor_principal_id.as_str()),
        Some(row.authenticated_session_id.as_str()),
        Some(row.access_space_id.as_str()),
        Some(row.workspace_id.as_str()),
    ])?
    .ok_or_else(|| {
        ProcessLedgerError::Store("model-lane authority row has no exact ResourceScope".to_owned())
    })
}

fn reclaim_resource_scope(
    scope: &ExactResourceScope,
) -> Result<ReclaimResourceScope, ProcessLedgerError> {
    ReclaimResourceScope::try_from_stored(
        &scope.owner_account_id,
        &scope.actor_principal_id,
        &scope.authenticated_session_id,
        &scope.workspace_id,
        &scope.access_space_id,
    )
}

fn parse_optional_model_lane_time(
    record: &Value,
    field: &str,
) -> Result<Option<DateTime<Utc>>, ProcessLedgerError> {
    record
        .get(field)
        .and_then(Value::as_str)
        .map(|value| {
            DateTime::parse_from_rfc3339(value)
                .map(|time| time.with_timezone(&Utc))
                .map_err(|error| {
                    ProcessLedgerError::Store(format!(
                        "model lane {field} is invalid RFC3339: {error}"
                    ))
                })
        })
        .transpose()
}

fn exact_model_lane_reclaimability(
    record: &Value,
    session_id: &str,
    process_uuid: Uuid,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> Result<Option<bool>, ProcessLedgerError> {
    let expected_ownership_ref = format!("process-ledger://{process_uuid}");
    if record.get("coordinator_session_id").and_then(Value::as_str) != Some(session_id)
        || record.get("process_ownership_ref").and_then(Value::as_str)
            != Some(expected_ownership_ref.as_str())
    {
        return Ok(None);
    }
    let status = record.get("status").and_then(Value::as_str).unwrap_or("");
    let terminal = matches!(status, "completed" | "failed" | "cancelled" | "reclaimable");
    let reclaim_due = parse_optional_model_lane_time(record, "reclaim_after_utc")?
        .is_some_and(|deadline| deadline <= now);
    let heartbeat_stale = parse_optional_model_lane_time(record, "heartbeat_at_utc")?
        .is_some_and(|heartbeat| heartbeat < now - ttl);
    Ok(Some(terminal || reclaim_due || heartbeat_stale))
}

#[derive(Debug, Clone, SurrealValue)]
struct LifecycleRow {
    process_uuid: Uuid,
    os_pid: Option<i64>,
    parent_session_id: Option<String>,
    parent_process_id: Option<Uuid>,
    sandbox_adapter_id: Option<String>,
    sandbox_internal_id: Option<String>,
    engine_kind: String,
    started_at: DateTime<Utc>,
    stopped_at: Option<DateTime<Utc>>,
    exit_code: Option<i64>,
    stop_reason: Option<String>,
    model_artifact_sha256: Option<String>,
    work_profile_id: Option<String>,
    owner_role: String,
    owner_wp: Option<String>,
    role_id: Option<String>,
    wp_id: Option<String>,
    mt_id: Option<String>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    owner_lease_schema_id: Option<String>,
    owner_lease_protocol: Option<String>,
    owner_lease_address: Option<String>,
    owner_lease_port: Option<i64>,
    owner_account_id: Option<String>,
    actor_principal_id: Option<String>,
    authenticated_session_id: Option<String>,
    access_space_id: Option<String>,
    workspace_id: Option<String>,
    sandbox_capabilities_snapshot: Value,
    metadata: Value,
    reclaim_claimant_uuid: Option<Uuid>,
    reclaim_kill_operation_uuid: Option<Uuid>,
    reclaim_generation: Option<i64>,
    reclaim_claimed_at_unix_ms: Option<i64>,
    reclaim_lease_expires_at_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, SurrealValue)]
struct InspectionLifecycleRow {
    id: RecordId,
    exact_scope_match: bool,
    process_uuid: Uuid,
    os_pid: Option<i64>,
    model_artifact_sha256: Option<String>,
    engine_kind: String,
    owner_role: String,
    owner_wp: Option<String>,
    sandbox_adapter_id: Option<String>,
    started_at: DateTime<Utc>,
    stopped_at: Option<DateTime<Utc>>,
    exit_code: Option<i64>,
    stop_reason: Option<String>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    owner_lease_schema_id: Option<String>,
    owner_lease_protocol: Option<String>,
    owner_lease_address: Option<String>,
    owner_lease_port: Option<i64>,
    owner_account_id: Option<String>,
    actor_principal_id: Option<String>,
    authenticated_session_id: Option<String>,
    access_space_id: Option<String>,
    workspace_id: Option<String>,
    event_ledger_event_id: Option<RecordId>,
}

#[derive(Debug, SurrealValue)]
struct InspectionEventRow {
    id: RecordId,
    event_id: String,
    event_version: String,
    aggregate_type: String,
    aggregate_id: String,
    idempotency_key: String,
    event_type: String,
    payload_hash: String,
    source_component: String,
    payload: Value,
    owner_account_id: Option<String>,
    actor_principal_id: Option<String>,
    authenticated_session_id: Option<String>,
    access_space_id: Option<String>,
    workspace_id: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct InspectionProcessBindings {
    record: RecordId,
    process_uuid: Uuid,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

impl InspectionProcessBindings {
    fn new(scope: &ReclaimResourceScope, process_uuid: Uuid, record: RecordId) -> Self {
        Self {
            record,
            process_uuid,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[derive(Debug, SurrealValue)]
struct LaneRecordBindings {
    lane_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct LaneRecordRow {
    record_json: String,
}

#[derive(Debug, SurrealValue)]
struct SiblingBindings {
    runtime_instance_id: Uuid,
    host_scope_id: String,
    process_uuid: Uuid,
    instance: String,
    watcher_adapters: Vec<String>,
}

#[derive(Debug, SurrealValue)]
struct SiblingStopRow {
    started_at: DateTime<Utc>,
    stopped_at: Option<DateTime<Utc>>,
    exit_code: Option<i64>,
    stop_reason: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct OwnerPageBindings {
    before: Uuid,
    own_instance_id: Uuid,
    row_limit: i64,
}

#[derive(Debug, SurrealValue)]
struct SeenDeadRangeBindings {
    oldest: String,
    newest: String,
}

#[derive(Debug, SurrealValue)]
struct SeenDeadBindings {
    owners: Vec<SeenDeadOwner>,
}

#[derive(Debug, SurrealValue)]
struct SeenDeadOwner {
    runtime_instance_id: String,
    host_scope_id: String,
}

#[derive(Debug, SurrealValue)]
struct OwnerDescriptorRow {
    owner_runtime_instance_id: Uuid,
    owner_host_scope_id: Option<String>,
    owner_lease_schema_id: Option<String>,
    owner_lease_protocol: Option<String>,
    owner_lease_address: Option<String>,
    owner_lease_port: Option<i64>,
}

impl OwnerDescriptorRow {
    /// The descriptor, when it is complete and names a loopback lease on the host `host_scope_id`.
    fn lease_on(&self, host_scope_id: &str) -> Option<ProcessRuntimeOwner> {
        let owner = ProcessRuntimeOwner {
            runtime_instance_id: self.owner_runtime_instance_id,
            host_scope_id: self.owner_host_scope_id.clone()?,
            lease_schema_id: self.owner_lease_schema_id.clone()?,
            lease_protocol: self.owner_lease_protocol.clone()?,
            lease_address: self.owner_lease_address.clone()?,
            lease_port: self
                .owner_lease_port
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port != 0)?,
        };
        (owner.host_scope_id == host_scope_id
            && owner.lease_schema_id == EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID
            && owner.lease_protocol == EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL)
            .then_some(owner)
    }
}

#[derive(Debug, SurrealValue)]
struct InspectionArtifactBindings {
    model_artifact_sha256: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

impl InspectionArtifactBindings {
    fn new(scope: &ReclaimResourceScope, model_artifact_sha256: &str) -> Self {
        Self {
            model_artifact_sha256: model_artifact_sha256.to_owned(),
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[derive(Debug, SurrealValue)]
struct InspectionReceiptBindings {
    event_record: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

impl InspectionReceiptBindings {
    fn new(scope: &ReclaimResourceScope, event_record: RecordId) -> Self {
        Self {
            event_record,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, SurrealValue)]
struct InspectionLinkTamperBindings {
    process_uuid: Uuid,
    event_ledger_event_id: Option<RecordId>,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[cfg(any(test, feature = "test-utils"))]
impl InspectionLinkTamperBindings {
    fn new(
        scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        event_ledger_event_id: Option<RecordId>,
    ) -> Self {
        Self {
            process_uuid,
            event_ledger_event_id,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, SurrealValue)]
struct InspectionScopeTamperBindings {
    process_uuid: Uuid,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, SurrealValue)]
struct InspectionIdentityTamperBindings {
    process_uuid: Uuid,
    value: Option<String>,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[cfg(any(test, feature = "test-utils"))]
impl InspectionIdentityTamperBindings {
    fn new(scope: &ReclaimResourceScope, process_uuid: Uuid, value: Option<String>) -> Self {
        Self {
            process_uuid,
            value,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, SurrealValue)]
struct InspectionRuntimeOwnerTamperBindings {
    process_uuid: Uuid,
    replacement_runtime_instance_id: Uuid,
    replacement_host_scope_id: String,
    replacement_lease_schema_id: String,
    replacement_lease_protocol: String,
    replacement_lease_address: String,
    replacement_lease_port: i64,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[cfg(any(test, feature = "test-utils"))]
impl InspectionRuntimeOwnerTamperBindings {
    fn new(
        scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        runtime_owner: &ProcessRuntimeOwner,
    ) -> Self {
        Self {
            process_uuid,
            replacement_runtime_instance_id: runtime_owner.runtime_instance_id,
            replacement_host_scope_id: runtime_owner.host_scope_id.clone(),
            replacement_lease_schema_id: runtime_owner.lease_schema_id.clone(),
            replacement_lease_protocol: runtime_owner.lease_protocol.clone(),
            replacement_lease_address: runtime_owner.lease_address.clone(),
            replacement_lease_port: i64::from(runtime_owner.lease_port),
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl InspectionScopeTamperBindings {
    fn new(scope: &ReclaimResourceScope, process_uuid: Uuid) -> Self {
        Self {
            process_uuid,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, SurrealValue)]
struct InspectionReceiptScopeTamperBindings {
    event_record: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    foreign_owner_account_id: String,
    foreign_actor_principal_id: String,
    foreign_authenticated_session_id: String,
    foreign_access_space_id: String,
    foreign_workspace_id: String,
}

#[cfg(any(test, feature = "test-utils"))]
impl InspectionReceiptScopeTamperBindings {
    fn new(
        scope: &ReclaimResourceScope,
        foreign_scope: &ReclaimResourceScope,
        event_record: RecordId,
    ) -> Self {
        Self {
            event_record,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
            foreign_owner_account_id: foreign_scope.account_uuid.to_string(),
            foreign_actor_principal_id: foreign_scope.actor_uuid.to_string(),
            foreign_authenticated_session_id: foreign_scope.session_uuid.to_string(),
            foreign_access_space_id: foreign_scope.access_space_uuid.to_string(),
            foreign_workspace_id: foreign_scope.workspace_id.clone(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, SurrealValue)]
struct InspectionReceiptDeleteBindings {
    event_record: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[cfg(any(test, feature = "test-utils"))]
impl InspectionReceiptDeleteBindings {
    fn new(scope: &ReclaimResourceScope, event_record: RecordId) -> Self {
        Self {
            event_record,
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, SurrealValue)]
struct InspectionDuplicateBindings {
    source_record: RecordId,
    duplicate_record: RecordId,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[cfg(any(test, feature = "test-utils"))]
impl InspectionDuplicateBindings {
    fn new(scope: &ReclaimResourceScope, process_uuid: Uuid) -> Self {
        Self {
            source_record: RecordId::new(PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string()),
            duplicate_record: RecordId::new(
                PROCESS_LEDGER_TABLE_NAME,
                format!("inspection-duplicate-{process_uuid}"),
            ),
            owner_account_id: scope.account_uuid.to_string(),
            actor_principal_id: scope.actor_uuid.to_string(),
            authenticated_session_id: scope.session_uuid.to_string(),
            access_space_id: scope.access_space_uuid.to_string(),
            workspace_id: scope.workspace_id.clone(),
        }
    }
}

#[derive(Debug, Clone, SurrealValue)]
struct BatchApplyItem {
    record: RecordId,
    incoming: LifecycleRow,
    is_start: bool,
    /// The STOP that ends this START later in the same batch; on that STOP, itself. Only
    /// with it may a START meet a row that has already ended.
    batch_stop: Option<LifecycleRow>,
    event_record: RecordId,
    event_id: String,
    event_type: String,
    idempotency_key: String,
    task_run_id: String,
    session_run_id: String,
    actor_id: String,
    payload_hash: String,
    event_payload: Value,
    identity_conflict_marker: String,
    verification_mismatch_marker: String,
}

#[derive(Debug, SurrealValue)]
struct ExpectedLifecycleRow {
    record: RecordId,
    incoming: LifecycleRow,
    event_record: RecordId,
    verification_mismatch_marker: String,
}

#[derive(Debug, SurrealValue)]
struct BatchApplyBindings {
    items: Vec<BatchApplyItem>,
    expected_final_rows: Vec<ExpectedLifecycleRow>,
}

#[derive(Debug, SurrealValue)]
struct ReclaimRow {
    process_uuid: Uuid,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    os_pid: Option<i64>,
    parent_session_id: Option<String>,
    parent_process_id: Option<Uuid>,
    sandbox_adapter_id: Option<String>,
    sandbox_internal_id: Option<String>,
    engine_kind: String,
    started_at: DateTime<Utc>,
    model_artifact_sha256: Option<String>,
    work_profile_id: Option<String>,
    owner_role: String,
    owner_wp: Option<String>,
    role_id: Option<String>,
    wp_id: Option<String>,
    mt_id: Option<String>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    owner_lease_schema_id: Option<String>,
    owner_lease_protocol: Option<String>,
    owner_lease_address: Option<String>,
    owner_lease_port: Option<i64>,
    sandbox_capabilities_snapshot: Value,
    metadata: Value,
    stop_reason: Option<String>,
    reclaim_claimant_uuid: Option<Uuid>,
    reclaim_kill_operation_uuid: Option<Uuid>,
    reclaim_generation: Option<i64>,
    reclaim_claimed_at_unix_ms: Option<i64>,
    reclaim_lease_expires_at_unix_ms: Option<i64>,
}

#[derive(Clone, Debug, SurrealValue)]
struct ClaimBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    session_id: String,
    process_uuid: Uuid,
    owner_runtime_instance_id: Uuid,
    owner_host_scope_id: String,
    excluded_owner_runtime_instance_id: Uuid,
    authorized_process_uuids: Vec<Uuid>,
    claimant_uuid: Uuid,
    kill_operation_uuid: Uuid,
    now_unix_ms: i64,
    lease_expires_at_unix_ms: i64,
}

#[derive(Debug, SurrealValue)]
struct ClaimFenceBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    process_uuid: Uuid,
    parent_session_id: Option<String>,
    sandbox_adapter_id: Option<String>,
    sandbox_internal_id: Option<String>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    owner_lease_schema_id: Option<String>,
    owner_lease_protocol: Option<String>,
    owner_lease_address: Option<String>,
    owner_lease_port: Option<i64>,
    claimant_uuid: Uuid,
    kill_operation_uuid: Uuid,
    generation: i64,
    now_unix_ms: i64,
    lease_expires_at_unix_ms: i64,
    metadata: Value,
    claim_metadata: Value,
    resolution_status: String,
    authorized_process_uuids: Vec<Uuid>,
    excluded_owner_runtime_instance_id: Option<Uuid>,
}

#[derive(Debug, SurrealValue)]
struct RecoveryBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    session_id: String,
    excluded_owner_runtime_instance_id: Uuid,
    owner_runtime_instance_id: Uuid,
    owner_host_scope_id: String,
    authorized_process_uuids: Vec<Uuid>,
    limit: i64,
}

#[derive(Debug, SurrealValue)]
struct RecoveryClaimBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    session_id: String,
    excluded_owner_runtime_instance_id: Option<Uuid>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    authorized_process_uuids: Vec<Uuid>,
    process_uuid: Uuid,
    kill_operation_uuid: Uuid,
}

#[derive(Debug, SurrealValue)]
struct RecoveryRow {
    process_uuid: Uuid,
    /// Projected only because SurrealDB requires every `ORDER BY` idiom to be
    /// present in the statement's selection; the bounded recovery sweep orders
    /// oldest-first so a crash-left backlog drains deterministically.
    #[allow(dead_code)]
    started_at: DateTime<Utc>,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    reclaim_kill_operation_uuid: Option<Uuid>,
}

#[derive(Debug, SurrealValue)]
struct StaleLifecycleRow {
    process_uuid: Uuid,
    parent_session_id: Option<String>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    owner_account_id: Option<String>,
    actor_principal_id: Option<String>,
    authenticated_session_id: Option<String>,
    access_space_id: Option<String>,
    workspace_id: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct ModelLaneAuthorityRow {
    record_json: String,
    /// Projected only because SurrealDB requires every `ORDER BY` idiom to be
    /// present in the statement's selection; lanes are read newest-first.
    #[allow(dead_code)]
    event_seq: i64,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct RestartLifecycleRow {
    process_uuid: Uuid,
    parent_session_id: Option<String>,
    sandbox_adapter_id: Option<String>,
    owner_runtime_instance_id: Option<Uuid>,
    owner_host_scope_id: Option<String>,
    owner_lease_schema_id: Option<String>,
    owner_lease_protocol: Option<String>,
    owner_lease_address: Option<String>,
    owner_lease_port: Option<i64>,
    owner_account_id: Option<String>,
    actor_principal_id: Option<String>,
    authenticated_session_id: Option<String>,
    access_space_id: Option<String>,
    workspace_id: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct StaleLifecycleBindings {
    complete_scope: bool,
}

#[derive(Debug, SurrealValue)]
struct RestartLifecycleBindings {
    complete_scope: bool,
}

#[derive(Debug, SurrealValue)]
struct OpenAdapterlessBindings {
    runtime_instance_id: Uuid,
    host_scope_id: String,
    lease_schema_id: String,
    lease_protocol: String,
}

#[derive(Debug, SurrealValue)]
struct OpenWatcherBindings {
    host_scope_id: String,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ExactResourceScope {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct ModelLaneAuthorityBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

const INSPECT_CANONICAL_PROCESS_RECORD: &str = r#"
SELECT id, process_uuid, os_pid, model_artifact_sha256, started_at, stopped_at,
    engine_kind, owner_role, owner_wp, sandbox_adapter_id,
    exit_code, stop_reason, owner_runtime_instance_id, owner_host_scope_id,
    owner_lease_schema_id, owner_lease_protocol, owner_lease_address,
    owner_lease_port, owner_account_id, actor_principal_id,
    authenticated_session_id, access_space_id, workspace_id,
    event_ledger_event_id,
    (owner_account_id = $owner_account_id
        AND actor_principal_id = $actor_principal_id
        AND authenticated_session_id = $authenticated_session_id
        AND access_space_id = $access_space_id
        AND workspace_id = $workspace_id) AS exact_scope_match
FROM $record
WHERE process_uuid = $process_uuid;
"#;

const INSPECT_EXACT_PROCESS_ROWS: &str = r#"
SELECT id, process_uuid, os_pid, model_artifact_sha256, started_at, stopped_at,
    engine_kind, owner_role, owner_wp, sandbox_adapter_id,
    exit_code, stop_reason, owner_runtime_instance_id, owner_host_scope_id,
    owner_lease_schema_id, owner_lease_protocol, owner_lease_address,
    owner_lease_port, owner_account_id, actor_principal_id,
    authenticated_session_id, access_space_id, workspace_id,
    event_ledger_event_id, true AS exact_scope_match
FROM kernel_process_lifecycle
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
ORDER BY started_at DESC, id ASC;
"#;

const INSPECT_EXACT_ARTIFACT_ROWS: &str = r#"
SELECT id, process_uuid, os_pid, model_artifact_sha256, started_at, stopped_at,
    engine_kind, owner_role, owner_wp, sandbox_adapter_id,
    exit_code, stop_reason, owner_runtime_instance_id, owner_host_scope_id,
    owner_lease_schema_id, owner_lease_protocol, owner_lease_address,
    owner_lease_port, owner_account_id, actor_principal_id,
    authenticated_session_id, access_space_id, workspace_id,
    event_ledger_event_id, true AS exact_scope_match
FROM kernel_process_lifecycle
WHERE model_artifact_sha256 = $model_artifact_sha256
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
ORDER BY started_at DESC, process_uuid DESC, id ASC;
"#;

const INSPECT_EXACT_RECEIPT: &str = r#"
SELECT id, event_id, event_version, aggregate_type, aggregate_id,
    idempotency_key, event_type, payload_hash, source_component, payload,
    owner_account_id, actor_principal_id, authenticated_session_id,
    access_space_id, workspace_id
FROM $event_record
WHERE owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_SET_INSPECTION_EVENT_LINK: &str = r#"
UPDATE kernel_process_lifecycle SET event_ledger_event_id = $event_ledger_event_id
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_SET_INSPECTION_ENGINE_KIND: &str = r#"
UPDATE kernel_process_lifecycle SET engine_kind = $value
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_SET_INSPECTION_OWNER_ROLE: &str = r#"
UPDATE kernel_process_lifecycle SET owner_role = $value
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_SET_INSPECTION_OWNER_WP: &str = r#"
UPDATE kernel_process_lifecycle SET owner_wp = $value
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_SET_INSPECTION_SANDBOX_ADAPTER_ID: &str = r#"
UPDATE kernel_process_lifecycle SET sandbox_adapter_id = $value
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_REPLACE_INSPECTION_RUNTIME_OWNER: &str = r#"
UPDATE kernel_process_lifecycle SET
    owner_runtime_instance_id = $replacement_runtime_instance_id,
    owner_host_scope_id = $replacement_host_scope_id,
    owner_lease_schema_id = $replacement_lease_schema_id,
    owner_lease_protocol = $replacement_lease_protocol,
    owner_lease_address = $replacement_lease_address,
    owner_lease_port = $replacement_lease_port
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_CLEAR_INSPECTION_RUNTIME_OWNER_HOST_SCOPE: &str = r#"
UPDATE kernel_process_lifecycle SET owner_host_scope_id = NONE
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_DELETE_INSPECTION_LIFECYCLE: &str = r#"
DELETE kernel_process_lifecycle
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN BEFORE;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_DELETE_INSPECTION_RECEIPT: &str = r#"
DELETE $event_record
WHERE owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN BEFORE;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_MOVE_INSPECTION_RECEIPT_SCOPE: &str = r#"
UPDATE $event_record SET
    owner_account_id = $foreign_owner_account_id,
    actor_principal_id = $foreign_actor_principal_id,
    authenticated_session_id = $foreign_authenticated_session_id,
    access_space_id = $foreign_access_space_id,
    workspace_id = $foreign_workspace_id,
    payload.metadata_jsonb.owner_account_id = $foreign_owner_account_id,
    payload.metadata_jsonb.actor_principal_id = $foreign_actor_principal_id,
    payload.metadata_jsonb.authenticated_session_id = $foreign_authenticated_session_id,
    payload.metadata_jsonb.access_space_id = $foreign_access_space_id,
    payload.metadata_jsonb.workspace_id = $foreign_workspace_id
WHERE owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_DUPLICATE_INSPECTION_IDENTITY: &str = r#"
REMOVE INDEX pk_kernel_process_lifecycle ON TABLE kernel_process_lifecycle;
LET $source = SELECT * OMIT id FROM ONLY $source_record
    WHERE owner_account_id = $owner_account_id
        AND actor_principal_id = $actor_principal_id
        AND authenticated_session_id = $authenticated_session_id
        AND access_space_id = $access_space_id
        AND workspace_id = $workspace_id;
CREATE $duplicate_record CONTENT $source RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_CLEAR_OWNER_ACCOUNT_ID: &str = r#"
UPDATE kernel_process_lifecycle SET owner_account_id = NONE
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_CLEAR_ACTOR_PRINCIPAL_ID: &str = r#"
UPDATE kernel_process_lifecycle SET actor_principal_id = NONE
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_CLEAR_AUTHENTICATED_SESSION_ID: &str = r#"
UPDATE kernel_process_lifecycle SET authenticated_session_id = NONE
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_CLEAR_ACCESS_SPACE_ID: &str = r#"
UPDATE kernel_process_lifecycle SET access_space_id = NONE
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

#[cfg(any(test, feature = "test-utils"))]
const TEST_CLEAR_WORKSPACE_ID: &str = r#"
UPDATE kernel_process_lifecycle SET workspace_id = NONE
WHERE process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
RETURN AFTER;
"#;

const APPLY_EVENT_BATCH: &str = r#"
BEGIN TRANSACTION;
FOR $item IN $items {
    LET $existing = SELECT * FROM ONLY $item.record
        WHERE owner_account_id = $item.incoming.owner_account_id
            AND actor_principal_id = $item.incoming.actor_principal_id
            AND authenticated_session_id = $item.incoming.authenticated_session_id
            AND access_space_id = $item.incoming.access_space_id
            AND workspace_id = $item.incoming.workspace_id;
    LET $same_identity = $existing != NONE
        AND $existing.process_uuid = $item.incoming.process_uuid
        AND $existing.os_pid = $item.incoming.os_pid
        AND $existing.parent_session_id = $item.incoming.parent_session_id
        AND $existing.parent_process_id = $item.incoming.parent_process_id
        AND $existing.sandbox_adapter_id = $item.incoming.sandbox_adapter_id
        AND $existing.sandbox_internal_id = $item.incoming.sandbox_internal_id
        AND $existing.engine_kind = $item.incoming.engine_kind
        AND $existing.started_at = $item.incoming.started_at
        AND $existing.model_artifact_sha256 = $item.incoming.model_artifact_sha256
        AND $existing.work_profile_id = $item.incoming.work_profile_id
        AND $existing.owner_role = $item.incoming.owner_role
        AND $existing.owner_wp = $item.incoming.owner_wp
        AND $existing.role_id = $item.incoming.role_id
        AND $existing.wp_id = $item.incoming.wp_id
        AND $existing.mt_id = $item.incoming.mt_id
        AND $existing.owner_runtime_instance_id = $item.incoming.owner_runtime_instance_id
        AND $existing.owner_host_scope_id = $item.incoming.owner_host_scope_id
        AND $existing.owner_lease_schema_id = $item.incoming.owner_lease_schema_id
        AND $existing.owner_lease_protocol = $item.incoming.owner_lease_protocol
        AND $existing.owner_lease_address = $item.incoming.owner_lease_address
        AND $existing.owner_lease_port = $item.incoming.owner_lease_port
        AND $existing.sandbox_capabilities_snapshot = $item.incoming.sandbox_capabilities_snapshot;
    -- The writer sends a batch again when it did not learn that the batch was stored.
    LET $repeats_ended = $existing != NONE AND $existing.stopped_at != NONE
        AND $item.batch_stop != NONE;
    IF $existing != NONE AND (
        $existing.metadata.__handshake_internal_reclaim_receipt_v1 != NONE
        OR $existing.metadata.__handshake_internal_reclaim_durable_receipt_v1 != NONE
        OR string::starts_with($existing.stop_reason ?? '', 'reclaim_claimed:')
        OR string::starts_with($existing.stop_reason ?? '', 'reclaim_killed:')
    ) { THROW $item.identity_conflict_marker; };
    IF $item.is_start = false {
        IF $item.incoming.reclaim_claimant_uuid != NONE {
            IF $same_identity = false
                OR $existing.reclaim_claimant_uuid != $item.incoming.reclaim_claimant_uuid
                OR $existing.reclaim_kill_operation_uuid != $item.incoming.reclaim_kill_operation_uuid
                OR $existing.reclaim_generation != $item.incoming.reclaim_generation
                OR $existing.reclaim_claimed_at_unix_ms != $item.incoming.reclaim_claimed_at_unix_ms
                OR $existing.reclaim_lease_expires_at_unix_ms != $item.incoming.reclaim_lease_expires_at_unix_ms
                OR ($existing.stopped_at = NONE AND (
                    $existing.stop_reason != 'kill_succeeded_pending_stop'
                    OR $existing.reclaim_state != 'kill_succeeded_pending_stop'
                    OR $existing.metadata.reclaim_claim != $item.incoming.metadata.reclaim_claim
                    OR $existing.metadata.reclaim_pending_stop != $item.incoming.metadata.reclaim_pending_stop
                ))
                OR ($existing.stopped_at != NONE AND $existing.metadata != $item.incoming.metadata)
            { THROW $item.identity_conflict_marker; };
        } ELSE {
            -- A claim does not hold back the STOP of the exact owner of an open row: only that STOP
            -- knows the true exit code and reason. A row that a reclaimer has ended stays as it is.
            IF $existing.stopped_at != NONE AND (
                $existing.reclaim_claimant_uuid != NONE
                OR $existing.reclaim_kill_operation_uuid != NONE
                OR $existing.reclaim_state != NONE
                OR $existing.reclaim_claimed_at_unix_ms != NONE
                OR $existing.reclaim_lease_expires_at_unix_ms != NONE
                OR $existing.metadata.reclaim_claim != NONE
                OR $existing.metadata.reclaim_pending_stop != NONE
            ) { THROW $item.identity_conflict_marker; };
        };
    };
    IF $item.is_start {
        IF $existing != NONE {
            IF $same_identity = false
                OR ($existing.stopped_at != NONE AND $repeats_ended = false)
            { THROW $item.identity_conflict_marker; };
            IF $repeats_ended AND (
                $existing.stopped_at != $item.batch_stop.stopped_at
                OR $existing.exit_code != $item.batch_stop.exit_code
                OR $existing.stop_reason != $item.batch_stop.stop_reason
                OR $existing.metadata != $item.batch_stop.metadata
            ) { THROW $item.identity_conflict_marker; };
        } ELSE {
            LET $prior_event = SELECT * FROM ONLY $item.event_record
                WHERE owner_account_id = $item.incoming.owner_account_id
                    AND actor_principal_id = $item.incoming.actor_principal_id
                    AND authenticated_session_id = $item.incoming.authenticated_session_id
                    AND access_space_id = $item.incoming.access_space_id
                    AND workspace_id = $item.incoming.workspace_id
                    AND payload.metadata_jsonb.owner_account_id = $item.incoming.owner_account_id
                    AND payload.metadata_jsonb.actor_principal_id = $item.incoming.actor_principal_id
                    AND payload.metadata_jsonb.authenticated_session_id = $item.incoming.authenticated_session_id
                    AND payload.metadata_jsonb.access_space_id = $item.incoming.access_space_id
                    AND payload.metadata_jsonb.workspace_id = $item.incoming.workspace_id;
            IF $prior_event != NONE { THROW $item.verification_mismatch_marker; };
            LET $event = CREATE $item.event_record CONTENT {
                event_id: $item.event_id,
                event_version: 'hsk.process_ownership@1',
                kernel_task_run_id: $item.task_run_id,
                session_run_id: $item.session_run_id,
                aggregate_type: 'process_ownership',
                aggregate_id: <string>$item.incoming.process_uuid,
                idempotency_key: $item.idempotency_key,
                event_type: $item.event_type,
                actor_kind: 'kernel_role',
                actor_id: $item.actor_id,
                causation_id: NONE,
                correlation_id: NONE,
                payload_hash: $item.payload_hash,
                source_component: 'process_ledger',
                payload: $item.event_payload,
                wsids: [$item.incoming.workspace_id],
                owner_account_id: $item.incoming.owner_account_id,
                actor_principal_id: $item.incoming.actor_principal_id,
                authenticated_session_id: $item.incoming.authenticated_session_id,
                access_space_id: $item.incoming.access_space_id,
                workspace_id: $item.incoming.workspace_id,
                created_at: time::now()
            };
            CREATE $item.record CONTENT $item.incoming;
            UPDATE $item.record SET event_ledger_event_id = $item.event_record
                WHERE owner_account_id = $item.incoming.owner_account_id
                    AND actor_principal_id = $item.incoming.actor_principal_id
                    AND authenticated_session_id = $item.incoming.authenticated_session_id
                    AND access_space_id = $item.incoming.access_space_id
                    AND workspace_id = $item.incoming.workspace_id;
        };
    } ELSE {
        IF $existing = NONE OR $same_identity = false {
            THROW $item.identity_conflict_marker;
        };
        IF $existing.stopped_at != NONE {
            IF $existing.stopped_at != $item.incoming.stopped_at
                OR $existing.exit_code != $item.incoming.exit_code
                OR $existing.stop_reason != $item.incoming.stop_reason
            {
                THROW $item.identity_conflict_marker;
            };
        } ELSE {
            LET $prior_event = SELECT * FROM ONLY $item.event_record
                WHERE owner_account_id = $item.incoming.owner_account_id
                    AND actor_principal_id = $item.incoming.actor_principal_id
                    AND authenticated_session_id = $item.incoming.authenticated_session_id
                    AND access_space_id = $item.incoming.access_space_id
                    AND workspace_id = $item.incoming.workspace_id
                    AND payload.metadata_jsonb.owner_account_id = $item.incoming.owner_account_id
                    AND payload.metadata_jsonb.actor_principal_id = $item.incoming.actor_principal_id
                    AND payload.metadata_jsonb.authenticated_session_id = $item.incoming.authenticated_session_id
                    AND payload.metadata_jsonb.access_space_id = $item.incoming.access_space_id
                    AND payload.metadata_jsonb.workspace_id = $item.incoming.workspace_id;
            IF $prior_event != NONE { THROW $item.verification_mismatch_marker; };
            LET $event = CREATE $item.event_record CONTENT {
                event_id: $item.event_id,
                event_version: 'hsk.process_ownership@1',
                kernel_task_run_id: $item.task_run_id,
                session_run_id: $item.session_run_id,
                aggregate_type: 'process_ownership',
                aggregate_id: <string>$item.incoming.process_uuid,
                idempotency_key: $item.idempotency_key,
                event_type: $item.event_type,
                actor_kind: 'kernel_role',
                actor_id: $item.actor_id,
                causation_id: NONE,
                correlation_id: NONE,
                payload_hash: $item.payload_hash,
                source_component: 'process_ledger',
                payload: $item.event_payload,
                wsids: [$item.incoming.workspace_id],
                owner_account_id: $item.incoming.owner_account_id,
                actor_principal_id: $item.incoming.actor_principal_id,
                authenticated_session_id: $item.incoming.authenticated_session_id,
                access_space_id: $item.incoming.access_space_id,
                workspace_id: $item.incoming.workspace_id,
                created_at: time::now()
            };
            UPDATE $item.record SET stopped_at = $item.incoming.stopped_at,
                exit_code = $item.incoming.exit_code,
                stop_reason = $item.incoming.stop_reason,
                metadata = $item.incoming.metadata,
                event_ledger_event_id = $item.event_record
            WHERE owner_account_id = $item.incoming.owner_account_id
                AND actor_principal_id = $item.incoming.actor_principal_id
                AND authenticated_session_id = $item.incoming.authenticated_session_id
                AND access_space_id = $item.incoming.access_space_id
                AND workspace_id = $item.incoming.workspace_id;
            -- The owner's STOP ends a claim too, as a release does, so its holder changes nothing more.
            IF $item.incoming.reclaim_claimant_uuid = NONE {
                UPDATE $item.record SET reclaim_state = NONE,
                    reclaim_claimant_uuid = NONE,
                    reclaim_kill_operation_uuid = NONE,
                    reclaim_claimed_at_unix_ms = NONE,
                    reclaim_lease_expires_at_unix_ms = NONE
                WHERE owner_account_id = $item.incoming.owner_account_id
                    AND actor_principal_id = $item.incoming.actor_principal_id
                    AND authenticated_session_id = $item.incoming.authenticated_session_id
                    AND access_space_id = $item.incoming.access_space_id
                    AND workspace_id = $item.incoming.workspace_id;
            };
        };
    };

    LET $final_event = SELECT * FROM ONLY $item.event_record
        WHERE owner_account_id = $item.incoming.owner_account_id
            AND actor_principal_id = $item.incoming.actor_principal_id
            AND authenticated_session_id = $item.incoming.authenticated_session_id
            AND access_space_id = $item.incoming.access_space_id
            AND workspace_id = $item.incoming.workspace_id
            AND payload.metadata_jsonb.owner_account_id = $item.incoming.owner_account_id
            AND payload.metadata_jsonb.actor_principal_id = $item.incoming.actor_principal_id
            AND payload.metadata_jsonb.authenticated_session_id = $item.incoming.authenticated_session_id
            AND payload.metadata_jsonb.access_space_id = $item.incoming.access_space_id
            AND payload.metadata_jsonb.workspace_id = $item.incoming.workspace_id;
    IF $final_event = NONE
        OR $final_event.id != $item.event_record
        OR $final_event.event_id != $item.event_id
        OR $final_event.event_version != 'hsk.process_ownership@1'
        OR $final_event.kernel_task_run_id != $item.task_run_id
        OR $final_event.session_run_id != $item.session_run_id
        OR $final_event.aggregate_type != 'process_ownership'
        OR $final_event.aggregate_id != <string>$item.incoming.process_uuid
        OR $final_event.idempotency_key != $item.idempotency_key
        OR $final_event.event_type != $item.event_type
        OR $final_event.actor_kind != 'kernel_role'
        OR $final_event.actor_id != $item.actor_id
        OR $final_event.causation_id != NONE
        OR $final_event.correlation_id != NONE
        OR $final_event.payload_hash != $item.payload_hash
        OR $final_event.source_component != 'process_ledger'
        OR $final_event.payload != $item.event_payload
        OR $final_event.owner_account_id != $item.incoming.owner_account_id
        OR $final_event.actor_principal_id != $item.incoming.actor_principal_id
        OR $final_event.authenticated_session_id != $item.incoming.authenticated_session_id
        OR $final_event.access_space_id != $item.incoming.access_space_id
        OR $final_event.workspace_id != $item.incoming.workspace_id
    {
        IF $repeats_ended { THROW $item.identity_conflict_marker; };
        THROW $item.verification_mismatch_marker;
    };
};

FOR $expected IN $expected_final_rows {
    LET $final = SELECT * FROM ONLY $expected.record
        WHERE owner_account_id = $expected.incoming.owner_account_id
            AND actor_principal_id = $expected.incoming.actor_principal_id
            AND authenticated_session_id = $expected.incoming.authenticated_session_id
            AND access_space_id = $expected.incoming.access_space_id
            AND workspace_id = $expected.incoming.workspace_id;
    IF $final = NONE
        OR $final.process_uuid != $expected.incoming.process_uuid
        OR $final.os_pid != $expected.incoming.os_pid
        OR $final.parent_session_id != $expected.incoming.parent_session_id
        OR $final.parent_process_id != $expected.incoming.parent_process_id
        OR $final.sandbox_adapter_id != $expected.incoming.sandbox_adapter_id
        OR $final.sandbox_internal_id != $expected.incoming.sandbox_internal_id
        OR $final.engine_kind != $expected.incoming.engine_kind
        OR $final.started_at != $expected.incoming.started_at
        OR $final.stopped_at != $expected.incoming.stopped_at
        OR $final.exit_code != $expected.incoming.exit_code
        OR $final.stop_reason != $expected.incoming.stop_reason
        OR $final.model_artifact_sha256 != $expected.incoming.model_artifact_sha256
        OR $final.work_profile_id != $expected.incoming.work_profile_id
        OR $final.owner_role != $expected.incoming.owner_role
        OR $final.owner_wp != $expected.incoming.owner_wp
        OR $final.role_id != $expected.incoming.role_id
        OR $final.wp_id != $expected.incoming.wp_id
        OR $final.mt_id != $expected.incoming.mt_id
        OR $final.owner_runtime_instance_id != $expected.incoming.owner_runtime_instance_id
        OR $final.owner_host_scope_id != $expected.incoming.owner_host_scope_id
        OR $final.owner_lease_schema_id != $expected.incoming.owner_lease_schema_id
        OR $final.owner_lease_protocol != $expected.incoming.owner_lease_protocol
        OR $final.owner_lease_address != $expected.incoming.owner_lease_address
        OR $final.owner_lease_port != $expected.incoming.owner_lease_port
        OR $final.owner_account_id != $expected.incoming.owner_account_id
        OR $final.actor_principal_id != $expected.incoming.actor_principal_id
        OR $final.authenticated_session_id != $expected.incoming.authenticated_session_id
        OR $final.access_space_id != $expected.incoming.access_space_id
        OR $final.workspace_id != $expected.incoming.workspace_id
        OR $final.sandbox_capabilities_snapshot != $expected.incoming.sandbox_capabilities_snapshot
        OR $final.metadata != $expected.incoming.metadata
        OR $final.event_ledger_event_id != $expected.event_record
    {
        THROW $expected.verification_mismatch_marker;
    };
};
RETURN array::len($items);
COMMIT TRANSACTION;
"#;

const CLAIM_SESSION: &str = r#"
UPDATE kernel_process_lifecycle SET
    metadata.reclaim_claim = {
        resource_scope: {account_uuid: $owner_account_id, actor_uuid: $actor_principal_id,
            session_uuid: $authenticated_session_id, workspace_id: $workspace_id, access_space_uuid: $access_space_id},
        claimant_uuid: <string>$claimant_uuid,
        kill_operation_uuid: <string>(IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid }),
        generation: IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
        claimed_at_unix_ms: $now_unix_ms, lease_expires_at_unix_ms: $lease_expires_at_unix_ms
    },
    metadata.reclaim_pending_stop = IF stop_reason = 'kill_succeeded_pending_stop' {
        {exit_code: metadata.reclaim_pending_stop.exit_code, stop_reason: 'reclaim',
         claimant_uuid: <string>$claimant_uuid, kill_operation_uuid: <string>reclaim_kill_operation_uuid,
         generation: reclaim_generation + 1}
    } ELSE { NONE },
    reclaim_claimant_uuid = $claimant_uuid,
    reclaim_kill_operation_uuid = IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid },
    reclaim_generation = IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
    reclaim_claimed_at_unix_ms = $now_unix_ms,
    reclaim_lease_expires_at_unix_ms = $lease_expires_at_unix_ms,
    reclaim_state = IF stop_reason = 'kill_succeeded_pending_stop' { 'kill_succeeded_pending_stop' } ELSE { 'claimed' },
    stop_reason = IF stop_reason = 'kill_succeeded_pending_stop' { stop_reason } ELSE { 'reclaim_claimed' }
WHERE stopped_at = NONE
    AND sandbox_adapter_id != NONE
    AND parent_session_id = $session_id
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND metadata.palmistry_original_start_hash = NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND ((owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE
        AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE
        AND owner_lease_address = NONE AND owner_lease_port = NONE)
        OR (owner_runtime_instance_id != NONE AND owner_host_scope_id != NONE
        AND owner_lease_schema_id != NONE AND owner_lease_protocol != NONE
        AND owner_lease_address != NONE AND owner_lease_port > 0 AND owner_lease_port <= 65535
        AND string::trim(owner_host_scope_id) = owner_host_scope_id AND owner_host_scope_id != ''
        AND string::trim(owner_lease_schema_id) = owner_lease_schema_id AND owner_lease_schema_id != ''
        AND string::trim(owner_lease_protocol) = owner_lease_protocol AND owner_lease_protocol != ''
        AND string::trim(owner_lease_address) = owner_lease_address AND owner_lease_address != ''))
    AND ((stop_reason = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE
        AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE
        AND reclaim_state = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE
        AND (reclaim_generation = NONE OR reclaim_generation > 0))
        OR (reclaim_claimant_uuid != NONE AND reclaim_kill_operation_uuid != NONE
        AND reclaim_generation > 0 AND reclaim_claimed_at_unix_ms != NONE
        AND reclaim_lease_expires_at_unix_ms >= reclaim_claimed_at_unix_ms
        AND ((stop_reason = 'reclaim_claimed' AND reclaim_state = 'claimed')
            OR (stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress')
            OR (stop_reason = 'kill_succeeded_pending_stop' AND reclaim_state = 'kill_succeeded_pending_stop'))
        AND array::sort(object::keys(metadata.reclaim_claim)) = ['claimant_uuid', 'claimed_at_unix_ms', 'generation', 'kill_operation_uuid', 'lease_expires_at_unix_ms', 'resource_scope']
        AND array::sort(object::keys(metadata.reclaim_claim.resource_scope)) = ['access_space_uuid', 'account_uuid', 'actor_uuid', 'session_uuid', 'workspace_id']
        AND metadata.reclaim_claim.claimant_uuid = <string>reclaim_claimant_uuid
        AND metadata.reclaim_claim.kill_operation_uuid = <string>reclaim_kill_operation_uuid
        AND metadata.reclaim_claim.generation = reclaim_generation
        AND metadata.reclaim_claim.resource_scope.account_uuid = owner_account_id
        AND metadata.reclaim_claim.resource_scope.actor_uuid = actor_principal_id
        AND metadata.reclaim_claim.resource_scope.session_uuid = authenticated_session_id
        AND metadata.reclaim_claim.resource_scope.access_space_uuid = access_space_id
        AND metadata.reclaim_claim.resource_scope.workspace_id = workspace_id
        AND (stop_reason != 'kill_succeeded_pending_stop' OR (
            array::sort(object::keys(metadata.reclaim_pending_stop)) = ['claimant_uuid', 'exit_code', 'generation', 'kill_operation_uuid', 'stop_reason']
            AND metadata.reclaim_pending_stop.claimant_uuid = <string>reclaim_claimant_uuid
            AND metadata.reclaim_pending_stop.kill_operation_uuid = <string>reclaim_kill_operation_uuid
            AND metadata.reclaim_pending_stop.generation = reclaim_generation
            AND metadata.reclaim_pending_stop.stop_reason = 'reclaim'
            AND metadata.reclaim_pending_stop.exit_code != NONE))))
    AND (stop_reason = NONE OR stop_reason = 'kill_succeeded_pending_stop'
        OR (stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress']
            AND reclaim_lease_expires_at_unix_ms < $now_unix_ms))
RETURN AFTER;
"#;

const CLAIM_SESSION_PROCESS: &str = r#"
UPDATE kernel_process_lifecycle SET
    metadata.reclaim_claim = {
        resource_scope: {account_uuid: $owner_account_id, actor_uuid: $actor_principal_id,
            session_uuid: $authenticated_session_id, workspace_id: $workspace_id, access_space_uuid: $access_space_id},
        claimant_uuid: <string>$claimant_uuid,
        kill_operation_uuid: <string>(IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid }),
        generation: IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
        claimed_at_unix_ms: $now_unix_ms, lease_expires_at_unix_ms: $lease_expires_at_unix_ms
    },
    metadata.reclaim_pending_stop = IF stop_reason = 'kill_succeeded_pending_stop' {
        {exit_code: metadata.reclaim_pending_stop.exit_code, stop_reason: 'reclaim',
         claimant_uuid: <string>$claimant_uuid, kill_operation_uuid: <string>reclaim_kill_operation_uuid,
         generation: reclaim_generation + 1}
    } ELSE { NONE },
    reclaim_claimant_uuid = $claimant_uuid,
    reclaim_kill_operation_uuid = IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid },
    reclaim_generation = IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
    reclaim_claimed_at_unix_ms = $now_unix_ms,
    reclaim_lease_expires_at_unix_ms = $lease_expires_at_unix_ms,
    reclaim_state = IF stop_reason = 'kill_succeeded_pending_stop' { 'kill_succeeded_pending_stop' } ELSE { 'claimed' },
    stop_reason = IF stop_reason = 'kill_succeeded_pending_stop' { stop_reason } ELSE { 'reclaim_claimed' }
WHERE stopped_at = NONE AND sandbox_adapter_id != NONE
    AND parent_session_id = $session_id AND process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND metadata.palmistry_original_start_hash = NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND ((owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE
        AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE
        AND owner_lease_address = NONE AND owner_lease_port = NONE)
        OR (owner_runtime_instance_id != NONE AND owner_host_scope_id != NONE
        AND owner_lease_schema_id != NONE AND owner_lease_protocol != NONE
        AND owner_lease_address != NONE AND owner_lease_port > 0 AND owner_lease_port <= 65535
        AND string::trim(owner_host_scope_id) = owner_host_scope_id AND owner_host_scope_id != ''
        AND string::trim(owner_lease_schema_id) = owner_lease_schema_id AND owner_lease_schema_id != ''
        AND string::trim(owner_lease_protocol) = owner_lease_protocol AND owner_lease_protocol != ''
        AND string::trim(owner_lease_address) = owner_lease_address AND owner_lease_address != ''))
    AND ((stop_reason = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE
        AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE
        AND reclaim_state = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE
        AND (reclaim_generation = NONE OR reclaim_generation > 0))
        OR (reclaim_claimant_uuid != NONE AND reclaim_kill_operation_uuid != NONE
        AND reclaim_generation > 0 AND reclaim_claimed_at_unix_ms != NONE
        AND reclaim_lease_expires_at_unix_ms >= reclaim_claimed_at_unix_ms
        AND ((stop_reason = 'reclaim_claimed' AND reclaim_state = 'claimed')
            OR (stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress')
            OR (stop_reason = 'kill_succeeded_pending_stop' AND reclaim_state = 'kill_succeeded_pending_stop'))
        AND array::sort(object::keys(metadata.reclaim_claim)) = ['claimant_uuid', 'claimed_at_unix_ms', 'generation', 'kill_operation_uuid', 'lease_expires_at_unix_ms', 'resource_scope']
        AND array::sort(object::keys(metadata.reclaim_claim.resource_scope)) = ['access_space_uuid', 'account_uuid', 'actor_uuid', 'session_uuid', 'workspace_id']
        AND metadata.reclaim_claim.claimant_uuid = <string>reclaim_claimant_uuid
        AND metadata.reclaim_claim.kill_operation_uuid = <string>reclaim_kill_operation_uuid
        AND metadata.reclaim_claim.generation = reclaim_generation
        AND metadata.reclaim_claim.resource_scope.account_uuid = owner_account_id
        AND metadata.reclaim_claim.resource_scope.actor_uuid = actor_principal_id
        AND metadata.reclaim_claim.resource_scope.session_uuid = authenticated_session_id
        AND metadata.reclaim_claim.resource_scope.access_space_uuid = access_space_id
        AND metadata.reclaim_claim.resource_scope.workspace_id = workspace_id
        AND (stop_reason != 'kill_succeeded_pending_stop' OR (
            array::sort(object::keys(metadata.reclaim_pending_stop)) = ['claimant_uuid', 'exit_code', 'generation', 'kill_operation_uuid', 'stop_reason']
            AND metadata.reclaim_pending_stop.claimant_uuid = <string>reclaim_claimant_uuid
            AND metadata.reclaim_pending_stop.kill_operation_uuid = <string>reclaim_kill_operation_uuid
            AND metadata.reclaim_pending_stop.generation = reclaim_generation
            AND metadata.reclaim_pending_stop.stop_reason = 'reclaim'
            AND metadata.reclaim_pending_stop.exit_code != NONE))))
    AND (stop_reason = NONE OR stop_reason = 'kill_succeeded_pending_stop'
        OR (stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress']
            AND reclaim_lease_expires_at_unix_ms < $now_unix_ms))
RETURN AFTER;
"#;

const CLAIM_OWNED_PROCESS: &str = r#"
UPDATE kernel_process_lifecycle SET
    metadata.reclaim_claim = {
        resource_scope: {account_uuid: $owner_account_id, actor_uuid: $actor_principal_id,
            session_uuid: $authenticated_session_id, workspace_id: $workspace_id, access_space_uuid: $access_space_id},
        claimant_uuid: <string>$claimant_uuid,
        kill_operation_uuid: <string>(IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid }),
        generation: IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
        claimed_at_unix_ms: $now_unix_ms, lease_expires_at_unix_ms: $lease_expires_at_unix_ms
    },
    metadata.reclaim_pending_stop = IF stop_reason = 'kill_succeeded_pending_stop' {
        {exit_code: metadata.reclaim_pending_stop.exit_code, stop_reason: 'reclaim',
         claimant_uuid: <string>$claimant_uuid, kill_operation_uuid: <string>reclaim_kill_operation_uuid,
         generation: reclaim_generation + 1}
    } ELSE { NONE },
    reclaim_claimant_uuid = $claimant_uuid,
    reclaim_kill_operation_uuid = IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid },
    reclaim_generation = IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
    reclaim_claimed_at_unix_ms = $now_unix_ms,
    reclaim_lease_expires_at_unix_ms = $lease_expires_at_unix_ms,
    reclaim_state = IF stop_reason = 'kill_succeeded_pending_stop' { 'kill_succeeded_pending_stop' } ELSE { 'claimed' },
    stop_reason = IF stop_reason = 'kill_succeeded_pending_stop' { stop_reason } ELSE { 'reclaim_claimed' }
WHERE stopped_at = NONE AND sandbox_adapter_id != NONE
    AND process_uuid = $process_uuid
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND metadata.palmistry_original_start_hash = NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND ((owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE
        AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE
        AND owner_lease_address = NONE AND owner_lease_port = NONE)
        OR (owner_runtime_instance_id != NONE AND owner_host_scope_id != NONE
        AND owner_lease_schema_id != NONE AND owner_lease_protocol != NONE
        AND owner_lease_address != NONE AND owner_lease_port > 0 AND owner_lease_port <= 65535
        AND string::trim(owner_host_scope_id) = owner_host_scope_id AND owner_host_scope_id != ''
        AND string::trim(owner_lease_schema_id) = owner_lease_schema_id AND owner_lease_schema_id != ''
        AND string::trim(owner_lease_protocol) = owner_lease_protocol AND owner_lease_protocol != ''
        AND string::trim(owner_lease_address) = owner_lease_address AND owner_lease_address != ''))
    AND ((stop_reason = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE
        AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE
        AND reclaim_state = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE
        AND (reclaim_generation = NONE OR reclaim_generation > 0))
        OR (reclaim_claimant_uuid != NONE AND reclaim_kill_operation_uuid != NONE
        AND reclaim_generation > 0 AND reclaim_claimed_at_unix_ms != NONE
        AND reclaim_lease_expires_at_unix_ms >= reclaim_claimed_at_unix_ms
        AND ((stop_reason = 'reclaim_claimed' AND reclaim_state = 'claimed')
            OR (stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress')
            OR (stop_reason = 'kill_succeeded_pending_stop' AND reclaim_state = 'kill_succeeded_pending_stop'))
        AND array::sort(object::keys(metadata.reclaim_claim)) = ['claimant_uuid', 'claimed_at_unix_ms', 'generation', 'kill_operation_uuid', 'lease_expires_at_unix_ms', 'resource_scope']
        AND array::sort(object::keys(metadata.reclaim_claim.resource_scope)) = ['access_space_uuid', 'account_uuid', 'actor_uuid', 'session_uuid', 'workspace_id']
        AND metadata.reclaim_claim.claimant_uuid = <string>reclaim_claimant_uuid
        AND metadata.reclaim_claim.kill_operation_uuid = <string>reclaim_kill_operation_uuid
        AND metadata.reclaim_claim.generation = reclaim_generation
        AND metadata.reclaim_claim.resource_scope.account_uuid = owner_account_id
        AND metadata.reclaim_claim.resource_scope.actor_uuid = actor_principal_id
        AND metadata.reclaim_claim.resource_scope.session_uuid = authenticated_session_id
        AND metadata.reclaim_claim.resource_scope.access_space_uuid = access_space_id
        AND metadata.reclaim_claim.resource_scope.workspace_id = workspace_id
        AND (stop_reason != 'kill_succeeded_pending_stop' OR (
            array::sort(object::keys(metadata.reclaim_pending_stop)) = ['claimant_uuid', 'exit_code', 'generation', 'kill_operation_uuid', 'stop_reason']
            AND metadata.reclaim_pending_stop.claimant_uuid = <string>reclaim_claimant_uuid
            AND metadata.reclaim_pending_stop.kill_operation_uuid = <string>reclaim_kill_operation_uuid
            AND metadata.reclaim_pending_stop.generation = reclaim_generation
            AND metadata.reclaim_pending_stop.stop_reason = 'reclaim'
            AND metadata.reclaim_pending_stop.exit_code != NONE))))
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND (stop_reason = NONE OR stop_reason = 'kill_succeeded_pending_stop'
        OR (stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress']
            AND reclaim_lease_expires_at_unix_ms < $now_unix_ms))
RETURN AFTER;
"#;

const CLAIM_FOREIGN_SESSION: &str = r#"
UPDATE kernel_process_lifecycle SET
    metadata.reclaim_claim = {
        resource_scope: {account_uuid: $owner_account_id, actor_uuid: $actor_principal_id,
            session_uuid: $authenticated_session_id, workspace_id: $workspace_id, access_space_uuid: $access_space_id},
        claimant_uuid: <string>$claimant_uuid,
        kill_operation_uuid: <string>(IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid }),
        generation: IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
        claimed_at_unix_ms: $now_unix_ms, lease_expires_at_unix_ms: $lease_expires_at_unix_ms
    },
    metadata.reclaim_pending_stop = IF stop_reason = 'kill_succeeded_pending_stop' {
        {exit_code: metadata.reclaim_pending_stop.exit_code, stop_reason: 'reclaim',
         claimant_uuid: <string>$claimant_uuid, kill_operation_uuid: <string>reclaim_kill_operation_uuid,
         generation: reclaim_generation + 1}
    } ELSE { NONE },
    reclaim_claimant_uuid = $claimant_uuid,
    reclaim_kill_operation_uuid = IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid },
    reclaim_generation = IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
    reclaim_claimed_at_unix_ms = $now_unix_ms,
    reclaim_lease_expires_at_unix_ms = $lease_expires_at_unix_ms,
    reclaim_state = IF stop_reason = 'kill_succeeded_pending_stop' { 'kill_succeeded_pending_stop' } ELSE { 'claimed' },
    stop_reason = IF stop_reason = 'kill_succeeded_pending_stop' { stop_reason } ELSE { 'reclaim_claimed' }
WHERE stopped_at = NONE AND sandbox_adapter_id != NONE
    AND parent_session_id = $session_id
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND metadata.palmistry_original_start_hash = NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND ((owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE
        AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE
        AND owner_lease_address = NONE AND owner_lease_port = NONE)
        OR (owner_runtime_instance_id != NONE AND owner_host_scope_id != NONE
        AND owner_lease_schema_id != NONE AND owner_lease_protocol != NONE
        AND owner_lease_address != NONE AND owner_lease_port > 0 AND owner_lease_port <= 65535
        AND string::trim(owner_host_scope_id) = owner_host_scope_id AND owner_host_scope_id != ''
        AND string::trim(owner_lease_schema_id) = owner_lease_schema_id AND owner_lease_schema_id != ''
        AND string::trim(owner_lease_protocol) = owner_lease_protocol AND owner_lease_protocol != ''
        AND string::trim(owner_lease_address) = owner_lease_address AND owner_lease_address != ''))
    AND ((stop_reason = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE
        AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE
        AND reclaim_state = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE
        AND (reclaim_generation = NONE OR reclaim_generation > 0))
        OR (reclaim_claimant_uuid != NONE AND reclaim_kill_operation_uuid != NONE
        AND reclaim_generation > 0 AND reclaim_claimed_at_unix_ms != NONE
        AND reclaim_lease_expires_at_unix_ms >= reclaim_claimed_at_unix_ms
        AND ((stop_reason = 'reclaim_claimed' AND reclaim_state = 'claimed')
            OR (stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress')
            OR (stop_reason = 'kill_succeeded_pending_stop' AND reclaim_state = 'kill_succeeded_pending_stop'))
        AND array::sort(object::keys(metadata.reclaim_claim)) = ['claimant_uuid', 'claimed_at_unix_ms', 'generation', 'kill_operation_uuid', 'lease_expires_at_unix_ms', 'resource_scope']
        AND array::sort(object::keys(metadata.reclaim_claim.resource_scope)) = ['access_space_uuid', 'account_uuid', 'actor_uuid', 'session_uuid', 'workspace_id']
        AND metadata.reclaim_claim.claimant_uuid = <string>reclaim_claimant_uuid
        AND metadata.reclaim_claim.kill_operation_uuid = <string>reclaim_kill_operation_uuid
        AND metadata.reclaim_claim.generation = reclaim_generation
        AND metadata.reclaim_claim.resource_scope.account_uuid = owner_account_id
        AND metadata.reclaim_claim.resource_scope.actor_uuid = actor_principal_id
        AND metadata.reclaim_claim.resource_scope.session_uuid = authenticated_session_id
        AND metadata.reclaim_claim.resource_scope.access_space_uuid = access_space_id
        AND metadata.reclaim_claim.resource_scope.workspace_id = workspace_id
        AND (stop_reason != 'kill_succeeded_pending_stop' OR (
            array::sort(object::keys(metadata.reclaim_pending_stop)) = ['claimant_uuid', 'exit_code', 'generation', 'kill_operation_uuid', 'stop_reason']
            AND metadata.reclaim_pending_stop.claimant_uuid = <string>reclaim_claimant_uuid
            AND metadata.reclaim_pending_stop.kill_operation_uuid = <string>reclaim_kill_operation_uuid
            AND metadata.reclaim_pending_stop.generation = reclaim_generation
            AND metadata.reclaim_pending_stop.stop_reason = 'reclaim'
            AND metadata.reclaim_pending_stop.exit_code != NONE))))
    AND (owner_runtime_instance_id = NONE
        OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id)
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE stopped_at = NONE AND sandbox_adapter_id != NONE
            AND parent_session_id = $session_id
            AND owner_account_id = $owner_account_id
            AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id
            AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
    AND metadata.palmistry_original_start_hash = NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND ((owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE
        AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE
        AND owner_lease_address = NONE AND owner_lease_port = NONE)
        OR (owner_runtime_instance_id != NONE AND owner_host_scope_id != NONE
        AND owner_lease_schema_id != NONE AND owner_lease_protocol != NONE
        AND owner_lease_address != NONE AND owner_lease_port > 0 AND owner_lease_port <= 65535
        AND string::trim(owner_host_scope_id) = owner_host_scope_id AND owner_host_scope_id != ''
        AND string::trim(owner_lease_schema_id) = owner_lease_schema_id AND owner_lease_schema_id != ''
        AND string::trim(owner_lease_protocol) = owner_lease_protocol AND owner_lease_protocol != ''
        AND string::trim(owner_lease_address) = owner_lease_address AND owner_lease_address != ''))
    AND ((stop_reason = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE
        AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE
        AND reclaim_state = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE
        AND (reclaim_generation = NONE OR reclaim_generation > 0))
        OR (reclaim_claimant_uuid != NONE AND reclaim_kill_operation_uuid != NONE
        AND reclaim_generation > 0 AND reclaim_claimed_at_unix_ms != NONE
        AND reclaim_lease_expires_at_unix_ms >= reclaim_claimed_at_unix_ms
        AND ((stop_reason = 'reclaim_claimed' AND reclaim_state = 'claimed')
            OR (stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress')
            OR (stop_reason = 'kill_succeeded_pending_stop' AND reclaim_state = 'kill_succeeded_pending_stop'))
        AND array::sort(object::keys(metadata.reclaim_claim)) = ['claimant_uuid', 'claimed_at_unix_ms', 'generation', 'kill_operation_uuid', 'lease_expires_at_unix_ms', 'resource_scope']
        AND array::sort(object::keys(metadata.reclaim_claim.resource_scope)) = ['access_space_uuid', 'account_uuid', 'actor_uuid', 'session_uuid', 'workspace_id']
        AND metadata.reclaim_claim.claimant_uuid = <string>reclaim_claimant_uuid
        AND metadata.reclaim_claim.kill_operation_uuid = <string>reclaim_kill_operation_uuid
        AND metadata.reclaim_claim.generation = reclaim_generation
        AND metadata.reclaim_claim.resource_scope.account_uuid = owner_account_id
        AND metadata.reclaim_claim.resource_scope.actor_uuid = actor_principal_id
        AND metadata.reclaim_claim.resource_scope.session_uuid = authenticated_session_id
        AND metadata.reclaim_claim.resource_scope.access_space_uuid = access_space_id
        AND metadata.reclaim_claim.resource_scope.workspace_id = workspace_id
        AND (stop_reason != 'kill_succeeded_pending_stop' OR (
            array::sort(object::keys(metadata.reclaim_pending_stop)) = ['claimant_uuid', 'exit_code', 'generation', 'kill_operation_uuid', 'stop_reason']
            AND metadata.reclaim_pending_stop.claimant_uuid = <string>reclaim_claimant_uuid
            AND metadata.reclaim_pending_stop.kill_operation_uuid = <string>reclaim_kill_operation_uuid
            AND metadata.reclaim_pending_stop.generation = reclaim_generation
            AND metadata.reclaim_pending_stop.stop_reason = 'reclaim'
            AND metadata.reclaim_pending_stop.exit_code != NONE))))
            AND (owner_runtime_instance_id = NONE
                OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id)
        ORDER BY process_uuid
    )
    AND (stop_reason = NONE OR stop_reason = 'kill_succeeded_pending_stop'
        OR (stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress']
            AND reclaim_lease_expires_at_unix_ms < $now_unix_ms))
RETURN AFTER;
"#;

const CLAIM_STALE_OWNED_SESSION: &str = r#"
UPDATE kernel_process_lifecycle SET
    metadata.reclaim_claim = {
        resource_scope: {account_uuid: $owner_account_id, actor_uuid: $actor_principal_id,
            session_uuid: $authenticated_session_id, workspace_id: $workspace_id, access_space_uuid: $access_space_id},
        claimant_uuid: <string>$claimant_uuid,
        kill_operation_uuid: <string>(IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid }),
        generation: IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
        claimed_at_unix_ms: $now_unix_ms, lease_expires_at_unix_ms: $lease_expires_at_unix_ms
    },
    metadata.reclaim_pending_stop = IF stop_reason = 'kill_succeeded_pending_stop' {
        {exit_code: metadata.reclaim_pending_stop.exit_code, stop_reason: 'reclaim',
         claimant_uuid: <string>$claimant_uuid, kill_operation_uuid: <string>reclaim_kill_operation_uuid,
         generation: reclaim_generation + 1}
    } ELSE { NONE },
    reclaim_claimant_uuid = $claimant_uuid,
    reclaim_kill_operation_uuid = IF reclaim_kill_operation_uuid = NONE { $kill_operation_uuid } ELSE { reclaim_kill_operation_uuid },
    reclaim_generation = IF reclaim_generation = NONE { 1 } ELSE { reclaim_generation + 1 },
    reclaim_claimed_at_unix_ms = $now_unix_ms,
    reclaim_lease_expires_at_unix_ms = $lease_expires_at_unix_ms,
    reclaim_state = IF stop_reason = 'kill_succeeded_pending_stop' { 'kill_succeeded_pending_stop' } ELSE { 'claimed' },
    stop_reason = IF stop_reason = 'kill_succeeded_pending_stop' { stop_reason } ELSE { 'reclaim_claimed' }
WHERE stopped_at = NONE AND sandbox_adapter_id != NONE
    AND parent_session_id = $session_id
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND metadata.palmistry_original_start_hash = NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND ((owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE
        AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE
        AND owner_lease_address = NONE AND owner_lease_port = NONE)
        OR (owner_runtime_instance_id != NONE AND owner_host_scope_id != NONE
        AND owner_lease_schema_id != NONE AND owner_lease_protocol != NONE
        AND owner_lease_address != NONE AND owner_lease_port > 0 AND owner_lease_port <= 65535
        AND string::trim(owner_host_scope_id) = owner_host_scope_id AND owner_host_scope_id != ''
        AND string::trim(owner_lease_schema_id) = owner_lease_schema_id AND owner_lease_schema_id != ''
        AND string::trim(owner_lease_protocol) = owner_lease_protocol AND owner_lease_protocol != ''
        AND string::trim(owner_lease_address) = owner_lease_address AND owner_lease_address != ''))
    AND ((stop_reason = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE
        AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE
        AND reclaim_state = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE
        AND (reclaim_generation = NONE OR reclaim_generation > 0))
        OR (reclaim_claimant_uuid != NONE AND reclaim_kill_operation_uuid != NONE
        AND reclaim_generation > 0 AND reclaim_claimed_at_unix_ms != NONE
        AND reclaim_lease_expires_at_unix_ms >= reclaim_claimed_at_unix_ms
        AND ((stop_reason = 'reclaim_claimed' AND reclaim_state = 'claimed')
            OR (stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress')
            OR (stop_reason = 'kill_succeeded_pending_stop' AND reclaim_state = 'kill_succeeded_pending_stop'))
        AND array::sort(object::keys(metadata.reclaim_claim)) = ['claimant_uuid', 'claimed_at_unix_ms', 'generation', 'kill_operation_uuid', 'lease_expires_at_unix_ms', 'resource_scope']
        AND array::sort(object::keys(metadata.reclaim_claim.resource_scope)) = ['access_space_uuid', 'account_uuid', 'actor_uuid', 'session_uuid', 'workspace_id']
        AND metadata.reclaim_claim.claimant_uuid = <string>reclaim_claimant_uuid
        AND metadata.reclaim_claim.kill_operation_uuid = <string>reclaim_kill_operation_uuid
        AND metadata.reclaim_claim.generation = reclaim_generation
        AND metadata.reclaim_claim.resource_scope.account_uuid = owner_account_id
        AND metadata.reclaim_claim.resource_scope.actor_uuid = actor_principal_id
        AND metadata.reclaim_claim.resource_scope.session_uuid = authenticated_session_id
        AND metadata.reclaim_claim.resource_scope.access_space_uuid = access_space_id
        AND metadata.reclaim_claim.resource_scope.workspace_id = workspace_id
        AND (stop_reason != 'kill_succeeded_pending_stop' OR (
            array::sort(object::keys(metadata.reclaim_pending_stop)) = ['claimant_uuid', 'exit_code', 'generation', 'kill_operation_uuid', 'stop_reason']
            AND metadata.reclaim_pending_stop.claimant_uuid = <string>reclaim_claimant_uuid
            AND metadata.reclaim_pending_stop.kill_operation_uuid = <string>reclaim_kill_operation_uuid
            AND metadata.reclaim_pending_stop.generation = reclaim_generation
            AND metadata.reclaim_pending_stop.stop_reason = 'reclaim'
            AND metadata.reclaim_pending_stop.exit_code != NONE))))
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE stopped_at = NONE AND sandbox_adapter_id != NONE
            AND metadata.palmistry_original_start_hash = NONE
            AND parent_session_id = $session_id
            AND owner_runtime_instance_id = $owner_runtime_instance_id
            AND owner_host_scope_id = $owner_host_scope_id
            AND owner_account_id = $owner_account_id
            AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id
            AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND ((owner_runtime_instance_id = NONE AND owner_host_scope_id = NONE
        AND owner_lease_schema_id = NONE AND owner_lease_protocol = NONE
        AND owner_lease_address = NONE AND owner_lease_port = NONE)
        OR (owner_runtime_instance_id != NONE AND owner_host_scope_id != NONE
        AND owner_lease_schema_id != NONE AND owner_lease_protocol != NONE
        AND owner_lease_address != NONE AND owner_lease_port > 0 AND owner_lease_port <= 65535
        AND string::trim(owner_host_scope_id) = owner_host_scope_id AND owner_host_scope_id != ''
        AND string::trim(owner_lease_schema_id) = owner_lease_schema_id AND owner_lease_schema_id != ''
        AND string::trim(owner_lease_protocol) = owner_lease_protocol AND owner_lease_protocol != ''
        AND string::trim(owner_lease_address) = owner_lease_address AND owner_lease_address != ''))
    AND ((stop_reason = NONE AND reclaim_claimant_uuid = NONE AND reclaim_kill_operation_uuid = NONE
        AND reclaim_claimed_at_unix_ms = NONE AND reclaim_lease_expires_at_unix_ms = NONE
        AND reclaim_state = NONE AND metadata.reclaim_claim = NONE AND metadata.reclaim_pending_stop = NONE
        AND (reclaim_generation = NONE OR reclaim_generation > 0))
        OR (reclaim_claimant_uuid != NONE AND reclaim_kill_operation_uuid != NONE
        AND reclaim_generation > 0 AND reclaim_claimed_at_unix_ms != NONE
        AND reclaim_lease_expires_at_unix_ms >= reclaim_claimed_at_unix_ms
        AND ((stop_reason = 'reclaim_claimed' AND reclaim_state = 'claimed')
            OR (stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress')
            OR (stop_reason = 'kill_succeeded_pending_stop' AND reclaim_state = 'kill_succeeded_pending_stop'))
        AND array::sort(object::keys(metadata.reclaim_claim)) = ['claimant_uuid', 'claimed_at_unix_ms', 'generation', 'kill_operation_uuid', 'lease_expires_at_unix_ms', 'resource_scope']
        AND array::sort(object::keys(metadata.reclaim_claim.resource_scope)) = ['access_space_uuid', 'account_uuid', 'actor_uuid', 'session_uuid', 'workspace_id']
        AND metadata.reclaim_claim.claimant_uuid = <string>reclaim_claimant_uuid
        AND metadata.reclaim_claim.kill_operation_uuid = <string>reclaim_kill_operation_uuid
        AND metadata.reclaim_claim.generation = reclaim_generation
        AND metadata.reclaim_claim.resource_scope.account_uuid = owner_account_id
        AND metadata.reclaim_claim.resource_scope.actor_uuid = actor_principal_id
        AND metadata.reclaim_claim.resource_scope.session_uuid = authenticated_session_id
        AND metadata.reclaim_claim.resource_scope.access_space_uuid = access_space_id
        AND metadata.reclaim_claim.resource_scope.workspace_id = workspace_id
        AND (stop_reason != 'kill_succeeded_pending_stop' OR (
            array::sort(object::keys(metadata.reclaim_pending_stop)) = ['claimant_uuid', 'exit_code', 'generation', 'kill_operation_uuid', 'stop_reason']
            AND metadata.reclaim_pending_stop.claimant_uuid = <string>reclaim_claimant_uuid
            AND metadata.reclaim_pending_stop.kill_operation_uuid = <string>reclaim_kill_operation_uuid
            AND metadata.reclaim_pending_stop.generation = reclaim_generation
            AND metadata.reclaim_pending_stop.stop_reason = 'reclaim'
            AND metadata.reclaim_pending_stop.exit_code != NONE))))
        ORDER BY process_uuid
    )
    AND (stop_reason = NONE OR stop_reason = 'kill_succeeded_pending_stop'
        OR (stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress']
            AND reclaim_lease_expires_at_unix_ms < $now_unix_ms))
RETURN AFTER;
"#;

const RENEW_CLAIM: &str = r#"
UPDATE kernel_process_lifecycle SET
    reclaim_claimed_at_unix_ms = $now_unix_ms,
    reclaim_lease_expires_at_unix_ms = $lease_expires_at_unix_ms,
    metadata.reclaim_claim.claimed_at_unix_ms = $now_unix_ms,
    metadata.reclaim_claim.lease_expires_at_unix_ms = $lease_expires_at_unix_ms
WHERE process_uuid = $process_uuid AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND parent_session_id = $parent_session_id
    AND sandbox_adapter_id = $sandbox_adapter_id AND sandbox_adapter_id != NONE
    AND sandbox_internal_id = $sandbox_internal_id
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_lease_schema_id = $owner_lease_schema_id
    AND owner_lease_protocol = $owner_lease_protocol
    AND owner_lease_address = $owner_lease_address
    AND owner_lease_port = $owner_lease_port
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
    AND reclaim_state = IF stop_reason = 'reclaim_claimed' { 'claimed' } ELSE IF stop_reason = 'reclaim_kill_in_progress' { 'kill_in_progress' } ELSE { 'kill_succeeded_pending_stop' }
    AND stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress', 'kill_succeeded_pending_stop']
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
RETURN AFTER;
"#;

const MARK_KILL_STARTED: &str = r#"
UPDATE kernel_process_lifecycle SET
    stop_reason = 'reclaim_kill_in_progress',
    reclaim_state = 'kill_in_progress',
    metadata.reclaim_last_kill_operation = {
        kill_operation_uuid: <string>$kill_operation_uuid,
        status: 'in_progress',
        recorded_at_unix_ms: $now_unix_ms
    }
WHERE process_uuid = $process_uuid AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND parent_session_id = $parent_session_id
    AND sandbox_adapter_id = $sandbox_adapter_id AND sandbox_adapter_id != NONE
    AND sandbox_internal_id = $sandbox_internal_id
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_lease_schema_id = $owner_lease_schema_id
    AND owner_lease_protocol = $owner_lease_protocol
    AND owner_lease_address = $owner_lease_address
    AND owner_lease_port = $owner_lease_port
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
    AND reclaim_state = IF stop_reason = 'reclaim_claimed' { 'claimed' } ELSE IF stop_reason = 'reclaim_kill_in_progress' { 'kill_in_progress' } ELSE { 'kill_succeeded_pending_stop' }
    AND stop_reason = 'reclaim_claimed'
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
RETURN AFTER;
"#;

// Both statements that record a succeeded kill follow a proven end. `end_proven` tells their rows
// from those of older builds, which recorded a kill also when its end was unknown.
const MARK_KILL_SUCCEEDED: &str = r#"
UPDATE kernel_process_lifecycle SET
    stop_reason = 'kill_succeeded_pending_stop',
    reclaim_state = 'kill_succeeded_pending_stop',
    metadata = object::extend($metadata, {
        reclaim_last_kill_operation: object::extend($metadata.reclaim_last_kill_operation, {
            end_proven: true
        })
    })
WHERE process_uuid = $process_uuid AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND parent_session_id = $parent_session_id
    AND sandbox_adapter_id = $sandbox_adapter_id AND sandbox_adapter_id != NONE
    AND sandbox_internal_id = $sandbox_internal_id
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_lease_schema_id = $owner_lease_schema_id
    AND owner_lease_protocol = $owner_lease_protocol
    AND owner_lease_address = $owner_lease_address
    AND owner_lease_port = $owner_lease_port
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
    AND reclaim_state = IF stop_reason = 'reclaim_claimed' { 'claimed' } ELSE IF stop_reason = 'reclaim_kill_in_progress' { 'kill_in_progress' } ELSE { 'kill_succeeded_pending_stop' }
    AND stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress']
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
RETURN AFTER;
"#;

const RELEASE_CLAIM: &str = r#"
UPDATE kernel_process_lifecycle SET
    metadata.reclaim_last_kill_operation = {
        kill_operation_uuid: <string>$kill_operation_uuid,
        status: IF stop_reason = 'reclaim_kill_in_progress' { 'failed' } ELSE { 'not_started' },
        recorded_at_unix_ms: $now_unix_ms
    },
    metadata.reclaim_claim = NONE,
    stop_reason = NONE,
    reclaim_state = NONE,
    reclaim_claimant_uuid = NONE,
    reclaim_kill_operation_uuid = NONE,
    reclaim_claimed_at_unix_ms = NONE,
    reclaim_lease_expires_at_unix_ms = NONE
WHERE process_uuid = $process_uuid AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND parent_session_id = $parent_session_id
    AND sandbox_adapter_id = $sandbox_adapter_id AND sandbox_adapter_id != NONE
    AND sandbox_internal_id = $sandbox_internal_id
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_lease_schema_id = $owner_lease_schema_id
    AND owner_lease_protocol = $owner_lease_protocol
    AND owner_lease_address = $owner_lease_address
    AND owner_lease_port = $owner_lease_port
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
    AND reclaim_state = IF stop_reason = 'reclaim_claimed' { 'claimed' } ELSE IF stop_reason = 'reclaim_kill_in_progress' { 'kill_in_progress' } ELSE { 'kill_succeeded_pending_stop' }
    AND stop_reason IN ['reclaim_claimed', 'reclaim_kill_in_progress']
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
RETURN AFTER;
"#;

const RESOLVE_KILL_SUCCEEDED: &str = r#"
UPDATE kernel_process_lifecycle SET
    stop_reason = 'kill_succeeded_pending_stop',
    reclaim_state = 'kill_succeeded_pending_stop',
    metadata = object::extend($metadata, {
        reclaim_last_kill_operation: object::extend($metadata.reclaim_last_kill_operation, {
            end_proven: true,
            recorded_at_unix_ms: $now_unix_ms
        })
    })
WHERE process_uuid = $process_uuid AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND parent_session_id = $parent_session_id
    AND sandbox_adapter_id = $sandbox_adapter_id AND sandbox_adapter_id != NONE
    AND sandbox_internal_id = $sandbox_internal_id
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_lease_schema_id = $owner_lease_schema_id
    AND owner_lease_protocol = $owner_lease_protocol
    AND owner_lease_address = $owner_lease_address
    AND owner_lease_port = $owner_lease_port
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
    AND reclaim_state = IF stop_reason = 'reclaim_claimed' { 'claimed' } ELSE IF stop_reason = 'reclaim_kill_in_progress' { 'kill_in_progress' } ELSE { 'kill_succeeded_pending_stop' }
    AND stop_reason = 'reclaim_kill_in_progress'
    AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE parent_session_id = $parent_session_id AND stopped_at = NONE AND sandbox_adapter_id != NONE
            AND metadata.palmistry_original_start_hash = NONE
            AND owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
            AND (($excluded_owner_runtime_instance_id != NONE
                AND (owner_runtime_instance_id = NONE OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id))
                OR ($excluded_owner_runtime_instance_id = NONE
                    AND owner_runtime_instance_id = $owner_runtime_instance_id AND owner_host_scope_id = $owner_host_scope_id))
        ORDER BY process_uuid
    )
RETURN AFTER;
"#;

const RESOLVE_KILL_RELEASED: &str = r#"
UPDATE kernel_process_lifecycle SET
    metadata.reclaim_last_kill_operation.status = $resolution_status,
    metadata.reclaim_last_kill_operation.recorded_at_unix_ms = $now_unix_ms,
    metadata.reclaim_claim = NONE,
    stop_reason = NONE,
    reclaim_state = NONE,
    reclaim_claimant_uuid = NONE,
    reclaim_kill_operation_uuid = NONE,
    reclaim_claimed_at_unix_ms = NONE,
    reclaim_lease_expires_at_unix_ms = NONE
WHERE process_uuid = $process_uuid AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND parent_session_id = $parent_session_id
    AND sandbox_adapter_id = $sandbox_adapter_id AND sandbox_adapter_id != NONE
    AND sandbox_internal_id = $sandbox_internal_id
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_lease_schema_id = $owner_lease_schema_id
    AND owner_lease_protocol = $owner_lease_protocol
    AND owner_lease_address = $owner_lease_address
    AND owner_lease_port = $owner_lease_port
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
    AND reclaim_claimant_uuid = $claimant_uuid
    AND reclaim_generation = $generation
    AND metadata.reclaim_claim = $claim_metadata
    AND reclaim_state = IF stop_reason = 'reclaim_claimed' { 'claimed' } ELSE IF stop_reason = 'reclaim_kill_in_progress' { 'kill_in_progress' } ELSE { 'kill_succeeded_pending_stop' }
    AND stop_reason = 'reclaim_kill_in_progress'
    AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE parent_session_id = $parent_session_id AND stopped_at = NONE AND sandbox_adapter_id != NONE
            AND metadata.palmistry_original_start_hash = NONE
            AND owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
            AND (($excluded_owner_runtime_instance_id != NONE
                AND (owner_runtime_instance_id = NONE OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id))
                OR ($excluded_owner_runtime_instance_id = NONE
                    AND owner_runtime_instance_id = $owner_runtime_instance_id AND owner_host_scope_id = $owner_host_scope_id))
        ORDER BY process_uuid
    )
RETURN AFTER;
"#;

const IN_PROGRESS_FOR_SESSION: &str = r#"
SELECT process_uuid, started_at, owner_account_id, actor_principal_id,
    authenticated_session_id, access_space_id, workspace_id,
    reclaim_kill_operation_uuid FROM kernel_process_lifecycle
WHERE parent_session_id = $session_id AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND (owner_runtime_instance_id = NONE
        OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id)
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE parent_session_id = $session_id AND stopped_at = NONE
            AND sandbox_adapter_id != NONE
            AND metadata.palmistry_original_start_hash = NONE
            AND owner_account_id = $owner_account_id
            AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id
            AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
            AND (owner_runtime_instance_id = NONE
                OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id)
        ORDER BY process_uuid
    )
    AND stop_reason = 'reclaim_kill_in_progress'
ORDER BY started_at, process_uuid LIMIT $limit;
"#;

const IN_PROGRESS_FOR_STALE_OWNER: &str = r#"
SELECT process_uuid, started_at, owner_account_id, actor_principal_id,
    authenticated_session_id, access_space_id, workspace_id,
    reclaim_kill_operation_uuid FROM kernel_process_lifecycle
WHERE parent_session_id = $session_id AND stopped_at = NONE
    AND sandbox_adapter_id != NONE
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE parent_session_id = $session_id AND stopped_at = NONE
            AND sandbox_adapter_id != NONE
            AND metadata.palmistry_original_start_hash = NONE
            AND owner_runtime_instance_id = $owner_runtime_instance_id
            AND owner_host_scope_id = $owner_host_scope_id
            AND owner_account_id = $owner_account_id
            AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id
            AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
        ORDER BY process_uuid
    )
    AND stop_reason = 'reclaim_kill_in_progress'
ORDER BY started_at, process_uuid LIMIT $limit;
"#;

const RECOVERY_CLAIM_FOR_SESSION: &str = r#"
SELECT * FROM kernel_process_lifecycle
WHERE parent_session_id = $session_id AND stopped_at = NONE
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND (owner_runtime_instance_id = NONE
        OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id)
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE parent_session_id = $session_id AND stopped_at = NONE
            AND sandbox_adapter_id != NONE
            AND metadata.palmistry_original_start_hash = NONE
            AND owner_account_id = $owner_account_id
            AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id
            AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
            AND (owner_runtime_instance_id = NONE
                OR owner_runtime_instance_id != $excluded_owner_runtime_instance_id)
        ORDER BY process_uuid
    )
    AND process_uuid = $process_uuid AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress'
    AND reclaim_claimant_uuid != NONE AND reclaim_generation > 0
    AND reclaim_claimed_at_unix_ms != NONE AND reclaim_lease_expires_at_unix_ms != NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
ORDER BY started_at, process_uuid LIMIT 2;
"#;

const RECOVERY_CLAIM_FOR_STALE_OWNER: &str = r#"
SELECT * FROM kernel_process_lifecycle
WHERE parent_session_id = $session_id AND stopped_at = NONE
    AND sandbox_adapter_id != NONE
    AND owner_runtime_instance_id = $owner_runtime_instance_id
    AND owner_host_scope_id = $owner_host_scope_id
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
    AND process_uuid IN $authorized_process_uuids
    AND $authorized_process_uuids = (
        SELECT VALUE process_uuid FROM kernel_process_lifecycle
        WHERE parent_session_id = $session_id AND stopped_at = NONE
            AND sandbox_adapter_id != NONE
            AND metadata.palmistry_original_start_hash = NONE
            AND owner_runtime_instance_id = $owner_runtime_instance_id
            AND owner_host_scope_id = $owner_host_scope_id
            AND owner_account_id = $owner_account_id
            AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id
            AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id
        ORDER BY process_uuid
    )
    AND process_uuid = $process_uuid AND reclaim_kill_operation_uuid = $kill_operation_uuid
    AND stop_reason = 'reclaim_kill_in_progress' AND reclaim_state = 'kill_in_progress'
    AND reclaim_claimant_uuid != NONE AND reclaim_generation > 0
    AND reclaim_claimed_at_unix_ms != NONE AND reclaim_lease_expires_at_unix_ms != NONE
    AND metadata.__handshake_internal_reclaim_receipt_v1 = NONE
    AND metadata.__handshake_internal_reclaim_durable_receipt_v1 = NONE
ORDER BY started_at, process_uuid LIMIT 2;
"#;

/// Without the rows of adopted watchers: such a watcher outlives the backend on purpose. One without a complete scope
/// stays in the list as an error.
const RESTART_LIFECYCLE_ROWS: &str = r#"
SELECT process_uuid, parent_session_id, sandbox_adapter_id, owner_runtime_instance_id,
    owner_host_scope_id, owner_lease_schema_id, owner_lease_protocol,
    owner_lease_address, owner_lease_port, owner_account_id,
    actor_principal_id, authenticated_session_id, access_space_id, workspace_id
FROM kernel_process_lifecycle
WHERE stopped_at = NONE
    AND ((parent_session_id != NONE AND sandbox_adapter_id != NONE)
        OR owner_runtime_instance_id != NONE)
    AND (($complete_scope = true
            AND (sandbox_adapter_id != 'palmistry_watcher' OR metadata.palmistry_original_start_hash = NONE)
            AND owner_account_id != NONE
            AND actor_principal_id != NONE
            AND authenticated_session_id != NONE
            AND access_space_id != NONE
            AND workspace_id != NONE)
        OR ($complete_scope = false
            AND (owner_account_id = NONE
                OR actor_principal_id = NONE
                OR authenticated_session_id = NONE
                OR access_space_id = NONE
                OR workspace_id = NONE)))
ORDER BY parent_session_id, owner_runtime_instance_id;
"#;

/// Open rows of another runtime instance on this host that no adapter owns, with or without a
/// session: the row of a loaded model has none. `ran_inside_its_runtime` decides afterwards.
const OPEN_ADAPTERLESS_ROWS: &str = r#"
SELECT process_uuid, os_pid, parent_session_id, parent_process_id, sandbox_adapter_id,
    sandbox_internal_id, engine_kind, started_at, stopped_at, exit_code, stop_reason,
    model_artifact_sha256, work_profile_id, owner_role, owner_wp, role_id, wp_id, mt_id,
    owner_runtime_instance_id, owner_host_scope_id, owner_lease_schema_id,
    owner_lease_protocol, owner_lease_address, owner_lease_port, owner_account_id,
    actor_principal_id, authenticated_session_id, access_space_id, workspace_id,
    sandbox_capabilities_snapshot, metadata, reclaim_claimant_uuid,
    reclaim_kill_operation_uuid, reclaim_generation, reclaim_claimed_at_unix_ms,
    reclaim_lease_expires_at_unix_ms
FROM kernel_process_lifecycle
WHERE stopped_at = NONE AND stop_reason = NONE AND sandbox_adapter_id = NONE
    AND owner_runtime_instance_id != NONE
    AND owner_runtime_instance_id != $runtime_instance_id
    AND owner_host_scope_id = $host_scope_id
    AND owner_lease_schema_id = $lease_schema_id
    AND owner_lease_protocol = $lease_protocol
    AND owner_account_id != NONE AND actor_principal_id != NONE
    AND authenticated_session_id != NONE AND access_space_id != NONE
    AND workspace_id != NONE
ORDER BY started_at, process_uuid;
"#;

/// Open rows of the adopted crash watchers of one host, whoever connected them. The mark is the one that
/// [`RESTART_LIFECYCLE_ROWS`] leaves out.
const OPEN_ADOPTED_WATCHERS: &str = r#"
SELECT process_uuid, os_pid, parent_session_id, parent_process_id, sandbox_adapter_id,
    sandbox_internal_id, engine_kind, started_at, stopped_at, exit_code, stop_reason,
    model_artifact_sha256, work_profile_id, owner_role, owner_wp, role_id, wp_id, mt_id,
    owner_runtime_instance_id, owner_host_scope_id, owner_lease_schema_id,
    owner_lease_protocol, owner_lease_address, owner_lease_port, owner_account_id,
    actor_principal_id, authenticated_session_id, access_space_id, workspace_id,
    sandbox_capabilities_snapshot, metadata, reclaim_claimant_uuid,
    reclaim_kill_operation_uuid, reclaim_generation, reclaim_claimed_at_unix_ms,
    reclaim_lease_expires_at_unix_ms
FROM kernel_process_lifecycle
WHERE stopped_at = NONE AND sandbox_adapter_id = 'palmistry_watcher'
    AND metadata.palmistry_original_start_hash != NONE
    AND owner_host_scope_id = $host_scope_id
ORDER BY started_at, process_uuid;
"#;

/// The lane a supervision read asks for. The five ids and the kind belong to the key of the record.
const LANE_RECORD_FOR_SUPERVISION: &str = r#"
SELECT record_json FROM model_lane_authority
WHERE record_kind = 'lane' AND aggregate_id = $lane_id
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
LIMIT 2;
"#;

/// The stored ends of the other processes that the same program started for the same session.
const SIBLING_STOPS: &str = r#"
SELECT started_at, stopped_at, exit_code, stop_reason FROM kernel_process_lifecycle
WHERE owner_runtime_instance_id = $runtime_instance_id
    AND owner_host_scope_id = $host_scope_id
    AND process_uuid != $process_uuid
    AND sandbox_adapter_id NOT IN $watcher_adapters
    AND (metadata.instance_id = $instance
        OR metadata.session_id = $instance
        OR parent_process_id = $process_uuid);
"#;

/// Every descriptor of the runtime instances before `$before`, of all hosts, so that two descriptors of one instance are
/// seen together.
const OWNER_DESCRIPTORS_BEFORE: &str = r#"
SELECT owner_runtime_instance_id, owner_host_scope_id, owner_lease_schema_id,
    owner_lease_protocol, owner_lease_address, owner_lease_port
FROM kernel_process_lifecycle
WHERE owner_runtime_instance_id != NONE
    AND owner_runtime_instance_id < $before
    AND owner_runtime_instance_id != $own_instance_id
GROUP BY owner_runtime_instance_id, owner_host_scope_id, owner_lease_schema_id,
    owner_lease_protocol, owner_lease_address, owner_lease_port
ORDER BY owner_runtime_instance_id DESC
LIMIT $row_limit;
"#;

/// The table and what reads it are in `model_lane_schema.surql`.
const SEEN_DEAD_BETWEEN: &str = r#"
SELECT VALUE runtime_instance_id FROM wp012_runtime_instance_seen_dead
WHERE id >= type::record('wp012_runtime_instance_seen_dead', $oldest)
    AND id <= type::record('wp012_runtime_instance_seen_dead', $newest);
"#;

const RECORD_SEEN_DEAD_OWNERS: &str = r#"
FOR $owner IN $owners {
    LET $seen = type::record('wp012_runtime_instance_seen_dead', $owner.runtime_instance_id);
    IF !record::exists($seen) {
        CREATE $seen CONTENT {
            runtime_instance_id: type::uuid($owner.runtime_instance_id),
            host_scope_sha256: crypto::sha256($owner.host_scope_id),
            proof: 'loopback_lease_free_twice'
        };
    };
};
"#;

/// Without the rows of adopted watchers, as in [`RESTART_LIFECYCLE_ROWS`].
const STALE_LIFECYCLE_ROWS: &str = r#"
SELECT process_uuid, parent_session_id, owner_runtime_instance_id,
    owner_host_scope_id, owner_account_id, actor_principal_id,
    authenticated_session_id, access_space_id, workspace_id
FROM kernel_process_lifecycle
WHERE stopped_at = NONE AND sandbox_adapter_id != NONE
    AND parent_session_id != NONE
    AND (($complete_scope = true
            AND (sandbox_adapter_id != 'palmistry_watcher' OR metadata.palmistry_original_start_hash = NONE)
            AND owner_account_id != NONE
            AND actor_principal_id != NONE
            AND authenticated_session_id != NONE
            AND access_space_id != NONE
            AND workspace_id != NONE)
        OR ($complete_scope = false
            AND (owner_account_id = NONE
                OR actor_principal_id = NONE
                OR authenticated_session_id = NONE
                OR access_space_id = NONE
                OR workspace_id = NONE)))
ORDER BY parent_session_id, process_uuid;
"#;

const MODEL_LANE_AUTHORITY_ROWS_FOR_SCOPE: &str = r#"
SELECT record_json, event_seq, owner_account_id, actor_principal_id,
    authenticated_session_id, access_space_id, workspace_id
FROM model_lane_authority
WHERE record_kind = 'lane'
    AND owner_account_id = $owner_account_id
    AND actor_principal_id = $actor_principal_id
    AND authenticated_session_id = $authenticated_session_id
    AND access_space_id = $access_space_id
    AND workspace_id = $workspace_id
ORDER BY event_seq DESC;
"#;

#[async_trait]
impl ProcessLedgerStore for SurrealProcessLedgerStore {
    async fn preflight(&self) -> Result<(), ProcessLedgerError> {
        bootstrap_process_ledger_schema(&self.storage)
            .await
            .map_err(|error| ProcessLedgerError::Store(error.to_string()))
    }

    /// The conversion `write_batch` starts with, so both apply one rule.
    fn row_admission(&self) -> RowAdmissionCheck {
        Arc::new(|event: &LedgerEvent| LifecycleRow::try_from(event).map(|_| ()))
    }

    async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
        if events.is_empty() {
            return Ok(());
        }

        let mut items: Vec<BatchApplyItem> = Vec::with_capacity(events.len());
        let mut expected_final_rows: Vec<ExpectedLifecycleRow> = Vec::new();
        let mut unended_starts: HashMap<Uuid, Vec<usize>> = HashMap::new();
        for (index, event) in events.iter().enumerate() {
            let kind = event.kind();
            let process_uuid = event.process_uuid();
            let incoming = LifecycleRow::try_from(event)?;
            let mut payload = event.sampled_payload();
            payload
                .as_object_mut()
                .ok_or_else(|| {
                    ProcessLedgerError::Event(
                        "ProcessLedger EventLedger payload must be an object".to_owned(),
                    )
                })?
                .insert(
                    "runtime_owner".to_owned(),
                    process_runtime_owner_payload(event)?,
                );
            let payload_bytes = serde_json::to_vec(&payload)
                .map_err(|error| ProcessLedgerError::Event(error.to_string()))?;
            let record = RecordId::new(PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string());
            let event_id = format!(
                "process-lifecycle-{process_uuid}-{}",
                kind.as_str().to_lowercase()
            );
            let event_record = RecordId::new("kernel_event_ledger", event_id.clone());
            let verification_mismatch_marker = format!(
                "PROCESS_LEDGER_VERIFICATION_MISMATCH:{index}:{process_uuid}:{}",
                kind.as_str()
            );
            let is_start = kind == LedgerEventKind::Start;
            let mut batch_stop = None;
            if is_start {
                unended_starts.entry(process_uuid).or_default().push(index);
            } else if let Some(starts) = unended_starts.remove(&process_uuid) {
                for start in starts {
                    items[start].batch_stop = Some(incoming.clone());
                }
                batch_stop = Some(incoming.clone());
            }
            let item = BatchApplyItem {
                record: record.clone(),
                incoming: incoming.clone(),
                is_start,
                batch_stop,
                event_record: event_record.clone(),
                event_id,
                event_type: format!("PROCESS_{}", kind.as_str()),
                idempotency_key: format!("process-lifecycle:{process_uuid}:{}", kind.as_str()),
                task_run_id: event
                    .parent_session_id()
                    .unwrap_or("process-ledger")
                    .to_owned(),
                session_run_id: event
                    .parent_session_id()
                    .unwrap_or("process-ledger")
                    .to_owned(),
                actor_id: event.owner_role().to_owned(),
                payload_hash: format!("{:x}", Sha256::digest(payload_bytes)),
                event_payload: payload,
                identity_conflict_marker: format!(
                    "PROCESS_LEDGER_IDENTITY_CONFLICT:{index}:{process_uuid}:{}",
                    kind.as_str()
                ),
                verification_mismatch_marker: verification_mismatch_marker.clone(),
            };

            if let Some(expected) = expected_final_rows
                .iter_mut()
                .find(|expected| expected.incoming.process_uuid == process_uuid)
            {
                expected.incoming = incoming;
                expected.event_record = event_record;
                expected.verification_mismatch_marker = verification_mismatch_marker;
            } else {
                expected_final_rows.push(ExpectedLifecycleRow {
                    record,
                    incoming,
                    event_record,
                    verification_mismatch_marker,
                });
            }
            items.push(item);
        }

        let expected_count = i64::try_from(items.len()).map_err(|_| {
            ProcessLedgerError::Store("Surreal ProcessLedger batch is too large".to_owned())
        })?;
        let bindings = BatchApplyBindings {
            items,
            expected_final_rows,
        };
        let result = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<i64, _>(APPLY_EVENT_BATCH, bindings, 3)
                        .await
                })
            })
            .await;
        let counts = match result {
            Ok(counts) => counts,
            Err(error) => {
                let message = error.to_string();
                for (index, event) in events.iter().enumerate() {
                    let marker = format!(
                        "PROCESS_LEDGER_IDENTITY_CONFLICT:{index}:{}:{}",
                        event.process_uuid(),
                        event.kind().as_str()
                    );
                    if message.contains(&marker) {
                        return Err(match event {
                            LedgerEvent::Start(start) => {
                                ProcessLedgerError::StartIdentityConflict {
                                    process_uuid: start.process_uuid,
                                    conflicting_start: Box::new(start.clone()),
                                }
                            }
                            LedgerEvent::Stop(stop) => ProcessLedgerError::StopIdentityConflict {
                                process_uuid: stop.process_uuid,
                                conflicting_stop: Box::new(stop.clone()),
                            },
                        });
                    }
                }
                return Err(ProcessLedgerError::Store(message));
            }
        };
        if counts.as_slice() != [expected_count] {
            return Err(ProcessLedgerError::Store(format!(
                "invalid Surreal ProcessLedger batch acknowledgement: {counts:?}"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl ScopedReclaimProcessStore for SurrealProcessLedgerStore {
    async fn active_processes_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
    ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError> {
        self.claim_rows(
            CLAIM_SESSION,
            Self::claim_bindings(
                resource_scope,
                session_id,
                Uuid::nil(),
                Uuid::nil(),
                "",
                Uuid::nil(),
                Vec::new(),
            ),
        )
        .await
    }

    async fn active_process_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        process_uuid: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
        Ok(self
            .claim_rows(
                CLAIM_SESSION_PROCESS,
                Self::claim_bindings(
                    resource_scope,
                    session_id,
                    process_uuid,
                    Uuid::nil(),
                    "",
                    Uuid::nil(),
                    Vec::new(),
                ),
            )
            .await?
            .into_iter()
            .next())
    }

    async fn active_owned_process(
        &self,
        resource_scope: &ReclaimResourceScope,
        process_uuid: Uuid,
        owner_runtime_instance_id: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
        Ok(self
            .claim_rows(
                CLAIM_OWNED_PROCESS,
                Self::claim_bindings(
                    resource_scope,
                    "",
                    process_uuid,
                    owner_runtime_instance_id,
                    "",
                    Uuid::nil(),
                    Vec::new(),
                ),
            )
            .await?
            .into_iter()
            .next())
    }

    async fn active_foreign_owner_processes_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
    ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError> {
        self.claim_rows(
            CLAIM_FOREIGN_SESSION,
            Self::claim_bindings(
                resource_scope,
                session_id,
                Uuid::nil(),
                Uuid::nil(),
                "",
                excluded_owner_runtime_instance_id,
                authorized_process_uuids.to_vec(),
            ),
        )
        .await
    }

    async fn active_stale_owned_processes_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
    ) -> Result<Vec<ScopedReclaimableProcess>, ProcessLedgerError> {
        self.claim_rows(
            CLAIM_STALE_OWNED_SESSION,
            Self::claim_bindings(
                resource_scope,
                session_id,
                Uuid::nil(),
                owner_runtime_instance_id,
                owner_host_scope_id,
                Uuid::nil(),
                authorized_process_uuids.to_vec(),
            ),
        )
        .await
    }

    async fn renew_reclaim_claim(
        &self,
        process: &ScopedReclaimableProcess,
        claim: &ReclaimClaim,
    ) -> Result<ReclaimClaim, ProcessLedgerError> {
        let process_uuid = process.process_uuid;
        let row = self
            .fenced_update(
                RENEW_CLAIM,
                Self::fence_bindings(process, claim, Value::Null, "")?,
                format!("reclaim claim ownership lost while renewing process {process_uuid}"),
            )
            .await?;
        Ok(ReclaimClaim {
            resource_scope: claim.resource_scope.clone(),
            claimant_uuid: claim.claimant_uuid,
            kill_operation_uuid: claim.kill_operation_uuid,
            generation: claim.generation,
            claimed_at_unix_ms: row.reclaim_claimed_at_unix_ms.ok_or_else(|| {
                ProcessLedgerError::Store(
                    "renewed Surreal reclaim claim has no claim time".to_owned(),
                )
            })?,
            lease_expires_at_unix_ms: row.reclaim_lease_expires_at_unix_ms.ok_or_else(|| {
                ProcessLedgerError::Store(
                    "renewed Surreal reclaim claim has no lease expiry".to_owned(),
                )
            })?,
        })
    }

    async fn mark_reclaim_kill_started(
        &self,
        process: &ScopedReclaimableProcess,
        claim: &ReclaimClaim,
    ) -> Result<(), ProcessLedgerError> {
        let process_uuid = process.process_uuid;
        self.fenced_update(
            MARK_KILL_STARTED,
            Self::fence_bindings(process, claim, Value::Null, "")?,
            format!("reclaim kill-start fence lost ownership for process_uuid {process_uuid}"),
        )
        .await?;
        Ok(())
    }

    async fn mark_reclaim_kill_succeeded(
        &self,
        process: &ScopedReclaimableProcess,
        stop: &ProcessStop,
        claim: &ReclaimClaim,
    ) -> Result<(), ProcessLedgerError> {
        if stop.process_uuid != process.process_uuid
            || stop.runtime_owner != process.runtime_owner
            || scoped_reclaim_stop_claim(stop)?.as_ref() != Some(claim)
        {
            return Err(ProcessLedgerError::Store(
                "pending STOP differs from original claim or runtime owner".to_owned(),
            ));
        }
        self.fenced_update(
            MARK_KILL_SUCCEEDED,
            Self::fence_bindings(process, claim, stop.metadata_jsonb.clone(), "succeeded")?,
            format!(
                "reclaim claim ownership lost before pending STOP for process {}",
                stop.process_uuid
            ),
        )
        .await?;
        Ok(())
    }

    async fn release_reclaim_claim(
        &self,
        process: &ScopedReclaimableProcess,
        claim: &ReclaimClaim,
    ) -> Result<(), ProcessLedgerError> {
        let process_uuid = process.process_uuid;
        self.fenced_update(
            RELEASE_CLAIM,
            Self::fence_bindings(process, claim, Value::Null, "")?,
            format!("failed to release open reclaim claim for process {process_uuid}"),
        )
        .await?;
        Ok(())
    }

    async fn resolve_reclaim_kill_operation(
        &self,
        process: &ScopedReclaimableProcess,
        authorized_process_uuids: &[Uuid],
        excluded_owner_runtime_instance_id: Option<Uuid>,
        status: ReclaimKillOperationStatus,
    ) -> Result<(), ProcessLedgerError> {
        let resolution_status = match status {
            ReclaimKillOperationStatus::Succeeded => "succeeded",
            ReclaimKillOperationStatus::Failed => "failed",
            ReclaimKillOperationStatus::NotStarted => "not_started",
            ReclaimKillOperationStatus::InProgress | ReclaimKillOperationStatus::Unknown => {
                return Err(ProcessLedgerError::InvalidConfig(
                    "non-terminal kill-operation evidence must remain open and cannot mutate recovery state".to_owned(),
                ));
            }
        };
        let process_uuid = process.process_uuid;
        let kill_operation_uuid = process.reclaim_claim.kill_operation_uuid;
        let statement = if status == ReclaimKillOperationStatus::Succeeded {
            RESOLVE_KILL_SUCCEEDED
        } else {
            RESOLVE_KILL_RELEASED
        };
        let metadata = if status == ReclaimKillOperationStatus::Succeeded {
            let stop = process.reclaim_stop(-1);
            if stop.runtime_owner != process.runtime_owner
                || scoped_reclaim_stop_claim(&stop)?.as_ref() != Some(&process.reclaim_claim)
            {
                return Err(ProcessLedgerError::Store(
                    "recovered STOP differs from original owner or claim".to_owned(),
                ));
            }
            stop.metadata_jsonb
        } else {
            Value::Null
        };
        let mut bindings =
            Self::fence_bindings(process, &process.reclaim_claim, metadata, resolution_status)?;
        bindings.authorized_process_uuids = authorized_process_uuids.to_vec();
        bindings.authorized_process_uuids.sort_unstable();
        if !bindings
            .authorized_process_uuids
            .contains(&process.process_uuid)
            || (excluded_owner_runtime_instance_id.is_none() && process.runtime_owner.is_none())
        {
            return Err(ProcessLedgerError::Store(
                "recovery resolution lacks original authorized process set or stale owner"
                    .to_owned(),
            ));
        }
        bindings.excluded_owner_runtime_instance_id = excluded_owner_runtime_instance_id;
        self.fenced_update(
            statement,
            bindings,
            format!(
                "reclaim kill-operation resolution did not match process_uuid {process_uuid} operation {kill_operation_uuid}"
            ),
        ).await?;
        Ok(())
    }

    async fn claimed_recovery_process_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
        self.claimed_recovery_row(
            RECOVERY_CLAIM_FOR_SESSION,
            resource_scope,
            session_id,
            Some(excluded_owner_runtime_instance_id),
            None,
            authorized_process_uuids,
            process_uuid,
            kill_operation_uuid,
        )
        .await
    }

    async fn claimed_recovery_process_for_stale_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
        process_uuid: Uuid,
        kill_operation_uuid: Uuid,
    ) -> Result<Option<ScopedReclaimableProcess>, ProcessLedgerError> {
        self.claimed_recovery_row(
            RECOVERY_CLAIM_FOR_STALE_OWNER,
            resource_scope,
            session_id,
            None,
            Some((owner_runtime_instance_id, owner_host_scope_id)),
            authorized_process_uuids,
            process_uuid,
            kill_operation_uuid,
        )
        .await
    }

    async fn in_progress_kill_operations_for_session(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        excluded_owner_runtime_instance_id: Uuid,
        authorized_process_uuids: &[Uuid],
        limit: usize,
    ) -> Result<Vec<ReclaimKillOperationCandidate>, ProcessLedgerError> {
        self.recovery_rows(
            IN_PROGRESS_FOR_SESSION,
            resource_scope,
            session_id,
            excluded_owner_runtime_instance_id,
            Uuid::nil(),
            "",
            authorized_process_uuids.to_vec(),
            limit,
        )
        .await
    }

    async fn in_progress_kill_operations_for_stale_owner(
        &self,
        resource_scope: &ReclaimResourceScope,
        session_id: &str,
        owner_runtime_instance_id: Uuid,
        owner_host_scope_id: &str,
        authorized_process_uuids: &[Uuid],
        limit: usize,
    ) -> Result<Vec<ReclaimKillOperationCandidate>, ProcessLedgerError> {
        self.recovery_rows(
            IN_PROGRESS_FOR_STALE_OWNER,
            resource_scope,
            session_id,
            Uuid::nil(),
            owner_runtime_instance_id,
            owner_host_scope_id,
            authorized_process_uuids.to_vec(),
            limit,
        )
        .await
    }
}

fn scoped_reclaim_stop_claim(
    stop: &ProcessStop,
) -> Result<Option<ReclaimClaim>, ProcessLedgerError> {
    let metadata = stop.metadata_jsonb.as_object().ok_or_else(|| {
        ProcessLedgerError::Store("scoped STOP metadata is not an object".to_owned())
    })?;
    let invalid = || {
        ProcessLedgerError::Store(format!(
            "invalid scoped reclaim STOP attribution for process {}",
            stop.process_uuid
        ))
    };
    if stop.reclaim_claimed_at.is_some()
        || stop.reclaim_expected_reason.is_some()
        || stop.reclaim_expected_killed_reason.is_some()
        || metadata.contains_key("__handshake_internal_reclaim_receipt_v1")
        || metadata.contains_key("__handshake_internal_reclaim_durable_receipt_v1")
        || stop.stop_reason.as_deref().is_some_and(|reason| {
            reason.starts_with("reclaim_claimed:") || reason.starts_with("reclaim_killed:")
        })
    {
        return Err(invalid());
    }
    let claim_json = metadata.get("reclaim_claim");
    let pending = metadata.get("reclaim_pending_stop");
    if claim_json.is_none()
        && pending.is_none()
        && !metadata.contains_key("reclaim_last_kill_operation")
        && !matches!(
            stop.stop_reason.as_deref(),
            Some(
                "reclaim"
                    | "reclaim_claimed"
                    | "reclaim_kill_in_progress"
                    | "kill_succeeded_pending_stop"
            )
        )
    {
        return Ok(None);
    }
    if stop.stop_reason.as_deref() != Some("reclaim") {
        return Err(invalid());
    }
    let raw = claim_json.ok_or_else(invalid)?;
    let claim: ReclaimClaim = serde_json::from_value(raw.clone()).map_err(|_| invalid())?;
    // Canonical equality also rejects unknown nested fields that serde would discard.
    if serde_json::to_value(&claim).map_err(|_| invalid())? != *raw
        || claim.claimant_uuid.is_nil()
        || claim.kill_operation_uuid.is_nil()
        || claim.generation == 0
        || claim.lease_expires_at_unix_ms < claim.claimed_at_unix_ms
    {
        return Err(invalid());
    }
    let scope = exact_scope(&stop.metadata_jsonb)?;
    let exact = ReclaimResourceScope::try_from_stored(
        &scope[0], &scope[1], &scope[2], &scope[4], &scope[3],
    )?;
    if claim.resource_scope != exact {
        return Err(invalid());
    }
    let expected_pending = serde_json::json!({
        "exit_code": stop.exit_code.ok_or_else(invalid)?,
        "stop_reason": "reclaim",
        "claimant_uuid": claim.claimant_uuid,
        "kill_operation_uuid": claim.kill_operation_uuid,
        "generation": claim.generation,
    });
    if pending != Some(&expected_pending)
        || metadata.get("reclaim_last_kill_operation")
            != Some(&serde_json::json!({
                "kill_operation_uuid": claim.kill_operation_uuid,
                "status": "succeeded",
            }))
    {
        return Err(invalid());
    }
    Ok(Some(claim))
}

impl TryFrom<&LedgerEvent> for LifecycleRow {
    type Error = ProcessLedgerError;

    fn try_from(event: &LedgerEvent) -> Result<Self, Self::Error> {
        let (runtime, stopped_at, exit_code, stop_reason, metadata) = match event {
            LedgerEvent::Start(start) => (
                &start.runtime_owner,
                None,
                None,
                None,
                &start.metadata_jsonb,
            ),
            LedgerEvent::Stop(stop) => (
                &stop.runtime_owner,
                Some(stop.stopped_at),
                stop.exit_code.map(i64::from),
                stop.stop_reason.clone(),
                &stop.metadata_jsonb,
            ),
        };
        let reclaim_claim = if let LedgerEvent::Stop(stop) = event {
            scoped_reclaim_stop_claim(stop)?
        } else {
            if [
                "reclaim_claim",
                "reclaim_pending_stop",
                "reclaim_last_kill_operation",
                "__handshake_internal_reclaim_receipt_v1",
                "__handshake_internal_reclaim_durable_receipt_v1",
            ]
            .iter()
            .any(|key| metadata.get(*key).is_some())
            {
                return Err(ProcessLedgerError::Store(
                    "START must not carry reclaim attribution".to_owned(),
                ));
            }
            None
        };
        let reclaim_generation = reclaim_claim
            .as_ref()
            .map(|claim| {
                i64::try_from(claim.generation).map_err(|_| {
                    ProcessLedgerError::Store("reclaim generation exceeds Surreal int".to_owned())
                })
            })
            .transpose()?;
        let scope = exact_scope(metadata)?;
        let owner = runtime.as_ref();
        if let Some(owner) = owner {
            validate_runtime_owner_for_write(owner)?;
        }
        Ok(Self {
            process_uuid: event.process_uuid(),
            os_pid: event.os_pid().map(i64::from),
            parent_session_id: event.parent_session_id().map(str::to_owned),
            parent_process_id: event.parent_process_id(),
            sandbox_adapter_id: event.sandbox_adapter_id().map(str::to_owned),
            sandbox_internal_id: event.sandbox_internal_id().map(str::to_owned),
            engine_kind: event.engine_kind().as_str().to_owned(),
            started_at: event.started_at(),
            stopped_at,
            exit_code,
            stop_reason,
            model_artifact_sha256: event.model_artifact_sha256().map(str::to_owned),
            work_profile_id: event.work_profile_id().map(str::to_owned),
            owner_role: event.owner_role().to_owned(),
            owner_wp: event.owner_wp().map(str::to_owned),
            role_id: event.role_id().map(str::to_owned),
            wp_id: event.wp_id().map(str::to_owned),
            mt_id: event.mt_id().map(str::to_owned),
            owner_runtime_instance_id: owner.map(|value| value.runtime_instance_id),
            owner_host_scope_id: owner.map(|value| value.host_scope_id.clone()),
            owner_lease_schema_id: owner.map(|value| value.lease_schema_id.clone()),
            owner_lease_protocol: owner.map(|value| value.lease_protocol.clone()),
            owner_lease_address: owner.map(|value| value.lease_address.clone()),
            owner_lease_port: owner.map(|value| i64::from(value.lease_port)),
            owner_account_id: Some(scope[0].clone()),
            actor_principal_id: Some(scope[1].clone()),
            authenticated_session_id: Some(scope[2].clone()),
            access_space_id: Some(scope[3].clone()),
            workspace_id: Some(scope[4].clone()),
            sandbox_capabilities_snapshot: event.sandbox_capabilities_snapshot().clone(),
            metadata: metadata.clone(),
            reclaim_claimant_uuid: reclaim_claim.as_ref().map(|c| c.claimant_uuid),
            reclaim_kill_operation_uuid: reclaim_claim.as_ref().map(|c| c.kill_operation_uuid),
            reclaim_generation,
            reclaim_claimed_at_unix_ms: reclaim_claim.as_ref().map(|c| c.claimed_at_unix_ms),
            reclaim_lease_expires_at_unix_ms: reclaim_claim
                .as_ref()
                .map(|c| c.lease_expires_at_unix_ms),
        })
    }
}

fn process_runtime_owner_payload(event: &LedgerEvent) -> Result<Value, ProcessLedgerError> {
    let runtime_owner = match event {
        LedgerEvent::Start(start) => start.runtime_owner.as_ref(),
        LedgerEvent::Stop(stop) => stop.runtime_owner.as_ref(),
    };
    serde_json::to_value(runtime_owner)
        .map_err(|error| ProcessLedgerError::Event(error.to_string()))
}

fn validate_runtime_owner_for_write(
    runtime_owner: &ProcessRuntimeOwner,
) -> Result<(), ProcessLedgerError> {
    for (name, value) in [
        ("host_scope_id", runtime_owner.host_scope_id.as_str()),
        ("lease_schema_id", runtime_owner.lease_schema_id.as_str()),
        ("lease_protocol", runtime_owner.lease_protocol.as_str()),
        ("lease_address", runtime_owner.lease_address.as_str()),
    ] {
        if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
            return Err(ProcessLedgerError::Store(format!(
                "runtime-owner {name} is malformed"
            )));
        }
    }
    if runtime_owner.lease_port == 0 {
        return Err(ProcessLedgerError::Store(
            "runtime-owner lease_port must not be zero".to_owned(),
        ));
    }
    Ok(())
}

fn exact_scope(metadata: &Value) -> Result<[String; 5], ProcessLedgerError> {
    let names = [
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "workspace_id",
    ];
    let values = names.map(|name| {
        metadata
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                ProcessLedgerError::Store(
                    "all five non-empty ResourceScope fields are required for ProcessLedger writes"
                        .to_owned(),
                )
            })
    });
    let [owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id] =
        values;
    let values = [
        owner_account_id?,
        actor_principal_id?,
        authenticated_session_id?,
        access_space_id?,
        workspace_id?,
    ];
    for value in values.iter().take(4) {
        Uuid::parse_str(value)
            .map_err(|_| ProcessLedgerError::Store("ResourceScope UUID is invalid".to_owned()))?;
    }
    Ok(values)
}

fn validate_inspection_scope(scope: &ReclaimResourceScope) -> Result<(), ProcessLedgerError> {
    let parsed = ReclaimResourceScope::try_from_stored(
        &scope.account_uuid.to_string(),
        &scope.actor_uuid.to_string(),
        &scope.session_uuid.to_string(),
        &scope.workspace_id,
        &scope.access_space_uuid.to_string(),
    )?;
    if parsed != *scope {
        return Err(inspection_error(
            "input ResourceScope normalization mismatch",
        ));
    }
    Ok(())
}

fn inspection_error(detail: &str) -> ProcessLedgerError {
    ProcessLedgerError::Store(format!(
        "ProcessLedger ownership inspection failed closed: {detail}"
    ))
}

fn inspection_scope(
    row: &InspectionLifecycleRow,
) -> Result<ReclaimResourceScope, ProcessLedgerError> {
    let (
        Some(owner_account_id),
        Some(actor_principal_id),
        Some(authenticated_session_id),
        Some(access_space_id),
        Some(workspace_id),
    ) = (
        row.owner_account_id.as_deref(),
        row.actor_principal_id.as_deref(),
        row.authenticated_session_id.as_deref(),
        row.access_space_id.as_deref(),
        row.workspace_id.as_deref(),
    )
    else {
        return Err(inspection_error("stored ResourceScope is incomplete"));
    };
    ReclaimResourceScope::try_from_stored(
        owner_account_id,
        actor_principal_id,
        authenticated_session_id,
        workspace_id,
        access_space_id,
    )
    .map_err(|_| inspection_error("stored ResourceScope is malformed"))
}

fn inspection_runtime_owner(
    row: &InspectionLifecycleRow,
) -> Result<Option<ProcessRuntimeOwner>, ProcessLedgerError> {
    match (
        row.owner_runtime_instance_id,
        row.owner_host_scope_id.as_ref(),
        row.owner_lease_schema_id.as_ref(),
        row.owner_lease_protocol.as_ref(),
        row.owner_lease_address.as_ref(),
        row.owner_lease_port,
    ) {
        (None, None, None, None, None, None) => Ok(None),
        (
            Some(runtime_instance_id),
            Some(host_scope_id),
            Some(lease_schema_id),
            Some(lease_protocol),
            Some(lease_address),
            Some(lease_port),
        ) => {
            let lease_port = u16::try_from(lease_port)
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| inspection_error("runtime-owner lease port is malformed"))?;
            let host_scope_id =
                checked_inspection_identity("runtime-owner host scope", host_scope_id)?.to_owned();
            let lease_schema_id =
                checked_inspection_identity("runtime-owner lease schema", lease_schema_id)?
                    .to_owned();
            let lease_protocol =
                checked_inspection_identity("runtime-owner lease protocol", lease_protocol)?
                    .to_owned();
            let lease_address =
                checked_inspection_identity("runtime-owner lease address", lease_address)?
                    .to_owned();
            Ok(Some(ProcessRuntimeOwner {
                runtime_instance_id,
                host_scope_id,
                lease_schema_id,
                lease_protocol,
                lease_address,
                lease_port,
            }))
        }
        _ => Err(inspection_error("runtime-owner identity is incomplete")),
    }
}

fn inspection_lifecycle_identity(
    row: &InspectionLifecycleRow,
) -> Result<(ProcessEngineKind, String, Option<String>, Option<String>), ProcessLedgerError> {
    let engine_kind = ProcessEngineKind::try_from(row.engine_kind.as_str())
        .map_err(|_| inspection_error("stored engine kind is malformed"))?;
    let owner_role = checked_inspection_identity("owner role", &row.owner_role)?.to_owned();
    let owner_wp = row
        .owner_wp
        .as_deref()
        .map(|value| checked_inspection_identity("owner WP", value).map(str::to_owned))
        .transpose()?;
    let sandbox_adapter_id = row
        .sandbox_adapter_id
        .as_deref()
        .map(|value| checked_inspection_identity("sandbox adapter id", value).map(str::to_owned))
        .transpose()?;
    Ok((engine_kind, owner_role, owner_wp, sandbox_adapter_id))
}

fn checked_inspection_identity<'a>(
    name: &str,
    value: &'a str,
) -> Result<&'a str, ProcessLedgerError> {
    if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return Err(inspection_error(&format!("stored {name} is malformed")));
    }
    Ok(value)
}

fn verify_inspection_receipt(
    row: &InspectionLifecycleRow,
    receipt: &InspectionEventRow,
    kind: LedgerEventKind,
    expected_event_id: &str,
) -> Result<(), ProcessLedgerError> {
    let expected_record = RecordId::new("kernel_event_ledger", expected_event_id.to_owned());
    let expected_event_type = format!("PROCESS_{}", kind.as_str());
    let expected_idempotency_key =
        format!("process-lifecycle:{}:{}", row.process_uuid, kind.as_str());
    let payload = receipt
        .payload
        .as_object()
        .ok_or_else(|| inspection_error("EventLedger payload is malformed"))?;
    let payload_hash = serde_json::to_vec(&receipt.payload)
        .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
        .map_err(|_| inspection_error("EventLedger payload cannot be hashed"))?;
    if receipt.id != expected_record
        || receipt.event_id != expected_event_id
        || receipt.event_version != "hsk.process_ownership@1"
        || receipt.aggregate_type != "process_ownership"
        || receipt.aggregate_id != row.process_uuid.to_string()
        || receipt.idempotency_key != expected_idempotency_key
        || receipt.event_type != expected_event_type
        || receipt.payload_hash != payload_hash
        || receipt.source_component != "process_ledger"
    {
        return Err(inspection_error("EventLedger receipt envelope mismatch"));
    }

    let scope = inspection_scope(row)?;
    let expected_owner_account_id = scope.account_uuid.to_string();
    let expected_actor_principal_id = scope.actor_uuid.to_string();
    let expected_authenticated_session_id = scope.session_uuid.to_string();
    let expected_access_space_id = scope.access_space_uuid.to_string();
    if receipt.owner_account_id.as_deref() != Some(expected_owner_account_id.as_str())
        || receipt.actor_principal_id.as_deref() != Some(expected_actor_principal_id.as_str())
        || receipt.authenticated_session_id.as_deref()
            != Some(expected_authenticated_session_id.as_str())
        || receipt.access_space_id.as_deref() != Some(expected_access_space_id.as_str())
        || receipt.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
    {
        return Err(inspection_error(
            "EventLedger top-level ResourceScope mismatch",
        ));
    }

    let expected_process_uuid = Value::String(row.process_uuid.to_string());
    let expected_kind = Value::String(kind.as_str().to_owned());
    let expected_os_pid = serde_json::to_value(
        row.os_pid
            .map(|value| u32::try_from(value))
            .transpose()
            .map_err(|_| inspection_error("stored os_pid is outside u32 range"))?,
    )
    .map_err(|_| inspection_error("stored os_pid cannot be projected"))?;
    let expected_artifact = serde_json::to_value(&row.model_artifact_sha256)
        .map_err(|_| inspection_error("stored artifact identity cannot be projected"))?;
    let (engine_kind, owner_role, owner_wp, sandbox_adapter_id) =
        inspection_lifecycle_identity(row)?;
    let expected_engine_kind = Value::String(engine_kind.as_str().to_owned());
    let expected_owner_role = Value::String(owner_role);
    let expected_owner_wp = serde_json::to_value(owner_wp)
        .map_err(|_| inspection_error("stored owner WP cannot be projected"))?;
    let expected_sandbox_adapter_id = serde_json::to_value(sandbox_adapter_id)
        .map_err(|_| inspection_error("stored sandbox adapter id cannot be projected"))?;
    let expected_runtime_owner = serde_json::to_value(inspection_runtime_owner(row)?)
        .map_err(|_| inspection_error("stored runtime owner cannot be projected"))?;
    let expected_started_at = serde_json::to_value(row.started_at)
        .map_err(|_| inspection_error("stored START time cannot be projected"))?;
    if payload.get("event_kind") != Some(&expected_kind)
        || payload.get("process_uuid") != Some(&expected_process_uuid)
        || payload.get("os_pid") != Some(&expected_os_pid)
        || payload.get("model_artifact_sha256") != Some(&expected_artifact)
        || payload.get("engine_kind") != Some(&expected_engine_kind)
        || payload.get("owner_role") != Some(&expected_owner_role)
        || payload.get("owner_wp") != Some(&expected_owner_wp)
        || payload.get("sandbox_adapter_id") != Some(&expected_sandbox_adapter_id)
        || payload.get("runtime_owner") != Some(&expected_runtime_owner)
        || payload.get("started_at") != Some(&expected_started_at)
    {
        return Err(inspection_error("EventLedger lifecycle identity mismatch"));
    }

    if kind == LedgerEventKind::Stop {
        let expected_stopped_at = serde_json::to_value(row.stopped_at)
            .map_err(|_| inspection_error("stored STOP time cannot be projected"))?;
        let expected_exit_code = serde_json::to_value(row.exit_code)
            .map_err(|_| inspection_error("stored exit code cannot be projected"))?;
        let expected_stop_reason = serde_json::to_value(&row.stop_reason)
            .map_err(|_| inspection_error("stored stop reason cannot be projected"))?;
        if payload.get("stopped_at") != Some(&expected_stopped_at)
            || payload.get("exit_code") != Some(&expected_exit_code)
            || payload.get("stop_reason") != Some(&expected_stop_reason)
        {
            return Err(inspection_error("EventLedger STOP projection mismatch"));
        }
    }

    let metadata = payload
        .get("metadata_jsonb")
        .and_then(Value::as_object)
        .ok_or_else(|| inspection_error("EventLedger ResourceScope is missing"))?;
    let expected_scope = [
        ("owner_account_id", scope.account_uuid.to_string()),
        ("actor_principal_id", scope.actor_uuid.to_string()),
        ("authenticated_session_id", scope.session_uuid.to_string()),
        ("access_space_id", scope.access_space_uuid.to_string()),
        ("workspace_id", scope.workspace_id),
    ];
    if expected_scope
        .iter()
        .any(|(name, value)| metadata.get(*name).and_then(Value::as_str) != Some(value.as_str()))
    {
        return Err(inspection_error("EventLedger ResourceScope mismatch"));
    }
    Ok(())
}

fn inspection_from_row(
    row: InspectionLifecycleRow,
    event_ledger_event_id: RecordId,
) -> Result<ProcessOwnershipInspection, ProcessLedgerError> {
    let os_pid = row
        .os_pid
        .map(u32::try_from)
        .transpose()
        .map_err(|_| inspection_error("stored os_pid is outside u32 range"))?;
    let runtime_owner = inspection_runtime_owner(&row)?;
    let resource_scope = inspection_scope(&row)?;
    let (engine_kind, owner_role, owner_wp, sandbox_adapter_id) =
        inspection_lifecycle_identity(&row)?;
    let lifecycle_state = if row.stopped_at.is_some() {
        LedgerEventKind::Stop
    } else {
        LedgerEventKind::Start
    };
    Ok(ProcessOwnershipInspection {
        process_uuid: row.process_uuid,
        os_pid,
        model_artifact_sha256: row.model_artifact_sha256,
        engine_kind,
        owner_role,
        owner_wp,
        sandbox_adapter_id,
        lifecycle_state,
        started_at: row.started_at,
        stopped_at: row.stopped_at,
        exit_code: row.exit_code,
        stop_reason: row.stop_reason,
        runtime_owner,
        resource_scope,
        event_ledger_event_id,
    })
}

fn runtime_owner_from_reclaim_row(
    row: &ReclaimRow,
) -> Result<Option<ProcessRuntimeOwner>, ProcessLedgerError> {
    match (
        row.owner_runtime_instance_id,
        row.owner_host_scope_id.as_ref(),
        row.owner_lease_schema_id.as_ref(),
        row.owner_lease_protocol.as_ref(),
        row.owner_lease_address.as_ref(),
        row.owner_lease_port,
    ) {
        (None, None, None, None, None, None) => Ok(None),
        (
            Some(runtime_instance_id),
            Some(host_scope_id),
            Some(lease_schema_id),
            Some(lease_protocol),
            Some(lease_address),
            Some(lease_port),
        ) => {
            let lease_port = u16::try_from(lease_port).map_err(|_| {
                ProcessLedgerError::Store("owner_lease_port is outside 1..=65535".to_owned())
            })?;
            if lease_port == 0 {
                return Err(ProcessLedgerError::Store(
                    "owner_lease_port must not be zero".to_owned(),
                ));
            }
            Ok(Some(ProcessRuntimeOwner {
                runtime_instance_id,
                host_scope_id: host_scope_id.clone(),
                lease_schema_id: lease_schema_id.clone(),
                lease_protocol: lease_protocol.clone(),
                lease_address: lease_address.clone(),
                lease_port,
            }))
        }
        _ => Err(ProcessLedgerError::Store(
            "partial typed runtime-owner identity in Surreal reclaim row".to_owned(),
        )),
    }
}

impl TryFrom<ReclaimRow> for ScopedReclaimableProcess {
    type Error = ProcessLedgerError;

    fn try_from(row: ReclaimRow) -> Result<Self, Self::Error> {
        let resource_scope = ReclaimResourceScope::try_from_stored(
            &row.owner_account_id,
            &row.actor_principal_id,
            &row.authenticated_session_id,
            &row.workspace_id,
            &row.access_space_id,
        )?;
        let generation = row.reclaim_generation.ok_or_else(|| {
            ProcessLedgerError::Store("claimed Surreal lifecycle row has no generation".to_owned())
        })?;
        let reclaim_claim = ReclaimClaim {
            resource_scope: resource_scope.clone(),
            claimant_uuid: row.reclaim_claimant_uuid.ok_or_else(|| {
                ProcessLedgerError::Store(
                    "claimed Surreal lifecycle row has no claimant".to_owned(),
                )
            })?,
            kill_operation_uuid: row.reclaim_kill_operation_uuid.ok_or_else(|| {
                ProcessLedgerError::Store(
                    "claimed Surreal lifecycle row has no kill operation".to_owned(),
                )
            })?,
            generation: u64::try_from(generation).map_err(|_| {
                ProcessLedgerError::Store("Surreal reclaim generation is negative".to_owned())
            })?,
            claimed_at_unix_ms: row.reclaim_claimed_at_unix_ms.ok_or_else(|| {
                ProcessLedgerError::Store(
                    "claimed Surreal lifecycle row has no claim time".to_owned(),
                )
            })?,
            lease_expires_at_unix_ms: row.reclaim_lease_expires_at_unix_ms.ok_or_else(|| {
                ProcessLedgerError::Store(
                    "claimed Surreal lifecycle row has no lease expiry".to_owned(),
                )
            })?,
        };
        let claim_json = serde_json::to_value(&reclaim_claim)
            .map_err(|error| ProcessLedgerError::Store(error.to_string()))?;
        if reclaim_claim.claimant_uuid.is_nil()
            || reclaim_claim.kill_operation_uuid.is_nil()
            || reclaim_claim.generation == 0
            || reclaim_claim.lease_expires_at_unix_ms < reclaim_claim.claimed_at_unix_ms
            || row.metadata.get("reclaim_claim") != Some(&claim_json)
        {
            return Err(ProcessLedgerError::Store(
                "returned scoped claim metadata differs from actual durable tuple".to_owned(),
            ));
        }
        let runtime_owner = runtime_owner_from_reclaim_row(&row)?;
        if let Some(owner) = runtime_owner.as_ref() {
            validate_runtime_owner_for_write(owner)?;
        }
        Ok(Self {
            resource_scope,
            process_uuid: row.process_uuid,
            os_pid: row.os_pid.map(u32::try_from).transpose().map_err(|_| {
                ProcessLedgerError::Store("Surreal reclaim os_pid is outside u32".to_owned())
            })?,
            parent_session_id: row.parent_session_id,
            parent_process_id: row.parent_process_id,
            sandbox_adapter_id: row.sandbox_adapter_id,
            sandbox_internal_id: row.sandbox_internal_id,
            engine_kind: ProcessEngineKind::try_from(row.engine_kind.as_str())
                .map_err(ProcessLedgerError::Store)?,
            started_at: row.started_at,
            model_artifact_sha256: row.model_artifact_sha256,
            work_profile_id: row.work_profile_id,
            owner_role: row.owner_role,
            owner_wp: row.owner_wp,
            role_id: row.role_id,
            wp_id: row.wp_id,
            mt_id: row.mt_id,
            runtime_owner,
            sandbox_capabilities_snapshot: row.sandbox_capabilities_snapshot,
            metadata_jsonb: row.metadata,
            reclaim_claim,
            kill_succeeded_pending_stop: row.stop_reason.as_deref()
                == Some("kill_succeeded_pending_stop"),
        })
    }
}

trait LedgerEventFields {
    fn os_pid(&self) -> Option<u32>;
    fn parent_process_id(&self) -> Option<Uuid>;
    fn sandbox_adapter_id(&self) -> Option<&str>;
    fn sandbox_internal_id(&self) -> Option<&str>;
    fn engine_kind(&self) -> crate::process_ledger::ProcessEngineKind;
    fn started_at(&self) -> DateTime<Utc>;
    fn model_artifact_sha256(&self) -> Option<&str>;
    fn work_profile_id(&self) -> Option<&str>;
    fn owner_role(&self) -> &str;
    fn owner_wp(&self) -> Option<&str>;
    fn role_id(&self) -> Option<&str>;
    fn wp_id(&self) -> Option<&str>;
    fn mt_id(&self) -> Option<&str>;
    fn sandbox_capabilities_snapshot(&self) -> &Value;
}

macro_rules! event_field {
    ($self:ident, $field:ident) => {
        match $self {
            LedgerEvent::Start(v) => &v.$field,
            LedgerEvent::Stop(v) => &v.$field,
        }
    };
}
impl LedgerEventFields for LedgerEvent {
    fn os_pid(&self) -> Option<u32> {
        *event_field!(self, os_pid)
    }
    fn parent_process_id(&self) -> Option<Uuid> {
        *event_field!(self, parent_process_id)
    }
    fn sandbox_adapter_id(&self) -> Option<&str> {
        event_field!(self, sandbox_adapter_id).as_deref()
    }
    fn sandbox_internal_id(&self) -> Option<&str> {
        event_field!(self, sandbox_internal_id).as_deref()
    }
    fn engine_kind(&self) -> crate::process_ledger::ProcessEngineKind {
        *event_field!(self, engine_kind)
    }
    fn started_at(&self) -> DateTime<Utc> {
        *event_field!(self, started_at)
    }
    fn model_artifact_sha256(&self) -> Option<&str> {
        event_field!(self, model_artifact_sha256).as_deref()
    }
    fn work_profile_id(&self) -> Option<&str> {
        event_field!(self, work_profile_id).as_deref()
    }
    fn owner_role(&self) -> &str {
        event_field!(self, owner_role)
    }
    fn owner_wp(&self) -> Option<&str> {
        event_field!(self, owner_wp).as_deref()
    }
    fn role_id(&self) -> Option<&str> {
        event_field!(self, role_id).as_deref()
    }
    fn wp_id(&self) -> Option<&str> {
        event_field!(self, wp_id).as_deref()
    }
    fn mt_id(&self) -> Option<&str> {
        event_field!(self, mt_id).as_deref()
    }
    fn sandbox_capabilities_snapshot(&self) -> &Value {
        event_field!(self, sandbox_capabilities_snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_ledger::ProcessStart;
    use crate::storage::surreal::{bootstrap_schema, SurrealStorageConfig};

    #[derive(Debug, SurrealValue)]
    struct RecordBinding {
        record: RecordId,
    }

    #[derive(Debug, SurrealValue)]
    struct TamperBindings {
        record: RecordId,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        workspace_id: String,
    }

    #[test]
    fn only_a_stop_that_says_how_the_process_ended_proves_its_end() {
        let start = Utc::now();
        let later = Some(start + chrono::Duration::seconds(1));
        let proves = |exit_code, reason| stop_proves_process_end(start, later, exit_code, reason);
        for reason in [
            "in_process_runtime_ended", "status:ended", "status:killed:kill", "status:killed:term",
            "status:killed:int", "kill:kill", "pidless-session-start-durability-timeout-aborted",
            "genie_x_child_reaped", "genie-x-session-closed", "observed_ended",
            "official_cli_bridge_timeout_kill", "official_cli_bridge_unwind_guard_kill",
        ] {
            assert_eq!(proves(None, Some(reason)), Ok(()), "{reason}");
        }
        // A request to end is no end. With an exit code the process has ended, whatever the reason is.
        for reason in ["kill:term", "kill:int", "official_cli", "another reason"] {
            assert_eq!(proves(None, Some(reason)), Err("stop_reason_unknown"), "{reason}");
            assert_eq!(proves(Some(1), Some(reason)), Ok(()), "{reason}");
        }
        // The reclaim pass knows no exit code and writes -1 after a confirmed kill.
        assert_eq!(proves(Some(-1), Some("reclaim")), Ok(()));
        assert_eq!(proves(None, Some("reclaim")), Err("stop_reason_unknown"));
        for reason in [None, Some(""), Some("  ")] {
            assert_eq!(proves(Some(0), reason), Err("stop_reason_unknown"), "{reason:?}");
        }
        for reason in [
            "reclaim_claimed", "reclaim_kill_in_progress", "kill_succeeded_pending_stop",
            "reserved-lifecycle-holder-dropped",
        ] {
            assert_eq!(proves(Some(0), Some(reason)), Err("no_stop"), "{reason}");
        }
        assert_eq!(stop_proves_process_end(start, None, Some(0), Some("kill:kill")), Err("no_stop"));
        assert_eq!(stop_proves_process_end(start, Some(start), Some(0), Some("exit")), Ok(()));
        let earlier = Some(start - chrono::Duration::seconds(1));
        assert_eq!(stop_proves_process_end(start, earlier, Some(0), Some("exit")), Err("stop_before_start"));
    }

    /// The product source of the crate by path under `src`, without test modules, comment lines and white space.
    fn product_source() -> BTreeMap<String, String> {
        fn collect(root: &std::path::Path, dir: &std::path::Path, out: &mut BTreeMap<String, String>) {
            for entry in std::fs::read_dir(dir).expect("read a source directory") {
                let path = entry.expect("read a directory entry").path();
                let name = path.file_name().expect("a file name").to_string_lossy().into_owned();
                if path.is_dir() {
                    if name != "tests" && name != "test_harness" {
                        collect(root, &path, out);
                    }
                } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
                    let source = std::fs::read_to_string(&path).expect("read a source file");
                    let relative = path.strip_prefix(root).expect("under src").to_string_lossy().replace('\\', "/");
                    out.insert(relative, without_tests(&source));
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = BTreeMap::new();
        collect(&root, &root, &mut files);
        assert!(files.len() > 100, "the scan must reach the whole crate, found {} files", files.len());
        files
    }

    fn without_tests(source: &str) -> String {
        let lines = source.lines().collect::<Vec<_>>();
        let mut kept = String::new();
        let mut at = 0;
        while at < lines.len() {
            if lines[at].starts_with("#[cfg(test)]") || lines[at].starts_with("#[cfg(all(test") {
                let item = at + lines[at..].iter().take_while(|line| line.starts_with("#[")).count();
                let is_module = lines.get(item).is_some_and(|line| {
                    let line = line.trim_start_matches("pub(crate) ").trim_start_matches("pub ");
                    line.starts_with("mod ") && line.ends_with('{')
                });
                if is_module {
                    let length = lines[item..].iter().position(|line| *line == "}").expect("the end of a test module");
                    at = item + length + 1;
                    continue;
                }
            }
            if !lines[at].trim_start().starts_with("//") {
                kept.extend(lines[at].split_whitespace());
            }
            at += 1;
        }
        kept
    }

    fn calls(source: &str, pattern: &str) -> usize {
        source.matches(pattern).count() - source.matches(&format!("fn{pattern}")).count()
    }

    /// `stop_proves_process_end` takes an exit code for a proven end, so whoever stores one must write after the end.
    /// This test cannot see whether a place does that. It fails when a place is added or removed, so that somebody
    /// looks. A wrapper with a name of its own is seen only at the call inside it.
    #[test]
    fn every_place_that_ends_a_process_row_is_known() {
        const PATTERNS: [&str; 11] = [
            "ProcessStop::from_start(", "ProcessStop{process_uuid", ".reclaim_stop(", ".stop_with_durable_ack(",
            ".stop_with_metadata_and_durable_ack(", "lifecycle.stop(", ".record_stop(", "record_stop_once(",
            "record_foreground_stop(", "wait_stop_durability_blocking(", "persist_session_stop(",
        ];
        // File, calls by pattern, and why the end is proven there.
        let known: [(&str, &[(&str, usize)], &str); 12] = [
            ("api/palmistry.rs", &[(".stop_with_durable_ack(", 2)], "after the wait for the watcher or its proven kill"),
            ("backend_runtime/genie_x.rs", &[(".stop_with_durable_ack(", 1)], "no exit code; after the unload"),
            ("distillation/peft_pipeline.rs", &[("ProcessStop::from_start(", 1), (".record_stop(", 1)],
                "after the wait for the output of the child"),
            ("llm/embedded_ledger.rs", &[(".stop_with_durable_ack(", 1), ("lifecycle.stop(", 1)],
                "after the unload of a model that has no process of its own"),
            ("model_runtime/cloud/official_cli_bridge.rs",
                &[(".stop_with_durable_ack(", 1), (".record_stop(", 8), ("record_foreground_stop(", 2),
                    ("wait_stop_durability_blocking(", 2)],
                "after the process tree was ended and waited for"),
            ("process_ledger/reclaim.rs", &[("ProcessStop{process_uuid", 2), (".reclaim_stop(", 3)],
                "-1 after a confirmed kill"),
            ("process_ledger/restart_resume.rs", &[(".reclaim_stop(", 1)], "-1 after a confirmed kill"),
            ("process_ledger/writer.rs",
                &[("ProcessStop::from_start(", 3), (".stop_with_metadata_and_durable_ack(", 1)],
                "passes on the code of its caller; a dropped holder gives none"),
            ("sandbox/ledger_decorator.rs", &[("ProcessStop::from_start(", 1), ("record_stop_once(", 6)],
                "a code only when the adapter says that the process exited"),
            ("storage/surreal/process_ledger.rs", &[("ProcessStop{process_uuid", 1), (".reclaim_stop(", 1)],
                "no exit code after the end of the runtime or of the watcher; the other only prepares metadata"),
            ("swarm_orchestration/coordinator.rs",
                &[("ProcessStop::from_start(", 4), (".stop_with_durable_ack(", 1),
                    (".stop_with_metadata_and_durable_ack(", 1), ("persist_session_stop(", 1)],
                "the code of the caller, or -1 for an orphan, after the teardown succeeded"),
            ("swarm_orchestration/production_factory.rs", &[(".stop_with_durable_ack(", 2), ("lifecycle.stop(", 1)],
                "after the child was reaped; the others give no exit code"),
        ];
        let expected = known
            .iter()
            .flat_map(|(file, calls, _)| calls.iter().map(move |(pattern, count)| ((file.to_string(), *pattern), *count)))
            .collect::<BTreeMap<_, _>>();
        let mut found = BTreeMap::new();
        for (file, source) in product_source() {
            for pattern in PATTERNS {
                let count = calls(&source, pattern);
                if count > 0 {
                    found.insert((file.clone(), pattern), count);
                }
            }
        }
        assert_eq!(found, expected, "check that a new place writes its STOP after a proven end, then list it here");
    }

    /// Both reads see rows of every person. Whoever calls one must check first who may know the answer. The one caller
    /// of the walk is the restart pass, which gives the answer to nobody.
    #[test]
    fn the_supervision_reads_have_only_the_known_callers() {
        for (file, source) in product_source() {
            let walk = usize::from(file == "storage/surreal/process_ledger.rs");
            for (read, known) in [("lane_process_state(", 0), ("other_owners_of_this_host(", walk)] {
                assert_eq!(calls(&source, read), known, "{file} calls {read}");
            }
        }
    }

    /// The rules of the clean-up ask fn::wp012_process_end_proven, the program asks `stop_proves_process_end`.
    #[test]
    fn the_schema_and_the_program_know_the_same_proofs_of_an_end() {
        let schema = include_str!("model_lane_schema.surql");
        let body = |name: &str| {
            let (_, rest) = schema.split_once(&format!("DEFINE FUNCTION OVERWRITE fn::{name}(")).expect(name);
            rest.split_once("\n};").expect("the end of the function").0
        };
        let words = |text: &str| {
            let (_, list) = text.split_once("reason IN [").expect("a list of reasons");
            let (list, _) = list.split_once(']').expect("the end of the list");
            list.split(',').map(|word| word.trim().trim_matches('\'').to_owned()).collect::<BTreeSet<_>>()
        };
        let (without_an_end, proven) = body("wp012_process_end_proven").split_once("RETURN false; };").expect("two lists");
        let expected = BTreeSet::from(STOP_REASONS_OF_A_PROVEN_END.map(str::to_owned));
        assert_eq!(words(proven), expected);
        assert!(proven.contains(&format!("'{STOP_REASON_PREFIX_OF_A_PROVEN_END}'")));
        assert_eq!(words(without_an_end), BTreeSet::from(STOP_REASONS_WITHOUT_AN_END.map(str::to_owned)));
        assert!(expected.is_subset(&words(body("wp012_cleanup_stop_word"))));
    }

    /// The rules of the clean-up trust these rows, so none may stand there for a program that runs.
    #[tokio::test]
    async fn a_program_is_recorded_as_dead_only_after_its_lease_was_free_twice() {
        let directory = tempfile::tempdir().expect("create a test directory");
        let storage = SurrealStorage::open(
            SurrealStorageConfig::with_path(directory.path().join("store")).expect("configure the store"),
        )
        .await
        .expect("open the store");
        crate::storage::surreal::bootstrap_production_schemas(&storage).await.expect("production schemas");
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let lease = || std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("bind a lease");
        let (running, ended) = (lease(), lease());
        let owner = |number: u128, socket: &std::net::UdpSocket| ProcessRuntimeOwner {
            runtime_instance_id: Uuid::from_u128(number),
            host_scope_id: "this-host".to_owned(),
            lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
            lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
            lease_address: "127.0.0.1".to_owned(),
            lease_port: socket.local_addr().expect("the address of a lease").port(),
        };
        let starts = [owner(1, &ended), owner(2, &running)]
            .map(|owner| LedgerEvent::Start(scoped_start(Uuid::now_v7()).with_runtime_owner(owner)));
        store.write_batch(starts.into()).await.expect("store the process rows");
        let gap = Duration::from_millis(200);
        let source = SurrealModelLaneStaleSessionSource::new(
            storage.clone(),
            EmbeddedRuntimeInstanceDescriptor {
                instance_id: Uuid::from_u128(8),
                host_scope_id: "this-host".to_owned(),
                lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
                loopback_address: "127.0.0.1".parse().expect("a loopback address"),
                loopback_port: 1,
            },
        )
        .with_dead_owner_confirmation_gap(gap);
        let recorded = || async {
            let all = SeenDeadRangeBindings { oldest: Uuid::nil().to_string(), newest: Uuid::max().to_string() };
            storage
                .with_data_operation(|database| {
                    Box::pin(async move { database.query_values::<Uuid, _>(SEEN_DEAD_BETWEEN, all).await })
                })
                .await
                .expect("read the recorded programs")
        };
        drop(ended);
        source.record_dead_owners().await.expect("the first look");
        assert!(recorded().await.is_empty(), "one look proves nothing");
        for pass in ["the second look", "a later walk"] {
            tokio::time::sleep(gap).await;
            source.record_dead_owners().await.expect(pass);
            assert_eq!(recorded().await, [Uuid::from_u128(1)], "{pass}");
        }
        drop(running);
        storage.shutdown().await.expect("shutdown the store");
    }

    #[test]
    fn a_lane_names_its_process_and_its_session_or_the_word_for_the_log() {
        let process = Uuid::now_v7();
        let reference = format!("process-ledger://{process}");
        let read = |process: Value, session: Value| {
            let record = serde_json::json!({ "process_ownership_ref": process, "model_session_id": session });
            lane_process_reference(&record.to_string())
        };
        let session = serde_json::json!("swarm-session:model#1");
        assert_eq!(read(serde_json::json!(&reference), session.clone()), Ok((process, "model#1".to_owned())));
        assert_eq!(read(Value::Null, session.clone()), Err("no_process"));
        assert_eq!(lane_process_reference("{}"), Err("no_process"));
        for damaged in [
            read(serde_json::json!("process-ledger://subagent"), session.clone()),
            read(serde_json::json!(process.to_string()), session.clone()),
            read(serde_json::json!(7), session),
            read(serde_json::json!(&reference), serde_json::json!("model#1")),
            read(serde_json::json!(&reference), serde_json::json!("swarm-session:")),
            read(serde_json::json!(&reference), Value::Null),
            lane_process_reference("{ not JSON"),
        ] {
            assert_eq!(damaged, Err("row_damaged"));
        }
    }

    /// The rows are written by the store itself. Red when a page is cut inside the descriptors of one instance.
    #[tokio::test]
    async fn the_owner_walk_names_each_other_instance_of_this_host_once_and_the_newest_first() {
        let (_directory, storage, store) = open_test_store().await;
        let owner = |number: u128, host: &str, port: u16| ProcessRuntimeOwner {
            runtime_instance_id: Uuid::from_u128(number),
            host_scope_id: host.to_owned(),
            lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
            lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
            lease_address: "127.0.0.1".to_owned(),
            lease_port: port,
        };
        let mut old_kind = owner(5, "this-host", 5005);
        old_kind.lease_schema_id = "another-lease".to_owned();
        let owners = [
            owner(1, "this-host", 5001),
            // Two rows of one instance are one owner.
            owner(2, "this-host", 5002),
            owner(2, "this-host", 5002),
            // Two leases, or two hosts, of one instance prove nothing.
            owner(3, "this-host", 5003),
            owner(3, "this-host", 5103),
            owner(4, "this-host", 5004),
            owner(4, "another-host", 5004),
            old_kind,
            owner(6, "another-host", 5006),
            owner(7, "this-host", 5007),
            // The program that asks.
            owner(8, "this-host", 5008),
            owner(9, "this-host", 5009),
        ];
        let mut events = vec![LedgerEvent::Start(scoped_start(Uuid::now_v7()))];
        for owner in &owners {
            let start = scoped_start(Uuid::now_v7()).with_runtime_owner(owner.clone());
            events.push(LedgerEvent::Start(start.clone()));
            if owner.runtime_instance_id == Uuid::from_u128(1) {
                // An owner whose rows all ended is named too: its lane may still be open.
                events.push(LedgerEvent::Stop(ProcessStop::from_start(&start, Some(0)).with_stop_reason("exit")));
            }
        }
        store.write_batch(events).await.expect("store the process rows");
        let source = SurrealModelLaneStaleSessionSource::new(
            storage.clone(),
            EmbeddedRuntimeInstanceDescriptor {
                instance_id: Uuid::from_u128(8),
                host_scope_id: "this-host".to_owned(),
                lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
                loopback_address: "127.0.0.1".parse().expect("a loopback address"),
                loopback_port: 5008,
            },
        );
        let expected = [&owners[11], &owners[9], &owners[1], &owners[0]].map(Clone::clone);
        let page = source.other_owners_of_this_host(None).await.expect("walk in one page");
        assert_eq!(page, RuntimeOwnerPage { owners: expected.to_vec(), next: None });
        for limit in 1..=owners.len() {
            let (mut seen, mut before, mut pages) = (Vec::new(), None, 0);
            loop {
                let page = source.owner_page(before, limit).await.expect("walk page by page");
                assert!(page.owners.len() <= limit, "at most {limit} owners in a page");
                seen.extend(page.owners);
                pages += 1;
                assert!(pages <= 20, "the walk with pages of {limit} must end");
                before = page.next;
                if before.is_none() {
                    break;
                }
            }
            assert_eq!(seen, expected, "pages of {limit}");
        }
        storage.shutdown().await.expect("shutdown test store");
    }

    #[test]
    fn scoped_stop_requires_exact_claim_pending_and_original_owner() {
        let mut start = scoped_start(Uuid::now_v7());
        start.runtime_owner = Some(ProcessRuntimeOwner {
            runtime_instance_id: Uuid::now_v7(),
            host_scope_id: "original-host".to_owned(),
            lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
            lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
            lease_address: "127.0.0.1".to_owned(),
            lease_port: 43210,
        });
        let values = exact_scope(&start.metadata_jsonb).unwrap();
        let claim = ReclaimClaim {
            resource_scope: ReclaimResourceScope::try_from_stored(
                &values[0], &values[1], &values[2], &values[4], &values[3],
            )
            .unwrap(),
            claimant_uuid: Uuid::now_v7(),
            kill_operation_uuid: Uuid::now_v7(),
            generation: 7,
            claimed_at_unix_ms: 100,
            lease_expires_at_unix_ms: 200,
        };
        let mut stop = ProcessStop::from_start(&start, Some(0)).with_stop_reason("reclaim");
        stop.metadata_jsonb["reclaim_claim"] = serde_json::to_value(&claim).unwrap();
        stop.metadata_jsonb["reclaim_pending_stop"] = serde_json::json!({
            "exit_code": 0, "stop_reason": "reclaim", "claimant_uuid": claim.claimant_uuid,
            "kill_operation_uuid": claim.kill_operation_uuid, "generation": 7,
        });
        stop.metadata_jsonb["reclaim_last_kill_operation"] = serde_json::json!({
            "kill_operation_uuid": claim.kill_operation_uuid, "status": "succeeded",
        });
        assert_eq!(
            scoped_reclaim_stop_claim(&stop).unwrap(),
            Some(claim.clone())
        );
        assert_eq!(stop.runtime_owner, start.runtime_owner);
        let process = ScopedReclaimableProcess {
            resource_scope: claim.resource_scope.clone(),
            process_uuid: start.process_uuid,
            os_pid: start.os_pid,
            parent_session_id: start.parent_session_id.clone(),
            parent_process_id: start.parent_process_id,
            sandbox_adapter_id: start.sandbox_adapter_id.clone(),
            sandbox_internal_id: start.sandbox_internal_id.clone(),
            engine_kind: start.engine_kind,
            started_at: start.started_at,
            model_artifact_sha256: start.model_artifact_sha256.clone(),
            work_profile_id: start.work_profile_id.clone(),
            owner_role: start.owner_role.clone(),
            owner_wp: start.owner_wp.clone(),
            role_id: start.role_id.clone(),
            wp_id: start.wp_id.clone(),
            mt_id: start.mt_id.clone(),
            runtime_owner: start.runtime_owner.clone(),
            sandbox_capabilities_snapshot: start.sandbox_capabilities_snapshot.clone(),
            metadata_jsonb: stop.metadata_jsonb.clone(),
            reclaim_claim: claim.clone(),
            kill_succeeded_pending_stop: true,
        };
        let fence =
            SurrealProcessLedgerStore::fence_bindings(&process, &claim, Value::Null, "").unwrap();
        assert_eq!(
            fence.owner_runtime_instance_id,
            start.runtime_owner.as_ref().map(|v| v.runtime_instance_id)
        );
        assert_eq!(fence.owner_host_scope_id.as_deref(), Some("original-host"));
        assert_ne!(fence.owner_runtime_instance_id, Some(claim.claimant_uuid));
        let incoming = LifecycleRow::try_from(&LedgerEvent::Stop(stop.clone())).unwrap();
        assert_eq!(incoming.reclaim_generation, Some(7));
        assert_eq!(incoming.reclaim_claimant_uuid, Some(claim.claimant_uuid));
        assert_eq!(
            incoming.reclaim_kill_operation_uuid,
            Some(claim.kill_operation_uuid)
        );
        let recovered = process.reclaim_stop(-1);
        assert_eq!(recovered.exit_code, Some(-1));
        assert_eq!(recovered.runtime_owner, process.runtime_owner);
        assert_eq!(
            scoped_reclaim_stop_claim(&recovered).unwrap(),
            Some(claim.clone())
        );
        let recovery_fence = SurrealProcessLedgerStore::fence_bindings(
            &process,
            &claim,
            recovered.metadata_jsonb.clone(),
            "succeeded",
        )
        .unwrap();
        assert_eq!(
            recovery_fence.metadata["reclaim_pending_stop"]["exit_code"],
            serde_json::json!(-1)
        );
        assert_eq!(
            recovery_fence.claim_metadata,
            recovered.metadata_jsonb["reclaim_claim"]
        );
        let mut stale = claim.clone();
        stale.generation += 1;
        assert!(
            SurrealProcessLedgerStore::fence_bindings(&process, &stale, Value::Null, "").is_err()
        );
        for field in [
            "reclaim_claim",
            "reclaim_pending_stop",
            "reclaim_last_kill_operation",
        ] {
            let mut missing = stop.clone();
            missing
                .metadata_jsonb
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(scoped_reclaim_stop_claim(&missing).is_err(), "{field}");
        }
        let mut wrong_generation = stop.clone();
        wrong_generation.metadata_jsonb["reclaim_pending_stop"]["generation"] =
            serde_json::json!(8);
        assert!(scoped_reclaim_stop_claim(&wrong_generation).is_err());
        let mut unknown = stop.clone();
        unknown.metadata_jsonb["reclaim_claim"]["resource_scope"]["unknown"] =
            serde_json::json!(true);
        assert!(scoped_reclaim_stop_claim(&unknown).is_err());
        let mut foreign = stop.clone();
        foreign.metadata_jsonb["owner_account_id"] = serde_json::json!(Uuid::now_v7().to_string());
        assert!(scoped_reclaim_stop_claim(&foreign).is_err());
        let mut legacy = stop.clone();
        legacy.reclaim_claimed_at = Some(Utc::now());
        assert!(scoped_reclaim_stop_claim(&legacy).is_err());
        let mut receipt = stop;
        receipt.metadata_jsonb["__handshake_internal_reclaim_durable_receipt_v1"] =
            serde_json::json!({});
        assert!(scoped_reclaim_stop_claim(&receipt).is_err());
        for reason in [None, Some("close")] {
            let mut ordinary = ProcessStop::from_start(&start, Some(0));
            ordinary.stop_reason = reason.map(str::to_owned);
            assert_eq!(scoped_reclaim_stop_claim(&ordinary).unwrap(), None);
            let mut timestamp = ordinary.clone();
            timestamp.reclaim_claimed_at = Some(Utc::now());
            assert!(scoped_reclaim_stop_claim(&timestamp).is_err());
            let mut expected = ordinary.clone();
            expected.reclaim_expected_reason = Some("reclaim_claimed:owner".to_owned());
            assert!(scoped_reclaim_stop_claim(&expected).is_err());
            let mut killed = ordinary.clone();
            killed.reclaim_expected_killed_reason = Some("reclaim_killed:owner".to_owned());
            assert!(scoped_reclaim_stop_claim(&killed).is_err());
            for key in [
                "__handshake_internal_reclaim_receipt_v1",
                "__handshake_internal_reclaim_durable_receipt_v1",
            ] {
                let mut receipt = ordinary.clone();
                receipt.metadata_jsonb[key] = serde_json::json!({});
                assert!(scoped_reclaim_stop_claim(&receipt).is_err(), "{key}");
            }
            for qualified in ["reclaim_claimed:owner", "reclaim_killed:owner"] {
                let mut sentinel = ordinary.clone();
                sentinel.stop_reason = Some(qualified.to_owned());
                assert!(scoped_reclaim_stop_claim(&sentinel).is_err(), "{qualified}");
            }
        }
    }

    async fn open_test_store() -> (tempfile::TempDir, SurrealStorage, SurrealProcessLedgerStore) {
        let directory = tempfile::tempdir().expect("create ProcessLedger test directory");
        let storage = SurrealStorage::open(
            SurrealStorageConfig::with_path(directory.path().join("store"))
                .expect("configure ProcessLedger test store"),
        )
        .await
        .expect("open ProcessLedger test store");
        bootstrap_schema(&storage)
            .await
            .expect("bootstrap shared Surreal schema");
        let store = SurrealProcessLedgerStore::open(storage.clone())
            .await
            .expect("bootstrap ProcessLedger provider schema");
        (directory, storage, store)
    }

    fn exact_scope_metadata() -> Value {
        serde_json::json!({
            "owner_account_id": Uuid::now_v7().to_string(),
            "actor_principal_id": Uuid::now_v7().to_string(),
            "authenticated_session_id": Uuid::now_v7().to_string(),
            "access_space_id": Uuid::now_v7().to_string(),
            "workspace_id": format!("workspace-{}", Uuid::now_v7()),
        })
    }

    fn scoped_start(process_uuid: Uuid) -> ProcessStart {
        ProcessStart::new(
            ProcessEngineKind::MechanicalJob,
            "process-ledger-test",
            Some("WP-1".to_owned()),
        )
        .with_process_uuid(process_uuid)
        .with_os_pid(41001)
        .with_metadata_jsonb(exact_scope_metadata())
    }

    async fn record_exists(storage: &SurrealStorage, record: RecordId) -> bool {
        storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_first::<bool, _>(
                            "RETURN record::exists($record);",
                            RecordBinding { record },
                        )
                        .await
                })
            })
            .await
            .expect("read record existence")
            .expect("record existence query returns one value")
    }

    #[test]
    fn lifecycle_conversion_rejects_missing_all_five_scope_fields() {
        let event = LedgerEvent::Start(ProcessStart::new(
            ProcessEngineKind::MechanicalJob,
            "process-ledger-test",
            Some("WP-1".to_owned()),
        ));
        let error = LifecycleRow::try_from(&event)
            .expect_err("an unattributed ProcessLedger write must fail before storage access");
        assert!(error.to_string().contains(
            "all five non-empty ResourceScope fields are required for ProcessLedger writes"
        ));
    }

    #[test]
    fn reclaim_scope_rejects_missing_and_one_field_invalid() {
        let valid = Uuid::now_v7().to_string();
        assert!(ReclaimResourceScope::try_from_stored("", "", "", "", "").is_err());
        assert!(ReclaimResourceScope::try_from_stored(
            &valid,
            "not-a-uuid",
            &valid,
            "workspace-a",
            &valid,
        )
        .is_err());
    }

    #[test]
    fn every_surreal_reclaim_statement_binds_all_five_scope_fields() {
        const PREDICATES: [&str; 5] = [
            "owner_account_id = $owner_account_id",
            "actor_principal_id = $actor_principal_id",
            "authenticated_session_id = $authenticated_session_id",
            "access_space_id = $access_space_id",
            "workspace_id = $workspace_id",
        ];
        let statements = [
            CLAIM_SESSION,
            CLAIM_SESSION_PROCESS,
            CLAIM_OWNED_PROCESS,
            CLAIM_FOREIGN_SESSION,
            CLAIM_STALE_OWNED_SESSION,
            RENEW_CLAIM,
            MARK_KILL_STARTED,
            MARK_KILL_SUCCEEDED,
            RELEASE_CLAIM,
            RESOLVE_KILL_SUCCEEDED,
            RESOLVE_KILL_RELEASED,
            IN_PROGRESS_FOR_SESSION,
            IN_PROGRESS_FOR_STALE_OWNER,
            RECOVERY_CLAIM_FOR_SESSION,
            RECOVERY_CLAIM_FOR_STALE_OWNER,
        ];
        for statement in statements {
            for predicate in PREDICATES {
                assert!(
                    statement.contains(predicate),
                    "missing exact ResourceScope predicate `{predicate}`"
                );
            }
        }
        for statement in [
            CLAIM_FOREIGN_SESSION,
            CLAIM_STALE_OWNED_SESSION,
            IN_PROGRESS_FOR_SESSION,
            IN_PROGRESS_FOR_STALE_OWNER,
        ] {
            for predicate in PREDICATES {
                assert_eq!(
                    statement.matches(predicate).count(),
                    2,
                    "outer row and authorized-set subquery must both bind `{predicate}`"
                );
            }
        }
    }

    #[tokio::test]
    async fn second_event_identity_conflict_rolls_back_entire_surreal_batch() {
        let (_directory, storage, store) = open_test_store().await;
        let process_uuid = Uuid::now_v7();
        let start = scoped_start(process_uuid);
        let mut conflicting_start = start.clone();
        conflicting_start.os_pid = Some(41002);

        let error = store
            .write_batch(vec![
                LedgerEvent::Start(start),
                LedgerEvent::Start(conflicting_start),
            ])
            .await
            .expect_err("second identity conflict must reject the batch");
        assert!(matches!(
            error,
            ProcessLedgerError::StartIdentityConflict {
                process_uuid: rejected_uuid,
                ..
            } if rejected_uuid == process_uuid
        ));

        assert!(
            !record_exists(
                &storage,
                RecordId::new(PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string())
            )
            .await,
            "a conflicting second event must roll back the first lifecycle row"
        );
        assert!(
            !record_exists(
                &storage,
                RecordId::new(
                    "kernel_event_ledger",
                    format!("process-lifecycle-{process_uuid}-start")
                )
            )
            .await,
            "a conflicting second event must roll back the first EventLedger row"
        );
        storage.shutdown().await.expect("shutdown test store");
    }

    #[tokio::test]
    async fn final_lifecycle_mismatch_fails_closed_before_commit() {
        let (_directory, storage, store) = open_test_store().await;
        let process_uuid = Uuid::now_v7();
        let start = scoped_start(process_uuid);
        store
            .write_batch(vec![LedgerEvent::Start(start.clone())])
            .await
            .expect("seed authoritative lifecycle");

        let scope = exact_scope(&start.metadata_jsonb).expect("test metadata has exact scope");
        let tampered_rows = storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .execute_returning(
                            "UPDATE $record SET metadata.verification_tamper = true WHERE owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id AND authenticated_session_id = $authenticated_session_id AND access_space_id = $access_space_id AND workspace_id = $workspace_id RETURN AFTER;",
                            TamperBindings {
                                record: RecordId::new(
                                    PROCESS_LEDGER_TABLE_NAME,
                                    process_uuid.to_string(),
                                ),
                                owner_account_id: scope[0].clone(),
                                actor_principal_id: scope[1].clone(),
                                authenticated_session_id: scope[2].clone(),
                                access_space_id: scope[3].clone(),
                                workspace_id: scope[4].clone(),
                            },
                        )
                        .await
                })
            })
            .await
            .expect("tamper lifecycle fixture");
        assert_eq!(
            tampered_rows, 1,
            "fixture tamper must affect one scoped row"
        );

        let error = store
            .write_batch(vec![LedgerEvent::Start(start)])
            .await
            .expect_err("final lifecycle mismatch must fail closed");
        assert!(
            error
                .to_string()
                .contains("PROCESS_LEDGER_VERIFICATION_MISMATCH:0"),
            "verification failure marker must survive transaction rollback: {error}"
        );
        storage.shutdown().await.expect("shutdown test store");
    }

    /// The clean-up after a restart leaves the row of an adopted watcher alone and still takes the other row of the same
    /// session. No claim takes the watcher either.
    #[tokio::test]
    async fn mt172_the_row_of_an_adopted_watcher_is_never_reclaimed() {
        let (_directory, storage, store) = open_test_store().await;
        let free = std::net::UdpSocket::bind("127.0.0.1:0").expect("a port").local_addr().expect("its address");
        let owner = ProcessRuntimeOwner {
            runtime_instance_id: Uuid::now_v7(),
            host_scope_id: "this-host".to_owned(),
            lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
            lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
            lease_address: "127.0.0.1".to_owned(),
            lease_port: free.port(),
        };
        let (watcher, other, session) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7().to_string());
        let metadata = exact_scope_metadata();
        let values = exact_scope(&metadata).expect("exact scope");
        let scope = ReclaimResourceScope::try_from_stored(&values[0], &values[1], &values[2], &values[4], &values[3])
            .expect("typed scope");
        let mut adopted = metadata.clone();
        adopted["palmistry_original_start_hash"] = serde_json::json!("33".repeat(32));
        let start = |process: Uuid, adapter: &str, metadata: Value| {
            LedgerEvent::Start(
                scoped_start(process)
                    .with_parent_session_id(session.clone())
                    .with_sandbox_adapter_id(adapter)
                    .with_sandbox_internal_id(process.to_string())
                    .with_runtime_owner(owner.clone())
                    .with_metadata_jsonb(metadata),
            )
        };
        store
            .write_batch(vec![
                start(watcher, CRASH_WATCHER_ADAPTERS[0], adopted),
                start(other, "reclaim-test-adapter", metadata),
            ])
            .await
            .expect("store both rows");
        let this_backend = Uuid::now_v7();
        let source = SurrealModelLaneStaleSessionSource::new(
            storage.clone(),
            EmbeddedRuntimeInstanceDescriptor {
                instance_id: this_backend,
                host_scope_id: "this-host".to_owned(),
                lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
                loopback_address: "127.0.0.1".parse().expect("a loopback address"),
                loopback_port: 1,
            },
        )
        .with_dead_owner_confirmation_gap(Duration::ZERO);

        let sets = source.restart_process_sets().await.expect("look for rows of an ended backend");
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0].authorized_process_uuids, [other]);
        let claimed = store
            .active_foreign_owner_processes_for_session(&scope, &session, this_backend, &[other])
            .await
            .expect("claim the other row");
        assert_eq!(claimed.iter().map(|row| row.process_uuid).collect::<Vec<_>>(), [other]);

        // The kill of the other row goes on by the same lists, after a restart and for a stale session.
        let stale = source.stale_lifecycle_rows(true).await.expect("look for rows of a stale session");
        assert_eq!(stale.iter().map(|row| row.process_uuid).collect::<Vec<_>>(), [other]);
        let (backend, host) = (owner.runtime_instance_id, owner.host_scope_id.as_str());
        let mut process = claimed.into_iter().next().expect("the claimed row");
        for status in [ReclaimKillOperationStatus::Failed, ReclaimKillOperationStatus::Succeeded] {
            let kill = process.reclaim_claim.kill_operation_uuid;
            store.mark_reclaim_kill_started(&process, &process.reclaim_claim).await.expect("start the kill");
            let after_restart = store
                .in_progress_kill_operations_for_session(&scope, &session, this_backend, &[other], 2)
                .await
                .expect("look after a restart");
            let of_stale = store
                .in_progress_kill_operations_for_stale_owner(&scope, &session, backend, host, &[other], 2)
                .await
                .expect("look for a stale session");
            assert_eq!((after_restart.len(), of_stale.len()), (1, 1));
            assert!(store
                .claimed_recovery_process_for_stale_owner(&scope, &session, backend, host, &[other], other, kill)
                .await
                .expect("read the claim of a stale session")
                .is_some());
            let recovered = store
                .claimed_recovery_process_for_session(&scope, &session, this_backend, &[other], other, kill)
                .await
                .expect("read the claim after a restart")
                .expect("the claim is found");
            store
                .resolve_reclaim_kill_operation(&recovered, &[other], Some(this_backend), status)
                .await
                .expect("record how the kill ended");
            if status == ReclaimKillOperationStatus::Failed {
                let bindings = SurrealProcessLedgerStore::claim_bindings(
                    &scope, &session, other, backend, host, this_backend, vec![other],
                );
                let mut rows = store.claim_rows(CLAIM_STALE_OWNED_SESSION, bindings).await.expect("claim it again");
                process = rows.pop().expect("the released row is claimed again");
            }
        }

        for (name, statement) in [
            ("session", CLAIM_SESSION),
            ("process", CLAIM_SESSION_PROCESS),
            ("owned process", CLAIM_OWNED_PROCESS),
            ("foreign owner", CLAIM_FOREIGN_SESSION),
            ("stale session", CLAIM_STALE_OWNED_SESSION),
        ] {
            let bindings = SurrealProcessLedgerStore::claim_bindings(
                &scope, &session, watcher, owner.runtime_instance_id, &owner.host_scope_id, this_backend,
                vec![watcher, other],
            );
            let rows = store.claim_rows(statement, bindings).await.expect(name);
            assert!(rows.iter().all(|row| row.process_uuid != watcher), "{name}");
        }
        storage.shutdown().await.expect("shutdown test store");
    }

    /// Only an adopted watcher of this host that is gone gets a STOP. The PID of this test stands for a PID that is
    /// used again when the birth time differs, and PID 0 for a look without an answer.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn mt172_only_an_adopted_watcher_that_is_gone_gets_its_stop() {
        #[derive(Debug, SurrealValue)]
        struct NoBindings {}

        let (_directory, storage, store) = open_test_store().await;
        let pid = std::process::id();
        let birth = crate::sandbox::handshake_native::process_creation_time_100ns(pid).expect("the own birth time");
        let gone = Uuid::now_v7();
        let row = |process: Uuid, pid: u32, birth: u64, adopted: bool, host: &str| {
            let mut metadata = exact_scope_metadata();
            metadata["os_creation_time_100ns"] = serde_json::json!(birth);
            if adopted {
                metadata["palmistry_original_start_hash"] = serde_json::json!("33".repeat(32));
            }
            LedgerEvent::Start(
                scoped_start(process)
                    .with_os_pid(pid)
                    .with_sandbox_adapter_id(CRASH_WATCHER_ADAPTERS[0])
                    .with_runtime_owner(ProcessRuntimeOwner {
                        runtime_instance_id: Uuid::from_u128(1),
                        host_scope_id: host.to_owned(),
                        lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
                        lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
                        lease_address: "127.0.0.1".to_owned(),
                        lease_port: 1,
                    })
                    .with_metadata_jsonb(metadata),
            )
        };
        store
            .write_batch(vec![
                row(gone, pid, birth + 1, true, "this-host"),
                row(Uuid::now_v7(), pid, birth, true, "this-host"),
                row(Uuid::now_v7(), 0, birth, true, "this-host"),
                row(Uuid::now_v7(), pid, birth + 1, false, "this-host"),
                row(Uuid::now_v7(), pid, birth + 1, true, "another-host"),
            ])
            .await
            .expect("store the watcher rows");
        for stopped in [1, 0] {
            let seen = store.stop_ended_watchers("this-host", &|| false).await.expect("look at the watchers");
            assert_eq!((seen.stopped, seen.running, seen.unknown), (stopped, 1, 1), "{seen:?}");
            assert!(seen.row_errors.is_empty(), "{seen:?}");
            let ended = storage
                .with_data_operation(|database| {
                    Box::pin(async move {
                        database
                            .query_values::<Uuid, _>(
                                "SELECT VALUE process_uuid FROM kernel_process_lifecycle WHERE stopped_at != NONE \
                                    AND stop_reason = 'observed_ended' AND exit_code = NONE;",
                                NoBindings {},
                            )
                            .await
                    })
                })
                .await
                .expect("read the ended rows");
            assert_eq!(ended, [gone]);
        }
        storage.shutdown().await.expect("shutdown test store");
    }

    #[tokio::test]
    async fn expired_kill_claim_is_claimable_again() {
        let (_directory, storage, store) = open_test_store().await;
        let process_uuid = Uuid::now_v7();
        let session_id = format!("session-{}", Uuid::now_v7());
        let start = scoped_start(process_uuid)
            .with_parent_session_id(session_id.clone())
            .with_sandbox_adapter_id("reclaim-test-adapter")
            .with_sandbox_internal_id(process_uuid.to_string());
        let values = exact_scope(&start.metadata_jsonb).expect("test metadata has exact scope");
        let scope = ReclaimResourceScope::try_from_stored(
            &values[0], &values[1], &values[2], &values[4], &values[3],
        )
        .expect("typed test scope");
        store
            .write_batch(vec![LedgerEvent::Start(start)])
            .await
            .expect("seed reclaimable START");

        let first = store
            .active_process_for_session(&scope, &session_id, process_uuid)
            .await
            .expect("first claim query")
            .expect("open row is claimable");
        store
            .mark_reclaim_kill_started(&first, &first.reclaim_claim)
            .await
            .expect("persist kill start");
        assert!(
            store
                .active_process_for_session(&scope, &session_id, process_uuid)
                .await
                .expect("claim query under a live lease")
                .is_none(),
            "a live lease excludes a second claim"
        );

        // A minute passes: the lease of 30 seconds ends, and the claim stays well-formed.
        let aged_rows = storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .execute_returning(
                            "UPDATE $record SET \
                                 reclaim_claimed_at_unix_ms = reclaim_claimed_at_unix_ms - 60000, \
                                 reclaim_lease_expires_at_unix_ms = reclaim_lease_expires_at_unix_ms - 60000, \
                                 metadata.reclaim_claim.claimed_at_unix_ms = metadata.reclaim_claim.claimed_at_unix_ms - 60000, \
                                 metadata.reclaim_claim.lease_expires_at_unix_ms = metadata.reclaim_claim.lease_expires_at_unix_ms - 60000 \
                             WHERE owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id AND authenticated_session_id = $authenticated_session_id AND access_space_id = $access_space_id AND workspace_id = $workspace_id RETURN AFTER;",
                            TamperBindings {
                                record: RecordId::new(
                                    PROCESS_LEDGER_TABLE_NAME,
                                    process_uuid.to_string(),
                                ),
                                owner_account_id: values[0].clone(),
                                actor_principal_id: values[1].clone(),
                                authenticated_session_id: values[2].clone(),
                                access_space_id: values[3].clone(),
                                workspace_id: values[4].clone(),
                            },
                        )
                        .await
                })
            })
            .await
            .expect("age the claim");
        assert_eq!(aged_rows, 1, "exactly one claim must age");

        let retried = store
            .active_process_for_session(&scope, &session_id, process_uuid)
            .await
            .expect("claim query after the lease")
            .expect("an expired kill claim is claimable again");
        assert_eq!(
            retried.reclaim_claim.kill_operation_uuid, first.reclaim_claim.kill_operation_uuid,
            "the retry continues the same kill operation"
        );
        assert_eq!(retried.reclaim_claim.generation, first.reclaim_claim.generation + 1);
        assert_ne!(retried.reclaim_claim.claimant_uuid, first.reclaim_claim.claimant_uuid);
        store
            .mark_reclaim_kill_started(&retried, &retried.reclaim_claim)
            .await
            .expect("persist retried kill start");
        store
            .renew_reclaim_claim(&retried, &retried.reclaim_claim)
            .await
            .expect("renew the retried kill claim");
        storage.shutdown().await.expect("shutdown test store");
    }
}
