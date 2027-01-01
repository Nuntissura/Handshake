//! Edit or reading view, remembered for each document.

use std::collections::HashMap;

/// Which view a document is presented in.
///
/// `Edit` is the full MT-012 editable WYSIWYG surface (caret, selection, typing, formatting).
/// `Reading` is a clean, read-only rendered presentation of the SAME `DocModel` (no editing
/// affordances). Derives `serde` so [`ReadingModeStore`] round-trips through egui's persistence
/// layer; derives `Copy`/`Eq` so the host can cheaply compare + thread it as a `read_only` flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ViewMode {
    /// The editable WYSIWYG editor (the MT-012 default).
    Edit,
    /// The read-only rendered reading/preview view (the Obsidian "reading view" parity item).
    Reading,
}

impl ViewMode {
    /// The other mode (Edit <-> Reading). Used by [`ReadingModeStore::toggle`].
    pub fn toggled(self) -> Self {
        match self {
            ViewMode::Edit => ViewMode::Reading,
            ViewMode::Reading => ViewMode::Edit,
        }
    }

    /// True when this mode renders the document read-only (the `read_only` flag the renderer honors).
    pub fn is_read_only(self) -> bool {
        matches!(self, ViewMode::Reading)
    }

    /// The human/model-readable label for this mode's toggle segment.
    pub fn label(self) -> &'static str {
        match self {
            ViewMode::Edit => "Edit",
            ViewMode::Reading => "Reading",
        }
    }
}

impl Default for ViewMode {
    /// A document with no remembered choice opens in [`ViewMode::Edit`] (the editor default).
    fn default() -> Self {
        ViewMode::Edit
    }
}

/// A per-`document_id` map of the chosen [`ViewMode`]. Pure data (no egui dependency) so the
/// persistence + per-document-isolation logic is unit-testable without an `egui::Context`. Derives
/// `serde` + `Default` + `Clone` so egui's `get_persisted_mut_or_default` can round-trip it across
/// re-render and app restart (RISK-004 / MC-004: the choice is keyed PER document, never global).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReadingModeStore {
    /// document_id -> chosen mode. A document absent from the map defaults to [`ViewMode::Edit`]
    /// (so a never-toggled document opens editable, and a different document never inherits another
    /// document's Reading state — per-document isolation).
    modes: HashMap<String, ViewMode>,
}

impl ReadingModeStore {
    /// An empty store (every document defaults to [`ViewMode::Edit`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// The mode for `document_id`, defaulting to [`ViewMode::Edit`] when the document has no
    /// remembered choice (per-document isolation: an unknown document is Edit, not whatever another
    /// document was set to).
    pub fn get(&self, document_id: &str) -> ViewMode {
        self.modes.get(document_id).copied().unwrap_or_default()
    }

    /// Set `document_id` to `mode`. Keyed per document, so setting one document's mode never affects
    /// another's (RISK-004 / MC-004).
    pub fn set(&mut self, document_id: &str, mode: ViewMode) {
        self.modes.insert(document_id.to_owned(), mode);
    }

    /// True when `document_id` has a remembered (explicitly-set) choice. Distinguishes a document the
    /// operator has toggled from a never-seen document (which [`get`](Self::get) reports as the default
    /// `Edit`). WP-KERNEL-012 MT-035 wave-7: the host mount uses this to seed a FRESHLY-opened document
    /// from the reading-mode-default preference WITHOUT overriding a document's remembered choice.
    pub fn contains(&self, document_id: &str) -> bool {
        self.modes.contains_key(document_id)
    }

    /// WP-KERNEL-012 MT-035 wave-7: return `document_id`'s remembered mode, or — for a never-seen
    /// document — seed and return the reading-mode default (Reading when `default_reading`, else Edit). A
    /// document that already has a remembered choice is returned unchanged (the default never overrides a
    /// per-document toggle). The seed is written so the choice is stable across frames.
    pub fn ensure_seeded(&mut self, document_id: &str, default_reading: bool) -> ViewMode {
        if let Some(mode) = self.modes.get(document_id).copied() {
            return mode;
        }
        let seeded = if default_reading {
            ViewMode::Reading
        } else {
            ViewMode::Edit
        };
        self.modes.insert(document_id.to_owned(), seeded);
        seeded
    }

    /// Flip `document_id` between Edit and Reading and return the NEW mode. A document with no
    /// remembered choice toggles from its default (Edit) to Reading.
    pub fn toggle(&mut self, document_id: &str) -> ViewMode {
        let next = self.get(document_id).toggled();
        self.set(document_id, next);
        next
    }

    /// The number of documents with a remembered (non-default) choice. For tests/diagnostics.
    pub fn len(&self) -> usize {
        self.modes.len()
    }

    /// True when no document has a remembered choice.
    pub fn is_empty(&self) -> bool {
        self.modes.is_empty()
    }
}
