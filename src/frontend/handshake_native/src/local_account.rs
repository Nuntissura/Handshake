//! The sign-in controls of the egui app. The sign-in itself is in `handshake_app_state_session`; its calls are made by
//! `handshake_backend_account`.

use std::sync::{Arc, Weak};

use handshake_app_state_session::sign_in::Job;
use handshake_app_state_session::{Action, SignIn};
pub use handshake_app_state_session::{
    AuthenticatedContext, SignInLifetime, SignInSettings, SignInStatus, DEFAULT_SIGN_IN_MINUTES,
};

use crate::mcp::argus::acknowledge_action_effect_allow_target_transition as acknowledge;

#[derive(Default)]
struct AccountTextCompletion {
    generation: u64,
    applied: Option<String>,
}

impl AccountTextCompletion {
    fn invalidate(&mut self) {
        if let Some(mut applied) = self.applied.take() {
            zeroize::Zeroize::zeroize(&mut applied);
        }
        self.generation = self.generation.saturating_add(1);
    }

    fn reconcile(&mut self, value: &str) {
        if self.applied.as_deref().is_some_and(|applied| applied != value) {
            self.invalidate();
        }
    }

    fn record_application(&mut self, value: &str) {
        let can_advance = self.generation.checked_add(1).is_some();
        self.invalidate();
        if can_advance { self.applied = Some(value.to_owned()); }
    }
}

fn account_text_edit(
    ui: &mut egui::Ui,
    label: &str,
    author_id: &str,
    value: &mut String,
    completion: &mut AccountTextCompletion,
    allow_actions: bool,
    editable: bool,
) {
    completion.reconcile(value);
    let id = egui::Id::new(author_id);
    let replacement = (allow_actions && editable).then(|| crate::mcp::accesskit_string_set_value(ui, id)).flatten();
    let label = ui.label(label);
    let response = ui.add_enabled(editable, egui::TextEdit::singleline(value)
        .id(id).desired_width(account_field_width(ui))).labelled_by(label.id);
    if let Some(replacement) = replacement {
        *value = replacement;
        completion.record_application(value);
        ui.ctx().request_repaint();
    } else {
        completion.reconcile(value);
    }
    crate::accessibility::emit_interactive_node(ui.ctx(), response.id, author_id);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.add_action(egui::accesskit::Action::SetValue);
        node.set_value(value.clone());
    });
    let observer = crate::mcp::action::set_value_completion_author_id(author_id);
    let token = crate::mcp::action::serialize_set_value_completion(
        author_id, completion.generation, completion.applied.as_deref());
    ui.ctx().accesskit_node_builder(egui::Id::new(&observer), |node| {
        node.set_role(egui::accesskit::Role::Status);
        node.set_author_id(observer);
        node.set_label("Account input completion");
        if let Some(token) = token { node.set_value(token); }
    });
}

fn account_password_edit(ui: &mut egui::Ui, password: &mut String, allow_actions: bool, editable: bool) {
    let id = egui::Id::new("account.password");
    if allow_actions && editable {
        if let Some(replacement) = crate::mcp::accesskit_string_set_value(ui, id) {
            zeroize::Zeroize::zeroize(password);
            *password = replacement;
            crate::mcp::argus::acknowledge_secret_set_value(
                ui.ctx(), "account.password", id, password);
        }
    }
    let label = ui.label("Password");
    let response = ui.add_enabled(editable, egui::TextEdit::singleline(password)
        .id(id).desired_width(account_field_width(ui)).password(true)).labelled_by(label.id);
    crate::accessibility::emit_interactive_node(ui.ctx(), response.id, "account.password");
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.add_action(egui::accesskit::Action::SetValue);
        node.set_value("");
    });
}

#[derive(Default)]
pub struct AccountUi {
    pub sign_in: SignIn,
    account_name_completion: AccountTextCompletion,
    workspace_name_completion: AccountTextCompletion,
    completion_owner: Option<Weak<AuthenticatedContext>>,
    completion_owner_active: bool,
}

fn account_field_width(ui: &egui::Ui) -> f32 {
    if ui.layout().is_horizontal() {
        150.0
    } else {
        (ui.available_width() - 8.0).clamp(0.0, 352.0)
    }
}

/// What the sign-in does by itself this frame, chosen before any account control is drawn.
pub(crate) struct AccountFrame(Option<Action>);

/// Use the available width on small windows. Keep errors and confirmation controls
/// reachable even when the frame is shorter than the form.
pub(crate) fn account_form(ui: &mut egui::Ui, height: f32, content: impl FnOnce(&mut egui::Ui)) {
    let offset = ((ui.available_height() - height) * 0.5).max(0.0);
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        ui.add_space(offset);
        let width = ui.available_width().min(360.0);
        ui.vertical_centered(|ui| {
            ui.allocate_ui_with_layout(egui::vec2(width, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.spacing_mut().interact_size.y = 28.0;
                content(ui);
            });
        });
    });
}

fn button(ui: &mut egui::Ui, enabled: bool, text: &str, author_id: &str, allow_actions: bool) -> bool {
    let response = ui.add_enabled(enabled, egui::Button::new(text));
    crate::accessibility::emit_interactive_node(ui.ctx(), response.id, author_id);
    allow_actions && response.clicked()
}

fn line(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>, author_id: &str) -> egui::Response {
    let response = ui.label(text);
    crate::accessibility::emit_interactive_node(ui.ctx(), response.id, author_id);
    response
}

fn carry_out(job: Job, runtime: &tokio::runtime::Handle, ctx: &egui::Context) {
    let repaint = ctx.clone();
    runtime.spawn(async move {
        handshake_backend_account::run(job).await;
        repaint.request_repaint();
    });
}

impl AccountUi {
    pub fn context(&self) -> Option<&Arc<AuthenticatedContext>> {
        self.sign_in.context()
    }

    fn refresh_text_completions(&mut self) {
        let context = self.sign_in.context();
        let same_owner = match (&self.completion_owner, context) {
            (None, None) => true,
            (Some(previous), Some(current)) => Weak::ptr_eq(previous, &Arc::downgrade(current)),
            _ => false,
        };
        let active = context.is_some_and(|context| context.is_active());
        if !same_owner || active != self.completion_owner_active {
            self.account_name_completion.invalidate();
            self.workspace_name_completion.invalidate();
            self.completion_owner = context.map(Arc::downgrade);
            self.completion_owner_active = active;
        }
        self.account_name_completion.reconcile(&self.sign_in.account_name);
        self.workspace_name_completion.reconcile(&self.sign_in.workspace_name);
    }

    /// The name field and the button for the first workspace, shown where no workspace exists yet.
    pub fn show_first_workspace(&mut self, ui: &mut egui::Ui, allow_actions: bool) {
        ui.vertical(|ui| {
            account_text_edit(ui, "Workspace name", "account.first-workspace-name",
                &mut self.sign_in.workspace_name, &mut self.workspace_name_completion, allow_actions, true);
            let enabled = self.sign_in.can_create_first_workspace();
            if button(ui, enabled, "Create workspace", "account.create-first-workspace", allow_actions) {
                self.sign_in.request_first_workspace();
                ui.ctx().request_repaint();
                acknowledge(ui.ctx(), "account.create-first-workspace");
            }
        });
    }

    pub(crate) fn show_menu_error(&self, ui: &mut egui::Ui) {
        if let (Some(_), Some(error)) = (self.sign_in.context(), self.sign_in.error()) {
            let text = egui::RichText::new(error).color(ui.visuals().error_fg_color);
            let line = ui.add(egui::Label::new(text).wrap());
            crate::accessibility::emit_interactive_node(ui.ctx(), line.id, "account.menu-error");
        }
    }

    pub(crate) fn prepare_frame(
        &mut self,
        runtime: Option<&tokio::runtime::Handle>,
        allow_actions: bool,
    ) -> AccountFrame {
        self.refresh_text_completions();
        let action = if allow_actions { self.sign_in.update(runtime.is_some()) } else { None };
        self.refresh_text_completions();
        AccountFrame(action)
    }

    pub(crate) fn schedule_expiry(&self, ctx: &egui::Context) {
        if let Some(remaining) = self.sign_in.wake_after() {
            ctx.request_repaint_after(remaining);
        }
    }

    pub(crate) fn set_sign_in_lifetime(
        &mut self,
        choice: SignInLifetime,
        backend: &str,
        runtime: Option<&tokio::runtime::Handle>,
        ctx: &egui::Context,
    ) -> bool {
        let Some(runtime) = runtime else {
            self.sign_in.refuse_lifetime_without_runtime();
            return false;
        };
        let Some(job) = self.sign_in.begin_lifetime(choice, backend) else { return false };
        carry_out(job, runtime, ctx);
        true
    }

    pub(crate) fn show_frame(
        &mut self,
        ui: &mut egui::Ui,
        backend: &str,
        channel: String,
        runtime: Option<&tokio::runtime::Handle>,
        allow_actions: bool,
        AccountFrame(mut action): AccountFrame,
    ) {
        let context = ui.ctx().clone();
        let ctx = &context;
        let mut pressed = None;
        if self.sign_in.context().is_some() {
            let account_error = self.sign_in.error().map(str::to_owned);
            let pending = self.sign_in.is_pending();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().interact_size.y = 24.0;
                let label = egui::RichText::new("Account");
                let label = if account_error.is_some() { label.color(ui.visuals().error_fg_color) } else { label };
                let (response, menu) = egui::containers::menu::MenuButton::new(label)
                    .config(egui::containers::menu::MenuConfig::new()
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside))
                    .ui(ui, |ui| {
                        let width = (ctx.content_rect().width() - 32.0).clamp(0.0, 360.0);
                        ui.set_width(width);
                        let height = (ctx.content_rect().bottom() - ui.cursor().top() - 16.0).max(0.0);
                        egui::ScrollArea::vertical()
                            .id_salt("account-menu-scroll")
                            .max_height(height)
                            .min_scrolled_height(height)
                            .auto_shrink([false, true])
                            .show(ui, |ui| pressed = self.show_controls(ui, allow_actions));
                    });
                crate::accessibility::emit_interactive_node(ctx, response.id, "account.menu");
                if allow_actions && response.clicked() {
                    acknowledge(ctx, "account.menu");
                }
                if pending && menu.is_none() { ui.spinner(); }
                if let Some(error) = &account_error {
                    ctx.accesskit_node_builder(response.id, |node| node.set_description(error.clone()));
                }
            });
        } else {
            pressed = self.show_controls(ui, allow_actions);
        }
        if !allow_actions {
            return;
        }
        if let Some((chosen, _)) = pressed {
            action = Some(chosen);
        }
        if let Some(action) = self.sign_in.settle(action, pressed.is_some()) {
            let Some(runtime) = runtime else {
                self.sign_in.refuse_without_runtime();
                return;
            };
            if let Some(job) = self.sign_in.begin(action, backend, channel) {
                carry_out(job, runtime, ctx);
            }
            self.refresh_text_completions();
        } else if pressed.is_some() {
            ctx.request_repaint();
        }
        if let Some((_, author_id)) = pressed {
            acknowledge(ctx, author_id);
        }
    }

    /// Returns the action that was pressed, with the control that was used for it.
    fn show_controls(&mut self, ui: &mut egui::Ui, allow_actions: bool) -> Option<(Action, &'static str)> {
        ui.scope(|ui| {
            if self.sign_in.context().is_none() {
                let pressed = self.show_signed_out(ui, allow_actions);
                return self.show_state(ui, allow_actions).or(pressed);
            }
            // First in the menu: what comes after the rest can lie below its edge. While the question stands, only it.
            let asks = self.sign_in.asks_to_discard();
            let pressed = self.show_state(ui, allow_actions);
            if asks { pressed } else { pressed.or_else(|| self.show_signed_in(ui, allow_actions)) }
        }).inner
    }

    /// The question before unsaved edits go, what is waited for, and what failed.
    fn show_state(&mut self, ui: &mut egui::Ui, allow_actions: bool) -> Option<(Action, &'static str)> {
        let mut pressed = None;
        if self.sign_in.asks_to_discard() {
            line(ui, "Continuing discards unsaved workspace edits. Cancel to keep them.", "account.discard-question");
            let confirm = if self.sign_in.context().is_some() {
                "Discard edits and log out"
            } else {
                "Discard edits and log in"
            };
            if button(ui, true, confirm, "account.confirm-discard", allow_actions) {
                pressed = Some((self.sign_in.confirm_discard(), "account.confirm-discard"));
            }
            if button(ui, true, "Cancel", "account.cancel-discard", allow_actions) {
                self.sign_in.cancel_discard();
                acknowledge(ui.ctx(), "account.cancel-discard");
            }
        }
        if self.sign_in.is_pending() {
            ui.spinner();
            line(ui, "Waiting for the backend to answer.", "account.pending");
        }
        if self.sign_in.is_held() {
            ui.spinner();
            line(ui, "The backend does not answer yet. This is sent as soon as it does.", "account.waiting");
            if button(ui, true, "Cancel", "account.cancel-waiting", allow_actions) {
                self.sign_in.cancel_held();
                acknowledge(ui.ctx(), "account.cancel-waiting");
            }
        }
        if let Some(error) = self.sign_in.error() {
            line(ui, error, "account.error");
        }
        pressed
    }

    fn show_signed_in(&mut self, ui: &mut egui::Ui, allow_actions: bool) -> Option<(Action, &'static str)> {
        let mut pressed = None;
        let idle = !self.sign_in.is_pending();
        let current = line(ui, "Signed in", "account.current");
        if let Some(context) = self.sign_in.context() {
            current.on_hover_text(format!("Account {} · Space {}", context.account_id, context.access_space_id));
        }
        if button(ui, idle, "Check session", "account.check-session", allow_actions) {
            pressed = Some((Action::CheckSession, "account.check-session"));
        }
        if button(ui, idle, "Log out", "account.logout", allow_actions) {
            self.sign_in.ask_log_out();
            ui.ctx().request_repaint();
            acknowledge(ui.ctx(), "account.logout");
        }
        account_text_edit(ui, "New workspace name", "account.workspace-name",
            &mut self.sign_in.workspace_name, &mut self.workspace_name_completion, allow_actions, true);
        let named = !self.sign_in.workspace_name.trim().is_empty();
        if button(ui, idle && named, "Create workspace", "account.create-workspace", allow_actions) {
            pressed = Some((Action::CreateWorkspace, "account.create-workspace"));
        }
        pressed
    }

    fn show_signed_out(&mut self, ui: &mut egui::Ui, allow_actions: bool) -> Option<(Action, &'static str)> {
        let mut pressed = None;
        // What a held press will send must not change under it, so the fields are closed until it is sent or cancelled.
        let held = self.sign_in.is_held();
        let can_press = !self.sign_in.is_pending() && !held;
        let first_account = self.sign_in.setup_required() == Some(true);
        let text = match self.sign_in.setup_required() {
            Some(true) => "No account exists yet. Create the first account. Password: at least 12 characters.",
            Some(false) if self.sign_in.account_was_created() => "The account was created. Log in now.",
            Some(false) => "Log in to your account.",
            None => "Log in or choose \"Check setup\" if you have no account.",
        };
        let status = line(ui, text, "account.sign-in-line");
        if first_account {
            status.on_hover_text("Password: 12–1024 UTF-8 bytes");
        }
        account_text_edit(ui, "Account name", "account.name", &mut self.sign_in.account_name,
            &mut self.account_name_completion, allow_actions, !held);
        account_password_edit(ui, &mut self.sign_in.password, allow_actions, !held);
        let submit = if first_account { "Create the first account" } else { "Log in" };
        if button(ui, can_press, submit, "account.submit", allow_actions) {
            match self.sign_in.submit() {
                Some(action) => pressed = Some((action, "account.submit")),
                None => acknowledge(ui.ctx(), "account.submit"),
            }
        }
        if button(ui, can_press, "Check setup", "account.check-setup", allow_actions) {
            pressed = Some((Action::CheckSetup, "account.check-setup"));
        }
        pressed
    }

    /// Runs once after pending saves, while the app still has its channel and runtime.
    pub(crate) fn end_owned_session(
        &mut self,
        backend: &str,
        runtime: &tokio::runtime::Runtime,
        deadline: std::time::Instant,
    ) {
        let Some(context) = self.sign_in.close(deadline) else { return };
        if !runtime.block_on(handshake_backend_account::logout_before(deadline, backend, &context)) {
            tracing::warn!("Could not confirm account logout before closing");
        }
    }
}
