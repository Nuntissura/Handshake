//! Handshake native GUI library crate.
//! A lib + thin bin split (the bin is src/main.rs) so the GUI shell is unit/integration testable
//! via egui_kittest. (The MT-002 contract said "bin only", but its own integration test needs to
//! reach HandshakeApp, which a bin-only crate cannot expose — so a lib target is required.)

pub mod accessibility;
pub mod app;
pub mod kumihimo;
// WP-KERNEL-012 MT-037 (E6 — backend reuse wiring): the typed native clients for the EXISTING
// handshake_core HTTP surfaces. MT-037 adds backend::knowledge_documents — the consolidated typed
// client for the full /knowledge/documents/* route family (create/import/load/draft/save/blocks/
// history/projection/embeds/backlinks/rename/move/batch), reusing the WP-011 backend_client identity
// headers + base URL rather than forking a second HTTP stack.
pub mod backend;
// WP-KERNEL-012 MT-033 (E5 — CKC embeds / drag-in): the CKC/Atelier side panel whose item rows are
// egui drag-sources (DragPayload::AtelierRef) for dropping CKC media/characters/moodboards into a native
// note (rich-text hsLink embed atom) or onto the canvas (loom:// block reference). Loads LIVE from the
// existing WP-KERNEL-005 atelier backend via backend_client::AtelierClient (no mocks).
pub mod atelier_side_panel;
pub mod atelier_folder_import;
// WP-CKC-posekit-overhaul MT-065: the native Atelier MAIN panel (Castkit Codex / Posekit / Ingest
// sibling tabs). It carries the 128 stable `atelier-ckc-*` AccessKit widget ids that models and Argus
// steer this surface through (`.GOV/task_packets/WP-CKC-posekit-overhaul/MT-065.json`).
pub mod atelier_panel;
pub mod backend_client;
pub mod canvas_board;
// The tree of a code folder (no screen toolkit).
pub mod code_explorer;
pub mod code_editor;
pub mod command_palette;
pub mod command_registry;
pub mod context_menu;
pub mod context_menu_surfaces;
pub mod debug_console;
pub mod local_account;
pub(crate) mod workspace_activation_observation;
// WP-KERNEL-012 MT-082 (D2 — internal_diagnostics, Tier 2): the process-global diagnostics facade and
// its OPEN `record()` API (Master Spec v02.196 §5.8.2 + §5.8.4). Any feature calls `diagnostics::record`
// and the typed DiagEvent lands in (a) a bounded in-process ring the Diagnostics Panel (MT-087) reads
// AND (b) the MT-081 shared-memory ring Palmistry (Tier 3) maps with zero cooperation. Installed +
// proven LIVE in `HandshakeApp::new` (one startup-marker call site — the anti-dead-code gate).
pub mod dev_command_center;
pub mod diagnostics;
pub mod internal_diagnostics;
pub mod drawer;
// WP-KERNEL-012 MT-079 (E11 host-mount): the session-threaded editor pane factories that mount the REAL
// native code + rich-text editors into the running HandshakeApp shell (replacing the PlaceholderPaneFactory
// for the editor PaneTypes), thread per-pane session context (runtime/workspace/embed/wikilink) through the
// established shared-cell pattern, wire the shell command sender into the code pane, and drain the rich
// editor's pending_events to the shell's nav-bus routing. The CORE mount (AC-079-1..5); the fuller
// canvas/graph/side-pane mounts stay typed carries.
pub mod editor_pane_factories;
pub mod error;
// WP-KERNEL-012 MT-036 (E5 — one event ledger across surfaces): the single NativeEditorEventEmitter that
// turns a native editor action into a typed NativeEditorEvent and ships it to the EXISTING handshake_core
// Flight Recorder ledger (Semaphore-bounded off-frame spawn + cap-20 in-memory error ring). LIVE-wired at
// the rich-text save, rich-pane undo, and route-to-stage call sites; the code-edit + canvas live emits are
// honestly DEFERRED to E11/MT-069. The full native→ledger round-trip is a TYPED BACKEND BLOCKER (the real
// backend has no ingestion endpoint accepting a native-editor event — see the module doc).
pub mod event_emitter;
// WP-KERNEL-012 MT-036 (E5 — flight recorder pane): the native port of FlightRecorderView.tsx listing the
// native editor events the ledger holds (HBR-VIS/HBR-SWARM). No perpetual spinner; theme tokens only;
// flight-recorder-pane(Region) + fr-event-{id}(ListItem) AccessKit nodes.
pub mod event_bus;
pub mod flight_recorder_pane;
pub mod graph;
pub mod loom_graph;
pub mod source_control;
// WP-KERNEL-012 MT-063 (E9 — FEMS interop): the editors' READ-ONLY consumer of the Pillar 12 FEMS
// retrieval capsule (MemoryPack). `fems::memory_client` is the typed read client + deserialized
// MemoryPack model (3 kinds, provenance-first source, <=24 items hard-capped client-side, <=500 token
// advisory budget) that reuses the WP-011 `backend_client` shared reqwest pool; `fems::relevant_memory_panel`
// is the side panel that renders the capsule provenance-first. The FEMS read route is ABSENT in the
// current handshake_core build, so `fetch_pack` returns the typed blocker `EndpointMissing` and the panel
// renders the empty-state banner (the designed primary path — no backend add).
pub mod fems;
pub mod find_in_files;
pub mod installer;
/// MT-227: the app starts the backend beside it.
pub mod own_backend;
pub mod interop;
pub mod layout_persistence;
pub mod left_rail;
// WP-KERNEL-012 MT-032 (E5): the "everything is a Loom block" addressing layer (LoomBlockAddr,
// ContentHash, loom://, LoomBlockResolver). The MT contract also named a `backlink_panel` module, but
// the KERNEL_BUILDER anti-overlap gate established the backlinks panel ALREADY EXISTS
// (rich_editor/wikilinks/backlinks_panel.rs, MT-015) — MT-032 REUSES it rather than minting a third
// duplicate, so no `backlink_panel` module is declared here.
pub mod loom_address;
pub mod loom_search_v2;
// WP-KERNEL-012 MT-073 (E12 — built-in User Manual): `manual_pane` is the native User Manual PANE
// (the ManualSection/ManualTopic/AgentToolRow data model + a search box + a topic navigation list + the
// section registration API + AccessKit ids — created here because the contract's MT-072 manual-pane
// assumption was wrong, VERIFIED ABSENT); `manual_content_editors` is the editors' manual CONTENT (the
// eight GLOBAL-BUILD-MANUAL topics + the four interop edges + the author_id->MCP-tool agent-steering
// reference). The LIVE DOCK of the pane into the running app is an E11 host-mount carry (MT-080).
pub mod manual_content_editors;
pub mod manual_pane;
pub mod mcp;
pub mod mcp_navigation;
pub mod module_switcher;
/// WP-KERNEL-012 MT-070 (E11): the thin NavigationTarget layer over the existing MT-030 ShellNavigator.
pub mod navigation_bus;
pub mod palmistry;
pub mod pane_header;
pub mod pane_registry;
pub mod person_view;
pub mod popout_window;
pub mod problems;
pub mod project_tabs;
pub mod project_tree;
pub mod quick_links;
pub mod quick_switcher;
pub mod quiet_mode;
// WP-KERNEL-012 MT-072 (FAIL_V2 remediation): the frontend client for the canonical PreferenceRecord
// authority (Master Spec §10.17). Editor preferences now read from / write through this typed surface
// (view-defaults.editor.* ids on /workspaces/:id/preferences) instead of the opaque /settings document.
pub mod preference_client;
pub mod rails;
pub mod rich_editor;
pub mod runtime_chat;
pub mod search_rail;
pub mod settings_dialog;
// WP-KERNEL-012 MT-072 (E12 — structured settings): the editor-specific Settings sections (Editor prefs,
// Syntax palette editor, editor Keybindings) mounted INTO the WP-011 settings_dialog. Renders from a
// read-only view + returns outcomes the shell applies + persists via the existing SurrealDB-backed
// /workspaces/:id/settings surface (no new persistence, no SQLite).
pub mod settings_editor_section;
// WP-KERNEL-012 MT-087 (D3 — §5.8.4 in-app Diagnostics Panel): the Diagnostics Settings section hosting
// the diagnostics::panel widget INSIDE the WP-011 settings_dialog (Settings -> Diagnostics). Render-only
// projection of live internal_diagnostics state; no settings to mutate or persist (operator steer
// 2026-06-27: diagnostics lives in the Options/Settings window, not the worksurface).
pub mod settings_diagnostics_section;
pub mod split_layout;
// WP-KERNEL-012 MT-033 (E5 — route-to-Stage): the LOCAL Stage pane (Pillar 17) that DISPLAYS content
// routed to it (a document, a selection, or a CKC item) via the route-to-stage command on the MT-031
// InteractionBus. The deeper Stage backend interop (capture/embed-back with manifest provenance) is E10.
pub mod stage_pane;
pub mod stash_shelf;
// WP-KERNEL-012 MT-036 (E5 — designed extension seams): the DESIGN-ONLY EditorSurface trait +
// EditorSurfaceRegistry by which FUTURE surfaces (image editor, spreadsheet, engine) attach to the shared
// selection/event-ledger/undo substrate WITHOUT touching the existing emitter. Compiles + is unit-proven
// object-safe; #[allow(dead_code)] — no production code calls it at runtime (the contract's explicit seam).
pub mod surface_extension_seam;
pub mod tab_bar;
pub mod visual_debugger;
// WP-KERNEL-012 MT-077 (E13 — i18n text segmentation): the SHARED Unicode-correct text-mechanics module
// reused by BOTH editors (NOT duplicated). `text_intl::grapheme` = UAX#29 grapheme-cluster caret movement
// (family ZWJ emoji / combining marks / flags / Hangul move as one cluster), LOCAL to the caret for perf;
// `text_intl::linebreak` = UAX#14 break opportunities + kinsoku that SUPPLEMENT egui's native CJK Galley
// wrap where it falls short (Korean Hangul + no-break-after-opening-bracket); `text_intl::counts` =
// UAX#29 word count + grapheme-cluster char count for the MT-019 footer. Pure logic (no egui, no Color32).
pub use handshake_text_mechanics::text_intl;
pub mod theme;
pub mod top_menu_bar;
// WP-KERNEL-012 MT-035 (E5 — unified undo scope): the ONE session-scoped in-memory undo authority
// (UnifiedUndoScope, PaneUndoRing, CrossPaneUndoRing, UndoAction) every editor pane shares through the
// MT-031 InteractionBus. Local-first per-pane Ctrl+Z, a single cross-pane ring for Ctrl+Shift+Z, caps
// 200/50, NO Serialize (session-scoped — never persisted). NOT CRDT undo (that is MT-038/039).
pub mod undo_stack;
pub mod workspace_settings;

pub mod console_stream_pane;
pub mod model_runtime_panel;
pub mod operator_chat_pane;
pub mod swarm_lane_diagnostics;
pub mod user_manual_pane;
pub mod waiting_items;

/// The name under which the tests in `tests/` know this crate, for the file that both use.
#[cfg(test)]
extern crate self as handshake_native;
#[cfg(test)]
#[path = "../tests/native_gui_support/test_picture.rs"]
mod test_picture;
