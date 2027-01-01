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

use handshake_rich_editor_drafts::DraftProgress;
pub use handshake_rich_editor_drafts::DRAFT_DEBOUNCE;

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
    progress: DraftProgress,
    writes: Arc<Mutex<DraftWrites>>,
    backend: Arc<dyn DraftBackend>,
    runtime: Option<tokio::runtime::Handle>,
    document_id: String,
    /// The recovery state (drives the banner).
    pub state: DraftState,
    /// The base content hash the next draft upsert reports — the canonical hash of the SERVER
    /// content the current edits forked from (NOT the draft content). Set on load.
    base_content_sha256: String,
    /// The base doc version the next draft upsert reports (the server version the edits forked
    /// from). Set on load; equals the save manager's `doc_version` at load time.
    base_doc_version: u64,
    /// The load-result delivery cell.
    load_cell: DraftLoadCell,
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
            progress: DraftProgress::default(),
            backend,
            runtime,
            document_id: document_id.into(),
            state: DraftState::None,
            base_content_sha256: canonical_content_sha256(base_content),
            base_doc_version,
            load_cell: Arc::new(Mutex::new(None)),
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
            || self.progress.has_waiting_edit()
            || gate.is_dirty()
            || gate.known_server_version() > self.base_doc_version
        {
            return None;
        }
        let request_id = self.progress.next_load_request()?;
        let admission = DraftLoadAdmission {
            request_id,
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
        self.progress.keep_server();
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
            || self.progress.has_waiting_edit()
            || gate.is_dirty()
        {
            if matches!(self.state, DraftState::Checking) {
                self.state = DraftState::None;
            }
            return false;
        }
        let offer = self.progress.finish_load(
            delivered.admission.base_doc_version,
            delivered.result.ok().map(|load| (load.current_doc_version, load.draft)),
            |draft| (draft.base_doc_version, draft.content_json.is_some()),
        );
        if let Some(draft) = offer {
            self.state = DraftState::Available { draft: Box::new(draft), shown: true };
            true
        } else {
            self.state = DraftState::None;
            false
        }
    }

    /// Mark the document dirty (an edit happened). Starts the debounce window on the FIRST dirty
    /// change since the last upsert/clear; subsequent dirty marks within the window do not reset it
    /// (so continuous typing still upserts every ~5s, matching the React debounce).
    pub fn mark_dirty(&mut self, now: Instant) {
        self.progress.mark_dirty(now);
    }

    /// True when the debounce window has elapsed and a draft upsert is due.
    pub fn upsert_due(&self, now: Instant) -> bool {
        self.progress.upsert_due(now)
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
        if !self.progress.may_upsert(now, save_in_flight) {
            return false;
        }
        self.send_upsert(content_json);
        true
    }

    /// An edit still waits for the debounce.
    pub fn has_waiting_edit(&self) -> bool {
        self.progress.has_waiting_edit()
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
        self.progress.reset_debounce();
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
        self.progress.reset_debounce();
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
        self.queued_reopen.is_none() && self.pending_load.is_none()
            && matches!(&self.state, DraftState::None | DraftState::Discarded)
            && self.progress.release_ready(writes.confirmed_clear, !writes.pending.is_empty(), writes.unresolved)
    }

    /// The document id (for tests).
    pub fn document_id(&self) -> &str {
        &self.document_id
    }
}
