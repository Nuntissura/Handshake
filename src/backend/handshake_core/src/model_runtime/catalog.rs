//! Shared, enumerable, labeled model catalog (WP-1 MT-014).
//!
//! MT-003 wires the default `LlmClient` to the embedded `ModelRuntime` but the
//! `ModelRegistry` it registers the model into is a throwaway single-entry map
//! buried as a private field inside `LocalRouter` — not shared, not enumerable,
//! and its per-boot UUIDv7 has no exposed label join. That blocks diagnostics
//! labeling (MT-008), the operator model-picker (MT-012), and any surface that
//! needs to *list* the configured local model.
//!
//! [`ModelCatalog`] is the thin, shared enumeration/label surface over that same
//! boot `ModelRegistry` (the SAME `Arc<ModelRegistry>` `LocalRouter` routes
//! through — NOT a second registry world). It provides:
//!
//!   * [`ModelCatalog::list`] — enumerate the configured local model(s) with a
//!     label (`display_name`/`base_model_tag`) and READY state. Empty registry
//!     yields an empty list (never a panic/blank).
//!   * A STABLE CROSS-SESSION anchor (`artifact_sha256`) exposed ALONGSIDE the
//!     per-boot UUIDv7. `ModelId::new_v7()` is re-minted every boot, so a
//!     diagnostic keyed only on the UUIDv7 fragment cannot correlate the same
//!     artifact across restarts; the artifact sha256 (and `base_model_tag`) do.
//!   * [`ModelCatalog::label_for`] — resolve a `model_id` to a human label; an
//!     UNKNOWN id yields a stable sentinel label ([`UNKNOWN_MODEL_LABEL`]),
//!     never a panic or an empty string.
//!   * [`ModelCatalog::record_selection_decision`] — record a model-selection
//!     decision as an auditable Flight Recorder (Tier-1 business-event ledger)
//!     event, distinct from a launch/inference event, per master-spec
//!     §4.3.9.4.4 ("record the selection decision as an auditable event").
//!
//! Durability posture: this is the live shared dispatch projection over the
//! same `ModelRegistry` used by `LocalRouter`. The configured artifact-to-
//! adapter selection is durably guarded by [`super::ModelRegistryStore`] in
//! embedded SurrealDB before this cache is exposed [CX-503R]. The catalog
//! does not create a
//! second database registry and it never treats a stale per-boot UUID as a
//! restart identity.

use std::{collections::HashMap, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::flight_recorder::{
    FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
    RecorderError,
};

use super::built_in_profile::BuiltInModel;
use super::{
    ModelId, ModelRegistration, ModelRegistry, ModelRuntimeAvailability, ModelRuntimeRole,
};

/// Stable sentinel label for a `model_id` that is not present in the catalog.
/// Diagnostics render this instead of the raw opaque UUID or a blank so an
/// unlabelable model is visibly typed rather than silently empty.
pub const UNKNOWN_MODEL_LABEL: &str = "unknown model";

/// Stable Flight Recorder event key for a recorded model-selection decision.
/// Distinct from launch/inference events (`llm_inference`, session lifecycle).
pub const MODEL_SELECTION_FR_EVENT: &str = "FR-EVT-MODEL-SELECTION-RECORDED";

/// One enumerable, labeled model entry projected from a [`ModelRegistration`].
///
/// Carries BOTH the per-boot identity (`model_id`, a re-minted UUIDv7) and the
/// stable cross-session anchor (`artifact_sha256`) so a consumer can group by
/// whichever identity its lifetime needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogEntry {
    /// Per-boot UUIDv7 identity (re-minted every boot; keys routing this run).
    pub model_id: String,
    /// Human label for the model. Derived from `base_model_tag` today (the boot
    /// registration carries the operator's display name as the base model tag);
    /// exposed as a distinct field so a future dedicated display name can
    /// diverge without breaking consumers.
    pub display_name: String,
    /// The registration's base model tag (label; non-unique across entries).
    pub base_model_tag: String,
    /// STABLE cross-session anchor: the model artifact sha256 (hex). Survives
    /// restarts even though `model_id` is re-minted, so diagnostics/pickers can
    /// correlate "the same artifact" across boots.
    pub artifact_sha256: String,
    /// Filesystem path to the registered local model artifact. This lets launch
    /// surfaces resolve an operator-selected `model_id` into the exact artifact
    /// the local runtime integrity gate needs, without inventing a second
    /// catalog lookup path.
    pub artifact_path: String,
    /// Which runtime adapter hosts the model (`llama_cpp` | `candle`).
    pub runtime_binding: String,
    /// Persisted registration role. This is the authority for completion
    /// selection eligibility; embedding capability alone is not.
    pub runtime_role: ModelRuntimeRole,
    /// Whether this registration may become the default completion route.
    pub default_selectable: bool,
    /// Whether this model is explicitly declared safe for embedding calls.
    pub supports_embedding: bool,
    /// Declared embedding dimensionality when `supports_embedding=true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_dimension: Option<usize>,
    /// READY state (master-spec §4.3.9.4.4): the model is loaded and routable
    /// this run. Derived from the registry's loaded-model marker.
    pub ready: bool,
}

impl ModelCatalogEntry {
    /// Stable vector-space key for persisted semantic indexes.
    ///
    /// `model_id` is a per-boot routing UUID and must not be used as the durable
    /// identity for rows that survive restart. The artifact hash plus declared
    /// dimension names the embedding space that is safe to compare in pgvector.
    pub fn embedding_space_id(&self) -> Option<String> {
        self.embedding_dimension
            .map(|dim| format!("embedspace:{}:dim:{dim}", self.artifact_sha256))
    }
}

/// Shared, enumerable, labeled view over the boot [`ModelRegistry`].
///
/// Holds the SAME `Arc<ModelRegistry>` that `LocalRouter` routes through, so the
/// catalog can never drift from the registry that actually dispatches. Cheap to
/// clone (an `Arc` bump).
#[derive(Clone)]
pub struct ModelCatalog {
    registry: Arc<ModelRegistry>,
    #[cfg(feature = "test-utils")]
    role_projection: Arc<std::sync::Mutex<Option<CatalogRoleProjection>>>,
    runtime_roles: HashMap<ModelId, ModelRuntimeRole>,
    active_embedding_model_id: Option<ModelId>,
    runtime_availability: Arc<std::sync::RwLock<Arc<ModelRuntimeAvailability>>>,
    /// What the files of the models of the built-in engines say, by model id. Read once; a load checks again.
    built_in: Arc<std::sync::Mutex<HashMap<String, Result<BuiltInModel, &'static str>>>>,
    /// The models of the person's folder that have an engine profile. `list` leaves them out: nothing loaded them.
    on_demand: Arc<std::sync::RwLock<Vec<ModelCatalogEntry>>>,
    /// The loaded models that a chat can use again. Here because every coordinator of this backend shares the catalog.
    chat_models: Arc<super::chat_models::ChatModels>,
}

impl ModelCatalog {
    /// Wraps a shared boot registry as an enumeration/label surface.
    pub fn from_registry(registry: Arc<ModelRegistry>) -> Arc<Self> {
        let runtime_roles = registry
            .list()
            .into_iter()
            .map(|registration| (registration.model_id, ModelRuntimeRole::Completion))
            .collect();
        Arc::new(Self {
            registry,
            runtime_roles,
            #[cfg(feature = "test-utils")]
            role_projection: Arc::new(std::sync::Mutex::new(None)),
            active_embedding_model_id: None,
            runtime_availability: Arc::new(std::sync::RwLock::new(Arc::new(
                ModelRuntimeAvailability::default(),
            ))),
            built_in: Arc::default(),
            on_demand: Arc::default(),
            chat_models: Arc::default(),
        })
    }

    /// Wrap a shared boot registry with the explicit role authority recovered
    /// from the durable registry transaction.
    pub fn from_registry_with_roles(
        registry: Arc<ModelRegistry>,
        runtime_roles: HashMap<ModelId, ModelRuntimeRole>,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            runtime_roles,
            #[cfg(feature = "test-utils")]
            role_projection: Arc::new(std::sync::Mutex::new(None)),
            active_embedding_model_id: None,
            runtime_availability: Arc::new(std::sync::RwLock::new(Arc::new(
                ModelRuntimeAvailability::default(),
            ))),
            built_in: Arc::default(),
            on_demand: Arc::default(),
            chat_models: Arc::default(),
        })
    }

    /// Construct the production catalog with the embedded-SurrealDB-restored
    /// embeddings/default routing identity for this boot [CX-503R].
    pub fn from_registry_with_roles_and_embedding_default(
        registry: Arc<ModelRegistry>,
        runtime_roles: HashMap<ModelId, ModelRuntimeRole>,
        active_embedding_model_id: Option<ModelId>,
    ) -> Arc<Self> {
        super::model_folder::remove_left_copies_at_start();
        Arc::new(Self {
            registry,
            runtime_roles,
            #[cfg(feature = "test-utils")]
            role_projection: Arc::new(std::sync::Mutex::new(None)),
            active_embedding_model_id,
            runtime_availability: Arc::new(std::sync::RwLock::new(Arc::new(
                ModelRuntimeAvailability::default(),
            ))),
            built_in: Arc::default(),
            on_demand: Arc::default(),
            chat_models: Arc::default(),
        })
    }

    /// An empty catalog (no configured local models). Deterministic empty-list
    /// behavior for the no-local-model boot path and for consumers/tests.
    pub fn empty() -> Arc<Self> {
        super::model_folder::remove_left_copies_at_start();
        Arc::new(Self {
            registry: Arc::new(ModelRegistry::default()),
            runtime_roles: HashMap::new(),
            #[cfg(feature = "test-utils")]
            role_projection: Arc::new(std::sync::Mutex::new(None)),
            active_embedding_model_id: None,
            runtime_availability: Arc::new(std::sync::RwLock::new(Arc::new(
                ModelRuntimeAvailability::default(),
            ))),
            built_in: Arc::default(),
            on_demand: Arc::default(),
            chat_models: Arc::default(),
        })
    }

    pub(crate) fn snapshot_role_bound_registrations(
        &self,
    ) -> Result<(Vec<super::RoleBoundModelRegistration>, Option<ModelId>), super::ModelRegistryPersistenceError> {
        let availability = self.runtime_availability.read().map_err(|_| {
            super::ModelRegistryPersistenceError::InvalidRegistration("catalog availability binding is poisoned".into())
        })?;
        let registrations = availability.snapshot_role_bound_registrations(&self.registry, &self.runtime_roles)?;
        if let Some(id) = self.active_embedding_model_id {
            if !registrations.iter().any(|item| item.registration.model_id == id
                && item.runtime_role == ModelRuntimeRole::Embedding) {
                return Err(super::ModelRegistryPersistenceError::InvalidRegistration(
                    "catalog embedding default is absent from its complete committed role-bound set".into()));
            }
        }
        Ok((registrations, self.active_embedding_model_id))
    }

    /// Call only after the complete original-plus-additional boot set has been
    /// durably persisted and read back, and every supplied runtime load succeeded.
    pub(crate) fn publish_loaded_registrations(
        &self, additions: &[super::RoleBoundModelRegistration],
        loaded_runtimes: &[(ModelId, Arc<dyn super::ModelRuntime>)],
    ) -> Result<u64, super::ModelRegistryPersistenceError> {
        let invalid = |reason: &str| super::ModelRegistryPersistenceError::InvalidRegistration(reason.into());
        if additions.len() != loaded_runtimes.len() {
            return Err(invalid("additional registrations require an exact loaded-runtime set"));
        }
        let mut checked_ids = std::collections::HashSet::new();
        for (id, runtime) in loaded_runtimes {
            if !checked_ids.insert(*id) { return Err(invalid("loaded-runtime set contains a duplicate model identity")); }
            let registration = additions.iter().find(|item| item.registration.model_id == *id)
                .ok_or_else(|| invalid("loaded runtime does not belong to the additional registration set"))?;
            let actual = runtime.capabilities(*id).map_err(|error| invalid(&error.to_string()))?;
            if actual != &registration.registration.declared_capabilities {
                return Err(invalid("loaded runtime capabilities differ from its committed registration"));
            }
        }
        let availability = self.runtime_availability.read().map_err(|_| invalid("catalog availability binding is poisoned"))?;
        availability.publish_loaded_registrations(&self.registry, &self.runtime_roles, additions)
    }

    pub fn bind_runtime_availability(&self, availability: Arc<ModelRuntimeAvailability>) {
        *self
            .runtime_availability
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = availability;
    }

    pub(crate) fn chat_models(&self) -> &Arc<super::chat_models::ChatModels> {
        &self.chat_models
    }

    pub fn runtime_availability_revision(&self) -> u64 {
        self.runtime_availability
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .revision()
    }

    /// Enumerate every registered local model, labeled. Empty registry yields an
    /// empty `Vec` (never a panic). Ordering follows `ModelRegistry::list`
    /// (stable, model_id-sorted).
    pub fn list(&self) -> Vec<ModelCatalogEntry> {
        let availability = self
            .runtime_availability
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut entries = self.registry
            .list()
            .into_iter()
            .map(|reg| self.to_entry(reg, None))
            .collect::<Vec<_>>();
        entries.extend(
            availability
                .replacements()
                .into_iter()
                .map(|(reg, role)| self.to_entry(&reg, Some(role))),
        );
        entries.sort_by(|left, right| left.model_id.cmp(&right.model_id));
        entries
    }

    /// The number of models the catalog can enumerate.
    pub fn len(&self) -> usize {
        self.list().len()
    }

    /// Whether the catalog has no configured local models.
    pub fn is_empty(&self) -> bool {
        self.list().is_empty()
    }

    /// A model that is loaded only for a run, by the loading policy of the chat models. The same file and engine
    /// keep their id while the backend runs.
    pub(crate) fn add_on_demand(&self, path: &str, binding: &str, name: &str, artifact_sha256: &str) -> ModelCatalogEntry {
        let mut entries = self.on_demand.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        let same = |entry: &ModelCatalogEntry| entry.artifact_path == path && entry.runtime_binding == binding;
        if let Some(entry) = entries.iter().find(|entry| same(entry) && entry.artifact_sha256 == artifact_sha256) {
            return entry.clone();
        }
        // The file changed: what was said about the old one no longer holds.
        entries.retain(|entry| !same(entry));
        let entry = ModelCatalogEntry {
            model_id: Uuid::now_v7().to_string(),
            display_name: name.to_owned(),
            base_model_tag: name.to_owned(),
            artifact_sha256: artifact_sha256.to_owned(),
            artifact_path: path.to_owned(),
            runtime_binding: binding.to_owned(),
            runtime_role: ModelRuntimeRole::Completion,
            default_selectable: true,
            supports_embedding: false,
            embedding_dimension: None,
            ready: true,
        };
        entries.push(entry.clone());
        entry
    }

    fn on_demand_entries(&self) -> Vec<ModelCatalogEntry> {
        self.on_demand.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Resolve a `model_id` (UUIDv7 string) to a human label. An unparseable or
    /// unknown id yields the stable [`UNKNOWN_MODEL_LABEL`] sentinel — never a
    /// panic, never an empty string.
    pub fn label_for(&self, model_id: &str) -> String {
        match self.entry(model_id) {
            Some(entry) => entry.base_model_tag,
            None => UNKNOWN_MODEL_LABEL.to_string(),
        }
    }

    /// The stable cross-session anchor (artifact sha256, hex) for a `model_id`,
    /// or `None` when the id is unknown. Consumers that must correlate a model
    /// across restarts key on this, not on the per-boot UUIDv7.
    pub fn stable_anchor(&self, model_id: &str) -> Option<String> {
        self.entry(model_id).map(|entry| entry.artifact_sha256)
    }

    /// Resolve a current catalog entry by the existing canonical cross-session
    /// artifact SHA-256 anchor.
    pub fn entry_for_stable_anchor(&self, artifact_sha256: &str) -> Option<ModelCatalogEntry> {
        let anchor = artifact_sha256.trim();
        if anchor.len() != 64
            || !anchor
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }
        let mut entries = self.list();
        entries.extend(self.on_demand_entries());
        // A run with an Engine Profile keeps the digest of all files of a safetensors model as its anchor.
        entries.iter().find(|entry| entry.artifact_sha256 == anchor)
            .or_else(|| entries.iter().find(|entry| self.built_in_model(entry)
                .is_some_and(|model| model.is_ok_and(|model| model.content_sha256 == anchor))))
            .cloned()
    }

    /// What the files of a model of a built-in engine say, or the code why it can have no profile. `None` for a model
    /// of another engine. The first call reads files.
    pub fn built_in_model(&self, entry: &ModelCatalogEntry) -> Option<Result<BuiltInModel, &'static str>> {
        let known = self.built_in.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&entry.model_id).cloned();
        if let Some(model) = known {
            return Some(model);
        }
        let described = super::built_in_profile::describe(entry)?;
        if described != Err(super::built_in_profile::MODEL_FILES_UNREADABLE) {
            self.built_in.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(entry.model_id.clone(), described.clone());
        }
        Some(described)
    }

    /// The model that an Engine Profile names: the same engine and the same content, and for a built-in engine also
    /// the format and the context length that its files state.
    /// A model of the person's folder is taken in here, at the first use of its profile.
    pub fn entry_for_engine_profile(&self, profile: &handshake_dexterity::EngineProfile) -> Option<ModelCatalogEntry> {
        self.listed_for_engine_profile(profile).or_else(|| {
            super::model_folder::register_saved(self);
            self.listed_for_engine_profile(profile)
        })
    }

    fn listed_for_engine_profile(&self, profile: &handshake_dexterity::EngineProfile) -> Option<ModelCatalogEntry> {
        let binding = super::built_in_profile::catalog_binding(profile.engine);
        // A model of the person's folder whose file is gone no longer stands for it: after a move, the saved
        // state names the new place.
        let on_demand = self.on_demand_entries().into_iter()
            .filter(|entry| std::path::Path::new(&entry.artifact_path).is_file());
        self.list().into_iter().chain(on_demand)
            .filter(|entry| entry.runtime_binding == binding).find(|entry| {
            if !profile.engine.is_built_in() {
                return entry.artifact_sha256 == profile.model.content_sha256;
            }
            matches!(self.built_in_model(entry), Some(Ok(model)) if model.format == profile.model.format
                && model.content_sha256 == profile.model.content_sha256
                && Some(model.context_length) == profile.model.compiled_context)
        })
    }

    /// The full labeled entry for a `model_id`, or `None` when unknown.
    pub fn entry(&self, model_id: &str) -> Option<ModelCatalogEntry> {
        let uuid = Uuid::parse_str(model_id).ok()?;
        let id = ModelId::from(uuid);
        let availability = self
            .runtime_availability
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some((registration, role)) = availability.replacement(id) {
            return Some(self.to_entry(&registration, Some(role)));
        }
        self.registry.lookup(id).map(|reg| self.to_entry(reg, None))
            .or_else(|| self.on_demand_entries().into_iter().find(|entry| entry.model_id == model_id))
    }

    /// Select a READY embedding-capable model for a required vector dimension.
    /// Returns `None` when no loaded local registration explicitly declares both
    /// embedding support and the exact requested dimensionality.
    pub fn embedding_model_for_dim(&self, dim: usize) -> Option<ModelCatalogEntry> {
        if let Some(active_model_id) = self.active_embedding_model_id {
            let entry = self.entry(&active_model_id.to_string())?;
            return (entry.ready
                && entry.runtime_role == ModelRuntimeRole::Embedding
                && entry.supports_embedding
                && entry.embedding_dimension == Some(dim))
            .then_some(entry);
        }
        self.list().into_iter().find(|entry| {
            entry.ready && entry.supports_embedding && entry.embedding_dimension == Some(dim)
        })
    }

    /// Record a model-selection decision as an auditable EventLedger (Tier-1
    /// Flight Recorder business-event) event, per master-spec §4.3.9.4.4. This
    /// is DISTINCT from a launch/inference event: it captures the decision to
    /// select a model, not the act of running one. The stable cross-session
    /// anchor is recorded alongside the per-boot id so the decision remains
    /// correlatable across restarts. An unknown `model_id` is recorded with the
    /// sentinel label + `unknown` anchor rather than rejected, so the audit
    /// trail is never silently dropped.
    pub async fn record_selection_decision(
        &self,
        recorder: &dyn FlightRecorder,
        selected_model_id: &str,
        actor: &str,
        reason: &str,
    ) -> Result<(), RecorderError> {
        self.record_selection_decision_with_context(
            recorder,
            selected_model_id,
            actor,
            reason,
            Value::Object(serde_json::Map::new()),
        )
        .await
    }

    /// Record a model-selection decision with machine-readable route/UI context.
    /// This keeps lane/provider/worktree fields queryable in the Flight Recorder
    /// payload instead of flattening them into prose.
    pub async fn record_selection_decision_with_context(
        &self,
        recorder: &dyn FlightRecorder,
        selected_model_id: &str,
        actor: &str,
        reason: &str,
        selection_context: Value,
    ) -> Result<(), RecorderError> {
        let anchor = self
            .stable_anchor(selected_model_id)
            .unwrap_or_else(|| "unknown".to_string());
        let label = self.label_for(selected_model_id);
        let mut payload = json!({
            "fr_event": MODEL_SELECTION_FR_EVENT,
            "type": "model_selection_recorded",
            "selected_model_id": selected_model_id,
            "stable_anchor_sha256": anchor,
            "display_name": label,
            "actor": actor,
            "reason": reason,
        });
        if let Value::Object(payload_map) = &mut payload {
            if selection_context
                .as_object()
                .is_some_and(|map| !map.is_empty())
            {
                payload_map.insert("selection_context".to_string(), selection_context);
            }
        }
        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::System,
            Uuid::now_v7(),
            payload,
        )
        .with_model_id(selected_model_id);
        recorder.record_event(event).await
    }

    fn to_entry(
        &self,
        reg: &ModelRegistration,
        replacement_role: Option<ModelRuntimeRole>,
    ) -> ModelCatalogEntry {
        let tag = reg.base_model_tag.as_str().to_string();
        // Production boot provides a complete role map from committed rows.
        // The compatibility constructor assigns Completion explicitly to every
        // registration, so a missing role is treated fail-closed here.
        let runtime_role = replacement_role
            .or_else(|| self.runtime_roles.get(&reg.model_id).copied())
            .unwrap_or(ModelRuntimeRole::Embedding);
        let entry = ModelCatalogEntry {
            model_id: reg.model_id.to_string(),
            display_name: tag.clone(),
            base_model_tag: tag,
            artifact_sha256: hex::encode(reg.sha256),
            artifact_path: reg.artifact_path.to_string_lossy().into_owned(),
            runtime_binding: reg.runtime_binding.adapter_id().to_string(),
            runtime_role,
            default_selectable: runtime_role.default_selectable(),
            supports_embedding: reg.declared_capabilities.supports_embedding,
            embedding_dimension: reg.declared_capabilities.embedding_dimension,
            ready: (self.registry.is_loaded(reg.model_id) || replacement_role.is_some())
                && self
                    .runtime_availability
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_available(reg.model_id),
        };
        #[cfg(feature = "test-utils")]
        let mut entry = entry;
        #[cfg(feature = "test-utils")]
        if let Some(projection) = self.role_projection.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
            if entry == projection.original && self.runtime_availability_revision() == projection.availability_revision {
                entry.runtime_role = ModelRuntimeRole::Embedding;
                entry.default_selectable = false;
            }
        }
        entry
    }
}

#[cfg(feature = "test-utils")]
struct CatalogRoleProjection {
    token: Uuid,
    owner: crate::process_ledger::ProcessRuntimeOwner,
    original: ModelCatalogEntry,
    availability_revision: u64,
}

/// Finite projection of an already loaded catalog entry. No registry, readiness or runtime write.
#[cfg(feature = "test-utils")]
pub struct CatalogRoleProjectionGuard {
    catalog: Arc<ModelCatalog>,
    token: Uuid,
    original: ModelCatalogEntry,
    owner: crate::process_ledger::ProcessRuntimeOwner,
    restored: bool,
    selection_revision: u64,
}

#[cfg(feature = "test-utils")]
impl ModelCatalog {
    pub(crate) fn project_selected_completion_as_embedding(
        self: &Arc<Self>,
        selected_model_id: ModelId,
        owner: crate::process_ledger::ProcessRuntimeOwner,
        selection_revision: u64,
    ) -> Result<CatalogRoleProjectionGuard, String> {
        let original = self.entry(&selected_model_id.to_string()).ok_or("selected catalog model is absent")?;
        if !original.ready || original.runtime_role != ModelRuntimeRole::Completion || !original.default_selectable {
            return Err("selected catalog model is not loaded Completion".into());
        }
        let revision = self.runtime_availability_revision();
        let mut slot = self.role_projection.lock().map_err(|_| "catalog role projection is poisoned")?;
        if slot.is_some() { return Err("catalog already has an active role projection".into()); }
        let token = Uuid::now_v7();
        *slot = Some(CatalogRoleProjection { token, owner: owner.clone(), original: original.clone(), availability_revision: revision });
        drop(slot);
        let guard = CatalogRoleProjectionGuard { catalog: self.clone(), token, original, owner, restored: false, selection_revision };
        let mut expected = guard.original.clone();
        expected.runtime_role = ModelRuntimeRole::Embedding;
        expected.default_selectable = false;
        if self.entry(&selected_model_id.to_string()).as_ref() != Some(&expected)
            || self.runtime_availability_revision() != revision {
            return Err("catalog changed while arming role projection".into());
        }
        Ok(guard)
    }
}

#[cfg(feature = "test-utils")]
impl CatalogRoleProjectionGuard {
    pub(crate) fn was_restored(&self) -> bool { self.restored }

    pub(crate) fn restore(
        &mut self,
        catalog: &Arc<ModelCatalog>,
        owner: &crate::process_ledger::ProcessRuntimeOwner,
        selected_model_id: ModelId,
        selection_revision: u64,
    ) -> Result<(), String> {
        if self.restored || self.selection_revision != selection_revision || !Arc::ptr_eq(catalog, &self.catalog) || owner != &self.owner
            || selected_model_id.to_string() != self.original.model_id {
            return Err("role projection owner, catalog or selected model mismatch".into());
        }
        let mut expected = self.original.clone();
        expected.runtime_role = ModelRuntimeRole::Embedding;
        expected.default_selectable = false;
        if catalog.entry(&self.original.model_id).as_ref() != Some(&expected) {
            return Err("catalog role projection is stale".into());
        }
        let mut slot = catalog.role_projection.lock().map_err(|_| "catalog role projection is poisoned")?;
        let active = slot.as_ref().ok_or("catalog role projection is absent")?;
        if active.token != self.token || active.owner != *owner || active.original != self.original
            || active.availability_revision != catalog.runtime_availability_revision() {
            return Err("catalog role projection is stale or replaced".into());
        }
        *slot = None;
        drop(slot);
        if catalog.entry(&self.original.model_id).as_ref() != Some(&self.original) {
            return Err("catalog Completion restoration was not verified".into());
        }
        self.restored = true;
        Ok(())
    }
}

#[cfg(feature = "test-utils")]
impl Drop for CatalogRoleProjectionGuard {
    fn drop(&mut self) {
        if self.restored { return; }
        let mut slot = self.catalog.role_projection.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.as_ref().is_some_and(|active| active.token == self.token && active.owner == self.owner) {
            *slot = None;
        }
    }
}