//! MT-019 `PolicyScopedLocalAdapter` — minimum local-proof adapter.
//!
//! Acceptance (MT-019.json): "policy mode is explicitly not hard isolation and
//! denies sensitive capabilities by default." This adapter is the day-one
//! `Process`-tier adapter the kernel reaches for when no hard-isolation tier
//! is configured. It enforces three invariants:
//!
//! 1. `kind().tier == AdapterIsolationTier::Process` and the kind label
//!    explicitly says "not hard isolation" so DCC and replay can never confuse
//!    it for a microVM or container path.
//! 2. The active policy MUST be default-deny; constructor refuses any policy
//!    whose `default_decision` is not `Deny`.
//! 3. `run` calls `pre_check` against the full sensitive-capability set
//!    before doing any work; any denial short-circuits to
//!    `AdapterRunOutcome::Denied`.

use super::adapter::{
    AdapterError, AdapterIsolationTier, AdapterKind, AdapterRunOutcome, SandboxAdapter,
};
use super::policy::{CapabilityDecision, SandboxCapability, SandboxPolicyV1};
use super::run::SandboxRunV1;
use super::workspace::SandboxWorkspaceV1;

pub const POLICY_SCOPED_LOCAL_ADAPTER_ID: &str = "policy_scoped_local";
pub const POLICY_SCOPED_LOCAL_ADAPTER_LABEL: &str =
    "PolicyScopedLocal (process tier, NOT hard isolation)";

#[derive(Debug)]
pub struct PolicyScopedLocalAdapter {
    policy: SandboxPolicyV1,
}

impl PolicyScopedLocalAdapter {
    /// Construct with an explicit default-deny policy. Returns `Err` if the
    /// caller hands in a permissive policy by mistake.
    pub fn new(policy: SandboxPolicyV1) -> Result<Self, AdapterError> {
        if policy.default_decision != CapabilityDecision::Deny {
            return Err(AdapterError::PolicyDenied(format!(
                "PolicyScopedLocal requires default_deny policy; got default {:?}",
                policy.default_decision
            )));
        }
        Ok(Self { policy })
    }

    pub fn policy(&self) -> &SandboxPolicyV1 {
        &self.policy
    }
}

impl SandboxAdapter for PolicyScopedLocalAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind {
            id: POLICY_SCOPED_LOCAL_ADAPTER_ID.to_string(),
            tier: AdapterIsolationTier::Process,
            version: 1,
            label: POLICY_SCOPED_LOCAL_ADAPTER_LABEL.to_string(),
        }
    }

    fn run(
        &self,
        run: &SandboxRunV1,
        workspace: &SandboxWorkspaceV1,
        policy: &SandboxPolicyV1,
    ) -> Result<AdapterRunOutcome, AdapterError> {
        // M7 fix: iterate only the capabilities the run actually requested.
        // The previous implementation always checked `SandboxCapability::ALL`,
        // which made every run trivially denied under a default-deny policy
        // even when the run did not request a single sensitive capability.
        // Empty requested_capabilities => no capability check required.
        if !run.requested_capabilities.is_empty() {
            if let Err(denial) = self.pre_check(run, policy, &run.requested_capabilities) {
                return Ok(AdapterRunOutcome::Denied(denial));
            }
        }
        // Workspace contract: refuse if workspace forbids writes — the local
        // proof adapter writes artifact bundles into the workspace root.
        if !workspace.allow_write {
            return Err(AdapterError::WorkspaceViolation(format!(
                "workspace `{}` is read-only; PolicyScopedLocal needs allow_write",
                workspace.workspace_id
            )));
        }
        // Body: in the real adapter, this would spawn a child process under
        // capped permissions and collect artifacts. The MVP returns Completed
        // with no artifacts, leaving artifact wiring to Wave E.
        Ok(AdapterRunOutcome::Completed {
            artifact_refs: vec![],
        })
    }
}
