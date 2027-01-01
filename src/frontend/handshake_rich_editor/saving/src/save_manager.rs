//! One save at a time of the newest text, with conflicts and unknown outcomes kept apart.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::Value as JsonValue;
use thiserror::Error;
use handshake_rich_editor_document_state::{DocumentIdentity, DocumentSaveGate, DocumentSaveSnapshot, EditorSaveContext};

/// The verified subset of the backend `RichDocument` the save flow consumes: the id, the monotonic
/// `doc_version` (the optimistic-concurrency token), and the `content_json` (so a "Keep server"
/// reload can rebuild the doc). `#[serde(default)]` on the optionals so a forward-compatible body
/// still deserializes.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RichDocLoad {
    /// The stable rich-document id.
    pub rich_document_id: String,
    /// The monotonic version (the next save's `expected_version`).
    #[serde(default)]
    pub doc_version: u64,
    /// The document title.
    #[serde(default)]
    pub title: String,
    /// The server's ProseMirror doc JSON (for a "Keep server" reload). `null` → empty doc.
    #[serde(default)]
    pub content_json: Option<JsonValue>,
    /// The server's `updated_at` (ISO-8601), surfaced after a save / in the conflict panel.
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// The result of a successful save (`PUT /save` 200): the updated document record. `doc_version`
/// here is the NEW version the editor adopts as its next `expected_version`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RichDocSaveResult {
    /// The updated document (carrying the new `doc_version` + `updated_at`).
    pub document: RichDocLoad,
    /// Number of backlinks persisted by the server's post-commit index pass.
    pub backlinks_persisted: usize,
    /// A recorded post-commit index failure. The document save is still canonical.
    pub backlinks_error: Option<String>,
    /// Why indexing was intentionally skipped, when applicable.
    pub backlinks_skipped_reason: Option<String>,
    /// Canonical EventLedger receipt returned by the knowledge-document save endpoint.
    #[serde(default)]
    pub save_receipt_event_id: Option<String>,
    /// Exact request identity that caused this receipt. Production transports populate it from the
    /// immutable headers sent on the successful request; test backends may leave it absent.
    #[serde(default)]
    pub attribution: Option<SaveAttribution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SaveAttribution {
    pub actor_id: String,
    pub actor_kind: String,
    pub kernel_task_run_id: String,
    pub session_run_id: String,
    pub correlation_id: Option<String>,
}

/// Why a save failed. A [`SaveError::VersionConflict`] carries the server document so the conflict
/// UI can show both versions (the contract's typed-variant set).
#[derive(Debug, Clone, PartialEq, Error)]
pub enum SaveError {
    /// HTTP 409: the `expected_version` did not match the server's current version. Carries the
    /// server document for the conflict panel.
    #[error("version conflict (server is ahead)")]
    VersionConflict(Box<RichDocLoad>),
    /// A transport failure can leave the canonical save outcome unknown; recovery precedes retry.
    #[error("network error: {0}")]
    Network(String),
    /// An HTTP failure or an unreadable success body; a 2xx parse error does not prove rejection.
    #[error("server error {0}: {1}")]
    Server(u16, String),
    /// The server rejected the content_json (e.g. malformed block tree) — a 400.
    #[error("schema rejected: {0}")]
    SchemaRejected(String),
}

/// A boxed future returned by [`SaveBackend`] (the MT-019 transport-trait shape).
pub type SaveFuture = Pin<Box<dyn Future<Output = Result<RichDocSaveResult, SaveError>> + Send>>;

pub type RecoveryLoadFuture = Pin<
    Box<
        dyn Future<
                Output = Result<
                    JsonValue,
                    SaveError,
                >,
            > + Send,
    >,
>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SaveDispatchStamp {
    pub owner: handshake_rich_editor_document_state::EditorSaveContext,
    pub save_id: u64,
}

impl SaveDispatchStamp {
    fn accepts_context(
        self,
        current: Option<handshake_rich_editor_document_state::EditorSaveContext>,
    ) -> bool {
        current.is_some_and(|current| {
            current.document_incarnation == self.owner.document_incarnation
                && current.context_generation == self.owner.context_generation
        })
    }
}

struct PendingSave {
    snapshot: handshake_rich_editor_document_state::DocumentSaveSnapshot,
    stamp: SaveDispatchStamp,
    expected_version: u64,
    workspace_id: String,
}

struct SaveDelivery {
    stamp: SaveDispatchStamp,
    result: Result<RichDocSaveResult, SaveError>,
}

pub struct AdmittedSaveAttempt {
    backend: Arc<dyn SaveBackend>,
    runtime: Option<tokio::runtime::Handle>,
    cell: Arc<Mutex<Option<SaveDelivery>>>,
    document_id: String,
    content_json: JsonValue,
    expected_version: u64,
    stamp: SaveDispatchStamp,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecoveryLoadStamp {
    recovery_id: u64,
    unknown_dispatch: SaveDispatchStamp,
    owner: handshake_rich_editor_document_state::EditorSaveContext,
    document_id: String,
    kind: RecoveryKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecoveryKind {
    UnknownOutcome,
    ConflictRefresh,
}

struct RecoveryDelivery {
    stamp: RecoveryLoadStamp,
    result: Result<JsonValue, SaveError>,
}

pub struct AdmittedRecoveryLoad {
    backend: Arc<dyn SaveBackend>,
    runtime: Option<tokio::runtime::Handle>,
    cell: Arc<Mutex<Option<RecoveryDelivery>>>,
    stamp: RecoveryLoadStamp,
}

fn decode_recovery_document(
    document: JsonValue,
    document_id: &str,
    known_version: u64,
) -> Result<RichDocLoad, SaveError> {
    let invalid = |detail: &str| SaveError::Server(200, format!("invalid recovery document: {detail}"));
    if document.get("rich_document_id").and_then(JsonValue::as_str) != Some(document_id) {
        return Err(invalid("document identity does not match the recovery target"));
    }
    let version = document
        .get("doc_version")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| invalid("an explicit nonnegative document version is required"))?;
    if version < known_version {
        return Err(invalid("document version is older than the confirmed version"));
    }
    let content = document
        .get("content_json")
        .ok_or_else(|| invalid("canonical content is missing"))?;
    handshake_rich_document_model::doc_json::from_json_value(content)
        .map_err(|_| invalid("canonical content is malformed"))?;
    serde_json::from_value(document).map_err(|error| invalid(&error.to_string()))
}

/// The async save transport. A `Send + Sync` trait so the production reqwest impl and the unit
/// mock are interchangeable; the manager spawns the returned future on the app runtime.
pub trait SaveBackend: Send + Sync {
    fn load_document(&self, document_id: &str) -> RecoveryLoadFuture;

    /// `PUT /knowledge/documents/{document_id}/save` with `{ content_json, expected_version }`.
    fn save_document(
        &self,
        document_id: &str,
        content_json: JsonValue,
        expected_version: u64,
    ) -> SaveFuture;
}

type SaveDeliveryCell = Arc<Mutex<Option<SaveDelivery>>>;

#[derive(Debug, Clone, PartialEq)]
pub enum SaveState {
    Idle,
    Saving { expected_version: u64 },
    Conflict { server: Box<RichDocLoad>, local_content: JsonValue },
    ConfirmKeepYours { server: Box<RichDocLoad>, local_content: JsonValue },
    Error(String),
}

pub struct SaveManager {
    backend: Arc<dyn SaveBackend>,
    runtime: Option<tokio::runtime::Handle>,
    document_id: String,
    pub doc_version: u64,
    pub dirty: bool,
    pub updated_at: Option<String>,
    pub last_save_receipt_event_id: Option<String>,
    pub last_save_attribution: Option<SaveAttribution>,
    pub state: SaveState,
    cell: SaveDeliveryCell,
    workspace_id: String,
    owner_binding: Option<(DocumentIdentity, EditorSaveContext)>,
    next_save_id: u64,
    active: Option<PendingSave>,
    queued: Option<DocumentSaveSnapshot>,
    recovery_snapshot: Option<PendingSave>,
    uncertain: bool,
    choice_context: Option<EditorSaveContext>,
    recovery_choice: bool,
    next_recovery_id: u64,
    recovery_active: Option<RecoveryLoadStamp>,
    recovery_cell: Arc<Mutex<Option<RecoveryDelivery>>>,
    recovery_local_snapshot: Option<DocumentSaveSnapshot>,
}

pub struct SaveTransition {
    pub outcome: Option<SaveOutcome>,
    pub next_attempt: Option<AdmittedSaveAttempt>,
}

impl SaveTransition {
    fn none() -> Self { Self { outcome: None, next_attempt: None } }
    fn outcome(outcome: SaveOutcome) -> Self {
        Self { outcome: Some(outcome), next_attempt: None }
    }
}

pub enum SaveOutcome {
    Saved {
        doc_version: u64,
        backlinks_persisted: usize,
        backlinks_warning: Option<String>,
        saved_content: JsonValue,
        saved_snapshot: DocumentSaveSnapshot,
        workspace_id: String,
        save_receipt_event_id: Option<String>,
        attribution: Option<SaveAttribution>,
        dispatch_stamp: SaveDispatchStamp,
        current_edit_saved: bool,
    },
    Conflict { dispatch_stamp: SaveDispatchStamp },
    Failed { error: SaveError, dispatch_stamp: SaveDispatchStamp, uncertain: bool },
    Stale { dispatch_stamp: SaveDispatchStamp },
}

impl std::fmt::Debug for SaveOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Saved { doc_version, dispatch_stamp, current_edit_saved, .. } =>
                f.debug_struct("Saved").field("doc_version", doc_version)
                    .field("dispatch_stamp", dispatch_stamp)
                    .field("current_edit_saved", current_edit_saved).finish_non_exhaustive(),
            Self::Conflict { dispatch_stamp } =>
                f.debug_struct("Conflict").field("dispatch_stamp", dispatch_stamp).finish(),
            Self::Failed { error, dispatch_stamp, uncertain } =>
                f.debug_struct("Failed").field("error", error)
                    .field("dispatch_stamp", dispatch_stamp).field("uncertain", uncertain).finish(),
            Self::Stale { dispatch_stamp } =>
                f.debug_struct("Stale").field("dispatch_stamp", dispatch_stamp).finish(),
        }
    }
}

#[derive(Debug)]
pub enum RecoveryOutcome {
    Ready { dispatch_stamp: SaveDispatchStamp, server_version: u64 },
    Failed(SaveError),
    Stale,
}

impl SaveManager {
    pub fn new(
        backend: Arc<dyn SaveBackend>,
        runtime: Option<tokio::runtime::Handle>,
        document_id: impl Into<String>,
        doc_version: u64,
    ) -> Self {
        Self {
            backend, runtime, document_id: document_id.into(), doc_version,
            dirty: false, updated_at: None, last_save_receipt_event_id: None,
            last_save_attribution: None, state: SaveState::Idle,
            cell: Arc::new(Mutex::new(None)), workspace_id: String::new(),
            owner_binding: None, next_save_id: 1, active: None, queued: None,
            recovery_snapshot: None, uncertain: false, choice_context: None,
            recovery_choice: false, next_recovery_id: 1, recovery_active: None,
            recovery_cell: Arc::new(Mutex::new(None)),
            recovery_local_snapshot: None,
        }
    }

    pub fn bind_owner(&mut self, gate: &mut DocumentSaveGate<'_>) -> bool {
        let (Some(identity), Some(context)) = (gate.document_identity(), gate.current_context()) else {
            return false;
        };
        if identity.document_id() != self.document_id { return false; }
        if let Some((bound, original)) = &self.owner_binding {
            return *bound == identity && same_binding(*original, context);
        }
        self.workspace_id = identity.workspace_id().to_owned();
        self.doc_version = self.doc_version.max(gate.known_server_version());
        self.dirty = gate.is_dirty();
        self.owner_binding = Some((identity, context));
        true
    }

    fn accepts_gate(&self, gate: &DocumentSaveGate<'_>) -> bool {
        match (&self.owner_binding, gate.document_identity(), gate.current_context()) {
            (Some((identity, context)), Some(live_identity), Some(current)) =>
                *identity == live_identity && same_binding(*context, current),
            _ => false,
        }
    }

    fn accepts_snapshot(&self, snapshot: &DocumentSaveSnapshot, gate: &DocumentSaveGate<'_>) -> bool {
        self.accepts_gate(gate)
            && gate.document_identity().as_ref() == Some(snapshot.document_identity())
            && gate.current_context().is_some_and(|current|
                same_binding(snapshot.context(), current)
                    && snapshot.context().edit_revision <= current.edit_revision)
    }

    pub fn is_saving(&self) -> bool { matches!(self.state, SaveState::Saving { .. }) }
    pub fn has_conflict(&self) -> bool {
        matches!(self.state, SaveState::Conflict { .. } | SaveState::ConfirmKeepYours { .. })
    }
    pub fn requires_recovery(&self) -> bool { self.uncertain }
    pub fn mark_dirty(&mut self) { self.dirty = true; }
    pub fn set_workspace_id(&mut self, workspace_id: impl Into<String>) {
        self.workspace_id = workspace_id.into();
    }
    pub fn document_id(&self) -> &str { &self.document_id }

    pub fn request_save(
        &mut self,
        snapshot: DocumentSaveSnapshot,
        gate: &mut DocumentSaveGate<'_>,
    ) -> Option<AdmittedSaveAttempt> {
        if self.uncertain || self.has_conflict() { return None; }
        self.dirty = true;
        if !self.accepts_snapshot(&snapshot, gate) || gate.current_context() != Some(snapshot.context()) {
            // A save that is still on its way reports the changed context itself.
            if self.active.is_none() {
                self.state = SaveState::Error(
                    "The save was not sent because the account or workspace of this note has changed. \
                     The text is still here and not saved.".to_owned());
            }
            return None;
        }
        if self.active.is_some() {
            self.queued = Some(snapshot);
            return None;
        }
        self.queued = None;
        self.admit(snapshot, gate)
    }

    fn admit(&mut self, snapshot: DocumentSaveSnapshot, gate: &DocumentSaveGate<'_>)
        -> Option<AdmittedSaveAttempt>
    {
        if !self.accepts_snapshot(&snapshot, gate) { return None; }
        let Some(next) = self.next_save_id.checked_add(1) else {
            self.state = SaveState::Error("save identity counter exhausted".to_owned());
            return None;
        };
        let stamp = SaveDispatchStamp { owner: snapshot.context(), save_id: self.next_save_id };
        self.next_save_id = next;
        let expected_version = self.doc_version.max(gate.known_server_version());
        let content_json = snapshot.content_json().clone();
        let workspace_id = snapshot.document_identity().workspace_id().to_owned();
        self.cell = Arc::new(Mutex::new(None));
        self.state = SaveState::Saving { expected_version };
        self.active = Some(PendingSave { snapshot, stamp, expected_version, workspace_id });
        Some(AdmittedSaveAttempt {
            backend: Arc::clone(&self.backend), runtime: self.runtime.clone(),
            cell: Arc::clone(&self.cell), document_id: self.document_id.clone(),
            content_json, expected_version, stamp,
        })
    }

    pub fn launch_admitted(attempt: AdmittedSaveAttempt) {
        let AdmittedSaveAttempt { backend, runtime, cell, document_id,
            content_json, expected_version, stamp } = attempt;
        if let Some(runtime) = runtime {
            runtime.spawn(async move {
                let result = backend.save_document(&document_id, content_json, expected_version).await;
                if let Ok(mut delivery) = cell.lock() { *delivery = Some(SaveDelivery { stamp, result }); }
            });
        }
    }

    pub fn drain(&mut self, gate: &mut DocumentSaveGate<'_>) -> SaveTransition {
        let delivered = self.cell.lock().ok().and_then(|mut cell| cell.take());
        let Some(delivered) = delivered else { return SaveTransition::none(); };
        let stamp = delivered.stamp;
        if self.active.as_ref().map(|pending| pending.stamp) != Some(stamp) {
            return SaveTransition::outcome(SaveOutcome::Stale { dispatch_stamp: stamp });
        }
        if !self.accepts_gate(gate) || !stamp.accepts_context(gate.current_context()) {
            self.recovery_snapshot = self.active.take();
            self.queued = None;
            self.uncertain = true;
            self.state = SaveState::Error("save completed for an inactive document context; recovery retained".to_owned());
            return SaveTransition::outcome(SaveOutcome::Stale { dispatch_stamp: stamp });
        }
        let pending = self.active.take().expect("full active dispatch was matched");
        match delivered.result {
            Ok(result) => {
                let floor = self.doc_version.max(gate.known_server_version()).max(pending.expected_version);
                if result.document.rich_document_id != self.document_id
                    || result.document.doc_version < floor
                {
                    return self.retain_failure(pending,
                        SaveError::Server(200, "save acknowledgement did not match the target/current version".to_owned()), true);
                }
                let current_edit_saved = gate.record_save_commit(stamp.owner, result.document.doc_version);
                self.doc_version = result.document.doc_version;
                self.dirty = !current_edit_saved;
                self.updated_at = result.document.updated_at.clone();
                self.last_save_receipt_event_id = result.save_receipt_event_id.clone();
                self.last_save_attribution = result.attribution.clone();
                self.state = SaveState::Idle;
                self.recovery_snapshot = None;
                self.uncertain = false;
                let saved_content = pending.snapshot.content_json().clone();
                let outcome = SaveOutcome::Saved {
                    doc_version: self.doc_version, backlinks_persisted: result.backlinks_persisted,
                    backlinks_warning: result.backlinks_error.or(result.backlinks_skipped_reason),
                    saved_content, saved_snapshot: pending.snapshot,
                    workspace_id: pending.workspace_id, save_receipt_event_id: result.save_receipt_event_id,
                    attribution: result.attribution, dispatch_stamp: stamp, current_edit_saved,
                };
                let next_attempt = self.queued.take().and_then(|snapshot| self.admit(snapshot, gate));
                SaveTransition { outcome: Some(outcome), next_attempt }
            }
            Err(SaveError::VersionConflict(server)) => {
                if server.rich_document_id != self.document_id
                    || server.doc_version < gate.known_server_version()
                {
                    return self.retain_failure(pending,
                        SaveError::Server(409, "conflict response requires authenticated recovery".to_owned()), true);
                }
                self.state = SaveState::Conflict {
                    server, local_content: pending.snapshot.content_json().clone(),
                };
                self.choice_context = gate.current_context();
                self.recovery_choice = false;
                self.recovery_snapshot = Some(pending);
                self.queued = None;
                self.dirty = true;
                SaveTransition::outcome(SaveOutcome::Conflict { dispatch_stamp: stamp })
            }
            Err(error) => {
                let uncertain = !matches!(error, SaveError::SchemaRejected(_));
                self.retain_failure(pending, error, uncertain)
            }
        }
    }

    fn retain_failure(&mut self, pending: PendingSave, error: SaveError, uncertain: bool) -> SaveTransition {
        let stamp = pending.stamp;
        self.state = SaveState::Error(if uncertain {
            format!("Save outcome is uncertain; reload before another save: {error}")
        } else { error.to_string() });
        self.recovery_snapshot = Some(pending);
        self.uncertain = uncertain;
        self.dirty = true;
        SaveTransition::outcome(SaveOutcome::Failed { error, dispatch_stamp: stamp, uncertain })
    }

    pub fn request_recovery_load(&mut self, gate: &mut DocumentSaveGate<'_>)
        -> Option<AdmittedRecoveryLoad>
    {
        if !self.uncertain || !self.accepts_gate(gate)
            || self.active.is_some() || self.recovery_active.is_some()
        { return None; }
        let unknown = self.recovery_snapshot.as_ref()?;
        let owner = gate.current_context()?;
        if !same_binding(unknown.stamp.owner, owner) { return None; }
        let next = self.next_recovery_id.checked_add(1)?;
        let stamp = RecoveryLoadStamp {
            recovery_id: self.next_recovery_id, unknown_dispatch: unknown.stamp,
            owner, document_id: self.document_id.clone(), kind: RecoveryKind::UnknownOutcome,
        };
        self.next_recovery_id = next;
        self.recovery_cell = Arc::new(Mutex::new(None));
        self.recovery_active = Some(stamp.clone());
        self.recovery_local_snapshot = None;
        Some(AdmittedRecoveryLoad {
            backend: Arc::clone(&self.backend), runtime: self.runtime.clone(),
            cell: Arc::clone(&self.recovery_cell), stamp,
        })
    }

    pub fn conflict_refresh_required(&self, gate: &DocumentSaveGate<'_>) -> bool {
        self.accepts_gate(gate) && !self.uncertain && self.has_conflict()
            && self.choice_context.is_some() && self.choice_context != gate.current_context()
    }

    pub fn request_conflict_refresh(
        &mut self,
        snapshot: DocumentSaveSnapshot,
        gate: &mut DocumentSaveGate<'_>,
    ) -> Option<AdmittedRecoveryLoad> {
        if !self.conflict_refresh_required(gate) || self.active.is_some()
            || self.recovery_active.is_some() || !self.accepts_snapshot(&snapshot, gate)
            || gate.current_context() != Some(snapshot.context())
        { return None; }
        let original = self.recovery_snapshot.as_ref()?;
        let next = self.next_recovery_id.checked_add(1)?;
        let stamp = RecoveryLoadStamp {
            recovery_id: self.next_recovery_id,
            unknown_dispatch: original.stamp,
            owner: snapshot.context(),
            document_id: self.document_id.clone(),
            kind: RecoveryKind::ConflictRefresh,
        };
        self.next_recovery_id = next;
        self.recovery_cell = Arc::new(Mutex::new(None));
        self.recovery_active = Some(stamp.clone());
        self.recovery_local_snapshot = Some(snapshot);
        Some(AdmittedRecoveryLoad {
            backend: Arc::clone(&self.backend), runtime: self.runtime.clone(),
            cell: Arc::clone(&self.recovery_cell), stamp,
        })
    }

    pub fn launch_recovery_load(attempt: AdmittedRecoveryLoad) {
        let AdmittedRecoveryLoad { backend, runtime, cell, stamp } = attempt;
        if let Some(runtime) = runtime {
            runtime.spawn(async move {
                let result = backend.load_document(&stamp.document_id).await;
                if let Ok(mut delivery) = cell.lock() { *delivery = Some(RecoveryDelivery { stamp, result }); }
            });
        }
    }

    pub fn drain_recovery(&mut self, gate: &mut DocumentSaveGate<'_>) -> Option<RecoveryOutcome> {
        let delivery = self.recovery_cell.lock().ok().and_then(|mut cell| cell.take())?;
        if self.recovery_active.as_ref() != Some(&delivery.stamp) {
            return Some(RecoveryOutcome::Stale);
        }
        self.recovery_active = None;
        if !self.accepts_gate(gate) || gate.current_context() != Some(delivery.stamp.owner)
            || self.recovery_snapshot.as_ref().map(|pending| pending.stamp) != Some(delivery.stamp.unknown_dispatch)
            || delivery.stamp.document_id != self.document_id
            || match delivery.stamp.kind {
                RecoveryKind::UnknownOutcome => !self.uncertain,
                RecoveryKind::ConflictRefresh => self.uncertain || !self.has_conflict(),
            }
        { return Some(RecoveryOutcome::Stale); }
        let response = match delivery.result {
            Ok(response) => response,
            Err(error) => {
                if delivery.stamp.kind == RecoveryKind::UnknownOutcome {
                    self.state = SaveState::Error(format!("Recovery load failed; submitted content retained: {error}"));
                }
                return Some(RecoveryOutcome::Failed(error));
            }
        };
        let server = match decode_recovery_document(
            response, &self.document_id, self.doc_version.max(gate.known_server_version()),
        ) {
            Ok(server) => server,
            Err(error) => {
                if delivery.stamp.kind == RecoveryKind::UnknownOutcome {
                    self.state = SaveState::Error(error.to_string());
                }
                return Some(RecoveryOutcome::Failed(error));
            }
        };
        if gate.observe_server_version(delivery.stamp.owner, server.doc_version).is_err() {
            return Some(RecoveryOutcome::Stale);
        }
        let local_content = match delivery.stamp.kind {
            RecoveryKind::UnknownOutcome => self.recovery_snapshot.as_ref()?.snapshot.content_json().clone(),
            RecoveryKind::ConflictRefresh => self.recovery_local_snapshot.take()?.content_json().clone(),
        };
        let server_version = server.doc_version;
        self.state = SaveState::Conflict { server: Box::new(server), local_content };
        self.choice_context = Some(delivery.stamp.owner);
        self.recovery_choice = delivery.stamp.kind == RecoveryKind::UnknownOutcome;
        self.queued = None;
        Some(RecoveryOutcome::Ready { dispatch_stamp: delivery.stamp.unknown_dispatch, server_version })
    }

    fn accepts_choice(&self, gate: &DocumentSaveGate<'_>) -> bool {
        self.accepts_gate(gate) && self.choice_context.is_some()
            && gate.current_context() == self.choice_context
    }

    pub fn recovery_choice_ready(&self, gate: &DocumentSaveGate<'_>) -> bool {
        self.uncertain && self.recovery_choice && self.has_conflict() && self.accepts_choice(gate)
    }

    pub fn request_keep_yours(&mut self, gate: &mut DocumentSaveGate<'_>) -> bool {
        if !self.accepts_choice(gate) { return false; }
        let SaveState::Conflict { server, local_content } = &self.state else { return false; };
        self.state = SaveState::ConfirmKeepYours { server: server.clone(), local_content: local_content.clone() };
        true
    }

    pub fn confirm_keep_yours(
        &mut self, snapshot: DocumentSaveSnapshot, gate: &mut DocumentSaveGate<'_>,
    ) -> Option<AdmittedSaveAttempt> {
        if !self.accepts_choice(gate) || !self.accepts_snapshot(&snapshot, gate)
            || gate.current_context() != Some(snapshot.context())
        { return None; }
        let SaveState::ConfirmKeepYours { server, .. } = &self.state else { return None; };
        let version = server.doc_version;
        gate.observe_server_version(snapshot.context(), version).ok()?;
        self.doc_version = version;
        let recovery_choice = self.recovery_choice;
        self.state = SaveState::Idle;
        self.uncertain = false;
        self.recovery_snapshot = None;
        self.queued = None;
        self.choice_context = None;
        self.recovery_choice = false;
        self.dirty = true;
        if recovery_choice { None } else { self.admit(snapshot, gate) }
    }

    pub fn cancel_keep_yours(&mut self, gate: &mut DocumentSaveGate<'_>) {
        if !self.accepts_choice(gate) { return; }
        if let SaveState::ConfirmKeepYours { server, local_content } = &self.state {
            self.state = SaveState::Conflict { server: server.clone(), local_content: local_content.clone() };
        }
    }

    pub fn keep_server(&mut self, gate: &mut DocumentSaveGate<'_>) -> Option<JsonValue> {
        if !self.accepts_choice(gate) { return None; }
        let SaveState::Conflict { server, .. } = &self.state else { return None; };
        let content = server.content_json.clone()?;
        let document = handshake_rich_document_model::doc_json::from_json_value(&content).ok()?;
        let document = handshake_rich_editor_document_state::editable_document(document);
        gate.accept_server_document(self.choice_context?, document, server.doc_version).ok()?;
        self.doc_version = server.doc_version;
        self.updated_at = server.updated_at.clone();
        self.dirty = false;
        self.state = SaveState::Idle;
        self.recovery_snapshot = None;
        self.uncertain = false;
        self.queued = None;
        self.choice_context = None;
        self.recovery_choice = false;
        Some(content)
    }

    pub fn dismiss_error(&mut self) {
        if matches!(self.state, SaveState::Error(_)) { self.state = SaveState::Idle; }
    }
}

fn same_binding(left: EditorSaveContext, right: EditorSaveContext) -> bool {
    left.document_incarnation == right.document_incarnation
        && left.context_generation == right.context_generation
}
