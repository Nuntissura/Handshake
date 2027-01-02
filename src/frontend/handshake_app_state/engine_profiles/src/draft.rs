//! The profile that a person looks at or edits, and the change it makes.

use handshake_dexterity::{
    Device, Engine, EngineProfile, Error, Model, ModelFormat, Preset, Registry, Sampling,
};

use crate::wire::{ChangeRequest, ProfileChange, ProfileDefinition, ProfileRegistry, ProfileSnapshot};

#[derive(Debug, Clone)]
pub struct Draft {
    /// The stored profile under the draft. None for a new one.
    pub stored: Option<ProfileSnapshot>,
    pub profile: EngineProfile,
    pub read_only: bool,
    head_generation: u64,
    registry_generation: u64,
    active_generation: u64,
}

impl Draft {
    pub fn new(registry: &ProfileRegistry) -> Self {
        Self {
            stored: None,
            read_only: false,
            head_generation: 0,
            registry_generation: registry.registry_generation,
            active_generation: registry.active_generation,
            profile: EngineProfile {
                id: String::new(),
                revision: 1,
                model: Model {
                    id: String::new(),
                    format: ModelFormat::QairtW4a16,
                    content_sha256: String::new(),
                    compiled_context: None,
                },
                engine: Engine::GenieXQairt,
                device: Device::Npu,
                preset: Preset {
                    name: String::new(),
                    context_limit: 0,
                    max_tokens: 0,
                    sampling: Sampling::Qairt { temperature: 0.0, seed: 0 },
                },
            },
        }
    }

    /// None when the profile is deleted.
    pub fn of(registry: &ProfileRegistry, stored: &ProfileDefinition) -> Option<Self> {
        let snapshot = stored.revisions.last().filter(|_| !stored.tombstoned)?;
        Some(Self {
            stored: Some(snapshot.clone()),
            profile: snapshot.profile.clone(),
            read_only: false,
            head_generation: stored.head_generation,
            registry_generation: registry.registry_generation,
            active_generation: registry.active_generation,
        })
    }

    pub fn is_valid(&self) -> bool {
        self.profile.validate().is_ok()
            && self.stored.as_ref().is_none_or(|stored| {
                self.profile.id == stored.profile.id && stored.profile.revision < u64::MAX
            })
    }

    /// What is still wrong. The asset names the numbers when a limit does not fit.
    pub fn problem(&self) -> String {
        match self.profile.validate() {
            Err(
                error @ (Error::MissingModelContext
                | Error::ContextExceedsModel { .. }
                | Error::AnswerExceedsContext { .. }),
            ) => format!("This cannot be saved: {error}."),
            _ => "Complete the identity, artifact digest and compatible settings.".to_owned(),
        }
    }

    pub fn save(&self) -> Option<ChangeRequest> {
        if self.read_only || !self.is_valid() {
            return None;
        }
        let mut profile = self.profile.clone();
        profile.revision = match &self.stored {
            Some(stored) => stored.profile.revision.checked_add(1)?,
            None => 1,
        };
        let resolved = Registry::new(vec![profile.clone()]).and_then(|all| all.resolve(&profile.id)).ok()?;
        let snapshot = ProfileSnapshot {
            profile: resolved.profile().clone(),
            fingerprint: resolved.fingerprint().to_owned(),
        };
        let mutation = match &self.stored {
            Some(stored) => ProfileChange::NewRevision {
                expected_head: stored.identity(),
                expected_head_generation: self.head_generation,
                snapshot,
            },
            None => ProfileChange::Create { snapshot },
        };
        Some(self.request("operator_engine_profile_save", mutation))
    }

    pub fn activate(&self) -> Option<ChangeRequest> {
        let mutation = ProfileChange::Activate {
            expected_head: self.stored.as_ref()?.identity(),
            expected_head_generation: self.head_generation,
        };
        Some(self.request("operator_engine_profile_activate", mutation))
    }

    pub fn delete(&self) -> Option<ChangeRequest> {
        let mutation = ProfileChange::Tombstone {
            expected_head: self.stored.as_ref()?.identity(),
            expected_head_generation: self.head_generation,
        };
        Some(self.request("operator_engine_profile_delete", mutation))
    }

    fn request(&self, reason: &str, mutation: ProfileChange) -> ChangeRequest {
        ChangeRequest {
            request_id: uuid::Uuid::new_v4(),
            reason: reason.to_owned(),
            expected_registry_generation: self.registry_generation,
            expected_active_generation: self.active_generation,
            mutation,
        }
    }
}
