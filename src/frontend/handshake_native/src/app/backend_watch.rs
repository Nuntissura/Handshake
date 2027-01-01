//! Between the watch over the backend and the egui host: asks the question, and tells the app when the backend goes away
//! or comes back.

use std::sync::mpsc;
use std::time::Instant;

use handshake_app_state_background::{BackendReach, Edge, HealthInfo};
use tokio::task::JoinHandle;

use super::HandshakeApp;

type HealthAnswer = Result<HealthInfo, String>;

pub(super) struct BackendWatch {
    pub(super) state: BackendReach,
    address: String,
    sender: mpsc::Sender<HealthAnswer>,
    answers: mpsc::Receiver<HealthAnswer>,
    pub(super) task: Option<JoinHandle<()>>,
}

impl BackendWatch {
    pub(super) fn new(address: &str) -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: BackendReach::default(), address: address.to_owned(), sender, answers, task: None }
    }
}

impl HandshakeApp {
    pub(super) fn drive_backend_watch(&mut self, ctx: &egui::Context) {
        let answer = self.backend.answers.try_iter().last();
        let update = self.backend.state.update(Instant::now(), self.runtime_handle.is_some(), answer);
        match update.edge {
            Some(Edge::Lost) => self.backend_went_away(),
            Some(Edge::Back) => self.backend_came_back(),
            None => {}
        }
        if update.answered {
            self.local_account.sign_in.ask_setup_once();
        }
        if let (true, Some(runtime)) = (update.ask, &self.runtime_handle) {
            let (address, sender, ctx) = (self.backend.address.clone(), self.backend.sender.clone(), ctx.clone());
            let operation = crate::diagnostics::register_backend_operation();
            self.backend.task = Some(runtime.spawn(async move {
                let answer = handshake_backend_health::ask(&address).await;
                operation.complete();
                let _ = sender.send(answer);
                ctx.request_repaint();
            }));
        }
        if let Some(wake) = update.wake {
            ctx.request_repaint_after(wake.after);
        }
    }

    fn backend_came_back(&mut self) {
        self.workspaces.editor = None;
        self.retry_waiting_saves();
        self.record_backend_event(false);
        tracing::info!("the backend answers again");
    }

    fn backend_went_away(&mut self) {
        let was_open = self.workspace_is_open();
        self.workspaces.opening.backend_lost();
        // Only the text in this window stays. Nothing may be done in the workspace.
        if was_open {
            self.workspaces.editor = self.retain_disconnected_editor();
        }
        self.close_workspace_readback();
        self.record_backend_event(true);
        tracing::warn!("the backend does not answer");
    }

    /// One typed entry in the diagnostics ring. It names the port and holds no text.
    fn record_backend_event(&self, down: bool) {
        use handshake_diag_ring::{DiagEventCode, DiagPhase, DiagSeverity};
        let port = reqwest::Url::parse(&self.backend.address).ok().and_then(|url| url.port_or_known_default());
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        let (code, phase, severity) = if down {
            (DiagEventCode::BackendUnreachable, DiagPhase::Degraded, DiagSeverity::Error)
        } else {
            (DiagEventCode::BackendRecovered, DiagPhase::Recovered, DiagSeverity::Info)
        };
        crate::diagnostics::record_with(code, phase, severity, 0, 0, port.map_or(0, u64::from), 0, 0, now_nanos);
    }

    pub fn backend_is_down(&self) -> bool {
        self.backend.state.is_down()
    }

    /// The text of the status line, which its AccessKit node carries too.
    pub(super) fn backend_status_text(&self) -> String {
        let text = self.backend.state.line();
        match crate::diagnostics::active_stalled_operation_count() {
            0 => text,
            stalled => format!("{text} | Stalled ops: {stalled}"),
        }
    }
}
