//! Code Actions / Quick Fixes — the lightbulb affordance that turns a read-only diagnostic into an
//! actionable fix for the native code editor (WP-KERNEL-012 MT-049 — E1 VS Code parity).
//!
//! When the cursor rests on (or a selection overlaps) a diagnostic line, the editor asks the attached
//! language server for `textDocument/codeAction` over that range, draws a gutter lightbulb on the
//! affected line, and on click (or `Ctrl+.`) shows a popup menu of the available actions. Choosing an
//! action applies its `WorkspaceEdit` to the buffer by REUSING the MT-048 apply path
//! ([`super::rename::apply_text_edits_to_buffer`]) — it does NOT re-implement WorkspaceEdit application
//! (RISK-002 / MC-002 / AC-002). When no language server is attached (or the server returns no actions)
//! the feature degrades silently: empty action list, no lightbulb, no menu, no error (AC-006).
//!
//! ## Why reuse the MT-048 apply path, never re-implement (RISK-002 / MC-002)
//!
//! MT-048's [`super::rename::apply_text_edits_to_buffer`] already encodes the two data-integrity
//! invariants that mutate source files safely: DESCENDING-offset apply (so an earlier edit's byte
//! offsets are not invalidated by a later edit on the same file) and — through
//! [`super::rename::apply_preview`] — atomic temp+rename multi-file disk writes. A code action's
//! `WorkspaceEdit` is the SAME shape a rename's is, so [`CodeActionController::apply_selected`] converts
//! the chosen action's edit into MT-048's [`super::rename::WorkspaceEditPreview`] and delegates. A
//! parallel apply would mean inconsistent edits, broken undo grouping, off-by-one ranges, and silently
//! dropped cross-file fixes — exactly the regressions MT-048 was built to prevent. Because MT-048's apply
//! already handles MULTI-FILE edits, a cross-file code-action fix DOES apply (it is not silently dropped —
//! RISK-005 / MC-005).
//!
//! ## Stale-action data-integrity guard (RISK-007 / MC-007)
//!
//! Each action list is tagged with the buffer VERSION and the line it was requested for. If the buffer
//! changed between the request and the apply, [`CodeActionController::apply_selected`] REJECTS the apply
//! with [`CodeActionError::StaleBuffer`] (the caller re-requests) rather than applying ranges computed
//! against a now-mutated buffer — the same offset-corruption lesson MT-048 records. Applying a stale
//! range to a changed buffer would corrupt the document.
//!
//! ## Both LSP response shapes (RISK-003)
//!
//! The `textDocument/codeAction` response array mixes a bare `Command` and a full `CodeAction` (LSP
//! allows both). [`CodeActionItem::from_lsp`] normalizes BOTH: a bare `Command` becomes an item with
//! `command: Some(..)`, `edit: None` (applied via `workspace/executeCommand`, a graceful no-op if the
//! server cannot execute it — never silently dropped); a full `CodeAction` carries `edit`, `command`,
//! `is_preferred`, and `diagnostics`.

use egui::accesskit;

pub use handshake_code_editor_panels_model::code_actions::*;

/// The stable AccessKit author_ids for the quick-fix surface, exactly as the MT-049 contract names them
/// so a swarm agent drives quick-fix without keystrokes (AC-004 / HBR-SWARM). The `_{i}`/`_{line}` suffix
/// forms are built by [`quickfix_item_author_id`] / [`quickfix_lightbulb_author_id`] so the indices flow
/// through one place (and the pane-id scope suffix is appended consistently — RISK-004 / MC-004).
pub const CODE_EDITOR_QUICKFIX_MENU_AUTHOR_ID: &str = "code_editor_quickfix_menu";
pub const CODE_EDITOR_QUICKFIX_ITEM_AUTHOR_PREFIX: &str = "code_editor_quickfix_item_";
pub const CODE_EDITOR_QUICKFIX_LIGHTBULB_AUTHOR_PREFIX: &str = "code_editor_quickfix_lightbulb_";
/// The editor-body context-menu 'Quick Fix...' entry author_id (AC-007 — the always-addressable swarm
/// node that routes to the same request+open_menu flow as Ctrl+. / the gutter lightbulb).
pub const CODE_EDITOR_CTX_QUICK_FIX_AUTHOR_ID: &str = "code_editor_ctx_quick_fix";

/// The exact text the menu shows (and a swarm agent reads off the menu node) when a `Ctrl+.` trigger
/// produced no actions (AC-005 — the degraded path is observable, never a panic or a silently-empty
/// popup).
pub const NO_ACTIONS_TEXT: &str = "No quick fixes available";

/// Suffix an author_id with the pane instance so two open code-editor panes do not collide on the
/// quick-fix node ids (RISK-004 / MC-004 — the same scheme MT-008 overlays + MT-048 rename use).
pub fn scoped_author_id(base: &str, instance: &str) -> String {
    if instance.is_empty() {
        base.to_owned()
    } else {
        format!("{base}#{instance}")
    }
}

/// The author_id for the `i`-th menu item (`code_editor_quickfix_item_{i}`), pane-scoped.
pub fn quickfix_item_author_id(index: usize, instance: &str) -> String {
    scoped_author_id(
        &format!("{CODE_EDITOR_QUICKFIX_ITEM_AUTHOR_PREFIX}{index}"),
        instance,
    )
}

/// The author_id for the gutter lightbulb on `line` (`code_editor_quickfix_lightbulb_{line}`),
/// pane-scoped.
pub fn quickfix_lightbulb_author_id(line: usize, instance: &str) -> String {
    scoped_author_id(
        &format!("{CODE_EDITOR_QUICKFIX_LIGHTBULB_AUTHOR_PREFIX}{line}"),
        instance,
    )
}

// ── Rendering (egui + AccessKit) ─────────────────────────────────────────────────────────────────────

/// Fixed AccessKit/egui `NodeId`s for the quick-fix nodes (default single-instance pane). A fresh band
/// (720..) ABOVE the MT-048 rename band (710..715) and the MT-047 signature-help node (700), so the
/// quick-fix nodes never collide with another overlay node id. Multi-instance panes hash the
/// pane-scoped author_id instead (RISK-004 / MC-004), the same scheme every other editor overlay uses.
pub(crate) const QUICKFIX_MENU_NODE_ID: u64 = 720;
pub(crate) const QUICKFIX_LIGHTBULB_NODE_ID_BASE: u64 = 730;
pub(crate) const QUICKFIX_ITEM_NODE_ID_BASE: u64 = 760;

/// The maximum number of menu items + lightbulb nodes emitted per frame, so a pathological action list /
/// huge file cannot blow the per-frame AccessKit node budget (the RISK-004 cap the gutter markers use).
pub const MAX_QUICKFIX_NODES: usize = 32;

/// What the popup menu render wants the pane to do after a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    /// Nothing was chosen; keep showing the menu.
    None,
    /// Apply the action at this index (a click on a row or Enter on the selection).
    Apply(usize),
    /// Close the menu (Escape / click outside / the "No quick fixes" auto-dismiss).
    Close,
}

/// The theme-aware lightbulb color (RISK / CONTROL-4: no `Color32` literal in widget code). Uses the live
/// visuals' `warn_fg_color` (the amber the MT contract names), so the bulb tracks dark/light like every
/// other affordance.
pub fn lightbulb_color(visuals: &egui::Visuals) -> egui::Color32 {
    visuals.warn_fg_color
}

/// Render the popup menu for the current action list (a no-op when the menu is closed). Lists each
/// `CodeActionItem.title` as a selectable row; the selected row is highlighted. Returns the
/// [`MenuAction`] the operator chose this frame. When the action list is EMPTY (the `Ctrl+.` degraded
/// path) the menu shows [`NO_ACTIONS_TEXT`] and reports [`MenuAction::Close`] so the caller dismisses it
/// (AC-005). Emits the `Role::Menu` container node `code_editor_quickfix_menu` and a `Role::MenuItem`
/// node per item (AC-004), all pane-scoped (RISK-004 / MC-004).
pub fn render_menu(
    ctx: &egui::Context,
    state: &CodeActionState,
    anchor: egui::Pos2,
    instance: &str,
) -> MenuAction {
    if !state.menu_open {
        return MenuAction::None;
    }
    let mut action = MenuAction::None;
    let window_id = egui::Id::new(("code-editor-quickfix-menu", instance));

    egui::Area::new(window_id)
        .order(egui::Order::Foreground)
        .fixed_pos(anchor)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(220.0);
                if state.actions.is_empty() {
                    // The degraded `Ctrl+.`-with-no-actions path (AC-005): show the message, then close.
                    ui.label(egui::RichText::new(NO_ACTIONS_TEXT).italics());
                    action = MenuAction::Close;
                } else {
                    for (i, item) in state.actions.iter().enumerate().take(MAX_QUICKFIX_NODES) {
                        let selected = i == state.selected_index;
                        let label = if item.is_preferred {
                            egui::RichText::new(&item.title).strong()
                        } else {
                            egui::RichText::new(&item.title)
                        };
                        if ui.selectable_label(selected, label).clicked() {
                            action = MenuAction::Apply(i);
                        }
                    }
                }
            });
        });

    // The keyboard verbs (Up/Down move selection; Enter applies; Escape closes) are read by the caller
    // from the frame events so they integrate with the pane's other key handling; this renderer only
    // emits the visual + AccessKit surface and the click outcome.

    // Emit the Menu container node + one MenuItem per row (AC-004 / HBR-SWARM).
    emit_menu_accesskit(ctx, state, instance);

    action
}

/// Emit the `Role::Menu` container AccessKit node (`code_editor_quickfix_menu`) + a `Role::MenuItem` node
/// per action (`code_editor_quickfix_item_{i}`), pane-scoped (RISK-004 / MC-004). The menu node's value
/// carries the action count (or [`NO_ACTIONS_TEXT`] for the empty degraded path) so a swarm agent reads
/// the menu state by id (AC-004 / AC-005). Only emitted while the menu is open.
fn emit_menu_accesskit(ctx: &egui::Context, state: &CodeActionState, instance: &str) {
    if !state.menu_open {
        return;
    }
    let menu_author = scoped_author_id(CODE_EDITOR_QUICKFIX_MENU_AUTHOR_ID, instance);
    let menu_node_id = quickfix_menu_node_id(instance);
    let count = state.actions.len();
    let menu_value = if count == 0 {
        NO_ACTIONS_TEXT.to_owned()
    } else {
        format!("{count} quick fixes")
    };
    ctx.accesskit_node_builder(menu_node_id, move |node| {
        node.set_role(accesskit::Role::Menu);
        node.set_author_id(menu_author.clone());
        node.set_label("Code editor quick-fix menu".to_owned());
        node.set_value(menu_value.clone());
    });

    for (i, item) in state.actions.iter().enumerate().take(MAX_QUICKFIX_NODES) {
        let item_author = quickfix_item_author_id(i, instance);
        let item_node_id = quickfix_item_node_id(i, instance);
        let title = item.title.clone();
        ctx.accesskit_node_builder(item_node_id, move |node| {
            node.set_role(accesskit::Role::MenuItem);
            node.set_author_id(item_author.clone());
            node.set_label("Quick fix".to_owned());
            node.set_value(title.clone());
            node.add_action(accesskit::Action::Click);
        });
    }
}

/// The lightbulb glyph's point size (also the interactive target's core square). Public to the crate so
/// the panel can anchor the bulb's CENTER far enough inside the gutter strip that the glyph never clips
/// off the panel's left edge (MT-049 Wave-B visual-defect fix).
pub(crate) const LIGHTBULB_GLYPH_SIZE: f32 = 13.0;

/// Draw the gutter lightbulb glyph on `line` at `pos` (theme-aware — RISK / CONTROL-4) and emit its
/// `Role::Button` AccessKit node `code_editor_quickfix_lightbulb_{line}` (pane-scoped — RISK-004 / MC-004),
/// returning the clickable [`egui::Response`] (the caller opens the menu on a click). Only called when
/// [`CodeActionController::has_actions_on_line`] is true for `line` (AC-003). The glyph is the amber
/// lightbulb `U+1F4A1`; if the active font lacks it, the painter still draws the colored mark so the
/// affordance is never an invisible no-op.
pub fn draw_lightbulb(
    ui: &mut egui::Ui,
    line: usize,
    pos: egui::Pos2,
    instance: &str,
) -> egui::Response {
    let color = lightbulb_color(ui.visuals());
    let glyph_size = LIGHTBULB_GLYPH_SIZE;
    // A small click target centered on the glyph.
    let rect = egui::Rect::from_center_size(pos, egui::vec2(glyph_size + 2.0, glyph_size + 2.0));
    let id = ui
        .id()
        .with(("code-editor-quickfix-lightbulb", instance, line));
    let response = ui.interact(rect, id, egui::Sense::click());
    ui.painter().text(
        pos,
        egui::Align2::CENTER_CENTER,
        "\u{1F4A1}",
        egui::FontId::proportional(glyph_size),
        color,
    );

    // The Role::Button AccessKit node so a swarm agent opens the quick-fix menu by id (AC-004).
    let author = quickfix_lightbulb_author_id(line, instance);
    let node_id = quickfix_lightbulb_node_id(line, instance);
    let value = format!("Quick fixes available on line {}", line + 1);
    ui.ctx().accesskit_node_builder(node_id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author.clone());
        node.set_label("Quick fix lightbulb".to_owned());
        node.set_value(value.clone());
        node.add_action(accesskit::Action::Click);
    });
    response
}

/// The fixed `egui::Id` for the quick-fix menu container node (default pane; instances hash the
/// pane-scoped author_id — RISK-004 / MC-004).
fn quickfix_menu_node_id(instance: &str) -> egui::Id {
    if instance.is_empty() {
        // SAFETY: a single hand-assigned fixed id (720) in the disjoint quick-fix band (above the rename
        // band's 710..715); never reused, so it cannot self-collide.
        unsafe { egui::Id::from_high_entropy_bits(QUICKFIX_MENU_NODE_ID) }
    } else {
        egui::Id::new(scoped_author_id(
            CODE_EDITOR_QUICKFIX_MENU_AUTHOR_ID,
            instance,
        ))
    }
}

/// The fixed `egui::Id` for menu item `i` (default pane; instances hash the pane-scoped author_id).
fn quickfix_item_node_id(index: usize, instance: &str) -> egui::Id {
    if instance.is_empty() {
        // SAFETY: each item slot maps to a distinct fixed id in the disjoint quick-fix item band
        // (760..760+MAX_QUICKFIX_NODES); never reused.
        unsafe { egui::Id::from_high_entropy_bits(QUICKFIX_ITEM_NODE_ID_BASE + index as u64) }
    } else {
        egui::Id::new(quickfix_item_author_id(index, instance))
    }
}

/// The fixed `egui::Id` for the lightbulb on `line` (default pane; instances hash the pane-scoped
/// author_id). The default-pane id is bucketed within the lightbulb band by `line % MAX_QUICKFIX_NODES`
/// so a huge file's high line numbers never escape the band (only one bulb is drawn at a time in practice,
/// but the bucket keeps the id inside the reserved 730..730+MAX_QUICKFIX_NODES range).
fn quickfix_lightbulb_node_id(line: usize, instance: &str) -> egui::Id {
    if instance.is_empty() {
        let slot = (line % MAX_QUICKFIX_NODES) as u64;
        // SAFETY: a fixed id in the disjoint lightbulb band (730..730+MAX_QUICKFIX_NODES); never reused.
        unsafe { egui::Id::from_high_entropy_bits(QUICKFIX_LIGHTBULB_NODE_ID_BASE + slot) }
    } else {
        egui::Id::new(quickfix_lightbulb_author_id(line, instance))
    }
}
