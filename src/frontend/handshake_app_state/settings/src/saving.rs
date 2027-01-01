//! Reading and storing the settings of the open workspace.
//!
//! The settings are one document: it is loaded when its workspace opens, and stored half a second after the last change.
//! A change made before the document was read is laid over what comes in. The editor preferences are records: each change
//! is written by itself, one at a time and in order.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::model::{
    default_workspace_settings_state, merge_loaded_settings_preserving_local_changes,
    normalize_workspace_settings_state, EditorPrefs, SyntaxPalette, WorkspaceSettingsState,
};
use crate::preferences::{
    apply_projection, changed_editor_pref_writes, changed_syntax_palette_writes, EditorPreferenceProvenance,
    PreferenceError, PreferenceProjectionRow, PreferenceRecord, PreferenceWrite, PreferenceWriteKind,
};
use crate::problem::{Operation, Problem};

/// How long after the last change the document is stored, so that a row of changes is one save.
pub const SAVE_DELAY: Duration = Duration::from_millis(500);

/// A call to the backend. The host carries it out and gives its [`Answer`] to the next update.
#[derive(Clone, Debug)]
pub enum Request {
    Load { workspace: String, generation: u64 },
    Save { workspace: String, settings: WorkspaceSettingsState },
    Preference(PreferenceWrite),
}

#[derive(Clone, Debug)]
pub enum Answer {
    Loaded { workspace: String, generation: u64, result: Result<Option<Value>, String> },
    Saved { workspace: String, settings: WorkspaceSettingsState, result: Result<(), SaveError> },
    PreferencesRead { workspace: String, result: Result<Vec<PreferenceProjectionRow>, PreferenceError> },
    PreferenceWritten { id: String, result: Result<PreferenceRecord, PreferenceError> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SaveError {
    /// The backend was not reached, or it is not known what it did.
    Unreached(String),
    /// Somebody else changed the document: it must be read before it can be stored.
    ReloadRequired(String),
    /// The backend refuses this document.
    Rejected(String),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreached(message) | Self::ReloadRequired(message) | Self::Rejected(message) => f.write_str(message),
        }
    }
}

/// What the host takes over from the settings, which already hold the new values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Notice {
    /// Another workspace opened. Its settings are on their way; until then there are defaults or what was held.
    Opened,
    /// The stored document came in.
    Loaded,
    /// The editor preferences came in.
    PreferencesRead,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeReason {
    /// What failed is tried again.
    Retry,
    /// The last change is long enough ago to store it.
    Save,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Wake {
    pub after: Duration,
    pub reason: WakeReason,
}

#[derive(Debug, Default)]
pub struct Update {
    pub notices: Vec<Notice>,
    pub requests: Vec<Request>,
    /// When the next update must come, even if nothing else happens. An [`Answer`] needs an update as well.
    pub wake: Option<Wake>,
}

/// What must go out now because the workspace closes or the person leaves. See [`Settings::take_waiting`].
#[derive(Debug, Default)]
pub struct Waiting {
    pub workspace: String,
    /// In this order; the last one holds the newest values.
    pub documents: Vec<WorkspaceSettingsState>,
    pub preferences: Vec<PreferenceWrite>,
}

impl Waiting {
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty() && self.preferences.is_empty()
    }
}

/// What of a [`Waiting`] the backend did not take.
#[derive(Debug, Default)]
pub struct NotStored {
    pub workspaces: Vec<String>,
    pub preferences: Vec<PreferenceWrite>,
}

#[derive(Debug)]
pub struct Settings {
    /// The values in use. Call [`Settings::changed`] after a change.
    pub current: WorkspaceSettingsState,
    provenance: EditorPreferenceProvenance,
    problem: Problem,
    workspace: String,
    /// Counts the openings, so that an answer for an earlier one is known.
    generation: u64,
    load_wanted: bool,
    /// A load or save is on its way.
    document_busy: bool,
    /// Per workspace: the document as the backend has it.
    stored: HashMap<String, WorkspaceSettingsState>,
    /// Per workspace: the newest values the backend does not have.
    unsaved: HashMap<String, WorkspaceSettingsState>,
    /// Per workspace: a save without an answer. It is sent again as it was before anything newer.
    unanswered: HashMap<String, WorkspaceSettingsState>,
    failures: HashMap<String, (Operation, String)>,
    save_queue: VecDeque<String>,
    save_at: Option<Instant>,
    writes: VecDeque<PreferenceWrite>,
    writing: Option<PreferenceWrite>,
    /// A write that did not go through. The ones after it wait for it; reading holds nothing up.
    failed_write: Option<PreferenceWrite>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            current: default_workspace_settings_state(),
            provenance: EditorPreferenceProvenance::default(),
            problem: Problem::default(),
            workspace: String::new(),
            generation: 0,
            load_wanted: false,
            document_busy: false,
            stored: HashMap::new(),
            unsaved: HashMap::new(),
            unanswered: HashMap::new(),
            failures: HashMap::new(),
            save_queue: VecDeque::new(),
            save_at: None,
            writes: VecDeque::new(),
            writing: None,
            failed_write: None,
        }
    }
}

impl Settings {
    pub fn problem(&self) -> &Problem {
        &self.problem
    }

    /// Where the value of each editor preference comes from.
    pub fn provenance(&self) -> &EditorPreferenceProvenance {
        &self.provenance
    }

    /// Whether the document is being read or stored, or will be read at the next update.
    pub fn is_document_busy(&self) -> bool {
        self.load_wanted || self.document_busy
    }

    /// Read the document and the preferences again.
    pub fn reload(&mut self) {
        self.load_wanted = true;
        self.write(PreferenceWriteKind::Hydrate);
    }

    /// The values in `current` changed.
    pub fn changed(&mut self, now: Instant) {
        if self.workspace.is_empty() {
            return;
        }
        self.unsaved.insert(self.workspace.clone(), self.current.clone());
        self.queue_save(self.workspace.clone(), now);
    }

    /// Store a change now instead of after the delay.
    pub fn save_now(&mut self, now: Instant) {
        if self.save_at.is_some() {
            self.save_at = Some(now);
        }
    }

    pub fn write(&mut self, kind: PreferenceWriteKind) {
        if !self.workspace.is_empty() {
            self.writes.push_back(PreferenceWrite { workspace_id: self.workspace.clone(), kind });
        }
    }

    /// Write the preferences that differ from `before`.
    pub fn write_editor_prefs(&mut self, before: &EditorPrefs) {
        let changes = changed_editor_pref_writes(before, &self.current.editor_prefs);
        self.write_values(changes);
    }

    pub fn write_syntax_palette(&mut self, before: &SyntaxPalette) {
        let changes = changed_syntax_palette_writes(before, &self.current.syntax_palette);
        self.write_values(changes);
    }

    fn write_values(&mut self, changes: Vec<(&'static str, Value)>) {
        for (preference_id, value) in changes {
            self.write(PreferenceWriteKind::Set { preference_id: preference_id.to_owned(), value });
        }
    }

    /// A change of the person that cannot be taken, and why.
    pub fn refuse(&mut self, why: String) {
        self.problem.message = Some(why);
        self.problem.operation = None;
        self.problem.stop_retrying();
    }

    /// The person closed the line of the problem.
    pub fn dismiss_problem(&mut self) {
        self.problem.dismiss();
    }

    /// The person asks to try again what failed. False when there is nothing to try.
    pub fn retry(&mut self, now: Instant) -> bool {
        if !self.repeat_failed(now) {
            return false;
        }
        // The line comes back if it fails again.
        self.problem.message = None;
        self.problem.operation = None;
        true
    }

    /// The backend answers again: what waits for a later try is tried now.
    pub fn backend_is_back(&mut self, now: Instant) {
        if self.problem.message.is_some() && self.problem.is_retried() {
            self.problem.retry_at = Some(now);
        }
    }

    /// Goes one step. `can_send` is false while there is nothing that could carry out a request.
    pub fn update(&mut self, now: Instant, workspace: &str, can_send: bool, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if !workspace.is_empty() && self.workspace != workspace {
            self.open(now, workspace);
            update.notices.push(Notice::Opened);
        }
        for answer in answers {
            match answer {
                Answer::Loaded { workspace, generation, result } => {
                    self.document_busy = false;
                    if self.workspace == workspace && self.generation == generation {
                        update.notices.extend(self.loaded(now, result));
                    }
                }
                Answer::Saved { workspace, settings, result } => {
                    self.document_busy = false;
                    self.saved(now, workspace, settings, result);
                }
                Answer::PreferencesRead { workspace, result } => {
                    self.writing = None;
                    update.notices.extend(self.preferences_read(now, workspace, result));
                }
                Answer::PreferenceWritten { id, result } => self.preference_written(now, &id, result),
            }
        }
        if self.problem.retry_at.is_some_and(|at| at <= now) {
            self.problem.retry_at = None;
            if self.problem.message.is_some() && !self.repeat_failed(now) {
                self.went_through(now);
            }
        }
        if can_send {
            update.requests.extend(self.next_document_request(now));
            update.requests.extend(self.next_write().map(Request::Preference));
        } else {
            self.load_wanted = false;
            self.writes.clear();
        }
        let retry = self.problem.retry_at.map(|at| (at, WakeReason::Retry));
        // A save that is due while another one is on its way goes with that answer.
        let save = self.save_at.filter(|_| can_send && !self.document_busy).map(|at| (at, WakeReason::Save));
        update.wake = retry.into_iter().chain(save).min_by_key(|(at, _)| *at)
            .map(|(at, reason)| Wake { after: at.saturating_duration_since(now), reason });
        update
    }

    fn open(&mut self, now: Instant, workspace: &str) {
        self.workspace = workspace.to_owned();
        self.generation = self.generation.wrapping_add(1);
        self.current = self.unsaved.get(workspace).or_else(|| self.stored.get(workspace)).cloned()
            .unwrap_or_else(default_workspace_settings_state);
        self.load_wanted = true;
        self.problem.stop_retrying();
        let failure = self.failures.get(workspace).cloned();
        if failure.is_some() {
            self.problem.failed(now);
        }
        (self.problem.operation, self.problem.message) = failure.unzip();
    }

    fn loaded(&mut self, now: Instant, result: Result<Option<Value>, String>) -> Option<Notice> {
        let workspace = self.workspace.clone();
        let document = match result {
            Ok(document) => document,
            Err(message) => {
                self.failures.insert(workspace, (Operation::Load, message));
                self.problem.failed(now);
                self.went_through(now);
                return None;
            }
        };
        let defaults = default_workspace_settings_state();
        let remote = match document {
            Some(document) => normalize_workspace_settings_state(&document, &defaults),
            None => defaults.clone(),
        };
        let before = self.stored.get(&workspace).unwrap_or(&defaults);
        let local = self.unsaved.get(&workspace).unwrap_or(&remote);
        let merged = merge_loaded_settings_preserving_local_changes(&remote.to_settings_state(), before, local);
        self.unanswered.remove(&workspace);
        if merged == remote {
            // The backend has everything. That settles a failed load, and a save whose answer got lost.
            self.unsaved.remove(&workspace);
            self.failures.remove(&workspace);
        } else {
            self.unsaved.insert(workspace.clone(), merged.clone());
            self.queue_save(workspace.clone(), now);
            if self.failures.get(&workspace).is_some_and(|(operation, _)| *operation == Operation::Load) {
                self.failures.remove(&workspace);
            }
        }
        self.stored.insert(workspace, remote);
        self.current = merged;
        // The editor preferences have their own records, which go before the document.
        self.write(PreferenceWriteKind::Hydrate);
        self.went_through(now);
        Some(Notice::Loaded)
    }

    fn saved(
        &mut self,
        now: Instant,
        workspace: String,
        settings: WorkspaceSettingsState,
        result: Result<(), SaveError>,
    ) {
        let open = self.workspace == workspace;
        match result {
            Ok(()) => {
                self.unanswered.remove(&workspace);
                self.failures.remove(&workspace);
                if self.unsaved.get(&workspace) == Some(&settings) {
                    self.unsaved.remove(&workspace);
                } else if !self.save_queue.contains(&workspace) {
                    self.queue_save(workspace.clone(), now);
                }
                self.stored.insert(workspace, settings);
            }
            Err(error) => {
                let operation = match &error {
                    SaveError::ReloadRequired(_) => {
                        self.unanswered.remove(&workspace);
                        Operation::Load
                    }
                    SaveError::Rejected(_) => {
                        self.unanswered.remove(&workspace);
                        if open {
                            self.problem.stop_retrying();
                        }
                        Operation::Save
                    }
                    SaveError::Unreached(_) => {
                        self.unanswered.insert(workspace.clone(), settings);
                        Operation::Save
                    }
                };
                if open && !matches!(error, SaveError::Rejected(_)) {
                    self.problem.failed(now);
                }
                self.failures.insert(workspace, (operation, error.to_string()));
            }
        }
        if open {
            self.went_through(now);
        }
        if !self.save_queue.is_empty() && self.save_at.is_none() {
            self.save_at = Some(now);
        }
    }

    fn preferences_read(
        &mut self,
        now: Instant,
        workspace: String,
        result: Result<Vec<PreferenceProjectionRow>, PreferenceError>,
    ) -> Option<Notice> {
        match result {
            Ok(rows) => {
                if self.problem.operation == Some(Operation::Preference) && self.failed_write.is_none() {
                    self.went_through(now);
                }
                if workspace != self.workspace {
                    return None;
                }
                apply_projection(&rows, &mut self.current);
                self.provenance = EditorPreferenceProvenance::from_projection(&rows);
                Some(Notice::PreferencesRead)
            }
            Err(error) => {
                self.failed_write = Some(PreferenceWrite { workspace_id: workspace, kind: PreferenceWriteKind::Hydrate });
                self.preference_failed(now, format!("Could not load editor preferences: {error}"));
                None
            }
        }
    }

    fn preference_written(&mut self, now: Instant, id: &str, result: Result<PreferenceRecord, PreferenceError>) {
        let write = self.writing.take();
        let refusal = match result {
            Ok(record) => {
                self.provenance.record(&record.preference_id, &record.source, record.revision);
                // Stored preferences that could not be read stay to be read.
                let unread = self.failed_write.as_ref().is_some_and(|write| write.kind == PreferenceWriteKind::Hydrate);
                if !unread {
                    self.failed_write = None;
                    self.problem.stop_retrying();
                    self.went_through(now);
                    // A stored document that still waits gets its own tries.
                    if self.problem.operation.is_some() {
                        self.problem.failed(now);
                    }
                }
                return;
            }
            Err(PreferenceError::Unavailable(message)) => {
                self.failed_write = write;
                return self.preference_failed(now, format!("Could not save {id}: {message}"));
            }
            Err(PreferenceError::Validation(error)) => format!("Rejected {id}: {}", error.message),
            Err(PreferenceError::UnknownPreference(_)) => format!("Unknown preference {id}"),
        };
        // Sending it again cannot help.
        self.failed_write = None;
        self.refuse(refusal);
    }

    fn preference_failed(&mut self, now: Instant, message: String) {
        self.problem.message = Some(message);
        self.problem.operation = Some(Operation::Preference);
        self.problem.failed(now);
    }

    /// Something went through: the line goes, unless something else still waits.
    fn went_through(&mut self, now: Instant) {
        if let Some((operation, message)) = self.failures.get(&self.workspace).cloned() {
            self.problem.operation = Some(operation);
            self.problem.message = Some(message);
        } else if self.failed_write.is_some() {
            self.problem.operation = Some(Operation::Preference);
            self.problem.message.get_or_insert_with(|| "A settings change could not be saved".to_owned());
            if self.problem.retry_at.is_none() {
                self.problem.failed(now);
            }
        } else {
            self.problem.operation = None;
            self.problem.message = None;
            self.problem.stop_retrying();
        }
    }

    fn repeat_failed(&mut self, now: Instant) -> bool {
        match self.problem.operation {
            Some(Operation::Load) => self.load_wanted = true,
            Some(Operation::Save) => {
                if self.unsaved.contains_key(&self.workspace) {
                    // Before those of other workspaces.
                    self.save_queue.retain(|queued| *queued != self.workspace);
                    self.save_queue.push_front(self.workspace.clone());
                    self.save_at = Some(now);
                } else {
                    // A load showed meanwhile that the backend has it.
                    self.failures.remove(&self.workspace);
                }
            }
            Some(Operation::Preference) => {
                let Some(write) = self.failed_write.take() else {
                    return false;
                };
                // Reading waits for the changes that are queued.
                if write.kind == PreferenceWriteKind::Hydrate {
                    self.writes.push_back(write);
                } else {
                    self.writes.push_front(write);
                }
            }
            None => return false,
        }
        true
    }

    fn queue_save(&mut self, workspace: String, now: Instant) {
        if !self.save_queue.contains(&workspace) {
            self.save_queue.push_back(workspace);
        }
        self.save_at = Some(now + SAVE_DELAY);
    }

    fn next_document_request(&mut self, now: Instant) -> Option<Request> {
        if self.document_busy {
            return None;
        }
        if self.load_wanted && !self.workspace.is_empty() {
            self.load_wanted = false;
            self.document_busy = true;
            return Some(Request::Load { workspace: self.workspace.clone(), generation: self.generation });
        }
        if self.save_at.is_none_or(|at| at > now) {
            return None;
        }
        self.save_at = None;
        while let Some(workspace) = self.save_queue.pop_front() {
            // Without a load this save could overwrite what is stored. The change is held; the load queues it again.
            if !self.stored.contains_key(&workspace) {
                continue;
            }
            let settings = self.unanswered.get(&workspace).or_else(|| self.unsaved.get(&workspace)).cloned();
            if let Some(settings) = settings {
                self.document_busy = true;
                return Some(Request::Save { workspace, settings });
            }
        }
        None
    }

    fn next_write(&mut self) -> Option<PreferenceWrite> {
        if self.writing.is_some() || self.writes_held() {
            return None;
        }
        self.writing = self.writes.pop_front();
        self.writing.clone()
    }

    fn writes_held(&self) -> bool {
        self.failed_write.as_ref().is_some_and(|write| write.kind != PreferenceWriteKind::Hydrate)
    }

    /// Everything of the open workspace that still has to go out, for a host that cannot wait for another update. The
    /// backend takes it only while the workspace is open and the person is signed in. The requests already on their way
    /// go first. What is not taken comes back with [`Settings::not_stored`].
    pub fn take_waiting(&mut self) -> Waiting {
        let mut waiting = Waiting { workspace: self.workspace.clone(), ..Waiting::default() };
        if self.save_queue.contains(&self.workspace) && self.stored.contains_key(&self.workspace) {
            waiting.documents.extend(self.unanswered.get(&self.workspace).cloned());
            let newest = self.unsaved.get(&self.workspace).cloned();
            waiting.documents.extend(newest.filter(|newest| waiting.documents.last() != Some(newest)));
            self.save_queue.retain(|queued| *queued != self.workspace);
            self.save_at = None;
        }
        if self.writes_held() {
            self.writes.extend(self.failed_write.take());
            self.writes.rotate_right(1);
        }
        let (reads, changes): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.writes)
            .into_iter().partition(|write| write.kind == PreferenceWriteKind::Hydrate);
        self.writes = reads;
        // Of several changes of one preference the last one counts.
        let mut seen = BTreeSet::new();
        waiting.preferences = changes.into_iter().rev()
            .filter(|write| seen.insert(preference_of(write).map(str::to_owned)))
            .collect();
        waiting.preferences.reverse();
        waiting
    }

    /// Put back into line what the backend did not take, unless a newer value of the same preference waits there.
    pub fn not_stored(&mut self, now: Instant, not_stored: NotStored) {
        for workspace in not_stored.workspaces {
            // The save takes the newest values, which are still held.
            if !self.save_queue.contains(&workspace) {
                self.queue_save(workspace, now);
            }
        }
        for write in not_stored.preferences {
            let same = |waiting: &PreferenceWrite| {
                waiting.workspace_id == write.workspace_id && preference_of(waiting) == preference_of(&write)
            };
            if !self.writes.iter().chain(&self.failed_write).any(same) {
                self.writes.push_back(write);
            }
        }
    }
}

fn preference_of(write: &PreferenceWrite) -> Option<&str> {
    match &write.kind {
        PreferenceWriteKind::Set { preference_id, .. } | PreferenceWriteKind::Reset { preference_id } => {
            Some(preference_id)
        }
        PreferenceWriteKind::Hydrate => None,
    }
}
