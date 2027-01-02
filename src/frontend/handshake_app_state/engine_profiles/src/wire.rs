//! What the backend keeps and takes. The backend refuses a change whose expected generations are old.

use std::collections::BTreeMap;

use handshake_dexterity::EngineProfile;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSnapshot {
    pub profile: EngineProfile,
    pub fingerprint: String,
}

impl ProfileSnapshot {
    pub fn identity(&self) -> ProfileIdentity {
        ProfileIdentity {
            profile_id: self.profile.id.clone(),
            revision: self.profile.revision,
            fingerprint: self.fingerprint.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileIdentity {
    pub profile_id: String,
    pub revision: u64,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileDefinition {
    pub profile_id: String,
    pub revisions: Vec<ProfileSnapshot>,
    pub head_generation: u64,
    pub tombstoned: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileRegistry {
    pub registry_generation: u64,
    pub profiles: Vec<ProfileDefinition>,
    pub active_generation: u64,
    pub active: Option<ProfileIdentity>,
}

impl ProfileRegistry {
    pub fn holds(&self, snapshot: &ProfileSnapshot) -> bool {
        self.profiles.iter().any(|profile| !profile.tombstoned && profile.revisions.last() == Some(snapshot))
    }

    pub fn create(&self, snapshot: ProfileSnapshot, reason: &str) -> ChangeRequest {
        ChangeRequest {
            request_id: uuid::Uuid::new_v4(),
            reason: reason.to_owned(),
            expected_registry_generation: self.registry_generation,
            expected_active_generation: self.active_generation,
            mutation: ProfileChange::Create { snapshot },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProfileChange {
    Create { snapshot: ProfileSnapshot },
    NewRevision { expected_head: ProfileIdentity, expected_head_generation: u64, snapshot: ProfileSnapshot },
    Tombstone { expected_head: ProfileIdentity, expected_head_generation: u64 },
    Activate { expected_head: ProfileIdentity, expected_head_generation: u64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRequest {
    pub request_id: uuid::Uuid,
    pub reason: String,
    pub expected_registry_generation: u64,
    pub expected_active_generation: u64,
    pub mutation: ProfileChange,
}

/// The model folder and its models. An engine field is `None` when that engine opens the model, else why not.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ModelFolderView {
    pub folder: Option<String>,
    pub suggestion: Option<String>,
    pub problem: Option<String>,
    pub genie_x_problem: Option<String>,
    pub models: Vec<FolderModel>,
    #[serde(default)]
    pub chat_formats: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FolderModel {
    pub model: String,
    pub name: String,
    pub detail: String,
    pub candle: Option<String>,
    pub llama_cpp: Option<String>,
    pub genie_x: Option<String>,
    pub candle_memory: Option<String>,
    pub llama_cpp_memory: Option<String>,
}

/// Where the work on the profile of a model stands.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelPreparation {
    Working { done_bytes: u64, total_bytes: u64 },
    Ready { snapshot: ProfileSnapshot, already_saved: bool },
    Failed { reason: String },
}
