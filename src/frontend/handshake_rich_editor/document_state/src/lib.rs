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

#[cfg(test)]
mod tests {
    use super::*;

    fn context(edit_revision: u64) -> EditorSaveContext {
        EditorSaveContext {
            document_incarnation: Uuid::from_u128(1),
            context_generation: 2,
            edit_revision,
        }
    }

    fn versions(saved_revision: u64, known_server_version: u64) -> DocumentSaveVersions {
        DocumentSaveVersions {
            saved_revision,
            known_server_version,
        }
    }

    #[test]
    fn older_save_raises_only_the_server_floor() {
        let mut state = versions(0, 4);
        assert!(!state.record_save_commit(context(3), context(5), 6));
        assert_eq!(state, versions(0, 6));
        assert!(state.is_dirty(5));
    }

    #[test]
    fn current_save_marks_the_revision_saved() {
        let mut state = versions(0, 4);
        assert!(state.record_save_commit(context(5), context(5), 4));
        assert_eq!(state, versions(5, 4));
        assert!(!state.is_dirty(5));
    }

    #[test]
    fn invalid_context_or_version_leaves_both_values_unchanged() {
        let current = context(5);
        let other_document = EditorSaveContext {
            document_incarnation: Uuid::from_u128(9),
            ..current
        };
        let other_generation = EditorSaveContext {
            context_generation: 1,
            ..current
        };
        for (saved, version) in [
            (other_document, 7),
            (other_generation, 7),
            (context(6), 7),
            (current, 3),
        ] {
            let mut state = versions(2, 4);
            assert!(!state.record_save_commit(saved, current, version));
            assert_eq!(state, versions(2, 4), "{saved:?} at {version}");
        }
    }

    #[test]
    fn server_document_sets_both_values_or_neither() {
        let mut state = versions(2, 4);
        assert!(!state.record_server_document(8, 3));
        assert!(!state.observe_server_version(3));
        assert_eq!(state, versions(2, 4));
        assert!(state.record_server_document(8, 4));
        assert_eq!(state, versions(8, 4));
        assert!(state.observe_server_version(9));
        assert_eq!(state, versions(8, 9));
    }

    #[test]
    fn load_below_the_current_floor_is_refused() {
        assert_eq!(
            versions(0, 5).load_eligibility(4, 0, false, 0),
            Err(LoadRefusal::OlderServerVersion)
        );
    }

    #[test]
    fn load_below_the_request_floor_is_refused_before_any_other_result() {
        for (already_loaded, edit_revision) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
            assert_eq!(
                versions(0, 0).load_eligibility(4, 5, already_loaded, edit_revision),
                Err(LoadRefusal::OlderServerVersion)
            );
        }
    }

    #[test]
    fn clean_first_load_at_equal_floors_may_initialize() {
        for floor in [0, 5] {
            assert_eq!(
                versions(3, floor).load_eligibility(floor, floor, false, 3),
                Ok(LoadEligibility::MayInitialize)
            );
        }
    }

    #[test]
    fn loaded_document_with_unsaved_edits_is_kept() {
        assert_eq!(
            versions(3, 5).load_eligibility(6, 5, true, 4),
            Ok(LoadEligibility::KeepExisting)
        );
    }

    #[test]
    fn first_load_over_unsaved_edits_is_refused() {
        assert_eq!(
            versions(3, 5).load_eligibility(6, 5, false, 4),
            Err(LoadRefusal::UnsavedChanges)
        );
    }
}
