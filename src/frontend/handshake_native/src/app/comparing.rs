//! Comparing and merging two versions of a text.

use super::*;

impl HandshakeApp {
    /// WP-KERNEL-012 MT-009 REMEDIATION: the shell open-diff route — construct a REAL two-way
    /// [`DiffEditorPanel`](crate::code_editor::DiffEditorPanel) from `left`/`right` into the mounted
    /// `diff_slot` (the SAME slot the registered `DiffMergePaneMount` renders) and open the Diff/Merge
    /// pane on the active pane. Previously `diff_slot` was never populated, so the pane was a permanent
    /// empty state. Returns `true` when the pane opened.
    pub fn open_diff(
        &mut self,
        left: crate::code_editor::TextBuffer,
        right: crate::code_editor::TextBuffer,
        extension: &str,
    ) -> bool {
        let panel = std::sync::Arc::new(crate::code_editor::DiffEditorPanel::diff(
            left, right, extension,
        ));
        self.install_diff_panel(panel)
    }

    /// WP-KERNEL-012 MT-009 REMEDIATION: the shell open-merge route — construct a REAL three-way merge
    /// [`DiffEditorPanel`](crate::code_editor::DiffEditorPanel) (base/local/remote, per-conflict accept
    /// controls) into the mounted `diff_slot` and open the Diff/Merge pane.
    pub fn open_merge(
        &mut self,
        base: crate::code_editor::TextBuffer,
        local: crate::code_editor::TextBuffer,
        remote: crate::code_editor::TextBuffer,
        extension: &str,
    ) -> bool {
        let panel = std::sync::Arc::new(crate::code_editor::DiffEditorPanel::merge(
            base, local, remote, extension,
        ));
        self.install_diff_panel(panel)
    }

    /// Install a constructed diff/merge panel into the mounted `diff_slot` and open the pane.
    pub(super) fn install_diff_panel(
        &mut self,
        panel: std::sync::Arc<crate::code_editor::DiffEditorPanel>,
    ) -> bool {
        if let Ok(mut slot) = self.editor_mounts.secondary.diff_slot.lock() {
            *slot = Some(panel);
        }
        self.open_content_on_active_pane(
            crate::editor_pane_factories::placeholder_pane_type(
                crate::editor_pane_factories::DIFF_MERGE_PANE_LABEL,
            ),
            None,
        )
    }

    /// Clear the mounted diff/merge slot so the registered Diff/Merge pane renders its honest empty state
    /// instead of a stale conflict diff from a previous open.
    pub(super) fn clear_diff_panel(&self) {
        if let Ok(mut slot) = self.editor_mounts.secondary.diff_slot.lock() {
            *slot = None;
        }
    }

    /// WP-KERNEL-012 MT-009 REMEDIATION: when the mounted rich document's SaveManager sits in a save
    /// CONFLICT, build the REAL server-vs-local diff into `diff_slot` (deterministic pretty-JSON
    /// projections of the two content trees — the two real buffers the shell holds; base is unknown to
    /// the save protocol, so this is the honest TWO-way diff, not a fabricated three-way). Returns
    /// `true` when a conflict diff was installed; `false` after clearing the mounted diff slot when no
    /// conflict is open.
    ///
    /// WP-KERNEL-012 wave-6 (S6 item 2): the conflict DIALOG's own "Open merge" button
    /// (`conflict-open-merge`, in `rich_editor/save/conflict_ui.rs`) now reaches this route: the button
    /// raises an egui-memory request, and [`drive_editor_mounts`](Self::drive_editor_mounts) drains it
    /// each frame and calls this, so the dialog's Open-merge and the palette `View: Diff / Merge` open the
    /// SAME real server-vs-local diff. (A `ConflictOutcome::OpenMerge` enum variant would force a match arm
    /// in the rich pane host, which is out of this lane — the memory signal keeps the wiring in-lane.)
    pub(super) fn open_diff_from_save_conflict(&mut self) -> bool {
        use crate::rich_editor::save::save_manager::SaveState;
        use handshake_app_state_document_lifecycle::notes::{ConflictInput, DiffEffect, conflict_diff};

        let (server_text, local_text) = {
            let rich_state = self.active_rich_state();
            let state = rich_state.lock().unwrap_or_else(|p| p.into_inner());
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
                DiffEffect::Clear => {
                    self.clear_diff_panel();
                    return false;
                }
                DiffEffect::Open { server, local } => (
                    serde_json::to_string_pretty(server).unwrap_or_else(|_| "null".to_owned()),
                    serde_json::to_string_pretty(local).unwrap_or_default(),
                ),
            }
        };
        let server = crate::code_editor::TextBuffer::new(&server_text);
        let local = crate::code_editor::TextBuffer::new(&local_text);
        self.open_diff(server, local, "json")
    }
}
