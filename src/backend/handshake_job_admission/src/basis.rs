use handshake_resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, WorkspaceScopeRef,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{codec::canonical_json_bytes, identity::ProducerJobIdentity};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreationEntityRef {
    pub entity_id: String,
    pub entity_kind: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreationOperationType {
    Read,
    Write,
    Plan,
    Execute,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreationPlannedOperation {
    pub op_type: CreationOperationType,
    pub target: CreationEntityRef,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreationDescriptorInput {
    pub job_kind: String,
    pub protocol_id: String,
    pub profile_id: String,
    pub capability_profile_id: String,
    pub access_mode: String,
    pub safety_mode: String,
    pub entity_refs: Vec<CreationEntityRef>,
    pub planned_operations: Vec<CreationPlannedOperation>,
    pub job_inputs: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreationMatch {
    Identical,
    Conflict,
    LegacyUnverifiable,
}

#[derive(Debug, thiserror::Error)]
pub enum CreationCodecError {
    #[error("creation basis JSON is invalid")]
    Json(#[source] serde_json::Error),
    #[error("unsupported creation basis format version {0}")]
    UnsupportedFormat(u32),
    #[error("creation basis bytes are not canonical version 1 JSON")]
    NonCanonical,
    #[error("creation basis SHA256 does not match its exact bytes")]
    HashMismatch,
    #[error("creation basis JSON and SHA256 must both be present or both absent")]
    PartialBasis,
    #[error("creation identity must contain valid producer UUIDv7 identifiers")]
    InvalidIdentity,
    #[error("reserved workflow identity does not match the job kind")]
    ReservedWorkflowMismatch,
    #[error("creation descriptor must name exactly its canonical workspace")]
    WorkspaceMismatch,
}

impl From<serde_json::Error> for CreationCodecError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

// This is immutable data, not a capability or a persisted task-completion receipt.
#[derive(Clone)]
pub struct CheckedJobCreation {
    identity: ProducerJobIdentity,
    scope: ExactResourceScopeAttribution,
    descriptor: CreationDescriptorInput,
    canonical_bytes: Vec<u8>,
    sha256_hex: String,
}

impl CheckedJobCreation {
    pub fn build(
        identity: ProducerJobIdentity,
        scope: ExactResourceScopeAttribution,
        descriptor: CreationDescriptorInput,
    ) -> Result<Self, CreationCodecError> {
        validate_binding(&identity, &scope, &descriptor)?;
        let wire = CreationBasisV1::from_parts(&identity, &scope, &descriptor);
        let canonical_bytes = canonical_json_bytes(&serde_json::to_value(wire)?)?;
        let sha256_hex = sha256_hex(&canonical_bytes);
        Ok(Self { identity, scope, descriptor, canonical_bytes, sha256_hex })
    }

    pub fn decode_persisted(json: &str, hash: &str) -> Result<Self, CreationCodecError> {
        let wire: CreationBasisV1 = serde_json::from_str(json)?;
        let canonical = canonical_json_bytes(&serde_json::to_value(&wire)?)?;
        if canonical != json.as_bytes() {
            return Err(CreationCodecError::NonCanonical);
        }
        if wire.format_version != 1 {
            return Err(CreationCodecError::UnsupportedFormat(wire.format_version));
        }
        if sha256_hex(&canonical) != hash {
            return Err(CreationCodecError::HashMismatch);
        }
        let identity = ProducerJobIdentity::from_parts(
            wire.identity.job_id,
            wire.identity.initial_trace_id,
            wire.identity.reserved_workflow_run_id.0,
        ).ok_or(CreationCodecError::InvalidIdentity)?;
        let scope = wire.original_scope.into_scope()?;
        let descriptor = wire.descriptor.into_input();
        validate_binding(&identity, &scope, &descriptor)?;
        Ok(Self { identity, scope, descriptor, canonical_bytes: canonical, sha256_hex: hash.to_owned() })
    }

    pub fn compare_persisted(
        &self,
        json: Option<&str>,
        hash: Option<&str>,
    ) -> Result<CreationMatch, CreationCodecError> {
        let persisted = match (json, hash) {
            (None, None) => return Ok(CreationMatch::LegacyUnverifiable),
            (Some(json), Some(hash)) => Self::decode_persisted(json, hash)?,
            _ => return Err(CreationCodecError::PartialBasis),
        };
        Ok(if self.canonical_bytes == persisted.canonical_bytes && self.sha256_hex == persisted.sha256_hex {
            CreationMatch::Identical
        } else {
            CreationMatch::Conflict
        })
    }

    pub fn identity(&self) -> &ProducerJobIdentity { &self.identity }
    pub fn scope(&self) -> &ExactResourceScopeAttribution { &self.scope }
    pub fn descriptor(&self) -> &CreationDescriptorInput { &self.descriptor }
    pub fn canonical_bytes(&self) -> &[u8] { &self.canonical_bytes }
    pub fn sha256_hex(&self) -> &str { &self.sha256_hex }
}

fn validate_binding(
    identity: &ProducerJobIdentity,
    scope: &ExactResourceScopeAttribution,
    descriptor: &CreationDescriptorInput,
) -> Result<(), CreationCodecError> {
    if identity.reserved_workflow_run_id().is_some() != (descriptor.job_kind == "model_run") {
        return Err(CreationCodecError::ReservedWorkflowMismatch);
    }
    let mut workspaces = descriptor.entity_refs.iter().filter(|entity| entity.entity_kind == "workspace");
    if scope.workspace_id.as_str().trim().is_empty()
        || workspaces.next().map(|entity| entity.entity_id.as_str()) != Some(scope.workspace_id.as_str())
        || workspaces.next().is_some()
    {
        return Err(CreationCodecError::WorkspaceMismatch);
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Serialize)]
#[serde(transparent)]
struct RequiredNullable<T>(Option<T>);

fn required_nullable<'de, D, T>(deserializer: D) -> Result<RequiredNullable<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(RequiredNullable)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreationBasisV1 {
    format_version: u32,
    identity: StoredIdentity,
    original_scope: StoredScope,
    descriptor: StoredDescriptor,
}

impl CreationBasisV1 {
    fn from_parts(identity: &ProducerJobIdentity, scope: &ExactResourceScopeAttribution, descriptor: &CreationDescriptorInput) -> Self {
        Self {
            format_version: 1,
            identity: StoredIdentity {
                job_id: identity.job_id(),
                initial_trace_id: identity.initial_trace_id(),
                reserved_workflow_run_id: RequiredNullable(identity.reserved_workflow_run_id()),
            },
            original_scope: StoredScope {
                owner_account_id: scope.owner_account_id.as_uuid(),
                actor_principal_id: scope.actor_principal_id.as_uuid(),
                authenticated_session_id: scope.authenticated_session_id.as_uuid(),
                access_space_id: scope.access_space_id.as_uuid(),
                workspace_id: scope.workspace_id.as_str().to_owned(),
            },
            descriptor: StoredDescriptor::from_input(descriptor),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredIdentity {
    job_id: Uuid,
    initial_trace_id: Uuid,
    #[serde(deserialize_with = "required_nullable")]
    reserved_workflow_run_id: RequiredNullable<Uuid>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredScope {
    owner_account_id: Uuid,
    actor_principal_id: Uuid,
    authenticated_session_id: Uuid,
    access_space_id: Uuid,
    workspace_id: String,
}

impl StoredScope {
    fn into_scope(self) -> Result<ExactResourceScopeAttribution, CreationCodecError> {
        Ok(ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::from_uuid(self.owner_account_id),
            actor_principal_id: ActorPrincipalId::from_uuid(self.actor_principal_id),
            authenticated_session_id: AuthenticatedSessionRef::from_uuid(self.authenticated_session_id),
            access_space_id: AccessSpaceRef::from_uuid(self.access_space_id),
            workspace_id: WorkspaceScopeRef::new(self.workspace_id).map_err(|_| CreationCodecError::WorkspaceMismatch)?,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredDescriptor {
    job_kind: String,
    protocol_id: String,
    profile_id: String,
    capability_profile_id: String,
    access_mode: String,
    safety_mode: String,
    entity_refs: Vec<StoredEntityRef>,
    planned_operations: Vec<StoredPlannedOperation>,
    #[serde(deserialize_with = "required_nullable")]
    job_inputs: RequiredNullable<Value>,
}

impl StoredDescriptor {
    fn from_input(input: &CreationDescriptorInput) -> Self {
        Self {
            job_kind: input.job_kind.clone(), protocol_id: input.protocol_id.clone(),
            profile_id: input.profile_id.clone(), capability_profile_id: input.capability_profile_id.clone(),
            access_mode: input.access_mode.clone(), safety_mode: input.safety_mode.clone(),
            entity_refs: input.entity_refs.iter().map(StoredEntityRef::from_input).collect(),
            planned_operations: input.planned_operations.iter().map(|operation| StoredPlannedOperation {
                op_type: operation.op_type, target: StoredEntityRef::from_input(&operation.target),
                description: RequiredNullable(operation.description.clone()),
            }).collect(),
            job_inputs: RequiredNullable(input.job_inputs.clone()),
        }
    }

    fn into_input(self) -> CreationDescriptorInput {
        CreationDescriptorInput {
            job_kind: self.job_kind, protocol_id: self.protocol_id, profile_id: self.profile_id,
            capability_profile_id: self.capability_profile_id, access_mode: self.access_mode, safety_mode: self.safety_mode,
            entity_refs: self.entity_refs.into_iter().map(StoredEntityRef::into_input).collect(),
            planned_operations: self.planned_operations.into_iter().map(|operation| CreationPlannedOperation {
                op_type: operation.op_type, target: operation.target.into_input(), description: operation.description.0,
            }).collect(),
            job_inputs: self.job_inputs.0,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredEntityRef {
    entity_id: String,
    entity_kind: String,
}

impl StoredEntityRef {
    fn from_input(input: &CreationEntityRef) -> Self {
        Self { entity_id: input.entity_id.clone(), entity_kind: input.entity_kind.clone() }
    }

    fn into_input(self) -> CreationEntityRef {
        CreationEntityRef { entity_id: self.entity_id, entity_kind: self.entity_kind }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredPlannedOperation {
    op_type: CreationOperationType,
    target: StoredEntityRef,
    #[serde(deserialize_with = "required_nullable")]
    description: RequiredNullable<String>,
}
