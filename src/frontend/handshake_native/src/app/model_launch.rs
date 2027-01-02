//! Between the model launch crate and the egui host: the dialog of RUN > Launch Model Session, and its status line.

use std::sync::mpsc;

use egui::accesskit::Role;
use handshake_app_state_model_launch::{Act, Answer, ModelLaunch, Provider};

use super::workspace_folder::name_node;
use super::{centred, HandshakeApp};

pub const MODEL_SESSION_LAUNCH_DIALOG_AUTHOR_ID: &str = "model-session-launch.dialog";
pub const MODEL_SESSION_LAUNCH_PROVIDER_AUTHOR_ID: &str = "model-session-launch.provider";
pub const MODEL_SESSION_LAUNCH_PROVIDER_LOCAL_AUTHOR_ID: &str = "model-session-launch.provider.local";
pub const MODEL_SESSION_LAUNCH_PROVIDER_CLOUD_AUTHOR_ID: &str = "model-session-launch.provider.cloud";
pub const MODEL_SESSION_LAUNCH_FOLDER_AUTHOR_ID: &str = "model-session-launch.folder";
pub const MODEL_SESSION_LAUNCH_MODEL_AUTHOR_ID: &str = "model-session-launch.model";
pub const MODEL_SESSION_LAUNCH_WRAPPER_AUTHOR_ID: &str = "model-session-launch.wrapper";
pub const MODEL_SESSION_LAUNCH_START_AUTHOR_ID: &str = "model-session-launch.start";
pub const MODEL_SESSION_LAUNCH_CANCEL_AUTHOR_ID: &str = "model-session-launch.cancel";
pub const MODEL_SESSION_LAUNCH_INLINE_STATUS_AUTHOR_ID: &str = "model-session-launch.inline-status";
pub const MODEL_SESSION_LAUNCH_STATUS_AUTHOR_ID: &str = "model-session-launch-status";

pub(super) struct ModelLaunchHost {
    pub(super) state: ModelLaunch,
    pub(super) acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for ModelLaunchHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: ModelLaunch::default(), acts: Vec::new(), sender, answers }
    }
}

impl HandshakeApp {
    pub(super) fn open_model_launch(&mut self) -> bool {
        if self.model_launch.state.form.is_some() {
            return true;
        }
        let act = match self.active_workspace_root_text() {
            Ok(folder) => Act::Open {
                workspace: self.active_project_id.clone(),
                folder: handshake_code_editor_files::plain(std::path::Path::new(&folder)),
            },
            Err(error) => {
                let reason = error.to_string();
                self.open_workspace_root_dialog_with_error(Some(error));
                Act::NoFolder { reason }
            }
        };
        self.update_model_launch(vec![act]);
        true
    }

    pub(super) fn drive_model_launch(&mut self, ctx: &egui::Context) {
        self.show_model_launch(ctx);
        let acts = std::mem::take(&mut self.model_launch.acts);
        if !acts.is_empty() {
            ctx.request_repaint();
        }
        let Some(ask) = self.update_model_launch(acts) else { return };
        let (backend, sender, ctx) = (self.loom_backend(), self.model_launch.sender.clone(), ctx.clone());
        self.any_runtime().spawn(async move {
            if sender.send(handshake_backend_model_launch::ask(&backend, ask).await).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    fn update_model_launch(&mut self, acts: Vec<Act>) -> Option<handshake_app_state_model_launch::Ask> {
        let host = &mut self.model_launch;
        host.state.update(acts, host.answers.try_iter().collect())
    }

    fn show_model_launch(&mut self, ctx: &egui::Context) {
        let host = &mut self.model_launch;
        let (can_launch, record, plain) =
            (host.state.can_launch(), host.state.record().unwrap_or_default(), host.state.plain().unwrap_or_default());
        let Some(form) = &mut host.state.form else { return };
        let (mut open, mut close) = (true, false);
        let shown = centred(ctx, egui::Window::new("Launch Model Session"))
            .id(egui::Id::new(MODEL_SESSION_LAUNCH_DIALOG_AUTHOR_ID))
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.horizontal(|ui| {
                    ui.label("Provider");
                    let combo = egui::ComboBox::from_id_salt(MODEL_SESSION_LAUNCH_PROVIDER_AUTHOR_ID)
                        .selected_text(form.provider.label())
                        .show_ui(ui, |ui| {
                            for provider in Provider::ALL {
                                let (author, label) = match provider {
                                    Provider::Local => {
                                        (MODEL_SESSION_LAUNCH_PROVIDER_LOCAL_AUTHOR_ID, "Local model provider")
                                    }
                                    Provider::Cloud => {
                                        (MODEL_SESSION_LAUNCH_PROVIDER_CLOUD_AUTHOR_ID, "Cloud model provider")
                                    }
                                };
                                let row = ui.selectable_value(&mut form.provider, provider, provider.label());
                                name_node(ui.ctx(), row.id, Role::MenuItem, author, label, true);
                            }
                        });
                    let label = format!("Provider {}", form.provider.label());
                    let id = combo.response.id;
                    name_node(ui.ctx(), id, Role::ComboBox, MODEL_SESSION_LAUNCH_PROVIDER_AUTHOR_ID, label, true);
                });
                for (title, value, author, label) in [
                    ("Workspace folder", &mut form.folder, MODEL_SESSION_LAUNCH_FOLDER_AUTHOR_ID, "Workspace folder"),
                    ("Model", &mut form.model, MODEL_SESSION_LAUNCH_MODEL_AUTHOR_ID, "Model id or cloud model name"),
                    ("Wrapper", &mut form.wrapper, MODEL_SESSION_LAUNCH_WRAPPER_AUTHOR_ID, "Wrapper"),
                ] {
                    ui.add_space(6.0);
                    ui.label(title);
                    let field = ui.add(egui::TextEdit::singleline(value).desired_width(400.0));
                    name_node(ui.ctx(), field.id, Role::TextInput, author, label, true);
                    ui.ctx().accesskit_node_builder(field.id, |node| node.add_action(egui::accesskit::Action::SetValue));
                    if let Some(given) = crate::mcp::accesskit_string_set_value(ui, field.id) {
                        *value = given;
                    }
                }
                if form.provider == Provider::Cloud {
                    ui.add_space(6.0);
                    let note = ui.label(
                        "A cloud model started here will stop, because this window cannot ask for your permission. \
                         Use Operator Chat for a cloud model.",
                    );
                    crate::accessibility::emit_interactive_node(ui.ctx(), note.id, "model-session-launch.cloud-note");
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let launch = ui.add_enabled(can_launch, egui::Button::new("Launch"));
                    let author = MODEL_SESSION_LAUNCH_START_AUTHOR_ID;
                    name_node(ui.ctx(), launch.id, Role::Button, author, "Launch model session", can_launch);
                    if launch.clicked() {
                        host.acts.push(Act::Launch { session: uuid::Uuid::new_v4().to_string() });
                    }
                    let cancel = ui.button("Cancel");
                    let author = MODEL_SESSION_LAUNCH_CANCEL_AUTHOR_ID;
                    name_node(ui.ctx(), cancel.id, Role::Button, author, "Cancel model session launch", true);
                    close = cancel.clicked();
                });
                ui.add_space(6.0);
                let status = ui.add(egui::Label::new(plain).wrap());
                let author = MODEL_SESSION_LAUNCH_INLINE_STATUS_AUTHOR_ID;
                name_node(ui.ctx(), status.id, Role::Status, author, record.as_str(), false);
                crate::waiting_items::details_fold(ui, "model-session-launch.details", |ui| {
                    ui.label(&record);
                });
            });
        if let Some(shown) = shown {
            let author = MODEL_SESSION_LAUNCH_DIALOG_AUTHOR_ID;
            name_node(ctx, shown.response.id, Role::Dialog, author, "Launch Model Session", true);
        }
        if close || !open {
            host.acts.push(Act::Close);
        }
    }

    /// The same status in the status bar.
    pub(super) fn show_model_launch_status(&self, ui: &mut egui::Ui) {
        let state = &self.model_launch.state;
        let (Some(record), Some(plain)) = (state.record(), state.plain()) else { return };
        let (text, color) = (format!("Model session: {plain}"), self.current_theme.palette().text_subtle);
        let full = format!("{text}\n{record}");
        let line = crate::top_menu_bar::status_line(ui, &text, &full, color, egui::Sense::hover());
        name_node(ui.ctx(), line.id, Role::Status, MODEL_SESSION_LAUNCH_STATUS_AUTHOR_ID, record, false);
    }
}
