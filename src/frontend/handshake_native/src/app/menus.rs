//! The menu bar: what it shows and what its items do.

use super::*;

impl HandshakeApp {
    /// Dispatch a [`MenuBarAction`] returned by the top menu bar into the shell's existing state-
    /// mutation paths (MT-015). Returns `true` if app state changed (so the caller can request a
    /// repaint + let the layout change-detector schedule a save). EXHAUSTIVE on `MenuBarAction` so a
    /// new menu action cannot be added without the shell handling it (compiler-enforced).
    ///
    /// `ctx` is needed for the genuine window action (Quit -> viewport Close). Disabled-leaf variants
    /// (document/editor/file-drawer/terminal targets that do not exist yet) are matched but are
    /// unreachable in MT-015 because their leaves render disabled; they are handled as explicit no-ops
    /// so the exhaustive match is honest about which surfaces are not yet wired.
    pub(super) fn dispatch_menu_action(&mut self, ctx: &egui::Context, action: MenuBarAction) -> bool {
        match action {
            // ── Wired (target exists) ──────────────────────────────────────────────────────────────
            MenuBarAction::ToggleTheme => {
                self.current_theme = self.current_theme.toggled();
                self.edit_setting(handshake_app_state_settings::Edit::Theme(self.current_theme.into()));
                // Apply the new palette THIS frame so the menu's checkmark + the shell flip together
                // with no one-frame flicker (red-team R4).
                self.apply_theme_if_changed(ctx);
                true
            }
            MenuBarAction::ToggleViewMode => {
                let other = self.settings.state.current.view_mode.toggled();
                self.edit_setting(handshake_app_state_settings::Edit::ViewMode(other));
                true
            }
            MenuBarAction::ToggleProjectDrawer => {
                self.left_rail_open = !self.left_rail_open;
                true
            }
            MenuBarAction::ToggleBottomPanel => {
                self.bottom_drawer_open = !self.bottom_drawer_open;
                true
            }
            MenuBarAction::ResetLayout => {
                // Arm the confirmation (red-team MC7/R7) — do NOT reset here. The actual reset requires
                // the rendered confirmation through `confirm_reset_layout`.
                self.arm_reset_layout();
                true
            }
            MenuBarAction::OpenQuickSwitcher => {
                // MT-017: route through the opener so the open generation bumps (overlay state reset).
                self.open_quick_switcher();
                true
            }
            MenuBarAction::OpenCommandPalette => {
                // MT-064 V5: both palette openers (OPERATOR and GO) are canonical Argus steps, so
                // the attribution follows the ACTUAL dispatched target instead of one hardcoded id.
                // A GO-menu palette open previously had no completion predicate at all.
                let dispatched = self.dispatched_target();
                let mt033_target = dispatched
                    .as_deref()
                    .filter(|target| {
                        matches!(
                            *target,
                            "menu.operator.command-palette" | "menu.go.command-palette"
                        )
                    })
                    .unwrap_or("menu.operator.command-palette")
                    .to_owned();
                let mt033_target = mt033_target.as_str();
                let mt033_attributed = dispatched.as_deref() == Some(mt033_target);
                if mt033_attributed {
                    let semantic = serde_json::json!({
                        "action": "open-command-palette",
                        "target": mt033_target,
                        "expected_dialog": crate::command_palette::PALETTE_DIALOG_AUTHOR_ID,
                    })
                    .to_string();
                    self.observed.stage_action
                        .begin(Instant::now(), mt033_target, semantic);
                }
                self.open_command_palette();
                if mt033_attributed {
                    self.observed.stage_action.applied_for(
                        mt033_target,
                        serde_json::json!({
                            "palette_open": self.command_palette_open,
                            "palette_open_generation": self.command_palette_open_count,
                            "dialog_author_id": crate::command_palette::PALETTE_DIALOG_AUTHOR_ID,
                        })
                        .to_string(),
                    );
                }
                true
            }
            MenuBarAction::OpenSettings => {
                self.open_settings();
                true
            }
            MenuBarAction::ShowAbout => {
                self.about_open = true;
                true
            }
            MenuBarAction::FocusNextPane => self.focus_pane(true),
            MenuBarAction::FocusPrevPane => self.focus_pane(false),
            MenuBarAction::CloseActiveTab => self.close_active_tab(),
            MenuBarAction::OpenSwarmBoard => self.navigate_to_tab("swarm"),
            MenuBarAction::NavigateToTab(tab_id) => {
                let attributed_target = (tab_id == "flight-recorder")
                    .then(|| self.dispatched_target())
                    .flatten()
                    .filter(|target| {
                        matches!(
                            target.as_str(),
                            "menu.operator.flight-recorder" | "menu.run.flight-recorder"
                        )
                    });
                let opened = self.navigate_to_tab(&tab_id);
                if opened {
                    if tab_id == "flight-recorder" {
                        self.editor_mounts.secondary.flight_recorder.open();
                    }
                    if let (Some(target), Some(pane_id)) =
                        (attributed_target, self.active_pane.as_ref())
                    {
                        self.observed.flight_recorder_open
                            .begin(Instant::now(), &target, pane_id.to_string());
                    }
                }
                opened
            }
            MenuBarAction::OpenModelSessionLaunch => self.open_model_launch(),
            MenuBarAction::OpenTerminal => self.open_workspace_terminal(),
            MenuBarAction::OpenWorkspacePicker => self.open_workspace_root_dialog(),
            MenuBarAction::OpenCodeFile => {
                self.pick_code_file(ctx);
                true
            }
            MenuBarAction::OpenCodeFolder => {
                self.pick_code_folder(ctx);
                true
            }
            MenuBarAction::QuitApp => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                false
            }
            // WP-KERNEL-012 MT-069 (E11 menu wire-up): an editor FILE/EDIT menu item dispatches its real
            // editor command by id through the ONE shared dispatcher the command palette also calls
            // (`dispatch_editor_command`), so menu-driven and palette-driven editor actions share one path
            // (RISK-001). The menu handler routes by command id ONLY — no inline editor logic here.
            MenuBarAction::EditorCommand(command_id) => {
                self.dispatch_editor_command(ctx, command_id)
            }
            // WP-KERNEL-012 wave-6 (S6 item 1): a VIEW > Open Editor Surfaces entry OPENS its mounted
            // editor pane by routing the carried `view.*` open command through the ONE shared
            // `dispatch_palette_action` path the command palette also calls, so the menu open and the
            // palette open reach the SAME `open_content_on_active_pane` primitive (no forked open logic).
            MenuBarAction::OpenViewSurface(command_id) => {
                // WP-KERNEL-012 MT-079 V5: bind the canonical Argus click that is dispatching THIS
                // leaf to the durable host-mount observer BEFORE the open runs, so the pre-dispatch
                // tab facts are the ones the reconciler compares the post-state against. Attribution
                // is by the exact dispatched click target (the MT-036 discipline), so a pointer-driven
                // operator open never binds a receipt.
                let attributed = self
                    .dispatched_target()
                    .filter(|target| Self::view_surface_pane_type(target).is_some());
                if let Some(target) = attributed {
                    self.begin_open_surface(&target);
                }
                self.dispatch_palette_action(ctx, command_id)
            }
            MenuBarAction::FocusWindow(pane_id) => self.bring_pane_to_front(ctx, pane_id),
            MenuBarAction::AppCommand(command_id) => {
                let changed = self.dispatch_palette_action(ctx, command_id);
                for (author_id, _, command) in crate::top_menu_bar::AGENDA_MENU_ITEMS {
                    if *command == command_id {
                        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                            ctx, author_id,
                        );
                    }
                }
                changed
            }
            // ── Disabled in MT-015 (target surface is a future MT) — leaves render disabled, so these
            //    are unreachable; handled as explicit no-ops to keep the match honest + exhaustive. ──
            MenuBarAction::NewDocument
            | MenuBarAction::SaveActiveDocument
            | MenuBarAction::SaveAllDocuments
            | MenuBarAction::EditorUndo
            | MenuBarAction::EditorRedo
            | MenuBarAction::EditCut
            | MenuBarAction::EditCopy
            | MenuBarAction::EditPaste
            | MenuBarAction::OpenFindReplace
            | MenuBarAction::OpenWorkspaceSearch
            | MenuBarAction::ToggleFileDrawer => false,
        }
    }

    /// WP-KERNEL-012 MT-069: whether an editor pane is the focusable/active target this frame — the live
    /// ENABLE PREDICATE for the FILE/EDIT editor menu + palette items. True when the running pane registry
    /// holds at least one editor pane (`PaneType::CodeSymbol` code editor or `PaneType::LoomWikiPage`
    /// Notes/rich editor), which MT-079 host-mounts as the real editor factories. When no editor pane is
    /// mounted, the editor menu/palette items render DISABLED (honest, not fake-enabled). A poisoned/locked
    /// registry is treated as "no editor available" (fail-closed) rather than panicking on the frame.
    pub fn editor_available(&self) -> bool {
        if self.focused_handpick_note_binding().is_some() { return true }
        self.pane_registry
            .lock()
            .map(|reg| {
                reg.iter().any(|(_, record)| {
                    matches!(
                        record.pane_type,
                        PaneType::CodeSymbol | PaneType::LoomWikiPage
                    )
                })
            })
            .unwrap_or(false)
    }

    pub(super) fn close_open_top_menu_after_leaf(&mut self, ctx: &egui::Context) {
        // A model leaf can dispatch while `refresh_mcp_snapshot` renders its isolated context. Close
        // the corresponding popup in the stored live frame as well; otherwise the next live frame
        // observes that stale popup and resurrects `mcp_open_top_menu`, leaving the newly opened
        // overlay disabled behind it.
        if self.capturing_snapshot {
            if let Some(live_ctx) = self.frame_ctx.clone() {
                crate::top_menu_bar::close_all_menu_popups(&live_ctx);
            }
        }
        crate::top_menu_bar::close_all_menu_popups(ctx);
        self.mcp_open_top_menu = None;
        self.mcp_open_top_menu_state = None;
        self.mcp_open_document_formatter = None;
    }

    /// Build the per-frame [`MenuBarState`] the menu bar reads for checkmarks + enable/disable. `ctx` is
    /// threaded so the MT-069 editor enable predicates can read the live InteractionBus (unified-undo +
    /// clipboard) — the SAME shared state the keyboard paths mutate, so menu enable state never diverges.
    pub(super) fn menu_bar_state(&self, ctx: &egui::Context) -> MenuBarState {
        let has_active_tab = self
            .module_target_pane()
            .and_then(|p| self.tab_bar_states.get(&p))
            .map(|bar| bar.active().is_some())
            .unwrap_or(false);
        let editor_enable = self.editor_menu_enable_context(ctx);
        MenuBarState {
            active_module: self.active_module(),
            theme_is_dark: self.current_theme == HsTheme::Dark,
            view_mode_is_nsfw: self.settings.state.current.view_mode == handshake_app_state_settings::model::SettingsViewMode::Nsfw,
            project_drawer_open: self.left_rail_open,
            bottom_drawer_open: self.bottom_drawer_open,
            has_active_tab,
            // MT-069 editor enable predicates (live, read from the shared substrate).
            editor_available: editor_enable.editor_available,
            active_code_editor: editor_enable.active_code_editor,
            active_rich_editor: editor_enable.active_rich_editor,
            editor_can_undo: editor_enable.editor_can_undo,
            editor_can_cross_pane_undo: editor_enable.editor_can_cross_pane_undo,
            editor_can_redo: editor_enable.editor_can_redo,
            editor_can_paste: editor_enable.editor_can_paste,
            editor_can_save: editor_enable.editor_can_save,
            // MT-069 REMEDIATION: GO > Back/Forward reflect the LIVE jump-history state of the mounted
            // code panel (VS Code semantics — no fake-enable).
            editor_can_nav_back: editor_enable.editor_can_nav_back,
            editor_can_nav_forward: editor_enable.editor_can_nav_forward,
        }
    }

    /// The open panes for the WINDOW menu, in pane order. Equal titles are numbered.
    pub(super) fn menu_windows(&self) -> Vec<MenuWindow> {
        let modules = self
            .editor_mounts
            .secondary
            .atelier_modules
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut panes: Vec<_> = self.tab_bar_states.iter().collect();
        panes.sort_by(|a, b| a.0.cmp(b.0));
        let titles: Vec<String> = panes
            .iter()
            .map(|(_, bar)| {
                bar.active()
                    .map_or("Empty pane".to_owned(), |tab| tab.label())
            })
            .collect();
        panes
            .iter()
            .enumerate()
            .map(|(index, (pane_id, _))| {
                let mut title = titles[index].clone();
                if titles.iter().filter(|other| **other == title).count() > 1 {
                    let number = titles[..=index]
                        .iter()
                        .filter(|other| **other == title)
                        .count();
                    title.push_str(&format!(" ({number})"));
                }
                if self.popout_manager.is_popped_out(pane_id) {
                    title.push_str(" - own window");
                }
                MenuWindow {
                    pane_id: (*pane_id).clone(),
                    module: modules.get(*pane_id).copied(),
                    title,
                    active: self.active_pane.as_ref() == Some(*pane_id),
                }
            })
            .collect()
    }

    /// Makes an open pane the active one and brings it, or its own window, to the front.
    pub(super) fn bring_pane_to_front(&mut self, ctx: &egui::Context, pane_id: PaneId) -> bool {
        if !self.tab_bar_states.contains_key(&pane_id) {
            return false;
        }
        let author_id = crate::top_menu_bar::window_item_author_id(&pane_id);
        if let Some(popout) = self.popout_manager.get(&pane_id) {
            // A model's click reaches this frame as an AccessKit request. It must not take the
            // keyboard focus from the person at the computer.
            let by_model = ctx.input(|input| {
                input.events.iter().any(|event| {
                    matches!(event, egui::Event::AccessKitActionRequest(request)
                        if request.action == egui::accesskit::Action::Click)
                })
            });
            if !by_model {
                for command in [
                    egui::ViewportCommand::Minimized(false),
                    egui::ViewportCommand::Focus,
                ] {
                    ctx.send_viewport_cmd_to(popout.viewport_id, command);
                }
            }
        } else if let Some(owner) = &self.kumihimo_host {
            let mut owner = owner.lock().unwrap_or_else(|error| error.into_inner());
            if let Err(error) = owner.bring_to_front(&pane_id) {
                tracing::warn!(%error, "pane could not be brought to the front");
                return false;
            }
        }
        self.active_pane = Some(pane_id);
        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, &author_id);
        true
    }

    pub(super) fn editor_menu_enable_context(
        &self,
        ctx: &egui::Context,
    ) -> crate::command_registry::EditorMenuEnableContext {
        let editor_available = self.editor_available();
        let active_editor_target = self.active_editor_target(ctx);
        let active_code_editor = active_editor_target == Some(ActiveEditorTarget::Code);
        let active_rich_editor = active_editor_target == Some(ActiveEditorTarget::Rich);
        let active_editor = active_code_editor || active_rich_editor;
        crate::command_registry::EditorMenuEnableContext {
            editor_available,
            active_code_editor,
            active_rich_editor,
            editor_can_undo: self.editor_can_undo(ctx),
            editor_can_cross_pane_undo: self.editor_can_cross_pane_undo(ctx),
            editor_can_redo: self.editor_can_redo(ctx),
            // The system clipboard can hold text of another program at any moment and is only read by a
            // paste itself, so Paste is available whenever an editor can take it.
            editor_can_paste: active_editor,
            editor_can_save: !active_editor && self.save_pane(ctx).is_some(),
            editor_can_nav_back: active_code_editor
                && self.active_mounted_code_panel().can_navigate_back(),
            editor_can_nav_forward: active_code_editor
                && self.active_mounted_code_panel().can_navigate_forward(),
        }
    }
}
