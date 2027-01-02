//! The dialog of FILE > Open Workspace: it binds a folder on disk to the open workspace.

use std::sync::{Arc, Mutex};

use handshake_app_state_model_launch::Act;
use handshake_app_state_workspace::WorkspaceRootError;

use super::{centred, code_explorer_view, HandshakeApp};

pub const WORKSPACE_ROOT_DIALOG_AUTHOR_ID: &str = "workspace-root.dialog";
pub const WORKSPACE_ROOT_PATH_AUTHOR_ID: &str = "workspace-root.path";
pub const WORKSPACE_ROOT_APPLY_AUTHOR_ID: &str = "workspace-root.apply";
pub const WORKSPACE_ROOT_CANCEL_AUTHOR_ID: &str = "workspace-root.cancel";
pub const WORKSPACE_ROOT_STATUS_AUTHOR_ID: &str = "workspace-root.status";
pub const WORKSPACE_ROOT_BROWSE_AUTHOR_ID: &str = "workspace-root.browse";

#[derive(Debug, Clone, Default)]
pub(super) struct WorkspaceFolderDialog {
    workspace_id: String,
    path: String,
    error: Option<String>,
    /// Set while the Windows folder window of "Browse..." is open; it answers with the folder, or with nothing.
    browsing: Option<FolderAnswer>,
}

type FolderAnswer = Arc<Mutex<Option<Option<std::path::PathBuf>>>>;

pub(super) fn name_node(
    ctx: &egui::Context,
    id: egui::Id,
    role: egui::accesskit::Role,
    author_id: &'static str,
    label: impl Into<String>,
    enabled_for_accesskit: bool,
) {
    let label = label.into();
    ctx.accesskit_node_builder(id, |node| {
        node.set_role(role);
        node.set_author_id(author_id.to_owned());
        node.set_label(label.clone());
        if enabled_for_accesskit {
            node.clear_disabled();
        }
    });
}

/// The Windows folder window, on its own thread so that the app keeps drawing while it is open.
fn browse_for_folder(ctx: &egui::Context, start: &str) -> FolderAnswer {
    let slot = FolderAnswer::default();
    let answer = Arc::clone(&slot);
    let ctx = ctx.clone();
    let start = std::path::PathBuf::from(start.trim());
    let spawned = std::thread::Builder::new()
        .name("hs-workspace-folder-dialog".to_owned())
        .spawn(move || {
            let mut window = rfd::FileDialog::new().set_title("Open Workspace Folder");
            if start.is_dir() {
                window = window.set_directory(&start);
            }
            let picked = window.pick_folder();
            if let Ok(mut answer) = answer.lock() {
                *answer = Some(picked);
            }
            ctx.request_repaint();
        });
    if spawned.is_err() {
        if let Ok(mut answer) = slot.lock() {
            *answer = Some(None);
        }
    }
    slot
}

impl HandshakeApp {
    pub(super) fn open_workspace_root_dialog_with_error(&mut self, error: Option<WorkspaceRootError>) -> bool {
        let path = self.workspaces.list
            .workspace_root_text(&self.active_project_id)
            .unwrap_or_default();
        let path = handshake_code_editor_files::plain(std::path::Path::new(&path));
        let workspace = self.active_project_id.as_str();
        let gone = self.workspaces.list.chosen_root(workspace)
            .filter(|_| self.workspaces.list.workspace_root_text(workspace).is_err())
            .map(|folder| Self::folder_gone_text(&folder));
        self.workspace_root_dialog = Some(WorkspaceFolderDialog {
            workspace_id: self.active_project_id.clone(),
            path,
            error: error.map(|error| error.to_string()).or(gone),
            browsing: None,
        });
        true
    }

    pub(super) fn open_workspace_root_dialog(&mut self) -> bool {
        self.open_workspace_root_dialog_with_error(None)
    }

    pub(super) fn drive_workspace_root_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.workspace_root_dialog.take() else {
            return;
        };

        let mut window_open = true;
        let mut apply = false;
        let mut cancel = false;
        let target_workspace_id = dialog.workspace_id.clone();
        let answer = dialog.browsing.as_ref().and_then(|slot| slot.lock().ok().and_then(|mut slot| slot.take()));
        if let Some(picked) = answer {
            dialog.browsing = None;
            if let Some(folder) = picked {
                dialog.path = folder.display().to_string();
                dialog.error = None;
            }
        }
        let shown = centred(ctx, egui::Window::new("Open Workspace Folder"))
            .id(egui::Id::new(WORKSPACE_ROOT_DIALOG_AUTHOR_ID))
            .collapsible(false)
            .resizable(false)
            .default_width(500.0)
            .open(&mut window_open)
            .show(ctx, |ui| {
                ui.set_min_width(460.0);
                ui.label(format!("Workspace: {target_workspace_id}"));
                ui.label(
                    "Enter an existing absolute folder, or choose one with Browse. Handshake stores its canonical path on this open workspace for terminal cwd and model-session folder seeding.",
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let path = ui.add(
                        egui::TextEdit::singleline(&mut dialog.path)
                            .hint_text("Absolute workspace folder")
                            .desired_width(350.0),
                    );
                    name_node(
                        ui.ctx(),
                        path.id,
                        egui::accesskit::Role::TextInput,
                        WORKSPACE_ROOT_PATH_AUTHOR_ID,
                        "Workspace root path",
                        true,
                    );
                    ui.ctx().accesskit_node_builder(path.id, |node| {
                        node.add_action(egui::accesskit::Action::SetValue);
                    });
                    if let Some(value) = crate::mcp::accesskit_string_set_value(ui, path.id) {
                        dialog.path = value;
                    }
                    let idle = dialog.browsing.is_none();
                    let browse = ui.add_enabled(idle, egui::Button::new("Browse..."));
                    name_node(
                        ui.ctx(),
                        browse.id,
                        egui::accesskit::Role::Button,
                        WORKSPACE_ROOT_BROWSE_AUTHOR_ID,
                        "Browse for the workspace folder",
                        idle,
                    );
                    if browse.clicked() {
                        if ui.input(|input| input.has_accesskit_action_request(browse.id, egui::accesskit::Action::Click)) {
                            // That window would take the person's focus, and a model cannot use it.
                            dialog.error = Some(
                                "Browse opens a Windows window for a person. Enter the path in the folder field instead."
                                    .to_owned(),
                            );
                        } else {
                            dialog.browsing = Some(browse_for_folder(ui.ctx(), &dialog.path));
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ready = !dialog.path.trim().is_empty();
                    let apply_response = ui.add_enabled(ready, egui::Button::new("Use Folder"));
                    name_node(
                        ui.ctx(),
                        apply_response.id,
                        egui::accesskit::Role::Button,
                        WORKSPACE_ROOT_APPLY_AUTHOR_ID,
                        "Use workspace folder",
                        ready,
                    );
                    if apply_response.clicked() {
                        apply = true;
                    }
                    let cancel_response = ui.button("Cancel");
                    name_node(
                        ui.ctx(),
                        cancel_response.id,
                        egui::accesskit::Role::Button,
                        WORKSPACE_ROOT_CANCEL_AUTHOR_ID,
                        "Cancel workspace folder binding",
                        true,
                    );
                    if cancel_response.clicked() {
                        cancel = true;
                    }
                });
                if let Some(error) = dialog.error.as_deref() {
                    ui.add_space(6.0);
                    let status = ui.add(egui::Label::new(error).wrap());
                    name_node(
                        ui.ctx(),
                        status.id,
                        egui::accesskit::Role::Status,
                        WORKSPACE_ROOT_STATUS_AUTHOR_ID,
                        error,
                        false,
                    );
                }
            });

        if let Some(inner) = shown {
            name_node(
                ctx,
                inner.response.id,
                egui::accesskit::Role::Dialog,
                WORKSPACE_ROOT_DIALOG_AUTHOR_ID,
                "Open Workspace Folder",
                true,
            );
        }
        if apply {
            let list = &mut self.workspaces.list;
            let bound = list.bind_workspace_root(&target_workspace_id, dialog.path.trim());
            let folder = match bound {
                Ok(()) => list
                    .workspace_root_text(&target_workspace_id)
                    .map(|root| handshake_code_editor_files::plain(std::path::Path::new(&root)))
                    .map_err(|error| error.to_string()),
                Err(error) => {
                    dialog.error = Some(error.to_string());
                    self.workspace_root_dialog = Some(dialog);
                    return ctx.request_repaint();
                }
            };
            match &folder {
                Ok(root) => {
                    // The person who opens a folder also sees its files.
                    if !code_explorer_view::by_model(ctx) {
                        self.open_chosen_folder(ctx, &target_workspace_id, root.clone().into());
                    }
                    window_open = false;
                }
                Err(error) => dialog.error = Some(error.clone()),
            }
            self.terminal_launch_status = Some(match &folder {
                Ok(root) => format!(
                    "Terminal: WorkspaceRootBound workspace_id={target_workspace_id} root={root}; retry terminal launch"
                ),
                Err(error) => format!("Terminal: {error}; choose the folder again"),
            });
            self.model_launch.acts.push(Act::FolderChosen { workspace: target_workspace_id, folder });
            ctx.request_repaint();
        }
        if cancel {
            window_open = false;
        }
        if window_open {
            self.workspace_root_dialog = Some(dialog);
        }
    }

    /// RUN > Open Terminal in Workspace Folder. This window has no terminal; the status line says so.
    pub(super) fn open_workspace_terminal(&mut self) -> bool {
        self.terminal_launch_status = Some(match self.active_workspace_root_text() {
            Ok(folder) => format!("Terminal: not available in this window; requested cwd={folder}"),
            Err(error) => {
                let text = format!("Terminal: {error}; recovery=FILE > Open Workspace… then retry");
                self.open_workspace_root_dialog_with_error(Some(error));
                text
            }
        });
        true
    }
}
