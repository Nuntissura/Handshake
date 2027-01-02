//! Between the flight recorder crate and the egui host.

use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::Instant;

use handshake_app_state_flight_recorder::{Act, Answer, Step};
use handshake_diag_ring::{DiagEventCode, DiagPhase, DiagSeverity};

use super::HandshakeApp;
use crate::editor_pane_factories::SharedPalette;
use crate::flight_recorder_pane::{FlightRecorderPaneMount, FlightRecorderView};

/// The counter under which the diagnostics know the readings of this page.
const DIAGNOSTICS: u64 = 36_001;

pub(super) struct FlightRecorderHost {
    view: Arc<Mutex<FlightRecorderView>>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for FlightRecorderHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { view: Arc::default(), sender, answers }
    }
}

impl FlightRecorderHost {
    pub(super) fn mount(&self, palette: &SharedPalette) -> FlightRecorderPaneMount {
        FlightRecorderPaneMount { view: Arc::clone(&self.view), palette: Arc::clone(palette) }
    }

    pub(super) fn view(&self) -> MutexGuard<'_, FlightRecorderView> {
        self.view.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn open(&self) {
        self.view().acts.push(Act::Open);
    }
}

impl HandshakeApp {
    pub(super) fn drive_flight_recorder(&mut self, ctx: &egui::Context) {
        let host = &self.editor_mounts.secondary.flight_recorder;
        let answers = host.answers.try_iter().collect();
        let update = {
            let mut view = host.view();
            let acts = std::mem::take(&mut view.acts);
            view.state.update(Instant::now(), acts, answers, &self.active_project_id)
        };
        if let Some(ask) = update.ask {
            let (backend, sender, ctx) = (self.loom_backend(), host.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                if sender.send(handshake_backend_flight_recorder::ask(&backend, ask).await).is_ok() {
                    ctx.request_repaint();
                }
            });
        }
        if !update.steps.is_empty() {
            ctx.request_repaint();
        }
        update.steps.into_iter().for_each(record);
    }
}

fn record(step: Step) {
    let (sequence, phase, severity, turn, size) = match step {
        Step::Started { turn } => (1, DiagPhase::Start, DiagSeverity::Info, turn, 0),
        Step::Loaded { turn, count } => (2, DiagPhase::Recovered, DiagSeverity::Info, turn, count),
        Step::Failed { turn, reason_length } => (3, DiagPhase::Degraded, DiagSeverity::Warn, turn, reason_length),
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    crate::diagnostics::record_with(
        DiagEventCode::Other, phase, severity, 0, sequence, DIAGNOSTICS, turn, size as u64, now.as_nanos() as u64,
    );
}
