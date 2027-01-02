//! The quick switcher in the egui host, and the calls with which any part of the app opens something.

use egui::accesskit::{Action, ActionData, Role};
use handshake_app_state_operations::quick_switcher as ids;
use handshake_app_state_quick_switcher::{Act, Hit, QuickSwitcher, Target};
use serde::Deserialize;

use crate::accessibility::emit_interactive_node;

pub const SWITCHER_DIALOG_NODE_ID: u64 = 14;
pub const SWITCHER_SEARCH_NODE_ID: u64 = 15;
pub const SWITCHER_LIST_NODE_ID: u64 = 16;
pub const SWITCHER_DIALOG_AUTHOR_ID: &str = ids::DIALOG_AUTHOR_ID;
pub const SWITCHER_SEARCH_AUTHOR_ID: &str = ids::SEARCH_AUTHOR_ID;
pub const SWITCHER_LIST_AUTHOR_ID: &str = "quick-switcher.list";
const CLOSE_AUTHOR_ID: &str = "quick-switcher.close";
const ROW_AUTHOR_ID_PREFIX: &str = "quick-switcher.option.";
pub const SWITCHER_SEARCH_ACTION_PAYLOAD_ERROR: &str =
    "quick-switcher search payload must contain only non-empty query and expected_result_author_id";

/// What a model sends with the button Search.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuickSwitcherSearchActionPayload {
    pub query: String,
    pub expected_result_author_id: String,
}

pub fn parse_search_action_payload(
    raw: &str,
) -> Result<QuickSwitcherSearchActionPayload, &'static str> {
    let mut payload = serde_json::from_str::<QuickSwitcherSearchActionPayload>(raw)
        .map_err(|_| SWITCHER_SEARCH_ACTION_PAYLOAD_ERROR)?;
    payload.query = payload.query.trim().to_owned();
    if payload.query.is_empty()
        || payload.query.len() > 256
        || !payload
            .expected_result_author_id
            .starts_with(ROW_AUTHOR_ID_PREFIX)
        || payload.expected_result_author_id.len() > 512
    {
        return Err(SWITCHER_SEARCH_ACTION_PAYLOAD_ERROR);
    }
    Ok(payload)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavDispatchOutcome {
    Opened { surface: String },
    NoTargetPane,
    Unsupported,
}

impl NavDispatchOutcome {
    pub fn opened(&self) -> bool {
        matches!(self, NavDispatchOutcome::Opened { .. })
    }

    /// What the status bar says about it.
    pub fn status_text(&self) -> String {
        match self {
            NavDispatchOutcome::Opened { surface } => format!("Opened on {surface}"),
            NavDispatchOutcome::NoTargetPane => "No pane to open the target on".to_owned(),
            NavDispatchOutcome::Unsupported => "No direct app target yet".to_owned(),
        }
    }
}

/// Opens something in the window. The calls with a pane never use another pane.
pub trait ShellNavigator {
    fn focus_pane_by_id(&mut self, pane_id: &str) -> NavDispatchOutcome;
    fn open_code_symbol_in_pane(&mut self, pane_id: &str, symbol_entity_id: &str) -> NavDispatchOutcome;
    fn open_code_location_in_pane(
        &mut self,
        pane_id: &str,
        symbol_entity_id: &str,
        byte_offset: usize,
    ) -> NavDispatchOutcome;
    fn open_loom_block_in_pane(&mut self, pane_id: &str, block_id: &str) -> NavDispatchOutcome;
    fn open_document(&mut self, document_id: &str) -> NavDispatchOutcome;
    fn open_loom_block(&mut self, block_id: &str) -> NavDispatchOutcome;
    fn open_block_collection_view(&mut self, view_block_id: &str) -> NavDispatchOutcome;
    fn open_code_symbol(&mut self, symbol_entity_id: &str) -> NavDispatchOutcome;
    fn open_work_packet(&mut self, wp_id: &str) -> NavDispatchOutcome;
    fn open_micro_task(&mut self, mt_id: &str, wp_id: Option<&str>) -> NavDispatchOutcome;
    fn open_user_manual_page(&mut self, slug: &str) -> NavDispatchOutcome;
    fn open_wiki_page(&mut self, projection_id: &str) -> NavDispatchOutcome;
}

pub fn dispatch_target(navigator: &mut dyn ShellNavigator, target: &Target) -> NavDispatchOutcome {
    match target {
        Target::Document { document_id } => navigator.open_document(document_id),
        Target::LoomBlock { block_id } => navigator.open_loom_block(block_id),
        Target::BlockCollectionView { view_block_id } => navigator.open_block_collection_view(view_block_id),
        Target::CodeSymbol { symbol_entity_id } => navigator.open_code_symbol(symbol_entity_id),
        Target::WorkPacket { wp_id } => navigator.open_work_packet(wp_id),
        Target::MicroTask { mt_id, wp_id } => navigator.open_micro_task(mt_id, wp_id.as_deref()),
        Target::UserManual { slug } => navigator.open_user_manual_page(slug),
        Target::WikiPage { projection_id } => navigator.open_wiki_page(projection_id),
        Target::Unsupported => NavDispatchOutcome::Unsupported,
    }
}

fn stable_part(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut last_dash = true; // suppress leading dashes
    for ch in value.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "item".to_owned()
    } else {
        out
    }
}

fn row_author_id(hit: &Hit) -> String {
    format!("{ROW_AUTHOR_ID_PREFIX}{}.{}", hit.source_kind, stable_part(&hit.ref_id))
}

fn fixed_id(node: u64) -> egui::Id {
    // SAFETY: these numbers are kept for the switcher in `accessibility::registry`.
    unsafe { egui::Id::from_high_entropy_bits(node) }
}

pub fn show(ctx: &egui::Context, state: &QuickSwitcher) -> Vec<Act> {
    let mut acts = Vec::new();
    ctx.input(|input| {
        for event in &input.events {
            let egui::Event::Key { key, pressed: true, .. } = event else { continue };
            match key {
                egui::Key::ArrowDown => acts.push(Act::Move(1)),
                egui::Key::ArrowUp => acts.push(Act::Move(-1)),
                egui::Key::Escape => acts.push(Act::Close),
                egui::Key::Enter => acts.push(Act::Choose),
                _ => {}
            }
        }
    });

    let screen = ctx.content_rect();
    let backdrop = egui::Area::new(egui::Id::new("quick-switcher.backdrop"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
            ui.painter().rect_filled(rect, 0.0, egui::Color32::from_black_alpha(96));
            response
        });
    if backdrop.inner.clicked() {
        acts.push(Act::Close);
    }

    let list_id = fixed_id(SWITCHER_LIST_NODE_ID);
    egui::Window::new("quick_switcher")
        .id(egui::Id::new("quick-switcher.window"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .fixed_size([600.0, 460.0])
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("OPEN").small().weak());
                    ui.label(egui::RichText::new("Quick Switcher").heading());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let close = ui.button("Close");
                    emit_interactive_node(ui.ctx(), close.id, CLOSE_AUTHOR_ID);
                    if close.clicked() {
                        acts.push(Act::Close);
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| show_search(ui, state, &mut acts));
            ui.add_space(6.0);
            ui.label(egui::RichText::new(state.status()).small().weak());
            ui.add_space(4.0);
            ui.push_id(list_id, |ui| {
                egui::ScrollArea::vertical().max_height(340.0).auto_shrink([false, false]).show(ui, |ui| {
                    for (index, hit) in state.rows().iter().enumerate() {
                        let row = show_row(ui, hit, index == state.selected());
                        if row.hovered() || row.clicked() {
                            acts.push(Act::Point(index));
                        }
                        if row.clicked() {
                            acts.push(Act::Choose);
                        }
                    }
                });
            });
            ui.ctx().accesskit_node_builder(list_id, |node| {
                node.set_role(Role::ListBox);
                node.set_author_id(SWITCHER_LIST_AUTHOR_ID.to_owned());
                node.set_label("Quick switcher results".to_owned());
            });
        });
    ctx.accesskit_node_builder(fixed_id(SWITCHER_DIALOG_NODE_ID), |node| {
        node.set_role(Role::Dialog);
        node.set_author_id(SWITCHER_DIALOG_AUTHOR_ID.to_owned());
        node.set_label("Quick switcher".to_owned());
        node.set_modal();
    });
    acts
}

fn show_search(ui: &mut egui::Ui, state: &QuickSwitcher, acts: &mut Vec<Act>) {
    let id = fixed_id(SWITCHER_SEARCH_NODE_ID);
    let mut words = state.words().to_owned();
    let field = egui::TextEdit::singleline(&mut words)
        .id(id)
        .hint_text("Open by title, block, symbol, WP, MT, manual, or wiki page")
        .desired_width(f32::INFINITY);
    let mut field = ui.add(field);
    crate::mcp::accesskit_text_field(ui, &mut field, &mut words);
    emit_interactive_node(ui.ctx(), id, SWITCHER_SEARCH_AUTHOR_ID);
    if words != state.words() {
        acts.push(Act::Type(words));
    }
    let focused = id.with("focused");
    if ui.data_mut(|data| data.get_temp::<u64>(focused)) != Some(state.openings()) {
        ui.data_mut(|data| data.insert_temp(focused, state.openings()));
        field.request_focus();
    }

    let can_search = state.has_workspace();
    let button = |ui: &mut egui::Ui| ui.add_enabled(can_search, egui::Button::new("Search"));
    let search = ui.push_id(ids::SEARCH_ACTION_AUTHOR_ID, button).inner;
    ui.ctx().accesskit_node_builder(search.id, |node| {
        node.set_author_id(ids::SEARCH_ACTION_AUTHOR_ID.to_owned());
        node.set_label("Search the quick switcher".to_owned());
        set_clickable(node, can_search);
    });
    let mut by_model = false;
    ui.input(|input| {
        for request in input.accesskit_action_requests(search.id, Action::Click) {
            let Some(ActionData::Value(value)) = &request.data else { continue };
            by_model = true;
            if let Ok(payload) = parse_search_action_payload(value) {
                acts.extend([Act::Type(payload.query), Act::Submit]);
            }
        }
    });
    if search.clicked() && !by_model {
        acts.push(Act::Submit);
    }
}

/// A node can take over the disabled state of the backdrop, so it is always said.
fn set_clickable(node: &mut egui::accesskit::Node, clickable: bool) {
    if clickable {
        node.clear_disabled();
        node.add_action(Action::Click);
    } else {
        node.set_disabled();
        node.remove_action(Action::Click);
    }
}

fn show_row(ui: &mut egui::Ui, hit: &Hit, is_selected: bool) -> egui::Response {
    let target = hit.target();
    let (strong, weak) = (ui.visuals().strong_text_color(), ui.visuals().weak_text_color());
    let format = |color| egui::TextFormat { color, ..Default::default() };
    let mut job = egui::text::LayoutJob::default();
    job.append(&format!("{}  ", hit.kind_label()), 0.0, format(weak));
    job.append(&hit.title, 0.0, format(strong));
    let excerpt = short(&hit.excerpt);
    if !excerpt.is_empty() {
        job.append(&format!("   {excerpt}"), 0.0, format(weak));
    }
    let hint = egui::TextFormat { italics: true, ..format(weak) };
    job.append(&format!("   ({})", target.label()), 0.0, hint);
    let button = egui::Button::selectable(is_selected, job).truncate().min_size(egui::vec2(ui.available_width(), 0.0));
    let row = ui.add_enabled(target.enabled(), button);
    ui.ctx().accesskit_node_builder(row.id, |node| {
        node.set_role(Role::ListBoxOption);
        node.set_author_id(row_author_id(hit));
        node.set_label(hit.title.clone());
        if is_selected {
            node.set_selected(true);
        }
        set_clickable(node, target.enabled());
    });
    row
}

fn short(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= 80 {
        return text.to_owned();
    }
    format!("{}...", text.chars().take(77).collect::<String>())
}
