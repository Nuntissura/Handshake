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

#[cfg(test)]
mod isolation_guards {
    //! MT-121 FAIL_V5 B1 guards: the capture pass must not be able to write into any live shared
    //! handle (InteractionBus, Argus divider-witness buffer, frame error ring).
    //!
    //! Every live handle is installed through the product's own installer, and every literal egui id
    //! used to look a handle up is first proven against the live context (anti-vacuity), so a renamed
    //! id fails these guards instead of silently passing them.

    use std::sync::{Arc, Mutex};

    use crate::event_emitter::{
        install_frame_error_ring, ErrorRing, EventLedgerTransport, NativeEditorAction,
        NativeEditorEvent, NativeEditorEventEmitter,
    };
    use crate::interop::InteractionBus;
    use crate::mcp::screenshot::divider_frame;

    type WitnessBuffer = Arc<Mutex<Option<divider_frame::LiveGeometry>>>;

    /// `divider_frame::buffer_id()` (private); proven against `divider_frame::collecting` below.
    const WITNESS_BUFFER_ID: &str = "argus-divider-witness-root";
    /// `event_emitter::frame_error_ring_id()` (private); proven against `install_frame_error_ring`.
    const FRAME_ERROR_RING_ID: &str = "handshake_native_editor_shared_error_ring";
    const BUS_WORKSPACE: &str = "mt121-r10-isolation-ws";

    /// A transport that is never reached: the observing emitter is headless, so every event the bus
    /// accepts lands in that emitter's ring as `NoRuntime` - which is the observation.
    struct UnreachableTransport;

    impl EventLedgerTransport for UnreachableTransport {
        fn build_post_body(&self, _event: &NativeEditorEvent) -> serde_json::Value {
            serde_json::Value::Null
        }

        fn post(
            &self,
            _event: NativeEditorEvent,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), crate::event_emitter::EmitError>>
                    + Send,
            >,
        > {
            Box::pin(async { Ok(()) })
        }
    }

    /// The live shared handles a capture pass must never reach, installed on `live`.
    struct LiveHandles {
        bus: Arc<Mutex<InteractionBus>>,
        /// Ring of the headless emitter installed on the live bus: one entry per event the live bus
        /// accepted.
        bus_events: ErrorRing,
        frame_ring: ErrorRing,
        witness: WitnessBuffer,
    }

    fn install_live_handles(live: &egui::Context) -> LiveHandles {
        let bus = InteractionBus::get_or_init(live);
        let bus_events = ErrorRing::new();
        let emitter = NativeEditorEventEmitter::new_with_error_ring(
            BUS_WORKSPACE,
            Arc::new(UnreachableTransport),
            None,
            bus_events.clone(),
        );
        bus.lock().expect("live bus").set_event_emitter(emitter);

        let frame_ring = ErrorRing::new();
        install_frame_error_ring(live, frame_ring.clone());
        assert!(
            live.data(|d| d.get_temp::<ErrorRing>(egui::Id::new(FRAME_ERROR_RING_ID)))
                .is_some(),
            "anti-vacuity: FRAME_ERROR_RING_ID must be the id install_frame_error_ring writes"
        );

        let witness: WitnessBuffer = Arc::new(Mutex::new(None));
        live.data_mut(|d| d.insert_temp(egui::Id::new(WITNESS_BUFFER_ID), witness.clone()));
        assert!(
            divider_frame::collecting(live),
            "anti-vacuity: WITNESS_BUFFER_ID must arm the real divider-witness buffer"
        );
        LiveHandles {
            bus,
            bus_events,
            frame_ring,
            witness,
        }
    }

    fn probe_event() -> NativeEditorEvent {
        NativeEditorEvent::new(
            NativeEditorAction::UndoFired,
            "mt121-r10-capture-pane",
            "hsk:native_editor:mt121-r10",
            BUS_WORKSPACE,
            serde_json::json!({}),
        )
    }

    /// Every way `handles` shows a write that did not come from the live frame.
    fn live_writes(handles: &LiveHandles) -> Vec<String> {
        let mut writes = Vec::new();
        if handles.witness.lock().expect("witness").is_some() {
            writes.push("live Argus divider-witness buffer was written".to_owned());
        }
        let bus_events = handles.bus_events.len();
        if bus_events != 0 {
            writes.push(format!(
                "live InteractionBus accepted {bus_events} event(s)"
            ));
        }
        let ring = handles.frame_ring.len();
        if ring != 0 {
            writes.push(format!("live frame error ring gained {ring} entr(ies)"));
        }
        if handles
            .bus
            .lock()
            .expect("live bus")
            .pending_navigation()
            .is_some()
        {
            writes.push("live InteractionBus gained a pending navigation".to_owned());
        }
        writes
    }

    /// Projection level (validator probe logs 61/64 pattern): after `project_live_layout_memory`, a
    /// write through every product accessor on the CAPTURE context must stay out of the live handles,
    /// and no live temp handle of any type - including one the projection has never heard of - may be
    /// reachable from the capture context.
    #[test]
    fn mt121_layout_projection_gives_the_capture_context_no_live_handle() {
        let live = egui::Context::default();
        let _ = live.run(egui::RawInput::default(), |_| {});
        let handles = install_live_handles(&live);
        let unknown_id = egui::Id::new("mt121-r10-unknown-shared-handle");
        let unknown: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        live.data_mut(|d| d.insert_temp(unknown_id, unknown.clone()));

        let capture = egui::Context::default();
        super::project_live_layout_memory(&live, &capture);

        let mut failures = Vec::new();
        let capture_bus = InteractionBus::get_or_init(&capture);
        if Arc::ptr_eq(&capture_bus, &handles.bus) {
            failures.push("capture context resolves the live InteractionBus".to_owned());
        }
        // Product write paths, exactly as a pane in the capture pass would use them.
        let _ = crate::event_emitter::dispatch_event_from_frame(&capture, probe_event());
        capture_bus
            .lock()
            .expect("capture bus")
            .request_open_document("mt121-r10-capture-write");
        if let Some(ring) =
            capture.data(|d| d.get_temp::<ErrorRing>(egui::Id::new(FRAME_ERROR_RING_ID)))
        {
            failures.push("capture context resolves the live frame error ring".to_owned());
            ring.push(crate::event_emitter::EmitErrorEntry {
                action: "mt121-r10-capture-write".to_owned(),
                error: crate::event_emitter::EmitError::NoRuntime("mt121-r10".to_owned()),
            });
        }
        if divider_frame::collecting(&capture) {
            failures.push("capture context arms the live divider-witness buffer".to_owned());
        }
        if let Some(shared) = capture.data(|d| d.get_temp::<Arc<Mutex<u32>>>(unknown_id)) {
            failures
                .push("an unknown live temp handle crossed into the capture context".to_owned());
            *shared.lock().expect("unknown handle") = 42;
        }
        failures.extend(live_writes(&handles));
        if *unknown.lock().expect("unknown handle") != 0 {
            failures.push("a capture-side write reached the unknown live handle".to_owned());
        }
        assert!(
            failures.is_empty(),
            "the layout projection leaks live shared handles into the capture context:\n  {}",
            failures.join("\n  ")
        );

        // Positive control: the same observers DO see a write made on the live context.
        let _ = crate::event_emitter::dispatch_event_from_frame(&live, probe_event());
        assert_eq!(
            handles.bus_events.len(),
            1,
            "positive control: an event emitted on the live context must reach the observing emitter"
        );
    }

    /// Full capture pass (validator probe logs 67/68 pattern): arm the live divider-witness buffer,
    /// install an observing emitter and a frame error ring on the live context, run ONLY the MCP
    /// capture pass, and require every live handle to be exactly as the live frame left it.
    #[test]
    fn mt121_capture_pass_leaves_live_witness_bus_and_error_ring_untouched() {
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1400.0, 900.0))
            .build_state(
                |ctx, app: &mut crate::app::HandshakeApp| app.ui(ctx),
                crate::app::HandshakeApp::with_health(crate::app::HealthDisplayState::Ok(
                    crate::backend_client::HealthInfo {
                        status: "ok".to_owned(),
                        db_status: "ok".to_owned(),
                        migration_version: Some(1),
                    },
                )),
            );
        harness.run();
        let live = harness.ctx.clone();
        let handles = install_live_handles(&live);
        assert!(live_writes(&handles).is_empty(), "live handles start clean");

        let snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();
        assert_eq!(
            snapshot.viewport.as_ref().map(|viewport| viewport.source),
            Some(crate::accessibility::ViewportSource::LiveWindow),
            "the guard must exercise the live-window capture that projects layout memory"
        );
        let writes = live_writes(&handles);
        assert!(
            writes.is_empty(),
            "the MCP capture pass wrote into live shared state:\n  {}",
            writes.join("\n  ")
        );
    }
}
