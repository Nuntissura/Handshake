use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::storage::StorageError;
use crate::workflows::locus::{
    GOVERNANCE_ARTIFACT_REGISTRY_SCHEMA_ID_V1, GOVERNANCE_ARTIFACT_REGISTRY_SCHEMA_VERSION_V1,
};

pub const GOVERNANCE_ARTIFACT_REGISTRY_SORT_KEY_V1: &str = "registry_id";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GovernanceArtifactKind {
    Codex,
    Protocols,
    Rubrics,
    Checks,
    Templates,
    Schemas,
}

impl GovernanceArtifactKind {
    pub const fn all() -> &'static [Self] {
        const ALL: [GovernanceArtifactKind; 6] = [
            GovernanceArtifactKind::Codex,
            GovernanceArtifactKind::Protocols,
            GovernanceArtifactKind::Rubrics,
            GovernanceArtifactKind::Checks,
            GovernanceArtifactKind::Templates,
            GovernanceArtifactKind::Schemas,
        ];
        &ALL
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Protocols => "protocols",
            Self::Rubrics => "rubrics",
            Self::Checks => "checks",
            Self::Templates => "templates",
            Self::Schemas => "schemas",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernanceArtifactProvenance {
    pub source_artifact: String,
    pub snapshot_version: String,
    pub imported_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernanceArtifactRegistryEntry {
    pub artifact_id: Uuid,
    pub kind: GovernanceArtifactKind,
    pub provenance: GovernanceArtifactProvenance,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernanceArtifactRegistryManifest {
    #[serde(default = "default_governance_artifact_registry_schema_id")]
    pub schema_id: String,
    #[serde(default = "default_governance_artifact_registry_schema_version")]
    pub schema_version: String,
    pub registry_id: Uuid,
    pub entries: Vec<GovernanceArtifactRegistryEntry>,
}

fn default_governance_artifact_registry_schema_id() -> String {
    GOVERNANCE_ARTIFACT_REGISTRY_SCHEMA_ID_V1.to_string()
}

fn default_governance_artifact_registry_schema_version() -> String {
    GOVERNANCE_ARTIFACT_REGISTRY_SCHEMA_VERSION_V1.to_string()
}

#[async_trait]
pub trait GovernanceArtifactRegistryStore: Send + Sync {
    async fn load_manifest(
        &self,
        registry_id: &Uuid,
    ) -> Result<Option<GovernanceArtifactRegistryManifest>, StorageError>;

    async fn save_manifest(
        &self,
        manifest: GovernanceArtifactRegistryManifest,
    ) -> Result<(), StorageError>;

    async fn list_manifests(&self)
        -> Result<Vec<GovernanceArtifactRegistryManifest>, StorageError>;
}

#[derive(Default)]
struct InMemoryGovernanceArtifactRegistryStore {
    manifests: Arc<Mutex<HashMap<Uuid, GovernanceArtifactRegistryManifest>>>,
}

#[async_trait]
impl GovernanceArtifactRegistryStore for InMemoryGovernanceArtifactRegistryStore {
    async fn load_manifest(
        &self,
        registry_id: &Uuid,
    ) -> Result<Option<GovernanceArtifactRegistryManifest>, StorageError> {
        let manifests = self.manifests.lock().await;
        Ok(manifests.get(registry_id).cloned())
    }

    async fn save_manifest(
        &self,
        manifest: GovernanceArtifactRegistryManifest,
    ) -> Result<(), StorageError> {
        if manifest.entries.is_empty() {
            return Err(StorageError::Validation(
                "governance artifact registry manifest cannot be empty",
            ));
        }

        let mut manifests = self.manifests.lock().await;
        manifests.insert(manifest.registry_id, manifest);
        Ok(())
    }

    async fn list_manifests(
        &self,
    ) -> Result<Vec<GovernanceArtifactRegistryManifest>, StorageError> {
        let manifests = self.manifests.lock().await;
        let mut values = manifests.values().cloned().collect::<Vec<_>>();
        values.sort_by_key(|manifest| manifest.registry_id);
        Ok(values)
    }
}
