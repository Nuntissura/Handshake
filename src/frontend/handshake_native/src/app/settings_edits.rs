//! What the person does in the settings, carried out in the running egui app.

use std::time::Instant;

use handshake_app_state_settings::{Edit, Edited, TakeOver};

use super::*;

impl HandshakeApp {
    /// Carries out what the person did in the settings. True when something changed on screen.
    pub(super) fn apply_settings_outcome(&mut self, outcome: crate::settings_dialog::SettingsOutcome) -> bool {
        use crate::settings_dialog::SettingsOutcome as O;
        match outcome {
            O::None => false,
            O::Edit(edit) => self.edit_setting(edit),
            O::SignInLifetimeChanged(choice) => {
                let Some(ctx) = self.settings_effect_context.as_ref() else { return false };
                if self.capturing_snapshot || model_is_acting(ctx) {
                    return false;
                }
                let dispatched = self.local_account.set_sign_in_lifetime(
                    choice, &self.rich_doc_base_url, self.runtime_handle.as_ref(), ctx,
                );
                self.note_settings_edit(dispatched);
                dispatched
            }
            O::EngineProfiles(act) => {
                self.update_engine_profiles(vec![act], Vec::new());
                true
            }
            O::OpenModuleFeature(pane_type) => {
                let author = crate::settings_dialog::feature_open_author_id(&pane_type);
                let attributed = self.dispatched_target().as_deref() == Some(author.as_str());
                if attributed && !self.begin_open_surface(&author) {
                    self.settings_pages.navigation_failed();
                } else if self.open_content_on_active_pane(pane_type, None) {
                    self.close_settings();
                } else {
                    self.settings_pages.navigation_failed();
                }
                true
            }
            O::PopOut => self.detach_settings(),
            O::Redock => self.redock_settings(),
            O::CloudByokKeySaveRequested { provider } => {
                let author = crate::settings_dialog::cloud_byok_save_author_id(&provider);
                if self.change_cloud_key(KeyAct::Save { provider }) {
                    self.ack_settings_action(&author);
                }
                true
            }
            O::CloudByokKeyRemoveRequested { provider } => {
                let author = crate::settings_dialog::cloud_byok_remove_author_id(&provider);
                if self.change_cloud_key(KeyAct::Remove { provider }) {
                    self.ack_settings_action(&author);
                }
                true
            }
            O::CliBridgeLoginRequested { provider } => {
                let author = crate::settings_dialog::cloud_cli_login_confirm_author_id(&provider);
                if self.act_on_cloud_login(LoginAct::Start { provider }) {
                    self.ack_settings_transition(&author);
                }
                true
            }
            O::CliBridgeLoginInputSubmitted { provider } => {
                if self.act_on_cloud_login(LoginAct::Send) {
                    self.ack_settings_action(&crate::settings_dialog::cloud_cli_login_send_author_id(&provider));
                }
                true
            }
            O::CliBridgeLoginStopRequested { provider } => {
                if self.act_on_cloud_login(LoginAct::Stop) {
                    self.ack_settings_action(&crate::settings_dialog::cloud_cli_login_stop_author_id(&provider));
                }
                true
            }
            O::CliBridgeLoginPanelClosed { provider } => {
                if self.act_on_cloud_login(LoginAct::Close) {
                    self.ack_settings_transition(&crate::settings_dialog::cloud_cli_login_close_author_id(&provider));
                }
                true
            }
            O::Close => {
                self.close_settings();
                true
            }
            O::ResetLayout => {
                // It is asked once more, as with View > Reset Layout.
                self.arm_reset_layout();
                self.note_settings_edit(true);
                true
            }
            O::OpenModelSessionLaunch => {
                self.close_settings();
                self.open_model_launch();
                true
            }
            O::RetryPersistence => {
                self.settings.state.retry(Instant::now())
            }
            O::DismissPersistenceProblem => {
                self.settings.state.dismiss_problem();
                true
            }
            O::WorksurfaceInspectorDumpRequested => {
                match self.queue_worksurface_snapshot() {
                    Ok(_) => true,
                    Err(err) => {
                        self.worksurface_inspector_last_dump =
                            Some(format!("Worksurface snapshot failed: {err}"));
                        true
                    }
                }
            }
        }
    }

    /// Changes one setting, has it stored and takes it over. True when something changed on screen.
    pub(super) fn edit_setting(&mut self, edit: Edit) -> bool {
        let edit = match edit {
            Edit::ActionsPerFrame(limit) => Edit::ActionsPerFrame(crate::mcp::clamp_admission_budget(limit)),
            edit => edit,
        };
        if let Edit::EditorChord { action_id, chord } = &edit {
            let settings = &self.settings.state.current;
            if let Err(why) = crate::settings_editor_section::validate_editor_keybinding_change(settings, action_id, chord) {
                self.settings.state.refuse(why);
                self.note_settings_edit(false);
                return true;
            }
        }
        match self.settings.state.edit(Instant::now(), edit) {
            Edited::Unchanged => return false,
            Edited::Stored => {}
            Edited::TakeOver(what) => self.take_over_edit(what),
        }
        self.note_settings_edit(true);
        true
    }

    fn take_over_edit(&mut self, what: TakeOver) {
        match what {
            // At the start of the next frame, so that no frame has two themes.
            TakeOver::Theme => self.pending_theme_change = Some(self.settings.state.current.theme.into()),
            TakeOver::Motion => {
                let preference = MotionPreference::reduced_if(self.settings.state.current.reduce_motion);
                for ctx in [&self.frame_ctx, &self.settings_detached_context, &self.settings_effect_context]
                    .into_iter()
                    .flatten()
                {
                    motion_preference::apply_motion_preference(ctx, preference);
                    ctx.request_repaint();
                }
            }
            TakeOver::CalendarZone => {
                self.sync_calendar_today();
            }
            TakeOver::ModelSessions(wanted) => self.session_limit.acts.push(SessionLimitAct::Set(wanted)),
            TakeOver::ActionsPerFrame(limit) => {
                self.mcp_action_channel.lock().unwrap_or_else(|e| e.into_inner()).set_burst_limit(limit);
            }
            TakeOver::EditorPrefs | TakeOver::SyntaxPalette => self.sync_editor_prefs_to_panel(),
            TakeOver::EditorChords => self.sync_editor_keymap_to_panel(),
        }
    }

    /// For the log of what happened on screen; a picture of the screen for a model is no action.
    fn note_settings_edit(&self, is_accepted: bool) {
        use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation, GuiDiagnosticPhase};
        if !self.capturing_snapshot {
            let phase = if is_accepted { GuiDiagnosticPhase::Accepted } else { GuiDiagnosticPhase::Rejected };
            record_gui_observation(GuiDiagnosticOperation::SettingsOutcome, phase);
        }
    }

    /// The open code files and notes take over the editor preferences.
    pub(super) fn sync_editor_prefs_to_panel(&self) {
        use handshake_app_state_settings::model::WordWrapMode;
        let prefs = &self.settings.state.current.editor_prefs;
        for panel in self.editor_mounts.code_documents.panels() {
            panel.set_indent_settings(prefs.tab_size as usize, prefs.insert_spaces);
            panel.set_render_whitespace_mode(prefs.render_whitespace);
            panel.set_show_minimap(prefs.minimap_enabled);
            panel.set_sticky_scroll_enabled(prefs.sticky_scroll);
            panel.set_line_numbers_enabled(prefs.line_numbers);
            panel.set_font_size(prefs.editor_font_size);
            panel.set_syntax_palette(self.settings.state.current.syntax_palette.clone());
            panel.set_line_height(prefs.line_height);
            panel.set_bracket_matching_enabled(prefs.bracket_matching);
            panel.set_indent_guides_enabled(prefs.indent_guides);
            match prefs.word_wrap {
                WordWrapMode::Off => {
                    panel.set_wrap_enabled(false);
                    panel.set_wrap_column(None);
                }
                WordWrapMode::On => {
                    panel.set_wrap_enabled(true);
                    panel.set_wrap_column(None);
                }
                WordWrapMode::BoundedColumn(col) => {
                    panel.set_wrap_enabled(true);
                    panel.set_wrap_column(Some(col as usize));
                }
            }
        }
        for rich_state in self.editor_mounts.rich_documents.states() {
            let mut rich_state = rich_state.lock().unwrap_or_else(|e| e.into_inner());
            rich_state.set_editor_font_size(prefs.editor_font_size);
            rich_state.set_reading_mode_default(prefs.reading_mode_default);
        }
    }

    /// The wrap button and Alt+Z of a code pane are the same choice as the preference: write it there.
    pub(super) fn drain_editor_wrap_toggle(&mut self) {
        use handshake_app_state_settings::model::WordWrapMode;
        let panel = self.active_mounted_code_panel();
        let Some(enabled) = panel.take_user_wrap_toggle() else {
            return;
        };
        let new_mode = if enabled {
            match panel.wrap_config().wrap_column {
                Some(col) => WordWrapMode::BoundedColumn(col.min(u16::MAX as usize) as u16),
                None => WordWrapMode::On,
            }
        } else {
            WordWrapMode::Off
        };
        let mut prefs = self.settings.state.current.editor_prefs;
        if prefs.word_wrap != new_mode {
            prefs.word_wrap = new_mode;
            self.edit_setting(Edit::EditorPrefs(prefs));
        }
    }

    /// The minimap button of a code pane is the same choice as the preference: write it there.
    pub(super) fn drain_editor_minimap_toggle(&mut self) {
        let toggled = self.editor_mounts.code_documents.panels().into_iter()
            .find_map(|panel| panel.take_user_minimap_toggle());
        let Some(shown) = toggled else {
            return;
        };
        let mut prefs = self.settings.state.current.editor_prefs;
        if prefs.minimap_enabled != shown {
            prefs.minimap_enabled = shown;
            // The other code panes follow.
            self.edit_setting(Edit::EditorPrefs(prefs));
        }
    }

    /// The open code files and notes take over the chords of the editor actions.
    pub(super) fn sync_editor_keymap_to_panel(&self) {
        use crate::code_editor::{KeymapOverride, KeymapSettings};
        use crate::settings_editor_section::CODE_ACTION_ID_PREFIX;
        let overrides = self.settings.state.current
            .editor_keybindings
            .iter()
            .filter_map(|kb| {
                kb.action_id
                    .strip_prefix(CODE_ACTION_ID_PREFIX)
                    .map(|bare| KeymapOverride {
                        action: bare.to_owned(),
                        chord: kb.chord.clone(),
                    })
            })
            .collect();
        let settings = KeymapSettings { overrides };
        // `from_settings` layers the overrides over the VS Code defaults, so clearing an override and
        // re-syncing reverts that action to its default (custom-if-present-else-default — AC-005).
        for panel in self.editor_mounts.code_documents.panels() {
            panel.reload_keymap_from_settings(&settings);
        }

        use crate::settings_editor_section::RICH_ACTION_ID_PREFIX;
        let rich_overrides: Vec<(&str, &str)> = self.settings.state.current
            .editor_keybindings
            .iter()
            .filter_map(|binding| {
                binding
                    .action_id
                    .strip_prefix(RICH_ACTION_ID_PREFIX)
                    .map(|bare| (bare, binding.chord.as_str()))
            })
            .collect();
        let mut errors = Vec::new();
        for rich_state in self.editor_mounts.rich_documents.states() {
            match rich_state.lock() {
                Ok(mut state) => errors.extend(
                    state.reload_rich_keymap_from_overrides(rich_overrides.iter().copied()),
                ),
                Err(error) => errors.push(format!("rich keymap lock poisoned: {error}")),
            }
        }
        for error in errors {
            tracing::warn!(error = %error, "workspace rich-editor keybinding override ignored");
        }
    }
}
