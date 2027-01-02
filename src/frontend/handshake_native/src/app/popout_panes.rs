//! Panes in windows of their own.

use super::*;

impl HandshakeApp {
    /// Request that `pane_id` be popped out into its own OS window on the next frame (MT-008). The
    /// request is applied at the top of `ui()`; the pane's record stays in the registry. Public so a
    /// future MT-019 pane-header action, a test, or an out-of-process driver can trigger a pop-out
    /// without inventing UI that belongs to a later MT.
    pub fn request_pop_out(&mut self, pane_id: PaneId) {
        self.pop_out_request = Some(pane_id);
    }

    /// Whether a pane currently renders into a detached pop-out window (test / snapshot visibility).
    pub fn is_popped_out(&self, pane_id: &PaneId) -> bool {
        self.popout_manager.is_popped_out(pane_id)
    }

    /// Read-only view of the pop-out manager (tests / MT-009 snapshot wiring).
    pub fn popout_manager(&self) -> &PopOutManager {
        &self.popout_manager
    }

    /// Render a popped-out pane's body (tab bar + factory content) inside its detached viewport's
    /// `CentralPanel`. This is the SAME render path the main split uses for a docked pane (tab bar
    /// strip on top, factory body below, live AccessKit pane node emitted), so a popped-out pane is
    /// rendered from the one registry source of truth and remains addressable out-of-process by its
    /// stable `author_id` — only the host window changed (MT-008 / HBR-SWARM accessibility).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_popout_body(
        ctx: &egui::Context,
        pane_id: &PaneId,
        registry: &Arc<Mutex<PaneRegistry>>,
        factories: &HashMap<PaneType, Box<dyn PaneFactory>>,
        fallback_key: &PaneType,
        tab_bar_states: &mut HashMap<PaneId, TabBarState>,
        tab_colors: TabBarColors,
        active_module: ModuleId,
        header_colors: PaneHeaderColors,
        header_palette: &crate::theme::HsPalette,
        pane_status: &HashMap<PaneId, PaneStatus>,
        popout_lock_requests: &mut Vec<PaneId>,
        popout_tab_close_requests: &mut Vec<TabCloseRequest>,
    ) {
        // MT-035 detached-viewport focus authority: the shell's docked `active_pane` cannot represent a
        // focused OS pop-out. A focused detached viewport therefore publishes its own pane id and owns
        // the three unified-undo shortcuts before its factory renders. Consuming here gives every pane
        // type (including Graph/Canvas/Stage) the same local-first/cross fallback as docked panes and
        // prevents Code/Rich widgets from double-dispatching the same key event.
        if ctx.input(|input| input.viewport().focused.unwrap_or(false)) {
            let cross_only = tab_bar_states
                .get(pane_id)
                .and_then(|bar| bar.active())
                .map(|tab| Self::undo_surface_is_cross_only(&tab.pane_type))
                .or_else(|| {
                    registry.lock().ok().and_then(|guard| {
                        guard
                            .get(pane_id)
                            .map(|record| Self::undo_surface_is_cross_only(&record.pane_type))
                    })
                })
                .unwrap_or(false);
            Self::dispatch_popout_undo_shortcuts(ctx, pane_id, cross_only);
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let guard = registry.lock().expect("pane registry mutex poisoned");
            let Some(record) = guard.get(pane_id) else {
                // The pane was removed from the registry while popped out: show nothing rather than
                // panic. (Closing a popped-out pane is an MT-019+ concern; this is the safe default.)
                return;
            };
            let node_id = guard.accesskit_id(pane_id).map(|n| n.0).unwrap_or(0);
            let pane_egui_id = unsafe { egui::Id::from_high_entropy_bits(node_id) };
            let factory = factories
                .get(&record.pane_type)
                .or_else(|| factories.get(fallback_key))
                .expect("placeholder fallback factory always registered")
                .as_ref();
            // A pane whose last tab was closed is empty, as when docked.
            let closed = tab_bar_states.get(pane_id).is_some_and(|bar| bar.tabs.is_empty())
                || (record.pane_type == PaneType::SwarmLaneDiagnostics
                    && tab_bar_states.get(pane_id).and_then(TabBarState::active).is_none());
            let (role, label) = if closed {
                (egui::accesskit::Role::Pane, "Empty pane".to_owned())
            } else {
                (factory.accesskit_role(), record.pane_type.label())
            };
            let locked = record.lock_state == LockState::Locked;

            // Carve, from the TOP: MT-013 header strip, then MT-007 tab strip, then the body — the SAME
            // stack the docked pane uses, so a popped-out pane keeps its header binding + tab badges.
            let owner=match crate::kumihimo::owner(ui.ctx()) { Ok(owner)=>owner,Err(error)=>{ui.label(error);return;} };
            let mut owner=owner.lock().unwrap_or_else(|error|error.into_inner());
            let projection=match owner.project(egui::ViewportId::from_hash_of(pane_id.as_ref()),&[pane_id.clone()],ui.available_rect_before_wrap(),SplitWeights::default()) {
                Ok(projection)=>projection,Err(error)=>{ui.label(error);return;}
            };
            if let Err(error)=owner.reconcile_tabs(egui::ViewportId::from_hash_of(pane_id.as_ref()),tab_bar_states) {ui.label(error);return;}
            drop(owner);
            let Some((_,full))=projection.panes.first().cloned() else{return;};
            let header_h = PANE_HEADER_HEIGHT.min(full.height());
            let header_rect =
                egui::Rect::from_min_max(full.min, egui::pos2(full.right(), full.top() + header_h));
            let after_header_top = full.top() + header_h;
            let tab_h = TAB_BAR_HEIGHT.min((full.bottom() - after_header_top).max(0.0));
            let tab_rect = egui::Rect::from_min_max(
                egui::pos2(full.left(), after_header_top),
                egui::pos2(full.right(), after_header_top + tab_h),
            );
            let body_rect = egui::Rect::from_min_max(
                egui::pos2(full.left(), after_header_top + tab_h),
                full.max,
            );

            // MT-013 header: active-tab title binding + lock control (parity with the docked pane). The
            // pop-out header disables "Pop Out Pane" because the pane is already detached, and collects
            // lock toggles for the parent frame to apply after the viewport callback returns.
            {
                let active_tab_label: String = tab_bar_states
                    .get(pane_id)
                    .and_then(|bar| bar.active().map(|t| t.label()))
                    .unwrap_or_default();
                let mut header_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("popout-pane-header", node_id))
                        .max_rect(header_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                header_ui.set_clip_rect(header_rect);
                // A popped-out pane is by definition not the only pane (it detached FROM the grid), so
                // `is_last_pane=false`; its header context menu's Close Pane stays future-target/disabled
                // either way.
                let resp = PaneHeader::show(
                    &mut header_ui,
                    pane_id.as_ref(),
                    &active_tab_label,
                    locked,
                    false,
                    header_colors,
                    pane_status.get(pane_id).copied().unwrap_or_default(),
                    header_palette,
                    false,
                );
                if resp.lock_toggled {
                    popout_lock_requests.push(pane_id.clone());
                }
            }

            if let Some(tab_state) = tab_bar_states.get(pane_id) {
                let mut tab_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("popout-tab-bar", node_id))
                        .max_rect(tab_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                tab_ui.set_clip_rect(tab_rect);
                let resp = TabBar::show(&mut tab_ui, tab_state, tab_colors, active_module);
                if let Some(index) = resp.closed_index {
                    popout_tab_close_requests.push(TabCloseRequest {
                        pane_id: pane_id.clone(),
                        tab_index: index,
                    });
                }
                if let Some(keep) = resp.close_others_index {
                    for index in (0..tab_state.tabs.len()).rev() {
                        if index != keep {
                            popout_tab_close_requests.push(TabCloseRequest {
                                pane_id: pane_id.clone(),
                                tab_index: index,
                            });
                        }
                    }
                }
                if resp.close_all {
                    for index in (0..tab_state.tabs.len()).rev() {
                        popout_tab_close_requests.push(TabCloseRequest {
                            pane_id: pane_id.clone(),
                            tab_index: index,
                        });
                    }
                }
            }

            let render_ctx = PaneRenderContext {
                record,
                egui_id: pane_egui_id,
            };
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(("popout-body", node_id))
                    .max_rect(body_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            child.set_clip_rect(body_rect);
            // Background pane hit target must be registered before the factory's controls/context
            // menus so it cannot shadow their pointer responses in the detached viewport.
            child.interact(body_rect, pane_egui_id, egui::Sense::hover());
            if !closed {
                factory.render(&mut child, &render_ctx);
            }
            // Live AccessKit pane node in the pop-out's own tree, addressed by the SAME author_id as
            // when docked, so out-of-process steering finds the pane regardless of host window.
            accessibility::emit_pane_node(ui.ctx(), pane_egui_id, pane_id.as_ref(), role, &label);
        });
    }

    pub(super) fn dispatch_popout_undo_shortcuts(
        ctx: &egui::Context,
        pane_id: &PaneId,
        cross_only: bool,
    ) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        if crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.set_undo_focus_owner(pane_id.clone(), cross_only);
            bus.register_undo_commands();
        })
        .is_none()
        {
            return false;
        }
        let mut dispatched = false;
        for command in [
            crate::interop::CMD_UNDO_CROSS_PANE,
            crate::interop::CMD_UNDO,
            crate::interop::CMD_REDO,
        ] {
            if crate::interop::InteractionBus::dispatch_registered_shortcut_from_input(
                ctx, &bus, command,
            ) == Some(true)
            {
                dispatched = true;
                ctx.request_repaint();
            }
        }
        dispatched
    }
}
