//! Project the LIVE `egui::Context`'s layout memory and display scale into the isolated MCP capture
//! context (WP-KERNEL-012 MT-121, remediation of WP Validator FAIL_V4 finding B2).
//!
//! ## The defect this module closes
//!
//! `HandshakeApp::refresh_mcp_snapshot` renders the model-vision capture pass on a BRAND-NEW
//! `egui::Context`. MT-121 gave that context the live window's `screen_rect` and MT-135 carried the
//! single open popup across ([`super::popup_projection`]). Two more inputs still differed between the
//! capture pass and the frame the operator sees, and both changed published geometry:
//!
//! * **Layout memory.** egui positions several containers from state remembered in `egui::Memory`:
//!   an [`egui::Area`] anchored to a window corner needs its last known size
//!   (`AreaState`, `Memory::areas`) to resolve the anchor, and a `TopBottomPanel`/`SidePanel` reads
//!   its last rect (`PanelState`, persisted in `Memory::data`). A fresh context has neither, so the
//!   capture pass laid those surfaces out as if they were being shown for the first time. Measured
//!   at 1400x900 (validator probe `zz_mt121_validator_cf`): the bottom-right stash affordance
//!   `hsk.drawer.affordance` was published 541pt from where it rendered, and the Handpick header
//!   controls (`handpick.scopes`, `handpick.notes.*`) 9pt above it.
//! * **Display scale.** The capture `RawInput` carried no `native_pixels_per_point`, so the pass laid
//!   out at 1.0 regardless of the live scale. egui snaps widget rects to physical pixels, so at 1.25
//!   or 1.5 the capture grid differed from the rendered grid and drift accumulated (up to 2.6pt on
//!   the top menu bar).
//!
//! ## What crosses the boundary, and why each part is required
//!
//! * `Memory::data` - the per-widget state map: panel rects, scroll offsets, collapsing-header and
//!   text-edit state, and the app stores the shell keeps in context data. These are layout INPUTS of
//!   the live frame; laying out without them describes a different frame.
//! * `Memory::areas()` - every `AreaState` (last pivot and size) plus the visibility and order
//!   bookkeeping, so an anchored or remembered `Area` resolves to its live position.
//! * `Options::zoom_factor`, the viewport's `native_pixels_per_point` and the input clock - so the pass
//!   lays out on the live pixel grid, and an `Area` fade computed from `last_became_visible_at` uses
//!   the same clock as the frame it was copied from.
//!
//! ## What deliberately stays behind
//!
//! Focus, pointer interaction state (drag/click in progress) and the open-popup slot are NOT copied
//! here. Focus and interaction carry INTENT, not layout: replaying an in-progress drag or a focused
//! text field into a pass that runs the shell's `ui()` could re-apply that intent. The open popup has
//! its own projection with its own dismissal semantics ([`super::popup_projection`]).
//!
//! ## Isolation
//!
//! The copy is one-way. The capture pass mutates only its own context, which is dropped after the
//! pass, so nothing it remembers flows back to the live context. The projection is read fresh from the
//! live context on every capture and never cached.

/// Copy the live context's layout memory (`Memory::data`, `Memory::areas()`) and zoom factor into
/// `capture_ctx`. Call before the capture pass runs.
pub fn project_live_layout_memory(live_ctx: &egui::Context, capture_ctx: &egui::Context) {
    let (data, areas, zoom_factor) = live_ctx.memory(|memory| {
        (
            memory.data.clone(),
            memory.areas().clone(),
            memory.options.zoom_factor,
        )
    });
    capture_ctx.memory_mut(|memory| {
        memory.data = data;
        *memory.areas_mut() = areas;
        memory.options.zoom_factor = zoom_factor;
    });
}

/// Build the capture pass's `RawInput`: the declared viewport rect, plus - when a live context exists
/// - the live viewport's `native_pixels_per_point` and input clock.
///
/// With no live context (headless / pre-first-frame) only the declared fallback rect is set, so the
/// pass lays out at egui's default scale of 1.0, which is the documented fallback behaviour.
pub fn capture_raw_input(
    live_ctx: Option<&egui::Context>,
    viewport_rect: egui::Rect,
) -> egui::RawInput {
    let mut raw_input = egui::RawInput {
        screen_rect: Some(viewport_rect),
        ..Default::default()
    };
    if let Some(live_ctx) = live_ctx {
        let (native_pixels_per_point, time) =
            live_ctx.input(|input| (input.viewport().native_pixels_per_point, input.time));
        raw_input.time = Some(time);
        raw_input
            .viewports
            .entry(raw_input.viewport_id)
            .or_default()
            .native_pixels_per_point = native_pixels_per_point;
    }
    raw_input
}
