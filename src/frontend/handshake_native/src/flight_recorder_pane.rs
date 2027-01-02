//! The flight recorder page: the editor and memory events of the workspace, and the events that this
//! window could not send. What to read and when is decided in `handshake_app_state_flight_recorder`.

use std::sync::{Arc, Mutex};

use egui::accesskit;
use handshake_app_state_flight_recorder::{Act, Button, Event, Events, FlightRecorder, Shown, CHANNEL};

use crate::editor_pane_factories::SharedPalette;
use crate::event_emitter::{EmitErrorEntry, ErrorRing};
use crate::pane_registry::{PaneFactory, PaneRenderContext, PaneType};
use crate::theme::HsPalette;

pub const FLIGHT_RECORDER_PANE_AUTHOR_ID: &str = handshake_app_state_operations::flight_recorder_open::PANE_AUTHOR_ID;
pub const FLIGHT_RECORDER_REFRESH_AUTHOR_ID: &str = handshake_app_state_flight_recorder::REFRESH_AUTHOR_ID;
pub const FLIGHT_RECORDER_RETRY_AUTHOR_ID: &str = handshake_app_state_flight_recorder::RETRY_AUTHOR_ID;
pub const FLIGHT_RECORDER_ACTION_COMPLETION_AUTHOR_ID: &str = CHANNEL.observer;
pub const FLIGHT_RECORDER_LOAD_FAILURE_AUTHOR_ID: &str = "flight-recorder.load-failure";
pub const FLIGHT_RECORDER_LOADING_STATUS_AUTHOR_ID: &str = "flight-recorder.loading-status";
pub const FLIGHT_RECORDER_QUARANTINE_STATUS_AUTHOR_ID: &str = "flight-recorder.quarantine-status";
pub const FLIGHT_RECORDER_ERROR_RING_AUTHOR_ID: &str = "flight-recorder.error-ring";
const ERROR_ROW_AUTHOR_PREFIX: &str = "flight-recorder.emit-error-";
const EVENT_ROW_AUTHOR_PREFIX: &str = "fr-event-";

/// What the page and the window share.
#[derive(Default)]
pub struct FlightRecorderView {
    pub state: FlightRecorder,
    pub acts: Vec<Act>,
    /// The events that this window could not send.
    pub unsent: ErrorRing,
}

pub struct FlightRecorderPaneMount {
    pub view: Arc<Mutex<FlightRecorderView>>,
    pub palette: SharedPalette,
}

impl PaneFactory for FlightRecorderPaneMount {
    fn pane_type(&self) -> PaneType {
        PaneType::FlightRecorder
    }

    fn render(&self, ui: &mut egui::Ui, _ctx: &PaneRenderContext) {
        let palette = self.palette.lock().unwrap_or_else(|error| error.into_inner()).clone();
        self.view.lock().unwrap_or_else(|error| error.into_inner()).show(ui, &palette);
    }

    fn accesskit_role(&self) -> accesskit::Role {
        accesskit::Role::Region
    }
}

impl FlightRecorderView {
    fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        self.acts.push(Act::Show);
        let page = ui.scope(|ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Flight Recorder — Native Editor + FEMS Events").color(palette.text));
                self.button(ui, Button::Refresh, "Refresh");
            });
            match self.state.shown() {
                Shown::Nothing => {
                    ui.label(egui::RichText::new("No load requested.").color(palette.text_subtle));
                }
                Shown::Loading => {
                    let line = ui.label(egui::RichText::new("Loading…").color(palette.text_subtle));
                    let value = serde_json::json!({
                        "state": "loading",
                        "active_request_generation": self.state.turn(),
                    });
                    status(ui, line.id, FLIGHT_RECORDER_LOADING_STATUS_AUTHOR_ID, "Flight Recorder loading", value.to_string());
                }
                Shown::Events(events) => show_events(ui, palette, events),
                Shown::Failed(reason) => {
                    let line = ui.label(egui::RichText::new(format!("Load failed: {reason}")).color(palette.error_text));
                    status(ui, line.id, FLIGHT_RECORDER_LOAD_FAILURE_AUTHOR_ID, "Flight Recorder load failure", reason.clone());
                }
            }
            if self.state.offers_retry() {
                self.button(ui, Button::Retry, "Retry");
            }
            if let Some(value) = self.state.observer_value() {
                // Its id is fixed: one from the layout would change when the list replaces the loading line.
                let id = egui::Id::new(CHANNEL.observer);
                let place = egui::Rect::from_min_size(ui.next_widget_position(), egui::Vec2::ZERO);
                // egui must know the id first, else the node has no parent in the tree.
                ui.interact(place, id, egui::Sense::hover());
                status(ui, id, CHANNEL.observer, CHANNEL.label, value);
            }
            show_unsent(ui, palette, &self.unsent.entries());
        });
        crate::accessibility::emit_pane_node(
            ui.ctx(),
            page.response.id,
            FLIGHT_RECORDER_PANE_AUTHOR_ID,
            accesskit::Role::Region,
            "Flight Recorder native editor and FEMS events",
        );
    }

    fn button(&mut self, ui: &mut egui::Ui, button: Button, label: &str) {
        let response = ui.button(label);
        crate::accessibility::emit_interactive_node(ui.ctx(), response.id, button.author_id());
        if let Some(value) = self.state.declaration(button) {
            ui.ctx().accesskit_node_builder(response.id, |node| node.set_value(value));
        }
        if response.clicked() {
            self.acts.push(Act::Press(button));
        }
    }
}

fn show_events(ui: &mut egui::Ui, palette: &HsPalette, events: &Events) {
    if events.shown.is_empty() {
        let text = match events.damaged.len() {
            0 => "No native editor or FEMS events yet.".to_owned(),
            count => format!("No valid native editor or FEMS events. Rejected {count} malformed row(s)."),
        };
        ui.label(egui::RichText::new(text).color(palette.text_subtle));
    }
    for event in &events.shown {
        show_event(ui, palette, event);
    }
    if !events.damaged.is_empty() {
        let text = format!(
            "Rejected {} malformed Flight Recorder row(s): {}",
            events.damaged.len(),
            events.damaged.join("; ")
        );
        let line = ui.label(egui::RichText::new(&text).color(palette.error_text));
        status(ui, line.id, FLIGHT_RECORDER_QUARANTINE_STATUS_AUTHOR_ID, "Flight Recorder quarantined rows", text);
    }
}

fn show_event(ui: &mut egui::Ui, palette: &HsPalette, event: &Event) {
    let code = event.code.map(|code| format!("{code} ")).unwrap_or_default();
    let text = format!("{code}{}  ·  {}  ·  {}", event.action, event.actor, event.time);
    let line = ui.label(egui::RichText::new(&text).color(palette.text));
    let id = event.id.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
    ui.ctx().accesskit_node_builder(line.id, |node| {
        node.set_role(accesskit::Role::ListItem);
        node.set_author_id(format!("{EVENT_ROW_AUTHOR_PREFIX}{id}"));
        node.set_label(format!("Flight recorder event {}", event.action));
        node.set_value(text);
    });
}

fn show_unsent(ui: &mut egui::Ui, palette: &HsPalette, entries: &[EmitErrorEntry]) {
    if entries.is_empty() {
        return;
    }
    let text = format!("Emit failures ({}):", entries.len());
    let heading = ui.label(egui::RichText::new(&text).color(palette.text_subtle));
    status(ui, heading.id, FLIGHT_RECORDER_ERROR_RING_AUTHOR_ID, "Flight Recorder emit failures", text);
    for (index, EmitErrorEntry { action, error }) in entries.iter().enumerate() {
        let text = format!("{action}: {error}");
        let line = ui.label(egui::RichText::new(format!("  {text}")).color(palette.error_text));
        ui.ctx().accesskit_node_builder(line.id, |node| {
            node.set_role(accesskit::Role::ListItem);
            node.set_author_id(format!("{ERROR_ROW_AUTHOR_PREFIX}{index}"));
            node.set_label(format!("Flight Recorder emit failure {index}"));
            node.set_value(text);
        });
    }
}

fn status(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str, value: String) {
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_role(accesskit::Role::Status);
        node.set_author_id(author_id.to_owned());
        node.set_label(label.to_owned());
        node.set_value(value);
    });
}
