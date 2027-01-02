//! Between the rename crate and the egui host: the dialog, and the tree that shows the titles.

use std::sync::mpsc;

use handshake_app_state_rename::{Act, Answer, Ask, Rename};

use super::HandshakeApp;
use crate::context_menu_surfaces::EXPLORER_RENAME_INPUT_AUTHOR_ID;

pub(super) struct RenameHost {
    state: Rename,
    pub(super) acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for RenameHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: Rename::default(), acts: Vec::new(), sender, answers }
    }
}

impl HandshakeApp {
    pub(super) fn drive_rename(&mut self, ctx: &egui::Context) {
        let answers: Vec<Answer> = self.rename.answers.try_iter().collect();
        let tree = &mut self.left_rail.project_tree;
        for answer in &answers {
            if tree.cabinet_accepts_rename_delivery(answer.number, &answer.key) {
                tree.cabinet_rename_terminal(answer.number, answer.result.clone());
            }
        }
        self.show_rename(ctx);
        let host = &mut self.rename;
        let update = host.state.update(std::mem::take(&mut host.acts), &answers);
        if update.reload {
            let runtime = self.any_runtime();
            self.left_rail.project_tree.retry(&runtime);
            ctx.request_repaint();
        }
        if let Some(ask) = update.ask {
            self.send_rename(ctx, ask);
        }
    }

    fn show_rename(&mut self, ctx: &egui::Context) {
        let error_color = self.current_theme.palette().error_text;
        let host = &mut self.rename;
        let Some(form) = &mut host.state.form else { return };
        let sending = form.is_sending();
        egui::Window::new("Rename")
            .id(egui::Id::new("explorer-rename-dialog"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label("New title:");
                let field = egui::TextEdit::singleline(&mut form.title)
                    .id(egui::Id::new("explorer-rename-field"))
                    .desired_width(240.0);
                let mut edit = ui.add_enabled(!sending, field);
                crate::mcp::accesskit_text_field(ui, &mut edit, &mut form.title);
                ui.ctx().accesskit_node_builder(edit.id, |node| {
                    node.set_role(egui::accesskit::Role::TextInput);
                    node.set_author_id(EXPLORER_RENAME_INPUT_AUTHOR_ID.to_owned());
                    node.set_label("Explorer rename title".to_owned());
                });
                let entered = !sending && edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if let Some(error) = &form.error {
                    ui.colored_label(error_color, format!("Rename failed: {error}"));
                } else if sending {
                    ui.label("Renaming…");
                }
                ui.horizontal(|ui| {
                    if ui.add_enabled(!sending, egui::Button::new("Rename")).clicked() || entered {
                        host.acts.push(Act::Confirm);
                    }
                    if ui.button("Cancel").clicked() {
                        host.acts.push(Act::Cancel);
                    }
                });
            });
    }

    fn send_rename(&mut self, ctx: &egui::Context, ask: Ask) {
        let (sender, ctx) = (self.rename.sender.clone(), ctx.clone());
        let (number, key) = (ask.number, ask.target.key());
        let tree = &mut self.left_rail.project_tree;
        let ready = tree.cabinet_prepare_rename(&key, &ask.title, number);
        let workspace = ready.and_then(|()| match tree.workspace_id() {
            Some(workspace) => Ok(workspace.to_owned()),
            None => Err("Rename unavailable (no workspace)".to_owned()),
        });
        let workspace = match workspace {
            Ok(workspace) => workspace,
            Err(error) => {
                tree.cabinet_rename_unstarted(number, error.clone());
                let _ = sender.send(Answer { number, key, result: Err(error) });
                return ctx.request_repaint();
            }
        };
        let backend = self.loom_backend();
        let run = crate::rich_editor::save::save_manager::new_session_run_id();
        self.any_runtime().spawn(async move {
            if sender.send(handshake_backend_rename::ask(&backend, &workspace, &run, ask).await).is_ok() {
                ctx.request_repaint();
            }
        });
    }
}
