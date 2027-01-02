//! Closing tabs, after the question about unsaved text.

use super::*;

impl HandshakeApp {
    /// Close the active tab on the active (or fallback) pane (MT-015 FILE > Close Tab). Returns `true`
    /// if a tab was removed. Pinned tabs are protected by [`TabBarState::close_tab`] (no-op). With no
    /// active pane, the deterministic fallback target ([`module_target_pane`](Self::module_target_pane))
    /// is used so the menu item still acts on a sensible pane.
    pub(super) fn close_active_tab(&mut self) -> bool {
        let Some(target) = self.module_target_pane() else {
            return false;
        };
        let index = self
            .tab_bar_states
            .get(&target)
            .and_then(|bar| bar.active().map(|_| bar.active_index));
        index.is_some_and(|index| self.request_tab_close(target, index))
    }

    pub(super) fn request_tab_close(&mut self, pane_id: PaneId, index: usize) -> bool {
        let Some(tab) = self
            .tab_bar_states
            .get(&pane_id)
            .and_then(|bar| bar.tabs.get(index))
            .cloned()
        else {
            return false;
        };
        if tab.pinned {
            return false;
        }
        if matches!(tab.pane_type, PaneType::CodeSymbol) && tab.dirty {
            let Some(document_key) = self.code_document_key_for_tab(&tab) else {
                return false;
            };
            self.pending_dirty_code_tab_close = Some(document_key);
            self.quick_switcher_nav_status = Some(format!(
                "Unsaved changes in {}: Save, Discard, or Cancel before closing",
                tab.label()
            ));
            return false;
        }
        if self.keep_new_note_open(&pane_id, &tab) {
            return false;
        }
        self.close_tab_now(pane_id, index)
    }

    pub(super) fn resume_pending_tab_close_batch(&mut self) {
        while let Some((pane_id, index)) = resume_close(
            &mut self.pending_tab_close_batch,
            &self.tab_bar_states,
            |bar| &bar.tabs,
            |tab| (&tab.pane_type, tab.content_id.as_deref()),
        ) {
            let _ = self.request_tab_close(pane_id, index);
            if self.pending_dirty_code_tab_close.is_some() || self.new_notes.holds_a_close() {
                break;
            }
        }
    }

    pub(super) fn code_document_key_for_tab(&self, tab: &TabState) -> Option<String> {
        if !matches!(tab.pane_type, PaneType::CodeSymbol) {
            return None;
        }
        let content_id = tab.content_id.as_deref().unwrap_or_default();
        if self.editor_mounts.code_documents.contains(content_id) {
            return Some(content_id.to_owned());
        }
        let panel = self
            .editor_mounts
            .code_documents
            .panel_for_content_id((!content_id.is_empty()).then_some(content_id));
        let path = panel.file_path();
        if path.trim().is_empty() {
            None
        } else {
            Some(code_path::key(std::path::Path::new(&path)))
        }
    }

    pub(super) fn find_code_tab_by_document_key(&self, document_key: &str) -> Option<(PaneId, usize)> {
        let mut pane_ids: Vec<PaneId> = self.tab_bar_states.keys().cloned().collect();
        pane_ids.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        pane_ids.into_iter().find_map(|pane_id| {
            self.tab_bar_states.get(&pane_id).and_then(|bar| {
                bar.tabs.iter().enumerate().find_map(|(index, tab)| {
                    (self.code_document_key_for_tab(tab).as_deref() == Some(document_key))
                        .then(|| (pane_id.clone(), index))
                })
            })
        })
    }

    pub(super) fn close_tab_now(&mut self, pane_id: PaneId, index: usize) -> bool {
        let bar = self.tab_bar_states.get(&pane_id);
        let tab = bar.and_then(|bar| bar.tabs.get(index)).cloned();
        let closes_active_diagnostics = bar.is_some_and(|bar| {
            bar.active_index == index && tab.as_ref()
                .is_some_and(|tab| tab.pane_type == PaneType::SwarmLaneDiagnostics)
        });
        let closed = self
            .tab_bar_states
            .get_mut(&pane_id)
            .is_some_and(|bar| bar.close_tab(index));
        if !closed {
            return false;
        }
        if closes_active_diagnostics {
            self.retain_lane_diagnostics_state(&|mounted| mounted != &pane_id);
        }
        let Some(tab) = tab else { return true };
        if matches!(tab.pane_type, PaneType::LoomWikiPage) {
            if let Some(document_id) = tab.content_id.as_deref().filter(|id| !id.is_empty()) {
                let remaining_panes = self.retained_rich_document_views(document_id);
                if let Some(closed) = self.editor_mounts.rich_documents.retire_closed_view(
                    document_id,
                    pane_id.as_ref(),
                    &remaining_panes,
                ) {
                    self.forget_undo_document(&closed);
                }
                if !remaining_panes.iter().any(|id| id == pane_id.as_ref()) {
                    let view = (pane_id.as_ref().to_owned(), document_id.to_owned());
                    let _ = self.note_loads.update(self.frame_counter, NoteEvent::Retire(&view));
                }
            }
        }
        let Some(document_key) = self.code_document_key_for_tab(&tab) else {
            return true;
        };
        let still_open = self.tab_bar_states.values().any(|bar| {
            bar.tabs.iter().any(|candidate| {
                self.code_document_key_for_tab(candidate).as_deref() == Some(document_key.as_str())
            })
        });
        if !still_open {
            let content_id = tab.content_id.unwrap_or_default();
            let panel = if content_id.is_empty() {
                let panel = self.editor_mounts.code_documents.base_panel();
                panel.uninstall_editor_action_registry();
                Some(panel)
            } else {
                self.editor_mounts
                    .code_documents
                    .remove_document(&content_id)
            };
            if let Some(panel) = panel {
                // The code pane without a file keeps its text, and with it its history.
                if !content_id.is_empty() {
                    self.forget_undo_document(&panel.undo_key());
                }
            }
            self.code_saves.note_blocks.bound.remove(&content_id);
            self.code_saves.note_blocks.saving.remove(&content_id);
            // A save that was still waiting goes with the tab: the person gave the text up.
            self.code_saves.state.forget(&document_key);
            self.close_code_document(&document_key);
            self.code_opening.sources.forget(&document_key);
        }
        true
    }
}
