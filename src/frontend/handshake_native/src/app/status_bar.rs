//! The status bar.

use super::*;

impl HandshakeApp {
    /// MT-021 Surface 10: render the bottom status bar's health SEGMENT as a right-clickable widget
    /// that opens the status-bar-segment context menu, and dispatch the confirmed action. Reuses the
    /// EXISTING `ChromeWidget::StatusBar` fixed id + `shell.chrome.status-bar` author_id (so the MT-025
    /// default snapshot does not gain a node — the menu is closed by default), but allocates the segment
    /// with `Sense::click()` so it reports `secondary_clicked()` for the menu open. The node stays NAMED
    /// (its author_id), so the MT-025 interactive gate stays green even though it is now clickable.
    ///
    /// Returns the typed menu action confirmed this frame (the caller applies it after the panel closes,
    /// so the menu closure never holds `&mut self`).
    pub(super) fn status_bar_segment(
        &self,
        ui: &mut egui::Ui,
        text: &str,
    ) -> Option<crate::context_menu_surfaces::StatusBarMenuAction> {
        use crate::context_menu_surfaces::{
            status_bar_action_for_id, status_bar_context_items, StatusBarSegmentState,
        };
        let chrome = ChromeWidget::StatusBar;
        let id = chrome.egui_id();
        let segment_id = "health"; // the live status bar's one segment today (backend health).

        let font = egui::TextStyle::Body.resolve(ui.style());
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_owned(), font, ui.visuals().text_color());
        // Allocate with Sense::hover() (NOT click) so the auto-id allocation node is non-interactive;
        // the ONE clickable node is the interact at the FIXED chrome id below (which carries the stable
        // author_id), so the MT-025 interactive-naming gate stays green (no unnamed clickable node).
        let (rect, _response) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            ui.painter()
                .galley(rect.min, galley, ui.visuals().text_color());
        }
        // The addressable, secondary-clickable segment node at the FIXED chrome id (stable author_id).
        let seg_resp = ui.interact(rect, id, egui::Sense::click());
        // Keep the existing chrome node identity (Role::Status + stable author_id + live text).
        accessibility::emit_chrome_node(ui.ctx(), chrome, id, text);

        let state = StatusBarSegmentState {
            segment_id: segment_id.to_owned(),
            segment_label: text.to_owned(),
            visible: !self.statusbar_hidden.contains(segment_id),
            related_panel_name: statusbar_related_panel_name(segment_id),
        };
        let mut action = None;
        let menu = crate::context_menu::ContextMenu::new("statusbar")
            .items(status_bar_context_items(&state));
        crate::context_menu::offer_to_model(&seg_resp);
        if let Some(confirmed_id) = menu.show_on(&seg_resp) {
            action = status_bar_action_for_id(confirmed_id, &state);
        }
        // Shift+F10 keyboard-open parity when the segment is focused.
        if seg_resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::F10) && i.modifiers.shift)
        {
            crate::context_menu::request_open(ui.ctx(), seg_resp.id, seg_resp.rect.left_bottom());
        }
        action
    }

    /// MT-030: render the quick-switcher NAVIGATION status as a SECOND, persistent status-bar segment
    /// and emit it as a LIVE AccessKit node so the editor-pane typed seam is actually PERCEIVABLE after
    /// the overlay closes — by the operator (a rendered status-bar label) AND by a swarm agent reading
    /// the AccessKit tree (`quick-switcher.nav-status`, `Role::Status`). Before this segment existed the
    /// seam status lived only in a private getter that no UI/AccessKit consumer read, so selecting a
    /// document/symbol hit was an OBSERVABLE silent no-op. Reuses the `ChromeWidget::QuickSwitcherNavStatus`
    /// fixed id + `emit_chrome_node` (the same live-node mechanism as the health segment + title bar).
    ///
    /// No-op (renders nothing, emits no node) when `quick_switcher_nav_status` is `None`, so the default
    /// MT-025 snapshot does not gain a node and a successful `Opened` dispatch leaves the bar clean.
    pub(super) fn quick_switcher_nav_status_segment(&self, ui: &mut egui::Ui) {
        let Some(text) = self.quick_switcher_nav_status.as_deref() else {
            return;
        };
        let chrome = ChromeWidget::QuickSwitcherNavStatus;
        // Use the theme's subtle text token (no Color32 literal — theme guard) so the seam status is
        // visibly distinct from the primary health text without a hard-coded color.
        let color = self.current_theme.palette().text_subtle;
        // Render a REAL egui `Label` widget: egui creates a genuine live accessibility node for it this
        // frame (Role::Label, the painted text), and its `Response::id` is the node egui keys builders
        // by — so `accesskit_node_builder` for that id deterministically enriches THIS node (not a
        // fallback) with the stable `author_id` + the `Status` role a swarm agent addresses. (A synthetic
        // high-entropy id with no backing widget node attaches the label to the wrong/focused node.)
        let rich = egui::RichText::new(text).color(color);
        let response = ui.add(egui::Label::new(rich).sense(egui::Sense::hover()));
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(chrome.role());
            node.set_author_id(chrome.author_id().to_owned());
            node.set_label(text.to_owned());
        });
    }

    /// WP-KERNEL-012 MT-100: render the terminal-launch outcome as a compact status segment. The full
    /// typed request/error stays in `backend_client`; this bar surface is the operator/model-visible
    /// signal that selecting the terminal affordance hit `EndpointMissing`, not a silent no-op.
    pub(super) fn terminal_launch_status_segment(&self, ui: &mut egui::Ui) {
        let Some(text) = self.terminal_launch_status.as_deref() else {
            return;
        };
        let shown = if text.contains("not available") {
            "Terminal: Not available in this version."
        } else {
            text
        };
        let color = self.current_theme.palette().text_subtle;
        let response = ui
            .add(egui::Label::new(egui::RichText::new(shown).color(color)))
            .on_hover_text(text);
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(TERMINAL_LAUNCH_STATUS_AUTHOR_ID.to_owned());
            node.set_label(text.to_owned());
        });
    }

    /// Apply a confirmed status-bar-segment menu action (MT-021). `segment_id` is the right-clicked
    /// segment; `display_text` its current text (for Copy). Returns `true` when app state changed (so
    /// the caller can repaint). `OpenPanel` opens the segment's related pane on the active pane.
    pub(super) fn apply_status_bar_action(
        &mut self,
        ctx: &egui::Context,
        segment_id: &str,
        display_text: &str,
        action: crate::context_menu_surfaces::StatusBarMenuAction,
    ) -> bool {
        use crate::context_menu_surfaces::StatusBarMenuAction as A;
        match action {
            A::CopySegment => {
                ctx.copy_text(display_text.to_owned());
                false
            }
            A::ToggleVisibility { target } => {
                if target {
                    self.statusbar_hidden.remove(segment_id);
                } else {
                    self.statusbar_hidden.insert(segment_id.to_owned());
                }
                true
            }
            A::OpenPanel => match statusbar_related_pane_type(segment_id) {
                Some(pane_type) => self.open_content_on_active_pane(pane_type, None),
                None => {
                    tracing::warn!(
                        "statusbar.open_panel: segment {segment_id} has no related pane"
                    );
                    false
                }
            },
            A::Refresh => {
                // Re-fetch the segment's data. For the health segment, spawn a fresh /health poll on
                // the runtime (OFF the UI thread — HBR-QUIET), the same fire-once poll the ctor uses.
                if segment_id == "health" {
                    self.backend.state.ask_now();
                    return true;
                }
                false
            }
        }
    }

    /// WP-KERNEL-012 MT-071: apply a typed [`EditorSegmentAction`] the status-bar segment emitted back
    /// onto the FOCUSED code document's MT-010 model (the "segment reports, the shell applies" discipline
    /// — RISK-004). Each arm routes to the existing panel mutator: language override, single-undo EOL
    /// convert, indent style (flips the Tab key), in-process encoding reopen (surfacing the typed `Err`),
    /// render-whitespace flip, or clipboard copy. Returns `true` when the action mutated state worth a
    /// repaint. NO backend call (the encoding reopen is the in-process MT-010 re-decode — RISK-005).
    pub(super) fn apply_editor_segment_action(
        &self,
        ctx: &egui::Context,
        action: EditorSegmentAction,
    ) -> bool {
        let panel = self.active_mounted_code_panel();
        match action {
            EditorSegmentAction::SetLanguage(lang) => {
                self.focused_pane_is_code_editor(ctx)
                    && panel.apply_language_picker_selection(ctx, lang)
            }
            EditorSegmentAction::ConvertEol(eol) => panel.convert_eol(eol),
            EditorSegmentAction::SetIndent(style) => {
                panel.set_indent_style(style);
                true
            }
            EditorSegmentAction::ReopenWithEncoding(encoding) => {
                match panel.reopen_with_encoding(encoding) {
                    Ok(()) => true,
                    Err(message) => {
                        // Surface the typed reopen failure (e.g. in-memory buffer with no file path) as an
                        // honest non-fatal note rather than a silent no-op — the encoding does not change.
                        eprintln!("MT-071 reopen-with-encoding: {message}");
                        false
                    }
                }
            }
            EditorSegmentAction::SetRenderWhitespace(on) => {
                panel.set_render_whitespace(on);
                true
            }
            EditorSegmentAction::CopySegmentText(text) => {
                ctx.copy_text(text);
                true
            }
        }
    }

    /// Render the top-bar "Handshake" identity as a real egui widget with the fixed
    /// `ChromeWidget::TitleBar` id, then emit a LIVE AccessKit node (Role::TitleBar +
    /// author_id `shell.chrome.title-bar` + label) into the frame's accessibility tree.
    ///
    /// We allocate via `ui.interact` with the fixed id (rather than `ui.heading`, whose id is
    /// auto-generated) so the node carries a stable `NodeId` AND is registered in egui's parent
    /// map, which is what makes `emit_chrome_node` attach it under the title panel instead of the
    /// root. This is the chrome counterpart to the MT-005 pane emission and closes the MT-002 gap
    /// where the title existed visually but only carried egui's default (author_id-less) node.
    pub(super) fn title_identity(&self, ui: &mut egui::Ui) {
        let label = "Handshake";
        let chrome = ChromeWidget::TitleBar;
        let id = chrome.egui_id();

        let font = egui::FontId::proportional(20.0); // heading-sized
        let galley = ui
            .painter()
            .layout_no_wrap(label.to_owned(), font, ui.visuals().text_color());
        let (rect, _response) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            ui.painter()
                .galley(rect.min, galley, ui.visuals().text_color());
        }
        // Reserve the fixed id in egui's interaction/parent map so the live node attaches correctly.
        ui.interact(rect, id, egui::Sense::hover());

        accessibility::emit_chrome_node(ui.ctx(), chrome, id, label);
    }
}
