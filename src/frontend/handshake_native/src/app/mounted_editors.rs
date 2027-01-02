//! What the mounted editors and side panes ask for, each frame.

use super::*;

impl HandshakeApp {
    pub(super) fn drain_code_editor_commands(
        &mut self,
        ctx: &egui::Context,
        allowed_panes: Option<&std::collections::HashSet<PaneId>>,
    ) {
        let mut commands: Vec<_> = self.deferred_code_commands.drain(..).collect();
        while let Ok(command) = self.editor_mounts.command_rx.try_recv() {
            commands.push(command);
        }
        let mut ready = Vec::new();
        for command in commands {
            let allowed = allowed_panes.is_none_or(|panes| {
                command
                    .pane_id
                    .as_ref()
                    .is_some_and(|pane_id| panes.contains(pane_id))
            });
            if allowed {
                ready.push(command);
            } else {
                self.deferred_code_commands.push_back(command);
            }
        }
        if ready.is_empty() {
            return;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        if let Some(rt) = self.runtime_handle.clone() {
            crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                b.set_undo_runtime(rt);
                b.register_undo_commands();
            });
        }
        for command in ready {
            if !self.code_command_source_is_open(&command) {
                tracing::debug!(document_id = %command.document_id, pane_id = ?command.pane_id, "ignored command from a closed code tab");
                continue;
            }
            let action = command.action;
            let document_id = command.document_id;
            match action {
                CodeEditorAction::OpenCommandPalette => self.open_command_palette(),
                CodeEditorAction::Save => {
                    self.last_editor_command = Some(CodeEditorAction::Save);
                    let panel = if document_id.is_empty() {
                        Some(self.editor_mounts.code_documents.base_panel())
                    } else {
                        self.mounted_code_panel_for_content_id(&document_id)
                    };
                    if let Some(panel) = panel {
                        if self.code_saves.note_blocks.bound.contains_key(&document_id) {
                            self.save_note_block(&document_id, panel, ctx);
                        } else {
                            self.save_code_document(&document_id, panel, ctx);
                        }
                    } else {
                        tracing::debug!(%document_id, "ignored code save from a closed document");
                    }
                }
                CodeEditorAction::Undo => {
                    crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                        if let Some(pane_id) = self
                            .pane_for_active_code_content_id(&document_id)
                            .or_else(|| b.focus_owner().cloned())
                        {
                            let _ = b.undo(&pane_id);
                        } else {
                            let _ = b.undo_cross_pane();
                        }
                    });
                    ctx.request_repaint();
                }
                CodeEditorAction::Redo => {
                    crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                        if let Some(pane_id) = self
                            .pane_for_active_code_content_id(&document_id)
                            .or_else(|| b.focus_owner().cloned())
                        {
                            let _ = b.redo(&pane_id);
                        } else {
                            let _ = b.redo_cross_pane();
                        }
                    });
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
    }

    pub(super) fn drive_popout_code_editor_mounts(
        &mut self,
        ctx: &egui::Context,
        popout_documents: &std::collections::HashSet<String>,
        popout_panes: &std::collections::HashSet<PaneId>,
    ) {
        if self.capturing_snapshot || popout_documents.is_empty() {
            return;
        }
        self.note_code_in_front();
        self.follow_code_jumps(ctx, Some(popout_documents));
        self.take_opened_code(ctx);
        self.drain_code_editor_commands(ctx, Some(popout_panes));
        self.take_code_saves(ctx);
        self.show_unsaved_code_tabs();
    }

    pub(super) fn drive_editor_mounts(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        self.retry_pending_backlink_open_events(ctx);
        self.take_code_saves(ctx);
        self.show_unsaved_code_tabs();
        self.note_code_in_front();

        self.follow_code_jumps(ctx, None);
        self.take_opened_code(ctx);

        // ── WP-KERNEL-012 wave-6 (S6 item 2 / MT-009 wire-up): the rich-editor save-conflict dialog's
        // "Open merge" button raises a request in egui memory (it cannot reach `diff_slot` from the rich
        // pane host). Drain it here and build the REAL server-vs-local diff into `diff_slot`, opening the
        // Diff/Merge pane — the same route the palette `View: Diff / Merge` command uses. Once per click.
        if crate::rich_editor::save::conflict_ui::take_open_merge_request(ctx) {
            self.open_diff_from_save_conflict();
            ctx.request_repaint();
        }

        self.drain_code_editor_commands(ctx, None);
        self.take_code_saves(ctx);
        self.show_unsaved_code_tabs();

        // ── 2. Rich pane event queue (Wikilink / Backlink / Tag activated) ──────────────────────────
        let mut events = self.editor_mounts.rich_events.take();
        events.extend(self.take_journal_editor_events());
        for routed_event in events {
            let origin_rich_view = (routed_event.pane_id, routed_event.document_id);
            use crate::rich_editor::wikilinks::inline_view::EditorEvent;
            match routed_event.event {
                EditorEvent::CodeBlockOpenRequested {
                    document_id,
                    document_snapshot,
                    block_path,
                    language,
                    code,
                } => {
                    let content_id = code_path::note_block_key(&document_id, &block_path);
                    let existing = self
                        .mounted_code_panel_for_content_id(&content_id)
                        .zip(self.code_saves.note_blocks.bound.get(&content_id).cloned());
                    if let Some((panel, binding)) = existing {
                        let clean = panel.saved_buffer_version() == panel.buffer_version();
                        let canonical_changed = binding.expected_note
                            != document_snapshot
                            || binding.expected_text != code;
                        if clean
                            && canonical_changed
                            && !self.code_saves.note_blocks.saving.contains_key(&content_id)
                        {
                            if let Some(replaced) = self
                                .editor_mounts
                                .code_documents
                                .remove_document(&content_id)
                            {
                                self.forget_undo_document(&replaced.undo_key());
                            }
                            self.code_saves.note_blocks.bound.remove(&content_id);
                        } else if canonical_changed {
                            self.quick_switcher_nav_status = Some(
                                "Code block changed in the note while its Code Editor buffer has local edits; save is blocked until reconciled"
                                    .to_owned(),
                            );
                        }
                    }
                    self.code_saves.note_blocks.bound
                        .entry(content_id.clone())
                        .or_insert_with(|| code_saving::NoteBlock {
                            document_id: document_id.clone(),
                            path: block_path.clone(),
                            expected_note: document_snapshot,
                            expected_text: code.clone(),
                        });
                    self.editor_mounts.code_documents.insert_rich_code_block(
                        content_id.clone(),
                        &language,
                        &code,
                    );
                    let block_label = block_path
                        .iter()
                        .map(|index| index.saturating_add(1).to_string())
                        .collect::<Vec<_>>()
                        .join(".");
                    let label = format!("Code block {block_label}");
                    if self
                        .open_navigator_tab(PaneType::CodeSymbol, content_id, &label)
                        .is_some()
                    {
                        self.quick_switcher_nav_status = None;
                    } else {
                        self.quick_switcher_nav_status =
                            Some("Code Editor pane is not mounted".to_owned());
                    }
                    ctx.request_repaint();
                }
                EditorEvent::NoteEmbedActivated { embed, context } => {
                    let result = self.open_note_embed(origin_rich_view, embed, context);
                    use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation, GuiDiagnosticPhase};
                    let _ = record_gui_observation(GuiDiagnosticOperation::NoteEmbedAction,
                        if result.is_ok() { GuiDiagnosticPhase::Pending } else { GuiDiagnosticPhase::Rejected });
                    self.quick_switcher_nav_status = result.err();
                    ctx.request_repaint();
                }
                EditorEvent::NoteReferenceActivated { reference } => {
                    self.quick_switcher_nav_status = self.open_note_reference(origin_rich_view, reference).err();
                    ctx.request_repaint();
                }
                EditorEvent::WikilinkActivated {
                    ref_kind,
                    ref_value,
                    resolved,
                } => {
                    // Route through the MT-030 ShellNavigator: a note/document target opens the rich
                    // editor; a CODE ref routes through the MT-034 open-code-symbol bridge to the code
                    // editor (previously mis-routed to open_loom_block — the audited live dead-end); a
                    // LOCUS ref routes through the MT-068 open-locus-ref bridge to the WP/MT seams; any
                    // other ref kind opens as a Loom block reference (the same routing the search panes
                    // use). The editor enqueues even an unresolved link so the shell can surface a
                    // status rather than silently no-op (the `pending_events` contract).
                    // MT-033: the chip of an Atelier item opens that item, as its canvas card does.
                    if let Some(item) = crate::interop::AtelierRef::from_link(&ref_kind, &ref_value) {
                        self.quick_switcher_nav_status = None;
                        self.open_atelier_item(&item);
                        ctx.request_repaint();
                        continue;
                    }
                    self.nav_pending_label = Some(ref_value.clone());
                    let outcome = match ref_kind.as_str() {
                        "note" | "file" | "doc" | "document" => {
                            crate::quick_switcher::ShellNavigator::open_document(self, &ref_value)
                        }
                        kind if kind == crate::interop::cross_ref::CODE_REF_KIND => {
                            // MT-034: stage + dispatch through the ONE named cross-pane command (the
                            // same bridge the interconnect tests prove), then drain the staged symbol
                            // THIS frame and route it to the mounted code pane.
                            let event = EditorEvent::WikilinkActivated {
                                ref_kind: ref_kind.clone(),
                                ref_value: ref_value.clone(),
                                resolved,
                            };
                            let bus = crate::interop::InteractionBus::get_or_init(ctx);
                            let staged = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                                b.register_open_code_symbol_command();
                                crate::interop::cross_ref::dispatch_code_ref_open(ctx, b, &event);
                                b.take_pending_code_symbol()
                            })
                            .flatten();
                            match staged {
                                Some(symbol_entity_id) => self.open_code_symbol_from_note(
                                    &symbol_entity_id,
                                    origin_rich_view.clone(),
                                ),
                                // Bus contended this frame: the dispatch did not stage; fall back to
                                // routing the raw ref directly so the click is never dropped.
                                None => self.open_code_symbol_from_note(
                                    &ref_value,
                                    origin_rich_view.clone(),
                                ),
                            }
                        }
                        kind if kind == crate::interop::locus_interop::LOCUS_REF_KIND => {
                            // MT-068: stage + dispatch the original-case canonical Locus URI, then drain
                            // + route it THIS frame through the WP/MT navigator seams.
                            let event = EditorEvent::WikilinkActivated {
                                ref_kind: ref_kind.clone(),
                                ref_value: ref_value.clone(),
                                resolved,
                            };
                            let bus = crate::interop::InteractionBus::get_or_init(ctx);
                            let staged = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                                b.register_open_locus_ref_command();
                                crate::interop::cross_ref::dispatch_locus_ref_open(ctx, b, &event);
                                b.take_pending_locus_ref()
                            })
                            .flatten();
                            let target = staged.unwrap_or_else(|| ref_value.clone());
                            // The command bridge stages the original-case canonical URI because the
                            // stored Locus IDs are case-sensitive strings. Prefer the raw chip value so this direct
                            // drain retains authored identity too; use the staged value as a defensive parse
                            // fallback. The parsed record still carries its normalized lookup/correlation key.
                            let parsed = crate::interop::locus_interop::parse_locus_ref(&ref_value)
                                .or_else(|| {
                                    crate::interop::locus_interop::parse_locus_ref(&target)
                                });
                            match parsed {
                                Some(locus) => self.open_locus(ctx, &locus),
                                // Unparseable locus ref: open as a Loom block reference so the click
                                // surfaces a typed status rather than silently dropping.
                                None => crate::quick_switcher::ShellNavigator::open_loom_block(
                                    self, &target,
                                ),
                            }
                        }
                        _ => {
                            crate::quick_switcher::ShellNavigator::open_loom_block(self, &ref_value)
                        }
                    };
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                EditorEvent::BacklinkActivated { source_document_id } => {
                    // MT-032: backlink rows use the same named command path as NoteRefs and tests:
                    // EditorEvent::BacklinkActivated -> dispatch_backlink_open -> CMD_OPEN_DOCUMENT
                    // -> InteractionBus.pending_navigation -> drive_ckc_interop -> ShellNavigator.
                    // Do not direct-open here, or the shared command bus becomes test-only again.
                    if !self.dispatch_backlink_open_through_bus(ctx, &source_document_id) {
                        self.pending_backlink_open_retry
                            .push_back(source_document_id);
                    }
                    ctx.request_repaint();
                }
                EditorEvent::TransclusionOpenRequested { ref_value } => {
                    self.nav_pending_label = Some(ref_value.clone());
                    let outcome =
                        crate::quick_switcher::ShellNavigator::open_loom_block(self, &ref_value);
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                EditorEvent::TagActivated { reference } => {
                    self.follow_tag(&reference);
                    ctx.request_repaint();
                }
                EditorEvent::CreateNote { .. } => {
                    // Create-from-unresolved-link is owned by the editor's own async intent handler
                    // (MT-057 dispatch_create_note); the shell does not double-handle it here.
                }
            }
        }

        // ── 3. Code pane 'Create note from link' (WP-KERNEL-012 W3 / MT-070+MT-057): the HOST drain ──
        // Synchronize every mounted code document with the rich editor's workspace resolver. Until a
        // seed succeeds, panels receive None and keep the action disabled; this closes the load/error
        // race where a syntactic link could create a duplicate of an existing note.
        let rich_state = self.active_rich_state();
        let resolver_index = rich_state.lock().ok().and_then(|state| {
            state
                .wikilinks
                .is_resolver_index_ready()
                .then(|| state.wikilinks.resolver_index.clone())
        });
        for panel in self.editor_mounts.code_documents.panels() {
            panel.set_wikilink_resolver_index(resolver_index.clone());
        }

        // The code editor's context-menu confirm staged the `[[title]]` under the caret
        // (`CodeEditorPanel::stage_create_note_from_link`); previously `take_pending_create_note_link`
        // had ZERO product callers, so the confirmed entry silently dropped the intent (the R2 audit
        // finding). Drain it here and route the title into the SAME MT-057 create path the rich
        // editor's chip-click uses: the mounted rich state's `WikilinkRuntime::dispatch_create_note`
        // (the off-thread `POST /knowledge/documents` via the MT-037 binding, duplicate-in-flight
        // guarded — MC-001; the outcome lands in the create cell the mounted rich render drains, which
        // also inserts the new title into the shared resolver index). No second create path is forked.
        for panel in self.editor_mounts.code_documents.panels() {
            let Some(title) = panel.take_pending_create_note_link() else {
                continue;
            };
            let outcome = rich_state.lock().map(|mut state| {
                if !state.wikilinks.is_resolver_index_ready() {
                    return Err("workspace resolver is not ready".to_owned());
                }
                match crate::rich_editor::wikilinks::resolver::resolve_wikilink(
                    &state.wikilinks.resolver_index,
                    &title,
                ) {
                    crate::rich_editor::wikilinks::resolver::WikilinkResolution::Resolved {
                        ..
                    } => return Err("link already resolves to an existing note".to_owned()),
                    crate::rich_editor::wikilinks::resolver::WikilinkResolution::Ambiguous {
                        document_ids,
                        ..
                    } => {
                        return Err(format!(
                            "link title is ambiguous across {} existing notes",
                            document_ids.len()
                        ));
                    }
                    crate::rich_editor::wikilinks::resolver::WikilinkResolution::Unresolved {
                        ..
                    } => {}
                }
                state
                    .wikilinks
                    .dispatch_create_note(&title)
                    .then_some(())
                    .ok_or_else(|| "already in flight, or no workspace/runtime bound".to_owned())
            });
            match outcome {
                Ok(Ok(())) => {
                    self.quick_switcher_nav_status =
                        Some(format!("Creating note '{title}' from unresolved link"));
                }
                Ok(Err(reason)) => {
                    self.quick_switcher_nav_status =
                        Some(format!("Create note '{title}': not dispatched ({reason})"));
                }
                Err(_) => {
                    self.quick_switcher_nav_status = Some(format!(
                        "Create note '{title}': not dispatched (rich editor state unavailable)"
                    ));
                }
            }
            ctx.request_repaint();
        }

        // Shell-owned create delivery: drain regardless of whether the rich tab is visible, then consume
        // the one-shot success/failure projection. Rendering is never async completion authority.
        let mut created_document = None;
        let mut create_failure = None;
        for rich_state in self.editor_mounts.rich_documents.states().into_iter().chain(self.journal_editor()) {
            if let Ok(mut state) = rich_state.lock() {
                state.drain_create_note_outcome_for_host();
                if created_document.is_none() {
                    if let Some((document_id, title, created)) =
                        state.take_created_document_navigation()
                    {
                        // A successful in-session create is immediately inserted into this runtime's
                        // resolver. Carry that complete index across the automatic navigation so the
                        // new per-document view does not forget notes created moments earlier while a
                        // background enumeration catches up.
                        created_document = Some((
                            document_id,
                            title,
                            created,
                            state.wikilinks.resolver_index.clone(),
                        ));
                    }
                }
                create_failure = create_failure.or_else(|| state.take_create_note_failure());
            }
        }
        if let Some((document_id, title, created, resolver_index)) = created_document {
            if self.open_content_on_active_pane(PaneType::LoomWikiPage, Some(document_id.clone())) {
                // The create outcome originates on the previously mounted rich state (often the
                // untitled editor), but successful navigation immediately swaps the pane to the new
                // file-backed state. Preserve the typed creation receipt on that destination state so
                // operators/agents can still observe the completed action after navigation rather
                // than losing its AccessKit marker with the source view.
                if let Some(pane_id) = self.panes.active.clone() {
                    let destination = self
                        .editor_mounts
                        .rich_documents
                        .state_for_view(Some(&document_id), pane_id.as_ref());
                    let mut destination = destination.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(runtime) = self.runtime_handle.clone() {
                        destination.set_wikilink_context_with_base_url(
                            self.active_project_id.clone(),
                            document_id.clone(),
                            runtime,
                            self.rich_doc_base_url.clone(),
                        );
                    }
                    destination.wikilinks.resolver_index = resolver_index;
                    destination.last_slash_created_document =
                        Some((document_id.clone(), title.clone(), created));
                }
                self.quick_switcher_nav_status = Some(if created {
                    format!("Created and opened rich note '{title}' ({document_id})")
                } else {
                    format!("Opened existing rich note '{title}' ({document_id})")
                });
            } else {
                self.quick_switcher_nav_status = Some(if created {
                    format!(
                        "Created rich note '{title}' ({document_id}), but no pane accepted navigation"
                    )
                } else {
                    format!(
                        "Reused existing rich note '{title}' ({document_id}), but no pane accepted navigation"
                    )
                });
            }
            ctx.request_repaint();
        } else if let Some(reason) = create_failure {
            self.quick_switcher_nav_status = Some(reason);
            ctx.request_repaint();
        }

        self.drive_language_host(ctx);

        // ── WP-KERNEL-012 MT-080: drain the SECONDARY mounted panes' outbound event queues ────────────
        self.drive_secondary_mounts(ctx);

        // ── WP-KERNEL-012 MT-021/026/060/062 REMEDIATION: the graph/canvas/outgoing-links data feeds ──
        self.drive_graph_and_canvas_feeds(ctx);
    }

    /// WP-KERNEL-012 MT-080 (E11 host-mount, part 2): drain the SECONDARY mounted panes' outbound event
    /// queues each frame and route each through the EXISTING shell paths. Mirrors `drive_editor_mounts`'s
    /// drain discipline (drained AFTER the pane host so a gesture handled THIS frame is routed THIS frame;
    /// skipped during a snapshot-capture pass so the throwaway capture context stays side-effect-free).
    ///
    pub(super) fn drive_secondary_mounts(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        // Saving goes on in hidden tabs too.
        let mut saves = stage::NoteSaves::default();
        for rich_state in self.editor_mounts.rich_documents.states() {
            if let Ok(mut state) = rich_state.lock() {
                crate::rich_editor::renderer::rich_editor_widget::RichEditorWidget::drive_save_and_draft(ctx, &mut state);
                saves.done.extend(state.take_stage_embed_save_completion());
                saves.waiting |= state.pending_stage_embed_save.is_some();
            }
        }
        self.take_note_block_saves(ctx);
        self.drive_stage(ctx, saves);

        self.drive_relevant_memory(ctx);

        // Drain every queue up-front into owned locals so the per-event routing can take `&mut self`
        // (the queues live behind `Arc<Mutex<_>>`, so the drain holds no borrow of `self`).
        let canvas_events: Vec<crate::graph::canvas_board::CanvasEvent> = self
            .editor_mounts
            .secondary
            .canvas.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let graph_events: Vec<crate::graph::graph_view::GraphEvent> = self
            .editor_mounts
            .secondary
            .graph.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let out_nav: Vec<crate::rich_editor::wikilinks::outgoing_links_panel::NavTarget> = self
            .editor_mounts
            .secondary
            .outgoing_nav
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let journal_events: Vec<crate::graph::daily_journal_panel::DailyJournalEvent> = self
            .editor_mounts
            .secondary
            .calendar.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        // 1. Canvas events -> real PATCH/POST via the MT-026 CanvasBoardClient (live round-trip gated).
        if !canvas_events.is_empty() {
            self.route_canvas_events(canvas_events, ctx);
        }

        // 2. Graph events -> depth re-query + node open.
        if !graph_events.is_empty() {
            self.route_graph_events(graph_events, ctx);
        }

        // 3. Outgoing-links nav targets -> MT-030 nav bus.
        for target in out_nav {
            use crate::rich_editor::wikilinks::outgoing_links_panel::NavTarget;
            let outcome = match target {
                NavTarget::Block { id } => {
                    crate::quick_switcher::ShellNavigator::open_loom_block(self, &id)
                }
                NavTarget::Unresolved { value } => {
                    // The link is never dropped: an unresolved target opens as a Loom block reference so
                    // the shell surfaces a status (the create/resolve path is the editor's own).
                    crate::quick_switcher::ShellNavigator::open_loom_block(self, &value)
                }
            };
            self.surface_nav_outcome(&outcome);
            ctx.request_repaint();
        }

        // 5. Daily-journal date selection -> open-or-create the daily note.
        for event in journal_events {
            use crate::graph::daily_journal_panel::DailyJournalEvent;
            match event {
                DailyJournalEvent::DateNavigated(date) => {
                    self.show_journal_day(date);
                    // The journal tabs take the new day first, so that no other one is opened for it.
                    self.name_journal_tabs();
                    if !self.is_shown(&PaneType::LoomDailyJournal) {
                        self.open_content_on_active_pane(
                            PaneType::LoomDailyJournal,
                            Some(calendar::journal_content_id(date)),
                        );
                        self.name_journal_tabs();
                    }
                    ctx.request_repaint();
                }
                DailyJournalEvent::FocusCalendarEvent(event_id) => {
                    let bus = crate::interop::InteractionBus::get_or_init(ctx);
                    let route = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                        bus.register_focus_calendar_event_command();
                        if bus.focus_calendar_event(ctx, event_id.clone()) {
                            bus.take_pending_calendar_event_focus()
                        } else {
                            None
                        }
                    });
                    match route.flatten() {
                        Some(event_id) => {
                            self.open_content_on_active_pane(
                                PaneType::CalendarEvent,
                                Some(event_id),
                            );
                            ctx.request_repaint();
                        }
                        None => {
                            // A contended shared bus must not drop the clicked event. Requeue the exact
                            // payload for the next frame; command registration makes dispatch failure
                            // transient too, and the one-shot bus slot prevents stale reuse.
                            if let Ok(mut queue) =
                                self.editor_mounts.secondary.calendar.events.lock()
                            {
                                queue.push(DailyJournalEvent::FocusCalendarEvent(event_id));
                            }
                            ctx.request_repaint();
                        }
                    }
                }
                DailyJournalEvent::OpenDocument(doc_id) => {
                    let outcome =
                        crate::quick_switcher::ShellNavigator::open_document(self, doc_id.as_str());
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                DailyJournalEvent::None => {}
            }
        }

        // ── WP-KERNEL-012 E11 remediation wave: drive the newly mounted side panes ───────────────────
        self.drive_remediation_mounts(ctx);
    }

    /// True when any pane's tab strip currently hosts a tab of `pane_type` (the cheap visibility signal
    /// the remediation-wave initial fetches key on, so a pane the operator never opened costs no HTTP).
    pub(super) fn any_tab_of_type(&self, pane_type: &PaneType) -> bool {
        self.panes.bars
            .values()
            .any(|bar| bar.tabs.iter().any(|tab| &tab.pane_type == pane_type))
    }

    /// Whether a pane shows this page now, not only holds it in a tab behind another.
    pub(super) fn is_shown(&self, pane_type: &PaneType) -> bool {
        self.panes.bars
            .values()
            .any(|bar| bar.active().is_some_and(|tab| &tab.pane_type == pane_type))
    }

    /// WP-KERNEL-012 E11 remediation wave (lane W1): the per-frame drive for the previously ORPHANED
    /// side panes — tags (MT-023), sidebar (MT-024), folders (MT-022), wiki page (MT-025/059), block
    /// collections (MT-027), flight recorder (MT-036), journal editing + calendar interop (MT-019/067).
    /// Same discipline as the other drives: initial fetch on first visibility, non-blocking cell polls,
    /// event queues drained + routed through the EXISTING verified clients, skipped during a
    /// snapshot-capture pass.
    pub(super) fn drive_remediation_mounts(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let workspace = if self.active_project_id.is_empty() {
            DEFAULT_PROJECT_ID.to_owned()
        } else {
            self.active_project_id.clone()
        };

        self.drive_tags(ctx, &workspace);
        self.drive_sidebar(ctx, &workspace);
        self.drive_folders(ctx, &workspace);
        self.drive_wiki(ctx, &workspace);
        self.drive_collection(ctx, &workspace);
        self.drive_flight_recorder(ctx);
        self.drive_journal_and_calendar(ctx, &workspace);
        self.name_journal_tabs();
    }

    pub(super) fn drive_graph_and_canvas_feeds(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let workspace = if self.active_project_id.is_empty() {
            DEFAULT_PROJECT_ID.to_owned()
        } else {
            self.active_project_id.clone()
        };

        self.drive_graph(ctx, &workspace);
        self.drive_canvas(ctx, &workspace);

        // ── Outgoing links (MT-062): re-bucket the load-path links when the resolver index grows ─────
        if !self.outgoing_links_raw.is_empty() {
            let rich_state = self.active_rich_state();
            let watermark = rich_state
                .lock()
                .ok()
                .map(|s| {
                    (
                        s.wikilinks.resolver_index.title_count(),
                        s.wikilinks.resolver_index.alias_count(),
                    )
                })
                .unwrap_or((0, 0));
            if self.outgoing_links_index_watermark != Some(watermark) {
                let (resolved, unresolved) = {
                    let state = rich_state.lock().unwrap_or_else(|p| p.into_inner());
                    crate::rich_editor::wikilinks::outgoing_links_panel::bucket_links(
                        self.outgoing_links_raw.clone(),
                        &state.wikilinks.resolver_index,
                    )
                };
                if let Ok(mut panel) = self.editor_mounts.secondary.outgoing_links.lock() {
                    panel.resolved = resolved;
                    panel.unresolved = unresolved;
                    panel.loading = false;
                    panel.error = None;
                }
                self.outgoing_links_index_watermark = Some(watermark);
                ctx.request_repaint();
            }
        }
    }

    /// WP-KERNEL-012 MT-079: surface a `NavDispatchOutcome` from an editor-event route the same way the
    /// quick-switcher does — clear the nav-status segment on a successful `Opened`, or record the typed
    /// status (e.g. the editor-pane seam) so it is perceivable to the operator + a swarm agent. Reuses
    /// the existing `quick_switcher_nav_status` surface (no second status mechanism).
    pub(super) fn surface_nav_outcome(&mut self, outcome: &crate::quick_switcher::NavDispatchOutcome) {
        match outcome {
            crate::quick_switcher::NavDispatchOutcome::Opened { .. } => {
                self.quick_switcher_nav_status = None;
            }
            other => {
                self.quick_switcher_nav_status = Some(other.status_text());
            }
        }
    }

    /// HBR-QUIET: no foreground window is popped; both surfaces are docked panels drawn inside the frame.
    pub(super) fn drive_ckc_interop(&mut self, ctx: &egui::Context) {
        // A snapshot-capture pass must NOT consume the bus (the real frame owns the drain), or a routed
        // item would be lost to the throwaway capture context (the `drain_shell_events` guard pattern).
        if !self.capturing_snapshot {
            self.take_opened_code(ctx);
            let bus = crate::interop::InteractionBus::get_or_init(ctx);
            // The shell's active pane is the cross-surface focus authority. Publish it immediately
            // before shortcut dispatch so a stale Code/Rich widget owner cannot steal Canvas, Graph, or
            // Stage undo/redo. Settings/palette/switcher own their text-input shortcuts while open: the
            // shell must not consume Ctrl+Z/Y before those overlays render.
            let suppress_undo_shortcuts =
                self.settings_window.is_open() || self.command_palette_open || self.quick_switcher.state.is_open();
            if !suppress_undo_shortcuts {
                if let Some(pane) = self.undo_target_pane(ctx) {
                    let cross_only = self.undo_target_is_cross_only(&pane);
                    let _ = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                        b.set_undo_focus_owner(pane, cross_only);
                    });
                }
                // MT-033/035: Ctrl/Cmd+Shift+Z is the shell-owned direct cross-pane undo chord. Consume
                // it before central panes render. The helper acquires the bus before consuming input, so
                // contention never swallows the operator's key event as a false success.
                if crate::interop::InteractionBus::dispatch_registered_shortcut_from_input(
                    ctx,
                    &bus,
                    crate::interop::CMD_UNDO_CROSS_PANE,
                ) == Some(true)
                {
                    ctx.request_repaint();
                }
                // Ctrl+Z/Ctrl+Y are local-first for the published active pane and fall back cross-pane.
                for command in [crate::interop::CMD_UNDO, crate::interop::CMD_REDO] {
                    if crate::interop::InteractionBus::dispatch_registered_shortcut_from_input(
                        ctx, &bus, command,
                    ) == Some(true)
                    {
                        ctx.request_repaint();
                    }
                }
            }
            self.record_stage_route(ctx);
            let drained = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                (
                    bus.pending_stage_route().cloned(),
                    bus.take_pending_stage_error(),
                    bus.take_pending_navigation(),
                    bus.take_pending_code_symbol(),
                    bus.take_pending_locus_ref(),
                )
            });
            if let Some((stage_route, route_error, nav_doc, code_symbol, locus_ref)) = drained {
                if let Some(route) = stage_route {
                    self.take_stage_route(ctx, route);
                }
                if let Some(error) = route_error {
                    self.take_stage_error(ctx, error);
                }
                // MT-032: a staged CMD_OPEN_DOCUMENT target (NoteRefs click / backlink row) opens the
                // document through the SAME ShellNavigator seam the quick switcher uses.
                if let Some(document_id) = nav_doc {
                    self.nav_pending_label = Some(document_id.clone());
                    let outcome =
                        crate::quick_switcher::ShellNavigator::open_document(self, &document_id);
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                // MT-034: a staged CMD_OPEN_CODE_SYMBOL target (a clicked [[code:…]] chip) opens the
                // code editor at the symbol through ShellNavigator::open_code_symbol.
                if let Some(symbol_entity_id) = code_symbol {
                    self.nav_pending_label = Some(symbol_entity_id.clone());
                    let outcome = crate::quick_switcher::ShellNavigator::open_code_symbol(
                        self,
                        &symbol_entity_id,
                    );
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                // MT-068: a staged CMD_OPEN_LOCUS_REF target (a clicked locus chip, original-case
                // canonical `locus://{wp|mt}/{id}`) routes to the WP/MT navigator seams.
                if let Some(locus_uri) = locus_ref {
                    match crate::interop::locus_interop::parse_locus_ref(&locus_uri) {
                        Some(locus) => {
                            self.nav_pending_label = Some(locus.id.clone());
                            let outcome = self.open_locus(ctx, &locus);
                            self.nav_pending_label = None;
                            self.surface_nav_outcome(&outcome);
                        }
                        None => {
                            // Unparseable ref: never a silent drop — surface the typed status.
                            tracing::warn!("locus drain: unparseable locus ref '{locus_uri}'");
                            self.quick_switcher_nav_status =
                                Some(format!("Unrecognized locus reference: {locus_uri}"));
                        }
                    }
                    ctx.request_repaint();
                }
            }
        }

        let palette = self.current_theme.palette();

        // ── Right edge: the Atelier/CKC drag-source side panel (mirrors the left activity rail) ─────────
        // CastKit and Ingest embed this panel themselves; its queued actions are drained either way.
        let show_side_panel = self.atelier_panel_open
            && !matches!(self.module_switcher.active(), ModuleId::Ckc | ModuleId::Ingest);
        {
            let mut actions = Vec::new();
            let panel_palette = palette.clone();
            {
                let mut panel = self.atelier_side_panel.lock().unwrap_or_else(|p| p.into_inner());
                if show_side_panel {
                    let host = "atelier-side-panel-host";
                    let shown = egui::SidePanel::right(host)
                        .resizable(true)
                        .min_width(200.0)
                        .default_width(crate::person_view::panel_width(ctx, host, 260.0))
                        .show(ctx, |ui| {
                            panel.show(ui, &panel_palette);
                        });
                    crate::person_view::keep_panel_width(ctx, host, shown.response.rect.width(), 260.0);
                }
                while let Some(action) = panel.take_action() {
                    actions.push(action);
                }
            }
            for action in actions {
                match action {
                    crate::atelier_side_panel::AtelierPanelAction::InsertIntoActiveEditor(
                        atelier_ref,
                    ) => {
                        let target =
                            crate::atelier_side_panel::item_author_id(&atelier_ref.item_id);
                        let attributed =
                            self.dispatched_target().as_deref() == Some(target.as_str());
                        if attributed {
                            let semantic = self.stage_item_semantic(&target);
                            self.observed.stage_action.begin(Instant::now(), &target, semantic);
                        }
                        let link = crate::interop::DragPayload::AtelierRef(atelier_ref)
                            .to_hs_link()
                            .expect("Atelier panel insert action always carries an AtelierRef");
                        let rich_state = self.active_rich_state();
                        if let Ok(mut state) = rich_state.lock() {
                            let ref_kind = link.ref_kind.clone();
                            let ref_value = link.ref_value.clone();
                            if crate::rich_editor::renderer::rich_editor_widget::RichEditorWidget::insert_atelier_embed_at_caret(&mut state, link) {
                                let content = state.current_content_json();
                                let detail = serde_json::json!({
                                    "document_id": state.active_document_id().unwrap_or("unbound"),
                                    "after_revision": state.doc_revision(),
                                    "after_content_hash": Self::stage_content_hash(&content),
                                    "ref_kind": ref_kind,
                                    "ref_value": ref_value,
                                })
                                .to_string();
                                if attributed {
                                    self.observed.stage_action.applied_for(&target, detail);
                                }
                            } else {
                                state.interop_error = Some(
                                    "Could not insert Atelier item at the active rich-editor caret."
                                        .to_owned(),
                                );
                                if attributed {
                                    self.observed.stage_action.failed_for(
                                        &target,
                                        "atelier insert failed".to_owned(),
                                        serde_json::json!({
                                            "document_id": state.active_document_id().unwrap_or("unbound"),
                                            "ref_kind": ref_kind,
                                            "ref_value": ref_value,
                                        })
                                        .to_string(),
                                    );
                                }
                            }
                        };
                    }
                    crate::atelier_side_panel::AtelierPanelAction::PlaceOnActiveCanvas(
                        atelier_ref,
                    ) => {
                        if let Ok(mut events) = self.editor_mounts.secondary.canvas.events.lock() {
                            events.push(
                                crate::graph::canvas_board::CanvasEvent::ResolveAtelierAndPlace {
                                    atelier_ref,
                                    x: 40.0,
                                    y: 40.0,
                                },
                            );
                        }
                    }
                }
                ctx.request_repaint();
            }
        }

        // Stage is hosted only by the docked StagePaneMount. Route-to-Stage calls
        // `open_stage_surface`; rendering a second bottom host here would duplicate the stable
        // `stage-pane` AccessKit id and make its role depend on entry order.
    }
}
