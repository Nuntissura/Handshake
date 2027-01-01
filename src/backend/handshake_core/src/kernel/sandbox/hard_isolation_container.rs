//! Non-executing Container (Docker/Podman) hard-isolation adapter stub.
//!
//! Part of MT-020's adapter slot: probes Docker/Podman with fixed bounded
//! `--version` commands, then returns BLOCKED with typed evidence whenever
//! called. No Docker SDK dependency and no workload execution. Future Wave-C
//! work replaces the body with a real container backend.

use super::adapter::{AdapterError, AdapterKind, AdapterRunOutcome, SandboxAdapter};
use super::hard_isolation::{
    HardIsolationAdapter, HardIsolationAvailability, RuntimeProbeCandidate, RuntimeProbeOutcome,
    hard_isolation_adapter_kind, probe_runtime_candidates, typed_unavailable_outcome,
};
use super::policy::SandboxPolicyV1;
use super::run::SandboxRunV1;
use super::workspace::SandboxWorkspaceV1;

pub const CONTAINER_ADAPTER_ID: &str = "hard_isolation_container";
pub const CONTAINER_TIER_LABEL: &str = "container";

pub struct ContainerAdapterStub {
    label: String,
    probe_candidates: Vec<RuntimeProbeCandidate>,
}

impl ContainerAdapterStub {
    pub fn new() -> Self {
        Self {
            label: "Container stub (no docker/podman backend wired)".to_string(),
            probe_candidates: default_container_probe_candidates(),
        }
    }

}

impl Default for ContainerAdapterStub {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxAdapter for ContainerAdapterStub {
    fn kind(&self) -> AdapterKind {
        hard_isolation_adapter_kind(CONTAINER_ADAPTER_ID, CONTAINER_TIER_LABEL, &self.label)
    }

    fn run(
        &self,
        run: &SandboxRunV1,
        _workspace: &SandboxWorkspaceV1,
        _policy: &SandboxPolicyV1,
    ) -> Result<AdapterRunOutcome, AdapterError> {
        let availability = self.probe_availability();
        typed_unavailable_outcome(run, &self.kind(), CONTAINER_TIER_LABEL, &availability, None)
    }
}

impl HardIsolationAdapter for ContainerAdapterStub {
    fn probe_availability(&self) -> HardIsolationAvailability {
        match probe_runtime_candidates(&self.probe_candidates) {
            RuntimeProbeOutcome::Detected {
                runtime_id,
                command_line,
                runtime_version,
            } => HardIsolationAvailability::Blocked {
                reason: format!(
                    "container runtime probe detected `{runtime_id}` via `{command_line}`: \
                     {runtime_version}; hard-isolation workload execution is still a \
                     non-executing MT-020 stub"
                ),
                missing_dependency: "container_sandbox_executor".to_string(),
            },
            RuntimeProbeOutcome::Missing { detail } => HardIsolationAvailability::Blocked {
                reason: format!(
                    "no Docker/Podman runtime passed the automation-first availability probe: \
                     {detail}"
                ),
                missing_dependency: "docker_or_podman_runtime".to_string(),
            },
        }
    }

    fn hard_isolation_tier_label(&self) -> &'static str {
        CONTAINER_TIER_LABEL
    }

    fn as_sandbox_adapter(&self) -> &dyn SandboxAdapter {
        self
    }
}

fn default_container_probe_candidates() -> Vec<RuntimeProbeCandidate> {
    vec![
        RuntimeProbeCandidate::new("docker", "docker", &["--version"]),
        RuntimeProbeCandidate::new("podman", "podman", &["--version"]),
    ]
}
