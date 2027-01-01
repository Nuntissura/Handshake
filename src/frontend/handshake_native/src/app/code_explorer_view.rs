//! The code folder in the left rail: the tree, Open Folder, Open File, new, rename and delete. The tree is
//! `crate::code_explorer`, the file work `code_files`; every read and write runs off the drawing thread.
use handshake_code_editor_files::{self as documents, DiskText};
use super::code_files;
use super::code_files_view::{is_dirty, named_button};
use super::code_index_view::IndexLine;
use super::*;
use crate::code_explorer::{Entry, Row, Tree};
use std::path::PathBuf;

const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
const INDENT: f32 = 12.0;

/// An open code document inside what is renamed or deleted: content id and resolved path.
type Affected = Vec<(String, PathBuf)>;
/// An open code document: content id, its file and whether text is unsaved.
type OpenFile = (String, PathBuf, bool);

/// The open documents at or below `path`; refused when one of them has unsaved code. It looks at the disk,
/// so it runs in the worker.
fn affected_below(path: &std::path::Path, open: Vec<OpenFile>) -> Result<Affected, String> {
    let below = code_document_key(path);
    let prefix = format!("{below}/");
    let mut affected = Affected::new();
    for (content_id, file, unsaved) in open {
        let key = code_document_key(&file);
        if key != below && !key.starts_with(&prefix) {
            continue;
        }
        if unsaved {
            return Err(format!(
                "{} has unsaved code open. Save or close it first; nothing was changed.",
                file_name(path)
            ));
        }
        let resolved = file.canonicalize().unwrap_or(file);
        affected.push((content_id, PathBuf::from(documents::plain(&resolved))));
    }
    Ok(affected)
}

enum Done {
    Picked { folder: bool, workspace_id: String, path: Option<PathBuf>, asked: Option<u64> },
    /// The folder the person opened in this workspace in an earlier run.
    Remembered { workspace_id: String, folder: Option<PathBuf> },
    /// `asked`: see [`asked_now`].
    Opened { path: PathBuf, key: String, read: Result<DiskText, String>, asked: Option<u64> },
    Made { workspace_id: String, path: PathBuf, is_dir: bool, asked: Option<u64> },
    Renamed { workspace_id: String, from: PathBuf, to: PathBuf, affected: Affected, asked: Option<u64> },
    Deleted { workspace_id: String, path: PathBuf, affected: Affected },
    Failed(String),
}

enum Ask {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    Delete(PathBuf, bool),
}

struct NameDialog {
    ask: Ask,
    name: String,
    fresh: bool,
}

pub(super) enum Action {
    PickFolder,
    PickFile,
    Click(Entry),
    Select(PathBuf),
    NewFile,
    NewFolder,
    Rename,
    Delete,
    Refresh,
    Index,
    StopIndex,
}

#[derive(Default)]
pub(super) struct Explorer {
    /// The folder the person opened, for each workspace.
    trees: HashMap<String, Tree>,
    /// Workspaces whose folder of an earlier run was looked up.
    looked_up: std::collections::HashSet<String>,
    first_row: usize,
    wheel: f32,
    done: Arc<Mutex<Vec<Done>>>,
    dialog: Option<NameDialog>,
    picking: bool,
    last_look: Option<std::time::Instant>,
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| documents::plain(path))
}

fn model_acting_id() -> egui::Id {
    egui::Id::new("code-explorer-model-acting")
}

/// Said by the input hook: whether this frame holds a model's action.
pub(super) fn note_model_acting(ctx: &egui::Context, model: bool) {
    ctx.data_mut(|data| data.insert_temp(model_acting_id(), model));
}

/// Only the person's own input opens a folder or changes files. A screen reader's action is the person's.
pub(super) fn by_model(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(model_acting_id())).unwrap_or(false)
}

fn person_input_id() -> egui::Id {
    egui::Id::new("code-explorer-person-input")
}

fn person_input(ctx: &egui::Context) -> u64 {
    ctx.data(|data| data.get_temp::<u64>(person_input_id())).unwrap_or(0)
}

/// Said by the input hook with the person's own input, before a model's is added: counts the frames with a
/// click, a key or typed text.
pub(super) fn note_person_input(ctx: &egui::Context, events: &[egui::Event]) {
    let acted = events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Text(_)
                | egui::Event::Paste(_)
                | egui::Event::Cut
                | egui::Event::Ime(egui::ImeEvent::Commit(_))
                | egui::Event::Key { pressed: true, .. }
                | egui::Event::PointerButton { pressed: true, .. }
                | egui::Event::AccessKitActionRequest(_)
        )
    });
    if acted {
        ctx.data_mut(|data| *data.get_temp_mut_or_default::<u64>(person_input_id()) += 1);
    }
}

/// Taken when the person asks for a file that opens later: its editor takes the keyboard only if they have
/// not clicked or typed since. None when a model asks.
pub(super) fn asked_now(ctx: &egui::Context) -> Option<u64> {
    (!by_model(ctx)).then(|| person_input(ctx))
}

impl Explorer {
    /// The folder shown for this workspace.
    pub(super) fn root(&self, workspace_id: &str) -> Option<PathBuf> {
        self.trees.get(workspace_id).map(|tree| tree.root().to_path_buf())
    }

    pub(super) fn show_folder(&mut self, ctx: &egui::Context, workspace_id: &str, root: PathBuf) {
        let wake = ctx.clone();
        self.trees.insert(workspace_id.to_owned(), Tree::new(root, move || wake.request_repaint()));
        self.first_row = 0;
    }

    /// The panel at the foot of the left rail.
    pub(super) fn has_folder(&self, workspace_id: &str) -> bool {
        self.trees.contains_key(workspace_id)
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, workspace_id: &str, index: &IndexLine) -> Vec<Action> {
        let mut actions = Vec::new();
        let open = self.trees.contains_key(workspace_id);
        let panel = egui::TopBottomPanel::bottom(if open { "code-explorer" } else { "code-explorer-closed" });
        let panel = if open { panel.resizable(true).default_height(280.0) } else { panel.resizable(false) };
        panel.show_inside(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if named_button(ui, !self.picking, "Open Folder…", "code-explorer.open-folder").clicked() {
                    actions.push(Action::PickFolder);
                }
                if named_button(ui, !self.picking, "Open File…", "code-explorer.open-file").clicked() {
                    actions.push(Action::PickFile);
                }
            });
            if open {
                self.show_tree(ui, workspace_id, index, &mut actions);
            }
        });
        actions
    }

    fn show_tree(&mut self, ui: &mut egui::Ui, workspace_id: &str, index: &IndexLine, actions: &mut Vec<Action>) {
        let Some(tree) = self.trees.get_mut(workspace_id) else { return };
        let selected = tree.selected().map(std::path::Path::to_path_buf);
        ui.add(egui::Label::new(egui::RichText::new(file_name(tree.root())).strong()).truncate())
            .on_hover_text(documents::plain(tree.root()));
        ui.horizontal_wrapped(|ui| {
            let chosen = selected.is_some();
            for (enabled, label, name, action) in [
                (true, "New File", "new-file", Action::NewFile),
                (true, "New Folder", "new-folder", Action::NewFolder),
                (chosen, "Rename", "rename", Action::Rename),
                (chosen, "Delete", "delete", Action::Delete),
                (true, "Refresh", "refresh", Action::Refresh),
            ] {
                if named_button(ui, enabled, label, &format!("code-explorer.{name}")).clicked() {
                    actions.push(action);
                }
            }
        });

        ui.horizontal_wrapped(|ui| {
            if index.running {
                if named_button(ui, true, "Stop indexing", "code-explorer.index-stop").clicked() {
                    actions.push(Action::StopIndex);
                }
            } else if named_button(ui, true, "Index this folder", "code-explorer.index").clicked() {
                actions.push(Action::Index);
            }
        });
        if let Some(text) = &index.text {
            let line = ui.label(egui::RichText::new(text).weak());
            ui.ctx().accesskit_node_builder(line.id, |node| {
                node.set_author_id("code-explorer.index-status".to_owned());
            });
        }
        // Only the visible lines are built, so the size of the folder does not slow a frame. No egui
        // ScrollArea: its viewport has no stable address (see `left_rail`).
        let row_height = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
        let total = tree.rows().len();
        let page = ((ui.available_height() / row_height) as usize).saturating_sub(1).max(1);
        if ui.rect_contains_pointer(ui.available_rect_before_wrap()) {
            self.wheel -= ui.input(|input| input.smooth_scroll_delta.y);
        }
        let lines = (self.wheel / row_height).trunc();
        self.wheel -= lines * row_height;
        let last_first = total.saturating_sub(page);
        self.first_row = (self.first_row as i64 + lines as i64).clamp(0, last_first as i64) as usize;
        if last_first > 0 {
            ui.horizontal(|ui| {
                if named_button(ui, self.first_row > 0, "▲", "code-explorer.page-up").clicked() {
                    self.first_row = self.first_row.saturating_sub(page);
                }
                if named_button(ui, self.first_row < last_first, "▼", "code-explorer.page-down").clicked() {
                    self.first_row = (self.first_row + page).min(last_first);
                }
                ui.label(format!("{}–{} of {total}", self.first_row + 1, (self.first_row + page).min(total)));
            });
        }
        let end = (self.first_row + page).min(total);
        let visible = tree.rows()[self.first_row.min(end)..end].to_vec();
        for row in visible {
            let (entry, relative, depth, open) = match row {
                Row::Entry { entry, relative, depth, open } => (entry, relative, depth, open),
                Row::Note { text, depth } => {
                    ui.horizontal(|ui| {
                        ui.add_space(depth as f32 * INDENT);
                        ui.add(egui::Label::new(egui::RichText::new(text).weak()).truncate());
                    });
                    continue;
                }
            };
            let text = match (entry.is_dir, entry.is_link, open) {
                (_, true, _) => format!("{} (link)", entry.name),
                (true, false, true) => format!("▾ {}", entry.name),
                (true, false, false) => format!("▸ {}", entry.name),
                (false, false, _) => entry.name.clone(),
            };
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * INDENT);
                let chosen = selected.as_deref() == Some(entry.path.as_path());
                let response = ui.add(egui::Button::selectable(chosen, text).truncate());
                ui.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_role(egui::accesskit::Role::Button);
                    node.set_author_id(format!("code-explorer.row.{relative}"));
                });
                if response.clicked() {
                    actions.push(Action::Click(entry.clone()));
                }
                if response.secondary_clicked() {
                    actions.push(Action::Select(entry.path.clone()));
                }
                crate::context_menu::offer_to_model(&response);
                response.context_menu(|ui| {
                    for (label, name, action) in [
                        ("New File", "new-file", Action::NewFile),
                        ("New Folder", "new-folder", Action::NewFolder),
                        ("Rename", "rename", Action::Rename),
                        ("Delete", "delete", Action::Delete),
                    ] {
                        if named_button(ui, true, label, &format!("code-explorer.menu.{name}")).clicked() {
                            actions.push(Action::Select(entry.path.clone()));
                            actions.push(action);
                            ui.close();
                        }
                    }
                });
            });
        }
    }
}

impl HandshakeApp {
    /// FILE > Open File… and Ctrl+O.
    pub(super) fn pick_code_file(&mut self, ctx: &egui::Context) {
        self.apply_explorer_actions(ctx, vec![Action::PickFile]);
    }

    /// FILE > Open Code Folder….
    pub(super) fn pick_code_folder(&mut self, ctx: &egui::Context) {
        self.apply_explorer_actions(ctx, vec![Action::PickFolder]);
    }

    pub(super) fn apply_explorer_actions(&mut self, ctx: &egui::Context, actions: Vec<Action>) {
        let workspace_id = self.active_project_id.clone();
        for action in actions {
            let person_only = !matches!(action, Action::Click(_) | Action::Select(_) | Action::Refresh);
            if person_only && by_model(ctx) {
                self.quick_switcher_nav_status =
                    Some("Only the person at this computer opens folders and changes files here.".to_owned());
                continue;
            }
            match action {
                Action::StopIndex => self.stop_code_index(),
                Action::Index => {
                    let tree = self.code_files.explorer.trees.get(&workspace_id);
                    if let Some(root) = tree.map(|tree| tree.root().to_path_buf()) {
                        self.start_code_index(ctx, root);
                    }
                }
                Action::PickFolder => self.pick_path(ctx, true, &workspace_id),
                Action::PickFile => self.pick_path(ctx, false, &workspace_id),
                action => {
                    let explorer = &mut self.code_files.explorer;
                    let Some(tree) = explorer.trees.get_mut(&workspace_id) else { continue };
                    let ask = match action {
                        Action::Click(entry) => {
                            tree.select(Some(entry.path.clone()));
                            if entry.is_dir {
                                tree.toggle(&entry.path);
                            } else {
                                let root = tree.root().to_path_buf();
                                let asked = asked_now(ctx);
                                self.open_code_file(ctx, entry.path, Some(root), asked);
                            }
                            None
                        }
                        Action::Select(path) => {
                            tree.select(Some(path));
                            None
                        }
                        Action::Refresh => {
                            tree.refresh();
                            None
                        }
                        Action::NewFile => Some(Ask::NewFile(tree.target_dir())),
                        Action::NewFolder => Some(Ask::NewFolder(tree.target_dir())),
                        Action::Rename => tree.selected().map(|path| Ask::Rename(path.to_path_buf())),
                        Action::Delete => {
                            tree.selected().map(|path| Ask::Delete(path.to_path_buf(), tree.shows_folder(path)))
                        }
                        Action::PickFolder | Action::PickFile | Action::Index | Action::StopIndex => None,
                    };
                    if let Some(ask) = ask {
                        let name = match &ask {
                            Ask::Rename(path) => file_name(path),
                            _ => String::new(),
                        };
                        self.code_files.explorer.dialog = Some(NameDialog { ask, name, fresh: true });
                    }
                }
            }
            ctx.request_repaint();
        }
    }

    /// The normal Windows window, on its own thread.
    pub(super) fn pick_path(&mut self, ctx: &egui::Context, folder: bool, workspace_id: &str) {
        let explorer = &mut self.code_files.explorer;
        if explorer.picking {
            return;
        }
        let start = explorer.trees.get(workspace_id).map(|tree| tree.root().to_path_buf());
        let done = Arc::clone(&explorer.done);
        let workspace_id = workspace_id.to_owned();
        let wake = ctx.clone();
        let asked = asked_now(ctx);
        explorer.picking = std::thread::Builder::new()
            .name("code-open-dialog".to_owned())
            .spawn(move || {
                let mut dialog = rfd::FileDialog::new();
                if let Some(start) = start {
                    dialog = dialog.set_directory(start);
                }
                let path = if folder { dialog.pick_folder() } else { dialog.pick_file() };
                let picked = Done::Picked { folder, workspace_id, path, asked };
                done.lock().unwrap_or_else(|e| e.into_inner()).push(picked);
                wake.request_repaint();
            })
            .is_ok();
    }

    /// Run file work off the drawing thread; what it returns is applied on a later frame.
    fn file_work(&mut self, ctx: &egui::Context, work: impl FnOnce() -> Done + Send + 'static) {
        let done = Arc::clone(&self.code_files.explorer.done);
        let wake = ctx.clone();
        let runtime = self.runtime_handle.clone().unwrap_or_else(|| self.runtime().handle().clone());
        runtime.spawn_blocking(move || {
            let result = work();
            done.lock().unwrap_or_else(|e| e.into_inner()).push(result);
            wake.request_repaint();
        });
    }

    /// Open a file in a tab. With `inside`, a link that leads out of that folder is not followed.
    pub(super) fn open_code_file(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        inside: Option<PathBuf>,
        asked: Option<u64>,
    ) {
        self.file_work(ctx, move || {
            let refused = |why: String| Done::Failed(format!("Cannot open {}: {why}", file_name(&path)));
            if inside.is_some_and(|root| !code_files::is_inside(&root, &path)) {
                return refused("it leads outside the opened folder.".to_owned());
            }
            match path.canonicalize() {
                Ok(resolved) => {
                    let resolved = PathBuf::from(documents::plain(&resolved));
                    let key = code_document_key(&resolved);
                    let read = documents::read_text_file(&resolved);
                    Done::Opened { path: resolved, key, read, asked }
                }
                Err(error) => refused(error.to_string()),
            }
        });
    }

    /// The tab that shows this code document, if one does.
    fn code_tab(&self, content_id: &str) -> Option<(PaneId, usize)> {
        self.tab_bar_states.iter().find_map(|(pane_id, bar)| {
            bar.tabs
                .iter()
                .position(|tab| {
                    matches!(tab.pane_type, PaneType::CodeSymbol)
                        && tab.content_id.as_deref().unwrap_or_default() == content_id
                })
                .map(|index| (pane_id.clone(), index))
        })
    }

    /// Bring the tab of an open code document to the front. `false`: no tab shows it.
    pub(super) fn show_code_tab(&mut self, content_id: &str) -> bool {
        let Some((pane_id, index)) = self.code_tab(content_id) else { return false };
        if let Some(bar) = self.tab_bar_states.get_mut(&pane_id) {
            bar.activate(index);
        }
        if !self.popout_manager.is_popped_out(&pane_id) {
            self.active_pane = Some(pane_id);
        }
        true
    }

    fn show_opened_file(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        key: String,
        read: Result<DiskText, String>,
        asked: Option<u64>,
    ) {
        let (content_id, panel) = match self.code_panel_for_key(&key) {
            // Already open: its text stays; an outside change is found by the watcher.
            Some(open) => open,
            None => match read {
                Ok(disk) => {
                    self.code_files.forget(&key);
                    let panel = self.editor_mounts.code_documents.insert_loaded_document(
                        key.clone(),
                        &path,
                        &disk.text,
                    );
                    self.code_files.baselines.set(&key, disk.form);
                    self.code_document_saved_versions.insert(key.clone(), panel.buffer_version_for_test());
                    self.sync_editor_prefs_to_panel();
                    (key, panel)
                }
                Err(why) => {
                    self.quick_switcher_nav_status = Some(format!("Cannot open {}: {why}", file_name(&path)));
                    return;
                }
            },
        };
        // The person clicked or typed since they asked: the file opens without taking the keyboard.
        let moved_on = asked.is_some_and(|then| then != person_input(ctx));
        let pane_before = self.active_pane.clone();
        let tab_before = pane_before
            .as_ref()
            .and_then(|pane| self.tab_bar_states.get(pane))
            .map(|bar| bar.active_index);
        if !self.show_code_tab(&content_id)
            && !self.open_code_document_tab_on_origin(None, content_id, &code_document_label(&path))
        {
            self.quick_switcher_nav_status = Some(format!("No pane is there to show {}.", file_name(&path)));
            return;
        }
        if moved_on {
            // Where they are typing, the tab in front stays in front.
            if ctx.wants_keyboard_input() {
                let bar = pane_before.as_ref().and_then(|pane| self.tab_bar_states.get_mut(pane));
                if let (Some(bar), Some(index)) = (bar, tab_before) {
                    bar.activate(index);
                }
            }
            self.active_pane = pane_before;
        } else if asked.is_some() {
            panel.request_text_focus();
        }
    }

    /// Every open code document with a file: content id, the file and whether text is unsaved.
    fn open_code_files(&self) -> Vec<OpenFile> {
        self.editor_mounts
            .code_documents
            .document_panels()
            .into_iter()
            .filter_map(|(content_id, panel)| {
                let file = panel.file_path();
                (!file.trim().is_empty()).then(|| (content_id, PathBuf::from(file), is_dirty(&panel)))
            })
            .collect()
    }

    pub(super) fn close_code_tabs(&mut self, content_id: &str) {
        while let Some((pane_id, index)) = self.code_tab(content_id) {
            if !self.close_tab_now(pane_id, index) {
                break;
            }
        }
    }

    /// Carry out the answered question of the folder panel.
    fn confirm_file_work(&mut self, ctx: &egui::Context, dialog: NameDialog) {
        let workspace_id = self.active_project_id.clone();
        let NameDialog { ask, name, .. } = dialog;
        let asked = asked_now(ctx);
        // Checked again where the work runs: a link inside the folder is no way to change files elsewhere.
        let root = self.code_files.explorer.trees.get(&workspace_id).map(|tree| tree.root().to_path_buf());
        match ask {
            Ask::NewFile(dir) => self.file_work(ctx, move || match code_files::keep_inside(root.as_deref(), Some(&dir))
                .and_then(|()| code_files::new_file(&dir, &name))
            {
                Ok(path) => Done::Made { workspace_id, path, is_dir: false, asked },
                Err(why) => Done::Failed(why),
            }),
            Ask::NewFolder(dir) => self.file_work(ctx, move || match code_files::keep_inside(root.as_deref(), Some(&dir))
                .and_then(|()| code_files::new_folder(&dir, &name))
            {
                Ok(path) => Done::Made { workspace_id, path, is_dir: true, asked },
                Err(why) => Done::Failed(why),
            }),
            Ask::Rename(path) => {
                let open = self.open_code_files();
                self.file_work(ctx, move || {
                    let affected = match affected_below(&path, open) {
                        Ok(affected) => affected,
                        Err(why) => return Done::Failed(why),
                    };
                    let from = PathBuf::from(documents::plain(&path.canonicalize().unwrap_or_else(|_| path.clone())));
                    match code_files::keep_inside(root.as_deref(), path.parent())
                        .and_then(|()| code_files::rename(&path, &name))
                    {
                        Ok(_) => {
                            let to = from.with_file_name(&name);
                            Done::Renamed { workspace_id, from, to, affected, asked }
                        }
                        Err(why) => Done::Failed(why),
                    }
                });
            }
            Ask::Delete(path, _) => {
                let open = self.open_code_files();
                self.file_work(ctx, move || {
                    let affected = match affected_below(&path, open) {
                        Ok(affected) => affected,
                        Err(why) => return Done::Failed(why),
                    };
                    match code_files::keep_inside(root.as_deref(), path.parent())
                        .and_then(|()| code_files::delete_to_recycle_bin(&path))
                    {
                        Ok(()) => Done::Deleted { workspace_id, path, affected },
                        Err(why) => Done::Failed(why),
                    }
                });
            }
        }
    }

    fn apply_file_work(&mut self, ctx: &egui::Context) {
        let done = std::mem::take(&mut *self.code_files.explorer.done.lock().unwrap_or_else(|e| e.into_inner()));
        for done in done {
            ctx.request_repaint();
            match done {
                Done::Picked { folder, workspace_id, path, asked } => {
                    self.code_files.explorer.picking = false;
                    let Some(path) = path else { continue };
                    if !folder {
                        self.open_code_file(ctx, path, None, asked);
                        continue;
                    }
                    // The picked folder is also the workspace folder of terminals and model sessions.
                    if let Err(error) = self.bind_workspace_root(&workspace_id, &path) {
                        self.quick_switcher_nav_status =
                            Some(format!("The folder is shown but is not the workspace folder: {error}"));
                    }
                    self.open_chosen_folder(ctx, &workspace_id, path);
                    // The person asked to see it, also when it was asked from the FILE menu.
                    self.left_rail_open = true;
                    self.left_rail.state.files_open = true;
                }
                Done::Opened { path, key, read, asked } => self.show_opened_file(ctx, path, key, read, asked),
                Done::Remembered { workspace_id, folder } => {
                    let explorer = &mut self.code_files.explorer;
                    if let Some(folder) = folder.filter(|_| !explorer.trees.contains_key(&workspace_id)) {
                        explorer.show_folder(ctx, &workspace_id, folder);
                    }
                }
                Done::Made { workspace_id, path, is_dir, asked } => {
                    if let Some(tree) = self.code_files.explorer.trees.get_mut(&workspace_id) {
                        if let Some(dir) = path.parent() {
                            tree.open_and_reload(dir);
                        }
                        tree.select(Some(path.clone()));
                    }
                    if !is_dir {
                        self.open_code_file(ctx, path, None, asked);
                    }
                }
                Done::Renamed { workspace_id, from, to, affected, asked } => {
                    if let Some(tree) = self.code_files.explorer.trees.get_mut(&workspace_id) {
                        tree.select(None);
                        tree.refresh();
                    }
                    for (content_id, file) in affected {
                        // Text typed during the rename stays in its tab.
                        let store = &self.editor_mounts.code_documents;
                        if is_dirty(&store.panel_for_content_id(Some(content_id.as_str()))) {
                            continue;
                        }
                        self.close_code_tabs(&content_id);
                        let moved = match file.strip_prefix(&from) {
                            Ok(rest) if !rest.as_os_str().is_empty() => to.join(rest),
                            _ => to.clone(),
                        };
                        self.open_code_file(ctx, moved, None, asked);
                    }
                }
                Done::Deleted { workspace_id, path, affected } => {
                    if let Some(tree) = self.code_files.explorer.trees.get_mut(&workspace_id) {
                        tree.select(None);
                        tree.refresh();
                    }
                    for (content_id, _) in affected {
                        let store = &self.editor_mounts.code_documents;
                        let panel = store.panel_for_content_id(Some(content_id.as_str()));
                        if !is_dirty(&panel) {
                            self.close_code_tabs(&content_id);
                        }
                    }
                    self.quick_switcher_nav_status =
                        Some(format!("Moved {} to the Recycle Bin.", file_name(&path)));
                }
                Done::Failed(why) => self.quick_switcher_nav_status = Some(why),
            }
        }
    }

    /// The person chose this folder: show it, and show it again after a restart.
    pub(super) fn open_chosen_folder(&mut self, ctx: &egui::Context, workspace_id: &str, root: PathBuf) {
        if let (Some(dir), Some(runtime)) = (self.unsaved_code_dir(), self.runtime_handle.clone()) {
            let (workspace_id, folder) = (workspace_id.to_owned(), documents::plain(&root));
            runtime.spawn_blocking(move || {
                if let Err(error) = documents::remember_folder(&dir, &workspace_id, &folder) {
                    tracing::warn!(%error, "the opened folder is not remembered");
                }
            });
        }
        self.code_files.explorer.show_folder(ctx, workspace_id, root);
    }

    /// Look up once what the person had open in this workspace. The tree only: the folder of terminals and
    /// model sessions comes back with the window layout.
    fn restore_chosen_folder(&mut self, ctx: &egui::Context) {
        let workspace_id = self.active_project_id.clone();
        let signed_in = self.local_account.context.as_ref().is_some_and(|account| account.is_active());
        if self.code_files.explorer.looked_up.contains(&workspace_id)
            || !signed_in
            || (self.workspace_activation.required() && !self.workspace_activation_is_admitted())
        {
            return;
        }
        let Some(dir) = self.unsaved_code_dir() else { return };
        self.code_files.explorer.looked_up.insert(workspace_id.clone());
        self.file_work(ctx, move || {
            let folder = documents::opened_folders(&dir).remove(&workspace_id).map(PathBuf::from);
            Done::Remembered { workspace_id, folder: folder.filter(|folder| folder.is_dir()) }
        });
    }

    /// Listings, finished file work and the one question of the folder panel.
    pub(super) fn drive_code_explorer(&mut self, ctx: &egui::Context) {
        self.restore_chosen_folder(ctx);
        self.apply_file_work(ctx);
        let explorer = &mut self.code_files.explorer;
        for tree in explorer.trees.values_mut() {
            tree.take_listings();
        }
        if let Some(tree) = explorer.trees.get_mut(&self.active_project_id) {
            ctx.request_repaint_after(LOOK_EVERY);
            if explorer.last_look.is_none_or(|last| last.elapsed() >= LOOK_EVERY) {
                explorer.last_look = Some(std::time::Instant::now());
                tree.look_for_changes();
            }
        }
        self.drive_file_question(ctx);
    }

    fn drive_file_question(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.code_files.explorer.dialog.as_mut() else { return };
        let (title, message, types_name) = match &dialog.ask {
            Ask::NewFile(dir) => ("New File", format!("Name of the new file in {}", file_name(dir)), true),
            Ask::NewFolder(dir) => ("New Folder", format!("Name of the new folder in {}", file_name(dir)), true),
            Ask::Rename(path) => ("Rename", format!("New name for {}", file_name(path)), true),
            Ask::Delete(path, folder) => {
                let what = if *folder { " and everything in it" } else { "" };
                ("Delete", format!("Move {}{what} to the Recycle Bin?", file_name(path)), false)
            }
        };
        let id = egui::Id::new("code-explorer-dialog");
        let mut confirm = false;
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        centred(ctx, egui::Window::new(title)).id(id).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.ctx().accesskit_node_builder(id, |node| {
                node.set_role(egui::accesskit::Role::Dialog);
                node.set_author_id("code-explorer.dialog".to_owned());
                node.set_value(message.clone());
            });
            ui.label(&message);
            if types_name {
                let mut field = ui.text_edit_singleline(&mut dialog.name);
                crate::mcp::accesskit_text_field(ui, &mut field, &mut dialog.name);
                ui.ctx().accesskit_node_builder(field.id, |node| {
                    node.set_author_id("code-explorer.name".to_owned());
                });
                if std::mem::take(&mut dialog.fresh) {
                    field.request_focus();
                }
                confirm = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            }
            ui.horizontal(|ui| {
                let label = if types_name { "OK" } else { "Move to Recycle Bin" };
                confirm |= named_button(ui, true, label, "code-explorer.confirm").clicked();
                cancel |= named_button(ui, true, "Cancel", "code-explorer.cancel").clicked();
            });
        });
        if confirm && by_model(ctx) {
            self.quick_switcher_nav_status =
                Some("Only the person at this computer changes files here.".to_owned());
            return;
        }
        if confirm || cancel {
            let dialog = self.code_files.explorer.dialog.take();
            if let Some(dialog) = dialog.filter(|_| confirm) {
                self.confirm_file_work(ctx, dialog);
            }
            ctx.request_repaint();
        }
    }
}
