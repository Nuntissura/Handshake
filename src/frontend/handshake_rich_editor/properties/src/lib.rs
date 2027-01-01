//! The properties of a document: title, project, folder and tags, and their edits.

pub mod metadata_client;

use crate::metadata_client::DocMetadata;

/// The AccessKit author_id for the properties panel container (the collapsing header).
pub const PANEL_AUTHOR_ID: &str = "properties-panel";

/// The AccessKit author_id for the editable title field.
pub const TITLE_FIELD_AUTHOR_ID: &str = "properties-title";

/// The AccessKit author_id for the editable project-ref field.
pub const PROJECT_REF_FIELD_AUTHOR_ID: &str = "properties-project-ref";

/// The AccessKit author_id for the editable folder-ref field.
pub const FOLDER_REF_FIELD_AUTHOR_ID: &str = "properties-folder-ref";

/// The AccessKit author_id for the read-only document-id (click-to-copy) label.
pub const DOC_ID_FIELD_AUTHOR_ID: &str = "properties-doc-id";

/// The AccessKit author_id for the tags container (the AC-9 contract id).
pub const TAGS_CONTAINER_AUTHOR_ID: &str = "properties-tags";

/// The AccessKit author_id for the tag "add" button (the contract id).
pub const TAG_ADD_BUTTON_AUTHOR_ID: &str = "tag-add-button";

/// The AccessKit author_id for one tag chip (`tag-chip-{tag}` — the contract id).
pub fn tag_chip_author_id(tag: &str) -> String {
    format!("tag-chip-{tag}")
}

/// The per-document editor properties state: the loaded backend metadata, the in-progress title edit
/// buffer, the LOCAL-ONLY tag list (backend gap — MC-002), and the pending-save flag.
///
/// Owned by `RichEditorState` so it survives across
/// frames (the title edit buffer + tag list + collapsed state persist). The metadata is replaced when a
/// document loads (or a rename/move round-trips).
#[derive(Debug, Clone)]
pub struct PropertiesState {
    /// The loaded backend metadata (the read-only fields + the persisted title).
    pub doc_metadata: DocMetadata,
    /// The in-progress title edit buffer. `None` until the operator focuses the title field; `Some`
    /// while editing. Committing (Enter / focus-lost with a change) sets `pending_save` and clears it.
    pub title_edit: Option<String>,
    /// The in-progress project-ref edit buffer. Empty string means clear; `None` means unchanged.
    pub project_ref_edit: Option<String>,
    /// The in-progress folder-ref edit buffer. Empty string means clear; `None` means unchanged.
    pub folder_ref_edit: Option<String>,
    /// The LOCAL-ONLY tag list. The backend `RichDocument` has NO tags field (MC-002), so add/remove
    /// mutate this in-memory list and are NEVER persisted; the panel shows a visible backend-gap banner.
    pub tags: Vec<String>,
    /// True once a title edit has been committed and a save (rename) should be dispatched. The host
    /// shell observes this, dispatches the rename through [`metadata_client::PropertiesRuntime`], and
    /// clears it (so it is a one-shot request, not a per-frame poll).
    pub pending_save: bool,
    /// The in-progress NEW-tag input buffer (the add affordance). `None` when not adding; `Some` while
    /// the inline tag TextEdit is open.
    pub new_tag_input: Option<String>,
    /// True for the first frame after opening the new-tag input, so the TextEdit gets focus once without
    /// stealing focus on every later frame and blocking blur commits.
    pub new_tag_focus_pending: bool,
}

impl PropertiesState {
    /// A fresh properties state over loaded metadata, no edit in progress, no local tags.
    pub fn new(doc_metadata: DocMetadata) -> Self {
        Self {
            doc_metadata,
            title_edit: None,
            project_ref_edit: None,
            folder_ref_edit: None,
            tags: Vec::new(),
            pending_save: false,
            new_tag_input: None,
            new_tag_focus_pending: false,
        }
    }

    /// Begin editing the title: seed the edit buffer from the current persisted title (idempotent — a
    /// no-op if an edit is already in progress so re-entry does not discard typed characters).
    pub fn begin_title_edit(&mut self) {
        if self.title_edit.is_none() {
            self.title_edit = Some(self.doc_metadata.title.clone());
        }
    }

    /// Commit the in-progress title edit (Enter / focus-lost). If the buffer differs from the persisted
    /// title (after trimming), mark [`Self::pending_save`] so the host dispatches a rename, and reflect
    /// the new title optimistically in `doc_metadata` so the field shows the typed value immediately.
    /// A blank or unchanged title is a no-op (no save). Returns true when a save was marked.
    pub fn commit_title_edit(&mut self) -> bool {
        let Some(edited) = self.title_edit.take() else {
            return false;
        };
        let trimmed = edited.trim();
        if trimmed.is_empty() || trimmed == self.doc_metadata.title {
            return false; // blank or unchanged -> no save (the backend rejects an empty title).
        }
        self.doc_metadata.title = trimmed.to_owned();
        self.pending_save = true;
        true
    }

    /// Begin editing the project ref, seeding the buffer from the loaded metadata.
    pub fn begin_project_ref_edit(&mut self) {
        if self.project_ref_edit.is_none() {
            self.project_ref_edit = Some(self.doc_metadata.project_ref.clone().unwrap_or_default());
        }
    }

    /// Commit the in-progress project-ref edit. Returns `Some(None)` to clear, `Some(Some(v))` to set,
    /// and `None` when no backend mutation is needed.
    pub fn commit_project_ref_edit(&mut self) -> Option<Option<String>> {
        let edited = self.project_ref_edit.take()?;
        let next = normalize_optional_ref(&edited);
        if next == self.doc_metadata.project_ref {
            return None;
        }
        self.doc_metadata.project_ref = next.clone();
        Some(next)
    }

    /// Begin editing the folder ref, seeding the buffer from the loaded metadata.
    pub fn begin_folder_ref_edit(&mut self) {
        if self.folder_ref_edit.is_none() {
            self.folder_ref_edit = Some(self.doc_metadata.folder_ref.clone().unwrap_or_default());
        }
    }

    /// Commit the in-progress folder-ref edit. Returns `Some(None)` to clear, `Some(Some(v))` to set,
    /// and `None` when no backend mutation is needed.
    pub fn commit_folder_ref_edit(&mut self) -> Option<Option<String>> {
        let edited = self.folder_ref_edit.take()?;
        let next = normalize_optional_ref(&edited);
        if next == self.doc_metadata.folder_ref {
            return None;
        }
        self.doc_metadata.folder_ref = next.clone();
        Some(next)
    }

    /// Add a tag to the LOCAL-ONLY list (MC-002: never persisted). Trims, ignores blank/duplicate tags,
    /// and returns true when a tag was appended.
    pub fn add_tag(&mut self, tag: impl Into<String>) -> bool {
        let tag = tag.into();
        let tag = tag.trim();
        if tag.is_empty() || self.tags.iter().any(|t| t == tag) {
            return false;
        }
        self.tags.push(tag.to_owned());
        true
    }

    /// Remove a tag from the LOCAL-ONLY list by value. Returns true when a tag was removed.
    pub fn remove_tag(&mut self, tag: &str) -> bool {
        let before = self.tags.len();
        self.tags.retain(|t| t != tag);
        self.tags.len() != before
    }

    /// Replace the loaded metadata after a backend round-trip (load / rename / move), preserving the
    /// local-only tag list and clearing any stale edit/save state for the new metadata.
    pub fn set_metadata(&mut self, doc_metadata: DocMetadata) {
        self.doc_metadata = doc_metadata;
        self.title_edit = None;
        self.project_ref_edit = None;
        self.folder_ref_edit = None;
        self.pending_save = false;
        self.new_tag_input = None;
        self.new_tag_focus_pending = false;
    }
}

fn normalize_optional_ref(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Format a backend ISO-8601 timestamp string (e.g. `"2026-06-19T14:32:00Z"` or
/// `"2026-06-19T14:32:00+00:00"`) as a human-readable LOCAL date like `"Jun 19, 2026 14:32"`.
/// Text that is not a time is returned unchanged.
pub fn format_iso_local(iso: &str) -> String {
    use chrono::{DateTime, Local};

    let Ok(parsed) = DateTime::parse_from_rfc3339(iso.trim()) else {
        // Unparseable input: surface the raw value rather than an empty/fake date (no fabrication).
        return iso.trim().to_owned();
    };
    let local: DateTime<Local> = parsed.with_timezone(&Local);
    collapse_double_space(&local.format("%b %e, %Y %H:%M").to_string())
}

/// `%e` is space-padded (`" 9"` for day 9), which yields a double space after the month. Collapse it so
/// `"Jun  9, 2026"` reads as `"Jun 9, 2026"`.
fn collapse_double_space(s: &str) -> String {
    s.replace("  ", " ")
}
