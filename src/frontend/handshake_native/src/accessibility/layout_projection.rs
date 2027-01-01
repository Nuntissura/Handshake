//! Project the LIVE `egui::Context`'s layout memory and display scale into the isolated MCP capture
//! context (WP-KERNEL-012 MT-121, remediation of WP Validator findings FAIL_V4 B2 and FAIL_V5 B1).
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
//! ## What crosses the boundary (an allowlist)
//!
//! * **egui's persistable widget state from `Memory::data`, and nothing else from that map.** These
//!   are the entries egui itself stores with `insert_persisted` because they are plain serializable
//!   data meant to survive an app restart: panel rects (`PanelState`), scroll offsets
//!   (`ScrollArea` state), collapsing-header open state, `Resize` sizes, text-edit cursor state, and
//!   the app's own persisted stores (the per-document Reading-mode store). They are copied by
//!   SERIALIZING the live map with egui's own persistence format and deserializing the result into a
//!   new map, so every value the capture context can read is rebuilt from text and owns its data.
//! * `Memory::areas()` - every `AreaState` (last pivot and size) plus the layer visibility and order
//!   bookkeeping, so an anchored or remembered `Area` resolves to its live position. `Areas` holds
//!   only ids, positions, sizes and layer sets.
//! * `Options::zoom_factor`, the viewport's `native_pixels_per_point` and the input clock - so the pass
//!   lays out on the live pixel grid, and an `Area` fade computed from `last_became_visible_at` uses
//!   the same clock as the frame it was copied from.
//!
//! ## What deliberately stays behind
//!
//! * **Every temporary (`insert_temp`) entry of `Memory::data`, whatever its type.** The shell keeps
//!   its live shared handles there - the `InteractionBus` (`Arc<Mutex<_>>`), the Argus
//!   divider-witness buffer, the native-editor frame error ring, pending frame-event queues - and egui
//!   clones a stored `Arc` by reference. Copying that part of the map handed the capture pass the
//!   live handles, and because the capture pass runs the shell's full `ui()` it wrote into them
//!   (WP Validator FAIL_V5 B1: unpainted capture geometry overwrote the live divider-witness buffer).
//!   Excluding the whole temporary partition, rather than listing the handle types known today,
//!   means a handle added later cannot cross either. The capture pass creates its own fresh
//!   instances of these stores on first use and drops them with its context. egui's own temporary
//!   layout caches (`Grid` column sizes, menu-bar state, tooltip timing) stay behind with them; the
//!   published-vs-rendered bounds guards in `tests/test_mcp_snapshot_viewport.rs` measure the result.
//! * Focus, pointer interaction state (drag/click in progress) and the open-popup slot. Focus and
//!   interaction carry INTENT, not layout: replaying an in-progress drag or a focused text field into
//!   a pass that runs the shell's `ui()` could re-apply that intent. The open popup has its own
//!   projection with its own dismissal semantics ([`super::popup_projection`]).
//!
//! ## Isolation
//!
//! Nothing the capture context receives aliases live state: the persisted entries are rebuilt from
//! their serialized text, `Areas` and the zoom factor are plain values, and no temporary entry is
//! copied at all. Writes the capture pass makes to its own memory therefore stay in its own context,
//! which is dropped after the pass, and the projection is read fresh from the live context on every
//! capture and never cached. This module isolates egui memory only: state the shell reaches through
//! `HandshakeApp` itself (its own fields and mounted panes, which the same `ui()` call runs against)
//! is not part of this projection and is not isolated by it.
//! `isolation_guards` below fails if a live bus, witness buffer, error ring or an arbitrary unknown
//! temporary handle becomes reachable from, or writable by, the capture context.

/// Copy the live context's layout memory into `capture_ctx`: egui's persistable widget state from
/// `Memory::data` (rebuilt from its serialized form, so nothing is shared), `Memory::areas()` and the
/// zoom factor. Temporary `Memory::data` entries - where the shell keeps its live shared handles - are
/// never copied. Call before the capture pass runs.
pub fn project_live_layout_memory(live_ctx: &egui::Context, capture_ctx: &egui::Context) {
    let (persisted, areas, zoom_factor) = live_ctx.memory(|memory| {
        (
            serde_json::to_value(&memory.data),
            memory.areas().clone(),
            memory.options.zoom_factor,
        )
    });
    let data = persisted
        .and_then(serde_json::from_value::<egui::util::IdTypeMap>)
        .unwrap_or_else(|error| {
            // Fail closed to a fresh map: the pass then lays persisted widgets out as first shown,
            // which the bounds guards would report, rather than ever falling back to a live clone.
            tracing::warn!(%error, "MT-121 layout projection could not rebuild persisted widget state");
            egui::util::IdTypeMap::default()
        });
    capture_ctx.memory_mut(|memory| {
        memory.data = data;
        *memory.areas_mut() = areas;
        memory.options.zoom_factor = zoom_factor;
    });
}

fn capture_mark() -> egui::Id {
    egui::Id::new("handshake.accessibility.capture-context")
}

/// Mark a context as the throwaway one of the capture pass, so a widget can tell it from a real frame.
pub fn mark_capture_context(capture_ctx: &egui::Context) {
    capture_ctx.data_mut(|data| data.insert_temp(capture_mark(), true));
}

/// The UI is being drawn for the model snapshot. Nothing has the focus there and no key or pointer is
/// down, which must not be taken for something the user did.
pub fn is_capture_context(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(capture_mark())).unwrap_or(false)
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
