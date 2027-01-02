//! Between the session limit crate and the egui host.

use std::sync::mpsc;
use std::time::Instant;

use handshake_app_state_session_limit::{Act, Answer, Inputs, SessionLimit};

use super::HandshakeApp;

pub(super) struct SessionLimitHost {
    pub(super) state: SessionLimit,
    pub(super) acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for SessionLimitHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: SessionLimit::default(), acts: Vec::new(), sender, answers }
    }
}

impl HandshakeApp {
    pub(super) fn drive_session_limit(&mut self, ctx: &egui::Context) {
        let inputs = Inputs {
            now: Instant::now(),
            shown: self.settings_window.is_open(),
            signed_in: self.local_account.context().is_some_and(|account| account.is_active()),
            settings_busy: self.settings.state.is_document_busy(),
            wished: self.settings.state.current.swarm_model_sessions_max_concurrent,
        };
        let host = &mut self.session_limit;
        let answers = host.answers.try_iter().collect();
        let update = host.state.update(std::mem::take(&mut host.acts), answers, inputs);
        if update.changed {
            ctx.request_repaint();
        }
        if let Some(wake) = update.wake {
            ctx.request_repaint_after(wake);
        }
        let Some(ask) = update.ask else { return };
        let (backend, sender, ctx) = (self.loom_backend(), self.session_limit.sender.clone(), ctx.clone());
        self.any_runtime().spawn(async move {
            if sender.send(handshake_backend_session_limit::ask(&backend, ask).await).is_ok() {
                ctx.request_repaint();
            }
        });
    }
}
