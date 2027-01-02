//! Opening something in a tab, or going to the tab that shows it already.

use super::*;

impl HandshakeApp {
    /// Open a `(PaneType, content_id)` tab on the module-target pane, labelled `label`, and make it the
    /// active tab + pane. The shared tab-open primitive behind the [`ShellNavigator`] arms: it
    /// de-duplicates by `(pane_type, content_id)` via `insert_tab`, activates the resulting tab, and
    /// focuses the pane. Returns the surface name on success, or `None` when there is no pane to open on
    /// (a headless empty surface) so the navigator can map that to [`NavDispatchOutcome::NoTargetPane`].
    pub(super) fn open_navigator_tab(
        &mut self,
        pane_type: PaneType,
        content_id: String,
        label: &str,
    ) -> Option<String> {
        let sidebar_block_to_bind =
            if matches!(pane_type, PaneType::LoomBlock) && !content_id.is_empty() {
                Some(content_id.clone())
            } else {
                None
            };
        let pane_type = page_of(pane_type, Some(&content_id));
        let surface = pane_type.label();
        let existing_tab_pane = self.navigator_existing_tab_pane(&pane_type, &content_id);
        let pane_id = existing_tab_pane
            .clone()
            .or_else(|| self.navigator_target_pane(&pane_type))?;
        // Reopening a Notes document MUST re-dispatch its authoritative load, even when a tab for it
        // already exists.
        //
        // `existing_tab_pane.is_none() &&` was added at 459cd055 ("wait for active notes save
        // readiness") and silently broke every REOPEN path: `navigator_existing_tab_pane` matches on
        // pane_type + content_id, so a second open of the same document always resolves to a tab and
        // skipped the invalidate. Without it `mark_view_loading` never runs, `is_view_ready` stays
        // true, and the per-frame dispatcher refuses to load (app.rs:15980-15995) — so no second
        // GET /knowledge/documents/:id, no rebuilt DraftManager, and no `check_on_mount()`. Draft
        // recovery on a second open could not fire at all.
        //
        // This restores the pre-459cd055 behaviour and matches the exact-pane sibling
        // `open_navigator_tab_in_pane`, which invalidates unconditionally for LoomWikiPage — the two
        // entry points had drifted apart.
        //
        let doc_to_reload = if matches!(pane_type, PaneType::LoomWikiPage) && !content_id.is_empty()
        {
            Some(content_id.clone())
        } else {
            None
        };
        if let Some(bar) = self.tab_bar_states.get_mut(&pane_id) {
            let tab = TabState {
                pane_type,
                content_id: Some(content_id),
                pinned: false,
                dirty: false,
                label_override: Some(label.to_owned()),
            };
            let idx = bar.insert_tab(tab);
            bar.activate(idx);
        }
        self.active_pane = Some(pane_id.clone());
        if let Some(document_id) = doc_to_reload.as_deref() {
            self.invalidate_rich_document_view_load(pane_id.as_ref(), document_id);
        }
        if let Some(block_id) = sidebar_block_to_bind.as_deref() {
            self.editor_mounts.secondary.sidebar.show_block(block_id);
        }
        Some(surface)
    }

    /// Exact-pane counterpart used only by pane-addressed NavigationTarget requests. Unlike the
    /// general quick-switcher path, this never falls back to another live pane when `pane_id` is stale.
    pub(super) fn open_navigator_tab_in_pane(
        &mut self,
        pane_id: &str,
        pane_type: PaneType,
        content_id: String,
        label: &str,
    ) -> Option<String> {
        let pane_id = self
            .tab_bar_states
            .keys()
            .find(|candidate| candidate.as_ref() == pane_id)
            .cloned()?;
        let pane_type = page_of(pane_type, Some(&content_id));
        let surface = pane_type.label();
        let doc_to_reload = (matches!(pane_type, PaneType::LoomWikiPage) && !content_id.is_empty())
            .then(|| content_id.clone());
        let bar = self.tab_bar_states.get_mut(&pane_id)?;
        let index = bar.insert_tab(TabState {
            pane_type,
            content_id: Some(content_id),
            pinned: false,
            dirty: false,
            label_override: Some(label.to_owned()),
        });
        bar.activate(index);
        self.active_pane = Some(pane_id.clone());
        if let Some(document_id) = doc_to_reload.as_deref() {
            self.invalidate_rich_document_view_load(pane_id.as_ref(), document_id);
        }
        Some(surface)
    }

    /// Focus the mounted code surface without minting a symbol-identity tab. A code-reference click is
    /// resolved asynchronously to a canonical file document; retaining an intermediate tab keyed by the
    /// symbol id would leave an inert tab behind after that file opens. Reuse the currently active code
    /// tab in the deterministic code pane, or seed one content-less code tab when the surface is absent.
    pub(super) fn focus_code_navigation_surface(&mut self) -> Option<String> {
        let pane_type = PaneType::CodeSymbol;
        let active_code_pane = self.active_pane.as_ref().and_then(|pane_id| {
            self.tab_bar_states
                .get(pane_id)
                .and_then(TabBarState::active)
                .is_some_and(|tab| tab.pane_type == pane_type)
                .then(|| pane_id.clone())
        });
        let pane_id = active_code_pane
            .or_else(|| self.navigator_existing_surface_pane(&pane_type))
            .or_else(|| self.navigator_target_pane(&pane_type))?;
        let bar = self.tab_bar_states.get_mut(&pane_id)?;
        let index = if bar.active().is_some_and(|tab| tab.pane_type == pane_type) {
            bar.active_index
        } else if let Some(index) = bar.tabs.iter().position(|tab| tab.pane_type == pane_type) {
            index
        } else {
            bar.insert_tab(TabState::new(pane_type.clone()))
        };
        bar.activate(index);
        self.active_pane = Some(pane_id);
        self.active_mounted_code_panel().request_text_focus();
        Some(pane_type.label())
    }

    pub(super) fn focus_code_navigation_surface_in_pane(&mut self, pane_id: &str) -> Option<String> {
        let pane_id = self
            .tab_bar_states
            .keys()
            .find(|candidate| candidate.as_ref() == pane_id)
            .cloned()?;
        let pane_type = PaneType::CodeSymbol;
        let bar = self.tab_bar_states.get_mut(&pane_id)?;
        let index = if bar.active().is_some_and(|tab| tab.pane_type == pane_type) {
            bar.active_index
        } else if let Some(index) = bar.tabs.iter().position(|tab| tab.pane_type == pane_type) {
            index
        } else {
            bar.insert_tab(TabState::new(pane_type.clone()))
        };
        bar.activate(index);
        self.active_pane = Some(pane_id);
        self.active_mounted_code_panel().request_text_focus();
        Some(pane_type.label())
    }

    /// Open a code target in the pane that issued the navigation. Detached panes keep their own tab
    /// stack and never redirect a background hit into whichever docked pane happens to be active.
    pub(super) fn open_code_document_tab_on_origin(
        &mut self,
        origin_pane: Option<PaneId>,
        content_id: String,
        label: &str,
    ) -> bool {
        let Some(pane_id) =
            origin_pane.or_else(|| self.navigator_target_pane(&PaneType::CodeSymbol))
        else {
            return false;
        };
        let Some(bar) = self.tab_bar_states.get_mut(&pane_id) else {
            return false;
        };
        let index = bar.insert_tab(TabState {
            pane_type: PaneType::CodeSymbol,
            content_id: Some(content_id),
            pinned: false,
            dirty: false,
            label_override: Some(label.to_owned()),
        });
        bar.activate(index);
        if !self.popout_manager.is_popped_out(&pane_id) {
            self.active_pane = Some(pane_id);
        }
        true
    }

    /// Target pane for navigation-bus opens. If the operator has focused a pane, route there. If no
    /// active pane exists yet (fresh launch / model-open path), prefer a pane that already hosts the
    /// requested surface so "open document" uses the seeded Notes pane and "open symbol" uses the seeded
    /// code pane instead of duplicating a second editor in pane-a. Falls back to the existing deterministic
    /// module target when no matching surface is open.
    pub(super) fn navigator_target_pane(&self, pane_type: &PaneType) -> Option<PaneId> {
        if let Some(active) = &self.active_pane {
            if self
                .tab_bar_states
                .get(active)
                .and_then(|bar| bar.active())
                .is_some_and(|tab| tab.pane_type == *pane_type)
            {
                return Some(active.clone());
            }
        }
        if matches!(pane_type, PaneType::LoomWikiPage) {
            if let Some(pane_id) = self.navigator_existing_surface_pane(pane_type) {
                return Some(pane_id);
            }
        }
        if let Some(active) = &self.active_pane {
            if self.tab_bar_states.contains_key(active) {
                return Some(active.clone());
            }
        }
        self.navigator_existing_surface_pane(pane_type)
            .or_else(|| self.module_target_pane())
    }

    pub(super) fn navigator_existing_tab_pane(
        &self,
        pane_type: &PaneType,
        content_id: &str,
    ) -> Option<PaneId> {
        let mut candidates: Vec<PaneId> = self
            .tab_bar_states
            .iter()
            .filter(|(_, bar)| {
                bar.tabs.iter().any(|tab| {
                    tab.pane_type == *pane_type && tab.content_id.as_deref() == Some(content_id)
                })
            })
            .map(|(pane_id, _)| pane_id.clone())
            .collect();
        candidates.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        candidates.into_iter().next()
    }

    pub(super) fn navigator_existing_surface_pane(&self, pane_type: &PaneType) -> Option<PaneId> {
        let mut candidates: Vec<PaneId> = self
            .tab_bar_states
            .iter()
            .filter(|(_, bar)| bar.tabs.iter().any(|tab| tab.pane_type == *pane_type))
            .map(|(pane_id, _)| pane_id.clone())
            .collect();
        candidates.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        candidates.into_iter().next()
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

    /// Open a tab for `pane_type` (carrying optional `content_id`) on the ACTIVE pane (MT-014), the
    /// native equivalent of React `setActiveTabForPane(activePaneId, tab)`. De-duplicates by
    /// `(pane_type, content_id)` (an already-open tab is re-activated, not duplicated) via the
    /// MT-007 `TabBarState::insert_tab`. Returns `true` if a pane was targeted.
    pub(super) fn open_content_on_active_pane(
        &mut self,
        pane_type: PaneType,
        content_id: Option<String>,
    ) -> bool {
        let Some(target) = self.module_target_pane() else {
            return false;
        };
        self.open_content_on_pane(target, pane_type, content_id)
    }

    /// Open a tab on one exact mounted pane. Origin-carrying interactions use this instead of
    /// consulting mutable global focus after the interaction has crossed an async/shared queue.
    pub(super) fn open_content_on_pane(
        &mut self,
        target: PaneId,
        pane_type: PaneType,
        content_id: Option<String>,
    ) -> bool {
        let requested_block = matches!(pane_type, PaneType::LoomBlock);
        let pane_type = page_of(pane_type, content_id.as_deref());
        let effects = OpenRequest {
            pane_id: target.clone(),
            content_id: content_id.as_deref(),
            requested_block,
            opens_note: matches!(pane_type, PaneType::LoomWikiPage),
            opens_collection: pane_type == Self::block_collections_pane_type(),
        }
        .update(crate::editor_pane_factories::is_new_note_id);
        if let Some(bar) = self.tab_bar_states.get_mut(&target) {
            let mut tab = TabState::new(pane_type);
            tab.content_id = content_id;
            bar.insert_tab(tab);
        } else {
            return false;
        }
        let Damage::TabActivated { pane_id } = effects.damage;
        self.active_pane = Some(pane_id);
        if let Some(document_id) = effects.reload_document.as_deref() {
            self.invalidate_rich_document_view_load(target.as_ref(), document_id);
        }
        if let Some(block_id) = effects.bind_sidebar.as_deref() {
            self.editor_mounts.secondary.sidebar.show_block(block_id);
        }
        if let Some(view_block_id) = effects.bind_collection.as_deref() {
            self.editor_mounts.secondary.collection.show(view_block_id);
        }
        true
    }

    /// The outline has a pane of its own beside the note, with a tab like every other pane: a pane
    /// without one cannot be saved with the layout.
    pub(super) fn open_outline(&mut self) {
        let outline = PaneId::from(crate::pane_registry::OUTLINE_PANE_ID);
        let kind = crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::OUTLINE_PANE_LABEL,
        );
        let shown = self.tab_bar_states.get(&outline)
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
        let bar = self.tab_bar_states.entry(outline.clone())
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
