//! Going back to the layout that a new workspace has, after a question.

use super::*;

impl HandshakeApp {
    /// Whether a Reset-Layout confirmation is currently armed (MT-015 VIEW menu; red-team MC7/R7). The
    /// reset does not happen until [`confirm_reset_layout`](Self::confirm_reset_layout) is called.
    pub fn reset_layout_pending(&self) -> bool {
        self.reset_layout_pending.is_some()
    }

    /// Retain the workspace and account that requested the confirmation.
    pub(super) fn arm_reset_layout(&mut self) {
        self.reset_layout_pending = Some(ResetLayoutRequest {
            workspace_id: self.active_project_id.clone(),
            account: self.local_account.context().cloned(),
            phase: ResetLayoutPhase::Confirm, focus_cancel: true, error: None,
        });
    }

    pub(super) fn reset_layout_request_is_current(&self) -> bool {
        self.reset_layout_pending.as_ref().is_some_and(|request| {
            request.workspace_id == self.active_project_id && match (&request.account, self.local_account.context()) {
                (Some(previous), Some(current)) => Arc::ptr_eq(previous, current) && current.is_active(),
                (None, None) => true,
                _ => false,
            }
        })
    }

    /// Apply an explicit confirmation only after the original context and pop-out drain are current.
    pub fn confirm_reset_layout(&mut self) -> bool {
        if !self.reset_layout_request_is_current() {
            self.cancel_reset_layout();
            return false;
        }
        let popouts = self.popout_manager.popped_out_ids();
        if !popouts.is_empty() {
            for pane in popouts { self.popout_manager.merge_back(&pane); }
            self.reset_layout_pending.as_mut().unwrap().phase = ResetLayoutPhase::ClosingPopouts;
            return false;
        }
        let panes: Vec<PaneId> = default_panes().into_iter().map(|pane| pane.pane_id).collect();
        if let Some(owner) = &self.kumihimo_host {
            let result = owner.lock().unwrap_or_else(|error| error.into_inner())
                .reset_root_layout(&panes, SplitWeights::WORK_SURFACE_START);
            if let Err(error) = result {
                let request = self.reset_layout_pending.as_mut().unwrap();
                request.phase = ResetLayoutPhase::Confirm;
                request.focus_cancel = true;
                request.error = Some(format!("Layout reset failed: {error}"));
                return false;
            }
        }
        self.reset_layout_pending = None;
        let project = self.active_project_id.clone();
        self.reset_to_default_layout(&project);
        self.layout_restore.forget_unread_files();
        self.layout.state.replace_stored(Instant::now());
        true
    }

    pub fn cancel_reset_layout(&mut self) {
        self.reset_layout_pending = None;
    }

    pub(super) fn drive_reset_layout_dialog(&mut self, ctx: &egui::Context) {
        if self.reset_layout_pending.is_none() { return; }
        let live = !self.capturing_snapshot;
        if live && !self.reset_layout_request_is_current() {
            self.cancel_reset_layout();
            return;
        }
        if live && self.reset_layout_pending.as_ref().is_some_and(|request| matches!(request.phase, ResetLayoutPhase::ClosingPopouts))
            && self.popout_manager.is_empty() {
            self.confirm_reset_layout();
            if self.reset_layout_pending.is_none() { return; }
        }
        let request = self.reset_layout_pending.as_mut().unwrap();
        let closing = matches!(request.phase, ResetLayoutPhase::ClosingPopouts);
        let focus_cancel = live && std::mem::take(&mut request.focus_cancel);
        let mut confirm = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("layout-reset-dialog")).show(ctx, |ui| {
            ui.ctx().accesskit_node_builder(ui.id(), |node| {
                node.set_role(egui::accesskit::Role::Dialog);
                node.set_author_id("layout.reset.dialog");
                node.set_label("Reset Layout");
            });
            ui.heading("Reset Layout");
            if closing {
                ui.label("Closing detached panes before restoring the default layout...");
                if live { ui.spinner(); }
                return;
            }
            ui.label("Restore the default pane arrangement and tabs for this workspace?");
            ui.label("Save your work before resetting. Detached panes close after confirmation.");
            if let Some(error) = &request.error { ui.colored_label(ui.visuals().error_fg_color, error); }
            ui.horizontal(|ui| {
                let response = ui.button("Cancel");
                ui.ctx().accesskit_node_builder(response.id, |node| node.set_author_id("layout.reset.cancel"));
                if focus_cancel { response.request_focus(); }
                cancel = response.clicked();
                let response = ui.button("Reset layout");
                ui.ctx().accesskit_node_builder(response.id, |node| node.set_author_id("layout.reset.confirm"));
                confirm = response.clicked();
            });
        });
        if live {
            if !closing && (cancel || modal.should_close()) { self.cancel_reset_layout(); }
            else if !closing && confirm { self.confirm_reset_layout(); }
            if closing { ctx.request_repaint_after(std::time::Duration::from_millis(50)); }
        }
    }

    /// Reset the live work-surface layout to the seeded default for `project_id` (MT-011), the native
    /// mirror of React's `defaultWorkbenchLayoutState(projectId)`. Rebuilds the two notes-first default
    /// panes (re-stamped to `project_id`), the default per-pane tab bars, the default split weights,
    /// clears the active pane and all pop-outs, and points `active_project_id` at the new project.
    ///
    /// This is called on a project switch BEFORE the lifecycle load so a project with NO stored layout
    /// shows its own fresh default — never the leaving project's panes/tabs/splits carried over (the
    /// MT-011 implementation note: "never carry over the old project's open documents"). When the
    /// entered project DOES have a stored layout, the lifecycle load then overwrites this default with
    /// the restored layout; when it does not, this fresh default is what remains.
    pub(super) fn reset_to_default_layout(&mut self, project_id: &str) {
        self.cancel_reset_layout();
        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).retire_capture_context();
        self.bind_mcp_capture_owner(project_id);
        self.active_project_id = project_id.to_owned();
        // Files and notes of the old layout must not reach the next one, which has panes of the same names.
        self.layout_restore = Default::default();
        self.split_weights = SplitWeights::WORK_SURFACE_START;
        self.active_pane = None;
        self.popout_manager = PopOutManager::new();
        self.retain_lane_diagnostics_state(&|_| false);
        self.tab_bar_states = default_tab_bar_states();
        // A fresh default work surface shows the left rail OPEN and the bottom stash CLOSED (MT-014),
        // mirroring the React `defaultWorkbenchLayoutState` drawers. A subsequent lifecycle load
        // overwrites these if the entered project has stored drawer flags.
        self.left_rail_open = true;
        self.bottom_drawer_open = false;
        // A fresh default work surface starts on the MAIN module (the default code pane's module), so the
        // switcher highlight resets too. A subsequent lifecycle load overwrites this if the entered
        // project has a stored `active_module`.
        self.module_switcher.set_active(ModuleId::Main);
        self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()).clear();
        // Rebuild the registry from the default panes, re-stamped to the entered project so the captured
        // snapshot's pane records are self-consistent with `active_project_id`.
        {
            let mut guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            *guard = PaneRegistry::new();
            for mut record in default_panes() {
                record.project_id = project_id.to_owned();
                guard.insert(record);
            }
        }
    }
}
