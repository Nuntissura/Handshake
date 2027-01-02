//! Draws the folders of a workspace. What they hold is in `handshake_app_state_folders`; only an open dialog is kept in
//! [`FoldersView`].
//!
//! Every row and button has a fixed name for programs: `folder-tree.node.<id>` for a folder or a block,
//! `folder-tree.color.<id>`, `folder-tree.status.<id>`, `folder-tree.retry` and `folder-tree.retry-children.<id>`.

use egui::accesskit;
use egui::{Color32, Sense, Stroke, Vec2};
use handshake_app_state_folders::color::{self, Color};
use handshake_app_state_folders::{Act, Block, Folder, Folders, OpeningState};

use crate::mcp::action::{serialize_same_target_click_completion, ClickCompletionState};
use crate::theme::HsPalette;
use crate::tree_rows;

/// AccessKit author_id prefix for a tree row (folder OR leaf block). The full id is
/// `folder-tree.node.{sanitized_id}`.
pub const NODE_AUTHOR_ID_PREFIX: &str = "folder-tree.node.";
pub const STATUS_AUTHOR_ID_PREFIX: &str = "folder-tree.status.";

/// AccessKit author_id prefix for a folder's actionable color-swatch button:
/// `folder-tree.color.{sanitized_id}`.
pub const COLOR_AUTHOR_ID_PREFIX: &str = "folder-tree.color.";

/// AccessKit author_id for the error-banner Retry button.
pub const RETRY_AUTHOR_ID: &str = "folder-tree.retry";

/// AccessKit author_ids for the create/rename dialog text inputs. TextEdit hint text is visual-only in
/// egui, so the live nodes also receive an explicit accessible label below.
pub const CREATE_NAME_INPUT_AUTHOR_ID: &str = "folder-tree.create.name";
pub const RENAME_NAME_INPUT_AUTHOR_ID: &str = "folder-tree.rename.name";
pub const NEW_FOLDER_AUTHOR_ID: &str = "folder-tree.new-folder";
pub const CREATE_SUBMIT_AUTHOR_ID: &str = "folder-tree.create.submit";
pub const CREATE_CANCEL_AUTHOR_ID: &str = "folder-tree.create.cancel";
pub const RENAME_SUBMIT_AUTHOR_ID: &str = "folder-tree.rename.submit";
pub const RENAME_CANCEL_AUTHOR_ID: &str = "folder-tree.rename.cancel";
pub const DELETE_CONFIRM_AUTHOR_ID: &str = "folder-tree.delete.confirm";
pub const DELETE_CANCEL_AUTHOR_ID: &str = "folder-tree.delete.cancel";
pub const MOVE_UNDER_MENU_AUTHOR_ID: &str = "folder-tree.move-under";
/// AccessKit author_id prefix for a concrete "Move under" target. The full id includes both the
/// source and target folder ids, so two folders with the same visible title remain unambiguous.
pub const MOVE_TARGET_AUTHOR_ID_PREFIX: &str = "folder-tree.move-target.";

/// Indent per nesting level, in px (the contract's "16px per depth level").
pub const INDENT_PER_LEVEL: f32 = 16.0;

/// Color swatch size (the contract's "12x12 filled rectangle").
pub const SWATCH_SIZE: f32 = 12.0;

/// Horizontal chrome occupied by a folder's disclosure glyph, swatch, and row gaps. Leaf content
/// reserves this width in addition to its structural depth so it begins at least one indent step to
/// the right of its parent folder label.
const LEAF_PARENT_CHROME_RESERVE: f32 = INDENT_PER_LEVEL * 3.0;

/// Deterministic color-picker swatches used by the right-click "Change color" flow and the swatch
/// shortcut. The built-in egui color editor still appears below these buttons for arbitrary colors, but
/// fixed swatches give kittest and model drivers stable labels to exercise the real pick path.
const COLOR_PICKER_SWATCHES: [(&str, &str); 4] = [
    ("Red", "#ff0000"),
    ("Green", "#22c55e"),
    ("Blue", "#3b82f6"),
    ("Amber", "#f59e0b"),
];

/// Render-depth limit: nesting deeper than this shows a `…(deep)` truncation row (contract: "up to 5
/// levels of nesting. Beyond that, show a '...(deep)' truncation row").
pub const MAX_RENDER_DEPTH: usize = 5;

/// Return an AccessKit-safe, collision-resistant suffix for a raw folder/block id. Preserve canonical
/// ids verbatim; when slugging changes the input, append deterministic FNV-1a identity so values such
/// as `a/b` and `a:b` cannot alias onto the same live node.
fn collision_safe_folder_part(id: &str) -> String {
    let slug = if id.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        crate::project_tree::stable_part(id)
    } else {
        "id".to_owned()
    };
    if slug == id {
        return slug;
    }

    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let hash = id.as_bytes().iter().fold(FNV_OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    });
    format!("{slug}-{hash:016x}")
}

/// The stable AccessKit author_id for a tree row, with a one-to-one safe suffix.
pub fn node_author_id(id: &str) -> String {
    format!("{NODE_AUTHOR_ID_PREFIX}{}", collision_safe_folder_part(id))
}

pub fn status_author_id(folder_id: &str) -> String {
    format!(
        "{STATUS_AUTHOR_ID_PREFIX}{}",
        collision_safe_folder_part(folder_id)
    )
}

/// The stable AccessKit author_id for a folder's actionable color-swatch button:
/// `folder-tree.color.{sanitized_folder_id}`.
pub fn color_author_id(folder_id: &str) -> String {
    format!(
        "{COLOR_AUTHOR_ID_PREFIX}{}",
        collision_safe_folder_part(folder_id)
    )
}

/// The stable AccessKit author_id for moving `source_folder_id` under `target_folder_id`.
pub fn move_target_author_id(source_folder_id: &str, target_folder_id: &str) -> String {
    format!(
        "{MOVE_TARGET_AUTHOR_ID_PREFIX}{}.{}",
        collision_safe_folder_part(source_folder_id),
        collision_safe_folder_part(target_folder_id)
    )
}

/// What the person or a model did here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldersEvent {
    Act(Act),
    /// A folder is no block, so only a block opens in another pane.
    OpenBlock(String),
}

#[derive(Debug)]
enum Dialog {
    Create { parent: Option<String>, name: String },
    Rename { folder: String, name: String },
    Delete(String),
}

#[derive(Debug, Default)]
pub struct FoldersView {
    dialog: Option<Dialog>,
}

fn egui_color([r, g, b]: Color) -> Color32 {
    Color32::from_rgb(r, g, b)
}

fn plain_color(color: Color32) -> Color {
    [color.r(), color.g(), color.b()]
}

impl FoldersView {
    pub fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette, state: &mut Folders) -> Vec<FoldersEvent> {
        let mut acts = Vec::new();
        let new_folder = ui.button("New folder");
        emit_button_accesskit(ui, new_folder.id, NEW_FOLDER_AUTHOR_ID, "New folder");
        if new_folder.clicked() {
            self.dialog = Some(Dialog::Create { parent: None, name: String::new() });
        }
        show_errors(ui, palette, state, &mut acts);
        if state.loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading folders…");
            });
        } else if state.all().is_empty() && state.error.is_none() && state.refusal.is_none() {
            ui.weak("No folders");
        }

        let mut events = Vec::new();
        for row in state.rows().iter() {
            let marks = Marks { scroll: state.take_scroll(&row.id), focus: state.take_focus(&row.id) };
            let Some((folder, block)) = state.at(&row.id) else { continue };
            let folder_id = folder.id.clone();
            let end = match block {
                _ if row.depth > MAX_RENDER_DEPTH => continue,
                None => self.show_folder(ui, palette, state, folder, &row.id, row.depth, marks, &mut acts),
                Some(block) => {
                    let (drawn, opened) = show_block(ui, palette, state, block, &row.id, row.depth, marks, &mut acts);
                    events.extend(opened.then(|| FoldersEvent::OpenBlock(block.id.clone())));
                    Some(drawn)
                }
            };
            if let Some(end) = end.filter(|_| state.take_reveal(&folder_id)) {
                end.scroll_to_me(None);
            }
        }
        self.show_dialog(ui, state, &mut acts);
        acts.into_iter().map(FoldersEvent::Act).chain(events).collect()
    }

    /// Returns the line that says that the folder is empty.
    #[allow(clippy::too_many_arguments)]
    fn show_folder(
        &mut self,
        ui: &mut egui::Ui,
        palette: &HsPalette,
        state: &Folders,
        folder: &Folder,
        row: &str,
        depth: usize,
        marks: Marks,
        acts: &mut Vec<Act>,
    ) -> Option<egui::Response> {
        let indent = INDENT_PER_LEVEL * depth as f32;
        if depth >= MAX_RENDER_DEPTH {
            ui.horizontal(|ui| {
                ui.add_space(indent);
                ui.weak("…(deep)");
            });
            return None;
        }
        let unfolded = state.is_unfolded(&folder.id);
        let enabled = state.can_navigate();
        let color = folder.color.map_or(palette.border_strong, egui_color);
        let (triangle, swatch, name) = ui
            .horizontal(|ui| {
                ui.add_space(indent);
                let triangle = egui::Label::new(if unfolded { "▾" } else { "▸" }).sense(Sense::click());
                let triangle = ui.add_enabled(enabled, triangle);
                let swatch = show_swatch(ui, palette, folder, color);
                let name = ui
                    .add_enabled_ui(enabled, |ui| ui.selectable_label(state.is_selected(row), &folder.name))
                    .inner;
                if folder.loading {
                    ui.spinner();
                }
                (triangle, swatch, name)
            })
            .inner;
        follow_keyboard(ui, state, &name, row, marks, acts);

        let mut opened = false;
        if name.clicked() {
            let how = tree_rows::selection(ui);
            opened = !how.toggle && !how.range;
            acts.push(if opened { Act::Open(folder.id.clone()) } else { Act::Select { row: row.to_owned(), how } });
            name.request_focus();
        }
        emit_folder_accesskit(ui, name.id, state, folder, unfolded, enabled, opened);

        let asked = |action| ui.input(|input| input.has_accesskit_action_request(name.id, action));
        if triangle.clicked()
            || asked(accesskit::Action::Expand) && !unfolded
            || asked(accesskit::Action::Collapse) && unfolded
        {
            let id = folder.id.clone();
            acts.push(if unfolded { Act::Fold(id) } else { Act::Unfold(id) });
        }

        let picker = name.id.with("folder-color-picker");
        let mut pick = swatch.clicked();
        egui::Popup::context_menu(&name).show(|ui| pick |= self.show_menu(ui, state, folder, acts));
        if pick {
            egui::Popup::open_id(ui.ctx(), picker);
            ui.ctx().request_repaint();
        }
        if let Some(picked) = color_picker_popup_for_id(picker, &name, color) {
            acts.push(Act::Color { folder: folder.id.clone(), color: plain_color(picked) });
        }

        (unfolded && folder.blocks.as_ref().is_some_and(Vec::is_empty)).then(|| {
            let line = ui.horizontal(|ui| {
                ui.add_space(indent + INDENT_PER_LEVEL + LEAF_PARENT_CHROME_RESERVE);
                ui.weak("(empty)");
            });
            line.response
        })
    }

    /// `true` when the colors are to be shown.
    fn show_menu(&mut self, ui: &mut egui::Ui, state: &Folders, folder: &Folder, acts: &mut Vec<Act>) -> bool {
        let id = &folder.id;
        let pick = ui.button("Change color").clicked();
        if ui.button("New subfolder").clicked() {
            self.dialog = Some(Dialog::Create { parent: Some(id.clone()), name: String::new() });
        }
        if ui.button("Rename").clicked() {
            self.dialog = Some(Dialog::Rename { folder: id.clone(), name: folder.name.clone() });
        }
        if ui.button("Move to root").clicked() {
            acts.push(Act::Move { folder: id.clone(), parent: None });
        }
        let under = ui.menu_button("Move under", |ui| {
            for target in state.all().iter().filter(|target| target.id != *id) {
                let button = ui.add_enabled(state.can_move(id, &target.id), egui::Button::new(&target.name));
                let label = format!("Move {} under {}", folder.name, target.name);
                emit_button_accesskit(ui, button.id, &move_target_author_id(id, &target.id), &label);
                if button.clicked() {
                    acts.push(Act::Move { folder: id.clone(), parent: Some(target.id.clone()) });
                }
            }
        });
        emit_button_accesskit(ui, under.response.id, MOVE_UNDER_MENU_AUTHOR_ID, "Move under");
        if ui.button("Delete").clicked() {
            self.dialog = Some(Dialog::Delete(id.clone()));
        }
        pick
    }

    fn show_dialog(&mut self, ui: &egui::Ui, state: &Folders, acts: &mut Vec<Act>) {
        let close = match &mut self.dialog {
            None => false,
            Some(Dialog::Create { parent, name }) => {
                let names = [CREATE_NAME_INPUT_AUTHOR_ID, CREATE_SUBMIT_AUTHOR_ID, CREATE_CANCEL_AUTHOR_ID];
                show_name_dialog(ui, state, "Create folder", "Create", names, name, |name| {
                    acts.push(Act::Create { parent: parent.clone(), name });
                })
            }
            Some(Dialog::Rename { folder, name }) => {
                let names = [RENAME_NAME_INPUT_AUTHOR_ID, RENAME_SUBMIT_AUTHOR_ID, RENAME_CANCEL_AUTHOR_ID];
                show_name_dialog(ui, state, "Rename folder", "Rename", names, name, |name| {
                    acts.push(Act::Rename { folder: folder.clone(), name });
                })
            }
            Some(Dialog::Delete(folder)) => show_delete_dialog(ui, state, folder, acts),
        };
        if close {
            self.dialog = None;
        }
    }
}

#[derive(Clone, Copy)]
struct Marks {
    scroll: bool,
    focus: bool,
}

fn follow_keyboard(
    ui: &egui::Ui,
    state: &Folders,
    drawn: &egui::Response,
    row: &str,
    marks: Marks,
    acts: &mut Vec<Act>,
) {
    tree_rows::show_selected(ui, drawn, state.is_selected(row));
    if marks.focus {
        drawn.request_focus();
    }
    if marks.focus || marks.scroll {
        drawn.scroll_to_me(None);
    }
    if !state.can_navigate() {
        return;
    }
    if let Some(to) = tree_rows::pressed(ui, drawn) {
        acts.push(Act::Navigate { row: row.to_owned(), to, how: tree_rows::selection(ui) });
    }
}

fn show_errors(ui: &mut egui::Ui, palette: &HsPalette, state: &Folders, acts: &mut Vec<Act>) {
    let failed = state.first_failed();
    let blocks = failed.and_then(|folder| folder.error.as_deref());
    let errors: Vec<&str> = [state.refusal.as_deref(), state.error.as_deref(), blocks].into_iter().flatten().collect();
    if errors.is_empty() {
        return;
    }
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            for error in errors {
                ui.colored_label(palette.error_text, format!("⚠ {error}"));
            }
        });
        let retry = ui.button("Retry");
        emit_button_accesskit(ui, retry.id, RETRY_AUTHOR_ID, "Retry");
        if retry.clicked() {
            acts.push(Act::Reload);
        }
        if let Some(folder) = failed {
            let retry = ui.add_enabled(state.can_read_blocks(&folder.id), egui::Button::new("Retry children"));
            let name = format!("folder-tree.retry-children.{}", collision_safe_folder_part(&folder.id));
            emit_button_accesskit(ui, retry.id, &name, &format!("Retry children for {}", folder.name));
            if retry.clicked() {
                acts.push(Act::ReadBlocks(folder.id.clone()));
            }
        }
    });
    ui.separator();
}

fn show_swatch(ui: &mut egui::Ui, palette: &HsPalette, folder: &Folder, color: Color32) -> egui::Response {
    let (rect, swatch) = ui.allocate_exact_size(Vec2::splat(SWATCH_SIZE), Sense::click());
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(rect, 2.0, color);
        ui.painter().rect_stroke(rect, 2.0, Stroke::new(1.0_f32, palette.border), egui::StrokeKind::Inside);
    }
    let label = format!("Folder color for {}: {}", folder.name, color::text(plain_color(color)));
    emit_color_swatch_accesskit(ui, swatch.id, &color_author_id(&folder.id), &label, color);
    swatch
}

/// The icon belongs to the kind of block.
pub(crate) fn content_icon(content_type: &str) -> char {
    match content_type {
        "note" => '📝',
        "file" | "annotated_file" => '📄',
        "tag_hub" => '#',
        "journal" => '📔',
        "canvas" => '🎨',
        "view_def" => '▦',
        _ => '•',
    }
}

/// Returns what was drawn, and whether the block is to be opened.
#[allow(clippy::too_many_arguments)]
fn show_block(
    ui: &mut egui::Ui,
    palette: &HsPalette,
    state: &Folders,
    block: &Block,
    row: &str,
    depth: usize,
    marks: Marks,
    acts: &mut Vec<Act>,
) -> (egui::Response, bool) {
    let enabled = state.can_navigate();
    let drawn = ui
        .horizontal(|ui| {
            ui.add_space(INDENT_PER_LEVEL * depth as f32 + LEAF_PARENT_CHROME_RESERVE);
            let text = format!("{} {}", content_icon(&block.content_type), block.title);
            let text = egui::RichText::new(text).color(palette.text);
            ui.add_enabled(enabled, egui::Label::new(text).sense(Sense::click()))
        })
        .inner;
    emit_tree_item_accesskit(ui, drawn.id, &block.id, &block.title);
    if !enabled {
        ui.ctx().accesskit_node_builder(drawn.id, |node| {
            node.set_disabled();
            node.remove_action(accesskit::Action::Click);
        });
    }
    follow_keyboard(ui, state, &drawn, row, marks, acts);
    if !drawn.clicked() {
        return (drawn, false);
    }
    let how = tree_rows::selection(ui);
    acts.push(Act::Select { row: row.to_owned(), how });
    (drawn, !how.toggle && !how.range)
}

fn window(title: &str) -> egui::Window<'_> {
    egui::Window::new(title).collapsible(false).resizable(false)
}

/// `true` when the dialog is done.
fn show_name_dialog(
    ui: &egui::Ui,
    state: &Folders,
    title: &str,
    submit: &str,
    names: [&str; 3],
    name: &mut String,
    send: impl FnOnce(String),
) -> bool {
    let (mut done, mut cancelled) = (false, false);
    crate::app::centred(ui.ctx(), window(title)).show(ui.ctx(), |ui| {
        let mut input = ui.add(egui::TextEdit::singleline(name).hint_text("Folder name"));
        crate::mcp::accesskit_text_field(ui, &mut input, name);
        ui.ctx().accesskit_node_builder(input.id, |node| {
            node.set_author_id(names[0]);
            node.set_label("Folder name");
        });
        done = input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        cancelled = ui.input(|input| input.key_pressed(egui::Key::Escape));
        let can_send = !name.trim().is_empty() && state.can_navigate();
        ui.horizontal(|ui| {
            let button = ui.add_enabled(can_send, egui::Button::new(submit));
            emit_button_accesskit(ui, button.id, names[1], title);
            done |= button.clicked();
            let button = ui.button("Cancel");
            emit_button_accesskit(ui, button.id, names[2], "Cancel folder edit");
            cancelled |= button.clicked();
        });
        done &= can_send;
    });
    if done && !cancelled {
        send(std::mem::take(name));
    }
    done || cancelled
}

fn show_delete_dialog(ui: &egui::Ui, state: &Folders, id: &str, acts: &mut Vec<Act>) -> bool {
    let Some(folder) = state.folder(id) else { return true };
    let mut done = false;
    crate::app::centred(ui.ctx(), window("Delete folder")).show(ui.ctx(), |ui| {
        let below = state.count_below(id);
        let word = if below == 1 { "folder" } else { "folders" };
        ui.label(format!("Delete folder '{}' and its {below} descendant {word}?", folder.name));
        ui.label(
            "This permanently removes the folder subtree and its folder memberships. The Loom blocks themselves remain.",
        );
        ui.horizontal(|ui| {
            let button = ui.add_enabled(state.can_navigate(), egui::Button::new("Delete"));
            emit_button_accesskit(ui, button.id, DELETE_CONFIRM_AUTHOR_ID, "Confirm delete folder");
            if button.clicked() {
                acts.push(Act::Delete(id.to_owned()));
                done = true;
            }
            let button = ui.button("Cancel");
            emit_button_accesskit(ui, button.id, DELETE_CANCEL_AUTHOR_ID, "Cancel delete folder");
            done |= button.clicked();
        });
    });
    done
}

/// The controlled color picker opened by the row's "Change color" context action or its color-swatch
/// button. It uses a stable popup id so model/kittest drivers can then pick a deterministic color.
fn color_picker_popup_for_id(
    popup_id: egui::Id,
    anchor: &egui::Response,
    current: Color32,
) -> Option<Color32> {
    let mut picked = None;
    // `Popup::menu(anchor)` toggles on `anchor.clicked()`, so it would incorrectly open this picker on a
    // normal primary folder-row Open. Memory state changes only through explicit `Popup::open_id` from
    // the context-menu command or swatch button above (or close behavior below).
    egui::Popup::from_response(anchor)
        .id(popup_id)
        .open_memory(None)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            picked = color_picker_contents(ui, current);
            if picked.is_some() {
                egui::Popup::close_id(ui.ctx(), popup_id);
            }
        });
    picked
}

/// Color-picking contents for the row context-menu path.
fn color_picker_contents(ui: &mut egui::Ui, current: Color32) -> Option<Color32> {
    let mut picked = None;
    ui.label("Pick a folder color");
    ui.horizontal_wrapped(|ui| {
        for (label, hex) in COLOR_PICKER_SWATCHES {
            let color = color::parse(hex).map_or(current, egui_color);
            let button = egui::Button::new(format!("{label} {hex}")).fill(color);
            if ui.add(button).clicked() {
                picked = Some(color);
            }
        }
    });
    ui.separator();
    let mut srgba = current;
    let resp = egui::color_picker::color_edit_button_srgba(
        ui,
        &mut srgba,
        egui::color_picker::Alpha::Opaque,
    );
    if resp.changed() && srgba != current {
        picked = Some(srgba);
    }
    picked
}

/// Emit a generic button's live AccessKit node (Role::Button + Action::Click + author_id) so a swarm
/// agent can address it by stable id (HBR-SWARM).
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

/// Emit the contract-required actionable color-swatch button. It reports its current RGBA value and
/// advertises Click truthfully because the primary action opens the explicitly controlled picker.
fn emit_color_swatch_accesskit(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    label: &str,
    color: Color32,
) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    let rgba = u32::from_be_bytes(color.to_array());
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_color_value(rgba);
        node.add_action(accesskit::Action::Click);
    });
}

fn emit_tree_item_accesskit(ui: &egui::Ui, id: egui::Id, raw_id: &str, title: &str) {
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_role(accesskit::Role::TreeItem);
        node.set_author_id(node_author_id(raw_id));
        node.set_label(title);
        node.add_action(accesskit::Action::Click);
    });
}

/// `opened` is the click of this frame. The state hears of it in the next one, but a program that clicked has to see at
/// once that its click counts.
fn emit_folder_accesskit(
    ui: &egui::Ui,
    id: egui::Id,
    state: &Folders,
    folder: &Folder,
    unfolded: bool,
    enabled: bool,
    opened: bool,
) {
    let completion = match state.opening_state(folder) {
        _ if opened => ClickCompletionState::Pending,
        OpeningState::Never => ClickCompletionState::Ready,
        OpeningState::Busy => ClickCompletionState::Pending,
        OpeningState::Done => ClickCompletionState::Applied,
    };
    let count = folder.opening.count + u64::from(opened);
    let place = format!("{}:{}", state.workspace(), folder.id);
    let value = serialize_same_target_click_completion("folder-open-expand", &place, count, completion);
    emit_tree_item_accesskit(ui, id, &folder.id, &folder.name);
    ui.ctx().accesskit_node_builder(id, |node| {
        if let Some(value) = value {
            node.set_value(value);
        }
        node.add_action(if unfolded { accesskit::Action::Collapse } else { accesskit::Action::Expand });
        if enabled {
            node.clear_disabled();
        } else {
            node.set_disabled();
        }
    });
    let blocks = match folder {
        Folder { loading: true, .. } => "loading",
        Folder { error: Some(_), .. } => "failed",
        Folder { blocks: Some(_), .. } => "loaded",
        _ => "not_requested",
    };
    let status = serde_json::json!({
        "schema": "handshake.folder-expansion-status/v1",
        "workspace_id": state.workspace(),
        "folder_id": &folder.id,
        "generation": count,
        "request_sequence": folder.opening.asked.filter(|_| !opened),
        "terminal_request_sequence": folder.opening.answered.filter(|_| !opened),
        "selected": state.is_chosen(&folder.id),
        "expanded": unfolded,
        "loading": folder.loading,
        "child_state": blocks,
        "child_count": folder.blocks.as_ref().map(Vec::len),
        "error": folder.error.as_deref(),
    });
    ui.ctx().accesskit_node_builder(id.with("status"), |node| {
        node.set_role(accesskit::Role::Status);
        node.set_author_id(status_author_id(&folder.id));
        node.set_label(format!("Folder state for {}", folder.name));
        node.set_value(status.to_string());
    });
}
