//! The Stage pane: it draws what the Stage crate holds, and passes on what the person presses.

use egui::accesskit;

pub use handshake_app_state_stage::{Content as StageContent, Document as StageDocument, Status, Target};
use handshake_app_state_stage::{Act, Embed, Receipt, Record, Stage};

use crate::event_emitter::NativeEditorEvent;
use crate::interop::PendingStageRoute;
use crate::theme::HsPalette;

impl Receipt for NativeEditorEvent {
    fn id(&self) -> &str {
        &self.event_id
    }

    fn workspace(&self) -> &str {
        &self.workspace_id
    }
}

pub const STAGE_PANE_AUTHOR_ID: &str = "stage-pane";
pub const STAGE_CAPTURE_EMBED_BACK_AUTHOR_ID: &str = "stage-capture-embed-back";
pub const STAGE_ROUTED_CONTENT_AUTHOR_ID: &str = "stage-routed-content";
/// How the last capture went. There is no such node before the first one.
pub const STAGE_EMBED_BACK_STATUS_AUTHOR_ID: &str = "stage-embed-back-status";
pub const STAGE_ROUTE_STATUS_AUTHOR_ID: &str = "stage-route-status";
pub const STAGE_ROUTE_RETRY_AUTHOR_ID: &str = "stage-route-retry";

#[derive(Default)]
pub struct StagePane {
    pub stage: Stage<PendingStageRoute>,
    pub embed: Embed<NativeEditorEvent>,
    /// The entry about what is on Stage, until the flight recorder has it.
    pub record: Record<NativeEditorEvent>,
    pub acts: Vec<Act<NativeEditorEvent>>,
}

impl StagePane {
    pub fn fail(&mut self, error: impl Into<String>) {
        self.stage.fail(error);
        self.acts.push(Act::Shown);
    }

    pub fn refuse(&mut self, route: PendingStageRoute) {
        self.stage.refuse(route);
        self.acts.push(Act::Shown);
    }

    /// "Capture -> Embed back", or the entry once more that the flight recorder misses.
    pub fn press_embed(&mut self) {
        let (content, action) = (self.stage.content.clone(), self.stage.action.clone());
        self.acts.push(Act::Embed { content, action });
    }

    fn restore(&mut self, stage: &Stage<PendingStageRoute>) {
        self.stage = stage.clone();
        self.acts.push(Act::Shown);
    }

    fn record_status(&self) -> Option<String> {
        self.record.waiting().map(|receipt| {
            format!(
                "Stage content committed; EventLedger receipt {} is retained and retrying before another route is \
                 admitted.",
                receipt.event_id
            )
        })
    }

    /// Why nothing was sent, and the button to send the same once more.
    fn show_route_status_and_retry(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        let Some(message) = self.stage.error.clone() else {
            return;
        };
        emit_route_status(ui, palette, &message);
        if self.stage.again.is_none() {
            return;
        }

        let retry = ui
            .scope_builder(
                egui::UiBuilder::new().id_salt(egui::Id::new(STAGE_ROUTE_RETRY_AUTHOR_ID)),
                |ui| ui.button("Retry Route to Stage"),
            )
            .inner;
        ui.ctx().accesskit_node_builder(retry.id, |node| {
            node.set_role(accesskit::Role::Button);
            node.set_author_id(STAGE_ROUTE_RETRY_AUTHOR_ID.to_owned());
            node.set_label("Retry Route to Stage".to_owned());
            node.add_action(accesskit::Action::Click);
        });
        if !retry.clicked() {
            return;
        }

        let route = self.stage.again.clone();
        let bus = crate::interop::InteractionBus::get_or_init(ui.ctx());
        if crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.register_route_to_stage_command();
            route.is_some_and(|route| bus.retry_pending_stage_route(ui.ctx(), route))
        })
        .unwrap_or(false)
        {
            self.stage.error = None;
            self.stage.again = None;
        } else {
            self.stage.error = Some(
                "Route to Stage is still busy; retry when the shared editor bus is available."
                    .to_owned(),
            );
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        let container_id = egui::Id::new(STAGE_PANE_AUTHOR_ID);
        let resp = ui
            .scope_builder(egui::UiBuilder::new().id_salt(container_id), |ui| {
                ui.label(egui::RichText::new("Stage").strong().color(palette.text));
                ui.separator();

                if self.stage.error.is_some() {
                    self.show_route_status_and_retry(ui, palette);
                    ui.separator();
                } else if let Some(message) = self.record_status() {
                    emit_route_status(ui, palette, &message);
                    ui.separator();
                }

                // The routed-content region (Role::GenericContainer) — the route-leg landing.
                // `.id(..)` (= id_salt + global_scope), NOT `.id_salt(..)`. MEASURED: with id_salt egui
                // derives `unique_id = parent.with(salt).with(next_auto_id_salt)` (egui-0.33.3
                // ui.rs:309-311), so the id moves whenever the number of PRECEDING siblings changes.
                // The status region above this one swaps `stage-route-status` for
                // `stage-embed-back-status` on a successful embed-back, which shifted this node and the
                // button below it while 156 of 159 author_ids in the same tree held their node_id
                // steady. global_scope makes both ids the bare salt (ui.rs:307), which is egui's own
                // documented remedy: "an id of the new Ui that is independent of the parent Ui". Its
                // precondition — the subtree is rendered in exactly one place per frame — holds here.
                let routed_id = egui::Id::new(STAGE_ROUTED_CONTENT_AUTHOR_ID);
                let routed_resp = ui
                    .scope_builder(egui::UiBuilder::new().id(routed_id), |ui| {
                        ui.label(
                            egui::RichText::new("Routed content")
                                .color(palette.text_subtle)
                                .small(),
                        );
                        // A long selection scrolls, so that the button below stays in the pane.
                        let height = (ui.available_height() * 0.6).max(60.0);
                        egui::ScrollArea::vertical().id_salt("stage-routed-text").max_height(height).show(ui, |ui| {
                            ui.label(egui::RichText::new(self.stage.content.whole_text()).color(palette.text));
                        });
                    })
                    .response;
                let routed_author = STAGE_ROUTED_CONTENT_AUTHOR_ID.to_owned();
                let routed_value = self.stage.content.whole_text();
                ui.ctx()
                    .accesskit_node_builder(routed_resp.id, move |node| {
                        node.set_role(accesskit::Role::GenericContainer);
                        node.set_author_id(routed_author.clone());
                        node.set_label("Routed content".to_owned());
                        node.set_value(routed_value.clone());
                    });

                ui.separator();

                // An entry that the flight recorder misses can be sent again even when Stage is empty.
                let missing = self.embed.is_unrecorded();
                let action_enabled = self.stage.content.is_some() || missing;
                let action_label = if missing { "Retry exact EventLedger receipt" } else { "Capture → Embed back" };
                let btn =
                    egui::Button::new(egui::RichText::new(action_label).color(if action_enabled {
                        palette.accent
                    } else {
                        palette.text_subtle
                    }));
                let btn_resp = ui
                    .scope_builder(
                        // `.id(..)` for the same measured reason as the routed-content region above:
                        // this button's node_id must not move when its own action succeeds. It did,
                        // which is why the MT-117 persistent observer rejected with "persistent
                        // observer target identity or action capability drifted" — role, enabled state
                        // and actions were byte-identical before and after; only node_id changed.
                        egui::UiBuilder::new()
                            .id(egui::Id::new(STAGE_CAPTURE_EMBED_BACK_AUTHOR_ID)),
                        |ui| ui.add_enabled(action_enabled, btn),
                    )
                    .inner;
                crate::accessibility::emit_interactive_node(
                    ui.ctx(),
                    btn_resp.id,
                    STAGE_CAPTURE_EMBED_BACK_AUTHOR_ID,
                );
                if btn_resp.clicked() {
                    self.press_embed();
                }

                if let Some(outcome) = self.embed.status() {
                    let color = match &outcome {
                        Status::Embedded { .. } => palette.text,
                        _ => palette.text_subtle,
                    };
                    let status_summary = outcome.summary();
                    let status_resp = ui
                        .scope_builder(
                            egui::UiBuilder::new()
                                .id_salt(egui::Id::new(STAGE_EMBED_BACK_STATUS_AUTHOR_ID)),
                            |ui| ui.colored_label(color, status_summary.clone()),
                        )
                        .inner;
                    let status_author = STAGE_EMBED_BACK_STATUS_AUTHOR_ID.to_owned();
                    ui.ctx()
                        .accesskit_node_builder(status_resp.id, move |node| {
                            node.set_role(accesskit::Role::Label);
                            node.set_author_id(status_author.clone());
                            node.set_label("Stage embed-back status".to_owned());
                            node.set_value(status_summary.clone());
                        });
                }
            })
            .response;

        // The one Stage pane is a GenericContainer in both render paths, so its
        // stable id never changes role based on which operator entry point opened it.
        let author = STAGE_PANE_AUTHOR_ID.to_owned();
        let summary = self.stage.summary();
        ui.ctx().accesskit_node_builder(resp.id, move |node| {
            node.set_role(accesskit::Role::GenericContainer);
            node.set_author_id(author.clone());
            node.set_label("Stage".to_owned());
            node.set_value(summary.clone());
        });
    }
}

fn emit_route_status(ui: &mut egui::Ui, palette: &HsPalette, message: &str) {
    let value = message.to_owned();
    let response = ui
        .scope_builder(
            egui::UiBuilder::new().id_salt(egui::Id::new(STAGE_ROUTE_STATUS_AUTHOR_ID)),
            |ui| ui.colored_label(palette.error_text, &value),
        )
        .inner;
    ui.ctx().accesskit_node_builder(response.id, move |node| {
        node.set_role(accesskit::Role::Status);
        node.set_author_id(STAGE_ROUTE_STATUS_AUTHOR_ID.to_owned());
        node.set_label("Route to Stage status".to_owned());
        node.set_value(value.clone());
    });
}

/// Ctrl+Shift+Z puts back what was on Stage before. Once the pane is gone, undo says so.
pub fn push_route_to_stage_undo(
    bus: &mut crate::interop::InteractionBus,
    stage: &std::sync::Arc<std::sync::Mutex<StagePane>>,
    previous: Stage<PendingStageRoute>,
    next: Stage<PendingStageRoute>,
    description: impl Into<String>,
) {
    use crate::undo_stack::{UndoAction, UndoFn, UndoResult};
    use std::sync::{Arc, Weak};

    let weak: Weak<std::sync::Mutex<StagePane>> = Arc::downgrade(stage);
    let undo_weak = weak.clone();
    let undo_fn: UndoFn = Arc::new(move || match undo_weak.upgrade() {
        Some(pane) => {
            pane.lock()
                .unwrap_or_else(|e| e.into_inner())
                .restore(&previous);
            UndoResult::ok()
        }
        None => UndoResult::pane_dropped(),
    });
    let redo_fn: UndoFn = Arc::new(move || match weak.upgrade() {
        Some(pane) => {
            pane.lock()
                .unwrap_or_else(|e| e.into_inner())
                .restore(&next);
            UndoResult::ok()
        }
        None => UndoResult::pane_dropped(),
    });
    bus.push_undo_cross_pane(UndoAction::sync(description, undo_fn, redo_fn));
}
