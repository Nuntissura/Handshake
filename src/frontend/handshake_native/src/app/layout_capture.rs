//! The layout as it is stored, taken from the running window and put back into it.

use super::*;

impl HandshakeApp {
    /// Capture the FULL current work-surface layout into a [`LayoutSnapshot`] (MT-009).
    ///
    /// Collects, from the live shell state, every piece the earlier C2 MTs own:
    /// - [`split_weights`](Self) (MT-006),
    /// - [`active_pane`](Self) (MT-006),
    /// - the pane registry records (MT-005),
    /// - per-pane tab-bar state (MT-007),
    /// - pop-out geometry + open flag (MT-008).
    ///
    /// Live `HashMap`s are converted to `BTreeMap` so the snapshot (and its JSON) has deterministic
    /// key order. The pop-out `open` flag reflects the manager's current state; a popped-out pane
    /// merged back this frame (`open == false`) is captured as closed.
    pub fn capture_layout_snapshot(&self) -> LayoutSnapshot {
        let mut panes: std::collections::BTreeMap<PaneId, PaneRecord> = {
            let guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            guard
                .iter()
                .map(|(id, rec)| (id.clone(), rec.clone()))
                .collect()
        };
        let mut tab_bars: std::collections::BTreeMap<PaneId, TabBarState> = self
            .panes
            .bars
            .iter()
            .map(|(id, bar)| (id.clone(), bar.clone()))
            .collect();
        self.layout_restore.state.keep_unread_files(&mut tab_bars);
        // The registry follows the tab bars once per frame. A capture between a tab change and that point
        // must not store a pane record that contradicts its active tab.
        for (pane_id, bar) in &tab_bars {
            if let (Some(record), Some(tab)) = (panes.get_mut(pane_id), bar.active()) {
                mirror_active_tab(record, tab);
            }
        }

        let pop_outs: std::collections::BTreeMap<PaneId, PopOutSnapshot> = self
            .popout_manager
            .popped_out_ids()
            .into_iter()
            .filter_map(|id| {
                self.popout_manager.get(&id).map(|state| {
                    (
                        id.clone(),
                        PopOutSnapshot {
                            geometry: state.place,
                            open: state.open,
                        },
                    )
                })
            })
            .collect();

        let mut snapshot = LayoutSnapshot::new(
            self.active_project_id.clone(),
            self.split_weights,
            self.panes.active.clone(),
            self.module_switcher.active(),
            panes,
            tab_bars,
            pop_outs,
        )
        .with_drawers(DrawersState {
            project: self.left_rail_open,
            bottom: self.bottom_drawer_open,
        });
        snapshot.pane_modules = self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()).iter()
            .filter(|(id, _)| snapshot.panes.contains_key(*id))
            .map(|(id, module)| (id.clone(), *module)).collect();
        if let Some(owner)=&self.kumihimo_host {
            let mut owner=owner.lock().unwrap_or_else(|error|error.into_inner());
            let mut pane_ids:Vec<_>=snapshot.panes.keys().cloned().collect();pane_ids.sort();
            let captured=owner.synchronize_snapshot(&pane_ids,&self.panes.bars,self.split_weights).and_then(|()|owner.capture());
            snapshot.kumihimo=match captured {
                Ok(Some(layout))=>Some(handshake_layout_snapshot::KumihimoLayoutState::Captured {layout}),
                Ok(None)=>None,
                Err(reason)=>Some(handshake_layout_snapshot::KumihimoLayoutState::CaptureFailed {reason}),
            };
        }
        snapshot.workspace_folder = self.workspaces.list.chosen_root(&self.active_project_id);
        if let Some(ctx) = &self.frame_ctx {
            snapshot.view = crate::person_view::current(ctx);
        }
        snapshot
    }

    /// Give the workspace the folder stored with its layout. Returns whether another one is chosen by now,
    /// which then has to be stored.
    pub(super) fn restore_workspace_folder(&mut self, stored: &str) -> bool {
        let workspace = self.active_project_id.as_str();
        self.workspaces.list.restore_workspace_root(workspace, stored);
        if self.workspaces.list.chosen_root(workspace).is_some_and(|chosen| chosen != stored) {
            return true;
        }
        if self.workspaces.list.workspace_root_text(workspace).is_err() {
            self.quick_switcher_nav_status = Some(Self::folder_gone_text(stored));
        }
        false
    }

    pub(super) fn folder_gone_text(folder: &str) -> String {
        let folder = handshake_code_editor_files::plain(std::path::Path::new(folder));
        format!("The folder of this workspace is gone: {folder}. Choose it again with FILE > Open Workspace.")
    }

    /// Apply a restored [`LayoutSnapshot`] to the live shell (MT-009), the inverse of
    /// [`capture_layout_snapshot`](Self::capture_layout_snapshot).
    ///
    /// `monitor_extent` is the FULL virtual-desktop / all-monitors bounding rect; every restored
    /// pop-out geometry is clamped against it ONCE here (the MT-008-deferred restore clamp), so a
    /// position saved off a now-disconnected monitor reopens at the fallback position instead of
    /// off-screen, while a legitimate second-monitor position is preserved.
    ///
    /// Returns `Err(_)` (without mutating any state) if the snapshot fails validation, so a caller
    /// can fall back to last-known-good / default rather than applying a corrupt layout. Applying is
    /// all-or-nothing: validation happens before any field is written.
    pub fn apply_layout_snapshot(
        &mut self,
        snapshot: LayoutSnapshot,
        monitor_extent: egui::Rect,
    ) -> Result<(), crate::layout_persistence::LayoutError> {
        crate::layout_persistence::validate_snapshot(&snapshot)?;
        let scope=self.kumihimo_scope(&snapshot.project_id)
            .map_err(|error|crate::layout_persistence::LayoutError::Serde(error.to_string()))?;
        let prepared=match &snapshot.kumihimo {
            Some(handshake_layout_snapshot::KumihimoLayoutState::Captured {layout})=>
                crate::kumihimo::NativeHost::from_saved(layout,scope,snapshot.split_weights),
            Some(handshake_layout_snapshot::KumihimoLayoutState::CaptureFailed {reason})=>Err(reason.clone()),
            None=>crate::kumihimo::NativeHost::new().and_then(|mut owner|{owner.rebind_scope(scope)?;Ok(owner)}),
        }.map_err(crate::layout_persistence::LayoutError::Serde)?;
        // A pop-out comes back where it was, or on a screen. With real windows the system says what is on
        // one; `monitor_extent` is the screen of the main window alone and serves where there are none.
        let screen_scale = self.frame_ctx.as_ref().filter(|ctx| !ctx.embed_viewports())
            .map(egui::Context::pixels_per_point);
        let snapshot = match screen_scale {
            Some(_) => snapshot,
            None => snapshot.clamp_pop_outs_to(monitor_extent),
        };

        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).retire_capture_context();
        self.bind_mcp_capture_owner(&snapshot.project_id);
        self.active_project_id = snapshot.project_id;
        // Belt-and-suspenders (MT-009): clamp both split axes in-range BEFORE the first render frame so
        // a restored blob with out-of-range weights never shows even a one-frame raw window. The render
        // seam also clamps, but clamping the in-memory weights here closes that one-frame gap.
        self.split_weights = SplitWeights {
            vertical: crate::split_layout::clamp_split(snapshot.split_weights.vertical),
            horizontal: crate::split_layout::clamp_split(snapshot.split_weights.horizontal),
        };
        self.panes.active = snapshot.active_pane;
        // Restore the collapsible-drawer flags (MT-014): the left-rail open flag and the bottom stash
        // drawer flag, so a reopened project shows the rail in the state it was left.
        self.left_rail_open = snapshot.drawers.project;
        self.bottom_drawer_open = snapshot.drawers.bottom;
        if let Some(ctx) = &self.frame_ctx {
            crate::person_view::restore(ctx, &snapshot.view);
        }
        // Restore the active MODULE highlight (MT-012) so a reopened project shows the module it was
        // left on, not the default. The pane tab bars are restored from the snapshot below, so we only
        // need to re-point the switcher highlight here.
        self.module_switcher.set_active(snapshot.active_module);

        // Rebuild the registry from the snapshot records (single source of truth). `insert` reassigns
        // stable AccessKit ids, so out-of-process steering keeps working after a restore.
        {
            let mut guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            *guard = PaneRegistry::new();
            for (_id, record) in snapshot.panes {
                guard.insert(record);
            }
        }

        // Restore per-pane tab state.
        self.retain_lane_diagnostics_state(&|_| false);
        self.panes.bars = snapshot.tab_bars.into_iter().collect();
        for bar in self.panes.bars.values_mut() {
            bar.retype_tabs(page_of);
        }
        let legacy_module_binding = snapshot.pane_modules.is_empty();
        *self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()) = snapshot.pane_modules.into_iter()
                .filter(|(id, _)| self.panes.bars.contains_key(id)).collect();
        if legacy_module_binding {
            self.sync_atelier_module();
        } else {
            self.sync_atelier_tab(self.module_switcher.active());
        }

        // Restore pop-outs: reopen the ones that were open at their (clamped) geometry. A pop-out
        // saved as closed is simply not reopened.
        self.popout_manager = PopOutManager::new();
        for (id, snap) in snapshot.pop_outs {
            if snap.open {
                let geometry = screen_scale.map_or(snap.geometry, |scale| snap.geometry.on_a_screen(scale));
                self.popout_manager.pop_out(id, geometry);
            }
        }

        if let Some(owner)=&self.kumihimo_host {
            let mut owner=owner.lock().unwrap_or_else(|error|error.into_inner());
            owner.shutdown();*owner=prepared;
        } else {self.kumihimo_host=Some(Arc::new(Mutex::new(prepared)));}
        if let Some(day) = self.kept_journal_day() {
            self.show_journal_day(day);
        }
        Ok(())
    }
}
