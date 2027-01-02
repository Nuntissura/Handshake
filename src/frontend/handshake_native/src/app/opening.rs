//! Opening something in a tab, or going to the tab that shows it already.

use super::*;

impl HandshakeApp {
    /// Opens a tab and starts what its page needs: the text of a note, the sidebar of a block, a collection.
    fn open_tab(&mut self, place: Place, asked: PaneType, content_id: Option<String>, label: Option<&str>) -> Option<PaneType> {
        let id = content_id.clone().filter(|id| !id.is_empty());
        let block = asked == PaneType::LoomBlock;
        let kind = page_of(asked, content_id.as_deref());
        let tab = TabState { content_id, label_override: label.map(str::to_owned), ..TabState::new(kind.clone()) };
        let pane = self.panes.open(place, tab)?;
        let Some(id) = id else { return Some(kind) };
        // A note that was open before is read again too: its draft is looked for while it loads.
        if kind == PaneType::LoomWikiPage && !crate::editor_pane_factories::is_new_note_id(&id) {
            self.invalidate_rich_document_view_load(&pane, &id);
        }
        if block {
            self.editor_mounts.secondary.sidebar.show_block(&id);
        }
        if kind == Self::block_collections_pane_type() {
            self.editor_mounts.secondary.collection.show(&id);
        }
        Some(kind)
    }

    /// Opens it where it is shown already, else in the pane that fits it best. Returns the name of the page.
    pub(super) fn open_navigator_tab(&mut self, kind: PaneType, content_id: String, label: &str) -> Option<String> {
        self.open_tab(Place::Shown, kind, Some(content_id), Some(label)).map(|kind| kind.label())
    }

    /// Opens it in this pane, and nowhere when the pane is gone.
    pub(super) fn open_navigator_tab_in_pane(&mut self, pane: &str, kind: PaneType, content_id: String, label: &str) -> Option<String> {
        self.open_tab(Place::Pane(pane.into()), kind, Some(content_id), Some(label)).map(|kind| kind.label())
    }

    pub(super) fn open_content_on_active_pane(&mut self, kind: PaneType, content_id: Option<String>) -> bool {
        self.open_tab(Place::Front, kind, content_id, None).is_some()
    }

    pub(super) fn open_content_on_pane(&mut self, pane: PaneId, kind: PaneType, content_id: Option<String>) -> bool {
        self.open_tab(Place::Pane(pane), kind, content_id, None).is_some()
    }

    /// Goes to a code page before the file of a symbol is known, so that no tab is left for the symbol itself.
    pub(super) fn focus_code_page(&mut self, place: Place) -> Option<String> {
        self.panes.show_kind(place, &PaneType::CodeSymbol)?;
        self.active_mounted_code_panel().request_text_focus();
        Some(PaneType::CodeSymbol.label())
    }

    /// Opens a file in the pane that asked for it. A pane in a window of its own does not come to the front here.
    pub(super) fn open_code_document_tab_on_origin(&mut self, origin: Option<PaneId>, content_id: String, label: &str) -> bool {
        let Some(pane) = origin.or_else(|| self.panes.best_for(&PaneType::CodeSymbol)) else { return false };
        let front = self.panes.active.clone();
        let opened = self.open_tab(Place::Pane(pane.clone()), PaneType::CodeSymbol, Some(content_id), Some(label)).is_some();
        if self.popout_manager.is_popped_out(&pane) {
            self.panes.active = front;
        }
        opened
    }

    /// Map a `NavigateToTab` payload (the React `PaneTabId` string) onto the native [`PaneType`] and
    /// open it on the active pane (MT-015 RUN/HELP menus). Returns `true` if the pane state changed.
    /// An unknown id is a safe no-op (returns `false`) rather than a panic.
    pub(super) fn navigate_to_tab(&mut self, tab_id: &str) -> bool {
        let pane_type = match tab_id {
            "inference-lab" => PaneType::InferenceLab,
            "flight-recorder" => PaneType::FlightRecorder,
            "user-manual" => PaneType::UserManual,
            "swarm" => PaneType::Swarm,
            "swarm-lane-diagnostics" => PaneType::SwarmLaneDiagnostics,
            "operator-chat" => PaneType::OperatorChatLaunch,
            "wp1-orchestration-console" => PaneType::Wp1OrchestrationConsole,
            _ => return false,
        };
        self.open_content_on_active_pane(pane_type, None)
    }

    /// The outline has a pane of its own beside the note, with a tab like every other pane: a pane
    /// without one cannot be saved with the layout.
    pub(super) fn open_outline(&mut self) {
        let outline = PaneId::from(crate::pane_registry::OUTLINE_PANE_ID);
        let kind = crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::OUTLINE_PANE_LABEL,
        );
        let shown = self.panes.bars.get(&outline)
            .and_then(|bar| bar.tabs.iter().find(|tab| tab.pane_type == kind))
            .map(|tab| tab.content_id.clone());
        let document = match self.active_rich_document_binding() {
            Some((pane, document)) => {
                self.editor_mounts.rich_documents.set_active_view(Some(&document), Some(&pane));
                Some(document)
            }
            None => shown.clone().flatten(),
        };
        if shown.as_ref() != Some(&document) {
            *self.editor_mounts.secondary.outline_panel.lock().unwrap_or_else(|p| p.into_inner()) =
                crate::rich_editor::outline_panel::OutlinePanel::new();
        }
        let bar = self.panes.bars.entry(outline.clone())
            .or_insert_with(|| TabBarState::new(outline.clone(), Vec::new()));
        bar.active_index = match bar.tabs.iter().position(|tab| tab.pane_type == kind) {
            Some(index) => index,
            None => {
                bar.tabs.push(TabState::new(kind));
                bar.tabs.len() - 1
            }
        };
        bar.tabs[bar.active_index].content_id = document.clone();
        let mut registry = self.pane_registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry.get(&outline).is_none() {
            crate::pane_registry::register_outline_pane(&mut registry, self.active_project_id.clone(), document);
        }
    }
}
