//! Lines and windows about crashes, the own backend and what waits.

use super::*;

impl HandshakeApp {
    /// The line at the top that says what waits for the person, and the place that a click asked for.
    pub(super) fn show_waiting_items(&mut self, ctx: &egui::Context) {
        if !self.workspace_is_open() {
            return;
        }
        if !self.capturing_snapshot {
            self.waiting_items.poll(ctx, &self.active_project_id);
        }
        self.waiting_items.show_line(ctx, !self.capturing_snapshot);
        if self.capturing_snapshot {
            return;
        }
        match self.waiting_items.take_open() {
            Some(crate::waiting_items::Open::Work { execution_id, stage_id }) => {
                if let Some(chat) = &self.operator_chat_inventory_refresh {
                    chat.open_waiting_approval(&execution_id, &stage_id);
                }
                self.navigate_to_tab("operator-chat");
            }
            Some(crate::waiting_items::Open::Jobs) => {
                self.open_content_on_active_pane(PaneType::Jobs, None);
            }
            None => {}
        }
    }

    /// What the import of crash reports told about earlier runs, after the login. Closing only hides it.
    pub(super) fn show_crash_notices(&mut self, ctx: &egui::Context) {
        let notices = crate::internal_diagnostics::crash_notices();
        if notices.is_empty() {
            return;
        }
        // Settings are drawn only behind an open workspace.
        let settings_reachable = self.local_account.context().is_some_and(|account| account.is_active())
            && self.workspace_is_open();
        let mut show_record = false;
        egui::TopBottomPanel::top("handshake_crash_notices").show(ctx, |ui| {
            egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                for notice in &notices {
                    let line = format!("{}.", crate::internal_diagnostics::plain_crash_notice(notice));
                    ui.label(egui::RichText::new(line).color(ui.visuals().warn_fg_color));
                }
                ui.label("Nothing is asked of you.");
                crate::waiting_items::details_fold(ui, "crash-notices.details", |ui| {
                    for notice in &notices {
                        ui.label(notice);
                    }
                });
            });
            ui.horizontal_wrapped(|ui| {
                let close = ui.button("Close");
                crate::accessibility::emit_interactive_node(ctx, close.id, "crash-notices.close");
                if !self.capturing_snapshot && close.clicked() {
                    crate::internal_diagnostics::close_crash_notices();
                    crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, "crash-notices.close");
                }
                let record = ui
                    .add_enabled(settings_reachable, egui::Button::new("Show record"))
                    .on_disabled_hover_text("Open a workspace first.");
                crate::accessibility::emit_interactive_node(ctx, record.id, "crash-notices.show-record");
                show_record = !self.capturing_snapshot && record.clicked();
            });
        });
        if show_record {
            self.open_settings();
            self.settings_pages.begin_open(self.settings_window.opened());
            self.settings_pages.show_section("diagnostics");
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, "crash-notices.show-record");
        }
    }

    /// MT-227: what the app knows about the backend it started or found, and the action to start it again.
    pub(super) fn show_own_backend_line(&self, ctx: &egui::Context) {
        let Some(backend) = crate::own_backend::current() else {
            return;
        };
        let Some((text, offers_start)) = backend.notice(self.backend_is_down()) else {
            return;
        };
        egui::TopBottomPanel::bottom("handshake_own_backend_line").show(ctx, |ui| {
            // The button is placed first, from the right: the text can hold a whole folder path, which wraps
            // in the width that is left instead of pushing the button out of the window.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if offers_start {
                    let button = ui.small_button("Start again");
                    ui.ctx().accesskit_node_builder(button.id, |node| {
                        node.set_author_id("status.own-backend.start-again".to_owned());
                    });
                    if button.clicked() {
                        backend.start_again();
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                    let color = self.current_theme.palette().text_subtle;
                    let response =
                        ui.add(egui::Label::new(egui::RichText::new(&text).color(color)).wrap());
                    ui.ctx().accesskit_node_builder(response.id, |node| {
                        node.set_role(egui::accesskit::Role::Status);
                        node.set_author_id("status.own-backend".to_owned());
                        node.set_label(text.clone());
                    });
                });
            });
        });
        if backend.is_starting() {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }
}
