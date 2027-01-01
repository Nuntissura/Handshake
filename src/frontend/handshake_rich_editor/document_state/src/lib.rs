//! Document identity, save context and the saved-revision/server-version rules of the rich editor.
//!
//! The host owner keeps the one lock, the authenticated binding, the document, its history and its edit
//! revision. It calls these rules while holding that lock and passes its current values in; this crate
//! stores no second copy of them.

use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorSaveContext {
    pub document_incarnation: Uuid,
    pub context_generation: u64,
    pub edit_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentIdentity {
    workspace_id: String,
    document_id: String,
    document_incarnation: Uuid,
}

impl DocumentIdentity {
    pub fn new(workspace_id: String, document_id: String, document_incarnation: Uuid) -> Self {
        Self {
            workspace_id,
            document_id,
            document_incarnation,
        }
    }

    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub fn document_id(&self) -> &str {
        &self.document_id
    }

    pub fn document_incarnation(&self) -> Uuid {
        self.document_incarnation
    }
}

/// What a loaded document may do once the host has checked owner, context and request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadEligibility {
    /// A clean first load. "Initialized" still means the host's install succeeded.
    MayInitialize,
    /// A document is already loaded. The response neither replaces it nor moves the server floor.
    KeepExisting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadRefusal {
    OlderServerVersion,
    UnsavedChanges,
}

/// The edit revision last known to be saved and the highest server version seen for the document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DocumentSaveVersions {
    saved_revision: u64,
    known_server_version: u64,
}

impl DocumentSaveVersions {
    pub fn saved_revision(&self) -> u64 {
        self.saved_revision
    }

    pub fn known_server_version(&self) -> u64 {
        self.known_server_version
    }

    pub fn is_dirty(&self, edit_revision: u64) -> bool {
        self.saved_revision != edit_revision
    }

    /// Raises the server floor. Returns `false` and changes nothing for an older version.
    #[must_use]
    pub fn observe_server_version(&mut self, version: u64) -> bool {
        if version < self.known_server_version {
            return false;
        }
        self.known_server_version = version;
        true
    }

    /// Records a document the host has just installed from the server at `edit_revision`.
    /// Returns `false` and changes nothing for an older version.
    #[must_use]
    pub fn record_server_document(&mut self, edit_revision: u64, version: u64) -> bool {
        if !self.observe_server_version(version) {
            return false;
        }
        self.saved_revision = edit_revision;
        true
    }

    /// Records a completed save and returns whether the live document is now saved.
    ///
    /// A save of an earlier edit revision raises the server floor only: the edits made since then are
    /// still unsaved. Another incarnation or generation, a revision the owner never reached, and an
    /// older server version change nothing.
    pub fn record_save_commit(
        &mut self,
        saved: EditorSaveContext,
        current: EditorSaveContext,
        server_version: u64,
    ) -> bool {
        if saved.document_incarnation != current.document_incarnation
            || saved.context_generation != current.context_generation
            || saved.edit_revision > current.edit_revision
            || !self.observe_server_version(server_version)
        {
            return false;
        }
        if saved != current {
            return false;
        }
        self.saved_revision = current.edit_revision;
        true
    }

    /// Decides what a load response may do. Reads only.
    ///
    /// `observed_server_floor` is the floor when the request was sent. Both floors are checked before
    /// anything else, so an old response is refused even for a loaded or edited document.
    pub fn load_eligibility(
        &self,
        candidate_version: u64,
        observed_server_floor: u64,
        already_loaded: bool,
        edit_revision: u64,
    ) -> Result<LoadEligibility, LoadRefusal> {
        if candidate_version < self.known_server_version
            || candidate_version < observed_server_floor
        {
            return Err(LoadRefusal::OlderServerVersion);
        }
        if already_loaded {
            return Ok(LoadEligibility::KeepExisting);
        }
        if self.is_dirty(edit_revision) {
            return Err(LoadRefusal::UnsavedChanges);
        }
        Ok(LoadEligibility::MayInitialize)
    }
}
