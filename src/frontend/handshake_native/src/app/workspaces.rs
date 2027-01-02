//! Between the workspace crate and the egui host: sends its questions, and puts the workspace that the backend opened on
//! the screen.

use std::sync::{mpsc, Arc, Weak};

use handshake_app_state_workspace::{
    Answer, Ask, Binding, Choice, Conditions, Effect, FetchState, Opening, ProjectItem, WorkspaceList,
};
use tokio::task::JoinHandle;

use super::{new_note, CodeEditorPanel, HandshakeApp, PaneType, DEFAULT_PROJECT_ID, UNSAVED_TEXT_WAIT};
use crate::project_tabs::{self, ProjectTabColors, PROJECT_TAB_BAR_HEIGHT};

enum Delivery {
    Opening(Answer),
    List { asked: u64, list: Result<Vec<ProjectItem>, String> },
}

/// The workspaces of the signed-in person, with their way to the backend.
pub(super) struct WorkspaceHost {
    pub(super) list: WorkspaceList,
    pub(super) opening: Opening,
    /// The code editor that stays usable while the backend is away.
    pub(super) editor: Option<DisconnectedEditor>,
    sender: mpsc::Sender<Delivery>,
    deliveries: mpsc::Receiver<Delivery>,
    /// Which reading of the list counts.
    list_asked: u64,
    pub(super) list_task: Option<JoinHandle<()>>,
    opening_task: Option<JoinHandle<()>>,
}

pub(super) struct DisconnectedEditor {
    generation: u64,
    panel: Weak<CodeEditorPanel>,
}

impl Default for WorkspaceHost {
    fn default() -> Self {
        let (sender, deliveries) = mpsc::channel();
        // Something has to stand in the strip until the list of the person is here.
        let placeholder = vec![ProjectItem::new(DEFAULT_PROJECT_ID, "Default Project")];
        Self {
            list: WorkspaceList::new(placeholder, DEFAULT_PROJECT_ID),
            opening: Opening::default(),
            editor: None,
            sender,
            deliveries,
            list_asked: 0,
            list_task: None,
            opening_task: None,
        }
    }
}

impl WorkspaceHost {
    /// For the next account. Every question of the last one ends.
    pub(super) fn following(mut before: Self) -> Self {
        for task in [before.list_task.take(), before.opening_task.take()].into_iter().flatten() {
            task.abort();
        }
        Self { opening: Opening::following(&before.opening), ..Self::default() }
    }
}

/// From its parts, so that the opening itself can be changed meanwhile.
macro_rules! conditions {
    ($app:expr) => {
        Conditions {
            backend_down: $app.backend.state.is_down(),
            account: $app.local_account.context(),
            shown: &$app.active_project_id,
        }
    };
}

impl HandshakeApp {
    /// Whether the backend confirmed the workspace on the screen for this account. Nothing may be used before.
    pub(super) fn workspace_is_open(&self) -> bool {
        self.workspaces.opening.is_open(conditions!(self))
    }

    /// The open workspace, as the backend confirmed it.
    pub(super) fn open_workspace_binding(&self) -> Option<Binding> {
        self.workspaces.opening.binding(conditions!(self)).filter(|_| self.workspace_is_open())
    }

    /// Opens another workspace. Returns whether that began or the person is asked about unsaved text first.
    pub(super) fn open_workspace(&mut self, workspace: &str) -> bool {
        if !workspace.is_empty() {
            self.workspaces.editor = None;
        }
        match self.workspaces.opening.choose(conditions!(self), workspace) {
            Choice::Refused => return false,
            Choice::Waits { closed } => {
                if closed {
                    self.close_workspace_readback();
                    self.workspaces.list.set_active_id("");
                }
                return false;
            }
            Choice::Ready => {}
        }
        let Some(account) = self.local_account.context().cloned() else { return false };
        if workspace != self.active_project_id
            && self.hold_leaving(new_note::Leaving::Workspace(workspace.to_owned()))
        {
            let open = if self.workspace_is_open() { self.active_project_id.clone() } else { String::new() };
            self.workspaces.list.set_active_id(open);
            return true;
        }
        // The backend takes a text only while its workspace is open: store it before the next one opens.
        // A restarted backend has none open: the text waits here until the same workspace is open again.
        let reopening = workspace == self.active_project_id && !self.workspace_is_open();
        let mut unsaved = Vec::new();
        if !reopening {
            unsaved = self.send_unsaved_text();
            unsaved.extend(self.send_waiting_layout());
            unsaved.extend(self.send_waiting_choices());
        }
        let ask = self.workspaces.opening.start(uuid::Uuid::new_v4(), account, workspace);
        self.close_workspace_readback();
        self.workspaces.list.set_active_id("");
        self.send_opening(ask, unsaved);
        true
    }

    /// In this order. A later one waits behind the first that is on its way.
    fn open_workspaces(&mut self, chosen: &[String]) {
        for workspace in chosen {
            self.open_workspace(workspace);
            if !self.workspaces.opening.has_request() {
                break;
            }
        }
    }

    fn send_opening(&mut self, ask: Ask, before: Vec<JoinHandle<()>>) {
        let Some(runtime) = &self.runtime_handle else { return };
        let (backend, sender, wake) =
            (self.rich_doc_base_url.clone(), self.workspaces.sender.clone(), self.frame_ctx.clone());
        self.workspaces.opening_task = Some(runtime.spawn(async move {
            if !before.is_empty() {
                let _ = tokio::time::timeout(UNSAVED_TEXT_WAIT, handshake_app_state_background::all_ended(before)).await;
            }
            let _ = sender.send(Delivery::Opening(handshake_backend_workspaces::open(&backend, ask).await));
            if let Some(wake) = wake {
                wake.request_repaint();
            }
        }));
    }

    pub(super) fn refetch_workspaces(&mut self) {
        let Some(runtime) = &self.runtime_handle else { return };
        if let Some(earlier) = self.workspaces.list_task.take() {
            earlier.abort();
        }
        self.workspaces.list.set_loading();
        self.workspaces.list_asked += 1;
        let asked = self.workspaces.list_asked;
        let (backend, account) = (self.rich_doc_base_url.clone(), self.local_account.context().cloned());
        let (sender, wake) = (self.workspaces.sender.clone(), self.frame_ctx.clone());
        self.workspaces.list_task = Some(runtime.spawn(async move {
            let list = handshake_backend_workspaces::list(&backend, account).await;
            let _ = sender.send(Delivery::List { asked, list });
            if let Some(wake) = wake {
                wake.request_repaint();
            }
        }));
    }

    pub(super) fn drive_workspaces(&mut self) {
        let mut answers = Vec::new();
        let mut lists = Vec::new();
        for delivery in self.workspaces.deliveries.try_iter() {
            match delivery {
                Delivery::Opening(answer) => answers.push(answer),
                Delivery::List { asked, list } if asked == self.workspaces.list_asked => lists.push(list),
                Delivery::List { .. } => {}
            }
        }
        for effect in self.workspaces.opening.update(conditions!(self), answers) {
            match effect {
                Effect::Ask(ask) => self.send_opening(ask, Vec::new()),
                Effect::Choose(chosen) => self.open_workspaces(&chosen),
                Effect::Opened { binding, send_again } => self.show_opened_workspace(binding, send_again),
            }
        }
        for list in lists {
            self.take_workspace_list(list);
        }
    }

    fn take_workspace_list(&mut self, list: Result<Vec<ProjectItem>, String>) {
        let projects = match list {
            Ok(projects) => projects,
            Err(error) => return self.workspaces.list.apply_fetch_error(error),
        };
        self.workspaces.list.apply_fetched(projects);
        let selected = self.workspaces.list.active_id().to_owned();
        let open = if self.workspace_is_open() { self.active_project_id.clone() } else { String::new() };
        // An empty list leaves the placeholder id here; only a workspace of the list can be opened.
        let wanted = selected != open && self.workspaces.list.projects().iter().any(|project| project.id == selected);
        self.workspaces.list.set_active_id(open);
        if wanted {
            self.open_workspace(&selected);
        }
    }

    fn show_opened_workspace(&mut self, binding: Binding, send_again: bool) {
        if self.active_project_id != binding.workspace {
            self.reset_to_default_layout(&binding.workspace);
            // The entered workspace has its own stored view.
            if let Some(ctx) = &self.frame_ctx {
                crate::person_view::clear(ctx);
            }
            self.ensure_rich_document_workspace();
        }
        self.workspaces.list.set_active_id(&binding.workspace);
        // What the backend refused while no workspace was open goes out again.
        if send_again {
            self.send_unsaved_text();
            self.retry_waiting_saves();
        }
        if let Some(runtime) = self.runtime_handle.clone() {
            self.left_rail.project_tree.set_workspace(&binding.workspace, &runtime);
        }
        let base = self.rich_doc_base_url.clone();
        self.refresh_mcp_durability_binding(&base);
        self.bind_workspace_readback(binding);
    }

    /// A backend that was started again has no workspace open and does not know the earlier request.
    /// The login is stored and still holds; ask for the same workspace again.
    pub(super) fn reopen_after_backend_restart(&mut self) {
        let restarted =
            !self.backend_is_down() && crate::own_backend::current().is_some_and(|backend| backend.take_restarted());
        if restarted {
            let again = self.workspaces.opening.backend_restarted(&self.active_project_id);
            self.open_workspaces(&again);
            self.workspaces.opening.mark_backend_lost();
        }
    }

    /// No program may read the workspace back or write a receipt for it any more.
    pub(super) fn close_workspace_readback(&mut self) {
        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).clear_workspace_activation_readback();
        self.mcp_durability_generation = self.mcp_durability_generation.wrapping_add(1);
        *self.mcp_durability.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn bind_workspace_readback(&self, binding: Binding) {
        let Binding { account, workspace, operation, generation } = binding;
        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).bind_workspace_activation_readback(
            account, &workspace, operation, generation, &self.rich_doc_base_url,
        );
    }

    /// Captures of the window belong to this workspace from now on.
    pub(super) fn bind_mcp_capture_owner(&self, workspace: &str) {
        if self.workspaces.editor.is_some() {
            return;
        }
        let account = self.local_account.context().cloned();
        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).bind_capture_owner(account, workspace);
        if self.backend_is_down() {
            self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).clear_workspace_activation_readback();
        } else if let Some(binding) = self.open_workspace_binding().filter(|open| open.workspace == workspace) {
            self.bind_workspace_readback(binding);
        }
    }

    fn mounted_code_for_local_input(&self) -> Option<Arc<CodeEditorPanel>> {
        let pane = self.front_pane()?;
        let tab = self.panes.bars.get(&pane)?.active()?;
        if tab.pane_type != PaneType::CodeSymbol {
            return None;
        }
        let (_, panel) = self.code_panel_in(Some(&pane));
        (panel.workspace_id() == self.active_project_id).then_some(panel)
    }

    fn disconnected_code_panel(&self) -> Option<Arc<CodeEditorPanel>> {
        let editor = self.workspaces.editor.as_ref()?;
        let opening = &self.workspaces.opening;
        let current = opening.is_disconnected(conditions!(self)) && opening.generation() == editor.generation;
        let panel = self.mounted_code_for_local_input()?;
        (current && Arc::ptr_eq(&panel, &editor.panel.upgrade()?)).then_some(panel)
    }

    /// After the opening heard of the loss.
    pub(super) fn retain_disconnected_editor(&self) -> Option<DisconnectedEditor> {
        let panel = self.mounted_code_for_local_input()?;
        let binding = self.workspaces.opening.binding(conditions!(self))?;
        let windows = self.mcp_window_registry();
        windows.retire_capture_context();
        windows.withdraw_publication(&windows.get(crate::mcp::MAIN_WINDOW_ID).ok()?);
        Some(DisconnectedEditor { generation: binding.generation, panel: Arc::downgrade(&panel) })
    }

    /// The middle of the window while no workspace is open.
    pub(super) fn show_workspace_choice(
        &mut self,
        ctx: &egui::Context,
        login: Option<crate::local_account::AccountFrame>,
    ) {
        let setup_required = self.local_account.sign_in.setup_required() == Some(true);
        let (text, technical) = handshake_app_state_workspace::choice::line(
            &self.workspaces.opening,
            &self.workspaces.list,
            conditions!(self),
            setup_required,
        );
        let allow_actions = !self.capturing_snapshot;
        let editor = if allow_actions { self.disconnected_code_panel() } else { None };
        if allow_actions && editor.is_none() {
            self.workspaces.editor = None;
        }
        let failed = matches!(self.workspaces.list.fetch_state(), FetchState::Error(_));
        let loaded = matches!(self.workspaces.list.fetch_state(), FetchState::Idle);
        let mut refetch = false;
        egui::CentralPanel::default().show(ctx, |ui| {
            let signed_in = self.local_account.context().is_some_and(|account| account.is_active());
            let first = signed_in && loaded && self.workspaces.list.projects().is_empty();
            let height = if login.is_some() { Some(256.0) } else if first { Some(132.0) } else { None };
            let content = |ui: &mut egui::Ui| {
                let line = ui.label(text);
                crate::accessibility::emit_interactive_node(ctx, line.id, "workspace-choice.line");
                if let Some(frame) = login {
                    self.show_account_controls(ui, frame);
                } else if first {
                    self.local_account.show_first_workspace(ui, allow_actions);
                }
                if signed_in && failed {
                    let again = ui.button("Try again");
                    crate::accessibility::emit_interactive_node(ctx, again.id, "workspace-choice.try-again");
                    refetch = allow_actions && again.clicked();
                }
                if let Some(technical) = technical {
                    crate::waiting_items::details_fold(ui, "workspace-choice.details", |ui| { ui.label(technical); });
                }
            };
            if let Some(height) = height {
                crate::local_account::account_form(ui, height, content);
            } else {
                content(ui);
            }
            if let Some(panel) = editor {
                ui.label("You can keep editing here. Save is unavailable until this workspace reopens.");
                panel.show_local_input(ui);
            }
        });
        if refetch {
            self.refetch_workspaces();
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, "workspace-choice.try-again");
        }
    }

    pub(super) fn show_project_tabs(&mut self, ctx: &egui::Context) -> Option<String> {
        let palette = self.current_theme.palette();
        let colors = ProjectTabColors {
            bar_bg: palette.bg, active_bg: palette.accent_soft, inactive_bg: palette.surface,
            hover_bg: palette.raised_bg(), text: palette.text,
            disabled_text: palette.text_subtle, accent: palette.accent, error: palette.error_text,
        };
        let account = self.local_account.context().cloned();
        let open = self.workspace_is_open().then_some(self.active_project_id.as_str());
        let project = open.and_then(|open| self.workspaces.list.projects().iter().find(|p| p.id == open).cloned());
        let available = project.is_some();
        let switched = egui::TopBottomPanel::top("handshake_project_tabs")
            .exact_height(PROJECT_TAB_BAR_HEIGHT)
            .show(ctx, |ui| {
                if !available {
                    return project_tabs::show(ui, &self.workspaces.list, colors);
                }
                ui.horizontal(|ui| {
                    self.browser_import.trigger(ui, self.capturing_snapshot);
                    project_tabs::show(ui, &self.workspaces.list, colors)
                }).inner
            }).inner;
        if let Some(runtime) = self.runtime_handle.clone() {
            self.browser_import.show(
                ctx, &runtime, account, &self.rich_doc_base_url, project.as_ref(), self.capturing_snapshot,
            );
        }
        switched
    }
}
