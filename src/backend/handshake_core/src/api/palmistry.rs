use axum::{
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    ChaCha20Poly1305, Nonce,
};
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fmt, fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::Child,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;
use crate::storage::surreal::resource_authority::{
    PalmistryWatcherAdmissionAuthorization, PalmistryWatcherAdoptionAuthority,
};
use zeroize::{Zeroize, Zeroizing};

use crate::{
    flight_recorder::{
        EventFilter, FlightRecorder, FlightRecorderActor, FlightRecorderEvent,
        FlightRecorderEventType,
    },
    kernel::{KernelActor, KernelEventType, NewKernelEvent},
    process_ledger::{
        ActiveProcessLifecycle, LedgerBatcher, ProcessEngineKind, ProcessStart, ScopedReclaim,
        ScopedReclaimTrigger, StopRecordOutcome,
    },
    sandbox::palmistry_watcher::{
        kill_and_prove_end, PalmistrySpawnSpec, PalmistryWatcherAdapter, SpawnedPalmistry,
        PALMISTRY_WATCHER_ADAPTER_ID,
    },
    storage::surreal::{
        prepare_watcher_admission, PalmistryWatcherAdoptionInput,
        PalmistryWatcherPreparedAdmission, SurrealPalmistryStore, SurrealPalmistryVerifier,
        SurrealStorage, WatcherAdmissionBudget, WatcherAdmissionDeadline,
        WatcherAdmissionInspection, WatcherAdmissionPurpose,
    },
    swarm_orchestration::model_lane::{
        ModelLaneDiagnosticTier, ModelLaneDiagnosticTierState, ModelLaneStore,
        NewModelLaneDiagnosticTierStatus,
    },
};

const LEDGER_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const OBSERVATION_MAX_AGE_MS: u64 = 5_000;
const OBSERVATION_MAX_FUTURE_SKEW_MS: u64 = 2_000;
const SURVIVOR_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const SURVIVOR_MAX_FUTURE_SKEW_MS: u64 = 2 * 60 * 1_000;
const OWNER_WP: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PalmistryLaunchRequest {
    #[serde(default)]
    pub mode: PalmistryLaunchMode,
    #[serde(default)]
    pub adopt_existing: Option<AdoptExistingWatcher>,
    #[serde(default)]
    pub adoption_operation_id: Option<Uuid>,
    #[serde(default)]
    pub adoption_intent: Option<AdoptionIntent>,
    pub session_id: Uuid,
    pub launch_nonce: Uuid,
    pub parent_pid: u32,
    pub ring: PathBuf,
    pub survivor_dir: PathBuf,
    pub panic_signal: PathBuf,
    pub panic_ack: PathBuf,
    pub shutdown_signal: PathBuf,
    pub ready_signal: PathBuf,
    /// Ephemeral X25519-compatible public key used only to seal the response's
    /// Argus secret. The signing secret itself never enters Axum's JSON body.
    pub transport_public_key: String,
}

/// Legacy is the existing source launch contract. The other two can never fall back to spawning: REGISTER_WATCHER
/// stores who the running watcher is and who may adopt it, and ADOPT_EXISTING connects it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PalmistryLaunchMode {
    #[default]
    Legacy,
    AdoptExisting,
    RegisterWatcher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AdoptionIntent {
    Begin,
    Read,
    /// Connects a watcher again whose adoption an earlier run of the backend has finished. Only with ADOPT_EXISTING.
    Reattach,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptExistingWatcher {
    pub process_uuid: Uuid,
    pub watcher_pid: u32,
    pub os_creation_time_100ns: u64,
    pub watcher_executable: PathBuf,
    pub watcher_executable_sha256: String,
    pub control_socket: String,
    pub expected_public_verifier: String,
    pub ring_version: u32,
    pub record_size: u32,
    /// Original native launch-local signed readiness, not canonical durable START.
    pub original_challenge: String,
    pub original_signature: String,
    #[serde(deserialize_with = "deserialize_adopt_original_scope")]
    pub original_scope: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    pub runtime_instance_schema_id: String,
    pub runtime_instance_id: Uuid,
    pub runtime_host_scope_id: String,
    pub runtime_lease_protocol: String,
    pub runtime_lease_address: IpAddr,
    pub runtime_lease_port: u16,
    pub parent_os_creation_time_100ns: u64,
}

impl AdoptExistingWatcher {
    fn runtime_descriptor(&self) -> crate::process_ledger::EmbeddedRuntimeInstanceDescriptor {
        crate::process_ledger::EmbeddedRuntimeInstanceDescriptor {
            instance_id: self.runtime_instance_id,
            host_scope_id: self.runtime_host_scope_id.clone(),
            lease_protocol: self.runtime_lease_protocol.clone(),
            loopback_address: self.runtime_lease_address,
            loopback_port: self.runtime_lease_port,
        }
    }
}

// Close only the adoption wire. Shared scope deserialization and legacy callers stay unchanged.
fn deserialize_adopt_original_scope<'de, D>(
    deserializer: D,
) -> Result<crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use crate::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
        OwnerAccountId, WorkspaceScopeRef,
    };
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ClosedScope {
        owner_account_id: OwnerAccountId,
        actor_principal_id: ActorPrincipalId,
        authenticated_session_id: AuthenticatedSessionRef,
        access_space_id: AccessSpaceRef,
        workspace_id: WorkspaceScopeRef,
    }
    let scope = ClosedScope::deserialize(deserializer)?;
    Ok(ExactResourceScopeAttribution {
        owner_account_id: scope.owner_account_id,
        actor_principal_id: scope.actor_principal_id,
        authenticated_session_id: scope.authenticated_session_id,
        access_space_id: scope.access_space_id,
        workspace_id: scope.workspace_id,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct PalmistryLaunchReceipt {
    pub session_id: Uuid,
    pub process_uuid: Uuid,
    pub os_pid: u32,
    pub sandbox_adapter_id: &'static str,
    pub ledger_start_durable: bool,
    pub os_creation_time_100ns: u64,
}

#[derive(Debug, Serialize)]
struct TransportSigningSecretEnvelope {
    server_public_key: String,
    nonce: String,
    ciphertext: String,
}

#[derive(Debug, Serialize)]
struct PalmistryLaunchResponse {
    #[serde(flatten)]
    receipt: PalmistryLaunchReceipt,
    argus_signing_secret_envelope: TransportSigningSecretEnvelope,
}

#[derive(Clone)]
struct SessionSigningSecret(Arc<Zeroizing<[u8; 32]>>);

impl SessionSigningSecret {
    fn generate() -> Self {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let mut bytes = [0_u8; 32];
        bytes[..16].copy_from_slice(first.as_bytes());
        bytes[16..].copy_from_slice(second.as_bytes());
        Self(Arc::new(Zeroizing::new(bytes)))
    }

    fn as_bytes(&self) -> &[u8] {
        &self.0.as_ref()[..]
    }

    fn seal_for_transport(
        &self,
        request: &PalmistryLaunchRequest,
    ) -> Result<TransportSigningSecretEnvelope, PalmistryLaunchError> {
        let client_public = decode_hex_array::<32>(&request.transport_public_key)
            .map_err(|_| PalmistryLaunchError::bad_request("invalid transport public key"))?;
        let mut server_secret = Zeroizing::new([0_u8; 32]);
        getrandom::getrandom(server_secret.as_mut()).map_err(|error| {
            PalmistryLaunchError::unavailable(format!(
                "cannot generate Palmistry transport key: {error}"
            ))
        })?;
        let server_public = MontgomeryPoint::mul_base_clamped(*server_secret);
        let shared = Zeroizing::new(
            MontgomeryPoint(client_public)
                .mul_clamped(*server_secret)
                .to_bytes(),
        );
        let key = palmistry_transport_key(&shared, request.session_id, request.launch_nonce);
        let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| {
            PalmistryLaunchError::unavailable("cannot initialize Palmistry transport cipher")
        })?;
        let mut nonce = [0_u8; 12];
        getrandom::getrandom(&mut nonce).map_err(|error| {
            PalmistryLaunchError::unavailable(format!(
                "cannot generate Palmistry transport nonce: {error}"
            ))
        })?;
        let mut ciphertext = Zeroizing::new(self.0.as_ref().to_vec());
        cipher
            .encrypt_in_place(
                Nonce::from_slice(&nonce),
                palmistry_transport_aad(request.session_id, request.launch_nonce).as_slice(),
                &mut *ciphertext,
            )
            .map_err(|_| {
                PalmistryLaunchError::unavailable("cannot seal Palmistry signing secret")
            })?;
        Ok(TransportSigningSecretEnvelope {
            server_public_key: hex::encode(server_public.as_bytes()),
            nonce: hex::encode(nonce),
            ciphertext: hex::encode(ciphertext.as_slice()),
        })
    }
}

fn palmistry_transport_key(
    shared: &[u8; 32],
    session_id: Uuid,
    launch_nonce: Uuid,
) -> Zeroizing<[u8; 32]> {
    let mut digest = Sha256::new();
    digest.update(b"hsk.palmistry.transport-key@1\0");
    digest.update(shared);
    digest.update(session_id.as_bytes());
    digest.update(launch_nonce.as_bytes());
    Zeroizing::new(digest.finalize().into())
}

fn palmistry_transport_aad(session_id: Uuid, launch_nonce: Uuid) -> [u8; 32] {
    let mut aad = [0_u8; 32];
    aad[..16].copy_from_slice(session_id.as_bytes());
    aad[16..].copy_from_slice(launch_nonce.as_bytes());
    aad
}

fn decode_hex_array<const N: usize>(value: &str) -> Result<[u8; N], hex::FromHexError> {
    let mut bytes = [0_u8; N];
    hex::decode_to_slice(value, &mut bytes)?;
    Ok(bytes)
}

impl fmt::Debug for SessionSigningSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SessionSigningSecret([REDACTED])")
    }
}

#[derive(Clone)]
struct WatcherSigningSecret(Arc<Zeroizing<[u8; 32]>>);

impl WatcherSigningSecret {
    fn generate() -> Result<Self, PalmistryLaunchError> {
        let mut bytes = [0_u8; 32];
        getrandom::getrandom(&mut bytes).map_err(|error| {
            PalmistryLaunchError::unavailable(format!(
                "cannot generate Palmistry watcher signing key: {error}"
            ))
        })?;
        Ok(Self(Arc::new(Zeroizing::new(bytes))))
    }

    fn as_bytes(&self) -> &[u8] {
        &self.0.as_ref()[..]
    }

    fn verifying_key_bytes(&self) -> [u8; 32] {
        SigningKey::from_bytes(self.0.as_ref())
            .verifying_key()
            .to_bytes()
    }
}

impl fmt::Debug for WatcherSigningSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WatcherSigningSecret([REDACTED])")
    }
}

#[derive(Clone)]
pub struct PalmistryLaunchState {
    receipt_storage: SurrealStorage,
    receipt_scope: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    receipt_capability_registry: Option<Arc<crate::capabilities::CapabilityRegistry>>,
    ledger: LedgerBatcher,
    recorder: Arc<dyn FlightRecorder>,
    model_lane_store: ModelLaneStore,
    palmistry_store: SurrealPalmistryStore,
    reclaim: Arc<ScopedReclaim>,
    /// Exact five-field scope every reclaim issued by this launcher runs under.
    reclaim_scope: crate::process_ledger::ReclaimResourceScope,
    active: Arc<Mutex<HashMap<Uuid, LaunchSlot>>>,
    /// Watchers of this backend that never became ready and whose launch is not closed. A repeated
    /// launch must not take them up.
    unready: Arc<Mutex<std::collections::HashSet<Uuid>>>,
    adoption_operations: Arc<Mutex<HashMap<Uuid, Arc<OwnedWatcherAdoption>>>>,
    adoption_begin_locks: Arc<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>>,
}

// The state owner, not the HTTP future, retains the one operation and its actual task result.
// It outlives the worker, so outside `holders` it keeps nothing that holds the authority publication lock.
struct OwnedWatcherAdoption {
    request: PalmistryLaunchRequest,
    /// The START that a registration stores for the watcher. An adoption reads the stored one instead.
    original_start: Option<ProcessStart>,
    /// Who began the operation, for which resource and under which parent. A later read must be the same.
    caller: AdoptionCaller,
    resource_id: String,
    workspace_parent: surrealdb::types::RecordId,
    holders: Mutex<AdoptionLockHolders>,
    preparation: Mutex<AdoptionPreparation>,
    observed: Mutex<Option<Arc<CurrentWatcherOsObservation>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    original_monotonic: Instant,
    original_utc: chrono::DateTime<chrono::Utc>,
    budget: Mutex<Option<WatcherAdmissionBudget>>,
    deadline: Mutex<Option<WatcherAdmissionDeadline>>,
    issuance: Mutex<NativeWitnessIssuance>,
    verified_evidence: Mutex<Option<Arc<VerifiedWatcherChallenge>>>,
    outcome: Mutex<Option<Arc<crate::storage::surreal::PalmistryWatcherAdoptionResult>>>,
    publication: Mutex<Option<(PalmistryLaunchReceipt, SessionSigningSecret)>>,
    readback: Mutex<Option<WatcherAdmissionInspection>>,
}

/// Everything of an operation that holds the authority publication lock: while one of these lives, every logout and
/// every revocation waits. Only the worker needs them; its guard drops them when it ends in any way.
#[derive(Default)]
struct AdoptionLockHolders {
    authority: Option<Arc<PalmistryWatcherAdoptionAuthority>>,
    binding: Option<Arc<NativeWatcherOwnerBinding>>,
    /// Holds the binding.
    recheck: Option<Arc<dyn Fn() -> Result<(), String> + Send + Sync + 'static>>,
    /// While its transaction can still commit, the store holds a second one.
    prepared: Option<Arc<PalmistryWatcherPreparedAdmission>>,
}

enum AdoptionPreparation {
    Running,
    Unknown,
    /// The work ended before it sent anything: another operation uses or has used the watcher.
    Blocked { until: Option<chrono::DateTime<chrono::Utc>> },
    Verified {
        _observed: Arc<CurrentWatcherOsObservation>,
        _evidence: Arc<VerifiedWatcherChallenge>,
    },
    Failed(String),
}

struct AdoptionPreparationGuard {
    owner: Arc<OwnedWatcherAdoption>,
}

impl Drop for AdoptionPreparationGuard {
    fn drop(&mut self) {
        let result_missing = self.owner.outcome.lock().unwrap_or_else(|e| e.into_inner()).is_none();
        let mut preparation = self.owner.preparation.lock().unwrap_or_else(|e| e.into_inner());
        if result_missing && matches!(&*preparation, AdoptionPreparation::Running | AdoptionPreparation::Verified { .. }) {
            *preparation = AdoptionPreparation::Unknown;
        }
        drop(preparation);
        let holders = std::mem::take(&mut *self.owner.holders.lock().unwrap_or_else(|e| e.into_inner()));
        drop(holders);
    }
}

struct NativeWatcherOwnerBinding {
    operation_id: Uuid,
    request: PalmistryLaunchRequest,
    authority: Arc<PalmistryWatcherAdoptionAuthority>,
    authorization: Arc<PalmistryWatcherAdmissionAuthorization>,
    monotonic: Instant,
    expires_at: chrono::DateTime<chrono::Utc>,
}

enum NativeWitnessIssuance {
    Unissued,
    Issued,
}

/// Opaque native proof custody. It is moved once into prepared admission, never serialized.
pub(crate) struct NativeWatcherAdoptionWitness {
    binding: Arc<NativeWatcherOwnerBinding>,
    observed: Arc<CurrentWatcherOsObservation>,
    recheck: Arc<dyn Fn() -> Result<(), String> + Send + Sync + 'static>,
    evidence: Arc<VerifiedWatcherChallenge>,
}

#[derive(Debug)]
pub(crate) struct NativeWitnessError;

impl fmt::Display for NativeWitnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("native watcher admission binding unavailable")
    }
}
impl std::error::Error for NativeWitnessError {}

impl NativeWatcherAdoptionWitness {
    pub(crate) fn recheck_native_continuity(&self) -> Result<(), NativeWitnessError> {
        if Instant::now() >= self.binding.monotonic
            || chrono::Utc::now() >= self.binding.expires_at
        {
            return Err(NativeWitnessError);
        }
        self.validate_native_material()
    }

    pub(crate) fn validate_admission_binding(
        &self,
        authority: &Arc<PalmistryWatcherAdoptionAuthority>,
        input: &PalmistryWatcherAdoptionInput,
        original_deadline: Instant,
    ) -> Result<(), NativeWitnessError> {
        if !Arc::ptr_eq(authority, &self.binding.authority)
            || self.binding.operation_id != authority.operation_id()
            || original_deadline != self.binding.monotonic
            || Instant::now() >= original_deadline
            || chrono::Utc::now() >= self.binding.expires_at
        {
            return Err(NativeWitnessError);
        }
        self.binding.authorization.validate_binding(authority, &self.binding.expires_at)
            .map_err(|_| NativeWitnessError)?;
        let request = &self.binding.request;
        let adopt = validate_adopt_existing_shape(request).map_err(|_| NativeWitnessError)?;
        let parent_birth = i64::try_from(self.observed.parent_creation_time_100ns)
            .map_err(|_| NativeWitnessError)?;
        let watcher_birth = i64::try_from(self.observed.creation_time_100ns)
            .map_err(|_| NativeWitnessError)?;
        if self.observed.process_uuid != adopt.process_uuid
            || self.observed.watcher_pid != adopt.watcher_pid
            || self.observed.creation_time_100ns != adopt.os_creation_time_100ns
            || self.observed.parent_creation_time_100ns != adopt.parent_os_creation_time_100ns
            || input.verifier.session_id != request.session_id
            || input.verifier.launch_nonce != request.launch_nonce
            || input.verifier.process_uuid != adopt.process_uuid
            || input.verifier.parent_pid != i64::from(request.parent_pid)
            || input.verifier.watcher_pid != i64::from(adopt.watcher_pid)
            || input.verifier.watcher_creation_time_100ns != watcher_birth
            || input.parent_creation_time_100ns != parent_birth
            || input.verifier.executable_sha256 != self.observed.executable_sha256
            || self.observed.executable_sha256 != adopt.watcher_executable_sha256
            || decode_hex_array::<32>(&input.verifier.verifying_key_hex)
                .map_err(|_| NativeWitnessError)? != self.evidence.expected_verifier
            || input.signed_native_evidence != self.evidence.canonical_evidence(request)
                .map_err(|_| NativeWitnessError)?
        {
            return Err(NativeWitnessError);
        }
        self.recheck_native_continuity()
    }

    fn validate_native_material(&self) -> Result<(), NativeWitnessError> {
        let request = &self.binding.request;
        let adopt = validate_adopt_existing_shape(request).map_err(|_| NativeWitnessError)?;
        if decode_hex_array::<32>(&adopt.expected_public_verifier).map_err(|_| NativeWitnessError)?
            != self.evidence.expected_verifier
        {
            return Err(NativeWitnessError);
        }
        let identity = current_watcher_identity(request).map_err(|_| NativeWitnessError)?;
        let mut challenge_wire = serde_json::to_vec(
            &CurrentWatcherChallenge::ProvenanceChallengeV1 {
                identity: identity.clone(),
                challenge: self.evidence.fresh_challenge,
                transport_public_key: self.evidence.transport_public_key,
            },
        ).map_err(|_| NativeWitnessError)?;
        challenge_wire.push(b'\n');
        if self.evidence.challenge_wire != challenge_wire
            || self.evidence.signed_payload != current_watcher_challenge_bytes(
                &identity, self.evidence.fresh_challenge, self.evidence.transport_public_key,
            ).map_err(|_| NativeWitnessError)?
            || decode_hex_array::<32>(&request.transport_public_key).map_err(|_| NativeWitnessError)?
                != self.evidence.transport_public_key
        {
            return Err(NativeWitnessError);
        }
        verify_current_watcher_ready(
            &self.evidence.reply, &identity, self.evidence.expected_verifier,
            self.evidence.fresh_challenge, self.evidence.transport_public_key,
        ).map_err(|_| NativeWitnessError)?;
        (self.recheck)().map_err(|_| NativeWitnessError)?;
        Ok(())
    }
}

fn issue_native_watcher_adoption_witness(
    owner: &Arc<OwnedWatcherAdoption>,
    authorization: &Arc<PalmistryWatcherAdmissionAuthorization>,
    deadline: &WatcherAdmissionDeadline,
) -> Result<NativeWatcherAdoptionWitness, NativeWitnessError> {
    let (authority, binding, recheck) = {
        let holders = owner.holders.lock().unwrap_or_else(|e| e.into_inner());
        (
            holders.authority.clone().ok_or(NativeWitnessError)?,
            holders.binding.clone().ok_or(NativeWitnessError)?,
            holders.recheck.clone().ok_or(NativeWitnessError)?,
        )
    };
    if !Arc::ptr_eq(authorization, &binding.authorization)
        || !Arc::ptr_eq(&authority, &binding.authority)
        || !same_launch_identity(&owner.request, &binding.request)
        || deadline.monotonic() != binding.monotonic
        || deadline.expires_at() != &binding.expires_at
        || Instant::now() >= binding.monotonic
        || chrono::Utc::now() >= binding.expires_at
    {
        return Err(NativeWitnessError);
    }
    let evidence = match &*owner.preparation.lock().unwrap_or_else(|e| e.into_inner()) {
        AdoptionPreparation::Verified { _evidence, .. } => Arc::clone(_evidence),
        _ => return Err(NativeWitnessError),
    };
    let observed = owner.observed.lock().unwrap_or_else(|e| e.into_inner())
        .as_ref().cloned().ok_or(NativeWitnessError)?;
    let witness = NativeWatcherAdoptionWitness { binding, observed, recheck, evidence };
    witness.recheck_native_continuity()?;
    authorization.validate_binding(&authority, deadline.expires_at())
        .map_err(|_| NativeWitnessError)?;
    let mut issuance = owner.issuance.lock().unwrap_or_else(|e| e.into_inner());
    match &*issuance {
        NativeWitnessIssuance::Unissued => *issuance = NativeWitnessIssuance::Issued,
        NativeWitnessIssuance::Issued => return Err(NativeWitnessError),
    }
    Ok(witness)
}

struct VerifiedWatcherChallenge {
    challenge_wire: Vec<u8>,
    reply: Vec<u8>,
    signed_payload: Vec<u8>,
    fresh_challenge: [u8; 32],
    expected_verifier: [u8; 32],
    transport_public_key: [u8; 32],
}

impl VerifiedWatcherChallenge {
    fn canonical_evidence(&self, request: &PalmistryLaunchRequest) -> Result<serde_json::Value, PalmistryLaunchError> {
        let adopt = validate_adopt_existing_shape(request)?;
        Ok(json!({
            "schema_id": "handshake.palmistry.watcher-adoption-native-evidence",
            "schema_version": 1,
            "challenge_wire_hex": hex::encode(&self.challenge_wire),
            "reply_json_bytes_hex": hex::encode(&self.reply),
            "signed_payload_hex": hex::encode(&self.signed_payload),
            "fresh_challenge_hex": hex::encode(self.fresh_challenge),
            "expected_verifier_hex": hex::encode(self.expected_verifier),
            "transport_public_key_hex": hex::encode(self.transport_public_key),
            "original_readiness": {
                "challenge": adopt.original_challenge,
                "signature": adopt.original_signature,
            },
            "observed_os": {
                "watcher_creation_time_100ns": adopt.os_creation_time_100ns.to_string(),
                "parent_creation_time_100ns": adopt.parent_os_creation_time_100ns.to_string(),
            },
        }))
    }
}

#[derive(Clone)]
enum LaunchSlot {
    Launching(PalmistryLaunchRequest),
    Active {
        request: PalmistryLaunchRequest,
        receipt: PalmistryLaunchReceipt,
        signing_secret: SessionSigningSecret,
        watcher_verifying_key: [u8; 32],
        diagnostic_envelopes: std::collections::VecDeque<DiagnosticEnvelope>,
        lifecycle_ownership: WatcherLifecycleOwnership,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatcherLifecycleOwnership {
    AttachedReaper,
    DetachedReattached,
    /// Taken over by an adoption. Its row ends only with its own observed end; nothing here reclaims it.
    Adopted,
}

/// Exact child ownership for one launch attempt until ownership is transferred
/// to the dedicated reaper. `std::process::Child` does not kill on Drop, so a
/// cancelled launch future must hold an explicit kill-and-join guard.
struct PalmistryLaunchAttempt {
    child: Option<Child>,
}

impl PalmistryLaunchAttempt {
    fn new(spawned: SpawnedPalmistry) -> (Self, String, u64) {
        (
            Self {
                child: Some(spawned.child),
            },
            spawned.executable_sha256,
            spawned.os_creation_time_100ns,
        )
    }

    fn child(&self) -> &Child {
        self.child
            .as_ref()
            .expect("Palmistry launch attempt retains child ownership")
    }

    fn take_child(&mut self) -> Child {
        self.child
            .take()
            .expect("Palmistry child ownership transfers exactly once")
    }

    /// Kills the watcher and answers its exit code only when its end is proven. The wait has a
    /// limit; without a proof the caller must not ask for a STOP.
    fn terminate_and_wait(&mut self) -> std::io::Result<Option<i32>> {
        let mut child = self.child.take().ok_or_else(|| {
            std::io::Error::other("the Palmistry child was already handed over")
        })?;
        let ended = kill_and_prove_end(&mut child);
        if let Err(error) = &ended {
            tracing::warn!(
                watcher_pid = child.id(),
                error = %error,
                "the end of a Palmistry watcher is not proven; it may still run"
            );
        }
        ended.map(|status| status.code())
    }
}

impl Drop for PalmistryLaunchAttempt {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.terminate_and_wait();
        }
    }
}

struct LaunchingSlotGuard {
    active: Arc<Mutex<HashMap<Uuid, LaunchSlot>>>,
    request: PalmistryLaunchRequest,
}

impl LaunchingSlotGuard {
    fn new(active: Arc<Mutex<HashMap<Uuid, LaunchSlot>>>, request: PalmistryLaunchRequest) -> Self {
        Self { active, request }
    }
}

impl Drop for LaunchingSlotGuard {
    fn drop(&mut self) {
        remove_matching_launching_slot(&self.active, &self.request);
    }
}

impl WatcherLifecycleOwnership {
    fn has_attached_reaper(self) -> bool {
        matches!(self, Self::AttachedReaper)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticEnvelope {
    behavior_id: String,
    run_id: String,
    lane_id: String,
    heartbeat_counter: u64,
    correlation_hmac: String,
}

impl PalmistryLaunchState {
    pub fn new(
        ledger: LedgerBatcher,
        recorder: Arc<dyn FlightRecorder>,
        surreal_storage: SurrealStorage,
        exact_scope: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
        reclaim: Arc<ScopedReclaim>,
    ) -> Self {
        let reclaim_scope = crate::process_ledger::ReclaimResourceScope::from_exact(&exact_scope)
            .expect("exact five-field ResourceScope converts to a reclaim scope");
        let resource_scope = crate::swarm_orchestration::resource_scope::ResourceScope::new(
            exact_scope.owner_account_id,
            exact_scope.actor_principal_id,
        )
        .with_session(exact_scope.authenticated_session_id)
        .with_access_space(exact_scope.access_space_id)
        .with_workspace(exact_scope.workspace_id.clone());
        Self {
            receipt_storage: surreal_storage.clone(),
            receipt_scope: exact_scope.clone(),
            receipt_capability_registry: None,
            ledger,
            recorder,
            model_lane_store: ModelLaneStore::new_scoped_with_lifecycle(
                surreal_storage.clone(), resource_scope, surreal_storage.resource_access_lifecycle()),
            palmistry_store: SurrealPalmistryStore::new_exact(surreal_storage, exact_scope),
            reclaim,
            reclaim_scope,
            active: Arc::new(Mutex::new(HashMap::new())),
            unready: Arc::default(),
            adoption_operations: Arc::new(Mutex::new(HashMap::new())),
            adoption_begin_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_capability_registry(mut self, registry: Arc<crate::capabilities::CapabilityRegistry>) -> Self {
        self.receipt_capability_registry = Some(registry);
        self
    }

    pub async fn active_count(&self) -> usize {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn unready_watchers(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<Uuid>> {
        self.unready.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticObservationRequest {
    diagnostics_session_id: Uuid,
    behavior_id: String,
    run_id: String,
    lane_id: String,
    heartbeat_counter: u64,
    proof: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PalmistryObservationRecord {
    schema_id: String,
    session_id: Uuid,
    launch_nonce: Uuid,
    heartbeat_counter: u64,
    watcher_pid: u32,
    observed_at_unix_ms: u64,
    behavior_observations: Vec<BehaviorObservationRecord>,
    watcher_creation_time_100ns: u64,
    source_proof: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BehaviorObservationRecord {
    mechanism: String,
    heartbeat_counter: u64,
    observed_at_unix_ms: u64,
    correlation_hmac: String,
}

#[derive(Debug, Clone)]
struct DurableWatcherVerifier {
    session_id: Uuid,
    launch_nonce: Uuid,
    parent_pid: i64,
    watcher_pid: i64,
    watcher_creation_time_100ns: i64,
    process_uuid: Uuid,
    executable_sha256: String,
    verifying_key_hex: String,
}

impl DurableWatcherVerifier {
    fn verifying_key(&self) -> Result<[u8; 32], PalmistryLaunchError> {
        hex::decode(self.verifying_key_hex.trim())
            .map_err(|_| PalmistryLaunchError::bad_request("invalid durable Palmistry verifier"))?
            .try_into()
            .map_err(|_| PalmistryLaunchError::bad_request("invalid durable verifier length"))
    }
}

impl From<SurrealPalmistryVerifier> for DurableWatcherVerifier {
    fn from(verifier: SurrealPalmistryVerifier) -> Self {
        Self {
            session_id: verifier.session_id,
            launch_nonce: verifier.launch_nonce,
            parent_pid: verifier.parent_pid,
            watcher_pid: verifier.watcher_pid,
            watcher_creation_time_100ns: verifier.watcher_creation_time_100ns,
            process_uuid: verifier.process_uuid,
            executable_sha256: verifier.executable_sha256,
            verifying_key_hex: verifier.verifying_key_hex,
        }
    }
}

impl From<&DurableWatcherVerifier> for SurrealPalmistryVerifier {
    fn from(verifier: &DurableWatcherVerifier) -> Self {
        Self {
            session_id: verifier.session_id,
            launch_nonce: verifier.launch_nonce,
            parent_pid: verifier.parent_pid,
            watcher_pid: verifier.watcher_pid,
            watcher_creation_time_100ns: verifier.watcher_creation_time_100ns,
            process_uuid: verifier.process_uuid,
            executable_sha256: verifier.executable_sha256.clone(),
            verifying_key_hex: verifier.verifying_key_hex.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArgusActionReceiptRequest {
    diagnostics_session_id: Uuid,
    action_id: String,
    action: String,
    connection_id: String,
    agent_id: String,
    agent_label: String,
    window_id: String,
    author_id: String,
    before_revision: u64,
    after_revision: Option<u64>,
    status: String,
    proof: String,
}

#[derive(Debug, Clone, Serialize)]
struct ArgusActionDurabilityReceipt {
    event_ledger_event_id: String,
    flight_recorder_event_id: Option<Uuid>,
    flight_recorder_mirrored: bool,
    durable: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveredSurvivorSummary {
    pub record_id: Uuid,
    pub source_session_id: Uuid,
    pub kind: String,
    pub observed_at_unix_ms: u64,
    pub parent_pid: u32,
    pub parent_exit_code: Option<u32>,
    pub heartbeat_stale_ms: Option<u64>,
    pub os_hung_window_confirmed: bool,
    pub minidump_status: String,
    pub imported: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PalmistryRecoverRequest {
    current_session_id: Uuid,
    launch_nonce: Uuid,
    summary: RecoveredSurvivorSummary,
    /// The watcher that wrote the report. The older import does not ask for it.
    #[serde(default)]
    source_process_uuid: Option<Uuid>,
    proof: String,
}

#[derive(Debug)]
struct PalmistryLaunchError {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

impl std::fmt::Display for PalmistryLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.code, self.status, self.detail)
    }
}

impl PalmistryLaunchError {
    fn receipt_authentication_required() -> Self {
        Self { status: StatusCode::UNAUTHORIZED, code: "HSK-401-FR-SESSION", detail: "authenticated Argus session required".to_owned() }
    }

    fn receipt_permission_denied() -> Self {
        Self { status: StatusCode::FORBIDDEN, code: "HSK-403-PROTECTED-RESOURCE", detail: "Argus receipt permission denied".to_owned() }
    }

    /// The store failed while a receipt was authenticated or its rights were checked. The cause is
    /// in the log.
    fn receipt_store_failed() -> Self {
        Self { status: StatusCode::INTERNAL_SERVER_ERROR, code: "internal_error", detail: "the store failed while the Argus receipt was checked".to_owned() }
    }

    fn bad_request(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "PALMISTRY_LAUNCH_INVALID",
            detail: detail.into(),
        }
    }

    fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "PALMISTRY_LAUNCH_UNAVAILABLE",
            detail: detail.into(),
        }
    }

    fn bad_request_io(stage: &'static str, source: std::io::Error) -> Self {
        Self::bad_request(format!(
            "Palmistry request validation stage `{stage}` failed ({:?}): {source}",
            source.kind()
        ))
    }
}

impl IntoResponse for PalmistryLaunchError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": self.code, "detail": self.detail})),
        )
            .into_response()
    }
}

struct AdoptionCallerAuthentication {
    token: String,
    caller: AdoptionCaller,
}
/// The signed-in caller without its token.
#[derive(Clone, PartialEq, Eq)]
struct AdoptionCaller {
    channel: String,
    account: String,
    principal: String,
    session: String,
    space: String,
    actor_id: String,
    actor_kind: String,
    principal_kind: String,
}
impl AdoptionCallerAuthentication {
    fn new(
        token: &str, channel: &str, context: crate::storage::surreal::local_accounts::LocalSessionContext,
    ) -> Self {
        Self {
            token: token.to_owned(),
            caller: AdoptionCaller {
                channel: channel.to_owned(),
                account: context.identity.account_id, principal: context.identity.principal_id,
                session: context.session_id, space: context.identity.access_space_id,
                actor_id: context.actor_id, actor_kind: context.actor_kind,
                principal_kind: context.principal_kind,
            },
        }
    }
    fn input(&self) -> crate::storage::surreal::resource_authority::RoleAuthorityAuthInput {
        crate::storage::surreal::resource_authority::RoleAuthorityAuthInput::new(
            self.token.clone(), self.caller.channel.clone(),
        )
    }
}
async fn adoption_credentials(
    state: &PalmistryLaunchState, headers: &HeaderMap,
) -> Result<AdoptionCallerAuthentication, PalmistryLaunchError> {
    let channel = crate::api::stage::capture_channel_binding(headers)
        .map_err(|_| PalmistryLaunchError::receipt_authentication_required())?;
    let token = headers.get("x-hsk-session-token").and_then(|value| value.to_str().ok())
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(PalmistryLaunchError::receipt_authentication_required)?;
    adoption_login(state, token, &channel.binding_hash).await
}
/// Only a login that the store refused is a missing one. Without an answer of the store nobody knows.
async fn adoption_login(
    state: &PalmistryLaunchState, token: &str, channel: &str,
) -> Result<AdoptionCallerAuthentication, PalmistryLaunchError> {
    let context = state.receipt_storage.authenticate_local_session(token, channel).await.map_err(|error| {
        if crate::api::authority::login_refused(&error) {
            return PalmistryLaunchError::receipt_authentication_required();
        }
        crate::api::authority::store_refusal_or_fault("watcher_adoption.login", &error);
        PalmistryLaunchError::unavailable("the login cannot be checked now; try again")
    })?;
    Ok(AdoptionCallerAuthentication::new(token, channel, context))
}
fn adoption_budget_error(error: crate::storage::surreal::SurrealPalmistryError) -> PalmistryLaunchError {
    match error {
        crate::storage::surreal::SurrealPalmistryError::WatcherAdmissionExpired => PalmistryLaunchError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "HSK-503-WATCHER-ADMISSION-EXPIRED",
            detail: "restart Handshake to connect crash watching again".to_owned(),
        },
        _ => PalmistryLaunchError::unavailable("native admission configuration unavailable"),
    }
}

/// Without an answer of the store nobody knows whether the right exists: a busy lock is not a missing right.
fn adoption_authority_error(
    error: crate::storage::surreal::resource_authority::ResourceAuthorityError,
) -> PalmistryLaunchError {
    use crate::storage::surreal::{resource_authority::ResourceAuthorityError, SurrealStorageError};
    match error {
        ResourceAuthorityError::Storage(SurrealStorageError::StatementTimeout { .. }
            | SurrealStorageError::StatementBudgetExhausted { .. }
            | SurrealStorageError::TransactionSettlementPending { .. }
            | SurrealStorageError::Closed) =>
            PalmistryLaunchError::unavailable("the rights for this watcher cannot be read now; try again"),
        _ => PalmistryLaunchError::receipt_permission_denied(),
    }
}
/// As [`adoption_authority_error`], for the look at a stored admission.
fn adoption_inspection_error(error: crate::storage::surreal::SurrealPalmistryError) -> PalmistryLaunchError {
    use crate::storage::surreal::{resource_authority::ResourceAuthorityError, SurrealPalmistryError};
    match error {
        SurrealPalmistryError::Storage(error) => adoption_authority_error(ResourceAuthorityError::Storage(error)),
        SurrealPalmistryError::Authority(error) => adoption_authority_error(error),
        _ => PalmistryLaunchError::receipt_permission_denied(),
    }
}
/// What is stored about the operation, for a caller who only reads.
async fn inspect_adoption_for_reader(
    state: &PalmistryLaunchState, authority: &Arc<PalmistryWatcherAdoptionAuthority>, operation_id: Uuid,
) -> Result<WatcherAdmissionInspection, PalmistryLaunchError> {
    state.receipt_storage.inspect_watcher_admission(authority, operation_id, WatcherAdmissionPurpose::Adopt)
        .await.map_err(adoption_inspection_error)
}
/// The rights of this caller for this watcher. Holds the authority publication lock as long as it lives.
async fn capture_adoption_authority(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication,
    operation_id: Uuid, watcher_id: Uuid,
) -> Result<Arc<PalmistryWatcherAdoptionAuthority>, PalmistryLaunchError> {
    let registry = state.receipt_capability_registry.as_ref()
        .ok_or_else(PalmistryLaunchError::receipt_permission_denied)?;
    let parent = state.receipt_storage.canonical_watcher_workspace_parent(watcher_id)
        .await.map_err(adoption_authority_error)?
        .ok_or_else(PalmistryLaunchError::receipt_permission_denied)?;
    state.receipt_storage.capture_palmistry_watcher_adoption_authority(
        operation_id, registry, authentication.input(), watcher_id, parent,
    ).await.map_err(adoption_authority_error)
}
fn adoption_receipt_json(
    receipt: &crate::storage::surreal::PalmistryWatcherAdoptionReceipt,
) -> serde_json::Value {
    json!({
        "operation_id": receipt.operation_id, "process_uuid": receipt.process_uuid,
        "diagnostic_session_id": receipt.diagnostic_session_id,
        "original_started_at": receipt.original_started_at,
        "custodian_registration_id": receipt.custodian_registration_id,
        "verifier_record_id": receipt.verifier_record_id, "start_record_id": receipt.start_record_id,
        "event_ledger_event_id": receipt.event_ledger_event_id, "input_hash": receipt.input_hash,
    })
}
fn adoption_outcome_receipt(
    result: &crate::storage::surreal::PalmistryWatcherAdoptionResult,
) -> Option<&crate::storage::surreal::PalmistryWatcherAdoptionReceipt> {
    use crate::storage::surreal::PalmistryWatcherAdoptionResult;
    match result {
        PalmistryWatcherAdoptionResult::Applied(receipt)
        | PalmistryWatcherAdoptionResult::AlreadyApplied(receipt) => Some(receipt),
        PalmistryWatcherAdoptionResult::Uncertain { canonical_receipt, .. } => canonical_receipt.as_ref(),
    }
}
fn owned_adoption_response(owner: &OwnedWatcherAdoption) -> Result<Response, PalmistryLaunchError> {
    use crate::storage::surreal::PalmistryWatcherAdoptionResult;
    let outcome = owner.outcome.lock().unwrap_or_else(|e| e.into_inner());
    let publication = owner.publication.lock().unwrap_or_else(|e| e.into_inner());
    let status = outcome.as_ref().and_then(|result| match &**result {
        PalmistryWatcherAdoptionResult::Applied(_) => Some("APPLIED"),
        PalmistryWatcherAdoptionResult::AlreadyApplied(_) => Some("ALREADY_APPLIED"),
        PalmistryWatcherAdoptionResult::Uncertain { .. } => None,
    });
    let canonical = outcome.as_ref().and_then(|result| adoption_outcome_receipt(result));
    if let (Some(status), Some((receipt, secret)), Some(canonical)) = (status, publication.as_ref(), canonical) {
        if Some(canonical.operation_id) != owner.request.adoption_operation_id
            || canonical.process_uuid != receipt.process_uuid
            || canonical.diagnostic_session_id != owner.request.session_id
        {
            return Err(PalmistryLaunchError::unavailable("admission response binding unavailable"));
        }
        let sealed = launch_response(receipt.clone(), secret, &owner.request)?.0;
        return Ok((StatusCode::OK, Json(json!({
            "adoption_operation_id": canonical.operation_id,
            "process_uuid": receipt.process_uuid, "adoption_status": status, "receipt": sealed,
            "canonical_receipt": adoption_receipt_json(canonical),
        }))).into_response());
    }
    let mut response = uncertain_adoption_value(&owner.request);
    if let Some(canonical) = canonical {
        response["canonical_receipt"] = adoption_receipt_json(canonical);
    } else {
        let readback = owner.readback.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(WatcherAdmissionInspection::ExistingReadOnly(result)) = readback.as_ref() {
            if let Some(canonical) = adoption_outcome_receipt(result) {
                response["canonical_receipt"] = adoption_receipt_json(canonical);
            }
        }
    }
    Ok((StatusCode::ACCEPTED, Json(response)).into_response())
}
fn uncertain_adoption_value(request: &PalmistryLaunchRequest) -> serde_json::Value {
    json!({
        "adoption_operation_id": request.adoption_operation_id,
        "process_uuid": request.adopt_existing.as_ref().map(|adopt| adopt.process_uuid),
        "adoption_status": "UNCERTAIN", "receipt": null, "canonical_receipt": null,
        "diagnostic": "original operation not positively settled; its operation id stays taken",
    })
}
fn uncertain_adoption_response(request: &PalmistryLaunchRequest) -> Response {
    (StatusCode::ACCEPTED, Json(uncertain_adoption_value(request))).into_response()
}
/// For an operation that did nothing because another one was first. Only for a caller whose right to this watcher is
/// proven: everybody else gets the answer for an unknown watcher, or 503 while another change of rights is busy.
fn blocked_adoption_response(until: Option<chrono::DateTime<chrono::Utc>>) -> Response {
    (StatusCode::CONFLICT, Json(json!({
        "error": "HSK-409-WATCHER-BLOCKED-BY-OTHER-OPERATION",
        "reason": "watcher_blocked_by_other_operation",
        "detail": "another operation uses this watcher or has already connected it; \
                   nothing was stored for this one, and a new attempt needs a new operation id",
        "blocked_until": until,
    }))).into_response()
}
/// Nothing was stored for the operation and nothing was sent that changes the watcher, for example because it did not
/// answer in time while the app was starting. Its id stays taken, so a new attempt needs a new one.
fn adoption_not_sent() -> PalmistryLaunchError {
    PalmistryLaunchError {
        status: StatusCode::CONFLICT,
        code: "HSK-409-WATCHER-ADOPTION-NOT-SENT",
        detail: "nothing was stored for this operation; a new attempt needs a new operation id".to_owned(),
    }
}
async fn read_owned_watcher_adoption(
    state: &PalmistryLaunchState, request: &PalmistryLaunchRequest,
    authentication: &AdoptionCallerAuthentication, owner: Arc<OwnedWatcherAdoption>,
) -> Result<Response, PalmistryLaunchError> {
    if !same_launch_identity(&owner.request, request) || owner.caller != authentication.caller {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    let operation_id = request.adoption_operation_id.expect("validated operation");
    let watcher_id = validate_adopt_existing_shape(request)?.process_uuid;
    // The rights of this request, not those of the one that began. They end with this request.
    let authority = capture_adoption_authority(state, authentication, operation_id, watcher_id).await?;
    if authority.record_user_scope().resource_id != owner.resource_id
        || authority.workspace_parent().id != owner.workspace_parent
    {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    // Final for this operation id while this backend runs, also when the other operation has ended since. After a
    // restart nothing remembers it: once the way is free, a READ is uncertain and a BEGIN starts an adoption.
    let blocked = match &*owner.preparation.lock().unwrap_or_else(|e| e.into_inner()) {
        AdoptionPreparation::Blocked { until } => Some(*until),
        _ => None,
    };
    if let Some(until) = blocked {
        return Ok(blocked_adoption_response(until));
    }
    // `Failed` is only set without a native witness and without a prepared admission, so before the first step that can
    // store anything. The store must say the same.
    let failed = matches!(
        &*owner.preparation.lock().unwrap_or_else(|e| e.into_inner()), AdoptionPreparation::Failed(_),
    );
    let inspection = inspect_adoption_for_reader(state, &authority, operation_id).await?;
    if failed && !matches!(inspection, WatcherAdmissionInspection::ExistingReadOnly(_)) {
        return Err(adoption_not_sent());
    }
    *owner.readback.lock().unwrap_or_else(|e| e.into_inner()) = Some(inspection);
    let response = owned_adoption_response(&owner);
    // The answer can carry the sealed secret: no logout finishes before it is built.
    drop(authority);
    response
}
/// A read of an operation that this process does not know, for example after a restart.
async fn read_stored_watcher_adoption(
    state: &PalmistryLaunchState, request: &PalmistryLaunchRequest, authentication: &AdoptionCallerAuthentication,
) -> Result<Response, PalmistryLaunchError> {
    let operation_id = request.adoption_operation_id.expect("validated operation");
    let watcher_id = validate_adopt_existing_shape(request)?.process_uuid;
    let authority = capture_adoption_authority(state, authentication, operation_id, watcher_id).await?;
    let mut response = uncertain_adoption_value(request);
    match inspect_adoption_for_reader(state, &authority, operation_id).await? {
        WatcherAdmissionInspection::BlockedByAnother { until } => return Ok(blocked_adoption_response(until)),
        WatcherAdmissionInspection::ExistingReadOnly(result) => {
            if let Some(receipt) = adoption_outcome_receipt(&result) {
                response["canonical_receipt"] = adoption_receipt_json(receipt);
            }
        }
        WatcherAdmissionInspection::NoPriorRelevantAdmission => {}
    }
    Ok((StatusCode::ACCEPTED, Json(response)).into_response())
}
/// Two requests that begin the same operation wait for each other.
fn watcher_begin_lock(state: &PalmistryLaunchState, operation_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = state.adoption_begin_locks.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(locks.entry(operation_id).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))))
}
async fn prepare_owned_watcher_adoption(
    state: &PalmistryLaunchState, headers: &HeaderMap, request: PalmistryLaunchRequest,
) -> Result<Response, PalmistryLaunchError> {
    let watcher_id = validate_adopt_existing_shape(&request)?.process_uuid;
    let operation_id = request.adoption_operation_id.filter(|id| !id.is_nil())
        .ok_or_else(|| PalmistryLaunchError::bad_request("ADOPT_EXISTING requires a nonnil adoption_operation_id"))?;
    let intent = request.adoption_intent
        .ok_or_else(|| PalmistryLaunchError::bad_request("ADOPT_EXISTING requires adoption_intent"))?;
    let authentication = adoption_credentials(state, headers).await?;
    if intent == AdoptionIntent::Reattach {
        return reattach_owned_watcher(state, &authentication, &request).await;
    }
    let existing = state.adoption_operations.lock().unwrap_or_else(|e| e.into_inner())
        .get(&operation_id).cloned();
    if let Some(owner) = existing {
        return read_owned_watcher_adoption(state, &request, &authentication, owner).await;
    }
    let begin_lock = (intent == AdoptionIntent::Begin).then(|| watcher_begin_lock(state, operation_id));
    let _begin_guard = match begin_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let existing = state.adoption_operations.lock().unwrap_or_else(|e| e.into_inner())
        .get(&operation_id).cloned();
    if let Some(owner) = existing {
        return read_owned_watcher_adoption(state, &request, &authentication, owner).await;
    }
    if intent == AdoptionIntent::Read {
        return read_stored_watcher_adoption(state, &request, &authentication).await;
    }
    let authority = capture_adoption_authority(state, &authentication, operation_id, watcher_id).await?;
    let budget = state.receipt_storage.watcher_admission_operation_budget()
        .map_err(adoption_budget_error)?;
    let owner = Arc::new(OwnedWatcherAdoption::begin(
        request, authentication.caller, Arc::clone(&authority), budget,
    ));
    state.adoption_operations.lock().unwrap_or_else(|e| e.into_inner())
        .insert(operation_id, Arc::clone(&owner));
    let worker_owner = Arc::clone(&owner);
    let worker_state = state.clone();
    spawn_adoption_worker(&owner, async move {
        run_owned_watcher_admission(&worker_state, &worker_owner).await
    });
    let response = owned_adoption_response(&owner);
    // The answer can carry the sealed secret: no logout finishes before it is built.
    drop(authority);
    response
}

/// Connects the watcher of an adoption that an earlier run of this backend, or an earlier activation of a Workspace in
/// this run, has finished: the secret of the app went with it. It writes nothing to the store. The rights are held until
/// the answer is built, and dropping the request gives them back.
async fn reattach_owned_watcher(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication, request: &PalmistryLaunchRequest,
) -> Result<Response, PalmistryLaunchError> {
    let deadline = Instant::now().checked_add(state.receipt_storage.watcher_reattachment_limit())
        .ok_or_else(|| PalmistryLaunchError::unavailable("invalid reattachment deadline"))?;
    SurrealStorage::with_operation_deadline(deadline, async {
        let authority = capture_reattachment_authority(state, authentication, request).await?;
        let adopt = validate_adopt_existing_shape(request)?;
        let connected = async {
            let observed = observe_current_watcher_os_identity(request)?;
            let recheck = || {
                if Instant::now() >= deadline {
                    return Err(PalmistryLaunchError::unavailable("the time for the reattachment is over"));
                }
                observed.recheck_after_challenge()?;
                verify_native_runtime_lease(request, &observed)
            };
            recheck()?;
            let evidence = challenge_current_owned_watcher(request, deadline).await.map_err(|error| {
                if error.status == StatusCode::BAD_REQUEST {
                    PalmistryLaunchError { code: "HSK-400-WATCHER-CHALLENGE", ..error }
                } else {
                    error
                }
            })?;
            recheck()?;
            publish_reattachment(state, &authority, request, &evidence, &recheck).await
        }.await;
        let error = match connected {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        // Only a proven end may say that the watcher is gone: the app then stops trying.
        let look = crate::sandbox::palmistry_watcher::look_at_process(
            adopt.watcher_pid, adopt.os_creation_time_100ns, None,
        ).await;
        Err(if look == crate::sandbox::palmistry_watcher::ProcessLook::Gone { watcher_not_running() } else { error })
    }).await
}

fn watcher_not_running() -> PalmistryLaunchError {
    watcher_conflict("HSK-409-WATCHER-NOT-RUNNING", "this watcher has ended; restart Handshake to get a new one")
}

fn watcher_not_adopted() -> PalmistryLaunchError {
    watcher_conflict("HSK-409-WATCHER-NOT-ADOPTED", "no finished adoption with this operation id fits this watcher")
}

/// While the admission is open, or this activation has the operation itself, only the result of that work counts. The
/// record of the admissions outlives a change of the Workspace and the connection does not, so an ended admission without
/// its operation is the work of an earlier activation and does not stand in the way.
fn require_adoption_of_an_earlier_activation(
    state: &PalmistryLaunchState, operation_id: Uuid,
) -> Result<(), PalmistryLaunchError> {
    let open = state.receipt_storage.watcher_admission_end(operation_id) == Some(None);
    let known = state.adoption_operations.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&operation_id);
    if !open && !known {
        return Ok(());
    }
    Err(watcher_conflict(
        "HSK-409-WATCHER-ADOPTED-BY-THIS-BACKEND",
        "this backend has made the adoption itself; read its result with adoption_intent READ",
    ))
}

/// The rights of the login that adopted the watcher, when the adoption is finished and still open.
async fn capture_reattachment_authority(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication, request: &PalmistryLaunchRequest,
) -> Result<Arc<PalmistryWatcherAdoptionAuthority>, PalmistryLaunchError> {
    use crate::storage::surreal::WatcherAdoptionState;
    let adopt = validate_adopt_existing_shape(request)?;
    let operation_id = request.adoption_operation_id.expect("validated operation");
    let authority = capture_adoption_authority(state, authentication, operation_id, adopt.process_uuid).await?;
    if authority.exact_scope() != &adopt.original_scope {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    require_adoption_of_an_earlier_activation(state, operation_id)?;
    let store = SurrealPalmistryStore::new_exact(state.receipt_storage.clone(), authority.exact_scope().clone());
    match store.watcher_adoption_state(&authority).await.map_err(adoption_inspection_error)? {
        WatcherAdoptionState::Open => Ok(authority),
        WatcherAdoptionState::Missing => Err(watcher_not_adopted()),
        WatcherAdoptionState::OtherLogin => Err(PalmistryLaunchError::receipt_permission_denied()),
        WatcherAdoptionState::Ended => Err(watcher_not_running()),
        WatcherAdoptionState::Retired => Err(watcher_conflict(
            "HSK-409-WATCHER-RETIRED", "the key of this watcher is retired; restart Handshake to get a new one",
        )),
    }
}

/// Makes the watcher the active one of its session, with a new secret, or with the same one when an earlier reattachment
/// has done that. `evidence` is the fresh answer of the watcher, `recheck` the last look at it.
async fn publish_reattachment(
    state: &PalmistryLaunchState, authority: &Arc<PalmistryWatcherAdoptionAuthority>,
    request: &PalmistryLaunchRequest, evidence: &VerifiedWatcherChallenge,
    recheck: &(dyn Fn() -> Result<(), PalmistryLaunchError> + Send + Sync),
) -> Result<Response, PalmistryLaunchError> {
    use crate::storage::surreal::SurrealPalmistryError;
    let adopt = validate_adopt_existing_shape(request)?;
    let (verifier, parent_birth) = requested_verifier(request)?;
    let fresh = evidence.canonical_evidence(request)?;
    let store = SurrealPalmistryStore::new_exact(state.receipt_storage.clone(), authority.exact_scope().clone());
    let published = store.with_finished_watcher_adoption(authority, |adopted, canonical| {
        // Of the evidence only the question, its answer and the bytes in between are new.
        let same_evidence = ["original_readiness", "transport_public_key_hex", "expected_verifier_hex", "observed_os"]
            .iter().all(|part| adopted.signed_native_evidence[*part] == fresh[*part]);
        if adopted.verifier != verifier || adopted.parent_creation_time_100ns != parent_birth || !same_evidence {
            return Err(watcher_not_adopted());
        }
        recheck()?;
        require_adoption_of_an_earlier_activation(state, authority.operation_id())?;
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        let (receipt, secret) = match active.get(&request.session_id) {
            Some(LaunchSlot::Active { request: earlier, receipt, signing_secret, .. })
                if same_launch_identity(earlier, request) => (receipt.clone(), signing_secret.clone()),
            Some(_) => return Err(PalmistryLaunchError::receipt_permission_denied()),
            None => {
                let receipt = PalmistryLaunchReceipt {
                    session_id: request.session_id, process_uuid: adopt.process_uuid, os_pid: adopt.watcher_pid,
                    sandbox_adapter_id: PALMISTRY_WATCHER_ADAPTER_ID, ledger_start_durable: true,
                    os_creation_time_100ns: adopt.os_creation_time_100ns,
                };
                let secret = SessionSigningSecret::generate();
                active.insert(request.session_id, LaunchSlot::Active {
                    request: request.clone(), receipt: receipt.clone(), signing_secret: secret.clone(),
                    watcher_verifying_key: evidence.expected_verifier,
                    diagnostic_envelopes: std::collections::VecDeque::new(),
                    lifecycle_ownership: WatcherLifecycleOwnership::Adopted,
                });
                (receipt, secret)
            }
        };
        drop(active);
        Ok((launch_response(receipt, &secret, request)?.0, adoption_receipt_json(canonical)))
    }).await;
    let (sealed, canonical) = match published {
        Err(SurrealPalmistryError::CorruptAuthority | SurrealPalmistryError::InvalidInput) =>
            return Err(watcher_not_adopted()),
        published => published.map_err(adoption_inspection_error)??,
    };
    Ok((StatusCode::OK, Json(json!({
        "adoption_operation_id": authority.operation_id(), "process_uuid": adopt.process_uuid,
        "adoption_status": "REATTACHED", "receipt": sealed, "canonical_receipt": canonical,
    }))).into_response())
}

fn watcher_conflict(code: &'static str, detail: &str) -> PalmistryLaunchError {
    PalmistryLaunchError { status: StatusCode::CONFLICT, code, detail: detail.to_owned() }
}
fn registration_response(
    status: StatusCode, operation_id: Uuid, request: &PalmistryLaunchRequest, registration_status: &str,
) -> Response {
    (status, Json(json!({
        "adoption_operation_id": operation_id,
        "process_uuid": request.adopt_existing.as_ref().map(|adopt| adopt.process_uuid),
        "registration_status": registration_status,
    }))).into_response()
}

/// The rights of this caller to register this watcher in the Workspace of the request. Holds the authority publication
/// lock as long as it lives.
async fn capture_registration_authority(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication,
    operation_id: Uuid, adopt: &AdoptExistingWatcher,
) -> Result<Arc<PalmistryWatcherAdoptionAuthority>, PalmistryLaunchError> {
    let registry = state.receipt_capability_registry.as_ref()
        .ok_or_else(PalmistryLaunchError::receipt_permission_denied)?;
    let authority = state.receipt_storage.capture_palmistry_watcher_registration_authority(
        operation_id, registry, authentication.input(), adopt.process_uuid, adopt.original_scope.workspace_id.as_str(),
    ).await.map_err(adoption_authority_error)?;
    if authority.exact_scope() != &adopt.original_scope {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    Ok(authority)
}

/// The watcher and its key as the request names them, in the form in which the store keeps them.
fn requested_verifier(
    request: &PalmistryLaunchRequest,
) -> Result<(SurrealPalmistryVerifier, i64), PalmistryLaunchError> {
    let adopt = validate_adopt_existing_shape(request)?;
    let birth = |value: u64| i64::try_from(value)
        .map_err(|_| PalmistryLaunchError::bad_request("process creation time is out of range"));
    let key = decode_hex_array::<32>(&adopt.expected_public_verifier)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid public key of the watcher"))?;
    Ok((SurrealPalmistryVerifier {
        session_id: request.session_id, launch_nonce: request.launch_nonce,
        parent_pid: i64::from(request.parent_pid), watcher_pid: i64::from(adopt.watcher_pid),
        watcher_creation_time_100ns: birth(adopt.os_creation_time_100ns)?, process_uuid: adopt.process_uuid,
        executable_sha256: adopt.watcher_executable_sha256.clone(), verifying_key_hex: hex::encode(key),
    }, birth(adopt.parent_os_creation_time_100ns)?))
}

/// What is known about the registration. `None`: nobody has registered the watcher, and this backend does not know the
/// operation, so a BEGIN may start it.
async fn registration_answer(
    state: &PalmistryLaunchState, request: &PalmistryLaunchRequest,
    authority: &Arc<PalmistryWatcherAdoptionAuthority>, owner: Option<&OwnedWatcherAdoption>,
) -> Result<Option<Response>, PalmistryLaunchError> {
    use crate::storage::surreal::{PalmistryWatcherAdoptionResult, WatcherRegistration};
    let operation_id = authority.operation_id();
    // Before the look at the store: an operation that has ended here can store nothing after it.
    let work_ended = owner.is_none_or(|owner| {
        owner.outcome.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            || !matches!(&*owner.preparation.lock().unwrap_or_else(|e| e.into_inner()),
                AdoptionPreparation::Running | AdoptionPreparation::Verified { .. })
    });
    let admission = state.receipt_storage.watcher_admission_end(operation_id);
    let (verifier, parent_birth) = requested_verifier(request)?;
    let store = SurrealPalmistryStore::new_exact(state.receipt_storage.clone(), authority.exact_scope().clone());
    match store.stored_watcher_registration(authority, &verifier, parent_birth).await
        .map_err(adoption_inspection_error)?
    {
        WatcherRegistration::Own(_) => {
            let applied_here = owner.is_some_and(|owner| matches!(
                owner.outcome.lock().unwrap_or_else(|e| e.into_inner()).as_deref(),
                Some(PalmistryWatcherAdoptionResult::Applied(_)),
            ));
            let status = if applied_here { "REGISTERED" } else { "ALREADY_REGISTERED" };
            Ok(Some(registration_response(StatusCode::OK, operation_id, request, status)))
        }
        WatcherRegistration::Another => Err(watcher_conflict(
            "HSK-409-WATCHER-ALREADY-REGISTERED",
            "this watcher is already registered; restart Handshake to get a new one",
        )),
        WatcherRegistration::Nobody => match admission {
            None if owner.is_none() => Ok(None),
            None | Some(Some(false)) if work_ended => Err(watcher_conflict(
                "HSK-409-WATCHER-REGISTRATION-ENDED",
                "this registration has ended and stored nothing; a new attempt needs a new operation id",
            )),
            _ => Ok(Some(registration_response(StatusCode::ACCEPTED, operation_id, request, "UNCERTAIN"))),
        },
    }
}

/// Registers the running watcher of the app, or reads the state of such an operation. It starts and stops no process.
async fn own_watcher_registration(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication, request: PalmistryLaunchRequest,
) -> Result<Response, PalmistryLaunchError> {
    let adopt = validate_adopt_existing_shape(&request)?;
    let operation_id = request.adoption_operation_id.filter(|id| !id.is_nil())
        .ok_or_else(|| PalmistryLaunchError::bad_request("REGISTER_WATCHER requires a nonnil adoption_operation_id"))?;
    let intent = request.adoption_intent
        .filter(|intent| *intent != AdoptionIntent::Reattach)
        .ok_or_else(|| PalmistryLaunchError::bad_request("REGISTER_WATCHER requires adoption_intent BEGIN or READ"))?;
    let begin_lock = (intent == AdoptionIntent::Begin).then(|| watcher_begin_lock(state, operation_id));
    let _begin_guard = match begin_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let owner = state.adoption_operations.lock().unwrap_or_else(|e| e.into_inner()).get(&operation_id).cloned();
    if owner.as_ref().is_some_and(|owner| {
        !same_launch_identity(&owner.request, &request) || owner.caller != authentication.caller
    }) {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    // The rights of this request. They end with it, or with the work that it begins.
    let authority = capture_registration_authority(state, authentication, operation_id, adopt).await?;
    if let Some(answer) = registration_answer(state, &request, &authority, owner.as_deref()).await? {
        return Ok(answer);
    }
    let answer = registration_response(StatusCode::ACCEPTED, operation_id, &request, "UNCERTAIN");
    if intent == AdoptionIntent::Read {
        return Ok(answer);
    }
    let owner = begin_watcher_registration(state, authentication, request, authority).await?;
    let worker_owner = Arc::clone(&owner);
    let worker_state = state.clone();
    spawn_adoption_worker(&owner, async move {
        run_owned_watcher_admission(&worker_state, &worker_owner).await
    });
    Ok(answer)
}

/// Builds the START of the watcher and keeps the operation. Nothing is stored yet.
async fn begin_watcher_registration(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication, request: PalmistryLaunchRequest,
    authority: Arc<PalmistryWatcherAdoptionAuthority>,
) -> Result<Arc<OwnedWatcherAdoption>, PalmistryLaunchError> {
    let start = registration_start(state, authentication, &request, &authority).await?;
    let budget = state.receipt_storage.watcher_admission_operation_budget().map_err(adoption_budget_error)?;
    let operation_id = authority.operation_id();
    let owner = Arc::new(OwnedWatcherAdoption {
        original_start: Some(start),
        ..OwnedWatcherAdoption::begin(request, authentication.caller.clone(), authority, budget)
    });
    state.adoption_operations.lock().unwrap_or_else(|e| e.into_inner()).insert(operation_id, Arc::clone(&owner));
    Ok(owner)
}

/// The START of a watcher that the app started before anybody was signed in. The run of the backend comes from the
/// program and the work profile from the store, neither from the request. The five scope values are those of the login
/// that registers; the row of the later adoption has the same ones in its columns.
async fn registration_start(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication, request: &PalmistryLaunchRequest,
    authority: &PalmistryWatcherAdoptionAuthority,
) -> Result<ProcessStart, PalmistryLaunchError> {
    use crate::storage::surreal::WorkProfileAt;
    let adopt = validate_adopt_existing_shape(request)?;
    let started_at = time_of_process_creation(adopt.os_creation_time_100ns)
        .ok_or_else(|| PalmistryLaunchError::bad_request("process creation time is out of range"))?;
    let runtime_owner = state.ledger.runtime_owner().cloned()
        .ok_or_else(|| PalmistryLaunchError::unavailable("the process ledger names no run of this backend"))?;
    let scope = authority.exact_scope();
    let (profile_id, source) = match work_profile_at(
        state, authentication, scope.workspace_id.as_str(), started_at,
    ).await? {
        WorkProfileAt::Selected {
            profile_id, registry_revision, selection_revision, registry_receipt_id, selection_receipt_id,
        } => (profile_id, json!({
            "kind": "workspace_selection_at_start",
            "registry_revision": registry_revision, "selection_revision": selection_revision,
            "registry_receipt_id": registry_receipt_id, "selection_receipt_id": selection_receipt_id,
        })),
        WorkProfileAt::None => return Err(watcher_conflict(
            "HSK-409-WATCHER-WORK-PROFILE-NONE",
            "no work profile was chosen in this workspace when Handshake started",
        )),
        WorkProfileAt::Invalid => return Err(watcher_conflict(
            "HSK-409-WATCHER-WORK-PROFILE-INVALID",
            "the work profile that was chosen when Handshake started does not fit its profile list",
        )),
    };
    let mut start = watcher_start(
        request, adopt.process_uuid, adopt.watcher_pid, &adopt.watcher_executable_sha256, adopt.os_creation_time_100ns,
        "not observed; the app started this watcher",
    ).with_work_profile_id(profile_id).with_runtime_owner(runtime_owner);
    start.started_at = started_at;
    for (name, value) in [
        ("owner_account_id", json!(scope.owner_account_id.to_string())),
        ("actor_principal_id", json!(scope.actor_principal_id.to_string())),
        ("authenticated_session_id", json!(scope.authenticated_session_id.to_string())),
        ("access_space_id", json!(scope.access_space_id.to_string())),
        ("workspace_id", json!(scope.workspace_id.as_str())),
        ("work_profile_source", source),
    ] {
        start.metadata_jsonb[name] = value;
    }
    Ok(start)
}

/// Windows counts the creation of a process in steps of 100 ns since 1601.
fn time_of_process_creation(created_100ns: u64) -> Option<chrono::DateTime<chrono::Utc>> {
    const UNIX_EPOCH_100NS: i64 = 116_444_736_000_000_000;
    let ticks = i64::try_from(created_100ns).ok()?.checked_sub(UNIX_EPOCH_100NS)?;
    let nanos = u32::try_from(ticks.rem_euclid(10_000_000) * 100).ok()?;
    chrono::DateTime::from_timestamp(ticks.div_euclid(10_000_000), nanos)
}

/// The work profile of the Workspace at `at`, read under the login of the caller.
async fn work_profile_at(
    state: &PalmistryLaunchState, authentication: &AdoptionCallerAuthentication, workspace_id: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<crate::storage::surreal::WorkProfileAt, PalmistryLaunchError> {
    use crate::storage::surreal::resource_authority::{
        AuthorizationRequest, RecordUserScope, ResourceAction, ResourceKind,
    };
    let registry = state.receipt_capability_registry.as_ref()
        .ok_or_else(PalmistryLaunchError::receipt_permission_denied)?;
    let (token, channel) = (&authentication.token, &authentication.caller.channel);
    let decision = state.receipt_storage.authorize_profiled_resource(registry, AuthorizationRequest {
        session_token: token.clone(), channel_binding_hash: Some(channel.clone()),
        capability_id: "fs.read".to_owned(), resource_kind: ResourceKind::Workspace,
        external_resource_id: workspace_id.to_owned(), action: ResourceAction::Read,
    }).await.map_err(adoption_authority_error)?;
    let scope = RecordUserScope {
        grant_id: Some(decision.grant_id), workspace_id: Some(workspace_id.to_owned()),
        session_token: token.clone(), channel_binding_hash: Some(channel.clone()),
        resource_id: decision.resource_id, session_id: decision.session_id,
        capability_id: "fs.read".to_owned(), action: ResourceAction::Read,
    };
    state.receipt_storage.with_record_user_scope(
        scope, state.receipt_storage.work_profile_selected_at(workspace_id, at),
    ).await.map_err(|error| {
        tracing::warn!(%error, "the work profile for a crash watcher cannot be read");
        PalmistryLaunchError::unavailable("the work profile cannot be read now; try again")
    })
}

impl OwnedWatcherAdoption {
    /// The deadline of the operation counts from here.
    fn begin(
        request: PalmistryLaunchRequest, caller: AdoptionCaller,
        authority: Arc<PalmistryWatcherAdoptionAuthority>, budget: WatcherAdmissionBudget,
    ) -> Self {
        Self {
            request, caller, original_start: None,
            resource_id: authority.record_user_scope().resource_id,
            workspace_parent: authority.workspace_parent().id.clone(),
            holders: Mutex::new(AdoptionLockHolders { authority: Some(authority), ..Default::default() }),
            preparation: Mutex::new(AdoptionPreparation::Running),
            observed: Mutex::new(None), task: Mutex::new(None),
            original_monotonic: Instant::now(), original_utc: chrono::Utc::now(),
            budget: Mutex::new(Some(budget)), deadline: Mutex::new(None),
            issuance: Mutex::new(NativeWitnessIssuance::Unissued),
            verified_evidence: Mutex::new(None),
            outcome: Mutex::new(None), publication: Mutex::new(None), readback: Mutex::new(None),
        }
    }
}

/// Runs the work of one operation. The guard exists before the task does, so every end of it, a panic, a cancellation
/// and a task that never ran included, gives the authority publication lock back.
fn spawn_adoption_worker(
    owner: &Arc<OwnedWatcherAdoption>,
    work: impl std::future::Future<Output = Result<(), PalmistryLaunchError>> + Send + 'static,
) {
    let guard = AdoptionPreparationGuard { owner: Arc::clone(owner) };
    let task = tokio::spawn(async move {
        let guard = guard;
        let result = work.await;
        if result.is_err() {
            let owner = &guard.owner;
            let issued = matches!(
                &*owner.issuance.lock().unwrap_or_else(|e| e.into_inner()),
                NativeWitnessIssuance::Issued,
            );
            let prepared = owner.holders.lock().unwrap_or_else(|e| e.into_inner()).prepared.is_some();
            let mut preparation = owner.preparation.lock().unwrap_or_else(|e| e.into_inner());
            if issued || prepared || matches!(&*preparation, AdoptionPreparation::Unknown) {
                *preparation = AdoptionPreparation::Unknown;
            } else {
                *preparation = AdoptionPreparation::Failed("native admission unavailable".to_owned());
            }
        }
    });
    *owner.task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
}

/// One deadline, taken once, for the whole work: no read of the store outlives it. It does not cut the wait for the
/// answer to a commit that is already sent.
async fn run_owned_watcher_admission(
    state: &PalmistryLaunchState, owner: &Arc<OwnedWatcherAdoption>,
) -> Result<(), PalmistryLaunchError> {
    let limit = owner.budget.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|budget| budget.limit);
    let deadline = limit.and_then(|limit| owner.original_monotonic.checked_add(limit))
        .ok_or_else(|| PalmistryLaunchError::unavailable("invalid original admission budget"))?;
    SurrealStorage::with_operation_deadline(deadline, admit_owned_watcher(state, owner)).await
}

async fn admit_owned_watcher(
    state: &PalmistryLaunchState, owner: &Arc<OwnedWatcherAdoption>,
) -> Result<(), PalmistryLaunchError> {
    let operation_id = owner.request.adoption_operation_id.expect("validated BEGIN operation");
    let authority = owner.holders.lock().unwrap_or_else(|e| e.into_inner()).authority.clone()
        .ok_or_else(|| PalmistryLaunchError::unavailable("original admission authority unavailable"))?;
    let inspection = state.receipt_storage.inspect_watcher_admission(
        &authority, operation_id, authority.purpose(),
    ).await.map_err(|_| PalmistryLaunchError::unavailable("canonical admission inspection unavailable"))?;
    match inspection {
        WatcherAdmissionInspection::NoPriorRelevantAdmission => {}
        WatcherAdmissionInspection::BlockedByAnother { until } => {
            *owner.preparation.lock().unwrap_or_else(|e| e.into_inner()) = AdoptionPreparation::Blocked { until };
            return Ok(());
        }
        existing @ WatcherAdmissionInspection::ExistingReadOnly(_) => {
            *owner.readback.lock().unwrap_or_else(|e| e.into_inner()) = Some(existing);
            *owner.preparation.lock().unwrap_or_else(|e| e.into_inner()) = AdoptionPreparation::Unknown;
            return Ok(());
        }
    }
    let budget = owner.budget.lock().unwrap_or_else(|e| e.into_inner()).take()
        .ok_or_else(|| PalmistryLaunchError::unavailable("original admission budget already consumed"))?;
    let limit = budget.limit.min(Duration::from_secs(300));
    if limit.is_zero() || owner.original_monotonic.checked_add(limit).is_none() {
        return Err(PalmistryLaunchError::unavailable("invalid original admission budget"));
    }
    let requested_expires_at = owner.original_utc.checked_add_signed(
        chrono::Duration::from_std(limit)
            .map_err(|_| PalmistryLaunchError::unavailable("admission deadline overflow"))?,
    ).ok_or_else(|| PalmistryLaunchError::unavailable("admission deadline overflow"))?
        .min(budget.credential_not_after);
    let authorization = state.receipt_storage.seal_palmistry_watcher_admission_authorization(
        &authority, requested_expires_at,
    ).await.map_err(|_| PalmistryLaunchError::unavailable("admission authorization unavailable"))?;
    let deadline = WatcherAdmissionDeadline::capture_for_original_owner(
        &authorization, owner.original_monotonic, owner.original_utc, budget,
    ).map_err(|_| PalmistryLaunchError::unavailable("original admission deadline unavailable"))?;
    let binding = Arc::new(NativeWatcherOwnerBinding {
        operation_id, request: owner.request.clone(), authority: Arc::clone(&authority),
        authorization: Arc::clone(&authorization), monotonic: deadline.monotonic(),
        expires_at: *deadline.expires_at(),
    });
    owner.holders.lock().unwrap_or_else(|e| e.into_inner()).binding = Some(Arc::clone(&binding));
    *owner.deadline.lock().unwrap_or_else(|e| e.into_inner()) = Some(deadline);
    let observed = Arc::new(observe_current_watcher_os_identity(&owner.request)?);
    *owner.observed.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&observed));
    let lease = NativeRuntimeLeaseObservation::from_request(&owner.request)?;
    let recheck: Arc<dyn Fn() -> Result<(), String> + Send + Sync + 'static> = {
        let observed = Arc::clone(&observed);
        let binding = Arc::clone(&binding);
        Arc::new(move || {
            if Instant::now() >= binding.monotonic || chrono::Utc::now() >= binding.expires_at {
                return Err("original admission deadline elapsed".to_owned());
            }
            observed.recheck_after_challenge().map_err(|e| e.to_string())?;
            lease.recheck(&observed).map_err(|e| e.to_string())
        })
    };
    owner.holders.lock().unwrap_or_else(|e| e.into_inner()).recheck = Some(Arc::clone(&recheck));
    recheck().map_err(PalmistryLaunchError::unavailable)?;
    let evidence = Arc::new(challenge_current_owned_watcher(&owner.request, binding.monotonic).await?);
    *owner.verified_evidence.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&evidence));
    recheck().map_err(PalmistryLaunchError::unavailable)?;
    *owner.preparation.lock().unwrap_or_else(|e| e.into_inner()) = AdoptionPreparation::Verified {
        _observed: Arc::clone(&observed), _evidence: Arc::clone(&evidence),
    };
    authorization.revalidate(&state.receipt_storage).await
        .map_err(|_| PalmistryLaunchError::unavailable("admission authorization unavailable"))?;
    let adopt = validate_adopt_existing_shape(&owner.request)?;
    let verifier = SurrealPalmistryVerifier {
        session_id: owner.request.session_id, launch_nonce: owner.request.launch_nonce,
        parent_pid: i64::from(owner.request.parent_pid), watcher_pid: i64::from(observed.watcher_pid),
        watcher_creation_time_100ns: i64::try_from(observed.creation_time_100ns)
            .map_err(|_| PalmistryLaunchError::unavailable("watcher generation range"))?,
        process_uuid: observed.process_uuid,
        executable_sha256: adopt.watcher_executable_sha256.clone(),
        verifying_key_hex: hex::encode(evidence.expected_verifier),
    };
    let input = watcher_admission_input(
        state, owner, &authority, verifier,
        i64::try_from(observed.parent_creation_time_100ns)
            .map_err(|_| PalmistryLaunchError::unavailable("parent generation range"))?,
        evidence.canonical_evidence(&owner.request)?,
    ).await?;
    let deadline = owner.deadline.lock().unwrap_or_else(|e| e.into_inner()).take()
        .ok_or_else(|| PalmistryLaunchError::unavailable("original admission deadline already consumed"))?;
    let witness = issue_native_watcher_adoption_witness(owner, &authorization, &deadline)
        .map_err(|_| PalmistryLaunchError::unavailable("native admission witness unavailable"))?;
    witness.validate_admission_binding(&authority, &input, deadline.monotonic())
        .map_err(|_| PalmistryLaunchError::unavailable("native admission binding unavailable"))?;
    let prepared = prepare_watcher_admission(authorization, input, witness, deadline)
        .map_err(|_| PalmistryLaunchError::unavailable("native admission preparation unavailable"))?;
    owner.holders.lock().unwrap_or_else(|e| e.into_inner()).prepared = Some(Arc::clone(&prepared));
    publish_owned_watcher_admission(state, owner, prepared, observed, recheck, evidence).await
}
/// What the admission stores about the watcher: the new START of a registration, or the stored one for an adoption.
async fn watcher_admission_input(
    state: &PalmistryLaunchState, owner: &OwnedWatcherAdoption, authority: &Arc<PalmistryWatcherAdoptionAuthority>,
    verifier: SurrealPalmistryVerifier, parent_creation_time_100ns: i64, signed_native_evidence: serde_json::Value,
) -> Result<PalmistryWatcherAdoptionInput, PalmistryLaunchError> {
    if let Some(start) = &owner.original_start {
        return Ok(PalmistryWatcherAdoptionInput {
            verifier, original_start: start.clone(), parent_creation_time_100ns,
            custodian_registration_id: format!("palmistry-watcher-{}", authority.operation_id()),
            signed_native_evidence,
        });
    }
    // The store of this login: `state.palmistry_store` belongs to the program and refuses the rights of a login.
    SurrealPalmistryStore::new_exact(state.receipt_storage.clone(), authority.exact_scope().clone())
        .resolve_canonical_watcher_adoption_input(
            authority, None, verifier, parent_creation_time_100ns, signed_native_evidence,
        ).await.map_err(|_| PalmistryLaunchError::unavailable("canonical original watcher provenance unavailable"))?
        .ok_or_else(|| PalmistryLaunchError::unavailable("canonical original watcher provenance unavailable"))
}
/// Runs the transaction of the prepared admission and keeps its result. Only an adoption makes the watcher the active
/// one of its session, with a secret for the app.
async fn publish_owned_watcher_admission(
    state: &PalmistryLaunchState,
    owner: &Arc<OwnedWatcherAdoption>,
    prepared: Arc<PalmistryWatcherPreparedAdmission>,
    observed: Arc<CurrentWatcherOsObservation>,
    recheck: Arc<dyn Fn() -> Result<(), String> + Send + Sync + 'static>,
    evidence: Arc<VerifiedWatcherChallenge>,
) -> Result<(), PalmistryLaunchError> {
    let publish_owner = Arc::clone(owner);
    let active = Arc::clone(&state.active);
    let authority = Arc::clone(prepared.authorization().authority());
    let store = SurrealPalmistryStore::new_exact(state.receipt_storage.clone(), authority.exact_scope().clone());
    if authority.purpose() == WatcherAdmissionPurpose::Register {
        return settle_owned_watcher_admission(owner, store.register_watcher(&authority, prepared, recheck).await);
    }
    let result = store.adopt_existing_watcher(
        &authority, prepared, Arc::clone(&recheck), move |verifier| {
            recheck()?;
            if verifier.process_uuid != observed.process_uuid
                || verifier.session_id != publish_owner.request.session_id
                || verifier.launch_nonce != publish_owner.request.launch_nonce
                || verifier.parent_pid != i64::from(publish_owner.request.parent_pid)
                || verifier.watcher_pid != i64::from(observed.watcher_pid)
                || u64::try_from(verifier.watcher_creation_time_100ns).ok() != Some(observed.creation_time_100ns)
            {
                return Err("native publication identity mismatch".to_owned());
            }
            let watcher_key = decode_hex_array::<32>(&verifier.verifying_key_hex)
                .map_err(|_| "native publication verifier unavailable".to_owned())?;
            if watcher_key != evidence.expected_verifier {
                return Err("native publication verifier mismatch".to_owned());
            }
            let mut active = active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(LaunchSlot::Active { request, .. }) = active.get(&publish_owner.request.session_id) {
                if !same_launch_identity(request, &publish_owner.request) {
                    return Err("diagnostics session already active for another identity".to_owned());
                }
            }
            let receipt = PalmistryLaunchReceipt {
                session_id: verifier.session_id, process_uuid: verifier.process_uuid,
                os_pid: observed.watcher_pid, sandbox_adapter_id: PALMISTRY_WATCHER_ADAPTER_ID,
                ledger_start_durable: true, os_creation_time_100ns: observed.creation_time_100ns,
            };
            let signing_secret = SessionSigningSecret::generate();
            active.insert(verifier.session_id, LaunchSlot::Active {
                request: publish_owner.request.clone(), receipt: receipt.clone(),
                signing_secret: signing_secret.clone(), watcher_verifying_key: watcher_key,
                diagnostic_envelopes: std::collections::VecDeque::new(),
                lifecycle_ownership: WatcherLifecycleOwnership::Adopted,
            });
            *publish_owner.publication.lock().unwrap_or_else(|e| e.into_inner()) = Some((receipt, signing_secret));
            Ok(())
        },
    ).await;
    settle_owned_watcher_admission(owner, result)
}
fn settle_owned_watcher_admission(
    owner: &OwnedWatcherAdoption,
    result: Result<
        crate::storage::surreal::PalmistryWatcherAdoptionResult, crate::storage::surreal::SurrealPalmistryError,
    >,
) -> Result<(), PalmistryLaunchError> {
    let result = match result {
        // Another operation came in after the look. This one has no entry, no permit and no transaction.
        Err(crate::storage::surreal::SurrealPalmistryError::AnotherWatcherAdmission) => {
            *owner.preparation.lock().unwrap_or_else(|e| e.into_inner()) = AdoptionPreparation::Blocked { until: None };
            return Ok(());
        }
        result => result.map_err(|_| PalmistryLaunchError::unavailable("native admission outcome unavailable"))?,
    };
    if matches!(&result, crate::storage::surreal::PalmistryWatcherAdoptionResult::Uncertain { .. }) {
        *owner.preparation.lock().unwrap_or_else(|e| e.into_inner()) = AdoptionPreparation::Unknown;
    }
    *owner.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(result));
    Ok(())
}

/// The mounted route. It connects the watcher that the app has started and never starts one itself: a request without
/// `mode`, or with LEGACY, ends here, before anything is looked at or done.
async fn connect_own_watcher(
    State(state): State<PalmistryLaunchState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<PalmistryLaunchRequest>,
) -> Result<Response, PalmistryLaunchError> {
    if request.mode == PalmistryLaunchMode::Legacy {
        return Err(PalmistryLaunchError::bad_request(
            "this route starts no crash watcher; it needs mode REGISTER_WATCHER or ADOPT_EXISTING",
        ));
    }
    launch(State(state), ConnectInfo(peer_addr), headers, Json(request)).await
}

async fn launch(
    State(state): State<PalmistryLaunchState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<PalmistryLaunchRequest>,
) -> Result<Response, PalmistryLaunchError> {
    validate_request(&request)?;
    authenticate_native_launch(peer_addr, &request)?;
    if request.mode == PalmistryLaunchMode::AdoptExisting {
        return prepare_owned_watcher_adoption(&state, &headers, request).await;
    }
    if request.mode == PalmistryLaunchMode::RegisterWatcher {
        let authentication = adoption_credentials(&state, &headers).await?;
        return own_watcher_registration(&state, &authentication, request).await;
    }
    if request.adoption_operation_id.is_some() || request.adoption_intent.is_some() {
        return Err(PalmistryLaunchError::bad_request(
            "legacy launch does not accept adoption operation fields",
        ));
    }
    {
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = active.get(&request.session_id) {
            return match existing {
                LaunchSlot::Active {
                    request: existing_request,
                    receipt,
                    signing_secret,
                    ..
                } if same_launch_identity(existing_request, &request) => {
                    launch_response(receipt.clone(), signing_secret, &request)
                        .map(IntoResponse::into_response)
                }
                LaunchSlot::Launching(existing_request)
                    if same_launch_identity(existing_request, &request) =>
                {
                    Err(PalmistryLaunchError::unavailable(
                        "identical Palmistry launch is still starting",
                    ))
                }
                _ => Err(PalmistryLaunchError::bad_request(
                    "session_id is already bound to a different Palmistry launch identity",
                )),
            };
        }
        active.insert(request.session_id, LaunchSlot::Launching(request.clone()));
    }
    // The owned task is deliberately detached from the request future. If the
    // client disconnects or Axum drops this handler, the launch transaction
    // still reaches one terminal state: Active, or exact Launching-slot removal.
    let transaction_state = state.clone();
    let transaction_request = request.clone();
    let launch_result = tokio::spawn(async move {
        let _launching_slot_guard = LaunchingSlotGuard::new(
            Arc::clone(&transaction_state.active),
            transaction_request.clone(),
        );
        let result = match reattach_durable_launch(&transaction_state, &transaction_request).await {
            Ok(Some(reattached)) => Ok(reattached),
            Ok(None) => launch_validated(&transaction_state, &transaction_request).await,
            Err(error) => Err(error),
        };
        result
    })
    .await
    .map_err(|error| {
        PalmistryLaunchError::unavailable(format!(
            "Palmistry launch transaction task failed: {error}"
        ))
    })?;
    let (receipt, signing_secret) = launch_result?;
    launch_response(receipt, &signing_secret, &request).map(IntoResponse::into_response)
}

fn same_launch_identity(left: &PalmistryLaunchRequest, right: &PalmistryLaunchRequest) -> bool {
    left.mode == right.mode
        && left.adopt_existing == right.adopt_existing
        && left.adoption_operation_id == right.adoption_operation_id
        && (left.mode == PalmistryLaunchMode::Legacy
            || left.transport_public_key == right.transport_public_key)
        && left.session_id == right.session_id
        && left.launch_nonce == right.launch_nonce
        && left.parent_pid == right.parent_pid
        && left.ring == right.ring
        && left.survivor_dir == right.survivor_dir
        && left.panic_signal == right.panic_signal
        && left.panic_ack == right.panic_ack
        && left.shutdown_signal == right.shutdown_signal
        && left.ready_signal == right.ready_signal
}

fn remove_matching_launching_slot(
    active: &Arc<Mutex<HashMap<Uuid, LaunchSlot>>>,
    request: &PalmistryLaunchRequest,
) -> bool {
    let mut active = active.lock().unwrap_or_else(|error| error.into_inner());
    let matches = matches!(
        active.get(&request.session_id),
        Some(LaunchSlot::Launching(existing)) if same_launch_identity(existing, request)
    );
    if matches {
        active.remove(&request.session_id);
    }
    matches
}

fn launch_response(
    receipt: PalmistryLaunchReceipt,
    signing_secret: &SessionSigningSecret,
    request: &PalmistryLaunchRequest,
) -> Result<Json<PalmistryLaunchResponse>, PalmistryLaunchError> {
    Ok(Json(PalmistryLaunchResponse {
        receipt,
        argus_signing_secret_envelope: signing_secret.seal_for_transport(request)?,
    }))
}

async fn reattach_durable_launch(
    state: &PalmistryLaunchState,
    request: &PalmistryLaunchRequest,
) -> Result<Option<(PalmistryLaunchReceipt, SessionSigningSecret)>, PalmistryLaunchError> {
    let verifiers: Vec<DurableWatcherVerifier> = state
        .palmistry_store
        .active_for_session(request.session_id)
        .await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?
        .into_iter()
        .map(Into::into)
        .collect();
    if verifiers.is_empty() {
        return Ok(None);
    }
    let [verifier] = verifiers.as_slice() else {
        return Err(PalmistryLaunchError::unavailable(
            "durable Palmistry launch identity is ambiguous",
        ));
    };
    if verifier.launch_nonce != request.launch_nonce
        || verifier.parent_pid != i64::from(request.parent_pid)
    {
        return Err(PalmistryLaunchError::bad_request(
            "active durable Palmistry launch belongs to a different native identity",
        ));
    }
    if state.unready_watchers().contains(&verifier.process_uuid) {
        return Err(PalmistryLaunchError::unavailable(
            "the Palmistry watcher of this launch never became ready and its launch is not closed",
        ));
    }
    verify_durable_watcher_identity(state, verifier).await?;
    let watcher_pid = u32::try_from(verifier.watcher_pid)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid durable watcher pid"))?;
    let actual_creation =
        crate::sandbox::handshake_native::process_creation_time_100ns(watcher_pid)
            .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    if actual_creation
        != u64::try_from(verifier.watcher_creation_time_100ns)
            .map_err(|_| PalmistryLaunchError::bad_request("invalid durable creation identity"))?
    {
        return Err(PalmistryLaunchError::unavailable(
            "durable Palmistry pid was reused; relaunch requires reconciled STOP",
        ));
    }
    let receipt = PalmistryLaunchReceipt {
        session_id: request.session_id,
        process_uuid: verifier.process_uuid,
        os_pid: watcher_pid,
        sandbox_adapter_id: PALMISTRY_WATCHER_ADAPTER_ID,
        ledger_start_durable: true,
        os_creation_time_100ns: actual_creation,
    };
    let signing_secret = SessionSigningSecret::generate();
    state
        .active
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            request.session_id,
            LaunchSlot::Active {
                request: request.clone(),
                receipt: receipt.clone(),
                signing_secret: signing_secret.clone(),
                watcher_verifying_key: verifier.verifying_key()?,
                diagnostic_envelopes: std::collections::VecDeque::new(),
                lifecycle_ownership: WatcherLifecycleOwnership::DetachedReattached,
            },
        );
    Ok(Some((receipt, signing_secret)))
}

/// The START of a crash watcher, for one that this backend starts and for one that the app has started.
fn watcher_start(
    request: &PalmistryLaunchRequest, process_uuid: Uuid, os_pid: u32, executable_sha256: &str,
    os_creation_time_100ns: u64, stdio: &str,
) -> ProcessStart {
    ProcessStart::new(
        ProcessEngineKind::HelperSubprocess,
        "handshake-native",
        Some(OWNER_WP.to_owned()),
    )
    .with_process_uuid(process_uuid)
    .with_os_pid(os_pid)
    .with_parent_session_id(request.session_id.to_string())
    .with_sandbox_adapter_id(PALMISTRY_WATCHER_ADAPTER_ID)
    .with_sandbox_internal_id(process_uuid.to_string())
    .with_mt_id("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1-MT-011")
    .with_sandbox_capabilities_snapshot(json!({
        "network": "not_os_enforced; Palmistry has no network code path",
        "stdio": stdio,
        "lifecycle": "observer_survives_monitored_parent",
        "quiet": true,
        "isolation_boundary": false
    }))
    .with_metadata_jsonb(json!({
        "watcher": "palmistry",
        "monitored_parent_pid": request.parent_pid,
        "executable_sha256": executable_sha256,
        "os_creation_time_100ns": os_creation_time_100ns,
        "ring_schema": "hsk.internal_diagnostics.snapshot@1"
    }))
}

async fn launch_validated(
    state: &PalmistryLaunchState,
    request: &PalmistryLaunchRequest,
) -> Result<(PalmistryLaunchReceipt, SessionSigningSecret), PalmistryLaunchError> {
    let reservation = state
        .ledger
        .try_reserve_lifecycles(1)
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?
        .pop()
        .ok_or_else(|| PalmistryLaunchError::unavailable("missing lifecycle reservation"))?;
    let watcher_signing_secret = WatcherSigningSecret::generate()?;
    let watcher_verifying_key = watcher_signing_secret.verifying_key_bytes();
    let spec = PalmistrySpawnSpec {
        session_id: request.session_id,
        launch_nonce: request.launch_nonce,
        parent_pid: request.parent_pid,
        ring: request.ring.clone(),
        survivor_dir: request.survivor_dir.clone(),
        panic_signal: request.panic_signal.clone(),
        panic_ack: request.panic_ack.clone(),
        shutdown_signal: request.shutdown_signal.clone(),
        ready_signal: request.ready_signal.clone(),
        watcher_signing_secret: Arc::clone(&watcher_signing_secret.0),
    };
    let spawned = PalmistryWatcherAdapter::spawn(&spec)
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    let (mut launch_attempt, executable_sha256, os_creation_time_100ns) =
        PalmistryLaunchAttempt::new(spawned);
    let os_pid = launch_attempt.child().id();
    let process_uuid = Uuid::now_v7();
    let start = watcher_start(
        request, process_uuid, os_pid, &executable_sha256, os_creation_time_100ns,
        "stdout/stderr null; stdin is a closed one-shot inherited key pipe",
    );
    let (lifecycle, durable_start) = match reservation.begin_with_durable_ack(start) {
        Ok(value) => value,
        Err(error) => {
            let _ = launch_attempt.terminate_and_wait();
            return Err(PalmistryLaunchError::unavailable(error.to_string()));
        }
    };
    if let Err(error) = durable_start.wait(LEDGER_ACK_TIMEOUT).await {
        lifecycle.leave_open_for_reconciliation();
        let _ = launch_attempt.terminate_and_wait();
        return Err(PalmistryLaunchError::unavailable(error.to_string()));
    }
    let register_verifier = state
        .palmistry_store
        .register(SurrealPalmistryVerifier {
            session_id: request.session_id,
            launch_nonce: request.launch_nonce,
            parent_pid: i64::from(request.parent_pid),
            watcher_pid: i64::from(os_pid),
            watcher_creation_time_100ns: i64::try_from(os_creation_time_100ns).map_err(|_| {
                PalmistryLaunchError::unavailable(
                    "Palmistry creation identity exceeds embedded integer range",
                )
            })?,
            process_uuid,
            executable_sha256: executable_sha256.clone(),
            verifying_key_hex: hex::encode(watcher_verifying_key),
        })
        .await;
    if let Err(error) = register_verifier {
        // The store may have kept the verifier although it answered with an error.
        state.unready_watchers().insert(process_uuid);
        lifecycle.leave_open_for_reconciliation();
        if let Err(end_error) = launch_attempt.terminate_and_wait() {
            tracing::warn!(
                session_id = %request.session_id,
                launch_nonce = %request.launch_nonce,
                %process_uuid,
                watcher_pid = os_pid,
                error = %end_error,
                "the verifier of a Palmistry watcher was not registered and the end of the watcher is not proven"
            );
        }
        return Err(PalmistryLaunchError::unavailable(format!(
            "cannot durably register Palmistry public verifier: {error}"
        )));
    }
    if let Err(error) = wait_for_readiness(
        request,
        os_pid,
        os_creation_time_100ns,
        &watcher_verifying_key,
    )
    .await
    {
        close_unready_launch(
            state,
            &lifecycle,
            request.session_id,
            request.launch_nonce,
            launch_attempt.terminate_and_wait(),
        )
        .await;
        return Err(error);
    }

    let receipt = PalmistryLaunchReceipt {
        session_id: request.session_id,
        process_uuid,
        os_pid,
        sandbox_adapter_id: PALMISTRY_WATCHER_ADAPTER_ID,
        ledger_start_durable: true,
        os_creation_time_100ns,
    };
    let signing_secret = SessionSigningSecret::generate();
    let active = Arc::clone(&state.active);
    let palmistry_store = state.palmistry_store.clone();
    let runtime_handle = tokio::runtime::Handle::current();
    let session_id = request.session_id;
    let launch_nonce = request.launch_nonce;
    let reaper_process_uuid = process_uuid;
    let (reaper_tx, reaper_rx) =
        std::sync::mpsc::sync_channel::<(std::process::Child, ActiveProcessLifecycle)>(1);
    let reaper = std::thread::Builder::new()
        .name(format!("palmistry-reaper-{session_id}"))
        .spawn(move || {
            let Ok((mut child, lifecycle)) = reaper_rx.recv() else {
                return;
            };
            let result = child.wait();
            if finish_lifecycle(&runtime_handle, lifecycle, result) {
                match runtime_handle.block_on(palmistry_store.retire_exact(
                    session_id,
                    launch_nonce,
                    reaper_process_uuid,
                )) {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            %session_id,
                            %launch_nonce,
                            process_uuid = %reaper_process_uuid,
                            "Palmistry watcher STOP is durable but its exact verifier row is missing"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            %session_id,
                            %launch_nonce,
                            process_uuid = %reaper_process_uuid,
                            error = %error,
                            "Palmistry watcher STOP is durable but verifier retirement needs reconciliation"
                        );
                    }
                }
            }
            // Child exit is authoritative for in-memory liveness even when the
            // durable STOP/retirement path failed. Never keep serving a cached
            // Active receipt for an exact watcher the reaper has joined.
            remove_matching_active_slot(
                &active,
                session_id,
                launch_nonce,
                reaper_process_uuid,
            );
        });
    if let Err(error) = reaper {
        let _ = launch_attempt.terminate_and_wait();
        lifecycle.leave_open_for_reconciliation();
        return Err(PalmistryLaunchError::unavailable(error.to_string()));
    }
    state
        .active
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            session_id,
            LaunchSlot::Active {
                request: request.clone(),
                receipt: receipt.clone(),
                signing_secret: signing_secret.clone(),
                watcher_verifying_key,
                diagnostic_envelopes: std::collections::VecDeque::new(),
                lifecycle_ownership: WatcherLifecycleOwnership::AttachedReaper,
            },
        );
    if let Err(error) = reaper_tx.send((launch_attempt.take_child(), lifecycle)) {
        let (child, lifecycle) = error.0;
        let _ = PalmistryLaunchAttempt { child: Some(child) }.terminate_and_wait();
        lifecycle.leave_open_for_reconciliation();
        state
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session_id);
        return Err(PalmistryLaunchError::unavailable(
            "Palmistry reaper stopped before ownership transfer",
        ));
    }
    Ok((receipt, signing_secret))
}

/// Closes the launch of a watcher that did not become ready. Only a proven end gets a STOP;
/// otherwise the row stays open. The restart pass of the reclaim closes it later by process number,
/// creation time and executable hash, without the verifier. The verifier is retired only after a
/// recorded STOP: the store refuses to retire it earlier, because the watcher may still run. Until
/// then the watcher stays marked as unready, so that a repeated launch does not take it up.
async fn close_unready_launch(
    state: &PalmistryLaunchState,
    lifecycle: &ActiveProcessLifecycle,
    session_id: Uuid,
    launch_nonce: Uuid,
    ended: std::io::Result<Option<i32>>,
) {
    let process_uuid = lifecycle.process_uuid();
    state.unready_watchers().insert(process_uuid);
    let Ok(exit_code) = ended else {
        lifecycle.leave_open_for_reconciliation();
        return;
    };
    match lifecycle
        .stop_with_durable_ack(exit_code, "palmistry-readiness-failed", LEDGER_ACK_TIMEOUT)
        .await
    {
        Ok(StopRecordOutcome::Recorded | StopRecordOutcome::AlreadyStopped) => {}
        unrecorded => {
            lifecycle.leave_open_for_reconciliation();
            tracing::warn!(
                %session_id,
                %launch_nonce,
                %process_uuid,
                outcome = ?unrecorded,
                "the STOP of an unready Palmistry watcher is not recorded; its verifier stays"
            );
            return;
        }
    }
    match state.palmistry_store.retire_exact(session_id, launch_nonce, process_uuid).await {
        Ok(true) => {
            state.unready_watchers().remove(&process_uuid);
        }
        outcome => tracing::warn!(
            %session_id,
            %launch_nonce,
            %process_uuid,
            ?outcome,
            "the STOP of an unready Palmistry watcher is recorded but its verifier was not retired"
        ),
    }
}

fn finish_lifecycle(
    runtime_handle: &tokio::runtime::Handle,
    lifecycle: ActiveProcessLifecycle,
    result: std::io::Result<std::process::ExitStatus>,
) -> bool {
    let Ok(status) = result else {
        lifecycle.leave_open_for_reconciliation();
        return false;
    };
    let stop = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime_handle.block_on(lifecycle.stop_with_durable_ack(
            status.code(),
            "palmistry-watcher-exited",
            LEDGER_ACK_TIMEOUT,
        ))
    }));
    match stop {
        Ok(Ok(StopRecordOutcome::Recorded | StopRecordOutcome::AlreadyStopped)) => true,
        Ok(Ok(
            StopRecordOutcome::LeftOpenForReconciliation | StopRecordOutcome::DurabilityUnconfirmed,
        ))
        | Ok(Err(_))
        | Err(_) => {
            lifecycle.leave_open_for_reconciliation();
            false
        }
    }
}

fn remove_matching_active_slot(
    active: &Arc<Mutex<HashMap<Uuid, LaunchSlot>>>,
    session_id: Uuid,
    launch_nonce: Uuid,
    process_uuid: Uuid,
) -> bool {
    let mut active = active.lock().unwrap_or_else(|error| error.into_inner());
    let matches = matches!(
        active.get(&session_id),
        Some(LaunchSlot::Active {
            request,
            receipt,
            ..
        }) if request.launch_nonce == launch_nonce && receipt.process_uuid == process_uuid
    );
    if matches {
        active.remove(&session_id);
    }
    matches
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReadyRecord {
    schema_id: String,
    session_id: Uuid,
    launch_nonce: Uuid,
    parent_pid: u32,
    watcher_pid: u32,
    watcher_creation_time_100ns: u64,
    source_proof: String,
}

async fn wait_for_readiness(
    request: &PalmistryLaunchRequest,
    watcher_pid: u32,
    watcher_creation_time_100ns: u64,
    watcher_verifying_key: &[u8; 32],
) -> Result<(), PalmistryLaunchError> {
    let started = Instant::now();
    while started.elapsed() < READY_TIMEOUT {
        if let Ok(bytes) = fs::read(&request.ready_signal) {
            let ready: ReadyRecord = serde_json::from_slice(&bytes)
                .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
            if ready.schema_id == "hsk.palmistry.ready@1"
                && ready.session_id == request.session_id
                && ready.launch_nonce == request.launch_nonce
                && ready.parent_pid == request.parent_pid
                && ready.watcher_pid == watcher_pid
                && ready.watcher_creation_time_100ns == watcher_creation_time_100ns
                && verify_watcher_source_proof(&ready, &ready.source_proof, watcher_verifying_key)
                    .is_ok()
            {
                let _ = fs::remove_file(&request.ready_signal);
                return Ok(());
            }
            return Err(PalmistryLaunchError::unavailable(
                "Palmistry readiness identity mismatch",
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err(PalmistryLaunchError::unavailable(
        "Palmistry did not become ready within the bounded startup interval",
    ))
}

fn verify_watcher_source_proof<T: Serialize>(
    record: &T,
    source_proof: &str,
    watcher_verifying_key: &[u8; 32],
) -> Result<(), PalmistryLaunchError> {
    if source_proof.len() != 128 || !source_proof.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(PalmistryLaunchError::bad_request(
            "invalid Palmistry watcher source proof",
        ));
    }
    let mut value = serde_json::to_value(record)
        .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    value
        .as_object_mut()
        .ok_or_else(|| PalmistryLaunchError::bad_request("Palmistry record is not an object"))?
        .insert(
            "source_proof".to_owned(),
            serde_json::Value::String(String::new()),
        );
    let bytes = serde_json::to_vec(&value)
        .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    let proof: [u8; 64] = hex::decode(source_proof)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid Palmistry source proof"))?
        .try_into()
        .map_err(|_| PalmistryLaunchError::bad_request("invalid Palmistry signature length"))?;
    let verifying_key = VerifyingKey::from_bytes(watcher_verifying_key)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid Palmistry verifying key"))?;
    verifying_key
        .verify_strict(&bytes, &Signature::from_bytes(&proof))
        .map_err(|_| PalmistryLaunchError::bad_request("Palmistry source proof mismatch"))
}

/// The refusal of a report. The app acts on `reason`: a word from a closed list. Without a word the request itself does
/// not fit this app, or nothing is known.
#[derive(Debug)]
struct RecoveryError {
    error: PalmistryLaunchError,
    reason: Option<&'static str>,
}

impl From<PalmistryLaunchError> for RecoveryError {
    fn from(error: PalmistryLaunchError) -> Self {
        Self { error, reason: None }
    }
}

impl RecoveryError {
    fn refused(status: StatusCode, code: &'static str, reason: &'static str, detail: &str) -> Self {
        Self { error: PalmistryLaunchError { status, code, detail: detail.to_owned() }, reason: Some(reason) }
    }

    /// One answer, word for word, for an unknown watcher, that of another person, one that still runs and one that was
    /// never connected.
    fn not_available() -> Self {
        Self::refused(
            StatusCode::FORBIDDEN, "HSK-403-WATCHER-RECOVERY", "not_available",
            "No crash report is available: the watcher is unknown, has not ended yet or was never connected.",
        )
    }

    fn right_missing() -> Self {
        Self::refused(
            StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE", "right_missing",
            "This sign-in may not import crash reports into this workspace.",
        )
    }

    fn conflict() -> Self {
        Self::refused(
            StatusCode::CONFLICT, "HSK-409-WATCHER-RECOVERY-CONFLICT", "report_conflict",
            "This crash report does not fit the stored one.",
        )
    }

    fn pending(reason: &'static str, detail: &str) -> Self {
        Self::refused(StatusCode::CONFLICT, "HSK-409-WATCHER-RECOVERY-PENDING", reason, detail)
    }

    /// The app sets a report aside for good on this word, so a file that could not be read does not get it.
    fn invalid_report(error: PalmistryLaunchError) -> Self {
        let reason = (error.status == StatusCode::BAD_REQUEST).then_some("report_invalid");
        Self { error, reason }
    }

    /// Without an answer of the store nobody knows, so that is no refusal.
    fn from_store(operation: &'static str, error: crate::storage::surreal::SurrealPalmistryError) -> Self {
        use crate::storage::surreal::{resource_authority::ResourceAuthorityError, SurrealPalmistryError};
        let error = match error {
            SurrealPalmistryError::IdentityConflict => return Self::conflict(),
            SurrealPalmistryError::Authority(error) => error,
            SurrealPalmistryError::Storage(error) => ResourceAuthorityError::Storage(error),
            error => {
                tracing::error!(operation, %error, "the import of a crash report failed in the store");
                return PalmistryLaunchError::unavailable("the crash report cannot be stored now; try again").into();
            }
        };
        if crate::api::authority::store_refusal_or_fault(operation, &error).0.is_server_error() {
            PalmistryLaunchError::unavailable("the store gives no answer now; try again").into()
        } else {
            Self::right_missing()
        }
    }
}

impl IntoResponse for RecoveryError {
    fn into_response(self) -> Response {
        let Self { error, reason } = self;
        let mut body = json!({ "error": error.code, "detail": error.detail });
        if let Some(reason) = reason {
            body["reason"] = json!(reason);
        }
        (error.status, Json(body)).into_response()
    }
}

/// The connected watcher of the app that asks, with the secret that signs its requests.
fn recovery_importer(
    state: &PalmistryLaunchState,
    request: &PalmistryRecoverRequest,
) -> Result<(PalmistryLaunchRequest, SessionSigningSecret), PalmistryLaunchError> {
    let active = state.active.lock().unwrap_or_else(|e| e.into_inner());
    let Some(LaunchSlot::Active {
        request: launch,
        signing_secret,
        ..
    }) = active.get(&request.current_session_id)
    else {
        return Err(PalmistryLaunchError::bad_request(
            "recovery importer is not bound to an active Palmistry session",
        ));
    };
    if launch.launch_nonce != request.launch_nonce {
        return Err(PalmistryLaunchError::bad_request(
            "recovery importer nonce mismatch",
        ));
    }
    Ok((launch.clone(), signing_secret.clone()))
}

/// Serves only an app with a connected watcher. For any other it ends before anything is read or done.
async fn recover_own_report(
    State(state): State<PalmistryLaunchState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<PalmistryRecoverRequest>,
) -> Result<Json<serde_json::Value>, RecoveryError> {
    let (launch, signing_secret) = recovery_importer(&state, &request)?;
    if launch.mode != PalmistryLaunchMode::AdoptExisting {
        return Err(RecoveryError::not_available());
    }
    authenticate_native_launch(peer_addr, &launch)?;
    let authentication = adoption_credentials(&state, &headers).await?;
    import_own_report(
        &state,
        &launch,
        signing_secret.as_bytes(),
        &authentication,
        &request,
        &diagnostics_root().join("survivors"),
    )
    .await
}

/// The right to import into the workspace, read anew at each call. The answer is the login under which the store works
/// for this person.
async fn import_rights(
    state: &PalmistryLaunchState,
    authentication: &AdoptionCallerAuthentication,
    workspace_id: &str,
) -> Result<crate::storage::surreal::resource_authority::RecordUserScope, RecoveryError> {
    use crate::storage::surreal::resource_authority::{
        AuthorizationRequest, RecordUserScope, ResourceAction, ResourceKind,
    };
    const RIGHTS: &str = "watcher_report.rights";
    let channel = &authentication.caller.channel;
    let decision = state.receipt_storage.authorize_protected_resource(AuthorizationRequest {
        session_token: authentication.token.clone(), channel_binding_hash: Some(channel.clone()),
        capability_id: "fs.write".to_owned(), resource_kind: ResourceKind::Workspace,
        external_resource_id: workspace_id.to_owned(), action: ResourceAction::Create,
    }).await.map_err(|error| RecoveryError::from_store(RIGHTS, error.into()))?;
    let login = RecordUserScope {
        grant_id: Some(decision.grant_id), workspace_id: Some(workspace_id.to_owned()),
        session_token: authentication.token.clone(), channel_binding_hash: Some(channel.clone()),
        resource_id: decision.resource_id, session_id: decision.session_id,
        capability_id: "fs.write".to_owned(), action: ResourceAction::Create,
    };
    let allowed = state.palmistry_store.may_import_watcher_reports(&login).await
        .map_err(|error| RecoveryError::from_store(RIGHTS, error))?;
    if allowed { Ok(login) } else { Err(RecoveryError::right_missing()) }
}

/// Imports the signed report of a watcher of the same person, of this login or an earlier one, and retires the watcher
/// when it has ended. It only reads and records: it stops no process and gives nobody a right.
async fn import_own_report(
    state: &PalmistryLaunchState,
    launch: &PalmistryLaunchRequest,
    signing_secret: &[u8],
    authentication: &AdoptionCallerAuthentication,
    request: &PalmistryRecoverRequest,
    survivor_dir: &Path,
) -> Result<Json<serde_json::Value>, RecoveryError> {
    const IMPORT: &str = "watcher_report.import";
    let own = &launch.adopt_existing.as_ref()
        .ok_or_else(|| PalmistryLaunchError::bad_request("this app has no connected crash watcher"))?
        .original_scope;
    let caller = &authentication.caller;
    if caller.account != own.owner_account_id.to_string()
        || caller.principal != own.actor_principal_id.to_string()
        || caller.session != own.authenticated_session_id.to_string()
        || caller.space != own.access_space_id.to_string()
    {
        return Err(PalmistryLaunchError::bad_request(
            "the crash watcher of this app belongs to another sign-in",
        ).into());
    }
    let process_uuid = request.source_process_uuid
        .ok_or_else(|| PalmistryLaunchError::bad_request("the request names no watcher process"))?;
    verify_recovery_proof(request, signing_secret)?;
    let workspace_id = own.workspace_id.as_str();
    let login = import_rights(state, authentication, workspace_id).await?;

    // A watcher that has just ended gets its STOP now. The program looks at the watchers of all, outside any login.
    let runtime = state.ledger.runtime_owner().cloned()
        .ok_or_else(|| PalmistryLaunchError::unavailable("this run of the backend is not known"))?;
    let looked = crate::storage::surreal::SurrealProcessLedgerStore::new(state.receipt_storage.clone())
        .stop_ended_watchers(&runtime.host_scope_id, &|| false).await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    for error in &looked.row_errors {
        tracing::warn!(%error, "the end of a crash watcher could not be recorded");
    }

    let watcher = state.palmistry_store
        .recoverable_watcher(&login, process_uuid, request.summary.source_session_id, workspace_id).await
        .map_err(|error| RecoveryError::from_store(IMPORT, error))?
        .ok_or_else(RecoveryError::not_available)?;
    let end_proof = if watcher.scope.authenticated_session_id == own.authenticated_session_id {
        None
    } else {
        if watcher.host_scope_id.as_deref() != Some(runtime.host_scope_id.as_str()) {
            return Err(RecoveryError::pending("other_host", "The crash watcher ran on another computer."));
        }
        let app = (u32::try_from(watcher.verifier.parent_pid), u64::try_from(watcher.parent_creation_time_100ns));
        let gone = match app {
            (Ok(pid), Ok(birth)) => crate::sandbox::palmistry_watcher::look_at_process(pid, birth, None).await
                == crate::sandbox::palmistry_watcher::ProcessLook::Gone,
            _ => false,
        };
        if !gone {
            return Err(RecoveryError::pending(
                "application_not_ended", "The app of that run is not proven to have ended.",
            ));
        }
        Some(json!({ "application": {
            "state": "gone", "parent_pid": watcher.verifier.parent_pid,
            "parent_creation_time_100ns": watcher.parent_creation_time_100ns, "verified_by_database": false,
            "observed_at": chrono::Utc::now().to_rfc3339(),
            "observed_by_runtime_instance_id": runtime.runtime_instance_id.to_string(),
        } }))
    };

    let source = DurableWatcherVerifier::from(watcher.verifier.clone());
    let (summary, report) = read_survivor_report(
        survivor_dir, &source, request.summary.observed_at_unix_ms, request.summary.record_id,
    ).map_err(RecoveryError::invalid_report)?;
    if !report_names_its_run(
        &report, process_uuid, watcher.parent_creation_time_100ns, watcher.host_scope_id.as_deref(),
    ) || summary != request.summary {
        return Err(RecoveryError::invalid_report(PalmistryLaunchError::bad_request(
            "the crash report does not fit the stored crash watcher or the request",
        )));
    }

    let summary = RecoveredSurvivorSummary { imported: true, ..summary };
    let mut event = survivor_event(&summary, source.launch_nonce, process_uuid);
    // The content depends only on the report and its watcher, so a repeat is the same event.
    watcher.scope.stamp_json_object(&mut event.payload)
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    event.wsids = vec![workspace_id.to_owned()];
    event.timestamp = i64::try_from(summary.observed_at_unix_ms).ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .ok_or_else(|| PalmistryLaunchError::bad_request("the crash report has no valid time"))
        .map_err(RecoveryError::invalid_report)?;

    let stored = serde_json::to_value(&summary)
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    let imported = state.palmistry_store
        .import_watcher_report(&login, &watcher, summary.record_id, stored, end_proof).await
        .map_err(|error| RecoveryError::from_store(IMPORT, error))?
        .ok_or_else(RecoveryError::not_available)?;
    // The right can have ended meanwhile. The stored row then stays, and the next try goes on from there.
    import_rights(state, authentication, workspace_id).await?;
    let event_id = event.event_id;
    state.recorder.record_event(event).await.map_err(|error| match error {
        crate::flight_recorder::RecorderError::InvalidEvent(_) => RecoveryError::conflict(),
        error => PalmistryLaunchError::unavailable(error.to_string()).into(),
    })?;
    // The answer says that the report is imported, so its event has to be in the store.
    state
        .recorder
        .confirm_recorded(event_id)
        .await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    // The slot of the asking app itself stays: its secret signs the next request.
    if imported.retired && source.session_id != request.current_session_id {
        remove_matching_active_slot(&state.active, source.session_id, source.launch_nonce, process_uuid);
    }
    Ok(Json(json!({
        "imported": true,
        "idempotent": imported.already_imported,
        "retired": imported.retired,
        "cleanup_pending": false,
        "summary": summary,
    })))
}

/// What the older check of a report does not compare: the process of the watcher, the birth of the app and the computer.
fn report_names_its_run(
    report: &serde_json::Value,
    process_uuid: Uuid,
    parent_creation_time_100ns: i64,
    host_scope_id: Option<&str>,
) -> bool {
    report["process_uuid"].as_str() == Some(process_uuid.to_string().as_str())
        && report["parent_creation_time_100ns"].as_u64()
            .is_some_and(|birth| u64::try_from(parent_creation_time_100ns) == Ok(birth))
        && report["host_scope_id"].as_str().is_some_and(|host| host_scope_id == Some(host))
}

fn survivor_event(
    summary: &RecoveredSurvivorSummary,
    source_launch_nonce: Uuid,
    source_process_uuid: Uuid,
) -> FlightRecorderEvent {
    let payload = json!({
        "diagnostic_id": "palmistry.survivor_recovered",
        "type": "palmistry.survivor_recovered",
        "record_id": summary.record_id,
        "kind": summary.kind,
        "observed_at_unix_ms": summary.observed_at_unix_ms,
        "parent_pid": summary.parent_pid,
        "parent_exit_code": summary.parent_exit_code,
        "heartbeat_stale_ms": summary.heartbeat_stale_ms,
        "os_hung_window_confirmed": summary.os_hung_window_confirmed,
        "minidump_status": summary.minidump_status,
        "source_launch_nonce": source_launch_nonce,
        "source_process_uuid": source_process_uuid,
        "verified_recovery_summary_sha256": recovery_summary_digest(summary),
    });
    let mut event = FlightRecorderEvent::new(
        FlightRecorderEventType::Diagnostic,
        FlightRecorderActor::System,
        summary.source_session_id,
        payload,
    )
    .with_actor_id("palmistry");
    event.event_id = summary.record_id;
    event
}

async fn recover_survivor(
    State(state): State<PalmistryLaunchState>,
    Json(request): Json<PalmistryRecoverRequest>,
) -> Result<Json<serde_json::Value>, PalmistryLaunchError> {
    let signing_secret = {
        let active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(LaunchSlot::Active {
            request: launch,
            signing_secret,
            ..
        }) = active.get(&request.current_session_id)
        else {
            return Err(PalmistryLaunchError::bad_request(
                "recovery importer is not bound to an active Palmistry session",
            ));
        };
        if launch.launch_nonce != request.launch_nonce {
            return Err(PalmistryLaunchError::bad_request(
                "recovery importer nonce mismatch",
            ));
        }
        signing_secret.clone()
    };
    validate_summary(&request.summary)?;
    verify_recovery_proof(&request, signing_secret.as_bytes())?;
    let filter = EventFilter {
        event_id: Some(request.summary.record_id),
        ..EventFilter::default()
    };
    let existing = state
        .recorder
        .list_events(filter)
        .await
        .map_err(|e| PalmistryLaunchError::unavailable(e.to_string()))?;
    if !existing.is_empty() {
        let summary_digest = recovery_summary_digest(&request.summary);
        let matching_event = existing
            .iter()
            .find(|event| {
                event.event_type == FlightRecorderEventType::Diagnostic
                    && event.actor_id == "palmistry"
                    && event.trace_id == request.summary.source_session_id
                    && event
                        .payload
                        .get("diagnostic_id")
                        .and_then(|value| value.as_str())
                        == Some("palmistry.survivor_recovered")
                    && event
                        .payload
                        .get("verified_recovery_summary_sha256")
                        .and_then(|value| value.as_str())
                        == Some(summary_digest.as_str())
            })
            .ok_or_else(|| {
                PalmistryLaunchError::bad_request(
                    "recovery record_id collides with a non-matching durable event",
                )
            })?;
        let source_process_uuid = matching_event
            .payload
            .get("source_process_uuid")
            .and_then(|value| value.as_str())
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| {
                PalmistryLaunchError::bad_request(
                    "durable recovery event is missing its exact source process identity",
                )
            })?;
        let source_launch_nonce = matching_event
            .payload
            .get("source_launch_nonce")
            .and_then(|value| value.as_str())
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| {
                PalmistryLaunchError::bad_request(
                    "durable recovery event is missing its exact source launch identity",
                )
            })?;
        let source_shutdown_signal = {
            let active = state.active.lock().unwrap_or_else(|e| e.into_inner());
            match active.get(&request.summary.source_session_id) {
                Some(LaunchSlot::Active { request, .. }) => request.shutdown_signal.clone(),
                _ => diagnostics_root().join(format!(
                    "shutdown-{}.signal",
                    request.summary.source_session_id
                )),
            }
        };
        let cleanup_complete = shutdown_recovered_source(
            &state,
            &request,
            &source_shutdown_signal,
            Some(source_process_uuid),
        )
        .await;
        if cleanup_complete {
            retire_recovered_source(
                &state,
                request.summary.source_session_id,
                source_launch_nonce,
                source_process_uuid,
            )
            .await?;
        }
        return Ok(Json(json!({
            "imported": true,
            "idempotent": true,
            "cleanup_pending": !cleanup_complete
        })));
    }
    let source_verifiers: Vec<DurableWatcherVerifier> = state
        .palmistry_store
        .active_for_session(request.summary.source_session_id)
        .await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?
        .into_iter()
        .map(Into::into)
        .collect();
    let [source_verifier] = source_verifiers.as_slice() else {
        return Err(PalmistryLaunchError::bad_request(
            "source Palmistry verifier is missing or ambiguous",
        ));
    };
    verify_durable_watcher_identity(&state, source_verifier).await?;
    let source_survivor_dir = diagnostics_root().join("survivors");
    let durable_summary = read_survivor_summary(
        &source_survivor_dir,
        source_verifier,
        request.summary.observed_at_unix_ms,
        request.summary.record_id,
    )?;
    if durable_summary != request.summary {
        return Err(PalmistryLaunchError::bad_request(
            "recovery summary does not match the durable Palmistry survivor artifact",
        ));
    }
    let payload = json!({
        "diagnostic_id": "palmistry.survivor_recovered",
        "type": "palmistry.survivor_recovered",
        "record_id": request.summary.record_id,
        "kind": request.summary.kind,
        "observed_at_unix_ms": request.summary.observed_at_unix_ms,
        "parent_pid": request.summary.parent_pid,
        "parent_exit_code": request.summary.parent_exit_code,
        "heartbeat_stale_ms": request.summary.heartbeat_stale_ms,
        "os_hung_window_confirmed": request.summary.os_hung_window_confirmed,
        "minidump_status": request.summary.minidump_status,
        "source_launch_nonce": source_verifier.launch_nonce,
        "source_process_uuid": source_verifier.process_uuid,
        "verified_recovery_summary_sha256": recovery_summary_digest(&request.summary),
    });
    let mut event = FlightRecorderEvent::new(
        FlightRecorderEventType::Diagnostic,
        FlightRecorderActor::System,
        request.summary.source_session_id,
        payload,
    )
    .with_actor_id("palmistry");
    event.event_id = request.summary.record_id;
    state
        .recorder
        .record_event(event)
        .await
        .map_err(|e| PalmistryLaunchError::unavailable(e.to_string()))?;
    // The source is shut down and retired below, so its event has to be in the store first.
    state
        .recorder
        .confirm_recorded(request.summary.record_id)
        .await
        .map_err(|e| PalmistryLaunchError::unavailable(e.to_string()))?;
    let source_shutdown_signal = diagnostics_root().join(format!(
        "shutdown-{}.signal",
        request.summary.source_session_id
    ));
    let cleanup_complete = shutdown_recovered_source(
        &state,
        &request,
        &source_shutdown_signal,
        Some(source_verifier.process_uuid),
    )
    .await;
    if cleanup_complete {
        retire_recovered_source(
            &state,
            source_verifier.session_id,
            source_verifier.launch_nonce,
            source_verifier.process_uuid,
        )
        .await?;
    }
    Ok(Json(json!({
        "imported": true,
        "idempotent": false,
        "cleanup_pending": !cleanup_complete
    })))
}

async fn verify_durable_watcher_identity(
    state: &PalmistryLaunchState,
    source_verifier: &DurableWatcherVerifier,
) -> Result<(), PalmistryLaunchError> {
    let verifier = SurrealPalmistryVerifier::from(source_verifier);
    let matches = state
        .palmistry_store
        .active_process_matches(&verifier)
        .await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    if !matches {
        return Err(PalmistryLaunchError::bad_request(
            "durable Palmistry verifier does not match ProcessOwnershipLedger launch identity",
        ));
    }
    Ok(())
}

async fn shutdown_recovered_source(
    state: &PalmistryLaunchState,
    request: &PalmistryRecoverRequest,
    source_shutdown_signal: &Path,
    source_process_uuid: Option<Uuid>,
) -> bool {
    if !source_shutdown_is_allowed(
        request.summary.source_session_id,
        request.current_session_id,
    ) {
        // Importing a freeze from the currently running watcher must never retire or stop that
        // verifier. A later freeze episode needs the same live signing identity.
        return false;
    }
    let lifecycle_ownership = {
        let active = state
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match active.get(&request.summary.source_session_id) {
            Some(LaunchSlot::Active {
                lifecycle_ownership,
                ..
            }) => Some(*lifecycle_ownership),
            _ => None,
        }
    };
    let has_attached_reaper = source_has_attached_reaper(lifecycle_ownership);
    let guarded_reclaim_allowed = source_allows_guarded_reclaim(lifecycle_ownership);
    let shutdown_signal_written = match fs::write(
        source_shutdown_signal,
        b"backend_authenticated_recovery\n",
    ) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                source_session_id = %request.summary.source_session_id,
                error = %error,
                has_attached_reaper,
                "Palmistry survivor was imported but its authenticated shutdown signal could not be written"
            );
            if !guarded_reclaim_allowed {
                return false;
            }
            false
        }
    };
    if shutdown_signal_written {
        let started = Instant::now();
        let graceful_wait = if has_attached_reaper {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(250)
        };
        while started.elapsed() < graceful_wait {
            if let Some(process_uuid) = source_process_uuid {
                match palmistry_stop_is_durable(state, process_uuid).await {
                    Ok(true) => return true,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            source_session_id = %request.summary.source_session_id,
                            process_uuid = %process_uuid,
                            error = %error,
                            "Palmistry survivor cleanup could not read durable STOP state"
                        );
                        return false;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    if !guarded_reclaim_allowed {
        return false;
    }
    let Some(process_uuid) = source_process_uuid else {
        return false;
    };
    if let Err(error) = state
        .reclaim
        .run_process(
            &state.reclaim_scope,
            &request.summary.source_session_id.to_string(),
            process_uuid,
            ScopedReclaimTrigger::Restart,
        )
        .await
    {
        tracing::warn!(
            source_session_id = %request.summary.source_session_id,
            process_uuid = %process_uuid,
            error = %error,
            "Palmistry detached restart cleanup did not complete"
        );
        return false;
    }
    match palmistry_stop_is_durable(state, process_uuid).await {
        Ok(stopped) => stopped,
        Err(error) => {
            tracing::warn!(
                source_session_id = %request.summary.source_session_id,
                process_uuid = %process_uuid,
                error = %error,
                "Palmistry detached cleanup completed without readable durable STOP proof"
            );
            false
        }
    }
}

fn source_has_attached_reaper(lifecycle_ownership: Option<WatcherLifecycleOwnership>) -> bool {
    lifecycle_ownership.is_some_and(WatcherLifecycleOwnership::has_attached_reaper)
}

fn source_allows_guarded_reclaim(lifecycle_ownership: Option<WatcherLifecycleOwnership>) -> bool {
    !source_has_attached_reaper(lifecycle_ownership)
        && lifecycle_ownership != Some(WatcherLifecycleOwnership::Adopted)
}

fn source_shutdown_is_allowed(source_session_id: Uuid, current_session_id: Uuid) -> bool {
    source_session_id != current_session_id
}

async fn palmistry_stop_is_durable(
    state: &PalmistryLaunchState,
    process_uuid: Uuid,
) -> Result<bool, PalmistryLaunchError> {
    state
        .palmistry_store
        .stop_is_durable(process_uuid)
        .await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))
}

async fn retire_recovered_source(
    state: &PalmistryLaunchState,
    session_id: Uuid,
    launch_nonce: Uuid,
    process_uuid: Uuid,
) -> Result<(), PalmistryLaunchError> {
    if !palmistry_stop_is_durable(state, process_uuid)
        .await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?
    {
        return Err(PalmistryLaunchError::unavailable(
            "Palmistry source retirement requires durable STOP",
        ));
    }
    let verifier_retired = state
        .palmistry_store
        .retire_exact(session_id, launch_nonce, process_uuid)
        .await
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    if !verifier_retired {
        return Err(PalmistryLaunchError::unavailable(
            "Palmistry source verifier identity is missing during retirement",
        ));
    }
    remove_matching_active_slot(&state.active, session_id, launch_nonce, process_uuid);
    Ok(())
}

fn recovery_proof_bytes(request: &PalmistryRecoverRequest) -> Vec<u8> {
    let mut bytes = Vec::new();
    for value in [
        request.current_session_id.to_string(),
        request.launch_nonce.to_string(),
        request.summary.record_id.to_string(),
        request.summary.source_session_id.to_string(),
        request.summary.kind.clone(),
        request.summary.observed_at_unix_ms.to_string(),
        request.summary.parent_pid.to_string(),
        request
            .summary
            .parent_exit_code
            .map(|value| value.to_string())
            .unwrap_or_default(),
        request
            .summary
            .heartbeat_stale_ms
            .map(|value| value.to_string())
            .unwrap_or_default(),
        request.summary.os_hung_window_confirmed.to_string(),
        request.summary.minidump_status.clone(),
    ]
    .into_iter()
    .chain(request.source_process_uuid.map(|value| value.to_string()))
    {
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    bytes
}

fn recovery_summary_digest(summary: &RecoveredSurvivorSummary) -> String {
    let mut bytes = Vec::new();
    for value in [
        summary.record_id.to_string(),
        summary.source_session_id.to_string(),
        summary.kind.clone(),
        summary.observed_at_unix_ms.to_string(),
        summary.parent_pid.to_string(),
        summary
            .parent_exit_code
            .map(|value| value.to_string())
            .unwrap_or_default(),
        summary
            .heartbeat_stale_ms
            .map(|value| value.to_string())
            .unwrap_or_default(),
        summary.os_hung_window_confirmed.to_string(),
        summary.minidump_status.clone(),
    ] {
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    hex::encode(Sha256::digest(bytes))
}

fn verify_recovery_proof(
    request: &PalmistryRecoverRequest,
    signing_secret: &[u8],
) -> Result<(), PalmistryLaunchError> {
    if request.proof.len() != 64 || !request.proof.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(PalmistryLaunchError::bad_request(
            "invalid Palmistry recovery proof",
        ));
    }
    let proof = hex::decode(&request.proof)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid Palmistry recovery proof"))?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_secret)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid Palmistry recovery proof key"))?;
    mac.update(&recovery_proof_bytes(request));
    mac.verify_slice(&proof)
        .map_err(|_| PalmistryLaunchError::bad_request("Palmistry recovery proof mismatch"))
}

fn read_survivor_summary(
    survivor_dir: &Path,
    source_verifier: &DurableWatcherVerifier,
    observed_at_unix_ms: u64,
    record_id: Uuid,
) -> Result<RecoveredSurvivorSummary, PalmistryLaunchError> {
    read_survivor_report(survivor_dir, source_verifier, observed_at_unix_ms, record_id)
        .map(|(summary, _)| summary)
}

/// The summary and the whole report, after the check of its signature and of the watcher that it names.
fn read_survivor_report(
    survivor_dir: &Path,
    source_verifier: &DurableWatcherVerifier,
    observed_at_unix_ms: u64,
    record_id: Uuid,
) -> Result<(RecoveredSurvivorSummary, serde_json::Value), PalmistryLaunchError> {
    // Caller-authenticated timestamp plus record id form the writer's exact durable filename;
    // recovery never performs an attacker-amplifiable full-directory scan.
    let path = survivor_dir.join(format!("survivor-{observed_at_unix_ms}-{record_id}.json"));
    // A file that cannot be read now says nothing about its content. Not a 503: the app would then also hold back its
    // newer reports.
    let unreadable = |error: std::io::Error| PalmistryLaunchError {
        status: StatusCode::INTERNAL_SERVER_ERROR, code: "internal_error", detail: error.to_string(),
    };
    if is_symlink_or_reparse(&path).map_err(unreadable)? {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry survivor artifact may not be a symlink or reparse point",
        ));
    }
    if fs::metadata(&path).map_err(unreadable)?.len() > 2 * 1024 * 1024 {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry survivor artifact exceeds the 2 MiB bound",
        ));
    }
    let mut value: serde_json::Value = serde_json::from_slice(
        &fs::read(&path).map_err(unreadable)?,
    )
    .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    if value.get("schema_id").and_then(|value| value.as_str()) != Some("hsk.palmistry.survivor@1") {
        return Err(PalmistryLaunchError::bad_request(
            "invalid Palmistry survivor schema",
        ));
    }
    let source_proof = value
        .get("source_proof")
        .and_then(|value| value.as_str())
        .ok_or_else(|| PalmistryLaunchError::bad_request("missing survivor source proof"))?
        .to_owned();
    let proof: [u8; 64] = hex::decode(&source_proof)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid survivor source proof"))?
        .try_into()
        .map_err(|_| PalmistryLaunchError::bad_request("invalid survivor signature length"))?;
    value
        .as_object_mut()
        .ok_or_else(|| PalmistryLaunchError::bad_request("survivor artifact is not an object"))?
        .insert(
            "source_proof".to_owned(),
            serde_json::Value::String(String::new()),
        );
    let canonical = serde_json::to_vec(&value)
        .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    let verifying_key = VerifyingKey::from_bytes(&source_verifier.verifying_key()?)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid durable Palmistry verifier"))?;
    verifying_key
        .verify_strict(&canonical, &Signature::from_bytes(&proof))
        .map_err(|_| PalmistryLaunchError::bad_request("survivor source proof mismatch"))?;
    let expected_session = source_verifier.session_id.to_string();
    let expected_nonce = source_verifier.launch_nonce.to_string();
    if value.get("session_id").and_then(|value| value.as_str()) != Some(expected_session.as_str())
        || value.get("launch_nonce").and_then(|value| value.as_str())
            != Some(expected_nonce.as_str())
        || value.get("watcher_pid").and_then(|value| value.as_u64())
            != u64::try_from(source_verifier.watcher_pid).ok()
        || value
            .get("watcher_creation_time_100ns")
            .and_then(|value| value.as_u64())
            != u64::try_from(source_verifier.watcher_creation_time_100ns).ok()
        || value.get("parent_pid").and_then(|value| value.as_u64())
            != u64::try_from(source_verifier.parent_pid).ok()
    {
        return Err(PalmistryLaunchError::bad_request(
            "survivor source process identity does not match the active Palmistry launch",
        ));
    }
    let string = |field: &str| {
        value
            .get(field)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .ok_or_else(|| PalmistryLaunchError::bad_request(format!("missing survivor {field}")))
    };
    let unsigned = |field: &str| {
        value
            .get(field)
            .and_then(|value| value.as_u64())
            .ok_or_else(|| PalmistryLaunchError::bad_request(format!("missing survivor {field}")))
    };
    let summary = RecoveredSurvivorSummary {
        record_id: Uuid::parse_str(&string("record_id")?)
            .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?,
        source_session_id: Uuid::parse_str(&string("session_id")?)
            .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?,
        kind: string("kind")?,
        observed_at_unix_ms: unsigned("observed_at_unix_ms")?,
        parent_pid: u32::try_from(unsigned("parent_pid")?)
            .map_err(|_| PalmistryLaunchError::bad_request("survivor parent_pid overflow"))?,
        parent_exit_code: value
            .get("parent_exit_code")
            .and_then(|value| value.as_u64())
            .map(u32::try_from)
            .transpose()
            .map_err(|_| PalmistryLaunchError::bad_request("survivor exit code overflow"))?,
        heartbeat_stale_ms: value
            .get("heartbeat_stale_ms")
            .and_then(|value| value.as_u64()),
        os_hung_window_confirmed: value
            .get("os_hung_window_confirmed")
            .and_then(|value| value.as_bool())
            .ok_or_else(|| {
                PalmistryLaunchError::bad_request("missing survivor hung-window verdict")
            })?,
        minidump_status: string("minidump_status")?,
        imported: false,
    };
    validate_summary(&summary)?;
    Ok((summary, value))
}

fn validate_summary(summary: &RecoveredSurvivorSummary) -> Result<(), PalmistryLaunchError> {
    const KINDS: &[&str] = &["panic", "unexpected_exit", "gui_freeze"];
    const DUMP_STATUSES: &[&str] = &[
        "written",
        "failed_while_running",
        "failed_after_exit",
        "unsupported",
        "not_requested",
    ];
    let now = unix_ms_now();
    let timestamp_fresh = survivor_timestamp_is_fresh(now, summary.observed_at_unix_ms);
    if summary.record_id.is_nil()
        || summary.source_session_id.is_nil()
        || !KINDS.contains(&summary.kind.as_str())
        || !DUMP_STATUSES.contains(&summary.minidump_status.as_str())
        || !timestamp_fresh
    {
        return Err(PalmistryLaunchError::bad_request(
            "invalid sanitized Palmistry survivor summary",
        ));
    }
    Ok(())
}

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn survivor_timestamp_is_fresh(now: u64, observed_at: u64) -> bool {
    observed_at <= now.saturating_add(SURVIVOR_MAX_FUTURE_SKEW_MS)
        && now.saturating_sub(observed_at) <= SURVIVOR_MAX_AGE_MS
}

fn authenticate_native_launch(
    peer_addr: SocketAddr,
    request: &PalmistryLaunchRequest,
) -> Result<(), PalmistryLaunchError> {
    if !peer_addr.ip().is_loopback() {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry launch must originate from a loopback connection",
        ));
    }
    let owner_pid = tcp_connection_owner_pid(peer_addr)?;
    if owner_pid != request.parent_pid {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry launch parent_pid does not own the authenticated TCP connection",
        ));
    }
    verify_handshake_native_process(owner_pid)?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn tcp_connection_owner_pid(peer_addr: SocketAddr) -> Result<u32, PalmistryLaunchError> {
    use std::ffi::c_void;

    const AF_INET: u32 = 2;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const MIB_TCP_STATE_ESTAB: u32 = 5;
    const TCP_TABLE_OWNER_PID_CONNECTIONS: u32 = 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct TcpRowOwnerPid {
        state: u32,
        local_addr: u32,
        local_port: u32,
        remote_addr: u32,
        remote_port: u32,
        owning_pid: u32,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(
            table: *mut c_void,
            size: *mut u32,
            order: i32,
            address_family: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    let SocketAddr::V4(peer) = peer_addr else {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry launch requires an IPv4 loopback connection",
        ));
    };
    let mut byte_len = 0_u32;
    let first = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut byte_len,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_CONNECTIONS,
            0,
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER || byte_len < std::mem::size_of::<u32>() as u32 {
        return Err(PalmistryLaunchError::unavailable(format!(
            "cannot size the Windows TCP ownership table (status {first})"
        )));
    }
    let word_len = (byte_len as usize).div_ceil(std::mem::size_of::<u32>());
    let mut words = vec![0_u32; word_len];
    let status = unsafe {
        GetExtendedTcpTable(
            words.as_mut_ptr().cast::<c_void>(),
            &mut byte_len,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_CONNECTIONS,
            0,
        )
    };
    if status != 0 {
        return Err(PalmistryLaunchError::unavailable(format!(
            "cannot read the Windows TCP ownership table (status {status})"
        )));
    }
    let row_count = words[0] as usize;
    let required = std::mem::size_of::<u32>()
        .checked_add(
            row_count
                .checked_mul(std::mem::size_of::<TcpRowOwnerPid>())
                .ok_or_else(|| PalmistryLaunchError::unavailable("TCP ownership table overflow"))?,
        )
        .ok_or_else(|| PalmistryLaunchError::unavailable("TCP ownership table overflow"))?;
    if required > byte_len as usize {
        return Err(PalmistryLaunchError::unavailable(
            "Windows TCP ownership table was truncated",
        ));
    }
    let rows = unsafe {
        std::slice::from_raw_parts(words.as_ptr().add(1).cast::<TcpRowOwnerPid>(), row_count)
    };
    let expected_addr = peer.ip().octets();
    let expected_port = peer.port();
    let mut owner = None;
    for row in rows {
        if row.state != MIB_TCP_STATE_ESTAB
            || row.local_addr.to_ne_bytes() != expected_addr
            || u16::from_be(row.local_port as u16) != expected_port
            || !Ipv4Addr::from(row.remote_addr.to_ne_bytes()).is_loopback()
        {
            continue;
        }
        if owner.replace(row.owning_pid).is_some() {
            return Err(PalmistryLaunchError::unavailable(
                "ambiguous Windows TCP ownership identity",
            ));
        }
    }
    owner.ok_or_else(|| {
        PalmistryLaunchError::bad_request(
            "Palmistry launch connection has no authenticated Windows process owner",
        )
    })
}

#[cfg(not(target_os = "windows"))]
fn tcp_connection_owner_pid(_peer_addr: SocketAddr) -> Result<u32, PalmistryLaunchError> {
    Err(PalmistryLaunchError::unavailable(
        "authenticated Palmistry launch is currently supported only on Windows",
    ))
}

#[cfg(target_os = "windows")]
fn verify_handshake_native_process(pid: u32) -> Result<(), PalmistryLaunchError> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::Threading::{
            GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };

    struct ProcessHandle(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(PalmistryLaunchError::bad_request(format!(
            "cannot open authenticated native pid {pid}: {}",
            std::io::Error::last_os_error()
        )));
    }
    let handle = ProcessHandle(handle);
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(PalmistryLaunchError::bad_request(format!(
            "cannot read authenticated native process generation: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut path = vec![0_u16; 32_768];
    let mut path_len = path.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle.0, 0, path.as_mut_ptr(), &mut path_len) } == 0 {
        return Err(PalmistryLaunchError::bad_request(format!(
            "cannot read authenticated native executable path: {}",
            std::io::Error::last_os_error()
        )));
    }
    path.truncate(path_len as usize);
    let actual = PathBuf::from(String::from_utf16(&path).map_err(|error| {
        PalmistryLaunchError::bad_request(format!(
            "authenticated native executable path is invalid UTF-16: {error}"
        ))
    })?);
    let actual = fs::canonicalize(&actual)
        .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    let expected = expected_handshake_native_executable()?;
    if !actual
        .to_string_lossy()
        .eq_ignore_ascii_case(&expected.to_string_lossy())
    {
        return Err(PalmistryLaunchError::bad_request(
            "authenticated TCP owner is not the configured handshake-native executable",
        ));
    }
    let actual_hash = Sha256::digest(
        fs::read(&actual).map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?,
    );
    let expected_hash = Sha256::digest(
        fs::read(&expected)
            .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?,
    );
    if actual_hash != expected_hash {
        return Err(PalmistryLaunchError::bad_request(
            "authenticated native executable hash does not match the configured executable",
        ));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn expected_handshake_native_executable() -> Result<PathBuf, PalmistryLaunchError> {
    let configured = std::env::var_os("HSK_HANDSHAKE_NATIVE_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .unwrap_or_default()
                .join("handshake-native.exe")
        });
    if configured.file_name().and_then(|value| value.to_str()) != Some("handshake-native.exe") {
        return Err(PalmistryLaunchError::unavailable(
            "configured native executable must be named handshake-native.exe",
        ));
    }
    fs::canonicalize(configured)
        .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))
}

#[cfg(not(target_os = "windows"))]
fn verify_handshake_native_process(_pid: u32) -> Result<(), PalmistryLaunchError> {
    Err(PalmistryLaunchError::unavailable(
        "authenticated Palmistry launch is currently supported only on Windows",
    ))
}

fn validate_request(request: &PalmistryLaunchRequest) -> Result<(), PalmistryLaunchError> {
    match request.mode {
        PalmistryLaunchMode::Legacy if request.adopt_existing.is_none() => {
            validate_legacy_request(request)
        }
        PalmistryLaunchMode::Legacy => Err(PalmistryLaunchError::bad_request(
            "adopt identity is invalid in LEGACY mode",
        )),
        PalmistryLaunchMode::AdoptExisting | PalmistryLaunchMode::RegisterWatcher => {
            validate_adopt_existing_request(request)
        }
    }
}

fn validate_adopt_existing_shape(
    request: &PalmistryLaunchRequest,
) -> Result<&AdoptExistingWatcher, PalmistryLaunchError> {
    let adopt = request.adopt_existing.as_ref().ok_or_else(|| {
        PalmistryLaunchError::bad_request(
            "ADOPT_EXISTING requires complete current watcher identity",
        )
    })?;
    let scope = &adopt.original_scope;
    if request.session_id.is_nil()
        || request.launch_nonce.is_nil()
        || request.parent_pid == 0
        || adopt.process_uuid.is_nil()
        || adopt.watcher_pid == 0
        || adopt.watcher_pid == request.parent_pid
        || adopt.os_creation_time_100ns == 0
        || adopt.ring_version != 2
        || adopt.record_size != 120
        || adopt.runtime_instance_schema_id
            != crate::process_ledger::EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID
        || adopt.runtime_instance_id.is_nil()
        || adopt.runtime_instance_id != request.session_id
        || adopt.runtime_host_scope_id.trim().is_empty()
        || adopt.runtime_host_scope_id.len() > 256
        || adopt.runtime_lease_protocol
            != crate::process_ledger::EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL
        || adopt.runtime_lease_address != IpAddr::V4(Ipv4Addr::LOCALHOST)
        || adopt.runtime_lease_port == 0
        || adopt.parent_os_creation_time_100ns == 0
        || scope.owner_account_id.as_uuid().is_nil()
        || scope.actor_principal_id.as_uuid().is_nil()
        || scope.authenticated_session_id.as_uuid().is_nil()
        || scope.access_space_id.as_uuid().is_nil()
        || scope.workspace_id.as_str().trim().is_empty()
        || adopt.control_socket.is_empty()
        || adopt.control_socket.len() > 256
        || !adopt
            .control_socket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(PalmistryLaunchError::bad_request(
            "invalid current watcher adoption identity",
        ));
    }
    let verifier = decode_hex_array::<32>(&adopt.expected_public_verifier)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid expected watcher verifier"))?;
    VerifyingKey::from_bytes(&verifier)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid expected watcher verifier"))?;
    if verifier == [0; 32]
        || decode_hex_array::<32>(&request.transport_public_key)
            .map_err(|_| PalmistryLaunchError::bad_request("invalid transport public key"))?
            == [0; 32]
        || decode_hex_array::<32>(&adopt.original_challenge)
            .map_err(|_| PalmistryLaunchError::bad_request("invalid original watcher challenge"))?
            == [0; 32]
    {
        return Err(PalmistryLaunchError::bad_request(
            "missing watcher signing identity",
        ));
    }
    decode_hex_array::<64>(&adopt.original_signature)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid original watcher signature"))?;
    decode_hex_array::<32>(&adopt.watcher_executable_sha256)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid watcher executable digest"))?;
    for path in [&request.ring, &adopt.watcher_executable] {
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(PalmistryLaunchError::bad_request(
                "adopt paths must be absolute without traversal",
            ));
        }
    }
    Ok(adopt)
}

struct CurrentWatcherOsFacts {
    parent_pid: u32,
    creation_time_100ns: u64,
    parent_creation_time_100ns: u64,
    executable: PathBuf,
    executable_sha256: String,
}

fn validate_current_watcher_os_facts(
    request: &PalmistryLaunchRequest,
    facts: &CurrentWatcherOsFacts,
    configured: &Path,
    claimed: &Path,
) -> Result<(), PalmistryLaunchError> {
    let adopt = validate_adopt_existing_shape(request)?;
    if facts.parent_pid != request.parent_pid
        || facts.creation_time_100ns != adopt.os_creation_time_100ns
        || facts.parent_creation_time_100ns == 0
        || facts.parent_creation_time_100ns != adopt.parent_os_creation_time_100ns
        || facts.parent_creation_time_100ns > facts.creation_time_100ns
        || facts.executable != configured
        || facts.executable != claimed
        || !facts
            .executable_sha256
            .eq_ignore_ascii_case(&adopt.watcher_executable_sha256)
    {
        return Err(PalmistryLaunchError::bad_request(
            "current watcher observed OS identity mismatch",
        ));
    }
    Ok(())
}

struct NativeRuntimeLeaseObservation {
    parent_pid: u32,
    parent_creation_time_100ns: u64,
    host_scope_id: String,
    address: IpAddr,
    port: u16,
}

impl NativeRuntimeLeaseObservation {
    fn from_request(request: &PalmistryLaunchRequest) -> Result<Self, PalmistryLaunchError> {
        let adopt = validate_adopt_existing_shape(request)?;
        Ok(Self {
            parent_pid: request.parent_pid,
            parent_creation_time_100ns: adopt.parent_os_creation_time_100ns,
            host_scope_id: adopt.runtime_host_scope_id.clone(),
            address: adopt.runtime_lease_address,
            port: adopt.runtime_lease_port,
        })
    }

    #[cfg(target_os = "windows")]
    fn recheck(&self, observed: &CurrentWatcherOsObservation) -> Result<(), PalmistryLaunchError> {
        let host_scope = crate::process_ledger::resolve_embedded_runtime_host_scope()
            .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
        if self.host_scope_id != host_scope
            || observed.parent_creation_time_100ns != self.parent_creation_time_100ns
            || read_live_process_generation(&observed.parent)? != self.parent_creation_time_100ns
            || udp_lease_owner_pid(self.address, self.port)? != self.parent_pid
        {
            return Err(PalmistryLaunchError::bad_request(
                "native runtime lease does not match the authenticated parent generation",
            ));
        }
        if read_live_process_generation(&observed.parent)? != self.parent_creation_time_100ns {
            return Err(PalmistryLaunchError::bad_request(
                "native parent generation changed during runtime lease observation",
            ));
        }
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    fn recheck(&self, _observed: &CurrentWatcherOsObservation) -> Result<(), PalmistryLaunchError> {
        Err(PalmistryLaunchError::unavailable(
            "native runtime lease ownership requires supported Windows observation",
        ))
    }
}

/// Read-only observed generation/image/parent guard. Never owns Child, terminate rights or a reaper.
struct CurrentWatcherOsObservation {
    process_uuid: Uuid,
    watcher_pid: u32,
    creation_time_100ns: u64,
    parent_creation_time_100ns: u64,
    executable_sha256: String,
    #[cfg(target_os = "windows")]
    process: std::os::windows::io::OwnedHandle,
    #[cfg(target_os = "windows")]
    parent: std::os::windows::io::OwnedHandle,
    #[cfg(target_os = "windows")]
    _pinned_executable: std::fs::File,
}

#[cfg(target_os = "windows")]
fn read_live_process_generation(
    handle: &std::os::windows::io::OwnedHandle,
) -> Result<u64, PalmistryLaunchError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{FILETIME, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, GetProcessTimes},
    };
    let raw = handle.as_raw_handle();
    let mut exit_code = 0;
    if unsafe { GetExitCodeProcess(raw, &mut exit_code) } == 0 || exit_code != STILL_ACTIVE as u32 {
        return Err(PalmistryLaunchError::bad_request(
            "observed watcher/parent process is not live",
        ));
    }
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(raw, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(PalmistryLaunchError::bad_request_io(
            "adopt-os-generation",
            std::io::Error::last_os_error(),
        ));
    }
    let creation = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    if creation == 0 || exit.dwHighDateTime != 0 || exit.dwLowDateTime != 0 {
        return Err(PalmistryLaunchError::bad_request(
            "observed process generation is unavailable or exited",
        ));
    }
    Ok(creation)
}

impl CurrentWatcherOsObservation {
    #[cfg(target_os = "windows")]
    fn recheck_after_challenge(&self) -> Result<(), PalmistryLaunchError> {
        if self.process_uuid.is_nil()
            || self.watcher_pid == 0
            || read_live_process_generation(&self.process)? != self.creation_time_100ns
            || read_live_process_generation(&self.parent)? != self.parent_creation_time_100ns
        {
            return Err(PalmistryLaunchError::bad_request(
                "current watcher generation changed during signed challenge",
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    fn recheck_after_challenge(&self) -> Result<(), PalmistryLaunchError> {
        Err(PalmistryLaunchError::unavailable(
            "current watcher OS identity requires supported Windows observation",
        ))
    }
}

fn verify_native_runtime_lease(
    request: &PalmistryLaunchRequest,
    observed: &CurrentWatcherOsObservation,
) -> Result<(), PalmistryLaunchError> {
    NativeRuntimeLeaseObservation::from_request(request)?.recheck(observed)
}

#[cfg(target_os = "windows")]
fn udp_lease_owner_pid(address: IpAddr, port: u16) -> Result<u32, PalmistryLaunchError> {
    use std::ffi::c_void;
    const AF_INET: u32 = 2;
    const UDP_TABLE_OWNER_PID: i32 = 1;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const TABLE_HEADER_SIZE: usize = std::mem::size_of::<u32>();
    #[repr(C)]
    struct UdpRowOwnerPid {
        local_addr: u32,
        local_port: u32,
        owning_pid: u32,
    }
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedUdpTable(
            table: *mut c_void,
            size: *mut u32,
            order: i32,
            address_family: u32,
            table_class: i32,
            reserved: u32,
        ) -> u32;
    }
    let IpAddr::V4(address) = address else {
        return Err(PalmistryLaunchError::bad_request("native UDP lease must use IPv4"));
    };
    if address != Ipv4Addr::LOCALHOST || port == 0 {
        return Err(PalmistryLaunchError::bad_request("invalid native UDP lease endpoint"));
    }
    let mut byte_len = 0_u32;
    let status = unsafe {
        GetExtendedUdpTable(
            std::ptr::null_mut(), &mut byte_len, 0, AF_INET, UDP_TABLE_OWNER_PID, 0,
        )
    };
    if status != ERROR_INSUFFICIENT_BUFFER || (byte_len as usize) < TABLE_HEADER_SIZE {
        return Err(PalmistryLaunchError::unavailable(format!(
            "cannot size the Windows UDP ownership table (status {status})"
        )));
    }
    let word_len = (byte_len as usize).div_ceil(std::mem::size_of::<u32>());
    let mut words = vec![0_u32; word_len];
    let capacity_bytes = words.len() * std::mem::size_of::<u32>();
    let status = unsafe {
        GetExtendedUdpTable(
            words.as_mut_ptr().cast(), &mut byte_len, 0, AF_INET, UDP_TABLE_OWNER_PID, 0,
        )
    };
    if status != 0 || (byte_len as usize) < TABLE_HEADER_SIZE || byte_len as usize > capacity_bytes {
        return Err(PalmistryLaunchError::unavailable(format!(
            "cannot read the complete Windows UDP ownership table (status {status})"
        )));
    }
    let count = words[0] as usize;
    let required = count.checked_mul(std::mem::size_of::<UdpRowOwnerPid>())
        .and_then(|rows| rows.checked_add(TABLE_HEADER_SIZE))
        .ok_or_else(|| PalmistryLaunchError::unavailable("UDP ownership table overflow"))?;
    if required > byte_len as usize || required > capacity_bytes {
        return Err(PalmistryLaunchError::unavailable("Windows UDP ownership table was truncated"));
    }
    // The aligned allocation and checked returned byte count cover every row.
    let rows = unsafe {
        std::slice::from_raw_parts(words.as_ptr().add(1).cast::<UdpRowOwnerPid>(), count)
    };
    let mut owner = None;
    for row in rows {
        if row.local_addr.to_ne_bytes() == address.octets()
            && u16::from_be(row.local_port as u16) == port
        {
            if row.owning_pid == 0 || owner.replace(row.owning_pid).is_some() {
                return Err(PalmistryLaunchError::bad_request("ambiguous native UDP lease owner"));
            }
        }
    }
    owner.ok_or_else(|| PalmistryLaunchError::bad_request("native UDP lease is not owned"))
}

#[cfg(target_os = "windows")]
fn observe_current_watcher_os_identity(
    request: &PalmistryLaunchRequest,
) -> Result<CurrentWatcherOsObservation, PalmistryLaunchError> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{GetLastError, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    };
    let adopt = validate_adopt_existing_shape(request)?;
    let open = |pid| {
        // QUERY ONLY: never TERMINATE/SYNCHRONIZE ownership or kill/reap this native-owned child.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err(PalmistryLaunchError::bad_request_io(
                "adopt-readonly-process-open",
                std::io::Error::last_os_error(),
            ));
        }
        // SAFETY: unique successful owned read-only process handle; closes on drop.
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    };
    let process = open(adopt.watcher_pid)?;
    let parent = open(request.parent_pid)?;
    let creation = read_live_process_generation(&process)?;
    let parent_creation = read_live_process_generation(&parent)?;
    if creation != adopt.os_creation_time_100ns
        || parent_creation != adopt.parent_os_creation_time_100ns
        || parent_creation > creation
    {
        return Err(PalmistryLaunchError::bad_request(
            "watcher PID generation or parent generation mismatch",
        ));
    }
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return Err(PalmistryLaunchError::bad_request_io(
            "adopt-parent-snapshot",
            std::io::Error::last_os_error(),
        ));
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
        return Err(PalmistryLaunchError::bad_request_io(
            "adopt-parent-snapshot-first",
            std::io::Error::last_os_error(),
        ));
    }
    let mut observed_parent = None;
    loop {
        if entry.th32ProcessID == adopt.watcher_pid {
            if observed_parent.replace(entry.th32ParentProcessID).is_some() {
                return Err(PalmistryLaunchError::bad_request(
                    "watcher OS parent observation is ambiguous",
                ));
            }
        }
        if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            if unsafe { GetLastError() } != ERROR_NO_MORE_FILES {
                return Err(PalmistryLaunchError::bad_request_io(
                    "adopt-parent-snapshot-next",
                    std::io::Error::last_os_error(),
                ));
            }
            break;
        }
    }
    if observed_parent != Some(request.parent_pid) {
        return Err(PalmistryLaunchError::bad_request(
            "watcher OS parent does not match authenticated native owner",
        ));
    }
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
    } == 0
    {
        return Err(PalmistryLaunchError::bad_request_io(
            "adopt-live-process-image",
            std::io::Error::last_os_error(),
        ));
    }
    path.truncate(len as usize);
    let actual = PathBuf::from(String::from_utf16(&path).map_err(|_| {
        PalmistryLaunchError::bad_request("invalid observed watcher executable UTF16")
    })?);
    let actual = fs::canonicalize(actual).map_err(|error| {
        PalmistryLaunchError::bad_request_io("adopt-live-image-canonicalize", error)
    })?;
    // Reuse the existing independently configured/embedded pin and SAME write/delete-denying guard.
    let (configured, actual_sha, pinned_executable) =
        PalmistryWatcherAdapter::resolve_executable_with_pin().map_err(|error| {
            PalmistryLaunchError::bad_request_io("adopt-trusted-executable-pin", error)
        })?;
    let claimed = fs::canonicalize(&adopt.watcher_executable).map_err(|error| {
        PalmistryLaunchError::bad_request_io("adopt-claimed-image-canonicalize", error)
    })?;
    validate_current_watcher_os_facts(
        request,
        &CurrentWatcherOsFacts {
            parent_pid: observed_parent.expect("verified exact parent"),
            creation_time_100ns: creation,
            parent_creation_time_100ns: parent_creation,
            executable: actual,
            executable_sha256: actual_sha.clone(),
        },
        &configured,
        &claimed,
    )?;
    let observed = CurrentWatcherOsObservation {
        process_uuid: adopt.process_uuid,
        watcher_pid: adopt.watcher_pid,
        creation_time_100ns: creation,
        parent_creation_time_100ns: parent_creation,
        executable_sha256: actual_sha,
        process,
        parent,
        _pinned_executable: pinned_executable,
    };
    observed.recheck_after_challenge()?;
    Ok(observed)
}

#[cfg(not(target_os = "windows"))]
fn observe_current_watcher_os_identity(
    _request: &PalmistryLaunchRequest,
) -> Result<CurrentWatcherOsObservation, PalmistryLaunchError> {
    Err(PalmistryLaunchError::unavailable(
        "current watcher adoption OS identity is unsupported on this platform",
    ))
}

/// Exact CURRENT control identity. Its signer is parent-admitted by the existing native TCP owner
/// boundary; this does not replace independent OS facts, server scope or canonical process START.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentWatcherIdentity {
    protocol_version: u32,
    session_id: Uuid,
    process_instance_id: Uuid,
    parent_pid: u32,
    watcher_pid: u32,
    ring_version: u32,
    record_size: u32,
    launch_nonce: [u8; 16],
    runtime_instance_schema_id: String,
    runtime_instance_id: Uuid,
    runtime_host_scope_id: String,
    runtime_lease_protocol: String,
    runtime_lease_address: IpAddr,
    runtime_lease_port: u16,
    parent_os_creation_time_100ns: u64,
}
#[derive(Serialize)]
#[serde(tag = "type")]
enum CurrentWatcherChallenge {
    ProvenanceChallengeV1 {
        identity: CurrentWatcherIdentity,
        challenge: [u8; 32],
        transport_public_key: [u8; 32],
    },
}
#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
enum CurrentWatcherReady {
    ProvenanceReadyV1 {
        identity: CurrentWatcherIdentity,
        challenge: [u8; 32],
        transport_public_key: [u8; 32],
        public_verifier: [u8; 32],
        signature: Vec<u8>,
    },
}
fn current_watcher_challenge_bytes(
    identity: &CurrentWatcherIdentity,
    challenge: [u8; 32],
    transport: [u8; 32],
) -> Result<Vec<u8>, PalmistryLaunchError> {
    let mut bytes = b"handshake-current-watcher-provenance-v1\0".to_vec();
    let identity = serde_json::to_vec(identity).map_err(|_| {
        PalmistryLaunchError::bad_request("current watcher identity serialization failed")
    })?;
    bytes.extend_from_slice(&(identity.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&identity);
    bytes.extend_from_slice(&challenge);
    bytes.extend_from_slice(&transport);
    Ok(bytes)
}
fn verify_current_watcher_ready(
    reply: &[u8],
    expected: &CurrentWatcherIdentity,
    expected_verifier: [u8; 32],
    fresh_challenge: [u8; 32],
    transport: [u8; 32],
) -> Result<(), PalmistryLaunchError> {
    let CurrentWatcherReady::ProvenanceReadyV1 {
        identity,
        challenge,
        transport_public_key,
        public_verifier,
        signature,
    } = serde_json::from_slice(reply).map_err(|_| {
        PalmistryLaunchError::bad_request("invalid typed current watcher readiness")
    })?;
    if &identity != expected
        || public_verifier != expected_verifier
        || challenge != fresh_challenge
        || transport_public_key != transport
        || fresh_challenge == [0; 32]
        || transport == [0; 32]
    {
        return Err(PalmistryLaunchError::bad_request(
            "current watcher challenge identity mismatch",
        ));
    }
    let signature: [u8; 64] = signature.try_into().map_err(|_| {
        PalmistryLaunchError::bad_request("current watcher signature must be full64 bytes")
    })?;
    let verifier = VerifyingKey::from_bytes(&expected_verifier)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid admitted watcher verifier"))?;
    verifier
        .verify_strict(
            &current_watcher_challenge_bytes(expected, fresh_challenge, transport)?,
            &Signature::from_bytes(&signature),
        )
        .map_err(|_| {
            PalmistryLaunchError::bad_request("current watcher challenge signature invalid")
        })
}

fn current_watcher_identity(
    request: &PalmistryLaunchRequest,
) -> Result<CurrentWatcherIdentity, PalmistryLaunchError> {
    let adopt = validate_adopt_existing_shape(request)?;
    Ok(CurrentWatcherIdentity {
        protocol_version: 1,
        session_id: request.session_id,
        process_instance_id: adopt.process_uuid,
        parent_pid: request.parent_pid,
        watcher_pid: adopt.watcher_pid,
        ring_version: adopt.ring_version,
        record_size: adopt.record_size,
        launch_nonce: *request.launch_nonce.as_bytes(),
        runtime_instance_schema_id: adopt.runtime_instance_schema_id.clone(),
        runtime_instance_id: adopt.runtime_instance_id,
        runtime_host_scope_id: adopt.runtime_host_scope_id.clone(),
        runtime_lease_protocol: adopt.runtime_lease_protocol.clone(),
        runtime_lease_address: adopt.runtime_lease_address,
        runtime_lease_port: adopt.runtime_lease_port,
        parent_os_creation_time_100ns: adopt.parent_os_creation_time_100ns,
    })
}

async fn challenge_current_owned_watcher(
    request: &PalmistryLaunchRequest,
    original_deadline: Instant,
) -> Result<VerifiedWatcherChallenge, PalmistryLaunchError> {
    use interprocess::local_socket::traits::Stream as _;
    use std::io::{Read, Write};
    let deadline = (Instant::now() + READY_TIMEOUT).min(original_deadline);
    let adopt = validate_adopt_existing_shape(request)?;
    // Hold this ACTUAL v2 map through the exchange. Layout+nonce remain shape, not scope/session auth.
    let _ring = handshake_diag_ring::ring::DiagRingReaderV2::open(
        &request.ring,
        *request.launch_nonce.as_bytes(),
    )
    .map_err(|error| PalmistryLaunchError::bad_request_io("current-challenge-v2-ring", error))?;
    let identity = current_watcher_identity(request)?;
    let expected_verifier = decode_hex_array::<32>(&adopt.expected_public_verifier)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid admitted watcher verifier"))?;
    let transport = decode_hex_array::<32>(&request.transport_public_key)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid current watcher transport"))?;
    let mut challenge = [0; 32];
    getrandom::getrandom(&mut challenge).map_err(|_| {
        PalmistryLaunchError::unavailable("fresh watcher challenge entropy unavailable")
    })?;
    if challenge == [0; 32] {
        return Err(PalmistryLaunchError::unavailable(
            "fresh watcher challenge unusable",
        ));
    }
    let timed_out =
        || PalmistryLaunchError::unavailable("current watcher challenge deadline elapsed");
    let stream = loop {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        #[cfg(windows)]
        let attempt = {
            use interprocess::os::windows::named_pipe::{
                local_socket::Stream as WindowsStream, pipe_mode::Bytes, DuplexPipeStream,
            };
            let path = format!(r"\\.\pipe\{}", adopt.control_socket);
            DuplexPipeStream::<Bytes>::connect_by_path_with_wait_mode(
                path.as_str(),
                interprocess::ConnectWaitMode::Timeout(Duration::ZERO),
            )
            .map(|pipe| interprocess::local_socket::Stream::from(WindowsStream::from(pipe)))
        };
        #[cfg(not(windows))]
        let attempt = {
            use interprocess::local_socket::{GenericNamespaced, ToNsName};
            interprocess::local_socket::ConnectOptions::new()
                .name(
                    adopt
                        .control_socket
                        .as_str()
                        .to_ns_name::<GenericNamespaced>()
                        .map_err(|error| {
                            PalmistryLaunchError::bad_request_io(
                                "current-challenge-socket-name",
                                error,
                            )
                        })?,
                )
                .wait_mode(interprocess::ConnectWaitMode::Timeout(Duration::ZERO))
                .nonblocking_stream(true)
                .connect_sync()
        };
        match attempt {
            Ok(stream) => break stream,
            Err(_) => {
                tokio::time::sleep(
                    Duration::from_millis(2)
                        .min(deadline.saturating_duration_since(Instant::now())),
                )
                .await
            }
        }
    };
    struct OwnedChallenge(interprocess::local_socket::Stream);
    impl Drop for OwnedChallenge {
        fn drop(&mut self) {
            #[cfg(windows)]
            if let interprocess::local_socket::Stream::NamedPipe(pipe) = &self.0 {
                pipe.inner().assume_flushed();
            }
        }
    }
    let mut owned = OwnedChallenge(stream);
    owned.0.set_nonblocking(true).map_err(|error| {
        PalmistryLaunchError::bad_request_io("current-challenge-nonblocking", error)
    })?;
    let mut bytes = serde_json::to_vec(&CurrentWatcherChallenge::ProvenanceChallengeV1 {
        identity: identity.clone(),
        challenge,
        transport_public_key: transport,
    })
    .map_err(|_| PalmistryLaunchError::bad_request("current challenge serialization failed"))?;
    bytes.push(b'\n');
    let mut written = 0;
    while written < bytes.len() {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        match owned.0.write(&bytes[written..]) {
            Ok(0) => {
                return Err(PalmistryLaunchError::unavailable(
                    "current watcher challenge write closed",
                ))
            }
            Ok(count) => written += count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                tokio::time::sleep(
                    Duration::from_millis(2)
                        .min(deadline.saturating_duration_since(Instant::now())),
                )
                .await
            }
            Err(error) => {
                return Err(PalmistryLaunchError::bad_request_io(
                    "current-challenge-write",
                    error,
                ))
            }
        }
    }
    let mut reply = Vec::with_capacity(1024);
    loop {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        let mut byte = [0; 1];
        match owned.0.read(&mut byte) {
            Ok(0) => {
                return Err(PalmistryLaunchError::unavailable(
                    "current watcher challenge reply closed",
                ))
            }
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => {
                reply.push(byte[0]);
                if reply.len() > 16384 {
                    return Err(PalmistryLaunchError::bad_request(
                        "current watcher reply exceeds bound",
                    ));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                tokio::time::sleep(
                    Duration::from_millis(2)
                        .min(deadline.saturating_duration_since(Instant::now())),
                )
                .await
            }
            Err(error) => {
                return Err(PalmistryLaunchError::bad_request_io(
                    "current-challenge-read",
                    error,
                ))
            }
        }
    }
    verify_current_watcher_ready(&reply, &identity, expected_verifier, challenge, transport)?;
    Ok(VerifiedWatcherChallenge {
        signed_payload: current_watcher_challenge_bytes(&identity, challenge, transport)?,
        challenge_wire: bytes,
        reply,
        fresh_challenge: challenge,
        expected_verifier,
        transport_public_key: transport,
    })
}

fn validate_adopt_existing_request(
    request: &PalmistryLaunchRequest,
) -> Result<(), PalmistryLaunchError> {
    let adopt = validate_adopt_existing_shape(request)?;
    for path in [&request.ring, &adopt.watcher_executable] {
        if !fs::metadata(path)
            .map_err(|error| PalmistryLaunchError::bad_request_io("adopt-path-metadata", error))?
            .is_file()
            || is_symlink_or_reparse(path).map_err(|error| {
                PalmistryLaunchError::bad_request_io("adopt-path-redirection", error)
            })?
            || dunce::canonicalize(path).map_err(|error| {
                PalmistryLaunchError::bad_request_io("adopt-path-canonicalize", error)
            })? != *path
        {
            return Err(PalmistryLaunchError::bad_request(
                "adopt path is not a canonical regular file",
            ));
        }
    }
    // Reuse the ACTUAL shared v2 substrate. Header nonce/layout is shape, never session authentication.
    let _reader = handshake_diag_ring::ring::DiagRingReaderV2::open(
        &request.ring,
        *request.launch_nonce.as_bytes(),
    )
    .map_err(|error| PalmistryLaunchError::bad_request_io("adopt-v2-ring-open", error))?;
    Ok(())
}

fn validate_legacy_request(request: &PalmistryLaunchRequest) -> Result<(), PalmistryLaunchError> {
    if request.parent_pid == 0 || request.session_id.is_nil() || request.launch_nonce.is_nil() {
        return Err(PalmistryLaunchError::bad_request(
            "parent_pid must be non-zero",
        ));
    }
    decode_hex_array::<32>(&request.transport_public_key)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid transport public key"))?;
    for path in [
        &request.ring,
        &request.survivor_dir,
        &request.panic_signal,
        &request.panic_ack,
        &request.shutdown_signal,
        &request.ready_signal,
    ] {
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(PalmistryLaunchError::bad_request(
                "Palmistry paths must be absolute and contain no parent traversal",
            ));
        }
    }
    let root = request
        .ring
        .parent()
        .ok_or_else(|| PalmistryLaunchError::bad_request("ring has no parent"))?;
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| PalmistryLaunchError::bad_request_io("root-canonicalize", error))?;
    let canonical_expected = fs::canonicalize(diagnostics_root()).map_err(|error| {
        PalmistryLaunchError::bad_request_io("expected-root-canonicalize", error)
    })?;
    if canonical_root != canonical_expected
        || is_symlink_or_reparse(root).map_err(|error| {
            PalmistryLaunchError::bad_request_io("root-reparse-inspection", error)
        })?
    {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry diagnostics root is not the canonical owned diagnostics root",
        ));
    }
    let session = request.session_id.to_string();
    let expected = [
        (&request.ring, format!("ring-{session}.bin")),
        (
            &request.panic_signal,
            format!("panic-{session}.signal.json"),
        ),
        (&request.panic_ack, format!("panic-{session}.ack")),
        (
            &request.shutdown_signal,
            format!("shutdown-{session}.signal"),
        ),
        (&request.ready_signal, format!("ready-{session}.json")),
    ];
    for (path, file_name) in expected {
        if path.parent() != Some(root)
            || path.file_name().and_then(|value| value.to_str()) != Some(file_name.as_str())
        {
            return Err(PalmistryLaunchError::bad_request(
                "Palmistry paths do not match the session-scoped diagnostics root",
            ));
        }
    }
    let ring_is_file = fs::metadata(&request.ring)
        .map_err(|error| PalmistryLaunchError::bad_request_io("ring-metadata", error))?
        .is_file();
    if request.survivor_dir != root.join("survivors") || !ring_is_file {
        return Err(PalmistryLaunchError::bad_request(
            "survivor directory or diagnostics ring is invalid",
        ));
    }
    if fs::canonicalize(&request.survivor_dir).map_err(|error| {
        PalmistryLaunchError::bad_request_io("survivor-directory-canonicalize", error)
    })? != canonical_root.join("survivors")
        || is_symlink_or_reparse(&request.survivor_dir).map_err(|error| {
            PalmistryLaunchError::bad_request_io("survivor-directory-reparse-inspection", error)
        })?
        || is_symlink_or_reparse(&request.ring).map_err(|error| {
            PalmistryLaunchError::bad_request_io("ring-reparse-inspection", error)
        })?
    {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry paths may not use symlink or reparse redirection",
        ));
    }
    for path in [
        &request.panic_signal,
        &request.panic_ack,
        &request.shutdown_signal,
        &request.ready_signal,
    ] {
        if path.try_exists().map_err(|error| {
            PalmistryLaunchError::bad_request_io("signal-existence-check", error)
        })? && is_symlink_or_reparse(path).map_err(|error| {
            PalmistryLaunchError::bad_request_io("signal-reparse-inspection", error)
        })? {
            return Err(PalmistryLaunchError::bad_request(
                "Palmistry signal path may not be a symlink or reparse point",
            ));
        }
    }
    let snapshot = read_ring_snapshot(&request.ring)?;
    if snapshot.session_id != request.session_id
        || snapshot.launch_nonce != request.launch_nonce
        || snapshot.process_id != request.parent_pid
        || snapshot.schema_id != "hsk.internal_diagnostics.snapshot@1"
        || snapshot.ring_version != 1
    {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry ring identity does not match the authenticated launch",
        ));
    }
    if request.ready_signal.try_exists().map_err(|error| {
        PalmistryLaunchError::bad_request_io("ready-signal-existence-check", error)
    })? {
        fs::remove_file(&request.ready_signal).map_err(|error| {
            PalmistryLaunchError::bad_request_io("stale-ready-signal-removal", error)
        })?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct RingSnapshotIdentity {
    schema_id: String,
    ring_version: u32,
    session_id: Uuid,
    launch_nonce: Uuid,
    process_id: u32,
    heartbeat_counter: u64,
    heartbeat_unix_ms: u64,
}

fn read_ring_snapshot(path: &Path) -> Result<RingSnapshotIdentity, PalmistryLaunchError> {
    const HEADER: usize = 128;
    const SLOT: usize = 128 * 1024;
    const TOTAL: usize = HEADER + SLOT * 2;
    let bytes =
        fs::read(path).map_err(|error| PalmistryLaunchError::bad_request_io("ring-read", error))?;
    if bytes.len() != TOTAL || &bytes[..8] != b"HSKIDG01" {
        return Err(PalmistryLaunchError::bad_request(
            "invalid diagnostics ring",
        ));
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let active = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let generation = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    if version != 1 || active > 1 || generation == 0 {
        return Err(PalmistryLaunchError::bad_request(
            "invalid diagnostics ring header",
        ));
    }
    let offset = HEADER + active * SLOT;
    let slot_generation = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
    let len = u32::from_le_bytes(bytes[offset + 8..offset + 12].try_into().unwrap()) as usize;
    if slot_generation != generation || len > SLOT - 44 {
        return Err(PalmistryLaunchError::bad_request(
            "unstable diagnostics ring slot",
        ));
    }
    let payload = &bytes[offset + 44..offset + 44 + len];
    if Sha256::digest(payload).as_slice() != &bytes[offset + 12..offset + 44] {
        return Err(PalmistryLaunchError::bad_request(
            "diagnostics ring hash mismatch",
        ));
    }
    serde_json::from_slice(payload).map_err(|e| PalmistryLaunchError::bad_request(e.to_string()))
}

fn diagnostics_root() -> PathBuf {
    if let Some(path) = std::env::var_os("HANDSHAKE_DIAGNOSTICS_DIR") {
        return PathBuf::from(path);
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("Handshake").join("diagnostics");
    }
    std::env::temp_dir().join("handshake").join("diagnostics")
}

fn is_symlink_or_reparse(path: &Path) -> std::io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(true);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        return Ok(metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0);
    }
    #[cfg(not(target_os = "windows"))]
    Ok(false)
}

/// Writes the mirror of a receipt unless the recorder already holds it, and says whether the
/// recorder holds exactly this event now. A recorder that cannot list is still asked to write.
async fn mirror_argus_receipt(
    recorder: &dyn FlightRecorder,
    filter: EventFilter,
    event: FlightRecorderEvent,
) -> bool {
    let events = match recorder.list_events(filter.clone()).await {
        Ok(events) if !events.is_empty() => Ok(events),
        _ => {
            // A concurrent writer can win the insert, so confirm what the recorder stored.
            let _ = recorder.record_event(event.clone()).await;
            recorder.list_events(filter).await
        }
    };
    events.is_ok_and(|events| {
        let [stored] = events.as_slice() else {
            return false;
        };
        stored.event_id == event.event_id
            && stored.trace_id == event.trace_id
            && stored.event_type == event.event_type
            && stored.actor == event.actor
            && stored.actor_id == event.actor_id
            && stored.wsids == event.wsids
            && stored.payload == event.payload
    })
}

async fn record_argus_receipt(
    State(state): State<PalmistryLaunchState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<ArgusActionReceiptRequest>,
) -> Result<Json<ArgusActionDurabilityReceipt>, PalmistryLaunchError> {
    validate_argus_receipt(&request)?;
    let channel = crate::api::stage::capture_channel_binding(&headers)
        .map_err(|_| PalmistryLaunchError::receipt_authentication_required())?;
    let token = headers.get("x-hsk-session-token").and_then(|value| value.to_str().ok())
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(PalmistryLaunchError::receipt_authentication_required)?;
    let context = state.receipt_storage.authenticate_local_session(token, &channel.binding_hash)
        .await.map_err(|error| {
            if crate::api::authority::login_refused(&error) {
                return PalmistryLaunchError::receipt_authentication_required();
            }
            crate::api::authority::store_refusal_or_fault("argus_receipt.login", &error);
            PalmistryLaunchError::receipt_store_failed()
        })?;
    let scope = &state.receipt_scope;
    if context.identity.account_id != scope.owner_account_id.to_string()
        || context.identity.principal_id != scope.actor_principal_id.to_string()
        || context.identity.access_space_id != scope.access_space_id.to_string()
        || context.session_id != scope.authenticated_session_id.to_string()
    {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    if !context.delegated_capabilities.iter().any(|capability| capability == "fr.ingest.native_editor") {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    use crate::storage::surreal::resource_authority::{AuthorizationRequest, RecordUserScope, ResourceAction, ResourceKind};
    let decision = state.receipt_storage.authorize_protected_resource(AuthorizationRequest {
        session_token: token.to_owned(), channel_binding_hash: Some(channel.binding_hash.clone()),
        capability_id: "fr.ingest.native_editor".to_owned(), resource_kind: ResourceKind::FlightRecorder,
        external_resource_id: scope.workspace_id.to_string(), action: ResourceAction::Create,
    }).await.map_err(|error| {
        let (status, _) = crate::api::authority::store_refusal_or_fault("argus_receipt.rights", &error);
        if status.is_server_error() {
            PalmistryLaunchError::receipt_store_failed()
        } else {
            PalmistryLaunchError::receipt_permission_denied()
        }
    })?;
    if !state.receipt_capability_registry.as_ref().is_some_and(|registry|
        registry.profile_can(&decision.capability_profile_id, "fr.ingest.native_editor").unwrap_or(false)) {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    let authority = RecordUserScope {
        grant_id: Some(decision.grant_id), workspace_id: Some(scope.workspace_id.to_string()),
        session_token: token.to_owned(), channel_binding_hash: Some(channel.binding_hash),
        resource_id: decision.resource_id, session_id: decision.session_id,
        capability_id: "fr.ingest.native_editor".to_owned(), action: ResourceAction::Create,
    };
    let flight_recorder_event_id = argus_action_uuid(&request.action_id)?;
    let signing_secret = {
        let active = state
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(LaunchSlot::Active { signing_secret, .. }) =
            active.get(&request.diagnostics_session_id)
        else {
            return Err(PalmistryLaunchError::bad_request(
                "Argus receipt is not bound to an active diagnostics session",
            ));
        };
        signing_secret.clone()
    };
    verify_argus_proof(&request, signing_secret.as_bytes())?;
    let mut payload = json!({
        "kind": "argus_action_receipt",
        "action_id": request.action_id,
        "action": request.action,
        "connection_id": request.connection_id,
        "agent_id": request.agent_id,
        "agent_label": request.agent_label,
        "diagnostics_session_id": request.diagnostics_session_id,
        "window_id": request.window_id,
        "author_id": request.author_id,
        "before_revision": request.before_revision,
        "after_revision": request.after_revision,
        "status": request.status,
        "authority_source": "embedded_surrealdb_kernel_event_ledger",
    });
    scope.stamp_json_object(&mut payload)
        .map_err(|_| PalmistryLaunchError::bad_request("Argus receipt scope is invalid"))?;
    let kernel_event = NewKernelEvent::builder(
        format!("argus:{}", request.connection_id),
        format!("argus:{}", request.connection_id),
        KernelEventType::ToolResultRecorded,
        match context.actor_kind.as_str() {
            "operator" => KernelActor::Operator(context.actor_id.clone()),
            "toolgate" => KernelActor::ToolGate(context.actor_id.clone()),
            _ => return Err(PalmistryLaunchError::bad_request("Argus receipt actor is unsupported")),
        },
    )
    .aggregate("argus_action", request.action_id.clone())
    .idempotency_key(format!(
        "argus-action-receipt:{}:{}",
        request.diagnostics_session_id, request.action_id
    ))
    .correlation_id(request.action_id.clone())
    .source_component("handshake_native_argus")
    .payload(payload.clone())
    .build()
    .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    let mut mirror_payload = json!({
        "diagnostic_id": "argus.action_receipt",
        "type": "argus.action_receipt",
        "receipt": payload,
    });
    scope.stamp_json_object(&mut mirror_payload)
        .map_err(|_| PalmistryLaunchError::bad_request("Argus receipt scope is invalid"))?;
    let event_ledger_event_id = state
        .palmistry_store
        .append_kernel_event(kernel_event, authority, flight_recorder_event_id)
        .await
        .map_err(|error| {
            PalmistryLaunchError::unavailable(format!(
                "Argus EventLedger receipt append failed: {error}"
            ))
        })?;
    mirror_payload["event_ledger_event_id"] = json!(&event_ledger_event_id);
    let workspace_id = scope.workspace_id.as_str().to_owned();
    let mut flight_event = FlightRecorderEvent::new(
        FlightRecorderEventType::Diagnostic,
        FlightRecorderActor::Agent,
        request.diagnostics_session_id,
        mirror_payload,
    )
    .with_actor_id(request.agent_id)
    .with_wsids(vec![workspace_id.clone()]);
    flight_event.event_id = flight_recorder_event_id;
    flight_event.normalize_payload();

    use crate::swarm_orchestration::resource_scope::ResourceScopeQuery;
    let mirror_filter = EventFilter {
        event_id: Some(flight_recorder_event_id),
        wsid: Some(workspace_id),
        resource_scope: Some(
            ResourceScopeQuery::for_owner(scope.owner_account_id)
                .within_workspace(scope.workspace_id.clone()),
        ),
        ..EventFilter::default()
    };
    let flight_recorder_mirrored =
        mirror_argus_receipt(state.recorder.as_ref(), mirror_filter, flight_event).await;
    Ok(Json(ArgusActionDurabilityReceipt {
        event_ledger_event_id,
        flight_recorder_event_id: flight_recorder_mirrored.then_some(flight_recorder_event_id),
        flight_recorder_mirrored,
        durable: true,
    }))
}

fn argus_proof_bytes(request: &ArgusActionReceiptRequest) -> Vec<u8> {
    let mut bytes = Vec::new();
    for value in [
        request.diagnostics_session_id.to_string(),
        request.action_id.clone(),
        request.action.clone(),
        request.connection_id.clone(),
        request.agent_id.clone(),
        request.agent_label.clone(),
        request.window_id.clone(),
        request.author_id.clone(),
        request.before_revision.to_string(),
        request
            .after_revision
            .map(|value| value.to_string())
            .unwrap_or_default(),
        request.status.clone(),
    ] {
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    bytes
}

fn verify_argus_proof(
    request: &ArgusActionReceiptRequest,
    signing_secret: &[u8],
) -> Result<(), PalmistryLaunchError> {
    let proof = hex::decode(&request.proof)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid Argus receipt proof"))?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_secret)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid Argus proof key"))?;
    mac.update(&argus_proof_bytes(request));
    mac.verify_slice(&proof)
        .map_err(|_| PalmistryLaunchError::bad_request("Argus receipt proof mismatch"))
}

fn validate_argus_receipt(request: &ArgusActionReceiptRequest) -> Result<(), PalmistryLaunchError> {
    fn bounded_identifier(value: &str, max: usize) -> bool {
        !value.is_empty()
            && value.len() <= max
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':')
            })
    }
    fn bounded_graphic(value: &str, max: usize) -> bool {
        !value.is_empty() && value.len() <= max && value.bytes().all(|byte| byte.is_ascii_graphic())
    }
    if !bounded_identifier(&request.action_id, 96)
        || !matches!(
            request.action.as_str(),
            "argus.click" | "argus.set_value" | "argus.show_context_menu"
        )
        || !bounded_identifier(&request.connection_id, 96)
        || request.diagnostics_session_id.is_nil()
        || !bounded_identifier(&request.agent_id, 96)
        || !bounded_graphic(&request.agent_label, 96)
        || !bounded_graphic(&request.window_id, 96)
        || !bounded_graphic(&request.author_id, 256)
        || !matches!(request.status.as_str(), "applied" | "failed")
        || (request.status == "applied"
            && !request
                .after_revision
                .is_some_and(|revision| revision > request.before_revision))
        || request
            .after_revision
            .is_some_and(|revision| revision < request.before_revision)
        || request.proof.len() != 64
        || !request.proof.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(PalmistryLaunchError::bad_request(
            "invalid sanitized Argus action receipt",
        ));
    }
    argus_action_uuid(&request.action_id)?;
    Ok(())
}

fn argus_action_uuid(action_id: &str) -> Result<Uuid, PalmistryLaunchError> {
    action_id
        .strip_prefix("argus-action-")
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| PalmistryLaunchError::bad_request("invalid Argus action UUID"))
}

/// The signed-in owner's right on the workspace for one kind of work on a run, read anew at each call.
async fn observation_rights(
    state: &PalmistryLaunchState,
    authentication: &AdoptionCallerAuthentication,
    capability: &str,
    action: crate::storage::surreal::resource_authority::ResourceAction,
) -> Result<crate::storage::surreal::resource_authority::RecordUserScope, PalmistryLaunchError> {
    use crate::storage::surreal::resource_authority::{AuthorizationRequest, RecordUserScope, ResourceKind};
    let registry = state.receipt_capability_registry.as_ref()
        .ok_or_else(PalmistryLaunchError::receipt_permission_denied)?;
    let (token, channel) = (&authentication.token, &authentication.caller.channel);
    let workspace_id = state.receipt_scope.workspace_id.as_str();
    let decision = state.receipt_storage.authorize_profiled_resource(registry, AuthorizationRequest {
        session_token: token.clone(), channel_binding_hash: Some(channel.clone()),
        capability_id: capability.to_owned(), resource_kind: ResourceKind::Workspace,
        external_resource_id: workspace_id.to_owned(), action,
    }).await.map_err(adoption_authority_error)?;
    Ok(RecordUserScope {
        grant_id: Some(decision.grant_id), workspace_id: Some(workspace_id.to_owned()),
        session_token: token.clone(), channel_binding_hash: Some(channel.clone()),
        resource_id: decision.resource_id, session_id: decision.session_id,
        capability_id: capability.to_owned(), action,
    })
}

/// Runs work of the run store under one such right.
fn as_run_owner<T>(
    state: &PalmistryLaunchState,
    right: crate::storage::surreal::resource_authority::RecordUserScope,
    work: impl std::future::Future<Output = T>,
) -> impl std::future::Future<Output = T> {
    let subject = crate::storage::surreal::ModelLaneOperationSubject {
        kind: crate::storage::surreal::resource_authority::ResourceKind::Workspace,
        external_id: state.receipt_scope.workspace_id.as_str().to_owned(),
    };
    state.receipt_storage.with_record_user_scope(
        right, crate::storage::surreal::with_model_lane_subject(subject, work))
}

async fn record_model_lane_observation(
    State(state): State<PalmistryLaunchState>,
    headers: HeaderMap,
    Json(request): Json<DiagnosticObservationRequest>,
) -> Result<Json<serde_json::Value>, PalmistryLaunchError> {
    use crate::storage::surreal::resource_authority::ResourceAction;
    // The run is read and its two tiers are written as the signed-in owner of this installation.
    let authentication = adoption_credentials(&state, &headers).await?;
    let (caller, owner) = (&authentication.caller, &state.receipt_scope);
    if caller.account != owner.owner_account_id.to_string()
        || caller.principal != owner.actor_principal_id.to_string()
        || caller.space != owner.access_space_id.to_string()
        || caller.session != owner.authenticated_session_id.to_string()
    {
        return Err(PalmistryLaunchError::receipt_permission_denied());
    }
    let (launch, receipt, signing_secret, watcher_verifying_key) = {
        let active = state
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(LaunchSlot::Active {
            request: launch,
            receipt,
            signing_secret,
            watcher_verifying_key,
            ..
        }) = active.get(&request.diagnostics_session_id)
        else {
            return Err(PalmistryLaunchError::bad_request(
                "observation is not bound to an active diagnostics session",
            ));
        };
        (
            launch.clone(),
            receipt.clone(),
            signing_secret.clone(),
            *watcher_verifying_key,
        )
    };
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_secret.as_bytes())
        .map_err(|_| PalmistryLaunchError::bad_request("invalid observation proof key"))?;
    for value in [
        request.diagnostics_session_id.to_string(),
        request.behavior_id.clone(),
        request.run_id.clone(),
        request.lane_id.clone(),
        request.heartbeat_counter.to_string(),
    ] {
        mac.update(&(value.len() as u64).to_le_bytes());
        mac.update(value.as_bytes());
    }
    let proof = hex::decode(&request.proof)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid observation proof"))?;
    mac.verify_slice(&proof)
        .map_err(|_| PalmistryLaunchError::bad_request("observation proof mismatch"))?;

    if request.behavior_id != "HBR-INT-009" || request.heartbeat_counter == 0 {
        return Err(PalmistryLaunchError::bad_request(
            "invalid diagnostic behavior observation scope",
        ));
    }
    let now_unix_ms = current_unix_ms();
    let ring = read_ring_snapshot(&launch.ring)?;
    if ring.heartbeat_counter < request.heartbeat_counter
        || !timestamp_is_fresh(now_unix_ms, ring.heartbeat_unix_ms)
    {
        return Err(PalmistryLaunchError::bad_request(
            "native heartbeat has not reached the observation envelope",
        ));
    }
    let observation_path = launch
        .ring
        .parent()
        .ok_or_else(|| PalmistryLaunchError::bad_request("ring has no parent"))?
        .join(format!("observation-{}.json", launch.session_id));
    let observation: PalmistryObservationRecord = serde_json::from_slice(
        &fs::read(observation_path)
            .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?,
    )
    .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    verify_watcher_source_proof(
        &observation,
        &observation.source_proof,
        &watcher_verifying_key,
    )?;
    if observation.schema_id != "hsk.palmistry.observation@1"
        || observation.session_id != launch.session_id
        || observation.launch_nonce != launch.launch_nonce
        || observation.watcher_pid != receipt.os_pid
        || observation.watcher_creation_time_100ns != receipt.os_creation_time_100ns
        || observation.heartbeat_counter < request.heartbeat_counter
        || !timestamp_is_fresh(now_unix_ms, observation.observed_at_unix_ms)
    {
        return Err(PalmistryLaunchError::bad_request(
            "Palmistry readback does not match the native observation envelope",
        ));
    }
    let behavior_observation = observation
        .behavior_observations
        .iter()
        .find(|value| {
            value.mechanism == "model_lane_behavior_observation"
                && value.heartbeat_counter == request.heartbeat_counter
                && timestamp_is_fresh(now_unix_ms, value.observed_at_unix_ms)
        })
        .ok_or_else(|| {
            PalmistryLaunchError::bad_request(
                "Palmistry readback lacks the exact fresh behavior observation",
            )
        })?;
    verify_behavior_correlation(&request, behavior_observation, signing_secret.as_bytes())?;

    let read = observation_rights(&state, &authentication, "fs.read", ResourceAction::Read).await?;
    let write = observation_rights(&state, &authentication, "fs.write", ResourceAction::Create).await?;
    let replay = as_run_owner(&state, read, state.model_lane_store.replay_run(&request.run_id))
        .await
        .map_err(|error| PalmistryLaunchError::bad_request(error.to_string()))?;
    if !replay
        .lanes
        .iter()
        .any(|lane| lane.lane_id == request.lane_id)
    {
        return Err(PalmistryLaunchError::bad_request(
            "lane_id does not belong to the server-resolved run",
        ));
    }
    let requested_envelope = DiagnosticEnvelope {
        behavior_id: request.behavior_id.clone(),
        run_id: request.run_id.clone(),
        lane_id: request.lane_id.clone(),
        heartbeat_counter: request.heartbeat_counter,
        correlation_hmac: behavior_observation.correlation_hmac.clone(),
    };
    {
        let mut active = state
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(LaunchSlot::Active {
            diagnostic_envelopes,
            ..
        }) = active.get_mut(&request.diagnostics_session_id)
        else {
            return Err(PalmistryLaunchError::bad_request(
                "diagnostics session ended before scope registration",
            ));
        };
        if !diagnostic_envelopes.contains(&requested_envelope) {
            if diagnostic_envelopes.len() == 256 {
                diagnostic_envelopes.pop_front();
            }
            diagnostic_envelopes.push_back(requested_envelope);
        }
    }
    let work_packet_id = replay
        .run
        .work_packet_id
        .clone()
        .ok_or_else(|| PalmistryLaunchError::bad_request("run has no work_packet_id"))?;
    let micro_task_id = replay
        .run
        .micro_task_id
        .clone()
        .ok_or_else(|| PalmistryLaunchError::bad_request("run has no micro_task_id"))?;
    let task_board_id = replay
        .run
        .task_board_id
        .clone()
        .ok_or_else(|| PalmistryLaunchError::bad_request("run has no task_board_id"))?;
    let posture = as_run_owner(&state, write, async {
        for (tier, evidence_ref, producer) in [
            (
                ModelLaneDiagnosticTier::InternalDiagnostics,
                format!(
                    "internal-diagnostics://session/{}/heartbeat/{}",
                    launch.session_id, request.heartbeat_counter
                ),
                "native_ring",
            ),
            (
                ModelLaneDiagnosticTier::Palmistry,
                format!(
                    "palmistry-observation://session/{}/heartbeat/{}",
                    launch.session_id, request.heartbeat_counter
                ),
                "palmistry_watcher",
            ),
        ] {
            let tier_label = tier.as_str();
            state.model_lane_store.record_diagnostic_tier_status(NewModelLaneDiagnosticTierStatus {
                diagnostic_status_id: format!(
                    "diag-{}-{}-{tier_label}", request.run_id, request.lane_id
                ),
                behavior_id: request.behavior_id.clone(),
                run_id: request.run_id.clone(),
                tier,
                state: ModelLaneDiagnosticTierState::Wired,
                reason: format!("{producer} produced and read back the correlated observation"),
                evidence_ref,
                follow_up_ref: None,
                event_ledger_stream_id: replay.run.event_ledger_stream_id.clone(),
                work_packet_id: work_packet_id.clone(),
                micro_task_id: micro_task_id.clone(),
                task_board_id: task_board_id.clone(),
                owner_session: replay.run.owner_session.clone(),
                idempotency_key: format!(
                    "diagnostic-observation::{}::{}::{tier_label}",
                    request.run_id, request.lane_id
                ),
                diagnostic_payload: json!({"producer": producer, "run_id": request.run_id, "lane_id": request.lane_id, "diagnostics_session_id": launch.session_id, "heartbeat_counter": request.heartbeat_counter}),
            }).await?;
        }
        // These rows are readable to this login under the recording purpose only.
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::DiagnosticRecord,
            state.model_lane_store.validate_diagnostic_tier_posture(&request.run_id, &request.behavior_id),
        )
        .await
    })
    .await
    .map_err(|error| PalmistryLaunchError::unavailable(error.to_string()))?;
    Ok(Json(json!({"recorded": true, "posture": posture})))
}

fn verify_behavior_correlation(
    request: &DiagnosticObservationRequest,
    observation: &BehaviorObservationRecord,
    signing_secret: &[u8],
) -> Result<(), PalmistryLaunchError> {
    let proof = hex::decode(&observation.correlation_hmac).map_err(|_| {
        PalmistryLaunchError::bad_request("invalid behavior-observation correlation proof")
    })?;
    let mut bytes = Vec::new();
    for value in [
        request.behavior_id.clone(),
        request.run_id.clone(),
        request.lane_id.clone(),
        observation.heartbeat_counter.to_string(),
        observation.observed_at_unix_ms.to_string(),
    ] {
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_secret)
        .map_err(|_| PalmistryLaunchError::bad_request("invalid correlation proof key"))?;
    mac.update(&bytes);
    mac.verify_slice(&proof)
        .map_err(|_| PalmistryLaunchError::bad_request("behavior correlation proof mismatch"))
}

fn current_unix_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn timestamp_is_fresh(now_unix_ms: u64, observed_at_unix_ms: u64) -> bool {
    observed_at_unix_ms <= now_unix_ms.saturating_add(OBSERVATION_MAX_FUTURE_SKEW_MS)
        && now_unix_ms.saturating_sub(observed_at_unix_ms) <= OBSERVATION_MAX_AGE_MS
}

pub fn receipt_routes(state: PalmistryLaunchState) -> Router {
    Router::new()
        .route("/internal-diagnostics/argus/action-receipt", post(record_argus_receipt))
        .route("/internal-diagnostics/palmistry/start", post(connect_own_watcher))
        .route("/internal-diagnostics/palmistry/recover", post(recover_own_report))
        .route("/internal-diagnostics/model-lane/observe", post(record_model_lane_observation))
        .with_state(state)
}

pub fn routes(state: PalmistryLaunchState) -> Router {
    Router::new()
        .route("/internal-diagnostics/palmistry/start", post(launch))
        .route(
            "/internal-diagnostics/palmistry/recover",
            post(recover_survivor),
        )
        .route(
            "/internal-diagnostics/argus/action-receipt",
            post(record_argus_receipt),
        )
        .route(
            "/internal-diagnostics/model-lane/observe",
            post(record_model_lane_observation),
        )
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;

    fn valid_argus_receipt(action: &str) -> ArgusActionReceiptRequest {
        ArgusActionReceiptRequest {
            diagnostics_session_id: Uuid::now_v7(),
            action_id: format!("argus-action-{}", Uuid::now_v7()),
            action: action.to_owned(),
            connection_id: "mcp-connection-1".to_owned(),
            agent_id: "agent-a1b2c3d4".to_owned(),
            agent_label: "reviewer-lane-1".to_owned(),
            window_id: "main".to_owned(),
            author_id: "model-runtime.action.refresh".to_owned(),
            before_revision: 4,
            after_revision: Some(5),
            status: "applied".to_owned(),
            proof: "ab".repeat(32),
        }
    }

    #[test]
    fn request_validation_io_context_preserves_stage_kind_and_source_message() {
        let error = PalmistryLaunchError::bad_request_io(
            "ring-read",
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "access denied fixture",
            ),
        );

        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, "PALMISTRY_LAUNCH_INVALID");
        assert_eq!(
            error.detail,
            "Palmistry request validation stage `ring-read` failed (PermissionDenied): access denied fixture"
        );
    }

    #[test]
    fn observation_freshness_rejects_stale_and_far_future_timestamps() {
        let now = 10_000;
        assert!(timestamp_is_fresh(now, now));
        assert!(timestamp_is_fresh(
            now,
            now + OBSERVATION_MAX_FUTURE_SKEW_MS
        ));
        assert!(!timestamp_is_fresh(
            now,
            now + OBSERVATION_MAX_FUTURE_SKEW_MS + 1
        ));
        assert!(timestamp_is_fresh(now, now - OBSERVATION_MAX_AGE_MS));
        assert!(!timestamp_is_fresh(now, now - OBSERVATION_MAX_AGE_MS - 1));
    }

    #[test]
    fn watcher_ed25519_proof_rejects_tamper_and_wrong_key() {
        let signing_key = SigningKey::from_bytes(&[7_u8; 32]);
        let mut record = ReadyRecord {
            schema_id: "hsk.palmistry.ready@1".to_owned(),
            session_id: Uuid::now_v7(),
            launch_nonce: Uuid::now_v7(),
            parent_pid: 42,
            watcher_pid: 43,
            watcher_creation_time_100ns: 44,
            source_proof: String::new(),
        };
        // Sign the canonical form the verifier and the native watcher use: the record as a JSON
        // value with source_proof = "" (handshake_native/src/palmistry.rs), then serialized.
        let mut canonical_value = serde_json::to_value(&record).expect("ready record value");
        canonical_value["source_proof"] = serde_json::Value::String(String::new());
        let canonical = serde_json::to_vec(&canonical_value).expect("canonical ready record");
        record.source_proof = hex::encode(signing_key.sign(&canonical).to_bytes());
        assert!(verify_watcher_source_proof(
            &record,
            &record.source_proof,
            &signing_key.verifying_key().to_bytes()
        )
        .is_ok());

        let mut tampered = record.clone();
        tampered.parent_pid += 1;
        assert!(verify_watcher_source_proof(
            &tampered,
            &tampered.source_proof,
            &signing_key.verifying_key().to_bytes()
        )
        .is_err());
        let wrong_key = SigningKey::from_bytes(&[8_u8; 32]);
        assert!(verify_watcher_source_proof(
            &record,
            &record.source_proof,
            &wrong_key.verifying_key().to_bytes()
        )
        .is_err());
    }

    #[test]
    fn request_validation_rejects_cross_session_paths() {
        let session_id = Uuid::now_v7();
        let root = std::env::temp_dir().join("palmistry-api-validation");
        let request = PalmistryLaunchRequest {
            mode: PalmistryLaunchMode::Legacy,
            adoption_operation_id: None,
            adoption_intent: None,
            adopt_existing: None,
            session_id,
            launch_nonce: Uuid::now_v7(),
            parent_pid: 42,
            ring: root.join(format!("ring-{session_id}.bin")),
            survivor_dir: root.join("survivors"),
            panic_signal: root.join("panic-wrong.signal.json"),
            panic_ack: root.join(format!("panic-{session_id}.ack")),
            shutdown_signal: root.join(format!("shutdown-{session_id}.signal")),
            ready_signal: root.join(format!("ready-{session_id}.json")),
            transport_public_key: "11".repeat(32),
        };
        assert!(validate_request(&request).is_err());
    }

    #[test]
    fn exact_duplicate_identity_includes_nonce_pid_and_every_path() {
        let session_id = Uuid::now_v7();
        let root = PathBuf::from("C:/diagnostics");
        let request = PalmistryLaunchRequest {
            mode: PalmistryLaunchMode::Legacy,
            adoption_operation_id: None,
            adoption_intent: None,
            adopt_existing: None,
            session_id,
            launch_nonce: Uuid::now_v7(),
            parent_pid: 42,
            ring: root.join(format!("ring-{session_id}.bin")),
            survivor_dir: root.join("survivors"),
            panic_signal: root.join(format!("panic-{session_id}.signal.json")),
            panic_ack: root.join(format!("panic-{session_id}.ack")),
            shutdown_signal: root.join(format!("shutdown-{session_id}.signal")),
            ready_signal: root.join(format!("ready-{session_id}.json")),
            transport_public_key: "11".repeat(32),
        };
        assert!(same_launch_identity(&request, &request.clone()));
        let mut rotated_transport = request.clone();
        rotated_transport.transport_public_key = "22".repeat(32);
        assert!(same_launch_identity(&request, &rotated_transport));
        let mut wrong_nonce = request.clone();
        wrong_nonce.launch_nonce = Uuid::now_v7();
        assert!(!same_launch_identity(&request, &wrong_nonce));
        let mut wrong_pid = request.clone();
        wrong_pid.parent_pid += 1;
        assert!(!same_launch_identity(&request, &wrong_pid));
        let mut wrong_path = request.clone();
        wrong_path.ready_signal = root.join("other-ready.json");
        assert!(!same_launch_identity(&request, &wrong_path));
    }

    #[test]
    fn launch_response_serializes_only_authenticated_ciphertext_not_signing_secret() {
        let session_id = Uuid::now_v7();
        let launch_nonce = Uuid::now_v7();
        let client_secret = [3_u8; 32];
        let request = PalmistryLaunchRequest {
            mode: PalmistryLaunchMode::Legacy,
            adoption_operation_id: None,
            adoption_intent: None,
            adopt_existing: None,
            session_id,
            launch_nonce,
            parent_pid: 42,
            ring: PathBuf::from("C:/diagnostics/ring.bin"),
            survivor_dir: PathBuf::from("C:/diagnostics/survivors"),
            panic_signal: PathBuf::from("C:/diagnostics/panic.signal"),
            panic_ack: PathBuf::from("C:/diagnostics/panic.ack"),
            shutdown_signal: PathBuf::from("C:/diagnostics/shutdown.signal"),
            ready_signal: PathBuf::from("C:/diagnostics/ready.signal"),
            transport_public_key: hex::encode(
                MontgomeryPoint::mul_base_clamped(client_secret).as_bytes(),
            ),
        };
        let secret = SessionSigningSecret(Arc::new(Zeroizing::new([7_u8; 32])));
        let envelope = secret.seal_for_transport(&request).unwrap();
        let serialized = serde_json::to_string(&envelope).unwrap();
        assert!(!serialized.contains(&"07".repeat(32)));
        assert_eq!(envelope.ciphertext.len(), (32 + 16) * 2);
    }

    #[test]
    fn recovery_summary_is_a_strict_mechanical_allowlist() {
        let valid = RecoveredSurvivorSummary {
            record_id: Uuid::now_v7(),
            source_session_id: Uuid::now_v7(),
            kind: "unexpected_exit".to_owned(),
            observed_at_unix_ms: unix_ms_now(),
            parent_pid: 42,
            parent_exit_code: Some(0xC000_0005),
            heartbeat_stale_ms: None,
            os_hung_window_confirmed: false,
            minidump_status: "failed_after_exit".to_owned(),
            imported: false,
        };
        assert!(validate_summary(&valid).is_ok());
        let mut invalid = valid.clone();
        invalid.kind = "project_payload".to_owned();
        assert!(validate_summary(&invalid).is_err());
        assert_ne!(
            recovery_summary_digest(&valid),
            recovery_summary_digest(&invalid),
            "idempotency digest must bind every mechanical summary field"
        );
    }

    #[test]
    fn argus_receipt_is_a_strict_mechanical_allowlist() {
        let valid = valid_argus_receipt("argus.click");
        assert!(validate_argus_receipt(&valid).is_ok());
        let mut graphic_attribution = valid.clone();
        graphic_attribution.agent_id = "reviewer@lane/1".to_owned();
        assert!(validate_argus_receipt(&graphic_attribution).is_err());
        let mut injected = valid.clone();
        injected.author_id = "secret\nvalue".to_owned();
        assert!(validate_argus_receipt(&injected).is_err());
        let mut relabeled = valid.clone();
        relabeled.agent_label = "different-reviewer".to_owned();
        assert_ne!(
            argus_proof_bytes(&valid),
            argus_proof_bytes(&relabeled),
            "agent_label must be inside the authenticated receipt envelope"
        );
        let mut secret_field = serde_json::to_value(valid).expect("serialize receipt");
        secret_field["value"] = json!("canary-secret");
        assert!(serde_json::from_value::<ArgusActionReceiptRequest>(secret_field).is_err());
    }

    #[test]
    fn argus_receipt_accepts_durable_context_menu_action() {
        let context_menu = valid_argus_receipt("argus.show_context_menu");
        assert!(
            validate_argus_receipt(&context_menu).is_ok(),
            "the native canonical durable context-menu action must cross the Palmistry boundary"
        );
    }

    #[test]
    fn argus_receipt_rejects_unallowlisted_context_menu_lookalikes() {
        for action in [
            "argus.context_menu",
            "argus.show-context-menu",
            "argus.show_context_menu\n",
        ] {
            let receipt = valid_argus_receipt(action);
            assert!(
                validate_argus_receipt(&receipt).is_err(),
                "unexpected durable action was accepted: {action:?}"
            );
        }
    }

    #[test]
    fn same_session_freeze_import_never_authorizes_watcher_shutdown() {
        let session_id = Uuid::now_v7();
        assert!(!source_shutdown_is_allowed(session_id, session_id));
        assert!(source_shutdown_is_allowed(Uuid::now_v7(), session_id));
    }

    #[test]
    fn detached_reattach_never_claims_an_attached_reaper() {
        assert!(source_has_attached_reaper(Some(
            WatcherLifecycleOwnership::AttachedReaper
        )));
        assert!(!source_has_attached_reaper(Some(
            WatcherLifecycleOwnership::DetachedReattached
        )));
        assert!(!source_has_attached_reaper(None));
    }

    #[test]
    fn detached_source_allows_guarded_reclaim_when_shutdown_signal_is_unavailable() {
        assert!(!source_allows_guarded_reclaim(Some(
            WatcherLifecycleOwnership::AttachedReaper
        )));
        assert!(source_allows_guarded_reclaim(Some(
            WatcherLifecycleOwnership::DetachedReattached
        )));
        assert!(source_allows_guarded_reclaim(None));
        assert!(!source_allows_guarded_reclaim(Some(WatcherLifecycleOwnership::Adopted)));
    }

    #[test]
    fn matching_active_slot_removal_requires_nonce_and_process_uuid() {
        let session_id = Uuid::now_v7();
        let launch_nonce = Uuid::now_v7();
        let process_uuid = Uuid::now_v7();
        let root = PathBuf::from("C:/diagnostics");
        let request = PalmistryLaunchRequest {
            mode: PalmistryLaunchMode::Legacy,
            adoption_operation_id: None,
            adoption_intent: None,
            adopt_existing: None,
            session_id,
            launch_nonce,
            parent_pid: 42,
            ring: root.join(format!("ring-{session_id}.bin")),
            survivor_dir: root.join("survivors"),
            panic_signal: root.join(format!("panic-{session_id}.signal.json")),
            panic_ack: root.join(format!("panic-{session_id}.ack")),
            shutdown_signal: root.join(format!("shutdown-{session_id}.signal")),
            ready_signal: root.join(format!("ready-{session_id}.json")),
            transport_public_key: "11".repeat(32),
        };
        let receipt = PalmistryLaunchReceipt {
            session_id,
            process_uuid,
            os_pid: 43,
            sandbox_adapter_id: "palmistry",
            ledger_start_durable: true,
            os_creation_time_100ns: 44,
        };
        let active = Arc::new(Mutex::new(HashMap::from([(
            session_id,
            LaunchSlot::Active {
                request,
                receipt,
                signing_secret: SessionSigningSecret(Arc::new(Zeroizing::new([7_u8; 32]))),
                watcher_verifying_key: [8_u8; 32],
                diagnostic_envelopes: std::collections::VecDeque::new(),
                lifecycle_ownership: WatcherLifecycleOwnership::DetachedReattached,
            },
        )])));

        assert!(!remove_matching_active_slot(
            &active,
            session_id,
            Uuid::now_v7(),
            process_uuid
        ));
        assert!(!remove_matching_active_slot(
            &active,
            session_id,
            launch_nonce,
            Uuid::now_v7()
        ));
        assert!(remove_matching_active_slot(
            &active,
            session_id,
            launch_nonce,
            process_uuid
        ));
        assert!(!active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(&session_id));
    }

    #[tokio::test]
    async fn cancelled_request_waiter_does_not_cancel_owned_launch_slot_cleanup() {
        let session_id = Uuid::now_v7();
        let launch_nonce = Uuid::now_v7();
        let root = PathBuf::from("C:/diagnostics");
        let request = PalmistryLaunchRequest {
            mode: PalmistryLaunchMode::Legacy,
            adoption_operation_id: None,
            adoption_intent: None,
            adopt_existing: None,
            session_id,
            launch_nonce,
            parent_pid: 42,
            ring: root.join(format!("ring-{session_id}.bin")),
            survivor_dir: root.join("survivors"),
            panic_signal: root.join(format!("panic-{session_id}.signal.json")),
            panic_ack: root.join(format!("panic-{session_id}.ack")),
            shutdown_signal: root.join(format!("shutdown-{session_id}.signal")),
            ready_signal: root.join(format!("ready-{session_id}.json")),
            transport_public_key: "11".repeat(32),
        };
        let active = Arc::new(Mutex::new(HashMap::from([(
            session_id,
            LaunchSlot::Launching(request.clone()),
        )])));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let transaction_active = Arc::clone(&active);
        let transaction_request = request.clone();
        let transaction = tokio::spawn(async move {
            let _slot_guard = LaunchingSlotGuard::new(transaction_active, transaction_request);
            let _ = started_tx.send(());
            let _ = finish_rx.await;
        });
        let waiter = tokio::spawn(async move {
            let _ = transaction.await;
        });
        started_rx.await.expect("owned transaction started");
        waiter.abort();
        let _ = waiter.await;
        finish_tx
            .send(())
            .expect("detached launch transaction remains alive");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !active
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .contains_key(&session_id)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("launching slot cleanup completed after waiter cancellation");
    }

    #[test]
    fn reaper_exit_removes_dead_cached_active_even_when_stop_is_not_durable() {
        let session_id = Uuid::now_v7();
        let launch_nonce = Uuid::now_v7();
        let process_uuid = Uuid::now_v7();
        let request = PalmistryLaunchRequest {
            mode: PalmistryLaunchMode::Legacy,
            adoption_operation_id: None,
            adoption_intent: None,
            adopt_existing: None,
            session_id,
            launch_nonce,
            parent_pid: 42,
            ring: PathBuf::from("C:/diagnostics/ring.bin"),
            survivor_dir: PathBuf::from("C:/diagnostics/survivors"),
            panic_signal: PathBuf::from("C:/diagnostics/panic.signal"),
            panic_ack: PathBuf::from("C:/diagnostics/panic.ack"),
            shutdown_signal: PathBuf::from("C:/diagnostics/shutdown.signal"),
            ready_signal: PathBuf::from("C:/diagnostics/ready.signal"),
            transport_public_key: "11".repeat(32),
        };
        let active = Arc::new(Mutex::new(HashMap::from([(
            session_id,
            LaunchSlot::Active {
                request,
                receipt: PalmistryLaunchReceipt {
                    session_id,
                    process_uuid,
                    os_pid: 43,
                    sandbox_adapter_id: PALMISTRY_WATCHER_ADAPTER_ID,
                    ledger_start_durable: true,
                    os_creation_time_100ns: 44,
                },
                signing_secret: SessionSigningSecret(Arc::new(Zeroizing::new([7_u8; 32]))),
                watcher_verifying_key: [8_u8; 32],
                diagnostic_envelopes: std::collections::VecDeque::new(),
                lifecycle_ownership: WatcherLifecycleOwnership::AttachedReaper,
            },
        )])));

        // The durable STOP result gates verifier retirement, not in-memory
        // liveness. A joined child must disappear from the exact Active cache.
        assert!(remove_matching_active_slot(
            &active,
            session_id,
            launch_nonce,
            process_uuid
        ));
        assert!(!active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(&session_id));
    }

    /// The backend has imported the report of an earlier watcher, but that watcher was not cleaned up. The next import
    /// of the same report reclaims its process, with one stored stop, and retires its verifier. The process is not a
    /// real one: the killer of this test only counts. The first import, which reads the report from the diagnostics
    /// folder, and the launch of a real watcher are not part of this test.
    #[cfg(feature = "surreal-test-support")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repeated_import_reclaims_the_recovered_watcher_once_and_retires_its_verifier() {
        use crate::flight_recorder::surreal::SurrealFlightRecorder;
        use crate::process_ledger::{
            drain_and_join_ledger_writer, KillError, LedgerBatcherConfig, LedgerDrainJoinOutcome, LedgerEvent,
            NoopOverflowSink, ProcessLedgerStore, ReclaimKillOperationStatus, ReclaimResourceScope, ScopedSandboxKill,
        };
        use crate::storage::surreal::{RowFilter, SurrealProcessLedgerStore};
        use crate::swarm_orchestration::resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution, OwnerAccountId,
            WorkspaceScopeRef,
        };
        use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;

        #[derive(Default)]
        struct CountingKill(Mutex<Vec<Uuid>>);
        #[async_trait::async_trait]
        impl ScopedSandboxKill for CountingKill {
            async fn kill(&self, _: &ReclaimResourceScope, process: Uuid, _: Uuid) -> Result<(), KillError> {
                self.0.lock().expect("killed processes").push(process);
                Ok(())
            }
            async fn kill_operation_status(&self, _: &ReclaimResourceScope, _: Uuid, _: Uuid)
                -> Result<ReclaimKillOperationStatus, KillError> {
                Ok(ReclaimKillOperationStatus::Succeeded)
            }
        }

        let isolated = IsolatedSurrealTestStore::create().await.expect("isolated watcher database");
        let storage = isolated.storage().clone();
        let folder = tempfile::tempdir_in(isolated.scope_path().parent().expect("owned test store root"))
            .expect("own diagnostics folder");
        let scope = ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::from_uuid(Uuid::now_v7()),
            actor_principal_id: ActorPrincipalId::from_uuid(Uuid::now_v7()),
            authenticated_session_id: AuthenticatedSessionRef::from_uuid(Uuid::now_v7()),
            access_space_id: AccessSpaceRef::from_uuid(Uuid::now_v7()),
            workspace_id: WorkspaceScopeRef::new("workspace-recovered-watcher").expect("workspace id"),
        };
        let processes = Arc::new(SurrealProcessLedgerStore::open(storage.clone()).await.expect("open the ProcessLedger"));
        let (ledger, writer) =
            LedgerBatcher::spawn(processes.clone(), Arc::new(NoopOverflowSink), LedgerBatcherConfig::default());
        let killer = Arc::new(CountingKill::default());
        let reclaim = Arc::new(ScopedReclaim::new(processes.clone(), killer.clone(), Arc::new(ledger.clone())));
        let recorder = Arc::new(SurrealFlightRecorder::new(storage.clone(), 7).expect("own test recorder"));
        let state = PalmistryLaunchState::new(ledger.clone(), recorder.clone(), storage.clone(), scope.clone(), reclaim);

        // The process and the verifier of the earlier watcher, as its launch stored them.
        let (source, source_nonce, process) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let start = ProcessStart::new(ProcessEngineKind::HelperSubprocess, "handshake-native", Some(OWNER_WP.to_owned()))
            .with_process_uuid(process)
            .with_os_pid(43)
            .with_parent_session_id(source.to_string())
            .with_sandbox_adapter_id(PALMISTRY_WATCHER_ADAPTER_ID)
            .with_sandbox_internal_id(process.to_string())
            .with_metadata_jsonb(json!({
                "executable_sha256": "11".repeat(32),
                "os_creation_time_100ns": 44,
                "owner_account_id": scope.owner_account_id.to_string(),
                "actor_principal_id": scope.actor_principal_id.to_string(),
                "authenticated_session_id": scope.authenticated_session_id.to_string(),
                "access_space_id": scope.access_space_id.to_string(),
                "workspace_id": scope.workspace_id.as_str(),
            }));
        processes.write_batch(vec![LedgerEvent::Start(start)]).await.expect("store the start of the watcher");
        let verifier = SurrealPalmistryVerifier {
            session_id: source,
            launch_nonce: source_nonce,
            parent_pid: 42,
            watcher_pid: 43,
            watcher_creation_time_100ns: 44,
            process_uuid: process,
            executable_sha256: "11".repeat(32),
            verifying_key_hex: "22".repeat(32),
        };
        state.palmistry_store.register(verifier.clone()).await.expect("store the verifier of the watcher");
        assert_eq!(state.palmistry_store.active_for_session(source).await.expect("read the verifier"), [verifier]);

        let root = folder.path();
        let slot = |session_id: Uuid, launch_nonce: Uuid, process_uuid: Uuid| LaunchSlot::Active {
            request: PalmistryLaunchRequest {
                mode: PalmistryLaunchMode::Legacy,
                adoption_operation_id: None,
                adoption_intent: None,
                adopt_existing: None,
                session_id,
                launch_nonce,
                parent_pid: 42,
                ring: root.join(format!("ring-{session_id}.bin")),
                survivor_dir: root.join("survivors"),
                panic_signal: root.join(format!("panic-{session_id}.signal.json")),
                panic_ack: root.join(format!("panic-{session_id}.ack")),
                shutdown_signal: root.join(format!("shutdown-{session_id}.signal")),
                ready_signal: root.join(format!("ready-{session_id}.json")),
                transport_public_key: "11".repeat(32),
            },
            receipt: PalmistryLaunchReceipt {
                session_id,
                process_uuid,
                os_pid: 43,
                sandbox_adapter_id: PALMISTRY_WATCHER_ADAPTER_ID,
                ledger_start_durable: true,
                os_creation_time_100ns: 44,
            },
            signing_secret: SessionSigningSecret(Arc::new(Zeroizing::new([7_u8; 32]))),
            watcher_verifying_key: [8_u8; 32],
            diagnostic_envelopes: std::collections::VecDeque::new(),
            lifecycle_ownership: WatcherLifecycleOwnership::DetachedReattached,
        };
        let (current, current_nonce) = (Uuid::now_v7(), Uuid::now_v7());
        state.active.lock().expect("active watchers").extend([
            (source, slot(source, source_nonce, process)),
            (current, slot(current, current_nonce, Uuid::now_v7())),
        ]);

        // The report and the event of its first import.
        let summary = RecoveredSurvivorSummary {
            record_id: Uuid::now_v7(),
            source_session_id: source,
            kind: "unexpected_exit".to_owned(),
            observed_at_unix_ms: unix_ms_now(),
            parent_pid: 42,
            parent_exit_code: Some(1),
            heartbeat_stale_ms: None,
            os_hung_window_confirmed: false,
            minidump_status: "not_requested".to_owned(),
            imported: false,
        };
        let (diagnostic, system) = (FlightRecorderEventType::Diagnostic, FlightRecorderActor::System);
        let mut imported = FlightRecorderEvent::new(diagnostic, system, source, json!({
            "diagnostic_id": "palmistry.survivor_recovered",
            "type": "palmistry.survivor_recovered",
            "record_id": summary.record_id,
            "kind": summary.kind,
            "observed_at_unix_ms": summary.observed_at_unix_ms,
            "parent_pid": summary.parent_pid,
            "parent_exit_code": summary.parent_exit_code,
            "heartbeat_stale_ms": summary.heartbeat_stale_ms,
            "os_hung_window_confirmed": summary.os_hung_window_confirmed,
            "minidump_status": summary.minidump_status,
            "source_launch_nonce": source_nonce,
            "source_process_uuid": process,
            "verified_recovery_summary_sha256": recovery_summary_digest(&summary),
        }))
        .with_actor_id("palmistry");
        imported.event_id = summary.record_id;
        recorder.record_event(imported).await.expect("record the first import");
        let mut request = PalmistryRecoverRequest {
            current_session_id: current, launch_nonce: current_nonce, summary, source_process_uuid: None,
            proof: String::new(),
        };
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&[7_u8; 32]).expect("proof key");
        mac.update(&recovery_proof_bytes(&request));
        request.proof = hex::encode(mac.finalize().into_bytes());

        let Json(answer) = recover_survivor(State(state.clone()), Json(request)).await.expect("import the report again");
        assert_eq!(answer, json!({ "imported": true, "idempotent": true, "cleanup_pending": false }));
        assert!(root.join(format!("shutdown-{source}.signal")).is_file(), "the watcher was first asked to stop");
        assert_eq!(*killer.0.lock().expect("killed processes"), [process], "the watcher process is reclaimed once");

        // Read as root: one stop with its reason, and no process other than this one.
        let inspector = storage.test_inspector();
        let events = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
        let field = |name: &str| events.field(name).expect("cataloged field");
        let stops = inspector.project(&events, &[field("event_type")], RowFilter::FieldEquals {
            field: field("aggregate_id"), value: process.to_string().as_str().into(),
        }).await.expect("read the process events").into_iter()
            .filter(|row| row.values["event_type"] == "PROCESS_STOP").count();
        assert_eq!(stops, 1, "one stop is stored");
        let lifecycle = inspector.table_selector("kernel_process_lifecycle").await.expect("select the processes");
        let columns = ["stop_reason", "stopped_at"].map(|name| lifecycle.field(name).expect("cataloged field"));
        let stored = inspector.project(&lifecycle, &columns, RowFilter::All).await.expect("read the process");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].values["stop_reason"], "reclaim");
        assert!(!stored[0].values["stopped_at"].is_null(), "{:?}", stored[0].values);

        assert!(state.palmistry_store.active_for_session(source).await.expect("read the verifier").is_empty(),
            "the verifier is retired");
        let left: Vec<Uuid> = state.active.lock().expect("active watchers").keys().copied().collect();
        assert_eq!(left, [current], "only the current watcher is left");

        drop(state);
        let flushed = drain_and_join_ledger_writer(&ledger, writer, Duration::from_secs(5)).await;
        assert!(matches!(flushed, LedgerDrainJoinOutcome::Flushed), "{flushed:?}");
        drop(ledger); drop(processes); drop(inspector); drop(storage);
        drop(folder);
        isolated.shutdown_and_cleanup().await.expect("remove the watcher database");
    }

    /// MT-172 contract slice S7: a watcher that never became ready gets a STOP only when its end
    /// is proven, and its verifier is retired only after that STOP is recorded. Until then a repeated
    /// launch refuses that watcher; one that was ready is taken up. This test process stands for the
    /// watcher. Its rows name the adapter as the lookup of the store spells it.
    #[cfg(feature = "surreal-test-support")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_an_unready_watcher_is_closed_only_with_a_proven_end() {
        use crate::flight_recorder::surreal::SurrealFlightRecorder;
        use crate::process_ledger::{
            drain_and_join_ledger_writer, KillError, LedgerBatcherConfig, LedgerDrainJoinOutcome, NoopOverflowSink,
            ReclaimKillOperationStatus, ReclaimResourceScope, ScopedSandboxKill,
        };
        use crate::storage::surreal::SurrealProcessLedgerStore;
        use crate::swarm_orchestration::resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution, OwnerAccountId,
            WorkspaceScopeRef,
        };
        use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;

        struct NoKill;
        #[async_trait::async_trait]
        impl ScopedSandboxKill for NoKill {
            async fn kill(&self, _: &ReclaimResourceScope, _: Uuid, _: Uuid) -> Result<(), KillError> {
                panic!("this test ends no process")
            }
            async fn kill_operation_status(&self, _: &ReclaimResourceScope, _: Uuid, _: Uuid)
                -> Result<ReclaimKillOperationStatus, KillError> {
                panic!("this test ends no process")
            }
        }

        let isolated = IsolatedSurrealTestStore::create().await.expect("isolated watcher database");
        let storage = isolated.storage().clone();
        let scope = ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::from_uuid(Uuid::now_v7()),
            actor_principal_id: ActorPrincipalId::from_uuid(Uuid::now_v7()),
            authenticated_session_id: AuthenticatedSessionRef::from_uuid(Uuid::now_v7()),
            access_space_id: AccessSpaceRef::from_uuid(Uuid::now_v7()),
            workspace_id: WorkspaceScopeRef::new("workspace-unready-watcher").expect("workspace id"),
        };
        let processes = Arc::new(SurrealProcessLedgerStore::open(storage.clone()).await.expect("open the ProcessLedger"));
        let (ledger, writer) =
            LedgerBatcher::spawn(processes.clone(), Arc::new(NoopOverflowSink), LedgerBatcherConfig::default());
        let reclaim = Arc::new(ScopedReclaim::new(processes.clone(), Arc::new(NoKill), Arc::new(ledger.clone())));
        let recorder = Arc::new(SurrealFlightRecorder::new(storage.clone(), 7).expect("own test recorder"));
        let state = PalmistryLaunchState::new(ledger.clone(), recorder, storage.clone(), scope.clone(), reclaim);
        let store = state.palmistry_store.clone();
        let watcher_pid = std::process::id();
        // Only Windows can read the creation time, so only there a watcher can be taken up again.
        let created = crate::sandbox::handshake_native::process_creation_time_100ns(watcher_pid).unwrap_or(44);
        let created = i64::try_from(created).expect("creation time");

        // `None` is a watcher that became ready: nothing closes its launch.
        for (case, ended, stop_permit_lost, closed) in [
            ("the end is not proven", Some(Err(std::io::Error::other("still running"))), false, false),
            ("the STOP is not recorded", Some(Ok(Some(1))), true, false),
            ("the end is proven", Some(Ok(Some(1))), false, true),
            ("the watcher was ready", None, true, false),
        ] {
            let ready = ended.is_none();
            let (session_id, launch_nonce, process_uuid) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
            let start =
                ProcessStart::new(ProcessEngineKind::HelperSubprocess, "handshake-native", Some(OWNER_WP.to_owned()))
                    .with_process_uuid(process_uuid)
                    .with_os_pid(watcher_pid)
                    .with_parent_session_id(session_id.to_string())
                    .with_sandbox_adapter_id(PALMISTRY_WATCHER_ADAPTER_ID)
                    .with_sandbox_internal_id(process_uuid.to_string())
                    .with_metadata_jsonb(json!({
                        "executable_sha256": "11".repeat(32),
                        "os_creation_time_100ns": created,
                        "owner_account_id": scope.owner_account_id.to_string(),
                        "actor_principal_id": scope.actor_principal_id.to_string(),
                        "authenticated_session_id": scope.authenticated_session_id.to_string(),
                        "access_space_id": scope.access_space_id.to_string(),
                        "workspace_id": scope.workspace_id.as_str(),
                    }));
            let reservation = ledger.try_reserve_lifecycles(1).expect("reserve").pop().expect("one reservation");
            let (lifecycle, durable_start) = reservation.begin_with_durable_ack(start).expect("begin the lifecycle");
            durable_start.wait(LEDGER_ACK_TIMEOUT).await.expect("the START is stored");
            store.register(SurrealPalmistryVerifier {
                session_id,
                launch_nonce,
                parent_pid: 42,
                watcher_pid: i64::from(watcher_pid),
                watcher_creation_time_100ns: created,
                process_uuid,
                executable_sha256: "11".repeat(32),
                verifying_key_hex: "22".repeat(32),
            }).await.expect("store the verifier");
            if stop_permit_lost {
                assert!(lifecycle.leave_open_for_reconciliation());
            }

            if let Some(ended) = ended {
                close_unready_launch(&state, &lifecycle, session_id, launch_nonce, ended).await;
            }
            drop(lifecycle);

            assert_eq!(store.stop_is_durable(process_uuid).await.expect("read the STOP"), closed, "{case}");
            let verifiers = store.active_for_session(session_id).await.expect("read the verifier");
            assert_eq!(verifiers.is_empty(), closed, "{case}: {verifiers:?}");

            let root = std::env::temp_dir();
            let repeated = reattach_durable_launch(&state, &PalmistryLaunchRequest {
                mode: PalmistryLaunchMode::Legacy,
                adoption_operation_id: None,
                adoption_intent: None,
                adopt_existing: None,
                session_id,
                launch_nonce,
                parent_pid: 42,
                ring: root.join("ring"),
                survivor_dir: root.join("survivors"),
                panic_signal: root.join("panic"),
                panic_ack: root.join("ack"),
                shutdown_signal: root.join("shutdown"),
                ready_signal: root.join("ready"),
                transport_public_key: "11".repeat(32),
            }).await;
            if closed {
                assert!(matches!(repeated, Ok(None)), "{case}: a new watcher may start");
            } else if !ready {
                let refusal = repeated.err().expect(case);
                assert_eq!(refusal.status, StatusCode::SERVICE_UNAVAILABLE, "{case}: {refusal}");
                assert!(refusal.detail.contains("never became ready"), "{case}: {refusal}");
            } else if cfg!(windows) {
                let (receipt, _) = repeated.expect(case).expect("the ready watcher is taken up");
                assert_eq!((receipt.process_uuid, receipt.os_pid), (process_uuid, watcher_pid), "{case}");
            }
            let taken_up = state.active.lock().expect("active watchers").contains_key(&session_id);
            assert_eq!(taken_up, ready && cfg!(windows), "{case}");
        }

        drop(state);
        let flushed = drain_and_join_ledger_writer(&ledger, writer, Duration::from_secs(5)).await;
        assert!(matches!(flushed, LedgerDrainJoinOutcome::Flushed), "{flushed:?}");
        drop(ledger); drop(processes); drop(store); drop(storage);
        isolated.shutdown_and_cleanup().await.expect("remove the watcher database");
    }

    #[test]
    fn survivor_timestamp_rejects_stale_and_future_signed_records() {
        let now = 2 * SURVIVOR_MAX_AGE_MS;
        assert!(survivor_timestamp_is_fresh(now, now));
        assert!(!survivor_timestamp_is_fresh(
            now,
            now - SURVIVOR_MAX_AGE_MS - 1
        ));
        assert!(!survivor_timestamp_is_fresh(
            now,
            now + SURVIVOR_MAX_FUTURE_SKEW_MS + 1
        ));
    }

    #[test]
    fn verifier_migration_has_real_up_down_up_shape() {
        let up = include_str!("../../migrations/0360_palmistry_durable_verifier.sql");
        let down = include_str!("../../migrations/0360_palmistry_durable_verifier.down.sql");
        assert!(up.contains("CREATE TABLE IF NOT EXISTS palmistry_durable_verifier"));
        assert!(up.contains("CREATE UNIQUE INDEX IF NOT EXISTS"));
        assert!(down.contains("DROP INDEX IF EXISTS"));
        assert!(down.contains("DROP TABLE IF EXISTS palmistry_durable_verifier"));
    }

    #[test]
    fn reaper_contract_has_no_tokio_blocking_wait_and_wait_errors_stay_open() {
        let source = include_str!("palmistry.rs");
        let forbidden = ["spawn", "blocking"].join("_");
        assert!(!source.contains(&forbidden));
        assert!(source.contains("let Ok(status) = result else"));
        assert!(source.contains("lifecycle.leave_open_for_reconciliation();"));
        assert!(source.contains("PalmistryLaunchAttempt::new(spawned)"));
        assert!(source.contains("remove_matching_active_slot("));
    }
}

#[cfg(test)]
mod adoption_wire_tests {
    use super::*;
    use crate::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
        OwnerAccountId, WorkspaceScopeRef,
    };
    pub(super) fn request() -> PalmistryLaunchRequest {
        let root = std::env::current_dir().unwrap();
        PalmistryLaunchRequest {
            mode: PalmistryLaunchMode::AdoptExisting,
            adoption_operation_id: None,
            adoption_intent: None,
            adopt_existing: Some(AdoptExistingWatcher {
                process_uuid: Uuid::from_u128(3),
                watcher_pid: 43,
                os_creation_time_100ns: 4,
                watcher_executable: root.join("palmistry.exe"),
                watcher_executable_sha256: "11".repeat(32),
                control_socket: "hsk-palm-owned-source-fixture".into(),
                expected_public_verifier: SigningKey::from_bytes(&[7; 32])
                    .verifying_key()
                    .to_bytes()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
                ring_version: 2,
                record_size: 120,
                original_challenge: "22".repeat(32),
                original_signature: "33".repeat(64),
                original_scope: ExactResourceScopeAttribution {
                    owner_account_id: OwnerAccountId::from_uuid(Uuid::from_u128(5)),
                    actor_principal_id: ActorPrincipalId::from_uuid(Uuid::from_u128(6)),
                    authenticated_session_id: AuthenticatedSessionRef::from_uuid(Uuid::from_u128(
                        7,
                    )),
                    access_space_id: AccessSpaceRef::from_uuid(Uuid::from_u128(8)),
                    workspace_id: WorkspaceScopeRef::new("workspace-source-fixture").unwrap(),
                },
                runtime_instance_schema_id: crate::process_ledger::EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.into(),
                runtime_instance_id: Uuid::from_u128(1),
                runtime_host_scope_id: "fixture-host".into(),
                runtime_lease_protocol: crate::process_ledger::EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.into(),
                runtime_lease_address: Ipv4Addr::LOCALHOST.into(),
                runtime_lease_port: 43210,
                parent_os_creation_time_100ns: 1,
            }),
            session_id: Uuid::from_u128(1),
            launch_nonce: Uuid::from_u128(2),
            parent_pid: 42,
            ring: root.join("current-v2.ring"),
            survivor_dir: root.join("survivors"),
            panic_signal: root.join("panic"),
            panic_ack: root.join("ack"),
            shutdown_signal: root.join("shutdown"),
            ready_signal: root.join("ready"),
            transport_public_key: "44".repeat(32),
        }
    }
    fn wire(request: &PalmistryLaunchRequest) -> serde_json::Value {
        let adopt = request.adopt_existing.as_ref().unwrap();
        serde_json::json!({"mode":"ADOPT_EXISTING","session_id":request.session_id,"launch_nonce":request.launch_nonce,"parent_pid":request.parent_pid,
            "ring":request.ring,"survivor_dir":request.survivor_dir,"panic_signal":request.panic_signal,"panic_ack":request.panic_ack,"shutdown_signal":request.shutdown_signal,"ready_signal":request.ready_signal,"transport_public_key":request.transport_public_key,
            "adopt_existing":{"process_uuid":adopt.process_uuid,"watcher_pid":adopt.watcher_pid,"os_creation_time_100ns":adopt.os_creation_time_100ns,"watcher_executable":adopt.watcher_executable,"watcher_executable_sha256":adopt.watcher_executable_sha256,"control_socket":adopt.control_socket,"expected_public_verifier":adopt.expected_public_verifier,"ring_version":adopt.ring_version,"record_size":adopt.record_size,"original_challenge":adopt.original_challenge,"original_signature":adopt.original_signature,"original_scope":adopt.original_scope,
                "runtime_instance_schema_id":adopt.runtime_instance_schema_id,
                "runtime_instance_id":adopt.runtime_instance_id,
                "runtime_host_scope_id":adopt.runtime_host_scope_id,
                "runtime_lease_protocol":adopt.runtime_lease_protocol,
                "runtime_lease_address":adopt.runtime_lease_address,
                "runtime_lease_port":adopt.runtime_lease_port,
                "parent_os_creation_time_100ns":adopt.parent_os_creation_time_100ns}})
    }
    #[test]
    fn fresh_current_challenge_requires_full_expected_identity_signature_and_transport() {
        use ed25519_dalek::Signer;
        let request = request();
        let adopt = request.adopt_existing.as_ref().unwrap();
        let identity = CurrentWatcherIdentity {
            protocol_version: 1,
            session_id: request.session_id,
            process_instance_id: adopt.process_uuid,
            parent_pid: request.parent_pid,
            watcher_pid: adopt.watcher_pid,
            ring_version: 2,
            record_size: 120,
            launch_nonce: *request.launch_nonce.as_bytes(),
            runtime_instance_schema_id: adopt.runtime_instance_schema_id.clone(),
            runtime_instance_id: adopt.runtime_instance_id,
            runtime_host_scope_id: adopt.runtime_host_scope_id.clone(),
            runtime_lease_protocol: adopt.runtime_lease_protocol.clone(),
            runtime_lease_address: adopt.runtime_lease_address,
            runtime_lease_port: adopt.runtime_lease_port,
            parent_os_creation_time_100ns: adopt.parent_os_creation_time_100ns,
        };
        let seed = Zeroizing::new([7; 32]);
        let key = SigningKey::from_bytes(&seed);
        let verifier = key.verifying_key().to_bytes();
        let challenge = [8; 32];
        let transport = [9; 32];
        let identity_json = serde_json::to_vec(&identity).unwrap();
        let mut expected = b"handshake-current-watcher-provenance-v1\0".to_vec();
        expected.extend_from_slice(&(identity_json.len() as u64).to_le_bytes());
        expected.extend_from_slice(&identity_json);
        expected.extend_from_slice(&challenge);
        expected.extend_from_slice(&transport);
        assert_eq!(
            current_watcher_challenge_bytes(&identity, challenge, transport).unwrap(),
            expected
        );
        let signature = key.sign(&expected).to_bytes();
        let reply = json!({"type":"ProvenanceReadyV1","identity":identity,"challenge":challenge,"transport_public_key":transport,"public_verifier":verifier,"signature":signature.to_vec()});
        let bytes = serde_json::to_vec(&reply).unwrap();
        assert!(
            verify_current_watcher_ready(&bytes, &identity, verifier, challenge, transport).is_ok()
        );
        assert!(
            verify_current_watcher_ready(&bytes, &identity, verifier, [10; 32], transport).is_err()
        );
        assert!(
            verify_current_watcher_ready(&bytes, &identity, [11; 32], challenge, transport)
                .is_err()
        );
        assert!(
            verify_current_watcher_ready(&bytes, &identity, verifier, challenge, [12; 32]).is_err()
        );
        for field in [
            "parent_pid",
            "watcher_pid",
            "protocol_version",
            "ring_version",
            "record_size",
        ] {
            let mut changed = reply.clone();
            changed["identity"][field] = json!(99);
            assert!(verify_current_watcher_ready(
                &serde_json::to_vec(&changed).unwrap(),
                &identity,
                verifier,
                challenge,
                transport
            )
            .is_err());
        }
        for field in ["session_id", "process_instance_id"] {
            let mut changed = reply.clone();
            changed["identity"][field] = json!(Uuid::from_u128(99));
            assert!(verify_current_watcher_ready(
                &serde_json::to_vec(&changed).unwrap(),
                &identity,
                verifier,
                challenge,
                transport
            )
            .is_err());
        }
        let mut changed = reply.clone();
        changed["identity"]["launch_nonce"] = json!(vec![99u8; 16]);
        assert!(verify_current_watcher_ready(
            &serde_json::to_vec(&changed).unwrap(),
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
        for size in [63, 65] {
            let mut changed = reply.clone();
            changed["signature"] = json!(vec![0; size]);
            assert!(verify_current_watcher_ready(
                &serde_json::to_vec(&changed).unwrap(),
                &identity,
                verifier,
                challenge,
                transport
            )
            .is_err());
        }
        let mut changed = reply.clone();
        changed["signature"] = json!(vec![0; 64]);
        assert!(verify_current_watcher_ready(
            &serde_json::to_vec(&changed).unwrap(),
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
        changed = reply.clone();
        changed["identity"]["extra"] = json!(1);
        assert!(verify_current_watcher_ready(
            &serde_json::to_vec(&changed).unwrap(),
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
        changed = reply.clone();
        changed["extra"] = json!(1);
        assert!(verify_current_watcher_ready(
            &serde_json::to_vec(&changed).unwrap(),
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
        assert!(verify_current_watcher_ready(
            br#"{"type":"Ack"}"#,
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
    }

    #[test]
    fn observed_os_facts_reject_pid_generation_parent_and_executable_drift() {
        // Component vectors only. They do not prove OS observation or canonical process ownership.
        let request = request();
        let adopt = request.adopt_existing.as_ref().unwrap();
        let mut facts = CurrentWatcherOsFacts {
            parent_pid: request.parent_pid,
            creation_time_100ns: adopt.os_creation_time_100ns,
            parent_creation_time_100ns: 1,
            executable: adopt.watcher_executable.clone(),
            executable_sha256: adopt.watcher_executable_sha256.clone(),
        };
        assert!(validate_current_watcher_os_facts(
            &request,
            &facts,
            &adopt.watcher_executable,
            &adopt.watcher_executable
        )
        .is_ok());
        facts.creation_time_100ns += 1;
        assert!(validate_current_watcher_os_facts(
            &request,
            &facts,
            &adopt.watcher_executable,
            &adopt.watcher_executable
        )
        .is_err());
        facts.creation_time_100ns = adopt.os_creation_time_100ns;
        facts.parent_pid += 1;
        assert!(validate_current_watcher_os_facts(
            &request,
            &facts,
            &adopt.watcher_executable,
            &adopt.watcher_executable
        )
        .is_err());
        facts.parent_pid = request.parent_pid;
        facts.parent_creation_time_100ns = facts.creation_time_100ns + 1;
        assert!(validate_current_watcher_os_facts(
            &request,
            &facts,
            &adopt.watcher_executable,
            &adopt.watcher_executable
        )
        .is_err());
        facts.parent_creation_time_100ns = 0;
        assert!(validate_current_watcher_os_facts(
            &request,
            &facts,
            &adopt.watcher_executable,
            &adopt.watcher_executable
        )
        .is_err());
        facts.parent_creation_time_100ns = 1;
        facts.executable_sha256 = "55".repeat(32);
        assert!(validate_current_watcher_os_facts(
            &request,
            &facts,
            &adopt.watcher_executable,
            &adopt.watcher_executable
        )
        .is_err());
        facts.executable_sha256 = adopt.watcher_executable_sha256.clone();
        facts.executable = facts.executable.with_file_name("foreign.exe");
        assert!(validate_current_watcher_os_facts(
            &request,
            &facts,
            &adopt.watcher_executable,
            &adopt.watcher_executable
        )
        .is_err());
    }
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn current_watcher_os_adoption_does_not_invent_unsupported_platform_facts() {
        assert!(observe_current_watcher_os_identity(&request()).is_err());
    }

    #[test]
    fn explicit_adopt_wire_is_closed_and_legacy_default_unchanged() {
        let request = request();
        let original = wire(&request);
        assert_eq!(
            serde_json::from_value::<PalmistryLaunchRequest>(original.clone()).unwrap(),
            request
        );
        let mut legacy = original.clone();
        legacy.as_object_mut().unwrap().remove("mode");
        legacy.as_object_mut().unwrap().remove("adopt_existing");
        let legacy = serde_json::from_value::<PalmistryLaunchRequest>(legacy).unwrap();
        assert_eq!(legacy.mode, PalmistryLaunchMode::Legacy);
        assert!(legacy.adopt_existing.is_none());
        let mut malformed = original.clone();
        malformed["mode"] = json!("AUTO");
        assert!(serde_json::from_value::<PalmistryLaunchRequest>(malformed).is_err());
        let mut malformed = original.clone();
        malformed["adopt_existing"]["unknown"] = json!(1);
        assert!(serde_json::from_value::<PalmistryLaunchRequest>(malformed).is_err());
        let mut malformed = original.clone();
        malformed["adopt_existing"]["original_scope"]["extra"] = json!(1);
        assert!(serde_json::from_value::<PalmistryLaunchRequest>(malformed).is_err());
        let mut malformed = original.clone();
        malformed["adopt_existing"]
            .as_object_mut()
            .unwrap()
            .remove("expected_public_verifier");
        assert!(serde_json::from_value::<PalmistryLaunchRequest>(malformed).is_err());
        let mut absent = request.clone();
        absent.adopt_existing = None;
        assert!(validate_request(&absent).is_err());
        let mut wrong_mode = request.clone();
        wrong_mode.mode = PalmistryLaunchMode::Legacy;
        assert!(validate_request(&wrong_mode).is_err());
    }
    #[test]
    fn adoption_duplicate_identity_binds_mode_full_original_identity_and_key() {
        let request = request();
        assert!(same_launch_identity(&request, &request.clone()));
        let mut changed = request.clone();
        changed.transport_public_key = "55".repeat(32);
        assert!(!same_launch_identity(&request, &changed));
        for field in [
            "process_uuid",
            "watcher_pid",
            "os_creation_time_100ns",
            "control_socket",
            "expected_public_verifier",
            "original_challenge",
            "original_signature",
            "ring_version",
            "record_size",
        ] {
            let mut value = wire(&request);
            match field {
                "process_uuid" => value["adopt_existing"][field] = json!(Uuid::from_u128(99)),
                "watcher_pid" | "os_creation_time_100ns" | "ring_version" | "record_size" => {
                    value["adopt_existing"][field] = json!(99)
                }
                _ => value["adopt_existing"][field] = json!("different"),
            }
            let changed: PalmistryLaunchRequest = serde_json::from_value(value).unwrap();
            assert!(!same_launch_identity(&request, &changed));
        }
        let mut changed = request.clone();
        changed
            .adopt_existing
            .as_mut()
            .unwrap()
            .original_scope
            .owner_account_id = OwnerAccountId::from_uuid(Uuid::from_u128(99));
        assert!(!same_launch_identity(&request, &changed));
    }
    #[test]
    fn malformed_adoption_shape_is_denied_before_ring_or_spawn() {
        let original = request();
        assert!(validate_adopt_existing_shape(&original).is_ok());
        for field in [
            "expected_public_verifier",
            "original_challenge",
            "original_signature",
            "watcher_executable_sha256",
        ] {
            let mut value = wire(&original);
            value["adopt_existing"][field] = json!("");
            let malformed: PalmistryLaunchRequest = serde_json::from_value(value).unwrap();
            assert!(validate_adopt_existing_shape(&malformed).is_err());
        }
        let mut malformed = original.clone();
        malformed.adopt_existing.as_mut().unwrap().ring_version = 1;
        assert!(validate_adopt_existing_shape(&malformed).is_err());
        malformed = original.clone();
        malformed.adopt_existing.as_mut().unwrap().process_uuid = Uuid::nil();
        assert!(validate_adopt_existing_shape(&malformed).is_err());
        malformed = original.clone();
        malformed
            .adopt_existing
            .as_mut()
            .unwrap()
            .original_scope
            .owner_account_id = OwnerAccountId::from_uuid(Uuid::nil());
        assert!(validate_adopt_existing_shape(&malformed).is_err());
        malformed = original.clone();
        malformed.adopt_existing.as_mut().unwrap().control_socket = "../foreign".into();
        assert!(validate_adopt_existing_shape(&malformed).is_err());
    }
}

#[cfg(test)]
mod argus_receipt_tests {
    use super::*;
    use crate::api::workspaces::tests::{
        break_rights_audit, break_stored_field, create_owned_test_workspace, forged_login,
        setup_state, workspace_test_principal, WorkspaceBindingFixture,
    };
    use crate::flight_recorder::RecorderError;
    use crate::process_ledger::{
        KillError, LedgerBatcherConfig, NoopOverflowSink, ReclaimKillOperationStatus,
        ReclaimResourceScope, ScopedSandboxKill,
    };
    use crate::storage::surreal::SurrealProcessLedgerStore;
    use crate::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
        OwnerAccountId, WorkspaceScopeRef,
    };

    struct NoKill;
    #[async_trait::async_trait]
    impl ScopedSandboxKill for NoKill {
        async fn kill(&self, _: &ReclaimResourceScope, _: Uuid, _: Uuid) -> Result<(), KillError> {
            Ok(())
        }
        async fn kill_operation_status(
            &self,
            _: &ReclaimResourceScope,
            _: Uuid,
            _: Uuid,
        ) -> Result<ReclaimKillOperationStatus, KillError> {
            Ok(ReclaimKillOperationStatus::Succeeded)
        }
    }

    /// Holds what it was given; its first `broken_lists` listings fail.
    #[derive(Default)]
    struct ListFaultRecorder {
        broken_lists: Mutex<usize>,
        stored: Mutex<Vec<FlightRecorderEvent>>,
    }
    #[async_trait::async_trait]
    impl FlightRecorder for ListFaultRecorder {
        async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
            self.stored.lock().expect("stored events").push(event);
            Ok(())
        }
        async fn enforce_retention(&self) -> Result<u64, RecorderError> {
            Ok(0)
        }
        async fn list_events(
            &self,
            _: EventFilter,
        ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
            let mut broken = self.broken_lists.lock().expect("broken listings");
            if *broken > 0 {
                *broken -= 1;
                return Err(RecorderError::SinkError("the listing is broken".to_owned()));
            }
            Ok(self.stored.lock().expect("stored events").clone())
        }
    }

    /// A recorder that cannot list still gets the event. Only a listing that shows it counts as
    /// mirrored, and an event that is already there is not written again.
    #[tokio::test]
    async fn a_failed_listing_does_not_stop_the_mirror_of_an_argus_receipt() {
        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::Diagnostic,
            FlightRecorderActor::Agent,
            Uuid::now_v7(),
            json!({"type": "argus.action_receipt"}),
        );
        for (broken_lists, mirrored) in [(0, true), (1, true), (2, false)] {
            let recorder = ListFaultRecorder {
                broken_lists: Mutex::new(broken_lists),
                ..ListFaultRecorder::default()
            };
            let answer =
                mirror_argus_receipt(&recorder, EventFilter::default(), event.clone()).await;
            assert_eq!(answer, mirrored, "{broken_lists} broken listings");
            assert_eq!(recorder.stored.lock().expect("stored events").len(), 1);
            assert!(mirror_argus_receipt(&recorder, EventFilter::default(), event.clone()).await);
            assert_eq!(recorder.stored.lock().expect("stored events").len(), 1);
        }
    }

    /// A fault of the store is a 500, a missing login stays 401 and a missing right 403.
    #[tokio::test]
    async fn an_argus_receipt_tells_a_store_fault_from_a_refusal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) =
            workspace_test_principal(&state, &binding, "argus-receipt-store-fault").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let scope = ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::from_uuid(Uuid::parse_str(&owner.identity.account_id)?),
            actor_principal_id: ActorPrincipalId::from_uuid(Uuid::parse_str(
                &owner.identity.principal_id,
            )?),
            authenticated_session_id: AuthenticatedSessionRef::from_uuid(Uuid::parse_str(
                &owner.session.session_id,
            )?),
            access_space_id: AccessSpaceRef::from_uuid(Uuid::parse_str(
                &owner.identity.access_space_id,
            )?),
            workspace_id: WorkspaceScopeRef::new(&workspace.id)?,
        };
        let processes = Arc::new(SurrealProcessLedgerStore::open(state.surreal.clone()).await?);
        let (ledger, writer) = LedgerBatcher::spawn(
            processes.clone(),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );
        let reclaim = Arc::new(ScopedReclaim::new(
            processes,
            Arc::new(NoKill),
            Arc::new(ledger.clone()),
        ));
        // Without a capability registry the last step of the rights check always refuses.
        let launch = PalmistryLaunchState::new(
            ledger,
            state.flight_recorder.clone(),
            state.surreal.clone(),
            scope,
            reclaim,
        );
        let ask = |headers: HeaderMap| {
            let launch = launch.clone();
            async move {
                let request = ArgusActionReceiptRequest {
                    diagnostics_session_id: Uuid::now_v7(),
                    action_id: format!("argus-action-{}", Uuid::now_v7()),
                    action: "argus.click".to_owned(),
                    connection_id: "mcp-connection-1".to_owned(),
                    agent_id: "agent-a1b2c3d4".to_owned(),
                    agent_label: "reviewer-lane-1".to_owned(),
                    window_id: "main".to_owned(),
                    author_id: "model-runtime.action.refresh".to_owned(),
                    before_revision: 4,
                    after_revision: Some(5),
                    status: "applied".to_owned(),
                    proof: "ab".repeat(32),
                };
                let error = record_argus_receipt(State(launch), headers, Json(request))
                    .await
                    .err()
                    .expect("no receipt is stored here");
                (error.status, error.code)
            }
        };
        let refused = (StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE");
        let failed = (StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        let no_login = (StatusCode::UNAUTHORIZED, "HSK-401-FR-SESSION");
        assert_eq!(ask(headers.clone()).await, refused);
        break_rights_audit(&state).await?;
        assert_eq!(ask(headers.clone()).await, failed);
        // The identity behind the login no longer decodes.
        let principal = &owner.identity.principal_id;
        break_stored_field(&state, "principals", "actor_id", "record::id(id)", principal).await?;
        assert_eq!(ask(headers.clone()).await, failed);
        assert_eq!(ask(forged_login(&headers)).await, no_login);
        writer.abort();
        Ok(())
    }
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
mod adoption_lock_tests {
    //! How long the adoption of a watcher holds the authority publication lock. While it is held, every logout and
    //! every revocation waits. No test here starts a watcher. The tests of the lock report the end of a transaction to
    //! the store; those of a registration bring it and the adoption to their commit, with an invented answer of the
    //! watcher.
    use super::*;
    use crate::flight_recorder::surreal::SurrealFlightRecorder;
    use crate::process_ledger::{
        KillError, LedgerBatcherConfig, NoopOverflowSink, ProcessLedgerError, ProcessRuntimeOwner,
        ReclaimKillOperationStatus, ReclaimResourceScope, ScopedSandboxKill,
    };
    use crate::storage::surreal::resource_authority::{
        ProvisionedIdentity, ResourceAction, ResourceGrantSpec, ResourceKind,
    };
    use crate::storage::surreal::{set_engine_fault, EngineFault, SurrealProcessLedgerStore};
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;
    use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;
    use ed25519_dalek::Signer;
    use surrealdb::types::SurrealValue;

    /// Far below the 300 s that a change of rights waits by default, far above what a free lock needs.
    const LIMIT: Duration = Duration::from_secs(20);
    const ADOPT: &str = "diagnostics.watcher.adopt_existing";
    const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;
    const WATCHER_STARTED: i64 = 1_700_000_000;
    /// The host in the START of a registered watcher comes from the ledger. The requests here name another one.
    const BACKEND_HOST: &str = "host-of-this-backend";

    struct NoKill;
    #[async_trait::async_trait]
    impl ScopedSandboxKill for NoKill {
        async fn kill(&self, _: &ReclaimResourceScope, _: Uuid, _: Uuid) -> Result<(), KillError> {
            panic!("this test ends no process")
        }
        async fn kill_operation_status(&self, _: &ReclaimResourceScope, _: Uuid, _: Uuid)
            -> Result<ReclaimKillOperationStatus, KillError> {
            panic!("this test ends no process")
        }
    }

    struct Case {
        isolated: IsolatedSurrealTestStore,
        fixture: AuthenticatedModelLaneFixture,
        storage: SurrealStorage,
        state: PalmistryLaunchState,
        writer: tokio::task::JoinHandle<Result<(), ProcessLedgerError>>,
    }

    fn person_of(login: &AuthenticatedModelLaneFixture) -> ProvisionedIdentity {
        ProvisionedIdentity {
            account_id: login.identity.account_id.clone(), principal_id: login.identity.principal_id.clone(),
            access_space_id: login.identity.access_space_id.clone(),
        }
    }

    /// One adoption that has begun: its own login, its own watcher and the right to adopt it.
    struct Operation {
        id: Uuid,
        session: String,
        grant: String,
        request: PalmistryLaunchRequest,
        authentication: AdoptionCallerAuthentication,
        owner: Arc<OwnedWatcherAdoption>,
    }

    impl Case {
        async fn open(label: &str) -> Self {
            let isolated = IsolatedSurrealTestStore::create().await.expect("isolated database");
            let fixture = AuthenticatedModelLaneFixture::create(isolated.storage(), label, &[ADOPT]).await
                .expect("signed-in operator with a workspace");
            let storage = isolated.storage().clone();
            let processes =
                Arc::new(SurrealProcessLedgerStore::open(storage.clone()).await.expect("open the ProcessLedger"));
            let (ledger, writer) =
                LedgerBatcher::spawn(processes.clone(), Arc::new(NoopOverflowSink), LedgerBatcherConfig::default());
            let ledger = ledger.with_runtime_owner(ProcessRuntimeOwner {
                runtime_instance_id: Uuid::now_v7(), host_scope_id: BACKEND_HOST.to_owned(),
                lease_schema_id: crate::process_ledger::EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
                lease_protocol: crate::process_ledger::EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
                lease_address: Ipv4Addr::LOCALHOST.to_string(), lease_port: 43_211,
            });
            let reclaim = Arc::new(ScopedReclaim::new(processes, Arc::new(NoKill), Arc::new(ledger.clone())));
            let recorder = Arc::new(SurrealFlightRecorder::new(storage.clone(), 7).expect("own test recorder"));
            let state = PalmistryLaunchState::new(
                ledger, recorder, storage.clone(), fixture.identity.exact.clone(), reclaim,
            ).with_capability_registry(fixture.capabilities.clone());
            Self { isolated, fixture, storage, state, writer }
        }

        async fn close(self) {
            let Self { mut isolated, fixture, storage, state, writer } = self;
            drop((fixture, storage, state));
            writer.abort();
            let _ = writer.await;
            isolated.cleanup().await.expect("remove the database");
        }

        async fn authentication(&self, login: &AuthenticatedModelLaneFixture) -> AdoptionCallerAuthentication {
            let (token, channel) = (&login.identity.session_token, &login.identity.channel_binding_hash);
            let context = self.storage.authenticate_local_session(token, channel).await.expect("signed in");
            AdoptionCallerAuthentication::new(token, channel, context)
        }

        /// The resource of a watcher and the right to adopt it, written as owner of the database: the functions of the
        /// store refuse both. The answer is their ids.
        async fn watcher_with_right(
            &self, person: &ProvisionedIdentity, workspace: &str, watcher: Uuid,
        ) -> (String, String) {
            let (resource, grant) = (Uuid::now_v7().to_string(), Uuid::now_v7().to_string());
            let (account, principal, space) = (&person.account_id, &person.principal_id, &person.access_space_id);
            self.admin(format!(
                "CREATE type::record('protected_resources', '{resource}') SET resource_kind = 'palmistry_watcher', \
                    external_resource_id = '{watcher}', owner_account_id = type::record('local_accounts', '{account}'), \
                    created_by_principal_id = type::record('principals', '{principal}'), \
                    access_space_id = type::record('access_spaces', '{space}'), \
                    parent_resource_id = type::record('protected_resources', '{workspace}'), schema_version = 1, \
                    lifecycle_state = 'active', policy_version = 1, classification = 'private', \
                    storage_locator_hash = crypto::sha256('palmistry_watcher:{watcher}'), \
                    created_at = time::now(), updated_at = time::now(); \
                 CREATE type::record('resource_grants', '{grant}') SET \
                    account_id = type::record('local_accounts', '{account}'), \
                    principal_id = type::record('principals', '{principal}'), \
                    access_space_id = type::record('access_spaces', '{space}'), \
                    resource_id = type::record('protected_resources', '{resource}'), actions = ['reconcile'], \
                    capability_ids = ['{ADOPT}'], delegation_chain = ['{principal}'], status = 'active', \
                    grant_version = 1, policy_version = math::max([ \
                        type::record('local_accounts', '{account}').policy_version, \
                        type::record('principals', '{principal}').policy_version, \
                        type::record('access_spaces', '{space}').policy_version, 1]), \
                    expires_at = NONE, revoked_at = NONE, created_at = time::now(), updated_at = time::now();"
            )).await;
            (resource, grant)
        }

        /// The rows of the watcher are written as owner of the database: the general functions of the store refuse them,
        /// and a registration needs a chosen work profile.
        async fn begin(&self) -> Operation {
            let login = self.fixture.another_login().await.expect("a login of the same person");
            let identity = &login.identity;
            let person = person_of(&login);
            let (id, watcher) = (Uuid::now_v7(), Uuid::now_v7());
            let workspace = self.storage.register_workspace_resource(&person, &identity.workspace_id).await
                .expect("the resource of the workspace").resource_id;
            let (_, grant) = self.watcher_with_right(&person, &workspace, watcher).await;

            let mut request = watcher_request(watcher);
            request.adoption_operation_id = Some(id);
            request.adoption_intent = Some(AdoptionIntent::Begin);
            request.adopt_existing.as_mut().expect("the watcher of the request").original_scope =
                identity.exact.clone();

            let authentication = self.authentication(&login).await;
            let authority = capture_adoption_authority(&self.state, &authentication, id, watcher).await
                .expect("this login may adopt this watcher");
            let owner = Arc::new(OwnedWatcherAdoption::begin(
                request.clone(), authentication.caller.clone(), authority,
                WatcherAdmissionBudget {
                    limit: Duration::from_secs(300),
                    credential_not_after: chrono::Utc::now() + chrono::Duration::hours(1),
                },
            ));
            self.state.adoption_operations.lock().unwrap().insert(id, Arc::clone(&owner));
            Operation { id, session: identity.session_id.clone(), grant, request, authentication, owner }
        }

        /// Brings the operation to the point where the store would run its transaction, with everything that holds the
        /// lock by then. The answer of the watcher is signed with its key; the operating system is not asked.
        async fn prepare(&self, operation: &Operation) -> Arc<PalmistryWatcherPreparedAdmission> {
            let (owner, request) = (&operation.owner, &operation.request);
            let adopt = validate_adopt_existing_shape(request).expect("a valid request");
            let authority = owner.holders.lock().unwrap().authority.clone().expect("the captured rights");
            let budget = owner.budget.lock().unwrap().take().expect("the budget of the operation");
            let expires_at = owner.original_utc + chrono::Duration::from_std(budget.limit).expect("limit");
            let authorization = self.storage.seal_palmistry_watcher_admission_authorization(&authority, expires_at)
                .await.expect("the rights are still valid");
            let deadline = WatcherAdmissionDeadline::capture_for_original_owner(
                &authorization, owner.original_monotonic, owner.original_utc, budget,
            ).expect("the deadline of the operation");
            let binding = Arc::new(NativeWatcherOwnerBinding {
                operation_id: operation.id, request: request.clone(), authority: Arc::clone(&authority),
                authorization: Arc::clone(&authorization), monotonic: deadline.monotonic(),
                expires_at: *deadline.expires_at(),
            });
            let recheck: Arc<dyn Fn() -> Result<(), String> + Send + Sync + 'static> = {
                let binding = Arc::clone(&binding);
                Arc::new(move || if Instant::now() < binding.monotonic { Ok(()) } else { Err("too late".to_owned()) })
            };
            {
                let mut holders = owner.holders.lock().unwrap();
                holders.binding = Some(binding);
                holders.recheck = Some(recheck);
            }

            #[cfg(target_os = "windows")]
            let file = || tempfile::tempfile().expect("a handle in place of the process");
            let observed = Arc::new(CurrentWatcherOsObservation {
                process_uuid: adopt.process_uuid, watcher_pid: adopt.watcher_pid,
                creation_time_100ns: adopt.os_creation_time_100ns,
                parent_creation_time_100ns: adopt.parent_os_creation_time_100ns,
                executable_sha256: adopt.watcher_executable_sha256.clone(),
                #[cfg(target_os = "windows")]
                process: file().into(),
                #[cfg(target_os = "windows")]
                parent: file().into(),
                #[cfg(target_os = "windows")]
                _pinned_executable: file(),
            });
            *owner.observed.lock().unwrap() = Some(Arc::clone(&observed));

            let key = SigningKey::from_bytes(&[7; 32]);
            let (verifier, challenge, transport) = (key.verifying_key().to_bytes(), [8_u8; 32], [0x44_u8; 32]);
            let wire = CurrentWatcherChallenge::ProvenanceChallengeV1 {
                identity: current_watcher_identity(request).expect("the identity of the watcher"),
                challenge, transport_public_key: transport,
            };
            let mut challenge_wire = serde_json::to_vec(&wire).expect("the question to the watcher");
            challenge_wire.push(b'\n');
            let identity = current_watcher_identity(request).expect("the identity of the watcher");
            let signed_payload =
                current_watcher_challenge_bytes(&identity, challenge, transport).expect("the signed bytes");
            let reply = serde_json::to_vec(&json!({
                "type": "ProvenanceReadyV1", "identity": identity, "challenge": challenge,
                "transport_public_key": transport, "public_verifier": verifier,
                "signature": key.sign(&signed_payload).to_bytes().to_vec(),
            })).expect("the answer of the watcher");
            let evidence = Arc::new(VerifiedWatcherChallenge {
                challenge_wire, reply, signed_payload, fresh_challenge: challenge,
                expected_verifier: verifier, transport_public_key: transport,
            });
            *owner.preparation.lock().unwrap() = AdoptionPreparation::Verified {
                _observed: observed, _evidence: Arc::clone(&evidence),
            };

            let (verifier, start) = original_watcher(request, verifier);
            let parent_creation_time_100ns =
                i64::try_from(adopt.parent_os_creation_time_100ns).expect("creation time of the parent");
            let signed_native_evidence = evidence.canonical_evidence(request).expect("the evidence");
            // The watcher of `begin` has no stored START, so an invented one stands in for it.
            let input = watcher_admission_input(
                &self.state, owner, &authority, verifier.clone(), parent_creation_time_100ns,
                signed_native_evidence.clone(),
            ).await.unwrap_or_else(|_| PalmistryWatcherAdoptionInput {
                verifier, original_start: start, parent_creation_time_100ns,
                custodian_registration_id: "adoption-lock-test".to_owned(), signed_native_evidence,
            });
            let witness = issue_native_watcher_adoption_witness(owner, &authorization, &deadline)
                .expect("the witness of the operation");
            let prepared = prepare_watcher_admission(authorization, input, witness, deadline)
                .expect("the prepared admission");
            owner.holders.lock().unwrap().prepared = Some(Arc::clone(&prepared));
            prepared
        }

        fn assert_held(&self, case: &str) {
            assert!(self.storage.authority_publication_lock_is_held(), "{case}: the lock is held");
        }

        /// Takes the right to adopt away and logs the login out, while the entry of the operation is still there.
        async fn assert_rights_can_end(&self, case: &str, operation: &Operation) {
            tokio::time::timeout(LIMIT, self.storage.revoke_grant(&operation.grant)).await
                .unwrap_or_else(|_| panic!("{case}: the revocation waits for the lock"))
                .unwrap_or_else(|error| panic!("{case}: the revocation: {error}"));
            tokio::time::timeout(LIMIT, self.storage.revoke_session(&operation.session)).await
                .unwrap_or_else(|_| panic!("{case}: the logout waits for the lock"))
                .unwrap_or_else(|error| panic!("{case}: the logout: {error}"));
            assert!(self.state.adoption_operations.lock().unwrap().contains_key(&operation.id),
                "{case}: the entry of the operation is still there");
        }

        async fn read(&self, operation: &Operation, authentication: &AdoptionCallerAuthentication)
            -> Result<StatusCode, (StatusCode, &'static str)> {
            let answer = tokio::time::timeout(LIMIT, read_owned_watcher_adoption(
                &self.state, &operation.request, authentication, Arc::clone(&operation.owner),
            )).await.expect("a read never waits for its own lock");
            answer.map(|response| response.status()).map_err(|error| (error.status, error.code))
        }
    }

    /// The watcher of a request as its registration would have stored it.
    fn original_watcher(
        request: &PalmistryLaunchRequest, verifying_key: [u8; 32],
    ) -> (SurrealPalmistryVerifier, ProcessStart) {
        let adopt = request.adopt_existing.as_ref().expect("the watcher of the request");
        let created = i64::try_from(adopt.os_creation_time_100ns).expect("creation time");
        let mut start =
            ProcessStart::new(ProcessEngineKind::HelperSubprocess, "handshake-native", Some(OWNER_WP.to_owned()))
                .with_process_uuid(adopt.process_uuid)
                .with_os_pid(adopt.watcher_pid)
                .with_parent_session_id(request.session_id.to_string())
                .with_sandbox_adapter_id(PALMISTRY_WATCHER_ADAPTER_ID)
                .with_sandbox_internal_id(adopt.process_uuid.to_string())
                .with_work_profile_id("adoption-lock-test")
                .with_runtime_owner(ProcessRuntimeOwner {
                    runtime_instance_id: adopt.runtime_instance_id,
                    host_scope_id: adopt.runtime_host_scope_id.clone(),
                    lease_schema_id: adopt.runtime_instance_schema_id.clone(),
                    lease_protocol: adopt.runtime_lease_protocol.clone(),
                    lease_address: adopt.runtime_lease_address.to_string(),
                    lease_port: adopt.runtime_lease_port,
                })
                .with_sandbox_capabilities_snapshot(json!({}))
                .with_metadata_jsonb(json!({
                    "executable_sha256": adopt.watcher_executable_sha256, "os_creation_time_100ns": created,
                }));
        start.started_at = chrono::DateTime::from_timestamp(WATCHER_STARTED, 0).expect("start time");
        let verifier = SurrealPalmistryVerifier {
            session_id: request.session_id, launch_nonce: request.launch_nonce,
            parent_pid: i64::from(request.parent_pid), watcher_pid: i64::from(adopt.watcher_pid),
            watcher_creation_time_100ns: created, process_uuid: adopt.process_uuid,
            executable_sha256: adopt.watcher_executable_sha256.clone(),
            verifying_key_hex: hex::encode(verifying_key),
        };
        (verifier, start)
    }

    /// Waits for the end of the worker. True: it ran to its end.
    async fn worker_ended(operation: &Operation) -> bool {
        let task = operation.owner.task.lock().unwrap().take().expect("the worker was started");
        tokio::time::timeout(LIMIT, task).await.expect("the worker ends").is_ok()
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum End { Success, Failure, Panic, Cancelled }

    /// Red without the release in the guard: the revocation then waits as long as the entry exists.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_every_end_of_an_adoption_worker_gives_the_authority_lock_back() {
        let case = Case::open("adoption-lock-worker").await;
        for end in [End::Success, End::Failure, End::Panic, End::Cancelled] {
            let label = format!("{end:?}");
            let operation = case.begin().await;
            let prepared = case.prepare(&operation).await;
            let running = Arc::new(tokio::sync::Semaphore::new(0));
            let go_on = Arc::new(tokio::sync::Semaphore::new(0));
            spawn_adoption_worker(&operation.owner, {
                let (running, go_on) = (Arc::clone(&running), Arc::clone(&go_on));
                async move {
                    // As the real work: it has its own clone of everything while it runs.
                    let _prepared = prepared;
                    running.add_permits(1);
                    go_on.acquire().await.expect("the test lets the worker go on").forget();
                    match end {
                        End::Success => Ok(()),
                        End::Failure => Err(PalmistryLaunchError::unavailable("the work fails in this test")),
                        End::Panic => panic!("the work panics in this test"),
                        End::Cancelled => std::future::pending().await,
                    }
                }
            });
            tokio::time::timeout(LIMIT, running.acquire()).await.expect("the worker runs").expect("open").forget();
            case.assert_held(&label);
            go_on.add_permits(1);
            if end == End::Cancelled {
                operation.owner.task.lock().unwrap().as_ref().expect("the worker").abort();
            }
            assert_eq!(worker_ended(&operation).await, matches!(end, End::Success | End::Failure), "{label}");
            case.assert_rights_can_end(&label, &operation).await;
            assert!(matches!(&*operation.owner.preparation.lock().unwrap(), AdoptionPreparation::Unknown),
                "{label}: a prepared admission without a result stays unknown");
        }
        case.close().await;
    }

    /// The real work of an operation whose watcher does not exist. Afterwards the operation can still be read, but only
    /// by its own login and only with the rights that this login has at that time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_failed_adoption_is_read_with_present_rights_and_holds_no_lock() {
        let denied = Err((StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE"));
        let case = Case::open("adoption-lock-read").await;
        let operation = case.begin().await;
        let (state, owner) = (case.state.clone(), Arc::clone(&operation.owner));
        case.assert_held("before the work");
        spawn_adoption_worker(&operation.owner, async move { run_owned_watcher_admission(&state, &owner).await });
        assert!(worker_ended(&operation).await, "the work ends without a panic");
        assert!(matches!(&*operation.owner.preparation.lock().unwrap(), AdoptionPreparation::Failed(_)),
            "there is no such watcher");
        assert!(!case.storage.authority_publication_lock_is_held(), "the work has ended");

        assert_eq!(case.read(&operation, &operation.authentication).await,
            Err((StatusCode::CONFLICT, "HSK-409-WATCHER-ADOPTION-NOT-SENT")), "nothing was sent or stored");
        assert!(!case.storage.authority_publication_lock_is_held(), "the read has ended");
        let other = case.fixture.another_login().await.expect("another login of the same person");
        let other = case.authentication(&other).await;
        assert_eq!(case.read(&operation, &other).await, denied, "another login of the same person");
        tokio::time::timeout(LIMIT, case.storage.revoke_grant(&operation.grant)).await
            .expect("the revocation does not wait").expect("the revocation");
        assert_eq!(case.read(&operation, &operation.authentication).await, denied, "the right was taken away");
        assert!(!case.storage.authority_publication_lock_is_held(), "a refused read has ended");
        tokio::time::timeout(LIMIT, case.storage.revoke_session(&operation.session)).await
            .expect("the logout does not wait").expect("the logout");
        assert!(case.state.adoption_operations.lock().unwrap().contains_key(&operation.id));
        case.close().await;
    }

    /// The worker has gone, the store still has the admission: it keeps the lock exactly until it knows the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_the_store_holds_the_authority_lock_until_it_knows_the_end_of_an_admission() {
        let case = Case::open("adoption-lock-store").await;
        for committed in [true, false] {
            let label = format!("committed: {committed}");
            let operation = case.begin().await;
            case.storage.open_watcher_admission(case.prepare(&operation).await);
            spawn_adoption_worker(&operation.owner, async { Ok(()) });
            assert!(worker_ended(&operation).await, "{label}");
            case.assert_held(&label);
            case.storage.report_watcher_admission_end(operation.id, Some(committed)).await;
            assert_eq!(case.storage.watcher_admission_end(operation.id), Some(Some(committed)), "{label}");
            case.assert_rights_can_end(&label, &operation).await;
        }

        // The answer to the commit is lost, and the first looks fail.
        for committed in [false, true] {
            let label = format!("lost answer, committed: {committed}");
            let operation = case.begin().await;
            if committed {
                // The look asks only for the operation id. A complete row needs a real watcher, so this table loses
                // its rules here, in the database of this test.
                case.storage.test_admin_query(format!(
                    "REMOVE TABLE palmistry_watcher_adoption; \
                     DEFINE TABLE palmistry_watcher_adoption SCHEMALESS PERMISSIONS NONE; \
                     CREATE palmistry_watcher_adoption SET operation_id = u'{}';", operation.id,
                )).await.expect("store the adoption").check().expect("the adoption is stored");
            }
            case.storage.open_watcher_admission(case.prepare(&operation).await);
            spawn_adoption_worker(&operation.owner, async { Ok(()) });
            assert!(worker_ended(&operation).await, "{label}");
            set_engine_fault(operation.id, EngineFault::LostCommitAnswer { committed, looks_fail: true });
            case.storage.report_watcher_admission_end(operation.id, None).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(case.storage.watcher_admission_end(operation.id), Some(None), "{label}: still unknown");
            case.assert_held(&label);
            set_engine_fault(operation.id, EngineFault::LostCommitAnswer { committed, looks_fail: false });
            case.assert_rights_can_end(&label, &operation).await;
            assert_eq!(case.storage.watcher_admission_end(operation.id), Some(Some(committed)), "{label}");
        }
        case.close().await;
    }

    /// The request ends before its transaction has a worker: nothing was sent, and the operation id stays taken.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_an_admission_that_never_started_gives_the_authority_lock_back() {
        let case = Case::open("adoption-lock-unstarted").await;
        let operation = case.begin().await;
        case.storage.leave_watcher_admission_unstarted(case.prepare(&operation).await);
        spawn_adoption_worker(&operation.owner, async { Ok(()) });
        assert!(worker_ended(&operation).await, "the worker ends");
        assert_eq!(case.storage.watcher_admission_end(operation.id), Some(Some(false)));
        case.assert_rights_can_end("never started", &operation).await;
        case.close().await;
    }

    /// The answer to the installation of the permit is lost. Nothing committed, so the lock is free, and the record
    /// says that the permit may be there. The end is reported by a test function; no permit is stored here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_an_end_during_the_permit_installation_frees_the_lock_and_names_the_permit() {
        let case = Case::open("adoption-lock-permit").await;
        let operation = case.begin().await;
        case.storage.open_watcher_admission(case.prepare(&operation).await);
        spawn_adoption_worker(&operation.owner, async { Ok(()) });
        assert!(worker_ended(&operation).await, "the worker ends");
        case.assert_held("before the end is reported");
        case.storage.report_watcher_admission_end_at_permit_installation(operation.id).await;
        assert!(!case.storage.authority_publication_lock_is_held(), "the lock is free");
        assert_eq!(case.storage.watcher_admission_end(operation.id), Some(Some(false)), "the operation id stays taken");

        assert_eq!(case.read(&operation, &operation.authentication).await, Ok(StatusCode::ACCEPTED));
        {
            let readback = operation.owner.readback.lock().unwrap();
            let Some(WatcherAdmissionInspection::ExistingReadOnly(
                crate::storage::surreal::PalmistryWatcherAdoptionResult::Uncertain { diagnostic, .. },
            )) = readback.as_ref() else { panic!("the operation is uncertain") };
            assert_eq!(diagnostic, "same-operation admission has ended without a commit; the permit may be installed");
        }
        case.assert_rights_can_end("permit installation", &operation).await;
        case.close().await;
    }

    /// Red when every failure of the read of the rights is answered as a missing right.
    #[test]
    fn mt172_a_busy_authority_lock_is_not_a_missing_right() {
        use crate::storage::surreal::{resource_authority::ResourceAuthorityError, SurrealStorageError};
        for error in [
            SurrealStorageError::StatementTimeout { waited_ms: 1 },
            SurrealStorageError::TransactionSettlementPending { operation_id: Uuid::now_v7() },
        ] {
            let answer = adoption_authority_error(ResourceAuthorityError::Storage(error));
            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        }
        let refused = adoption_authority_error(ResourceAuthorityError::Denied { decision_id: "test".to_owned() });
        assert_eq!((refused.status, refused.code), (StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE"));
        let expired = adoption_budget_error(crate::storage::surreal::SurrealPalmistryError::WatcherAdmissionExpired);
        assert_eq!((expired.status, expired.code),
            (StatusCode::SERVICE_UNAVAILABLE, "HSK-503-WATCHER-ADMISSION-EXPIRED"), "a new start helps");
    }

    // The tests below look at the stored rows of an admission. Rows that no product path can write yet are written
    // here on the connection of the owner of the database, in the database of the test.

    /// A permit for a watcher, with only the parts of its manifest that the inspection reads.
    #[derive(surrealdb::types::SurrealValue)]
    struct StoredPermit {
        operation_id: Uuid,
        purpose: String,
        state: String,
        expires_at: chrono::DateTime<chrono::Utc>,
        manifest_hash: String,
        watcher: Uuid,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        workspace_id: String,
        watcher_resource: String,
        workspace_resource: surrealdb::types::RecordId,
        grant_id: String,
        login_id: String,
    }

    impl Case {
        fn authority(&self, operation: &Operation) -> Arc<PalmistryWatcherAdoptionAuthority> {
            operation.owner.holders.lock().unwrap().authority.clone().expect("the captured rights")
        }

        async fn admin(&self, statement: String) {
            self.storage.test_admin_query(statement).await.expect("send as owner of the database")
                .check().expect("done as owner of the database");
        }

        /// Makes this the only stored permit. It names the watcher of the operation.
        async fn only_permit(
            &self, operation: &Operation, permit_operation: Uuid, purpose: &str, state: &str, valid_minutes: i64,
        ) {
            self.admin("DELETE palmistry_watcher_operation_permit;".to_owned()).await;
            self.add_permit(operation, permit_operation, purpose, state, valid_minutes).await;
        }

        async fn add_permit(
            &self, operation: &Operation, permit_operation: Uuid, purpose: &str, state: &str, valid_minutes: i64,
        ) {
            let authority = self.authority(operation);
            let (login, exact) = (authority.record_user_scope(), authority.exact_scope());
            let permit = StoredPermit {
                operation_id: permit_operation, purpose: purpose.to_owned(), state: state.to_owned(),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(valid_minutes),
                manifest_hash: "0".repeat(64), watcher: authority.watcher_id(),
                owner_account_id: exact.owner_account_id.to_string(),
                actor_principal_id: exact.actor_principal_id.to_string(),
                authenticated_session_id: exact.authenticated_session_id.to_string(),
                access_space_id: exact.access_space_id.to_string(),
                workspace_id: exact.workspace_id.as_str().to_owned(),
                watcher_resource: login.resource_id, workspace_resource: authority.workspace_parent().id.clone(),
                grant_id: login.grant_id.expect("the grant of the operation"), login_id: login.session_id,
            };
            self.storage.test_admin_query_bound(
                "CREATE palmistry_watcher_operation_permit CONTENT { \
                    operation_id: $operation_id, purpose: $purpose, state: $state, \
                    a_access: 'palmistry_watcher_admission', \
                    a_auth: type::record('authenticated_sessions', $login_id), a_token_id: 'test', \
                    a_jti: $purpose + <string>$operation_id, key_version: 'test', \
                    expires_at: $expires_at, manifest_hash: $manifest_hash, \
                    manifest: { purpose: $purpose, operation_id: <string>$operation_id, \
                                verifier: { process_uuid: <string>$watcher } }, \
                    owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, \
                    authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, \
                    workspace_id: $workspace_id, \
                    authority_resource_id: type::record('protected_resources', $watcher_resource), \
                    authority_parent_resource_id: $workspace_resource, \
                    authority_grant_id: type::record('resource_grants', $grant_id), \
                    authority_session_id: type::record('authenticated_sessions', $login_id), \
                    authority_capability_id: 'diagnostics.watcher.adopt_existing', authority_action: 'reconcile', \
                    grant_version: 1 };".to_owned(),
                permit,
            ).await.expect("send the permit").check().expect("the permit is stored");
        }

        /// `None`: nothing stands in the way of the operation. [`ANOTHER`]: another operation does. Otherwise the reason
        /// why the operation itself is uncertain.
        async fn obstacle(&self, operation: &Operation) -> Option<String> {
            match self.storage.inspect_watcher_admission(
                &self.authority(operation), operation.id, WatcherAdmissionPurpose::Adopt,
            ).await.expect("the look at the admission") {
                WatcherAdmissionInspection::NoPriorRelevantAdmission => None,
                WatcherAdmissionInspection::BlockedByAnother { .. } => Some(ANOTHER.to_owned()),
                WatcherAdmissionInspection::ExistingReadOnly(
                    crate::storage::surreal::PalmistryWatcherAdoptionResult::Uncertain { diagnostic, .. },
                ) => Some(diagnostic),
                WatcherAdmissionInspection::ExistingReadOnly(_) => panic!("no adoption is stored here"),
            }
        }

        /// The types of the stored events about the verifier of a watcher.
        async fn verifier_events(&self) -> Vec<String> {
            let mut answer = self.storage.test_admin_query(
                "SELECT VALUE event_type FROM kernel_event_ledger \
                 WHERE aggregate_type = 'palmistry_watcher_verifier';".to_owned(),
            ).await.expect("read the EventLedger");
            answer.take::<Vec<String>>(0).expect("the types of the events")
        }
    }

    /// Red when the inspection counts the finished registration of a watcher as an earlier adoption, or one that
    /// was never sent and whose time is over. All permits of the list below still stand in the way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_finished_registration_does_not_stand_in_the_way_of_an_adoption() {
        let case = Case::open("adoption-permit-purpose").await;
        let operation = case.begin().await;
        assert_eq!(case.obstacle(&operation).await, None, "nothing is stored");
        let other = Uuid::now_v7();

        case.only_permit(&operation, other, "register", "finalized", 5).await;
        assert_eq!(case.obstacle(&operation).await, None, "a finished registration");
        case.only_permit(&operation, other, "register", "finalized", -5).await;
        assert_eq!(case.obstacle(&operation).await, None, "a finished registration of the past");
        // Its time is over, so the rules of the database refuse every step under it.
        case.only_permit(&operation, other, "register", "issued", -5).await;
        assert_eq!(case.obstacle(&operation).await, None, "a registration that was never sent");

        for (permit_operation, purpose, state, valid_minutes) in [
            (other, "register", "issued", 5),
            (other, "register", "consuming", 5),
            (other, "adopt", "issued", 5),
            (other, "adopt", "consuming", 5),
            (other, "adopt", "consuming", -5),
            (other, "adopt", "finalized", 5),
            (other, "adopt", "finalized", -5),
            (operation.id, "register", "finalized", 5),
            (operation.id, "adopt", "issued", 5),
            (operation.id, "adopt", "issued", -5),
        ] {
            case.only_permit(&operation, permit_operation, purpose, state, valid_minutes).await;
            let own = permit_operation == operation.id;
            assert_eq!(
                case.obstacle(&operation).await.as_deref(),
                Some(if own { "canonical admission graph is incomplete or conflicts with this operation" } else { ANOTHER }),
                "{purpose} {state}, {valid_minutes} minutes, own operation: {own}",
            );
        }

        // The later look at an own finished permit: the registration does not make it ambiguous. Its adoption is
        // missing here, so the look goes on to the next check and ends there.
        case.only_permit(&operation, operation.id, "adopt", "finalized", 5).await;
        case.add_permit(&operation, other, "register", "finalized", 5).await;
        assert_eq!(
            case.obstacle(&operation).await.as_deref(),
            Some("canonical admission graph is incomplete or conflicts with this operation"),
        );
        // Two permits of adoptions stay ambiguous.
        case.add_permit(&operation, Uuid::now_v7(), "adopt", "finalized", 5).await;
        assert_eq!(
            case.obstacle(&operation).await.as_deref(),
            Some("canonical admission manifest is missing or ambiguous"),
        );
        drop(operation);
        case.close().await;
    }

    impl Case {
        /// A later operation of the same login for the same watcher.
        async fn begin_again(&self, earlier: &Operation) -> Operation {
            let id = Uuid::now_v7();
            let mut request = earlier.request.clone();
            request.adoption_operation_id = Some(id);
            request.mode = PalmistryLaunchMode::AdoptExisting;
            let (token, channel) = (&earlier.authentication.token, &earlier.authentication.caller.channel);
            let context = self.storage.authenticate_local_session(token, channel).await.expect("signed in");
            let authentication = AdoptionCallerAuthentication::new(token, channel, context);
            let watcher = request.adopt_existing.as_ref().expect("the watcher of the request").process_uuid;
            let authority = capture_adoption_authority(&self.state, &authentication, id, watcher).await
                .expect("this login may adopt this watcher");
            let owner = Arc::new(OwnedWatcherAdoption::begin(
                request.clone(), authentication.caller.clone(), authority,
                WatcherAdmissionBudget {
                    limit: Duration::from_secs(300),
                    credential_not_after: chrono::Utc::now() + chrono::Duration::hours(1),
                },
            ));
            self.state.adoption_operations.lock().unwrap().insert(id, Arc::clone(&owner));
            Operation {
                id, session: earlier.session.clone(), grant: earlier.grant.clone(), request, authentication, owner,
            }
        }
    }

    const ANOTHER: &str = "another operation uses or has used this watcher";

    /// Red when a permit that was installed and never used blocks its watcher for every later operation. For its own
    /// operation it still stands: nothing is issued a second time under one id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_permit_that_was_never_used_blocks_its_watcher_only_until_it_ends() {
        let case = Case::open("adoption-unused-permit").await;
        let first = case.begin().await;
        let second = case.begin_again(&first).await;

        case.only_permit(&first, first.id, "adopt", "issued", 5).await;
        assert!(case.obstacle(&second).await.is_some(), "the first operation can still use it");
        case.only_permit(&first, first.id, "adopt", "issued", -5).await;
        assert_eq!(case.obstacle(&second).await, None, "its time is over");
        assert!(case.obstacle(&first).await.is_some(), "the first operation stays uncertain");

        case.add_permit(&first, Uuid::now_v7(), "adopt", "issued", -5).await;
        assert_eq!(case.obstacle(&second).await, None, "both are over");
        case.add_permit(&first, Uuid::now_v7(), "adopt", "issued", 5).await;
        assert!(case.obstacle(&second).await.is_some(), "one of three can still be used");
        drop((first, second));
        case.close().await;
    }

    /// Red when the second operation trusts its look at the database alone. The ends are reported by a test function
    /// and store no adoption. So the look finds nothing, like one that read before the other operation committed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_two_admissions_of_one_watcher_never_overlap() {
        let case = Case::open("adoption-two-operations").await;
        let first = case.begin().await;
        let second = case.begin_again(&first).await;
        let third = case.begin_again(&first).await;
        assert_eq!(case.obstacle(&second).await, None, "nothing is under way");

        // The first one is under way. Its commit can be sent already, so the end of its permit changes nothing.
        case.storage.open_watcher_admission(case.prepare(&first).await);
        case.only_permit(&first, first.id, "adopt", "issued", -5).await;
        assert_eq!(case.obstacle(&second).await.as_deref(), Some(ANOTHER), "the first operation is open");
        let prepared = case.prepare(&second).await;
        assert!(case.storage.refuses_watcher_admission(Arc::clone(&prepared)), "the first operation is open");
        assert_eq!(case.storage.watcher_admission_end(second.id), None, "a refusal leaves no entry");

        // It ends without a commit: the way is free.
        case.storage.report_watcher_admission_end(first.id, Some(false)).await;
        assert_eq!(case.obstacle(&second).await, None, "the first operation stored nothing");
        case.storage.open_watcher_admission(prepared);

        // The second one commits and ends between the two looks of the third.
        let prepared = case.prepare(&third).await;
        case.storage.report_watcher_admission_end(second.id, Some(true)).await;
        assert_eq!(case.obstacle(&third).await.as_deref(), Some(ANOTHER), "the second operation has committed");
        assert!(case.storage.refuses_watcher_admission(prepared), "the second operation has committed");

        // Another watcher is not concerned. Its rights are given while no earlier operation holds the lock.
        for operation in [&first, &second, &third] {
            spawn_adoption_worker(&operation.owner, async { Ok(()) });
            assert!(worker_ended(operation).await, "the worker ends");
        }
        let elsewhere = case.begin().await;
        assert_eq!(case.obstacle(&elsewhere).await, None, "another watcher");
        case.storage.open_watcher_admission(case.prepare(&elsewhere).await);
        case.storage.report_watcher_admission_end(elsewhere.id, Some(false)).await;
        drop((first, second, third, elsewhere));
        case.close().await;
    }

    /// Red without the check in the adoption statement. After a restart of the backend there are no entries, and then
    /// this check is what is left beside the look. It asks for the adoption alone, so it does not depend on whether the
    /// statement finds the verifier and the START of the watcher stored already. A whole adoption needs a real watcher,
    /// so this runs the one line, taken from the source, as owner of the database.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_an_adopted_watcher_is_not_adopted_again_by_another_operation() {
        #[derive(surrealdb::types::SurrealValue)]
        struct Asked { process_uuid: Uuid, operation_id: Uuid }
        const ALREADY: &str = "HSK-409-WATCHER-ALREADY-ADOPTED";
        let source = include_str!("../storage/surreal/palmistry.rs");
        let mut lines = source.lines().filter(|line| line.contains(ALREADY));
        let check = lines.next().expect("the adoption looks for an earlier one");
        assert!(lines.next().is_none(), "one place looks for an earlier adoption");
        let place = |text: &str| source.find(text).expect("a part of the adoption");
        assert!(place("LET $custodians = ") < place(check), "the check follows the look for the custodian");
        assert!(place(check) < place("event_type: 'PALMISTRY_WATCHER_ADOPTED'"), "and comes before the event");

        let case = Case::open("adoption-second-statement").await;
        let (watcher, first, second) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        // A complete row needs a real watcher, so the table loses its rules here, in the database of this test.
        case.admin(format!(
            "REMOVE TABLE palmistry_watcher_adoption; \
             DEFINE TABLE palmistry_watcher_adoption SCHEMALESS PERMISSIONS NONE; \
             CREATE palmistry_watcher_adoption SET operation_id = u'{first}', process_uuid = u'{watcher}';",
        )).await;

        for (process_uuid, operation_id, refused, label) in [
            (watcher, second, true, "another operation"),
            (watcher, first, false, "the same operation again"),
            (Uuid::now_v7(), second, false, "another watcher"),
        ] {
            let answer = case.storage.test_admin_query_bound(check.to_owned(), Asked { process_uuid, operation_id })
                .await.map_err(|error| error.to_string())
                .and_then(|answer| answer.check().map_err(|error| error.to_string()));
            match answer {
                Ok(_) => assert!(!refused, "{label}"),
                Err(error) => assert!(refused && error.contains(ALREADY), "{label}: {error}"),
            }
        }
        case.close().await;
    }

    #[derive(Clone, surrealdb::types::SurrealValue)]
    struct StoredCustodian {
        custodian_registration_id: String,
        process_uuid: Uuid,
        session_id: Uuid,
        launch_nonce: Uuid,
        parent_pid: i64,
        watcher_pid: i64,
        parent_creation_time_100ns: i64,
        watcher_creation_time_100ns: i64,
        executable_sha256: String,
        verifying_key_hex: String,
        original_started_at: String,
        original_start_hash: String,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        workspace_id: String,
        authority_resource_id: String,
        authority_parent_resource_id: surrealdb::types::RecordId,
        original_start: serde_json::Value,
    }

    async fn store_custodian(storage: &SurrealStorage, custodian: StoredCustodian) {
        storage.test_admin_query_bound(
            "CREATE type::record('palmistry_watcher_custodian', $custodian_registration_id) CONTENT { \
                registration_operation_id: rand::uuid::v7(), process_uuid: $process_uuid, \
                diagnostic_session_id: $session_id, launch_nonce: $launch_nonce, \
                parent_pid: $parent_pid, watcher_pid: $watcher_pid, \
                parent_creation_time_100ns: $parent_creation_time_100ns, \
                watcher_creation_time_100ns: $watcher_creation_time_100ns, \
                executable_sha256: $executable_sha256, verifying_key_hex: $verifying_key_hex, \
                original_started_at: type::datetime($original_started_at), original_start_hash: $original_start_hash, \
                verifier_record_id: 'verifier', owner_account_id: $owner_account_id, \
                actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, \
                access_space_id: $access_space_id, workspace_id: $workspace_id, \
                authority_resource_id: type::record('protected_resources', $authority_resource_id), \
                authority_parent_resource_id: $authority_parent_resource_id, \
                original_start: $original_start, signed_native_registration_evidence: {} };".to_owned(),
            custodian,
        ).await.expect("send the custodian").check().expect("the custodian is stored");
    }

    /// Red when the adoption takes a custodian of an earlier login of the same person. A whole adoption needs a real
    /// watcher and its private login, so this runs the one line of the adoption that looks for the custodian, taken
    /// from the source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_an_adoption_takes_only_a_custodian_of_the_same_login() {
        let source = include_str!("../storage/surreal/palmistry.rs");
        let mut lines = source.lines().filter(|line| line.starts_with("LET $custodians = "));
        let look = lines.next().expect("the adoption looks for the custodian");
        assert!(lines.next().is_none(), "one place looks for the custodian");
        let look = format!(
            "LET $resource = type::record('protected_resources', $authority_resource_id); {look} \
             RETURN array::len($custodians);",
        );

        let mut isolated = IsolatedSurrealTestStore::create().await.expect("isolated database");
        let storage = isolated.storage().clone();
        let custodian = StoredCustodian {
            custodian_registration_id: "custodian-of-the-test".to_owned(),
            process_uuid: Uuid::now_v7(), session_id: Uuid::now_v7(), launch_nonce: Uuid::now_v7(),
            parent_pid: 42, watcher_pid: 43, parent_creation_time_100ns: 1, watcher_creation_time_100ns: 2,
            executable_sha256: "11".repeat(32), verifying_key_hex: "22".repeat(32),
            original_started_at: "2026-01-01T00:00:00Z".to_owned(), original_start_hash: "33".repeat(32),
            owner_account_id: "account".to_owned(), actor_principal_id: "person".to_owned(),
            authenticated_session_id: "first login".to_owned(), access_space_id: "space".to_owned(),
            workspace_id: "workspace".to_owned(), authority_resource_id: "watcher".to_owned(),
            authority_parent_resource_id: surrealdb::types::RecordId::new("protected_resources", "workspace"),
            original_start: json!({}),
        };
        store_custodian(&storage, custodian.clone()).await;

        for (login, found) in [("first login", 1_i64), ("second login", 0)] {
            let mut asked = custodian.clone();
            asked.authenticated_session_id = login.to_owned();
            let mut answer = storage.test_admin_query_bound(look.clone(), asked).await.expect("look for the custodian");
            assert_eq!(answer.take::<Option<i64>>(2).expect("the number of custodians"), Some(found), "{login}");
        }
        drop(storage);
        isolated.cleanup().await.expect("remove the database");
    }

    #[derive(Clone, Debug, surrealdb::types::SurrealValue)]
    struct AdoptedStart {
        start_record_id: String,
        process_uuid: Uuid,
        session_id: Uuid,
        watcher_pid: i64,
        start_sandbox_internal_id: String,
        start_engine_kind: String,
        start_owner_role: String,
        original_started_at: String,
        original_start_hash: String,
        original_start: serde_json::Value,
        start_capabilities: serde_json::Value,
        start_metadata: serde_json::Value,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        workspace_id: String,
    }

    /// The START that an adoption writes is found by the look for the running watcher, and the rule of the database
    /// refuses it when one of its eleven scope and owner columns is missing or differs from the permit. A whole
    /// adoption needs a real watcher and its private login. So this runs the one statement that writes the START, taken
    /// from the source, and replaces the three functions that ask for that login.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_the_start_of_an_adopted_watcher_names_its_login_and_its_runtime() {
        let source = include_str!("../storage/surreal/palmistry.rs");
        let mut lines = source.lines().map(str::trim)
            .filter(|line| line.starts_with("CREATE type::record('kernel_process_lifecycle', $start_record_id)"));
        let create = lines.next().expect("the adoption writes the START");
        assert!(lines.next().is_none(), "one place writes the START");

        let case = Case::open("adopted-start").await;
        let operation = case.begin().await;
        let (verifier, start) = original_watcher(&operation.request, [0x22; 32]);
        let original_start = serde_json::to_value(&start).expect("the START as a value");
        let exact = &case.fixture.identity.exact;
        let row = AdoptedStart {
            start_record_id: "adopted-start".to_owned(),
            process_uuid: verifier.process_uuid, session_id: verifier.session_id, watcher_pid: verifier.watcher_pid,
            start_sandbox_internal_id: verifier.process_uuid.to_string(),
            start_engine_kind: start.engine_kind.as_str().to_owned(), start_owner_role: start.owner_role.clone(),
            original_started_at: start.started_at.to_rfc3339(), original_start_hash: "33".repeat(32),
            original_start, start_capabilities: start.sandbox_capabilities_snapshot.clone(),
            start_metadata: start.metadata_jsonb.clone(),
            owner_account_id: exact.owner_account_id.to_string(),
            actor_principal_id: exact.actor_principal_id.to_string(),
            authenticated_session_id: exact.authenticated_session_id.to_string(),
            access_space_id: exact.access_space_id.to_string(),
            workspace_id: exact.workspace_id.as_str().to_owned(),
        };
        const SCOPE: &str = "owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, \
            authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, \
            workspace_id: $workspace_id";
        case.storage.test_admin_query_bound(format!("LET $authorization = {{ {SCOPE} }}; {create}"), row.clone()).await
            .expect("send the START").check().expect("the START is stored");
        assert!(case.state.palmistry_store.active_process_matches(&verifier).await.expect("look for the watcher"));

        let permit = json!({
            "owner_account_id": row.owner_account_id, "actor_principal_id": row.actor_principal_id,
            "authenticated_session_id": row.authenticated_session_id, "access_space_id": row.access_space_id,
            "workspace_id": row.workspace_id,
            "manifest": {
                "start_record_id": row.start_record_id, "original_start_hash": row.original_start_hash,
                "original_start": row.original_start,
            },
        });
        case.admin(format!(
            "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_manifest($purpose: string) {{ RETURN {permit}; }}; \
             DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_record($row: object) {{ RETURN true; }}; \
             DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_start_matches($row: object, $original: object) {{ \
                 RETURN true; }};",
        )).await;
        let (storage, watcher) = (&case.storage, verifier.process_uuid);
        let allowed = |change: String| async move {
            let mut answer = storage.test_admin_query(format!(
                "LET $row = SELECT * FROM ONLY kernel_process_lifecycle WHERE process_uuid = u'{watcher}' LIMIT 1; \
                 RETURN fn::wp012_palmistry_admission_row(object::extend($row, {{ {change} }}), 'start');",
            )).await.expect("ask the rule");
            answer.take::<Option<bool>>(1).expect("yes or no") == Some(true)
        };
        assert!(allowed("stopped_at: NONE".to_owned()).await, "the START as the adoption writes it");
        for (column, wrong) in [
            ("owner_account_id", "'another'"), ("actor_principal_id", "'another'"),
            ("authenticated_session_id", "'another'"), ("access_space_id", "'another'"), ("workspace_id", "'another'"),
            ("owner_runtime_instance_id", "rand::uuid::v7()"), ("owner_host_scope_id", "'another'"),
            ("owner_lease_schema_id", "'another'"), ("owner_lease_protocol", "'another'"),
            ("owner_lease_address", "'another'"), ("owner_lease_port", "1"),
        ] {
            for value in [wrong, "NONE"] {
                assert!(!allowed(format!("{column}: {value}")).await, "{column} = {value}");
            }
        }
        drop(operation);
        case.close().await;
    }

    /// Red when `register` and `retire_exact` answer success for a row that the rules of the database refused, or
    /// for one that is not there any more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_refused_write_of_a_watcher_verifier_is_an_error() {
        const NOT_STORED: &str = "HSK-403-PALMISTRY-VERIFIER-NOT-STORED";
        const NOT_RETIRED: &str = "HSK-403-PALMISTRY-VERIFIER-NOT-RETIRED";
        let case = Case::open("adoption-verifier-readback").await;
        let operation = case.begin().await;
        let store = case.state.palmistry_store.clone();
        let login = case.authority(&operation).record_user_scope();
        let watcher = operation.request.adopt_existing.as_ref().expect("the watcher of the request").process_uuid;
        let verifier = SurrealPalmistryVerifier {
            session_id: Uuid::now_v7(), launch_nonce: Uuid::now_v7(), parent_pid: 42, watcher_pid: 43,
            watcher_creation_time_100ns: 44, process_uuid: watcher,
            executable_sha256: "11".repeat(32), verifying_key_hex: "22".repeat(32),
        };
        let (session, nonce) = (verifier.session_id, verifier.launch_nonce);
        // The first use installs the tables, so it comes before their rules are changed.
        assert!(store.active_for_session(session).await.expect("read the verifier").is_empty());
        let scope = &case.fixture.identity.exact;
        case.admin(format!(
            "CREATE type::record('kernel_process_lifecycle', '{watcher}') SET process_uuid = u'{watcher}', \
                engine_kind = 'helper_subprocess', owner_role = 'handshake-native', \
                started_at = time::now(), stopped_at = time::now(), \
                owner_account_id = '{}', actor_principal_id = '{}', authenticated_session_id = '{}', \
                access_space_id = '{}', workspace_id = '{}';",
            scope.owner_account_id, scope.actor_principal_id, scope.authenticated_session_id, scope.access_space_id,
            scope.workspace_id.as_str(),
        )).await;
        // Here the login may write the event and read the process. The rules of the verifier itself stay as they are.
        case.admin("ALTER TABLE kernel_event_ledger PERMISSIONS FULL; \
                    ALTER TABLE kernel_process_lifecycle PERMISSIONS FULL;".to_owned()).await;

        let refused = case.storage.with_record_user_scope(login.clone(), store.register(verifier.clone()))
            .await.expect_err("the rules refuse the verifier").to_string();
        assert!(refused.contains(NOT_STORED), "{refused}");
        assert!(case.verifier_events().await.is_empty(), "no event stays without its verifier");
        assert!(store.active_for_session(session).await.expect("read the verifier").is_empty());

        // Outside a login, as the launch of the backend does it.
        store.register(verifier.clone()).await.expect("the verifier is stored");
        store.register(verifier.clone()).await.expect("the same again");
        assert_eq!(store.active_for_session(session).await.expect("read the verifier"), [verifier.clone()]);

        let refused = case.storage.with_record_user_scope(login, store.retire_exact(session, nonce, watcher))
            .await.expect_err("the rules refuse the retirement").to_string();
        assert!(refused.contains(NOT_RETIRED), "{refused}");
        assert_eq!(case.verifier_events().await, ["PALMISTRY_WATCHER_VERIFIER_RECORDED"], "no event of a retirement");
        assert_eq!(store.active_for_session(session).await.expect("read the verifier"), [verifier.clone()]);

        for attempt in ["the retirement", "the same again"] {
            assert!(store.retire_exact(session, nonce, watcher).await.expect(attempt), "{attempt}");
        }
        assert!(store.active_for_session(session).await.expect("read the verifier").is_empty());
        store.register(verifier.clone()).await.expect("the registration of a retired verifier was applied");

        // The first time stays, whoever writes.
        let active_again = format!(
            "UPDATE palmistry_durable_verifier SET retired_at = NONE WHERE process_uuid = u'{watcher}';",
        );
        case.admin(active_again.clone()).await;
        assert!(store.active_for_session(session).await.expect("read the verifier").is_empty(), "it stays retired");

        // The event alone proves nothing. The rule of the field is taken away to bring this state about.
        case.admin("DEFINE FIELD OVERWRITE retired_at ON TABLE palmistry_durable_verifier \
                    TYPE option<datetime>;".to_owned()).await;
        case.admin(active_again).await;
        let missing = store.retire_exact(session, nonce, watcher).await.expect_err("it is active").to_string();
        assert!(missing.contains(NOT_RETIRED), "{missing}");
        case.admin(format!("DELETE palmistry_durable_verifier WHERE process_uuid = u'{watcher}';")).await;
        let missing = store.register(verifier).await.expect_err("it is not there").to_string();
        assert!(missing.contains(NOT_STORED), "{missing}");
        drop(operation);
        drop(store);
        case.close().await;
    }

    /// Red when a look at the admission that got no answer in time is reported as a missing right.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_slow_look_at_an_admission_is_not_a_missing_right() {
        let case = Case::open("adoption-slow-look").await;
        let operation = case.begin().await;
        case.only_permit(&operation, Uuid::now_v7(), "adopt", "issued", 5).await;
        spawn_adoption_worker(&operation.owner, async { Ok(()) });
        assert!(worker_ended(&operation).await, "the worker ends");
        assert_eq!(case.read(&operation, &operation.authentication).await, Ok(StatusCode::ACCEPTED));

        // From here a look at the stored permit takes longer than the request may.
        case.admin("ALTER TABLE palmistry_watcher_operation_permit \
                    PERMISSIONS FOR select WHERE sleep(8s) = NONE;".to_owned()).await;
        let answer = SurrealStorage::with_operation_deadline(
            Instant::now() + Duration::from_secs(5), case.read(&operation, &operation.authentication),
        ).await;
        assert_eq!(answer, Err((StatusCode::SERVICE_UNAVAILABLE, "PALMISTRY_LAUNCH_UNAVAILABLE")));
        assert!(!case.storage.authority_publication_lock_is_held(), "the read has ended");
        drop(operation);
        case.close().await;
    }

    /// Both forms in which the storage reports that it has no answer, and everything else as a missing right.
    #[test]
    fn mt172_a_look_without_an_answer_is_unavailable_and_a_refusal_stays_a_refusal() {
        use crate::storage::surreal::{
            resource_authority::ResourceAuthorityError, SurrealPalmistryError, SurrealStorageError,
        };
        let late = || SurrealStorageError::StatementTimeout { waited_ms: 1 };
        for error in [
            SurrealPalmistryError::Storage(late()),
            SurrealPalmistryError::Storage(SurrealStorageError::Closed),
            SurrealPalmistryError::Authority(ResourceAuthorityError::Storage(late())),
        ] {
            let answer = adoption_inspection_error(error);
            assert_eq!((answer.status, answer.code), (StatusCode::SERVICE_UNAVAILABLE, "PALMISTRY_LAUNCH_UNAVAILABLE"));
        }
        for error in [
            SurrealPalmistryError::PermissionDenied,
            SurrealPalmistryError::CorruptAuthority,
            SurrealPalmistryError::Authority(ResourceAuthorityError::Denied { decision_id: "test".to_owned() }),
        ] {
            let answer = adoption_inspection_error(error);
            assert_eq!((answer.status, answer.code), (StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE"));
        }
    }

    /// Status and body of an answer, also of a refusal.
    async fn opened(answer: Result<Response, PalmistryLaunchError>) -> (StatusCode, serde_json::Value) {
        let response = answer.into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await.expect("the body of the answer");
        (status, serde_json::from_slice(&body).expect("the answer is JSON"))
    }

    impl Case {
        /// Runs the real work of the operation to its end.
        async fn work(&self, operation: &Operation) {
            let (state, owner) = (self.state.clone(), Arc::clone(&operation.owner));
            spawn_adoption_worker(&operation.owner, async move { run_owned_watcher_admission(&state, &owner).await });
            assert!(worker_ended(operation).await, "the work ends without a panic");
        }

        async fn answer(&self, operation: &Operation) -> (StatusCode, serde_json::Value) {
            opened(tokio::time::timeout(LIMIT, read_owned_watcher_adoption(
                &self.state, &operation.request, &operation.authentication, Arc::clone(&operation.owner),
            )).await.expect("a read never waits for its own lock")).await
        }

        /// As after a restart: the backend has no entry of the operation.
        async fn answer_after_restart(
            &self, request: &PalmistryLaunchRequest, authentication: &AdoptionCallerAuthentication,
        ) -> (StatusCode, serde_json::Value) {
            opened(tokio::time::timeout(LIMIT, read_stored_watcher_adoption(&self.state, request, authentication))
                .await.expect("a read never waits for its own lock")).await
        }
    }

    /// The end that a "blocked" answer names. Everything else of the answer is checked here.
    fn blocked_until(answer: &(StatusCode, serde_json::Value), label: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        let (status, body) = answer;
        assert_eq!(*status, StatusCode::CONFLICT, "{label}: {body}");
        assert_eq!(body["error"], "HSK-409-WATCHER-BLOCKED-BY-OTHER-OPERATION", "{label}");
        assert_eq!(body["reason"], "watcher_blocked_by_other_operation", "{label}");
        assert!(body["detail"].as_str().is_some_and(|detail| !detail.is_empty()), "{label}");
        let until = body.get("blocked_until").unwrap_or_else(|| panic!("{label}: the field is always there"));
        until.as_str().map(|until| until.parse().expect("a time"))
    }

    /// Red when an operation that did nothing, because another one was first, is answered as uncertain, and when an
    /// operation that did lose its answer is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_blocked_adoption_is_told_so_and_a_lost_one_stays_uncertain() {
        let case = Case::open("adoption-blocked-answer").await;
        let first = case.begin().await;
        let timed = case.begin_again(&first).await;
        let consuming = case.begin_again(&first).await;
        let finished = case.begin_again(&first).await;
        let open = case.begin_again(&first).await;
        let own_permit = case.begin_again(&first).await;
        let own_entry = case.begin_again(&first).await;

        // Two permits that can still be used: the later end counts.
        case.only_permit(&first, first.id, "adopt", "issued", 5).await;
        case.add_permit(&first, Uuid::now_v7(), "adopt", "issued", 3).await;
        case.work(&timed).await;
        let told = case.answer(&timed).await;
        let until = blocked_until(&told, "unused permits").expect("their end is known");
        let ahead = until - chrono::Utc::now();
        assert!(ahead > chrono::Duration::minutes(3) && ahead <= chrono::Duration::minutes(5), "{ahead}");
        assert_eq!(case.answer_after_restart(&timed.request, &timed.authentication).await, told, "after a restart");

        // One that is in use or was used has no end, also beside one that has.
        for (operation, state) in [(&consuming, "consuming"), (&finished, "finalized")] {
            case.only_permit(&first, first.id, "adopt", state, 5).await;
            case.add_permit(&first, Uuid::now_v7(), "adopt", "issued", 5).await;
            case.work(operation).await;
            assert_eq!(blocked_until(&case.answer(operation).await, state), None, "{state}");
        }

        // Neither has an admission that is open, although its permit ends.
        case.only_permit(&first, first.id, "adopt", "issued", 5).await;
        case.storage.open_watcher_admission(case.prepare(&first).await);
        case.work(&open).await;
        assert_eq!(blocked_until(&case.answer(&open).await, "open entry"), None, "open entry");
        case.storage.report_watcher_admission_end(first.id, Some(false)).await;

        // The answer to an operation id does not change when the way is free again.
        case.admin("DELETE palmistry_watcher_operation_permit;".to_owned()).await;
        assert_eq!(case.answer(&timed).await, told, "the other operations are gone");

        // An operation with a permit of its own has lost its answer, whatever else stands in the way.
        case.only_permit(&first, own_permit.id, "adopt", "issued", 5).await;
        case.add_permit(&first, Uuid::now_v7(), "adopt", "issued", 5).await;
        case.work(&own_permit).await;
        for (status, body) in [
            case.answer(&own_permit).await,
            case.answer_after_restart(&own_permit.request, &own_permit.authentication).await,
        ] {
            assert_eq!((status, &body["adoption_status"]), (StatusCode::ACCEPTED, &json!("UNCERTAIN")));
        }
        // So has one with an entry of its own, before its permit can be seen.
        case.only_permit(&first, Uuid::now_v7(), "adopt", "issued", 5).await;
        case.storage.open_watcher_admission(case.prepare(&own_entry).await);
        assert_eq!(
            case.obstacle(&own_entry).await.as_deref(),
            Some("same-operation admission controller exists; canonical receipt unavailable"),
        );
        case.storage.report_watcher_admission_end(own_entry.id, Some(false)).await;

        // Without the right to the watcher there is no such answer.
        for operation in [&first, &own_entry] {
            spawn_adoption_worker(&operation.owner, async { Ok(()) });
            assert!(worker_ended(operation).await, "the worker ends");
        }
        tokio::time::timeout(LIMIT, case.storage.revoke_grant(&first.grant)).await
            .expect("the revocation does not wait").expect("the revocation");
        let (status, body) = case.answer(&timed).await;
        assert_eq!((status, &body["error"]), (StatusCode::FORBIDDEN, &json!("HSK-403-PROTECTED-RESOURCE")));
        drop((first, timed, consuming, finished, open, own_permit, own_entry));
        case.close().await;
    }

    /// Red when the answer "blocked" is given before the right to the watcher is proven: it would tell a stranger that
    /// the watcher exists.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_blocked_foreign_watcher_is_answered_like_an_unknown_one() {
        let case = Case::open("adoption-blocked-foreign").await;
        let stranger = case.fixture.colleague("stranger").await.expect("another person of the same account");
        let stranger = case.authentication(&stranger).await;
        let operation = case.begin().await;
        case.only_permit(&operation, Uuid::now_v7(), "adopt", "issued", 5).await;
        let blocked = operation.request.clone();
        let mut unknown = operation.request.clone();
        unknown.adopt_existing.as_mut().expect("the watcher of the request").process_uuid = Uuid::now_v7();

        let own = case.answer_after_restart(&blocked, &operation.authentication).await;
        assert!(blocked_until(&own, "the own watcher").is_some(), "the watcher is blocked");
        let foreign = case.answer_after_restart(&blocked, &stranger).await;
        assert_eq!((foreign.0, &foreign.1["error"]), (StatusCode::FORBIDDEN, &json!("HSK-403-PROTECTED-RESOURCE")));
        assert_eq!(foreign, case.answer_after_restart(&unknown, &stranger).await, "word for word");
        assert_eq!(foreign, case.answer_after_restart(&unknown, &operation.authentication).await, "word for word");
        drop(operation);
        case.close().await;
    }

    /// Red when the look for the custodian, which comes before the permit is written, takes one of another login of the
    /// same person. The rules of the database do not show it to that login either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_custodian_of_another_login_is_refused_before_a_permit_is_written() {
        let case = Case::open("adoption-custodian-login").await;
        let other = case.fixture.another_login().await.expect("another login of the same person");
        let other = case.authentication(&other).await;
        let operation = case.begin().await;
        let first = case.authority(&operation);
        let second = capture_adoption_authority(&case.state, &other, Uuid::now_v7(), first.watcher_id()).await
            .expect("the other login has the same right");
        case.prepare(&operation).await;
        let evidence = match &*operation.owner.preparation.lock().unwrap() {
            AdoptionPreparation::Verified { _evidence, .. } =>
                _evidence.canonical_evidence(&operation.request).expect("the evidence"),
            _ => panic!("the watcher has answered"),
        };
        let adopt = operation.request.adopt_existing.as_ref().expect("the watcher of the request");
        let parent_created = i64::try_from(adopt.parent_os_creation_time_100ns).expect("creation time of the parent");
        let key = SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes();
        let (verifier, start) = original_watcher(&operation.request, key);
        let exact = first.exact_scope();
        store_custodian(&case.storage, StoredCustodian {
            custodian_registration_id: "custodian-of-the-first-login".to_owned(),
            process_uuid: verifier.process_uuid, session_id: verifier.session_id, launch_nonce: verifier.launch_nonce,
            parent_pid: verifier.parent_pid, watcher_pid: verifier.watcher_pid,
            parent_creation_time_100ns: parent_created,
            watcher_creation_time_100ns: verifier.watcher_creation_time_100ns,
            executable_sha256: verifier.executable_sha256.clone(), verifying_key_hex: verifier.verifying_key_hex.clone(),
            original_started_at: start.started_at.to_rfc3339(), original_start_hash: "33".repeat(32),
            owner_account_id: exact.owner_account_id.to_string(), actor_principal_id: exact.actor_principal_id.to_string(),
            authenticated_session_id: exact.authenticated_session_id.to_string(),
            access_space_id: exact.access_space_id.to_string(), workspace_id: exact.workspace_id.as_str().to_owned(),
            authority_resource_id: first.record_user_scope().resource_id,
            authority_parent_resource_id: first.workspace_parent().id.clone(),
            original_start: serde_json::to_value(&start).expect("the START as JSON"),
        }).await;

        for (authority, found, label) in [(&first, true, "the same login"), (&second, false, "another login")] {
            let store = crate::storage::surreal::SurrealPalmistryStore::new_exact(
                case.storage.clone(), authority.exact_scope().clone(),
            );
            let input = store.resolve_canonical_watcher_adoption_input(
                authority, None, verifier.clone(), parent_created, evidence.clone(),
            ).await.unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(input.is_some(), found, "{label}");
        }
        drop((first, second, operation));
        case.close().await;
    }

    /// What a login needs to send its own statement to the database.
    fn login_scope(login: &AuthenticatedModelLaneFixture) -> crate::storage::surreal::resource_authority::RecordUserScope {
        crate::storage::surreal::resource_authority::RecordUserScope {
            grant_id: None, workspace_id: Some(login.identity.workspace_id.clone()),
            session_token: login.identity.session_token.clone(),
            channel_binding_hash: Some(login.identity.channel_binding_hash.clone()),
            resource_id: String::new(), session_id: login.identity.session_id.clone(),
            capability_id: ADOPT.to_owned(), action: ResourceAction::Create,
        }
    }

    /// A request for a watcher with times that a running system can have.
    fn watcher_request(watcher: Uuid) -> PalmistryLaunchRequest {
        let mut request = super::adoption_wire_tests::request();
        let adopt = request.adopt_existing.as_mut().expect("the watcher of the request");
        adopt.process_uuid = watcher;
        adopt.os_creation_time_100ns =
            UNIX_EPOCH_AS_FILETIME + u64::try_from(WATCHER_STARTED).expect("after 1970") * 10_000_000;
        adopt.parent_os_creation_time_100ns = adopt.os_creation_time_100ns - 10_000_000;
        request
    }

    fn with_changes(values: &serde_json::Value, changes: &serde_json::Value) -> serde_json::Value {
        let mut changed = values.clone();
        for (name, value) in changes.as_object().expect("the changed values") {
            changed[name.as_str()] = value.clone();
        }
        changed
    }

    impl Case {
        /// Sends a statement as `login` and answers whether `record` is there afterwards, with the answer as text.
        async fn stored_by(
            &self, login: &AuthenticatedModelLaneFixture, statement: &'static str, values: &serde_json::Value,
            record: &str,
        ) -> (bool, String) {
            let values = values.clone();
            let answer = self.storage.with_record_user_scope(
                login_scope(login),
                self.storage.with_data_operation(move |database| Box::pin(async move {
                    database.query_values::<serde_json::Value, _>(statement, values).await
                })),
            ).await;
            let mut there = self.storage.test_admin_query(format!("RETURN record::exists({record});")).await
                .expect("look for the record");
            (there.take::<Option<bool>>(0).expect("yes or no") == Some(true), format!("{answer:?}"))
        }
    }

    /// The four rows of the registration of a watcher. An ordinary login cannot write them, and one with the permit
    /// only with the values of the permit. The private login itself needs a real watcher, so the one function that asks
    /// for it says yes here. The last part is red without the lock on the reserved words: the general rules of the
    /// ledger say yes there to every event, as a wider rule of another patch might.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_only_a_permit_registers_a_watcher_and_only_with_its_own_values() {
        const RESOURCE: &str = "CREATE type::record('protected_resources', $watcher_resource) SET \
            resource_kind = 'palmistry_watcher', external_resource_id = $watcher, owner_account_id = $auth.account_id, \
            created_by_principal_id = $auth.principal_id, created_in_session_id = $auth.id, \
            access_space_id = $auth.access_space_id, \
            parent_resource_id = type::record('protected_resources', $workspace_resource), \
            creator_grant_id = type::record('resource_grants', $watcher_grant), schema_version = 1, \
            lifecycle_state = 'active', policy_version = $auth.policy_version, classification = $classification, \
            storage_locator_hash = $locator_hash, created_at = time::now(), updated_at = time::now() RETURN NONE;";
        const GRANT: &str = "CREATE type::record('resource_grants', $watcher_grant) SET \
            account_id = $auth.account_id, principal_id = $auth.principal_id, access_space_id = $auth.access_space_id, \
            resource_id = type::record('protected_resources', $granted_resource), actions = $actions, \
            capability_ids = $capability_ids, delegation_chain = $auth.delegation_chain, status = 'active', \
            grant_version = 1, policy_version = $auth.policy_version, \
            expires_at = type::datetime($grant_expires_at), created_at = time::now(), updated_at = time::now() \
            RETURN NONE;";
        const RECEIPT: &str = "CREATE type::record('kernel_event_ledger', $event_key) SET \
            event_id = $event_key, event_version = '1', kernel_task_run_id = $operation, session_run_id = $diagnostic, \
            aggregate_type = 'palmistry_watcher_registration', aggregate_id = $watcher, \
            idempotency_key = 'palmistry-register:' + $operation, event_type = 'PALMISTRY_WATCHER_REGISTERED', \
            actor_kind = $actor_kind, actor_id = $actor_id, payload_hash = $input_hash, \
            source_component = 'palmistry_registration', payload = $event_payload, wsids = [$workspace], \
            owner_account_id = $owner, actor_principal_id = $person, authenticated_session_id = $login, \
            access_space_id = $space, workspace_id = $workspace, \
            authority_resource_id = type::record('protected_resources', $watcher_resource), \
            authority_parent_resource_id = type::record('protected_resources', $workspace_resource), \
            authority_grant_id = type::record('resource_grants', $watcher_grant), authority_session_id = $auth.id, \
            authority_capability_id = 'diagnostics.watcher.adopt_existing', authority_action = 'create' RETURN NONE;";
        const CUSTODIAN: &str = "CREATE type::record('palmistry_watcher_custodian', $custodian) SET \
            registration_operation_id = type::uuid($operation), process_uuid = type::uuid($watcher), \
            diagnostic_session_id = type::uuid($diagnostic), launch_nonce = type::uuid($launch_nonce), \
            parent_pid = $parent_pid, watcher_pid = $watcher_pid, parent_creation_time_100ns = $parent_created, \
            watcher_creation_time_100ns = $watcher_created, executable_sha256 = $executable_sha256, \
            verifying_key_hex = $verifying_key_hex, original_started_at = type::datetime($original_start.started_at), \
            original_start_hash = $original_start_hash, verifier_record_id = $verifier, owner_account_id = $owner, \
            actor_principal_id = $person, authenticated_session_id = $login, access_space_id = $space, \
            workspace_id = $workspace, \
            authority_resource_id = type::record('protected_resources', $watcher_resource), \
            authority_parent_resource_id = type::record('protected_resources', $workspace_resource), \
            original_start = $original_start, signed_native_registration_evidence = $evidence RETURN NONE;";
        const EVENT: &str = "CREATE type::record('kernel_event_ledger', $event_key) SET \
            event_id = $event_key, event_version = '1', kernel_task_run_id = 'test', session_run_id = 'test', \
            aggregate_type = $aggregate, aggregate_id = 'test', idempotency_key = $key, event_type = $kind, \
            actor_kind = 'operator', actor_id = 'test', payload_hash = $input_hash, source_component = $source, \
            payload = {}, wsids = [$workspace] RETURN NONE;";

        let case = Case::open("watcher-registration").await;
        let login = case.fixture.another_login().await.expect("a login of the person");
        let identity = &login.identity;
        let (operation, watcher) = (Uuid::now_v7(), Uuid::now_v7());
        let request = watcher_request(watcher);
        let (verifier, start) = original_watcher(&request, [0x22; 32]);
        let scope = json!({
            "owner_account_id": identity.account_id, "actor_principal_id": identity.principal_id,
            "authenticated_session_id": identity.session_id, "access_space_id": identity.access_space_id,
            "workspace_id": identity.workspace_id,
        });
        let mut original_start = serde_json::to_value(&start).expect("the START as JSON");
        original_start["metadata_jsonb"] = with_changes(&original_start["metadata_jsonb"], &scope);
        let mut answer = case.storage.test_admin_query(format!(
            "SELECT VALUE [record::id(id), record::id(creator_grant_id)] FROM protected_resources \
             WHERE resource_kind = 'workspace' AND external_resource_id = '{}';", identity.workspace_id,
        )).await.expect("read the workspace");
        let workspace = answer.take::<Vec<Vec<String>>>(0).expect("the workspace and its grant").remove(0);
        let parent_created = verifier.watcher_creation_time_100ns - 10_000_000;
        let watcher_resource = Uuid::now_v7();
        // In two parts: one would pass the recursion limit of the macro.
        let values = with_changes(&json!({
            "operation": operation, "watcher": watcher, "watcher_resource": watcher_resource,
            "granted_resource": watcher_resource,
            "watcher_grant": Uuid::now_v7(), "workspace_resource": workspace[0], "classification": "account_private",
            "locator_hash": "66".repeat(32), "actions": ["reconcile"], "capability_ids": [ADOPT],
            "grant_expires_at": (chrono::Utc::now() + chrono::Duration::minutes(20)).to_rfc3339(),
            "event_key": format!("evt-palmistry-register-{operation}"), "diagnostic": verifier.session_id,
            "actor_kind": identity.actor_kind, "actor_id": identity.actor_id, "input_hash": "44".repeat(32),
            "event_payload": { "operation_id": operation, "process_uuid": watcher },
        }), &json!({
            "owner": identity.account_id, "person": identity.principal_id, "login": identity.session_id,
            "space": identity.access_space_id, "workspace": identity.workspace_id, "custodian": "registered-custodian",
            "launch_nonce": verifier.launch_nonce, "parent_pid": verifier.parent_pid,
            "watcher_pid": verifier.watcher_pid, "parent_created": parent_created,
            "watcher_created": verifier.watcher_creation_time_100ns, "executable_sha256": verifier.executable_sha256,
            "verifying_key_hex": verifier.verifying_key_hex, "original_start": original_start,
            "original_start_hash": "33".repeat(32), "verifier": "registered-verifier",
            "evidence": { "signature": "test" }, "parent_grant": workspace[1],
        }));
        let mut foreign_start = original_start.clone();
        foreign_start["owner_role"] = json!("another");
        // Each row with its table, the value that names it, and changes that the permit does not allow.
        let rows = [
            (RESOURCE, "protected_resources", "watcher_resource", vec![
                json!({ "watcher_resource": Uuid::now_v7() }), json!({ "watcher": Uuid::now_v7() }),
                json!({ "watcher_grant": Uuid::now_v7() }), json!({ "classification": "private" }),
            ]),
            (GRANT, "resource_grants", "watcher_grant", vec![
                json!({ "granted_resource": values["workspace_resource"] }),
                json!({ "actions": ["reconcile", "read"] }), json!({ "capability_ids": [ADOPT, "fs.write"] }),
                json!({ "grant_expires_at": (chrono::Utc::now() + chrono::Duration::hours(9)).to_rfc3339() }),
            ]),
            (RECEIPT, "kernel_event_ledger", "event_key", vec![
                json!({ "event_payload": { "operation_id": operation } }), json!({ "input_hash": "55".repeat(32) }),
            ]),
            (CUSTODIAN, "palmistry_watcher_custodian", "custodian", vec![
                json!({ "original_start": foreign_start }), json!({ "verifying_key_hex": "77".repeat(32) }),
                json!({ "login": case.fixture.identity.session_id }),
            ]),
        ];
        let record = |table: &str, name: &str, values: &serde_json::Value| {
            let id = values[name].as_str().expect("the id of the row");
            format!("type::record('{table}', '{id}')")
        };
        for &(statement, table, name, _) in &rows {
            let (stored, _) = case.stored_by(&login, statement, &values, &record(table, name, &values)).await;
            assert!(!stored, "{table} without a permit");
        }

        let mut permit = values.clone();
        permit["manifest"] = json!({
            "purpose": "register", "operation_id": operation,
            "verifier": {
                "process_uuid": watcher, "session_id": verifier.session_id, "launch_nonce": verifier.launch_nonce,
                "parent_pid": verifier.parent_pid, "watcher_pid": verifier.watcher_pid,
                "watcher_creation_time_100ns": verifier.watcher_creation_time_100ns,
                "executable_sha256": verifier.executable_sha256, "verifying_key_hex": verifier.verifying_key_hex,
            },
            "parent_creation_time_100ns": parent_created, "original_start": original_start,
            "original_start_hash": values["original_start_hash"], "custodian_record_id": values["custodian"],
            "verifier_record_id": values["verifier"], "signed_native_evidence": values["evidence"],
            "parent_grant_id": values["parent_grant"], "grant_expires_at": values["grant_expires_at"],
            "ledger_record_id": values["event_key"], "event_payload": values["event_payload"],
            "input_hash": values["input_hash"],
        });
        case.storage.test_admin_query_bound(
            "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_actual_identity($permit: object) { RETURN true; }; \
             CREATE palmistry_watcher_operation_permit SET operation_id = type::uuid($operation), \
                purpose = 'register', state = 'consuming', a_access = 'palmistry_watcher_admission', \
                a_auth = type::record('authenticated_sessions', $login), a_token_id = 'test', a_jti = 'test', \
                key_version = 'test', expires_at = time::now() + 5m, manifest_hash = $input_hash, \
                manifest = $manifest, owner_account_id = $owner, actor_principal_id = $person, \
                authenticated_session_id = $login, access_space_id = $space, workspace_id = $workspace, \
                authority_resource_id = type::record('protected_resources', $watcher_resource), \
                authority_parent_resource_id = type::record('protected_resources', $workspace_resource), \
                authority_grant_id = type::record('resource_grants', $watcher_grant), \
                authority_session_id = type::record('authenticated_sessions', $login), \
                authority_capability_id = 'diagnostics.watcher.adopt_existing', authority_action = 'reconcile', \
                grant_version = 1;".to_owned(),
            permit,
        ).await.expect("send the permit").check().expect("the permit is stored");
        for &(statement, table, name, ref changes) in &rows {
            for change in changes {
                let changed = with_changes(&values, change);
                let (stored, _) = case.stored_by(&login, statement, &changed, &record(table, name, &changed)).await;
                assert!(!stored, "{table} with another value than the permit: {change}");
            }
            let (stored, answer) = case.stored_by(&login, statement, &values, &record(table, name, &values)).await;
            assert!(stored, "{table} with the values of the permit: {answer}");
        }

        case.admin(
            "DELETE palmistry_watcher_operation_permit; \
             DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt($capability: option<string>, $event_type: string, \
                $source: string, $aggregate: string, $payload: object, $wsids: array<string>) { RETURN true; }; \
             DEFINE FUNCTION OVERWRITE fn::mt109_ledger_producer($resource: option<record<protected_resources>>, \
                $session: option<record<authenticated_sessions>>, $capability: option<string>, \
                $action: option<string>, $wsids: array<string>) { RETURN true; }; \
             DEFINE FUNCTION OVERWRITE fn::mt153_loom_asset_receipt($row: object, $write: bool, $original: any) { \
                RETURN true; };".to_owned(),
        ).await;
        for (name, word, open) in [
            ("source", "test", true), ("aggregate", "loom_asset", true),
            ("source", "palmistry_registration", false), ("source", "palmistry_recovery", false),
            ("kind", "PALMISTRY_WATCHER_REGISTERED", false), ("kind", "PALMISTRY_WATCHER_REPORT_IMPORTED", false),
            ("kind", "PALMISTRY_WATCHER_RETIRED", false),
            ("aggregate", "palmistry_watcher_registration", false),
            ("aggregate", "palmistry_watcher_recovery", false),
            ("aggregate", "palmistry_watcher_retirement", false),
            ("event_key", "evt-palmistry-register-test", false), ("event_key", "evt-palmistry-recovery-test", false),
            ("event_key", "evt-palmistry-retire-test", false),
            ("key", "palmistry-register:test", false), ("key", "palmistry-recovery:test", false),
            ("key", "palmistry-retire:test", false),
        ] {
            let id = Uuid::now_v7();
            // The rule has a branch of its own for the rows of an asset. The lock holds in both.
            let mut row = json!({
                "event_key": format!("evt-{id}"), "key": format!("test:{id}"), "kind": "TEST", "source": "test",
                "aggregate": "loom_asset", "input_hash": "44".repeat(32), "workspace": identity.workspace_id,
            });
            row[name] = json!(word);
            if word == "test" {
                row["aggregate"] = json!("test");
            }
            let (stored, answer) =
                case.stored_by(&login, EVENT, &row, &record("kernel_event_ledger", "event_key", &row)).await;
            assert_eq!(stored, open, "{name} {word}: {answer}");
        }
        drop(login);
        case.close().await;
    }

    /// Red when the rows of a watcher are shown to another login of the same person, whose grant to the watcher still
    /// lives, or to another person. After the proven end, and not before, another login of the same person reads what the
    /// import of a crash report needs. It retires the verifier only behind the receipt, and does not choose the time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_the_rows_of_a_watcher_are_read_only_by_its_own_login() {
        let case = Case::open("watcher-rows").await;
        const RETIRE: &str = "UPDATE palmistry_durable_verifier SET retired_at = d'2001-02-03T04:05:06Z' RETURN NONE;";
        let other_login = case.fixture.another_login().await.expect("another login of the same person");
        let second = login_scope(&other_login);
        let stranger = login_scope(&case.fixture.colleague("stranger").await.expect("another person"));
        let operation = case.begin().await;
        let authority = case.authority(&operation);
        let (login, exact) = (authority.record_user_scope(), authority.exact_scope());
        let (verifier, start) = original_watcher(&operation.request, [0x22; 32]);
        store_custodian(&case.storage, StoredCustodian {
            custodian_registration_id: "custodian".to_owned(),
            process_uuid: verifier.process_uuid, session_id: verifier.session_id, launch_nonce: verifier.launch_nonce,
            parent_pid: verifier.parent_pid, watcher_pid: verifier.watcher_pid,
            parent_creation_time_100ns: verifier.watcher_creation_time_100ns - 10_000_000,
            watcher_creation_time_100ns: verifier.watcher_creation_time_100ns,
            executable_sha256: verifier.executable_sha256.clone(), verifying_key_hex: verifier.verifying_key_hex.clone(),
            original_started_at: start.started_at.to_rfc3339(), original_start_hash: "33".repeat(32),
            owner_account_id: exact.owner_account_id.to_string(), actor_principal_id: exact.actor_principal_id.to_string(),
            authenticated_session_id: exact.authenticated_session_id.to_string(),
            access_space_id: exact.access_space_id.to_string(), workspace_id: exact.workspace_id.as_str().to_owned(),
            authority_resource_id: login.resource_id.clone(),
            authority_parent_resource_id: authority.workspace_parent().id.clone(),
            original_start: serde_json::to_value(&start).expect("the START as JSON"),
        }).await;
        case.only_permit(&operation, operation.id, "register", "finalized", 5).await;
        // The comparison of the START with the original is not asked here.
        case.storage.test_admin_query_bound(
            "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_start_matches($row: object, $original: object) { \
                RETURN true; }; \
             LET $c = (SELECT * FROM palmistry_watcher_custodian)[0]; \
             LET $grant = type::record('resource_grants', $grant_id); \
             LET $login = type::record('authenticated_sessions', $c.authenticated_session_id); \
             LET $ledger_row = type::record('kernel_event_ledger', 'evt-palmistry-register-' + $operation); \
             CREATE $ledger_row SET event_id = record::id($ledger_row), event_version = '1', kernel_task_run_id = $operation, \
                session_run_id = <string>$c.diagnostic_session_id, aggregate_type = 'palmistry_watcher_registration', \
                aggregate_id = <string>$c.process_uuid, idempotency_key = 'palmistry-register:' + $operation, \
                event_type = 'PALMISTRY_WATCHER_REGISTERED', actor_kind = 'operator', actor_id = 'test', \
                payload_hash = $c.original_start_hash, source_component = 'palmistry_registration', \
                payload = { operation_id: $operation, process_uuid: <string>$c.process_uuid }, \
                wsids = [$c.workspace_id], \
                owner_account_id = $c.owner_account_id, actor_principal_id = $c.actor_principal_id, \
                authenticated_session_id = $c.authenticated_session_id, access_space_id = $c.access_space_id, \
                workspace_id = $c.workspace_id, authority_resource_id = $c.authority_resource_id, \
                authority_parent_resource_id = $c.authority_parent_resource_id, authority_grant_id = $grant, \
                authority_session_id = $login, authority_capability_id = 'diagnostics.watcher.adopt_existing', \
                authority_action = 'create'; \
             CREATE type::record('palmistry_durable_verifier', $c.verifier_record_id) SET \
                session_id = $c.diagnostic_session_id, launch_nonce = $c.launch_nonce, parent_pid = $c.parent_pid, \
                watcher_pid = $c.watcher_pid, watcher_creation_time_100ns = $c.watcher_creation_time_100ns, \
                process_uuid = $c.process_uuid, executable_sha256 = $c.executable_sha256, \
                verifying_key_hex = $c.verifying_key_hex, event_ledger_event_id = $ledger_row, \
                owner_account_id = $c.owner_account_id, actor_principal_id = $c.actor_principal_id, \
                authenticated_session_id = $c.authenticated_session_id, access_space_id = $c.access_space_id, \
                workspace_id = $c.workspace_id; \
             CREATE type::record('kernel_process_lifecycle', <string>$c.process_uuid) SET \
                process_uuid = $c.process_uuid, os_pid = $c.watcher_pid, \
                parent_session_id = <string>$c.diagnostic_session_id, sandbox_adapter_id = 'palmistry_watcher', \
                engine_kind = 'helper_subprocess', owner_role = 'handshake-native', \
                started_at = $c.original_started_at, \
                metadata = { os_creation_time_100ns: $c.watcher_creation_time_100ns, \
                    palmistry_original_start_hash: $c.original_start_hash }, owner_account_id = $c.owner_account_id, \
                actor_principal_id = $c.actor_principal_id, authenticated_session_id = $c.authenticated_session_id, \
                access_space_id = $c.access_space_id, workspace_id = $c.workspace_id; \
             CREATE type::record('palmistry_watcher_adoption', 'palmistry-adopt-' + $operation) SET \
                operation_id = type::uuid($operation), process_uuid = $c.process_uuid, \
                diagnostic_session_id = $c.diagnostic_session_id, launch_nonce = $c.launch_nonce, \
                original_started_at = $c.original_started_at, original_custodian = $c.id, \
                verifier = type::record('palmistry_durable_verifier', $c.verifier_record_id), \
                event_ledger_event_id = $ledger_row, input_hash = $c.original_start_hash, \
                owner_account_id = $c.owner_account_id, actor_principal_id = $c.actor_principal_id, \
                authenticated_session_id = $c.authenticated_session_id, access_space_id = $c.access_space_id, \
                workspace_id = $c.workspace_id, authority_resource_id = $c.authority_resource_id, \
                authority_parent_resource_id = $c.authority_parent_resource_id, authority_grant_id = $grant, \
                authority_session_id = $login, authority_capability_id = 'diagnostics.watcher.adopt_existing', \
                authority_action = 'reconcile', start_record_id = <string>$c.process_uuid;".to_owned(),
            json!({ "operation": operation.id, "grant_id": operation.grant }),
        ).await.expect("send the rows").check().expect("the rows are stored");

        // While its right to the watcher has expired, the own login does not see the running process. A read with its
        // right to the Workspace also asks the rule for model processes, which must leave the row out without an error.
        let set_end = |end: &str| format!(
            "UPDATE type::record('resource_grants', '{}') SET expires_at = {end};", operation.grant,
        );
        let read = case.storage.authorize_protected_resource(
            crate::storage::surreal::resource_authority::AuthorizationRequest {
                session_token: login.session_token.clone(), channel_binding_hash: login.channel_binding_hash.clone(),
                capability_id: "fs.read".to_owned(), resource_kind: ResourceKind::Workspace,
                external_resource_id: exact.workspace_id.as_str().to_owned(), action: ResourceAction::Read,
            },
        ).await.expect("the right to read the Workspace");
        case.admin(set_end("time::now() - 1m")).await;
        let mut reader = login.clone();
        reader.grant_id = Some(read.grant_id);
        reader.resource_id = read.resource_id;
        reader.capability_id = "fs.read".to_owned();
        reader.action = ResourceAction::Read;
        let found = case.storage.with_record_user_scope(
            reader,
            case.storage.with_data_operation(|database| Box::pin(async move {
                database.query_values::<String, _>(
                    "SELECT VALUE <string>process_uuid FROM kernel_process_lifecycle;", json!({}),
                ).await
            })),
        ).await.expect("read the processes without the right to the watcher");
        assert!(found.is_empty(), "{found:?}");
        case.admin(set_end("NONE")).await;

        for ended in [false, true] {
            if ended {
                case.admin("UPDATE kernel_process_lifecycle SET stopped_at = time::now(), \
                    stop_reason = 'observed_ended';".to_owned()).await;
            }
            for (scope, before, after, reader) in [
                (&login, 1, 1, "its own login"), (&second, 0, 1, "another login of the person"),
                (&stranger, 0, 0, "another person"),
            ] {
                // The last three are not needed for an import, so another login never reads them.
                for (look, needed) in [
                    ("SELECT VALUE <string>process_uuid FROM palmistry_watcher_custodian;", true),
                    ("SELECT VALUE <string>process_uuid FROM palmistry_durable_verifier;", true),
                    ("SELECT VALUE <string>process_uuid FROM kernel_process_lifecycle;", true),
                    ("SELECT VALUE <string>process_uuid FROM palmistry_watcher_adoption;", false),
                    ("SELECT VALUE <string>operation_id FROM palmistry_watcher_operation_permit;", false),
                    ("SELECT VALUE event_type FROM kernel_event_ledger \
                      WHERE source_component = 'palmistry_registration';", false),
                ] {
                    let rows = if ended && needed { after } else { before };
                    let found = case.storage.with_record_user_scope(
                        scope.clone(),
                        case.storage.with_data_operation(move |database| Box::pin(async move {
                            database.query_values::<String, _>(look, json!({})).await
                        })),
                    ).await.unwrap_or_else(|error| panic!("{reader}, ended {ended}: {look} {error}"));
                    assert_eq!(found.len(), rows, "{reader}, ended {ended}: {look}");
                }
            }
        }

        for receipt in [false, true] {
            if receipt {
                case.admin("LET $c = (SELECT * FROM palmistry_watcher_custodian)[0]; \
                    LET $receipt = type::record('kernel_event_ledger', 'evt-palmistry-retire-' + <string>$c.process_uuid); \
                    CREATE $receipt SET event_id = record::id($receipt), event_version = '1', kernel_task_run_id = 'test', \
                        session_run_id = <string>$c.diagnostic_session_id, aggregate_type = 'palmistry_watcher_retirement', \
                        aggregate_id = <string>$c.process_uuid, \
                        idempotency_key = 'palmistry-retire:' + <string>$c.process_uuid, \
                        event_type = 'PALMISTRY_WATCHER_RETIRED', actor_kind = 'operator', actor_id = 'test', \
                        payload_hash = $c.original_start_hash, source_component = 'palmistry_recovery', \
                        payload = { custodian_registration_id: record::id($c.id), reason: 'report_imported' }, \
                        wsids = [$c.workspace_id], owner_account_id = $c.owner_account_id, \
                        actor_principal_id = $c.actor_principal_id, authenticated_session_id = $c.authenticated_session_id, \
                        access_space_id = $c.access_space_id, workspace_id = $c.workspace_id, \
                        authority_resource_id = $c.authority_parent_resource_id, \
                        authority_capability_id = 'fs.write', authority_action = 'create';"
                    .to_owned()).await;
                let read = case.storage.with_record_user_scope(
                    second.clone(),
                    case.storage.with_data_operation(|database| Box::pin(async move {
                        database.query_values::<String, _>(
                            "SELECT VALUE event_type FROM kernel_event_ledger WHERE source_component = 'palmistry_recovery';",
                            json!({}),
                        ).await
                    })),
                ).await.expect("read the receipt as another login of the person");
                assert_eq!(read, ["PALMISTRY_WATCHER_RETIRED"]);
            }
            let (_, answer) = case.stored_by(
                &other_login, RETIRE, &json!({}), "type::record('palmistry_durable_verifier', 'none')",
            ).await;
            let mut found = case.storage.test_admin_query(
                "SELECT VALUE <string>process_uuid FROM palmistry_durable_verifier WHERE retired_at > time::now() - 1h;"
                    .to_owned(),
            ).await.expect("read the verifier");
            let retired = found.take::<Vec<String>>(0).expect("the retired verifier").len() == 1;
            assert_eq!(retired, receipt, "retired now, with the receipt {receipt}: {answer}");
        }
        drop(other_login);
        drop((authority, operation));
        case.close().await;
    }

    /// Red when every failure of the sign-in is answered as a missing one: the app then signs the person out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_login_that_the_store_cannot_check_is_not_a_missing_one() {
        let case = Case::open("adoption-login-answer").await;
        let (token, channel) =
            (case.fixture.identity.session_token.clone(), case.fixture.identity.channel_binding_hash.clone());
        let missing = Some((StatusCode::UNAUTHORIZED, "HSK-401-FR-SESSION"));
        for (token, expected, label) in [(token.clone(), None, "signed in"), ("0".repeat(64), missing, "unknown")] {
            let answer = adoption_login(&case.state, &token, &channel).await;
            assert_eq!(answer.err().map(|error| (error.status, error.code)), expected, "{label}");
        }
        case.storage.shutdown().await.expect("close the store");
        let answer = adoption_login(&case.state, &token, &channel).await;
        assert_eq!(
            answer.err().map(|error| (error.status, error.code)),
            Some((StatusCode::SERVICE_UNAVAILABLE, "PALMISTRY_LAUNCH_UNAVAILABLE")),
        );
        case.close().await;
    }

    /// Red without the guard of the worker: nobody reports its end, so its entry holds the lock and blocks the watcher
    /// for ever. The panic is outside the callback of the transaction, whose own panics are caught.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_panic_during_the_permit_installation_gives_the_authority_lock_back() {
        let case = Case::open("adoption-panic-permit").await;
        let operation = case.begin().await;
        let next = case.begin_again(&operation).await;
        set_engine_fault(operation.id, EngineFault::PanicAtPermitInstallation);
        let prepared = case.prepare(&operation).await;
        let result = tokio::time::timeout(LIMIT, case.storage.run_watcher_admission_worker(prepared)).await
            .expect("the worker ends");
        assert!(result.is_err(), "the worker panicked");
        assert_eq!(case.storage.watcher_admission_end(operation.id), Some(Some(false)), "nothing committed");
        assert_eq!(
            case.obstacle(&operation).await.as_deref(),
            Some("same-operation admission has ended without a commit; the permit may be installed"),
        );

        assert_eq!(case.obstacle(&next).await, None, "the way is free");
        let prepared = case.prepare(&next).await;
        assert!(!case.storage.refuses_watcher_admission(prepared), "a new admission is possible");
        case.storage.report_watcher_admission_end(next.id, Some(false)).await;
        for operation in [&operation, &next] {
            spawn_adoption_worker(&operation.owner, async { Ok(()) });
            assert!(worker_ended(operation).await, "the worker ends");
        }
        assert!(!case.storage.authority_publication_lock_is_held(), "the lock is free");
        case.assert_rights_can_end("panic during the permit installation", &operation).await;
        drop((operation, next));
        case.close().await;
    }

    /// Red without the guard of the worker, and with one that gives the lock back although the commit was sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_panic_after_the_commit_keeps_the_authority_lock_until_the_end_is_known() {
        let case = Case::open("adoption-panic-commit").await;
        let operation = case.begin().await;
        set_engine_fault(operation.id, EngineFault::PanicAfterCommit { looks_fail: true });
        let prepared = case.prepare(&operation).await;
        let result = tokio::time::timeout(LIMIT, case.storage.run_watcher_admission_worker(prepared)).await
            .expect("the worker ends");
        assert!(result.is_err(), "the worker panicked");
        spawn_adoption_worker(&operation.owner, async { Ok(()) });
        assert!(worker_ended(&operation).await, "the worker of the request ends");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(case.storage.watcher_admission_end(operation.id), Some(None), "still unknown");
        case.assert_held("the look has no answer");

        set_engine_fault(operation.id, EngineFault::PanicAfterCommit { looks_fail: false });
        case.assert_rights_can_end("the look has its answer", &operation).await;
        assert_eq!(case.storage.watcher_admission_end(operation.id), Some(Some(false)), "no adoption is stored");
        drop(operation);
        case.close().await;
    }

    /// The status and the word of an answer: its state, or the code of a refusal.
    async fn word_of(answer: Response, state: &str) -> (u16, String) {
        let status = answer.status().as_u16();
        let body = axum::body::to_bytes(answer.into_body(), 64 * 1024).await.expect("the answer");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("the answer as JSON");
        let word = body.get(state).or_else(|| body.get("error")).and_then(|word| word.as_str());
        (status, word.expect("a state or a code").to_owned())
    }

    /// A signed-in person of the tests below.
    struct Person {
        login: AuthenticatedModelLaneFixture,
        authentication: AdoptionCallerAuthentication,
    }

    impl Case {
        async fn person(&self, login: AuthenticatedModelLaneFixture) -> Person {
            let authentication = self.authentication(&login).await;
            Person { login, authentication }
        }

        /// A request to register a watcher that was started now.
        fn registration(&self, person: &Person, watcher: Uuid) -> PalmistryLaunchRequest {
            let mut request = watcher_request(watcher);
            request.mode = PalmistryLaunchMode::RegisterWatcher;
            request.adoption_operation_id = Some(Uuid::now_v7());
            request.adoption_intent = Some(AdoptionIntent::Begin);
            let adopt = request.adopt_existing.as_mut().expect("the watcher of the request");
            let now = u64::try_from(chrono::Utc::now().timestamp_micros()).expect("after 1970") * 10;
            adopt.os_creation_time_100ns = UNIX_EPOCH_AS_FILETIME + now;
            adopt.parent_os_creation_time_100ns = adopt.os_creation_time_100ns - 10_000_000;
            adopt.original_scope = person.login.identity.exact.clone();
            request
        }

        /// The answer as `word_of` gives it.
        async fn register(
            &self, person: &Person, request: &PalmistryLaunchRequest, intent: AdoptionIntent,
        ) -> (u16, String) {
            let mut request = request.clone();
            request.adoption_intent = Some(intent);
            let answer = tokio::time::timeout(
                LIMIT, own_watcher_registration(&self.state, &person.authentication, request),
            ).await.expect("the answer does not wait for a lock").unwrap_or_else(IntoResponse::into_response);
            word_of(answer, "registration_status").await
        }

        /// A reattachment without the look at the operating system: the answer of the watcher is that of `adoption`.
        async fn reattach(&self, person: &Person, adoption: &Operation, request: &PalmistryLaunchRequest) -> (u16, String) {
            let evidence = match &*adoption.owner.preparation.lock().unwrap() {
                AdoptionPreparation::Verified { _evidence, .. } => Arc::clone(_evidence),
                _ => panic!("the watcher has answered"),
            };
            let answer = tokio::time::timeout(LIMIT, async {
                let authority = capture_reattachment_authority(&self.state, &person.authentication, request).await?;
                publish_reattachment(&self.state, &authority, request, &evidence, &|| Ok(())).await
            }).await.expect("the answer does not wait for a lock").unwrap_or_else(IntoResponse::into_response);
            word_of(answer, "adoption_status").await
        }

        /// Sets one of the two settings of the work profile, as the route of the settings does.
        async fn set_work_profile(&self, person: &Person, setting: &str, value: serde_json::Value, revision: i64) {
            use crate::storage::surreal::resource_authority::{AuthorizationRequest, RecordUserScope};
            let identity = &person.login.identity;
            let decision = self.storage.authorize_profiled_resource(&self.fixture.capabilities, AuthorizationRequest {
                session_token: identity.session_token.clone(),
                channel_binding_hash: Some(identity.channel_binding_hash.clone()),
                capability_id: "fs.write".to_owned(), resource_kind: ResourceKind::Workspace,
                external_resource_id: identity.workspace_id.clone(), action: ResourceAction::Update,
            }).await.expect("the right to change the settings");
            let scope = RecordUserScope {
                grant_id: Some(decision.grant_id), resource_id: decision.resource_id,
                capability_id: "fs.write".to_owned(), action: ResourceAction::Update, ..login_scope(&person.login)
            };
            let entry = crate::preferences::work_profile_preference_entry(setting).expect("the setting");
            let workspace = crate::preferences::PreferenceScope::workspace(&identity.workspace_id);
            self.storage.with_record_user_scope(scope, crate::storage::surreal::event_ledger::with_loom_session_receipt(
                KernelActor::Operator(identity.actor_id.clone()), identity.workspace_id.clone(),
                self.storage.preference_set_expected(
                    &workspace, &entry, value, crate::preferences::PreferenceSource::Operator,
                    &identity.actor_id, Some(revision),
                ),
            )).await.expect("the setting is stored");
        }

        /// Runs the real transaction of an operation whose watcher has answered.
        async fn finish(&self, operation: &Operation) {
            let prepared = self.prepare(operation).await;
            let owner = &operation.owner;
            let observed = owner.observed.lock().unwrap().clone().expect("the watcher was seen");
            let recheck = owner.holders.lock().unwrap().recheck.clone().expect("the second look at the watcher");
            let evidence = match &*owner.preparation.lock().unwrap() {
                AdoptionPreparation::Verified { _evidence, .. } => Arc::clone(_evidence),
                _ => panic!("the watcher has answered"),
            };
            let (state, worker_owner) = (self.state.clone(), Arc::clone(owner));
            spawn_adoption_worker(owner, async move {
                publish_owned_watcher_admission(&state, &worker_owner, prepared, observed, recheck, evidence).await
            });
            assert!(worker_ended(operation).await, "the transaction ends without a panic");
        }
    }

    fn work_profiles(name: &str) -> serde_json::Value {
        json!({
            "schema_id": "hsk.work_profiles@1", "registry_id": "profiles", "folded_stub_ids": ["WP-1-Work-Profiles-v1"],
            "profile_storage_ref": "work-profiles.registry", "selected_profile_id": "local",
            "profiles": [{
                "profile_id": "local", "profile_version": 1, "profile_id_is_immutable": true, "display_name": name,
                "created_at_utc": "2026-10-23T00:00:00Z",
                "role_routes": [{ "role_id": "coder", "model_ref": "model", "provider_ref": "local_runtime",
                    "capability_profile_ref": "capabilities" }],
                "autonomy": { "max_auto_actions": 1, "requires_operator_approval_for_promotion": true,
                    "allow_parallel_agents": false, "allow_network": false },
            }],
            "profile_receipts": [], "action_requests": [],
            "product_authority_refs": ["kernel.action_catalog", "kernel.role_turn_isolation",
                "flight_recorder.profile_events", "kernel.workflow_transition_registry"],
            "folded_source_refs": ["WP-1-Work-Profiles-v1"],
        })
    }

    fn chosen_profile(registry_revision: i64) -> serde_json::Value {
        json!({ "profile_id": "local", "profile_version": 1, "role_id": "coder", "registry_revision": registry_revision })
    }

    /// The whole way of a watcher that the app has started: a work profile, the registration, the adoption with the
    /// right that the registration made, and the STOP after its end. Only the look at the operating system and the
    /// answer of the watcher are made up; both transactions run in the engine with their private logins.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_registered_watcher_is_adopted_and_its_end_is_recorded() {
        use crate::preferences::{PREF_WORK_PROFILE_REGISTRY, PREF_WORK_PROFILE_SELECTION};
        let refused = |code: &str| (409, code.to_owned());
        let case = Case::open("watcher-from-the-app").await;
        let person = case.person(case.fixture.another_login().await.expect("a login of the person")).await;
        let watcher = Uuid::now_v7();

        let early = case.registration(&person, watcher);
        assert_eq!(case.register(&person, &early, AdoptionIntent::Read).await, (202, "UNCERTAIN".to_owned()), "unknown");
        let begin = AdoptionIntent::Begin;
        assert_eq!(case.register(&person, &early, begin).await, refused("HSK-409-WATCHER-WORK-PROFILE-NONE"));
        case.set_work_profile(&person, PREF_WORK_PROFILE_REGISTRY, work_profiles("Local"), 0).await;
        case.set_work_profile(&person, PREF_WORK_PROFILE_SELECTION, chosen_profile(1), 0).await;
        assert_eq!(case.register(&person, &early, begin).await, refused("HSK-409-WATCHER-WORK-PROFILE-NONE"),
            "the choice counts only for a watcher that starts after it");

        // The real work: there is no such process, so it ends before it stores anything.
        let failing = case.registration(&person, watcher);
        assert_eq!(case.register(&person, &failing, begin).await, (202, "UNCERTAIN".to_owned()));
        let work = case.state.adoption_operations.lock().unwrap()
            .get(&failing.adoption_operation_id.expect("its id")).expect("the operation").task.lock().unwrap().take();
        tokio::time::timeout(LIMIT, work.expect("the worker")).await.expect("it ends").expect("without a panic");
        assert_eq!(case.register(&person, &failing, AdoptionIntent::Read).await,
            refused("HSK-409-WATCHER-REGISTRATION-ENDED"));

        let request = case.registration(&person, watcher);
        let id = request.adoption_operation_id.expect("the id of the operation");
        let authority = capture_registration_authority(
            &case.state, &person.authentication, id, request.adopt_existing.as_ref().expect("the watcher"),
        ).await.expect("this login may register a watcher");
        let owner = begin_watcher_registration(&case.state, &person.authentication, request.clone(), authority).await
            .expect("the registration begins");
        let operation = Operation {
            id, session: person.login.identity.session_id.clone(), grant: String::new(), request: request.clone(),
            authentication: case.authentication(&person.login).await, owner,
        };
        case.finish(&operation).await;
        assert_eq!(case.register(&person, &request, AdoptionIntent::Read).await, (200, "REGISTERED".to_owned()));
        case.state.adoption_operations.lock().unwrap().remove(&id);
        assert_eq!(case.register(&person, &request, begin).await, (200, "ALREADY_REGISTERED".to_owned()),
            "after a restart of the backend");
        let same_person = case.person(case.fixture.another_login().await.expect("another login")).await;
        for (registrar, label) in [(&person, "a second registration"), (&same_person, "another login")] {
            let again = case.registration(registrar, watcher);
            assert_eq!(case.register(registrar, &again, begin).await,
                refused("HSK-409-WATCHER-ALREADY-REGISTERED"), "{label}");
        }

        let adoption = case.begin_again(&operation).await;
        case.finish(&adoption).await;
        assert_eq!(case.read(&adoption, &adoption.authentication).await, Ok(StatusCode::OK), "the watcher is adopted");
        let row = format!("type::record('kernel_process_lifecycle', '{watcher}')");
        let mut stored = case.storage.test_admin_query(format!(
            "SELECT VALUE [owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, \
                workspace_id, owner_host_scope_id, work_profile_id] FROM {row}; \
             SELECT VALUE [metadata.owner_account_id, metadata.actor_principal_id, \
                metadata.authenticated_session_id, metadata.access_space_id, metadata.workspace_id, '{BACKEND_HOST}', \
                'local'] FROM {row};",
        )).await.expect("read the row of the watcher");
        let columns = stored.take::<Vec<Vec<String>>>(0).expect("the columns").remove(0);
        assert_eq!(columns, stored.take::<Vec<Vec<String>>>(1).expect("the START").remove(0),
            "the START names the scope, the backend and the work profile of its row");
        let identity = &person.login.identity;
        assert_eq!(columns[..5], [&identity.account_id, &identity.principal_id, &identity.session_id,
            &identity.access_space_id, &identity.workspace_id].map(String::clone));
        let run = case.state.ledger.runtime_owner().expect("the run of the backend").runtime_instance_id;
        let scope = crate::process_ledger::ReclaimResourceScope::try_from_stored(
            &identity.account_id, &identity.principal_id, &identity.session_id, &identity.workspace_id,
            &identity.access_space_id,
        ).expect("the scope of the login");
        assert_eq!(crate::process_ledger::ProcessReclaimRuntime::open_row_count(&case.storage, run, &scope).await
            .expect("count the open rows"), 0, "a running watcher does not keep its backend from ending");

        // Another Workspace is opened: the connection and the operation are gone, the record of the admission stays.
        let request = adoption.request.clone();
        assert_eq!(case.reattach(&person, &adoption, &request).await, refused("HSK-409-WATCHER-ADOPTED-BY-THIS-BACKEND"));
        case.state.active.lock().unwrap().clear();
        case.state.adoption_operations.lock().unwrap().clear();
        assert_eq!(case.reattach(&person, &adoption, &request).await, (200, "REATTACHED".to_owned()),
            "after a change of the workspace");

        // The backend starts again: the secret of the app is gone, and nothing is stored about the reattachment.
        case.state.active.lock().unwrap().clear();
        case.storage.forget_watcher_admissions();
        let answer = read_stored_watcher_adoption(&case.state, &request, &person.authentication).await.expect("a read");
        let body = axum::body::to_bytes(answer.into_body(), 64 * 1024).await.expect("the answer");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("the answer as JSON");
        assert_eq!(body["canonical_receipt"]["operation_id"], json!(adoption.id), "the adoption is found again");
        let mut another = request.clone();
        another.adoption_operation_id = Some(Uuid::now_v7());
        assert_eq!(case.reattach(&person, &adoption, &another).await, refused("HSK-409-WATCHER-NOT-ADOPTED"), "its id");
        let mut another = request.clone();
        another.launch_nonce = Uuid::now_v7();
        assert_eq!(case.reattach(&person, &adoption, &another).await, refused("HSK-409-WATCHER-NOT-ADOPTED"), "its facts");
        let mut another = request.clone();
        another.adopt_existing.as_mut().expect("the watcher").original_scope = same_person.login.identity.exact.clone();
        assert_eq!(case.reattach(&same_person, &adoption, &another).await,
            (403, "HSK-403-PROTECTED-RESOURCE".to_owned()), "another login of the same person");
        assert!(case.state.active.lock().unwrap().is_empty(), "no refusal connects the watcher");
        let secret = || match case.state.active.lock().unwrap().get(&request.session_id) {
            Some(LaunchSlot::Active { signing_secret, .. }) => hex::encode(Sha256::digest(signing_secret.as_bytes())),
            _ => panic!("the watcher is connected"),
        };
        assert_eq!(case.reattach(&person, &adoption, &request).await, (200, "REATTACHED".to_owned()));
        let first = secret();
        assert_eq!(case.reattach(&person, &adoption, &request).await, (200, "REATTACHED".to_owned()));
        assert!(first == secret(), "the app keeps its secret");

        let processes = SurrealProcessLedgerStore::new(case.storage.clone());
        let ended = processes.stop_ended_watchers(BACKEND_HOST, &|| false).await.expect("look at the watchers");
        assert_eq!((ended.stopped, ended.row_errors), (1, Vec::<String>::new()), "the watcher has ended");
        let rights = import_rights(&case.state, &person.authentication, &identity.workspace_id).await
            .expect("the right to import");
        let found = case.state.palmistry_store
            .recoverable_watcher(&rights, watcher, request.session_id, &identity.workspace_id).await
            .expect("read the watcher").expect("the import finds the registered watcher");
        assert_eq!((found.verifier.process_uuid, found.host_scope_id.as_deref()), (watcher, Some(BACKEND_HOST)));
        assert_eq!(case.reattach(&person, &adoption, &request).await, refused("HSK-409-WATCHER-NOT-RUNNING"));
        case.admin(format!(
            "UPDATE palmistry_durable_verifier SET retired_at = time::now() WHERE process_uuid = u'{watcher}';"
        )).await;
        assert_eq!(case.reattach(&person, &adoption, &request).await, refused("HSK-409-WATCHER-RETIRED"));
        drop((operation, adoption));
        case.close().await;
    }

    /// Nobody gets a watcher without the rights for it, and no general function of the store makes such a right.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt172_a_registration_needs_its_rights_and_a_fitting_work_profile() {
        use crate::preferences::{PREF_WORK_PROFILE_REGISTRY, PREF_WORK_PROFILE_SELECTION};
        let denied = (403, "HSK-403-PROTECTED-RESOURCE".to_owned());
        let begin = AdoptionIntent::Begin;
        let case = Case::open("watcher-registration-rights").await;
        let person = case.person(case.fixture.another_login().await.expect("a login of the person")).await;
        case.set_work_profile(&person, PREF_WORK_PROFILE_REGISTRY, work_profiles("Local"), 0).await;
        case.set_work_profile(&person, PREF_WORK_PROFILE_SELECTION, chosen_profile(1), 0).await;
        case.set_work_profile(&person, PREF_WORK_PROFILE_REGISTRY, work_profiles("Changed"), 1).await;
        let request = case.registration(&person, Uuid::now_v7());
        assert_eq!(case.register(&person, &request, begin).await,
            (409, "HSK-409-WATCHER-WORK-PROFILE-INVALID".to_owned()), "the choice is for the earlier list");
        case.set_work_profile(&person, PREF_WORK_PROFILE_SELECTION, chosen_profile(2), 1).await;

        let mut elsewhere = case.registration(&person, Uuid::now_v7());
        elsewhere.adopt_existing.as_mut().expect("the watcher").original_scope.workspace_id =
            crate::swarm_orchestration::resource_scope::WorkspaceScopeRef::new(Uuid::now_v7().to_string()).unwrap();
        assert_eq!(case.register(&person, &elsewhere, begin).await, denied, "an unknown workspace");
        let mut foreign = case.registration(&person, Uuid::now_v7());
        foreign.adopt_existing.as_mut().expect("the watcher").original_scope = case.fixture.identity.exact.clone();
        assert_eq!(case.register(&person, &foreign, begin).await, denied, "in the name of another login");

        // This person may write in the workspace, but may not adopt watchers.
        let colleague = case.fixture.colleague("colleague").await.expect("another person of the account");
        case.fixture.grant_to(&colleague, ResourceKind::Workspace, &case.fixture.identity.workspace_id, &[
            ResourceAction::Read, ResourceAction::Create, ResourceAction::Update,
        ]).await.expect("rights in the workspace");
        let colleague = case.person(colleague).await;
        let request = case.registration(&colleague, Uuid::now_v7());
        assert_eq!(case.register(&colleague, &request, begin).await, denied, "without the right to adopt");

        let owner = person_of(&person.login);
        assert!(case.storage.register_protected_resource(
            &owner, ResourceKind::PalmistryWatcher, &Uuid::now_v7().to_string(), None, "private",
        ).await.is_err(), "a watcher is only made by its registration");
        let operation = case.begin().await;
        let watcher = case.authority(&operation).record_user_scope().resource_id;
        let grant = |resource_id: String| case.storage.grant_resource(
            &owner.account_id, &owner.access_space_id, ResourceGrantSpec {
                principal_id: colleague.login.identity.principal_id.clone(), resource_id,
                actions: vec![ResourceAction::Reconcile], capability_ids: vec![ADOPT.to_owned()], expires_at: None,
                delegation_chain: Vec::new(),
            },
        );
        assert!(grant(watcher.clone()).await.is_err(), "the right to a watcher is only made by its registration");
        let mut rights = case.storage.test_admin_query(format!(
            "RETURN array::len(SELECT VALUE id FROM resource_grants \
             WHERE resource_id = type::record('protected_resources', '{watcher}'));"
        )).await.expect("read the rights");
        assert_eq!(rights.take::<Option<i64>>(0).expect("their number"), Some(1), "only the one of the test itself");

        // The same person without the right to create in the workspace.
        case.admin(format!(
            "UPDATE resource_grants SET actions = ['read'] WHERE principal_id = type::record('principals', '{}') \
             AND resource_id.resource_kind = 'workspace';", owner.principal_id,
        )).await;
        let request = case.registration(&person, Uuid::now_v7());
        assert_eq!(case.register(&person, &request, begin).await, denied, "without the right to create");
        drop(operation);
        case.close().await;
    }

    /// The import of the report of an own run. The rows of the watcher are written here as owner of the database. The
    /// report is signed with the key of the watcher, and the login, the rights and the import are those of the product.
    mod own_report_tests {
        use super::*;

        const KEY: [u8; 32] = [7; 32];
        const HOST: &str = "fixture-host";

        struct Watcher {
            verifier: SurrealPalmistryVerifier,
            start: ProcessStart,
            app_birth: i64,
        }

        fn watcher(scope: &crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
            app_pid: u32, app_birth: u64) -> Watcher {
            let mut request = watcher_request(Uuid::now_v7());
            (request.session_id, request.launch_nonce, request.parent_pid) = (Uuid::now_v7(), Uuid::now_v7(), app_pid);
            request.adopt_existing.as_mut().expect("the watcher of the request").original_scope = scope.clone();
            let (verifier, start) =
                original_watcher(&request, SigningKey::from_bytes(&KEY).verifying_key().to_bytes());
            Watcher { verifier, start, app_birth: i64::try_from(app_birth).expect("birth of the app") }
        }

        impl Watcher {
            fn report(&self, key: [u8; 32], changes: serde_json::Value) -> serde_json::Value {
                let of = &self.verifier;
                let mut report = with_changes(&json!({
                    "schema_id": "hsk.palmistry.survivor@1", "record_id": Uuid::now_v7(), "kind": "unexpected_exit",
                    "observed_at_unix_ms": unix_ms_now(), "session_id": of.session_id,
                    "launch_nonce": of.launch_nonce, "process_uuid": of.process_uuid, "host_scope_id": HOST,
                    "watcher_pid": of.watcher_pid, "watcher_creation_time_100ns": of.watcher_creation_time_100ns,
                    "parent_pid": of.parent_pid, "parent_creation_time_100ns": self.app_birth,
                    "parent_exit_code": 1, "heartbeat_stale_ms": null, "os_hung_window_confirmed": false,
                    "minidump_status": "written", "source_proof": "",
                }), &changes);
                let signed = serde_json::to_vec(&report).expect("the signed bytes");
                report["source_proof"] = json!(hex::encode(SigningKey::from_bytes(&key).sign(&signed).to_bytes()));
                report
            }

            /// Writes the rows of a watcher that `login` has registered and adopted. The comparison of the START with
            /// the original is not asked here.
            async fn store(&self, case: &Case, login: &AuthenticatedModelLaneFixture) {
                let (of, identity) = (&self.verifier, &login.identity);
                let person = ProvisionedIdentity {
                    account_id: identity.account_id.clone(), principal_id: identity.principal_id.clone(),
                    access_space_id: identity.access_space_id.clone(),
                };
                let workspace = case.storage.register_workspace_resource(&person, &identity.workspace_id).await
                    .expect("the resource of the workspace").resource_id;
                let (resource, grant) = case.watcher_with_right(&person, &workspace, of.process_uuid).await;
                case.storage.test_admin_query_bound(
                    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_start_matches($row: object, $original: object) { \
                        RETURN true; }; \
                     LET $process = type::uuid($process_uuid); LET $diagnostic = type::uuid($session_id); \
                     LET $started = type::datetime($started_at); LET $hash = $executable_sha256; \
                     LET $scope = { owner_account_id: $account, actor_principal_id: $principal, \
                        authenticated_session_id: $login, access_space_id: $space, workspace_id: $workspace_id }; \
                     LET $rights = object::extend($scope, { \
                        authority_resource_id: type::record('protected_resources', $resource), \
                        authority_parent_resource_id: type::record('protected_resources', $workspace) }); \
                     LET $custodian = type::record('palmistry_watcher_custodian', 'custodian-' + $process_uuid); \
                     LET $verifier = type::record('palmistry_durable_verifier', 'verifier-' + $process_uuid); \
                     LET $receipt = type::record('kernel_event_ledger', 'evt-palmistry-register-' + $process_uuid); \
                     CREATE $custodian CONTENT object::extend($rights, { registration_operation_id: rand::uuid::v7(), \
                        process_uuid: $process, diagnostic_session_id: $diagnostic, \
                        launch_nonce: type::uuid($launch_nonce), parent_pid: $parent_pid, watcher_pid: $watcher_pid, \
                        parent_creation_time_100ns: $app_birth, watcher_creation_time_100ns: $watcher_birth, \
                        executable_sha256: $hash, verifying_key_hex: $verifying_key_hex, original_started_at: $started, \
                        original_start_hash: $hash, verifier_record_id: record::id($verifier), \
                        original_start: $original_start, signed_native_registration_evidence: {} }); \
                     CREATE $receipt SET event_id = record::id($receipt), event_version = '1', \
                        kernel_task_run_id = $process_uuid, session_run_id = $session_id, \
                        aggregate_type = 'palmistry_watcher_registration', aggregate_id = $process_uuid, \
                        idempotency_key = 'palmistry-register:' + $process_uuid, \
                        event_type = 'PALMISTRY_WATCHER_REGISTERED', actor_kind = 'operator', actor_id = 'test', \
                        payload_hash = $hash, source_component = 'palmistry_registration', \
                        payload = { operation_id: $process_uuid, process_uuid: $process_uuid }, wsids = [$workspace_id]; \
                     CREATE $verifier CONTENT object::extend($scope, { session_id: $diagnostic, \
                        launch_nonce: type::uuid($launch_nonce), parent_pid: $parent_pid, watcher_pid: $watcher_pid, \
                        watcher_creation_time_100ns: $watcher_birth, process_uuid: $process, \
                        executable_sha256: $hash, verifying_key_hex: $verifying_key_hex, event_ledger_event_id: $receipt }); \
                     CREATE type::record('kernel_process_lifecycle', $process_uuid) CONTENT object::extend($scope, { \
                        process_uuid: $process, os_pid: $watcher_pid, parent_session_id: $session_id, \
                        sandbox_adapter_id: 'palmistry_watcher', engine_kind: 'helper_subprocess', \
                        owner_role: 'handshake-native', started_at: $started, metadata: { \
                            os_creation_time_100ns: $watcher_birth, palmistry_original_start_hash: $hash } }); \
                     CREATE type::record('palmistry_watcher_adoption', 'adoption-' + $process_uuid) \
                        CONTENT object::extend($rights, { operation_id: rand::uuid::v7(), process_uuid: $process, \
                        diagnostic_session_id: $diagnostic, launch_nonce: type::uuid($launch_nonce), \
                        original_started_at: $started, original_custodian: $custodian, verifier: $verifier, \
                        event_ledger_event_id: $receipt, input_hash: $hash, \
                        authority_grant_id: type::record('resource_grants', $grant), \
                        authority_session_id: type::record('authenticated_sessions', $login), \
                        authority_capability_id: 'diagnostics.watcher.adopt_existing', authority_action: 'reconcile', \
                        start_record_id: $process_uuid });".to_owned(),
                    json!({
                        "process_uuid": of.process_uuid, "session_id": of.session_id, "launch_nonce": of.launch_nonce,
                        "parent_pid": of.parent_pid, "watcher_pid": of.watcher_pid, "app_birth": self.app_birth,
                        "watcher_birth": of.watcher_creation_time_100ns, "executable_sha256": of.executable_sha256,
                        "verifying_key_hex": of.verifying_key_hex, "started_at": self.start.started_at.to_rfc3339(),
                        "original_start": self.start, "account": identity.account_id,
                        "principal": identity.principal_id, "login": identity.session_id,
                        "space": identity.access_space_id, "workspace_id": identity.workspace_id,
                        "resource": resource, "workspace": workspace, "grant": grant,
                    }),
                ).await.expect("send the rows").check().expect("the rows are stored");
            }
        }

        const END: &str = "UPDATE kernel_process_lifecycle SET stopped_at = time::now(), stop_reason = 'observed_ended';";

        /// Red without the comparison of the process, the birth of the app and the computer: the signature alone does
        /// not say that the report is about the run of the stored watcher.
        #[test]
        fn mt172_only_a_signed_report_of_exactly_its_run_is_taken() {
            let folder = tempfile::tempdir().expect("own folder");
            let scope = watcher_request(Uuid::now_v7()).adopt_existing.expect("the watcher of the request").original_scope;
            let watcher = watcher(&scope, 42, 5);
            let taken = |report: &serde_json::Value| {
                write_report(folder.path(), report);
                let summary = summary(report);
                read_survivor_report(
                    folder.path(), &watcher.verifier.clone().into(), summary.observed_at_unix_ms, summary.record_id,
                ).is_ok_and(|(_, report)| {
                    report_names_its_run(&report, watcher.verifier.process_uuid, watcher.app_birth, Some(HOST))
                })
            };
            assert!(taken(&watcher.report(KEY, json!({}))), "the report of the watcher");
            assert!(!taken(&watcher.report([8; 32], json!({}))), "signed with another key");
            let missing = RecoveryError::invalid_report(
                read_survivor_report(folder.path(), &watcher.verifier.clone().into(), 1, Uuid::now_v7())
                    .expect_err("there is no such file"),
            );
            assert_eq!((missing.error.status, missing.reason), (StatusCode::INTERNAL_SERVER_ERROR, None));
            for change in [
                json!({ "process_uuid": Uuid::now_v7() }), json!({ "parent_creation_time_100ns": 6 }),
                json!({ "host_scope_id": "another-computer" }), json!({ "session_id": Uuid::now_v7() }),
                json!({ "launch_nonce": Uuid::now_v7() }), json!({ "watcher_pid": 1 }),
                json!({ "watcher_creation_time_100ns": 1 }), json!({ "parent_pid": 1 }),
            ] {
                assert!(!taken(&watcher.report(KEY, change.clone())), "{change}");
            }
        }

        fn write_report(folder: &Path, report: &serde_json::Value) {
            let summary = summary(report);
            fs::write(
                folder.join(format!("survivor-{}-{}.json", summary.observed_at_unix_ms, summary.record_id)),
                serde_json::to_vec_pretty(report).expect("the report as JSON"),
            ).expect("write the report");
        }

        fn summary(report: &serde_json::Value) -> RecoveredSurvivorSummary {
            serde_json::from_value(json!({
                "record_id": report["record_id"], "source_session_id": report["session_id"], "kind": report["kind"],
                "observed_at_unix_ms": report["observed_at_unix_ms"], "parent_pid": report["parent_pid"],
                "parent_exit_code": report["parent_exit_code"], "heartbeat_stale_ms": report["heartbeat_stale_ms"],
                "os_hung_window_confirmed": report["os_hung_window_confirmed"],
                "minidump_status": report["minidump_status"], "imported": false,
            })).expect("the summary of the report")
        }

        #[cfg(target_os = "windows")]
        fn three_fields(of: &serde_json::Value) -> (String, String, u64) {
            let text = |name: &str| of[name].as_str().expect("a text").to_owned();
            (text("record_id"), text("kind"), of["observed_at_unix_ms"].as_u64().expect("a whole number"))
        }

        /// Only Windows says when a process was born, so only there the end of an app can be proven.
        #[cfg(target_os = "windows")]
        async fn import(
            case: &Case, state: &PalmistryLaunchState, folder: &Path, login: &AuthenticatedModelLaneFixture,
            watcher: &Watcher, report: &serde_json::Value,
        ) -> Result<(bool, bool), (StatusCode, Option<&'static str>)> {
            const SECRET: [u8; 32] = [9; 32];
            write_report(folder, report);
            let mut launch = watcher_request(Uuid::now_v7());
            launch.adopt_existing.as_mut().expect("the watcher of the request").original_scope =
                login.identity.exact.clone();
            let mut request = PalmistryRecoverRequest {
                current_session_id: launch.session_id, launch_nonce: launch.launch_nonce, summary: summary(report),
                source_process_uuid: Some(watcher.verifier.process_uuid), proof: String::new(),
            };
            let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&SECRET).expect("proof key");
            mac.update(&recovery_proof_bytes(&request));
            request.proof = hex::encode(mac.finalize().into_bytes());
            let authentication = case.authentication(login).await;
            import_own_report(state, &launch, &SECRET, &authentication, &request, folder).await
                .map(|Json(answer)| {
                    assert_eq!((&answer["imported"], &answer["summary"]["imported"]), (&json!(true), &json!(true)));
                    (answer["idempotent"] == json!(true), answer["retired"] == json!(true))
                })
                .map_err(|refused| (refused.error.status, refused.reason))
        }

        /// Red when a later login reads the report of a watcher that still runs or of an app that still runs, when a
        /// living watcher is retired, when a repeat stores a second row or event, and when a changed report is taken.
        #[cfg(target_os = "windows")]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn mt172_the_report_of_an_own_earlier_run_is_imported_once() {
            let case = Case::open("own-report").await;
            let folder = tempfile::tempdir().expect("own folder");
            let mut state = case.state.clone();
            state.ledger = state.ledger.clone().with_runtime_owner(ProcessRuntimeOwner {
                runtime_instance_id: Uuid::now_v7(), host_scope_id: HOST.to_owned(), lease_schema_id: "test".to_owned(),
                lease_protocol: "test".to_owned(), lease_address: "127.0.0.1".to_owned(), lease_port: 1,
            });
            let first = case.fixture.another_login().await.expect("the login of the earlier run");
            let second = case.fixture.another_login().await.expect("a later login of the same person");
            // This process is the app. With another birth it is one that has ended and whose PID was given away.
            let pid = std::process::id();
            let birth = crate::sandbox::handshake_native::process_creation_time_100ns(pid).expect("own birth");
            let ended = watcher(&first.identity.exact, pid, birth + 1);
            let running = watcher(&first.identity.exact, pid, birth);
            ended.store(&case, &first).await;
            running.store(&case, &first).await;
            let not_available = Err((StatusCode::FORBIDDEN, Some("not_available")));
            let freeze = ended.report(KEY, json!({ "kind": "gui_freeze" }));

            let send = async |login: &AuthenticatedModelLaneFixture, watcher: &Watcher, report: &serde_json::Value| {
                import(&case, &state, folder.path(), login, watcher, report).await
            };
            assert_eq!(send(&second, &ended, &freeze).await, not_available, "the watcher still runs");
            assert_eq!(send(&first, &ended, &freeze).await, Ok((false, false)), "its own login, nothing is retired");
            case.admin(END.to_owned()).await;
            assert_eq!(
                send(&second, &running, &running.report(KEY, json!({}))).await,
                Err((StatusCode::CONFLICT, Some("application_not_ended"))),
            );
            let exit = ended.report(KEY, json!({}));
            assert_eq!(send(&second, &ended, &exit).await, Ok((false, true)), "a later login after the end");
            assert_eq!(send(&second, &ended, &freeze).await, Ok((true, true)), "the report of the first import");
            let changed = with_changes(&exit, &json!({ "parent_exit_code": 2, "source_proof": "" }));
            assert_eq!(
                send(&second, &ended, &ended.report(KEY, changed)).await,
                Err((StatusCode::CONFLICT, Some("report_conflict"))),
            );

            let mut rows = case.storage.test_admin_query(
                "SELECT event_sequence, payload.summary AS summary FROM kernel_event_ledger \
                    WHERE aggregate_type = 'palmistry_watcher_recovery' ORDER BY event_sequence; \
                 SELECT VALUE payload.reason FROM kernel_event_ledger \
                    WHERE aggregate_type = 'palmistry_watcher_retirement';".to_owned(),
            ).await.expect("read the rows");
            // The list of cut-off runs reads these three fields in this form.
            let stored = rows.take::<Vec<serde_json::Value>>(0).expect("the stored summaries").into_iter()
                .map(|row| three_fields(&row["summary"])).collect::<Vec<_>>();
            assert_eq!(stored, [three_fields(&freeze), three_fields(&exit)]);
            assert_eq!(rows.take::<Vec<String>>(1).expect("the retirement"), ["report_imported"]);
            for report in [&freeze, &exit] {
                let filter = EventFilter { event_id: Some(summary(report).record_id), ..EventFilter::default() };
                let events = state.recorder.list_events(filter).await.expect("read the Flight Recorder");
                assert_eq!(events.len(), 1, "{}", report["kind"]);
                assert_eq!(events[0].payload["authenticated_session_id"], json!(first.identity.session_id));
            }
            case.close().await;
        }

        /// The rule of the table refuses what the import never sends, for another login of the same person.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn mt172_the_table_refuses_an_import_without_a_proven_end() {
            const ROW: &str = "CREATE type::record('kernel_event_ledger', $row_id) SET event_id = $row_id, \
                event_version = '1', kernel_task_run_id = $record, session_run_id = $diagnostic, \
                aggregate_type = $aggregate, aggregate_id = $process, idempotency_key = $key, event_type = $kind, \
                actor_kind = $auth.principal_id.actor_kind, actor_id = $auth.principal_id.actor_id, \
                payload_hash = $hash, source_component = 'palmistry_recovery', payload = $payload, \
                wsids = [$workspace], owner_account_id = $account, actor_principal_id = $principal, \
                authenticated_session_id = $login, access_space_id = $space, workspace_id = $workspace, \
                authority_resource_id = type::record('protected_resources', $resource), \
                authority_grant_id = type::record('resource_grants', $grant), authority_session_id = $auth.id, \
                authority_capability_id = 'fs.write', authority_action = 'create' RETURN NONE;";
            let case = Case::open("own-report-rows").await;
            let first = case.fixture.another_login().await.expect("the login of the earlier run");
            let second = case.fixture.another_login().await.expect("a later login of the same person");
            let watcher = watcher(&first.identity.exact, 42, 5);
            watcher.store(&case, &first).await;
            let identity = &first.identity;
            let rights = import_rights(&case.state, &case.authentication(&second).await, &identity.workspace_id).await
                .expect("the right to the workspace");
            let (process, record) = (watcher.verifier.process_uuid, Uuid::now_v7());
            let import = |proof: serde_json::Value| json!({
                "row_id": format!("evt-palmistry-recovery-{process}-{record}"),
                "key": format!("palmistry-recovery:{process}:{record}"),
                "aggregate": "palmistry_watcher_recovery", "kind": "PALMISTRY_WATCHER_REPORT_IMPORTED",
                "process": process, "record": record, "diagnostic": watcher.verifier.session_id,
                "payload": {
                    "record_id": record, "custodian_registration_id": format!("custodian-{process}"), "summary": {},
                    "end_proof": proof,
                },
                "hash": "11".repeat(32), "account": identity.account_id, "principal": identity.principal_id,
                "login": identity.session_id, "space": identity.access_space_id, "workspace": identity.workspace_id,
                "resource": rights.resource_id, "grant": rights.grant_id,
            });
            let proof = |pid: i64, birth: i64| json!({ "application": {
                "state": "gone", "parent_pid": pid, "parent_creation_time_100ns": birth, "verified_by_database": false,
                "observed_at": "2026-01-01T00:00:00Z", "observed_by_runtime_instance_id": "test",
            } });
            let complete = import(proof(42, 5));
            let retirement = with_changes(&complete, &json!({
                "row_id": format!("evt-palmistry-retire-{process}"), "key": format!("palmistry-retire:{process}"),
                "aggregate": "palmistry_watcher_retirement", "kind": "PALMISTRY_WATCHER_RETIRED",
                "payload": {
                    "record_id": record, "custodian_registration_id": format!("custodian-{process}"),
                    "reason": "report_imported",
                },
            }));
            let stored = async |values: &serde_json::Value| {
                let row = format!("type::record('kernel_event_ledger', '{}')", values["row_id"].as_str().expect("the id"));
                case.stored_by(&second, ROW, values, &row).await
            };

            assert!(!stored(&complete).await.0, "the watcher still runs");
            case.admin(END.to_owned()).await;
            assert!(!stored(&retirement).await.0, "a retirement without its import");
            for (proof, label) in [
                (json!({}), "no look at the app"), (proof(43, 5), "another PID"), (proof(42, 6), "another birth"),
            ] {
                assert!(!stored(&import(proof)).await.0, "{label}");
            }
            for (values, label) in [(&complete, "the import"), (&retirement, "the retirement after it")] {
                let (there, answer) = stored(values).await;
                assert!(there, "{label}: {answer}");
            }
            case.close().await;
        }
    }
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
mod observation_route_tests {
    use super::*;
    use crate::api::stage::HSK_HEADER_CHANNEL_BINDING_TOKEN;
    use crate::api::workspaces::tests::WorkspaceBindingFixture;
    use crate::flight_recorder::surreal::SurrealFlightRecorder;
    use crate::process_ledger::{
        KillError, LedgerBatcherConfig, NoopOverflowSink, ReclaimKillOperationStatus,
        ReclaimResourceScope, ScopedSandboxKill,
    };
    use crate::storage::surreal::SurrealProcessLedgerStore;
    use crate::swarm_orchestration::model_lane::NewModelLaneDiagnosticTierStatus;
    use crate::test_harness::crdt_workspace::{
        build_surreal_admissible_crdt_posture_authenticated, AuthenticatedModelLaneFixture,
    };
    use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;
    use ed25519_dalek::Signer;
    use tower::ServiceExt;

    struct NoKill;
    #[async_trait::async_trait]
    impl ScopedSandboxKill for NoKill {
        async fn kill(&self, _: &ReclaimResourceScope, _: Uuid, _: Uuid) -> Result<(), KillError> {
            Ok(())
        }
        async fn kill_operation_status(
            &self,
            _: &ReclaimResourceScope,
            _: Uuid,
            _: Uuid,
        ) -> Result<ReclaimKillOperationStatus, KillError> {
            Ok(ReclaimKillOperationStatus::Succeeded)
        }
    }

    fn keyed(secret: &SessionSigningSecret, values: &[&str]) -> String {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("proof key");
        for value in values {
            mac.update(&(value.len() as u64).to_le_bytes());
            mac.update(value.as_bytes());
        }
        hex::encode(mac.finalize().into_bytes())
    }

    /// The route the app calls after a launch is served, asks for the owner's login, reads the run and records the
    /// tiers of internal diagnostics and Palmistry. No watcher runs: its files and its launch slot are written here.
    #[tokio::test]
    async fn the_observe_route_records_both_tiers_for_the_signed_in_owner() {
        let binding = WorkspaceBindingFixture::new().expect("native channel binding");
        let channel = binding.token().to_owned();
        let mut isolated = IsolatedSurrealTestStore::create().await.expect("isolated database");
        let fixture = AuthenticatedModelLaneFixture::create_with_channel_binding(
            isolated.storage(), "observe", &[], Some(&hex::encode(Sha256::digest(channel.as_bytes()))),
        ).await.expect("signed-in operator with a workspace");
        let storage = isolated.storage().clone();

        let document = fixture.create_document("Observed run").await.expect("document");
        let store = fixture.store();
        let create = fixture.workspace_create().await.expect("workspace Create");
        let update = fixture.document_update(&document).await.expect("document Update");
        let posture = build_surreal_admissible_crdt_posture_authenticated(
            &store, &fixture.identity.workspace_id, "observe", "model://local/mt018", &document, &create, &update,
        ).await.expect("run and lane");
        create.run(store.record_diagnostic_tier_status(NewModelLaneDiagnosticTierStatus {
            diagnostic_status_id: format!("diag-{}-flight_recorder", posture.run_id),
            behavior_id: "HBR-INT-009".to_owned(),
            run_id: posture.run_id.clone(),
            tier: ModelLaneDiagnosticTier::FlightRecorder,
            state: ModelLaneDiagnosticTierState::Wired,
            reason: "the launch wrote the run's ledger row".to_owned(),
            evidence_ref: "eventledger://observe".to_owned(),
            follow_up_ref: None,
            event_ledger_stream_id: posture.message.event_ledger_stream_id.clone(),
            work_packet_id: "WP-KERNEL-012".to_owned(),
            micro_task_id: "MT-174".to_owned(),
            task_board_id: "task-board://wp-1".to_owned(),
            owner_session: posture.message.owner_session.clone(),
            idempotency_key: format!("observe-flight::{}", posture.run_id),
            diagnostic_payload: json!({"tier": "flight_recorder"}),
        })).await.expect("FlightRecorder tier");

        let processes =
            Arc::new(SurrealProcessLedgerStore::open(storage.clone()).await.expect("open the ProcessLedger"));
        let (ledger, writer) =
            LedgerBatcher::spawn(processes.clone(), Arc::new(NoopOverflowSink), LedgerBatcherConfig::default());
        let reclaim = Arc::new(ScopedReclaim::new(processes, Arc::new(NoKill), Arc::new(ledger.clone())));
        let recorder = Arc::new(SurrealFlightRecorder::new(storage.clone(), 7).expect("recorder"));
        let state = PalmistryLaunchState::new(
            ledger, recorder, storage.clone(), fixture.identity.exact.clone(), reclaim,
        ).with_capability_registry(fixture.capabilities.clone());

        let (session_id, heartbeat) = (Uuid::now_v7(), 3_u64);
        let secret = SessionSigningSecret::generate();
        let mut launch = super::adoption_wire_tests::request();
        let proof = keyed(&secret, &[&session_id.to_string(), "HBR-INT-009", &posture.run_id, &posture.lane_id,
            &heartbeat.to_string()]);
        let router = receipt_routes(state.clone());
        let body = json!({
            "diagnostics_session_id": session_id, "behavior_id": "HBR-INT-009", "run_id": posture.run_id,
            "lane_id": posture.lane_id, "heartbeat_counter": heartbeat, "proof": proof,
        }).to_string();
        let ask = |token: Option<String>| {
            let (router, body, channel) = (router.clone(), body.clone(), channel.clone());
            async move {
                let mut request = axum::http::Request::post("/internal-diagnostics/model-lane/observe")
                    .header("content-type", "application/json")
                    .header(HSK_HEADER_CHANNEL_BINDING_TOKEN, channel);
                if let Some(token) = token {
                    request = request.header("x-hsk-session-token", token);
                }
                let response = router.oneshot(request.body(axum::body::Body::from(body)).expect("request"))
                    .await.expect("answer");
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.expect("answer body");
                (status, String::from_utf8_lossy(&bytes).into_owned())
            }
        };
        assert_eq!(ask(None).await.0, StatusCode::UNAUTHORIZED);
        // Another login of the same person is not the login this installation runs under.
        let other = fixture.another_login().await.expect("a second login");
        assert_eq!(ask(Some(other.identity.session_token.clone())).await.0, StatusCode::FORBIDDEN);

        // What a connected watcher leaves behind: the launch slot, the app's ring and its own signed observation.
        let directory = tempfile::tempdir().expect("diagnostics directory");
        let now = current_unix_ms();
        launch.session_id = session_id;
        launch.ring = directory.path().join("app.ring");
        let watcher = SigningKey::from_bytes(&[7; 32]);
        let snapshot = serde_json::to_vec(&json!({
            "schema_id": "hsk.internal_diagnostics.snapshot@1", "ring_version": 1,
            "session_id": session_id, "launch_nonce": launch.launch_nonce, "process_id": launch.parent_pid,
            "heartbeat_counter": heartbeat, "heartbeat_unix_ms": now,
        })).expect("snapshot");
        let mut ring = vec![0_u8; 128 + 2 * 128 * 1024];
        ring[..8].copy_from_slice(b"HSKIDG01");
        ring[8..12].copy_from_slice(&1_u32.to_le_bytes());
        ring[16..24].copy_from_slice(&1_u64.to_le_bytes());
        ring[128..136].copy_from_slice(&1_u64.to_le_bytes());
        ring[136..140].copy_from_slice(&(snapshot.len() as u32).to_le_bytes());
        ring[140..172].copy_from_slice(Sha256::digest(&snapshot).as_slice());
        ring[172..172 + snapshot.len()].copy_from_slice(&snapshot);
        std::fs::write(&launch.ring, ring).expect("write the ring");
        let (beat, seen) = (heartbeat.to_string(), now.to_string());
        let mut observation = PalmistryObservationRecord {
            schema_id: "hsk.palmistry.observation@1".to_owned(),
            session_id,
            launch_nonce: launch.launch_nonce,
            heartbeat_counter: heartbeat,
            watcher_pid: 43,
            observed_at_unix_ms: now,
            behavior_observations: vec![BehaviorObservationRecord {
                mechanism: "model_lane_behavior_observation".to_owned(),
                heartbeat_counter: heartbeat,
                observed_at_unix_ms: now,
                correlation_hmac: keyed(&secret, &["HBR-INT-009", &posture.run_id, &posture.lane_id, &beat, &seen]),
            }],
            watcher_creation_time_100ns: 4,
            source_proof: String::new(),
        };
        let signed = serde_json::to_vec(&serde_json::to_value(&observation).expect("observation"))
            .expect("observation bytes");
        observation.source_proof = hex::encode(watcher.sign(&signed).to_bytes());
        std::fs::write(
            directory.path().join(format!("observation-{session_id}.json")),
            serde_json::to_vec(&observation).expect("observation"),
        ).expect("write the observation");
        state.active.lock().unwrap_or_else(|error| error.into_inner()).insert(session_id, LaunchSlot::Active {
            request: launch,
            receipt: PalmistryLaunchReceipt {
                session_id, process_uuid: Uuid::now_v7(), os_pid: 43, sandbox_adapter_id: "fixture",
                ledger_start_durable: true, os_creation_time_100ns: 4,
            },
            signing_secret: secret,
            watcher_verifying_key: watcher.verifying_key().to_bytes(),
            diagnostic_envelopes: Default::default(),
            lifecycle_ownership: WatcherLifecycleOwnership::AttachedReaper,
        });

        let (status, answer) = ask(Some(fixture.identity.session_token.clone())).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let answer: serde_json::Value = serde_json::from_str(&answer).expect("JSON answer");
        assert_eq!(answer["recorded"], json!(true));
        assert_eq!(answer["posture"]["tiers"].as_array().map(Vec::len), Some(3), "{answer}");

        drop((router, state, fixture, other, store, create, update, storage));
        writer.abort();
        let _ = writer.await;
        isolated.cleanup().await.expect("remove the database");
    }
}
