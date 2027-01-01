//! Top project (workspace) tabs for the native work surface (WP-KERNEL-011 MT-011).
//!
//! ## What this provides
//!
//! A horizontal strip of browser-style tabs, ONE per open Handshake workspace (project), rendered at
//! the top of the shell ABOVE the 2x2 pane grid (between the title bar and the central panel). This
//! is the C3 navigation layer for switching between whole projects — DISTINCT from the per-pane tab
//! bar (MT-007 [`crate::tab_bar`]), which switches documents inside a single pane.
//!
//! The strip draws the list of `handshake_app_state_workspace` and reports a click on another workspace; the app opens it.
//!
//! ## Stable AccessKit ids (out-of-process steering)
//!
//! The tab-strip CONTAINER gets a fixed `NodeId` in a dedicated fresh band ([`PROJECT_TABS_NODE_ID`]
//! = 50) so an out-of-process model can find the strip by the stable author_id `project-tabs`
//! (`Role::TabList`). Individual project tabs are DYNAMIC (their count varies as projects open/close),
//! so each tab's `egui::Id` is derived from its stable author_id STRING `project-tab-{id}` via
//! `egui::Id::new` — stable for a given project id across frames, in egui's hashed id space, clear of
//! the small fixed band used by chrome/dividers/tab-bars/panes. Each tab is a `Role::Tab` node with
//! `Action::Click`/`Action::Focus`; the active tab is marked `selected`. This matches the convention
//! the MT-007 per-tab nodes use (dynamic count -> hashed string id) and the fresh-band convention the
//! MT-010 scrollbar rails use (40..43) and merge-back buttons use (64..67).

use egui::accesskit;

use crate::context_menu::ContextMenu;
use crate::context_menu_surfaces::{
    project_tab_action_for_id, project_tab_context_items, ProjectTabMenuAction,
};
use handshake_app_state_workspace::{FetchState, ProjectItem, WorkspaceList};

/// Fixed AccessKit/egui `NodeId` for the project-tab-strip CONTAINER (`Role::TabList`).
///
/// Occupies the FRESH band slot 50 — disjoint from every other declared identity: theme toggle (10),
/// chrome (20/21), dividers (30/31), scrollbar rails (40..43), tab-bar containers (60..63),
/// merge-back buttons (64..67), and the pane id space (>= 100). The collision test in
/// `accessibility::registry` proves the disjointness across the whole declared set. A fixed-value
/// `egui::Id` (`from_high_entropy_bits`) yields a fixed `NodeId` across frames + process restarts —
/// the same convention the divider/chrome/toggle use — so a model addresses the strip by a stable id.
pub const PROJECT_TABS_NODE_ID: u64 = 50;

/// Stable out-of-process author_id for the project-tab-strip container.
pub const PROJECT_TABS_AUTHOR_ID: &str = "project-tabs";

/// Author_id for the single disabled placeholder tab shown when no projects exist.
pub const NO_PROJECTS_AUTHOR_ID: &str = "project-tab-none";

/// Height of the slim project-tab strip in logical pixels. Slightly slimmer than the per-pane tab bar
/// (32px, MT-007) so the two tab strips read as different navigation layers (paper-strip aesthetic).
pub const PROJECT_TAB_BAR_HEIGHT: f32 = 26.0;

/// Maximum tab label width before truncation with an ellipsis (contract implementation note: truncate
/// at 120px).
const MAX_TAB_LABEL_WIDTH: f32 = 120.0;

/// Stable out-of-process author_id for a single project tab (`project-tab-{id}`).
pub fn project_tab_author_id(project_id: &str) -> String {
    format!("project-tab-{project_id}")
}

/// Stable `egui::Id` for a single project tab. Derived from the author_id string (dynamic count) so a
/// tab's id is stable for a given project id across frames while staying clear of the fixed id band.
fn project_tab_egui_id(project_id: &str) -> egui::Id {
    egui::Id::new(project_tab_author_id(project_id))
}

/// Render the project-tab strip into `ui` and return `Some(project_id)` when the operator clicked a
/// project tab that is NOT the active one (a switch request). Returns `None` when nothing changed
/// or the active tab was re-clicked.
///
/// Rendering:
/// - a horizontally-scrollable row of slim tabs (one per project), the active one filled with the
///   accent-soft color and underlined, inactive ones using the surface fill;
/// - an inline error label after the tabs when the last fetch failed;
/// - a single disabled "No projects" tab when the project list is empty (never a crash).
///
/// AccessKit:
/// - the strip container is a `Role::TabList` node with author_id `project-tabs`;
/// - each tab is a `Role::Tab` node with author_id `project-tab-{id}` + `Action::Click`/
///   `Action::Focus`; the active tab is marked `selected`.
pub fn show(ui: &mut egui::Ui, list: &WorkspaceList, colors: ProjectTabColors) -> Option<String> {
    let mut switch_to: Option<String> = None;

    // Paint the strip background across the full available width.
    let bar_rect = ui.available_rect_before_wrap();
    if ui.is_rect_visible(bar_rect) {
        ui.painter().rect_filled(bar_rect, 0.0, colors.bar_bg);
    }

    ui.horizontal(|ui| {
        egui::ScrollArea::horizontal()
            .id_salt("project-tab-scroll")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if list.projects().is_empty() {
                        render_placeholder(ui, colors);
                    } else {
                        let project_count = list.projects().len();
                        for project in list.projects() {
                            let is_active = project.id == list.active_id();
                            if render_tab(ui, project, is_active, project_count, colors)
                                && !is_active
                            {
                                switch_to = Some(project.id.clone());
                            }
                        }
                    }
                    if let FetchState::Error(msg) = list.fetch_state() {
                        ui.add_space(8.0);
                        ui.colored_label(colors.error, format!("workspaces: {msg}"));
                    }
                });
            });
    });

    // ── Live AccessKit: the strip container is a TabList ──────────────────────────────────────
    // Register the container id on its rect first so the node attaches under the correct parent,
    // then enrich it (Role::TabList + author_id). Sense::focusable so keyboard nav can land on it.
    let container_id = unsafe { egui::Id::from_high_entropy_bits(PROJECT_TABS_NODE_ID) };
    ui.interact(
        bar_rect,
        container_id,
        egui::Sense::focusable_noninteractive(),
    );
    ui.ctx().accesskit_node_builder(container_id, |node| {
        node.set_role(accesskit::Role::TabList);
        node.set_author_id(PROJECT_TABS_AUTHOR_ID.to_owned());
        node.set_label("Project tabs".to_owned());
    });

    switch_to
}

/// Render a single project tab as a real interactive egui widget and emit its `Role::Tab`
/// AccessKit node. Returns `true` if it was clicked this frame OR its context-menu "Switch to
/// Project" item was confirmed (both drive the same `active_project_id` switch).
///
/// MT-020: the tab is also a SECONDARY-clickable target. The shared MT-019 context menu is opened on
/// `response.secondary_clicked()` with `Switch to Project` enabled for an inactive tab (new / rename
/// / close are future-target — disabled + disclosed since the native shell has no workspace CRUD
/// calls yet). The menu reuses the SAME `tab_id` response that carries the named `project-tab-{id}`
/// node, so no new unnamed interactive node is created (MT-025 gate stays green).
fn render_tab(
    ui: &mut egui::Ui,
    project: &ProjectItem,
    is_active: bool,
    project_count: usize,
    colors: ProjectTabColors,
) -> bool {
    let tab_id = project_tab_egui_id(&project.id);

    // Truncate the label galley at MAX_TAB_LABEL_WIDTH with an ellipsis so a long project name
    // does not blow out the strip.
    let font = egui::FontId::proportional(13.0);
    let mut job = egui::text::LayoutJob::single_section(
        project.name.clone(),
        egui::TextFormat::simple(font, colors.text),
    );
    // Single-row truncation with an ellipsis: cap the width, allow one row, and let epaint append
    // the overflow character (…) when the name exceeds MAX_TAB_LABEL_WIDTH.
    job.wrap = egui::text::TextWrapping {
        max_width: MAX_TAB_LABEL_WIDTH,
        max_rows: 1,
        break_anywhere: false,
        overflow_character: Some('\u{2026}'),
    };
    let galley = ui.painter().layout_job(job);

    let pad = 8.0;
    let content_w = pad + galley.size().x + pad;
    let height = PROJECT_TAB_BAR_HEIGHT - 2.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(content_w, height), egui::Sense::hover());
    // Interact at the FIXED tab_id so the Response, its widget_info (Role/label/Action::Click),
    // the AccessKit bounding box, and the author_id all land on the SAME node (mirrors the MT-007
    // tab + close-button id discipline).
    let response = ui.interact(rect, tab_id, egui::Sense::click());

    if ui.is_rect_visible(rect) {
        let bg = if is_active {
            colors.active_bg
        } else if response.hovered() {
            colors.hover_bg
        } else {
            colors.inactive_bg
        };
        ui.painter().rect_filled(rect, 3.0, bg);
        let text_pos = egui::pos2(rect.left() + pad, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, colors.text);
        // Active-tab underline accent (paper-strip aesthetic): a thin accent bar along the bottom.
        if is_active {
            let underline = egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.bottom() - 2.0),
                egui::pos2(rect.right(), rect.bottom()),
            );
            ui.painter().rect_filled(underline, 0.0, colors.accent);
        }
    }

    // AccessKit: emit the Tab node enriched with role + author_id + selected state. egui already
    // derived Action::Click/Action::Focus from Sense::click(), so we ADD the Tab role + identity
    // here (mirrors the MT-007 tab body emission).
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Button,
            ui.is_enabled(),
            is_active,
            &project.name,
        )
    });
    ui.ctx().accesskit_node_builder(tab_id, |node| {
        node.set_role(accesskit::Role::Tab);
        node.set_author_id(project_tab_author_id(&project.id));
        node.set_label(project.name.clone());
        if is_active {
            node.set_selected(true);
        }
    });

    // MT-020 right-click context menu (CLOSED by default, so the default snapshot is unchanged).
    let mut menu_switch = false;
    let menu =
        ContextMenu::new("project").items(project_tab_context_items(is_active, project_count));
    crate::context_menu::offer_to_model(&response);
    if let Some(confirmed_id) = menu.show_on(&response) {
        if let Some(ProjectTabMenuAction::Activate) = project_tab_action_for_id(confirmed_id) {
            menu_switch = true;
        }
    }
    // Shift+F10 opens the project-tab menu when focused (keyboard parity; gated on focus).
    if response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::F10) && i.modifiers.shift)
    {
        crate::context_menu::request_open(ui.ctx(), response.id, response.rect.left_bottom());
    }

    response.clicked() || menu_switch
}

/// Render the single disabled "No projects" placeholder tab (empty workspace list). It is a
/// non-interactive `Role::Tab` label so the strip never renders empty and never crashes, and an
/// out-of-process model can read that the project list is empty by the `project-tab-none`
/// author_id. It carries NO click action, so it does not trip the interactive-naming gate.
fn render_placeholder(ui: &mut egui::Ui, colors: ProjectTabColors) {
    let label = "No projects";
    let font = egui::FontId::proportional(13.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, colors.disabled_text);
    let pad = 8.0;
    let content_w = pad + galley.size().x + pad;
    let height = PROJECT_TAB_BAR_HEIGHT - 2.0;
    let id = egui::Id::new(NO_PROJECTS_AUTHOR_ID);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(content_w, height), egui::Sense::hover());
    // Hover-only interaction (no click sense) so the placeholder is addressable/labelled but is
    // NOT an interactive control (the gate only flags clickable/focusable nodes without an id).
    ui.interact(rect, id, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let text_pos = egui::pos2(rect.left() + pad, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, colors.disabled_text);
    }
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_role(accesskit::Role::Tab);
        node.set_author_id(NO_PROJECTS_AUTHOR_ID.to_owned());
        node.set_label(label.to_owned());
        node.set_disabled();
    });
}

/// Colors the project-tab strip paints with, sourced from the active theme tokens by the caller so the
/// strip never reads egui's generic visuals (mirrors `tab_bar::TabBarColors` / `split_layout`).
#[derive(Debug, Clone, Copy)]
pub struct ProjectTabColors {
    /// Background fill of the whole strip and of inactive tabs.
    pub bar_bg: egui::Color32,
    /// Background fill of the active tab.
    pub active_bg: egui::Color32,
    /// Background fill of an inactive tab.
    pub inactive_bg: egui::Color32,
    /// Background fill of a hovered (inactive) tab.
    pub hover_bg: egui::Color32,
    /// Label text color.
    pub text: egui::Color32,
    /// Disabled placeholder text color.
    pub disabled_text: egui::Color32,
    /// Active-tab underline accent.
    pub accent: egui::Color32,
    /// Inline fetch-error label color.
    pub error: egui::Color32,
}
