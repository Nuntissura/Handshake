//! Draws the popup with the parameters of the call being typed. What it shows is in
//! `handshake_code_editor_intelligence::signature`.

use egui::accesskit;

pub use handshake_code_editor_intelligence::signature::SIGNATURE_HELP_TRIGGER_CHARS;
pub use handshake_signature_help::model::{
    signature_label_runs, ParamSpan, SignatureHelpState, SignatureInfo, SignatureSource,
};

/// The stable AccessKit author_id for the signature-help popup root node (a `Role::Tooltip`, mirroring
/// the MT-008 hover-tooltip convention). A swarm agent addresses the hint by this id and reads the
/// active signature label from the node value WITHOUT pixels (AC-005 / MC-006).
pub const CODE_EDITOR_SIGNATURE_HELP_AUTHOR_ID: &str = "code_editor_signature_help";

/// Fixed AccessKit/egui `NodeId` for the signature-help popup root. A fresh slot (700) ABOVE the
/// MT-008 overlay band (completion popup 600.., completion items 601..665, hover 680/681) so the
/// signature popup never collides with another overlay node id.
const SIGNATURE_HELP_NODE_ID: u64 = 700;

/// Render the floating signature-help popup at the cursor and register its AccessKit metadata.
///
/// The popup is a NON-focus-stealing [`egui::Area`] on the [`egui::Order::Tooltip`] order (RISK-003 /
/// MC-003): it never requests focus, so the editor keeps keyboard input and the trigger character still
/// lands. It is anchored ABOVE the cursor line (offset up by an estimated popup height) so it does not
/// occlude the text being typed; if there is no room above (it would clip the top of the editor) it
/// falls back to BELOW the cursor line (RISK-006). The active parameter renders `.strong()` in an
/// emphasis color from `ui.visuals()` (AC-004). When there are multiple overloads a `1/N` indicator is
/// shown. A `Role::Tooltip` AccessKit node `code_editor_signature_help` carries the active signature
/// label so a swarm agent reads the hint without pixels (AC-005 / MC-006).
///
/// `instance` is the panel's AccessKit instance suffix (empty for the default panel) so a diff view's
/// two editors do not collide on the popup author_id (the same scheme the MT-008 overlays use).
pub fn render_signature_popup(
    ctx: &egui::Context,
    state: &SignatureHelpState,
    cursor_screen_pos: egui::Pos2,
    instance: &str,
) {
    let Some(sig) = state.active() else {
        return; // no signatures -> nothing to show (defensive).
    };
    let runs = signature_label_runs(sig, state.active_parameter);
    let overload_indicator = if state.signatures.len() > 1 {
        Some(format!(
            "{}/{}",
            state.active_signature + 1,
            state.signatures.len()
        ))
    } else {
        None
    };
    let doc_first_line = sig
        .documentation
        .as_deref()
        .and_then(|d| d.lines().find(|l| !l.trim().is_empty()))
        .map(|l| l.trim().to_owned());

    // Estimate the popup height to anchor it ABOVE the cursor line (one signature line + optional
    // overload/doc lines). A modest fixed estimate is enough; egui clamps the Area into the screen.
    let line_h = ctx
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .map(|f| f.size)
        .unwrap_or(14.0);
    let mut estimated_lines = 1.0_f32;
    if overload_indicator.is_some() {
        estimated_lines += 1.0;
    }
    if doc_first_line.is_some() {
        estimated_lines += 1.0;
    }
    let estimated_height = estimated_lines * (line_h + 4.0) + 12.0;
    // Anchor above the cursor line; if that would clip above the editor top, fall back to below.
    let above_y = cursor_screen_pos.y - estimated_height - 4.0;
    let anchor = if above_y >= ctx.content_rect().top() + 2.0 {
        egui::pos2(cursor_screen_pos.x, above_y)
    } else {
        // No room above: anchor a touch below the cursor line.
        egui::pos2(cursor_screen_pos.x, cursor_screen_pos.y + 4.0)
    };

    let area_id = egui::Id::new(("code-editor-signature-help-area", instance));
    egui::Area::new(area_id)
        .order(egui::Order::Tooltip)
        .fixed_pos(anchor)
        .interactable(false) // never takes pointer/keyboard (RISK-003 / MC-003).
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(520.0);
                // The signature label as a sequence of runs; the active parameter run is emphasized.
                let emphasis = ui.visuals().selection.stroke.color;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for (text, is_active) in &runs {
                        let mut rich = egui::RichText::new(text).monospace();
                        if *is_active {
                            rich = rich.strong().color(emphasis);
                        }
                        ui.label(rich);
                    }
                    if let Some(ind) = &overload_indicator {
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new(format!("({ind})"))
                                .small()
                                .color(ui.visuals().weak_text_color()),
                        );
                    }
                });
                if let Some(doc) = &doc_first_line {
                    ui.label(
                        egui::RichText::new(doc)
                            .small()
                            .color(ui.visuals().weak_text_color()),
                    );
                }

                // Emit the Tooltip AccessKit node carrying the full active signature label + the active
                // parameter, so a swarm agent reads the hint without pixels (AC-005 / MC-006).
                let author = if instance.is_empty() {
                    CODE_EDITOR_SIGNATURE_HELP_AUTHOR_ID.to_owned()
                } else {
                    format!("{CODE_EDITOR_SIGNATURE_HELP_AUTHOR_ID}#{instance}")
                };
                let active_label = sig
                    .parameters
                    .get(state.active_parameter)
                    .map(|p| p.label.clone())
                    .unwrap_or_default();
                let mut value = sig.label.clone();
                if !active_label.is_empty() {
                    value.push_str(&format!("  [active: {active_label}]"));
                }
                if let Some(ind) = &overload_indicator {
                    value.push_str(&format!("  ({ind})"));
                }
                let node_id = signature_help_node_id(instance);
                ctx.accesskit_node_builder(node_id, move |node| {
                    node.set_role(accesskit::Role::Tooltip);
                    node.set_author_id(author.clone());
                    node.set_label("Code editor signature help".to_owned());
                    node.set_value(value.clone());
                });
            });
        });
}

/// The fixed `egui::Id` backing the signature-help popup's AccessKit node (default panel; instances
/// hash the suffixed author_id so two editors do not collide — RISK-004).
fn signature_help_node_id(instance: &str) -> egui::Id {
    if instance.is_empty() {
        // SAFETY: a single hand-assigned fixed id in the disjoint overlay band (700, above the MT-008
        // overlay band's top at 681); never reused, so it cannot self-collide.
        unsafe { egui::Id::from_high_entropy_bits(SIGNATURE_HELP_NODE_ID) }
    } else {
        egui::Id::new(format!("{CODE_EDITOR_SIGNATURE_HELP_AUTHOR_ID}#{instance}"))
    }
}
