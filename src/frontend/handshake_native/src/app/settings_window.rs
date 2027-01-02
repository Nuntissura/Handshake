//! The settings window, docked and popped out.

use super::*;

impl HandshakeApp {
    /// Whether the settings overlay is requested open (MT-015 HELP menu; overlay UI is MT-018).
    pub fn settings_open(&self) -> bool {
        self.settings_open
    }

    /// The monotonic open generation of the settings dialog (MT-018). The dialog resets its transient
    /// state when this changes; exposed for tests that assert a re-open bumps the counter.
    pub fn settings_open_count(&self) -> u64 {
        self.settings_open_count
    }

    /// Open the settings dialog (MT-018), bumping the open generation so the overlay reseeds its query +
    /// keybinding drafts on this open. Idempotent while already open (a second open does NOT bump the
    /// generation, so it does not wipe an in-progress draft). The HELP menu, the palette `settings.open`
    /// action, and tests all route through here. Fires the one-shot settings LOAD on open.
    pub fn open_settings(&mut self) {
        if !self.settings_open {
            self.cloud_settings_moved();
            self.settings_open = true;
            self.session_limit.acts.push(SessionLimitAct::Follow);
            self.settings_diagnostics_force_open = self.backend_is_down();
            self.settings_open_count = self.settings_open_count.wrapping_add(1);
            self.settings_snapshot_query.clear();
            // Reload the persisted settings on open so the dialog reflects the durable state (and so a
            // SurrealDB round-trip restart shows the saved theme — PT6). Cleared after the load dispatches.
            self.settings.state.reload();
        }
    }

    /// Close the settings dialog (MT-018). On close, FLUSH any pending debounced save IMMEDIATELY
    /// (red-team MC2) so a fast change-then-close never loses the change. Safe to call when already
    /// closed.
    pub fn close_settings(&mut self) {
        if let Some(owner)=&self.kumihimo_host {owner.lock().unwrap_or_else(|error|error.into_inner()).retire_settings();}
        if std::mem::take(&mut self.settings_open) {
            self.cloud_settings_moved();
        }
        self.settings_detached_context=None;
        self.settings_detached = false;
        self.settings_detached_exit_pending = None;
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        self.settings_diagnostics_force_open = false;
        self.settings_snapshot_query.clear();
        self.settings.state.save_now(Instant::now());
    }

    pub fn settings_detached(&self) -> bool {
        self.settings_detached
    }

    pub fn detach_settings(&mut self) -> bool {
        if !self.settings_open || self.settings_detached {
            return false;
        }
        self.cloud_settings_moved();
        self.settings_detached = true;
        self.ack_settings_transition(crate::settings_dialog::SETTINGS_POPOUT_AUTHOR_ID);
        true
    }

    pub fn redock_settings(&mut self) -> bool {
        if !self.settings_open || !self.settings_detached {
            return false;
        }
        if let Some(owner)=&self.kumihimo_host {owner.lock().unwrap_or_else(|error|error.into_inner()).retire_settings();}
        self.cloud_settings_moved();
        self.settings_detached_context=None;
        self.settings_detached = false;
        self.settings_detached_exit_pending = None;
        self.mcp_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unregister(&crate::popout_window::argus_window_id(
                crate::settings_dialog::SETTINGS_POPOUT_KEY,
            ));
        true
    }

    pub fn workspace_settings(&self) -> &handshake_app_state_settings::model::WorkspaceSettingsState {
        &self.settings.state.current
    }

    /// Drive settings persistence every frame and render the dialog only while it is open. Persistence
    /// must remain live after close: if close flushes while a GET/PUT owns the I/O slot, the deferred
    /// save is re-armed and this driver dispatches it as soon as that operation completes.
    pub(super) fn drive_settings_dialog(&mut self, ctx: &egui::Context) {
        if !self.capturing_snapshot {
            self.drive_cloud_access(ctx);
            self.drive_engine_profiles(ctx);
        }
        self.drive_settings_saving(ctx);
        if !self.capturing_snapshot {
            self.drive_session_limit(ctx);
        }
        if !self.settings_open {
            return;
        }
        // MT-087: build the live internal_diagnostics projection + the active palette the Settings ->
        // Diagnostics section renders from. Built into locals first (owned values) so the borrows do not
        // conflict with the `&self.settings.state.current` borrow the SettingsView also takes.
        if self.settings_detached {
            self.drive_settings_detached_window(ctx);
        } else {
            self.render_settings_surface(ctx, false);
        }
    }

    /// The settings line of the status bar, where it covers nothing. The open Settings window has its own.
    pub(super) fn settings_problem_segment(&mut self, ui: &mut egui::Ui) {
        // Without a server the bar says so already.
        if self.settings_open || (self.backend_is_down() && self.settings.state.problem().is_retried()) {
            return;
        }
        let Some(line) = self.settings.state.problem().line() else {
            return;
        };
        let chosen = crate::settings_dialog::persistence_problem_row(
            ui,
            &line,
            self.settings.state.problem().operation(),
        );
        if let Some(chosen) = chosen {
            self.apply_settings_outcome(chosen);
        }
    }

    pub(super) fn drive_settings_detached_window(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let window_id =
            crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY);
        let viewport_id =
            egui::ViewportId::from_hash_of(crate::settings_dialog::SETTINGS_POPOUT_KEY);
        let windows = self
            .mcp_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if self.settings_detached_exit_pending.is_some() && windows.is_close_ready(&window_id) {
            if let Some(exit) = self.settings_detached_exit_pending.take() {
                self.apply_settings_outcome(exit);
            }
            ctx.request_repaint();
            return;
        }
        let title =
            crate::popout_window::popout_title_for(crate::settings_dialog::SETTINGS_WINDOW_LABEL);
        let epoch = match windows.register(crate::mcp::ArgusWindowDescriptor {
            window_id: window_id.clone(), viewport_id, title: title.clone(),
        }) { Ok(epoch) => epoch, Err(_) => return };
        ctx.show_viewport_immediate(
            viewport_id,
            egui::ViewportBuilder::default()
                .with_title(title.clone())
                .with_inner_size([560.0, 700.0])
                .with_active(false),
            |ctx, class| {
                let closing = ctx.input(|i| i.viewport().close_requested());
                let admit = !closing && self.settings_detached_exit_pending.is_none();
                set_window_action_limit(&windows, &window_id, self.action_limit());
                let own_events = ctx.input(|input| input.events.len());
                if windows
                    .pump_viewport_input(ctx, &window_id, admit)
                    .unwrap_or(false)
                {
                    ctx.request_repaint();
                }
                // What the pump added here is a model's, as in the popped-out panes.
                let model = ctx.input(|input| input.events.len()) > own_events;
                let main_window = code_explorer_view::by_model(ctx);
                let inherited = class == egui::ViewportClass::Embedded && main_window;
                code_explorer_view::note_model_acting(ctx, model || inherited);
                self.render_settings_surface(ctx, true);
                code_explorer_view::note_model_acting(ctx, main_window);
                crate::mcp::screenshot::record_viewport(&windows, &window_id, epoch, ctx, &title);
                if closing && self.settings_detached_exit_pending.is_none() {
                    crate::settings_dialog::clear_cloud_key_state(ctx, &mut self.cloud.state);
                    self.clear_cloud_typed();
                    self.settings_detached_exit_pending =
                        Some(crate::settings_dialog::SettingsOutcome::Close);
                    windows.begin_close(&window_id);
                    ctx.request_repaint();
                }
            },
        );
    }

    pub(super) fn render_settings_surface(&mut self, ctx: &egui::Context, detached: bool) {
        motion_preference::apply_motion_preference(ctx, MotionPreference::reduced_if(self.settings.state.current.reduce_motion));
        if detached && !self.capturing_snapshot {
            self.settings_detached_context=Some(ctx.clone());
            if self.kumihimo_host.is_none() {self.prepare_kumihimo(ctx);}
        }
        self.settings_pages.begin_open(self.settings_open_count);
        let was_general_tab = self.settings_pages.is_general_tab();
        let diagnostics_view = self.diagnostics_view();
        if self.backend_is_down() {
            self.settings_diagnostics_force_open = true;
        }
        let diagnostics_force_open = self.settings_diagnostics_force_open;
        let problem_line = self.settings.state.problem().line();
        let palette = self.current_theme.palette();
        let kumihimo_owner=self.kumihimo_host.clone();
        let mut cloud_projection = if self.capturing_snapshot {
            self.cloud.state.without_secrets()
        } else {
            Default::default()
        };
        let cloud = if self.capturing_snapshot {
            &mut cloud_projection
        } else {
            &mut self.cloud.state
        };
        let (mut shown_pages, mut shown_profiles);
        let (pages, engine_profiles) = if self.capturing_snapshot {
            shown_pages = self.settings_pages.clone();
            shown_profiles = self.engine_profiles.state.clone();
            (&mut shown_pages, &mut shown_profiles)
        } else {
            (&mut self.settings_pages, &mut self.engine_profiles.state)
        };
        let mut registered_features: Vec<_> = self.factories.keys()
            .filter(|feature| !matches!(feature, PaneType::Placeholder(label) if label.is_empty()))
            .cloned().collect();
        registered_features.sort_by_key(|feature| feature.label());
        let view = crate::settings_dialog::SettingsView {
            pages,
            engine_profiles,
            sign_in: self.local_account.sign_in.settings(),
            registered_features: &registered_features,
            open_count: self.settings_open_count,
            session_limit: &self.session_limit.state,
            cloud,
            settings: &self.settings.state.current,
            persist_error: problem_line.as_deref(),
            persist_retry_operation: self.settings.state.problem().operation()
                .filter(|_| problem_line.is_some()),
            diagnostics: &diagnostics_view,
            diagnostics_force_open,
            palette: &palette,
            worksurface_inspector_last_dump: self.worksurface_inspector_last_dump.as_deref(),
            preference_provenance: self.settings.state.provenance(),
        };
        if self.capturing_snapshot && !self.settings_snapshot_query.is_empty() {
            crate::settings_dialog::prime_query(
                ctx,
                self.settings_open_count,
                self.settings_snapshot_query.clone(),
            );
        }
        let frame = if detached {
            let Some(owner)=kumihimo_owner else {tracing::error!("Settings Kumihimo owner is unavailable");return;};
            let mut view=Some(view);
            let mut frame=None;
            egui::CentralPanel::default().show(ctx,|ui| {
                let result=owner.lock().unwrap_or_else(|error|error.into_inner()).render_settings(ui,&palette,|ui| {
                    if let Some(view)=view.take() {frame=Some(crate::settings_dialog::show_in_ui(ui,view,true));}
                });
                if let Err(error)=result {tracing::error!(%error,"Settings Kumihimo content mount failed");ui.label("Settings layout is unavailable. Resize or close this window.");}
            });
            let Some(frame)=frame else {return;};frame
        } else {
            crate::settings_dialog::show(ctx, view)
        };
        if !self.capturing_snapshot {
            if was_general_tab != self.settings_pages.is_general_tab() {
                crate::diagnostics::gui_events::record_gui_observation(
                    crate::diagnostics::gui_events::GuiDiagnosticOperation::SettingsTab,
                    crate::diagnostics::gui_events::GuiDiagnosticPhase::Accepted,
                );
            }
            self.settings_snapshot_query = frame.query;
        }
        if detached && self.settings_detached_exit_pending.is_some() {
            ctx.request_repaint();
            return;
        }
        self.settings_effect_context = Some(ctx.clone());
        let exit = detached
            && matches!(
                frame.outcome,
                crate::settings_dialog::SettingsOutcome::Close
                    | crate::settings_dialog::SettingsOutcome::Redock
            );
        if exit {
            self.clear_cloud_typed();
            let author = if frame.outcome == crate::settings_dialog::SettingsOutcome::Close {
                crate::settings_dialog::CLOSE_AUTHOR_ID
            } else {
                crate::settings_dialog::SETTINGS_REDOCK_AUTHOR_ID
            };
            self.ack_settings_action(author);
            self.settings_detached_exit_pending = Some(frame.outcome);
            self.mcp_windows
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_close(&crate::popout_window::argus_window_id(
                    crate::settings_dialog::SETTINGS_POPOUT_KEY,
                ));
            ctx.request_repaint();
        } else {
            let closes = frame.outcome == crate::settings_dialog::SettingsOutcome::Close;
            if self.apply_settings_outcome(frame.outcome) {
                // The docked Settings is gone with this click, and its Close control with it.
                if closes {
                    crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                        ctx, crate::settings_dialog::CLOSE_AUTHOR_ID);
                }
                ctx.request_repaint();
            }
        }
        self.settings_effect_context = None;
    }
}
