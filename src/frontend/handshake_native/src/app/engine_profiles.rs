//! Between the engine profiles crate and the egui host.

use std::sync::mpsc;
use std::time::Instant;

use handshake_app_state_engine_profiles::{Act, Answer, EngineProfiles, Event, Inputs, Scope};

use super::HandshakeApp;
use crate::diagnostics::gui_events::{
    record_gui_observation, GuiDiagnosticOperation as Operation, GuiDiagnosticPhase as Phase,
};

pub(super) struct EngineProfilesHost {
    pub(super) state: EngineProfiles,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for EngineProfilesHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: EngineProfiles::default(), sender, answers }
    }
}

impl HandshakeApp {
    pub(super) fn drive_engine_profiles(&mut self, ctx: &egui::Context) {
        let answers: Vec<_> = self.engine_profiles.answers.try_iter().collect();
        if self.update_engine_profiles(Vec::new(), answers) {
            ctx.request_repaint();
        }
    }

    /// Whether something changed on the screen.
    pub(super) fn update_engine_profiles(&mut self, acts: Vec<Act>, answers: Vec<Answer>) -> bool {
        let account = self.local_account.context().filter(|account| account.is_active()).cloned();
        let inputs = Inputs {
            now: Instant::now(),
            open: self.settings_window.is_open().then_some(self.settings_window.opened()),
            page: self.settings_pages.shows_engine_profiles(),
            scope: account.as_ref().map(|account| Scope {
                account: account.account_id.clone(),
                principal: account.principal_id.clone(),
                session: account.session_id.clone(),
                access_space: account.access_space_id.clone(),
                workspace: self.active_project_id.clone(),
            }),
        };
        let update = self.engine_profiles.state.update(acts, answers, inputs);
        for ask in update.asks {
            let (backend, sender, ctx) =
                (self.loom_backend(), self.engine_profiles.sender.clone(), self.frame_ctx.clone());
            self.any_runtime().spawn(async move {
                let answer = handshake_backend_engine_profiles::ask(&backend, ask).await;
                if let (Ok(()), Some(ctx)) = (sender.send(answer), ctx) {
                    ctx.request_repaint();
                }
            });
        }
        for event in update.events {
            let (operation, phase) = match event {
                Event::ListAsked => (Operation::EngineProfileRefresh, Phase::Pending),
                Event::ChangeAsked => (Operation::EngineProfileMutation, Phase::Pending),
                Event::Done => (Operation::SettingsOutcome, Phase::Completed),
                Event::Failed => (Operation::SettingsOutcome, Phase::Failed),
                Event::Stale => (Operation::SettingsOutcome, Phase::Stale),
            };
            record_gui_observation(operation, phase);
        }
        if let (true, Some(chat), Some(account)) = (update.stored, &self.operator_chat_inventory_refresh, &account) {
            chat.refresh(&self.active_project_id, account);
        }
        if let (Some(wake), Some(ctx)) = (update.wake, &self.frame_ctx) {
            ctx.request_repaint_after(wake);
        }
        update.changed
    }
}
