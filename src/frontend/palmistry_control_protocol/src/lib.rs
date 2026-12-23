use std::io;

use serde::{Deserialize, Serialize};

/// Non-secret original process/ring identity signed by the current owned watcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatcherSigningIdentity {
    pub protocol_version: u32,
    pub session_id: uuid::Uuid,
    pub process_instance_id: uuid::Uuid,
    pub parent_pid: u32,
    pub watcher_pid: u32,
    pub ring_version: u32,
    pub record_size: u32,
    pub launch_nonce: [u8; 16],
    pub runtime_instance_schema_id: String,
    pub runtime_instance_id: uuid::Uuid,
    pub runtime_host_scope_id: String,
    pub runtime_lease_protocol: String,
    pub runtime_lease_address: std::net::IpAddr,
    pub runtime_lease_port: u16,
    pub parent_os_creation_time_100ns: u64,
}

pub fn watcher_challenge_bytes(
    identity: &WatcherSigningIdentity,
    challenge: [u8; 32],
    transport_public_key: [u8; 32],
) -> io::Result<Vec<u8>> {
    let mut bytes = b"handshake-current-watcher-provenance-v1\0".to_vec();
    let identity_bytes = serde_json::to_vec(identity).map_err(io::Error::other)?;
    bytes.extend_from_slice(&(identity_bytes.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&identity_bytes);
    bytes.extend_from_slice(&challenge);
    bytes.extend_from_slice(&transport_public_key);
    Ok(bytes)
}

pub const SURVIVOR_REPORT_SCHEMA_ID: &str = "hsk.palmistry.survivor@1";
/// Holds one file name of a [`SurvivorReport`] in each line. The app reads only the reports that it names.
pub const SURVIVOR_INDEX_FILE_NAME: &str = "survivor-index.jsonl";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurvivorReportKind {
    UnexpectedExit,
    GuiFreeze,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurvivorMinidumpStatus {
    Written,
    FailedWhileRunning,
    NotRequested,
}

/// What the watcher says about a crash or a freeze, signed with its key, so that the backend can import it. The file is
/// never changed after it was written.
///
/// The fields stand in the order of the alphabet. The backend checks the signature over the keys in the order of the
/// file, the watcher signs them sorted, so any other order would break every signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivorReport {
    pub heartbeat_stale_ms: Option<u64>,
    pub host_scope_id: String,
    pub kind: SurvivorReportKind,
    pub launch_nonce: uuid::Uuid,
    pub minidump_status: SurvivorMinidumpStatus,
    pub observed_at_unix_ms: u64,
    pub os_hung_window_confirmed: bool,
    pub parent_creation_time_100ns: u64,
    pub parent_exit_code: Option<u32>,
    pub parent_pid: u32,
    pub process_uuid: uuid::Uuid,
    pub record_id: uuid::Uuid,
    pub schema_id: String,
    pub session_id: uuid::Uuid,
    pub source_proof: String,
    pub watcher_creation_time_100ns: u64,
    pub watcher_pid: u32,
}

impl SurvivorReport {
    /// The backend builds the same name from the time and the record id of an import request.
    pub fn file_name(&self) -> String {
        format!("survivor-{}-{}.json", self.observed_at_unix_ms, self.record_id)
    }
}

/// Tells a [`SurvivorReport`] from the local records without a signature in the same folder: their names go on with a
/// word, not with a time.
pub fn is_survivor_report_name(name: &str) -> bool {
    name.ends_with(".json")
        && name
            .strip_prefix("survivor-")
            .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_digit()))
}

/// The `source_proof` of a record of the watcher: the signature, in hex, of its compact JSON with an empty `source_proof`.
/// `sign` is the Ed25519 signature with the key whose public half the backend stores for this watcher.
pub fn source_proof<T: Serialize>(record: &T, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> io::Result<String> {
    let invalid = |error: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, error);
    let mut value = serde_json::to_value(record).map_err(invalid)?;
    value
        .as_object_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "record is not an object"))?
        .insert("source_proof".to_owned(), serde_json::Value::String(String::new()));
    let bytes = serde_json::to_vec(&value).map_err(invalid)?;
    Ok(sign(&bytes).iter().map(|byte| format!("{byte:02x}")).collect())
}
