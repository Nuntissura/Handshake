//! Registers the watcher at the backend and takes it over for one sign-in, and looks every minute whether that still
//! holds, because a backend that was started again knows nothing of it. One request is on its way at a time.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_health::Watcher;
use handshake_backend_connection::{shared_client, Authorize};
use handshake_shell_backend::{session::AuthenticatedContext, Backend, Running};
use palmistry_control_protocol::SurvivorReport;
use palmistry_launch::{PalmistryHandle, SignedWatcherReady};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::folders::Folders;
use crate::key::{Sealed, Secret, TransportKey};
use crate::reports::{sentence, Became, Sender};

const PATH: &str = "/internal-diagnostics/palmistry/start";
const FIRST_WAIT: Duration = Duration::from_millis(500);
/// Also the time between two looks at a standing connection.
const LONGEST_WAIT: Duration = Duration::from_secs(60);
const LARGEST_ANSWER: usize = 64 * 1024;
const REPORTS_FIRST_WAIT: Duration = Duration::from_secs(5);
const REPORTS_LONGEST_WAIT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Register,
    ReadRegistration,
    Adopt,
    ReadAdoption,
    Reattach,
}

impl Step {
    /// `mode` and `adoption_intent` of the request.
    fn words(self) -> (&'static str, &'static str) {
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

    /// After an answer that settles nothing. `stored`: whether the backend named a finished adoption; `None`: nobody
    /// knows what it did. An adoption begins again only after a read that found nothing, because a backend that has begun
    /// an operation refuses to reattach it.
    fn after_open_answer(self, stored: Option<bool>) -> Self {
        match (self, stored) {
            (Self::Register, _) => Self::ReadRegistration,
            (Self::ReadRegistration, _) => Self::Register,
            (Self::Adopt, _) | (Self::ReadAdoption, None) | (Self::Reattach, Some(_)) => Self::ReadAdoption,
            (Self::ReadAdoption, Some(false)) => Self::Adopt,
            (Self::ReadAdoption, Some(true)) | (Self::Reattach, None) => Self::Reattach,
        }
    }

    /// The adoption may exist, so it is read before it begins again.
    fn after_refusal(self) -> Self {
        if self == Self::Adopt { Self::ReadAdoption } else { self }
    }
}

enum Answer {
    Registered,
    Connected(Receipt),
    Uncertain { stored: bool },
    Refused { status: u16, code: String },
    Unknown,
}

#[derive(Deserialize)]
struct Receipt {
    session_id: Uuid,
    process_uuid: Uuid,
    os_pid: u32,
    sandbox_adapter_id: String,
    ledger_start_durable: bool,
    os_creation_time_100ns: u64,
    argus_signing_secret_envelope: Sealed,
}

#[derive(Deserialize)]
struct Reply {
    adoption_operation_id: Uuid,
    process_uuid: Uuid,
    registration_status: Option<String>,
    adoption_status: Option<String>,
    receipt: Option<Receipt>,
    canonical_receipt: Option<Value>,
}

/// The status with the body, which can hold the sealed secret.
type Response = Option<(u16, Zeroizing<Vec<u8>>)>;

pub(crate) struct Link {
    account: Arc<AuthenticatedContext>,
    ready: SignedWatcherReady,
    created: u64,
    /// The request without its step.
    request: Value,
    registration: Uuid,
    adoption: Uuid,
    step: Step,
    state: Watcher,
    /// `None` after a refusal that no repetition changes.
    asked: Option<Running<Response>>,
    wait: Duration,
    /// Held while the watcher is taken over.
    secret: Option<Secret>,
    sent: Option<Running<Vec<(SurvivorReport, Became)>>>,
    /// How long the next round of reports waits.
    reports_wait: Duration,
}

impl Link {
    pub(crate) fn new(
        handle: &mut PalmistryHandle,
        key: &TransportKey,
        account: &Arc<AuthenticatedContext>,
        workspace: &str,
        backend: &Backend,
    ) -> Result<Self, String> {
        let (ready, created) = handle.registration_ready().map_err(|error| error.to_string())?;
        let (ready, created) = (ready.clone(), created.get());
        if ready.transport_public_key != key.public() {
            return Err("the watcher was started with another key".to_owned());
        }
        let (adoption, socket) = (handle.adoption_operation_id(), handle.socket_name().to_owned());
        let process = handle.retained_watcher_process().ok_or("the program of the watcher is not known")?;
        let folders = Folders::make().map_err(|error| error.to_string())?;
        let (of, session) = (&ready.identity, ready.identity.session_id);
        let signal = |name: String| text(&folders.root.join(name));
        let request = json!({
            "session_id": session,
            "launch_nonce": Uuid::from_bytes(of.launch_nonce),
            "parent_pid": of.parent_pid,
            "ring": full_spelling(process.ring_path)?,
            "survivor_dir": text(&folders.reports)?,
            "panic_signal": signal(format!("panic-{session}.signal.json"))?,
            "panic_ack": signal(format!("panic-{session}.ack"))?,
            "shutdown_signal": signal(format!("shutdown-{session}.signal"))?,
            "ready_signal": signal(format!("ready-{session}.json"))?,
            "transport_public_key": hex::encode(ready.transport_public_key),
            "adopt_existing": {
                "process_uuid": of.process_instance_id,
                "watcher_pid": of.watcher_pid,
                "os_creation_time_100ns": created,
                "watcher_executable": text(process.executable)?,
                "watcher_executable_sha256": process.executable_sha256,
                "control_socket": socket,
                "expected_public_verifier": hex::encode(ready.public_verifier),
                "ring_version": of.ring_version,
                "record_size": of.record_size,
                "original_challenge": hex::encode(ready.challenge),
                "original_signature": hex::encode(ready.signature),
                "original_scope": {
                    "owner_account_id": account.account_id,
                    "actor_principal_id": account.principal_id,
                    "authenticated_session_id": account.session_id,
                    "access_space_id": account.access_space_id,
                    "workspace_id": workspace,
                },
                "runtime_instance_schema_id": of.runtime_instance_schema_id,
                "runtime_instance_id": of.runtime_instance_id,
                "runtime_host_scope_id": of.runtime_host_scope_id,
                "runtime_lease_protocol": of.runtime_lease_protocol,
                "runtime_lease_address": of.runtime_lease_address,
                "runtime_lease_port": of.runtime_lease_port,
                "parent_os_creation_time_100ns": of.parent_os_creation_time_100ns,
            },
        });
        let mut link = Self {
            account: Arc::clone(account),
            ready,
            created,
            request,
            registration: Uuid::now_v7(),
            adoption,
            step: Step::Register,
            state: Watcher::Connecting,
            asked: None,
            wait: FIRST_WAIT,
            secret: None,
            sent: None,
            reports_wait: Duration::ZERO,
        };
        link.ask(backend, Duration::ZERO);
        Ok(link)
    }

    pub(crate) fn state(&self) -> Watcher {
        self.state
    }

    /// Nothing was registered, and another workspace may get another answer.
    pub(crate) fn refused_for_its_workspace(&self) -> bool {
        let refused = matches!(self.state, Watcher::NoWorkProfile | Watcher::WorkProfileDoesNotFit | Watcher::NoRight);
        refused && self.step.registers()
    }

    /// Takes an answer that has arrived, and asks the next thing.
    pub(crate) fn advance(&mut self, key: &TransportKey, backend: &Backend) {
        let Some(response) = self.asked.as_mut().and_then(Running::take) else { return };
        self.asked = None;
        let answer = self.read(response);
        if let Some(wait) = self.settle(answer, key) {
            self.ask(backend, wait);
        }
    }

    fn ask(&mut self, backend: &Backend, wait: Duration) {
        let (mode, intent) = self.step.words();
        let mut body = self.request.clone();
        body["mode"] = mode.into();
        body["adoption_intent"] = intent.into();
        body["adoption_operation_id"] = json!(if self.step.registers() { self.registration } else { self.adoption });
        let request = shared_client().post(format!("{}{PATH}", backend.address())).timeout(Duration::from_secs(8)).json(&body);
        let account = Arc::clone(&self.account);
        self.asked = Some(backend.run(async move {
            tokio::time::sleep(wait).await;
            let mut response = account.authorize_builder(request).ok()?.send().await.ok()?;
            let status = response.status();
            // Only this one says that the sign-in is over. A 403 is about the watcher.
            if status == StatusCode::UNAUTHORIZED {
                account.observe_status(status);
            }
            let mut body = Zeroizing::new(Vec::new());
            while let Some(piece) = response.chunk().await.ok()? {
                if body.len() + piece.len() > LARGEST_ANSWER {
                    return None;
                }
                body.extend_from_slice(&piece);
            }
            Some((status.as_u16(), body))
        }));
    }

    fn read(&self, response: Response) -> Answer {
        let Some((status, body)) = response else { return Answer::Unknown };
        if !matches!(status, 200 | 202) {
            let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
            return Answer::Refused { status, code: answer["error"].as_str().unwrap_or_default().to_owned() };
        }
        let Ok(reply) = serde_json::from_slice::<Reply>(&body) else { return Answer::Unknown };
        let registers = self.step.registers();
        let asked = if registers { self.registration } else { self.adoption };
        if reply.adoption_operation_id != asked || reply.process_uuid != self.ready.identity.process_instance_id {
            return Answer::Unknown;
        }
        let word = if registers { reply.registration_status } else { reply.adoption_status };
        match (status, word.as_deref().unwrap_or_default(), reply.receipt) {
            (200, "REGISTERED" | "ALREADY_REGISTERED", _) if registers => Answer::Registered,
            (200, "APPLIED" | "ALREADY_APPLIED" | "REATTACHED", Some(receipt)) if !registers => Answer::Connected(receipt),
            (202, "UNCERTAIN", None) => Answer::Uncertain { stored: reply.canonical_receipt.is_some() },
            _ => Answer::Unknown,
        }
    }

    /// Takes the answer over. The result is how long the next question waits; `None`: nothing is asked any more.
    fn settle(&mut self, answer: Answer, key: &TransportKey) -> Option<Duration> {
        let later = self.wait;
        self.wait = (self.wait * 2).min(LONGEST_WAIT);
        let (step, state, wait) = match answer {
            Answer::Registered => {
                self.wait = FIRST_WAIT;
                (Step::Adopt, Watcher::Connecting, Duration::ZERO)
            }
            Answer::Connected(receipt) => match self.accept(&receipt, key) {
                Ok(secret) => {
                    self.secret = Some(secret);
                    (Step::Reattach, Watcher::Connected, LONGEST_WAIT)
                }
                Err(error) => {
                    tracing::warn!(error, "the answer for the crash watcher does not fit");
                    (self.step.after_refusal(), Watcher::Connecting, later)
                }
            },
            Answer::Uncertain { stored } => {
                let step = self.step.after_open_answer(Some(stored));
                // Directly after the read that found nothing: in a wait the adoption could still be finished.
                (step, Watcher::Connecting, if step == Step::Adopt { Duration::ZERO } else { later })
            }
            Answer::Unknown => (self.step.after_open_answer(None), Watcher::Connecting, later),
            Answer::Refused { status, code } => {
                tracing::warn!(status, %code, "the backend refused the crash watcher");
                match code.as_str() {
                    "HSK-409-WATCHER-WORK-PROFILE-NONE" => return self.end(Watcher::NoWorkProfile),
                    "HSK-409-WATCHER-WORK-PROFILE-INVALID" => return self.end(Watcher::WorkProfileDoesNotFit),
                    // Only a new watcher helps, and that comes with a new start. A second sign-in in one run meets the
                    // watcher of the first one here.
                    "HSK-409-WATCHER-ALREADY-REGISTERED" | "HSK-503-WATCHER-ADMISSION-EXPIRED"
                    | "HSK-409-WATCHER-NOT-RUNNING" | "HSK-409-WATCHER-RETIRED" => return self.end(Watcher::NeedsRestart),
                    "HSK-409-WATCHER-ADOPTED-BY-THIS-BACKEND" if self.secret.is_some() => {
                        (Step::Reattach, Watcher::Connected, LONGEST_WAIT)
                    }
                    "HSK-409-WATCHER-ADOPTED-BY-THIS-BACKEND" | "HSK-409-WATCHER-NOT-ADOPTED" => {
                        (Step::ReadAdoption, Watcher::Connecting, later)
                    }
                    // The backend did nothing for this id and never will.
                    "HSK-409-WATCHER-REGISTRATION-ENDED" => {
                        self.registration = Uuid::now_v7();
                        (Step::Register, Watcher::Connecting, later)
                    }
                    "HSK-409-WATCHER-BLOCKED-BY-OTHER-OPERATION" | "HSK-409-WATCHER-ADOPTION-NOT-SENT" => {
                        self.adoption = Uuid::now_v7();
                        (Step::Adopt, Watcher::Connecting, later)
                    }
                    _ if status == 403 => {
                        self.secret = None;
                        (self.step.after_refusal(), Watcher::NoRight, LONGEST_WAIT)
                    }
                    _ => (self.step.after_open_answer(None), Watcher::Connecting, later),
                }
            }
        };
        if state == Watcher::Connected {
            self.wait = FIRST_WAIT;
        }
        (self.step, self.state) = (step, state);
        Some(wait)
    }

    fn end(&mut self, state: Watcher) -> Option<Duration> {
        (self.secret, self.state) = (None, state);
        None
    }

    /// The receipt has to be about exactly this watcher.
    fn accept(&self, receipt: &Receipt, key: &TransportKey) -> Result<Secret, &'static str> {
        let of = &self.ready.identity;
        let fits = self.account.is_active()
            && receipt.session_id == of.session_id
            && receipt.process_uuid == of.process_instance_id
            && receipt.os_pid == of.watcher_pid
            && receipt.os_creation_time_100ns == self.created
            && receipt.ledger_start_durable
            && receipt.sandbox_adapter_id == "palmistry_watcher";
        if !fits {
            return Err("the receipt is about another watcher");
        }
        key.open(&receipt.argus_signing_secret_envelope, of.session_id, Uuid::from_bytes(of.launch_nonce))
    }

    /// Sends the reports of earlier runs while the watcher is connected, in rounds with growing waits. The answer holds
    /// what the person is told about them.
    pub(crate) fn reports(&mut self, backend: &Backend, settled: &mut HashSet<Uuid>) -> Vec<String> {
        let mut told = Vec::new();
        if let Some(became) = self.sent.as_mut().and_then(Running::take) {
            self.sent = None;
            for (report, became) in became {
                if settled.insert(report.record_id) {
                    told.extend(sentence(&report, &became));
                }
            }
        }
        if self.sent.is_none() && self.state == Watcher::Connected {
            if let Some((secret, folders)) = self.secret.clone().zip(Folders::make().ok()) {
                let (wait, settled) = (self.reports_wait, settled.clone());
                self.reports_wait = (wait * 2).clamp(REPORTS_FIRST_WAIT, REPORTS_LONGEST_WAIT);
                let sender = Sender {
                    folders,
                    account: Arc::clone(&self.account),
                    address: backend.address().to_owned(),
                    session: self.ready.identity.session_id,
                    launch: Uuid::from_bytes(self.ready.identity.launch_nonce),
                    secret,
                };
                self.sent = Some(backend.run(async move {
                    tokio::time::sleep(wait).await;
                    sender.send_all(settled).await
                }));
            }
        }
        told
    }
}

fn text(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_owned).ok_or_else(|| "a path of the crash watcher cannot be sent".to_owned())
}

/// The backend takes only the full spelling of the path, and Windows can name the folder for temporary files in the short
/// one (`LONGNA~1`).
fn full_spelling(path: &Path) -> Result<String, String> {
    let full = text(&std::fs::canonicalize(path).map_err(|error| error.to_string())?)?;
    let drive = full.strip_prefix(r"\\?\").filter(|path| path.as_bytes().get(1) == Some(&b':')).map(str::to_owned);
    Ok(drive.unwrap_or(full))
}
