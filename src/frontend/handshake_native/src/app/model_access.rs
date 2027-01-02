//! What a model sees of the window, and its way in.

use super::*;

impl HandshakeApp {
    pub(super) fn shutdown_mcp_server(&mut self) {
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        self.mcp_action_channel.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel_pending_actions();
        let Some(mut server) = self.mcp_server.take() else {
            return;
        };
        self.mcp_window_registry().release_live_root();
        crate::mcp::startup::shutdown_server(&mut server);
    }

    /// Resolve the viewport the MCP snapshot capture pass must lay out against (WP-KERNEL-012 MT-121).
    ///
    /// The capture pass renders on an ISOLATED `egui::Context`, so it does not inherit the live
    /// window's size. Left unset, `RawInput::screen_rect` is `None` and egui substitutes a synthetic
    /// 10000x10000 viewport (`egui-0.33.3/src/input_state/mod.rs:368`) — every bound the snapshot then
    /// publishes to a model describes a window that does not exist. This resolver is the single place
    /// that decides the capture viewport, and it never returns egui's unsized default:
    ///
    /// 1. The live frame context's own viewport, when the shell has rendered at least one frame. These
    ///    coordinates are directly comparable to the pixels the operator (and `argus.screenshot`) sees.
    /// 2. Otherwise the shell's declared default window size ([`SNAPSHOT_FALLBACK_VIEWPORT`], the same
    ///    `with_inner_size` the real window opens at in `main.rs`), reported as
    ///    [`crate::accessibility::ViewportSource::DeclaredFallback`] so a reader can tell the geometry
    ///    was not measured against a live window.
    ///
    /// The live value is also REJECTED when it is non-finite, degenerate, or is itself egui's unsized
    /// default — a live context that never received a `screen_rect` (a bare `Context::default()` held
    /// by a headless caller) must not launder the 10000x10000 rect into the published contract.
    pub(super) fn snapshot_viewport(&self) -> (egui::Rect, crate::accessibility::SnapshotViewport) {
        let declare = |rect: egui::Rect, source: crate::accessibility::ViewportSource| {
            (
                rect,
                crate::accessibility::SnapshotViewport {
                    x: rect.min.x,
                    y: rect.min.y,
                    w: rect.width(),
                    h: rect.height(),
                    source,
                },
            )
        };
        if let Some(live_ctx) = self.frame_ctx.as_ref() {
            let live = live_ctx.input(|i| i.viewport_rect());
            let usable = live.is_finite()
                && live.width() >= MIN_SNAPSHOT_VIEWPORT_SIDE
                && live.height() >= MIN_SNAPSHOT_VIEWPORT_SIDE
                && !is_egui_unsized_viewport(live);
            if usable {
                return declare(live, crate::accessibility::ViewportSource::LiveWindow);
            }
        }
        declare(
            egui::Rect::from_min_size(egui::Pos2::ZERO, SNAPSHOT_FALLBACK_VIEWPORT),
            crate::accessibility::ViewportSource::DeclaredFallback,
        )
    }

    /// Capture the live UI tree into the shared MCP snapshot slot. Runs `ui()` once on a fresh
    /// AccessKit-enabled context with `capturing_snapshot` set, so the async pollers / event drains /
    /// layout scheduler are skipped (no double side effects); the resulting `accesskit::TreeUpdate` is
    /// projected to a [`UiTreeSnapshot`] (the MT-026 path) and stored for the MCP `list_widgets` tool.
    ///
    /// MT-121: the capture pass is given an explicit `screen_rect` from [`Self::snapshot_viewport`], and
    /// that viewport is published on the snapshot, so the bounds a model reads through `argus.inspect`
    /// are viewport-relative to a REAL window rather than to egui's unsized 10000x10000 default.
    ///
    /// MT-135: the fresh context also starts with an EMPTY [`egui::Memory`], which is where popup
    /// open state lives — so an open context menu was visible on screen and absent from the published
    /// snapshot. [`crate::accessibility::project_open_popup`] carries the live context's single
    /// open-popup entry across, which covers every memory-backed popup surface through one mechanism.
    pub(super) fn refresh_mcp_snapshot(&mut self) {
        self.refresh_mcp_snapshot_with_production_context(None);
    }

    pub(super) fn refresh_mcp_snapshot_with_production_context(&mut self, production_ctx: Option<&egui::Context>) {
        let answered = self.mcp_window_registry().begin_snapshot_pass();
        if self.workspaces.editor.is_some() {
            self.mcp_window_registry().finish_snapshot_pass(answered);
            return;
        }
        let (viewport_rect, declared_viewport) = self.snapshot_viewport();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        // MT-121 (FAIL_V4 B2): when the pass is laid out against the LIVE window, also project that
        // window's layout memory - egui's persistable widget state from `Memory::data` (panel rects,
        // scroll offsets, collapsing/resize/text-edit state), rebuilt from its serialized form, and
        // `Memory::areas()` (remembered and anchored Area geometry) - plus its zoom factor, native
        // pixels_per_point and input clock. Temporary `Memory::data` entries, where the shell keeps
        // its live shared handles (InteractionBus, divider-witness buffer, frame error ring), are
        // never copied (FAIL_V5 B1). Without them the pass laid out
        // memory-positioned surfaces as if shown for the first time (the bottom-right stash
        // affordance 541pt and the Handpick header 9pt from where they render) on a 1.0 pixel grid.
        // A declared-fallback pass keeps a fresh memory: live layout state measured against a
        // rejected viewport would not describe the declared one. Focus, interaction and the
        // open-popup slot stay behind; see `accessibility::layout_projection`.
        let layout_source = self.frame_ctx.as_ref().filter(|_| {
            declared_viewport.source == crate::accessibility::ViewportSource::LiveWindow
        });
        if let Some(live_ctx) = layout_source {
            crate::accessibility::project_live_layout_memory(live_ctx, &ctx);
            // The first production update runs inside a pass, before its counter advances.
            // A headless context may have a viewport but no fonts before its first pass.
            if production_ctx == Some(live_ctx) || live_ctx.cumulative_pass_nr() > 0 {
                let definitions = live_ctx.fonts(|fonts| fonts.definitions().clone());
                ctx.set_fonts(definitions);
            }
        }
        // MT-121: `RawInput::default()` leaves `screen_rect: None`, which makes egui lay the whole
        // capture pass out in a synthetic 10000x10000 viewport. Declare the real one instead, with the
        // live viewport's native pixels_per_point and input clock when the pass is a live one.
        let raw_input = crate::accessibility::capture_raw_input(layout_source, viewport_rect);
        // Snapshot capture renders on an isolated egui context to avoid replaying live-frame side
        // effects. Carry the live per-document Reading-mode store into that context so Argus observes
        // the same editor mode the operator sees. Without this projection a live Reading view was
        // re-rendered as Edit for MCP inspection, including Edit-only authority warnings and controls,
        // which made the accessibility snapshot contradict the visible application state.
        if let Some(live_ctx) = self.frame_ctx.as_ref() {
            let reading_modes = crate::rich_editor::reading_mode::reading_mode_store(live_ctx);
            crate::rich_editor::reading_mode::write_reading_mode_store(&ctx, &reading_modes);
            // MT-135: carry the live context's OPEN POPUP into the capture context. egui keeps at
            // most one open popup per viewport, so this single call projects EVERY memory-backed
            // popup surface - top menu-bar dropdowns, pane/tab/tree/editor context menus, and any
            // future `egui::Popup` caller - without a per-menu allowlist and without a registration
            // step when a new menu is added. Only the popup id and its stored anchor position
            // cross the context boundary: focus, scroll, and the rest of `egui::Memory` stay behind
            // so the capture pass lays out exactly like the live frame and the MT-121 coordinate
            // contract still holds. See `accessibility::popup_projection` for the full rationale.
            crate::accessibility::project_open_popup(live_ctx, &ctx);
        }
        // The tracked top menu is a FORWARD projection, not a second visibility allowlist: a
        // model-dispatched menu open sets `mcp_open_top_menu` before the live context has rendered
        // that popup, so there is nothing for the memory projection above to discover yet. When the
        // live context HAS rendered it, both paths name the same popup id and the write is
        // idempotent.
        if let Some(menu) = self.mcp_open_top_menu {
            crate::top_menu_bar::set_menu_popup_open(&ctx, menu, true);
        }
        if let Ok(mut board) = self.editor_mounts.secondary.canvas.view.lock() {
            board.set_snapshot_capture_mode(true);
        }
        if let Ok(mut graph) = self.editor_mounts.secondary.graph.view.lock() {
            graph.set_snapshot_capture_mode(true);
        }
        self.active_mounted_code_panel()
            .set_snapshot_capture_mode(true);
        self.capturing_snapshot = true;
        crate::accessibility::mark_capture_context(&ctx);
        let output = ctx.run(raw_input, |ctx| self.ui(ctx));
        self.capturing_snapshot = false;
        if let Ok(mut board) = self.editor_mounts.secondary.canvas.view.lock() {
            board.set_snapshot_capture_mode(false);
        }
        if let Ok(mut graph) = self.editor_mounts.secondary.graph.view.lock() {
            graph.set_snapshot_capture_mode(false);
        }
        self.active_mounted_code_panel()
            .set_snapshot_capture_mode(false);
        if let Some(update) = output.platform_output.accesskit_update {
            let mut snapshot = crate::accessibility::collect_ui_tree_snapshot_with_viewport(
                &update,
                Some(declared_viewport),
            );
            let original_children = snapshot.root.children.len();
            self.project_stage_action(&mut snapshot);
            self.project_cross_reference(&mut snapshot);
            self.project_unified_undo(&mut snapshot);
            self.project_flight_recorder_open(&mut snapshot);
            self.project_quick_switcher_open(&mut snapshot);
            self.project_quick_switcher_search(&mut snapshot);
            self.project_ckc_module(&mut snapshot);
            self.project_graph_open(&mut snapshot);
            self.project_sidebar_pin_removal(&mut snapshot);
            self.project_fems_proposal_flow(&mut snapshot);
            self.project_loom_search_open(&mut snapshot);
            self.project_find_result_open(&mut snapshot);
            self.project_locus_ref_open(&mut snapshot);
            // MT-117 owns only the four Stage/rich-save/Calendar targets no earlier observer claims,
            // so it can never overwrite another mechanism's declaration.
            self.project_interop_action(&mut snapshot);
            self.project_host_mount(&mut snapshot);
            // MT-065 V5 projects LAST: it owns only the four FEMS swarm-flow targets no earlier
            // observer claims, so publishing it last keeps its declarations from being overwritten
            // without ever overwriting another mechanism's declaration.
            self.project_fems_swarm_flow(&mut snapshot);
            // Publish the post-render tree and release its ActionChannel transactions as one ordered
            // handoff. Mutation dispatch takes these locks snapshot -> channel; retaining that order
            // here prevents a waiter from observing "target free" and cloning the pre-render tree in
            // the gap before publication.
            let windows = self
                .mcp_windows
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let duplicates = semantic_snapshot::presented_duplicates(
                &update,
                &snapshot.root.children[original_children..],
            );
            windows
                .divider_witness
                .report_duplicate_author_ids(crate::mcp::argus::MAIN_WINDOW_ID, &duplicates);
            let mut slot = self
                .mcp_snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut channel = self
                .mcp_action_channel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // The capture time alone is no change. An action that finishes is one, even without a trace
            // in the tree: its receipt names the revision before and after it.
            let changed = channel.publish_duplicate_ids(duplicates)
                || channel.pending() > 0
                || slot.root != snapshot.root
                || slot.viewport != snapshot.viewport;
            channel.acknowledge_after_live_render(&snapshot, production_ctx);
            *slot = snapshot;
            windows.note_root_snapshot_locked(production_ctx, changed);
            windows.finish_snapshot_pass(answered);
            drop(channel);
            drop(slot);
            self.release_finished_actions();
        }
    }

    /// Runs after the snapshot that shows a finished action, and after a frame in which no model
    /// client waits for one: the operator's own actions must be released as well.
    pub(super) fn release_finished_actions(&mut self) {
        // A failed Retry uses a transient target. Keep it absent until the exact projected tree
        // has terminalized the receipt and been published, then permit a later fresh snapshot to
        // discover a new Retry declaration.
        self.editor_mounts.secondary.flight_recorder.view().state.verdict_was_read();
        // Canvas viewport/removal declarations include action-specific prior/requested state.
        // Retain that semantic through the terminal snapshot above, then rearm so the next inspect
        // of the same control cannot inherit stale action context.
        if let Ok(mut board) = self.editor_mounts.secondary.canvas.view.lock() {
            board.acknowledge_action_terminal_snapshot();
        }
    }

    /// The shared MCP action channel (MT-027): the slot the out-of-process server enqueues into and the
    /// frame loop drains. Exposed so a test (or the over-the-wire server) can share the SAME channel the
    /// running shell drains, proving a connected client steers the live app.
    pub fn mcp_action_channel(&self) -> Arc<Mutex<crate::mcp::ActionChannel>> {
        self.mcp_action_channel.clone()
    }

    pub(super) fn compose_worksurface_snapshot(
        &mut self,
        capture_id: String,
        screenshot: crate::visual_debugger::ScreenshotEvidence,
    ) -> crate::visual_debugger::WorksurfaceSnapshot {
        self.refresh_mcp_snapshot();

        let widget_tree = match self.mcp_snapshot.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let pane_accesskit_ids = {
            let guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            guard
                .iter()
                .map(|(pane_id, _)| {
                    (
                        pane_id.as_ref().to_owned(),
                        guard.accesskit_id(pane_id).map(|node_id| node_id.0),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };

        crate::visual_debugger::WorksurfaceInspector::capture(
            capture_id,
            self.capture_layout_snapshot(),
            pane_accesskit_ids,
            widget_tree,
            screenshot,
        )
    }

    pub(super) fn write_worksurface_snapshot(
        snapshot: &crate::visual_debugger::WorksurfaceSnapshot,
        artifact_root: &std::path::Path,
    ) -> std::io::Result<crate::visual_debugger::SnapshotWriteReceipt> {
        let receipt = crate::visual_debugger::WorksurfaceInspector::write_json(snapshot, artifact_root)?;
        crate::diagnostics::record_with(
            handshake_diag_ring::DiagEventCode::Other,
            handshake_diag_ring::DiagPhase::End,
            handshake_diag_ring::DiagSeverity::Info,
            0,
            snapshot.internal_diagnostics.timestamp_nanos,
            snapshot.internal_diagnostics.counter_a_value,
            snapshot.internal_diagnostics.counter_b_value,
            0,
            snapshot.internal_diagnostics.timestamp_nanos,
        );

        Ok(receipt)
    }

    pub(super) fn publish_worksurface_receipt(&mut self, receipt: &crate::visual_debugger::SnapshotWriteReceipt) {
        self.worksurface_inspector_last_dump = Some(format!(
            "Wrote worksurface snapshot: {} ({} bytes)",
            receipt
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("worksurface-snapshot.json"),
            receipt.bytes
        ));
    }

    pub(super) fn queue_worksurface_snapshot(&mut self) -> std::io::Result<()> {
        if self.worksurface_inspector_pending.is_some() { return Ok(()); }
        let root = crate::visual_debugger::validate_external_artifact_root(
            &crate::visual_debugger::default_artifact_root(),
        )?;
        let window = self.mcp_window_registry().get(crate::mcp::MAIN_WINDOW_ID)
            .map_err(std::io::Error::other)?;
        let capture_id = crate::visual_debugger::WorksurfaceInspector::new_capture_id();
        let mut snapshot = self.compose_worksurface_snapshot(capture_id.clone(),
            crate::visual_debugger::ScreenshotEvidence::Deferred {
                marker: "live_frame_pending".to_owned(), reason: "Waiting for renderer".to_owned(),
            });
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let repaint = self.frame_ctx.clone();
        std::thread::Builder::new().name("worksurface-capture".to_owned()).spawn(move || {
            snapshot.screenshot = Self::capture_worksurface_screenshot_to(&root, &capture_id, Some(&window));
            let result = Self::write_worksurface_snapshot(&snapshot, &root);
            let _ = sender.try_send(result);
            if let Some(ctx) = repaint { ctx.request_repaint(); }
        })?;
        self.worksurface_inspector_pending = Some(receiver);
        self.worksurface_inspector_last_dump = Some("Capturing worksurface snapshot…".to_owned());
        Ok(())
    }

    pub(super) fn poll_worksurface_snapshot(&mut self) {
        let Some(receiver) = &self.worksurface_inspector_pending else { return; };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(std::io::Error::other("capture worker disconnected")),
        };
        self.worksurface_inspector_pending = None;
        match result {
            Ok(receipt) => self.publish_worksurface_receipt(&receipt),
            Err(error) => self.worksurface_inspector_last_dump = Some(format!("Worksurface snapshot failed: {error}")),
        }
    }

    pub(super) fn capture_worksurface_screenshot_to(
        artifact_root: &std::path::Path,
        capture_id: &str,
        window: Option<&crate::mcp::argus::RegisteredWindow>,
    ) -> crate::visual_debugger::ScreenshotEvidence {
        let screenshot = match window.map_or_else(
            crate::mcp::screenshot::capture_handshake_window,
            crate::mcp::screenshot::capture_registered_window,
        ) {
            Ok(screenshot) => screenshot,
            Err(err) => {
                return crate::visual_debugger::ScreenshotEvidence::deferred_from_mcp_error(err);
            }
        };

        let bytes = match base64::engine::general_purpose::STANDARD
            .decode(screenshot.png_base64.as_bytes())
        {
            Ok(bytes) => bytes,
            Err(err) => {
                return crate::visual_debugger::ScreenshotEvidence::Deferred {
                    marker: "screenshot_capture_decode_failed".to_owned(),
                    reason: format!("existing MCP screenshot result could not decode: {err}"),
                };
            }
        };
        if let Err(err) = std::fs::create_dir_all(artifact_root) {
            return crate::visual_debugger::ScreenshotEvidence::Deferred {
                marker: "screenshot_capture_write_failed".to_owned(),
                reason: format!(
                    "could not create screenshot artifact root {}: {err}",
                    artifact_root.display()
                ),
            };
        }

        let path = artifact_root.join(format!(
            "worksurface-screenshot-{}.png",
            crate::visual_debugger::safe_capture_id(capture_id)
        ));
        if let Err(err) = std::fs::write(&path, bytes) {
            return crate::visual_debugger::ScreenshotEvidence::Deferred {
                marker: "screenshot_capture_write_failed".to_owned(),
                reason: format!("could not write {}: {err}", path.display()),
            };
        }

        crate::visual_debugger::ScreenshotEvidence::Captured {
            path,
            width: screenshot.width,
            height: screenshot.height,
        }
    }

    pub fn worksurface_inspector_last_dump(&self) -> Option<&str> {
        self.worksurface_inspector_last_dump.as_deref()
    }

    pub fn mcp_window_registry(&self) -> crate::mcp::WindowSnapshotRegistry {
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The per-session MCP token (MT-027) gating every request.
    pub fn mcp_token(&self) -> crate::mcp::SessionToken {
        self.mcp_token.clone()
    }

    /// The bound MCP transport handle (MT-027), if the server is running (production shell only).
    pub fn mcp_server(&self) -> Option<&crate::mcp::SwarmMcpServer> {
        self.mcp_server.as_ref()
    }
}
