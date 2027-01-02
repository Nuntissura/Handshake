//! The page "Relevant Memory": what is remembered about the place where the person is, and where it is from.

use egui::accesskit;
use handshake_app_state_relevant_memory::{Act, Failure, Item, Kind, Pack, Reading, Source, State, TOKENS};

use crate::accessibility::emit_interactive_node;
use crate::project_tree::stable_part;
use crate::theme::HsPalette;

pub const RELEVANT_MEMORY_PANEL_AUTHOR_ID: &str = "relevant-memory-panel";
pub const RELEVANT_MEMORY_LIST_AUTHOR_ID: &str = "relevant-memory-list";
pub const RELEVANT_MEMORY_REFRESH_AUTHOR_ID: &str = "editor.fems.memorypack-refresh";
pub const RELEVANT_MEMORY_STATUS_AUTHOR_ID: &str = "editor.fems.memorypack-status";

fn item_author_id(id: &str) -> String {
    format!("mem-item-{}", stable_part(id))
}

fn source_author_id(id: &str) -> String {
    format!("mem-source-{}", stable_part(id))
}

#[derive(Default)]
pub struct RelevantMemoryPanel {
    pub state: State,
    pub acts: Vec<Act>,
    /// The person wants to see where a memory is from.
    pub opened: Option<Source>,
}

/// One word for a model that reads the page.
pub fn state_name(reading: &Reading) -> &'static str {
    match reading {
        Reading::Never => "idle",
        Reading::Running => "loading",
        Reading::Done(pack) if pack.items.is_empty() => "empty",
        Reading::Done(_) => "ready",
        Reading::Failed(_) => "error",
    }
}

impl RelevantMemoryPanel {
    pub fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        let id = egui::Id::new(RELEVANT_MEMORY_PANEL_AUTHOR_ID);
        let shown = ui.scope_builder(egui::UiBuilder::new().id_salt(id), |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Relevant Memory").strong().color(palette.text));
                let is_idle = !matches!(self.state.reading(), Reading::Running);
                let refresh = ui.add_enabled(is_idle, egui::Button::new("Refresh"));
                emit_interactive_node(ui.ctx(), refresh.id, RELEVANT_MEMORY_REFRESH_AUTHOR_ID);
                if refresh.clicked() {
                    self.acts.push(Act::Refresh);
                }
            });
            ui.separator();
            self.show_status(ui);
            self.show_reading(ui, palette);
        });
        ui.ctx().accesskit_node_builder(shown.response.id, |node| {
            node.set_role(accesskit::Role::GenericContainer);
            node.set_author_id(RELEVANT_MEMORY_PANEL_AUTHOR_ID.to_owned());
            node.set_label("Relevant Memory".to_owned());
        });
    }

    fn show_status(&self, ui: &mut egui::Ui) {
        let place = self.state.place().map_or_else(|| "none".to_owned(), |place| place.key());
        let more = match self.state.reading() {
            Reading::Done(pack) => format!(";items={}", pack.items.len()),
            Reading::Failed(failure) => format!(";error={failure}"),
            _ => String::new(),
        };
        let status = format!(
            "state={};generation={};completed={};context={place}{more}",
            state_name(self.state.reading()),
            self.state.turn(),
            self.state.completed(),
        );
        let response = ui.allocate_response(egui::Vec2::ZERO, egui::Sense::hover());
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(accesskit::Role::Status);
            node.set_author_id(RELEVANT_MEMORY_STATUS_AUTHOR_ID.to_owned());
            node.set_label("Relevant Memory status".to_owned());
            node.set_value(status);
        });
    }

    fn show_reading(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        let quiet = palette.text_subtle;
        match self.state.reading() {
            Reading::Never => {
                ui.colored_label(quiet, "Place the caret in a document to surface memory.");
            }
            Reading::Running => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.colored_label(quiet, "Loading relevant memory…");
                });
            }
            Reading::Failed(Failure::NoRoute) => {
                ui.colored_label(quiet, "Relevant Memory unavailable — FEMS read endpoint not present in this build");
            }
            Reading::Failed(failure) => {
                ui.colored_label(palette.error_text, format!("Relevant Memory error: {failure}"));
            }
            Reading::Done(pack) if pack.items.is_empty() => {
                ui.colored_label(quiet, "No relevant memory for this context");
            }
            Reading::Done(pack) => {
                if let Some(source) = show_pack(ui, palette, pack) {
                    self.opened = Some(source);
                }
            }
        }
    }
}

fn show_pack(ui: &mut egui::Ui, palette: &HsPalette, pack: &Pack) -> Option<Source> {
    if let Some(tokens) = pack.tokens {
        match pack.is_over_budget() {
            true => ui.colored_label(palette.error_text, format!("~{tokens} tokens (over the {TOKENS} budget)")),
            false => ui.colored_label(palette.text_subtle, format!("~{tokens} tokens")),
        };
    }
    if pack.is_cut {
        ui.colored_label(palette.text_subtle, format!("(truncated to {} items)", pack.items.len()));
    }
    let mut opened = None;
    let id = egui::Id::new(RELEVANT_MEMORY_LIST_AUTHOR_ID);
    let shown = ui.scope_builder(egui::UiBuilder::new().id_salt(id), |ui| {
        // Two nodes of one name would be one node with two parents.
        let mut names = std::collections::HashSet::new();
        for kind in Kind::ALL {
            let items: Vec<&Item> = pack
                .items
                .iter()
                .filter(|item| item.kind == kind && names.insert(item_author_id(&item.id)))
                .collect();
            if items.is_empty() {
                continue;
            }
            let header = format!("{} ({})", kind.title(), items.len());
            egui::CollapsingHeader::new(egui::RichText::new(header).color(palette.text))
                .id_salt(format!("relevant-memory-section-{}", kind.name()))
                .default_open(true)
                .show(ui, |ui| {
                    for item in items {
                        if show_item(ui, palette, item) {
                            opened = item.source.clone();
                        }
                    }
                });
        }
    });
    ui.ctx().accesskit_node_builder(shown.response.id, |node| {
        node.set_role(accesskit::Role::List);
        node.set_author_id(RELEVANT_MEMORY_LIST_AUTHOR_ID.to_owned());
        node.set_label("Relevant memory items".to_owned());
    });
    opened
}

/// Whether the person wants to go to its source.
fn show_item(ui: &mut egui::Ui, palette: &HsPalette, item: &Item) -> bool {
    let id = egui::Id::new(item_author_id(&item.id));
    let shown = ui.scope_builder(egui::UiBuilder::new().id_salt(id), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(format!("[{}]", item.kind.badge())).color(palette.accent).small());
            ui.label(egui::RichText::new(&item.summary).color(palette.text));
            if let Some(score) = item.score {
                ui.label(egui::RichText::new(format!("{score:.2}")).color(palette.text_subtle).small());
            }
        });
        let color = if item.source.is_some() { palette.accent } else { palette.text_subtle };
        let button = egui::Button::new(egui::RichText::new("Go to source").color(color)).small();
        let button = ui.add_enabled(item.source.is_some(), button);
        emit_interactive_node(ui.ctx(), button.id, &source_author_id(&item.id));
        match &item.source {
            Some(source) => button.on_hover_text(source.describe()).clicked(),
            None => false,
        }
    });
    ui.ctx().accesskit_node_builder(shown.response.id, |node| {
        node.set_role(accesskit::Role::ListItem);
        node.set_author_id(item_author_id(&item.id));
        node.set_label(item.summary.clone());
    });
    shown.inner
}
