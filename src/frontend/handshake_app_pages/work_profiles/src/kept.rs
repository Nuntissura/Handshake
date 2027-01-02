//! The list of work profiles of a workspace and the choice from it, in the form of the backend
//! (`handshake_core::kernel::work_profiles`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

const STUB: &str = "WP-1-Work-Profiles-v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Limits {
    pub max_auto_actions: u8,
    /// The backend takes no profile in which this is off.
    pub requires_operator_approval_for_promotion: bool,
    pub allow_parallel_agents: bool,
    pub allow_network: bool,
}

/// Which model does the work of a role, and what it may do.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Route {
    pub role_id: String,
    pub model_ref: String,
    pub provider_ref: String,
    pub capability_profile_ref: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub profile_id: String,
    pub profile_version: u32,
    pub profile_id_is_immutable: bool,
    pub display_name: String,
    pub role_routes: Vec<Route>,
    pub autonomy: Limits,
    pub created_at_utc: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Registry {
    pub schema_id: String,
    pub registry_id: String,
    pub folded_stub_ids: Vec<String>,
    pub profile_storage_ref: String,
    pub selected_profile_id: String,
    pub profiles: Vec<Profile>,
    pub profile_receipts: Vec<Value>,
    pub action_requests: Vec<Value>,
    pub product_authority_refs: Vec<String>,
    pub folded_source_refs: Vec<String>,
}

impl Registry {
    /// The list with its first profile, which is the chosen one.
    pub fn with(profile: Profile) -> Self {
        let texts = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
        Self {
            schema_id: "hsk.kernel.work_profiles@1".to_owned(),
            registry_id: "work-profiles".to_owned(),
            folded_stub_ids: texts(&[STUB]),
            profile_storage_ref: "preferences:work-profiles.registry".to_owned(),
            selected_profile_id: profile.profile_id.clone(),
            profiles: vec![profile],
            profile_receipts: Vec::new(),
            action_requests: Vec::new(),
            product_authority_refs: texts(&[
                "kernel.action_catalog",
                "kernel.role_turn_isolation",
                "flight_recorder.profile_events",
                "kernel.workflow_transition_registry",
            ]),
            folded_source_refs: vec![format!(".GOV/task_packets/stubs/{STUB}.md")],
        }
    }
}

/// The choice holds for one state of the list only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub profile_id: String,
    pub profile_version: u32,
    pub role_id: String,
    pub registry_revision: i64,
}

/// What the backend keeps for a workspace. A revision of 0: nothing was stored yet.
#[derive(Clone, Debug, Default)]
pub struct Kept {
    pub registry: Option<Registry>,
    pub registry_revision: i64,
    pub selection: Option<Selection>,
    pub selection_revision: i64,
    /// The engine profiles of the workspace; empty also when they could not be read.
    pub models: Vec<String>,
}

impl Kept {
    /// The chosen profile with the chosen role, by the same rule as the backend.
    pub fn chosen(&self) -> Option<(&Profile, &str)> {
        let (registry, selection) = (self.registry.as_ref()?, self.selection.as_ref()?);
        let same = selection.registry_revision == self.registry_revision && registry.selected_profile_id == selection.profile_id;
        let profile = registry.profiles.iter().filter(|_| same).find(|profile| {
            profile.profile_id == selection.profile_id
                && profile.profile_version == selection.profile_version
                && profile.role_routes.iter().any(|route| route.role_id == selection.role_id)
        })?;
        Some((profile, &selection.role_id))
    }
}
