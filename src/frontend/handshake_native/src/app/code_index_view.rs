//! Between the code index crate and the egui host: "Index this folder", and the question before another index goes.

use std::path::PathBuf;
use std::sync::mpsc;

use handshake_app_state_code_index::{Act, Answer, CodeIndex, Inputs, NO_INDEX_NOTE};
use handshake_code_editor_files::plain;

use super::code_explorer_view::by_model;
use super::code_files_view::named_button;
use super::*;
use crate::code_explorer::{NOTHING_FOUND_FLAG, NO_INDEX_FLAG};

pub(super) struct CodeIndexHost {
    pub(super) state: CodeIndex,
    acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for CodeIndexHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: CodeIndex::default(), acts: Vec::new(), sender, answers }
    }
}

impl HandshakeApp {
    pub(super) fn start_code_index(&mut self, ctx: &egui::Context, folder: PathBuf) {
        self.code_files.index.acts.push(Act::Index(plain(&folder).into()));
        ctx.request_repaint();
    }

    pub(super) fn stop_code_index(&mut self) {
        self.code_files.index.acts.push(Act::Stop);
    }

    pub(super) fn drive_code_index(&mut self, ctx: &egui::Context) {
        self.ask_before_replacing_index(ctx);
        let code_is_open =
            !self.code_files.baselines.is_empty() || self.code_files.explorer.has_folder(&self.active_project_id);
        let signed_in = self.local_account.context().is_some_and(|account| account.is_active());
        let inputs = Inputs {
            workspace: &self.active_project_id,
            wants_to_know: code_is_open && signed_in && self.workspace_is_open(),
        };
        let host = &mut self.code_files.index;
        let answers = host.answers.try_iter().collect();
        let update = host.state.update(Instant::now(), std::mem::take(&mut host.acts), answers, &inputs);
        let sender = host.sender.clone();
        for ask in update.asks {
            let (backend, sender, ctx) = (self.loom_backend(), sender.clone(), ctx.clone());
            let session = crate::rich_editor::save::save_manager::new_session_run_id();
            self.any_runtime().spawn(async move {
                if sender.send(handshake_backend_code_index::ask(&backend, &session, ask).await).is_ok() {
                    ctx.request_repaint();
                }
            });
        }
        if update.says.is_some() {
            self.quick_switcher_nav_status = update.says;
        }
        if update.changed {
            ctx.request_repaint();
        }
        if let Some(wake) = update.wake {
            ctx.request_repaint_after(wake);
        }

        let absent = self.code_files.index.state.is_absent(&self.active_project_id);
        let nothing_found = ctx.data_mut(|data| {
            data.insert_temp(egui::Id::new(NO_INDEX_FLAG), absent);
            data.remove_temp::<bool>(egui::Id::new(NOTHING_FOUND_FLAG)).unwrap_or(false)
        });
        if nothing_found && absent {
            self.quick_switcher_nav_status = Some(format!("No references found. {NO_INDEX_NOTE}"));
        }
    }

    /// A workspace keeps one code folder, so indexing another one is asked first.
    fn ask_before_replacing_index(&mut self, ctx: &egui::Context) {
        let Some(question) = self.code_files.index.state.question(&self.active_project_id) else { return };
        let message = format!(
            "This workspace has the code index of {}.\nA workspace keeps one code folder. Indexing {} marks the \
             other folder's files as out of date, and a file with the same path inside the folder replaces its \
             entry. Index this folder?",
            question.other,
            question.folder.display()
        );
        let id = egui::Id::new("code-index-dialog");
        let mut confirm = false;
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        centred(ctx, egui::Window::new("Index another folder?"))
            .id(id)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.ctx().accesskit_node_builder(id, |node| {
                    node.set_role(egui::accesskit::Role::Dialog);
                    node.set_author_id("code-index.dialog".to_owned());
                    node.set_value(message.clone());
                });
                ui.label(&message);
                ui.horizontal(|ui| {
                    confirm = named_button(ui, true, "Index this folder", "code-index.confirm").clicked();
                    cancel |= named_button(ui, true, "Cancel", "code-index.cancel").clicked();
                });
            });
        if confirm && by_model(ctx) {
            self.quick_switcher_nav_status =
                Some("Only the person at this computer replaces a code index.".to_owned());
        } else if confirm || cancel {
            self.code_files.index.acts.push(Act::Replace(confirm));
        }
    }
}
