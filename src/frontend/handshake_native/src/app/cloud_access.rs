//! Between the cloud access crate and the egui host.

use std::sync::mpsc;
use std::time::Instant;

use handshake_app_state_cloud_access::{login, providers, CloudAccess};
use handshake_backend_cloud_access::{ask_login, ask_providers};

use super::HandshakeApp;
use crate::settings_dialog as dialog;

enum Delivery {
    Providers(providers::Answer),
    Login(login::Answer),
}

/// Belongs to one sign-in. Another one gets a new host, so that no answer of the earlier one arrives.
pub(super) struct CloudAccessHost {
    pub(super) state: CloudAccess,
    sender: mpsc::Sender<Delivery>,
    answers: mpsc::Receiver<Delivery>,
}

impl Default for CloudAccessHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: CloudAccess::default(), sender, answers }
    }
}

impl HandshakeApp {
    /// Also wipes what egui itself remembers of the fields.
    pub(super) fn clear_cloud_typed(&mut self) {
        let ctx = [&self.settings_effect_context, &self.settings_detached_context, &self.frame_ctx];
        match ctx.into_iter().flatten().next() {
            Some(ctx) => dialog::clear_cloud_key_state(ctx, &mut self.cloud.state),
            None => self.cloud.state.clear_typed(),
        }
    }

    pub(super) fn reset_cloud_access(&mut self) {
        self.clear_cloud_typed();
        self.cloud = CloudAccessHost::default();
        if self.settings_window.is_open() {
            self.update_cloud_providers(vec![providers::Act::Refresh], Vec::new());
        }
    }

    /// The settings open, close or move to another window.
    pub(super) fn cloud_settings_moved(&mut self) {
        self.clear_cloud_typed();
        self.update_cloud_login(vec![login::Act::SettingsMoved], Vec::new());
        self.update_cloud_providers(vec![providers::Act::Refresh], Vec::new());
    }

    /// Whether the change is on its way.
    pub(super) fn change_cloud_key(&mut self, act: providers::Act) -> bool {
        let accepted = self.update_cloud_providers(vec![act], Vec::new());
        self.clear_cloud_typed();
        accepted
    }

    /// Whether the act was taken up.
    pub(super) fn act_on_cloud_login(&mut self, act: login::Act) -> bool {
        let accepted = self.update_cloud_login(vec![act], Vec::new());
        self.clear_cloud_typed();
        accepted
    }

    pub(super) fn drive_cloud_access(&mut self, ctx: &egui::Context) {
        let (mut listed, mut logged) = (Vec::new(), Vec::new());
        for delivery in self.cloud.answers.try_iter() {
            match delivery {
                Delivery::Providers(answer) => listed.push(answer),
                Delivery::Login(answer) => logged.push(answer),
            }
        }
        if !(listed.is_empty() && logged.is_empty()) {
            ctx.request_repaint();
        }
        self.update_cloud_login(Vec::new(), logged);
        self.update_cloud_providers(Vec::new(), listed);
    }

    fn update_cloud_providers(&mut self, acts: Vec<providers::Act>, answers: Vec<providers::Answer>) -> bool {
        let inputs = providers::Inputs { shown: self.settings_window.is_open(), signed_in: self.cloud_signed_in() };
        let update = self.cloud.state.providers.update(acts, answers, inputs);
        for ask in update.asks {
            self.send_cloud(|backend| async move { Delivery::Providers(ask_providers(&backend, ask).await) });
        }
        update.accepted.iter().all(|accepted| *accepted)
    }

    fn update_cloud_login(&mut self, acts: Vec<login::Act>, answers: Vec<login::Answer>) -> bool {
        let signed_in = self.cloud_signed_in();
        let CloudAccess { providers, login } = &mut self.cloud.state;
        let inputs =
            login::Inputs { now: Instant::now(), shown: self.settings_window.is_open(), signed_in, rows: providers.logins() };
        let update = login.update(acts, answers, inputs);
        for ask in update.asks {
            self.send_cloud(|backend| async move { Delivery::Login(ask_login(&backend, ask).await) });
        }
        if let (Some(wake), Some(ctx)) = (update.wake, &self.frame_ctx) {
            ctx.request_repaint_after(wake);
        }
        if update.ended {
            self.update_cloud_providers(vec![providers::Act::Refresh], Vec::new());
        }
        update.accepted.iter().all(|accepted| *accepted)
    }

    fn cloud_signed_in(&self) -> bool {
        self.local_account.context().is_some_and(|account| account.is_active())
    }

    fn send_cloud<F>(&self, ask: impl FnOnce(handshake_backend_loom::LoomBackend) -> F)
    where
        F: std::future::Future<Output = Delivery> + Send + 'static,
    {
        let (answer, sender, ctx) = (ask(self.loom_backend()), self.cloud.sender.clone(), self.frame_ctx.clone());
        self.any_runtime().spawn(async move {
            if sender.send(answer.await).is_ok() {
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            }
        });
    }

    pub(super) fn ack_settings_action(&self, author: &str) {
        if let Some(ctx) = self.settings_effect_context.as_ref().or(self.frame_ctx.as_ref()) {
            crate::mcp::argus::acknowledge_action_effect(ctx, author);
        }
    }

    /// For a click whose effect takes its own button away.
    pub(super) fn ack_settings_transition(&self, author: &str) {
        if let Some(ctx) = self.settings_effect_context.as_ref().or(self.frame_ctx.as_ref()) {
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, author);
        }
    }
}
