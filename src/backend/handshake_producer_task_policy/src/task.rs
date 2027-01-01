//! Immutable requested-task data, not current authorization or a trusted receipt.
//!
//! Revision 1 describes the first snapshot in an original producer-operation/job
//! namespace. It is independent of database revisions and the supplied basis SHA.
//! Future host adoption must bind these declarations to actual canonical facts.

use handshake_resource_scope::ExactResourceScopeAttribution;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Workspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceAction {
    Read,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOperation {
    ObserveOriginalAdmittedJobCreation,
}

/// One complete requested resource/action/capability/tool tuple, never independent sets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestedOperationTuple {
    pub resource_kind: ResourceKind,
    pub external_resource_ref: String,
    pub action: ResourceAction,
    pub capability: String,
    pub tool_operation: ToolOperation,
}

/// All three representations are supplied data. This leaf verifies no hash or codec relation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalJobCreationBasis {
    pub canonical_json: Value,
    pub canonical_bytes: Vec<u8>,
    pub declared_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestedTaskBindings {
    pub producer_operation_id: Uuid,
    pub original_job_id: Uuid,
    pub original_initial_trace_id: Uuid,
    pub reserved_workflow_run_id: Option<Uuid>,
    pub producer_launch_ref: String,
    pub selection_ref: String,
    pub run_ref: String,
    pub lane_ref: String,
    pub trace_ref: String,
    pub cause_ref: String,
    pub context_ref: String,
    pub original_job_scope: ExactResourceScopeAttribution,
    pub original_job_creation_basis: OriginalJobCreationBasis,
}

/// Checked requested bounds only. No unchecked decoder, mutation access or cloned snapshot.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct RequestedTaskSnapshot {
    task_id: Uuid,
    task_revision: i64,
    producer_scope: ExactResourceScopeAttribution,
    bindings: RequestedTaskBindings,
    operations: Vec<RequestedOperationTuple>,
}

impl RequestedTaskSnapshot {
    pub fn new(
        task_id: Uuid,
        task_revision: i64,
        producer_scope: ExactResourceScopeAttribution,
        bindings: RequestedTaskBindings,
        operations: Vec<RequestedOperationTuple>,
    ) -> Result<Self, TaskError> {
        if task_revision != 1 {
            return Err(TaskError::InvalidRevision { revision: task_revision });
        }
        for (field, value) in [
            ("producer_workspace", producer_scope.workspace_id.as_str()),
            ("original_job_workspace", bindings.original_job_scope.workspace_id.as_str()),
            ("producer_launch_ref", bindings.producer_launch_ref.as_str()),
            ("selection_ref", bindings.selection_ref.as_str()),
            ("run_ref", bindings.run_ref.as_str()),
            ("lane_ref", bindings.lane_ref.as_str()),
            ("trace_ref", bindings.trace_ref.as_str()),
            ("cause_ref", bindings.cause_ref.as_str()),
            ("context_ref", bindings.context_ref.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(TaskError::InvalidField { field });
            }
        }
        let basis = &bindings.original_job_creation_basis;
        if basis.canonical_bytes.is_empty() {
            return Err(TaskError::InvalidField { field: "canonical_bytes" });
        }
        if basis.declared_sha256.len() != 64
            || !basis.declared_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(TaskError::InvalidField { field: "declared_sha256" });
        }
        if operations.is_empty() {
            return Err(TaskError::InvalidField { field: "operations" });
        }
        for (index, operation) in operations.iter().enumerate() {
            if operation.external_resource_ref.trim().is_empty() {
                return Err(TaskError::InvalidField { field: "external_resource_ref" });
            }
            if operation.resource_kind != ResourceKind::Workspace
                || operation.action != ResourceAction::Read
                || operation.capability != "fs.read"
                || operation.tool_operation != ToolOperation::ObserveOriginalAdmittedJobCreation
                || operation.external_resource_ref != bindings.original_job_scope.workspace_id.as_str()
            {
                return Err(TaskError::UnsupportedOperation { index });
            }
        }
        Ok(Self { task_id, task_revision, producer_scope, bindings, operations })
    }

    pub fn task_id(&self) -> Uuid { self.task_id }
    pub fn task_revision(&self) -> i64 { self.task_revision }
    pub fn producer_scope(&self) -> &ExactResourceScopeAttribution { &self.producer_scope }
    pub fn bindings(&self) -> &RequestedTaskBindings { &self.bindings }
    pub fn operations(&self) -> &[RequestedOperationTuple] { &self.operations }
}

/// Equality of supplied immutable data, not authorization to observe the original job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExactTaskRetry;

pub fn compare_retry(
    original: &RequestedTaskSnapshot,
    candidate: &RequestedTaskSnapshot,
) -> Result<ExactTaskRetry, TaskError> {
    if original.bindings.producer_operation_id != candidate.bindings.producer_operation_id
        || original.bindings.original_job_id != candidate.bindings.original_job_id
    {
        return Err(TaskError::DifferentTaskIdentity);
    }
    if original != candidate {
        return Err(TaskError::ImmutableTaskConflict { task_id: original.task_id });
    }
    Ok(ExactTaskRetry)
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TaskError {
    #[error("invalid supplied task field: {field}")]
    InvalidField { field: &'static str },
    #[error("unsupported requested tuple at index {index}")]
    UnsupportedOperation { index: usize },
    #[error("task snapshot revision must be 1, received {revision}")]
    InvalidRevision { revision: i64 },
    #[error("different original producer-operation/job namespace")]
    DifferentTaskIdentity,
    #[error("immutable task data conflict for {task_id}")]
    ImmutableTaskConflict { task_id: Uuid },
}
