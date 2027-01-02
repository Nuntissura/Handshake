//! Between the settings crate and the egui host: sends its requests, and shows in the app what came in.

use std::sync::mpsc;
use std::time::Instant;

use handshake_app_state_settings::model::SettingsViewMode;
use handshake_app_state_settings::preferences::{PreferenceWriteKind, PREF_EDITOR_KEYBINDING_OVERRIDES};
use handshake_app_state_settings::{preferences::keybinding_overrides_value, Answer, NotStored, Notice, Settings};
use handshake_backend_settings::SettingsBackend;
use tokio::task::JoinHandle;

use super::{wait_for_all, HandshakeApp, PaneType, ViewMode};

enum Delivery {
    Answer(Answer),
    NotStored(NotStored),
}

/// The settings of the open workspace, with their way to the backend.
pub(super) struct SettingsHost {
    pub(super) state: Settings,
    backend: SettingsBackend,
    sender: mpsc::Sender<Delivery>,
    deliveries: mpsc::Receiver<Delivery>,
    /// The requests on their way. They end by themselves; the app waits for them before its runtime goes.
    pub(super) tasks: Vec<JoinHandle<()>>,
}

impl SettingsHost {
    pub(super) fn new(backend: SettingsBackend) -> Self {
        let (sender, deliveries) = mpsc::channel();
        Self { state: Settings::default(), backend, sender, deliveries, tasks: Vec::new() }
    }
}

impl HandshakeApp {
    /// Runs every frame, also with the Settings window closed: what the person changed there still has to go out.
    pub(super) fn drive_settings_saving(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let mut answers = Vec::new();
        while let Ok(delivery) = self.settings.deliveries.try_recv() {
            match delivery {
                Delivery::Answer(answer) => answers.push(answer),
                Delivery::NotStored(not_stored) => self.settings.state.not_stored(now, not_stored),
            }
        }
        let runtime = self.runtime_handle.clone();
        let update = self.settings.state.update(now, &self.active_project_id, runtime.is_some(), answers);
        for notice in &update.notices {
            self.take_over_settings(*notice);
        }
        self.settings.tasks.retain(|task| !task.is_finished());
        for request in update.requests {
            let Some(runtime) = &runtime else { break };
            let (backend, sender, ctx) = (self.settings.backend.clone(), self.settings.sender.clone(), ctx.clone());
            self.settings.tasks.push(runtime.spawn(async move {
                let _ = sender.send(Delivery::Answer(backend.run(request).await));
                ctx.request_repaint();
            }));
        }
        if !update.notices.is_empty() {
            ctx.request_repaint();
        }
        if let Some(wake) = update.wake {
            ctx.request_repaint_after(wake.after);
        }
    }

    fn take_over_settings(&mut self, notice: Notice) {
        match notice {
            Notice::Opened => {
                let base = self.rich_doc_base_url.clone();
                self.refresh_mcp_durability_binding(&base);
                self.swarm_concurrency_epoch = self.swarm_concurrency_epoch.wrapping_add(1);
                self.swarm_concurrency_pending = None;
                self.swarm_model_sessions = Default::default();
            }
            Notice::Loaded => {
                let settings = &self.settings.state.current;
                self.view_mode = match settings.view_mode {
                    SettingsViewMode::Nsfw => ViewMode::Nsfw,
                    SettingsViewMode::Sfw => ViewMode::Sfw,
                };
                if self.launch_pages.is_none() {
                    let pages = [
                        (settings.swarm_board_default_open, PaneType::Swarm),
                        (settings.swarm_lane_diagnostics_default_open, PaneType::SwarmLaneDiagnostics),
                        (settings.operator_chat_default_open, PaneType::OperatorChatLaunch),
                    ];
                    let pages = pages.into_iter().filter_map(|(open, page)| open.then_some(page)).collect();
                    self.launch_pages = Some((self.active_project_id.clone(), pages));
                }
            }
            Notice::PreferencesRead => {}
        }
        if notice != Notice::PreferencesRead {
            self.swarm_concurrency_refresh_pending = true;
            self.pending_theme_change = Some(self.settings.state.current.theme.into());
        }
        self.sync_editor_prefs_to_panel();
        self.sync_editor_keymap_to_panel();
    }

    /// Store the key bindings of the editors, which are one preference.
    pub(super) fn write_editor_keybindings(&mut self) {
        let value = keybinding_overrides_value(&self.settings.state.current);
        let preference_id = PREF_EDITOR_KEYBINDING_OVERRIDES.to_owned();
        self.settings.state.write(PreferenceWriteKind::Set { preference_id, value });
    }

    /// Try again now what waits for a later try: the backend answers again.
    pub(super) fn retry_waiting_saves(&mut self) {
        self.settings.state.backend_is_back(Instant::now());
        // A layout that was refused meanwhile is not sent again until something marks it changed.
        if self.layout.state.save_failed() {
            self.signal_layout_changed();
        }
    }

    /// Send the settings, editor preferences and canvas views that are still on their way, without waiting for another
    /// frame. The backend takes them only while their workspace is open and the person is signed in. The task ends with
    /// the answers.
    pub(super) fn send_waiting_choices(&mut self) -> Option<JoinHandle<()>> {
        let runtime = self.runtime_handle.clone()?;
        // What is under way already goes first: a settings save builds on the one before it.
        let mut under_way = std::mem::take(&mut self.settings.tasks);
        under_way.retain(|task| !task.is_finished());
        under_way.append(&mut self.editor_mounts.secondary.canvas.sends);
        let waiting = self.settings.state.take_waiting();
        if under_way.is_empty() && waiting.is_empty() {
            return None;
        }
        let (backend, sender) = (self.settings.backend.clone(), self.settings.sender.clone());
        Some(runtime.spawn(async move {
            wait_for_all(under_way).await;
            let not_stored = backend.store(waiting).await;
            if !(not_stored.workspaces.is_empty() && not_stored.preferences.is_empty()) {
                tracing::warn!(
                    settings = not_stored.workspaces.len(),
                    preferences = not_stored.preferences.len(),
                    "the last settings were not stored"
                );
                let _ = sender.send(Delivery::NotStored(not_stored));
            }
        }))
    }
}
