//! The module of a pane and the rail on the left.

use super::*;

impl HandshakeApp {
    /// The pane a module switch targets: the active pane if one is set, else the alphabetically-first
    /// pane that has a tab bar (the seeded default is `pane-a`). Mirrors the React `activePaneId`
    /// default — `setModule` always mutates exactly one pane, never zero. Returns `None` only when there
    /// are no panes at all (which the seeded shell never is), so a switch on an empty surface is a safe
    /// no-op rather than a panic.
    pub(super) fn module_target_pane(&self) -> Option<PaneId> {
        module_target_pane(self.active_pane.as_ref(), &self.tab_bar_states)
    }

    /// Switch the active MODULE (MT-012), mirroring the React `setModule` (`app/src/App.tsx` lines
    /// 1463-1483) exactly:
    ///
    /// 1. set `active_module = module_id` (the switcher highlight);
    /// 2. on the ACTIVE pane only, rebuild its tab list to
    ///    `uniqueTabs([defaultTab, ...module.tabs, ...existing_pane_tabs])` and activate the module's
    ///    default tab.
    ///
    /// Returns `true` when state changed. Switching to the already-active module is a NO-OP that returns
    /// `false` (the contract's no-op acceptance criterion: no state change, no layout-save trigger). The
    /// save is NOT triggered synchronously here — the existing MT-006/MT-009 change-detector (which
    /// diffs the captured `layout_state` each frame) schedules the debounced save on the next frame, so
    /// rapid module clicks coalesce into one save rather than a save storm (red-team control).
    pub fn set_module(&mut self, module_id: ModuleId) -> bool {
        if self.module_switcher.active() == module_id {
            return false;
        }
        self.module_switcher.set_active(module_id);
        self.sync_atelier_module();

        // Mutate exactly the active (target) pane's tab bar.
        let Some(target) = self.module_target_pane() else {
            // No panes at all: the highlight moved but there is nothing to retab. Highlight already
            // changed above, so report a change so the (degenerate) state still persists.
            return true;
        };
        if let Some(bar) = self.tab_bar_states.get_mut(&target) {
            let start_tab = module_id.start_tab();
            let start_content = module_start(bar.active(), &bar.tabs, |tab| {
                crate::module_switcher::is_module_page(tab, &start_tab)
            })
            .and_then(|tab| tab.content_id.clone());
            // Rebuild the bar from the new tab list (pin-stabilize via TabBarState::new), then activate
            // the module's start tab.
            let mut rebuilt = TabBarState::new(
                target.clone(),
                crate::module_switcher::module_tab_list(module_id, &bar.tabs),
            );
            let start_index = rebuilt
                .tabs
                .iter()
                .position(|tab| tab.pane_type == start_tab && tab.content_id == start_content)
                .unwrap_or(0);
            rebuilt.activate(start_index);
            *bar = rebuilt;
        }
        true
    }

    /// MT-033: shows the Atelier item that a canvas card or a note chip stands for: an intake item in
    /// its batch, every other one in CastKit.
    pub(super) fn open_atelier_item(&mut self, item: &crate::interop::AtelierRef) {
        let intake = item.item_kind == crate::interop::AtelierItemKind::Media
            && !item.item_id.starts_with("atelier://");
        let module = if intake {
            self.atelier_side_panel
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reveal_item(&item.item_id);
            // The side panel is beside the board; CKC and INGEST show it on their own page instead.
            if !matches!(self.module_switcher.active(), ModuleId::Ckc | ModuleId::Ingest) {
                self.set_atelier_panel_open(true);
                return;
            }
            ModuleId::Ingest
        } else {
            self.editor_mounts.secondary.atelier_panel.open_atelier_item(item);
            ModuleId::Ckc
        };
        self.set_module(module);
        self.open_content_on_active_pane(module.start_tab(), None);
        self.sync_atelier_module();
    }

    pub(super) fn sync_atelier_module(&self) {
        let module = self.module_switcher.active();
        let Some(target) = self.module_target_pane() else {
            return;
        };
        self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()).insert(target, module);
        self.sync_atelier_tab(module);
    }

    pub(super) fn sync_atelier_tab(&self, module: ModuleId) {
        let tab = match module {
            ModuleId::Ckc => Some(crate::atelier_panel::AtelierPanelTab::CastkitCodex),
            ModuleId::Ingest => Some(crate::atelier_panel::AtelierPanelTab::Ingest),
            _ => None,
        };
        if let Some(tab) = tab {
            self.editor_mounts.secondary.atelier_panel.set_active_tab(tab);
        }
    }

    pub(super) fn rebind_atelier_client(&self, client: Option<crate::backend_client::AtelierClient>) {
        let client = client.filter(|_| {
            self.local_account.context()
                .is_some_and(|context| context.is_active())
        });
        let was_bound = self.editor_mounts.secondary.atelier_client_bound
            .swap(client.is_some(), std::sync::atomic::Ordering::AcqRel);
        if client.is_none() && !was_bound {
            return;
        }
        self.atelier_side_panel.lock()
            .unwrap_or_else(|p| p.into_inner())
            .rebind_client(client.clone());
        self.editor_mounts.secondary.atelier_panel.rebind_client(client);
    }

    /// Build the live ACTIVE-WINDOW quick-link entries (MT-014) from the current pane tab bars: one
    /// [`crate::quick_links::QuickLinkEntry`] per open tab, with `is_active` set on each pane's active
    /// tab so the rail's collapsed view shows only the active tabs. The owning project name is the
    /// active project's display name from the project-tab strip (all seeded panes belong to the active
    /// project in this WP; a future multi-project-pane MT can vary it per pane). Panes are visited in
    /// stable id order (BTreeMap-style) so the list is deterministic frame-to-frame.
    pub(super) fn build_quick_link_entries(&self) -> Vec<crate::quick_links::QuickLinkEntry> {
        let project_name = self.workspaces.list
            .projects()
            .iter()
            .find(|p| p.id == self.active_project_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| self.active_project_id.clone());

        let mut pane_ids: Vec<&PaneId> = self.tab_bar_states.keys().collect();
        pane_ids.sort();
        let mut entries = Vec::new();
        for pane_id in pane_ids {
            let Some(bar) = self.tab_bar_states.get(pane_id) else {
                continue;
            };
            for (index, tab) in bar.tabs.iter().enumerate() {
                entries.push(crate::quick_links::QuickLinkEntry {
                    pane_id: pane_id.clone(),
                    tab_index: index,
                    project_name: project_name.clone(),
                    tab_label: tab.label(),
                    pane_type: tab.pane_type.clone(),
                    is_active: index == bar.active_index,
                });
            }
        }
        entries
    }

    /// Apply a left-rail event (MT-014) against the live shell state (single source of truth). Returns
    /// `true` if the event changed app state (so the caller can request a repaint + let the layout
    /// change-detector schedule a save). Mirrors the React handlers the WorkspaceSidebar/App wired:
    /// document/canvas open -> open a tab on the active pane; quick-link click -> focus pane + activate
    /// tab; stash/rail toggles -> flip the persisted drawer flags; agenda/mail/notes -> open the tab.
    pub(super) fn apply_left_rail_event(&mut self, ctx: &egui::Context, event: LeftRailEvent) -> bool {
        let changed = match event {
            LeftRailEvent::OpenDocument(doc_id) => {
                self.open_content_on_active_pane(PaneType::LoomWikiPage, Some(doc_id))
            }
            LeftRailEvent::OpenBookmark {
                document_id,
                block_id,
            } => {
                // Mirror React `handleOpenBookmark`: a document pin opens as that note; otherwise the pinned
                // Loom block opens on the LoomBlock surface.
                match document_id {
                    Some(doc_id) => {
                        self.open_content_on_active_pane(PaneType::LoomWikiPage, Some(doc_id))
                    }
                    None => self.open_content_on_active_pane(PaneType::LoomBlock, Some(block_id)),
                }
            }
            LeftRailEvent::CopyPath(id) => {
                // Copy the row's stable id/path to the clipboard via egui's output clipboard (no
                // backend). This is the externally-visible result — the clipboard now holds the id.
                ctx.copy_text(id);
                true
            }
            LeftRailEvent::RenameBlock {
                block_id,
                current_title,
                expected_updated_at,
            } => {
                let target = Target { kind: Kind::Block, id: block_id, expected_updated_at };
                self.rename.acts.push(Act::Open { target, title: current_title });
                true
            }
            LeftRailEvent::RenameDocument {
                document_id,
                current_title,
                expected_updated_at,
            } => {
                let target = Target { kind: Kind::Document, id: document_id, expected_updated_at };
                self.rename.acts.push(Act::Open { target, title: current_title });
                true
            }
            LeftRailEvent::RouteToStage { document_id, title } => {
                self.route_document_to_stage(ctx, document_id, title);
                true
            }
            LeftRailEvent::OpenModuleTab(pane_type) => {
                self.open_content_on_active_pane(pane_type, None)
            }
            LeftRailEvent::FocusPaneTab { pane_id, tab_index } => {
                self.active_pane = Some(pane_id.clone());
                if let Some(bar) = self.tab_bar_states.get_mut(&pane_id) {
                    bar.activate(tab_index);
                    return true;
                }
                false
            }
            LeftRailEvent::ToggleStash => {
                self.bottom_drawer_open = !self.bottom_drawer_open;
                true
            }
            LeftRailEvent::ToggleRail => {
                self.left_rail_open = !self.left_rail_open;
                true
            }
            LeftRailEvent::RetryProjectTree => {
                if let Some(handle) = self.runtime_handle.clone() {
                    self.left_rail.project_tree.retry(&handle);
                }
                false
            }
        };
        if changed { self.left_rail.project_tree.cabinet_acknowledge_read(); }
        changed
    }

    pub(super) fn dispatch_backlink_open_through_bus(
        &mut self,
        ctx: &egui::Context,
        source_document_id: &str,
    ) -> bool {
        let event = crate::rich_editor::wikilinks::inline_view::EditorEvent::BacklinkActivated {
            source_document_id: source_document_id.to_owned(),
        };
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            b.register_open_document_command();
            crate::rich_editor::wikilinks::backlinks_panel::dispatch_backlink_open(ctx, b, &event)
        })
        .flatten();
        if dispatched.is_none() {
            self.quick_switcher_nav_status = Some(format!(
                "Backlink open '{source_document_id}': OpenDocument bus unavailable; retrying"
            ));
            return false;
        }
        true
    }

    pub(super) fn retry_pending_backlink_open_events(&mut self, ctx: &egui::Context) {
        if self.pending_backlink_open_retry.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.pending_backlink_open_retry);
        while let Some(source_document_id) = pending.pop_front() {
            if !self.dispatch_backlink_open_through_bus(ctx, &source_document_id) {
                self.pending_backlink_open_retry
                    .push_back(source_document_id);
                self.pending_backlink_open_retry.extend(pending);
                ctx.request_repaint();
                return;
            }
        }
    }
}
