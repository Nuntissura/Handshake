//! Draws wiki pages. The state is in `handshake_app_state_wiki`; here lives only what is being typed.

use std::collections::HashMap;
use std::time::Instant;

use egui::accesskit;
use egui::{Sense, Vec2};
use handshake_app_state_operations::observed::{Channel, Observed, TargetMode};
use handshake_app_state_wiki::{Act, Content, News, Note, Page, Saving, Wiki};
use sha2::{Digest, Sha256};

use crate::mcp::action::{accesskit_string_set_value, serialize_set_value_completion, set_value_completion_author_id};
use crate::theme::HsPalette;

/// A longer page would hold up the frame, so only its start is drawn.
const CONTENT_DISPLAY_CAP: usize = 50 * 1024;

/// The longest note, in bytes.
pub const NOTE_CAP: usize = 50 * 1024;

fn author(part: &str, id: &str) -> String {
    format!("wiki.{part}.{}", crate::project_tree::stable_part(id))
}

/// A note that is being typed.
#[derive(Debug, Default)]
struct PageView {
    draft: Option<String>,
    /// Counts the drafts, so a late request for an earlier one cannot reach this one.
    drafts: u64,
    action: Observed,
    /// How often a model set the text of this draft, and to what.
    set: (u64, Option<String>),
}

#[derive(Debug, Default)]
pub struct WikiView {
    pages: HashMap<String, PageView>,
}

/// One page with the workspace that it belongs to.
#[derive(Clone, Copy)]
struct Place<'a> {
    workspace: &'a str,
    id: &'a str,
}

impl PageView {
    fn semantic(&self, place: Place, action: &str) -> String {
        serde_json::json!({
            "action": action,
            "draft": self.drafts,
            "draft_sha256": format!("{:x}", Sha256::digest(self.draft.as_deref().unwrap_or_default())),
            "projection_id": place.id,
            "workspace_id": place.workspace,
        })
        .to_string()
    }

    fn done(&mut self, place: Place, action: &str, note: Option<&Note>) {
        self.action.applied(detail(place, action, note));
    }
}

fn detail(place: Place, action: &str, note: Option<&Note>) -> String {
    serde_json::json!({
        "action": action,
        "overlay_id": note.map(|note| note.id.as_str()),
        "projection_id": place.id,
        "workspace_id": place.workspace,
        "write_count": u8::from(note.is_some()),
    })
    .to_string()
}

fn with_channel<R>(place: Place, act: impl FnOnce(&Channel) -> R) -> R {
    let context =
        format!("wiki/{}/{}", crate::project_tree::stable_part(place.workspace), crate::project_tree::stable_part(place.id));
    let observer = author("action-status", place.id);
    act(&Channel { effect: "wiki-overlay-action", context: &context, observer: &observer, label: "Wiki action status" })
}

impl WikiView {
    pub(crate) fn clear(&mut self) {
        self.pages.clear();
    }

    pub(crate) fn keep(&mut self, state: &Wiki) {
        self.pages.retain(|id, _| state.page(id).is_some());
    }

    pub(crate) fn take(&mut self, workspace: &str, news: &News) {
        let (News::Saved { page: id, .. } | News::NotSaved { page: id, .. }) = news;
        let Some(view) = self.pages.get_mut(id) else { return };
        let place = Place { workspace, id };
        match news {
            News::Saved { note, .. } => {
                view.draft = None;
                view.done(place, "save", Some(note));
            }
            News::NotSaved { written, error, .. } => {
                let kind = if written.is_some() { "wiki_save_readback" } else { "wiki_save_transport" };
                let line = error.split(|c: char| c.is_control() || c.is_whitespace()).collect::<Vec<_>>().join(" ");
                view.action.failed(format!("{kind}: {}", start_of(&line, 768)), Some(detail(place, "save", written.as_ref())));
            }
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette, state: &Wiki, id: &str) -> Option<Act> {
        let place = Place { workspace: state.workspace(), id };
        let Some(page) = state.page(id) else {
            show_loading(ui, palette);
            return Some(Act::Show(id.to_owned()));
        };
        let view = self.pages.entry(id.to_owned()).or_default();
        let act = view.show(ui, palette, place, page);
        if let Some(value) = with_channel(place, |channel| view.action.observer_value(channel)) {
            let observer = author("action-status", id);
            emit_status_accesskit(ui, egui::Id::new(&observer), &observer, "Wiki action status", &value);
        }
        act
    }
}

fn show_loading(ui: &mut egui::Ui, palette: &HsPalette) {
    ui.horizontal(|ui| {
        // The spinner asks for the next frame itself.
        ui.add(egui::Spinner::new());
        ui.colored_label(palette.text_subtle, "Loading wiki page…");
    });
}

impl PageView {
    fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette, place: Place, page: &Page) -> Option<Act> {
        if page.loading {
            show_loading(ui, palette);
            return None;
        }
        if let Some(error) = &page.error {
            let message = format!("Wiki page unavailable: {error}");
            let response = ui.colored_label(palette.error_text, &message);
            emit_label_accesskit(ui, response.id, &author("error", place.id), &message);
            return button(ui, true, "Retry", &author("retry", place.id), "Retry", None)
                .then(|| Act::Reload(place.id.to_owned()));
        }
        let content = page.content.as_ref()?;
        let title = ui.add(
            egui::Label::new(egui::RichText::new(&content.title).heading().color(palette.text)).sense(Sense::hover()),
        );
        emit_label_accesskit(ui, title.id, &author("title", place.id), &content.title);
        if self.draft.is_some() {
            self.show_draft(ui, palette, place, page)
        } else {
            self.show_content(ui, palette, place, page, content)
        }
    }

    /// A button that models can follow to its verdict. None while an action runs.
    fn observed_button(&mut self, ui: &mut egui::Ui, place: Place, enabled: bool, part: &str, text: &str, label: &str) -> bool {
        let semantic = self.semantic(place, part);
        let value = with_channel(place, |channel| self.action.declare(channel, TargetMode::Transient, &semantic));
        let target = author(part, place.id);
        let clicked = button(ui, enabled, text, &target, label, value.as_deref());
        clicked && self.action.begin(Instant::now(), target, semantic)
    }

    fn show_content(
        &mut self,
        ui: &mut egui::Ui,
        palette: &HsPalette,
        place: Place,
        page: &Page,
        content: &Content,
    ) -> Option<Act> {
        let mut act = None;
        let metadata = ui.horizontal(|ui| {
            if let Some(page_type) = &content.page_type {
                render_badge(ui, palette, page_type, BadgeKind::Neutral);
            }
            let status = &content.rebuild_status;
            render_badge(ui, palette, status, BadgeKind::for_rebuild_status(status));
            ui.colored_label(palette.text_subtle, format!("({} sources)", content.sources));
        });
        let value = format!(
            "page_type={}; rebuild_status={}; source_count={}",
            content.page_type.as_deref().unwrap_or("unspecified"),
            content.rebuild_status,
            content.sources
        );
        emit_label_accesskit(ui, metadata.response.id, &author("metadata", place.id), &value);
        ui.separator();

        let shown = start_of(&content.text, CONTENT_DISPLAY_CAP);
        let area = egui::ScrollArea::vertical()
            .id_salt(author("content", place.id))
            .max_height(ui.available_height() - 40.0)
            .show(ui, |ui| {
                if shown.trim().is_empty() {
                    ui.colored_label(palette.text_subtle, "No rendered wiki content.");
                } else {
                    let blocks = crate::rich_editor::markdown_render::parse_markdown(shown);
                    crate::rich_editor::markdown_render::render_blocks(ui, &blocks);
                }
            });
        emit_document_accesskit(ui, area.id, &author("content", place.id), shown);
        if shown.len() < content.text.len() {
            let message = format!(
                "Showing first {} of {} bytes (open the source blocks for the full page).",
                shown.len(),
                content.text.len()
            );
            ui.colored_label(palette.text_subtle, message);
        }

        if !content.notes.is_empty() {
            let heading = format!("Overlay annotations ({})", content.notes.len());
            let response = ui.label(egui::RichText::new(&heading).strong());
            emit_label_accesskit(ui, response.id, &author("overlays", place.id), &heading);
            for note in &content.notes {
                let response = ui.label(format!("• {}", note.text));
                emit_label_accesskit(ui, response.id, &author("overlay", &note.id), &note.text);
            }
        }
        if content.is_stale {
            let message = if content.page_type.is_some() {
                "Stale — this typed page is behind its sources. Refresh it through the project wiki engine."
            } else {
                "Stale — this projection is behind its source blocks. Rebuild to refresh."
            };
            let response = ui.colored_label(palette.error_text, format!("⚠ {message}"));
            emit_label_accesskit(ui, response.id, &author("stale", place.id), message);
        }
        ui.separator();

        if !self.action.is_pending() {
            ui.horizontal(|ui| {
                if self.observed_button(ui, place, true, "edit", "Edit overlay", "Edit overlay") {
                    self.draft = Some(String::new());
                    self.drafts += 1;
                    self.set = (0, None);
                    self.done(place, "edit", None);
                }
                if content.page_type.is_none()
                    && button(ui, true, "Rebuild", &author("rebuild", place.id), "Rebuild projection", None)
                {
                    act = Some(Act::Rebuild(place.id.to_owned()));
                }
            });
        }
        if content.page_type.is_some() {
            ui.colored_label(palette.text_subtle, "Typed project-wiki pages are rebuilt by the project wiki engine.");
        }
        if let Some(error) = &page.rebuild_error {
            let message = format!("Rebuild failed: {error}");
            let response = ui.colored_label(palette.error_text, &message);
            emit_label_accesskit(ui, response.id, &author("error", place.id), &message);
        }
        ui.colored_label(
            palette.text_subtle,
            "Read-only projection — rendered from the source blocks. \
             Your note is saved as an overlay annotation (the source content is edited via its blocks).",
        );
        act
    }

    fn show_draft(&mut self, ui: &mut egui::Ui, palette: &HsPalette, place: Place, page: &Page) -> Option<Act> {
        let mut act = None;
        ui.colored_label(palette.text_subtle, "New overlay annotation (saved alongside the page):");
        let is_open = page.saving.is_open() && !self.action.is_pending();
        if !self.action.is_pending() {
            ui.horizontal(|ui| {
                let can_save = is_open && self.draft.as_deref().is_some_and(|draft| !draft.trim().is_empty());
                let text = if matches!(page.saving, Saving::Unread(..)) { "Saved" } else { "Save" };
                if self.observed_button(ui, place, can_save, "save", text, "Save overlay") {
                    let text = self.draft.clone().unwrap_or_default();
                    act = Some(Act::Save { page: place.id.to_owned(), text });
                }
                if !self.action.is_pending()
                    && self.observed_button(ui, place, is_open, "cancel", "Cancel", "Cancel edit")
                {
                    self.draft = None;
                    self.done(place, "cancel", None);
                }
            });
        }
        match &page.saving {
            Saving::Idle => {}
            Saving::Writing(_) => {
                ui.colored_label(palette.text_subtle, "Saving…");
            }
            Saving::Reading(_) => {
                ui.colored_label(palette.text_subtle, "Overlay saved. Reloading the page; no second write will be sent.");
            }
            Saving::Unread(..) => {
                ui.colored_label(
                    palette.text_subtle,
                    "Overlay saved, but the page reload failed. Cancel cannot undo the saved overlay.",
                );
                if button(ui, true, "Retry Reload", &author("retry", place.id), "Retry overlay reload", None) {
                    act = Some(Act::ReadAgain(place.id.to_owned()));
                }
            }
            Saving::Failed(_) => {}
        }
        let error = match &page.saving {
            Saving::Failed(error) => Some(format!("Save failed: {error}")),
            Saving::Unread(_, error) => Some(format!("Reload failed after the overlay was saved: {error}")),
            _ => None,
        };
        if let Some(message) = error {
            let response = ui.colored_label(palette.error_text, &message);
            emit_label_accesskit(ui, response.id, &author("error", place.id), &message);
        }

        let Some(draft) = &mut self.draft else { return act };
        let target = author("edit-area", place.id);
        let area = egui::ScrollArea::vertical()
            .id_salt((target.as_str(), self.drafts))
            .max_height(ui.available_height() - 10.0)
            .show(ui, |ui| {
                ui.add_enabled_ui(is_open, |ui| {
                    let size = Vec2::new(ui.available_width(), ui.available_height().max(120.0));
                    ui.add_sized(size, egui::TextEdit::multiline(draft).hint_text("Write an overlay note…"))
                })
                .inner
            })
            .inner;
        draft.truncate(start_of(draft, NOTE_CAP).len());
        if let Some(text) = accesskit_string_set_value(ui, area.id).filter(|_| is_open) {
            *draft = start_of(&text, NOTE_CAP).to_owned();
            self.set = (self.set.0 + 1, Some(draft.clone()));
        }
        emit_multiline_input_accesskit(ui, area.id, &target, "Overlay annotation", draft, is_open);
        if let Some(value) = serialize_set_value_completion(&target, self.set.0, self.set.1.as_deref()) {
            let observer = set_value_completion_author_id(&target);
            emit_status_accesskit(
                ui,
                egui::Id::new(&observer),
                &observer,
                "Overlay annotation set-value completion",
                &value,
            );
        }
        act
    }
}

/// A whole number of characters, at most `max` bytes.
fn start_of(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn button(ui: &mut egui::Ui, enabled: bool, text: &str, author_id: &str, label: &str, value: Option<&str>) -> bool {
    let response = ui.add_enabled(enabled, egui::Button::new(text));
    emit_button_accesskit_value(ui, response.id, author_id, label, value);
    enabled && (response.clicked() || accesskit_clicked(ui, response.id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BadgeKind {
    /// Neutral chip (page_type), accent-soft background.
    Neutral,
    /// Green — fresh / ok.
    Ok,
    /// Attention — stale / rebuilding (accent, not red: it is recoverable).
    Attention,
    /// Red — failed.
    Error,
}

impl BadgeKind {
    fn for_rebuild_status(status: &str) -> Self {
        match status.to_ascii_lowercase().as_str() {
            "fresh" | "ok" | "ready" => BadgeKind::Ok,
            "failed" | "error" => BadgeKind::Error,
            // stale / rebuilding / unknown -> attention.
            _ => BadgeKind::Attention,
        }
    }

    /// `(background, foreground)` from the shared palette (no hardcoded hex).
    fn colors(self, palette: &HsPalette) -> (egui::Color32, egui::Color32) {
        match self {
            BadgeKind::Neutral => (palette.accent_soft, palette.accent),
            BadgeKind::Ok => (palette.success_bg, palette.success_text),
            BadgeKind::Attention => (palette.accent_soft, palette.accent),
            BadgeKind::Error => (palette.error_bg, palette.error_text),
        }
    }
}

/// Render a small rounded badge chip with `label`, coloured by `kind` from the shared theme. Cosmetic
/// (no AccessKit node — the meaning is carried by the title/content/badge text the agent reads).
fn render_badge(ui: &mut egui::Ui, palette: &HsPalette, label: &str, kind: BadgeKind) {
    let (bg, fg) = kind.colors(palette);
    egui::Frame::new()
        .fill(bg)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .corner_radius(4.0)
        .show(ui, |ui| {
            ui.colored_label(fg, label);
        });
}

/// Emit a label's live AccessKit node (Role::Label + author_id + the label text).
fn emit_label_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Label);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        // Keep the exact machine-readable summary available as a value even when this node wraps a
        // horizontal row whose visual child labels would otherwise be concatenated by AccessKit.
        node.set_value(label.clone());
    });
}

/// Emit a button's live AccessKit node (Role::Button + Action::Click + author_id).
fn emit_button_accesskit_value(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    label: &str,
    value: Option<&str>,
) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    let value = value.map(str::to_owned);
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        if let Some(value) = &value {
            node.set_value(value.clone());
        }
        node.add_action(accesskit::Action::Click);
    });
}

fn emit_status_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str, value: &str) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    let value = value.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Status);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_value(value.clone());
    });
}

/// Consume a raw model-facing Click request for a custom-author-id control. This keeps the stable
/// AccessKit action path equivalent to a pointer click even when the harness or platform adapter does
/// not fold the request into egui's `Response::clicked()` bit.
fn accesskit_clicked(ui: &egui::Ui, id: egui::Id) -> bool {
    ui.input(|input| {
        input
            .accesskit_action_requests(id, accesskit::Action::Click)
            .next()
            .is_some()
    })
}

/// Emit the read-only content area's live AccessKit node (Role::Document + author_id; the rendered text
/// is exposed as the node value so a swarm agent can read the page content by id). The MT AC7 names this
/// `wiki.content.{id}` role=Document — `accesskit::Role::Document` is the field-correct 0.21.1 variant.
fn emit_document_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, content: &str) {
    let author = author_id.to_owned();
    let value = content.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Document);
        node.set_author_id(author.clone());
        node.set_value(value.clone());
    });
}

/// Emit the overlay editor's live AccessKit node (Role::MultilineTextInput + author_id). The MT AC7 names
/// the edit area role=MultiLineTextInput; `accesskit::Role::MultilineTextInput` is the field-correct
/// 0.21.1 variant (verified present in the pinned accesskit version).
fn emit_multiline_input_accesskit(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    label: &str,
    value: &str,
    enabled: bool,
) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    let value = value.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::MultilineTextInput);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_value(value.clone());
        if enabled {
            node.clear_disabled();
            node.add_action(accesskit::Action::SetValue);
        } else {
            node.set_disabled();
            node.remove_action(accesskit::Action::SetValue);
        }
    });
}
