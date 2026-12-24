//! Draft / crash-recovery state machine for the rich-text editor (WP-KERNEL-012 MT-020).
//!
//! Port of the `app/src/components/RichDocumentView.tsx` draft flow (MT-255):
//! - On document mount: `GET /knowledge/documents/{id}/draft` (load). If a draft exists, its
//!   `base_doc_version` matches the current `doc_version`, AND its content differs from the
//!   server content, transition to [`DraftState::Available`] so the editor shows a "Draft
//!   recovery" banner ([Restore draft] / [Discard]).
//! - On every dirty change: a debounced (5s) `PUT /knowledge/documents/{id}/draft`
//!   `{ base_doc_version, base_content_sha256, content_json }` (upsert) — BLOCKED while a canonical
//!   save is in flight (MC-002 / red-team RISK-2: a stale-`base_doc_version` draft must never race
//!   a save).
//! - On a successful canonical save: `DELETE /knowledge/documents/{id}/draft` (clear).
//! - On "Discard": clear + [`DraftState::Discarded`].
//!
//! ## The SHA256 is the backend's canonical hash (MC-005)
//!
//! `base_content_sha256` is computed by [`super::canonical_hash::canonical_content_sha256`], which
//! is a byte-for-byte port of the backend's `knowledge_canonical_json_sha256`. If it diverged, the
//! backend would reject the upsert with HTTP 409. This is the verified-against-the-real-backend
//! seam (the MT-011 hsLink lesson), NOT the contract's stale "serde_json::to_vec" wording.
//!
//! ## Mock clock (testable debounce)
//!
//! The 5s debounce is driven by an injected "now" [`std::time::Instant`] so a unit test advances a
//! mock clock to prove the upsert fires at exactly 5s — never `std::thread::sleep`. The state
//! machine + the SHA256-in-the-request-body are fully unit-testable headless.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value as JsonValue;
use thiserror::Error;

use super::canonical_hash::canonical_content_sha256;
use crate::rich_editor::document_owner::{
    DocumentIdentity, DocumentSaveGate, DocumentSaveSnapshot, EditorSaveContext,
};

/// The debounce window before a dirty change is upserted as a draft (the contract's 5 seconds).
pub const DRAFT_DEBOUNCE: Duration = Duration::from_secs(5);

/// The verified backend draft record (`GET /draft` returns
/// `{ rich_document_id, current_doc_version, current_content_sha256, draft }` where `draft` is this
/// shape or `null`). Field names VERIFIED READ-ONLY against
/// `src/backend/handshake_core/src/storage/knowledge.rs` (`KnowledgeRichDocumentDraft`):
/// `base_doc_version`, `base_content_sha256`, `draft_content_sha256`, `content_json`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RichDocumentDraft {
    /// The doc version the draft was based on (must match the current `doc_version` to be offered).
    #[serde(default)]
    pub base_doc_version: u64,
    /// The hash of the base (server) content the draft forked from.
    #[serde(default)]
    pub base_content_sha256: String,
    /// The hash of the draft content itself.
    #[serde(default)]
    pub draft_content_sha256: String,
    /// The draft's unsaved ProseMirror content (restored on "Restore draft").
    #[serde(default, rename = "draft_content_json", alias = "content_json")]
    pub content_json: Option<JsonValue>,
}

/// The `GET /draft` response envelope (the verified `load_document_draft` body): the current server
/// version + hash, plus the optional `draft` (already filtered server-side to differ from the
/// current content — but the client re-checks `base_doc_version` defensively).
#[derive(Debug, Clone, Deserialize)]
pub struct RichDocumentDraftLoad {
    /// The server's current doc version (the draft is offerable only when its `base_doc_version`
    /// equals this).
    #[serde(default)]
    pub current_doc_version: u64,
    /// The persisted draft, or `None` when there is none to recover.
    #[serde(default)]
    pub draft: Option<RichDocumentDraft>,
}

/// Why a draft backend interaction failed (typed, surfaced without crashing the editor).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DraftError {
    /// A transport-layer failure (TRANSIENT).
    #[error("network error: {0}")]
    Network(String),
    /// A non-success HTTP status with the body text.
    #[error("server error {0}: {1}")]
    Server(u16, String),
}

/// A boxed future for the load op (the MT-019 transport-trait shape).
pub type DraftLoadFuture =
    Pin<Box<dyn Future<Output = Result<RichDocumentDraftLoad, DraftError>> + Send>>;
/// A boxed future for the upsert/clear ops (the body is not needed by the UI — success/failure).
pub type DraftWriteFuture = Pin<Box<dyn Future<Output = Result<(), DraftError>> + Send>>;

/// The async draft transport (load / upsert / clear). A `Send + Sync` trait so the production
/// reqwest impl and the unit mock are interchangeable.
pub trait DraftBackend: Send + Sync {
    /// `GET /knowledge/documents/{id}/draft`.
    fn load_draft(&self, document_id: &str) -> DraftLoadFuture;
    /// `PUT /knowledge/documents/{id}/draft` `{ base_doc_version, base_content_sha256, content_json }`.
    fn upsert_draft(
        &self,
        document_id: &str,
        base_doc_version: u64,
        base_content_sha256: String,
        content_json: JsonValue,
    ) -> DraftWriteFuture;
    /// `DELETE /knowledge/documents/{id}/draft`.
    fn clear_draft(&self, document_id: &str) -> DraftWriteFuture;
}

/// The production draft transport over the existing reqwest 0.12 + rustls stack.
///
/// ## The four required identity headers (the missing-headers fix)
///
/// Every draft request (`GET` / `PUT` / `DELETE /draft`) goes through the backend `doc_context`,
/// which REQUIRES `x-hsk-actor-id`, `x-hsk-kernel-task-run-id`, `x-hsk-session-run-id`, and
/// `x-hsk-actor-kind` or returns a hard 400; the upsert + clear additionally `require(Write)`, which
/// a missing `x-hsk-actor-kind` (defaulting to read-only) would 403. So all three methods attach the
/// four headers via the shared [`super::save_manager::attach_doc_headers`] helper (the SAME canonical
/// header names + `operator` actor-kind as the save transport — constructed in ONE place).
#[derive(Clone)]
pub struct ReqwestDraftBackend {
    client: reqwest::Client,
    base_url: String,
    /// A per-backend session id folded into the per-request run ids (HBR-SWARM attribution).
    session_run_id: String,
}

impl ReqwestDraftBackend {
    /// Build a backend against `base_url`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: crate::backend_client::shared_http_client(),
            base_url: base_url.into(),
            session_run_id: super::save_manager::new_session_run_id(),
        }
    }
    fn draft_url(&self, document_id: &str) -> String {
        format!(
            "{}/knowledge/documents/{}/draft",
            self.base_url, document_id
        )
    }
}

impl DraftBackend for ReqwestDraftBackend {
    fn load_draft(&self, document_id: &str) -> DraftLoadFuture {
        let url = self.draft_url(document_id);
        let client = self.client.clone();
        let session_run_id = self.session_run_id.clone();
        let document_id_owned = document_id.to_owned();
        Box::pin(async move {
            let resp = super::save_manager::attach_doc_headers(
                client.get(&url).timeout(Duration::from_secs(10)),
                &document_id_owned,
                &session_run_id,
            )
            .send()
            .await
            .map_err(|e| DraftError::Network(e.to_string()))?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(DraftError::Server(status.as_u16(), text));
            }
            resp.json::<RichDocumentDraftLoad>()
                .await
                .map_err(|e| DraftError::Server(status.as_u16(), e.to_string()))
        })
    }

    fn upsert_draft(
        &self,
        document_id: &str,
        base_doc_version: u64,
        base_content_sha256: String,
        content_json: JsonValue,
    ) -> DraftWriteFuture {
        let url = self.draft_url(document_id);
        let client = self.client.clone();
        let session_run_id = self.session_run_id.clone();
        let document_id_owned = document_id.to_owned();
        Box::pin(async move {
            let body = serde_json::json!({
                "base_doc_version": base_doc_version,
                "base_content_sha256": base_content_sha256,
                "content_json": content_json,
            });
            let resp = super::save_manager::attach_doc_headers(
                client
                    .put(&url)
                    .timeout(Duration::from_secs(10))
                    .json(&body),
                &document_id_owned,
                &session_run_id,
            )
            .send()
            .await
            .map_err(|e| DraftError::Network(e.to_string()))?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(DraftError::Server(status.as_u16(), text));
            }
            Ok(())
        })
    }

    fn clear_draft(&self, document_id: &str) -> DraftWriteFuture {
        let url = self.draft_url(document_id);
        let client = self.client.clone();
        let session_run_id = self.session_run_id.clone();
        let document_id_owned = document_id.to_owned();
        Box::pin(async move {
            let resp = super::save_manager::attach_doc_headers(
                client.delete(&url).timeout(Duration::from_secs(10)),
                &document_id_owned,
                &session_run_id,
            )
            .send()
            .await
            .map_err(|e| DraftError::Network(e.to_string()))?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(DraftError::Server(status.as_u16(), text));
            }
            Ok(())
        })
    }
}

/// One-slot delivery cell for the off-thread draft LOAD result.
type DraftLoadCell = Arc<Mutex<Option<DraftLoadDelivery>>>;

#[derive(Clone, PartialEq, Eq)]
struct DraftLoadAdmission {
    request_id: u64,
    context: EditorSaveContext,
    identity: DocumentIdentity,
    base_doc_version: u64,
}

struct DraftLoadDelivery {
    admission: DraftLoadAdmission,
    result: Result<RichDocumentDraftLoad, DraftError>,
}

pub struct AdmittedDraftLoad {
    backend: Arc<dyn DraftBackend>,
    runtime: Option<tokio::runtime::Handle>,
    document_id: String,
    cell: DraftLoadCell,
    admission: DraftLoadAdmission,
}

#[derive(Default)]
struct DraftWrites {
    pending: Vec<Arc<()>>,
    latest: Option<Arc<()>>,
    unresolved: bool,
    confirmed_clear: bool,
}

struct DraftWrite {
    writes: Arc<Mutex<DraftWrites>>,
    token: Arc<()>,
    exclusive: bool,
    clear: bool,
    completed: bool,
}

impl DraftWrite {
    fn admit(writes: &Arc<Mutex<DraftWrites>>, clear: bool) -> Self {
        let token = Arc::new(());
        let mut state = writes.lock().unwrap_or_else(|error| error.into_inner());
        let exclusive = state.pending.is_empty();
        if !exclusive { state.unresolved = true; }
        state.confirmed_clear = false;
        state.pending.push(token.clone());
        state.latest = Some(token.clone());
        Self { writes: writes.clone(), token, exclusive, clear, completed: false }
    }

    fn complete(mut self, result: Result<(), DraftError>) {
        let mut state = self.writes.lock().unwrap_or_else(|error| error.into_inner());
        state.pending.retain(|token| !Arc::ptr_eq(token, &self.token));
        if result.is_err() {
            state.unresolved = true;
        } else if self.clear && self.exclusive && state.pending.is_empty()
            && state.latest.as_ref().is_some_and(|token| Arc::ptr_eq(token, &self.token)) {
            // A later DELETE cannot fence a prior unknown remote PUT.
            state.confirmed_clear = true;
        }
        self.completed = true;
    }
}

impl Drop for DraftWrite {
    fn drop(&mut self) {
        if self.completed { return; }
        let mut state = self.writes.lock().unwrap_or_else(|error| error.into_inner());
        state.pending.retain(|token| !Arc::ptr_eq(token, &self.token));
        state.unresolved = true;
    }
}

pub struct DraftCleanupAction {
    write: DraftWrite,
    backend: Arc<dyn DraftBackend>,
    runtime: Option<tokio::runtime::Handle>,
    document_id: String,
}

/// The draft-recovery state. The editor holds one [`DraftManager`]; [`DraftState`] drives the
/// recovery banner.
#[derive(Debug, Clone, PartialEq)]
pub enum DraftState {
    /// No draft known yet and none being checked.
    None,
    /// A `GET /draft` is in flight (entered only when a runtime actually spawns it — no perpetual
    /// spinner headless, the MT-019 spinner-trap discipline).
    Checking,
    /// A recoverable draft exists; the banner is shown until Restore/Discard. `shown` lets the UI
    /// dismiss the banner without discarding the draft (e.g. the operator ignores it and keeps
    /// editing — the draft stays on the server).
    Available {
        draft: Box<RichDocumentDraft>,
        shown: bool,
    },
    /// The operator discarded the draft (the banner is gone and the server draft was cleared).
    Discarded,
}

/// The recorded draft-upsert request (for the test seam + debounce assertion): the exact
/// `{ base_doc_version, base_content_sha256, content_json }` that was/would be sent. The
/// `base_content_sha256` is the canonical hash of the BASE (server) content the draft forked from.
#[derive(Debug, Clone, PartialEq)]
pub struct DraftUpsertRequest {
    pub base_doc_version: u64,
    pub base_content_sha256: String,
    pub content_json: JsonValue,
}

/// The persistent draft coordinator owned by the editor.
pub struct DraftManager {
    recovery_loaded: bool,
    writes: Arc<Mutex<DraftWrites>>,
    backend: Arc<dyn DraftBackend>,
    runtime: Option<tokio::runtime::Handle>,
    document_id: String,
    /// The recovery state (drives the banner).
    pub state: DraftState,
    /// When the document first became dirty in the current debounce window (`None` when clean). The
    /// debounced upsert fires once `now - dirty_since >= DRAFT_DEBOUNCE`.
    dirty_since: Option<Instant>,
    /// The base content hash the next draft upsert reports — the canonical hash of the SERVER
    /// content the current edits forked from (NOT the draft content). Set on load.
    base_content_sha256: String,
    /// The base doc version the next draft upsert reports (the server version the edits forked
    /// from). Set on load; equals the save manager's `doc_version` at load time.
    base_doc_version: u64,
    /// The load-result delivery cell.
    load_cell: DraftLoadCell,
    next_load_request: u64,
    pending_load: Option<DraftLoadAdmission>,
    queued_reopen: Option<(EditorSaveContext, u64)>,
    owner_binding: Option<(DocumentIdentity, EditorSaveContext)>,
    /// TEST SEAM: the last upsert the manager dispatched (so a headless test asserts the exact
    /// `base_content_sha256` matches the canonical hash without a live backend).
    pub last_upsert: Option<DraftUpsertRequest>,
}

impl DraftManager {
    /// Build a manager for `document_id` with `backend` + an optional runtime. `base_doc_version` +
    /// `base_content` seed the upsert base (the server content the edits fork from).
    pub fn new(
        backend: Arc<dyn DraftBackend>,
        runtime: Option<tokio::runtime::Handle>,
        document_id: impl Into<String>,
        base_doc_version: u64,
        base_content: &JsonValue,
    ) -> Self {
        Self {
            writes: Arc::new(Mutex::new(DraftWrites::default())),
            recovery_loaded: false,
            backend,
            runtime,
            document_id: document_id.into(),
            state: DraftState::None,
            dirty_since: None,
            base_content_sha256: canonical_content_sha256(base_content),
            base_doc_version,
            load_cell: Arc::new(Mutex::new(None)),
            next_load_request: 0,
            pending_load: None,
            queued_reopen: None,
            owner_binding: None,
            last_upsert: None,
        }
    }

    /// The production manager over the reqwest backend + the app runtime handle.
    pub fn production(
        runtime: tokio::runtime::Handle,
        document_id: impl Into<String>,
        base_doc_version: u64,
        base_content: &JsonValue,
    ) -> Self {
        let backend = Arc::new(ReqwestDraftBackend::new(
            crate::backend_client::BACKEND_BASE_URL,
        ));
        Self::new(
            backend,
            Some(runtime),
            document_id,
            base_doc_version,
            base_content,
        )
    }

    pub fn bind_owner(&mut self, gate: &mut DocumentSaveGate<'_>) -> bool {
        let Some(context) = gate.current_context() else { return false };
        let Some(identity) = gate.document_identity() else { return false };
        if identity.document_id() != self.document_id {
            return false;
        }
        if self.owner_binding.is_some() {
            return self.owner_matches(gate);
        }
        self.owner_binding = Some((identity, context));
        true
    }

    fn owner_matches(&self, gate: &DocumentSaveGate<'_>) -> bool {
        let Some((identity, bound)) = &self.owner_binding else { return false };
        gate.document_identity().as_ref() == Some(identity)
            && gate.current_context().is_some_and(|current| {
                current.document_incarnation == bound.document_incarnation
                    && current.context_generation == bound.context_generation
            })
    }

    /// Admit the mount read under the owner gate; launch it after unlocking.
    pub fn prepare_check_on_mount(
        &mut self,
        gate: &mut DocumentSaveGate<'_>,
    ) -> Option<AdmittedDraftLoad> {
        if !self.owner_matches(gate) { return None }
        let context = gate.current_context()?;
        let identity = gate.document_identity()?;
        if identity.document_id() != self.document_id
            || self.dirty_since.is_some()
            || gate.is_dirty()
            || gate.known_server_version() > self.base_doc_version
        {
            return None;
        }
        self.next_load_request = self.next_load_request.checked_add(1)?;
        let admission = DraftLoadAdmission {
            request_id: self.next_load_request,
            context,
            identity,
            base_doc_version: self.base_doc_version,
        };
        self.load_cell = Arc::new(Mutex::new(None));
        if self.runtime.is_some() {
            self.state = DraftState::Checking;
        }
        self.pending_load = Some(admission.clone());
        Some(AdmittedDraftLoad {
            backend: Arc::clone(&self.backend),
            runtime: self.runtime.clone(),
            document_id: self.document_id.clone(),
            cell: Arc::clone(&self.load_cell),
            admission,
        })
    }

    pub(crate) fn queue_reopen_check(&mut self, context: EditorSaveContext, version: u64) {
        self.queued_reopen = Some((context, version));
    }

    /// Only an outstanding recovery read follows the operator's accepted server document.
    pub(crate) fn recheck_after_keep_server(&mut self, content: &JsonValue, gate: &DocumentSaveGate<'_>) {
        if (self.queued_reopen.is_none() && self.pending_load.is_none()) || !self.owner_matches(gate) {
            return;
        }
        let Some(current) = gate.current_context() else { return };
        let version = gate.known_server_version();
        let hash = canonical_content_sha256(content);
        if (self.base_doc_version != version || self.base_content_sha256 != hash)
            && matches!(self.state, DraftState::Available { .. })
        {
            self.state = DraftState::None;
        }
        self.base_doc_version = version;
        self.base_content_sha256 = hash;
        self.dirty_since = None;
        self.recovery_loaded = false;
        // A DELETE admitted against the old base cannot establish recovery for this one.
        let mut writes = self.writes.lock().unwrap_or_else(|error| error.into_inner());
        writes.confirmed_clear = false;
        writes.latest = None;
        drop(writes);
        self.queue_reopen_check(current, self.base_doc_version);
    }

    /// The caller drains canonical saves first. An unresolved save holds both a fresh GET and
    /// any reply that arrived after the save started.
    pub(crate) fn poll_recovery(
        &mut self,
        gate: &mut DocumentSaveGate<'_>,
        save: Option<&super::save_manager::SaveManager>,
    ) -> (Option<AdmittedDraftLoad>, bool) {
        if save.is_some_and(|save| save.is_saving() || save.has_conflict() || save.requires_recovery()) {
            return (None, false);
        }
        let attempt = self.queued_reopen.and_then(|(expected, version)| {
            let writes = self.writes.lock().unwrap_or_else(|error| error.into_inner());
            if !writes.pending.is_empty() {
                return None;
            }
            let unresolved = writes.unresolved;
            drop(writes);
            self.queued_reopen = None;
            if unresolved || gate.current_context() != Some(expected) || gate.known_server_version() != version
                || matches!(self.state, DraftState::Available { .. })
            {
                return None;
            }
            self.prepare_check_on_mount(gate)
        });
        (attempt, self.drain_load(gate))
    }

    pub fn launch_mount_load(attempt: AdmittedDraftLoad) {
        if let Some(rt) = attempt.runtime {
            rt.spawn(async move {
                let result = attempt.backend.load_draft(&attempt.document_id).await;
                if let Ok(mut slot) = attempt.cell.lock() {
                    *slot = Some(DraftLoadDelivery { admission: attempt.admission, result });
                }
            });
        }
    }

    /// Drain a completed load result (called each frame). If a draft exists, its `base_doc_version`
    /// matches the load's `current_doc_version`, and it carries content, enter `Available` (banner
    /// shows). Otherwise `None`. A failure is swallowed to `None` (no draft offered, no crash).
    /// Returns `true` when a draft became available this frame.
    pub fn drain_load(&mut self, gate: &mut DocumentSaveGate<'_>) -> bool {
        let Some(delivered) = self.load_cell.lock().ok().and_then(|mut s| s.take()) else {
            return false;
        };
        if !self.owner_matches(gate) || self.pending_load.as_ref() != Some(&delivered.admission)
            || gate.document_identity().as_ref() != Some(&delivered.admission.identity)
        {
            return false;
        }
        self.pending_load = None;
        if gate.current_context() != Some(delivered.admission.context)
            || gate.known_server_version() > delivered.admission.base_doc_version
            || self.dirty_since.is_some()
            || gate.is_dirty()
        {
            if matches!(self.state, DraftState::Checking) {
                self.state = DraftState::None;
            }
            return false;
        }
        self.recovery_loaded = delivered.result.as_ref()
            .is_ok_and(|load| load.current_doc_version == delivered.admission.base_doc_version);
        match delivered.result {
            Ok(load) => match load.draft {
                Some(draft)
                    // The draft must be based on the SAME server version we loaded, and carry content.
                    if draft.base_doc_version == load.current_doc_version
                        && load.current_doc_version == delivered.admission.base_doc_version
                        && draft.content_json.is_some() =>
                {
                    self.state = DraftState::Available {
                        draft: Box::new(draft),
                        shown: true,
                    };
                    true
                }
                _ => {
                    self.state = DraftState::None;
                    false
                }
            },
            Err(_) => {
                self.state = DraftState::None;
                false
            }
        }
    }

    /// Mark the document dirty (an edit happened). Starts the debounce window on the FIRST dirty
    /// change since the last upsert/clear; subsequent dirty marks within the window do not reset it
    /// (so continuous typing still upserts every ~5s, matching the React debounce).
    pub fn mark_dirty(&mut self, now: Instant) {
        if self.dirty_since.is_none() {
            self.dirty_since = Some(now);
        }
    }

    /// True when the debounce window has elapsed and a draft upsert is due.
    pub fn upsert_due(&self, now: Instant) -> bool {
        match self.dirty_since {
            Some(since) => now.duration_since(since) >= DRAFT_DEBOUNCE,
            None => false,
        }
    }

    /// Fire the debounced draft upsert for `content_json` IF due AND no canonical save is in flight
    /// (`save_in_flight` — MC-002 / RISK-2: a stale-base draft must never race a save). Computes
    /// `base_content_sha256` as the canonical hash of the BASE server content (set on load),
    /// records the request (test seam), spawns the PUT, and resets the debounce window. Returns
    /// `true` when an upsert was dispatched.
    pub fn maybe_upsert(
        &mut self,
        content_json: JsonValue,
        now: Instant,
        save_in_flight: bool,
    ) -> bool {
        if save_in_flight {
            return false; // MC-002: never upsert a draft during a canonical save.
        }
        if !self.upsert_due(now) {
            return false;
        }
        self.send_upsert(content_json);
        true
    }

    /// An edit still waits for the debounce.
    pub fn has_waiting_edit(&self) -> bool {
        self.dirty_since.is_some()
    }

    /// Send the draft now, without the debounce: the note, its workspace or the app is being left. The
    /// returned task ends when the answer is there. A canonical save that is on its way may win: it deletes
    /// a draft that came before it, and one that comes after it is stored but, with its old base version,
    /// not offered again.
    pub fn send_upsert(&mut self, content_json: JsonValue) -> Option<tokio::task::JoinHandle<()>> {
        let request = DraftUpsertRequest {
            base_doc_version: self.base_doc_version,
            base_content_sha256: self.base_content_sha256.clone(),
            content_json: content_json.clone(),
        };
        self.last_upsert = Some(request.clone());
        let write = DraftWrite::admit(&self.writes, false);
        self.dirty_since = None; // reset the window; the next dirty change starts a fresh one.
        self.runtime.as_ref().map(|rt| {
            let backend = Arc::clone(&self.backend);
            let document_id = self.document_id.clone();
            rt.spawn(async move {
                let result = backend
                    .upsert_draft(
                        &document_id,
                        request.base_doc_version,
                        request.base_content_sha256,
                        request.content_json,
                    )
                    .await;
                write.complete(result);
            })
        })
    }

    /// Rebase after every confirmed same-binding save. Only an exact-current edit resets recovery
    /// state and admits DELETE; an older saved edit preserves the newer dirty draft and debounce.
    pub fn prepare_clear_after_save(
        &mut self,
        saved: &DocumentSaveSnapshot,
        new_doc_version: u64,
        gate: &mut DocumentSaveGate<'_>,
    ) -> Option<DraftCleanupAction> {
        let current = gate.current_context()?;
        let submitted = saved.context();
        if !self.owner_matches(gate)
            || current.document_incarnation != submitted.document_incarnation
            || current.context_generation != submitted.context_generation
            || submitted.edit_revision > current.edit_revision
            || gate.document_identity().as_ref() != Some(saved.document_identity())
            || saved.document_identity().document_id() != self.document_id
            || new_doc_version < gate.known_server_version()
            || new_doc_version < self.base_doc_version
        {
            return None;
        }
        self.base_doc_version = new_doc_version;
        self.base_content_sha256 = canonical_content_sha256(saved.content_json());
        if submitted != current {
            return None;
        }
        self.dirty_since = None;
        self.state = DraftState::None;
        self.pending_load = None;
        self.queued_reopen = None;
        Some(self.cleanup_action())
    }

    /// Return the recovery content without clearing the durable draft. The host dismisses the
    /// banner only after applying the content; successful save or explicit Discard clears it.
    pub fn restore_draft(&self) -> Option<JsonValue> {
        let DraftState::Available { draft, .. } = &self.state else {
            return None;
        };
        draft.content_json.clone()
    }

    /// "Discard": clear the server draft and transition to `Discarded` (the banner is gone, the
    /// live doc keeps the server content).
    pub fn discard_draft(&mut self) {
        self.state = DraftState::Discarded;
        self.spawn_clear();
    }

    /// Dismiss the recovery banner WITHOUT discarding (the operator ignores it; the draft stays on
    /// the server for a later session). Only meaningful in `Available`.
    pub fn dismiss_banner(&mut self) {
        if let DraftState::Available { draft, .. } = &self.state {
            self.state = DraftState::Available {
                draft: draft.clone(),
                shown: false,
            };
        }
    }

    /// True when the recovery banner should render (a draft is available AND not dismissed).
    pub fn banner_visible(&self) -> bool {
        matches!(self.state, DraftState::Available { shown: true, .. })
    }

    /// Spawn the `DELETE /draft` clear (off-thread; no result needed by the UI). No-op headless.
    fn spawn_clear(&self) {
        Self::launch_clear(self.cleanup_action());
    }

    fn cleanup_action(&self) -> DraftCleanupAction {
        DraftCleanupAction {
            write: DraftWrite::admit(&self.writes, true),
            backend: Arc::clone(&self.backend),
            runtime: self.runtime.clone(),
            document_id: self.document_id.clone(),
        }
    }

    pub fn launch_clear(action: DraftCleanupAction) {
        if let Some(rt) = action.runtime {
            rt.spawn(async move {
                let result = action.backend.clear_draft(&action.document_id).await;
                action.write.complete(result);
            });
        }
    }

    /// Final owner release requires actual completed writes, not just a hidden recovery banner.
    pub fn release_ready(&self) -> bool {
        let writes = self.writes.lock().unwrap_or_else(|error| error.into_inner());
        self.queued_reopen.is_none() && self.pending_load.is_none() && self.dirty_since.is_none()
            && matches!(&self.state, DraftState::None | DraftState::Discarded)
            && (self.recovery_loaded || writes.confirmed_clear)
            && writes.pending.is_empty() && !writes.unresolved
    }

    /// The document id (for tests).
    pub fn document_id(&self) -> &str {
        &self.document_id
    }

    /// TEST SEAM: stage a load result as if `GET /draft` resolved (headless). The next
    /// [`Self::drain_load`] applies it.
    pub fn deliver_load_for_test(
        &mut self,
        gate: &mut DocumentSaveGate<'_>,
        result: Result<RichDocumentDraftLoad, DraftError>,
    ) {
        let Some(attempt) = self.prepare_check_on_mount(gate) else { return };
        if let Ok(mut slot) = self.load_cell.lock() {
            *slot = Some(DraftLoadDelivery { admission: attempt.admission, result });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A mock backend that records upsert/clear calls (so a test asserts the dispatched body). The
    /// futures resolve immediately; in headless tests we never run them (no runtime), but the
    /// recorded `last_upsert` on the manager proves the request shape.
    struct MockDraftBackend {
        load: Mutex<Option<Result<RichDocumentDraftLoad, DraftError>>>,
        load_calls: std::sync::atomic::AtomicUsize,
        clear_calls: std::sync::atomic::AtomicUsize,
    }
    impl MockDraftBackend {
        fn new(load: Result<RichDocumentDraftLoad, DraftError>) -> Self {
            Self {
                load: Mutex::new(Some(load)),
                load_calls: std::sync::atomic::AtomicUsize::new(0),
                clear_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }
    impl DraftBackend for MockDraftBackend {
        fn load_draft(&self, _id: &str) -> DraftLoadFuture {
            self.load_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let staged = self.load.lock().unwrap().clone();
            Box::pin(
                async move { staged.unwrap_or(Err(DraftError::Network("no staged load".into()))) },
            )
        }
        fn upsert_draft(&self, _id: &str, _v: u64, _h: String, _c: JsonValue) -> DraftWriteFuture {
            Box::pin(async { Ok(()) })
        }
        fn clear_draft(&self, _id: &str) -> DraftWriteFuture {
            self.clear_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn base_content() -> JsonValue {
        json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"server"}]}]})
    }

    fn mgr() -> DraftManager {
        let backend = Arc::new(MockDraftBackend::new(Ok(RichDocumentDraftLoad {
            current_doc_version: 3,
            draft: None,
        })));
        DraftManager::new(backend, None, "DOC-1", 3, &base_content())
    }

    fn owner(content: &JsonValue) -> crate::rich_editor::document_owner::DocumentEditOwner {
        let document = crate::rich_editor::document_model::doc_json::from_json_value(content).unwrap();
        let owner = crate::rich_editor::document_owner::DocumentEditOwner::new(document);
        owner.bind_context("workspace-test", "DOC-1", "http://test", None, None).unwrap();
        owner
    }

    fn reopen_managers() -> (
        crate::rich_editor::document_owner::DocumentEditOwner,
        super::super::save_manager::SaveManager,
        DraftManager,
    ) {
        use super::super::save_manager::{ReqwestSaveBackend, SaveManager};
        let owner = owner(&base_content());
        let mut save = SaveManager::new(Arc::new(ReqwestSaveBackend::new("http://test")), None, "DOC-1", 3);
        let mut draft = mgr();
        owner.with_save_gate(|gate| {
            let context = gate.current_context().unwrap();
            gate.observe_server_version(context, 3).unwrap();
            assert!(save.bind_owner(gate) && draft.bind_owner(gate));
            assert!(!gate.is_dirty());
        });
        (owner, save, draft)
    }

    #[test]
    fn draft_reopen_waits_for_a_clean_save_before_launch() {
        use super::super::save_manager::SaveError;
        let (owner, mut save, mut draft) = reopen_managers();
        let snapshot = owner.save_snapshot().unwrap();
        owner.with_save_gate(|gate| {
            assert!(save.request_save(snapshot, gate).is_some());
            assert!(!gate.is_dirty() && save.is_saving());
            draft.queue_reopen_check(gate.current_context().unwrap(), 3);
            assert!(draft.poll_recovery(gate, Some(&save)).0.is_none());
            save.deliver_for_test(Err(SaveError::SchemaRejected("rejected".into())));
            assert!(save.drain(gate).outcome.is_some());
            assert!(draft.poll_recovery(gate, Some(&save)).0.is_some());
        });
    }

    #[test]
    fn draft_reopen_holds_a_precommit_reply_until_clean_save_settles() {
        use super::super::save_manager::SaveOutcome;
        let (owner, mut save, mut draft) = reopen_managers();
        let snapshot = owner.save_snapshot().unwrap();
        owner.with_save_gate(|gate| {
            draft.queue_reopen_check(gate.current_context().unwrap(), 3);
            let load = draft.poll_recovery(gate, Some(&save)).0.unwrap();
            assert!(save.request_save(snapshot, gate).is_some());
            *load.cell.lock().unwrap() = Some(DraftLoadDelivery {
                admission: load.admission,
                result: Ok(serde_json::from_value(json!({
                    "current_doc_version": 3,
                    "draft": {"base_doc_version": 3, "base_content_sha256": "base",
                        "draft_content_sha256": "draft", "content_json": base_content()}
                })).unwrap()),
            });
            assert!(!draft.poll_recovery(gate, Some(&save)).1);
            assert!(load.cell.lock().unwrap().is_some() && !draft.banner_visible());
            save.deliver_for_test(Ok(serde_json::from_value(json!({
                "document": {"rich_document_id": "DOC-1", "doc_version": 4},
                "backlinks_persisted": 0
            })).unwrap()));
            let Some(SaveOutcome::Saved { saved_snapshot, doc_version, .. }) = save.drain(gate).outcome
                else { panic!("expected successful save") };
            assert!(draft.prepare_clear_after_save(&saved_snapshot, doc_version, gate).is_some());
            assert!(!draft.poll_recovery(gate, Some(&save)).1);
            assert!(!draft.banner_visible());
        });
    }

    #[test]
    fn draft_reopen_keep_server_retires_old_reply_and_checks_the_accepted_base() {
        use super::super::save_manager::{SaveError, SaveOutcome};
        let (owner, mut save, mut draft) = reopen_managers();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        draft.runtime = Some(runtime.handle().clone());
        let snapshot = owner.save_snapshot().unwrap();
        let old = owner.with_save_gate(|gate| {
            draft.queue_reopen_check(gate.current_context().unwrap(), 3);
            let old = draft.poll_recovery(gate, Some(&save)).0.unwrap();
            assert!(matches!(draft.state, DraftState::Checking));
            assert!(save.request_save(snapshot, gate).is_some());
            old
        });
        let local = serde_json::json!({"type":"doc","content":[{"type":"paragraph",
            "content":[{"type":"text","text":"local edit before the conflict reply"}]}]});
        owner.edit(owner.current_context().unwrap(), |doc, _| {
            *doc = crate::rich_editor::document_model::doc_json::from_json_value(&local).unwrap();
            Ok::<_, ()>(())
        }).unwrap();
        draft.mark_dirty(Instant::now());
        owner.with_save_gate(|gate| {
            assert!(gate.is_dirty());
            let server = serde_json::from_value(json!({
                "rich_document_id": "DOC-1", "doc_version": 4, "content_json": base_content()
            })).unwrap();
            save.deliver_for_test(Err(SaveError::VersionConflict(Box::new(server))));
            assert!(matches!(save.drain(gate).outcome, Some(SaveOutcome::Conflict { .. })));
            let stale = || DraftLoadDelivery {
                admission: old.admission.clone(),
                result: Ok(serde_json::from_value(json!({
                    "current_doc_version": 3,
                    "draft": {"base_doc_version": 3, "draft_content_json": base_content()}
                })).unwrap()),
            };
            *old.cell.lock().unwrap() = Some(stale());
            assert!(!draft.poll_recovery(gate, Some(&save)).1);
            let accepted = save.keep_server(gate).unwrap();
            draft.recheck_after_keep_server(&accepted, gate);
            assert!(!gate.is_dirty());
            assert!(!draft.maybe_upsert(accepted, Instant::now() + DRAFT_DEBOUNCE, false));
            assert!(!draft.drain_load(gate));
            assert!(draft.pending_load.is_none() && matches!(draft.state, DraftState::None));
            assert!(!draft.release_ready());

            let fresh = draft.poll_recovery(gate, Some(&save)).0.unwrap();
            assert_eq!(fresh.admission.base_doc_version, 4);
            *old.cell.lock().unwrap() = Some(stale());
            assert!(!draft.poll_recovery(gate, Some(&save)).1);
            assert!(draft.pending_load.as_ref() == Some(&fresh.admission));
            *fresh.cell.lock().unwrap() = Some(DraftLoadDelivery {
                admission: fresh.admission,
                result: Ok(RichDocumentDraftLoad { current_doc_version: 3, draft: None }),
            });
            assert!(!draft.poll_recovery(gate, Some(&save)).1);
            assert!(!draft.release_ready(), "a v3 envelope cannot prove recovery for v4");
            draft.queue_reopen_check(gate.current_context().unwrap(), 4);
            let current = draft.poll_recovery(gate, Some(&save)).0.unwrap();
            *current.cell.lock().unwrap() = Some(DraftLoadDelivery {
                admission: current.admission,
                result: Ok(RichDocumentDraftLoad { current_doc_version: 4, draft: None }),
            });
            assert!(!draft.poll_recovery(gate, Some(&save)).1);
            assert!(!draft.banner_visible() && draft.release_ready());
        });
    }

    #[test]
    fn draft_load_with_matching_base_version_sets_available() {
        // AC: a loadRichDocumentDraft response containing a draft sets DraftState::Available.
        let mut m = mgr();
        let draft = RichDocumentDraft {
            base_doc_version: 3,
            base_content_sha256: canonical_content_sha256(&base_content()),
            draft_content_sha256: "deadbeef".into(),
            content_json: Some(
                json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"draft text"}]}]}),
            ),
        };
        let owner = owner(&base_content());
        assert!(owner.with_save_gate(|gate| m.bind_owner(gate)));
        owner.with_save_gate(|gate| m.deliver_load_for_test(gate, Ok(RichDocumentDraftLoad {
            current_doc_version: 3,
            draft: Some(draft),
        })));
        assert!(owner.with_save_gate(|gate| m.drain_load(gate)), "a matching draft becomes Available");
        assert!(m.banner_visible(), "the recovery banner shows");
        assert!(matches!(m.state, DraftState::Available { shown: true, .. }));
    }

    #[test]
    fn canonical_draft_payload_and_legacy_alias_reach_recovery_and_restore() {
        let content = json!({"type":"doc","content":[{"type":"paragraph",
            "content":[{"type":"text","text":"recovered draft"}]}]});
        for content_field in ["draft_content_json", "content_json"] {
            let mut row = json!({"rich_document_id":"DOC-1","workspace_id":"workspace-test",
                "base_doc_version":3,"base_content_sha256":canonical_content_sha256(&base_content()),
                "draft_content_sha256":canonical_content_sha256(&content)});
            row[content_field] = content.clone();
            let draft: RichDocumentDraft = serde_json::from_value(row).unwrap();
            let mut manager = mgr();
            let owner = owner(&base_content());
            assert!(owner.with_save_gate(|gate| manager.bind_owner(gate)));
            owner.with_save_gate(|gate| manager.deliver_load_for_test(gate, Ok(RichDocumentDraftLoad {
                current_doc_version: 3, draft: Some(draft),
            })));
            assert!(owner.with_save_gate(|gate| manager.drain_load(gate)));
            assert!(manager.banner_visible());
            assert_eq!(manager.restore_draft(), Some(content.clone()));
            assert!(manager.banner_visible(), "reading content does not confirm restore");
            manager.dismiss_banner();
            assert!(matches!(manager.state, DraftState::Available { shown: false, .. }));
        }
        assert!(serde_json::from_value::<RichDocumentDraft>(json!({
            "draft_content_json":content, "content_json":{"different":true},
        })).is_err());
    }

    #[test]
    fn draft_load_with_stale_base_version_is_ignored() {
        // A draft based on an older version than the loaded current_doc_version is NOT offered.
        let mut m = mgr();
        let draft = RichDocumentDraft {
            base_doc_version: 2, // stale: server is now at 3
            base_content_sha256: "x".into(),
            draft_content_sha256: "y".into(),
            content_json: Some(json!({"type":"doc","content":[]})),
        };
        let owner = owner(&base_content());
        assert!(owner.with_save_gate(|gate| m.bind_owner(gate)));
        owner.with_save_gate(|gate| m.deliver_load_for_test(gate, Ok(RichDocumentDraftLoad {
            current_doc_version: 3,
            draft: Some(draft),
        })));
        assert!(!owner.with_save_gate(|gate| m.drain_load(gate)));
        assert_eq!(m.state, DraftState::None);
    }

    #[test]
    fn restore_draft_keeps_recovery_and_does_not_admit_clear() {
        // AC: Restore draft loads the draft content into the DocModel.
        let mut m = mgr();
        let draft_content = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"restored"}]}]});
        m.state = DraftState::Available {
            draft: Box::new(RichDocumentDraft {
                base_doc_version: 3,
                base_content_sha256: "a".into(),
                draft_content_sha256: "b".into(),
                content_json: Some(draft_content.clone()),
            }),
            shown: true,
        };
        let restored = m
            .restore_draft()
            .expect("restore returns the draft content");
        assert_eq!(restored, draft_content);
        assert!(m.banner_visible(), "content extraction is not successful application");
        assert!(m.writes.lock().unwrap().pending.is_empty(), "restore must not admit DELETE");
        m.dismiss_banner();
        assert!(!m.banner_visible());
        assert_eq!(m.restore_draft(), Some(draft_content), "the recovery copy is retained");
        assert!(!m.release_ready(), "dismissing recovery is not durable draft clearance");
        let writes = m.writes.lock().unwrap();
        assert!(writes.pending.is_empty());
        assert!(!writes.confirmed_clear);
        assert!(!writes.unresolved);
    }

    #[test]
    fn restore_without_content_keeps_the_recovery_banner() {
        let mut m = mgr();
        m.state = DraftState::Available {
            draft: Box::new(RichDocumentDraft {
                base_doc_version: 3,
                base_content_sha256: "a".into(),
                draft_content_sha256: "b".into(),
                content_json: None,
            }),
            shown: true,
        };
        assert_eq!(m.restore_draft(), None);
        assert!(m.banner_visible());
        assert!(m.writes.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn discard_sets_discarded_state() {
        // AC: Discard sets DraftState::Discarded (and would DELETE the draft on a live backend).
        let mut m = mgr();
        m.state = DraftState::Available {
            draft: Box::new(RichDocumentDraft {
                base_doc_version: 3,
                base_content_sha256: "a".into(),
                draft_content_sha256: "b".into(),
                content_json: Some(json!({})),
            }),
            shown: true,
        };
        m.discard_draft();
        assert_eq!(m.state, DraftState::Discarded);
        assert!(!m.banner_visible());
    }

    #[test]
    fn upsert_fires_after_5s_and_sha_matches_canonical_hash() {
        // AC: draft upsert fires after 5s of dirty state; the SHA256 in the request body matches the
        // canonical hash of the base content (MC-005). Mock clock — no thread::sleep.
        let mut m = mgr();
        let t0 = Instant::now();
        m.mark_dirty(t0);
        // Not yet due at 4.9s.
        assert!(!m.maybe_upsert(
            json!({"type":"doc","content":[]}),
            t0 + Duration::from_millis(4900),
            false
        ));
        assert!(m.last_upsert.is_none());
        // Due at exactly 5s.
        let content = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"edit"}]}]});
        let fired = m.maybe_upsert(content.clone(), t0 + Duration::from_secs(5), false);
        assert!(fired, "the upsert fires at the 5s debounce boundary");
        let req = m.last_upsert.clone().expect("an upsert was recorded");
        assert_eq!(req.base_doc_version, 3);
        assert_eq!(req.content_json, content);
        // The exact assertion: base_content_sha256 == the canonical hash of the base content.
        assert_eq!(
            req.base_content_sha256,
            canonical_content_sha256(&base_content())
        );
    }

    #[test]
    fn upsert_blocked_while_save_in_flight() {
        // MC-002 / RISK-2: a draft upsert never fires while a canonical save is in flight, even if
        // the debounce is due (a stale-base draft must not race a save).
        let mut m = mgr();
        let t0 = Instant::now();
        m.mark_dirty(t0);
        let fired = m.maybe_upsert(
            json!({}),
            t0 + Duration::from_secs(10),
            /* save_in_flight */ true,
        );
        assert!(!fired, "no draft upsert while a save is in flight");
        assert!(m.last_upsert.is_none());
    }

    #[test]
    fn clear_after_save_rebases_and_resets_debounce() {
        let mut m = mgr();
        m.mark_dirty(Instant::now());
        let saved = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"saved"}]}]});
        let owner = owner(&saved);
        assert!(owner.with_save_gate(|gate| m.bind_owner(gate)));
        let snapshot = owner.save_snapshot().unwrap();
        let action = owner.with_save_gate(|gate| m.prepare_clear_after_save(&snapshot, 4, gate))
            .expect("matching saved snapshot admits deferred cleanup");
        DraftManager::launch_clear(action);
        assert_eq!(m.base_doc_version, 4, "re-based on the new server version");
        assert_eq!(m.base_content_sha256, canonical_content_sha256(&saved));
        assert!(
            !m.upsert_due(Instant::now() + Duration::from_secs(10)),
            "debounce reset"
        );
        assert_eq!(m.state, DraftState::None);
    }

    #[test]
    fn admitted_draft_io_starts_only_after_the_gate_is_released() {
        use std::sync::atomic::Ordering;
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let backend = Arc::new(MockDraftBackend::new(Ok(RichDocumentDraftLoad {
            current_doc_version: 3,
            draft: None,
        })));
        let mut manager = DraftManager::new(
            backend.clone(), Some(runtime.handle().clone()), "DOC-1", 3, &base_content(),
        );
        let owner = owner(&base_content());
        assert!(owner.with_save_gate(|gate| manager.bind_owner(gate)));
        let load = owner.with_save_gate(|gate| {
            let load = manager.prepare_check_on_mount(gate).unwrap();
            assert_eq!(backend.load_calls.load(Ordering::SeqCst), 0);
            load
        });
        DraftManager::launch_mount_load(load);
        runtime.block_on(async { tokio::task::yield_now().await });
        assert_eq!(backend.load_calls.load(Ordering::SeqCst), 1);

        let snapshot = owner.save_snapshot().unwrap();
        let cleanup = owner.with_save_gate(|gate| {
            let cleanup = manager.prepare_clear_after_save(&snapshot, 4, gate).unwrap();
            assert_eq!(backend.clear_calls.load(Ordering::SeqCst), 0);
            cleanup
        });
        DraftManager::launch_clear(cleanup);
        runtime.block_on(async { tokio::task::yield_now().await });
        assert_eq!(backend.clear_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn saved_snapshot_cannot_clear_newer_dirty_edits_or_a_reopened_owner() {
        let mut manager = mgr();
        let owner = owner(&base_content());
        assert!(owner.with_save_gate(|gate| manager.bind_owner(gate)));
        let saved = owner.save_snapshot().unwrap();
        let edited = crate::rich_editor::document_model::doc_json::from_json_value(
            &json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"newer"}]}]}),
        ).unwrap();
        owner.edit(owner.current_context().unwrap(), |document, _| {
            *document = edited;
            Ok::<_, ()>(())
        }).unwrap();
        let now = Instant::now();
        manager.mark_dirty(now);
        manager.state = DraftState::Available {
            draft: Box::new(RichDocumentDraft {
                base_doc_version: 3,
                base_content_sha256: canonical_content_sha256(saved.content_json()),
                draft_content_sha256: "retained-draft".to_owned(),
                content_json: Some(owner.save_snapshot().unwrap().content_json().clone()),
            }),
            shown: false,
        };
        let recovery_before = manager.state.clone();
        assert!(owner.with_save_gate(|gate| manager.prepare_clear_after_save(&saved, 4, gate)).is_none());
        assert_eq!(manager.state, recovery_before);
        assert_eq!(manager.base_doc_version, 4, "an older confirmed save advances the draft base");
        assert_eq!(manager.base_content_sha256, canonical_content_sha256(saved.content_json()));
        assert!(manager.upsert_due(now + DRAFT_DEBOUNCE));
        let reopened = self::owner(&base_content());
        assert!(reopened.with_save_gate(|gate| manager.prepare_clear_after_save(&saved, 4, gate)).is_none());
        assert!(manager.upsert_due(now + DRAFT_DEBOUNCE));
        let newer = owner.save_snapshot().unwrap().content_json().clone();
        assert!(manager.maybe_upsert(newer.clone(), now + DRAFT_DEBOUNCE, false));
        let request = manager.last_upsert.as_ref().unwrap();
        assert_eq!(request.base_doc_version, 4);
        assert_eq!(request.base_content_sha256, canonical_content_sha256(saved.content_json()));
        assert_eq!(request.content_json, newer, "the newer edit remains the draft payload");
    }

    #[test]
    fn mounted_draft_delivery_cannot_cross_a_context_change() {
        let mut manager = mgr();
        let owner = owner(&base_content());
        assert!(owner.with_save_gate(|gate| manager.bind_owner(gate)));
        owner.with_save_gate(|gate| manager.deliver_load_for_test(gate, Ok(RichDocumentDraftLoad {
            current_doc_version: 3,
            draft: Some(RichDocumentDraft {
                base_doc_version: 3,
                base_content_sha256: canonical_content_sha256(&base_content()),
                draft_content_sha256: "draft".to_owned(),
                content_json: Some(base_content()),
            }),
        })));
        owner.bind_context("workspace-test", "DOC-1", "http://reconnected", None, None).unwrap();
        assert!(!owner.with_save_gate(|gate| manager.drain_load(gate)));
        assert_eq!(manager.state, DraftState::None);
    }
}

#[cfg(test)]
mod write_settlement_tests {
    use super::*;
    use tokio::sync::{mpsc, oneshot};

    struct ControlledWrites {
        calls: mpsc::UnboundedSender<oneshot::Sender<Result<(), DraftError>>>,
    }

    impl ControlledWrites {
        fn request(&self) -> DraftWriteFuture {
            let calls = self.calls.clone();
            Box::pin(async move {
                let (complete, response) = oneshot::channel();
                calls.send(complete).map_err(|_| DraftError::Network("test closed".into()))?;
                response.await.map_err(|_| DraftError::Network("response lost".into()))?
            })
        }
    }

    impl DraftBackend for ControlledWrites {
        fn load_draft(&self, _: &str) -> DraftLoadFuture {
            Box::pin(async { Ok(RichDocumentDraftLoad { current_doc_version: 1, draft: None }) })
        }
        fn upsert_draft(&self, _: &str, _: u64, _: String, _: JsonValue) -> DraftWriteFuture {
            self.request()
        }
        fn clear_draft(&self, _: &str) -> DraftWriteFuture { self.request() }
    }

    fn manager() -> (DraftManager, mpsc::UnboundedReceiver<oneshot::Sender<Result<(), DraftError>>>) {
        let (calls, receive) = mpsc::unbounded_channel();
        (DraftManager::new(Arc::new(ControlledWrites { calls }),
            Some(tokio::runtime::Handle::current()), "note", 1, &serde_json::json!({})), receive)
    }

    async fn next_write(calls: &mut mpsc::UnboundedReceiver<oneshot::Sender<Result<(), DraftError>>>)
        -> oneshot::Sender<Result<(), DraftError>> {
        tokio::time::timeout(Duration::from_secs(1), calls.recv()).await
            .expect("draft write was not launched").expect("draft backend stopped")
    }

    async fn writes_finished(manager: &DraftManager) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !manager.writes.lock().unwrap().pending.is_empty() {
                tokio::task::yield_now().await;
            }
        }).await.expect("draft backend completion was not consumed");
    }

    #[tokio::test]
    async fn final_owner_waits_for_the_actual_successful_clear_response() {
        let (manager, mut calls) = manager();
        let action = manager.cleanup_action();
        assert!(!manager.release_ready(), "admitted DELETE has not completed");
        DraftManager::launch_clear(action);
        let response = next_write(&mut calls).await;
        assert!(!manager.release_ready());
        response.send(Ok(())).unwrap();
        writes_finished(&manager).await;
        assert!(manager.release_ready());
    }

    #[tokio::test]
    async fn overlapping_upsert_and_clear_retain_the_owner_after_later_success() {
        let (mut manager, mut calls) = manager();
        let now = Instant::now();
        manager.mark_dirty(now - DRAFT_DEBOUNCE);
        assert!(manager.maybe_upsert(serde_json::json!({}), now, false));
        let upsert = next_write(&mut calls).await;
        DraftManager::launch_clear(manager.cleanup_action());
        let clear = next_write(&mut calls).await;
        clear.send(Ok(())).unwrap();
        upsert.send(Ok(())).unwrap();
        writes_finished(&manager).await;
        assert!(!manager.release_ready(), "completion order does not prove draft deletion");
        DraftManager::launch_clear(manager.cleanup_action());
        next_write(&mut calls).await.send(Ok(())).unwrap();
        writes_finished(&manager).await;
        assert!(!manager.release_ready(), "a later success cannot erase uncertain ordering");
    }

    #[tokio::test]
    async fn an_unlaunched_cleanup_action_does_not_become_a_success() {
        let (manager, mut calls) = manager();
        drop(manager.cleanup_action());
        assert!(!manager.release_ready());
        assert!(calls.try_recv().is_err());
        DraftManager::launch_clear(manager.cleanup_action());
        next_write(&mut calls).await.send(Ok(())).unwrap();
        writes_finished(&manager).await;
        assert!(!manager.release_ready(), "abandoned admission remains unresolved");
    }

    #[tokio::test]
    async fn lost_write_response_cannot_be_erased_by_a_later_delete_response() {
        let (manager, mut calls) = manager();
        DraftManager::launch_clear(manager.cleanup_action());
        next_write(&mut calls).await.send(Err(DraftError::Network("response lost".into()))).unwrap();
        writes_finished(&manager).await;
        assert!(!manager.release_ready());
        DraftManager::launch_clear(manager.cleanup_action());
        next_write(&mut calls).await.send(Ok(())).unwrap();
        writes_finished(&manager).await;
        assert!(!manager.release_ready(), "remote completion order is still unknown");
    }
}
