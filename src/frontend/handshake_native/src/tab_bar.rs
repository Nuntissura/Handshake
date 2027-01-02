//! Per-pane tabbed regions for the native work surface (WP-KERNEL-011 MT-007).
//!
//! ## What this provides
//!
//! Each pane in the MT-005 [`crate::pane_registry::PaneRegistry`] gets a horizontal **tab bar**
//! rendered above its content area (MT-006 split rects). A tab bar lets the operator (or an
//! out-of-process agent) open / close / reorder / pin tabs, shows a dirty-dot on tabs with unsaved
//! state, and supports **dragging a tab from one pane region into another**.
//!
//! ## State model (single source of truth)
//!
//! - [`TabState`]   — one open tab (a [`PaneType`] + optional content id + pinned/dirty flags).
//! - [`TabBarState`] — the ordered list of tabs for ONE pane region plus its `active_index`.
//! - [`TabDragPayload`] / [`TabDropTarget`] — the cross-pane drag/drop contract.
//!
//! `TabBarState` is `Serialize`/`Deserialize` because MT-009 persists per-pane tab state inside the
//! layout snapshot (`tabs` / `activeTab` in the React schema). Inter-pane drag state lives at the
//! [`crate::app::HandshakeApp`] level (not inside `TabBarState`) because a drop crosses pane
//! boundaries — see [`apply_drop`].
//!
//! ## Why hand-rolled tabs over `egui_tiles`
//!
//! `egui_tiles` owns its own tab containers, but it does NOT expose the contract's explicit
//! `TabState { pinned, dirty, content_id }` model, the React `TAB_LABEL_BY_ID` labels, the
//! pin-stabilization ordering, or the per-tab `Role::Tab` AccessKit nodes with the exact
//! `tab-{pane_id}-{index}` author_ids the MT-007 acceptance criteria assert by string. The tab
//! surface is a focused widget over the existing registry; `egui_tiles` remains available for
//! free-form docking where its tree model is the right tool.
//!
//! ## Stable AccessKit ids (out-of-process steering)
//!
//! Per-pane tab-bar **containers** get fixed `NodeId`s in the dedicated 60-63 band (declared in
//! [`crate::accessibility::registry::DECLARED_IDENTITIES`]), strictly below the pane id base (100)
//! and disjoint from chrome (10/20/21) and dividers (30/31). Individual **Tab** and **close-button**
//! nodes are dynamic (their count changes as tabs open/close), so their `egui::Id`s are derived from
//! their stable author_id STRING (`tab-{pane_id}-{index}` / `tab-close-{pane_id}-{index}`) via
//! `egui::Id::new`. That keeps a tab's id stable for a given (pane, index) across frames — the
//! contract's accepted index-based identity — while egui's hashing keeps them clear of the small
//! fixed id band. A model looks up the current tab ids from the live AccessKit snapshot before
//! dispatching an action (indices are recalculated each frame after reorders/closes).

use egui::accesskit;
pub use handshake_app_state_navigation::tabs::*;

use crate::context_menu::ContextMenu;
use crate::context_menu_surfaces::{tab_action_for_id, tab_context_items, TabMenuAction};
use crate::module_switcher::ModuleId;
use crate::pane_header::module_label_for_tab;
use crate::pane_registry::PaneType;

/// Tab bar height in logical pixels. Matches the React CSS tab bar (`app/src/App.css`).
pub const TAB_BAR_HEIGHT: f32 = 32.0;
/// Height of one tab inside the bar.
const TAB_HEIGHT: f32 = TAB_BAR_HEIGHT - 6.0;
const OVERFLOW_BUTTON_WIDTH: f32 = 24.0;

/// Radius of the unsaved-state dirty-dot painted to the left of a dirty tab's label.
const DIRTY_DOT_RADIUS: f32 = 2.5;

/// Glyph drawn before a pinned tab's label. `'●'` is used (not the 📌 emoji) for renderer
/// reliability: color-emoji rendering with wgpu is complex and platform-variable, while a filled
/// circle renders consistently everywhere (contract implementation note).
const PIN_GLYPH: &str = "\u{25CF}"; // ●
/// Close-button glyph.
const CLOSE_GLYPH: &str = "\u{00D7}"; // ×

/// AccessKit `NodeId` band base for per-pane tab-bar CONTAINER nodes (`Role::TabList`). The four
/// fixed-position panes (pane-a..pane-d) map to 60..63 by their spatial slot. Strictly below the
/// pane id base (100) and disjoint from chrome (10/20/21) + dividers (30/31). Declared in
/// [`crate::accessibility::registry::DECLARED_IDENTITIES`] so the collision test covers them.
pub const TABBAR_NODE_ID_BASE: u64 = 60;

/// The four fixed pane slots, in stable spatial order, paired with their tab-bar container NodeId.
/// Mirrors the `split_layout` 2x2 grid order so a tab-bar id maps 1:1 to its pane slot.
pub const TABBAR_SLOTS: [(&str, u64); 4] = [
    ("pane-a", TABBAR_NODE_ID_BASE),     // 60
    ("pane-b", TABBAR_NODE_ID_BASE + 1), // 61
    ("pane-c", TABBAR_NODE_ID_BASE + 2), // 62
    ("pane-d", TABBAR_NODE_ID_BASE + 3), // 63
];

/// The fixed tab-bar container NodeId for a pane slot, if it is one of the four grid panes.
/// Dynamic panes added later have no fixed slot and fall back to a hashed id (see [`tabbar_egui_id`]).
pub fn tabbar_node_id(pane_id: &str) -> Option<u64> {
    TABBAR_SLOTS
        .iter()
        .find(|(slot, _)| *slot == pane_id)
        .map(|(_, id)| *id)
}

/// Stable out-of-process author_id for a pane's tab-bar container (`tabbar-{pane_id}`).
pub fn tabbar_author_id(pane_id: &str) -> String {
    format!("tabbar-{pane_id}")
}

/// Stable out-of-process author_id for a single tab (`tab-{pane_id}-{index}`).
pub fn tab_author_id(pane_id: &str, index: usize) -> String {
    format!("tab-{pane_id}-{index}")
}

/// The special stable id the React app gives the pane-a User Manual tab so the diagnostics/UserManual
/// surface keeps ONE agent-stable handle regardless of its tab index (`app/src/App.tsx` lines
/// 1847-1850 `USERMANUAL_DIAGNOSTICS_TAB_STABLE_ID`). Adopted verbatim as the AccessKit author_id for
/// that one tab (MT-013). Every other tab uses the index-based [`tab_author_id`].
pub const USERMANUAL_DIAGNOSTICS_TAB_STABLE_ID: &str = "hs-usermanual-diagnostics-tab";

/// The author_id a tab should carry, honoring the MT-013 pane-a User-Manual override: pane-a's
/// `UserManual` tab gets [`USERMANUAL_DIAGNOSTICS_TAB_STABLE_ID`] instead of the index-based
/// `tab-pane-a-{index}` id; every other (pane, tab) uses [`tab_author_id`]. This keeps the
/// diagnostics surface addressable by ONE stable handle even as it moves index (the React contract).
pub fn tab_author_id_for(pane_id: &str, index: usize, pane_type: &PaneType) -> String {
    if pane_id == "pane-a" && *pane_type == PaneType::UserManual {
        USERMANUAL_DIAGNOSTICS_TAB_STABLE_ID.to_owned()
    } else {
        tab_author_id(pane_id, index)
    }
}

/// Whether an AccessKit author id is one emitted by the production tab-bar contract.
///
/// Consumers must use this instead of inventing a prefix: ordinary tabs are
/// `tab-{pane_id}-{index}`, while the User Manual has one deliberate stable-id override.
pub fn is_tab_author_id(author_id: &str) -> bool {
    if author_id == USERMANUAL_DIAGNOSTICS_TAB_STABLE_ID {
        return true;
    }
    if author_id.starts_with("tab-close-") {
        return false;
    }
    let Some(rest) = author_id.strip_prefix("tab-") else {
        return false;
    };
    let Some((pane_id, index)) = rest.rsplit_once('-') else {
        return false;
    };
    !pane_id.is_empty() && index.parse::<usize>().is_ok()
}

/// Stable author_id of the button that lists every tab of a bar; its entries add `-{index}`.
pub fn tab_overflow_author_id(pane_id: &str) -> String {
    format!("tabbar-overflow-{pane_id}")
}

/// Stable out-of-process author_id for a tab's close button (`tab-close-{pane_id}-{index}`).
pub fn tab_close_author_id(pane_id: &str, index: usize) -> String {
    format!("tab-close-{pane_id}-{index}")
}

/// Stable `egui::Id` for a pane's tab-bar container. For the four fixed grid panes this is the
/// fixed-value id (so its AccessKit `NodeId` equals [`tabbar_node_id`]); for any other pane it is
/// derived from the author_id string so it is still stable across frames.
pub fn tabbar_egui_id(pane_id: &str) -> egui::Id {
    match tabbar_node_id(pane_id) {
        // # Safety: a single hand-assigned, never-reused fixed id (60..63) cannot self-collide;
        // entropy only affects egui's child IdMap distribution. The band is disjoint from all other
        // declared ids by construction (see TABBAR_NODE_ID_BASE doc).
        Some(node_id) => unsafe { egui::Id::from_high_entropy_bits(node_id) },
        None => egui::Id::new(tabbar_author_id(pane_id)),
    }
}

/// The interactions a single frame of a tab bar produced, surfaced to the caller so the app can wire
/// them to registry / cross-pane state. All `Option`/`Vec` fields are `None`/empty when nothing
/// happened that frame.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TabBarResponse {
    /// A tab was clicked to activate it (index AFTER any same-frame reorder).
    pub activated_index: Option<usize>,
    /// A tab's close button was clicked (index into the bar at render time).
    pub closed_index: Option<usize>,
    /// A pin/unpin was requested (index, new pinned state).
    pub pin_toggled: Option<(usize, bool)>,
    /// A drag of a tab STARTED this frame (source index).
    pub drag_started: Option<usize>,
    /// A drop COMPLETED on this bar this frame: (payload, drop target).
    pub drop_completed: Option<(TabDragPayload, TabDropTarget)>,
    /// MT-020 context menu: "Close Others" was chosen for this tab (keep `index`, close the rest).
    pub close_others_index: Option<usize>,
    /// MT-020 context menu: "Close All" was chosen (close every tab in this bar).
    pub close_all: bool,
    /// MT-020 context menu: "Pop Out" was chosen for the pane hosting this bar (the app pops the pane
    /// into its own OS window). Carries the right-clicked tab index for symmetry; the pop-out acts on
    /// the whole pane (MT-008 pops a pane, not a single tab — see the MT-020 deviation note).
    pub pop_out_requested: bool,
}

impl TabBarResponse {
    fn any(&self) -> bool {
        self.activated_index.is_some()
            || self.closed_index.is_some()
            || self.pin_toggled.is_some()
            || self.drag_started.is_some()
            || self.drop_completed.is_some()
            || self.close_others_index.is_some()
            || self.close_all
            || self.pop_out_requested
    }
}

/// Colors the tab bar paints with, sourced from the active theme tokens by the caller so the tab bar
/// never reads egui's generic visuals for its themed surfaces (mirrors `split_layout::DividerColors`).
#[derive(Debug, Clone, Copy)]
pub struct TabBarColors {
    /// Background fill of the active tab.
    pub active_bg: egui::Color32,
    /// Background fill of an inactive tab (and the bar itself).
    pub inactive_bg: egui::Color32,
    /// Label text color.
    pub text: egui::Color32,
    /// Dirty-dot + pin glyph accent color.
    pub accent: egui::Color32,
    /// Drop-zone highlight while a tab is hovering over this bar.
    pub drop_highlight: egui::Color32,
}

/// Stateless renderer for one pane's tab bar. Borrows the [`TabBarState`] at `show` time and owns
/// nothing (mirrors `split_layout::SplitLayoutWidget`).
pub struct TabBar;

impl TabBar {
    /// Render `state`'s tab bar into `ui` and return the interactions it produced.
    ///
    /// Rendering:
    /// - a horizontal scroll area of tab buttons, each showing (optional) pin glyph, (optional)
    ///   dirty-dot, the label, and a close button (`×`) that is hidden for pinned tabs;
    /// - the active tab uses `colors.active_bg`;
    /// - left/right arrow keys cycle the active tab while the tab bar (or one of its tabs) is focused;
    /// - each tab is a `dnd_drag_source` (payload [`TabDragPayload`]) and the whole bar is a
    ///   `dnd_drop_zone` (so a tab from ANOTHER pane can be dropped here).
    ///
    /// AccessKit:
    /// - the bar is a `Role::TabList` node with author_id `tabbar-{pane_id}`;
    /// - each tab is a `Role::Tab` node with author_id `tab-{pane_id}-{index}` + `Action::Click`/
    ///   `Action::Focus`; the active tab is marked selected;
    /// - each close button is a `Role::Button` node with author_id `tab-close-{pane_id}-{index}`.
    ///
    /// `active_module` (MT-013) is the work-surface MODULE the pane is currently showing; it drives
    /// the per-tab module/type BADGE suffix (e.g. `Inference Lab (LAB)`) via
    /// [`crate::pane_header::module_label_for_tab`], and the badge text is also written to the tab
    /// node's AccessKit `description` so a model reads the module without pixels.
    pub fn show(
        ui: &mut egui::Ui,
        state: &TabBarState,
        colors: TabBarColors,
        active_module: ModuleId,
    ) -> TabBarResponse {
        let mut response = TabBarResponse::default();
        let pane_id = state.pane_id.as_ref().to_owned();
        let bar_egui_id = tabbar_egui_id(&pane_id);

        // Paint the bar background.
        let bar_rect = ui.available_rect_before_wrap();
        if ui.is_rect_visible(bar_rect) {
            ui.painter().rect_filled(bar_rect, 0.0, colors.inactive_bg);
        }

        // ── Drop zone: a tab dragged from ANY pane can be dropped onto this bar ──────────────────
        // dnd_drop_zone draws the inner content and reports whether a payload was released over it.
        // The drop zone's accept rect is the rect its CONTENT allocates, so the content must span the
        // FULL tab-bar strip — otherwise releasing a tab over the empty part of the strip (past the
        // last tab) would miss the zone. We force the content to claim the full bar width + height.
        let frame = egui::Frame::default().inner_margin(egui::Margin::symmetric(4, 2));
        let bar_width = bar_rect.width();
        let bar_height = bar_rect.height();
        let (_, dropped) = ui.dnd_drop_zone::<TabDragPayload, _>(frame, |ui| {
            ui.set_min_width((bar_width - 8.0).max(0.0)); // minus inner margin so it fits the strip
            ui.set_min_height((bar_height - 4.0).max(0.0));
            // A row starts as high as one control and grows with its content. Rows lower than a tab
            // would put every next tab below the middle of the one before.
            ui.spacing_mut().interact_size.y = TAB_HEIGHT;
            ui.horizontal(|ui| {
                let overflow_id = bar_egui_id.with("overflow");
                let overflows = ui.data(|data| data.get_temp(overflow_id)).unwrap_or(false);
                let free_width = ui.available_width();
                let list_width = OVERFLOW_BUTTON_WIDTH + ui.spacing().item_spacing.x;
                let scroll_width = if overflows {
                    free_width - list_width
                } else {
                    free_width
                };
                let content_width = ui
                    .scope(|ui| {
                        // A non-floating horizontal scrollbar consumes most of this fixed 32px strip,
                        // clipping tab/close hit targets to a few pixels whenever the tabs overflow.
                        // Overlay the scrollbar so the full-height controls remain visible and usable.
                        ui.style_mut().spacing.scroll.floating = true;
                        // A plain mouse wheel moves the tabs too.
                        ui.style_mut().always_scroll_the_only_direction = true;
                        egui::ScrollArea::horizontal()
                            .id_salt(("tab-bar-scroll", &pane_id))
                            .max_width(scroll_width.max(0.0))
                            .show(ui, |ui| {
                                Self::render_tabs(
                                    ui,
                                    state,
                                    &pane_id,
                                    colors,
                                    active_module,
                                    &mut response,
                                );
                            })
                            .content_size
                            .x
                    })
                    .inner;
                if overflows {
                    Self::render_overflow_list(ui, state, &pane_id, &mut response);
                }
                let overflows_now = content_width > free_width;
                if overflows_now != overflows {
                    ui.data_mut(|data| {
                        data.insert_temp(overflow_id, overflows_now);
                        // The width of the row changes: bring the active tab into view again.
                        data.remove::<usize>(bar_egui_id.with("shown-tab"));
                    });
                    ui.ctx().request_repaint();
                }
            });
        });

        // A payload released over this bar: a cross-pane (or same-pane) move COMPLETED. Default drop
        // position is append (usize::MAX); a future MT can refine to an insertion gap from the
        // pointer x. Recording the completed drop here is the single place the app reconciles the
        // source/target bars (see `apply_drop`), avoiding the duplicated/lost-tab race.
        if let Some(payload) = dropped {
            let target = TabDropTarget {
                target_pane_id: state.pane_id.clone(),
                insert_before_index: usize::MAX,
            };
            response.drop_completed = Some(((*payload).clone(), target));
        }

        // ── Keyboard arrow-key tab cycling (only while the bar or a tab is focused) ──────────────
        // Gated on focus so arrow keys never steal input from a focused widget inside the pane body
        // (mirrors the divider keyboard gate in split_layout).
        let bar_focused = ui.memory(|m| {
            m.focused().is_some_and(|f| {
                f == bar_egui_id
                    || state
                        .tabs
                        .iter()
                        .enumerate()
                        .any(|(i, t)| f == Self::tab_egui_id(&pane_id, i, &t.pane_type))
            })
        });
        if bar_focused {
            let (mut left, mut right) = (false, false);
            ui.input(|i| {
                left = i.key_pressed(egui::Key::ArrowLeft);
                right = i.key_pressed(egui::Key::ArrowRight);
            });
            if left {
                let mut next = state.active_index;
                if !state.tabs.is_empty() {
                    next = (state.active_index + state.tabs.len() - 1) % state.tabs.len();
                }
                response.activated_index = Some(next);
            } else if right {
                let mut next = state.active_index;
                if !state.tabs.is_empty() {
                    next = (state.active_index + 1) % state.tabs.len();
                }
                response.activated_index = Some(next);
            }
        }

        // ── Live AccessKit: the bar container is a TabList ───────────────────────────────────────
        // Register the bar id on its rect first so the node attaches under the correct parent, then
        // enrich it (Role::TabList + author_id). Sense::focusable so keyboard nav can land on the bar.
        ui.interact(
            bar_rect,
            bar_egui_id,
            egui::Sense::focusable_noninteractive(),
        );
        ui.ctx().accesskit_node_builder(bar_egui_id, |node| {
            node.set_role(accesskit::Role::TabList);
            node.set_author_id(tabbar_author_id(&pane_id));
            node.set_label(format!("Tab bar for {pane_id}"));
        });

        let _ = response.any(); // response is returned; `any` is a test/debug helper.
        response
    }

    /// Stable `egui::Id` for a single tab. Derived from the (override-aware) author_id string so the
    /// live egui/AccessKit node carries the SAME id the author_id implies — including the MT-013
    /// pane-a User-Manual override ([`USERMANUAL_DIAGNOSTICS_TAB_STABLE_ID`]). Dynamic count keeps it
    /// clear of the fixed id band used by chrome/dividers/tab-bar-containers.
    fn tab_egui_id(pane_id: &str, index: usize, pane_type: &PaneType) -> egui::Id {
        egui::Id::new(tab_author_id_for(pane_id, index, pane_type))
    }

    /// Stable `egui::Id` for a tab's close button.
    fn close_egui_id(pane_id: &str, index: usize) -> egui::Id {
        egui::Id::new(tab_close_author_id(pane_id, index))
    }

    /// The button at the end of a bar whose tabs do not all fit: it lists every tab by name.
    fn render_overflow_list(
        ui: &mut egui::Ui,
        state: &TabBarState,
        pane_id: &str,
        response: &mut TabBarResponse,
    ) {
        let size = egui::vec2(OVERFLOW_BUTTON_WIDTH, TAB_HEIGHT);
        let button = ui
            .add(egui::Button::new("\u{00BB}").min_size(size))
            .on_hover_text("All tabs of this pane");
        crate::accessibility::emit_interactive_node(
            ui.ctx(),
            button.id,
            &tab_overflow_author_id(pane_id),
        );
        ui.ctx()
            .accesskit_node_builder(button.id, |node| node.set_label("All tabs of this pane"));
        egui::Popup::menu(&button).show(|ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (index, tab) in state.tabs.iter().enumerate() {
                    let entry = ui.selectable_label(index == state.active_index, tab.label());
                    let author_id = format!("{}-{index}", tab_overflow_author_id(pane_id));
                    crate::accessibility::emit_interactive_node(ui.ctx(), entry.id, &author_id);
                    if entry.clicked() {
                        response.activated_index = Some(index);
                    }
                }
            });
        });
    }

    /// Render every tab button into the (already horizontal) `ui`, recording interactions into
    /// `response`.
    fn render_tabs(
        ui: &mut egui::Ui,
        state: &TabBarState,
        pane_id: &str,
        colors: TabBarColors,
        active_module: ModuleId,
        response: &mut TabBarResponse,
    ) {
        // A tab that becomes the active one is brought into view.
        let shown_id = tabbar_egui_id(pane_id).with("shown-tab");
        let shown = ui.data(|data| data.get_temp::<usize>(shown_id));
        ui.data_mut(|data| data.insert_temp(shown_id, state.active_index));
        for (index, tab) in state.tabs.iter().enumerate() {
            let is_active = index == state.active_index;
            // The MT-013 module/type badge for this tab: derived from the tab's PaneType + the pane's
            // active module. Rendered as a suffix `(LAB)` after the label and mirrored into the tab
            // node's AccessKit description. Empty for a tab in no module (only Placeholder).
            let module_badge = module_label_for_tab(&tab.pane_type, active_module);
            // Each tab is a horizontal group: [drag-source body] [close button]. The close button is
            // rendered as a SIBLING widget OUTSIDE the drag source so a click on it is never swallowed
            // by the body's drag/click sense (the two rects do not overlap).
            let row = ui.horizontal(|ui| {
                Self::render_tab_body(
                    ui,
                    state,
                    tab,
                    index,
                    is_active,
                    pane_id,
                    colors,
                    module_badge,
                    response,
                );
                if !tab.pinned {
                    Self::render_close_button(ui, &tab.label(), index, pane_id, colors, response);
                }
            });
            if is_active && shown != Some(index) {
                row.response.scroll_to_me(None);
            }
        }
    }

    /// Render the close button (`×`) for an unpinned tab as a standalone interactive widget and emit
    /// its `Role::Button` AccessKit node (author_id `tab-close-{pane_id}-{index}`). Records a close
    /// request into `response`.
    fn render_close_button(
        ui: &mut egui::Ui,
        label: &str,
        index: usize,
        pane_id: &str,
        colors: TabBarColors,
        response: &mut TabBarResponse,
    ) {
        let close_w = 16.0;
        let height = TAB_HEIGHT;
        let close_id = Self::close_egui_id(pane_id, index);
        // Reserve the space, then interact at the FIXED close_id so the Response, its widget_info
        // (Role::Button + label + Action::Click), the AccessKit bounding box, and the author_id all
        // land on the SAME node — otherwise `allocate_exact_size`'s auto-generated id would carry the
        // label+bbox while a separate empty node carried the author_id (and the close button would be
        // unaddressable / lack a bounding box for pointer clicks).
        let (close_rect, _) =
            ui.allocate_exact_size(egui::vec2(close_w, height), egui::Sense::hover());
        let close_resp = ui.interact(close_rect, close_id, egui::Sense::click());

        if ui.is_rect_visible(close_rect) {
            let close_color = if close_resp.hovered() {
                colors.accent
            } else {
                colors.text
            };
            let cg = ui.painter().layout_no_wrap(
                CLOSE_GLYPH.to_owned(),
                egui::FontId::proportional(14.0),
                close_color,
            );
            ui.painter().galley(
                egui::pos2(
                    close_rect.center().x - cg.size().x * 0.5,
                    close_rect.center().y - cg.size().y * 0.5,
                ),
                cg,
                close_color,
            );
        }

        if close_resp.clicked() {
            response.closed_index = Some(index);
        }
        // AccessKit: the close button is a Role::Button (from widget_info) addressable out-of-process.
        close_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                format!("Close {label}"),
            )
        });
        ui.ctx().accesskit_node_builder(close_id, |node| {
            node.set_author_id(tab_close_author_id(pane_id, index));
        });
    }

    /// Render the tab body (pin glyph, dirty-dot, label) as a drag source and emit its `Role::Tab`
    /// AccessKit node. Records activation / pin-toggle / drag-start into `response`.
    #[allow(clippy::too_many_arguments)]
    fn render_tab_body(
        ui: &mut egui::Ui,
        state: &TabBarState,
        tab: &TabState,
        index: usize,
        is_active: bool,
        pane_id: &str,
        colors: TabBarColors,
        module_badge: &str,
        response: &mut TabBarResponse,
    ) {
        let tab_id = Self::tab_egui_id(pane_id, index, &tab.pane_type);
        let label = tab.label();

        // Width of the body content = [pin glyph] [dirty dot] [label] [module badge suffix].
        let font = egui::FontId::proportional(13.0);
        let label_galley = ui
            .painter()
            .layout_no_wrap(label.clone(), font, colors.text);
        // MT-013 module/type badge, painted as a smaller, subtler `(LAB)` suffix after the label
        // (the contract's "shorter suffix format for space efficiency"). Empty -> no badge, no width.
        let badge_text = if module_badge.is_empty() {
            String::new()
        } else {
            format!(" ({module_badge})")
        };
        let badge_galley = if badge_text.is_empty() {
            None
        } else {
            Some(ui.painter().layout_no_wrap(
                badge_text.clone(),
                egui::FontId::proportional(10.0),
                colors.accent,
            ))
        };
        let badge_w = badge_galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
        let pad = 6.0;
        let glyph_w = if tab.pinned { 12.0 } else { 0.0 };
        let dot_w = if tab.dirty {
            DIRTY_DOT_RADIUS * 2.0 + 4.0
        } else {
            0.0
        };
        let content_w = pad + glyph_w + dot_w + label_galley.size().x + badge_w + pad;
        let height = TAB_HEIGHT;

        // The body is the drag SOURCE: dragging it produces a TabDragPayload the drop zone consumes.
        let payload = TabDragPayload::from_tab(state.pane_id.clone(), index, tab);
        let body_payload = payload.clone();
        // Reuse `tab_id` for the drag wrapper and the addressable child response. egui merges repeated
        // same-id senses into one click+drag hit target; a distinct drag-only wrapper would sit above the
        // clickable Tab response and suppress real pointer clicks at the tab's centre.
        let inner = ui.dnd_drag_source(tab_id, payload, |ui| {
            // Allocate the body rect for painting only (Sense::hover, NOT click): the dnd_drag_source
            // wrapper adds drag sense at `tab_id`, and the explicit `ui.interact(.., tab_id,
            // click_and_drag)` below adds click sense + the Tab role/author_id. Using Sense::click here
            // would create an extra anonymous clickable node (role Unknown, no author_id) that trips
            // the MT-025 `assert_no_unnamed_interactive` gate.
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(content_w, height), egui::Sense::hover());
            if ui.is_rect_visible(rect) {
                let bg = if is_active {
                    colors.active_bg
                } else {
                    colors.inactive_bg
                };
                ui.painter().rect_filled(rect, 3.0, bg);

                let mut cursor_x = rect.left() + pad;
                let mid_y = rect.center().y;

                // Pin glyph (●) in the accent color, before the label.
                if tab.pinned {
                    let g = ui.painter().layout_no_wrap(
                        PIN_GLYPH.to_owned(),
                        egui::FontId::proportional(10.0),
                        colors.accent,
                    );
                    ui.painter().galley(
                        egui::pos2(cursor_x, mid_y - g.size().y * 0.5),
                        g,
                        colors.accent,
                    );
                    cursor_x += glyph_w;
                }
                // Dirty-dot: a filled circle in the accent color, left of the label.
                if tab.dirty {
                    let dot_x = cursor_x + DIRTY_DOT_RADIUS;
                    ui.painter().circle_filled(
                        egui::pos2(dot_x, mid_y),
                        DIRTY_DOT_RADIUS,
                        colors.accent,
                    );
                    cursor_x += dot_w;
                }
                // Label.
                ui.painter().galley(
                    egui::pos2(cursor_x, mid_y - label_galley.size().y * 0.5),
                    label_galley.clone(),
                    colors.text,
                );
                cursor_x += label_galley.size().x;
                // MT-013 module/type badge suffix `(LAB)` in the accent color, after the label.
                if let Some(bg) = &badge_galley {
                    ui.painter().galley(
                        egui::pos2(cursor_x, mid_y - bg.size().y * 0.5),
                        bg.clone(),
                        colors.accent,
                    );
                }
            }
            let response = ui.interact(rect, tab_id, egui::Sense::click_and_drag());
            response.dnd_set_drag_payload(body_payload.clone());
            response
        });
        let tab_resp = inner.inner;
        if tab_resp.drag_started() {
            response.drag_started = Some(index);
        }
        let accesskit_clicked = ui.input(|input| {
            input
                .accesskit_action_requests(tab_resp.id, accesskit::Action::Click)
                .next()
                .is_some()
        });
        if tab_resp.clicked() || accesskit_clicked {
            response.activated_index = Some(index);
        }
        // ── MT-020 right-click context menu (replaces the MT-019 ad-hoc stub) ────────────────────────
        // Built from the SHARED MT-019 infra (`context_menu_surfaces::tab_context_items` +
        // `ContextMenu::show_on`) so the menu paints via egui's hardened popup, emits `Role::MenuItem`
        // AccessKit nodes (`ctx-menu.tab.*`) for out-of-process steering, supports keyboard nav, and is
        // CLOSED by default (so the MT-025 default-frame snapshot is unchanged). `show_on` opens on
        // `tab_resp.secondary_clicked()` and reuses the SAME `tab_id` response that already carries the
        // named Tab node, so no new unnamed interactive node is created (MT-025 gate stays green).
        //
        // (pane_id, index) are captured by VALUE into the action mapping at the moment of confirm
        // (red-team control: capture the right-clicked target as owned values, not a live-state ref),
        // and the chosen action is recorded into `response` for the app/split-layout to apply this frame.
        let tab_count = state.tabs.len();
        let menu = ContextMenu::new("tab").items(tab_context_items(index, tab_count, tab.pinned));
        crate::context_menu::offer_to_model(&tab_resp);
        if let Some(confirmed_id) = menu.show_on(&tab_resp) {
            if let Some(action) = tab_action_for_id(confirmed_id) {
                match action {
                    TabMenuAction::Close => response.closed_index = Some(index),
                    TabMenuAction::CloseOthers => response.close_others_index = Some(index),
                    TabMenuAction::CloseAll => response.close_all = true,
                    TabMenuAction::TogglePin => response.pin_toggled = Some((index, !tab.pinned)),
                    TabMenuAction::PopOut => response.pop_out_requested = true,
                }
            }
        }

        // Shift+F10 opens the same context menu when the tab is focused (keyboard parity per the MT-020
        // contract; egui 0.33 has no dedicated Menu/ContextMenu key, so Shift+F10 is the keyboard
        // trigger). Red-team control: gate on `has_focus()` so the key never fires for an unfocused
        // surface and never leaks to global shortcuts. `request_open` uses the SAME popup id `show_on`
        // reads, so the keyboard-opened menu is the identical popup the right-click opens.
        if tab_resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::F10) && i.modifiers.shift)
        {
            crate::context_menu::request_open(ui.ctx(), tab_resp.id, tab_resp.rect.left_bottom());
        }

        // AccessKit: emit the Tab node enriched with role + author_id + selected state. egui already
        // derived Action::Click/Action::Focus from Sense::click(), so we only ADD identity here
        // (mirrors `emit_interactive_node` for the theme toggle).
        tab_resp.widget_info(|| {
            let mut info = egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                ui.is_enabled(),
                is_active,
                &label,
            );
            info.label = Some(label.clone());
            info
        });
        ui.ctx().accesskit_node_builder(tab_id, |node| {
            node.set_role(accesskit::Role::Tab);
            node.set_author_id(tab_author_id_for(pane_id, index, &tab.pane_type));
            node.set_label(label.clone());
            if is_active {
                node.set_selected(true);
            }
            // Description carries machine-readable, pixel-free metadata: the MT-013 module/type badge
            // and the MT-007 dirty indicator. Combined into one description so a model reads both
            // (e.g. "module: LAB; dirty") without scraping the suffix glyph or the dot.
            let mut desc_parts: Vec<String> = Vec::new();
            if !module_badge.is_empty() {
                desc_parts.push(format!("module: {module_badge}"));
            }
            if tab.dirty {
                desc_parts.push("dirty".to_owned());
            }
            if !desc_parts.is_empty() {
                node.set_description(desc_parts.join("; "));
            }
        });
    }
}
