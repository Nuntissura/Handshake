//! Bottom drawer stash shelf for the native Handshake shell (WP-KERNEL-011 MT-023, C6).
//!
//! ## What this is (no-context model navigation — HBR-VIS / HBR-SWARM)
//!
//! A collapsible panel that slides up from the bottom of the shell, ABOVE the always-visible MT-022
//! bottom search rail. A small affordance tab pinned to the bottom-right corner is ALWAYS visible (open
//! or collapsed); clicking it toggles the drawer. When open, the drawer shows a horizontally-scrolling
//! shelf of four typed cards — Agenda, Mail, Lists, Notes — each with a title, a badge count, and a
//! one-line subtitle. The drawer top edge is draggable to resize the height (100..=480px).
//!
//! The numbers on the cards come from `handshake_app_state_drawer_counts`; this file only draws them.
//!
//! ## Panel ordering (RISK-023-A) — egui-correct for THIS codebase
//!
//! The contract's "ORDER: drawer -> rail -> central" assumes egui stacks the FIRST-registered bottom
//! panel lowest. In THIS codebase the OPPOSITE is true and proven: the MT-022 rail registers AFTER the
//! status bar and sits ABOVE it (`app.rs`: "egui stacks bottom panels in registration order, so this
//! sits just above the status strip"). So to put the drawer ABOVE the rail (its required position), the
//! drawer panel must register AFTER the rail. The host calls [`DrawerStashShelf::show`] AFTER
//! `drive_search_rail` — see the `// ORDER:` comment in `app.rs::ui`. This is the egui-correct order for
//! this codebase, not a contract violation (disclosed deviation).
//!
//! ## Stable AccessKit ids (out-of-process steering — HBR-VIS)
//!
//! Seven FIXED nodes in the fresh 32..=38 band (disjoint from every other declared identity, all
//! `< PANE_NODE_ID_BASE`), all enumerated in [`crate::accessibility::DECLARED_IDENTITIES`]:
//! - affordance tab ([`DRAWER_AFFORDANCE_NODE_ID`] = 32, Role::Button) — ALWAYS in the live tree.
//! - shelf container ([`DRAWER_SHELF_NODE_ID`] = 33, Role::Group) — only when open.
//! - Agenda/Mail/Lists/Notes cards (34..=37, Role::Button) — only when open.
//! - resize handle ([`DRAWER_RESIZE_NODE_ID`] = 38, Role::Slider) — only when open.

use egui::accesskit;

use handshake_app_state_drawer_counts::DrawerCounts;

/// Fixed AccessKit/egui `NodeId` of the affordance tab (Role::Button). Fresh band slot 32. ALWAYS
/// visible (open or collapsed), so it is in the default-frame live tree every paint.
pub const DRAWER_AFFORDANCE_NODE_ID: u64 = 32;
/// Fixed `NodeId` of the shelf container (Role::Group). Fresh band slot 33. Open-only.
pub const DRAWER_SHELF_NODE_ID: u64 = 33;
/// Fixed `NodeId` base for the four cards (Agenda=34, Mail=35, Lists=36, Notes=37, all Role::Button).
pub const DRAWER_CARD_NODE_ID_BASE: u64 = 34;
/// Fixed `NodeId` of the resize handle (Role::Slider). Fresh band slot 38. Open-only.
pub const DRAWER_RESIZE_NODE_ID: u64 = 38;

/// The four card AccessKit node_ids in fixed logical order (Agenda, Mail, Lists, Notes), as a const
/// slice the collision registry can enumerate (a const slice cannot call the `node_id()` method).
pub const DRAWER_CARD_NODE_IDS: [u64; 4] = [
    DRAWER_CARD_NODE_ID_BASE,
    DRAWER_CARD_NODE_ID_BASE + 1,
    DRAWER_CARD_NODE_ID_BASE + 2,
    DRAWER_CARD_NODE_ID_BASE + 3,
];

/// The four card AccessKit author_ids in fixed logical order, as a const slice the collision registry
/// can enumerate (the `author_id()` method returns an owned `String`, not a `&'static str`).
pub const DRAWER_CARD_AUTHOR_IDS: [&str; 4] = [
    "hsk.drawer.card.agenda",
    "hsk.drawer.card.mail",
    "hsk.drawer.card.lists",
    "hsk.drawer.card.notes",
];

/// Stable out-of-process author_id for the affordance tab.
pub const DRAWER_AFFORDANCE_AUTHOR_ID: &str = "hsk.drawer.affordance";
/// Stable out-of-process author_id for the shelf container.
pub const DRAWER_SHELF_AUTHOR_ID: &str = "hsk.drawer.shelf";
/// Stable out-of-process author_id for the resize handle.
pub const DRAWER_RESIZE_AUTHOR_ID: &str = "hsk.drawer.resize_handle";

/// The default open height of the drawer (the contract's 220px default).
pub const DRAWER_DEFAULT_HEIGHT: f32 = 220.0;
/// The minimum resizable drawer height (AC-023-8).
pub const DRAWER_MIN_HEIGHT: f32 = 100.0;
/// The maximum resizable drawer height (AC-023-8).
pub const DRAWER_MAX_HEIGHT: f32 = 480.0;
/// The drawer's panel; under this name the height the person gave it is kept.
pub const DRAWER_PANEL_ID: &str = "hsk.drawer";
/// The fixed card width (the contract's 180px).
pub const DRAWER_CARD_WIDTH: f32 = 180.0;

// ===========================================================================
// Card kind.
// ===========================================================================

/// The four typed cards on the shelf, in their fixed logical order (CONTROL-023-F: stored + traversed
/// in this order — Agenda, Mail, Lists, Notes — for a stable AccessKit tree; the visual right-alignment
/// is a layout choice, never a Vec reversal that would confuse swarm agents).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerCardKind {
    Agenda,
    Mail,
    Lists,
    Notes,
}

impl DrawerCardKind {
    /// All four kinds in fixed logical order.
    pub fn all() -> &'static [DrawerCardKind] {
        &[
            DrawerCardKind::Agenda,
            DrawerCardKind::Mail,
            DrawerCardKind::Lists,
            DrawerCardKind::Notes,
        ]
    }

    /// The display title (PROOF-023-1b: `"Agenda"`, `"Mail"`, `"Lists"`, `"Notes"`).
    pub fn title(self) -> &'static str {
        match self {
            DrawerCardKind::Agenda => "Agenda",
            DrawerCardKind::Mail => "Mail",
            DrawerCardKind::Lists => "Lists",
            DrawerCardKind::Notes => "Notes",
        }
    }

    /// The snake_case suffix for the card's AccessKit author_id (`hsk.drawer.card.{snake}`).
    pub fn snake(self) -> &'static str {
        match self {
            DrawerCardKind::Agenda => "agenda",
            DrawerCardKind::Mail => "mail",
            DrawerCardKind::Lists => "lists",
            DrawerCardKind::Notes => "notes",
        }
    }

    /// The card's stable AccessKit author_id (`hsk.drawer.card.{snake}`).
    pub fn author_id(self) -> String {
        format!("hsk.drawer.card.{}", self.snake())
    }

    /// The card's fixed AccessKit `NodeId` (DRAWER_CARD_NODE_ID_BASE + logical index).
    pub fn node_id(self) -> u64 {
        let idx = match self {
            DrawerCardKind::Agenda => 0,
            DrawerCardKind::Mail => 1,
            DrawerCardKind::Lists => 2,
            DrawerCardKind::Notes => 3,
        };
        DRAWER_CARD_NODE_ID_BASE + idx
    }

    /// A small unicode glyph for the card icon (no icon font dependency yet — contract note).
    pub fn glyph(self) -> &'static str {
        match self {
            DrawerCardKind::Agenda => "📅",
            DrawerCardKind::Mail => "✉",
            DrawerCardKind::Lists => "▤",
            DrawerCardKind::Notes => "🗒",
        }
    }
}

impl std::fmt::Display for DrawerCardKind {
    /// PROOF-023-1b: the Display value is the bare title (`"Agenda"` etc.).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.title())
    }
}

// ===========================================================================
// Card.
// ===========================================================================

impl DrawerCardKind {
    /// Shows the card with its numbers. True when the person clicked it.
    fn show(self, ui: &mut egui::Ui, counts: &DrawerCounts, colors: DrawerColors) -> bool {
        let shown = crate::app::drawer::counted(self).map(|card| counts.card(card));
        let number = shown.map_or(0, |shown| shown.count.number);
        let id = unsafe { egui::Id::from_high_entropy_bits(self.node_id()) };
        let author_id = self.author_id();
        let label = format!("{} ({number})", self.title());

        // Allocate the fixed-size card rect, then SENSE the click on the FIXED id (the codebase's
        // fixed-id-button pattern: allocate -> interact at the fixed id -> manual paint -> widget_info ->
        // node). This guarantees the interactive node and the stable-id node are the SAME node (a single
        // Role::Button at NodeId 34..=37), so the card has exactly one addressable AccessKit node — never
        // a duplicate at an auto-allocated id. Single `Sense::click()` only (CONTROL-023-E: no drag sense
        // on the same rect, so no double-fire).
        let height = ui.available_height().max(48.0);
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(DRAWER_CARD_WIDTH, height), egui::Sense::hover());
        let resp = ui.interact(rect, id, egui::Sense::click());

        if ui.is_rect_visible(rect) {
            let bg = if resp.hovered() {
                colors.badge_bg
            } else {
                colors.card_bg
            };
            ui.painter().rect_filled(rect, 6.0, bg);
            // Paint the card content inside the rect via a child UI (label/badge/subtitle), which is
            // PRESENTATIONAL only — egui labels are non-interactive text, so they add no extra clickable
            // node. The one interactive node is the fixed-id `resp` above.
            let mut content = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect.shrink(8.0))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            content.horizontal(|ui| {
                ui.label(egui::RichText::new(self.glyph()).color(colors.card_text));
                ui.label(
                    egui::RichText::new(self.title())
                        .color(colors.card_text)
                        .strong(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::Frame::new()
                        .fill(colors.badge_bg)
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .corner_radius(8.0)
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(number.to_string())
                                    .color(colors.badge_text)
                                    .small(),
                            );
                        });
                });
            });
            let (line, color) = match shown {
                None => ("Coming soon".to_owned(), colors.muted_text),
                Some(shown) if shown.loading => ("Loading…".to_owned(), colors.muted_text),
                Some(shown) => match &shown.error {
                    Some(error) => (format!("Error: {error}"), colors.error_text),
                    None => (shown.count.line.clone(), colors.muted_text),
                },
            };
            content.label(egui::RichText::new(line).color(color).small());
        }

        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &label)
        });
        // Stable author_id + Button role on the SAME fixed-id node `resp` lives on.
        ui.ctx().accesskit_node_builder(id, move |node| {
            node.set_role(accesskit::Role::Button);
            node.set_author_id(author_id);
            node.set_label(label);
        });

        // Mail: a "Coming soon" tooltip on hover (AC-023-7). The host treats a Mail CLICK as a tooltip,
        // not a navigation (DrawerEvent::MailTooltip); the hover text keeps the affordance discoverable.
        let resp = if self == DrawerCardKind::Mail {
            resp.on_hover_text("Mail is not available yet")
        } else {
            resp
        };

        resp.clicked()
    }
}

/// Theme tokens the drawer paints with (from the active palette), so it flips dark<->light with the rest
/// of the shell.
#[derive(Debug, Clone, Copy)]
pub struct DrawerColors {
    pub panel_bg: egui::Color32,
    pub card_bg: egui::Color32,
    pub card_text: egui::Color32,
    pub muted_text: egui::Color32,
    pub badge_bg: egui::Color32,
    pub badge_text: egui::Color32,
    pub error_text: egui::Color32,
    pub affordance_bg: egui::Color32,
    pub affordance_hover_bg: egui::Color32,
    pub affordance_text: egui::Color32,
    pub resize_idle: egui::Color32,
    pub resize_hover: egui::Color32,
}

// ===========================================================================
// The drawer.
// ===========================================================================

/// What the host should do after a drawer frame: a card was activated (open its pane), the Mail tooltip
/// fired (no nav), or the affordance toggled the open state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawerEvent {
    /// A data card (Agenda / Lists / Notes) was clicked: the host opens the corresponding pane view.
    OpenCard(DrawerCardKind),
    /// The Mail card was clicked: show a "Coming soon" tooltip, do NOT navigate (AC-023-7 / AC-023-12).
    MailTooltip,
}

/// The bottom drawer stash shelf. Owns its open flag, resizable height, the four cards, and the resize
/// drag state. The host owns the persisted `bottom_drawer_open` flag (MT-014 `drawers.bottom`) and the
/// off-thread fetch wiring; this widget renders + reports events.
#[derive(Debug, Clone)]
pub struct DrawerStashShelf {
    /// Resizable open height in px (default 220, clamped 100..=480, and re-clamped to the available
    /// window height each frame — CONTROL-023-B).
    pub height: f32,
    /// `Some(start_height)` while the top edge is being dragged to resize; `None` otherwise.
    drag_resize_start: Option<f32>,
}

impl Default for DrawerStashShelf {
    fn default() -> Self {
        Self::new()
    }
}

impl DrawerStashShelf {
    /// A fresh drawer: default height, the four cards in fixed order, not dragging.
    pub fn new() -> Self {
        Self {
            height: DRAWER_DEFAULT_HEIGHT,
            drag_resize_start: None,
        }
    }

    /// Take the height the person gave the drawer, when none is being dragged now.
    pub fn use_kept_height(&mut self, ctx: &egui::Context) {
        if self.drag_resize_start.is_none() {
            self.height = crate::person_view::panel_width(ctx, DRAWER_PANEL_ID, self.height);
        }
    }

    /// Clamp the height to the resizable range AND to the available window height so the drawer + rail +
    /// status bar can never exceed the window and collapse the CentralPanel (RISK-023-B / CONTROL-023-B).
    /// `reserved_below` is the px already claimed by the rail + status bar below the drawer.
    pub fn clamp_height(&mut self, available_window_height: f32, reserved_below: f32) {
        let ceiling = (available_window_height - reserved_below - 40.0).max(DRAWER_MIN_HEIGHT);
        let max = DRAWER_MAX_HEIGHT.min(ceiling);
        self.height = self
            .height
            .clamp(DRAWER_MIN_HEIGHT, max.max(DRAWER_MIN_HEIGHT));
    }

    /// Render the affordance tab as a bottom-right anchored overlay button (ALWAYS visible, open or
    /// collapsed — AC-023-1). Uses the codebase's fixed-id button pattern so its AccessKit NodeId is
    /// stable. Returns `true` if clicked. `open` flips the glyph so a model can read the current state.
    pub fn show_affordance(&self, ctx: &egui::Context, open: bool, colors: DrawerColors) -> bool {
        let id = unsafe { egui::Id::from_high_entropy_bits(DRAWER_AFFORDANCE_NODE_ID) };
        let glyph = if open { "▼ stash" } else { "▲ stash" };
        let mut clicked = false;
        // Anchored above the 32px rail + ~24px status bar so it never overlaps them.
        egui::Area::new(egui::Id::new("hsk.drawer.affordance_area"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-8.0, -64.0))
            .order(egui::Order::Foreground)
            // The Area's own background must NOT be sensed: an interactable Area registers an anonymous
            // (role Unknown, Action::Click) AccessKit node that trips the MT-025 interactive-naming gate
            // (the same pitfall the MT-022 rail avoided with its ScrollArea). Only the explicit
            // `ui.interact` button below is interactive, and it carries the stable author_id.
            .interactable(false)
            .show(ctx, |ui| {
                let g = ui.painter().layout_no_wrap(
                    glyph.to_owned(),
                    egui::FontId::proportional(12.0),
                    colors.affordance_text,
                );
                let size = egui::vec2(g.size().x + 16.0, 24.0);
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let resp = ui
                    .interact(rect, id, egui::Sense::click())
                    .on_hover_text(if open {
                        "Close the stash drawer"
                    } else {
                        "Open the stash drawer"
                    });
                if ui.is_rect_visible(rect) {
                    let bg = if resp.hovered() {
                        colors.affordance_hover_bg
                    } else {
                        colors.affordance_bg
                    };
                    ui.painter().rect_filled(rect, 4.0, bg);
                    let g2 = ui.painter().layout_no_wrap(
                        glyph.to_owned(),
                        egui::FontId::proportional(12.0),
                        colors.affordance_text,
                    );
                    ui.painter().galley(
                        egui::pos2(
                            rect.center().x - g2.size().x * 0.5,
                            rect.center().y - g2.size().y * 0.5,
                        ),
                        g2,
                        colors.affordance_text,
                    );
                }
                let aria = if open {
                    "Close stash drawer"
                } else {
                    "Open stash drawer"
                };
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), aria)
                });
                ui.ctx().accesskit_node_builder(id, |node| {
                    node.set_role(accesskit::Role::Button);
                    node.set_author_id(DRAWER_AFFORDANCE_AUTHOR_ID.to_owned());
                    node.set_label(aria.to_owned());
                });
                clicked = resp.clicked();
            });
        clicked
    }

    /// Render the open drawer panel INSIDE an already-opened bottom panel `ui` (the host registers the
    /// `TopBottomPanel::bottom("hsk.drawer")` AFTER the rail panel so the drawer stacks ABOVE the rail in
    /// this codebase's registration-order convention — see the module docs). The resize handle
    /// changes `self.height`.
    pub fn show_open_panel(
        &mut self,
        ui: &mut egui::Ui,
        counts: &DrawerCounts,
        colors: DrawerColors,
    ) -> Option<DrawerEvent> {
        // ── Resize handle: a 4px draggable strip at the very top (AC-023-8). ──
        let resize_id = unsafe { egui::Id::from_high_entropy_bits(DRAWER_RESIZE_NODE_ID) };
        let (resize_rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
        let resize_resp = ui.interact(resize_rect, resize_id, egui::Sense::drag());
        if resize_resp.drag_started() {
            self.drag_resize_start = Some(self.height);
        }
        if resize_resp.dragged() {
            // Dragging UP (negative dy) grows the drawer; clamp to the resizable range.
            self.height = (self.height - resize_resp.drag_delta().y)
                .clamp(DRAWER_MIN_HEIGHT, DRAWER_MAX_HEIGHT);
        }
        if resize_resp.drag_stopped() {
            self.drag_resize_start = None;
            crate::person_view::keep_panel_width(ui.ctx(), DRAWER_PANEL_ID, self.height, DRAWER_DEFAULT_HEIGHT);
        }
        if ui.is_rect_visible(resize_rect) {
            let fill = if resize_resp.hovered() || resize_resp.dragged() {
                colors.resize_hover
            } else {
                colors.resize_idle
            };
            ui.painter().rect_filled(resize_rect, 0.0, fill);
        }
        if resize_resp.hovered() || resize_resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        // Resize handle as a stable Role::Slider node (the semantically-closest role for a resize edge).
        let height_now = self.height;
        resize_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Other,
                ui.is_enabled(),
                "Resize stash drawer",
            )
        });
        ui.ctx().accesskit_node_builder(resize_id, move |node| {
            node.set_role(accesskit::Role::Slider);
            node.set_author_id(DRAWER_RESIZE_AUTHOR_ID.to_owned());
            node.set_label("Resize stash drawer".to_owned());
            node.add_action(accesskit::Action::SetValue);
            node.set_numeric_value(height_now as f64);
            node.set_min_numeric_value(DRAWER_MIN_HEIGHT as f64);
            node.set_max_numeric_value(DRAWER_MAX_HEIGHT as f64);
        });

        // ── Shelf container node (Role::Group) at a stable id, wrapping the horizontal card row. ──
        let shelf_id = unsafe { egui::Id::from_high_entropy_bits(DRAWER_SHELF_NODE_ID) };
        ui.ctx().accesskit_node_builder(shelf_id, |node| {
            node.set_role(accesskit::Role::Group);
            node.set_author_id(DRAWER_SHELF_AUTHOR_ID.to_owned());
            node.set_label("Stash shelf".to_owned());
        });

        let mut nav = None;
        // Horizontal scroll shelf. CONTROL-023-F: cards render right-to-left for the right-aligned
        // visual (Agenda rightmost) WITHOUT reversing the Vec — the AccessKit tree keeps the logical
        // Agenda→Notes order, so swarm agents read a stable card sequence.
        egui::ScrollArea::horizontal()
            .id_salt("hsk.drawer.scroll")
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    for &card in DrawerCardKind::all() {
                        if card.show(ui, counts, colors) && nav.is_none() {
                            nav = Some(match card {
                                DrawerCardKind::Mail => DrawerEvent::MailTooltip,
                                other => DrawerEvent::OpenCard(other),
                            });
                        }
                        ui.add_space(8.0);
                    }
                });
            });
        nav
    }
}
