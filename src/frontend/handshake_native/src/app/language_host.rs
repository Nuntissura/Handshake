//! The language servers of the open code documents, the question whether a folder is trusted, and edits over several
//! files. What happens is decided in `handshake_app_state_language_host`; here are the tabs and the windows.

use std::path::{Path, PathBuf};

use handshake_app_state_language_host::{By, Document, Editor, Health, LanguageHost, TrustedFolders};
use handshake_code_editor_files as documents;

use super::code_explorer_view::{asked_now, by_model};
use super::code_files_view::{is_dirty, named_button};
use super::*;

pub const LANGUAGE_STATUS_AUTHOR_ID: &str = "code-editor.lsp-status";

/// The code documents in open tabs.
struct Tabs {
    open: Vec<(String, Arc<CodeEditorPanel>)>,
    moved: Vec<(PathBuf, Option<PathBuf>)>,
}

impl Tabs {
    fn panel(&self, id: &str) -> Option<&Arc<CodeEditorPanel>> {
        self.open.iter().find(|(open, _)| open == id).map(|(_, panel)| panel)
    }
}

fn language_of(panel: &CodeEditorPanel) -> String {
    panel.resolved_language().detected.as_str().to_owned()
}

impl Editor for Tabs {
    fn documents(&self) -> Vec<Document> {
        let document = |(id, panel): &(String, Arc<CodeEditorPanel>)| Document {
            id: id.clone(),
            language: language_of(panel),
            file: panel.file_path(),
            version: panel.buffer_version(),
        };
        self.open.iter().map(document).collect()
    }

    fn uri(&self, id: &str) -> Option<String> {
        self.panel(id)?.format_uri()
    }

    fn text(&self, id: &str) -> String {
        self.panel(id).map(|panel| panel.buffer().to_string()).unwrap_or_default()
    }

    fn is_unsaved(&self, id: &str) -> bool {
        self.panel(id).is_some_and(|panel| is_dirty(panel))
    }

    fn put_text(&mut self, id: &str, before: &str, after: &str, label: &str) -> bool {
        self.panel(id).is_some_and(|panel| panel.put_text_if(before, after, label))
    }

    fn moved(&mut self, from: &Path, to: Option<&Path>) {
        self.moved.push((from.to_owned(), to.map(Path::to_owned)));
    }
}

fn who(ctx: &egui::Context) -> By {
    if by_model(ctx) { By::Model } else { By::Person }
}

impl HandshakeApp {
    /// It starts when somebody is signed in: what is trusted belongs to an account.
    fn language_host(&mut self, ctx: &egui::Context) -> Option<&mut LanguageHost> {
        if self.language_host.is_none() {
            let (runtime, dir) = (self.runtime_handle.clone()?, self.unsaved_code_dir()?);
            let trust = Arc::new(TrustedFolders::open(dir.join("trusted-folders.json")));
            let wake = ctx.clone();
            self.language_host = Some(LanguageHost::new(trust, runtime, Arc::new(move || wake.request_repaint())));
        }
        self.language_host.as_mut()
    }

    fn code_tabs(&self) -> Tabs {
        let mut open = self.editor_mounts.code_documents.document_panels();
        open.retain(|(id, _)| self.is_code_document_open(id));
        Tabs { open, moved: Vec::new() }
    }

    pub(super) fn drive_language_host(&mut self, ctx: &egui::Context) {
        let mut tabs = self.code_tabs();
        let workspace = &self.active_project_id;
        let chosen = self.workspaces.list.chosen_root(workspace).map(PathBuf::from);
        let mut opened: Vec<_> = chosen.into_iter().chain(self.code_files.explorer.root(workspace)).collect();
        opened.dedup();
        let Some(host) = self.language_host(ctx) else { return };
        for (id, panel) in &tabs.open {
            if let Some(wanted) = panel.take_wanted_edit() {
                host.want_edit(id, wanted.label, wanted.edit);
            }
        }
        host.update(&mut tabs, &opened);
        for (_, panel) in &tabs.open {
            let (client, now) = (host.client(&language_of(panel)), panel.lsp_client());
            match client {
                Some(client) if !Arc::ptr_eq(&client, &now) => panel.set_lsp_client(client),
                None if now.is_configured() => {
                    panel.set_lsp_client(Arc::new(crate::code_editor::lsp_client::LspClient::disabled()));
                }
                _ => {}
            }
        }
        let told = host.take_told();
        if !told.is_empty() {
            self.quick_switcher_nav_status = Some(told.join(" "));
            ctx.request_repaint();
        }
        for (from, to) in std::mem::take(&mut tabs.moved) {
            self.follow_moved_file(ctx, &tabs, &from, to);
        }
        self.ask_about_folder(ctx);
        self.show_wanted_edit(ctx);
    }

    /// The tab of a file that an edit moved or deleted. Its text is in the file.
    fn follow_moved_file(&mut self, ctx: &egui::Context, tabs: &Tabs, from: &Path, to: Option<PathBuf>) {
        let same = |panel: &CodeEditorPanel| {
            handshake_app_state_document_lifecycle::code_path::key(Path::new(&panel.file_path()))
                == handshake_app_state_document_lifecycle::code_path::key(from)
        };
        let Some((id, _)) = tabs.open.iter().find(|(_, panel)| same(panel) && !is_dirty(panel)) else { return };
        self.close_code_tabs(id);
        if let Some(to) = to {
            self.open_code_file(ctx, to, None, asked_now(ctx));
        }
    }

    /// The tree for models gets the question as text. Only a person answers it, so its buttons are not in that tree.
    pub(super) fn ask_about_folder(&mut self, ctx: &egui::Context) {
        let for_models = self.capturing_snapshot;
        let Some(host) = self.language_host.as_mut() else { return };
        let Some(folder) = host.question().map(Path::to_owned) else { return };
        let shown = documents::plain(&folder);
        let id = egui::Id::new("folder-trust-dialog");
        let (mut answer, mut later) = (None, false);
        centred(ctx, egui::Window::new("Do you trust this folder?")).id(id).collapsible(false).resizable(false).show(
            ctx,
            |ui| {
                ui.set_max_width(460.0);
                let question = ui.add(egui::Label::new(egui::RichText::new(&shown).strong()).selectable(false));
                ui.ctx().accesskit_node_builder(question.id, |node| {
                    node.set_role(egui::accesskit::Role::Label);
                    node.set_author_id("folder-trust.dialog".to_owned());
                    node.set_label(format!("Do you trust this folder? {shown}"));
                });
                ui.label(
                    "Language servers, tests and debuggers can run code that is in this folder. Without trust none of \
                     them starts here, and you can still read and edit everything.",
                );
                if for_models {
                    ui.add(egui::Label::new("Only a person answers this question, in the window.").selectable(false));
                    return;
                }
                ui.horizontal(|ui| {
                    if named_button(ui, true, "Trust this folder", "folder-trust.yes").clicked() {
                        answer = Some(true);
                    }
                    if named_button(ui, true, "Do not trust it", "folder-trust.no").clicked() {
                        answer = Some(false);
                    }
                    later = named_button(ui, true, "Not now", "folder-trust.later").clicked();
                });
            },
        );
        if answer.is_some() || later {
            if let Err(why) = host.decide(&folder, answer, who(ctx)) {
                self.quick_switcher_nav_status = Some(why);
            }
            ctx.request_repaint();
        }
    }

    /// Its text is one node, so a model reads every line without opening the steps. The tree for models has no Apply
    /// for an edit that deletes files, because only a person can say yes to that.
    pub(super) fn show_wanted_edit(&mut self, ctx: &egui::Context) {
        let for_models = self.capturing_snapshot;
        let Some(shown) = self.language_host.as_ref().and_then(LanguageHost::shown) else { return };
        let id = egui::Id::new("wanted-edit-dialog");
        let (mut yes, mut no) = (false, false);
        let colours = self.current_theme.palette();
        centred(ctx, egui::Window::new(&shown.label)).id(id).collapsible(false).default_width(560.0).show(ctx, |ui| {
            let head = ui.add(egui::Label::new("Nothing has changed yet.").selectable(false));
            ui.ctx().accesskit_node_builder(head.id, |node| {
                let mut lines = vec![shown.label.clone()];
                for step in &shown.steps {
                    lines.push(step.sentence.clone());
                    for place in &step.places {
                        lines.push(format!("Line {}", place.line));
                        lines.extend(place.before.iter().map(|line| format!("- {line}")));
                        lines.extend(place.after.iter().map(|line| format!("+ {line}")));
                    }
                }
                node.set_role(egui::accesskit::Role::Label);
                node.set_author_id("wanted-edit.dialog".to_owned());
                node.set_label(lines.join("\n"));
            });
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for (at, step) in shown.steps.iter().enumerate() {
                    if step.places.is_empty() {
                        ui.label(&step.sentence);
                        continue;
                    }
                    egui::CollapsingHeader::new(&step.sentence).id_salt(at).show(ui, |ui| {
                        for place in &step.places {
                            ui.label(format!("Line {}", place.line));
                            for line in &place.before {
                                ui.colored_label(ui.visuals().error_fg_color, egui::RichText::new(format!("- {line}")).monospace());
                            }
                            for line in &place.after {
                                ui.colored_label(colours.success_text, egui::RichText::new(format!("+ {line}")).monospace());
                            }
                        }
                    });
                }
            });
            ui.horizontal(|ui| {
                if for_models && shown.deletes {
                    ui.add(egui::Label::new("This edit deletes files, so a person has to say yes.").selectable(false));
                } else {
                    yes = named_button(ui, true, "Apply", "wanted-edit.apply").clicked();
                }
                no = named_button(ui, true, "Cancel", "wanted-edit.cancel").clicked();
            });
        });
        if for_models {
            return;
        }
        no |= ctx.input(|input| input.key_pressed(egui::Key::Escape));
        if yes || no {
            let tabs = self.code_tabs();
            let outcome = self.language_host.as_mut().map(|host| host.answer(yes, who(ctx), &tabs));
            if let Some(Err(why)) = outcome {
                self.quick_switcher_nav_status = Some(why);
            }
            ctx.request_repaint();
        }
    }

    /// A save of this document is done.
    pub(super) fn tell_servers_saved(&self, content_id: &str) {
        if let Some(host) = &self.language_host {
            host.saved(content_id);
        }
    }

    /// How the help for the language in front is doing, and the undo of an edit over several files. A click on the
    /// first asks again about the folder, or starts a server that is down.
    pub(super) fn language_status_segment(&mut self, ui: &mut egui::Ui) {
        let language = language_of(&self.active_mounted_code_panel());
        let color = self.current_theme.palette().text_subtle;
        let tabs = self.code_tabs();
        let Some(host) = self.language_host.as_mut() else { return };
        let health = host.health(&language);
        let text = health.sentence(&language);
        let response = crate::top_menu_bar::status_line(ui, &text, &text, color, egui::Sense::click());
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(LANGUAGE_STATUS_AUTHOR_ID.to_owned());
            node.set_label(text);
        });
        if response.clicked() {
            match health {
                Health::NotTrusted { .. } => host.ask_again(&language),
                Health::Down { .. } => host.try_again(&language),
                _ => {}
            }
        }
        let undo = host.can_undo().map(|label| format!("Undo: {label}"));
        if undo.is_some_and(|undo| named_button(ui, true, &undo, "wanted-edit.undo").clicked()) {
            if let Err(why) = host.undo(&tabs) {
                self.quick_switcher_nav_status = Some(why);
            }
        }
    }
}
