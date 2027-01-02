//! Knowledge-surface graph views (WP-KERNEL-012 cluster E3).
//!
//! Houses the native Obsidian-class Loom graph surfaces. MT-021 delivers the local + global
//! force-directed [`graph_view::LoomGraphView`]; later E3 MTs (folder tree, tags, breadcrumbs, canvas)
//! extend this module. The graph binds the EXISTING SurrealDB/EventLedger backend through the WP-011
//! [`crate::backend_client::LoomGraphClient`] — no new backend, no Tauri.

pub mod block_collection_view;
pub mod canvas_board;
// WP-KERNEL-012 MT-061 (E3): Obsidian-Canvas section/group FRAMES for the MT-026 canvas. Derives a
// titled rounded-rectangle container per distinct placement `group_id` (drawn behind the cards) and owns
// the deterministic which_section(drop_pos) hit-testing the canvas uses for drag-drop section assignment.
pub mod canvas_sections;
// WP-KERNEL-012 MT-067 (E10 — Calendar/Pillar 2 interop): the daily journal panel host surface that melts
// the MT-019 daily-note system together with the Calendar. It REUSES the MT-019 date nav (no second
// date-picker) and the `handshake_backend_calendar` reads, renders a clickable CalendarEvent
// chip (bus-only focus, no calendar-pane import) and a read-only "Edited during this block" activity strip,
// and shows the typed-blocker empty-states for the absent `/calendar/` routes. The loom surface is `graph/`
// (the contract's `loom/` path is fictional — VERIFIED), so the panel lives here alongside the graph views.
pub mod daily_journal_panel;
pub mod folder_tree;
// WP-KERNEL-012 MT-060 (E3): the Obsidian-class graph control panel (search filter / tag+folder groups /
// link-depth slider / orphan + size-by-degree toggles) rendered alongside the MT-021 graph canvas. Pure
// filter/group/sizing fns are unit-testable; the panel re-fires ONLY the existing graph-search endpoint
// on a depth change (Local mode), all other controls are client-side over the loaded vecs.
pub mod graph_controls;
pub mod graph_view;
pub mod sidebar_panel;
pub mod tags_panel;
pub mod wiki_page_panel;

// NOTE: `canvas_board::{ZOOM_IN_AUTHOR_ID, ZOOM_OUT_AUTHOR_ID}` ("canvas.zoom-in"/"canvas.zoom-out")
// intentionally collide by NAME with `graph_view`'s ("graph.zoom.in"/"graph.zoom.out"), so they are NOT
// re-exported flat here. Consumers/tests import them as `graph::canvas_board::ZOOM_IN_AUTHOR_ID`.
pub use canvas_board::{
    placement_author_id, placement_remove_author_id, CanvasDragPayload, CanvasEvent,
    CanvasPlacementCard, EdgeMode, LoomCanvasBoard, VisualEdge, ADD_CARD_AUTHOR_ID, DEFAULT_CARD_H,
    DEFAULT_CARD_W, EDGE_MODE_AUTHOR_ID, GROUP_AUTHOR_ID, PAN_LEFT_AUTHOR_ID, PAN_RIGHT_AUTHOR_ID,
    PLACEMENT_AUTHOR_ID_PREFIX, PLACE_BLOCK_AUTHOR_ID, PLACE_BLOCK_INPUT_AUTHOR_ID,
    START_EDGE_AUTHOR_ID, STATUS_AUTHOR_ID, ZOOM_VALUE_AUTHOR_ID,
};

// WP-KERNEL-012 MT-061 (E3): the canvas section/group frame layer + hit-testing + AccessKit helper,
// re-exported flat for the host pane + the proof tests.
pub use canvas_sections::{
    section_author_id, SectionFrame, SectionLayer, SECTION_AUTHOR_ID_PREFIX,
};

pub use graph_view::{
    content_type_color, node_author_id, GraphEvent, LoomGraphView,
    MAX_LAYOUT_ITERS, MODE_GLOBAL_AUTHOR_ID, MODE_LOCAL_AUTHOR_ID, NODE_AUTHOR_ID_PREFIX, NODE_CAP,
    RELAYOUT_AUTHOR_ID, ZOOM_IN_AUTHOR_ID, ZOOM_OUT_AUTHOR_ID,
};

// WP-KERNEL-012 MT-060 (E3): the graph control panel state + pure filter/group/sizing fns + AccessKit
// author_ids, re-exported flat for the host pane + the proof tests.
pub use graph_controls::{
    assign_group_color, compute_visibility, group_author_id, node_degree, node_radius,
    GraphControls, GraphControlsEvent, GraphGroup, GroupKind, NodeVisibility, DEPTH_AUTHOR_ID,
    DIM_ALPHA, GROUP_AUTHOR_ID_PREFIX, ORPHAN_AUTHOR_ID,
    SEARCH_AUTHOR_ID as GRAPH_FILTER_SEARCH_AUTHOR_ID, SIZE_DEGREE_AUTHOR_ID, TOGGLE_AUTHOR_ID,
};
