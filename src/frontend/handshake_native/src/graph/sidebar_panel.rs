//! Draws the sidebar. What it holds is in `handshake_app_state_sidebar`; only what is folded is kept in [`SidebarView`].
//!
//! Every row and button has a fixed name for programs: `sidebar.pin.<id>`, `sidebar.pin.<id>.remove`, the same for
//! `favorite`, `sidebar.backlink.<id>`, `sidebar.unlinked.<id>`, `sidebar.breadcrumb.<number>`, and
//! `sidebar.<section>.header` and `.retry`.

use std::collections::HashMap;

use egui::accesskit;
use egui::{Sense, Vec2};
use handshake_app_state_sidebar::{Act, Backlink, Bookmark, Crumb, Mention, Section, Sidebar};

use crate::graph::graph_view::content_type_color;
use crate::theme::HsPalette;

const LONGEST_CRUMB: usize = 20;
const CHIP_SWATCH_SIZE: f32 = 10.0;

/// A plain id stays as it is. Any other is written in hexadecimal, so two ids never get the same name.
pub fn accesskit_id_component(raw: &str) -> String {
    use std::fmt::Write as _;

    let literal_is_safe = !raw.is_empty()
        && !raw.starts_with("u8-")
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if literal_is_safe {
        return raw.to_owned();
    }

    let mut encoded = String::with_capacity(3 + raw.len() * 2);
    encoded.push_str("u8-");
    for byte in raw.as_bytes() {
        write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    encoded
}

pub fn breadcrumb_author_id(idx: usize) -> String {
    format!("sidebar.breadcrumb.{idx}")
}

pub fn pin_row_author_id(block_id: &str) -> String {
    format!("sidebar.pin.{}", accesskit_id_component(block_id))
}

pub fn pin_remove_author_id(block_id: &str) -> String {
    format!("{}.remove", pin_row_author_id(block_id))
}

pub fn favorite_row_author_id(block_id: &str) -> String {
    format!("sidebar.favorite.{}", accesskit_id_component(block_id))
}

pub fn favorite_remove_author_id(block_id: &str) -> String {
    format!("{}.remove", favorite_row_author_id(block_id))
}

pub fn backlink_row_author_id(block_id: &str) -> String {
    format!("sidebar.backlink.{}", accesskit_id_component(block_id))
}

pub fn unlinked_row_author_id(block_id: &str) -> String {
    format!("sidebar.unlinked.{}", accesskit_id_component(block_id))
}

pub fn section_retry_author_id(section: Section) -> String {
    format!("sidebar.{}.retry", slug(section))
}

pub fn section_header_author_id(section: Section) -> String {
    format!("sidebar.{}.header", slug(section))
}

/// What the person or a model did here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarEvent {
    Act(Act),
    Open(Crumb),
}

fn title(section: Section) -> &'static str {
    match section {
        Section::Pins => "Pins",
        Section::Favorites => "Favorites",
        Section::Backlinks => "Backlinks",
        Section::Mentions => "Unlinked Mentions",
    }
}

/// How programs name the section.
fn slug(section: Section) -> &'static str {
    match section {
        Section::Pins => "pins",
        Section::Favorites => "favorites",
        Section::Backlinks => "backlinks",
        Section::Mentions => "unlinked",
    }
}

fn shortened(text: &str) -> String {
    if text.chars().count() <= LONGEST_CRUMB {
        return text.to_owned();
    }
    let start: String = text.chars().take(LONGEST_CRUMB - 1).collect();
    format!("{start}…")
}

/// How often each section was folded or unfolded. An odd number means folded.
#[derive(Debug, Default)]
pub struct SidebarView {
    folds: HashMap<Section, u64>,
}

impl SidebarView {
    pub fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette, sidebar: &Sidebar) -> Option<SidebarEvent> {
        let mut event = show_trail(ui, palette, &sidebar.trail);
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for section in Section::ALL {
                event = self.show_section(ui, palette, sidebar, section).or(event.take());
            }
        });
        event
    }

    fn show_section(
        &mut self,
        ui: &mut egui::Ui,
        palette: &HsPalette,
        sidebar: &Sidebar,
        section: Section,
    ) -> Option<SidebarEvent> {
        let count = match section {
            Section::Pins => sidebar.pins.rows.len(),
            Section::Favorites => sidebar.favorites.rows.len(),
            Section::Backlinks => sidebar.backlinks.rows.len(),
            Section::Mentions => sidebar.mentions().len(),
        };
        let folds = self.folds.entry(section).or_default();
        let folded = *folds % 2 == 1;
        let text = format!("{} {} ({count})", if folded { "▸" } else { "▾" }, title(section));
        // A fixed id, so that folding one section does not rename the ones below it.
        let header = ui.push_id(("sidebar-section-header", slug(section)), |ui| {
            ui.add(egui::Label::new(egui::RichText::new(text).color(palette.text).strong()).sense(Sense::click()))
        });
        let header = header.inner;
        if header.clicked() || accesskit_clicked(ui, header.id) {
            *folds += 1;
        }
        let label = format!("Toggle {}", title(section));
        emit_section_header_accesskit(ui, header.id, &section_header_author_id(section), &label, section, *folds);
        if folded {
            ui.add_space(2.0);
            return None;
        }
        let event = ui.indent(slug(section), |ui| show_content(ui, palette, sidebar, section)).inner;
        ui.add_space(4.0);
        event
    }
}

fn show_trail(ui: &mut egui::Ui, palette: &HsPalette, trail: &[Crumb]) -> Option<SidebarEvent> {
    let mut event = None;
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(palette.text_subtle, "Home");
        for (number, crumb) in trail.iter().enumerate() {
            ui.colored_label(palette.text_subtle, "›");
            let text = egui::RichText::new(shortened(&crumb.title)).color(palette.accent);
            let link = ui.add(egui::Label::new(text).sense(Sense::click()));
            emit_link_accesskit(ui, link.id, &breadcrumb_author_id(number), &crumb.title);
            if link.clicked() || accesskit_clicked(ui, link.id) {
                event = Some(SidebarEvent::Open(crumb.clone()));
            }
        }
    });
    event
}

fn show_content(ui: &mut egui::Ui, palette: &HsPalette, sidebar: &Sidebar, section: Section) -> Option<SidebarEvent> {
    let mut event = None;
    if let Some(error) = sidebar.error(section) {
        // The button comes first: a long error wraps below it and cannot push it out of the pane.
        let retry = ui.button("Retry");
        emit_button_accesskit(ui, retry.id, &section_retry_author_id(section), "Retry");
        if retry.clicked() {
            event = Some(SidebarEvent::Act(Act::Reload(section)));
        }
        ui.add(egui::Label::new(egui::RichText::new(format!("⚠ {error}")).color(palette.error_text)).wrap());
    }
    if sidebar.is_loading(section) {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Loading…");
        });
        return event;
    }
    let about_block = matches!(section, Section::Backlinks | Section::Mentions);
    if about_block && sidebar.block().is_none() {
        ui.weak("Open a block to see its links");
        return event;
    }
    let (rows, none): (Vec<Option<SidebarEvent>>, _) = match section {
        Section::Pins => {
            (sidebar.pins.rows.iter().map(|row| show_bookmark(row, ui, palette, section)).collect(), "No pinned blocks")
        }
        Section::Favorites => {
            (sidebar.favorites.rows.iter().map(|row| show_bookmark(row, ui, palette, section)).collect(), "No favorites")
        }
        Section::Backlinks => {
            (sidebar.backlinks.rows.iter().map(|row| show_backlink(row, ui, palette)).collect(), "No backlinks")
        }
        Section::Mentions => {
            (sidebar.mentions().into_iter().map(|row| show_mention(row, ui, palette)).collect(), "No unlinked mentions")
        }
    };
    if rows.is_empty() {
        ui.weak(none);
    }
    rows.into_iter().flatten().last().or(event)
}

fn show_bookmark(row: &Bookmark, ui: &mut egui::Ui, palette: &HsPalette, section: Section) -> Option<SidebarEvent> {
    let chip_color = content_type_color(&row.content_type, palette);
    let (row_id, remove_id, remove_label) = match section {
        Section::Pins => (pin_row_author_id(&row.id), pin_remove_author_id(&row.id), "Remove pin"),
        _ => (favorite_row_author_id(&row.id), favorite_remove_author_id(&row.id), "Remove favorite"),
    };
    // A fixed id for each row, so that removing one does not rename the rows below it.
    let (title, removed) = ui
        .push_id(("sidebar-bookmark-row", row_id.as_str()), |ui| {
            ui.horizontal(|ui| {
                // The content-type chip (color from the shared theme — no hardcoded hex).
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::splat(CHIP_SWATCH_SIZE), Sense::hover());
                if ui.is_rect_visible(rect) {
                    ui.painter().rect_filled(rect, 2.0, chip_color);
                }
                ui.label(
                    egui::RichText::new(&row.content_type)
                        .small()
                        .color(palette.text_subtle),
                );
                // The Remove button (its own AccessKit node) is placed first, from the right, so a long title
                // cannot push it out of the pane. The title gets the width that is left and shows the rest
                // on hover.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let btn = ui.button("✕");
                    emit_button_accesskit(ui, btn.id, &remove_id, remove_label);
                    let title = ui
                        .with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&row.title).color(palette.text),
                                )
                                .truncate()
                                .sense(Sense::click()),
                            )
                        })
                        .inner;
                    (title, btn.clicked())
                })
                .inner
            })
            .inner
        })
        .inner;

    emit_list_item_accesskit(ui, title.id, &row_id, &row.title, &row.content_type);
    if removed {
        return Some(SidebarEvent::Act(match section {
            Section::Pins => Act::RemovePin(row.id.clone()),
            _ => Act::RemoveFavorite(row.id.clone()),
        }));
    }
    opened(ui, &title, &row.id, &row.title)
}

fn opened(ui: &egui::Ui, response: &egui::Response, id: &str, title: &str) -> Option<SidebarEvent> {
    let clicked = response.clicked() || accesskit_clicked(ui, response.id);
    clicked.then(|| SidebarEvent::Open(Crumb { id: id.to_owned(), title: title.to_owned() }))
}

fn show_title(ui: &mut egui::Ui, palette: &HsPalette, title: &str) -> egui::Response {
    ui.add(egui::Label::new(egui::RichText::new(title).color(palette.text)).sense(Sense::click()))
}

fn show_backlink(row: &Backlink, ui: &mut egui::Ui, palette: &HsPalette) -> Option<SidebarEvent> {
    let title = ui.horizontal(|ui| {
        let title = ui.vertical(|ui| {
            let title = show_title(ui, palette, &row.title);
            if let Some(snippet) = &row.snippet {
                ui.weak(snippet);
            }
            title
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.colored_label(palette.text_subtle, &row.edge_type);
        });
        title.inner
    });
    let description = match &row.snippet {
        Some(snippet) => format!("backlink via {}: {snippet}", row.edge_type),
        None => format!("backlink via {}", row.edge_type),
    };
    emit_list_item_accesskit(ui, title.inner.id, &backlink_row_author_id(&row.id), &row.title, &description);
    opened(ui, &title.inner, &row.id, &row.title)
}

fn show_mention(row: &Mention, ui: &mut egui::Ui, palette: &HsPalette) -> Option<SidebarEvent> {
    let title = show_title(ui, palette, &row.title);
    ui.weak(&row.snippet);
    let description = format!("unlinked mention of {}: {}", row.term, row.snippet);
    emit_list_item_accesskit(ui, title.id, &unlinked_row_author_id(&row.id), &row.title, &description);
    opened(ui, &title, &row.id, &row.title)
}

/// The action-specific click-completion effect a collapsible section header publishes.
pub const SECTION_COLLAPSE_COMPLETION_EFFECT: &str = "sidebar-section-collapse";

/// Emit a collapsible section header's live AccessKit node.
///
/// MT-024 V4: identical to [`emit_button_accesskit`] plus the reserved same-target click-completion
/// token in the node's `value`. A canonical Argus `argus.click` on this header therefore observes the
/// exact `generation -> generation + 1` Applied transition and receives an action-specific terminal
/// receipt instead of the conservative `Indeterminate` recorded in the `validation_v3` disclosure.
fn emit_section_header_accesskit(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    label: &str,
    section: Section,
    collapse_generation: u64,
) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    let completion = crate::mcp::action::serialize_same_target_click_completion(
        SECTION_COLLAPSE_COMPLETION_EFFECT,
        slug(section),
        collapse_generation,
        if collapse_generation == 0 {
            crate::mcp::action::ClickCompletionState::Ready
        } else {
            crate::mcp::action::ClickCompletionState::Applied
        },
    );
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.add_action(accesskit::Action::Click);
        if let Some(completion) = completion.clone() {
            node.set_value(completion);
        }
    });
}

/// Emit a button's live AccessKit node (Role::Button + Action::Click + author_id).
fn emit_button_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.add_action(accesskit::Action::Click);
    });
}

/// Custom Label/ListItem nodes advertise `Action::Click`, but a stock egui `Label` does not translate
/// that model-facing request into `Response::clicked()`. Read the request explicitly so raw AccessKit
/// navigation follows the same typed event path as a pointer click.
fn accesskit_clicked(ui: &egui::Ui, id: egui::Id) -> bool {
    ui.input(|input| {
        input
            .accesskit_action_requests(id, accesskit::Action::Click)
            .next()
            .is_some()
    })
}

/// Emit a breadcrumb crumb's live AccessKit node (Role::Link + Action::Click + author_id). The contract
/// names a crumb a Link (AC7 "role=Link"); `accesskit::Role::Link` is the field-correct 0.21 variant.
fn emit_link_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Link);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.add_action(accesskit::Action::Click);
    });
}

/// Emit a list-row's live AccessKit node: Role::ListItem, label = title, author_id, Click default
/// action, plus an accessible description (the content type / edge type).
fn emit_list_item_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, title: &str, desc: &str) {
    let author = author_id.to_owned();
    let label = title.to_owned();
    let description = desc.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::ListItem);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_description(description.clone());
        node.add_action(accesskit::Action::Click);
    });
}
