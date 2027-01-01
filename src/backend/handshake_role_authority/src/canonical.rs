//! Deterministic declared-evidence bytes. These functions neither issue nor authenticate authority.

use crate::domain::*;
use handshake_storage_support::canonical_json::{canonical_json_bytes, sha256_hex};
use serde::Serialize;
use serde_json::Value;

pub(crate) fn validate_string(value: &str, field: &'static str) -> Result<(), RoleError> {
    if value.is_empty() || value.chars().count() > 512 || unsupported_control(value) {
        return Err(RoleError::InvalidField { field });
    }
    Ok(())
}

fn unsupported_control(value: &str) -> bool {
    value.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

fn validate_json(value: &Value) -> Result<(), RoleError> {
    match value {
        Value::String(value) if unsupported_control(value) => return Err(RoleError::InvalidField { field: "json_string" }),
        Value::Array(items) => for item in items { validate_json(item)?; },
        Value::Object(items) => for (key, value) in items {
            if unsupported_control(key) { return Err(RoleError::InvalidField { field: "json_key" }); }
            validate_json(value)?;
        },
        _ => {}
    }
    Ok(())
}

fn encoded(value: &impl Serialize) -> Result<Vec<u8>, RoleError> {
    let value = serde_json::to_value(value).map_err(|e| RoleError::Json(e.to_string()))?;
    validate_json(&value)?;
    Ok(canonical_json_bytes(&value))
}

pub(crate) fn validate_event_key(event: &CanonicalEventKey) -> Result<(), RoleError> {
    validate_string(&event.event_id, "event_id")?;
    validate_string(&event.stream_id, "stream_id")
}

fn validate_subject(subject: &ArtifactSubject) -> Result<(), RoleError> {
    validate_string(&subject.artifact_ref, "artifact_ref")?;
    validate_string(&subject.manifest_ref, "manifest_ref")?;
    validate_string(&subject.version, "artifact_version")
}

fn validate_stage(stage: &StageAckKey) -> Result<(), RoleError> {
    for (value, field) in [(&stage.execution_id, "execution_id"), (&stage.stage_id, "stage_id"),
        (&stage.lane_id, "lane_id"), (&stage.authority_request_message_ref, "authority_request_message_ref")] {
        validate_string(value, field)?;
    }
    if let Some(value) = &stage.selecting_decision_id { validate_string(value, "selecting_decision_id")?; }
    Ok(())
}

pub(crate) fn validate_body(body: &RoleEvidenceBody) -> Result<(), RoleError> {
    if body.issuer != body.scope.actor_principal_id { return Err(RoleError::BindingMismatch { field: "issuer" }); }
    validate_string(body.scope.workspace_id.as_str(), "workspace_id")?;
    for (value, field) in [(&body.action.action_id, "action_id"), (&body.action.request_id, "request_id"),
        (&body.action.idempotency_key, "idempotency_key"), (&body.run.run_id, "run_id"),
        (&body.run.trace_id, "trace_id"), (&body.run.coordinator_session_id, "coordinator_session_id"),
        (&body.run.owner_session, "owner_session"), (&body.run.work_packet_id, "work_packet_id"),
        (&body.run.micro_task_id, "micro_task_id"), (&body.run.task_board_id, "task_board_id"),
        (&body.run.locus_binding_ref, "locus_binding_ref"), (&body.expected.aggregate_id, "aggregate_id"),
        (&body.expected.schema_id, "schema_id"), (&body.retention.policy_ref, "policy_ref"),
        (&body.retention.authority_class, "authority_class"), (&body.retention.replay_policy_ref, "replay_policy_ref")] {
        validate_string(value, field)?;
    }
    for value in [&body.expected.base_ref, &body.expected.base_vector_ref].into_iter().flatten() {
        validate_string(value, "expected_base_ref")?;
    }
    for value in &body.predecessor_refs {
        if value.starts_with("eventledger://role-authority/") {
            RoleEvidenceRef::parse(value)?;
        } else {
            validate_string(value, "predecessor_ref")?;
        }
    }
    validate_subject(&body.subject)?;
    if let Purpose::StageAcknowledgement(stage) = &body.purpose { validate_stage(stage)?; }
    match (&body.role, &body.designation, &body.validator_execution) {
        (Role::Operator, None, None) => {}
        (Role::Validator, Some(_), Some(execution)) => {
            if execution.runner_principal != body.issuer { return Err(RoleError::BindingMismatch { field: "runner_principal" }); }
            validate_string(&execution.runner_lane_id, "runner_lane_id")?;
            validate_string(&execution.invocation_ref, "invocation_ref")?;
            validate_string(&execution.request_message_ref, "request_message_ref")?;
            validate_event_key(&execution.execution_event)?;
            validate_subject(&execution.verdict_artifact)?;
        }
        _ => return Err(RoleError::InvalidField { field: "role_evidence_shape" }),
    }
    validate_json(&serde_json::to_value(body).map_err(|e| RoleError::Json(e.to_string()))?)
}

fn predecessors(purpose: &Purpose) -> Vec<String> {
    match purpose {
        Purpose::PriorSelection => Vec::new(),
        Purpose::StageAcknowledgement(stage) => vec![stage.prior_receipt_ref.to_string()],
    }
}

pub fn prepare_operator(command: &ApproveOperatorArtifact) -> Result<PurePreparedRoleIntent, RoleError> {
    PurePreparedRoleIntent::new_checked(RoleEvidenceBody {
        role: Role::Operator, issuer: command.scope.actor_principal_id, scope: command.scope.clone(),
        action: command.action.clone(), run: command.run.clone(), subject: command.subject.clone(),
        purpose: Purpose::PriorSelection, designation: None, validator_execution: None,
        expected: command.expected.clone(), retention: command.retention.clone(), predecessor_refs: Vec::new(),
    })
}

pub fn prepare_validator_verdict_declared(command: &RecordValidatorVerdict) -> Result<PurePreparedRoleIntent, RoleError> {
    PurePreparedRoleIntent::new_checked(RoleEvidenceBody {
        role: Role::Validator, issuer: command.scope.actor_principal_id, scope: command.scope.clone(),
        action: command.action.clone(), run: command.run.clone(), subject: command.subject.clone(),
        purpose: command.purpose.clone(), designation: Some(command.designation_ref.clone()),
        validator_execution: Some(command.execution.clone()), expected: command.expected.clone(),
        retention: command.retention.clone(), predecessor_refs: predecessors(&command.purpose),
    })
}

pub fn prepare_operator_ack(command: &AcknowledgeOperatorStage) -> Result<PurePreparedRoleIntent, RoleError> {
    if command.approval != command.stage.prior_receipt_ref { return Err(RoleError::AckMismatch { field: "prior_receipt_ref" }); }
    let mut body = prepare_operator(&ApproveOperatorArtifact {
        action: command.action.clone(), scope: command.scope.clone(), run: command.run.clone(),
        subject: command.subject.clone(), expected: command.expected.clone(), retention: command.retention.clone(),
    })?.body().clone();
    body.purpose = Purpose::StageAcknowledgement(command.stage.clone());
    body.predecessor_refs = predecessors(&body.purpose);
    PurePreparedRoleIntent::new_checked(body)
}

pub fn prepare_validator_ack(command: &AcknowledgeValidatorStage) -> Result<PurePreparedRoleIntent, RoleError> {
    if command.verdict != command.stage.prior_receipt_ref { return Err(RoleError::AckMismatch { field: "prior_receipt_ref" }); }
    prepare_validator_verdict_declared(&RecordValidatorVerdict {
        action: command.action.clone(), scope: command.scope.clone(), designation_ref: command.designation_ref.clone(),
        execution: command.execution.clone(), run: command.run.clone(), subject: command.subject.clone(),
        purpose: Purpose::StageAcknowledgement(command.stage.clone()), expected: command.expected.clone(), retention: command.retention.clone(),
    })
}

pub fn canonical_body_bytes(body: &RoleEvidenceBody) -> Result<Vec<u8>, RoleError> {
    validate_body(body)?;
    encoded(body)
}
pub fn canonical_intent_bytes(intent: &PurePreparedRoleIntent) -> Result<Vec<u8>, RoleError> { canonical_body_bytes(intent.body()) }
pub fn body_content_hash(body: &RoleEvidenceBody) -> Result<ContentSha256, RoleError> {
    ContentSha256::from_hex(&sha256_hex(&canonical_body_bytes(body)?))
}
pub fn canonical_receipt_bytes(receipt: &RoleReceipt) -> Result<Vec<u8>, RoleError> {
    validate_body(&receipt.body)?;
    validate_event_key(&receipt.event)?;
    if body_content_hash(&receipt.body)? != receipt.content_hash { return Err(RoleError::ContentHashMismatch); }
    encoded(receipt)
}
pub fn canonical_event_payload_hash(payload_json: &str) -> Result<ContentSha256, RoleError> {
    let value: Value = serde_json::from_str(payload_json).map_err(|e| RoleError::Json(e.to_string()))?;
    validate_json(&value)?;
    ContentSha256::from_hex(&sha256_hex(payload_json.as_bytes()))
}
