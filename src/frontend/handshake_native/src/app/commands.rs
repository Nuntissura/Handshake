//! Commands of the palette and of the editor menus.

use super::*;

impl HandshakeApp {
    /// Dispatch a command id picked in the palette (MT-016) into the existing shell state-mutation
    /// paths, the native mirror of the React `onAction` handler. Returns `true` if app state changed
    /// (so the caller can request a repaint + let the layout change-detector schedule a save). Editor
    /// (`editor.*`) commands are guarded on an active document (red-team R5/MC5); since the native
    /// editor surface is a future MT, they are currently always skipped with a logged warning rather
    /// than panicking. An unknown id is a safe no-op with a logged warning.
    pub(super) fn dispatch_palette_action(&mut self, ctx: &egui::Context, command_id: &str) -> bool {
        if let Some(module) = ModuleId::from_data_id(command_id) {
            let changed = self.set_module(module);
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, command_id);
            return changed;
        }
        match command_id {
            "usermanual.open" => self.navigate_to_tab("user-manual"),
            "usermanual.search" => {
                if !self.navigate_to_tab("user-manual") {
                    return false;
                }
                self.editor_mounts.secondary.manual_state
                    .lock().unwrap_or_else(|e| e.into_inner())
                    .search_focus_requested = true;
                true
            }
            "settings.open" => {
                self.open_settings();
                true
            }
            crate::command_registry::CMD_TERMINAL_OPEN_WORKSPACE => self.open_workspace_terminal(),
            crate::command_registry::CMD_MODEL_SESSION_LAUNCH_WORKSPACE => {
                self.open_model_launch()
            }
            "theme.toggle" => {
                self.current_theme = self.current_theme.toggled();
                self.edit_setting(handshake_app_state_settings::Edit::Theme(self.current_theme.into()));
                self.apply_theme_if_changed(ctx);
                true
            }
            "viewmode.toggle" => {
                let other = self.settings.state.current.view_mode.toggled();
                self.edit_setting(handshake_app_state_settings::Edit::ViewMode(other));
                true
            }
            "layout.reset" => {
                // Mirror the VIEW > Reset Layout arm-then-confirm safety (red-team MC7): arming, not an
                // immediate wipe.
                self.arm_reset_layout();
                true
            }
            "swarmboard.open" => self.navigate_to_tab("swarm"),
            "swarmdiagnostics.open" => self.navigate_to_tab("swarm-lane-diagnostics"),
            "inferencelab.open" => self.navigate_to_tab("inference-lab"),
            "flightrecorder.open" => {
                self.editor_mounts.secondary.flight_recorder.open();
                self.navigate_to_tab("flight-recorder")
            }
            "pane.next" => self.focus_pane(true),
            "pane.prev" => self.focus_pane(false),
            "drawer.project.toggle" => {
                self.left_rail_open = !self.left_rail_open;
                true
            }
            "drawer.bottom.toggle" => {
                self.bottom_drawer_open = !self.bottom_drawer_open;
                true
            }
            crate::fems::memory_proposal::FEMS_PROPOSE_COMMAND_ID => {
                // Dispatch the SAME registered shared-bus command used by MCP/agent callers. Its handler
                // captures the workspace-versioned selection + emitter and stages a one-shot request; the
                // mounted app consumes that request immediately when the palette owns this frame (or at
                // frame start for external callers). No palette-only proposal builder or selection path.
                let bus = crate::interop::InteractionBus::get_or_init(ctx);
                let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                    crate::fems::memory_proposal::register_propose_to_memory_command(bus);
                    let dispatched = bus.dispatch_command(
                        ctx,
                        crate::fems::memory_proposal::FEMS_PROPOSE_COMMAND_ID,
                    );
                    let pending = dispatched
                        .then(|| bus.take_pending_memory_proposal_request())
                        .flatten();
                    (dispatched, pending)
                })
                .unwrap_or((false, None));
                if let Some(request) = dispatched.1 {
                    self.draft_memory_proposal(request);
                }
                dispatched.0
            }
            "interop.route-to-stage" => self.route_to_stage(ctx),
            crate::interop::CMD_EMBED_STAGE_CAPTURE => {
                let bus = crate::interop::InteractionBus::get_or_init(ctx);
                crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                    crate::interop::register_embed_stage_capture_command(bus);
                    bus.dispatch_command(ctx, crate::interop::CMD_EMBED_STAGE_CAPTURE)
                });
                self.open_stage_surface(ctx);
                self.stage().press_embed();
                true
            }
            // ── WP-KERNEL-012 E11 remediation wave: the `view.*` operator open routes for the previously
            // ORPHANED side panes. Each opens the named pane on the active work surface through the SAME
            // `open_content_on_active_pane` primitive every other open route uses.
            crate::command_registry::CMD_VIEW_RELEVANT_MEMORY => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::RELEVANT_MEMORY_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_STAGE => {
                self.open_stage_surface(ctx);
                true
            }
            crate::command_registry::CMD_VIEW_ATELIER => {
                let target = "menu.view.toggle-atelier";
                let attributed = self.dispatched_target().as_deref() == Some(target);
                if attributed {
                    let semantic = serde_json::json!({
                        "action": "toggle-atelier-panel",
                        "target": target,
                        "expected_panel": crate::atelier_side_panel::PANEL_AUTHOR_ID,
                    })
                    .to_string();
                    self.observed.stage_action.begin(Instant::now(), target, semantic);
                }
                self.atelier_panel_open = !self.atelier_panel_open;
                if attributed {
                    self.observed.stage_action.applied_for(
                        target,
                        serde_json::json!({
                            "panel_author_id": crate::atelier_side_panel::PANEL_AUTHOR_ID,
                            "panel_open": self.atelier_panel_open,
                        })
                        .to_string(),
                    );
                }
                ctx.request_repaint();
                true
            }
            crate::command_registry::CMD_VIEW_TAGS => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::TAGS_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_SIDEBAR => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::SIDEBAR_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_BLOCK_COLLECTIONS => self
                .open_content_on_active_pane(
                    crate::editor_pane_factories::placeholder_pane_type(
                        crate::editor_pane_factories::BLOCK_COLLECTIONS_PANE_LABEL,
                    ),
                    None,
                ),
            crate::command_registry::CMD_VIEW_OUTLINE => {
                self.open_outline();
                true
            }
            crate::command_registry::CMD_VIEW_GRAPH => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::GRAPH_VIEW_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_FOLDERS => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::FOLDER_TREE_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_OUTGOING_LINKS => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::OUTGOING_LINKS_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_JOURNAL => {
                self.open_content_on_active_pane(PaneType::LoomDailyJournal, None)
            }
            crate::command_registry::CMD_AGENDA_TODAY => {
                let today = self.sync_calendar_today();
                let events = &self.editor_mounts.secondary.calendar.events;
                events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(crate::graph::daily_journal_panel::DailyJournalEvent::DateNavigated(today));
                true
            }
            crate::command_registry::CMD_VIEW_DIFF_MERGE => {
                // WP-KERNEL-012 MT-009 REMEDIATION: the palette route now CONSTRUCTS a real diff when
                // the mounted rich document's SaveManager sits in a save CONFLICT (server vs local —
                // the two real buffers the shell holds); otherwise it clears any previous diff and opens
                // the pane on the honest empty state ("open one from a conflict dialog or the palette").
                // Previously this only opened the pane and `diff_slot` was NEVER populated (a permanent
                // empty state), and a later no-conflict open could leave a stale prior diff visible.
                self.open_diff_from_save_conflict();
                self.open_content_on_active_pane(
                    crate::editor_pane_factories::placeholder_pane_type(
                        crate::editor_pane_factories::DIFF_MERGE_PANE_LABEL,
                    ),
                    None,
                )
            }
            // ── WP-KERNEL-012 wave-6 (S6 item 1): the CORE native-editor surface open routes. Each opens
            // its real host-mounted editor pane on the active work surface through the SAME
            // `open_content_on_active_pane` primitive every other open route uses (MT-079/080 registered
            // the live factories over these PaneTypes, so none is a placeholder no-op).
            crate::command_registry::CMD_VIEW_CODE_EDITOR => {
                self.open_content_on_active_pane(PaneType::CodeSymbol, None)
            }
            crate::command_registry::CMD_VIEW_RICH_NOTE => {
                self.open_content_on_active_pane(PaneType::LoomWikiPage, None)
            }
            crate::command_registry::CMD_VIEW_WIKI_PROJECTION => {
                self.open_last_wiki_page()
            }
            crate::command_registry::CMD_VIEW_CANVAS => {
                self.open_content_on_active_pane(PaneType::AtelierEditor, None)
            }
            crate::command_registry::CMD_VIEW_LOOM_SEARCH => {
                self.open_content_on_active_pane(PaneType::LoomSearchV2, None)
            }
            crate::command_registry::CMD_VIEW_FIND_IN_FILES => {
                self.open_content_on_active_pane(PaneType::FindInFiles, None)
            }
            // WP-KERNEL-012 MT-098 (operator menu-bar gap closeout): open the mounted Runtime Chat pane on
            // the active work surface. The `ChatPaneFactory` registered over `PaneType::RuntimeChat` renders
            // the shared runtime-chat panel, so this is a REAL open (not a placeholder no-op).
            crate::command_registry::CMD_VIEW_CHAT => {
                self.open_content_on_active_pane(PaneType::RuntimeChat, None)
            }
            // WP-KERNEL-012 MT-069 (E11 menu wire-up): the editor FILE/EDIT menu + palette commands MT-079
            // host-mounted. Route through the ONE shared dispatcher the menu bar also calls, so the palette
            // path and the menu path are the SAME single substrate (RISK-001: no forked dispatch). The
            // `workbench.*` command-palette/quick-open ids and every `editor.{file,edit,find}.*` id resolve
            // there. (The rich-text `editor.format.*` / `editor.block.*` etc. catalog commands stay disabled
            // and are not dispatched, so they never reach here as an enabled Run.)
            id if crate::command_registry::all_commands().iter().any(|c| {
                c.id == id && c.kind == crate::command_registry::CommandKind::EditorMenu
            }) =>
            {
                self.dispatch_editor_command(ctx, id)
            }
            id if id.starts_with("editor.") => {
                // A rich-text editor format/block command dispatched through the palette is guarded
                // (red-team R5/MC5) so it never panics with no active document. These rows are disabled
                // (no pinned rich-text document yet), so a Run should not reach here; log + skip if it does
                // rather than fake an edit.
                tracing::warn!("palette: editor command {id} skipped (no active editor document)");
                false
            }
            other => {
                tracing::warn!("palette: unknown command id {other}");
                false
            }
        }
    }

    /// WP-KERNEL-012 MT-069 (E11 menu wire-up): the ONE dispatcher both the top menu bar and the command
    /// palette route the editor FILE/EDIT commands through, so menu-driven and palette-driven editor
    /// actions share ONE code path (RISK-001: no forked dispatch; the menu handler contains no inline
    /// editor logic — it only routes by command id to here). Each id is wired to the EXISTING shell single
    /// substrate, NOT a new code path:
    ///
    /// - **Undo / Redo** dispatch the registered [`CMD_UNDO`]/[`CMD_REDO`] on the shared MT-031
    ///   [`InteractionBus`](crate::interop::InteractionBus), which resolves the FOCUSED pane and pops the
    ///   MT-035 unified-undo scope — the SAME entry the keyboard Ctrl+Z/Ctrl+Y path reaches, so menu undo
    ///   and keyboard undo share one stack (AC-004 / MC-002 / RISK-002).
    /// - **Cut / Copy / Paste / Select All** dispatch the registered [`CMD_CUT`]/[`CMD_COPY`]/[`CMD_PASTE`]/
    ///   [`CMD_SELECT_ALL`] on the bus (the MT-031 shared clipboard + selection substrate).
    /// - **Find** opens the search of the editor in front; **Find/Replace in Files** opens the MT-029 `FindInFiles` surface
    ///   pane (the existing workspace-search route).
    /// - **Save / Save All / Save As / Export** route to the MT-020 editor save path via the mounted code
    ///   pane's command channel (`request_save_for_host`), recording `last_editor_command` so the dispatch
    ///   is observable; the editor command owns the handshake_core write — the shell never writes directly
    ///   and never opens a local-database/shell-local path — SQLite is banned outright
    ///   (AC-004 / MC-004 / RISK-004).
    /// - **Command Palette / Quick Switcher** open the ONE WP-011 palette / switcher (no second palette).
    /// - **GO-nav ids** ([`is_go_nav_pending`](crate::command_registry::is_go_nav_pending)) whose owning
    ///   command is not yet registered emit a typed LOGGED no-op — never `todo!()`/`unimplemented!()`/
    ///   `panic!()` (AC-003 / AC-006 / MC-003).
    ///
    /// Returns `true` when the dispatch produced an observable effect (so the caller requests a repaint),
    /// `false` for a logged no-op. The bus commands are registered idempotently at the dispatch site (the
    /// same WRAP-not-fork pattern the route-to-stage / propose-to-memory arms use), so a first dispatch
    /// wires them up without forking the editor-pane mount logic.
    pub(super) fn dispatch_editor_command(&mut self, ctx: &egui::Context, command_id: &str) -> bool {
        use crate::command_registry as cr;
        use crate::interop::{InteractionBus, CMD_UNDO_CROSS_PANE};

        // GO-nav ids whose owner has not yet registered the live code-nav command: a typed logged no-op
        // (never a panic), keeping the item honestly inert until its owner MT lands (AC-003 / MC-003).
        if cr::is_go_nav_pending(command_id) {
            tracing::info!(
                "editor command {command_id} not yet available (GO-nav owner unregistered); no-op"
            );
            return false;
        }

        match command_id {
            // ── Undo / Redo -> MT-035 unified-undo scope via the shared bus (one stack, menu+keyboard) ──
            cr::CMD_EDITOR_EDIT_UNDO | cr::CMD_EDITOR_EDIT_REDO
                if self.undo_target_pane(ctx).is_some_and(|pane| {
                    self.editor_target_for_pane(&pane) == Some(ActiveEditorTarget::Rich)
                        && !self.note_takes_edits(self.note_view_in(&pane))
                }) => false,
            cr::CMD_EDITOR_EDIT_UNDO => {
                let mt035_target = "menu.edit.undo";
                if let Some(semantic) = self.dispatched_semantic(mt035_target) {
                    let baseline = self.undo_baseline(ctx);
                    self.observed.unified_undo
                        .begin(Instant::now(), mt035_target, semantic, baseline);
                }
                self.publish_undo_documents(ctx);
                let bus = InteractionBus::get_or_init(ctx);
                let target = self.undo_target_pane(ctx);
                let cross_only = target
                    .as_ref()
                    .is_some_and(|pane| self.undo_target_is_cross_only(pane));
                let dispatched = InteractionBus::with_try_lock(&bus, |b| match target {
                    Some(pane) => {
                        b.set_undo_focus_owner(pane.clone(), cross_only);
                        if cross_only {
                            b.undo_cross_pane().is_some()
                        } else {
                            b.undo(&pane).is_some()
                        }
                    }
                    None => b.undo_cross_pane().is_some(),
                })
                .unwrap_or(false);
                ctx.request_repaint();
                dispatched
            }
            cr::CMD_EDITOR_EDIT_REDO => {
                self.publish_undo_documents(ctx);
                let bus = InteractionBus::get_or_init(ctx);
                let target = self.undo_target_pane(ctx);
                let cross_only = target
                    .as_ref()
                    .is_some_and(|pane| self.undo_target_is_cross_only(pane));
                let dispatched = InteractionBus::with_try_lock(&bus, |b| match target {
                    Some(pane) => {
                        b.set_undo_focus_owner(pane.clone(), cross_only);
                        if cross_only {
                            b.redo_cross_pane().is_some()
                        } else {
                            b.redo(&pane).is_some()
                        }
                    }
                    None => b.redo_cross_pane().is_some(),
                })
                .unwrap_or(false);
                ctx.request_repaint();
                dispatched
            }
            cr::CMD_EDITOR_EDIT_UNDO_CROSS_PANE => {
                let mt035_target = "menu.edit.undo-cross-pane";
                if let Some(semantic) = self.dispatched_semantic(mt035_target) {
                    let baseline = self.undo_baseline(ctx);
                    self.observed.unified_undo
                        .begin(Instant::now(), mt035_target, semantic, baseline);
                }
                let bus = InteractionBus::get_or_init(ctx);
                let dispatched = InteractionBus::with_try_lock(&bus, |b| {
                    b.register_undo_commands();
                    b.dispatch_command(ctx, CMD_UNDO_CROSS_PANE)
                })
                .unwrap_or(false);
                ctx.request_repaint();
                dispatched
            }
            cr::CMD_EDITOR_EDIT_SHOW_UNDO_HISTORY => {
                self.undo_history_open = true;
                ctx.request_repaint();
                true
            }
            // ── Cut / Copy / Paste / Select All / Find -> MT-031 shared clipboard + selection substrate ──
            cr::CMD_EDITOR_EDIT_CUT
            | cr::CMD_EDITOR_EDIT_COPY
            | cr::CMD_EDITOR_EDIT_PASTE
            | cr::CMD_EDITOR_EDIT_SELECT_ALL
            | cr::CMD_EDITOR_FIND_FIND => {
                let chosen = match command_id {
                    // Clipboard commands follow the CARET. See `clipboard_pane`.
                    cr::CMD_EDITOR_EDIT_CUT
                    | cr::CMD_EDITOR_EDIT_COPY
                    | cr::CMD_EDITOR_EDIT_PASTE => self.clipboard_pane(ctx),
                    _ => self.command_pane(ctx),
                };
                let active_target = chosen
                    .as_ref()
                    .and_then(|pane_id| self.editor_target_for_pane(pane_id));
                match (active_target, command_id) {
                    (Some(ActiveEditorTarget::Code), cr::CMD_EDITOR_EDIT_SELECT_ALL) => {
                        let panel = self.active_mounted_code_panel();
                        panel.dispatch_action(
                            crate::code_editor::keymap::CodeEditorAction::SelectAll,
                        );
                        // A menu/palette command moves egui focus onto the menu itself, so the code
                        // pane's focus-gated per-frame publisher intentionally stays quiet. Publish the
                        // newly materialized selection at this host command boundary; otherwise FEMS,
                        // Copy, and other shared-selection consumers see the stale caret/None state.
                        if let Some(pane_id) = chosen {
                            let selection =
                                crate::code_editor::interop_adapter::selection_for(&panel, pane_id);
                            let bus = crate::interop::InteractionBus::get_or_init(ctx);
                            crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                                bus.set_selection(selection);
                            });
                        }
                        ctx.request_repaint();
                        return true;
                    }
                    (Some(target), cr::CMD_EDITOR_FIND_FIND) => {
                        return self.open_find(ctx, target);
                    }
                    (Some(ActiveEditorTarget::Rich), cr::CMD_EDITOR_EDIT_SELECT_ALL) => {
                        let rich_state = self.active_rich_state();
                        let selected = rich_state.lock().is_ok_and(|mut state| {
                            // The menu took the focus; the note gets it back with its selection.
                            state.editor_focus_pending = !state.shown_read_only;
                            state.select_all()
                        });
                        ctx.request_repaint();
                        return selected;
                    }
                    (Some(_), _) => {}
                    (None, _) => {
                        tracing::info!(
                            "editor command {command_id} requires an active editor target; no-op"
                        );
                        return false;
                    }
                }
                let chosen = chosen.expect("active editor target was checked above");
                let dispatched =
                    self.dispatch_clipboard_editor_command(ctx, &chosen, command_id);
                ctx.request_repaint();
                dispatched
            }
            // ── Find/Replace in Files -> the MT-029 FindInFiles workspace-search surface pane ──
            cr::CMD_EDITOR_FIND_REPLACE => match self.active_editor_target(ctx) {
                Some(ActiveEditorTarget::Code) => {
                    self.active_mounted_code_panel()
                        .dispatch_action(crate::code_editor::keymap::CodeEditorAction::OpenReplace);
                    ctx.request_repaint();
                    true
                }
                Some(ActiveEditorTarget::Rich) => {
                    let rich_state = self.active_rich_state();
                    if let Ok(mut state) = rich_state.lock() {
                        state.open_find_replace_for_host(true);
                    }
                    ctx.request_repaint();
                    true
                }
                None => {
                    tracing::info!("editor Replace requires an active editor target; no-op");
                    false
                }
            },
            cr::CMD_EDITOR_FIND_IN_FILES | cr::CMD_EDITOR_REPLACE_IN_FILES => {
                let replace = command_id == cr::CMD_EDITOR_REPLACE_IN_FILES;
                if !self.open_find_in_files(ctx, replace) {
                    tracing::info!("editor command {command_id} could not open Find in Files; no-op");
                    return false;
                }
                true
            }
            // ── Focused code-editor transforms/folds -> the mounted panel's real action dispatcher ────────
            cr::CMD_EDITOR_EDIT_TOGGLE_COMMENT
            | cr::CMD_EDITOR_EDIT_FORMAT_DOCUMENT
            | cr::CMD_EDITOR_FOLD_AT_CURSOR
            | cr::CMD_EDITOR_UNFOLD_AT_CURSOR
            | cr::CMD_EDITOR_FOLD_ALL
            | cr::CMD_EDITOR_UNFOLD_ALL => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                // Route the intent to the SAME `dispatch_action` entry the code editor's keymap reaches:
                // `ToggleComment` -> MT-051 `apply_line_transform(line_ops::toggle_comment)` (a real,
                // observable buffer mutation), `FormatDocument` -> MT-050 `request_format_document` (arms a
                // real `textDocument/formatting` request; a no-op + toast when no formatter is available —
                // the honest MT-050 disabled path, never a fake effect). The shell does NOT re-implement the
                // transform; it dispatches the editor's own command id to the mounted code panel
                // (`dispatch_action` takes `&self` via interior mutability), so menu + keymap share ONE path
                // (MC-001 / RISK-001). This is NOT a bare repaint — the editor buffer/request actually moves.
                let action = match command_id {
                    cr::CMD_EDITOR_EDIT_TOGGLE_COMMENT => {
                        crate::code_editor::keymap::CodeEditorAction::ToggleComment
                    }
                    cr::CMD_EDITOR_EDIT_FORMAT_DOCUMENT => {
                        crate::code_editor::keymap::CodeEditorAction::FormatDocument
                    }
                    cr::CMD_EDITOR_FOLD_AT_CURSOR => {
                        crate::code_editor::keymap::CodeEditorAction::FoldAtCursor
                    }
                    cr::CMD_EDITOR_UNFOLD_AT_CURSOR => {
                        crate::code_editor::keymap::CodeEditorAction::UnfoldAtCursor
                    }
                    cr::CMD_EDITOR_FOLD_ALL => {
                        crate::code_editor::keymap::CodeEditorAction::FoldAll
                    }
                    cr::CMD_EDITOR_UNFOLD_ALL => {
                        crate::code_editor::keymap::CodeEditorAction::UnfoldAll
                    }
                    _ => unreachable!("matched code-editor command ids above"),
                };
                let panel = self.active_mounted_code_panel();
                if command_id == cr::CMD_EDITOR_EDIT_FORMAT_DOCUMENT
                    && !panel.format_menu_descriptors()[0].enabled
                {
                    return false;
                }
                panel.dispatch_action(action);
                ctx.request_repaint();
                true
            }
            // ── MT-035: Rename Symbol / Quick Fix -> the mounted code panel (the SAME dispatch_action
            //    entry the F2 / Ctrl+. keymap chords and the editor body context menu reach). Requires an
            //    active CODE editor target; otherwise a typed logged no-op (never a fake effect). ────────
            cr::CMD_EDITOR_RENAME_SYMBOL | cr::CMD_EDITOR_QUICK_FIX => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                let action = match command_id {
                    cr::CMD_EDITOR_RENAME_SYMBOL => {
                        crate::code_editor::keymap::CodeEditorAction::RenameSymbol
                    }
                    cr::CMD_EDITOR_QUICK_FIX => {
                        crate::code_editor::keymap::CodeEditorAction::QuickFix
                    }
                    _ => unreachable!("matched rename/quick-fix command ids above"),
                };
                self.active_mounted_code_panel().dispatch_action(action);
                ctx.request_repaint();
                true
            }
            // ── Save -> SCOPED to the FOCUSED pane (MT-069 REMEDIATION) ───────────────────────────────
            cr::CMD_EDITOR_FILE_SAVE => {
                // Previously Save unconditionally invoked the RICH SaveManager AND pinged the code
                // channel — so a focused CODE pane's Ctrl+S/menu Save silently saved the (possibly
                // untouched) rich document. Now: a focused code pane routes ONLY to the code pane's
                // host-save channel (its honest typed carry state — `last_editor_command` records the
                // dispatch; the code document WRITE remains the documented typed carry, never a silent
                // rich save in its place). A focused rich/Notes pane reaches the REAL MT-020 SaveManager
                // save entry; no active editor target is a logged no-op rather than a wrong-pane save.
                let pane = self.save_pane(ctx);
                let saved = match pane.and_then(|pane| Some((self.editor_target_for_pane(&pane)?, pane))) {
                    Some((ActiveEditorTarget::Code, _)) => {
                        self.active_mounted_code_panel().request_save_for_host();
                        true
                    }
                    Some((ActiveEditorTarget::Rich, pane)) => self.save_note_view(self.note_view_in(&pane)),
                    None => self.save_active_journal(),
                };
                ctx.request_repaint();
                saved
            }
            // ── Save All -> both substrates (the "all" semantics: rich SaveManager + code channel) ───
            cr::CMD_EDITOR_FILE_SAVE_ALL => {
                if self.active_editor_target(ctx).is_none() {
                    tracing::info!("editor Save All requires an active editor target; no-op");
                    return false;
                }
                self.invoke_editor_save();
                self.active_mounted_code_panel().request_save_for_host();
                ctx.request_repaint();
                true
            }
            // ── Save As -> the REAL export path's format picker (MT-069 REMEDIATION) ──────────────────
            cr::CMD_EDITOR_FILE_SAVE_AS => {
                if self.active_editor_target(ctx) == Some(ActiveEditorTarget::Code) {
                    let pane = self.front_pane();
                    return self.save_code_as(ctx, pane);
                }
                // Save As names a NEW destination: that is the MT-020 export surface (format picker ->
                // `export_document` -> the NativeFileSaveSink rfd save dialog), NOT a silent same-id
                // SaveManager PUT (the pre-remediation lying-enabled path). Opening the picker is the
                // same entry the rich editor's own export affordance uses (one export substrate).
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Save As requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let rich_state = self.active_rich_state();
                if let Ok(mut state) = rich_state.lock() {
                    state.export_picker_open = true;
                }
                ctx.request_repaint();
                true
            }
            // ── Export Document (HTML/MD/TXT/JSON) -> the REAL export path (MT-069 REMEDIATION) ──────
            cr::CMD_EDITOR_FILE_EXPORT_HTML => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export HTML requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::HtmlReferenceLinked,
                );
                ctx.request_repaint();
                exported
            }
            cr::CMD_EDITOR_FILE_EXPORT_MD => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export Markdown requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::Markdown,
                );
                ctx.request_repaint();
                exported
            }
            cr::CMD_EDITOR_FILE_EXPORT_TXT => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export Text requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::PlainText,
                );
                ctx.request_repaint();
                exported
            }
            cr::CMD_EDITOR_FILE_EXPORT_JSON => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export JSON requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::ProseMirrorJson,
                );
                ctx.request_repaint();
                exported
            }
            // ── GO code-navigation -> the MOUNTED code panel's own dispatch entry (MT-069 REMEDIATION) ──
            // Each routes to `CodeEditorPanel::dispatch_action` — the SAME arm the F8/Shift+F8/Alt+Left/
            // Alt+Right/F12/Shift+F12/Ctrl+G/Ctrl+Shift+O keymap chords reach (one nav substrate, no fork).
            cr::CMD_EDITOR_GO_NEXT_DIAGNOSTIC => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel().dispatch_action(
                    crate::code_editor::keymap::CodeEditorAction::GoToNextDiagnostic,
                );
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_PREV_DIAGNOSTIC => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel().dispatch_action(
                    crate::code_editor::keymap::CodeEditorAction::GoToPrevDiagnostic,
                );
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_BACK => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::NavigateBack);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_FORWARD => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::NavigateForward);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_SYMBOL_IN_FILE => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel().dispatch_action(
                    crate::code_editor::keymap::CodeEditorAction::GoToSymbolInFile,
                );
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_DEFINITION => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::GoToDefinition);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_REFERENCES => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::ShowReferences);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_LINE => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::GoToLine);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_SYMBOL => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                // Workspace-wide symbol search: the MT-030 global quick switcher IS the workspace
                // search surface (Ctrl+T semantics) — one global search substrate, no second palette.
                self.open_quick_switcher();
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_FILE_NEW => self.open_new_note(),
            // ── Command Palette / Quick Switcher -> the ONE WP-011 palette / switcher (no second one) ──
            cr::CMD_WORKBENCH_SHOW_COMMANDS => {
                self.open_command_palette();
                true
            }
            cr::CMD_WORKBENCH_QUICK_OPEN => {
                self.open_quick_switcher();
                true
            }
            other => {
                tracing::warn!("editor command {other} unrecognized; no-op");
                false
            }
        }
    }
}
