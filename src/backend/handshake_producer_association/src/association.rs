use std::collections::{BTreeSet, HashSet};
use std::fmt;

use serde::de::{DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// Audit data only. None of these values grants current resource authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope5V1 {
    pub owner_account_id: String,
    pub actor_principal_id: String,
    pub authenticated_session_id: String,
    pub access_space_id: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssociationBodyV1 {
    pub format_version: u32,
    pub original_operation_id: Uuid,
    pub request_id: String,
    pub idempotency_key: String,
    pub causation_ref: String,
    pub original_issuer: Scope5V1,
    pub child_scope: Scope5V1,
    pub actual_instance: InstanceGenerationV1,
    pub server_normalized_selection: Value,
    pub run: RunTraceV1,
    pub launch: Value,
    pub source_chain: Vec<SourceChildPairV1>,
    pub cleanup: ChildCleanupInventoryV1,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceGenerationV1 {
    pub instance_id: String,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunTraceV1 {
    pub run_id: String,
    pub trace_id: String,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub locus: Value,
    pub full_run_trace: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceV1 {
    pub resource_kind: String,
    pub resource_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionCapabilityV1 {
    pub action: String,
    pub capability_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantAuditV1 {
    pub grant_id: String,
    pub grant_version: i64,
    pub policy_versions: Vec<i64>,
    pub revocation_epochs: Vec<i64>,
    pub expires_at: Option<String>,
    pub full_grant_provenance: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceChildPairV1 {
    pub source_grant: GrantAuditV1,
    pub child_grant: GrantAuditV1,
    pub source_resource: ResourceV1,
    pub child_resource: ResourceV1,
    pub source_action_capability: ActionCapabilityV1,
    pub child_action_capability: ActionCapabilityV1,
    pub source_delegation_chain: Vec<Value>,
    pub child_delegation_chain: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantIdentityV1 {
    pub grant_id: String,
    pub grant_version: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildGrantCleanupV1 {
    pub source_parent_grant_id: String,
    pub source_parent_grant_version: i64,
    pub child_grant_id: String,
    pub child_grant_version: i64,
    pub expected_cas: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildCleanupInventoryV1 {
    pub child_principal_id: String,
    pub child_session_id: String,
    pub child_grants: Vec<ChildGrantCleanupV1>,
    pub full_canonical_cleanup_inventory: Value,
}

/// Expected identities are supplied data, not evidence of their origin or authority.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedAssociationInventoryV1 {
    pub original_principal_ids: Vec<String>,
    pub original_session_ids: Vec<String>,
    pub original_grants: Vec<GrantIdentityV1>,
    pub created: ChildCleanupInventoryV1,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssociationRecordV1 {
    pub run_id: String,
    pub event_ledger_stream_id: String,
    pub association: AssociationBodyV1,
}

/// Errors deliberately omit untrusted payloads, credentials and provenance contents.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AssociationCodecError {
    #[error("invalid JSON")]
    InvalidJson,
    #[error("duplicate JSON object key")]
    DuplicateKey,
    #[error("unknown wire field")]
    UnknownField,
    #[error("invalid wire shape: {0}")]
    Shape(&'static str),
    #[error("noncanonical JSON")]
    NonCanonical,
    #[error("identity mismatch: {0}")]
    IdentityMismatch(&'static str),
    #[error("source/child resource action-capability mismatch")]
    ActionCapabilityMismatch,
    #[error("expiry representation mismatch")]
    ExpiryRepresentationMismatch,
    #[error("record/event link mismatch: {0}")]
    LinkMismatch(&'static str),
    #[error("full event payload hash mismatch")]
    PayloadHashMismatch,
}

pub(crate) struct CheckedAssociationRecord {
    record: AssociationRecordV1,
    record_json: String,
    source_chain_sha256: String,
}

impl CheckedAssociationRecord {
    pub(crate) fn record(&self) -> &AssociationRecordV1 { &self.record }
    pub(crate) fn body(&self) -> &AssociationBodyV1 { &self.record.association }
    pub(crate) fn record_json(&self) -> &str { &self.record_json }
    pub(crate) fn source_chain_sha256(&self) -> &str { &self.source_chain_sha256 }
}

pub(crate) fn encode_record_checked(
    body: AssociationBodyV1,
    original_stream: &str,
    expected: &ExpectedAssociationInventoryV1,
) -> Result<CheckedAssociationRecord, AssociationCodecError> {
    validate_body(&body, expected)?;
    require_id(original_stream, "producer stream")?;
    let source_chain_sha256 = sha256_hex(canonical_json(&body.source_chain)?.as_bytes());
    let record = AssociationRecordV1 {
        run_id: body.run.run_id.clone(),
        event_ledger_stream_id: original_stream.to_owned(),
        association: body,
    };
    let record_json = canonical_json(&record)?;
    Ok(CheckedAssociationRecord { record, record_json, source_chain_sha256 })
}

pub(crate) fn decode_record_checked(
    record_json: &str,
    expected: &ExpectedAssociationInventoryV1,
) -> Result<CheckedAssociationRecord, AssociationCodecError> {
    let record: AssociationRecordV1 = parse_canonical(record_json)?;
    if record.run_id != record.association.run.run_id {
        return Err(AssociationCodecError::IdentityMismatch("record run"));
    }
    encode_record_checked(record.association, &record.event_ledger_stream_id, expected)
}

fn require_id(value: &str, field: &'static str) -> Result<(), AssociationCodecError> {
    if value.is_empty() { Err(AssociationCodecError::Shape(field)) } else { Ok(()) }
}

fn require_object(value: &Value, field: &'static str) -> Result<(), AssociationCodecError> {
    if value.is_object() { Ok(()) } else { Err(AssociationCodecError::Shape(field)) }
}

fn validate_scope(scope: &Scope5V1) -> Result<(), AssociationCodecError> {
    for id in [&scope.owner_account_id, &scope.actor_principal_id,
        &scope.authenticated_session_id, &scope.access_space_id, &scope.workspace_id] {
        require_id(id, "scope identity")?;
    }
    Ok(())
}

fn validate_grant(grant: &GrantAuditV1) -> Result<(), AssociationCodecError> {
    require_id(&grant.grant_id, "grant identity")?;
    // Expiry and signed policy arrays are retained as observed, never evaluated here.
    require_object(&grant.full_grant_provenance, "grant provenance")
}

fn validate_body(
    body: &AssociationBodyV1,
    expected: &ExpectedAssociationInventoryV1,
) -> Result<(), AssociationCodecError> {
    if body.format_version != 1 { return Err(AssociationCodecError::Shape("body version")); }
    validate_scope(&body.original_issuer)?;
    validate_scope(&body.child_scope)?;
    require_id(&body.actual_instance.instance_id, "instance identity")?;
    require_id(&body.run.run_id, "run identity")?;
    require_object(&body.server_normalized_selection, "normalized selection")?;
    require_object(&body.run.locus, "run locus")?;
    require_object(&body.run.full_run_trace, "full run trace")?;
    require_object(&body.launch, "full launch")?;
    require_object(&body.cleanup.full_canonical_cleanup_inventory, "cleanup inventory")?;
    if body.cleanup != expected.created {
        return Err(AssociationCodecError::IdentityMismatch("expected child inventory"));
    }
    if body.cleanup.child_principal_id != body.child_scope.actor_principal_id
        || body.cleanup.child_session_id != body.child_scope.authenticated_session_id {
        return Err(AssociationCodecError::IdentityMismatch("child scope inventory"));
    }
    let mut original_principals = unique_ids(&expected.original_principal_ids, "original principals")?;
    let mut original_sessions = unique_ids(&expected.original_session_ids, "original sessions")?;
    original_principals.insert(body.original_issuer.actor_principal_id.as_str());
    original_sessions.insert(body.original_issuer.authenticated_session_id.as_str());
    if original_principals.contains(body.cleanup.child_principal_id.as_str())
        || original_sessions.contains(body.cleanup.child_session_id.as_str()) {
        return Err(AssociationCodecError::IdentityMismatch("parent cleanup target"));
    }
    let mut original_grants = BTreeSet::new();
    for grant in &expected.original_grants {
        require_id(&grant.grant_id, "original grant")?;
        if !original_grants.insert(grant.grant_id.as_str()) {
            return Err(AssociationCodecError::IdentityMismatch("duplicate original grant"));
        }
    }
    if body.cleanup.child_grants.len() != body.source_chain.len() {
        return Err(AssociationCodecError::IdentityMismatch("child grant inventory length"));
    }
    let mut children = BTreeSet::new();
    for (pair, cleanup) in body.source_chain.iter().zip(&body.cleanup.child_grants) {
        validate_grant(&pair.source_grant)?;
        validate_grant(&pair.child_grant)?;
        for resource in [&pair.source_resource, &pair.child_resource] {
            require_id(&resource.resource_kind, "resource kind")?;
            require_id(&resource.resource_id, "resource identity")?;
        }
        for action in [&pair.source_action_capability, &pair.child_action_capability] {
            require_id(&action.action, "resource action")?;
            require_id(&action.capability_id, "resource capability")?;
        }
        if pair.source_resource != pair.child_resource
            || pair.source_action_capability != pair.child_action_capability {
            return Err(AssociationCodecError::ActionCapabilityMismatch);
        }
        for link in pair.source_delegation_chain.iter().chain(&pair.child_delegation_chain) {
            require_object(link, "ordered delegation link")?;
        }
        if !expected.original_grants.iter().any(|original|
            original.grant_id == pair.source_grant.grant_id
                && original.grant_version == pair.source_grant.grant_version) {
            return Err(AssociationCodecError::IdentityMismatch("source grant inventory"));
        }
        if original_grants.contains(pair.child_grant.grant_id.as_str())
            || !children.insert(pair.child_grant.grant_id.as_str()) {
            return Err(AssociationCodecError::IdentityMismatch("parent or duplicate child grant"));
        }
        require_object(&cleanup.expected_cas, "grant expected CAS")?;
        if cleanup.source_parent_grant_id != pair.source_grant.grant_id
            || cleanup.source_parent_grant_version != pair.source_grant.grant_version
            || cleanup.child_grant_id != pair.child_grant.grant_id
            || cleanup.child_grant_version != pair.child_grant.grant_version {
            return Err(AssociationCodecError::IdentityMismatch("source child cleanup pair"));
        }
    }
    Ok(())
}

fn unique_ids<'a>(
    ids: &'a [String], field: &'static str,
) -> Result<BTreeSet<&'a str>, AssociationCodecError> {
    let mut seen = BTreeSet::new();
    for id in ids {
        require_id(id, field)?;
        if !seen.insert(id.as_str()) { return Err(AssociationCodecError::Shape(field)); }
    }
    Ok(seen)
}

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrictVisitor;
        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictValue;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value without duplicate object keys")
            }
            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Bool(value)))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Number(value.into())))
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Number(value.into())))
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Number::from_f64(value).map(|number| StrictValue(Value::Number(number)))
                    .ok_or_else(|| E::custom("invalid JSON number"))
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(value.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(value)))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(StrictValue(value)) = sequence.next_element::<StrictValue>()? {
                    values.push(value);
                }
                Ok(StrictValue(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                let mut object = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom("duplicate JSON object key"));
                    }
                    let StrictValue(value) = map.next_value::<StrictValue>()?;
                    object.insert(key, value);
                }
                Ok(StrictValue(Value::Object(object)))
            }
        }
        deserializer.deserialize_any(StrictVisitor)
    }
}

pub(crate) fn parse_strict<T: DeserializeOwned>(input: &str) -> Result<T, AssociationCodecError> {
    let StrictValue(value) = serde_json::from_str::<StrictValue>(input).map_err(|error| {
        if error.to_string().contains("duplicate JSON object key") {
            AssociationCodecError::DuplicateKey
        } else { AssociationCodecError::InvalidJson }
    })?;
    serde_json::from_value(value).map_err(|error| {
        if error.to_string().starts_with("unknown field") { AssociationCodecError::UnknownField }
        else { AssociationCodecError::Shape("typed JSON value") }
    })
}

pub(crate) fn parse_canonical<T: DeserializeOwned + Serialize>(
    input: &str,
) -> Result<T, AssociationCodecError> {
    let decoded: T = parse_strict(input)?;
    if canonical_json(&decoded)? != input { return Err(AssociationCodecError::NonCanonical); }
    Ok(decoded)
}

pub(crate) fn canonical_json<T: Serialize + ?Sized>(
    value: &T,
) -> Result<String, AssociationCodecError> {
    fn render(value: &Value, output: &mut String) -> Result<(), AssociationCodecError> {
        match value {
            Value::Null => output.push_str("null"),
            Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
            Value::Number(value) => output.push_str(&value.to_string()),
            Value::String(value) => output.push_str(&serde_json::to_string(value)
                .map_err(|_| AssociationCodecError::InvalidJson)?),
            Value::Array(values) => {
                output.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 { output.push(','); }
                    render(value, output)?;
                }
                output.push(']');
            }
            Value::Object(values) => {
                output.push('{');
                let mut entries: Vec<_> = values.iter().collect();
                entries.sort_by(|left, right| left.0.cmp(right.0));
                for (index, (key, value)) in entries.into_iter().enumerate() {
                    if index > 0 { output.push(','); }
                    output.push_str(&serde_json::to_string(key)
                        .map_err(|_| AssociationCodecError::InvalidJson)?);
                    output.push(':');
                    render(value, output)?;
                }
                output.push('}');
            }
        }
        Ok(())
    }
    let value = serde_json::to_value(value).map_err(|_| AssociationCodecError::InvalidJson)?;
    let mut output = String::new();
    render(&value, &mut output)?;
    Ok(output)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(&mut output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}
