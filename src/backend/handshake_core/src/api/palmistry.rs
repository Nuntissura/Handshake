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
