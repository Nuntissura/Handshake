use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::association::{
    canonical_json, decode_record_checked, encode_record_checked, parse_canonical, sha256_hex,
    AssociationBodyV1, AssociationCodecError, AssociationRecordV1, CheckedAssociationRecord,
    ChildCleanupInventoryV1, ExpectedAssociationInventoryV1, InstanceGenerationV1, Scope5V1,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssociationEventPayloadV1 {
    pub dexterity_kernel: String,
    pub owner_account_id: String,
    pub actor_principal_id: String,
    pub authenticated_session_id: String,
    pub access_space_id: String,
    pub workspace_id: String,
    pub record: AssociationRecordV1,
    pub original_operation_id: Uuid,
    pub request_id: String,
    pub causation_ref: String,
    pub trace_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssociationOuterV1 {
    pub record_kind: String,
    pub run_id: String,
    pub event_stream_version: u32,
    pub event_payload_json: String,
    pub issuance_operation_id: Uuid,
}

/// Observed row and ledger facts; these values do not grant access to either source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssociationLinksV1 {
    pub record_id: String,
    pub row_event_id: String,
    pub row_event_seq: i64,
    pub row_transaction_seq: i64,
    pub row_event_stream_version: u32,
    pub ledger_event_id: String,
    pub ledger_event_sequence: i64,
    pub ledger_record_id: String,
    pub ledger_source_component: String,
    pub ledger_aggregate_type: String,
    pub ledger_aggregate_id: String,
    pub ledger_event_type: String,
    pub ledger_event_version: String,
    pub ledger_payload_sha256: String,
}

/// Comparison data only. A host must authorize cleanup and check current CAS independently.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupCasWitnessV1 {
    pub original_operation_id: Uuid,
    pub association_record_id: String,
    pub event_id: String,
    pub event_payload_sha256: String,
    pub actual_instance: InstanceGenerationV1,
    pub source_chain_sha256: String,
    pub original_issuer: Scope5V1,
    pub child_scope: Scope5V1,
    pub full_intent: Value,
    pub inventory: ChildCleanupInventoryV1,
}

pub struct CheckedProducerAssociation {
    record: CheckedAssociationRecord,
    event_payload_json: String,
    event_payload_sha256: String,
    outer_json: String,
    cleanup_cas_witness: CleanupCasWitnessV1,
}

impl CheckedProducerAssociation {
    pub fn record_json(&self) -> &str { self.record.record_json() }
    pub fn event_payload_json(&self) -> &str { &self.event_payload_json }
    pub fn event_payload_sha256(&self) -> &str { &self.event_payload_sha256 }
    pub fn outer_json(&self) -> &str { &self.outer_json }
    pub fn body(&self) -> &AssociationBodyV1 { self.record.body() }
    pub fn cleanup_cas_witness(&self) -> &CleanupCasWitnessV1 { &self.cleanup_cas_witness }
}

pub fn encode_checked(
    body: AssociationBodyV1,
    original_stream: &str,
    expected_record_id: &str,
    expected_inventory: &ExpectedAssociationInventoryV1,
    observed: &AssociationLinksV1,
) -> Result<CheckedProducerAssociation, AssociationCodecError> {
    finish(encode_record_checked(body, original_stream, expected_inventory)?, expected_record_id, observed)
}

pub fn decode_checked(
    record_json: &str,
    outer_json: &str,
    expected_record_id: &str,
    expected_inventory: &ExpectedAssociationInventoryV1,
    observed: &AssociationLinksV1,
) -> Result<CheckedProducerAssociation, AssociationCodecError> {
    let record = decode_record_checked(record_json, expected_inventory)?;
    let outer: AssociationOuterV1 = parse_canonical(outer_json)?;
    let payload: AssociationEventPayloadV1 = parse_canonical(&outer.event_payload_json)?;
    if outer.record_kind != "producer_association" || outer.event_stream_version != 1 {
        return Err(AssociationCodecError::Shape("outer kind or version"));
    }
    if outer.run_id != record.body().run.run_id
        || outer.issuance_operation_id != record.body().original_operation_id {
        return Err(AssociationCodecError::IdentityMismatch("outer identity"));
    }
    let expected_payload = event_payload(&record);
    if payload != expected_payload {
        return Err(AssociationCodecError::IdentityMismatch("full event payload"));
    }
    // Compare complete serialized bytes as well as typed fields; no projection is a hash preimage.
    if outer.event_payload_json != canonical_json(&expected_payload)? {
        return Err(AssociationCodecError::NonCanonical);
    }
    let checked = finish(record, expected_record_id, observed)?;
    if checked.outer_json != outer_json {
        return Err(AssociationCodecError::IdentityMismatch("full outer"));
    }
    Ok(checked)
}

fn event_payload(record: &CheckedAssociationRecord) -> AssociationEventPayloadV1 {
    let body = record.body();
    let issuer = &body.original_issuer;
    AssociationEventPayloadV1 {
        dexterity_kernel: "Dexterity".into(),
        owner_account_id: issuer.owner_account_id.clone(),
        actor_principal_id: issuer.actor_principal_id.clone(),
        authenticated_session_id: issuer.authenticated_session_id.clone(),
        access_space_id: issuer.access_space_id.clone(),
        workspace_id: issuer.workspace_id.clone(),
        record: record.record().clone(),
        original_operation_id: body.original_operation_id,
        request_id: body.request_id.clone(),
        causation_ref: body.causation_ref.clone(),
        trace_id: body.run.trace_id.clone(),
    }
}

fn check_links(
    body: &AssociationBodyV1,
    expected_record_id: &str,
    observed: &AssociationLinksV1,
    payload_sha256: &str,
) -> Result<(), AssociationCodecError> {
    if observed.record_id != expected_record_id || observed.ledger_record_id != expected_record_id {
        return Err(AssociationCodecError::LinkMismatch("host record key"));
    }
    if observed.row_event_id.is_empty() || observed.row_event_id != observed.ledger_event_id {
        return Err(AssociationCodecError::LinkMismatch("event identity"));
    }
    if observed.row_event_seq <= 0
        || observed.row_event_seq != observed.row_transaction_seq
        || observed.row_event_seq != observed.ledger_event_sequence {
        return Err(AssociationCodecError::LinkMismatch("event counters"));
    }
    if observed.row_event_stream_version != 1 {
        return Err(AssociationCodecError::Shape("row stream version"));
    }
    if observed.ledger_source_component != "model_lane"
        || observed.ledger_aggregate_type != "producer_association"
        || observed.ledger_aggregate_id != body.original_operation_id.to_string()
        || observed.ledger_event_type != "MODEL_LANE_AUTHORITY_RECORDED"
        || observed.ledger_event_version != "kernel_event_v1" {
        return Err(AssociationCodecError::LinkMismatch("ledger envelope"));
    }
    if observed.ledger_payload_sha256 != payload_sha256 {
        return Err(AssociationCodecError::PayloadHashMismatch);
    }
    Ok(())
}

fn finish(
    record: CheckedAssociationRecord,
    expected_record_id: &str,
    observed: &AssociationLinksV1,
) -> Result<CheckedProducerAssociation, AssociationCodecError> {
    let event_payload_json = canonical_json(&event_payload(&record))?;
    let event_payload_sha256 = sha256_hex(event_payload_json.as_bytes());
    let body = record.body();
    check_links(body, expected_record_id, observed, &event_payload_sha256)?;
    let outer_json = canonical_json(&AssociationOuterV1 {
        record_kind: "producer_association".into(),
        run_id: body.run.run_id.clone(),
        event_stream_version: 1,
        event_payload_json: event_payload_json.clone(),
        issuance_operation_id: body.original_operation_id,
    })?;
    let cleanup_cas_witness = CleanupCasWitnessV1 {
        original_operation_id: body.original_operation_id,
        association_record_id: observed.record_id.clone(),
        event_id: observed.row_event_id.clone(),
        event_payload_sha256: event_payload_sha256.clone(),
        actual_instance: body.actual_instance.clone(),
        source_chain_sha256: record.source_chain_sha256().to_owned(),
        original_issuer: body.original_issuer.clone(),
        child_scope: body.child_scope.clone(),
        full_intent: serde_json::to_value(body).map_err(|_| AssociationCodecError::InvalidJson)?,
        inventory: body.cleanup.clone(),
    };
    Ok(CheckedProducerAssociation { record, event_payload_json, event_payload_sha256, outer_json, cleanup_cas_witness })
}
