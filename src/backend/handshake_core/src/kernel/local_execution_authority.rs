use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
use serde::{Deserialize, Serialize};
use crate::sandbox::{AdapterCapabilities, AttachedNetworkMode, ExecutionPolicyRequest,
    IsolationTier, NetPolicy, RequiredCapability, ResolvedExecutionPolicy, ResourceLimits, TrustClass};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalExecutionPolicyRecord {
    pub policy_id: String,
    pub revision: u64,
    pub owner_account_id: String,
    pub access_space_id: String,
    pub workspace_id: String,
    pub work_profile_id: String,
    pub work_profile_version: u32,
    pub role_id: String,
    pub capability_profile_ref: String,
    pub model_ref: String,
    pub engine_id: String,
    pub artifact_id: String,
    pub artifact_sha256: String,
    pub trust_class: TrustClass,
    pub isolation_tier: IsolationTier,
    pub required_capabilities: BTreeSet<RequiredCapability>,
    pub requested_net_policy: NetPolicy,
    pub effective_attached_network_mode: AttachedNetworkMode,
    pub resource_limits: ResourceLimits,
    pub startup_timeout_ms: u64,
}

#[derive(Clone)]
pub struct LocalExecutionPolicySource {
    path: PathBuf,
    bytes: Arc<[u8]>,
    sha256: String,
    records: Arc<[LocalExecutionPolicyRecord]>,
}

#[derive(Debug)]
pub(crate) struct VerifiedLocalExecutionInvocation {
    instance_id: crate::swarm_orchestration::ids::ModelInstanceId,
    parent_session_id: String,
    owner_role: String,
    work_packet_id: Option<String>,
    micro_task_id: Option<String>,
    routing_attempt: Option<crate::swarm_orchestration::ids::RoutingAttemptIdentity>,
    run_id: Option<String>,
    lane_id: Option<String>,
    scope: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    canonical: crate::preferences::LocalExecutionAuthoritySnapshot,
    engine: crate::model_runtime::EngineProfileSnapshotV1,
    capability_profile_ref: String,
    source: LocalExecutionPolicySource,
    selected_policy: LocalExecutionPolicyRecord,
    policy: ResolvedExecutionPolicy,
    adapter_capabilities: AdapterCapabilities,
}

impl VerifiedLocalExecutionInvocation {
    pub(crate) fn policy(&self) -> &ResolvedExecutionPolicy { &self.policy }
    pub(crate) fn scope(&self) -> &crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution { &self.scope }
    pub(crate) fn engine(&self) -> &crate::model_runtime::EngineProfileSnapshotV1 { &self.engine }
    pub(crate) fn matches_current_canonical(&self, canonical: &crate::preferences::LocalExecutionAuthoritySnapshot,
        engine: &crate::model_runtime::EngineProfileSnapshotV1) -> bool {
        canonical.owner_account_id == self.canonical.owner_account_id
            && canonical.actor_principal_id == self.canonical.actor_principal_id
            && canonical.registry_record == self.canonical.registry_record
            && canonical.selection_record == self.canonical.selection_record
            && canonical.registry_receipt == self.canonical.registry_receipt
            && canonical.selection_receipt == self.canonical.selection_receipt
            && engine == &self.engine
    }    pub(crate) fn validates_execution(&self, owner_session: &str, policy: &ResolvedExecutionPolicy,
        capabilities: &AdapterCapabilities, plan: &handshake_dexterity::LaunchPlan) -> bool {
        self.instance_id.to_string() == owner_session && &self.policy == policy
            && &self.adapter_capabilities == capabilities
            && plan.resolved().profile() == &self.engine.profile
            && plan.resolved().fingerprint() == self.engine.fingerprint
            && plan.resolved().profile().model.content_sha256 == self.selected_policy.artifact_sha256
    }
}
impl LocalExecutionPolicySource {
    pub fn from_captured_configuration(
        path: PathBuf, bytes: Arc<[u8]>, sha256: String,
        records: Vec<LocalExecutionPolicyRecord>,
    ) -> Result<Self, &'static str> {
        use sha2::{Digest, Sha256};
        if !path.is_absolute() || bytes.is_empty()
            || hex::encode(Sha256::digest(bytes.as_ref())) != sha256
        {
            return Err("local execution policy source provenance mismatch");
        }
        let document: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| "invalid captured configuration")?;
        let captured: Vec<LocalExecutionPolicyRecord> = serde_json::from_value(document.get("local_execution_policies").cloned().unwrap_or_else(|| serde_json::json!([]))).map_err(|_| "invalid captured local execution policies")?;
        if captured != records { return Err("local execution records differ from captured configuration"); }
        for record in &records { record.validate()?; }
        let mut keys = BTreeSet::new();
        if records.iter().any(|record| !keys.insert((&record.policy_id, record.revision))) {
            return Err("duplicate local execution policy record");
        }
        Ok(Self { path, bytes, sha256, records: records.into() })
    }

    pub fn records(&self) -> &[LocalExecutionPolicyRecord] { &self.records }
    pub fn path(&self) -> &std::path::Path { &self.path }
    pub fn bytes(&self) -> &[u8] { &self.bytes }
    pub fn sha256(&self) -> &str { &self.sha256 }
}

impl LocalExecutionPolicyRecord {
    pub fn validate(&self) -> Result<(), &'static str> {
        if [&self.policy_id, &self.owner_account_id, &self.access_space_id,
            &self.workspace_id, &self.work_profile_id,
            &self.role_id, &self.capability_profile_ref, &self.model_ref,
            &self.engine_id, &self.artifact_id].iter().any(|value| value.trim().is_empty())
            || self.revision == 0 || self.work_profile_version == 0 || self.startup_timeout_ms == 0
            || !self.resource_limits.memory_bytes.is_some_and(|value| value > 0)
            || !self.resource_limits.cpu_cores.is_some_and(|value| value > 0)
            || !self.resource_limits.timeout_ms.is_some_and(|value| value > 0)
            || self.artifact_sha256.len() != 64
            || !self.artifact_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || self.artifact_sha256.bytes().all(|byte| byte == b'0')
            || self.trust_class != TrustClass::Reviewed
            || self.isolation_tier != IsolationTier::Tier1Container
            || self.requested_net_policy != NetPolicy::DenyAll
            || self.effective_attached_network_mode != AttachedNetworkMode::DenyAll
            || !self.required_capabilities.contains(&RequiredCapability::Win32NativeFidelity)
            || !self.required_capabilities.contains(&RequiredCapability::HighStdioThroughput)
        { return Err("invalid explicit local execution policy"); }
        Ok(())
    }

    pub fn resolve(&self, capabilities: &AdapterCapabilities) -> Result<ResolvedExecutionPolicy, &'static str> {
        self.validate()?;
        ResolvedExecutionPolicy::resolve_local(ExecutionPolicyRequest {
            requested_ref: crate::sandbox::LOCAL_REQUESTED_EXECUTION_POLICY_REF.to_string(),
            trust_class: self.trust_class, isolation_tier: self.isolation_tier,
            required_capabilities: self.required_capabilities.clone(),
            requested_net_policy: self.requested_net_policy.clone(),
            effective_attached_network_mode: self.effective_attached_network_mode,
            resource_limits: self.resource_limits.clone(), startup_timeout_ms: self.startup_timeout_ms,
        }, capabilities).map_err(|_| "local execution policy adapter mismatch")
    }
}
impl LocalExecutionPolicySource {
    pub(crate) fn resolve_invocation(
        &self,
        scope: &crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
        canonical: &crate::preferences::LocalExecutionAuthoritySnapshot,
        engine: &crate::model_runtime::EngineProfileSnapshotV1,
        capabilities: &AdapterCapabilities,
        capability_profile_ref: &str,
        request: &crate::swarm_orchestration::ids::SpawnRequest,
    ) -> Result<VerifiedLocalExecutionInvocation, &'static str> {
        let workspace = scope.workspace_id.to_string();
        let account = scope.owner_account_id.to_string();
        if canonical.owner_account_id != account || canonical.actor_principal_id != scope.actor_principal_id.to_string()
            || canonical.selection.registry_revision != canonical.registry_record.revision
            || canonical.registry.selected_profile_id != canonical.selection.profile_id
        { return Err("local execution canonical identity mismatch"); }
        for (record, receipt, key) in [
            (&canonical.registry_record, &canonical.registry_receipt, "work-profiles.registry"),
            (&canonical.selection_record, &canonical.selection_receipt, "work-profiles.selection"),
        ] {
            if record.preference_id != key || record.scope != "workspace" || record.scope_ref != workspace
                || record.revision <= 0 || record.source != "operator" || record.updated_by.is_empty()
                || record.event_ledger_event_id.is_empty() || receipt.receipt_id.is_empty()
                || receipt.preference_id != key || receipt.scope != "workspace" || receipt.scope_ref != workspace
                || receipt.actor != record.updated_by || receipt.source != "operator" || receipt.after_revision != record.revision
                || receipt.new_value != record.value || receipt.event_ledger_event_id != record.event_ledger_event_id
            { return Err("local execution canonical receipt mismatch"); }
        }
        let selected = &canonical.selection;
        let profiles: Vec<_> = canonical.registry.profiles.iter().filter(|profile|
            profile.profile_id == selected.profile_id && profile.profile_version == selected.profile_version
        ).collect();
        if profiles.len() != 1 { return Err("local execution selected profile missing or ambiguous"); }
        let routes: Vec<_> = profiles[0].role_routes.iter().filter(|route| route.role_id == selected.role_id).collect();
        if routes.len() != 1 { return Err("local execution selected role missing or ambiguous"); }
        let route = routes[0];
        if route.provider_ref != "local_runtime" || route.model_ref != engine.profile.id || route.capability_profile_ref != capability_profile_ref { return Err("local execution selected model route mismatch"); }
        let engine_id = serde_json::to_value(engine.profile.engine).map_err(|_| "invalid engine identity")?;
        let engine_id = engine_id.as_str().ok_or("invalid engine identity")?;
        let records: Vec<_> = self.records.iter().filter(|record|
            record.owner_account_id == account && record.access_space_id == scope.access_space_id.to_string()
            && record.workspace_id == workspace && record.work_profile_id == selected.profile_id
            && record.work_profile_version == selected.profile_version && record.role_id == selected.role_id
            && record.capability_profile_ref == route.capability_profile_ref && record.model_ref == route.model_ref
            && record.engine_id == engine_id && record.artifact_id == engine.profile.model.id
            && record.artifact_sha256 == engine.profile.model.content_sha256
        ).collect();
        if records.len() != 1 { return Err("explicit local execution policy missing or ambiguous"); }
        if request.runtime_binding != crate::model_runtime::registry::RuntimeBinding::GenieX
            || request.parent_session_id.trim().is_empty() || request.owner_role.trim().is_empty() {
            return Err("invalid local execution invocation identity");
        }
        let policy = records[0].resolve(capabilities)?;
        Ok(VerifiedLocalExecutionInvocation {
            instance_id: request.instance_id, parent_session_id: request.parent_session_id.clone(),
            owner_role: request.owner_role.clone(), work_packet_id: request.wp_id.clone(), micro_task_id: request.mt_id.clone(),
            routing_attempt: request.routing_attempt.clone(),
            run_id: request.dexterity_launch.as_ref().map(|launch| launch.run_id.to_string()),
            lane_id: request.dexterity_launch.as_ref().map(|launch| launch.lane_id.to_string()),
            scope: scope.clone(), canonical: canonical.clone(), engine: engine.clone(),
            capability_profile_ref: capability_profile_ref.to_owned(), source: self.clone(),
            selected_policy: (*records[0]).clone(), policy, adapter_capabilities: capabilities.clone(),
        })
    }
}impl std::fmt::Debug for LocalExecutionPolicySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalExecutionPolicySource").field("path", &self.path)
            .field("sha256", &self.sha256).field("record_count", &self.records.len()).finish()
    }
}
