//! Comparing and merging two versions of a text.

use super::*;
use crate::editor_pane_factories::Comparison;
use crate::rich_editor::save::merge_view::NoteMergeView;

impl HandshakeApp {
    /// Shows two texts beside each other in the Diff/Merge pane. True when the pane opened.
    pub fn open_diff(
        &mut self,
        left: crate::code_editor::TextBuffer,
        right: crate::code_editor::TextBuffer,
        extension: &str,
    ) -> bool {
        let panel = crate::code_editor::DiffEditorPanel::diff(left, right, extension);
        self.show_comparison(Comparison::Texts(std::sync::Arc::new(panel)))
    }

    fn show_comparison(&mut self, comparison: Comparison) -> bool {
        self.set_comparison(comparison);
        self.open_content_on_active_pane(
            crate::editor_pane_factories::placeholder_pane_type(crate::editor_pane_factories::DIFF_MERGE_PANE_LABEL),
            None,
        )
    }

    fn set_comparison(&self, comparison: Comparison) {
        *self.editor_mounts.secondary.diff_slot.lock().unwrap_or_else(|error| error.into_inner()) = comparison;
    }

    /// Opens the merge of the note in front when its save met a newer version on the server. Both versions are
    /// whole notes without a known common one, so the person chooses at every difference. Without a conflict the
    /// pane is emptied and this returns false.
    pub(super) fn open_diff_from_save_conflict(&mut self) -> bool {
        use crate::rich_editor::save::save_manager::SaveState;
        use handshake_app_state_document_lifecycle::notes::{ConflictInput, DiffEffect, conflict_diff};

        let note = self.active_rich_state();
        let merge = {
            let state = note.lock().unwrap_or_else(|error| error.into_inner());
            let input = match state.save.as_ref().map(|save| &save.state) {
                Some(SaveState::Conflict { server, local_content }) => ConflictInput::Conflict {
                    server: server.content_json.as_ref(),
                    local: local_content,
                },
                Some(SaveState::ConfirmKeepYours { server, local_content }) => ConflictInput::ConfirmKeepYours {
                    server: server.content_json.as_ref(),
                    local: local_content,
                },
                _ => ConflictInput::OtherOrAbsent,
            };
            match conflict_diff(input, &serde_json::Value::Null) {
                DiffEffect::Clear => None,
                DiffEffect::Open { server, local } => {
                    Some(NoteMergeView::new(Arc::downgrade(&note), server.clone(), local.clone()))
                }
            }
        };
        match merge {
            None => {
                self.set_comparison(Comparison::None);
                false
            }
            Some(Ok(merge)) => self.show_comparison(Comparison::Note(merge)),
            Some(Err(error)) => self.show_comparison(Comparison::Said(format!(
                "One of the two versions cannot be read, so they cannot be merged: {error}. Keep yours or Keep server in the note still works."
            ))),
        }
    }
}
