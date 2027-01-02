//! Which pane a command, a save or a paste is meant for.

use super::*;

impl HandshakeApp {
    pub(super) fn code_command_source_is_open(&self, command: &CodeEditorHostCommand) -> bool {
        let matches_document = |tab: &TabState| {
            if !matches!(tab.pane_type, PaneType::CodeSymbol) {
                return false;
            }
            let requested = tab.content_id.as_deref().unwrap_or_default();
            let mounted = if self.editor_mounts.code_documents.contains(requested) {
                requested
            } else {
                ""
            };
            mounted == command.document_id
        };
        if let Some(pane_id) = command.pane_id.as_ref() {
            self.tab_bar_states
                .get(pane_id)
                .is_some_and(|bar| bar.tabs.iter().any(matches_document))
        } else {
            self.tab_bar_states
                .values()
                .any(|bar| bar.tabs.iter().any(matches_document))
        }
    }

    pub(super) fn pane_type_for(&self, pane_id: &PaneId) -> Option<PaneType> {
        self.tab_bar_states
            .get(pane_id)
            .and_then(|bar| bar.active())
            .map(|tab| tab.pane_type.clone())
            .or_else(|| {
                self.pane_registry
                    .lock()
                    .ok()
                    .and_then(|reg| reg.get(pane_id).map(|record| record.pane_type.clone()))
            })
    }

    pub(super) fn editor_target_for_pane_type(pane_type: &PaneType) -> Option<ActiveEditorTarget> {
        match pane_type {
            PaneType::CodeSymbol => Some(ActiveEditorTarget::Code),
            PaneType::LoomWikiPage => Some(ActiveEditorTarget::Rich),
            _ => None,
        }
    }

    pub(super) fn focused_editor_target(&self, ctx: &egui::Context) -> Option<ActiveEditorTarget> {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let focus_owner: Option<PaneId> =
            crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
                .flatten();
        let focus_owner = focus_owner?;
        self.editor_target_for_pane(&focus_owner)
    }

    /// The pane CUT / COPY / PASTE act on.
    ///
    /// Clipboard commands follow the CARET, so the pane that last had it wins over the shell's `active_pane`
    /// bookkeeping: an operator or out-of-process agent can move the caret into another editor without
    /// `active_pane` following, and a stale selection there must not take the Ctrl+V. It wins only while
    /// that pane shows the default editor, and never when [`Self::command_pane`] has no editor at all.
    pub(super) fn clipboard_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        let chosen = self.command_pane(ctx)?;
        Some(self.default_editor_with_caret(ctx).unwrap_or(chosen))
    }

    /// The popped-out pane whose window has the focus.
    pub(super) fn focused_popout_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        if ctx.input(|input| input.viewport().focused.unwrap_or(input.focused)) {
            return None;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
            .flatten()
            .filter(|pane_id| self.popout_manager.is_popped_out(pane_id))
    }

    /// The pane in front of the person: a popped-out editor while its window has the focus, else the
    /// active pane.
    pub(super) fn front_pane(&self) -> Option<PaneId> {
        self.frame_ctx
            .as_ref()
            .and_then(|ctx| self.focused_popout_pane(ctx))
            .filter(|pane_id| self.editor_target_for_pane(pane_id).is_some())
            .or_else(|| self.active_pane.clone())
    }

    /// The one place that chooses the target of menu, palette and keyboard commands: the pane whose editor
    /// they read and write, which is the pane in front. Without an editor there they reach only the default
    /// editor (the start note, or the code pane without a file), so they go to the pane that last had the
    /// caret only while it shows that one. Otherwise there is no target and they are disabled. The Journal
    /// page has a note of its own, so from there nothing goes into an editor in another pane.
    pub(super) fn command_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        if let Some((view, _)) = self.focused_handpick_note_binding() {
            return Some(Arc::from(view));
        }
        let front = self.front_pane();
        if front.as_ref().is_some_and(|pane_id| self.shows_journal(pane_id)) {
            return None;
        }
        front
            .filter(|pane_id| self.editor_target_for_pane(pane_id).is_some())
            .or_else(|| self.default_editor_with_caret(ctx))
    }

    /// The pane Save writes: the target of the other commands, and without one the pane that shows the only
    /// note with unsaved text. A note behind another tab or a maximized pane is never chosen.
    pub(super) fn save_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        use crate::pane_header::NoteSaveState::{Failed, NotSaved};
        if let Some(pane_id) = self.command_pane(ctx) {
            return Some(pane_id);
        }
        if self.front_pane().is_some_and(|pane_id| self.shows_journal(&pane_id)) {
            return None;
        }
        let note = |tab: &TabState| {
            matches!(tab.pane_type, PaneType::LoomWikiPage).then(|| tab.content_id.clone().unwrap_or_default())
        };
        let unsaved: std::collections::BTreeSet<String> = self
            .tab_bar_states
            .values()
            .flat_map(|bar| bar.tabs.iter().filter_map(note))
            .filter(|document| {
                let state = self.editor_mounts.rich_documents.note_save_state(document);
                matches!(state, Some(NotSaved | Failed))
            })
            .collect();
        let only = unsaved.first().filter(|_| unsaved.len() == 1)?;
        self.tab_bar_states
            .iter()
            .filter(|(pane_id, bar)| {
                bar.active().and_then(note).as_ref() == Some(only) && !self.pane_is_hidden(pane_id)
            })
            .map(|(pane_id, _)| pane_id.clone())
            .min()
    }

    pub(super) fn pane_is_hidden(&self, pane_id: &PaneId) -> bool {
        // A busy layout counts as hidden.
        self.kumihimo_host
            .as_ref()
            .is_some_and(|owner| owner.try_lock().map_or(true, |owner| owner.is_hidden(pane_id)))
    }

    /// The kind of editor in [`Self::command_pane`].
    pub(super) fn active_editor_target(&self, ctx: &egui::Context) -> Option<ActiveEditorTarget> {
        self.editor_target_for_pane(&self.command_pane(ctx)?)
    }

    /// The pane that last had the caret, while it shows the default editor.
    pub(super) fn default_editor_with_caret(&self, ctx: &egui::Context) -> Option<PaneId> {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let owner: PaneId =
            crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
                .flatten()?;
        let shows_default = self
            .tab_bar_states
            .get(&owner)
            .and_then(TabBarState::active)
            .is_none_or(|tab| tab.content_id.as_deref().is_none_or(str::is_empty));
        (shows_default && self.editor_target_for_pane(&owner).is_some()).then_some(owner)
    }

    pub(super) fn editor_target_for_pane(&self, pane_id: &PaneId) -> Option<ActiveEditorTarget> {
        if self.focused_handpick_note_binding()
            .is_some_and(|(view, _)| view == pane_id.as_ref()) {
            return Some(ActiveEditorTarget::Rich);
        }
        if self.pane_is_empty(pane_id) {
            return None;
        }
        self.pane_type_for(pane_id)
            .as_ref()
            .and_then(Self::editor_target_for_pane_type)
    }

    /// A pane whose last tab was closed has no editor, whatever its record still says.
    pub(super) fn pane_is_empty(&self, pane_id: &PaneId) -> bool {
        self.tab_bar_states.get(pane_id).is_some_and(|bar| bar.tabs.is_empty())
    }

    /// WP-KERNEL-012 MT-071: whether the FOCUSED pane this frame is the mounted code editor
    /// (`PaneType::CodeSymbol`). Reads the MT-035 [`InteractionBus`](crate::interop::InteractionBus)
    /// focus owner (the SAME focus seam the unified-undo enable predicates use) and resolves it against
    /// the pane registry. The editor status-bar segments render ONLY when this is true, so they HIDE the
    /// moment a non-code pane takes focus (AC-005) and never carry stale editor metadata. A contended bus
    /// lock or poisoned registry fails closed (no segments this frame, re-evaluated next frame).
    pub(super) fn focused_pane_is_code_editor(&self, ctx: &egui::Context) -> bool {
        self.focused_editor_target(ctx) == Some(ActiveEditorTarget::Code)
    }

    /// WP-KERNEL-012 MT-071: the live editor file-metadata snapshot for the status-bar segments, or
    /// `None` when the focused pane is NOT a code editor (so the cluster hides — AC-005). Built each frame
    /// from the SAME mounted [`CodeEditorPanel`](crate::code_editor::panel::CodeEditorPanel) the host
    /// drives (the single doc-model source of truth — RISK-004), so the segments reflect the active
    /// document's real language / EOL / indent / encoding / whitespace state and never a parallel store.
    pub(super) fn editor_segment_state(&self, ctx: &egui::Context) -> Option<EditorMetaSegmentState> {
        let panel = self.focused_pane_is_code_editor(ctx)
            .then(|| self.active_mounted_code_panel());
        CodeEditorPanel::sync_language_picker_target(ctx, panel.as_ref());
        panel.map(|panel| EditorMetaSegmentState::from_panel(&panel))
    }
}
