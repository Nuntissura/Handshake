//! Handshake-native in-process diagnostics (Master Spec §5.8).
//!
//! This module is intentionally independent from the backend Flight Recorder:
//! it remains available when the backend is unreachable and writes only a
//! typed allowlist of mechanical health data. A file-backed shared-memory ring
//! gives the out-of-process Palmistry watcher a passive, non-blocking read path.

use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    ChaCha20Poly1305, Nonce,
};
use curve25519_dalek::montgomery::MontgomeryPoint;
use memmap2::{Mmap, MmapMut};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    backtrace::Backtrace,
    collections::{HashSet, VecDeque},
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::pane_registry::{PaneFactory, PaneRenderContext, PaneType};

pub use handshake_internal_diagnostics::{
    frame_stats, unix_ms, BehaviorObservation, DiagnosticCode, DiagnosticEventState,
    DiagnosticMechanism, DurableCrashRecord, FrameTimeStats, InternalDiagnosticEvent,
    InternalDiagnosticsSnapshot, PanicPayloadClass, ResourceCounters, ResourceLimitFacts,
    ResourceMetricStatus, TerminalOutcome,
};

pub const INTERNAL_DIAGNOSTICS_SCHEMA_ID: &str = "hsk.internal_diagnostics.snapshot@1";
pub const INTERNAL_DIAGNOSTICS_RING_VERSION: u32 = 1;
pub const INTERNAL_DIAGNOSTICS_EVENT_CAP: usize = 128;
pub const INTERNAL_DIAGNOSTICS_FRAME_CAP: usize = 240;
pub const INTERNAL_DIAGNOSTICS_CRASH_EVENT_CAP: usize = 32;
pub const INTERNAL_DIAGNOSTICS_BEHAVIOR_OBSERVATION_CAP: usize = 32;
pub const INTERNAL_DIAGNOSTICS_BACKTRACE_LINE_CAP: usize = 128;
pub const DEFAULT_RESOURCE_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
pub const DEFAULT_RING_PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
pub const PALMISTRY_START_PATH: &str = "/internal-diagnostics/palmistry/start";
const PALMISTRY_RECOVER_PATH: &str = "/internal-diagnostics/palmistry/recover";

const RING_MAGIC: &[u8; 8] = b"HSKIDG01";
const RING_HEADER_BYTES: usize = 128;
const RING_SLOT_BYTES: usize = 128 * 1024;
const RING_BYTES: usize = RING_HEADER_BYTES + (RING_SLOT_BYTES * 2);
const SLOT_HEADER_BYTES: usize = 8 + 4 + 32;
const MAX_SLOT_PAYLOAD_BYTES: usize = RING_SLOT_BYTES - SLOT_HEADER_BYTES;
const OFFSET_VERSION: usize = 8;
const OFFSET_ACTIVE_SLOT: usize = 12;
const OFFSET_GENERATION: usize = 16;
const OFFSET_HEARTBEAT_COUNTER: usize = 24;
const OFFSET_HEARTBEAT_UNIX_MS: usize = 32;
const OFFSET_HEARTBEAT_MONOTONIC_MS: usize = 40;
const OFFSET_PANIC_PENDING: usize = 48;
const OFFSET_PID: usize = 52;
const OFFSET_SESSION_ID: usize = 56;
const OFFSET_LAUNCH_NONCE: usize = 72;

static ACTIVE_DIAGNOSTICS: OnceLock<Mutex<Weak<SharedDiagnostics>>> = OnceLock::new();
static ADOPTED_PROVENANCE: OnceLock<Mutex<Weak<AdoptedProvenanceState>>> = OnceLock::new();

fn adopted_provenance() -> Option<Arc<AdoptedProvenanceState>> {
    lock_unpoisoned(ADOPTED_PROVENANCE.get_or_init(|| Mutex::new(Weak::new()))).upgrade()
}

#[derive(Clone)]
pub struct AdoptedDiagnosticProvenance {
    state: Arc<AdoptedProvenanceState>,
}

struct AdoptedProvenanceState {
    session_id: Uuid,
    launch_nonce: Uuid,
    transport_secret: Zeroizing<[u8; 32]>,
    signing_secret: Mutex<Option<Zeroizing<[u8; 32]>>>,
    active: AtomicBool,
    line: Mutex<WatcherLine>,
    receipt_refused: AtomicBool,
    /// For the login whose reports they are, and gone with it.
    crash_notices: Mutex<Vec<String>>,
    /// Reports that are not sent again before the next start of the app.
    settled_reports: Mutex<HashSet<Uuid>>,
}

impl AdoptedProvenanceState {
    /// Never "connected" while receipts cannot be signed.
    fn line(&self) -> WatcherLine {
        match *lock_unpoisoned(&self.line) {
            WatcherLine::Connected if !self.active.load(Ordering::Acquire) => WatcherLine::TryingAgain,
            line => line,
        }
    }
}

impl AdoptedDiagnosticProvenance {
    pub fn for_current_owner(session_id: Uuid, launch_nonce: [u8; 16]) -> Result<Self, String> {
        if session_id.is_nil() || launch_nonce == [0; 16] {
            return Err("Current diagnostics owner identity is unavailable".to_owned());
        }
        let slot = ADOPTED_PROVENANCE.get_or_init(|| Mutex::new(Weak::new()));
        let mut current = lock_unpoisoned(slot);
        if current.upgrade().is_some() {
            return Err("Current diagnostics provenance already has an owner".to_owned());
        }
        let state = Arc::new(AdoptedProvenanceState {
            session_id,
            launch_nonce: Uuid::from_bytes(launch_nonce),
            transport_secret: Zeroizing::new(rand::random::<[u8; 32]>()),
            signing_secret: Mutex::new(None),
            active: AtomicBool::new(false),
            line: Mutex::new(WatcherLine::NoWorkspace),
            receipt_refused: AtomicBool::new(false),
            crash_notices: Mutex::new(Vec::new()),
            settled_reports: Mutex::new(HashSet::new()),
        });
        *current = Arc::downgrade(&state);
        Ok(Self { state })
    }

    pub fn session_id(&self) -> Uuid { self.state.session_id }
    pub fn launch_nonce(&self) -> [u8; 16] { *self.state.launch_nonce.as_bytes() }
    pub fn transport_public_key(&self) -> [u8; 32] {
        *MontgomeryPoint::mul_base_clamped(*self.state.transport_secret).as_bytes()
    }

    pub fn accept_adoption(
        &self,
        ready: &crate::diagnostics::palmistry_launch::SignedWatcherReady,
        receipt: &PalmistryLaunchReceipt,
    ) -> Result<(), String> {
        if ready.identity.session_id != self.state.session_id
            || ready.identity.launch_nonce != self.launch_nonce()
            || ready.transport_public_key != self.transport_public_key()
            || receipt.session_id != self.state.session_id
            || receipt.process_uuid != ready.identity.process_instance_id
            || receipt.os_pid != ready.identity.watcher_pid
            || receipt.os_creation_time_100ns == 0
            || !receipt.ledger_start_durable
            || receipt.sandbox_adapter_id != "palmistry_watcher"
        {
            return Err("Current-child adoption receipt identity/durability mismatch".to_owned());
        }
        let secret = open_transport_signing_secret(
            &receipt.argus_signing_secret_envelope, &self.state.transport_secret,
            self.state.session_id, self.state.launch_nonce,
        )?;
        *lock_unpoisoned(&self.state.signing_secret) = Some(secret);
        self.state.active.store(true, Ordering::Release);
        Ok(())
    }

    pub fn invalidate(&self) {
        self.suspend();
        *lock_unpoisoned(&self.state.signing_secret) = None;
        lock_unpoisoned(&self.state.crash_notices).clear();
        self.show_watcher_line(WatcherLine::NoWorkspace);
    }

    fn suspend(&self) {
        self.state.active.store(false, Ordering::Release);
    }

    pub(crate) fn show_watcher_line(&self, line: WatcherLine) {
        if std::mem::replace(&mut *lock_unpoisoned(&self.state.line), line) != line {
            tracing::info!(line = line.text(), "crash watcher");
        }
    }

    pub fn argus_signing_secret_provider(&self) -> Arc<dyn Fn() -> Option<Zeroizing<[u8; 32]>> + Send + Sync> {
        let weak = Arc::downgrade(&self.state);
        Arc::new(move || {
            let state = weak.upgrade()?;
            if !state.active.load(Ordering::Acquire) { return None; }
            let secret = lock_unpoisoned(&state.signing_secret).as_ref().cloned();
            secret
        })
    }
}

#[derive(Debug, Clone)]
pub struct InternalDiagnosticsPaths {
    pub root: PathBuf,
    pub ring: PathBuf,
    pub crash_dir: PathBuf,
    pub survivor_dir: PathBuf,
    pub panic_signal: PathBuf,
    pub panic_ack: PathBuf,
    pub shutdown_signal: PathBuf,
    pub ready_signal: PathBuf,
    pub recovered_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
struct PalmistryLaunchRequest<'a> {
    session_id: Uuid,
    launch_nonce: Uuid,
    parent_pid: u32,
    ring: &'a Path,
    survivor_dir: &'a Path,
    panic_signal: &'a Path,
    panic_ack: &'a Path,
    shutdown_signal: &'a Path,
    ready_signal: &'a Path,
    transport_public_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct PalmistryRecoverRequest<'a> {
    current_session_id: Uuid,
    launch_nonce: Uuid,
    /// The watcher that wrote the report.
    source_process_uuid: Uuid,
    summary: &'a RecoveredSurvivorSummary,
    proof: String,
}


#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PalmistryAdoptionStatus {
    Applied,
    AlreadyApplied,
    Uncertain,
    Reattached,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PalmistryAdoptionReply {
    adoption_operation_id: Uuid,
    process_uuid: Uuid,
    adoption_status: PalmistryAdoptionStatus,
    receipt: Option<PalmistryLaunchReceipt>,
    canonical_receipt: Option<serde_json::Value>,
    diagnostic: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum WatcherRegistrationStatus {
    Registered,
    AlreadyRegistered,
    Uncertain,
}

#[derive(Deserialize)]
struct WatcherRegistrationReply {
    adoption_operation_id: Uuid,
    process_uuid: Uuid,
    registration_status: WatcherRegistrationStatus,
}

/// What Settings -> Diagnostics says about the crash watcher. It is always exactly one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatcherLine {
    /// Before a login, after a logout and while no Workspace is open.
    NoWorkspace,
    Connected,
    NoWorkProfile,
    WorkProfileDoesNotFit,
    MissingRight,
    RestartHandshake,
    TryingAgain,
}

impl WatcherLine {
    fn text(self) -> &'static str {
        match self {
            Self::NoWorkspace => "Crash watching starts when you log in and open a workspace.",
            Self::Connected => "Crash watching is connected.",
            Self::NoWorkProfile => "Crash watching is off: no work profile was chosen for this workspace before \
                Handshake started. Handshake has no screen for choosing one yet.",
            Self::WorkProfileDoesNotFit => "Crash watching is off: the work profile of this workspace cannot be used. \
                Handshake has no screen for changing it yet.",
            Self::MissingRight => "Crash watching is off: this login has no right to it in this workspace. Handshake \
                asks again every minute.",
            Self::RestartHandshake => "Crash watching is not connected: restart Handshake.",
            Self::TryingAgain => "Crash watching is not connected yet. Handshake keeps trying. If this stays, restart \
                Handshake.",
        }
    }
}

/// The sentence for the user. Without a watcher that this start of the app launched, only a new start helps.
pub(crate) fn watcher_line() -> &'static str {
    adopted_provenance().map_or(WatcherLine::RestartHandshake, |state| state.line()).text()
}

/// The backend refused a receipt because it holds no diagnostics session for this watcher, as after its restart.
pub(crate) fn check_watcher_connection_now() {
    if let Some(state) = adopted_provenance() {
        state.receipt_refused.store(true, Ordering::Release);
    }
}

const WATCHER_FIRST_RETRY: Duration = Duration::from_millis(500);
const WATCHER_LONGEST_RETRY: Duration = Duration::from_secs(60);
/// How often a standing connection is checked, and how often a missing right is asked for again.
const WATCHER_CHECK_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatcherStep {
    Register,
    ReadRegistration,
    Adopt,
    ReadAdoption,
    Reattach,
}

impl WatcherStep {
    /// `mode` and `adoption_intent` of the request. No request to the route goes out without them.
    fn wire(self) -> (&'static str, &'static str) {
        match self {
            Self::Register => ("REGISTER_WATCHER", "BEGIN"),
            Self::ReadRegistration => ("REGISTER_WATCHER", "READ"),
            Self::Adopt => ("ADOPT_EXISTING", "BEGIN"),
            Self::ReadAdoption => ("ADOPT_EXISTING", "READ"),
            Self::Reattach => ("ADOPT_EXISTING", "REATTACH"),
        }
    }

    fn registers(self) -> bool {
        matches!(self, Self::Register | Self::ReadRegistration)
    }

    /// The step after an answer that settles nothing. `stored` says whether the backend named a finished adoption;
    /// `None` means that nobody knows what it did. A repeated registration has the same id, so it does nothing twice.
    /// An adoption begins again only after a read that found nothing: a backend that has once begun an operation
    /// refuses to reattach it.
    fn after_open_answer(self, stored: Option<bool>) -> Self {
        match (self, stored) {
            (Self::Register, _) => Self::ReadRegistration,
            (Self::ReadRegistration, _) => Self::Register,
            (Self::Adopt, _) | (Self::ReadAdoption, None) | (Self::Reattach, Some(_)) => Self::ReadAdoption,
            (Self::ReadAdoption, Some(false)) => Self::Adopt,
            (Self::ReadAdoption, Some(true)) | (Self::Reattach, None) => Self::Reattach,
        }
    }

    /// The step after a refusal, or after an answer that does not fit. The adoption may exist, so it is read before it
    /// begins again.
    fn after_refusal(self) -> Self {
        if self == Self::Adopt { Self::ReadAdoption } else { self }
    }
}

enum WatcherAnswer {
    Registered,
    Connected(PalmistryLaunchReceipt),
    Uncertain { stored: bool },
    Refused { status: u16, code: String },
    Unknown,
}

type WatcherHttpOutcome = Option<(u16, Zeroizing<Vec<u8>>)>;

/// The connection of the owned watcher for one login: registration, adoption, and the check that reattaches it after
/// a restart of the backend. At most one request is on its way at any time.
pub(crate) struct OwnedPalmistryAdoption {
    registration_id: Uuid,
    operation_id: Uuid,
    expected_os_creation_time_100ns: u64,
    ready: crate::diagnostics::palmistry_launch::SignedWatcherReady,
    provenance: AdoptedDiagnosticProvenance,
    account: Arc<crate::local_account::AuthenticatedContext>,
    url: String,
    original_request: serde_json::Value,
    step: WatcherStep,
    pending: Option<std::sync::mpsc::Receiver<WatcherHttpOutcome>>,
    /// When the next request is due. `None` while one is on its way, and for good after a refusal that no repetition
    /// changes.
    next_at: Option<Instant>,
    retry: Duration,
    reports: ReportImport,
}

impl OwnedPalmistryAdoption {
    pub(crate) fn new(
        operation_id: Uuid,
        ready: crate::diagnostics::palmistry_launch::SignedWatcherReady,
        provenance: AdoptedDiagnosticProvenance,
        account: Arc<crate::local_account::AuthenticatedContext>,
        backend_base_url: &str,
        request: serde_json::Value,
        paths: InternalDiagnosticsPaths,
    ) -> Result<Self, String> {
        if operation_id.is_nil() || !account.is_active()
            || ready.identity.session_id != provenance.session_id()
            || ready.identity.launch_nonce != provenance.launch_nonce()
            || ready.transport_public_key != provenance.transport_public_key()
        {
            return Err("Palmistry adoption owner or authentication is unavailable".into());
        }
        let adopt = request.get("adopt_existing")
            .ok_or("Palmistry adoption requires the existing watcher wire evidence")?;
        let expected_os_creation_time_100ns = adopt.get("os_creation_time_100ns")
            .and_then(serde_json::Value::as_u64).filter(|value| *value != 0)
            .ok_or("Palmistry adoption requires the original watcher OS generation")?;
        if request.get("session_id").and_then(serde_json::Value::as_str)
                != Some(provenance.session_id().to_string().as_str())
            || request.get("launch_nonce").and_then(serde_json::Value::as_str)
                != Some(Uuid::from_bytes(provenance.launch_nonce()).to_string().as_str())
            || request.get("parent_pid").and_then(serde_json::Value::as_u64)
                != Some(u64::from(std::process::id()))
            || request.get("transport_public_key").and_then(serde_json::Value::as_str)
                != Some(hex::encode(provenance.transport_public_key()).as_str())
            || adopt.get("process_uuid").and_then(serde_json::Value::as_str)
                != Some(ready.identity.process_instance_id.to_string().as_str())
            || adopt.get("watcher_pid").and_then(serde_json::Value::as_u64)
                != Some(u64::from(ready.identity.watcher_pid))
        {
            return Err("Palmistry adoption request differs from the owned watcher".into());
        }
        provenance.suspend();
        provenance.show_watcher_line(WatcherLine::TryingAgain);
        Ok(Self {
            registration_id: Uuid::now_v7(),
            operation_id,
            expected_os_creation_time_100ns,
            ready,
            provenance,
            account,
            url: format!("{}{}", backend_base_url.trim_end_matches('/'), PALMISTRY_START_PATH),
            original_request: request,
            step: WatcherStep::Register,
            pending: None,
            next_at: Some(Instant::now()),
            retry: WATCHER_FIRST_RETRY,
            reports: ReportImport::new(paths, backend_base_url),
        })
    }

    /// Nothing was registered, and the refusal belongs to the Workspace, so another Workspace may answer otherwise.
    pub(crate) fn refused_for_its_workspace(&self) -> bool {
        self.pending.is_none() && self.step.registers()
            && matches!(self.provenance.state.line(),
                WatcherLine::NoWorkProfile | WatcherLine::WorkProfileDoesNotFit | WatcherLine::MissingRight)
    }

    /// Ends the connection for this login.
    pub(crate) fn stop(&mut self, line: WatcherLine) {
        self.pending = None;
        self.next_at = None;
        self.provenance.suspend();
        self.provenance.show_watcher_line(line);
    }

    /// Takes an answer that has arrived and sends the next request when it is due. Never waits.
    pub(crate) fn advance(&mut self, runtime: &tokio::runtime::Handle, now: Instant) {
        use std::sync::mpsc::TryRecvError;
        if let Some(pending) = &self.pending {
            let outcome = match pending.try_recv() {
                Ok(outcome) => outcome,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => None,
            };
            self.pending = None;
            let answer = self.read_answer(outcome);
            self.settle(answer, now);
        }
        // A refused receipt only brings the check of a standing connection forward: both share the one request.
        if self.provenance.state.receipt_refused.swap(false, Ordering::AcqRel)
            && self.provenance.state.line() == WatcherLine::Connected
        {
            self.next_at = Some(now);
        }
        if self.next_at.is_some_and(|due| due <= now) {
            self.next_at = None;
            match self.send(runtime) {
                Ok(pending) => self.pending = Some(pending),
                Err(error) => {
                    tracing::warn!(%error, "the request for the crash watcher could not be sent");
                    self.settle(WatcherAnswer::Unknown, now);
                }
            }
        }
    }

    fn send(
        &self,
        runtime: &tokio::runtime::Handle,
    ) -> Result<std::sync::mpsc::Receiver<WatcherHttpOutcome>, String> {
        let (mode, intent) = self.step.wire();
        let operation_id = if self.step.registers() { self.registration_id } else { self.operation_id };
        let mut wire = self.original_request.clone();
        let object = wire.as_object_mut().ok_or("Palmistry adoption request is not an object")?;
        object.insert("mode".into(), mode.into());
        object.insert("adoption_operation_id".into(), operation_id.to_string().into());
        object.insert("adoption_intent".into(), intent.into());
        let client = crate::backend_client::shared_http_client();
        let request = self.account.authorize_builder(
            client.clone(),
            client.post(&self.url).timeout(Duration::from_secs(8)).json(&wire),
        )?;
        let account = Arc::clone(&self.account);
        let (sender, receiver) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            let outcome: WatcherHttpOutcome = async {
                let mut response = request.send().await.ok()?;
                let status = response.status();
                // Only a 401 says that the login is over. A 403 concerns the watcher and is shown at its line.
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    account.observe_status(status);
                }
                let mut body = Zeroizing::new(Vec::<u8>::new());
                while let Some(chunk) = response.chunk().await.ok()? {
                    if body.len().saturating_add(chunk.len()) > 64 * 1024 {
                        return None;
                    }
                    body.extend_from_slice(&chunk);
                }
                Some((status.as_u16(), body))
            }
            .await;
            let _ = sender.send(outcome);
        });
        Ok(receiver)
    }

    fn read_answer(&self, outcome: WatcherHttpOutcome) -> WatcherAnswer {
        #[derive(Deserialize)]
        struct Refusal {
            error: String,
        }
        let Some((status, body)) = outcome else {
            return WatcherAnswer::Unknown;
        };
        if !matches!(status, 200 | 202) {
            let code = serde_json::from_slice::<Refusal>(body.as_slice())
                .map(|refusal| refusal.error).unwrap_or_default();
            return WatcherAnswer::Refused { status, code };
        }
        let watcher_id = self.ready.identity.process_instance_id;
        if self.step.registers() {
            return match serde_json::from_slice::<WatcherRegistrationReply>(body.as_slice()) {
                Ok(reply) if reply.adoption_operation_id == self.registration_id
                    && reply.process_uuid == watcher_id =>
                {
                    match (status, reply.registration_status) {
                        (200, WatcherRegistrationStatus::Registered | WatcherRegistrationStatus::AlreadyRegistered) =>
                            WatcherAnswer::Registered,
                        (202, WatcherRegistrationStatus::Uncertain) => WatcherAnswer::Uncertain { stored: false },
                        _ => WatcherAnswer::Unknown,
                    }
                }
                _ => WatcherAnswer::Unknown,
            };
        }
        match serde_json::from_slice::<PalmistryAdoptionReply>(body.as_slice()) {
            Ok(reply) if reply.adoption_operation_id == self.operation_id && reply.process_uuid == watcher_id => {
                match (status, reply.adoption_status, reply.receipt) {
                    (202, PalmistryAdoptionStatus::Uncertain, None) => {
                        tracing::debug!(diagnostic = ?reply.diagnostic, "the adoption of the crash watcher is open");
                        WatcherAnswer::Uncertain { stored: reply.canonical_receipt.is_some() }
                    }
                    (200, PalmistryAdoptionStatus::Applied | PalmistryAdoptionStatus::AlreadyApplied
                        | PalmistryAdoptionStatus::Reattached, Some(receipt)) => WatcherAnswer::Connected(receipt),
                    _ => WatcherAnswer::Unknown,
                }
            }
            _ => WatcherAnswer::Unknown,
        }
    }

    fn settle(&mut self, answer: WatcherAnswer, now: Instant) {
        let check = now + WATCHER_CHECK_INTERVAL;
        let later = now + self.retry;
        self.retry = (self.retry * 2).min(WATCHER_LONGEST_RETRY);
        let (step, line, next_at) = match answer {
            WatcherAnswer::Registered => {
                self.retry = WATCHER_FIRST_RETRY;
                (WatcherStep::Adopt, WatcherLine::TryingAgain, Some(now))
            }
            WatcherAnswer::Connected(receipt) => match self.accept(&receipt) {
                Ok(()) => {
                    self.provenance.state.receipt_refused.store(false, Ordering::Release);
                    (WatcherStep::Reattach, WatcherLine::Connected, Some(check))
                }
                Err(error) => {
                    tracing::warn!(%error, "the answer for the crash watcher does not fit");
                    (self.step.after_refusal(), WatcherLine::TryingAgain, Some(later))
                }
            },
            WatcherAnswer::Uncertain { stored } => {
                let step = self.step.after_open_answer(Some(stored));
                // An adoption begins directly after the read that found nothing: in a wait it could still be finished.
                (step, WatcherLine::TryingAgain, Some(if step == WatcherStep::Adopt { now } else { later }))
            }
            WatcherAnswer::Unknown =>
                (self.step.after_open_answer(None), WatcherLine::TryingAgain, Some(later)),
            WatcherAnswer::Refused { status, code } => {
                tracing::warn!(status, %code, step = ?self.step, "the backend refused the crash watcher");
                match code.as_str() {
                    "HSK-409-WATCHER-WORK-PROFILE-NONE" => return self.stop(WatcherLine::NoWorkProfile),
                    "HSK-409-WATCHER-WORK-PROFILE-INVALID" => return self.stop(WatcherLine::WorkProfileDoesNotFit),
                    // Only a new watcher helps, and the app starts one with itself. A second login in one run of the
                    // app meets the watcher of the first one here.
                    "HSK-409-WATCHER-ALREADY-REGISTERED" | "HSK-503-WATCHER-ADMISSION-EXPIRED"
                    | "HSK-409-WATCHER-NOT-RUNNING" | "HSK-409-WATCHER-RETIRED" =>
                        return self.stop(WatcherLine::RestartHandshake),
                    "HSK-409-WATCHER-ADOPTED-BY-THIS-BACKEND"
                        if self.provenance.state.active.load(Ordering::Acquire) =>
                        (WatcherStep::Reattach, WatcherLine::Connected, Some(check)),
                    "HSK-409-WATCHER-ADOPTED-BY-THIS-BACKEND" | "HSK-409-WATCHER-NOT-ADOPTED" =>
                        (WatcherStep::ReadAdoption, WatcherLine::TryingAgain, Some(later)),
                    // The backend did nothing for this id and never will.
                    "HSK-409-WATCHER-REGISTRATION-ENDED" => {
                        self.registration_id = Uuid::now_v7();
                        (WatcherStep::Register, WatcherLine::TryingAgain, Some(later))
                    }
                    "HSK-409-WATCHER-BLOCKED-BY-OTHER-OPERATION" | "HSK-409-WATCHER-ADOPTION-NOT-SENT" => {
                        self.operation_id = Uuid::now_v7();
                        (WatcherStep::Adopt, WatcherLine::TryingAgain, Some(later))
                    }
                    _ if status == 403 => {
                        self.provenance.suspend();
                        (self.step.after_refusal(), WatcherLine::MissingRight, Some(check))
                    }
                    _ => (self.step.after_open_answer(None), WatcherLine::TryingAgain, Some(later)),
                }
            }
        };
        if line == WatcherLine::Connected {
            self.retry = WATCHER_FIRST_RETRY;
        }
        self.step = step;
        self.next_at = next_at;
        self.provenance.show_watcher_line(line);
    }

    fn accept(&self, receipt: &PalmistryLaunchReceipt) -> Result<(), String> {
        if !self.account.is_active() {
            return Err("Palmistry adoption authentication changed before activation".into());
        }
        if receipt.os_creation_time_100ns != self.expected_os_creation_time_100ns {
            return Err("Palmistry adoption response differs from the original watcher OS generation".into());
        }
        self.provenance.accept_adoption(&self.ready, receipt)
    }
}

const REPORT_FIRST_WAIT: Duration = Duration::from_secs(5);
const REPORT_LONGEST_WAIT: Duration = Duration::from_secs(10 * 60);

/// What the answer of the backend means for the file of a report.
enum ReportAnswer {
    /// Stored. The only answer that writes the `.ack`.
    Imported(RecoveredSurvivorSummary),
    /// Another report is stored under the same id. No repetition changes that.
    Conflict,
    /// Broken, or not signed by its watcher. The file goes to `rejected`.
    Rejected,
    /// From another computer, or of a form that this app does not know. The file stays and is not sent again before
    /// the next start of the app.
    Kept,
    /// The file stays and is sent again later. Also for a report that belongs to somebody else on this computer: the
    /// backend does not tell the two apart, so nothing is shown.
    Later,
    /// The backend answers nobody now, so the other reports wait too.
    Away,
}

fn report_answer(status: u16, body: serde_json::Value, record_id: Uuid) -> ReportAnswer {
    #[derive(Deserialize)]
    struct Reply {
        imported: bool,
        summary: RecoveredSurvivorSummary,
    }
    if status == 200 {
        return match serde_json::from_value::<Reply>(body) {
            Ok(reply) if reply.imported && reply.summary.imported && reply.summary.record_id == record_id =>
                ReportAnswer::Imported(reply.summary),
            _ => ReportAnswer::Later,
        };
    }
    match (status, body["reason"].as_str().unwrap_or_default()) {
        (409, "report_conflict") => ReportAnswer::Conflict,
        (409, "other_host") => ReportAnswer::Kept,
        (400, "report_invalid") => ReportAnswer::Rejected,
        (401 | 503, _) => ReportAnswer::Away,
        _ => ReportAnswer::Later,
    }
}

/// Sends signed reports of earlier runs to the backend and does with each file what the answer asks for.
struct ReportSender {
    session_id: Uuid,
    launch_nonce: Uuid,
    backend_base_url: String,
    paths: InternalDiagnosticsPaths,
    account: Option<Arc<crate::local_account::AuthenticatedContext>>,
}

impl ReportSender {
    async fn import(&self, summary: &RecoveredSurvivorSummary, signing_secret: &[u8; 32]) -> ReportAnswer {
        let answer = self.send(summary, signing_secret).await;
        match &answer {
            ReportAnswer::Imported(_) => {
                let ack = self.paths.recovered_dir.join(format!("{}.ack", summary.record_id));
                match write_atomic_durable(&ack, b"flight_recorder_imported\n") {
                    Ok(()) => show_report_imported(summary.record_id),
                    Err(error) => tracing::warn!(
                        %error, record_id = %summary.record_id, "an imported crash report could not be marked"
                    ),
                }
            }
            ReportAnswer::Rejected => quarantine_survivor_record(&self.paths, summary),
            _ => {}
        }
        answer
    }

    async fn send(&self, summary: &RecoveredSurvivorSummary, signing_secret: &[u8; 32]) -> ReportAnswer {
        let Ok(bytes) = fs::read(survivor_report_path(&self.paths, summary)) else {
            return ReportAnswer::Later;
        };
        let Ok(report) = serde_json::from_slice::<palmistry_control_protocol::SurvivorReport>(&bytes) else {
            return ReportAnswer::Kept;
        };
        let client = crate::backend_client::shared_http_client();
        let url = format!("{}{PALMISTRY_RECOVER_PATH}", self.backend_base_url.trim_end_matches('/'));
        let mut request = client.post(url).timeout(Duration::from_secs(8)).json(&PalmistryRecoverRequest {
            current_session_id: self.session_id,
            launch_nonce: self.launch_nonce,
            source_process_uuid: report.process_uuid,
            summary,
            proof: recovery_proof(self.session_id, self.launch_nonce, summary, report.process_uuid, signing_secret),
        });
        if let Some(account) = &self.account {
            let Ok(authorized) = account.authorize_builder(client.clone(), request) else {
                return ReportAnswer::Away;
            };
            request = authorized;
        }
        let Ok(response) = request.send().await else {
            return ReportAnswer::Away;
        };
        let status = response.status();
        // Only a 401 says that the login is over. A 403 is also the answer for the report of somebody else.
        if let Some(account) = self.account.as_ref().filter(|_| status == reqwest::StatusCode::UNAUTHORIZED) {
            account.observe_status(status);
        }
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        tracing::info!(
            record_id = %summary.record_id, status = status.as_u16(), reason = body["reason"].as_str(),
            "crash report sent"
        );
        report_answer(status.as_u16(), body, summary.record_id)
    }
}

/// The list of recovered records in the app says so from now on, not only after the next start.
fn show_report_imported(record_id: Uuid) {
    let Some(shared) = ACTIVE_DIAGNOSTICS.get().and_then(|slot| lock_unpoisoned(slot).upgrade()) else {
        return;
    };
    for item in &mut lock_unpoisoned(&shared.state).recovered_survivors {
        item.imported |= item.record_id == record_id;
    }
    InternalDiagnostics { shared }.record(InternalDiagnosticEvent::mechanical(
        DiagnosticMechanism::Palmistry,
        DiagnosticEventState::Recovered,
        Some(DiagnosticCode::WatcherRecoveredRecord),
    ));
}

/// The import of the reports in the own folder for one connection. One pass over the folder at a time.
struct ReportImport {
    paths: InternalDiagnosticsPaths,
    backend_base_url: String,
    pending: Option<std::sync::mpsc::Receiver<Vec<(RecoveredSurvivorSummary, ReportAnswer)>>>,
    next_at: Instant,
    wait: Duration,
}

impl ReportImport {
    fn new(paths: InternalDiagnosticsPaths, backend_base_url: &str) -> Self {
        Self {
            paths,
            backend_base_url: backend_base_url.to_owned(),
            pending: None,
            next_at: Instant::now(),
            wait: REPORT_FIRST_WAIT,
        }
    }
}

impl OwnedPalmistryAdoption {
    /// Sends the reports of earlier runs while the own watcher is connected, with growing waits. Never waits itself.
    pub(crate) fn import_reports(&mut self, runtime: &tokio::runtime::Handle, now: Instant) {
        use std::sync::mpsc::TryRecvError;
        if let Some(pending) = &self.reports.pending {
            let answers = match pending.try_recv() {
                Ok(answers) => answers,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Vec::new(),
            };
            self.reports.pending = None;
            self.reports.next_at = now + self.reports.wait;
            self.reports.wait = (self.reports.wait * 2).min(REPORT_LONGEST_WAIT);
            for (report, answer) in answers {
                let notice = match answer {
                    ReportAnswer::Imported(stored) => Some(crash_notice(&stored, true)),
                    ReportAnswer::Conflict => Some(crash_notice(&report, false)),
                    ReportAnswer::Kept | ReportAnswer::Rejected => None,
                    ReportAnswer::Later | ReportAnswer::Away => continue,
                };
                if lock_unpoisoned(&self.provenance.state.settled_reports).insert(report.record_id) {
                    lock_unpoisoned(&self.provenance.state.crash_notices).extend(notice);
                }
            }
        }
        if self.provenance.state.line() != WatcherLine::Connected || now < self.reports.next_at {
            return;
        }
        let Some(signing_secret) = lock_unpoisoned(&self.provenance.state.signing_secret).as_ref().cloned() else {
            return;
        };
        let sender = ReportSender {
            session_id: self.provenance.state.session_id,
            launch_nonce: self.provenance.state.launch_nonce,
            backend_base_url: self.reports.backend_base_url.clone(),
            paths: self.reports.paths.clone(),
            account: Some(Arc::clone(&self.account)),
        };
        let settled = lock_unpoisoned(&self.provenance.state.settled_reports).clone();
        let (answers, pending) = std::sync::mpsc::channel();
        self.reports.pending = Some(pending);
        runtime.spawn(async move {
            let reports = scan_survivors(&sender.paths).unwrap_or_else(|error| {
                tracing::warn!(%error, "the folder with the crash reports cannot be read");
                Vec::new()
            });
            let mut found = Vec::new();
            for report in reports {
                // A report about this run belongs to a run that has not ended.
                if report.imported || report.source_session_id == sender.session_id
                    || settled.contains(&report.record_id)
                {
                    continue;
                }
                let answer = sender.import(&report, &signing_secret).await;
                let away = matches!(answer, ReportAnswer::Away);
                found.push((report, answer));
                if away {
                    break;
                }
            }
            let _ = answers.send(found);
        });
    }
}

/// The local day and minute of a report.
pub(crate) fn local_minute(unix_ms: u128) -> String {
    i64::try_from(unix_ms).ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(|| "an unknown day".to_owned(), |time| {
            time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()
        })
}

/// One sentence for the user about an earlier run. `stored` is false when the backend holds another report under the
/// same id.
fn crash_notice(report: &RecoveredSurvivorSummary, stored: bool) -> String {
    let time = local_minute(report.observed_at_unix_ms.into());
    // After a freeze Handshake may have gone on and ended as usual.
    let (event, kind) = if report.kind == "gui_freeze" {
        ("did not respond", "freeze")
    } else {
        ("ended unexpectedly", "crash")
    };
    if !stored {
        return format!("Handshake {event} on {time}. This crash report does not fit the stored one.");
    }
    let exit = report.parent_exit_code.map(|code| format!(", exit 0x{code:X}")).unwrap_or_default();
    let minidump = match report.minidump_status.as_str() {
        "written" => "minidump written",
        "failed_while_running" => "minidump failed",
        _ => "no minidump",
    };
    format!("Handshake {event} on {time} ({kind}{exit}, {minidump}).")
}

/// A notice without its codes: what happened and when.
pub(crate) fn plain_crash_notice(notice: &str) -> &str {
    let end = notice.find(" (").or_else(|| notice.find(". "));
    notice[..end.unwrap_or(notice.len())].trim_end_matches('.')
}

/// What the import told about earlier runs since this login began.
pub(crate) fn crash_notices() -> Vec<String> {
    adopted_provenance().map(|state| lock_unpoisoned(&state.crash_notices).clone()).unwrap_or_default()
}

pub(crate) fn close_crash_notices() {
    if let Some(state) = adopted_provenance() {
        lock_unpoisoned(&state.crash_notices).clear();
    }
}

/// Whether the backend has confirmed the import of this signed report.
pub(crate) fn report_was_imported(record_id: Uuid) -> bool {
    diagnostics_root().join("recovered").join(format!("{record_id}.ack")).is_file()
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PalmistryLaunchReceipt {
    pub session_id: Uuid,
    pub process_uuid: Uuid,
    pub os_pid: u32,
    pub sandbox_adapter_id: String,
    pub ledger_start_durable: bool,
    pub os_creation_time_100ns: u64,
    argus_signing_secret_envelope: TransportSigningSecretEnvelope,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransportSigningSecretEnvelope {
    server_public_key: String,
    nonce: String,
    ciphertext: String,
}

impl fmt::Debug for PalmistryLaunchReceipt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PalmistryLaunchReceipt")
            .field("session_id", &self.session_id)
            .field("process_uuid", &self.process_uuid)
            .field("os_pid", &self.os_pid)
            .field("sandbox_adapter_id", &self.sandbox_adapter_id)
            .field("ledger_start_durable", &self.ledger_start_durable)
            .field("os_creation_time_100ns", &self.os_creation_time_100ns)
            .field("argus_signing_secret_envelope", &"[SEALED]")
            .finish()
    }
}

impl InternalDiagnosticsPaths {
    pub fn resolve(session_id: Uuid) -> io::Result<Self> {
        let root = diagnostics_root();
        let crash_dir = root.join("crashes");
        let survivor_dir = own_survivor_dir();
        let recovered_dir = root.join("recovered");
        fs::create_dir_all(&crash_dir)?;
        fs::create_dir_all(&survivor_dir)?;
        fs::create_dir_all(&recovered_dir)?;
        restrict_diagnostics_path(&root)?;
        restrict_diagnostics_path(&crash_dir)?;
        restrict_diagnostics_path(&survivor_dir)?;
        restrict_diagnostics_path(&recovered_dir)?;
        let session = session_id.to_string();
        Ok(Self {
            ring: root.join(format!("ring-{session}.bin")),
            panic_signal: root.join(format!("panic-{session}.signal.json")),
            panic_ack: root.join(format!("panic-{session}.ack")),
            shutdown_signal: root.join(format!("shutdown-{session}.signal")),
            ready_signal: root.join(format!("ready-{session}.json")),
            root,
            crash_dir,
            survivor_dir,
            recovered_dir,
        })
    }
}

#[derive(Clone)]
pub struct InternalDiagnostics {
    shared: Arc<SharedDiagnostics>,
}

pub struct DiagnosticObservationProvenance {
    pub session_id: Uuid,
    pub signing_secret: Zeroizing<[u8; 32]>,
    pub heartbeat_counter: u64,
}

pub fn active_observation_provenance() -> Option<DiagnosticObservationProvenance> {
    if let Some(state) = adopted_provenance() {
        if !state.active.load(Ordering::Acquire) { return None; }
        let heartbeat_counter = crate::diagnostics::recorder::current_heartbeat_counter();
        if heartbeat_counter == 0 { return None; }
        let signing_secret = lock_unpoisoned(&state.signing_secret).as_ref().cloned()?;
        return Some(DiagnosticObservationProvenance { session_id: state.session_id, signing_secret, heartbeat_counter });
    }
    let shared =
        lock_unpoisoned(ACTIVE_DIAGNOSTICS.get_or_init(|| Mutex::new(Weak::new()))).upgrade()?;
    let heartbeat_counter = lock_unpoisoned(&shared.state).heartbeat_counter;
    let signing_secret = lock_unpoisoned(&shared.argus_signing_secret)
        .as_ref()
        .cloned()?;
    Some(DiagnosticObservationProvenance {
        session_id: shared.session_id,
        signing_secret,
        heartbeat_counter,
    })
}

pub fn emit_behavior_observation_open(
    behavior_id: &str,
    run_id: &str,
    lane_id: &str,
) -> Option<DiagnosticObservationProvenance> {
    if let Some(state) = adopted_provenance() {
        let provenance = active_observation_provenance()?;
        let observed_at_unix_ms = unix_ms();
        let digest = behavior_observation_hmac(behavior_id, run_id, lane_id,
            provenance.heartbeat_counter, observed_at_unix_ms, provenance.signing_secret.as_ref());
        let digest: [u8; 32] = hex::decode(digest).ok()?.try_into().ok()?;
        if !crate::diagnostics::recorder::publish_behavior_observation(
            provenance.heartbeat_counter, observed_at_unix_ms, *state.launch_nonce.as_bytes(), digest,
        ) { return None; }
        return Some(provenance);
    }
    let shared =
        lock_unpoisoned(ACTIVE_DIAGNOSTICS.get_or_init(|| Mutex::new(Weak::new()))).upgrade()?;
    InternalDiagnostics { shared }.emit_behavior_observation(behavior_id, run_id, lane_id)
}

struct SharedDiagnostics {
    session_id: Uuid,
    launch_nonce: Uuid,
    argus_signing_secret: Mutex<Option<Zeroizing<[u8; 32]>>>,
    paths: InternalDiagnosticsPaths,
    started: Instant,
    ring: Mutex<MappedRingWriter>,
    panic_latch: PanicLatch,
    state: Mutex<RuntimeState>,
    stop_sampler: AtomicBool,
    /// WP-1: operator-controllable pause for the resource sampler ONLY. When `true`, the sampler thread
    /// skips its `sample()` + snapshot publish for that tick but keeps looping (so it resumes without a
    /// respawn). Deliberately independent of `stop_sampler`, the panic hook, the frame-time tick, and
    /// Palmistry — pausing background counters must never blind the crash path or starve the Argus
    /// signing-secret rotation the Palmistry watcher performs.
    sampler_paused: AtomicBool,
}

struct RuntimeState {
    heartbeat_counter: u64,
    frame_samples: VecDeque<u64>,
    resources: ResourceCounters,
    events: VecDeque<InternalDiagnosticEvent>,
    behavior_observations: VecDeque<BehaviorObservation>,
    last_publish: Instant,
    recovered_survivors: Vec<RecoveredSurvivorSummary>,
}

struct PanicLatch {
    map: MmapMut,
    fired: AtomicBool,
}

impl PanicLatch {
    fn signal(&self) {
        if self
            .fired
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            mapped_atomic_u32(&self.map, OFFSET_PANIC_PENDING).store(1, Ordering::Release);
            let _ = self.map.flush_range(0, RING_HEADER_BYTES);
        }
    }
}

impl Drop for SharedDiagnostics {
    fn drop(&mut self) {
        self.stop_sampler.store(true, Ordering::Release);
        if let Ok(secret) = self.argus_signing_secret.get_mut() {
            secret.zeroize();
        }
    }
}

impl InternalDiagnostics {
    pub fn start() -> io::Result<Self> {
        let session_id = Uuid::now_v7();
        let launch_nonce = Uuid::now_v7();
        let paths = InternalDiagnosticsPaths::resolve(session_id)?;
        remove_if_exists(&paths.panic_ack)?;
        remove_if_exists(&paths.shutdown_signal)?;
        remove_if_exists(&paths.ready_signal)?;
        let recovered_survivors = scan_survivors(&paths)?;
        let mut ring =
            MappedRingWriter::create(&paths.ring, std::process::id(), session_id, launch_nonce)?;
        restrict_diagnostics_path(&paths.ring)?;
        let panic_latch = ring.take_panic_latch()?;
        let started = Instant::now();
        let snapshot = InternalDiagnosticsSnapshot {
            schema_id: INTERNAL_DIAGNOSTICS_SCHEMA_ID.to_owned(),
            ring_version: INTERNAL_DIAGNOSTICS_RING_VERSION,
            session_id,
            launch_nonce,
            process_id: std::process::id(),
            build_id: build_id(),
            heartbeat_counter: 0,
            heartbeat_unix_ms: unix_ms(),
            heartbeat_monotonic_ms: 0,
            frame_time: FrameTimeStats::default(),
            resources: ResourceCounters::default(),
            events: Vec::new(),
            behavior_observations: Vec::new(),
        };
        ring.publish(&snapshot)?;
        let diagnostics = Self {
            shared: Arc::new(SharedDiagnostics {
                session_id,
                launch_nonce,
                argus_signing_secret: Mutex::new(None),
                paths,
                started,
                ring: Mutex::new(ring),
                panic_latch,
                state: Mutex::new(RuntimeState {
                    heartbeat_counter: 0,
                    frame_samples: VecDeque::with_capacity(INTERNAL_DIAGNOSTICS_FRAME_CAP),
                    resources: ResourceCounters::default(),
                    events: VecDeque::with_capacity(INTERNAL_DIAGNOSTICS_EVENT_CAP),
                    behavior_observations: VecDeque::with_capacity(
                        INTERNAL_DIAGNOSTICS_BEHAVIOR_OBSERVATION_CAP,
                    ),
                    last_publish: Instant::now(),
                    recovered_survivors,
                }),
                stop_sampler: AtomicBool::new(false),
                sampler_paused: AtomicBool::new(false),
            }),
        };
        *lock_unpoisoned(ACTIVE_DIAGNOSTICS.get_or_init(|| Mutex::new(Weak::new()))) =
            Arc::downgrade(&diagnostics.shared);
        diagnostics.record(InternalDiagnosticEvent::mechanical(
            DiagnosticMechanism::Heartbeat,
            DiagnosticEventState::Started,
            None,
        ));
        diagnostics.start_resource_sampler(DEFAULT_RESOURCE_SAMPLE_INTERVAL);
        Ok(diagnostics)
    }

    pub fn session_id(&self) -> Uuid {
        self.shared.session_id
    }

    pub fn paths(&self) -> &InternalDiagnosticsPaths {
        &self.shared.paths
    }

    pub fn launch_nonce(&self) -> Uuid {
        self.shared.launch_nonce
    }

    pub fn argus_signing_secret(&self) -> Option<Zeroizing<[u8; 32]>> {
        lock_unpoisoned(&self.shared.argus_signing_secret)
            .as_ref()
            .cloned()
    }

    /// Live secret lookup used by the already-bound MCP server. Keeping a
    /// weak reference avoids extending diagnostics lifetime while allowing a
    /// successful backend reauthentication to rotate receipt signing without
    /// restarting the listener.
    pub fn argus_signing_secret_provider(
        &self,
    ) -> Arc<dyn Fn() -> Option<Zeroizing<[u8; 32]>> + Send + Sync + 'static> {
        let shared = Arc::downgrade(&self.shared);
        Arc::new(move || {
            let shared = shared.upgrade()?;
            let signing_secret = {
                let guard = lock_unpoisoned(&shared.argus_signing_secret);
                guard.as_ref().cloned()
            };
            signing_secret
        })
    }

    pub fn recovered_survivors(&self) -> Vec<RecoveredSurvivorSummary> {
        lock_unpoisoned(&self.shared.state)
            .recovered_survivors
            .clone()
    }

    /// WP-1: enable/disable the background resource sampler at runtime. `enabled == false` pauses only
    /// the CPU/RSS/GPU counter sampling + snapshot publish; the sampler thread keeps looping so a later
    /// re-enable resumes without a respawn. The panic hook, frame-time tick, and Palmistry maintenance
    /// are untouched, so this can never blind the crash path or the Argus signing-secret rotation.
    /// Idempotent; safe to call every frame from the UI thread.
    pub fn set_resource_sampling_enabled(&self, enabled: bool) {
        self.shared
            .sampler_paused
            .store(!enabled, Ordering::Release);
    }

    /// WP-1: whether background resource sampling is currently enabled (not paused). Real state for the
    /// Settings Diagnostics status display + tests.
    pub fn resource_sampling_enabled(&self) -> bool {
        !self.shared.sampler_paused.load(Ordering::Acquire)
    }

    /// Called once per real egui frame. The heartbeat atomics are updated every
    /// call; the larger JSON snapshot is rate-limited to avoid frame jank.
    pub fn tick_frame(&self, frame_duration: Duration) {
        let now_unix_ms = unix_ms();
        let monotonic_ms = duration_ms_u64(self.shared.started.elapsed());
        let duration_micros = duration_micros_u64(frame_duration);
        let (heartbeat_counter, should_publish, slow_event) = {
            let mut state = lock_unpoisoned(&self.shared.state);
            state.heartbeat_counter = state.heartbeat_counter.saturating_add(1);
            if state.frame_samples.len() == INTERNAL_DIAGNOSTICS_FRAME_CAP {
                state.frame_samples.pop_front();
            }
            state.frame_samples.push_back(duration_micros);
            let slow_event =
                (frame_duration >= Duration::from_millis(100)).then_some(InternalDiagnosticEvent {
                    duration_micros: Some(duration_micros),
                    ..InternalDiagnosticEvent::mechanical(
                        DiagnosticMechanism::FrameTime,
                        DiagnosticEventState::Degraded,
                        Some(DiagnosticCode::FrameSlow),
                    )
                });
            let should_publish = state.last_publish.elapsed() >= DEFAULT_RING_PUBLISH_INTERVAL
                || slow_event.is_some();
            (state.heartbeat_counter, should_publish, slow_event)
        };
        {
            let ring = lock_unpoisoned(&self.shared.ring);
            ring.publish_heartbeat(heartbeat_counter, now_unix_ms, monotonic_ms);
        }
        if let Some(event) = slow_event {
            self.record(event);
        } else if should_publish {
            let _ = self.publish_snapshot();
        }
    }

    pub fn record(&self, event: InternalDiagnosticEvent) {
        {
            let mut state = lock_unpoisoned(&self.shared.state);
            if state.events.len() == INTERNAL_DIAGNOSTICS_EVENT_CAP {
                state.events.pop_front();
            }
            state.events.push_back(event);
        }
        if let Err(error) = self.publish_snapshot() {
            tracing::error!(error = %error, "internal_diagnostics ring publish failed");
        }
    }

    pub fn emit_behavior_observation(
        &self,
        behavior_id: &str,
        run_id: &str,
        lane_id: &str,
    ) -> Option<DiagnosticObservationProvenance> {
        let observed_at_unix_ms = unix_ms();
        let signing_secret = self.argus_signing_secret()?;
        let heartbeat_counter = {
            let mut state = lock_unpoisoned(&self.shared.state);
            state.heartbeat_counter = state.heartbeat_counter.max(1);
            let heartbeat_counter = state.heartbeat_counter;
            let correlation_hmac = behavior_observation_hmac(
                behavior_id,
                run_id,
                lane_id,
                heartbeat_counter,
                observed_at_unix_ms,
                signing_secret.as_ref(),
            );
            if state.behavior_observations.len() == INTERNAL_DIAGNOSTICS_BEHAVIOR_OBSERVATION_CAP {
                state.behavior_observations.pop_front();
            }
            state.behavior_observations.push_back(BehaviorObservation {
                mechanism: "model_lane_behavior_observation".to_owned(),
                heartbeat_counter,
                observed_at_unix_ms,
                correlation_hmac,
            });
            heartbeat_counter
        };
        self.publish_snapshot().ok()?;
        Some(DiagnosticObservationProvenance {
            session_id: self.shared.session_id,
            signing_secret,
            heartbeat_counter,
        })
    }

    pub fn snapshot(&self) -> InternalDiagnosticsSnapshot {
        let state = lock_unpoisoned(&self.shared.state);
        snapshot_from_state(&self.shared, &state)
    }

    pub fn publish_snapshot(&self) -> io::Result<()> {
        let snapshot = {
            let mut state = lock_unpoisoned(&self.shared.state);
            state.last_publish = Instant::now();
            snapshot_from_state(&self.shared, &state)
        };
        lock_unpoisoned(&self.shared.ring).publish(&snapshot)
    }

    pub fn install_panic_hook(&self) -> bool {
        static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();
        if PANIC_HOOK_INSTALLED.set(()).is_err() {
            return false;
        }
        let diagnostics = self.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            diagnostics.shared.panic_latch.signal();
            diagnostics.write_durable_crash_record(info);
            previous(info);
        }));
        true
    }

    fn write_durable_crash_record(&self, info: &std::panic::PanicHookInfo<'_>) {
        static WRITING_CRASH_RECORD: AtomicBool = AtomicBool::new(false);
        if WRITING_CRASH_RECORD.swap(true, Ordering::AcqRel) {
            return;
        }
        let write = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let crash_id = Uuid::now_v7();
            let payload_class = panic_payload_class(info.payload());
            let (location_file_sha256, location_line, location_column) = info
                .location()
                .map(|location| {
                    (
                        Some(hex_sha256(location.file().as_bytes())),
                        Some(location.line()),
                        Some(location.column()),
                    )
                })
                .unwrap_or((None, None, None));
            let last_events = self
                .shared
                .state
                .try_lock()
                .map(|state| {
                    state
                        .events
                        .iter()
                        .rev()
                        .take(INTERNAL_DIAGNOSTICS_CRASH_EVENT_CAP)
                        .cloned()
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect()
                })
                .unwrap_or_default();
            let record = DurableCrashRecord {
                schema_id: "hsk.internal_diagnostics.crash@1".to_owned(),
                crash_id,
                session_id: self.shared.session_id,
                process_id: std::process::id(),
                observed_at_unix_ms: unix_ms(),
                build_id: build_id(),
                payload_class,
                location_file_sha256,
                location_line,
                location_column,
                redacted_backtrace: redacted_backtrace(),
                last_events,
            };
            let bytes = serde_json::to_vec(&record)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let path = self
                .shared
                .paths
                .crash_dir
                .join(format!("crash-{crash_id}.json"));
            write_atomic_durable(&path, &bytes)
        }));
        if !matches!(write, Ok(Ok(()))) {
            self.shared.panic_latch.signal();
        }
    }

    /// Ask the production backend to launch Palmistry through its dedicated
    /// process adapter and durably register the complete watcher lifecycle.
    /// The GUI never uses a bare `Command`, so a backend/ledger failure leaves
    /// the watcher unavailable rather than silently unmanaged.
    pub async fn launch_palmistry(
        &self,
        backend_base_url: &str,
    ) -> Result<(PalmistryLaunchReceipt, bool), String> {
        let transport_secret = Zeroizing::new(rand::random::<[u8; 32]>());
        let transport_public = MontgomeryPoint::mul_base_clamped(*transport_secret);
        let request = PalmistryLaunchRequest {
            session_id: self.shared.session_id,
            launch_nonce: self.shared.launch_nonce,
            parent_pid: std::process::id(),
            ring: &self.shared.paths.ring,
            survivor_dir: &self.shared.paths.survivor_dir,
            panic_signal: &self.shared.paths.panic_signal,
            panic_ack: &self.shared.paths.panic_ack,
            shutdown_signal: &self.shared.paths.shutdown_signal,
            ready_signal: &self.shared.paths.ready_signal,
            transport_public_key: hex::encode(transport_public.as_bytes()),
        };
        let url = format!(
            "{}{}",
            backend_base_url.trim_end_matches('/'),
            PALMISTRY_START_PATH
        );
        let mut response = crate::backend_client::shared_http_client()
            .post(url)
            .timeout(Duration::from_secs(8))
            .json(&request)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        // The signing secret is AEAD-sealed before it reaches this response, so
        // reqwest/Axum transport allocations retain ciphertext only. Still do
        // not aggregate even that response with `Response::bytes()`: copy
        // bounded chunks into a Zeroizing buffer and wipe the retained body.
        const MAX_LAUNCH_RESPONSE_BYTES: usize = 64 * 1024;
        let mut body = Zeroizing::new(Vec::with_capacity(1024));
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            if body.len().saturating_add(chunk.len()) > MAX_LAUNCH_RESPONSE_BYTES {
                return Err("Palmistry start response exceeded 64 KiB".to_owned());
            }
            body.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(format!(
                "Palmistry start returned HTTP {status}: {}",
                String::from_utf8_lossy(body.as_slice())
            ));
        }
        let receipt: PalmistryLaunchReceipt =
            serde_json::from_slice(body.as_slice()).map_err(|error| error.to_string())?;
        if receipt.session_id != self.shared.session_id
            || !receipt.ledger_start_durable
            || receipt.sandbox_adapter_id != "palmistry_watcher"
        {
            return Err("Palmistry start receipt failed identity/durability validation".to_owned());
        }
        let signing_secret = open_transport_signing_secret(
            &receipt.argus_signing_secret_envelope,
            &transport_secret,
            self.shared.session_id,
            self.shared.launch_nonce,
        )?;
        let rotated = {
            let mut active = lock_unpoisoned(&self.shared.argus_signing_secret);
            let rotated = active
                .as_ref()
                .is_none_or(|current| current.as_ref() != signing_secret.as_ref());
            *active = Some(signing_secret);
            rotated
        };
        if rotated {
            self.record(InternalDiagnosticEvent::mechanical(
                DiagnosticMechanism::Palmistry,
                DiagnosticEventState::Started,
                None,
            ));
        }
        Ok((receipt, rotated))
    }

    /// Maintain backend authentication for the whole native session. Every
    /// request has a hard timeout, while the supervisor itself is intentionally
    /// durable: it retries through an initially unavailable backend and keeps
    /// reconciling after success so a later backend restart reattaches the
    /// durable watcher and atomically rotates the live MCP signing secret.
    pub async fn maintain_palmistry(
        &self,
        backend_base_url: &str,
        on_signing_secret_rotated: impl Fn() + Send + Sync,
    ) {
        let mut delay = Duration::from_millis(200);
        self.start_survivor_forwarder(backend_base_url.to_owned());
        loop {
            if self.shared.stop_sampler.load(Ordering::Acquire) {
                return;
            }
            match self.launch_palmistry(backend_base_url).await {
                Ok((_, rotated)) => {
                    if rotated {
                        on_signing_secret_rotated();
                    }
                    self.import_pending_survivors(backend_base_url).await;
                    delay = Duration::from_secs(5);
                }
                Err(error) => {
                    self.record(InternalDiagnosticEvent::mechanical(
                        DiagnosticMechanism::Palmistry,
                        DiagnosticEventState::Degraded,
                        Some(DiagnosticCode::WatcherUnavailable),
                    ));
                    tracing::warn!(error = %error, "Palmistry authentication reconciliation failed");
                    delay = (delay * 2).min(Duration::from_secs(10));
                }
            }
            tokio::time::sleep(delay).await;
        }
    }

    async fn import_pending_survivors(&self, backend_base_url: &str) {
        if let Ok(records) = scan_survivors(&self.shared.paths) {
            let mut state = lock_unpoisoned(&self.shared.state);
            for record in records {
                if let Some(existing) = state
                    .recovered_survivors
                    .iter_mut()
                    .find(|existing| existing.record_id == record.record_id)
                {
                    *existing = record;
                } else {
                    state.recovered_survivors.push(record);
                }
            }
            state
                .recovered_survivors
                .sort_by_key(|record| (record.observed_at_unix_ms, record.record_id));
        }
        let pending = self.recovered_survivors();
        let sender = ReportSender {
            session_id: self.shared.session_id,
            launch_nonce: self.shared.launch_nonce,
            backend_base_url: backend_base_url.to_owned(),
            paths: self.shared.paths.clone(),
            account: None,
        };
        for summary in pending.into_iter().filter(|value| !value.imported) {
            let Some(signing_secret) = self.argus_signing_secret() else {
                return;
            };
            sender.import(&summary, &signing_secret).await;
        }
    }

    fn start_survivor_forwarder(&self, backend_base_url: String) {
        let shared = Arc::downgrade(&self.shared);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                let Some(shared) = shared.upgrade() else {
                    break;
                };
                if shared.stop_sampler.load(Ordering::Acquire) {
                    break;
                }
                InternalDiagnostics { shared }
                    .import_pending_survivors(&backend_base_url)
                    .await;
            }
        });
    }

    pub fn mark_explicit_shutdown(&self) -> io::Result<()> {
        self.shared.stop_sampler.store(true, Ordering::Release);
        self.record(InternalDiagnosticEvent::mechanical(
            DiagnosticMechanism::Heartbeat,
            DiagnosticEventState::Stopped,
            None,
        ));
        write_atomic_durable(&self.shared.paths.shutdown_signal, b"explicit_shutdown\n")
    }

    fn start_resource_sampler(&self, interval: Duration) {
        let shared = Arc::downgrade(&self.shared);
        let _ = thread::Builder::new()
            .name("internal-diagnostics-resource".to_owned())
            .spawn(move || {
                let mut sampler = PlatformResourceSampler::default();
                loop {
                    thread::sleep(interval);
                    let Some(shared) = shared.upgrade() else {
                        break;
                    };
                    let diagnostics = InternalDiagnostics { shared };
                    if diagnostics.shared.stop_sampler.load(Ordering::Acquire) {
                        break;
                    }
                    // WP-1: operator-paused sampling skips the sample + publish but keeps the thread
                    // alive so a later resume needs no respawn. Panic hook / frame-time / Palmistry
                    // are untouched.
                    if diagnostics.shared.sampler_paused.load(Ordering::Acquire) {
                        continue;
                    }
                    let counters = sampler.sample();
                    let unavailable =
                        counters.cpu_percent.is_none() || counters.rss_bytes.is_none();
                    {
                        lock_unpoisoned(&diagnostics.shared.state).resources = counters;
                    }
                    if unavailable {
                        diagnostics.record(InternalDiagnosticEvent::mechanical(
                            DiagnosticMechanism::ResourceSampler,
                            DiagnosticEventState::Degraded,
                            Some(DiagnosticCode::ResourceSampleUnavailable),
                        ));
                    } else {
                        let _ = diagnostics.publish_snapshot();
                    }
                }
            });
    }
}

fn open_transport_signing_secret(
    envelope: &TransportSigningSecretEnvelope,
    transport_secret: &[u8; 32],
    session_id: Uuid,
    launch_nonce: Uuid,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let server_public = decode_hex_array::<32>(&envelope.server_public_key)
        .map_err(|_| "Palmistry returned an invalid transport public key".to_owned())?;
    let nonce = decode_hex_array::<12>(&envelope.nonce)
        .map_err(|_| "Palmistry returned an invalid transport nonce".to_owned())?;
    let mut plaintext = Zeroizing::new(
        hex::decode(&envelope.ciphertext)
            .map_err(|_| "Palmistry returned invalid sealed secret bytes".to_owned())?,
    );
    let shared = Zeroizing::new(
        MontgomeryPoint(server_public)
            .mul_clamped(*transport_secret)
            .to_bytes(),
    );
    let key = palmistry_transport_key(&shared, session_id, launch_nonce);
    let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref())
        .map_err(|_| "cannot initialize Palmistry transport cipher".to_owned())?;
    cipher
        .decrypt_in_place(
            Nonce::from_slice(&nonce),
            palmistry_transport_aad(session_id, launch_nonce).as_slice(),
            &mut *plaintext,
        )
        .map_err(|_| "Palmistry sealed signing secret authentication failed".to_owned())?;
    if plaintext.len() != 32 {
        return Err("Palmistry returned an invalid signing secret length".to_owned());
    }
    let mut signing_secret = Zeroizing::new([0_u8; 32]);
    signing_secret.copy_from_slice(&plaintext);
    Ok(signing_secret)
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

fn recovery_proof(
    current_session_id: Uuid,
    launch_nonce: Uuid,
    summary: &RecoveredSurvivorSummary,
    source_process_uuid: Uuid,
    signing_secret: &[u8; 32],
) -> String {
    use hmac::{Hmac, Mac};

    let mut bytes = Vec::new();
    for value in [
        current_session_id.to_string(),
        launch_nonce.to_string(),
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
        source_process_uuid.to_string(),
    ] {
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_secret)
        .expect("HMAC accepts a 32-byte Palmistry recovery key");
    mac.update(&bytes);
    hex::encode(mac.finalize().into_bytes())
}

/// Open producer seam for native subsystems that cannot own the diagnostics lifecycle. The event
/// shape is a strict mechanical allowlist; when diagnostics startup failed this is a no-op.
pub fn record_open(event: InternalDiagnosticEvent) -> bool {
    let Some(shared) = ACTIVE_DIAGNOSTICS
        .get()
        .and_then(|slot| lock_unpoisoned(slot).upgrade())
    else {
        return false;
    };
    InternalDiagnostics { shared }.record(event);
    true
}

/// The event for the answer to a launch: how it ended and the limits in force, read from the answer of
/// `GET /operator-chat/swarm/budget`. Only numbers and fixed words are taken over, so no model, text or project
/// goes with it. Without that answer the event has no limits.
pub(crate) fn launch_outcome_event(
    error: Option<&str>,
    budget: Option<&serde_json::Value>,
) -> InternalDiagnosticEvent {
    let limit_refused =
        error.is_some_and(|error| error.contains("(limit_of_") || error.contains("_limit_"));
    let (outcome, state) = match error {
        None => (TerminalOutcome::Completed, DiagnosticEventState::Healthy),
        Some(error) if error.contains("(chat_stopped)") => {
            (TerminalOutcome::Stopped, DiagnosticEventState::Stopped)
        }
        Some(error) if limit_refused || error.contains("with status 4") => {
            (TerminalOutcome::Refused, DiagnosticEventState::Degraded)
        }
        Some(error) if error.contains("transport failed") => {
            (TerminalOutcome::Unknown, DiagnosticEventState::Degraded)
        }
        Some(_) => (TerminalOutcome::Failed, DiagnosticEventState::Failed),
    };
    InternalDiagnosticEvent {
        outcome: Some(outcome),
        limits: budget.and_then(limit_facts),
        ..InternalDiagnosticEvent::mechanical(
            DiagnosticMechanism::BackendRoute,
            state,
            limit_refused.then_some(DiagnosticCode::ResourceLimitRefused),
        )
    }
}

fn limit_facts(answer: &serde_json::Value) -> Option<ResourceLimitFacts> {
    let (budget, remaining, usage) = (&answer["budget"], &answer["remaining"], &answer["usage"]);
    Some(ResourceLimitFacts {
        max_concurrent: budget["max_concurrent"].as_u64()?,
        max_concurrent_cold_starts: budget["max_concurrent_cold_starts"].as_u64()?,
        max_concurrent_work_units: budget["max_concurrent_work_units"].as_u64(),
        max_lifetime_spawns: budget["max_lifetime_spawns"].as_u64()?,
        max_total_tokens: budget["max_total_tokens"].as_u64(),
        max_total_cost_micros: budget["max_total_cost_micros"].as_u64(),
        max_committed_memory_bytes: budget["max_committed_memory_bytes"].as_u64(),
        live_sessions: answer["live_sessions"].as_u64()?,
        lifetime_spawns_remaining: remaining["lifetime_spawns_remaining"].as_u64()?,
        committed_memory_bytes_remaining: remaining["committed_memory_bytes_remaining"].as_u64(),
        tokens_used: usage["tokens"].as_u64(),
        cost_micros_used: usage["cost_micros"].as_u64(),
        pending_cleanups: answer["pending_cleanups"].as_u64()?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingIdentity {
    pub version: u32,
    pub process_id: u32,
    pub session_id: Uuid,
    pub launch_nonce: Uuid,
    pub panic_pending: bool,
}

pub fn read_ring_identity(path: &Path) -> io::Result<RingIdentity> {
    let file = File::open(path)?;
    let map = unsafe { Mmap::map(&file)? };
    if map.len() != RING_BYTES || &map[0..8] != RING_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid internal_diagnostics ring header",
        ));
    }
    let version = u32::from_le_bytes(map[OFFSET_VERSION..OFFSET_VERSION + 4].try_into().unwrap());
    if version != INTERNAL_DIAGNOSTICS_RING_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported internal_diagnostics ring version",
        ));
    }
    Ok(RingIdentity {
        version,
        process_id: u32::from_le_bytes(map[OFFSET_PID..OFFSET_PID + 4].try_into().unwrap()),
        session_id: Uuid::from_bytes(
            map[OFFSET_SESSION_ID..OFFSET_SESSION_ID + 16]
                .try_into()
                .unwrap(),
        ),
        launch_nonce: Uuid::from_bytes(
            map[OFFSET_LAUNCH_NONCE..OFFSET_LAUNCH_NONCE + 16]
                .try_into()
                .unwrap(),
        ),
        panic_pending: mapped_atomic_u32(&map, OFFSET_PANIC_PENDING).load(Ordering::Acquire) != 0,
    })
}

pub fn read_ring_snapshot(path: &Path) -> io::Result<InternalDiagnosticsSnapshot> {
    let identity = read_ring_identity(path)?;
    read_ring_snapshot_for(
        path,
        identity.session_id,
        identity.process_id,
        identity.launch_nonce,
    )
}

pub fn read_ring_snapshot_for(
    path: &Path,
    expected_session_id: Uuid,
    expected_process_id: u32,
    expected_launch_nonce: Uuid,
) -> io::Result<InternalDiagnosticsSnapshot> {
    let file = File::open(path)?;
    let map = unsafe { Mmap::map(&file)? };
    if map.len() != RING_BYTES || &map[0..8] != RING_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ring header",
        ));
    }
    let identity = RingIdentity {
        version: u32::from_le_bytes(map[OFFSET_VERSION..OFFSET_VERSION + 4].try_into().unwrap()),
        process_id: u32::from_le_bytes(map[OFFSET_PID..OFFSET_PID + 4].try_into().unwrap()),
        session_id: Uuid::from_bytes(
            map[OFFSET_SESSION_ID..OFFSET_SESSION_ID + 16]
                .try_into()
                .unwrap(),
        ),
        launch_nonce: Uuid::from_bytes(
            map[OFFSET_LAUNCH_NONCE..OFFSET_LAUNCH_NONCE + 16]
                .try_into()
                .unwrap(),
        ),
        panic_pending: mapped_atomic_u32(&map, OFFSET_PANIC_PENDING).load(Ordering::Acquire) != 0,
    };
    if identity.version != INTERNAL_DIAGNOSTICS_RING_VERSION
        || identity.process_id != expected_process_id
        || identity.session_id != expected_session_id
        || identity.launch_nonce != expected_launch_nonce
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ring identity mismatch",
        ));
    }
    for _ in 0..4 {
        let generation_before = mapped_atomic_u64(&map, OFFSET_GENERATION).load(Ordering::Acquire);
        let active_slot =
            mapped_atomic_u32(&map, OFFSET_ACTIVE_SLOT).load(Ordering::Acquire) as usize;
        if active_slot > 1 || generation_before == 0 {
            thread::yield_now();
            continue;
        }
        let slot_offset = RING_HEADER_BYTES + (active_slot * RING_SLOT_BYTES);
        let slot_generation =
            u64::from_le_bytes(map[slot_offset..slot_offset + 8].try_into().unwrap());
        let len =
            u32::from_le_bytes(map[slot_offset + 8..slot_offset + 12].try_into().unwrap()) as usize;
        if slot_generation != generation_before || len > MAX_SLOT_PAYLOAD_BYTES {
            thread::yield_now();
            continue;
        }
        let expected_hash = &map[slot_offset + 12..slot_offset + 44];
        let payload_start = slot_offset + SLOT_HEADER_BYTES;
        let payload = map[payload_start..payload_start + len].to_vec();
        let generation_after = mapped_atomic_u64(&map, OFFSET_GENERATION).load(Ordering::Acquire);
        if generation_before != generation_after
            || sha256_bytes(&payload).as_slice() != expected_hash
        {
            thread::yield_now();
            continue;
        }
        let mut snapshot: InternalDiagnosticsSnapshot = serde_json::from_slice(&payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if snapshot.schema_id != INTERNAL_DIAGNOSTICS_SCHEMA_ID
            || snapshot.ring_version != INTERNAL_DIAGNOSTICS_RING_VERSION
            || snapshot.session_id != expected_session_id
            || snapshot.process_id != expected_process_id
            || snapshot.launch_nonce != expected_launch_nonce
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ring snapshot identity mismatch",
            ));
        }
        snapshot.heartbeat_counter =
            mapped_atomic_u64(&map, OFFSET_HEARTBEAT_COUNTER).load(Ordering::Acquire);
        snapshot.heartbeat_unix_ms =
            mapped_atomic_u64(&map, OFFSET_HEARTBEAT_UNIX_MS).load(Ordering::Acquire);
        snapshot.heartbeat_monotonic_ms =
            mapped_atomic_u64(&map, OFFSET_HEARTBEAT_MONOTONIC_MS).load(Ordering::Acquire);
        return Ok(snapshot);
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "internal_diagnostics ring changed during bounded read",
    ))
}

struct MappedRingWriter {
    map: MmapMut,
    panic_map: Option<MmapMut>,
}

impl MappedRingWriter {
    fn create(path: &Path, pid: u32, session_id: Uuid, launch_nonce: Uuid) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).truncate(true).read(true).write(true);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

            // The backend must authenticate the live ring before it is allowed to launch
            // Palmistry. Permit that independent read while the mapping remains active, but keep
            // write and delete sharing denied so another process cannot replace or mutate the
            // authenticated diagnostics authority.
            options.share_mode(FILE_SHARE_READ);
        }
        let file = options.open(path)?;
        file.set_len(RING_BYTES as u64)?;
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        // Create the lock-free panic view from the already authenticated handle. Opening a second
        // write handle by path after this point would either require widening FILE_SHARE_WRITE to
        // every process or fail on Windows; neither is acceptable for the crash authority.
        let panic_map = unsafe { MmapMut::map_mut(&file)? };
        map.fill(0);
        map[0..8].copy_from_slice(RING_MAGIC);
        map[OFFSET_VERSION..OFFSET_VERSION + 4]
            .copy_from_slice(&INTERNAL_DIAGNOSTICS_RING_VERSION.to_le_bytes());
        map[OFFSET_PID..OFFSET_PID + 4].copy_from_slice(&pid.to_le_bytes());
        map[OFFSET_SESSION_ID..OFFSET_SESSION_ID + 16].copy_from_slice(session_id.as_bytes());
        map[OFFSET_LAUNCH_NONCE..OFFSET_LAUNCH_NONCE + 16].copy_from_slice(launch_nonce.as_bytes());
        map.flush()?;
        Ok(Self {
            map,
            panic_map: Some(panic_map),
        })
    }

    fn take_panic_latch(&mut self) -> io::Result<PanicLatch> {
        let map = self
            .panic_map
            .take()
            .ok_or_else(|| io::Error::other("diagnostics panic mapping was already transferred"))?;
        Ok(PanicLatch {
            map,
            fired: AtomicBool::new(false),
        })
    }

    fn publish(&mut self, snapshot: &InternalDiagnosticsSnapshot) -> io::Result<()> {
        let payload = serde_json::to_vec(snapshot)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if payload.len() > MAX_SLOT_PAYLOAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "internal_diagnostics snapshot exceeded bounded ring slot",
            ));
        }
        let generation = self.generation().load(Ordering::Acquire).saturating_add(1);
        let active_slot = (generation & 1) as usize;
        let offset = RING_HEADER_BYTES + (active_slot * RING_SLOT_BYTES);
        self.map[offset..offset + 8].copy_from_slice(&generation.to_le_bytes());
        self.map[offset + 8..offset + 12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        self.map[offset + 12..offset + 44].copy_from_slice(&sha256_bytes(&payload));
        let payload_start = offset + SLOT_HEADER_BYTES;
        self.map[payload_start..payload_start + payload.len()].copy_from_slice(&payload);
        self.map
            .flush_range(offset, SLOT_HEADER_BYTES + payload.len())?;
        self.active_slot()
            .store(active_slot as u32, Ordering::Release);
        self.generation().store(generation, Ordering::Release);
        self.publish_heartbeat(
            snapshot.heartbeat_counter,
            snapshot.heartbeat_unix_ms,
            snapshot.heartbeat_monotonic_ms,
        );
        self.map.flush_range(0, RING_HEADER_BYTES)?;
        Ok(())
    }

    fn publish_heartbeat(&self, counter: u64, unix_ms: u64, monotonic_ms: u64) {
        self.heartbeat_counter().store(counter, Ordering::Release);
        self.heartbeat_unix_ms().store(unix_ms, Ordering::Release);
        self.heartbeat_monotonic_ms()
            .store(monotonic_ms, Ordering::Release);
    }

    fn active_slot(&self) -> &AtomicU32 {
        mapped_atomic_u32(&self.map, OFFSET_ACTIVE_SLOT)
    }

    fn generation(&self) -> &AtomicU64 {
        mapped_atomic_u64(&self.map, OFFSET_GENERATION)
    }

    fn heartbeat_counter(&self) -> &AtomicU64 {
        mapped_atomic_u64(&self.map, OFFSET_HEARTBEAT_COUNTER)
    }

    fn heartbeat_unix_ms(&self) -> &AtomicU64 {
        mapped_atomic_u64(&self.map, OFFSET_HEARTBEAT_UNIX_MS)
    }

    fn heartbeat_monotonic_ms(&self) -> &AtomicU64 {
        mapped_atomic_u64(&self.map, OFFSET_HEARTBEAT_MONOTONIC_MS)
    }
}

fn snapshot_from_state(
    shared: &SharedDiagnostics,
    state: &RuntimeState,
) -> InternalDiagnosticsSnapshot {
    InternalDiagnosticsSnapshot {
        schema_id: INTERNAL_DIAGNOSTICS_SCHEMA_ID.to_owned(),
        ring_version: INTERNAL_DIAGNOSTICS_RING_VERSION,
        session_id: shared.session_id,
        launch_nonce: shared.launch_nonce,
        process_id: std::process::id(),
        build_id: build_id(),
        heartbeat_counter: state.heartbeat_counter,
        heartbeat_unix_ms: unix_ms(),
        heartbeat_monotonic_ms: duration_ms_u64(shared.started.elapsed()),
        frame_time: frame_stats(&state.frame_samples),
        resources: state.resources.clone(),
        events: state.events.iter().cloned().collect(),
        behavior_observations: state.behavior_observations.iter().cloned().collect(),
    }
}

fn behavior_observation_hmac(
    behavior_id: &str,
    run_id: &str,
    lane_id: &str,
    heartbeat_counter: u64,
    observed_at_unix_ms: u64,
    signing_secret: &[u8],
) -> String {
    use hmac::{Hmac, Mac};

    let mut bytes = Vec::new();
    for value in [
        behavior_id.to_owned(),
        run_id.to_owned(),
        lane_id.to_owned(),
        heartbeat_counter.to_string(),
        observed_at_unix_ms.to_string(),
    ] {
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_secret)
        .expect("HMAC accepts the authenticated diagnostics key");
    mac.update(&bytes);
    hex::encode(mac.finalize().into_bytes())
}

#[derive(Default)]
struct PlatformResourceSampler {
    #[cfg(target_os = "windows")]
    previous_cpu_100ns: Option<u64>,
    #[cfg(target_os = "windows")]
    previous_wall: Option<Instant>,
}

impl PlatformResourceSampler {
    fn sample(&mut self) -> ResourceCounters {
        #[cfg(target_os = "windows")]
        {
            return self.sample_windows();
        }
        #[cfg(not(target_os = "windows"))]
        {
            ResourceCounters::default()
        }
    }

    #[cfg(target_os = "windows")]
    fn sample_windows(&mut self) -> ResourceCounters {
        use windows_sys::Win32::{
            Foundation::FILETIME,
            System::{
                ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
                Threading::{GetCurrentProcess, GetProcessTimes},
            },
        };

        let process = unsafe { GetCurrentProcess() };
        let mut memory = PROCESS_MEMORY_COUNTERS::default();
        memory.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let memory_ok = unsafe {
            GetProcessMemoryInfo(
                process,
                &mut memory,
                std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            )
        } != 0;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let times_ok =
            unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) }
                != 0;
        let now = Instant::now();
        let cpu_total = filetime_u64(kernel).saturating_add(filetime_u64(user));
        let cpu_percent = if times_ok {
            match (
                self.previous_cpu_100ns.replace(cpu_total),
                self.previous_wall.replace(now),
            ) {
                (Some(previous_cpu), Some(previous_wall)) => {
                    let cpu_delta_seconds =
                        cpu_total.saturating_sub(previous_cpu) as f64 / 10_000_000.0;
                    let wall_seconds = now.saturating_duration_since(previous_wall).as_secs_f64();
                    (wall_seconds > 0.0)
                        .then_some(((cpu_delta_seconds / wall_seconds) * 100.0) as f32)
                }
                _ => None,
            }
        } else {
            None
        };
        ResourceCounters {
            sampled_at_unix_ms: unix_ms(),
            cpu_percent,
            rss_bytes: memory_ok.then_some(memory.WorkingSetSize as u64),
            // Windows does not expose a reliable process GPU percentage through
            // the process APIs used here. Keep the field typed and honest rather
            // than fabricating a zero; a later DXCore provider can mark Sampled.
            gpu_percent: None,
            gpu_status: ResourceMetricStatus::Unavailable,
        }
    }
}

#[cfg(target_os = "windows")]
fn filetime_u64(value: windows_sys::Win32::Foundation::FILETIME) -> u64 {
    ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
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

/// The folder with the signed reports of the watchers of this app. The backend builds the same path.
pub(crate) fn own_survivor_dir() -> PathBuf {
    diagnostics_root().join("survivors")
}

/// Creates [`own_survivor_dir`] for this user alone, before a watcher writes into it.
pub(crate) fn prepare_own_survivor_dir() -> io::Result<PathBuf> {
    let survivor_dir = own_survivor_dir();
    fs::create_dir_all(&survivor_dir)?;
    restrict_diagnostics_path(&diagnostics_root())?;
    restrict_diagnostics_path(&survivor_dir)?;
    Ok(survivor_dir)
}

fn mapped_atomic_u32(bytes: &[u8], offset: usize) -> &AtomicU32 {
    assert_eq!(
        (bytes.as_ptr() as usize + offset) % std::mem::align_of::<AtomicU32>(),
        0
    );
    unsafe { &*(bytes.as_ptr().add(offset) as *const AtomicU32) }
}

fn mapped_atomic_u64(bytes: &[u8], offset: usize) -> &AtomicU64 {
    assert_eq!(
        (bytes.as_ptr() as usize + offset) % std::mem::align_of::<AtomicU64>(),
        0
    );
    unsafe { &*(bytes.as_ptr().add(offset) as *const AtomicU64) }
}

fn build_id() -> String {
    format!(
        "{}-{}",
        env!("CARGO_PKG_VERSION"),
        option_env!("HANDSHAKE_BUILD_DATE").unwrap_or("dev")
    )
}

fn duration_ms_u64(value: Duration) -> u64 {
    value.as_millis().min(u128::from(u64::MAX)) as u64
}

fn duration_micros_u64(value: Duration) -> u64 {
    value.as_micros().min(u128::from(u64::MAX)) as u64
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex_sha256(bytes: &[u8]) -> String {
    sha256_bytes(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn panic_payload_class(payload: &(dyn std::any::Any + Send)) -> PanicPayloadClass {
    if payload.is::<String>() {
        PanicPayloadClass::String
    } else if payload.is::<&'static str>() {
        PanicPayloadClass::StaticStr
    } else {
        PanicPayloadClass::Opaque
    }
}

fn redacted_backtrace() -> String {
    Backtrace::force_capture()
        .to_string()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(INTERNAL_DIAGNOSTICS_BACKTRACE_LINE_CAP)
        .enumerate()
        .map(|(index, line)| format!("{index}:{}", hex_sha256(line.trim().as_bytes())))
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_atomic_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}-{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("diagnostic"),
        Uuid::now_v7()
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path)?;
    restrict_diagnostics_path(path)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn scan_survivors(paths: &InternalDiagnosticsPaths) -> io::Result<Vec<RecoveredSurvivorSummary>> {
    const MAX_SURVIVOR_FILES: usize = 256;
    const MAX_SURVIVOR_BYTES: u64 = 2 * 1024 * 1024;
    const MAX_SURVIVOR_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    let mut records = Vec::new();
    let (paths_to_scan, next_cursor) = select_survivor_scan_page(paths, MAX_SURVIVOR_FILES)?;
    for path in paths_to_scan {
        // A file that cannot be read now may be readable in a later pass.
        let Ok(file_type) = fs::symlink_metadata(&path) else {
            continue;
        };
        if file_type.file_type().is_symlink() || !file_type.is_file() {
            quarantine_survivor(paths, &path);
            continue;
        }
        let now = SystemTime::now();
        let modified = file_type.modified().ok();
        let timestamp_ok =
            modified.is_some_and(|value| survivor_file_time_is_fresh(now, value, MAX_SURVIVOR_AGE));
        if file_type.len() > MAX_SURVIVOR_BYTES || !timestamp_ok {
            quarantine_survivor(paths, &path);
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            quarantine_survivor(paths, &path);
            continue;
        };
        if value.get("schema_id").and_then(|v| v.as_str()) != Some("hsk.palmistry.survivor@1")
            || !value
                .get("source_proof")
                .and_then(|value| value.as_str())
                .is_some_and(|proof| {
                    proof.len() == 128 && proof.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        {
            quarantine_survivor(paths, &path);
            continue;
        }
        let Some(record_id) = value
            .get("record_id")
            .and_then(|v| v.as_str())
            .and_then(|v| Uuid::parse_str(v).ok())
        else {
            quarantine_survivor(paths, &path);
            continue;
        };
        let Some(source_session_id) = value
            .get("session_id")
            .or_else(|| value.pointer("/last_snapshot/session_id"))
            .and_then(|v| v.as_str())
            .and_then(|v| Uuid::parse_str(v).ok())
        else {
            quarantine_survivor(paths, &path);
            continue;
        };
        let observed_at_unix_ms = value
            .get("observed_at_unix_ms")
            .and_then(|value| value.as_u64());
        if value.get("kind").and_then(|value| value.as_str()).is_none()
            || !observed_at_unix_ms
                .is_some_and(|value| survivor_observed_at_is_fresh(unix_ms(), value))
            || value
                .get("parent_pid")
                .and_then(|value| value.as_u64())
                .is_none()
            || value
                .get("minidump_status")
                .and_then(|value| value.as_str())
                .is_none()
        {
            quarantine_survivor(paths, &path);
            continue;
        }
        records.push(RecoveredSurvivorSummary {
            record_id,
            source_session_id,
            kind: value
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_owned(),
            observed_at_unix_ms: observed_at_unix_ms.unwrap_or(0),
            parent_pid: value
                .get("parent_pid")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            parent_exit_code: value
                .get("parent_exit_code")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
            heartbeat_stale_ms: value.get("heartbeat_stale_ms").and_then(|v| v.as_u64()),
            os_hung_window_confirmed: value
                .get("os_hung_window_confirmed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            minidump_status: value
                .get("minidump_status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_owned(),
            imported: paths
                .recovered_dir
                .join(format!("{record_id}.ack"))
                .is_file(),
        });
    }
    write_atomic_durable(
        &paths.recovered_dir.join("survivor-scan.cursor.json"),
        &serde_json::to_vec(&next_cursor)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
    )?;
    records.sort_by_key(|record| (record.observed_at_unix_ms, record.record_id));
    Ok(records)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SurvivorScanCursor {
    byte_offset: u64,
    retry_after_unix_ms: u64,
}

fn select_survivor_scan_page(
    paths: &InternalDiagnosticsPaths,
    limit: usize,
) -> io::Result<(Vec<PathBuf>, SurvivorScanCursor)> {
    const WORK_BUDGET: Duration = Duration::from_millis(25);
    let cursor_path = paths.recovered_dir.join("survivor-scan.cursor.json");
    let mut cursor: SurvivorScanCursor = fs::read(&cursor_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if unix_ms() < cursor.retry_after_unix_ms {
        return Ok((Vec::new(), cursor));
    }
    let index_path = paths.survivor_dir.join("survivor-index.jsonl");
    let file = match File::open(index_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            cursor.retry_after_unix_ms = unix_ms().saturating_add(1_000);
            return Ok((Vec::new(), cursor));
        }
        Err(error) => return Err(error),
    };
    let length = file.metadata()?.len();
    if cursor.byte_offset >= length {
        cursor.byte_offset = 0;
    }
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(cursor.byte_offset))?;
    let started = Instant::now();
    let mut selected = Vec::new();
    let mut line = String::new();
    while selected.len() < limit && started.elapsed() < WORK_BUDGET {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            cursor.byte_offset = 0;
            break;
        }
        cursor.byte_offset = reader.stream_position()?;
        let name = line.trim();
        if name.starts_with("survivor-")
            && name.ends_with(".json")
            && name.len() <= 128
            && !name.bytes().any(|byte| matches!(byte, b'/' | b'\\'))
        {
            selected.push(paths.survivor_dir.join(name));
        }
    }
    cursor.retry_after_unix_ms = if selected.is_empty() {
        unix_ms().saturating_add(1_000)
    } else {
        0
    };
    Ok((selected, cursor))
}

fn survivor_file_time_is_fresh(now: SystemTime, modified: SystemTime, max_age: Duration) -> bool {
    match now.duration_since(modified) {
        Ok(age) => age <= max_age,
        Err(_) => false,
    }
}

fn survivor_observed_at_is_fresh(now: u64, observed_at: u64) -> bool {
    const MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
    const FUTURE_SKEW_MS: u64 = 2 * 60 * 1_000;
    observed_at <= now.saturating_add(FUTURE_SKEW_MS)
        && now.saturating_sub(observed_at) <= MAX_AGE_MS
}

fn quarantine_survivor(paths: &InternalDiagnosticsPaths, path: &Path) {
    let rejected = paths.survivor_dir.join("rejected");
    if fs::create_dir_all(&rejected).is_err() {
        return;
    }
    let Some(file_name) = path.file_name().and_then(|value| value.to_str()) else {
        return;
    };
    let target = rejected.join(format!("{file_name}.rejected-{}", Uuid::now_v7()));
    let _ = fs::rename(path, target);
}

fn quarantine_survivor_record(
    paths: &InternalDiagnosticsPaths,
    summary: &RecoveredSurvivorSummary,
) {
    quarantine_survivor(paths, &survivor_report_path(paths, summary));
}

fn survivor_report_path(paths: &InternalDiagnosticsPaths, summary: &RecoveredSurvivorSummary) -> PathBuf {
    paths
        .survivor_dir
        .join(format!("survivor-{}-{}.json", summary.observed_at_unix_ms, summary.record_id))
}

#[cfg(not(target_os = "windows"))]
fn restrict_diagnostics_path(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = fs::metadata(path)?;
        let mode = if metadata.is_dir() { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn restrict_diagnostics_path(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SetFileSecurityW, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR,
        },
    };
    let sddl: Vec<u16> = std::ffi::OsStr::new("D:P(A;;FA;;;OW)(A;;FA;;;SY)")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let applied = unsafe {
        SetFileSecurityW(
            name.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        )
    };
    unsafe { LocalFree(descriptor.cast()) };
    if applied == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Clone, Default)]
pub struct InternalDiagnosticsPaneFactory {
    diagnostics: Option<InternalDiagnostics>,
}

impl InternalDiagnosticsPaneFactory {
    pub fn new(diagnostics: Option<InternalDiagnostics>) -> Self {
        Self { diagnostics }
    }
}

impl PaneFactory for InternalDiagnosticsPaneFactory {
    fn pane_type(&self) -> PaneType {
        PaneType::Problems
    }

    fn render(&self, ui: &mut egui::Ui, _ctx: &PaneRenderContext) {
        let heading = ui.heading("Diagnostics");
        set_diagnostic_author_id(ui, heading.id, "problems.diagnostics.surface");
        let Some(diagnostics) = &self.diagnostics else {
            let unavailable = ui.colored_label(
                ui.visuals().warn_fg_color,
                "internal_diagnostics unavailable",
            );
            set_diagnostic_author_id(ui, unavailable.id, "problems.diagnostics.unavailable");
            return;
        };
        let snapshot = diagnostics.snapshot();
        egui::Grid::new("internal-diagnostics-summary")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label("Session");
                diagnostic_monospace(
                    ui,
                    "problems.diagnostics.session",
                    snapshot.session_id.to_string(),
                );
                ui.end_row();
                ui.label("Heartbeat");
                diagnostic_monospace(
                    ui,
                    "problems.diagnostics.heartbeat",
                    snapshot.heartbeat_counter.to_string(),
                );
                ui.end_row();
                ui.label("Frame p95");
                diagnostic_monospace(
                    ui,
                    "problems.diagnostics.frame-p95",
                    format!("{} us", snapshot.frame_time.p95_micros),
                );
                ui.end_row();
                ui.label("CPU");
                diagnostic_monospace(
                    ui,
                    "problems.diagnostics.cpu",
                    snapshot
                        .resources
                        .cpu_percent
                        .map(|v| format!("{v:.1}%"))
                        .unwrap_or_else(|| "unavailable".to_owned()),
                );
                ui.end_row();
                ui.label("RSS");
                diagnostic_monospace(
                    ui,
                    "problems.diagnostics.rss",
                    snapshot
                        .resources
                        .rss_bytes
                        .map(|v| format!("{} MiB", v / 1_048_576))
                        .unwrap_or_else(|| "unavailable".to_owned()),
                );
                ui.end_row();
                ui.label("GPU");
                diagnostic_monospace(
                    ui,
                    "problems.diagnostics.gpu",
                    snapshot
                        .resources
                        .gpu_percent
                        .map(|value| format!("{value:.1}%"))
                        .unwrap_or_else(|| format!("{:?}", snapshot.resources.gpu_status)),
                );
                ui.end_row();
            });
        ui.separator();
        let recovered_heading = ui.strong("Recovered Palmistry records");
        set_diagnostic_author_id(ui, recovered_heading.id, "problems.diagnostics.palmistry");
        let recovered = diagnostics.recovered_survivors();
        if recovered.is_empty() {
            let empty = ui.label("No recovered crash or freeze records.");
            set_diagnostic_author_id(ui, empty.id, "problems.diagnostics.palmistry.empty");
        } else {
            egui::ScrollArea::vertical()
                .max_height(180.0)
                .show(ui, |ui| {
                    for record in recovered.iter().rev() {
                        ui.horizontal(|ui| {
                            let base = format!(
                                "problems.diagnostics.palmistry.record.{}",
                                record.record_id
                            );
                            diagnostic_monospace(ui, &format!("{base}.kind"), record.kind.as_str());
                            diagnostic_label(
                                ui,
                                &format!("{base}.minidump"),
                                format!("minidump: {}", record.minidump_status),
                            );
                            diagnostic_label(
                                ui,
                                &format!("{base}.os-probe"),
                                if record.os_hung_window_confirmed {
                                    "OS hung-window probe: confirmed"
                                } else {
                                    "OS hung-window probe: not confirmed"
                                },
                            );
                            diagnostic_label(
                                ui,
                                &format!("{base}.flight-recorder"),
                                if record.imported {
                                    "Flight Recorder: imported"
                                } else {
                                    "Flight Recorder: pending"
                                },
                            );
                        });
                    }
                });
        }
        ui.separator();
        let events_heading = ui.strong("Recent mechanical events");
        set_diagnostic_author_id(ui, events_heading.id, "problems.diagnostics.events");
        for event in snapshot.events.iter().rev().take(20) {
            diagnostic_monospace(
                ui,
                &format!("problems.diagnostics.event.{}", event.event_id),
                format!(
                    "{:?} · {:?}{}",
                    event.mechanism,
                    event.state,
                    event
                        .code
                        .map(|code| format!(" · {code:?}"))
                        .unwrap_or_default()
                ),
            );
        }
    }
}

fn set_diagnostic_author_id(ui: &egui::Ui, widget_id: egui::Id, author_id: &str) {
    ui.ctx().accesskit_node_builder(widget_id, |node| {
        node.set_author_id(author_id.to_owned());
    });
}

fn diagnostic_label(ui: &mut egui::Ui, author_id: &str, text: impl Into<egui::WidgetText>) {
    let response = ui.label(text);
    set_diagnostic_author_id(ui, response.id, author_id);
}

fn diagnostic_monospace(ui: &mut egui::Ui, author_id: &str, text: impl Into<String>) {
    let response = ui.monospace(text.into());
    set_diagnostic_author_id(ui, response.id, author_id);
}

#[cfg(test)]
mod tests {
    #[test]
    fn launch_outcome_takes_only_numbers_and_fixed_words() {
        let answer = serde_json::json!({
            "budget": {
                "max_concurrent": 2, "max_concurrent_cold_starts": 1, "max_lifetime_spawns": 9,
                "max_total_tokens": 100, "note": "private words",
            },
            "remaining": {"lifetime_spawns_remaining": 7},
            "usage": {"tokens": 40, "cost_micros": null},
            "live_sessions": 1,
            "pending_cleanups": 0,
            "model": "private words",
        });
        let event = super::launch_outcome_event(
            Some("operator-chat request failed with status 429 Too Many Requests (limit_of_tokens)"),
            Some(&answer),
        );
        assert_eq!(event.outcome, Some(super::TerminalOutcome::Refused));
        assert_eq!(event.code, Some(super::DiagnosticCode::ResourceLimitRefused));
        let limits = event.limits.expect("limits");
        assert_eq!((limits.tokens_used, limits.cost_micros_used), (Some(40), None));
        let text = serde_json::to_string(&event).unwrap();
        let wire: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(wire["code"], "resource_limit_refused");
        assert!(!text.contains("private") && !text.contains("429"), "{text}");
        let unanswered = super::launch_outcome_event(Some("operator-chat request transport failed"), None);
        assert_eq!(unanswered.outcome, Some(super::TerminalOutcome::Unknown));
        assert!(unanswered.limits.is_none() && unanswered.code.is_none());
    }

    use super::*;

    #[test]
    fn palmistry_supervisor_is_lifetime_scoped_and_never_retains_plaintext_http_body() {
        let source = include_str!("internal_diagnostics.rs").replace("\r\n", "\n");
        let (production, tests) = source
            .split_once("\n#[cfg(test)]\nmod tests {\n")
            .expect("the diagnostics test module must have its own source boundary");
        let (_, after_tests) = tests
            .split_once("\n}")
            .expect("the diagnostics test module must have a closing brace");
        assert!(
            after_tests.trim().is_empty(),
            "the diagnostics test module must be terminal"
        );

        let method = |signature: &str| {
            production
                .split_once(signature)
                .and_then(|(_, tail)| tail.split_once("\n    }\n"))
                .map(|(body, _)| body)
                .expect("the diagnostics method must have its own source boundary")
        };
        let supervisor = method("\n    pub async fn maintain_palmistry(");
        assert!(supervisor.contains(
            "loop {\n            if self.shared.stop_sampler.load(Ordering::Acquire) {\n                return;\n            }"
        ));
        assert!(supervisor.contains("self.launch_palmistry(backend_base_url).await"));
        assert!(supervisor.contains("tokio::time::sleep(delay).await"));

        let launch = method("\n    pub async fn launch_palmistry(");
        assert!(launch.contains("let mut body = Zeroizing::new("));
        assert!(launch.contains("response.chunk().await"));
        assert!(launch.contains("body.len().saturating_add(chunk.len()) > MAX_LAUNCH_RESPONSE_BYTES"));
        assert!(launch.contains(
            "open_transport_signing_secret(\n            &receipt.argus_signing_secret_envelope,"
        ));
        assert!(!production.contains("launch_palmistry_with_retry"));
        assert!(!production.contains("let body = response.bytes().await"));
    }

    /// A backend that gives one answer per request, in this order, and hands the requests back. An answer to a
    /// request with an operation id repeats that id.
    fn watcher_backend(
        answers: Vec<(u16, serde_json::Value)>,
    ) -> (String, thread::JoinHandle<Vec<(String, serde_json::Value)>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, mut answer) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut first, mut length) = (String::new(), 0_usize);
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0_u8; length];
                reader.read_exact(&mut body).unwrap();
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                if answer.get("process_uuid").is_some() {
                    answer["adoption_operation_id"] = request["adoption_operation_id"].clone();
                }
                let answer = answer.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
                requests.push((first.split(" HTTP/").next().unwrap().to_owned(), request));
            }
            requests
        });
        (base, served)
    }

    const WATCHER_ID: Uuid = Uuid::from_u128(3);

    /// Not the process-wide owner, so that these tests can run beside each other.
    fn watcher_provenance() -> AdoptedDiagnosticProvenance {
        AdoptedDiagnosticProvenance {
            state: Arc::new(AdoptedProvenanceState {
                session_id: Uuid::from_u128(1),
                launch_nonce: Uuid::from_u128(2),
                transport_secret: Zeroizing::new([3; 32]),
                signing_secret: Mutex::new(None),
                active: AtomicBool::new(false),
                line: Mutex::new(WatcherLine::TryingAgain),
                receipt_refused: AtomicBool::new(false),
                crash_notices: Mutex::new(Vec::new()),
                settled_reports: Mutex::new(HashSet::new()),
            }),
        }
    }

    fn watcher_paths(root: &Path) -> InternalDiagnosticsPaths {
        InternalDiagnosticsPaths {
            root: root.into(), ring: root.join("ring"), crash_dir: root.join("crashes"),
            survivor_dir: root.join("survivors"), panic_signal: root.join("panic"), panic_ack: root.join("ack"),
            shutdown_signal: root.join("shutdown"), ready_signal: root.join("ready"),
            recovered_dir: root.join("recovered"),
        }
    }

    fn watcher_connection(
        base: &str, provenance: &AdoptedDiagnosticProvenance,
        account: &Arc<crate::local_account::AuthenticatedContext>,
    ) -> OwnedPalmistryAdoption {
        let ready = crate::diagnostics::palmistry_launch::SignedWatcherReady {
            identity: crate::diagnostics::palmistry_launch::SignedWatcherIdentity {
                protocol_version: 1,
                session_id: provenance.session_id(),
                process_instance_id: WATCHER_ID,
                parent_pid: std::process::id(),
                watcher_pid: 43,
                ring_version: 2,
                record_size: 120,
                launch_nonce: provenance.launch_nonce(),
                runtime_instance_schema_id: "fixture".into(),
                runtime_instance_id: provenance.session_id(),
                runtime_host_scope_id: "fixture-host".into(),
                runtime_lease_protocol: "fixture".into(),
                runtime_lease_address: std::net::Ipv4Addr::LOCALHOST.into(),
                runtime_lease_port: 43210,
                parent_os_creation_time_100ns: 1,
            },
            challenge: [5; 32],
            transport_public_key: provenance.transport_public_key(),
            public_verifier: [6; 32],
            signature: [7; 64],
        };
        let request = serde_json::json!({
            "session_id": provenance.session_id(),
            "launch_nonce": Uuid::from_bytes(provenance.launch_nonce()),
            "parent_pid": std::process::id(),
            "transport_public_key": hex::encode(provenance.transport_public_key()),
            "adopt_existing": {"process_uuid": WATCHER_ID, "watcher_pid": 43, "os_creation_time_100ns": 9},
        });
        OwnedPalmistryAdoption::new(
            Uuid::from_u128(4), ready, provenance.clone(), account.clone(), base, request,
            watcher_paths(Path::new("unused")),
        )
        .unwrap()
    }

    /// The answer of an adoption that stands, with the receipt secret sealed for this app.
    fn connected_answer(provenance: &AdoptedDiagnosticProvenance, status: &str) -> serde_json::Value {
        let (session_id, launch_nonce) = (provenance.state.session_id, provenance.state.launch_nonce);
        let server_secret = [4_u8; 32];
        let shared = Zeroizing::new(
            MontgomeryPoint(provenance.transport_public_key()).mul_clamped(server_secret).to_bytes(),
        );
        let key = palmistry_transport_key(&shared, session_id, launch_nonce);
        let mut sealed = vec![7_u8; 32];
        ChaCha20Poly1305::new_from_slice(key.as_ref())
            .unwrap()
            .encrypt_in_place(
                Nonce::from_slice(&[5; 12]),
                palmistry_transport_aad(session_id, launch_nonce).as_slice(),
                &mut sealed,
            )
            .unwrap();
        serde_json::json!({
            "process_uuid": WATCHER_ID, "adoption_status": status, "canonical_receipt": null,
            "receipt": {
                "session_id": session_id, "process_uuid": WATCHER_ID, "os_pid": 43,
                "sandbox_adapter_id": "palmistry_watcher", "ledger_start_durable": true,
                "os_creation_time_100ns": 9,
                "argus_signing_secret_envelope": {
                    "server_public_key": hex::encode(MontgomeryPoint::mul_base_clamped(server_secret).as_bytes()),
                    "nonce": hex::encode([5_u8; 12]),
                    "ciphertext": hex::encode(&sealed),
                },
            },
        })
    }

    /// Lets the connection work until nothing is on its way.
    fn work_off(connection: &mut OwnedPalmistryAdoption, runtime: &tokio::runtime::Runtime, now: Instant) {
        connection.advance(runtime.handle(), now);
        while connection.pending.is_some() {
            thread::sleep(Duration::from_millis(2));
            connection.advance(runtime.handle(), now);
        }
    }

    fn refusal(code: &str) -> serde_json::Value {
        serde_json::json!({"error": code, "detail": "fixture"})
    }

    #[test]
    fn a_watcher_is_registered_adopted_checked_once_and_reattached() {
        let provenance = watcher_provenance();
        let open = serde_json::json!({
            "process_uuid": WATCHER_ID, "adoption_status": "UNCERTAIN", "receipt": null, "canonical_receipt": null,
        });
        let (base, served) = watcher_backend(vec![
            (409, refusal("HSK-409-WATCHER-REGISTRATION-ENDED")),
            (200, serde_json::json!({"process_uuid": WATCHER_ID, "registration_status": "REGISTERED"})),
            (409, refusal("HSK-409-WATCHER-ADOPTION-NOT-SENT")),
            (202, open),
            (200, connected_answer(&provenance, "APPLIED")),
            (409, refusal("HSK-409-WATCHER-ADOPTED-BY-THIS-BACKEND")),
            (503, refusal("PALMISTRY_LAUNCH_UNAVAILABLE")),
            (200, connected_answer(&provenance, "REATTACHED")),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let account = crate::local_account::mock_account_context(&base);
        let mut connection = watcher_connection(&base, &provenance, &account);
        let mut now = Instant::now();
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::TryingAgain, "the registration stored nothing");
        now += WATCHER_CHECK_INTERVAL;
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::TryingAgain, "nothing was sent to the watcher");
        now += WATCHER_CHECK_INTERVAL;
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::TryingAgain, "an open adoption is no connection");
        now += WATCHER_CHECK_INTERVAL;
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::Connected);
        assert!(provenance.argus_signing_secret_provider()().is_some(), "receipts can be signed");

        // The minute has passed and a receipt was refused: one check, not two.
        now += WATCHER_CHECK_INTERVAL;
        provenance.state.receipt_refused.store(true, Ordering::Release);
        work_off(&mut connection, &runtime, now);
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::Connected, "the connection stands");

        // A refused receipt does not wait for the minute.
        provenance.state.receipt_refused.store(true, Ordering::Release);
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::TryingAgain);
        now += WATCHER_FIRST_RETRY;
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::Connected);

        let requests = served.join().unwrap();
        let operation = |number: usize| requests[number].1["adoption_operation_id"].clone();
        assert_ne!(operation(0), operation(1), "the id of a registration that has ended is used up");
        assert_ne!(operation(2), operation(3), "the backend knows nothing of the first adoption and never will");
        assert_eq!(operation(3), operation(4), "an open adoption is read, not begun again");
        let steps: Vec<_> = requests.into_iter().map(|(first, request)| {
            assert_eq!(first, "POST /internal-diagnostics/palmistry/start");
            (request["mode"].as_str().unwrap().to_owned(), request["adoption_intent"].as_str().unwrap().to_owned())
        }).collect();
        let expected = [
            ("REGISTER_WATCHER", "BEGIN"), ("REGISTER_WATCHER", "BEGIN"), ("ADOPT_EXISTING", "BEGIN"),
            ("ADOPT_EXISTING", "BEGIN"), ("ADOPT_EXISTING", "READ"), ("ADOPT_EXISTING", "REATTACH"),
            ("ADOPT_EXISTING", "REATTACH"), ("ADOPT_EXISTING", "REATTACH"),
        ].map(|(mode, intent)| (mode.to_owned(), intent.to_owned()));
        assert_eq!(steps, expected);
    }

    #[test]
    fn a_refused_adoption_is_read_before_it_begins_again() {
        let provenance = watcher_provenance();
        let nothing_stored = serde_json::json!({
            "process_uuid": WATCHER_ID, "adoption_status": "UNCERTAIN", "receipt": null, "canonical_receipt": null,
        });
        let (base, served) = watcher_backend(vec![
            (403, refusal("HSK-403-PROTECTED-RESOURCE")),
            (202, nothing_stored),
            (200, connected_answer(&provenance, "APPLIED")),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let account = crate::local_account::mock_account_context(&base);
        let mut connection = watcher_connection(&base, &provenance, &account);
        connection.step = WatcherStep::Adopt;
        let now = Instant::now();
        work_off(&mut connection, &runtime, now);
        work_off(&mut connection, &runtime, now + WATCHER_CHECK_INTERVAL);
        assert_eq!(provenance.state.line(), WatcherLine::Connected, "no wait between the read and the new begin");
        let intents: Vec<_> = served.join().unwrap().into_iter()
            .map(|(_, request)| request["adoption_intent"].as_str().unwrap().to_owned()).collect();
        assert_eq!(intents, ["BEGIN", "READ", "BEGIN"]);
    }

    #[test]
    fn a_missing_work_profile_is_said_and_not_asked_again() {
        let provenance = watcher_provenance();
        let (base, served) = watcher_backend(vec![(409, refusal("HSK-409-WATCHER-WORK-PROFILE-NONE"))]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let account = crate::local_account::mock_account_context(&base);
        let mut connection = watcher_connection(&base, &provenance, &account);
        let now = Instant::now();
        work_off(&mut connection, &runtime, now);
        assert_eq!(provenance.state.line(), WatcherLine::NoWorkProfile);
        connection.advance(runtime.handle(), now + Duration::from_secs(24 * 60 * 60));
        assert!(connection.pending.is_none(), "no further request");
        assert!(connection.refused_for_its_workspace(), "another Workspace may have a work profile");
        assert_eq!(served.join().unwrap().len(), 1);
    }

    #[test]
    fn a_refused_watcher_does_not_end_the_login_but_a_401_does() {
        let provenance = watcher_provenance();
        let denied = || (403, refusal("HSK-403-PROTECTED-RESOURCE"));
        let no_login = || (401, refusal("HSK-401-FR-SESSION"));
        let (base, served) = watcher_backend(vec![denied(), denied(), denied(), no_login(), no_login()]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let account = crate::local_account::mock_account_context(&base);
        let mut login = crate::local_account::AccountUi::default();
        login.context = Some(account.clone());
        let ctx = egui::Context::default();
        let mut frame = || {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                login.show(ctx, &base, "b".repeat(64), Some(runtime.handle()), true)
            });
        };
        let mut connection = watcher_connection(&base, &provenance, &account);
        let mut now = Instant::now();
        for step in [WatcherStep::Register, WatcherStep::Adopt, WatcherStep::Reattach] {
            connection.step = step;
            work_off(&mut connection, &runtime, now);
            assert_eq!(provenance.state.line(), WatcherLine::MissingRight, "{step:?}");
            frame();
            now += WATCHER_CHECK_INTERVAL;
        }
        assert!(account.is_active());
        work_off(&mut connection, &runtime, now);
        frame();
        let requests = served.join().unwrap();
        let first: Vec<_> = requests.iter().map(|(first, _)| first.as_str()).collect();
        let start = "POST /internal-diagnostics/palmistry/start";
        assert_eq!(first, [start, start, start, start, "GET /authority/session"], "only the 401 checks the login");
    }

    #[test]
    fn only_an_import_marks_a_report_and_only_a_broken_one_is_moved() {
        use palmistry_control_protocol::{SurvivorMinidumpStatus, SurvivorReport, SurvivorReportKind};
        let folder = tempfile::tempdir().unwrap();
        let paths = watcher_paths(folder.path());
        fs::create_dir_all(&paths.survivor_dir).unwrap();
        fs::create_dir_all(&paths.recovered_dir).unwrap();
        let start = unix_ms() - 60_000;
        let source_process = Uuid::from_u128(0xAB);
        let id = |number: u64| Uuid::from_u128(u128::from(number));
        let file_of = |number: u64| paths.survivor_dir.join(format!("survivor-{}-{}.json", start + number, id(number)));
        let ack_of = |number: u64| paths.recovered_dir.join(format!("{}.ack", id(number)));
        let mut index = String::new();
        for number in 1..=5_u64 {
            let report = SurvivorReport {
                heartbeat_stale_ms: None,
                host_scope_id: "fixture-host".into(),
                kind: SurvivorReportKind::UnexpectedExit,
                launch_nonce: Uuid::from_u128(70),
                minidump_status: SurvivorMinidumpStatus::Written,
                observed_at_unix_ms: start + number,
                os_hung_window_confirmed: false,
                parent_creation_time_100ns: 8,
                parent_exit_code: Some(0xC000_0005),
                parent_pid: 42,
                process_uuid: source_process,
                record_id: id(number),
                schema_id: palmistry_control_protocol::SURVIVOR_REPORT_SCHEMA_ID.into(),
                session_id: Uuid::from_u128(71),
                source_proof: "ab".repeat(64),
                watcher_creation_time_100ns: 9,
                watcher_pid: 43,
            };
            fs::write(file_of(number), serde_json::to_vec(&report).unwrap()).unwrap();
            index.push_str(&format!("{}\n", report.file_name()));
        }
        fs::write(paths.survivor_dir.join(palmistry_control_protocol::SURVIVOR_INDEX_FILE_NAME), index).unwrap();

        let refused = |code: &str, reason: &str| serde_json::json!({"error": code, "reason": reason, "detail": "x"});
        let stored = serde_json::json!({
            "imported": true, "idempotent": false, "retired": true, "cleanup_pending": false,
            "summary": {
                "record_id": id(1), "source_session_id": Uuid::from_u128(71), "kind": "unexpected_exit",
                "observed_at_unix_ms": start + 1, "parent_pid": 42, "parent_exit_code": 0xC000_0005_u32,
                "heartbeat_stale_ms": null, "os_hung_window_confirmed": false, "minidump_status": "written",
                "imported": true,
            },
        });
        let (base, served) = watcher_backend(vec![
            (200, stored),
            (403, refused("HSK-403-WATCHER-RECOVERY", "not_available")),
            (409, refused("HSK-409-WATCHER-RECOVERY-CONFLICT", "report_conflict")),
            (400, refused("PALMISTRY_LAUNCH_INVALID", "report_invalid")),
            (500, refusal("internal_error")),
            (409, refused("HSK-409-WATCHER-RECOVERY-PENDING", "application_not_ended")),
            (401, refusal("HSK-401-FR-SESSION")),
            (401, refusal("HSK-401-FR-SESSION")),
        ]);
        let provenance = watcher_provenance();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let account = crate::local_account::mock_account_context(&base);
        let mut login = crate::local_account::AccountUi::default();
        login.context = Some(account.clone());
        let ctx = egui::Context::default();
        let mut frame = || {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                login.show(ctx, &base, "b".repeat(64), Some(runtime.handle()), true)
            });
        };
        let mut connection = watcher_connection(&base, &provenance, &account);
        connection.reports = ReportImport::new(paths.clone(), &base);
        let mut pass = |now: Instant| {
            connection.import_reports(runtime.handle(), now);
            while connection.reports.pending.is_some() {
                thread::sleep(Duration::from_millis(2));
                connection.import_reports(runtime.handle(), now);
            }
        };
        let now = Instant::now();
        pass(now);
        assert!(!ack_of(1).exists(), "nothing is sent before the own watcher is connected");
        *lock_unpoisoned(&provenance.state.signing_secret) = Some(Zeroizing::new([7; 32]));
        provenance.state.active.store(true, Ordering::Release);
        provenance.show_watcher_line(WatcherLine::Connected);
        pass(now);
        frame();
        assert!(account.is_active(), "a report that this login may not import does not end the login");
        pass(now + REPORT_FIRST_WAIT);
        frame();

        let requests = served.join().unwrap();
        let sent: Vec<_> = requests.iter().map(|(first, body)| {
            (first.as_str(), body.pointer("/summary/record_id").and_then(|id| id.as_str()).map(str::to_owned))
        }).collect();
        let report = |number: u64| ("POST /internal-diagnostics/palmistry/recover", Some(id(number).to_string()));
        assert_eq!(sent, [
            report(1), report(2), report(3), report(4), report(5), report(2), report(5),
            ("GET /authority/session", None),
        ]);
        let body = &requests[1].1;
        let summary: RecoveredSurvivorSummary = serde_json::from_value(body["summary"].clone()).unwrap();
        assert_eq!(body["source_process_uuid"], source_process.to_string());
        assert_eq!(body["proof"], recovery_proof(
            provenance.state.session_id, provenance.state.launch_nonce, &summary, source_process, &[7; 32],
        ));
        assert_eq!((1..=5).filter(|number| ack_of(*number).exists()).collect::<Vec<_>>(), [1]);
        assert_eq!((1..=5).filter(|number| file_of(*number).exists()).collect::<Vec<_>>(), [1, 2, 3, 5]);
        let notices = lock_unpoisoned(&provenance.state.crash_notices).clone();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].starts_with("Handshake ended unexpectedly on "), "{notices:?}");
        assert!(notices[0].ends_with(" (crash, exit 0xC0000005, minidump written)."), "{notices:?}");
        assert!(notices[1].ends_with(" This crash report does not fit the stored one."), "{notices:?}");
        for notice in &notices {
            let plain = plain_crash_notice(notice);
            assert!(notice.starts_with(plain) && plain.ends_with(|end: char| end.is_ascii_digit()), "{plain}");
        }
        if crate::test_picture::folder().is_some() {
            use crate::app::{HandshakeApp, HealthDisplayState};
            // The app shows the notices of the process-wide owner.
            *lock_unpoisoned(ADOPTED_PROVENANCE.get_or_init(|| Mutex::new(Weak::new()))) =
                Arc::downgrade(&provenance.state);
            let app = HandshakeApp::with_health(HealthDisplayState::Error("test data".to_owned()));
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1280.0, 720.0))
                .build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
            crate::test_picture::picture(&mut harness, "crash-notice", "crash-notices.close");
        }
        provenance.invalidate();
        assert!(lock_unpoisoned(&provenance.state.crash_notices).is_empty(), "the next login does not see them");
    }

    /// The backend still starts a watcher of its own for a request without `mode`. The one builder of such a request
    /// has no caller, and no other place in the app names the route.
    #[test]
    fn no_request_to_the_watcher_route_goes_out_without_a_mode() {
        fn sources(folder: &Path, found: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    found.push(path);
                }
            }
        }
        let source = include_str!("internal_diagnostics.rs").replace("\r\n", "\n");
        let (production, _) = source.split_once("\n#[cfg(test)]\nmod tests {\n").unwrap();
        assert_eq!(production.matches(".launch_palmistry(").count(), 1, "only maintain_palmistry calls it");
        assert!(!production.contains(".maintain_palmistry("));
        assert_eq!(
            production.matches("PALMISTRY_START_PATH").count(), 3,
            "the name, the old builder and the connection, which always writes its mode"
        );
        let mut files = Vec::new();
        sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        for file in files.iter().filter(|file| !file.ends_with("src/internal_diagnostics.rs")) {
            let text = fs::read_to_string(file).unwrap();
            for name in [".launch_palmistry(", ".maintain_palmistry(", "PALMISTRY_START_PATH", "palmistry/start"] {
                assert!(!text.contains(name), "{} names {name}", file.display());
            }
        }
    }

    #[test]
    fn sealed_transport_secret_rejects_tamper_and_wrong_session_binding() {
        let session_id = Uuid::now_v7();
        let launch_nonce = Uuid::now_v7();
        let client_secret = Zeroizing::new([3_u8; 32]);
        let server_secret = Zeroizing::new([4_u8; 32]);
        let client_public = MontgomeryPoint::mul_base_clamped(*client_secret);
        let server_public = MontgomeryPoint::mul_base_clamped(*server_secret);
        let shared = Zeroizing::new(client_public.mul_clamped(*server_secret).to_bytes());
        let key = palmistry_transport_key(&shared, session_id, launch_nonce);
        let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref()).unwrap();
        let nonce = [5_u8; 12];
        let mut ciphertext = Zeroizing::new(vec![7_u8; 32]);
        cipher
            .encrypt_in_place(
                Nonce::from_slice(&nonce),
                palmistry_transport_aad(session_id, launch_nonce).as_slice(),
                &mut *ciphertext,
            )
            .unwrap();
        let envelope = TransportSigningSecretEnvelope {
            server_public_key: hex::encode(server_public.as_bytes()),
            nonce: hex::encode(nonce),
            ciphertext: hex::encode(ciphertext.as_slice()),
        };
        assert_eq!(
            open_transport_signing_secret(&envelope, &client_secret, session_id, launch_nonce)
                .unwrap()
                .as_ref(),
            &[7_u8; 32]
        );
        assert!(open_transport_signing_secret(
            &envelope,
            &client_secret,
            Uuid::now_v7(),
            launch_nonce
        )
        .is_err());
        let mut tampered = envelope;
        tampered.ciphertext.replace_range(0..2, "00");
        assert!(
            open_transport_signing_secret(&tampered, &client_secret, session_id, launch_nonce)
                .is_err()
        );
    }

    #[test]
    fn open_event_shape_rejects_content_by_construction() {
        let event = InternalDiagnosticEvent::mechanical(
            DiagnosticMechanism::BackendRoute,
            DiagnosticEventState::Degraded,
            Some(DiagnosticCode::BackendUnavailable),
        );
        let value = serde_json::to_value(event).expect("serialize typed event");
        let object = value.as_object().expect("event object");
        assert_eq!(
            object
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "code",
                "event_id",
                "mechanism",
                "observed_at_unix_ms",
                "state"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        );
    }

    #[test]
    fn survivor_scan_cursor_reaches_valid_record_after_more_than_1024_shaped_noise_files() {
        let root = tempfile::tempdir().expect("temp diagnostics root");
        let survivor_dir = root.path().join("survivors");
        let recovered_dir = root.path().join("recovered");
        fs::create_dir_all(&survivor_dir).expect("survivor directory");
        fs::create_dir_all(&recovered_dir).expect("recovered directory");
        let session_id = Uuid::now_v7();
        let paths = InternalDiagnosticsPaths {
            root: root.path().to_path_buf(),
            ring: root.path().join("ring.bin"),
            crash_dir: root.path().join("crashes"),
            survivor_dir: survivor_dir.clone(),
            panic_signal: root.path().join("panic.signal.json"),
            panic_ack: root.path().join("panic.ack"),
            shutdown_signal: root.path().join("shutdown.signal"),
            ready_signal: root.path().join("ready.json"),
            recovered_dir,
        };
        for index in 0..1_100 {
            let name = format!("survivor-{index:06}-noise.json");
            fs::write(survivor_dir.join(&name), b"{}").expect("noise fixture");
        }
        let record_id = Uuid::now_v7();
        let valid = serde_json::json!({
            "schema_id": "hsk.palmistry.survivor@1",
            "record_id": record_id,
            "session_id": session_id,
            "kind": "unexpected_exit",
            "observed_at_unix_ms": unix_ms(),
            "parent_pid": 42,
            "parent_exit_code": 1,
            "heartbeat_stale_ms": null,
            "os_hung_window_confirmed": false,
            "minidump_status": "failed_after_exit",
            "source_proof": "ab".repeat(64),
        });
        let valid_name = format!("survivor-{}-{record_id}.json", valid["observed_at_unix_ms"]);
        fs::write(
            survivor_dir.join(&valid_name),
            serde_json::to_vec(&valid).expect("valid survivor JSON"),
        )
        .expect("valid survivor fixture");
        let mut index = String::new();
        for noise in 0..1_100 {
            index.push_str(&format!("survivor-{noise:06}-noise.json\n"));
        }
        index.push_str(&valid_name);
        index.push('\n');
        fs::write(survivor_dir.join("survivor-index.jsonl"), index)
            .expect("durable survivor index");

        let mut found = false;
        for _ in 0..6 {
            found |= scan_survivors(&paths)
                .expect("bounded survivor scan")
                .iter()
                .any(|record| record.record_id == record_id);
        }
        assert!(
            found,
            "rotating scan must eventually reach the valid record"
        );
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_DELETE: u32 = 4;
            let path = survivor_dir.join(&valid_name);
            fs::write(survivor_dir.join("survivor-index.jsonl"), format!("{valid_name}\n")).expect("index");
            // While this handle is open, others can move the file but not read it.
            let held = OpenOptions::new().read(true).share_mode(FILE_SHARE_DELETE).open(&path).expect("hold");
            scan_survivors(&paths).expect("scan of a file that cannot be read now");
            drop(held);
            assert!(path.is_file(), "a report that cannot be read at this moment stays for a later scan");
        }
    }

    #[test]
    fn future_mtime_and_signed_observation_are_rejected() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        assert!(!survivor_file_time_is_fresh(
            now,
            now + Duration::from_secs(1),
            Duration::from_secs(60)
        ));
        let now_ms = 10_000_000;
        assert!(!survivor_observed_at_is_fresh(
            now_ms,
            now_ms + 2 * 60 * 1_000 + 1
        ));
    }

    #[test]
    fn durable_crash_shape_classifies_but_never_serializes_panic_content() {
        let canary = String::from("panic-payload-secret-canary");
        let record = DurableCrashRecord {
            schema_id: "hsk.internal_diagnostics.crash@1".to_owned(),
            crash_id: Uuid::now_v7(),
            session_id: Uuid::now_v7(),
            process_id: 42,
            observed_at_unix_ms: 7,
            build_id: "test-build".to_owned(),
            payload_class: panic_payload_class(&canary),
            location_file_sha256: Some(hex_sha256(b"private/source/path.rs")),
            location_line: Some(9),
            location_column: Some(3),
            redacted_backtrace: format!("0:{}", hex_sha256(b"private stack frame")),
            last_events: Vec::new(),
        };
        let encoded = serde_json::to_string(&record).expect("serialize crash record");
        assert_eq!(record.payload_class, PanicPayloadClass::String);
        assert!(!encoded.contains(&canary));
        assert!(!encoded.contains("private/source/path.rs"));
        assert!(!encoded.contains("private stack frame"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&encoded).expect("typed crash JSON")
                ["payload_class"],
            "string"
        );
    }

    #[test]
    fn redacted_backtrace_is_bounded_to_hashed_lines() {
        let trace = redacted_backtrace();
        assert!(
            trace.lines().count() <= INTERNAL_DIAGNOSTICS_BACKTRACE_LINE_CAP,
            "redacted crash backtrace must remain bounded"
        );
        for line in trace.lines() {
            let (_, digest) = line.split_once(':').expect("index:digest line");
            assert_eq!(digest.len(), 64);
            assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn mapped_ring_round_trips_and_heartbeat_advances_without_snapshot_rewrite() {
        let dir = tempfile::tempdir().expect("temp diagnostics root");
        let path = dir.path().join("ring-test.bin");
        let session_id = Uuid::now_v7();
        let launch_nonce = Uuid::now_v7();
        let mut writer =
            MappedRingWriter::create(&path, 42, session_id, launch_nonce).expect("create ring");
        let mut snapshot = InternalDiagnosticsSnapshot {
            schema_id: INTERNAL_DIAGNOSTICS_SCHEMA_ID.to_owned(),
            ring_version: INTERNAL_DIAGNOSTICS_RING_VERSION,
            session_id,
            launch_nonce,
            process_id: 42,
            build_id: "test".to_owned(),
            heartbeat_counter: 1,
            heartbeat_unix_ms: 2,
            heartbeat_monotonic_ms: 3,
            frame_time: FrameTimeStats::default(),
            resources: ResourceCounters::default(),
            events: Vec::new(),
            behavior_observations: Vec::new(),
        };
        writer.publish(&snapshot).expect("publish snapshot");
        writer.publish_heartbeat(9, 10, 11);
        snapshot = read_ring_snapshot(&path).expect("read ring");
        assert_eq!(snapshot.heartbeat_counter, 9);
        assert_eq!(snapshot.heartbeat_unix_ms, 10);
        assert_eq!(snapshot.heartbeat_monotonic_ms, 11);
        assert!(read_ring_snapshot_for(&path, Uuid::now_v7(), 42, launch_nonce).is_err());
        assert!(read_ring_snapshot_for(&path, session_id, 43, launch_nonce).is_err());
        assert!(read_ring_snapshot_for(&path, session_id, 42, Uuid::now_v7()).is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn mapped_ring_allows_independent_read_but_denies_write_and_delete_until_drop() {
        let dir = tempfile::tempdir().expect("temp diagnostics root");
        let path = dir.path().join("ring-windows-sharing.bin");
        let writer = MappedRingWriter::create(&path, 42, Uuid::now_v7(), Uuid::now_v7())
            .expect("create live mapped ring");

        let bytes = fs::read(&path).expect("backend-style independent read of live ring");
        assert_eq!(bytes.len(), 262_272);
        assert_eq!(bytes.len(), RING_BYTES);
        assert_eq!(&bytes[..8], RING_MAGIC);
        assert!(
            OpenOptions::new().write(true).open(&path).is_err(),
            "live ring must deny a competing writer"
        );
        assert!(
            fs::remove_file(&path).is_err(),
            "live ring must deny delete/path replacement"
        );

        drop(writer);
        fs::remove_file(&path).expect("ring delete succeeds after mapped writer drops");
    }

    #[test]
    fn panic_latch_is_lock_free_and_durably_visible_in_the_ring_header() {
        let dir = tempfile::tempdir().expect("temp diagnostics root");
        let path = dir.path().join("ring-panic.bin");
        let session_id = Uuid::now_v7();
        let nonce = Uuid::now_v7();
        let mut writer =
            MappedRingWriter::create(&path, 77, session_id, nonce).expect("create ring");
        let latch = writer
            .take_panic_latch()
            .expect("transfer independent panic mapping");
        let normal_writer_lock = Mutex::new(writer);
        let _held_normal_writer_lock = normal_writer_lock.lock().unwrap();
        latch.signal();
        assert!(
            read_ring_identity(&path)
                .expect("read header")
                .panic_pending
        );
    }
}
