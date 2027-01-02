//! Opening what a search in the workspace found.

use super::*;

impl HandshakeApp {
    pub(super) fn dispatch_find_in_files_target_on_pane(
        &mut self,
        pane_id: &PaneId,
        target: &handshake_app_state_search_hits::Target,
    ) -> bool {
        use handshake_app_state_search_hits::Target;

        let pane = pane_id.as_ref();
        match target {
            Target::Document { document_id } => {
                self.ensure_rich_document_workspace();
                let opened = self
                    .open_navigator_tab_in_pane(
                        pane,
                        PaneType::LoomWikiPage,
                        document_id.clone(),
                        document_id,
                    )
                    .is_some();
                if opened {
                    self.editor_mounts
                        .rich_documents
                        .set_active_view(Some(document_id), Some(pane_id));
                    if let Ok(mut rich) = self.rich_state_for_document(Some(document_id)).lock() {
                        rich.request_editor_focus();
                    }
                }
                opened
            }
            Target::LoomBlock { block_id }
                if page_of(PaneType::LoomBlock, Some(block_id)) == PaneType::LoomWikiPage =>
            {
                let note = Target::Document { document_id: block_id.clone() };
                self.dispatch_find_in_files_target_on_pane(pane_id, &note)
            }
            Target::LoomBlock { block_id } => {
                let opened = self
                    .open_navigator_tab_in_pane(
                        pane,
                        PaneType::LoomBlock,
                        block_id.clone(),
                        block_id,
                    )
                    .is_some();
                if opened {
                    self.editor_mounts.secondary.sidebar.show_block(block_id);
                }
                opened
            }
            Target::BlockCollectionView { view_block_id } => {
                let opened = self
                    .open_navigator_tab_in_pane(
                        pane,
                        Self::block_collections_pane_type(),
                        view_block_id.clone(),
                        view_block_id,
                    )
                    .is_some();
                if opened {
                    self.editor_mounts.secondary.collection.show(view_block_id);
                }
                opened
            }
            Target::CodeSymbol { symbol_entity_id } => {
                crate::quick_switcher::ShellNavigator::open_code_symbol_in_pane(
                    self,
                    pane,
                    symbol_entity_id,
                )
                .opened()
            }
            Target::WorkPacket { wp_id } => self
                .open_navigator_tab_in_pane(pane, PaneType::KernelDcc, format!("WP:{wp_id}"), wp_id)
                .is_some(),
            Target::MicroTask { mt_id, wp_id } => self
                .open_navigator_tab_in_pane(
                    pane,
                    PaneType::KernelDcc,
                    format!("MT:{}:{mt_id}", wp_id.as_deref().unwrap_or_default()),
                    mt_id,
                )
                .is_some(),
            Target::UserManual { slug } => self
                .open_navigator_tab_in_pane(pane, PaneType::UserManual, slug.clone(), slug)
                .is_some(),
            Target::WikiPage { projection_id } => self
                .open_navigator_tab_in_pane(
                    pane,
                    crate::editor_pane_factories::placeholder_pane_type(
                        crate::editor_pane_factories::WIKI_PAGE_PANE_LABEL,
                    ),
                    projection_id.clone(),
                    projection_id,
                )
                .is_some(),
            Target::Unsupported => false,
        }
    }

    /// The exact `(pane, pane_type, content_id)` a Find-in-Files navigation target must mount. The
    /// code-symbol route deliberately leaves no symbol-id tab (MT-034), so its content id is `None`
    /// and only the routed pane type is required.
    pub(super) fn mt029_routed_identity(
        pane_id: &PaneId,
        target: &handshake_app_state_search_hits::Target,
    ) -> Option<find_result_open::Routed> {
        use handshake_app_state_search_hits::Target;

        let (pane_type_label, content_id) = match target {
            Target::Document { document_id } => (
                PaneType::LoomWikiPage.label().to_owned(),
                Some(document_id.clone()),
            ),
            Target::LoomBlock { block_id } => (
                page_of(PaneType::LoomBlock, Some(block_id)).label().to_owned(),
                Some(block_id.clone()),
            ),
            Target::BlockCollectionView { view_block_id } => (
                Self::block_collections_pane_type().label().to_owned(),
                Some(view_block_id.clone()),
            ),
            Target::WikiPage { projection_id } => (
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::WIKI_PAGE_PANE_LABEL,
                )
                .label()
                .to_owned(),
                Some(projection_id.clone()),
            ),
            Target::UserManual { slug } => {
                (PaneType::UserManual.label().to_owned(), Some(slug.clone()))
            }
            Target::WorkPacket { wp_id } => (
                PaneType::KernelDcc.label().to_owned(),
                Some(format!("WP:{wp_id}")),
            ),
            Target::MicroTask { mt_id, wp_id } => (
                PaneType::KernelDcc.label().to_owned(),
                Some(format!("MT:{}:{mt_id}", wp_id.clone().unwrap_or_default())),
            ),
            Target::CodeSymbol { .. } => {
                (PaneType::CodeSymbol.label().to_owned(), None)
            }
            Target::Unsupported => return None,
        };
        Some(find_result_open::Routed {
            pane_id: pane_id.as_ref().to_owned(),
            pane_type_label,
            content_id,
        })
    }

    /// Drain the exact shared queue populated by the mounted Find-in-Files pane. Each request is
    /// fail-closed against its captured workspace and origin pane before exact-pane dispatch.
    pub(super) fn drain_find_in_files_open_requests(&mut self) -> usize {
        let (open_hit_requests, current_workspace): (
            Vec<crate::find_in_files::FindInFilesOpenRequest>,
            Option<String>,
        ) = self
            .find_in_files_shared
            .lock()
            .map(|mut shared| {
                (
                    std::mem::take(&mut shared.open_requests),
                    shared.workspace_id.clone(),
                )
            })
            .unwrap_or_default();
        let mut dispatched = 0usize;
        for request in open_hit_requests {
            if current_workspace.as_deref() != Some(request.workspace_id.as_str())
                || !self.tab_bar_states.contains_key(&request.origin_pane_id)
            {
                continue;
            }
            if let Some(target) = Some(request.hit.target()).filter(|target| target.enabled()) {
                // MT-029 V5: capture the EXACT routed identity this dispatch must produce, so the
                // shell-owned navigation observer terminalises on the mounted tab and never on the
                // click merely being consumed.
                let routed = Self::mt029_routed_identity(&request.origin_pane_id, &target);
                let opened =
                    self.dispatch_find_in_files_target_on_pane(&request.origin_pane_id, &target);
                if opened {
                    if let Some(routed) = routed {
                        self.observed.routed_find_result = Some(routed);
                    }
                }
                dispatched += usize::from(opened);
            }
        }
        dispatched
    }

    /// Mount the persistent Handpick header and retain the legacy search intent.
    pub(super) fn drive_search_rail(&mut self, ctx: &egui::Context) {
        let has_workspace = !self.active_project_id.is_empty();
        let palette = self.current_theme.palette();
        let colors = crate::search_rail::RailVisuals {
            active_pill_bg: palette.accent_soft,
            inactive_pill_bg: palette.raised_bg(),
            text: palette.text,
            accent: palette.accent,
        };
        let current_note = self
            .active_rich_document_id()
            .map(|_| self.active_rich_state());
        let command_context = self.editor_menu_enable_context(ctx);
        self.handpick_header.set_command_context(command_context);
        let (frame, picked) = crate::search_rail::show_header(
            ctx,
            crate::search_rail::RailView {
                has_workspace,
                colors,
            },
            &mut self.handpick_header,
            &self.active_project_id,
            self.local_account.context().cloned(),
            self.runtime_handle.as_ref(),
            &self.rich_doc_base_url,
            !self.capturing_snapshot,
            current_note,
            &self.editor_mounts.rich_documents,
            &self.editor_mounts.rich_embedded_mount,
        );
        if let Some(command_id) = self.handpick_header.take_command_action() {
            let allowed = self.local_account.context().is_some_and(|account| account.is_active())
                && crate::command_registry::all_commands().iter().find(|command| command.id == command_id)
                    .is_some_and(|command| !crate::command_registry::effective_disabled(command,
                        self.editor_menu_enable_context(ctx)));
            if allowed {
                self.dispatch_palette_action(ctx, command_id);
            }
        }
        for (view_id, document_id) in self.handpick_header.take_released_note_bindings() {
            let store = &self.editor_mounts.rich_documents;
            if store.view_keys_for_content_id(&document_id).iter().any(|(view, _)| view == &view_id) {
                let remaining = self.retained_rich_document_views(&document_id);
                if let Some(closed) = store.retire_closed_view(&document_id, &view_id, &remaining) {
                    self.forget_undo_document(&closed);
                }
            }
            let _ = self.note_loads.update(self.frame_counter, NoteEvent::Retire(&(view_id, document_id)));
        }
        if self.handpick_header.binding_changed || frame.input_changed {
            if let Ok(mut slot) = self.search_rail_query.lock() {
                *slot = None;
            }
        }
        if let Some(hit) = picked.filter(|_| {
            let active = self.local_account.context()
                .is_some_and(|account| account.is_active());
            if !active && !self.capturing_snapshot {
                crate::diagnostics::gui_events::record_gui_observation(
                    crate::diagnostics::gui_events::GuiDiagnosticOperation::HandpickNavigation,
                    crate::diagnostics::gui_events::GuiDiagnosticPhase::Rejected,
                );
            }
            active
        }) {
            self.open_hit(&hit);
            // Mechanical publication of a typed navigation intent, never an open/save receipt.
            if !self.capturing_snapshot {
                crate::diagnostics::gui_events::record_gui_observation(
                    crate::diagnostics::gui_events::GuiDiagnosticOperation::HandpickNavigation,
                    crate::diagnostics::gui_events::GuiDiagnosticPhase::Accepted,
                );
            }
            ctx.request_repaint();
        }

        // Preserve the public intent slot alongside the mounted result host.
        //   - Fire (Enter / Loom — AC-022-3: ONLY these fire) writes the parsed RailQuery intent.
        //   - Clear writes None back (AC-022-6).
        // Existing consumers retain the same typed intent.
        match frame.outcome {
            crate::search_rail::RailOutcome::Clear => {
                if let Ok(mut slot) = self.search_rail_query.lock() {
                    *slot = None;
                }
                ctx.request_repaint();
            }
            crate::search_rail::RailOutcome::Fire(query) => {
                if has_workspace {
                    if let Ok(mut slot) = self.search_rail_query.lock() {
                        *slot = Some(*query);
                    }
                    ctx.request_repaint();
                }
            }
            crate::search_rail::RailOutcome::None => {}
        }
    }
}
