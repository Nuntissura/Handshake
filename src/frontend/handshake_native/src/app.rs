//! Handshake native GUI shell (MT-002).
//! Opens the real wgpu window with a top title bar, bottom status bar (live backend /health), and
//! a central work-surface placeholder. Render logic lives in `ui()` (no eframe::Frame) so it is
//! driveable headlessly by egui_kittest.

mod calendar;
mod cloud_access;
mod canvas;
mod code_explorer_view;
mod code_files;
mod code_files_view;
mod code_opening;
mod code_saving;
mod code_index_view;
mod code_recovery_view;
mod folders;
mod graph;
mod node_menu;
use handshake_app_state_motion::MotionPreference;
use handshake_app_state_navigation::{
    module_start, module_target_pane, resume_close, Damage, OpenRequest, PendingTabCloseTarget,
};
use handshake_app_state_cloud_access::{login::Act as LoginAct, providers::Act as KeyAct};
use handshake_app_state_session_limit::Act as SessionLimitAct;
use handshake_app_state_settings::shortcut;
use handshake_app_state_rename::{Act, Kind, Target};
mod journal_editor;
mod layout_restore;
mod new_note;
mod note_reference_navigation;
pub(crate) mod drawer;
mod engine_profiles;
mod flight_recorder;
mod stage;
mod locus;
mod relevant_memory;
mod shared_find;
mod session_limit;
mod note_documents;
mod comparing;
mod editor_clipboard;
mod editor_target;
mod opening;
mod find_results;
mod settings_window;
mod layout_reset;
mod layout_capture;
mod tab_closing;
mod undoing;
mod menus;
mod commands;
mod modules;
mod mounted_editors;
mod status_bar;
mod model_access;
mod leaving;
mod popout_panes;
mod backend_binding;
mod notices;
mod settings_edits;
mod settings_saving;
mod backend_watch;
mod workspaces;
mod layout_saving;
mod memory_proposals;
mod model_launch;
mod workspace_folder;
pub use model_launch::*;
pub use workspace_folder::*;
mod rename;
mod quick_switching;
pub(crate) use folders::{FoldersPage, SharedFoldersPage};
pub(crate) use collections::{CollectionPage, SharedCollectionPage};
pub(crate) use wiki::{SharedWikiPages, WikiPages};
pub(crate) use sidebar::{SharedSidebarPage, SidebarPage};
pub(crate) use tags::{SharedTagsPage, TagsPage};
mod observed_actions;
mod problems_view;
mod language_host;
mod sidebar;
mod collections;
mod tags;
mod wiki;

use handshake_backend_settings::SettingsBackend;
use observed_actions::{find_result_open, host_mount, routed_locus_ref, search_result_open, DispatchGate};

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::Engine as _;
use handshake_backend_layout::LayoutBackend;

use crate::accessibility::{self, ChromeWidget};
use crate::atelier_side_panel::AtelierSidePanel;
use crate::backend_client;
use crate::code_editor::code_nav::CodeNavClient;
use crate::code_editor::keymap::CodeEditorAction;
use crate::code_editor::panel::{CodeEditorHostCommand, CodeEditorPanel};
use crate::editor_pane_factories::{
    CodeEditorDocumentStore, CodeEditorPaneMount, EditorSessionContext, RichEditorDocumentStore,
    RichEditorPaneMount, RichPaneEvents, SharedSessionContext,
};
use crate::event_bus::{new_shell_event_bus, ShellEvent, ShellEventReceiver, ShellEventSender};
use crate::layout_persistence::{
    DrawersState, LayoutSnapshot, LAYOUT_SCHEMA_ID,
    PopOutSnapshot,
};
use crate::left_rail::{LeftRail, LeftRailColors, LeftRailEvent};
use crate::mcp::startup::{
    empty_snapshot, McpStartupState, NativeMcpStartup, BACKGROUND_RUNTIME_SHUTDOWN_TIMEOUT,
};
use crate::module_switcher::{ModuleId, ModuleSwitcher};
use crate::pane_header::{PaneHeader, PaneHeaderColors, PaneStatus, PANE_HEADER_HEIGHT};
use crate::pane_registry::{
    DirtyState, LockState, PaneAuthority, PaneFactory, PaneId, PaneRecord, PaneRegistry,
    PaneRenderContext, PaneType, PlaceholderPaneFactory,
};
use crate::popout_window::{popout_title_for, PopOutGeometry, PopOutManager};
use handshake_app_state_workspace::{WorkspaceList, WorkspaceRootError};
use crate::rails::{apply_rail_scrollbar_style, RailColors, RailDimensions};
use crate::rich_editor::renderer::rich_editor_widget::RichEditorState;
use crate::split_layout::{
    SplitLayoutWidget, SplitWeights, TabCloseRequest,
};
use crate::stage_pane::StagePane;
use crate::tab_bar::{TabBar, TabBarColors, TabBarState, TabState, TAB_BAR_HEIGHT};
use crate::theme::{self, HsTheme};
use crate::top_menu_bar::{
    EditorMetaSegmentState, EditorSegmentAction, EditorStatusSegments, MenuBar, MenuBarAction,
    MenuBarState, MenuWindow,
};

/// Stable AccessKit id for the theme-toggle button. egui maps `accesskit::NodeId` directly
/// from an `egui::Id`'s u64 value (egui 0.33 `Id::accesskit_id`), so a fixed-value `Id`
/// yields a fixed `NodeId`. The contract requires `NodeId(10)` for out-of-process/kittest
/// steering.
const THEME_TOGGLE_NODE_ID: u64 = 10;

/// Stable, model-meaningful match key for the theme-toggle button (kebab-case, dot-namespaced
/// under `shell.chrome.`, mirroring the title/status convention). The toggle is the shell's one
/// interactive chrome widget; this is the out-of-process address a model uses to click it,
/// independent of its display text ("Light"/"Dark") which flips with the active theme.
const THEME_TOGGLE_AUTHOR_ID: &str = "shell.chrome.theme-toggle";

/// Stable AccessKit author id for the MT-100 terminal launch outcome. The RUN menu and command palette
/// both route to the same typed blocker, then this status segment makes the result visible to the
/// operator and addressable to a no-context model.
pub const TERMINAL_LAUNCH_STATUS_AUTHOR_ID: &str = "terminal-launch-status";

/// The project id a fresh shell shows before any project switch. Must match the `project_id` the
/// default panes are seeded with (see [`default_panes`]) so the captured snapshot is self-consistent.
pub const DEFAULT_PROJECT_ID: &str = "default-project";


// A layout save may make the initial request plus SAVE_MAX_RETRIES retries. Each production request is
// bounded at five seconds, so 25 seconds covers the complete production retry budget with margin.
/// How long leaving a workspace or the app waits for the last text to be stored.
const UNSAVED_TEXT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long closing the app waits for the last settings. A backend that is gone must not hold it open.
const CHOICES_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What to do with the unsaved text of a tab that is to be closed.
enum UnsavedCloseChoice {
    Save,
    Discard,
    Cancel,
}

/// Where a dialog first appears: in the middle of the window. The person can move it.
pub(crate) fn centred<'a>(ctx: &egui::Context, window: egui::Window<'a>) -> egui::Window<'a> {
    window.pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center())
}

/// Ask what to do with unsaved text. The author ids are `{author}.dialog`, `.save`, `.discard`, `.cancel`.
fn unsaved_close_dialog(
    ctx: &egui::Context,
    title: &str,
    message: &str,
    id: &str,
    author: &str,
) -> Option<UnsavedCloseChoice> {
    let mut choice = None;
    centred(ctx, egui::Window::new(title))
        .id(egui::Id::new(id))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.ctx().accesskit_node_builder(egui::Id::new(id), |node| {
                node.set_role(egui::accesskit::Role::Dialog);
                node.set_author_id(format!("{author}.dialog"));
            });
            ui.label(message);
            ui.horizontal(|ui| {
                for (label, name, answer) in [
                    ("Save", "save", UnsavedCloseChoice::Save),
                    ("Discard", "discard", UnsavedCloseChoice::Discard),
                    ("Cancel", "cancel", UnsavedCloseChoice::Cancel),
                ] {
                    let button = ui.button(label);
                    ui.ctx().accesskit_node_builder(button.id, |node| {
                        node.set_role(egui::accesskit::Role::Button);
                        node.set_author_id(format!("{author}.{name}"));
                    });
                    if button.clicked() {
                        choice = Some(answer);
                    }
                }
            });
        });
    choice
}

/// WP-KERNEL-012 MT-084 (D2 internal_diagnostics, Tier 2 — UI-thread heartbeat, §5.8.2).
///
/// The idle repaint cadence the frame loop guarantees so the per-frame heartbeat keeps advancing even
/// when the UI is otherwise idle (egui repaints on demand by default, so without this an idle-but-
/// healthy app would stop bumping the counter and Palmistry would misread it as frozen — RISK-004-1).
///
/// 250ms (4 Hz) is deliberately chosen to sit BETWEEN Palmistry's freeze poll interval (~200–500ms,
/// MT-091) and the freeze threshold (~5s): the heartbeat ticks fast enough that a healthy idle app is
/// always fresh on a poll, yet slow enough that the wake is cheap (4 Hz steals no focus and barely
/// touches idle CPU — it does NOT violate HBR-QUIET; `request_repaint_after` only schedules a wake, it
/// never raises a window or grabs input). The freeze threshold is ~20x this interval, so a genuine
/// freeze (the counter stops advancing) is unambiguous against this idle cadence.
pub const HEARTBEAT_IDLE_REPAINT_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(250);

/// A generous default all-monitors extent for the restore-time pop-out clamp before egui reports the
/// real monitor size. Large enough that a legitimate position is never clamped on the first frame.
const DEFAULT_MONITOR_EXTENT: egui::Rect =
    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(10_000.0, 10_000.0));

use handshake_app_state_document_lifecycle::code_path;
use handshake_app_state_document_lifecycle::notes::{self, Effect as NoteEffect, Event as NoteEvent};

/// MT-099: pair the lifecycle request with the actual owner admission token.
type RichDocumentLoadResult = (
    notes::Request,
    crate::rich_editor::document_owner::RichDocumentLoadToken,
    Result<backend_client::RichDocBody, String>,
);

/// One independently mounted Notes view: `(pane_id, document_id)`.
type RichDocumentViewKey = notes::View;

/// Stable AccessKit targets for the mounted Notes load failure and its explicit retry action.
pub const NOTES_LOAD_ERROR_AUTHOR_ID: &str = "notes-document-load-error";
pub const NOTES_LOAD_RETRY_AUTHOR_ID: &str = "notes-document-load-retry";

/// The pane that asked for a menu Paste and the frame it asked in; see `request_system_paste`.
type PastePending = (Option<PaneId>, u64);

fn paste_pending_id() -> egui::Id {
    egui::Id::new("handshake-editor-paste-pending")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveEditorTarget {
    Code,
    Rich,
}

enum ResetLayoutPhase { Confirm, ClosingPopouts }

struct ResetLayoutRequest {
    workspace_id: String,
    account: Option<Arc<crate::local_account::AuthenticatedContext>>,
    phase: ResetLayoutPhase,
    focus_cancel: bool,
    error: Option<String>,
}

pub struct HandshakeApp {
    // `Option` lets Drop consume the runtime with `shutdown_timeout`; a plain Runtime field would run
    // its unbounded destructor after our bounded JoinHandle drains and could freeze teardown on a
    // blocked `spawn_blocking` settings/preference transport.
    rt: Option<tokio::runtime::Runtime>,
    background_runtime_shutdown_timeout: std::time::Duration,
    /// WP-KERNEL-012 MT-082 (D2 — internal_diagnostics, Tier 2): the per-session diagnostic identity
    /// (session id + the MT-081 ring backing-file path) MT-094 passes to `palmistry.exe` so the external
    /// watcher maps the SAME ring. `Some` in the production shell (the ring was created + the writer
    /// installed in [`HandshakeApp::new`]); `None` in the headless/test shell and when ring creation
    /// failed (graceful degradation — diagnostics are in-process-only that session, the app still runs).
    diag_session: Option<crate::diagnostics::DiagSession>,
    /// WP-KERNEL-012 MT-094 (Tier 3 — Palmistry launched WITH Handshake, §6.13.3): the handle to the
    /// external `palmistry` watcher process `main()` spawned BEFORE the event loop (held so a clean app
    /// exit sends the explicit `Shutdown` control message — the "closes only on explicit command" path).
    /// `Some` only in the production shell when the watcher launched + the launch path set it via
    /// [`HandshakeApp::set_palmistry_handle`]; `None` in the headless/test shell and when the watcher
    /// could not be launched (graceful degradation — the app runs without the supplementary watcher).
    /// Dropping the handle reaps the child (best-effort Shutdown then a kill backstop), so even an
    /// `on_exit`-less teardown never orphans the watcher.
    palmistry: Option<crate::diagnostics::PalmistryHandle>,
    diagnostic_provenance: Option<crate::internal_diagnostics::AdoptedDiagnosticProvenance>,
    /// WP-KERNEL-012 MT-084 (D2 — internal_diagnostics, Tier 2 UI-thread heartbeat, §5.8.2). The
    /// monotonic frame-loop counter bumped at the TOP of every [`eframe::App::update`] call on the UI
    /// thread and published into the MT-081 ring heartbeat slot. A stalled UI thread stops advancing
    /// it, which is the exact liveness signal Palmistry (Tier 3) polls for freeze detection (MT-091).
    /// Starts at 0; the first frame publishes 1.
    frame_counter: u64,
    /// WP-KERNEL-012 MT-084: the process-start monotonic clock for the heartbeat timestamp. A
    /// `std::time::Instant` is MONOTONIC (immune to wall-clock changes), so the elapsed-nanos value
    /// published with each heartbeat strictly increases and never goes backward — which is required
    /// because the freeze-threshold staleness math (MT-091) compares this monotonic value (RISK-004-2).
    /// A wall `SystemTime` would be WRONG here (a clock jump would corrupt the staleness math); it is
    /// fine only for a human-readable panel, never for the threshold.
    heartbeat_clock: std::time::Instant,
    /// WP-KERNEL-012 MT-085 (D2 — internal_diagnostics, Tier 2 frame-time, §5.8.2/§5.8.4). The rolling
    /// frame-time tracker fed once per [`eframe::App::update`] frame with the WORK time of
    /// `self.ui(ctx)` (NOT the inter-frame period, so the MT-084 idle keep-alive is never mis-flagged
    /// as slow — RISK-005-1). It keeps last/min/max + p50/p95 stats for the Diagnostics Panel (MT-087)
    /// and emits a typed `SlowFrame` event (debounced) when a frame's work exceeds the slow threshold.
    frame_timer: crate::diagnostics::FrameTimer,
    /// WP-KERNEL-012 MT-086 (D2 — internal_diagnostics, Tier 2 resource counters, §5.8.2/§5.8.4). The
    /// per-process CPU%/RSS sampler, ticked once per [`eframe::App::update`] frame behind a bounded ~1s
    /// cadence gate (NOT every frame). It refreshes ONLY this process's pid and emits a typed
    /// `ResourceSample` event each interval so the Diagnostics Panel (MT-087) shows the resource line and
    /// Palmistry (Tier 3) sees CPU/RSS on the ring. The same sampler runs in the headless shell (the
    /// emit is an in-process buffer record only when no ring writer is installed).
    resource_sampler: crate::diagnostics::ResourceSampler,
    /// WP-KERNEL-012 MT-086: the STATIC GPU/driver identity captured ONCE in [`HandshakeApp::new`] from
    /// `cc.wgpu_render_state` (the EXISTING eframe wgpu adapter — no second device). `Some` in the wgpu
    /// production shell; `None` without a wgpu render state. The
    /// integer codes (vendor/device/device_type/backend) are ring-safe; the human driver strings live
    /// here ONLY for the panel's hardware line (never pushed into the typed ring — AC-006-3).
    gpu_info: Option<crate::diagnostics::GpuInfo>,
    /// Active base theme. Toggled by the top-bar button; not persisted in MT-003.
    current_theme: HsTheme,
    /// Last theme actually pushed to egui via `apply_to_ctx` (CONTROL-1: only re-apply on
    /// change so the common steady-state frame skips `set_visuals`). `None` until the first
    /// frame so the initial palette is always applied once.
    last_applied_theme: Option<HsTheme>,
    /// The single source of truth for every pane in the work surface (MT-005). Wrapped in
    /// `Arc<Mutex<_>>` now — even though MT-005 is single-threaded — so the MT-028 concurrency work
    /// (parallel agent + operator pane mutation) is a behavior change, not a structural refactor
    /// (RISK-5 / CONTROL-5).
    pane_registry: Arc<Mutex<PaneRegistry>>,
    /// Pane renderers, one per `PaneType`. Every variant gets a `PlaceholderPaneFactory` until a
    /// real surface factory replaces it in a later MT, so an unhandled type can never blank/panic
    /// a pane (RISK-3 / CONTROL-3).
    factories: HashMap<PaneType, Box<dyn PaneFactory>>,
    /// MT-028: the shared cell the concrete `LoomSearchV2PaneFactory` reads each frame (active workspace
    /// id + live palette pushed IN) and the shell drains (clicked block ids pulled OUT into the Loom
    /// block-open path). This is how the in-product Loom Search pane reaches a real workspace + theme +
    /// open path through the `&self` `PaneFactory::render` signature (AC-9). `None` only in the unusual
    /// case the concrete factory was not installed (never in the two real constructors).
    loom_search_v2_shared: Arc<Mutex<crate::loom_search_v2::LoomSearchV2PaneShared>>,
    /// MT-029: the shared cell the concrete `FindInFilesPaneFactory` reads each frame (active workspace
    /// id + live palette pushed IN) and the shell drains (clicked hits pulled OUT into the open path).
    /// Same role as `loom_search_v2_shared` for the Find-in-Files pane.
    find_in_files_shared: Arc<Mutex<crate::find_in_files::FindInFilesPaneShared>>,
    /// Exact MT-029 states keyed by mounted pane identity. The host observes the active pane's real
    /// query and accepted backend results to bridge global Find into the shared editor InteractionBus.
    find_in_files_state: Arc<Mutex<BTreeMap<PaneId, crate::find_in_files::FindInFilesPanelState>>>,
    shared_find: handshake_app_state_shared_find::SharedFind,
    /// MT-098: shared Runtime Chat panel state rendered by the `PaneType::RuntimeChat` factory. The shell
    /// pushes the live theme palette into it each frame; send attempts return a typed EndpointMissing
    /// blocker until a real native HTTP chat route exists.
    runtime_chat_panel: Arc<Mutex<crate::runtime_chat::RuntimeChatPanel>>,
    /// WP-KERNEL-012 MT-079 (E11 host-mount): the live handles for the MOUNTED native editors (the
    /// session-context cell the shell pushes the active workspace into each frame, the Arc-shared code
    /// panel + rich state behind the mounted panes, the code command channel the shell drains into the
    /// command bus + unified undo, and the rich-pane event queue the shell routes to the nav bus). The
    /// editor analogue of `loom_search_v2_shared` / `find_in_files_shared`.
    editor_mounts: EditorMountHandles,
    /// MT-099 Notes end-to-end: base URL for the mounted Notes editor's authoritative
    /// `/knowledge/documents/*` load/save/draft route family.
    local_account: crate::local_account::AccountUi,
    account_has_private_state: bool,
    rich_doc_base_url: String,
    /// Runtime participant identity attached to every mounted native rich-document save. Each host
    /// constructor allocates a distinct UUID-backed actor automatically; an embedding host may still
    /// replace it through `set_native_editor_participant_actor_id` before mounting documents.
    native_editor_participant_actor_id: String,
    /// MT-099 Notes end-to-end: FIFO delivery queue for off-frame document loads. The UI thread drains
    /// completed GETs once per frame and applies only the current in-flight document, so a stale request
    /// cannot overwrite/drop a newer active-document completion.
    rich_doc_load_cell: Arc<Mutex<VecDeque<RichDocumentLoadResult>>>,
    note_loads: notes::Notes,
    pending_note_references: HashMap<RichDocumentViewKey, note_reference_navigation::PendingReference>,
    /// Dirty code-tab close awaiting explicit operator confirmation.
    pending_dirty_code_tab_close: Option<String>,
    /// Notes without a document on the server: their first saves and their closing.
    new_notes: new_note::NewNotes,
    code_files: code_files_view::CodeFiles,
    code_opening: code_opening::CodeOpening,
    code_saves: code_saving::CodeSaves,
    problems: problems_view::Problems,
    /// What the tabs of a restored layout show, while it is fetched.
    layout_restore: layout_restore::LayoutRestore,
    /// Stable remainder of a Close All/Close Others operation paused by a dirty prompt.
    pending_tab_close_batch: VecDeque<PendingTabCloseTarget<PaneType>>,
    /// WP-KERNEL-012 MT-079: the last code-editor host-routed command the shell drained
    /// (`Save`/`OpenCommandPalette` — Undo/Redo dispatch directly to the bus). Exposed via
    /// [`last_editor_command`](Self::last_editor_command) so the dispatch is perceivable + testable (the
    /// Save WRITE itself is a typed carry owned by the document shell). `None` until one is dispatched.
    last_editor_command: Option<CodeEditorAction>,
    /// Commands drained during a source-scoped post-popout pass but belonging to another pane are
    /// retained for the next full host drain; source scoping must never destroy them.
    deferred_code_commands: VecDeque<CodeEditorHostCommand>,
    /// The language servers; none before somebody is signed in.
    language_host: Option<handshake_app_state_language_host::LanguageHost>,
    /// Persisted split fractions for the 2x2 pane grid (MT-006). Serialized into the layout snapshot
    /// by MT-009. Initialized to [`SplitWeights::WORK_SURFACE_START`].
    split_weights: SplitWeights,
    /// One arrangement/controller owner shared by the root and actual native pane viewports.
    kumihimo_host: Option<Arc<Mutex<crate::kumihimo::NativeHost>>>,
    /// The pane the operator last clicked. `None` until a pane is activated; later MTs use it to
    /// highlight the focused pane / route operator actions.
    active_pane: Option<PaneId>,
    /// Per-pane tab-bar state (MT-007). Keyed by `PaneId` so each pane region owns its own ordered
    /// tab list + active index. Serialized into the layout snapshot by MT-009. Inter-pane tab drag
    /// state is NOT stored here — it lives in egui's `DragAndDrop` payload while a drag is in flight
    /// (the drop crosses pane boundaries, so it cannot belong to any single `TabBarState`).
    tab_bar_states: HashMap<PaneId, TabBarState>,
    /// Active pop-outs (MT-008): panes detached into their own OS windows. The pane record stays in
    /// `pane_registry` (single source of truth); this only tracks which panes render into a detached
    /// viewport and where that window sits. Serialized into the layout snapshot by MT-009.
    popout_manager: PopOutManager,
    popout_argus_epochs: HashMap<PaneId, u64>,
    /// A pop-out was requested this frame (e.g. by a future MT-019 pane-header "Pop Out" action, or
    /// by a test / out-of-process driver via [`HandshakeApp::request_pop_out`]). Applied at the top
    /// of the next `ui()` so the detached viewport is created cleanly before the frame renders.
    pop_out_request: Option<PaneId>,
    /// The project (workspace) whose layout this shell currently shows. Drives the
    /// `/workspaces/:id/workbench/layout` path (MT-009). Seeded to the same `default-project` the
    /// default panes use; a project-switch changes this and triggers a load on the next frame.
    active_project_id: String,
    workspaces: workspaces::WorkspaceHost,
    backend: backend_watch::BackendWatch,
    layout: layout_saving::LayoutHost,
    /// WP-KERNEL-012 MT-088: a clone of the live [`egui::Context`], captured lazily on the first frame
    /// (top of [`ui`](Self::ui)). An `egui::Context` is `Arc`-backed (`Clone + Send + Sync`) and
    /// `request_repaint` is thread-safe, so an off-thread backend worker (layout load / debounced save /
    /// `/health` re-probe) clones this and calls `ctx.request_repaint()` exactly ONCE when it finishes —
    /// an EVENT-DRIVEN wake that drains + applies the delivered result on the very next frame. This
    /// replaces the previous per-frame `request_repaint_after(100ms)` poll-for-delivery cadence, which
    /// requested a repaint EVERY frame while a load/save/probe was in flight and so kept the UI from ever
    /// reporting idle within `Harness::run`'s bounded step budget (the pane-test `max_steps` regression).
    /// `None` until the first frame runs (no worker can be in flight before then). Captured from the live
    /// context (not a constructor arg) so both the production and headless/test shells wake correctly.
    frame_ctx: Option<egui::Context>,
    /// The full all-monitors extent used for the restore-time pop-out clamp. Defaults to a generous
    /// extent; `ui()` refreshes it from egui's monitor size each frame so the clamp uses the real
    /// desktop bounds when a layout is restored.
    monitor_extent: egui::Rect,
    browser_import: crate::backend_client::companion::BrowserImport,
    /// MT-125 in-app binding surface for the active workspace's canonical filesystem root. This is
    /// deliberately app-local and non-blocking: no foreground OS picker and no process-cwd fallback.
    workspace_root_dialog: Option<workspace_folder::WorkspaceFolderDialog>,
    /// The active MODULE (MT-012), which the WINDOW menu marks; switching a module mutates the ACTIVE
    /// pane's tab list and active tab via [`HandshakeApp::set_module`]. Serialized into the layout snapshot as
    /// `active_module` by MT-009, so the module survives a project switch and an app restart.
    module_switcher: ModuleSwitcher,
    /// The LEFT activity rail (MT-014): activity icons + project tree + quick links + stash/agenda/
    /// mail/notes affordances. Owns its own per-section expand state, the project tree, and the
    /// quick-links list; the app owns the rail's OPEN flag (persisted) + the bottom-drawer flag.
    left_rail: LeftRail,
    /// Whether the left rail is expanded (showing the project tree / quick links / affordances) vs
    /// collapsed to just the activity icon strip. Persisted in the layout snapshot's `drawers.project`
    /// (MT-014) so it round-trips across sessions. Defaults to open so a fresh shell shows the tree.
    left_rail_open: bool,
    /// Whether the BOTTOM stash drawer is open (MT-014 toggles it; MT-022 owns its full UI). This is
    /// the SINGLE shared field both the left-rail stash toggle and the future bottom drawer reference
    /// (red-team CONTROL: one shared flag, not two booleans that drift). Persisted in `drawers.bottom`.
    bottom_drawer_open: bool,
    /// The tokio runtime handle used to spawn the project-tree's async document/canvas loads. Cloned
    /// from `rt` so the rail can fetch without holding the whole runtime. `None` in the headless/test
    /// shell (no multi-thread runtime); the tree then renders from directly-seeded content.
    runtime_handle: Option<tokio::runtime::Handle>,
    /// In-process shell event bus (MT-014 FIX-B) the app drains each frame so a document/canvas/
    /// bookmark deleted from another surface disappears from the project tree with no stale row. The
    /// receiver is owned here; [`event_bus_sender`](HandshakeApp::event_bus_sender) hands out clonable
    /// senders for future delete-performing surfaces (no production emitter exists yet — see FIX-B).
    event_bus_rx: ShellEventReceiver,
    /// A clonable producer handle onto [`event_bus_rx`](Self::event_bus_rx). Stored so the app can hand
    /// copies to producers; the bus stays alive as long as the app does.
    event_bus_tx: ShellEventSender,
    /// Whether the command-palette overlay is requested open (MT-015 GO menu sets this; the overlay UI
    /// is MT-016). The MT-016 overlay (`crate::command_palette`) renders when this is true.
    command_palette_open: bool,
    /// Monotonic counter incremented each time [`command_palette_open`](Self::command_palette_open)
    /// flips from closed to open (MT-016). The palette resets its transient query/selection state
    /// whenever it sees a new value, so a re-open never shows the previous session's text (red-team
    /// R1/MC1). Set via [`open_command_palette`](Self::open_command_palette).
    command_palette_open_count: u64,
    quick_switcher: quick_switching::QuickSwitcherHost,
    /// What could not be opened or done, for the status bar.
    quick_switcher_nav_status: Option<String>,
    /// The title for the tab that is being opened.
    nav_pending_label: Option<String>,
    /// MT-032 retry queue: a mounted rich-editor backlink click has already left `pending_events`, so if
    /// the shared command bus is briefly contended we retry next frame instead of dropping the click or
    /// bypassing `CMD_OPEN_DOCUMENT` with a direct `ShellNavigator` call.
    pending_backlink_open_retry: VecDeque<String>,
    /// Whether the settings overlay is requested open (MT-015 HELP menu sets this; UI is MT-018).
    settings_open: bool,
    settings_pages: crate::settings_dialog::SettingsPages,
    engine_profiles: engine_profiles::EngineProfilesHost,
    operator_chat_inventory_refresh: Option<crate::operator_chat_pane::EngineProfileInventoryRefresh>,
    /// The line "2 things wait for you" at the top and the tab "Jobs".
    waiting_items: crate::waiting_items::WaitingItems,
    session_limit: session_limit::SessionLimitHost,
    cloud: cloud_access::CloudAccessHost,
    settings_detached: bool,
    /// Actual detached content context, retained only to clear private widget undo on host exits.
    settings_detached_context: Option<egui::Context>,
    settings_detached_exit_pending: Option<crate::settings_dialog::SettingsOutcome>,
    settings_effect_context: Option<egui::Context>,
    mcp_windows: Arc<Mutex<crate::mcp::WindowSnapshotRegistry>>,

    /// Latched for one Settings-open session after backend loss is observed. Keeps Diagnostics expanded
    /// through recovery so both the down edge and `BackendRecovered` remain visible in the live and
    /// side-effect-free model-navigation contexts; cleared when Settings closes.
    settings_diagnostics_force_open: bool,
    /// Monotonic counter incremented each time [`settings_open`](Self::settings_open) flips from closed
    /// to open (MT-018). The dialog resets its transient query/draft state whenever it sees a new value,
    /// so a re-open never shows the previous session's text. Set via [`open_settings`](Self::open_settings).
    settings_open_count: u64,
    /// Last query rendered by the live Settings context. Canonical MCP capture runs on a fresh egui
    /// context, so retaining this value prevents `settings.search` from reverting to empty between a
    /// successful Argus SetValue and its post-render inspection/receipt.
    settings_snapshot_query: String,
    /// The live, persisted workspace settings (MT-018): theme, keybindings, view mode, swarm board flag.
    /// Loaded from `GET /workspaces/{id}/settings` on open / workspace change and normalized through
    /// [`handshake_app_state_settings::model::normalize_workspace_settings_state`] (red-team R6/MC6). The settings
    /// dialog reads from this; wired changes mutate it + schedule a debounced `PUT`. Seeded to the
    /// default state so a fresh shell (no stored settings) shows coherent defaults, never empty chords.
    settings: settings_saving::SettingsHost,
    /// The first workspace's startup pages wait for layout restoration before opening.
    launch_pages: Option<(String, Vec<PaneType>)>,
    /// MT-102 Visual Debugger: transient status for the last Settings -> Diagnostics worksurface dump.
    /// This is not persisted and owns no diagnostic authority; it only makes the button result visible.
    worksurface_inspector_last_dump: Option<String>,
    worksurface_inspector_pending: Option<std::sync::mpsc::Receiver<std::io::Result<crate::visual_debugger::SnapshotWriteReceipt>>>,
    /// A pending theme flip to apply at the START of the next frame, BEFORE any panel renders (red-team
    /// R4/MC4): applying egui `Visuals` mid-frame would leave already-rendered widgets on the old theme
    /// for one frame. The settings ComboBox / the menu toggle set this; `ui()` applies it at the top.
    pending_theme_change: Option<HsTheme>,
    /// Whether the About box is requested open (MT-015 HELP menu sets this; UI is a later MT). Distinct
    /// from settings so the two HELP actions are independently observable.
    about_open: bool,
    /// A pending Reset-Layout confirmation (MT-015 VIEW menu; red-team MC7). The VIEW > Reset Layout
    /// item ARMS this flag instead of resetting immediately; the actual reset requires a second confirm
    /// action (`confirm_reset_layout`) so a swarm agent arrow-keying the menu cannot wipe the layout by
    /// accident (red-team R7). No foreground dialog is popped (HBR-QUIET) — the confirm is a flag a
    /// future overlay/agent path reads.
    reset_layout_pending: Option<ResetLayoutRequest>,
    rename: rename::RenameHost,
    memory_proposals: memory_proposals::MemoryProposalsHost,
    /// Last authoritative context observed while a code/rich editor tab was active. Opening the
    /// Relevant Memory tab replaces the active tab in the same pane, so the mounted read/proposal flow
    /// retains this editor identity instead of degrading to workspace-only or inventing pane provenance.
    last_editor_memory_context: Option<(PaneId, handshake_app_state_relevant_memory::Place)>,
    /// Last active editor-document identity per pane. Utility tabs deliberately do not replace this
    /// binding: editor -> Relevant Memory retains context, while editor A -> editor B (directly or via
    /// a utility tab) invalidates A's pane-owned text selection before a proposal request can drain.
    last_editor_document_by_pane: HashMap<PaneId, (String, PaneType, String)>,
    /// WP-KERNEL-012 MT-100: last native terminal-launch outcome. The backend offers no address
    /// for the PTY surface yet, so launching from RUN or the palette records a compact `EndpointMissing`
    /// status here instead of fabricating a terminal session or silently doing nothing.
    terminal_launch_status: Option<String>,
    model_launch: model_launch::ModelLaunchHost,
    /// MT-021 status-bar segment visibility (segment_id -> hidden). A segment whose id is in this set is
    /// not rendered; `statusbar.toggle_visibility` flips membership. Empty by default (all visible).
    /// TODO(MT-018): the settings dialog should expose a "Restore hidden status bar items" control so a
    /// hidden segment can always be brought back (red-team status-bar-visibility control).
    statusbar_hidden: std::collections::HashSet<String>,
    /// MT-022 bottom search rail emitted-intent slot (AC-022-9 / HBR-SWARM): the lock-guarded shared
    /// `Arc<Mutex<Option<RailQuery>>>` the rail's fire path WRITES the parsed
    /// [`crate::search_rail::RailQuery`] into on Enter / Loom (and writes `None` on clear — AC-022-6).
    /// The rail makes NO backend call; a downstream search-results consumer / concurrent swarm thread
    /// clones-and-reads this slot off the same lock to EXECUTE the search and display results (search
    /// execution + results display are deferred to that consumer per the contract).
    search_rail_query: crate::search_rail::RailQuerySlot,
    handpick_header: crate::search_rail::HandpickHost,
    /// The bottom drawer with its cards. Whether it is open is `bottom_drawer_open`, which the layout keeps.
    drawer: drawer::DrawerHost,
    /// MT-027 model-steering: the running out-of-process MCP transport (localhost TCP + Windows named
    /// pipe), bound at startup on the app runtime. `None` in the headless/test shell and until bind
    /// completes. Dropping it on app exit removes the discovery binding file.
    mcp_server: Option<crate::mcp::SwarmMcpServer>,
    mcp_durability: crate::mcp::server::SharedArgusDurabilityBinding,
    mcp_durability_generation: u64,
    /// MT-027: the bounded action queue the MCP server ENQUEUES resolved AccessKit actions into and the
    /// egui frame loop DRAINS each frame (via [`mcp_drain_into_events`](Self::mcp_drain_into_events))
    /// to steer the live shell. Shared (`Arc<Mutex<_>>`) because the server tasks run on tokio threads
    /// concurrently with the UI thread (HBR-SWARM).
    mcp_action_channel: Arc<Mutex<crate::mcp::ActionChannel>>,
    /// MT-027: the latest UI-tree snapshot the frame loop publishes each frame; the MCP `list_widgets`
    /// tool clones it and `click_widget`/`set_value` resolve targets against it. Shared with the server.
    mcp_snapshot: Arc<Mutex<crate::accessibility::UiTreeSnapshot>>,
    /// Top-level dropdown whose dynamic leaves must be rendered in both the live window and the fresh
    /// side-effect-free MCP snapshot context. egui popup memory is context-local, so keeping this small
    /// piece of UI state in the shell prevents a model's second action from being rejected after it
    /// successfully opened a menu with its first action.
    mcp_open_top_menu: Option<crate::top_menu_bar::MenuId>,
    /// Enable/disable state captured from the live egui context while that dropdown was rendered. The
    /// fresh snapshot context cannot recompute focus-, clipboard-, or undo-dependent predicates.
    mcp_open_top_menu_state: Option<MenuBarState>,
    mcp_open_document_formatter: Option<bool>,
    /// Whether the ATELIER list of the WINDOW menu was open in the last live frame.
    mcp_atelier_menu_open: bool,
    /// What a model's running actions must still be seen to do.
    observed: observed_actions::ObservedActions,
    /// MT-027: the per-session HMAC token gating every MCP request. Generated at startup; written into
    /// the discovery binding file so an authorized agent can present it.
    mcp_token: crate::mcp::SessionToken,
    /// MT-027: true only while a side-effect-free snapshot-capture pass is running `ui()` on a throwaway
    /// AccessKit context. The async pollers, event-bus drain, and layout-persistence scheduler early-return
    /// when this is set, so publishing the live snapshot never consumes an async result or schedules a
    /// spurious save (the real frame owns those side effects).
    capturing_snapshot: bool,
    /// WP-KERNEL-012 MT-076 (E13 IME): one-shot guard so the shell sends
    /// `ViewportCommand::IMEAllowed(true)` to winit EXACTLY ONCE (the first real frame), not every frame.
    /// Enabling IME is what makes winit forward `Event::Ime` composition events to egui (and thus to the
    /// editors' `ime_handler` / code-editor IME arm); without it the OS sends no composition events and
    /// CJK/Japanese/Korean input is silently dead (RISK-3 / MC-3 / AC6). `false` until the first `ui()`
    /// frame sends the command. Skipped during a snapshot-capture pass (the throwaway capture context
    /// must stay side-effect-free).
    ime_allowed_sent: bool,
    /// WP-KERNEL-012 MT-033 (E5 — CKC drag-in): the live CKC / Atelier side panel mounted on the RIGHT
    /// edge of the shell (the `egui::SidePanel::right` mirror of the left activity rail). This is the
    /// drag SOURCE the rich-editor / canvas drop zones consume — it is rendered every frame so its
    /// `dnd_drag_source` item rows are reachable in the real product, not only in a standalone test
    /// harness. Shares the mounted Atelier panel's state and binds only to the current account client.
    atelier_side_panel: Arc<Mutex<AtelierSidePanel>>,
    /// MT-033: whether the right-edge Atelier/CKC side panel is expanded. The fresh shell keeps it
    /// closed so the default work surface stays editor/chat-focused; tests or an affordance can open it
    /// when the drag source is needed.
    atelier_panel_open: bool,
    /// MT-033/MT-066 REMEDIATION: the ONE live Stage pane, shared between the bottom route-to-Stage
    /// panel AND the dockable Stage pane (`PaneType::Placeholder("Stage")` / `view.stage`). This is the
    /// SAME `Arc<Mutex<StagePane>>` behind `editor_mounts.secondary.stage`, so routed content and the
    /// embed-back round-trip surface share ONE state (the audit found two forked StagePane instances).
    stage_pane: Arc<Mutex<StagePane>>,
    stage: stage::StageHost,
    /// WP-KERNEL-012 MT-036 REMEDIATION (workspace-rebind hardened): the workspace id the ONE
    /// native-editor event emitter is currently installed FOR on the shared InteractionBus (previously
    /// `set_event_emitter` had ZERO production callers, so every LIVE emit call site was a guaranteed
    /// no-op; then a plain `bool` latch left the emitter bound to a STALE workspace after a workspace
    /// switch). `None` until the first frame with a bound runtime + workspace; re-keyed (emitter
    /// re-installed with the new workspace) whenever the active workspace drifts from this bound value.
    event_emitter_bound_ws: Option<String>,
    /// One session-wide MT-036 failure ring shared by every workspace/identity emitter generation.
    /// The Flight Recorder pane therefore retains failures from an older worker while it drains.
    native_editor_error_ring: crate::event_emitter::ErrorRing,
    /// MT-035 operator inspector visibility. Opened by the real static command palette or Edit menu;
    /// renders the last ten local and cross-pane undo descriptions from the shared scope.
    undo_history_open: bool,
    /// WP-KERNEL-012 MT-062 REMEDIATION: the outgoing links extracted from the ACTIVE document's
    /// `content_json` on the document-LOAD path (off the render path — extraction runs once per load,
    /// never per frame). Re-bucketed against the live wikilink resolver index whenever the index grows
    /// (see `outgoing_links_index_watermark`).
    outgoing_links_raw: Vec<crate::rich_editor::wikilinks::outgoing_links_panel::OutgoingLink>,
    /// WP-KERNEL-012 MT-062 REMEDIATION: the `(title_count, alias_count)` of the wikilink resolver
    /// index the raw outgoing links were last bucketed against. `None` forces a re-bucket (a fresh
    /// document load); a grown index (the MT-057 seed enumeration landing) re-buckets so links resolve
    /// once the index is fed.
    outgoing_links_index_watermark: Option<(usize, usize)>,
}

/// The seed panes for a fresh editor-first work surface. MT-098 keeps feature pane factories registered,
/// but the default live work surface starts with code, Notes, and the typed-blocked Runtime Chat pane.
fn default_panes() -> Vec<PaneRecord> {
    let seeds: [(&str, PaneType); 3] = [
        ("pane-a", PaneType::CodeSymbol),
        ("pane-b", PaneType::LoomWikiPage),
        ("pane-c", PaneType::RuntimeChat),
    ];
    seeds
        .into_iter()
        .map(|(id, ty)| {
            PaneRecord::new(
                PaneId::from(id),
                ty,
                DEFAULT_PROJECT_ID,
                None,
                LockState::Unlocked,
                DirtyState::Clean,
                PaneAuthority::System,
            )
        })
        .collect()
}

/// The page that shows this content. The Loom block of a note has the id of its document (`KRD-`), so
/// it opens as the note.
fn page_of(pane_type: PaneType, content_id: Option<&str>) -> PaneType {
    match content_id {
        Some(id) if pane_type == PaneType::LoomBlock && id.starts_with("KRD-") => {
            PaneType::LoomWikiPage
        }
        _ => pane_type,
    }
}

/// Register a `PlaceholderPaneFactory` for every `PaneType` variant. Concrete factories override
/// individual entries in later MTs. The `Placeholder` key uses an empty label as the catch-all
/// entry; render time still uses the record's own `Placeholder(label)` for display.
fn build_default_factories() -> HashMap<PaneType, Box<dyn PaneFactory>> {
    let variants = [
        PaneType::Workspace,
        PaneType::LoomDailyJournal,
        PaneType::CalendarEvent,
        PaneType::LoomBlock,
        PaneType::LoomWikiPage,
        PaneType::AtelierEditor,
        PaneType::KernelDcc,
        PaneType::InferenceLab,
        PaneType::ModelRuntime,
        PaneType::Swarm,
        PaneType::Problems,
        PaneType::Jobs,
        PaneType::Timeline,
        PaneType::UserManual,
        PaneType::CodeSymbol,
        PaneType::SourceControl,
        PaneType::FlightRecorder,
        PaneType::VisualDebugger,
        PaneType::LoomSearchV2,
        PaneType::FindInFiles,
        PaneType::RuntimeChat,
        PaneType::Placeholder(String::new()),
    ];
    let mut map: HashMap<PaneType, Box<dyn PaneFactory>> = HashMap::new();
    for v in variants {
        map.insert(v.clone(), Box::new(PlaceholderPaneFactory::new(v)));
    }
    map
}

/// The factory map plus the two shared cells the shell keeps live (LoomSearchV2 + Find-in-Files), the
/// exact mounted Find-in-Files state observed by the shared global-Find bridge, and the WP-KERNEL-012
/// MT-079 editor-mount handles: named to keep
/// [`build_factories_with_loom_search_v2`]'s return shape readable (clippy::type_complexity).
type FactoriesWithSharedCells = (
    HashMap<PaneType, Box<dyn PaneFactory>>,
    Arc<Mutex<crate::loom_search_v2::LoomSearchV2PaneShared>>,
    Arc<Mutex<crate::find_in_files::FindInFilesPaneShared>>,
    Arc<Mutex<BTreeMap<PaneId, crate::find_in_files::FindInFilesPanelState>>>,
    Arc<Mutex<crate::runtime_chat::RuntimeChatPanel>>,
    EditorMountHandles,
);

/// WP-KERNEL-012 MT-079: the live handles the shell keeps for the MOUNTED editor panes, so the running
/// `HandshakeApp` can (1) push the active workspace into the editors' session context each frame,
/// (2) drive the SAME code panel / rich state the mounted panes show (the AC-079 proofs), (3) drain the
/// code command channel (Save/Undo/Redo/OpenCommandPalette) into the shell command bus + unified undo,
/// and (4) drain the rich pane's editor events into the MT-030 nav bus. These are the editor analogue of
/// `loom_search_v2_shared` / `find_in_files_shared`.
struct EditorMountHandles {
    /// The session-context cell every editor mount reads each frame; the shell overwrites it with the
    /// active workspace + runtime so the editors thread real session context on mount (AC-079-2).
    session: SharedSessionContext,
    /// Per-content-id code panels rendered by the existing CodeSymbol mount. File-backed tabs own
    /// independent editor state.
    code_documents: Arc<CodeEditorDocumentStore>,
    /// Per-document rich editor states behind the mounted Notes panes. The base state remains the
    /// untitled/demo compatibility seam; file-backed tabs are isolated by content id.
    rich_documents: Arc<RichEditorDocumentStore>,
    rich_embedded_mount: crate::editor_pane_factories::RichEditorPaneMount,
    /// The receiver half of the code pane's command channel (Save/Undo/Redo/OpenCommandPalette). The
    /// shell drains it each frame and dispatches to the WP-011 command bus + MT-035 unified undo.
    command_rx: std::sync::mpsc::Receiver<CodeEditorHostCommand>,
    /// The outbound rich-pane event queue (WikilinkActivated/BacklinkActivated/TagActivated). The shell
    /// drains it each frame and routes each event to the MT-030 nav bus.
    rich_events: RichPaneEvents,
    /// WP-KERNEL-012 MT-080 (E11 host-mount, part 2): the live handles for the SECONDARY mounted panes
    /// (canvas / graph / outgoing-links / relevant-memory / Stage / daily-journal / manual). The shell
    /// pushes the live palette into `secondary_palette` each frame and drains the per-pane outbound queues.
    secondary: SecondaryMountHandles,
    /// WP-KERNEL-012 MT-041 REMEDIATION: the ONE shared editor-action AccessKit registry, installed on
    /// the mounted code panel + rich state at mount build (previously `install_editor_action_registry`
    /// had zero production callers, so the canonical `editor.code.*`/`editor.rich.*` action nodes existed
    /// only in kittests).
    _editor_action_registry:
        Arc<Mutex<crate::accessibility::editor_action_registry::EditorActionRegistry>>,
}

/// WP-KERNEL-012 MT-080: the live handles the shell keeps for the SECONDARY mounted panes. Each `state`
/// is the SAME `Arc<Mutex<_>>` the registered factory renders, so the shell can drive it (the AC-080
/// proofs) and drain its outbound event queue. `palette` is the one shared cell every secondary factory
/// reads; the shell overwrites it from the active theme each frame (the canvas/graph/side-pane widgets read
/// theme tokens, never hardcoded hex — CONTROL-4).
struct SecondaryMountHandles {
    /// The shared theme palette every secondary factory reads each frame (pushed from the active theme).
    palette: crate::editor_pane_factories::SharedPalette,
    canvas: canvas::CanvasHost,
    atelier_side_panel: Arc<Mutex<AtelierSidePanel>>,
    atelier_panel: Arc<crate::atelier_panel::AtelierPanel>,
    atelier_modules: Arc<Mutex<HashMap<PaneId, ModuleId>>>,
    atelier_client_bound: std::sync::atomic::AtomicBool,
    graph: graph::GraphHost,
    /// The outgoing-links panel state + its outbound nav-target queue.
    outgoing_links:
        Arc<Mutex<crate::rich_editor::wikilinks::outgoing_links_panel::OutgoingLinksPanel>>,
    outgoing_nav: Arc<Mutex<Vec<crate::rich_editor::wikilinks::outgoing_links_panel::NavTarget>>>,
    /// The relevant-memory panel state + its outbound memory-nav queue.
    relevant_memory: relevant_memory::RelevantMemoryHost,
    stage: Arc<Mutex<crate::stage_pane::StagePane>>,
    calendar: calendar::CalendarHost,
    /// The manual pane search/selection state (the registry content is immutable, held by the factory).
    manual_state: Arc<Mutex<crate::manual_pane::ManualPaneState>>,
    // ── WP-KERNEL-012 E11 remediation wave (lane W1): the previously ORPHANED side panes ────────────
    tags: tags::TagsHost,

    sidebar: sidebar::SidebarHost,

    /// MT-027.
    collection: collections::CollectionHost,

    /// MT-056: the outline panel (renders over the SAME mounted rich state).
    outline_panel: Arc<Mutex<crate::rich_editor::outline_panel::OutlinePanel>>,

    wiki: wiki::WikiHost,

    folders: folders::FoldersHost,

    /// MT-009: the diff/merge pane slot (None => honest empty state).
    diff_slot: Arc<Mutex<Option<Arc<crate::code_editor::DiffEditorPanel>>>>,

    /// MT-036: the flight-recorder pane + its fetch cell + lifecycle flags.
    flight_recorder: flight_recorder::FlightRecorderHost,

    /// MT-019: the bound journal editing panel (None until runtime + workspace bind).
    journal_slot: crate::editor_pane_factories::SharedJournalPanel,

    /// MT-042: the ONE shared knowledge AccessKit action registry installed on every mounted knowledge
    /// pane (canvas / graph / block collections).
    _knowledge_registry:
        Arc<Mutex<crate::accessibility::knowledge_action_registry::KnowledgeActionRegistry>>,
}

/// Build the pane factory map AND install the CONCRETE [`LoomSearchV2PaneFactory`] over its placeholder
/// (MT-028, AC-9): start from the all-placeholder default, then OVERRIDE `PaneType::LoomSearchV2` with a
/// real factory that renders [`crate::loom_search_v2::show`] through the verified
/// [`LoomSearchV2Client`](crate::backend_client::LoomSearchV2Client). Returns the map plus the shared
/// cell the shell keeps (to push the active workspace id + live palette in and drain clicked block ids
/// out each frame). `runtime` bridges the search/save HTTP off the UI thread (HBR-QUIET); `palette`
/// seeds the shared cell (overwritten every frame from the live theme).
fn build_factories_with_loom_search_v2(
    problems: &problems_view::Problems,
    runtime: tokio::runtime::Handle,
    palette: theme::HsPalette,
) -> FactoriesWithSharedCells {
    let mut map = build_default_factories();
    map.insert(PaneType::Problems, Box::new(problems.pane.clone()));
    let shared = Arc::new(Mutex::new(
        crate::loom_search_v2::LoomSearchV2PaneShared::new(palette.clone()),
    ));
    let client = crate::backend_client::LoomSearchV2Client::production(runtime.clone());
    let factory = crate::loom_search_v2::LoomSearchV2PaneFactory::new(client, Arc::clone(&shared));
    // Insert AFTER the placeholder fill so this concrete factory wins for the LoomSearchV2 variant.
    map.insert(PaneType::LoomSearchV2, Box::new(factory));

    // MT-029: install the CONCRETE FindInFilesPaneFactory over its placeholder so opening the
    // "Find in Files" pane renders the REAL panel, wired to the verified graph-search + bookmark +
    // rich-document save routes. Mirrors the LoomSearchV2 factory wiring exactly.
    let fif_shared = Arc::new(Mutex::new(
        crate::find_in_files::FindInFilesPaneShared::new(palette.clone()),
    ));
    let search_client = crate::backend_client::WorkspaceSearchClient::production(runtime.clone());
    let doc_client = crate::backend_client::RichDocClient::production(runtime.clone());
    let fif_factory = crate::find_in_files::FindInFilesPaneFactory::new(
        search_client,
        doc_client,
        Arc::clone(&fif_shared),
    );
    let fif_state = fif_factory.states_handle();
    map.insert(PaneType::FindInFiles, Box::new(fif_factory));

    // MT-098: install the concrete Runtime Chat pane beside the editor work surface. `bind_backend_clients`
    // connects it to the routes of Operator Chat for a signed-in person. Until then the production client
    // performs a real non-blocking POST /chat probe and maps handshake_core's 404 fallback to typed
    // EndpointMissing; it never targets Flight Recorder ingestion as a fake assistant backend.
    let runtime_chat_panel = Arc::new(Mutex::new(
        crate::runtime_chat::RuntimeChatPanel::production(palette.clone(), runtime),
    ));
    map.insert(
        PaneType::RuntimeChat,
        Box::new(crate::runtime_chat::ChatPaneFactory::new(Arc::clone(
            &runtime_chat_panel,
        ))),
    );

    // WP-KERNEL-012 MT-079 (E11 host-mount, CORE): install the REAL editor pane factories over their
    // PlaceholderPaneFactory entries so the native code + rich-text editors render LIVE in the running
    // app. PaneType::CodeSymbol -> the code editor; PaneType::LoomWikiPage -> the Notes/rich editor (the
    // surfaces the WP-011 shell already routes those panes to — no new PaneType variant is forked). The
    // session-threaded MOUNT wrappers thread runtime/workspace/embed/wikilink context on mount through
    // the SAME shared-cell pattern (the `session` cell the shell overwrites each frame).
    let editor_mounts = install_editor_mounts(&mut map);

    (
        map,
        shared,
        fif_shared,
        fif_state,
        runtime_chat_panel,
        editor_mounts,
    )
}

/// WP-KERNEL-012 MT-079: build the session-threaded editor mount factories, install them over the
/// placeholder entries for `PaneType::CodeSymbol` (code editor) + `PaneType::LoomWikiPage` (Notes/rich
/// editor), and return the live handles the shell keeps. Reuses the existing `CodeEditorPaneFactory` /
/// `RichEditorPaneFactory` (no editor logic re-implemented); the mount wrappers only add the
/// session-context threading + the command/event drains the host-mount needs.
fn install_editor_mounts(map: &mut HashMap<PaneType, Box<dyn PaneFactory>>) -> EditorMountHandles {
    // The session-context cell every mount reads; starts UNbound (empty workspace, no runtime). The shell
    // overwrites it with the active workspace + runtime each frame (sync_editor_session), at which point
    // the mounts thread real session context into the editors (AC-079-2).
    let session: SharedSessionContext = Arc::new(Mutex::new(EditorSessionContext::default()));

    // CODE pane: a small seed snippet so the mounted pane shows a real editor (a fresh shell with no
    // open file). The command channel routes Save/Undo/Redo/OpenCommandPalette to the shell bus.
    let code_panel = Arc::new(CodeEditorPanel::new(CODE_EDITOR_SEED, "rs"));
    let (command_tx, command_rx) = std::sync::mpsc::channel::<CodeEditorHostCommand>();
    let code_documents = Arc::new(CodeEditorDocumentStore::new(
        Arc::clone(&code_panel),
        Arc::clone(&session),
        command_tx,
    ));
    let code_mount = CodeEditorPaneMount::from_document_store(Arc::clone(&code_documents));
    map.insert(PaneType::CodeSymbol, Box::new(code_mount));

    // RICH/Notes pane: starts with an empty note. The outbound
    // event queue carries the editor's drained pending_events to the shell's nav-bus routing (AC-079-5).
    let rich_state = Arc::new(Mutex::new(RichEditorState::blank()));
    let rich_documents = Arc::new(RichEditorDocumentStore::new(Arc::clone(&rich_state)));
    let rich_events = RichPaneEvents::new();
    let rich_mount = RichEditorPaneMount::from_document_store(
        Arc::clone(&rich_documents),
        Arc::clone(&session),
        rich_events.clone(),
        // No specific document open yet on a fresh Notes pane: the wikilink context binds to the
        // workspace root (create/resolve still resolves against the workspace). A future MT that opens a
        // document by tab content_id updates the bound document id.
        String::new(),
    );
    map.insert(PaneType::LoomWikiPage, Box::new(rich_mount));
    let rich_embedded_mount = RichEditorPaneMount::from_document_store(
        Arc::clone(&rich_documents), Arc::clone(&session), rich_events.clone(), String::new(),
    );

    // WP-KERNEL-012 MT-041 REMEDIATION: construct the ONE shared EditorActionRegistry and install it on
    // BOTH mounted editors (code pane instance 0, rich pane instance 0) so the canonical
    // `editor.code.*` / `editor.rich.*` AccessKit action nodes exist in the LIVE app tree — previously
    // `install_editor_action_registry` had zero production callers (kittest-only).
    let editor_action_registry = Arc::new(Mutex::new(
        crate::accessibility::editor_action_registry::EditorActionRegistry::new(),
    ));
    code_documents.install_editor_action_registry(Arc::clone(&editor_action_registry));
    rich_documents.install_editor_action_registry(Arc::clone(&editor_action_registry));

    // WP-KERNEL-012 MT-080 (E11 host-mount, part 2): install the SECONDARY pane factories over their
    // placeholders so the canvas / graph / side panes render LIVE too. The remediation wave hands the
    // rich state through so the outline pane renders over the SAME mounted document.
    let secondary = install_secondary_mounts(map, &rich_documents);

    EditorMountHandles {
        session,
        code_documents,
        rich_documents,
        rich_embedded_mount,
        command_rx,
        rich_events,
        secondary,
        _editor_action_registry: editor_action_registry,
    }
}

/// WP-KERNEL-012 MT-080: build the SECONDARY pane factories (canvas / graph / outgoing-links /
/// relevant-memory / Stage / daily-journal / manual), install them over their `PlaceholderPaneFactory`
/// entries, and return the live handles the shell keeps. Reuses the existing widget structs (no widget
/// logic re-implemented); the mount wrappers only thread the shared palette + collect the per-pane
/// outbound events the shell drains. Each factory is registered over the SAME `PaneType` the pane's
/// `register_*_pane` record uses, so a docked secondary pane renders the real widget instead of a
/// placeholder.
struct AtelierEditorPaneMount {
    modules: Arc<Mutex<HashMap<PaneId, ModuleId>>>,
    canvas: Arc<crate::editor_pane_factories::CanvasBoardPaneMount>,
    atelier: Arc<crate::atelier_panel::AtelierPanelPaneMount>,
}

impl PaneFactory for AtelierEditorPaneMount {
    fn pane_type(&self) -> PaneType {
        PaneType::AtelierEditor
    }

    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext) {
        let module = self
            .modules
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&ctx.record.pane_id)
            .copied();
        if ctx.record.content_id.is_none()
            && matches!(module, Some(ModuleId::Ckc | ModuleId::Ingest))
        {
            self.atelier.render(ui, ctx);
        } else {
            self.canvas.render(ui, ctx);
        }
    }
}

fn install_secondary_mounts(
    map: &mut HashMap<PaneType, Box<dyn PaneFactory>>,
    rich_documents: &Arc<RichEditorDocumentStore>,
) -> SecondaryMountHandles {
    use crate::editor_pane_factories::{
        BlockCollectionPaneMount, CalendarEventPaneMount, CanvasBoardPaneMount,
        DailyJournalPaneMount, DiffMergePaneMount, FolderTreePaneMount,
        GraphViewPaneMount, ManualPaneMount, OutgoingLinksPaneMount, OutlinePaneMount,
        SidebarPaneMount, StagePaneMount, TagsPaneMount,
        WikiPagePaneMount,
    };

    // One shared palette cell, seeded with the default dark palette; the shell overwrites it from the
    // active theme each frame (sync_editor_session) so the widgets track a runtime theme toggle.
    let palette: crate::editor_pane_factories::SharedPalette =
        Arc::new(Mutex::new(HsTheme::Dark.palette()));

    // ── MT-042 REMEDIATION: the ONE shared KnowledgeActionRegistry, installed on every mounted
    // knowledge pane below (canvas / graph / block collections) — previously
    // `install_knowledge_action_registry` had zero production callers (kittest-only).
    let knowledge_registry = Arc::new(Mutex::new(
        crate::accessibility::knowledge_action_registry::KnowledgeActionRegistry::new(),
    ));

    // ── Canvas board (PaneType::AtelierEditor) ───────────────────────────────────────────────────────
    let mut canvas_board = crate::graph::canvas_board::LoomCanvasBoard::new(
        DEFAULT_PROJECT_ID,
        crate::graph::canvas_board::NO_CANVAS_BLOCK_ID,
    );
    // MT-042 REMEDIATION: install the shared knowledge registry on the mounted canvas (previously
    // kittest-only), so the `canvas.*` swarm action nodes exist in the LIVE app tree.
    canvas_board.install_knowledge_action_registry(Arc::clone(&knowledge_registry));
    let canvas = canvas::CanvasHost::new(canvas_board);
    let atelier_side_panel = Arc::new(Mutex::new(AtelierSidePanel::with_client(None)));
    let atelier = Arc::new(crate::atelier_panel::AtelierPanelPaneMount::new(
        Arc::clone(&atelier_side_panel),
        Arc::clone(&canvas.view),
        Arc::clone(&palette),
        Arc::clone(&canvas.events),
    ));
    let atelier_panel = atelier.panel_handle();
    atelier_panel.rebind_client(None);
    let atelier_modules = Arc::new(Mutex::new(HashMap::new()));
    let canvas_mount = Arc::new(CanvasBoardPaneMount::new(
        Arc::clone(&canvas.view),
        Arc::clone(&palette),
        Arc::clone(&canvas.events),
    ));
    map.insert(
        PaneType::AtelierEditor,
        Box::new(AtelierEditorPaneMount {
            modules: Arc::clone(&atelier_modules),
            canvas: Arc::clone(&canvas_mount),
            atelier: Arc::clone(&atelier),
        }),
    );

    // ── Graph view — REMEDIATION: its OWN key (Placeholder "Graph View"), NOT PaneType::KernelDcc.
    // The old KernelDcc registration hijacked quick-switcher WP/MT navigation (the WP:/MT: content id
    // was ignored and an unrelated graph rendered). KernelDcc now falls back to the honest
    // content-aware placeholder; the graph opens via its own `view.graph` operator route.
    let mut gv = crate::graph::graph_view::LoomGraphView::default();
    gv.reset_for_workspace(DEFAULT_PROJECT_ID);
    gv.install_knowledge_action_registry(Arc::clone(&knowledge_registry));
    let graph = graph::GraphHost::new(gv);
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::GRAPH_VIEW_PANE_LABEL,
        ),
        Box::new(GraphViewPaneMount::new(
            Arc::clone(&graph.view),
            Arc::clone(&palette),
            Arc::clone(&graph.events),
        )),
    );

    // ── Outgoing-links side pane — REMEDIATION: its OWN key (Placeholder "Outgoing Links"), NOT
    // PaneType::LoomBlock. The old LoomBlock registration made EVERY loom-block open render the same
    // content-blind links panel; LoomBlock now falls back to the honest content-aware placeholder.
    let outgoing_links = Arc::new(Mutex::new(
        crate::rich_editor::wikilinks::outgoing_links_panel::OutgoingLinksPanel::new(),
    ));
    let outgoing_nav = Arc::new(Mutex::new(Vec::new()));
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::OUTGOING_LINKS_PANE_LABEL,
        ),
        Box::new(OutgoingLinksPaneMount::new(
            Arc::clone(&outgoing_links),
            Arc::clone(&palette),
            Arc::clone(&outgoing_nav),
        )),
    );

    // ── Relevant-memory side pane (PaneType::Placeholder("Relevant Memory")) ─────────────────────────
    let relevant_memory = relevant_memory::RelevantMemoryHost::default();
    let mount = relevant_memory.mount(&palette);
    map.insert(mount.pane_type(), Box::new(mount));

    // ── Stage pane (PaneType::Placeholder("Stage")) ──────────────────────────────────────────────────
    let stage = Arc::new(Mutex::new(StagePane::default()));
    let stage_mount = StagePaneMount { pane: Arc::clone(&stage), palette: Arc::clone(&palette) };
    map.insert(stage_mount.pane_type(), Box::new(stage_mount));

    // ── Daily-journal pane (PaneType::LoomDailyJournal) — MT-019 REMEDIATION: the journal EDITING
    // surface (JournalPanelState + embedded editor + auto-save) folds into this pane host; the shell
    // binds the production store into `journal_slot` once a runtime + workspace are live.
    let calendar = calendar::CalendarHost::default();
    let journal_slot: crate::editor_pane_factories::SharedJournalPanel = Arc::new(Mutex::new(None));
    map.insert(
        PaneType::LoomDailyJournal,
        Box::new(DailyJournalPaneMount::new(
            Arc::clone(&calendar.day),
            Arc::clone(&palette),
            Arc::clone(&calendar.events),
            Arc::clone(&journal_slot),
        )),
    );
    map.insert(
        PaneType::CalendarEvent,
        Box::new(CalendarEventPaneMount::new(
            Arc::clone(&calendar.day),
            Arc::clone(&palette),
            Arc::clone(&calendar.events),
        )),
    );

    // ── User-manual pane (PaneType::UserManual) ──────────────────────────────────────────────────────
    let mut manual_registry = crate::manual_pane::ManualRegistry::new();
    manual_registry.register_section(crate::manual_content_editors::editors_manual_section());
    let manual_registry = Arc::new(manual_registry);
    let manual_state = Arc::new(Mutex::new(crate::manual_pane::ManualPaneState::default()));
    map.insert(
        PaneType::UserManual,
        Box::new(ManualPaneMount::new(
            Arc::clone(&manual_registry),
            Arc::clone(&manual_state),
            Arc::clone(&palette),
        )),
    );

    // ═══ WP-KERNEL-012 E11 remediation wave (lane W1): mount the previously ORPHANED side panes ═══════

    // ── MT-023: Tags panel + tag hub (Placeholder "Tags") ────────────────────────────────────────────
    let tags = tags::TagsHost::default();
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::TAGS_PANE_LABEL,
        ),
        Box::new(TagsPaneMount::new(Arc::clone(&tags.page), Arc::clone(&palette))),
    );

    // ── MT-024: Sidebar (Placeholder "Sidebar") ──────────────────────────────────────────────────────
    let sidebar = sidebar::SidebarHost::default();
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::SIDEBAR_PANE_LABEL,
        ),
        Box::new(SidebarPaneMount::new(Arc::clone(&sidebar.page), Arc::clone(&palette))),
    );

    // ── MT-027: Block collections (Placeholder "Block Collections") ─────────────────────────────────
    let mut collection = crate::graph::block_collection_view::BlockCollectionView::new();
    collection.install_knowledge_action_registry(Arc::clone(&knowledge_registry));
    let collection = collections::CollectionHost::new(collection);
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::BLOCK_COLLECTIONS_PANE_LABEL,
        ),
        Box::new(BlockCollectionPaneMount::new(Arc::clone(&collection.page), Arc::clone(&palette))),
    );

    // ── MT-056: Outline pane (Placeholder "Outline") over the SAME mounted rich state ───────────────
    let outline_panel = Arc::new(Mutex::new(
        crate::rich_editor::outline_panel::OutlinePanel::new(),
    ));
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::OUTLINE_PANE_LABEL,
        ),
        Box::new(OutlinePaneMount::from_document_store(
            Arc::clone(&outline_panel),
            Arc::clone(rich_documents),
        )),
    );

    // ── MT-025/059: Wiki-projection page pane (Placeholder "Wiki Page") ──────────────────────────────
    let wiki = wiki::WikiHost::default();
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::WIKI_PAGE_PANE_LABEL,
        ),
        Box::new(WikiPagePaneMount::new(Arc::clone(&wiki.pages), Arc::clone(&palette))),
    );

    // ── MT-022: Folders (Placeholder "Folders") ──────────────────────────────────────────────────────
    let folders = folders::FoldersHost::default();
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::FOLDER_TREE_PANE_LABEL,
        ),
        Box::new(FolderTreePaneMount::new(Arc::clone(&folders.page), Arc::clone(&palette))),
    );

    // ── MT-009: Diff/merge pane (Placeholder "Diff Merge" — no CodeSymbol collision) ─────────────────
    let diff_slot = Arc::new(Mutex::new(None));
    map.insert(
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::DIFF_MERGE_PANE_LABEL,
        ),
        Box::new(DiffMergePaneMount::new(
            Arc::clone(&diff_slot),
            Arc::clone(&palette),
        )),
    );

    // ── MT-036: Flight-recorder pane (the REAL PaneType::FlightRecorder key — the existing
    // `flightrecorder.open` palette command + RUN menu entry now render the real pane) ────────────────
    let flight_recorder = flight_recorder::FlightRecorderHost::default();
    map.insert(PaneType::FlightRecorder, Box::new(flight_recorder.mount(&palette)));

    SecondaryMountHandles {
        palette,
        canvas,
        atelier_side_panel,
        atelier_panel,
        atelier_modules,
        atelier_client_bound: std::sync::atomic::AtomicBool::new(false),
        graph,
        outgoing_links,
        outgoing_nav,
        relevant_memory,
        stage,
        calendar,
        manual_state,
        tags,
        sidebar,
        collection,
        outline_panel,
        wiki,
        folders,
        diff_slot,
        flight_recorder,
        journal_slot,
        _knowledge_registry: knowledge_registry,
    }
}

/// WP-KERNEL-012 MT-079: the seed snippet a freshly mounted code pane shows before a file is opened.
const CODE_EDITOR_SEED: &str = "\
// Handshake native code editor (VS Code parity).
fn main() {
    let greeting = \"hello\";
    println!(\"{greeting}\");
}";

/// Build a seeded registry from the default panes.
fn seeded_registry() -> PaneRegistry {
    let mut reg = PaneRegistry::new();
    for record in default_panes() {
        reg.insert(record);
    }
    reg
}

/// Seed one tab bar per default pane (MT-007). Each pane opens with a single tab matching its seed
/// `PaneType`, so a fresh work surface shows a coherent "one tab per pane" state that the operator or
/// an agent can then add/close/reorder/pin. Mirrors the registry's `default_panes` shape so the two
/// stay aligned (the live-tree test asserts each seeded pane has a tab bar).
fn default_tab_bar_states() -> HashMap<PaneId, TabBarState> {
    default_panes()
        .into_iter()
        .map(|record| {
            let tabs = vec![TabState::new(record.pane_type.clone())];
            let bar = TabBarState::new(record.pane_id.clone(), tabs);
            (record.pane_id.clone(), bar)
        })
        .collect()
}

/// MT-021 status-bar `open_panel` mapping: the human-readable name of the panel a status-bar segment's
/// "Open …" item opens. Returns `None` for a segment with no related panel (its `open_panel` item is
/// then disabled + disclosed). The contract's lookup names ("System Status" for health, "Source
/// Control" for branch); WP-011 has NO `PaneType::SystemStatus`, so the HEALTH segment maps to the REAL
/// `Problems` pane (the system-status/diagnostics surface that exists) and the name is "Problems" so
/// the menu label matches the pane actually opened. The BRANCH segment maps to the real `SourceControl`
/// pane exactly as the contract intends. This keeps the menu honest (no fake "System Status" pane).
fn statusbar_related_panel_name(segment_id: &str) -> Option<String> {
    statusbar_related_pane_type(segment_id).map(|pt| pt.label())
}

/// MT-021 status-bar `open_panel` mapping: the REAL `PaneType` a status-bar segment's "Open …" item
/// opens. `None` disables `open_panel`. See [`statusbar_related_panel_name`] for the SystemStatus
/// deviation rationale.
fn statusbar_related_pane_type(segment_id: &str) -> Option<PaneType> {
    match segment_id {
        // health → Problems (no PaneType::SystemStatus exists in WP-011; Problems is the real
        // system-status/diagnostics surface — disclosed deviation).
        "health" => Some(PaneType::Problems),
        // branch → SourceControl (exactly the contract's mapping; SourceControl is a real PaneType).
        "branch" => Some(PaneType::SourceControl),
        _ => None,
    }
}

/// Today's date in `YYYY-MM-DD` (UTC), for the MT-023 Agenda daily-journal fetch
/// (`PUT /loom/journals/{today}`). Computed from `SystemTime` without a chrono dependency (this crate
/// has none — adding one for a single date format would be unnecessary) via the well-known days→civil
/// algorithm (Howard Hinnant, public domain). The journal endpoint validates `%Y-%m-%d` exactly, so the
/// format is zero-padded. UTC is the right basis: the daily-journal block is keyed by a calendar date,
/// and the backend's `open_daily_journal` likewise works in calendar-date terms.
fn today_utc_ymd() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Convert a count of days since the Unix epoch (1970-01-01) into a `(year, month, day)` civil date.
/// Howard Hinnant's `civil_from_days` algorithm (public domain), valid for the full proleptic Gregorian
/// range; here only ever called with present-day positive day counts.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The viewport the MCP snapshot capture pass falls back to when no live window viewport exists yet
/// (WP-KERNEL-012 MT-121).
///
/// This is the shell's OWN declared default window size — the same `with_inner_size([1280.0, 800.0])`
/// the real window opens at in `main.rs` — so a headless or pre-first-frame capture still publishes
/// geometry for a window shape Handshake actually ships, and the snapshot marks it
/// [`crate::accessibility::ViewportSource::DeclaredFallback`] so no reader mistakes it for a
/// measurement of a live window.
pub const SNAPSHOT_FALLBACK_VIEWPORT: egui::Vec2 = egui::vec2(1280.0, 800.0);

/// Side length of egui's synthetic "nobody told me the window size" viewport
/// (`egui-0.33.3/src/input_state/mod.rs:368`: `Rect::from_min_size(Default::default(), vec2(10_000.0,
/// 10_000.0))`). Recognised so the snapshot path can refuse to publish it as if it were a real window.
const EGUI_UNSIZED_VIEWPORT_SIDE: f32 = 10_000.0;

/// Smallest viewport side the capture pass will accept from a live context. Below this a "live"
/// viewport is a degenerate/zero-sized rect (a context that has not laid out), not a window.
const MIN_SNAPSHOT_VIEWPORT_SIDE: f32 = 1.0;

/// True when `rect` IS egui's unsized default viewport, which must never be published as real geometry.
fn is_egui_unsized_viewport(rect: egui::Rect) -> bool {
    rect.min == egui::Pos2::ZERO
        && (rect.width() - EGUI_UNSIZED_VIEWPORT_SIDE).abs() < f32::EPSILON
        && (rect.height() - EGUI_UNSIZED_VIEWPORT_SIDE).abs() < f32::EPSILON
}

/// Bundled Inter font bytes, embedded at compile time (MT-004). Gated behind `bundled-fonts`
/// (ON by default from MT-004). When the feature is OFF, font loading is skipped and eframe's
/// default fonts are used — never a panic (RISK-6 / CONTROL-6). build.rs fails fast with a clear
/// message if the asset is missing while the feature is enabled.
#[cfg(feature = "bundled-fonts")]
const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
#[cfg(feature = "bundled-fonts")]
const INTER_BOLD: &[u8] = include_bytes!("../assets/fonts/Inter-Bold.ttf");

/// AccessKit/egui font family name for the bold Inter face. A named family (rather than replacing
/// the Proportional default) so callers can opt into bold text via `FontFamily::Name("Inter-Bold")`
/// without changing the default proportional rendering.
#[cfg(feature = "bundled-fonts")]
pub const INTER_BOLD_FAMILY: &str = "Inter-Bold";

// ── WP-KERNEL-012 MT-075: Unicode font fallback chain (CJK + symbols + emoji) ─────────────────────
//
// ROOT CAUSE this MT fixes: before MT-075, `install_fonts` registered ONLY Inter (Latin + Cyrillic +
// Greek). egui's `FontDefinitions::default()` ships no CJK and only partial symbol coverage, so any
// Han / Kana / Hangul codepoint rendered as the tofu/notdef box. egui resolves a glyph by walking the
// family's `Vec<String>` fallback list IN ORDER and using the FIRST font that has the glyph, so the
// fix is to APPEND broad-coverage faces AFTER Inter (Inter stays index-0 / first, so the Latin look is
// byte-for-byte unchanged — MC-1 / RISK-2 / AC1).
//
// CJK-SOURCE DECISION (bundle, not OS-load — AC7 / PROOF4): the MT contract preferred (a/b) bundling a
// deterministic, portable Noto Sans CJK weight IF fetchable, over (c) OS-loading the Windows fonts.
// The fonts WERE fetchable (Google Noto, SIL OFL 1.1), so they are bundled under assets/fonts/ via
// `include_bytes!`. Bundling is chosen over OS-load because it is DETERMINISTIC and DISK-AGNOSTIC
// (GLOBAL-PORTABILITY): the binary renders identical glyphs on any machine with no dependency on the
// host having a CJK font installed, and there is no `std::fs` font read that could fail/panic.
//
// FONT SET + WHY (verified per-glyph with fontTools against the AC2/AC4/AC5 codepoints):
//   - Noto Sans SC (Simplified Chinese): supplies Han ideographs (中文, 日本語 kanji) + Hiragana/Katakana
//     + CJK box-drawing (│ ─ ┌, which Inter LACKS) with region-correct Simplified Han glyph shapes.
//   - Noto Sans KR (Korean): supplies Hangul (한국어), which neither Inter nor the SC subset cover.
//     Ordered AFTER SC so Han/Kana resolve to the region-correct SC face first; KR only catches Hangul.
//   - Noto Sans Symbols 2: a broad-Unicode symbol backstop for symbol/dingbat codepoints beyond Inter's
//     set (e.g. ✗ U+2717, geometric/technical symbols) — AC5.
//   - Noto Sans Math: broad math-symbol backstop (Inter + SC already cover ∑ ∫ ∞ →; Math is the
//     extended-coverage fallback so uncommon math operators never tofu) — AC5.
//   - Emoji (😀): supplied by egui's DEFAULT `NotoEmoji` face, which `FontDefinitions::default()`
//     already appends to every family — we RETAIN it (do not clear the defaults) so emoji still render.
//
// SIZE DELTA (RISK-1 / MC-4 / PROOF4): the four bundled Noto faces add ~14 MB to the binary
// (SC 8.3 MB, KR 4.6 MB, Symbols2 0.66 MB, Math 0.97 MB). This is the documented cost of deterministic
// CJK coverage; egui builds glyph atlases lazily (on first use), so startup is unaffected and only the
// first frame that paints a given script pays a one-time atlas-build cost. A regional subset (SC+KR
// rather than the ~16 MB+ pan-CJK OTC) is used per the contract's "do not stack the whole OTC" note.
#[cfg(feature = "bundled-fonts")]
const NOTO_SANS_SC: &[u8] = include_bytes!("../assets/fonts/NotoSansSC-Regular.otf");
#[cfg(feature = "bundled-fonts")]
const NOTO_SANS_KR: &[u8] = include_bytes!("../assets/fonts/NotoSansKR-Regular.otf");
#[cfg(feature = "bundled-fonts")]
const NOTO_SANS_SYMBOLS2: &[u8] = include_bytes!("../assets/fonts/NotoSansSymbols2-Regular.ttf");
#[cfg(feature = "bundled-fonts")]
const NOTO_SANS_MATH: &[u8] = include_bytes!("../assets/fonts/NotoSansMath-Regular.ttf");

// ── WP-KERNEL-012 MT-078 (E13): RTL + complex-script GLYPH coverage (Hebrew / Arabic / Devanagari) ──
//
// ROOT CAUSE this MT extends (KERNEL_BUILDER gate 2026-06-26): MT-075 bundled CJK + symbol + math faces
// but NO Hebrew / Arabic / Devanagari, so the Tier-1 RTL/bidi deliverable (a right-aligned Hebrew or
// Arabic paragraph) would render as tofu — the bidi REORDER would be invisible because there are no
// glyphs to reorder. MT-078 APPENDS three more Noto faces AFTER the MT-075 fallback chain (Inter stays
// index-0; the CJK faces keep their order), so:
//   - Noto Sans Hebrew supplies Hebrew (שלום עולם) — the HONEST RTL proof case (Hebrew is NON-JOINING, so
//     it needs NO cursive shaping; egui renders its glyphs correctly once they are in the chain, and the
//     bidi reorder + right-align makes a Hebrew paragraph correct end-to-end). This is the AC1/AC4 face.
//   - Noto Sans Arabic supplies Arabic (العربية) glyphs. IMPORTANT (the Tier-3 honesty boundary): this
//     face carries GSUB/GPOS cursive-joining tables, but egui/epaint does NOT execute them, so Arabic
//     renders in ISOLATED letter forms (disconnected), NOT cursive-joined. That is the documented
//     typed-limitation (AC5 / PROOF3 / RISK-1): the glyphs are PRESENT (not tofu) but unshaped, and the
//     editor surfaces a VISIBLE "Arabic cursive shaping limited" note — never silently-broken Arabic.
//   - Noto Sans Devanagari supplies Indic (नमस्ते) glyphs; same Tier-3 caveat (Indic reordering/conjuncts
//     need a shaping engine egui lacks), so it is glyph-coverage only with the same typed limitation.
//
// APPEND-ONLY (MC-3 / RISK-2 / AC6): these faces go at the END of FALLBACK_FACE_ORDER, after the CJK
// faces, so Latin still resolves to Inter (index-0) and CJK still resolves to SC/KR first — no regression
// to MT-075/077. SIL OFL 1.1 (see assets/fonts/NotoSans-OFL.txt); bundled via include_bytes! (DETERMINISTIC
// + DISK-AGNOSTIC, no OS-font dependency, no std::fs panic path — same decision as MT-075). The three faces
// are hinted-TTF subsets (~0.03 MB Hebrew, ~0.23 MB Arabic, ~0.24 MB Devanagari ≈ 0.5 MB total) — far
// smaller than the CJK faces, so the binary-size delta is negligible.
#[cfg(feature = "bundled-fonts")]
const NOTO_SANS_HEBREW: &[u8] = include_bytes!("../assets/fonts/NotoSansHebrew-Regular.ttf");
#[cfg(feature = "bundled-fonts")]
const NOTO_SANS_ARABIC: &[u8] = include_bytes!("../assets/fonts/NotoSansArabic-Regular.ttf");
#[cfg(feature = "bundled-fonts")]
const NOTO_SANS_DEVANAGARI: &[u8] =
    include_bytes!("../assets/fonts/NotoSansDevanagari-Regular.ttf");

/// egui `font_data` key for the primary proportional face (Inter). Always index-0 / first in the
/// Proportional fallback vec (MC-1 / AC1); it is not in the Monospace family.
pub const FONT_KEY_INTER: &str = "Inter";
/// egui `font_data` key for the Simplified-Chinese CJK face (Han + Kana + box-drawing).
pub const FONT_KEY_NOTO_SC: &str = "NotoSansSC";
/// egui `font_data` key for the Korean CJK face (Hangul; Han fallback after SC).
pub const FONT_KEY_NOTO_KR: &str = "NotoSansKR";
/// egui `font_data` key for the broad-Unicode symbol backstop face.
pub const FONT_KEY_NOTO_SYMBOLS2: &str = "NotoSansSymbols2";
/// egui `font_data` key for the broad math-symbol backstop face.
pub const FONT_KEY_NOTO_MATH: &str = "NotoSansMath";
/// egui `font_data` key for the Hebrew face (MT-078 RTL — the non-joining honest RTL proof case).
pub const FONT_KEY_NOTO_HEBREW: &str = "NotoSansHebrew";
/// egui `font_data` key for the Arabic face (MT-078 — glyphs present, but egui does NOT cursive-shape
/// them; see the typed limitation in `text_intl::bidi`).
pub const FONT_KEY_NOTO_ARABIC: &str = "NotoSansArabic";
/// egui `font_data` key for the Devanagari/Indic face (MT-078 — same unshaped Tier-3 caveat as Arabic).
pub const FONT_KEY_NOTO_DEVANAGARI: &str = "NotoSansDevanagari";

/// The Unicode-coverage fallback faces appended (in this exact order) AFTER the first face of BOTH the
/// Proportional (Inter) and Monospace (Hack) families. Neither first face is in this list, so each
/// always wins for Latin/Cyrillic/Greek in its family (RISK-2). Emoji is NOT listed here because egui's `FontDefinitions::default()` already appends its
/// `NotoEmoji` face to every family and we retain those defaults.
///
/// MT-078 APPENDS the three RTL/complex-script faces (Hebrew, Arabic, Devanagari) at the END of this
/// list, after the CJK + symbol + math faces, so Latin (Inter index-0) and CJK (SC/KR first) ordering
/// is byte-for-byte unchanged (MC-3 / RISK-2 / AC6) and a Hebrew/Arabic/Indic codepoint resolves to its
/// real glyph instead of tofu (AC1). The MT-078 RTL faces only ADD glyph coverage — the bidi REORDER +
/// right-align happens in `text_intl::bidi`, and Arabic/Indic cursive SHAPING is the typed limitation
/// (egui does not run GSUB/GPOS), never silently-broken text.
pub const FALLBACK_FACE_ORDER: [&str; 7] = [
    FONT_KEY_NOTO_SC,
    FONT_KEY_NOTO_KR,
    FONT_KEY_NOTO_SYMBOLS2,
    FONT_KEY_NOTO_MATH,
    FONT_KEY_NOTO_HEBREW,
    FONT_KEY_NOTO_ARABIC,
    FONT_KEY_NOTO_DEVANAGARI,
];

impl HandshakeApp {
    fn runtime(&self) -> &tokio::runtime::Runtime {
        self.rt
            .as_ref()
            .expect("HandshakeApp runtime is present until bounded Drop teardown")
    }

    /// The runtime of the app, or its own when it was started without one.
    fn any_runtime(&self) -> tokio::runtime::Handle {
        self.runtime_handle.clone().unwrap_or_else(|| self.runtime().handle().clone())
    }

    pub fn try_install_kumihimo(&mut self, cc: &eframe::CreationContext<'_>)
        -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let render = cc.wgpu_render_state.as_ref()
            .ok_or_else(||std::io::Error::other("Kumihimo requires the native WGPU renderer"))?;
        kumihimo_egui::native::NativeBackend::Vulkan.validate_actual(render.adapter.get_info().backend)?;
        self.kumihimo_host = Some(crate::kumihimo::install(&cc.egui_ctx).map_err(std::io::Error::other)?);
        Ok(())
    }

    fn kumihimo_scope(&self,project:&str)->Result<String,serde_json::Error> {
        let account=self.local_account.context();
        serde_json::to_string(&(&self.rich_doc_base_url,project,
            account.map(|account|(&account.account_id,&account.principal_id,&account.session_id,&account.access_space_id,account.is_active()))))
    }

    fn prepare_kumihimo(&mut self, ctx: &egui::Context) {
        let owner = match self.kumihimo_host.clone().map(Ok).unwrap_or_else(||crate::kumihimo::owner(ctx)) {
            Ok(owner)=>owner,
            Err(error)=>{ tracing::error!(%error,"Kumihimo host initialization failed"); return; }
        };
        crate::kumihimo::bind_context_owner(ctx,owner.clone());
        let scope=self.kumihimo_scope(&self.active_project_id);
        match scope {
            Ok(scope)=>if let Err(error)=owner.lock().unwrap_or_else(|error|error.into_inner()).rebind_scope(scope) {
                tracing::error!(%error,"Kumihimo owner transition failed");
            },
            Err(error)=>tracing::error!(%error,"Kumihimo owner scope could not be encoded"),
        }
        self.kumihimo_host=Some(owner);
    }

    fn shutdown_kumihimo(&mut self) {
        if let Some(owner)=self.kumihimo_host.take() {
            let cleanup=owner.lock().unwrap_or_else(|error|error.into_inner()).shutdown();
            tracing::info!(controller_retired=cleanup.controller_retired,
                logical_window_bindings_retired=cleanup.logical_window_bindings_retired,
                view_bindings_retired=cleanup.view_bindings_retired,
                native_window_slots=?cleanup.native_window_slots,
                sdk_capture_registry_entries=?cleanup.sdk_capture_registry_entries,
                os_windows_destroyed=?cleanup.os_windows_destroyed,"Kumihimo host cleanup observation");
        }
    }

    pub fn new_with_prestarted_mcp(
        cc: &eframe::CreationContext<'_>,
        provenance: Option<crate::internal_diagnostics::AdoptedDiagnosticProvenance>,
        startup: NativeMcpStartup,
    ) -> Self {
        Self::new_with_startup(cc, provenance, startup)
    }

    fn new_with_startup(
        cc: &eframe::CreationContext<'_>,
        provenance: Option<crate::internal_diagnostics::AdoptedDiagnosticProvenance>,
        mut startup: NativeMcpStartup,
    ) -> Self {
        Self::install_fonts(&cc.egui_ctx);
        let diag_session = crate::diagnostics::take_preinstalled_diag_session();
        crate::diagnostics::start_global_operation_watchdog();
        let gpu_info = crate::diagnostics::GpuInfo::capture(cc);
        let mut app = Self::fresh_production_shell_with_mcp(
            startup.take_runtime(),
            diag_session,
            gpu_info,
            backend_client::BACKEND_BASE_URL,
            startup.state(),
        );
        app.mcp_server = startup.take_server();
        app.diagnostic_provenance = provenance;
        app.bind_mcp_diagnostic_owner();
        Self::record_startup_marker();
        app
    }

    fn fresh_production_shell(
        rt: tokio::runtime::Runtime,
        diag_session: Option<crate::diagnostics::DiagSession>,
        gpu_info: Option<crate::diagnostics::GpuInfo>,
        backend_base: &str,
    ) -> Self {
        Self::fresh_production_shell_with_mcp(
            rt, diag_session, gpu_info, backend_base, McpStartupState::new(),
        )
    }

    fn fresh_production_shell_with_mcp(
        rt: tokio::runtime::Runtime,
        diag_session: Option<crate::diagnostics::DiagSession>,
        gpu_info: Option<crate::diagnostics::GpuInfo>,
        backend_base: &str,
        mcp: McpStartupState,
    ) -> Self {
        // Clone the runtime handle BEFORE moving `rt` into the struct, so the left-rail project tree can
        // spawn its async document/canvas loads on the same multi-thread runtime (MT-014).
        let rt_handle = rt.handle().clone();
        // MT-014 FIX-B: the in-process shell event bus, constructed once at app construction (the
        // "subscribe at app/LeftRail construction" control). Drained each frame in `ui()`.
        let (event_bus_tx, event_bus_rx) = new_shell_event_bus();
        // MT-028 + MT-029: install the CONCRETE LoomSearchV2 + FindInFiles pane factories over their
        // placeholders so opening the "Loom Search" / "Find in Files" panes renders the REAL panels,
        // wired to the verified search/save/bookmark routes.
        let problems = problems_view::Problems::default();
        let (
            factories,
            loom_search_v2_shared,
            find_in_files_shared,
            find_in_files_state,
            runtime_chat_panel,
            editor_mounts,
        ) = build_factories_with_loom_search_v2(&problems, rt_handle.clone(), HsTheme::Dark.palette());
        // MT-066 REMEDIATION: the bottom Stage panel and the dockable Stage pane share ONE StagePane.
        let stage_pane_shared = Arc::clone(&editor_mounts.secondary.stage);
        let atelier_side_panel_shared = Arc::clone(&editor_mounts.secondary.atelier_side_panel);
        Self {
            rt: Some(rt),
            background_runtime_shutdown_timeout: BACKGROUND_RUNTIME_SHUTDOWN_TIMEOUT,
            diag_session,
            // WP-KERNEL-012 MT-094: the Palmistry watcher is launched by `main()` BEFORE the event loop
            // (NOT here in `new`) so the kittest suite never spawns a child; `main()`'s eframe closure
            // installs the handle via `set_palmistry_handle` after constructing the app.
            palmistry: None,
            diagnostic_provenance: None,
            // MT-084: the UI-thread heartbeat counter starts at 0 (first frame publishes 1) and the
            // monotonic clock starts now (process start), so the heartbeat timestamp is elapsed-since-
            // construction nanos — strictly increasing, never affected by a wall-clock change.
            frame_counter: 0,
            heartbeat_clock: std::time::Instant::now(),
            // MT-085: the per-frame frame-time tracker starts empty (all-zero stats) and is fed the
            // WORK time of `self.ui(ctx)` once per frame; no synthetic test work in production.
            frame_timer: crate::diagnostics::FrameTimer::new(),
            // MT-086: the per-process CPU%/RSS sampler (current pid only) ticked at a bounded ~1s cadence
            // in `update`, and the GPU identity captured once above from cc.wgpu_render_state.
            resource_sampler: crate::diagnostics::ResourceSampler::new(),
            gpu_info,
            // Desktop default mirrors the React app's dark default.
            current_theme: HsTheme::Dark,
            last_applied_theme: None,
            pane_registry: Arc::new(Mutex::new(seeded_registry())),
            factories,
            loom_search_v2_shared,
            find_in_files_shared,
            find_in_files_state,
            shared_find: Default::default(),
            runtime_chat_panel,
            editor_mounts,
            local_account: crate::local_account::AccountUi::default(),
            account_has_private_state: false,
            rich_doc_base_url: backend_client::BACKEND_BASE_URL.to_owned(),
            native_editor_participant_actor_id:
                crate::event_emitter::new_native_editor_host_actor_id(),
            rich_doc_load_cell: Arc::new(Mutex::new(VecDeque::new())),
            note_loads: notes::Notes::default(),
            pending_note_references: HashMap::new(),
            pending_dirty_code_tab_close: None,
            new_notes: Default::default(),
            code_files: Default::default(),
            code_opening: code_opening::CodeOpening::new(CodeNavClient::production()),
            code_saves: Default::default(),
            problems,
            layout_restore: Default::default(),
            pending_tab_close_batch: VecDeque::new(),
            last_editor_command: None,
            deferred_code_commands: VecDeque::new(),
            language_host: None,
            kumihimo_host: None,
            split_weights: SplitWeights::WORK_SURFACE_START,
            active_pane: None,
            tab_bar_states: default_tab_bar_states(),
            popout_manager: PopOutManager::new(),
            popout_argus_epochs: HashMap::new(),
            pop_out_request: None,
            active_project_id: DEFAULT_PROJECT_ID.to_owned(),
            workspaces: Default::default(),
            backend: backend_watch::BackendWatch::new(backend_base),
            layout: layout_saving::LayoutHost::new(LayoutBackend::new(backend_client::BACKEND_BASE_URL, LAYOUT_SCHEMA_ID, None)),
            // MT-088: captured lazily on the first frame (top of `ui`); used by off-thread backend
            // workers to wake the UI exactly once on completion (event-driven, not a per-frame poll).
            frame_ctx: None,
            monitor_extent: DEFAULT_MONITOR_EXTENT,
            browser_import: Default::default(),
            workspace_root_dialog: None,
            // The default seed pane (`pane-a`) is still the MAIN module target, so the switcher starts on MAIN.
            module_switcher: ModuleSwitcher::new(ModuleId::Main),
            left_rail: LeftRail::new(),
            left_rail_open: true,
            bottom_drawer_open: false,
            runtime_handle: Some(rt_handle.clone()),
            event_bus_rx,
            event_bus_tx,
            command_palette_open: false,
            command_palette_open_count: 0,
            quick_switcher: Default::default(),
            quick_switcher_nav_status: None,
            nav_pending_label: None,
            pending_backlink_open_retry: VecDeque::new(),
            settings_open: false,
            settings_pages: Default::default(),
            engine_profiles: Default::default(),
            operator_chat_inventory_refresh: None,
            waiting_items: crate::waiting_items::WaitingItems::default(),
            session_limit: session_limit::SessionLimitHost::default(),
            cloud: cloud_access::CloudAccessHost::default(),
            settings_detached: false,
            settings_detached_context: None,
            settings_detached_exit_pending: None,
            settings_effect_context: None,

            settings_diagnostics_force_open: false,
            settings_open_count: 0,
            settings_snapshot_query: String::new(),
            settings: settings_saving::SettingsHost::new(SettingsBackend::new(backend_client::BACKEND_BASE_URL, None)),
            launch_pages: None,
            worksurface_inspector_last_dump: None,
            worksurface_inspector_pending: None,
            pending_theme_change: None,
            about_open: false,
            reset_layout_pending: None,
            rename: rename::RenameHost::default(),
            memory_proposals: memory_proposals::MemoryProposalsHost::default(),
            last_editor_memory_context: None,
            last_editor_document_by_pane: HashMap::new(),
            terminal_launch_status: None,
            model_launch: model_launch::ModelLaunchHost::default(),
            statusbar_hidden: std::collections::HashSet::new(),
            // MT-022: the rail emits a RailQuery intent into this lock-guarded slot (AC-022-9). It makes
            // NO backend call; a downstream search-results consumer reads the slot and executes the search.
            search_rail_query: Arc::new(Mutex::new(None)),
            handpick_header: crate::search_rail::HandpickHost::default(),
            drawer: drawer::DrawerHost::default(),
            mcp_server: None,
            mcp_durability: mcp.durability,
            mcp_durability_generation: 0,
            mcp_action_channel: mcp.channel,
            mcp_snapshot: mcp.snapshot,
            mcp_windows: mcp.windows,
            mcp_open_top_menu: None,
            mcp_open_top_menu_state: None,
            mcp_open_document_formatter: None,
            mcp_atelier_menu_open: false,
            observed: Default::default(),
            mcp_token: mcp.token,
            capturing_snapshot: false,
            ime_allowed_sent: false,
            // The docked panel and right-edge drag source share one account-bound state.
            atelier_side_panel: atelier_side_panel_shared,
            atelier_panel_open: false,
            stage_pane: stage_pane_shared,
            stage: Default::default(),
            event_emitter_bound_ws: None,
            native_editor_error_ring: crate::event_emitter::ErrorRing::new(),
            undo_history_open: false,
            outgoing_links_raw: Vec::new(),
            outgoing_links_index_watermark: None,
        }
    }

    /// WP-KERNEL-012 MT-082/MT-094: create the MT-081 shared-memory ring for a fresh session and install
    /// its writer onto the process-global diagnostics recorder. Returns the [`DiagSession`](crate::
    /// diagnostics::DiagSession) (session id + ring backing-file path), or `None` on a graceful failure.
    /// Exposed (pub) so `main()` (MT-094) can create + install the ring BEFORE `eframe::run_native` and
    /// launch Palmistry against it; the in-process [`install_diagnostics_ring`](Self::install_diagnostics_ring)
    /// reuses that result via the preinstalled-session slot rather than creating a second ring.
    pub fn create_and_install_diag_ring() -> Option<crate::diagnostics::DiagSession> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let ring_path = handshake_diag_ring::default_backing_path(&session_id);
        match handshake_diag_ring::DiagRingWriter::create(
            &ring_path,
            handshake_diag_ring::DEFAULT_CAPACITY,
        ) {
            Ok(writer) => {
                if crate::diagnostics::install(writer) {
                    tracing::info!(
                        session_id = %session_id,
                        ring_path = %ring_path.display(),
                        "internal_diagnostics ring installed (Tier 2 -> Palmistry visible)"
                    );
                    Some(crate::diagnostics::DiagSession {
                        session_id,
                        ring_path,
                    })
                } else {
                    // The global recorder was already initialized (e.g. an early `record()` before this
                    // install). The ring writer cannot be retrofitted; degrade to in-process-only.
                    tracing::warn!(
                        "internal_diagnostics ring writer could not be installed (recorder already \
                         initialized); diagnostics are in-process-only this session"
                    );
                    None
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    ring_path = %ring_path.display(),
                    "internal_diagnostics ring creation failed; diagnostics are in-process-only this \
                     session (graceful degradation)"
                );
                None
            }
        }
    }

    /// WP-KERNEL-012 MT-082: record the single live startup marker (a [`DiagEventCode::PaneMounted`]
    /// `Start` event) through the OPEN `record()` API. Called once at the end of [`HandshakeApp::new`];
    /// this is the live consumer that proves the diagnostics pipe is wired in the shipped binary.
    fn record_startup_marker() {
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        crate::diagnostics::record_with(
            handshake_diag_ring::DiagEventCode::PaneMounted,
            handshake_diag_ring::DiagPhase::Start,
            handshake_diag_ring::DiagSeverity::Info,
            /* thread_id    */ 0,
            /* sequence_id  */ 0,
            /* counter_a    */ 0,
            /* counter_b    */ 0,
            /* metric_micros*/ 0,
            now_nanos,
        );
    }

    /// WP-KERNEL-012 MT-082: the per-session diagnostic identity (session id + MT-081 ring backing-file
    /// path) for this shell, or `None` if no ring was created (headless/test shell or ring-creation
    /// failure). MT-094 reads this to launch `palmistry.exe` against the SAME ring.
    pub fn diag_session(&self) -> Option<&crate::diagnostics::DiagSession> {
        self.diag_session.as_ref()
    }

    /// WP-KERNEL-012 MT-094: install the [`PalmistryHandle`](crate::diagnostics::PalmistryHandle) the
    /// `main()` launch path produced (the watcher `main()` spawned BEFORE the event loop). Called once
    /// by `main()`'s eframe creation closure AFTER constructing the app, so the running shell owns the
    /// handle and a clean exit ([`eframe::App::on_exit`]) sends the explicit `Shutdown` to the watcher.
    pub fn set_palmistry_handle(&mut self, handle: crate::diagnostics::PalmistryHandle) {
        self.palmistry = Some(handle);
        self.bind_mcp_diagnostic_owner();
    }

    fn bind_mcp_diagnostic_owner(&self) {
        let (Some(server), Some(session), Some(watcher)) = (
            self.mcp_server.as_ref(), self.diag_session.as_ref(), self.palmistry.as_ref(),
        ) else {
            return;
        };
        if let Err(error) = server.bind_diagnostic_owner(session, watcher) {
            tracing::warn!(%error, "MCP diagnostic owner association unavailable");
        }
    }

    /// WP-KERNEL-012 MT-084: bump the UI-thread heartbeat ONE step and publish it into the MT-081 ring
    /// heartbeat slot. Called at the TOP of every [`eframe::App::update`] frame on the UI thread.
    ///
    /// Increments [`frame_counter`](Self::frame_counter) and reads the MONOTONIC process-start clock
    /// (`Instant::elapsed`, in nanos), then forwards both to the wait-free, allocation-free
    /// [`crate::diagnostics::heartbeat`] (a single seqlock store of two integers into the ring header).
    /// No record-buffer lock, no `format!`, no heap allocation on this path (AC-004-3). A silent no-op
    /// on the ring side when no writer is installed, so the headless/test shell runs normally (AC-004-5).
    ///
    /// The timestamp is monotonic nanos elapsed since construction, so it strictly increases and never
    /// goes backward on a wall-clock change (AC-004-2) — which the freeze-threshold math (MT-091) needs.
    #[inline]
    fn bump_heartbeat(&mut self) {
        // Saturating so a (practically impossible) u64 overflow can never panic the frame path.
        self.frame_counter = self.frame_counter.saturating_add(1);
        // Monotonic source: Instant elapsed in nanos (immune to wall-clock changes). Clamp the u128
        // nanos into u64 (saturating) — u64 nanos is ~584 years of runtime, so this never saturates in
        // practice and never allocates/panics.
        let elapsed_nanos =
            u64::try_from(self.heartbeat_clock.elapsed().as_nanos()).unwrap_or(u64::MAX);
        crate::diagnostics::heartbeat(self.frame_counter, elapsed_nanos);
    }

    /// WP-KERNEL-012 MT-084: the current UI-thread heartbeat frame counter (0 before the first frame;
    /// advances by 1 each [`eframe::App::update`]). Exposed so a test can correlate the in-app counter
    /// with the value a separate ring reader observes (AC-004-1).
    pub fn frame_counter(&self) -> u64 {
        self.frame_counter
    }

    /// WP-KERNEL-012 MT-085: the current frame-time stats (last/min/max/p50/p95 + counts) the
    /// Diagnostics Panel (MT-087, §5.8.4) reads. All typed integer MICROS — no content. All zero before
    /// the first frame. Exposed so the panel and a test can read the live tracker's stats by value.
    pub fn frame_stats(&self) -> crate::diagnostics::FrameStats {
        self.frame_timer.stats()
    }

    /// WP-KERNEL-012 MT-086: the STATIC GPU/driver identity captured once at startup from
    /// `cc.wgpu_render_state` (the Diagnostics Panel's hardware line, §5.8.4). `Some` when the shell was
    /// built on the wgpu renderer; `None` otherwise. The Diagnostics Panel reads the captured identity.
    pub fn gpu_info(&self) -> Option<&crate::diagnostics::GpuInfo> {
        self.gpu_info.as_ref()
    }

    /// WP-KERNEL-012 MT-086: how many CPU/RSS resource samples have been taken + emitted so far. Advances
    /// at the bounded ~1s cadence (NOT per frame). Exposed so the AC-006-4 kittest can assert the sampler
    /// is bounded (sample count grows far slower than the frame count over many stepped frames).
    pub fn resource_sample_count(&self) -> u64 {
        self.resource_sampler.sample_count()
    }

    /// WP-KERNEL-012 MT-087 (D3 — §5.8.4 in-app Diagnostics Panel): build the read-only
    /// [`crate::diagnostics::DiagnosticsView`] the Settings -> Diagnostics section projects this frame.
    ///
    /// This is the PROJECTION boundary (§5.8.4 / RISK-007-2): it reads the live producers — the
    /// heartbeat counter + monotonic clock (MT-084), the frame-time stats (MT-085), the GPU identity +
    /// sample count (MT-086) — and the LAST `ResourceSample` straight from the process-global recorder
    /// ([`crate::diagnostics::snapshot_last_n`]), so the panel never caches its own copy and can never
    /// drift from the producers. Rebuilt every frame; cheap (a few field reads + one bounded ring scan
    /// for the last resource sample). The last-N EVENTS are NOT placed here — the panel reads them
    /// directly from the recorder each frame.
    pub fn diagnostics_view(&self) -> crate::diagnostics::DiagnosticsView {
        crate::diagnostics::DiagnosticsView {
            heartbeat_counter: self.frame_counter,
            // The same monotonic elapsed-since-start nanos the last heartbeat published (read live, not
            // cached): a human "uptime" line for the panel. Monotonic, never goes backward.
            heartbeat_elapsed_nanos: u64::try_from(self.heartbeat_clock.elapsed().as_nanos())
                .unwrap_or(u64::MAX),
            frame_stats: self.frame_timer.stats(),
            last_resource_sample: Self::last_resource_sample_from_ring(),
            resource_sample_count: self.resource_sampler.sample_count(),
            gpu_info: self.gpu_info.clone(),
            dropped_count: crate::diagnostics::dropped_count(),
            ring_writer_installed: crate::diagnostics::has_ring_writer(),
            // WP-KERNEL-012 MT-093 (§6.13.7 / §10.12.5 Tier-3, AC-013-6): read the freeze/crash survivor
            // records the external Palmistry watcher persisted to its durable per-user store so the panel's
            // Tier-3 section is POPULATED post-recovery (the honest empty-state until a freeze/crash). A
            // pure file read of the typed-allowlist records — no project content. Empty when the store is
            // absent/empty (the honest empty-state MT-087 renders).
            palmistry_records: crate::diagnostics::read_default_survivor_records(),
        }
    }

    /// WP-KERNEL-012 MT-087: read the MOST-RECENT `ResourceSample` (CPU%/RSS) from the process-global
    /// recorder ring (MT-082/086), or `None` if no resource sample has been emitted yet. This keeps the
    /// panel a pure projection of the producer: the resource line reads the same typed event the
    /// sampler emitted into the ring (the panel reads it back), never a separately-cached copy. Decodes
    /// the typed `DiagEvent` (cpu_milli -> counter_a, rss_kb -> counter_b) back into a
    /// [`crate::diagnostics::ResourceSample`].
    fn last_resource_sample_from_ring() -> Option<crate::diagnostics::ResourceSample> {
        crate::diagnostics::snapshot_last_n(crate::diagnostics::BUFFER_CAP)
            .iter()
            .rev()
            .find(|e| e.event_code == handshake_diag_ring::DiagEventCode::ResourceSample.as_u16())
            .map(|e| crate::diagnostics::ResourceSample {
                cpu_milli: e.counter_a,
                rss_kb: e.counter_b,
            })
    }

    /// Shared handle to the pane registry (for tests and future concurrent agent/operator wiring).
    pub fn pane_registry(&self) -> Arc<Mutex<PaneRegistry>> {
        self.pane_registry.clone()
    }

    /// Active base theme (for tests / future settings binding).
    pub fn current_theme(&self) -> HsTheme {
        self.current_theme
    }

    /// Drain the shell event bus (MT-014 FIX-B) and apply each event to the live project tree so a
    /// document / bookmark deleted from another surface disappears with no stale row. Called
    /// once per frame at the top of [`ui`](Self::ui), before the tree renders. Returns the number of
    /// events that actually removed a row (for tests / repaint scheduling).
    pub fn drain_shell_events(&mut self) -> usize {
        // MT-027: a snapshot-capture pass must not consume the shell event bus (the real frame owns it).
        if self.capturing_snapshot {
            return 0;
        }
        let events = self.event_bus_rx.drain();
        let mut removed = 0usize;
        for event in events {
            let did_remove = match event {
                ShellEvent::DocumentDeleted { document_id } => {
                    self.left_rail.project_tree.remove_document(&document_id)
                }
                ShellEvent::BookmarkRemoved { block_id } => {
                    self.left_rail.project_tree.remove_bookmark(&block_id)
                }
                ShellEvent::FavoriteRemoved { .. } => false,
            };
            if did_remove {
                removed += 1;
            }
        }
        removed
    }

    /// Read-only view of the per-pane tab-bar state (for tests / MT-009 snapshot wiring).
    pub fn tab_bar_states(&self) -> &HashMap<PaneId, TabBarState> {
        &self.tab_bar_states
    }

    /// The project whose layout this shell currently shows (MT-009).
    pub fn active_project_id(&self) -> &str {
        &self.active_project_id
    }

    /// Read-only view of the top project-tab strip (MT-011): tests assert the project list, active id,
    /// and fetch state.
    pub fn project_tabs(&self) -> &WorkspaceList {
        &self.workspaces.list
    }

    /// The active work-surface MODULE (MT-012).
    pub fn active_module(&self) -> ModuleId {
        self.module_switcher.active()
    }

    /// Whether the left activity rail is expanded (MT-014). Persisted as `drawers.project`.
    pub fn left_rail_open(&self) -> bool {
        self.left_rail_open
    }

    /// MT-033: open/close the right-edge Atelier/CKC side panel. Like the left rail, an OPEN panel is a
    /// `SidePanel::right` that narrows + shifts the central 2x2 pane grid; geometry-sensitive tests
    /// (live tab click/drag) close it for stable pane rects, exactly as they close the left rail.
    pub fn set_atelier_panel_open(&mut self, open: bool) {
        self.atelier_panel_open = open;
    }

    /// Whether the bottom stash drawer is open (MT-014). Persisted as `drawers.bottom`.
    pub fn bottom_drawer_open(&self) -> bool {
        self.bottom_drawer_open
    }

    // ── MT-015 top menu bar: state the VIEW/GO/HELP menus read + mutate ─────────────────────────────

    /// Whether the command-palette overlay is requested open (MT-015 GO menu; overlay UI is MT-016).
    pub fn command_palette_open(&self) -> bool {
        self.command_palette_open
    }

    /// The monotonic open generation of the command palette (MT-016). The palette resets its transient
    /// state when this changes; exposed for tests that assert a re-open bumps the counter.
    pub fn command_palette_open_count(&self) -> u64 {
        self.command_palette_open_count
    }

    /// Open the command palette (MT-016), bumping the open generation so the overlay resets its query +
    /// selection on this open (red-team R1/MC1). Idempotent while already open: a second open of an
    /// already-open palette does NOT bump the generation (so it does not wipe the user's in-progress
    /// query). The GO menu, the Ctrl+Shift+P chord, and tests all route through here.
    pub fn open_command_palette(&mut self) {
        if !self.command_palette_open {
            self.command_palette_open = true;
            self.command_palette_open_count = self.command_palette_open_count.wrapping_add(1);
        }
    }

    /// Close the command palette (MT-016). Used by the overlay's Escape / Close / backdrop dismiss and
    /// after a command runs. Safe to call when already closed.
    pub fn close_command_palette(&mut self) {
        self.command_palette_open = false;
    }

    /// Toggle the command palette open/closed (MT-016 Ctrl+Shift+P chord). Opening bumps the open
    /// generation (state reset); closing does not.
    pub fn toggle_command_palette(&mut self) {
        if self.command_palette_open {
            self.close_command_palette();
        } else {
            self.open_command_palette();
        }
    }

    fn retain_lane_diagnostics_state(&self, is_mounted: &dyn Fn(&PaneId) -> bool) {
        if let Some(factory) = self.factories.get(&PaneType::SwarmLaneDiagnostics) {
            factory.retain_pane_state(is_mounted);
        }
    }

    /// Takes the key press of an app action out of this frame's input. All modifiers must match.
    fn take_shortcut(&self, ctx: &egui::Context, action: &str) -> bool {
        let Some(wanted) = self.settings.state.current.shortcut(action) else { return false };
        let Some(wanted_key) = egui::Key::from_name(&wanted.key) else { return false };
        ctx.input_mut(|input| {
            let pressed = input.events.iter().position(|event| {
                matches!(event, egui::Event::Key { key, pressed: true, modifiers, .. }
                    if *key == wanted_key
                        && modifiers.command == wanted.command
                        && modifiers.alt == wanted.alt
                        && modifiers.shift == wanted.shift)
            });
            pressed.map(|index| input.events.remove(index)).is_some()
        })
    }

    /// MT-099: mirror each pane's active tab into the pane registry record immediately before the central
    /// pane host renders. The tab bar remains the operator-visible navigation source; the registry remains
    /// the render source that `SplitLayoutWidget` passes into each pane factory.
    fn sync_active_tab_records(&mut self) {
        for tab in self.tab_bar_states.values_mut().flat_map(|bar| &mut bar.tabs) {
            let (PaneType::LoomWikiPage, Some(id)) = (&tab.pane_type, tab.content_id.as_deref()) else {
                continue;
            };
            if let Some(title) = self.editor_mounts.rich_documents.document_title(id) {
                if tab.label_override.as_ref() != Some(&title) {
                    tab.label_override = Some(title);
                }
            }
        }
        self.retain_lane_diagnostics_state(&|pane_id| {
            self.tab_bar_states.get(pane_id).and_then(TabBarState::active)
                .is_some_and(|tab| tab.pane_type == PaneType::SwarmLaneDiagnostics)
        });
        let sidebar_active_block = self
            .active_pane
            .as_ref()
            .and_then(|pane_id| self.tab_bar_states.get(pane_id))
            .and_then(|bar| bar.active())
            .filter(|tab| tab.pane_type == PaneType::LoomBlock
                || (tab.pane_type == PaneType::LoomWikiPage
                    && tab.content_id.as_deref().is_some_and(|id| id.starts_with("KRD-"))))
            .and_then(|tab| tab.content_id.clone());
        let Ok(mut registry) = self.pane_registry.lock() else {
            return;
        };
        for (pane_id, bar) in &self.tab_bar_states {
            if let (Some(record), Some(tab)) = (registry.get_mut(pane_id), bar.active()) {
                if mirror_active_tab(record, tab) {
                    record.last_update = std::time::Instant::now();
                }
            }
        }
        drop(registry);

        if let Some(block_id) = sidebar_active_block {
            self.editor_mounts.secondary.sidebar.follow_block(&block_id);
        }
    }

    /// The rail's latest emitted-intent query (MT-022, the contract's `search_rail_query` slot), cloned
    /// off the shared lock. `None` until the first rail fire (and after a clear). Read by tests + a
    /// concurrent swarm reader to observe what the rail last emitted (free-text + scope + facets). The
    /// rail does NOT execute the search — this is the emitted intent, not a result set.
    pub fn search_rail_query(&self) -> Option<crate::search_rail::RailQuery> {
        self.search_rail_query.lock().ok().and_then(|q| q.clone())
    }

    /// The code panel selected by the active CodeSymbol tab. This follows file-backed tabs opened by
    /// cross-file navigation.
    pub fn active_mounted_code_panel(&self) -> Arc<CodeEditorPanel> {
        self.active_code_panel_and_content_id().1
    }

    /// Resolve a mounted file-backed code panel by its tab `content_id` (test/diagnostic seam).
    pub fn mounted_code_panel_for_content_id(
        &self,
        content_id: &str,
    ) -> Option<Arc<CodeEditorPanel>> {
        self.editor_mounts
            .code_documents
            .contains(content_id)
            .then(|| {
                self.editor_mounts
                    .code_documents
                    .panel_for_content_id(Some(content_id))
            })
    }

    fn active_code_panel_and_content_id(&self) -> (String, Arc<CodeEditorPanel>) {
        self.code_panel_in(self.front_pane().as_ref())
    }

    /// The code document `pane_id` shows; the code pane without a file when it shows none.
    fn code_panel_in(&self, pane_id: Option<&PaneId>) -> (String, Arc<CodeEditorPanel>) {
        let active_tab = pane_id
            .and_then(|pane_id| self.tab_bar_states.get(pane_id))
            .and_then(TabBarState::active)
            .filter(|tab| matches!(tab.pane_type, PaneType::CodeSymbol));
        let requested_id = active_tab
            .and_then(|tab| tab.content_id.clone())
            .unwrap_or_default();
        let content_id = if self.editor_mounts.code_documents.contains(&requested_id) {
            requested_id
        } else {
            String::new()
        };
        let panel = self
            .editor_mounts
            .code_documents
            .panel_for_content_id((!content_id.is_empty()).then_some(content_id.as_str()));
        (content_id, panel)
    }

    /// Locate the pane whose active code tab owns `content_id`. This is more reliable than the
    /// shell's transient focus hint when a code-panel action is drained before the split layout has
    /// marked a pane active in the current frame.
    fn pane_for_active_code_content_id(&self, content_id: &str) -> Option<PaneId> {
        let mut panes: Vec<PaneId> = self
            .tab_bar_states
            .iter()
            .filter(|(_, bar)| {
                bar.active().is_some_and(|tab| {
                    let requested_id = tab.content_id.as_deref().unwrap_or_default();
                    let mounted_id = if self.editor_mounts.code_documents.contains(requested_id) {
                        requested_id
                    } else {
                        ""
                    };
                    matches!(tab.pane_type, PaneType::CodeSymbol) && mounted_id == content_id
                })
            })
            .map(|(pane_id, _)| pane_id.clone())
            .collect();
        panes.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        panes.into_iter().next()
    }

    fn is_code_document_open(&self, content_id: &str) -> bool {
        self.tab_bar_states.values().any(|bar| {
            bar.tabs.iter().any(|tab| {
                if !matches!(tab.pane_type, PaneType::CodeSymbol) {
                    return false;
                }
                let requested = tab.content_id.as_deref().unwrap_or_default();
                let mounted = if self.editor_mounts.code_documents.contains(requested) {
                    requested
                } else {
                    ""
                };
                mounted == content_id
            })
        })
    }

    /// WP-KERNEL-012 MT-079: the last code-editor host-routed command the shell drained (Save /
    /// OpenCommandPalette). `None` until one is dispatched. The dispatch-observability surface for the
    /// AC-079-3 Save path. The host now snapshots and atomically writes the active disk-backed code
    /// buffer off the UI thread before advancing its saved-version watermark.
    pub fn last_editor_command(&self) -> Option<&CodeEditorAction> {
        self.last_editor_command.as_ref()
    }

    /// Current participant identity used for future native rich-document save bindings.
    pub fn native_editor_participant_actor_id(&self) -> &str {
        &self.native_editor_participant_actor_id
    }

    /// The active pane id, if any (MT-006 focus). Read by tests asserting a jump landed, and by future
    /// agent/operator wiring.
    pub fn active_pane(&self) -> Option<&PaneId> {
        self.active_pane.as_ref()
    }

    /// The last quick-switcher NAVIGATION status (MT-030), if the most recent dispatch through the
    /// [`ShellNavigator`](crate::quick_switcher::ShellNavigator) bus did NOT land on a real surface — most
    /// importantly the editor-pane TYPED SEAM ("Rich-text/Code editor pane not mounted yet (E11/MT-069)").
    /// `None` after a successful `Opened` dispatch. When `Some` this same text is rendered as a
    /// status-bar segment and emitted as the `quick-switcher.nav-status` AccessKit node (see
    /// [`quick_switcher_nav_status_segment`](Self::quick_switcher_nav_status_segment)); this getter is the
    /// programmatic mirror of that perceivable surface for the MT-030 dispatch tests and future E11 wiring.
    pub fn quick_switcher_nav_status(&self) -> Option<&str> {
        self.quick_switcher_nav_status.as_deref()
    }

    fn action_limit(&self) -> usize {
        self.settings.state.current.swarm_max_actions_per_frame.unwrap_or(crate::mcp::MAX_ACTIONS_PER_BURST)
    }

    /// Whether the About box is requested open (MT-015 HELP menu).
    pub fn about_open(&self) -> bool {
        self.about_open
    }

    /// Move the active pane focus to the next (or previous) pane in stable id order, wrapping at the
    /// ends (MT-015 GO menu). Returns `true` if the active pane changed. With no panes it is a safe
    /// no-op. When no pane is active yet, Next focuses the first pane and Prev focuses the last.
    fn focus_pane(&mut self, forward: bool) -> bool {
        let mut ids: Vec<PaneId> = self.tab_bar_states.keys().cloned().collect();
        ids.sort();
        if ids.is_empty() {
            return false;
        }
        let next = match &self.active_pane {
            Some(active) => match ids.iter().position(|p| p == active) {
                Some(i) => {
                    let len = ids.len();
                    let ni = if forward {
                        (i + 1) % len
                    } else {
                        (i + len - 1) % len
                    };
                    ids[ni].clone()
                }
                // Active pane not in the tab-bar set (shouldn't happen): fall back to the first/last.
                None => {
                    if forward {
                        ids[0].clone()
                    } else {
                        ids[ids.len() - 1].clone()
                    }
                }
            },
            None => {
                if forward {
                    ids[0].clone()
                } else {
                    ids[ids.len() - 1].clone()
                }
            }
        };
        let changed = self.active_pane.as_ref() != Some(&next);
        self.active_pane = Some(next);
        changed
    }

    /// Resolve the active workspace's explicitly bound canonical filesystem root.
    ///
    /// This is the single definition consumed by both terminal cwd and model-folder seeding. It never
    /// consults the Handshake process cwd: an unbound/stale root is a typed launch blocker.
    fn active_workspace_root_text(&self) -> Result<String, WorkspaceRootError> {
        self.workspaces.list
            .workspace_root_text(&self.active_project_id)
    }

    /// Read-only view of the left rail (tests assert the project tree / quick-links state).
    pub fn left_rail(&self) -> &LeftRail {
        &self.left_rail
    }

    fn show_account_controls(&mut self, ui: &mut egui::Ui, frame: crate::local_account::AccountFrame) {
        self.local_account.show_frame(
            ui,
            &self.rich_doc_base_url,
            self.mcp_token.as_hex().to_owned(),
            self.runtime_handle.as_ref(),
            !self.capturing_snapshot,
            frame,
        );
    }

    /// Current 2x2 split divider fractions (MT-006). Read by tests / the MT-009 snapshot capture.
    pub fn split_weights(&self) -> SplitWeights {
        self.split_weights
    }

    /// The full all-monitors extent used for the restore-time pop-out clamp.
    pub fn monitor_extent(&self) -> egui::Rect {
        self.monitor_extent
    }

    /// Register the bundled Inter font when the `bundled-fonts` feature is on; otherwise leave
    /// eframe's default fonts in place. Never panics: a missing asset is a compile-time error
    /// only when the feature is explicitly enabled (the operator opting into bundling).
    ///
    /// Public so the MT-004 font-bundling proof can drive it on a headless `egui::Context` and
    /// assert that Inter is actually registered as the active proportional font (rather than the
    /// fallback). `HandshakeApp::new` calls this on the real eframe context at startup.
    pub fn install_fonts(ctx: &egui::Context) {
        #[cfg(feature = "bundled-fonts")]
        {
            ctx.set_fonts(Self::build_font_definitions());
            tracing::info!(
                "bundled fonts loaded: Inter (Regular+Bold) + Noto CJK/symbol fallback chain \
                 (SC, KR, Symbols2, Math) + RTL/complex-script faces (Hebrew, Arabic, Devanagari — \
                 glyph coverage only; Arabic/Indic cursive shaping is a typed limitation, see \
                 text_intl::bidi); emoji via egui default NotoEmoji"
            );
        }
        #[cfg(not(feature = "bundled-fonts"))]
        {
            let _ = ctx; // default fonts; nothing to do until MT-004 bundles the asset.
            tracing::debug!("bundled-fonts feature off; using eframe default fonts");
        }
    }

    /// Build the bundled-font `FontDefinitions` with the MT-075 ordered Unicode fallback chain.
    ///
    /// Pure (no `egui::Context`, no GPU) so the MT-075 family-order unit test can assert the fallback
    /// ordering deterministically and headlessly. `install_fonts` simply hands the result to
    /// `ctx.set_fonts`. Only compiled under `bundled-fonts` (the default); the no-bundle build keeps
    /// eframe's default fonts and never calls this.
    ///
    /// Fallback contract (RISK-2 / AC1): Inter is inserted at index 0 of the Proportional family vec,
    /// so it always wins for Latin/Cyrillic/Greek there. The Monospace family keeps egui's fixed-width
    /// face (Hack) at index 0: the code editor places brackets, carets, selections, find matches, indent
    /// guides and pointer hits at `column * one advance width`, which only holds for a fixed-width face.
    /// The broad-coverage Noto faces (`FALLBACK_FACE_ORDER`) follow the first face in BOTH families,
    /// BEFORE egui's remaining defaults — so a Han/Kana/Hangul/box-drawing/symbol codepoint resolves to
    /// the first Noto face that has it, and emoji still fall through to egui's default `NotoEmoji`
    /// (AC3: CJK comments in the code editor render). egui renders the single notdef box for a codepoint present
    /// in NO registered font, with no panic and no layout break (AC6) — that is egui's built-in
    /// behavior, preserved here because we never clear the default fonts.
    #[cfg(feature = "bundled-fonts")]
    pub fn build_font_definitions() -> egui::FontDefinitions {
        use egui::{FontData, FontFamily};
        use std::sync::Arc;

        let mut fonts = egui::FontDefinitions::default();

        // 1) Register the primary Inter regular face and the broad-coverage Noto fallback faces in
        //    `font_data`. (Registering a face here does NOT by itself put it in a family — the family
        //    vecs below decide order. `from_static` borrows the `&'static [u8]` include_bytes! data,
        //    so there is no copy.)
        fonts.font_data.insert(
            FONT_KEY_INTER.to_owned(),
            Arc::new(FontData::from_static(INTER_REGULAR)),
        );
        fonts.font_data.insert(
            FONT_KEY_NOTO_SC.to_owned(),
            Arc::new(FontData::from_static(NOTO_SANS_SC)),
        );
        fonts.font_data.insert(
            FONT_KEY_NOTO_KR.to_owned(),
            Arc::new(FontData::from_static(NOTO_SANS_KR)),
        );
        fonts.font_data.insert(
            FONT_KEY_NOTO_SYMBOLS2.to_owned(),
            Arc::new(FontData::from_static(NOTO_SANS_SYMBOLS2)),
        );
        fonts.font_data.insert(
            FONT_KEY_NOTO_MATH.to_owned(),
            Arc::new(FontData::from_static(NOTO_SANS_MATH)),
        );
        // MT-078: the three RTL/complex-script faces. Registered here; the family loop below adds them to
        // the fallback chain (after the CJK faces) because they are part of FALLBACK_FACE_ORDER.
        fonts.font_data.insert(
            FONT_KEY_NOTO_HEBREW.to_owned(),
            Arc::new(FontData::from_static(NOTO_SANS_HEBREW)),
        );
        fonts.font_data.insert(
            FONT_KEY_NOTO_ARABIC.to_owned(),
            Arc::new(FontData::from_static(NOTO_SANS_ARABIC)),
        );
        fonts.font_data.insert(
            FONT_KEY_NOTO_DEVANAGARI.to_owned(),
            Arc::new(FontData::from_static(NOTO_SANS_DEVANAGARI)),
        );

        // 2) Build the ordered fallback chain in BOTH the Proportional and Monospace families:
        //    [first face] ++ FALLBACK_FACE_ORDER ++ <egui's remaining default faces (incl. NotoEmoji)>.
        //    The first face is Inter for Proportional (MC-1) and egui's fixed-width Hack for Monospace
        //    (Inter is proportional: with it first, every column-positioned code overlay drifts).
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, FONT_KEY_INTER.to_owned());
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            let vec = fonts.families.entry(family).or_default();
            // Broad-coverage faces immediately after the first face, preserving FALLBACK_FACE_ORDER.
            for (offset, face) in FALLBACK_FACE_ORDER.iter().enumerate() {
                vec.insert(1 + offset, (*face).to_owned());
            }
        }
        // Inter ends the Monospace chain: it has letters (IPA among them) that no other face there has.
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push(FONT_KEY_INTER.to_owned());

        // 3) Bold face: a NAMED family so callers can opt into bold via FontFamily::Name("Inter-Bold")
        //    without disturbing the default proportional rendering (unchanged from MT-004). The CJK
        //    fallbacks are appended here too so bold CJK text does not tofu.
        fonts.font_data.insert(
            INTER_BOLD_FAMILY.to_owned(),
            Arc::new(FontData::from_static(INTER_BOLD)),
        );
        let bold_vec = fonts
            .families
            .entry(FontFamily::Name(INTER_BOLD_FAMILY.into()))
            .or_default();
        bold_vec.insert(0, INTER_BOLD_FAMILY.to_owned());
        for (offset, face) in FALLBACK_FACE_ORDER.iter().enumerate() {
            bold_vec.insert(1 + offset, (*face).to_owned());
        }

        fonts
    }

    /// Apply the active theme's palette to egui, but only when the theme changed since the
    /// last applied frame (CONTROL-1). Returns whether `apply_to_ctx` actually ran.
    fn apply_theme_if_changed(&mut self, ctx: &egui::Context) -> bool {
        motion_preference::apply_motion_preference(ctx, MotionPreference::reduced_if(self.settings.state.current.reduce_motion));
        if self.capturing_snapshot || self.last_applied_theme == Some(self.current_theme) {
            return false;
        }
        // Overrides are empty in MT-003 (loaded from the backend settings API in a later MT).
        let palette = self.current_theme.palette();
        theme::apply_to_ctx(&palette, ctx);
        self.last_applied_theme = Some(self.current_theme);
        true
    }

    pub fn ui(&mut self, ctx: &egui::Context) {
        // Before any window is shown: the panes stay behind all of them.
        crate::kumihimo::hold_pane_floors(ctx);
        self.prepare_kumihimo(ctx);
        if !self.capturing_snapshot {
            let windows = self
                .mcp_windows
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            windows.install_output_plugin(ctx);
        }
        // Before the first login a shell that needs a workspace shows only the choice of it, so no edit exists.
        self.local_account.sign_in.nothing_to_discard =
            !self.account_has_private_state;
        self.local_account.sign_in.backend_unanswered =
            self.runtime_handle.is_some() && !self.backend.state.answers();
        let account_frame = self.local_account.prepare_frame(self.runtime_handle.as_ref(), !self.capturing_snapshot);
        if !self.capturing_snapshot {
            self.local_account.schedule_expiry(ctx);
        }
        let mut menu_row = None;
        let mut login = None;
        if self.local_account.context().is_some() {
            menu_row = Some(MenuBar::account_row(ctx, |button, row| {
                self.show_account_controls(button, account_frame);
                self.local_account.show_menu_error(row);
            }));
        } else {
            login = Some(account_frame);
        }
        // Before everything below, so that it is there with and without a login and a workspace.
        self.show_own_backend_line(ctx);
        if !self.capturing_snapshot {
            self.bind_mcp_capture_owner(&self.active_project_id);
        }
        // Signing out ends the session with the click that confirms it: what waits is stored when it asks.
        if self.local_account.sign_in.take_sign_out_asked() {
            // The tasks go on by themselves.
            drop(self.send_waiting_layout());
            drop(self.send_waiting_choices());
        }
        if self.local_account.sign_in.take_reset_requested() {
            self.reset_account_workspace(ctx);
        }
        self.show_crash_notices(ctx);
        if self.local_account.sign_in.take_workspace_created() {
            self.refetch_workspaces();
        }
        if !self.drive_code_quit(ctx) {
            self.drive_leaving(ctx);
        }

        if self.account_has_private_state
            && !self
                .local_account.context()
                .is_some_and(|context| context.is_active())
        {
            self.workspaces.editor = None;
            self.rebind_atelier_client(None);
            if let Some(provenance) = &self.diagnostic_provenance {
                provenance.invalidate();
            }
            *self.mcp_durability.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.session_limit.acts.push(SessionLimitAct::Forget);
            self.clear_cloud_typed();
            self.settings_detached_context=None;
            crate::settings_dialog::clear_cloud_key_state(ctx, &mut self.cloud.state);
            self.cloud = cloud_access::CloudAccessHost::default();
            self.settings_detached = false;
            self.settings_detached_exit_pending = None;
            self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
                &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
            egui::CentralPanel::default().show(ctx, |ui| {
                crate::local_account::account_form(ui, 308.0, |ui| {
                    ui.label("Your session has ended. Log in again. Unsaved edits are lost when you log in.");
                    if let Some(frame) = login {
                        self.show_account_controls(ui, frame);
                    }
                    crate::waiting_items::details_fold(ui, "session-ended.details", |ui| {
                        ui.label("Session unavailable. Workspace edits remain locked until you log in or confirm discard.");
                    });
                });
            });
            return;
        }

        if !self.capturing_snapshot {
            self.frame_ctx.get_or_insert_with(|| ctx.clone());
            self.drive_backend_watch(ctx);
            self.reopen_after_backend_restart();
            self.drive_workspaces();
        }
        if !self.workspace_is_open() {
            let selection = self.show_project_tabs(ctx);
            if !self.capturing_snapshot {
                if let Some(workspace) = selection { self.open_workspace(&workspace); }
            }
            self.show_workspace_choice(ctx, login);
            return;
        }

        // WP-KERNEL-012 MT-088: capture a clone of the live context on the first frame so off-thread
        // backend workers (layout load / debounced save / `/health` re-probe) can `request_repaint()` the
        // UI exactly once on completion (event-driven wake) instead of the frame loop polling for delivery
        // every frame. `Context` is `Arc`-backed (cheap clone); the capture is idempotent. Done BEFORE
        // `poll_health` so a `/health` re-probe spawned this frame already has the wake context available.
        // MT-121: never adopt the MCP snapshot capture context as the live frame context. That context
        // is a throwaway created by `refresh_mcp_snapshot`; adopting it would (a) point background
        // `request_repaint()` wakes at a context nothing renders, and (b) make the NEXT capture report
        // its own fallback viewport back as `ViewportSource::LiveWindow`, i.e. claim a measurement of a
        // window that was never involved.
        if self.frame_ctx.is_none() && !self.capturing_snapshot {
            self.frame_ctx = Some(ctx.clone());
        }
        if !self.capturing_snapshot {
            self.publish_undo_documents(ctx);
            let bus = crate::interop::InteractionBus::get_or_init(ctx);
            if let Some(notice) = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                b.take_undo_notice()
            })
            .flatten()
            {
                self.quick_switcher_nav_status = Some(notice);
            }
            for state in self.editor_mounts.rich_documents.states() {
                if let Ok(mut state) = state.lock() {
                    state.bind_authenticated_context(
                        self.local_account.context().cloned(),
                        &self.rich_doc_base_url,
                    );
                }
            }
            self.ensure_rich_document_workspace();
        }
        // Keep the shared interaction substrate bound to the active workspace before any mounted pane
        // publishes focus/selection this frame. Registration is regular shell startup/frame wiring, not
        // hidden inside the palette arm; MCP/shared-bus dispatch therefore stages the same request.
        if !self.capturing_snapshot {
            let workspace_id = self
                .left_rail
                .project_tree
                .workspace_id()
                .map(ToOwned::to_owned)
                .or_else(|| {
                    (!self.active_project_id.is_empty()).then(|| self.active_project_id.clone())
                })
                .unwrap_or_default();
            let selection_invalidations = self.editor_tab_selection_invalidations(&workspace_id);
            let bus = crate::interop::InteractionBus::get_or_init(ctx);
            let rebound_and_pending = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                let rebound = bus.bind_workspace(&workspace_id);
                for pane_id in &selection_invalidations {
                    bus.invalidate_selection_for_pane(pane_id);
                }
                crate::fems::memory_proposal::register_propose_to_memory_command(bus);
                (
                    rebound,
                    bus.workspace_generation(),
                    bus.take_pending_memory_proposal_request(),
                )
            });
            let Some((rebound, workspace_generation, pending)) = rebound_and_pending else {
                // Workspace binding is the isolation gate for every route, clipboard command, and undo
                // closure the mounted panes can consume later in this frame. A non-blocking lock miss
                // must therefore yield the frame: continuing could let an A request drain after the
                // shell has already selected B but before the bus has cleared A's workspace-bound state.
                ctx.request_repaint();
                return;
            };
            if rebound {
                // Shared Find is workspace-bound bus state. Close both native panels with the rebind so
                // their old query cannot auto-reactivate in the newly selected workspace next frame.
                self.active_mounted_code_panel().close_find();
                let rich_state = self.active_rich_state();
                if let Ok(mut rich) = rich_state.lock() {
                    rich.find_replace = None;
                };
            }
            self.memory_proposals.scope = (!workspace_id.is_empty())
                .then(|| handshake_app_state_memory_proposals::Scope { workspace: workspace_id, generation: workspace_generation });
            if let Some(request) = pending {
                self.draft_memory_proposal(request);
            }
        }
        if !self.capturing_snapshot {
            let graph_workspace = if self.active_project_id.is_empty() {
                DEFAULT_PROJECT_ID.to_owned()
            } else {
                self.active_project_id.clone()
            };
            self.bind_graph(&graph_workspace);
        }
        // Apply a pending theme flip (MT-018, red-team R4/MC4) at the very TOP of the frame, BEFORE any
        // panel renders, so a settings/menu theme change never leaves widgets on mixed visuals for a
        // frame. `apply_theme_if_changed` below then pushes the new palette to egui this same frame.
        // The model snapshot pass leaves it for the window, which would otherwise keep the old style.
        if !self.capturing_snapshot {
            if let Some(theme) = self.pending_theme_change.take() {
                self.current_theme = theme;
            }
        }
        // Apply theme tokens at the top of the frame so all panels below render themed.
        self.apply_theme_if_changed(ctx);
        self.show_waiting_items(ctx);

        // WP-KERNEL-012 MT-076 (E13 IME / AC6 / RISK-3 / MC-3): enable IME on the OS window ONCE on the
        // first real frame. `ViewportCommand::IMEAllowed(true)` is the egui-side equivalent of winit's
        // `Window::set_ime_allowed(true)` — it tells winit to FORWARD OS composition events as
        // `egui::Event::Ime` (Enabled/Preedit/Commit/Disabled), which the rich + code editors' IME handlers
        // consume. Without it the OS sends no composition events and CJK/Japanese/Korean input is silently
        // dead. Sent once (guarded by `ime_allowed_sent`) rather than every frame. The window handle IS
        // reachable here: MT-079 host-mounted the editors in this same app, so the eframe viewport exists.
        // Skipped during a snapshot-capture pass (the throwaway AccessKit context has no real viewport and
        // must stay side-effect-free); the real frame sends it.
        if !self.ime_allowed_sent && !self.capturing_snapshot {
            ctx.send_viewport_cmd(egui::ViewportCommand::IMEAllowed(true));
            self.ime_allowed_sent = true;
        }

        // MT-028: push the live workspace id + palette into the LoomSearchV2 pane's shared cell BEFORE
        // the pane host renders, so the in-product Loom Search pane searches the active workspace and
        // its `<mark>` highlight tracks the current theme. Prefer the project tree's resolved workspace
        // id; fall back to the active project id when the tree has none yet (both are the workspace key
        // the backend `/workspaces/{id}/loom/search-v2` route expects).
        {
            let workspace_id = self
                .left_rail
                .project_tree
                .workspace_id()
                .map(|s| s.to_owned())
                .or_else(|| {
                    let p = self.active_project_id.clone();
                    (!p.is_empty()).then_some(p)
                });
            let palette = self.current_theme.palette();
            // MT-028: the shell-owned result-navigation completion binding must reach the pane BEFORE
            // it renders, so a result row declares the exact current observer generation.
            let loom_search_open_completion = crate::loom_search_v2::LoomSearchOpenCompletionBinding {
                generation: self.observed.search_result_open.generation(),
                ready: !self.observed.search_result_open.is_pending(),
            };
            if let Ok(mut shared) = self.loom_search_v2_shared.lock() {
                shared.workspace_id = workspace_id.clone();
                shared.palette = palette.clone();
                shared.active_pane_id = self.active_pane.clone();
                shared.open_completion = loom_search_open_completion;
            }
            // MT-029: mirror the same per-frame push into the Find-in-Files pane's shared cell so its
            // search targets the active workspace and its highlight tracks the live theme.
            // MT-029 V5: the shell-owned result-navigation completion binding must reach the pane
            // BEFORE it renders, so a result row declares the exact current observer generation.
            let find_result_open_completion = crate::find_in_files::FindResultOpenCompletionBinding {
                generation: self.observed.find_result_open.generation(),
                ready: !self.observed.find_result_open.is_pending(),
            };
            if let Ok(mut shared) = self.find_in_files_shared.lock() {
                if shared.workspace_id != workspace_id {
                    shared.workspace_generation = shared.workspace_generation.wrapping_add(1);
                    shared.open_requests.clear();
                    shared.bookmarks_loaded_for.clear();
                }
                shared.workspace_id = workspace_id.clone();
                shared.palette = palette.clone();
                shared.active_pane_id = self.active_pane.clone();
                shared.result_open_completion = find_result_open_completion;
            }
            // Both chats begin in the folder of the workspace, when it has one. Without one the person chooses it
            // in the dialog of FILE > Open Workspace.
            let chosen_in_chat = self.runtime_chat_panel.lock().is_ok_and(|mut panel| panel.take_folder_choice());
            let chosen_in_operator_chat =
                self.operator_chat_inventory_refresh.as_ref().is_some_and(|chat| chat.take_folder_choice());
            if chosen_in_chat || chosen_in_operator_chat {
                self.open_workspace_root_dialog();
            }
            // MT-098: keep Runtime Chat visually aligned with the live app theme and with the open workspace.
            let open_workspace = self.workspace_is_open().then_some(self.active_project_id.as_str());
            let chat_wants_folder = self.runtime_chat_panel.lock().is_ok_and(|mut panel| {
                panel.set_palette(palette.clone());
                panel.set_workspace(open_workspace)
            });
            let operator_chat = self.operator_chat_inventory_refresh.as_ref().filter(|chat| {
                open_workspace.is_some_and(|workspace| chat.wants_folder(workspace))
            });
            // Not while the dialog is open: the folder chosen there is the one to offer.
            if (chat_wants_folder || operator_chat.is_some()) && self.workspace_root_dialog.is_none() {
                if let Ok(folder) = self.active_workspace_root_text() {
                    let folder = handshake_code_editor_files::plain(std::path::Path::new(&folder));
                    if let (Some(chat), Some(workspace)) = (operator_chat, open_workspace) {
                        chat.offer_folder(workspace, folder.clone());
                    }
                    if let Ok(mut panel) = self.runtime_chat_panel.lock() {
                        panel.offer_folder(folder);
                    }
                }
            }
            // WP-KERNEL-012 MT-079 (AC-079-2): push the live workspace id + runtime handle into the
            // editor mounts' session-context cell BEFORE the pane host renders, so a mounted code/rich
            // pane threads real session context on its first live frame (set_runtime/set_workspace_id +
            // set_embed_context/set_wikilink_context). A snapshot-capture pass must NOT install context
            // (the editors' `set_*` hooks spawn off-thread work; the throwaway capture context must stay
            // side-effect-free — the `drain_shell_events` capture guard). With no runtime handle (a
            // current-thread headless shell) the context stays unbound and the editors render in their
            // graceful runtime-less mode.
            // Only a Notes tab changes the Outline source binding. Activating the Outline itself must
            // retain the exact pane/document view that launched it instead of clearing to demo/base.
            if let Some((pane_id, document_id)) = self.active_rich_document_binding() {
                self.editor_mounts
                    .rich_documents
                    .set_active_view(Some(&document_id), Some(&pane_id));
            }
            if !self.capturing_snapshot {
                if let (Some(ws), Some(rt)) = (workspace_id, self.runtime_handle.clone()) {
                    if let Ok(mut sess) = self.editor_mounts.session.lock() {
                        *sess = EditorSessionContext::with_backend(
                            ws.clone(),
                            rt.clone(),
                            self.rich_doc_base_url.clone(),
                        );
                    }
                    // WP-KERNEL-012 MT-036 REMEDIATION: install the ONE native-editor event emitter on
                    // the shared InteractionBus at shell startup (the first frame with a bound workspace
                    // + runtime). Previously `set_event_emitter` had ZERO production callers, so every
                    // LIVE emit call site (rich save / rich undo / route-to-stage) was a guaranteed
                    // no-op. The emitter uses the verified native-editor transport at the MT-109
                    // workspace-scoped, capability-gated route
                    // `POST /api/workspaces/{workspace_id}/flight_recorder/native_editor_event`
                    // (MT-111); any rejected event — including a missing or rejected native-MCP
                    // session credential — lands in the bounded ERROR RING surfaced by
                    // FlightRecorderPane. The
                    // FlightRecorderPane is rebuilt over the SAME fetch cell with the emitter's ring so
                    // the pane EXPLAINS emit failures (the MT-036 empty-state contract).
                    //
                    // WORKSPACE-REBIND (MT-036 staleness remediation): the install is keyed by the
                    // ACTIVE workspace, not a one-shot bool — when the operator switches workspace the
                    // bound ws drifts from the active one and the emitter is RE-installed for the new
                    // workspace (the old emitter would otherwise attribute every native-editor event to
                    // the stale workspace forever).
                    // The app currently stores only the last launch request, not a live-session lease.
                    // Bind the shared emitter to the same durable host participant used by mounted rich
                    // saves. Otherwise one operator action stream splits across a UUID-backed save actor
                    // and the legacy fallback actor for canvas/undo events.
                    let emitter_binding =
                        format!("{}|{}", ws, self.native_editor_participant_actor_id);
                    if self.event_emitter_bound_ws.as_deref() != Some(emitter_binding.as_str()) {
                        let mut emitter =
                            crate::event_emitter::NativeEditorEventEmitter::production_with_authenticated_context(
                                ws.clone(),
                                self.rich_doc_base_url.clone(),
                                rt.clone(),
                                self.native_editor_error_ring.clone(),
                                self.local_account.context().cloned(),
                            );
                        emitter.set_actor_id(self.native_editor_participant_actor_id.clone());
                        let ring = emitter.error_ring().clone();
                        crate::event_emitter::install_frame_error_ring(ctx, ring.clone());
                        let bus = crate::interop::InteractionBus::get_or_init(ctx);
                        let installed = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                            b.set_event_emitter(emitter);
                        })
                        .is_some();
                        if installed {
                            self.editor_mounts.secondary.flight_recorder.view().unsent = ring;
                            self.event_emitter_bound_ws = Some(emitter_binding);
                        }
                    }
                }
            }
            // WP-KERNEL-012 MT-080: push the live theme palette into the SECONDARY pane factories' shared
            // cell so the canvas/graph/side panes render with the active theme tokens (and flip on a runtime
            // theme toggle), the same per-frame push the search panes use. Safe in a capture pass too (it is
            // a pure palette overwrite with no off-thread side effect).
            if let Ok(mut p) = self.editor_mounts.secondary.palette.lock() {
                *p = palette;
            }
            // The note editors and the journal page carry their own theme, which starts dark.
            for rich_state in self.editor_mounts.rich_documents.states().into_iter().chain(self.journal_editor()) {
                rich_state.lock().unwrap_or_else(|e| e.into_inner()).theme = self.current_theme;
            }
            if let Some(journal) = self.mounted_journal() {
                journal.lock().unwrap_or_else(|e| e.into_inner()).theme = self.current_theme;
            }
        }

        // Apply the integrated-rail scrollbar style (MT-010) every frame from the LIVE palette, so
        // egui's built-in `ScrollArea` scrollbars render in the rail dimensions + colors and track a
        // runtime theme toggle on the next frame. This overrides only scrollbar-specific
        // spacing/handle fills — never panel/window backgrounds (rails red-team control).
        let rail_palette = self.current_theme.palette();
        apply_rail_scrollbar_style(
            ctx,
            RailColors::from_palette(&rail_palette),
            RailDimensions::default(),
        );

        // ── Top application menu bar (MT-015) ───────────────────────────────────────────────────────
        // Registered as the VERY FIRST panel in the frame, ABOVE the title bar and the project-tab
        // strip, so egui reserves the menu strip at the top edge before any other panel
        // carves the remaining area (red-team MC5/R5: must come before the central panel). The bar
        // returns the leaf action the user triggered this frame; we dispatch it into the existing
        // state-mutation paths AFTER the panel closes so the menu closures never hold a `&mut self`.
        //
        // Alt+<letter> mnemonics (AC2): handle the access-key chords BEFORE the panel renders so the
        // chosen menu's popup is already marked open in egui memory when `MenuBar::show` runs this frame.
        // `handle_menu_mnemonics` consumes the chord (so the global keymap handler never double-fires the
        // same Alt combo — red-team R3) and opens the popup; the open menu is then keyboard-navigable.
        if let Some(menu) = crate::top_menu_bar::handle_menu_mnemonics(ctx) {
            self.mcp_open_top_menu = Some(menu);
            ctx.request_repaint();
        }

        // While the settings are open their shortcut fields take the keys.
        let suppress_global_chords = self.settings_open;
        if !suppress_global_chords && self.take_shortcut(ctx, shortcut::COMMAND_PALETTE) {
            self.toggle_command_palette();
            ctx.request_repaint();
        }
        if !suppress_global_chords && self.take_shortcut(ctx, shortcut::QUICK_SWITCHER) {
            if self.quick_switcher.state.is_open() {
                self.quick_switcher.acts.push(handshake_app_state_quick_switcher::Act::Close);
            } else {
                self.open_quick_switcher();
            }
            ctx.request_repaint();
        }

        // Code files: Save As before Save, because `consume_key` lets Ctrl+Shift+S pass as Ctrl+S.
        let save_as_chord = !suppress_global_chords
            && ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::S)
            });
        if save_as_chord {
            self.dispatch_palette_action(ctx, crate::command_registry::CMD_EDITOR_FILE_SAVE_AS);
            ctx.request_repaint();
        }
        // Ctrl+O opens a file. Not with Shift (go to symbol) or Alt (the Operator menu, AltGr).
        let open_file_chord = !suppress_global_chords
            && ctx.input_mut(|i| {
                !i.modifiers.shift && !i.modifiers.alt && i.consume_key(egui::Modifiers::COMMAND, egui::Key::O)
            });
        if open_file_chord {
            self.pick_code_file(ctx);
            ctx.request_repaint();
        }

        // MT-099: route the platform Save chord through the same editor command arm as FILE > Save, so
        // keyboard and menu saves share the mounted RichEditor SaveManager and the knowledge-documents
        // backend adapter. The rich editor also handles Ctrl+S when focused; consuming here keeps one
        // app-level save path and avoids a double PUT.
        // With another shortcut chosen for saving code, the code editor takes that one itself.
        let save_moved = self.settings.state.current.editor_chord_override("code.save")
            .and_then(|chord| crate::code_editor::KeymapSettings::chord_from_str(chord).ok())
            .is_some_and(|chord| {
                use crate::code_editor::mod_chord;
                use handshake_code_editor_text_input::Key;
                chord != mod_chord(Key::S, false, false)
            });
        let save_chord = !suppress_global_chords
            && !(save_moved && matches!(self.active_editor_target(ctx), Some(ActiveEditorTarget::Code)))
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S));
        if save_chord {
            self.dispatch_palette_action(ctx, crate::command_registry::CMD_EDITOR_FILE_SAVE);
            ctx.request_repaint();
        }

        let new_chord = !suppress_global_chords
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::N));
        if new_chord {
            self.dispatch_palette_action(ctx, crate::command_registry::CMD_EDITOR_FILE_NEW);
            ctx.request_repaint();
        }

        // MT-031: active-editor clipboard fallback for model-driven keyboard paths. A real focused pane
        // consumes Ctrl/Cmd+C/X/V in its own render path; this top-level fallback only fires when no egui
        // widget currently owns focus, so it does not steal paste from text inputs, the command palette,
        // the quick switcher, or settings. It lets an out-of-process agent target the active editor pane
        // and send the standard clipboard chord without depending on fragile child-widget focus state.
        self.apply_requested_system_paste(ctx);
        // Text marked in a label (an error message, a notice) has no focus either; egui copies it itself.
        let copies_a_label = ctx.input(|i| {
            i.events.iter().any(|event| matches!(event, egui::Event::Copy | egui::Event::Cut))
        }) && ctx
            .with_plugin(|labels: &mut egui::text_selection::LabelSelectionState| labels.has_selection())
            .unwrap_or(false);
        let editor_clipboard_fallback = !suppress_global_chords
            && !copies_a_label
            && !self.command_palette_open
            && !self.quick_switcher.state.is_open()
            && self.active_editor_target(ctx).is_some()
            && ctx.memory(|m| m.focused().is_none());
        if editor_clipboard_fallback {
            use crate::interop::interaction_bus::ClipboardCommand;
            let system = ctx.input_mut(crate::interop::adapters::take_clipboard_event);
            let clipboard_command =
                if let Some((command, text)) = system {
                    match command {
                        ClipboardCommand::Copy => Some(crate::command_registry::CMD_EDITOR_EDIT_COPY),
                        ClipboardCommand::Cut => Some(crate::command_registry::CMD_EDITOR_EDIT_CUT),
                        ClipboardCommand::Paste => {
                            self.paste_into_clipboard_target(ctx, text.as_deref());
                            None
                        }
                    }
                } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::C)) {
                    Some(crate::command_registry::CMD_EDITOR_EDIT_COPY)
                } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::X)) {
                    Some(crate::command_registry::CMD_EDITOR_EDIT_CUT)
                } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::V)) {
                    Some(crate::command_registry::CMD_EDITOR_EDIT_PASTE)
                } else {
                    None
                };
            if let Some(command_id) = clipboard_command {
                if self.dispatch_editor_command(ctx, command_id) {
                    ctx.request_repaint();
                }
            }
        }

        // The active panel may have changed since the menu opened. A snapshot
        // must describe the same frame as the captured editor target.
        let captured = self.mcp_open_top_menu_state.filter(|_| self.capturing_snapshot);
        let (menu_state, document_formatter) = if let Some(state) = captured {
            (state, self.mcp_open_document_formatter.unwrap_or(false))
        } else {
            let state = self.menu_bar_state(ctx);
            let available = state.active_code_editor
                && self.active_mounted_code_panel().format_menu_descriptors()[0].enabled;
            (state, available)
        };
        let label = |action| self.settings.state.current.shortcut(action).map(|keys| keys.label()).unwrap_or_default();
        let bar = MenuBar::new(menu_state)
            .with_shortcuts(label(shortcut::COMMAND_PALETTE), label(shortcut::QUICK_SWITCHER))
            .with_document_formatter(document_formatter)
            .with_windows(self.menu_windows());
        let menu_action = if let Some(mut ui) = menu_row {
            bar.show_beside_account(&mut ui)
        } else {
            egui::TopBottomPanel::top("handshake_menu_bar").show(ctx, |ui| bar.show(ui)).inner
        };
        if !self.capturing_snapshot {
            let previous_open_menu = self.mcp_open_top_menu;
            self.mcp_open_top_menu = crate::top_menu_bar::open_menu(ctx);
            self.mcp_open_top_menu_state = self.mcp_open_top_menu.map(|_| menu_state);
            self.mcp_open_document_formatter = self.mcp_open_top_menu.map(|_| document_formatter);
            if self.mcp_open_top_menu != previous_open_menu {
                let target = self
                    .mcp_open_top_menu
                    .map(crate::top_menu_bar::MenuId::author_id);
                if let Some(target) = target {
                    if self.dispatched_target().as_deref() == Some(target) {
                        self.observed.stage_action
                            .complete_menu_open(target);
                    }
                    if target == "menu-edit"
                        && self.dispatched_target().as_deref() == Some(target)
                    {
                        self.observed.unified_undo.complete_menu_open();
                    }
                }
            }
            let atelier_open = crate::top_menu_bar::atelier_menu_open(ctx);
            let atelier_was_open = std::mem::replace(&mut self.mcp_atelier_menu_open, atelier_open);
            let atelier = crate::top_menu_bar::ATELIER_MENU_AUTHOR_ID;
            if atelier_open
                && !atelier_was_open
                && self.dispatched_target().as_deref() == Some(atelier)
            {
                self.observed.stage_action
                    .complete_menu_open(atelier);
            }
        }
        if let Some(action) = menu_action {
            let clicked_leaf = crate::top_menu_bar::take_clicked_leaf(ctx);
            let completes_when_handled = action.completes_when_handled();
            let opens_launch_dialog =
                action == crate::top_menu_bar::MenuBarAction::OpenModelSessionLaunch;
            let changed = self.dispatch_menu_action(ctx, action);
            // Without a workspace folder the launch entry opens the folder dialog instead.
            let completed = changed
                && completes_when_handled
                && (!opens_launch_dialog || self.model_launch.state.form.is_some());
            if let Some(leaf) = clicked_leaf.filter(|_| completed) {
                crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, &leaf);
            }
            // A leaf activation completes the owning dropdown interaction. Close the actual egui popup
            // and its persisted MCP bridge state in this same frame so the resulting surface is visible
            // and the next inspection cannot resurrect an obscuring stale menu.
            self.close_open_top_menu_after_leaf(ctx);
            if changed {
                ctx.request_repaint();
            }
        }
        self.render_undo_history_inspector(ctx);

        // The header row carries (left) the "Handshake" identity and (right) the theme toggle.
        egui::TopBottomPanel::top("handshake_title_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                self.title_identity(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = match self.current_theme {
                        HsTheme::Dark => "Light",
                        HsTheme::Light => "Dark",
                    };
                    let id = unsafe { egui::Id::from_high_entropy_bits(THEME_TOGGLE_NODE_ID) };
                    let response = motion_preference::theme_toggle(ui, id, label);
                    accessibility::emit_interactive_node(
                        ui.ctx(),
                        response.id,
                        THEME_TOGGLE_AUTHOR_ID,
                    );
                    if response.clicked() {
                        self.current_theme = self.current_theme.toggled();
                        // As in Settings, so that the next settings load keeps the choice.
                        self.edit_setting(handshake_app_state_settings::Edit::Theme(self.current_theme.into()));
                        ui.ctx().request_repaint();
                    }
                });
            });
        });

        // ── Top project-tabs strip (MT-011) ─────────────────────────────────────────────────────────
        // Sits directly below the title bar and above the pane grid. Switching a project tab drives
        // `active_project_id`; the layout-persistence lifecycle (below) then saves the leaving project's
        // layout and loads the entered project's layout on the next frame. Colors come from the active
        // MT-003 theme tokens so the strip flips dark<->light with the rest of the shell.
        let switch_request = self.show_project_tabs(ctx);
        if let Some(new_project_id) = switch_request {
            // A non-active project tab was clicked: perform the save-old / set-active transition. The
            // entered project's layout LOADS on the next frame via the lifecycle (loaded != active).
            if self.open_workspace(&new_project_id) {
                ctx.request_repaint();
            }
        }
        if !self.workspace_is_open() {
            ctx.request_repaint();
            return;
        }

        // WP-KERNEL-012 MT-088 (§5.8.5 HARD): the status-bar health segment is the global backend
        // indicator. When the debounced backend-down state is set it shows an explicit, FINITE
        // "Disconnected" indicator (NOT a perpetual spinner and NOT a hang — AC-008-4 / RISK-008-3),
        // computed once in `status_bar_health_text()` so the rendered label and the test accessor cannot
        // drift. The segment is a live AccessKit `Status` node, so the degraded state is perceivable by
        // the operator AND a swarm agent reading the tree.
        let status_text = self.backend_status_text();
        // The health segment is hidden iff the operator hid it via the status-bar menu (MT-021).
        let health_hidden = self.statusbar_hidden.contains("health");
        // WP-KERNEL-012 MT-071: the live editor file-metadata segment cluster reads the FOCUSED code
        // document's metadata this frame (None hides it — AC-005). Resolved BEFORE the panel closure so
        // the immutable bus/registry reads do not overlap the `&mut self` status-bar segment borrow.
        let editor_segment_state = self.editor_segment_state(ctx);
        let (status_action, editor_segment_action) =
            egui::TopBottomPanel::bottom("handshake_status_bar")
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        let action = if health_hidden {
                            // Hidden segment: render a neutral non-interactive placeholder so the bar is
                            // never blank (and the segment can still be restored via a settings surface).
                            ui.label("");
                            None
                        } else {
                            self.status_bar_segment(ui, &status_text)
                        };
                        // MT-030: the quick-switcher nav-status segment (the editor-pane typed seam)
                        // renders here when present so the seam outcome is PERCEIVABLE (rendered label +
                        // live AccessKit node) after the overlay closes; a no-op when no nav status is set.
                        self.quick_switcher_nav_status_segment(ui);
                        self.layout_save_status_segment(ui);
                        self.settings_problem_segment(ui);
                        let undo_ctx = self.frame_ctx.as_ref().unwrap_or(ctx);
                        self.mt035_undo_status_segment(ui, undo_ctx);
                        self.language_status_segment(ui);
                        self.problems_segment(ui);
                        self.terminal_launch_status_segment(ui);
                        self.show_model_launch_status(ui);
                        // WP-KERNEL-012 MT-071: mount the five editor file-metadata segments (LanguageMode
                        // / EOL / Indent / Encoding / RenderWhitespace) in the RIGHT cluster of the LIVE
                        // status bar (NOT a standalone harness). They render only when a code pane is
                        // focused; the returned typed action is applied to the doc model after the panel
                        // closes (so no `&mut` to the panel is held inside the egui closure).
                        let editor_action = ui
                            .with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                EditorStatusSegments::new(editor_segment_state.clone()).show(ui)
                            })
                            .inner;
                        (action, editor_action)
                    })
                    .inner
                })
                .inner;
        if let Some(action) = status_action {
            if self.apply_status_bar_action(ctx, "health", &status_text, action) {
                ctx.request_repaint();
            }
        }
        if let Some(action) = editor_segment_action {
            if self.apply_editor_segment_action(ctx, action) {
                ctx.request_repaint();
            }
        }

        // Persistent Handpick header and attached results retain the search intent facade.
        self.drive_search_rail(ctx);

        // ── Bottom drawer stash shelf (MT-023, C6) ───────────────────────────────────────────────────
        // ORDER: drawer -> rail -> central -- do not reorder. Registered AFTER the rail so it stacks
        // ABOVE the rail (this codebase's egui registration-order convention: the later bottom panel is
        // higher), then BEFORE the CentralPanel so the open drawer compresses the tile area upward
        // without overlapping it (AC-023-9). The always-visible affordance tab toggles the drawer; when
        // open the shelf shows the four typed cards (Agenda/Mail/Lists/Notes) fed by off-thread fetches.
        self.drive_drawer(ctx);

        self.reserve_memory_notice(ctx);

        // ── Apply a pending pop-out request (MT-008) ───────────────────────────────────────────────
        // A request set by `request_pop_out` (future MT-019 pane-header action / test / out-of-process
        // driver) is applied here, at the top of the frame, BEFORE the layout renders, so the detached
        // viewport is created cleanly and the split layout draws the placeholder this same frame. The
        // pane's record is NOT removed from the registry — only its render destination changes.
        let pop_out_request = if self.capturing_snapshot { None } else { self.pop_out_request.take() };
        if let Some(pane_id) = pop_out_request {
            // Only pop out a pane that actually exists in the registry and is not already popped out.
            let exists = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned")
                .get(&pane_id)
                .is_some();
            if exists && !self.popout_manager.is_popped_out(&pane_id) {
                // Open the window near the current pointer if known, else at the fallback position.
                let pos = ctx
                    .pointer_latest_pos()
                    .unwrap_or(crate::popout_window::FALLBACK_POPOUT_POS);
                // A pane that was popped out before goes back to the place its window had.
                let mut geometry = crate::person_view::window_place(ctx, &pane_id)
                    .unwrap_or_else(|| PopOutGeometry::at(pos));
                if !ctx.embed_viewports() {
                    geometry = geometry.on_a_screen(ctx.pixels_per_point());
                }
                self.popout_manager.pop_out(pane_id, geometry);
            }
        }

        // ── Left activity rail (MT-014) ─────────────────────────────────────────────────────────────
        // The collapsible SidePanel::left holds (collapsed) the activity icon strip or (open) the full
        // project tree + quick links + stash/agenda/mail/notes affordances. It is rendered AFTER the top
        // strips and BEFORE the central pane grid, so egui carves it from the left edge of the remaining
        // area. Colors come from the active MT-003 theme tokens so the rail flips dark<->light.
        //
        // Point the project tree at the active workspace each frame (a no-op if unchanged); when the
        // workspace changes this spawns the async document/canvas load on the cloned runtime handle. In
        // the headless/test shell there is no multi-thread runtime, so the tree renders from
        // directly-seeded content instead (set via `left_rail_mut().project_tree.set_content`).
        if let Some(handle) = self.runtime_handle.clone() {
            let active_project = self.active_project_id.clone();
            self.left_rail
                .project_tree
                .set_workspace(&active_project, &handle);
            if !(self.left_rail_open && self.left_rail.state.files_open) {
                self.left_rail.project_tree.hidden();
            } else if !self.capturing_snapshot {
                let saves = crate::rich_editor::wikilinks::runtime::backlinks_revision(ctx, &active_project);
                if let Some(wait) = self.left_rail.project_tree.refresh_when_due(saves, &handle) {
                    ctx.request_repaint_after(wait);
                }
            }
        }
        // Drain the shell event bus (MT-014 FIX-B) BEFORE rendering so a document/canvas/bookmark
        // deleted from another surface disappears from the tree this frame with no stale row.
        if self.drain_shell_events() > 0 {
            ctx.request_repaint();
        }
        // Drain any delivered async tree-load result before rendering this frame (non-blocking).
        self.left_rail.project_tree.poll();
        let active_tree_resource = self.active_pane.as_ref()
            .and_then(|pane| self.tab_bar_states.get(pane))
            .and_then(|bar| bar.tabs.get(bar.active_index))
            .and_then(|tab| tab.content_id.as_deref().and_then(|id| match &tab.pane_type {
                PaneType::Workspace | PaneType::LoomWikiPage => Some(format!("rich-document:{id}")),
                PaneType::AtelierEditor => Some(format!("canvas:{id}")),
                PaneType::LoomBlock => Some(format!("loom-block:{id}")),
                _ => None,
            }));
        self.left_rail.project_tree.cabinet_reveal_resource(active_tree_resource.as_deref());

        let rail_palette = self.current_theme.palette();
        let left_rail_colors = LeftRailColors {
            icon_bg: rail_palette.surface,
            icon_hover_bg: rail_palette.raised_bg(),
            icon_active_bg: rail_palette.accent_soft,
            icon_text: rail_palette.text,
            row_bg: rail_palette.surface,
            row_hover_bg: rail_palette.raised_bg(),
            row_text: rail_palette.text,
            group_text: rail_palette.text_subtle,
            muted_text: rail_palette.text_subtle,
            error: rail_palette.error_text,
            project_prefix: rail_palette.text_subtle,
        };
        let quick_link_entries = self.build_quick_link_entries();
        let rail_open = self.left_rail_open;
        // The collapsed rail is just the icon strip (~40px incl. padding); the open rail is resizable
        // from a 200px default. min_width keeps the icon strip visible in both states.
        // The open rail starts at the width it was given, also after it was the icon strip.
        if rail_open
            && egui::containers::panel::PanelState::load(ctx, egui::Id::new("left-rail"))
                .is_some_and(|shown| shown.rect.width() < 180.0)
        {
            crate::person_view::forget_shown_width(ctx, "left-rail");
        }
        let rail_width = crate::person_view::panel_width(ctx, "left-rail", 220.0);
        let explorer_shown = rail_open && self.left_rail.state.files_open;
        let mut explorer_actions = Vec::new();
        let rail_event = {
            let left_rail = &mut self.left_rail;
            let explorer = &mut self.code_files.explorer;
            let explorer_workspace = self.active_project_id.as_str();
            let index_line = self.code_files.index.line(explorer_workspace);
            let rail = egui::SidePanel::left("left-rail")
                .resizable(rail_open)
                .min_width(if rail_open { 180.0 } else { 40.0 })
                .default_width(if rail_open { rail_width } else { 40.0 })
                .show(ctx, |ui| {
                    if explorer_shown {
                        explorer_actions = explorer.show(ui, explorer_workspace, &index_line);
                    }
                    left_rail.show(ui, rail_open, &quick_link_entries, left_rail_colors)
                });
            if rail_open {
                crate::person_view::keep_panel_width(ctx, "left-rail", rail.response.rect.width(), 220.0);
            }
            rail.inner
        };
        if let Some(event) = rail_event {
            if self.apply_left_rail_event(ctx, event) {
                ctx.request_repaint();
            }
        }
        self.apply_explorer_actions(ctx, explorer_actions);
        // MT-020 explorer-row rename: drain any delivered PATCH result, then render the rename dialog.
        self.drive_rename(ctx);
        self.drive_dirty_code_tab_close_dialog(ctx);
        self.drive_new_note_close_dialog(ctx);
        self.drive_code_files(ctx);
        self.drive_problems(ctx);
        // MT-125 canonical workspace-root recovery: FILE > Open Workspace and launch-time no-root
        // blockers open this in-app, AccessKit-addressable binding dialog.
        self.drive_workspace_root_dialog(ctx);
        // MT-101 model-session launch: render the compact one-shot launch dialog opened from RUN/palette
        // and drain the off-thread `/jobs` result without blocking the UI thread.
        self.drive_model_launch(ctx);
        // ── CKC / Atelier melt-together: drag-source panel + Route-to-Stage drain + Stage pane (MT-033) ──
        // Rendered AFTER the left rail and BEFORE the CentralPanel borrow-split, so egui carves the right
        // edge (Atelier drag source) and the bottom edge (Stage pane) from the remaining area before the
        // central 2x2 pane grid claims the rest (the same edge-panel-before-central convention the left
        // rail / drawer / search-rail use). This is what makes the MT-033 surfaces REACHABLE in the running
        // product (not only in standalone test harnesses): the drag source can be dragged FROM, and a
        // dispatched Route-to-Stage command (palette or context menu) is DRAINED into the visible pane.
        self.drive_ckc_interop(ctx);
        self.drive_new_note_saves(ctx);
        self.drive_rich_document_load(ctx);
        self.show_rich_document_load_failure(ctx);
        self.sync_active_tab_records();

        // Split the borrow of `self` up-front so the CentralPanel closure can hold a `&mut` to the
        // split state (weights/drag/active pane) AND a `&` to the factories + registry at the same
        // time. The registry is the single source of truth (MT-005); MT-006 partitions the central
        // panel into a 2x2 grid with two draggable/keyboard-resizable dividers around it.
        let registry = &self.pane_registry;
        let factories = &self.factories;
        let split_weights = &mut self.split_weights;
        let active_pane = &mut self.active_pane;
        let tab_bar_states = &mut self.tab_bar_states;
        // Catch-all factory for any PaneType without a dedicated entry: the empty-label Placeholder
        // key registered in build_default_factories.
        let fallback_key = PaneType::Placeholder(String::new());

        // Snapshot the popped-out pane set so the CentralPanel's `is_popped_out` predicate can borrow
        // it by `&` while `popout_manager` is reserved for the post-frame `show_all` (&mut). Merge-back
        // clicks collected by the placeholder are applied to the manager after the CentralPanel closes.
        let popped_out: std::collections::HashSet<PaneId> =
            self.popout_manager.popped_out_ids().into_iter().collect();
        let mut merge_requests: Vec<PaneId> = Vec::new();
        // MT-013: pane-header Lock/Unlock clicks collected from the split layout this frame, applied to
        // the registry's LockState after the CentralPanel closes (single source of truth for pane
        // state). The active module is read once for the tab-chip module/type badge.
        let mut lock_requests: Vec<PaneId> = Vec::new();
        // MT-020: "Pop Out" chosen from a pane-tab or pane-header context menu, collected from the split
        // layout this frame, applied via `request_pop_out` after the CentralPanel closes (MT-008).
        let mut pop_out_requests: Vec<PaneId> = Vec::new();
        let mut tab_close_requests: Vec<TabCloseRequest> = Vec::new();
        let active_module = self.module_switcher.active();

        let palette = self.current_theme.palette();
        let tab_colors = TabBarColors {
            active_bg: palette.accent_soft,
            inactive_bg: palette.surface,
            text: palette.text,
            accent: palette.accent,
            drop_highlight: palette.accent_soft,
        };
        // MT-013 pane-header colors from the same MT-003 theme tokens so the header (active-tab title +
        // lock control) flips dark<->light with the rest of the shell.
        let header_colors = PaneHeaderColors {
            bg: palette.surface,
            title: palette.text,
            lock_text: palette.text_subtle,
            lock_bg: palette.raised_bg(),
            lock_hover_bg: palette.accent_soft,
            locked_accent: palette.accent,
        };
        let mut pane_status: HashMap<PaneId, PaneStatus> = {
            let pane_ids = registry
                .lock()
                .map(|guard| guard.pane_ids())
                .unwrap_or_default();
            let bus = crate::interop::InteractionBus::get_or_init(ctx);
            crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                pane_ids
                    .into_iter()
                    .map(|pane_id| {
                        let undo_count = b.local_undo_count(&pane_id);
                        (pane_id, PaneStatus { undo_count, note_save: None })
                    })
                    .collect()
            })
            .unwrap_or_default()
        };
        for (pane_id, bar) in tab_bar_states.iter() {
            if let Some(TabState { pane_type: PaneType::LoomWikiPage, content_id, .. }) = bar.active() {
                let id = content_id.as_deref().unwrap_or_default();
                pane_status.entry(pane_id.clone()).or_default().note_save =
                    self.editor_mounts.rich_documents.note_save_state(id);
            }
        }
        // The placeholder tile's label + Merge Back button paint with the active theme's text token.
        let placeholder_text = palette.text;

        egui::CentralPanel::default().show(ctx, |ui| {
            // SplitLayoutWidget renders the current pane slots into their split rects and dividers.
            // The pane render path keeps LIVE AccessKit emission (MT-025): the emit callback is
            // invoked once per pane inside its egui scope, so panes remain findable out-of-process
            // by author_id and the MT-025 live-tree tests still pass. A pane that is popped out
            // (MT-008) renders a PopOutPlaceholder tile here instead of its tab bar + body; a Merge
            // Back click is collected into `merge_requests` and applied after the panel closes.
            SplitLayoutWidget::show(
                ui,
                split_weights,
                active_pane,
                registry,
                tab_bar_states,
                tab_colors,
                active_module,
                header_colors,
                &palette,
                &pane_status,
                &mut lock_requests,
                &mut pop_out_requests,
                &mut tab_close_requests,
                |pane_id| popped_out.contains(pane_id),
                &mut merge_requests,
                placeholder_text,
                |pane_type| {
                    factories
                        .get(pane_type)
                        .or_else(|| factories.get(&fallback_key))
                        .expect("placeholder fallback factory always registered")
                        .as_ref()
                },
                |ui_ctx, pane_egui_id, pane_author_id, role, label| {
                    accessibility::emit_pane_node(
                        ui_ctx,
                        pane_egui_id,
                        pane_author_id,
                        role,
                        label,
                    );
                },
            );
        });

        // The split host only emits close intent. Reconcile here, where dirty confirmation, document
        // panel lifetime, and LSP close are all available as one atomic host responsibility.
        if self.pending_dirty_code_tab_close.is_none() {
            // WP-KERNEL-012 MT-079 V5: bind the canonical Argus close click to the durable host-mount
            // observer BEFORE the tab is removed, so the exact closed identity + sibling baseline are
            // captured from live state rather than reconstructed after the fact.
            let close_target = self
                .dispatched_target()
                .filter(|target| Self::parse_tab_close_author_id(target).is_some());
            if let Some(target) = close_target {
                if let Some((pane_id, index)) = Self::parse_tab_close_author_id(&target) {
                    let pane_id = PaneId::from(pane_id.as_str());
                    if tab_close_requests
                        .iter()
                        .any(|request| request.pane_id == pane_id && request.tab_index == index)
                    {
                        self.begin_close_tab(&target, &pane_id, index);
                    }
                }
            }
            let stable_targets = tab_close_requests.into_iter().filter_map(|request| {
                self.tab_bar_states
                    .get(&request.pane_id)
                    .and_then(|bar| bar.tabs.get(request.tab_index))
                    .map(|tab| PendingTabCloseTarget {
                        pane_id: request.pane_id,
                        pane_type: tab.pane_type.clone(),
                        content_id: tab.content_id.clone(),
                    })
            });
            self.pending_tab_close_batch.extend(stable_targets);
            self.resume_pending_tab_close_batch();
        }

        // ── MT-028: drain typed Notes-search navigation requests ─────────────────────────────────────
        // Each request carries the exact mounted origin, workspace, block id, and content type. Never
        // retarget through mutable global focus: a `view_def` reopens Block Collections at that saved
        // id, while every ordinary result opens Loom Block on the originating pane.
        let open_block_requests: Vec<crate::loom_search_v2::LoomSearchOpenRequest> = self
            .loom_search_v2_shared
            .lock()
            .map(|mut s| std::mem::take(&mut s.open_requests))
            .unwrap_or_default();
        let current_workspace = self
            .left_rail
            .project_tree
            .workspace_id()
            .map(str::to_owned)
            .or_else(|| {
                (!self.active_project_id.is_empty()).then(|| self.active_project_id.clone())
            });
        for request in open_block_requests {
            if current_workspace.as_deref() != Some(request.workspace_id.as_str())
                || !self.tab_bar_states.contains_key(&request.origin_pane_id)
            {
                continue;
            }
            let pane_type = if request.content_type == "view_def" {
                Self::block_collections_pane_type()
            } else {
                page_of(PaneType::LoomBlock, Some(&request.block_id))
            };
            let pane_type_label = pane_type.label();
            let origin_pane_id = request.origin_pane_id.clone();
            let block_id = request.block_id.clone();
            if self.open_content_on_pane(origin_pane_id.clone(), pane_type, Some(request.block_id))
            {
                // MT-028: record the exact canonical navigation this shell performed so the durable
                // result-navigation observer can terminalize on authoritative routed state instead of
                // on a merely-present tab it did not cause.
                self.observed.routed_search_result = Some(search_result_open::Routed {
                    block_id,
                    content_type: request.content_type.clone(),
                    pane_id: origin_pane_id.as_ref().to_owned(),
                    pane_type_label,
                });
            }
        }

        // ── MT-029: drain Find-in-Files open-hit requests into the appropriate open path ─────────────
        // A result-row click in the in-product Find-in-Files pane pushed the hit into the shared cell;
        // route each hit by its source_kind to the matching open path (rich document -> the document
        // editor, loom_block/file/tag_hub -> the Loom block viewer). Open-in-place, a REFERENCE — the
        // same open paths the bookmark rail + Loom Search pane use. Drained AFTER the pane host so the
        // click registered this frame opens this frame.
        self.drain_find_in_files_open_requests();

        // The Runtime Chat pane was drawn above; its button leads to the chat that is connected.
        let open_operator_chat =
            self.runtime_chat_panel.lock().is_ok_and(|mut panel| panel.take_open_operator_chat());
        if open_operator_chat && self.open_content_on_active_pane(PaneType::OperatorChatLaunch, None) {
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                ctx, crate::runtime_chat::RUNTIME_CHAT_OPEN_OPERATOR_CHAT_AUTHOR_ID,
            );
        }

        // ── WP-KERNEL-012 MT-079: drain the mounted editors' command + event channels ────────────────
        // Drained AFTER the pane host so a Save/Undo/Redo/OpenCommandPalette keypress or a wikilink/
        // backlink/tag chip click handled THIS frame is dispatched THIS frame.
        self.drive_editor_mounts(ctx);
        self.drive_shared_find(ctx);

        // MT-064 FEMS "Propose to Memory": mounted editors publish their current focus, selection, and
        // document binding before the dialog can be rendered or confirmed. This ordering is the app-level
        // gate for a proposal request that was drained at frame start and then invalidated by a same-frame
        // pane/document switch.
        self.drive_memory_proposals(ctx);

        // ── WP-KERNEL-012 MT-072 Fix 3: write a USER Alt+Z / Wrap-button / editor-wrap-toggle change back
        // into the persisted editor prefs (drained AFTER the pane host so a same-frame toggle is captured),
        // so word wrap persists across restart and a later prefs->panel sync does NOT clobber it.
        self.drain_editor_wrap_toggle();
        self.drain_editor_minimap_toggle();

        // ── Apply MT-013 pane-header Lock/Unlock requests ───────────────────────────────────────────
        // A lock click from the pane header (pointer OR out-of-process AccessKit Click) toggles the
        // pane record's LockState in the registry (single source of truth). The change is picked up by
        // the MT-009 layout change-detector below (LockState is part of the captured pane record), so
        // it persists through the debounced save with no synchronous save here.
        if !lock_requests.is_empty() {
            let mut guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            for pane_id in &lock_requests {
                if let Some(record) = guard.get_mut(pane_id) {
                    record.lock_state = match record.lock_state {
                        LockState::Locked => LockState::Unlocked,
                        LockState::Unlocked => LockState::Locked,
                    };
                }
            }
        }

        // ── Apply MT-020 pop-out requests (from a tab / pane-header context menu) ────────────────────
        // "Pop Out" chosen from the tab or pane-header menu pops the whole pane into its own OS window
        // (MT-008). Only one context menu is open at a time, so at most one request lands per frame; if
        // several somehow arrive, the last wins (the single `pop_out_request` slot). Applied at the top
        // of the next frame by the existing MT-008 pop-out lifecycle.
        if let Some(pane_id) = pop_out_requests.last() {
            // WP-KERNEL-012 MT-079 V5: attribute a canonical Argus "Pop Out" click to the durable
            // host-mount observer, carrying the EXACT pane the confirmed menu entry detaches.
            let pop_out_target = self.dispatched_target().filter(|target| {
                matches!(
                    target.as_str(),
                    host_mount::PANE_POP_OUT_TARGET | host_mount::TAB_POP_OUT_TARGET
                )
            });
            if let Some(target) = pop_out_target {
                let pane_id = pane_id.clone();
                self.begin_pop_out(&target, &pane_id);
            }
            self.request_pop_out(pane_id.clone());
        }

        // ── Apply merge-back requests, then render detached pop-out windows (MT-008) ────────────────
        // A Merge Back click from the placeholder (pointer OR out-of-process AccessKit Click) marks
        // the pop-out for close; `show_all`'s post-show drain removes it next frame so the pane
        // returns to the main split.
        for pane_id in &merge_requests {
            self.popout_manager.merge_back(pane_id);
        }

        // Render every open pop-out into its own deferred viewport. The pane is STILL in the registry,
        // so we render it through the SAME factory + tab-bar path the main split uses (one source of
        // truth). `show_all` drains entries that requested close (Merge Back button or OS close
        // button) after showing, returning the merged-back pane ids.
        let action_limit = self.action_limit();
        let registry = self.pane_registry.clone();
        let factories = &self.factories;
        let tab_bar_states = &mut self.tab_bar_states;
        let fallback_key = PaneType::Placeholder(String::new());
        // Resolve the detached-window title from the registry's surface label, so it reads
        // "Handshake – <pane_type_label>" (e.g. "Handshake – Workspace"). Falls back to the pane id
        // string only if the record vanished (defensive; should not happen while popped out).
        let title_registry = registry.clone();
        let title_for = move |pane_id: &PaneId| -> String {
            let label = title_registry
                .lock()
                .expect("pane registry mutex poisoned")
                .get(pane_id)
                .map(|r| r.pane_type.label())
                .unwrap_or_else(|| pane_id.as_ref().to_owned());
            popout_title_for(&label)
        };
        let popout_panes: std::collections::HashSet<PaneId> =
            self.popout_manager.popped_out_ids().into_iter().collect();
        let popout_documents: std::collections::HashSet<String> = popout_panes
            .iter()
            .filter_map(|pane_id| {
                tab_bar_states
                    .get(pane_id)
                    .and_then(|bar| bar.active())
                    .and_then(|tab| {
                        if !matches!(tab.pane_type, PaneType::CodeSymbol) {
                            return None;
                        }
                        let requested = tab.content_id.as_deref().unwrap_or_default();
                        Some(if self.editor_mounts.code_documents.contains(requested) {
                            requested.to_owned()
                        } else {
                            String::new()
                        })
                    })
            })
            .collect();
        let mut popout_lock_requests: Vec<PaneId> = Vec::new();
        let mut popout_tab_close_requests: Vec<TabCloseRequest> = Vec::new();
        let windows = self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let kumihimo_owner=self.kumihimo_host.clone();
        let epochs = &mut self.popout_argus_epochs;
        let capturing_snapshot = self.capturing_snapshot;
        // A detached pane drawn inside the main window belongs to the snapshot of the main window; one with
        // a window of its own has its own snapshot.
        let drawn_inside = self.frame_ctx.as_ref().is_some_and(|ctx| ctx.embed_viewports());
        let mut descriptors: HashMap<PaneId, crate::mcp::ArgusWindowDescriptor> = HashMap::new();
        // Ctrl+Shift+S pressed in a popped-out window: the pane, and whether a model pressed it.
        let mut save_as_asked: Option<(PaneId, bool)> = None;
        let mut problems_main_input = None;
        let settings_open = self.settings_open;
        let _merged_back = self
            .popout_manager
            .show_all(ctx, title_for, |ctx, _class, pane_id| {
                Self::render_popout_body(
                    ctx,
                    pane_id,
                    &registry,
                    factories,
                    &fallback_key,
                    tab_bar_states,
                    tab_colors,
                    active_module,
                    header_colors,
                    &palette,
                    &pane_status,
                    &mut popout_lock_requests,
                    &mut popout_tab_close_requests,
                );
            }, |event| {
                use crate::popout_window::PopOutLifecycle;
                if capturing_snapshot {
                    return drawn_inside && matches!(event, PopOutLifecycle::Prepare { open: true, .. });
                }
                match event {
                    PopOutLifecycle::Prepare { pane_id, viewport_id, title, open } => {
                        let window_id = crate::popout_window::argus_window_id(pane_id);
                        if !open {
                            return epochs.get(pane_id).is_some_and(|epoch| windows.get(&window_id).is_ok_and(|window| window.epoch == *epoch));
                        }
                        descriptors.insert(pane_id.clone(), crate::mcp::ArgusWindowDescriptor { window_id, viewport_id, title: title.to_owned() });
                        true
                    }
                    PopOutLifecycle::BeforeRender { pane_id, ctx, class, open, close_requested } => {
                        let window_id = crate::popout_window::argus_window_id(pane_id);
                        if class == egui::ViewportClass::Embedded { return true; }
                        // The main window's input hook does not see this window's input.
                        code_explorer_view::note_person_input(ctx, &ctx.input(|input| input.events.clone()));
                        if open {
                            let Some(descriptor) = descriptors.get(pane_id).filter(|descriptor| descriptor.viewport_id == ctx.viewport_id()) else { return true; };
                            if let Ok(epoch) = windows.register(descriptor.clone()) { epochs.insert(pane_id.clone(), epoch); }
                        }
                        if !open || close_requested {
                            windows.begin_close(&window_id);
                            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                        }
                        let own_events = ctx.input(|input| input.events.len());
                        set_window_action_limit(&windows, &window_id, action_limit);
                        if windows.pump_viewport_input(ctx, &window_id, open && !close_requested).unwrap_or(false) {
                            ctx.request_repaint();
                        }
                        let model = ctx.input(|input| input.events.len()) > own_events;
                        if registry.lock().is_ok_and(|panes| {
                            panes.get(pane_id).is_some_and(|record| record.pane_type == PaneType::Problems)
                        }) {
                            problems_main_input = Some(code_explorer_view::by_model(ctx));
                            code_explorer_view::note_model_acting(ctx, model);
                        }
                        // Taken before the editor reads it as Save: it means here what it means in the main window.
                        if open && !close_requested && !settings_open
                            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::S))
                        {
                            save_as_asked = Some((pane_id.clone(), model));
                        }
                        true
                    }
                    PopOutLifecycle::AfterRender { pane_id, ctx, title } => {
                        if let Some(main_input) = problems_main_input.take() {
                            code_explorer_view::note_model_acting(ctx, main_input);
                        }
                        if let Some(epoch) = epochs.get(pane_id) {
                            let window_id = crate::popout_window::argus_window_id(pane_id);
                            crate::mcp::screenshot::record_viewport(&windows, &window_id, *epoch, ctx, title);
                        }
                        true
                    }
                    PopOutLifecycle::CloseReady { pane_id, .. } => {
                        let window_id = crate::popout_window::argus_window_id(pane_id);
                        windows.begin_close(&window_id);
                        epochs.get(pane_id).is_none_or(|epoch| windows.get(&window_id)
                            .is_ok_and(|window| window.epoch == *epoch && windows.is_close_ready(&window_id)))
                    }
                    PopOutLifecycle::Removed { pane_id, viewport_id } => {
                        if let Some(owner)=&kumihimo_owner {
                            if let Err(error)=owner.lock().unwrap_or_else(|error|error.into_inner()).retire_viewport(viewport_id) {
                                tracing::error!(%error,"Kumihimo viewport retirement failed");
                            }
                        }
                        let window_id = crate::popout_window::argus_window_id(pane_id);
                        if let Some(epoch) = epochs.remove(pane_id) {
                            if windows.get(&window_id).is_ok_and(|window| window.epoch == epoch) {
                                windows.unregister(&window_id);
                            }
                        }
                        true
                    }
                }
            });
        if !popout_lock_requests.is_empty() {
            let mut registry = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            for pane_id in popout_lock_requests {
                if let Some(record) = registry.get_mut(&pane_id) {
                    record.lock_state = match record.lock_state {
                        LockState::Locked => LockState::Unlocked,
                        LockState::Unlocked => LockState::Locked,
                    };
                }
            }
        }
        if self.pending_dirty_code_tab_close.is_none() {
            let stable_targets: Vec<PendingTabCloseTarget<PaneType>> = popout_tab_close_requests
                .into_iter()
                .filter_map(|request| {
                    self.tab_bar_states
                        .get(&request.pane_id)
                        .and_then(|bar| bar.tabs.get(request.tab_index))
                        .map(|tab| PendingTabCloseTarget {
                            pane_id: request.pane_id,
                            pane_type: tab.pane_type.clone(),
                            content_id: tab.content_id.clone(),
                        })
                })
                .collect();
            // A close click wins over a background navigation emitted by that same rendered tab.
            for target in &stable_targets {
                if matches!(target.pane_type, PaneType::CodeSymbol) {
                    let requested = target.content_id.as_deref().unwrap_or_default();
                    let panel = self.editor_mounts.code_documents.panel_for_content_id(
                        self.editor_mounts
                            .code_documents
                            .contains(requested)
                            .then_some(requested),
                    );
                    let _ = panel.take_pending_cross_file_jump();
                }
            }
            self.pending_tab_close_batch.extend(stable_targets);
            self.resume_pending_tab_close_batch();
        }
        // Detached panes render after the docked drain. Consume only commands/navigation from the
        // document-tagged pop-out sources; unrelated feeds and retries remain once-per-frame.
        self.drive_popout_code_editor_mounts(ctx, &popout_documents, &popout_panes);
        if let Some((pane_id, model)) = save_as_asked {
            self.save_as_in_popout(ctx, &pane_id, model);
        }

        // ── Command palette overlay (MT-016) ────────────────────────────────────────────────────────
        // Rendered LAST (after the menu bar, the title/project strips, the left rail, the central pane
        // grid, and the pop-outs) so its backdrop + window sit on the Foreground order ABOVE the whole
        // workspace (AC10). The overlay owns only its transient query/selection state; it returns a
        // PaletteOutcome the shell dispatches into the existing state-mutation paths (same split as the
        // MT-015 menu bar). The shell owns the open flag, so a Run/Close outcome clears it here.
        if self.command_palette_open {
            // MT-069: pass the live command-specific editor enable context so wrong-target EditorMenu
            // palette rows are disabled even when editor panes are mounted.
            let editor_menu_enable = self.editor_menu_enable_context(ctx);
            let outcome = crate::command_palette::show(
                ctx,
                self.command_palette_open_count,
                editor_menu_enable,
            );
            match outcome {
                crate::command_palette::PaletteOutcome::Run(command_id) => {
                    self.close_command_palette();
                    if self.dispatch_palette_action(ctx, &command_id) {
                        ctx.request_repaint();
                    }
                }
                crate::command_palette::PaletteOutcome::Close => {
                    self.close_command_palette();
                    ctx.request_repaint();
                }
                crate::command_palette::PaletteOutcome::None => {}
            }
        }

        // After the palette, so that it lies above it.
        self.drive_quick_switcher(ctx);

        // ── Settings dialog overlay (MT-018) ────────────────────────────────────────────────────────
        // Rendered LAST among the overlays so its backdrop + window sit on the Foreground order ABOVE the
        // command palette + quick switcher and the whole workspace. The dialog ports
        // app/src/components/SettingsMenu.tsx: Appearance (wired theme + view mode), Keybindings (editable
        // with live conflict detection), Swarm (wired board-default-open checkbox + not-yet-wired
        // intervals), Terminal (not-yet-wired), Layout (wired reset), About (real Cargo version). Wired
        // changes persist THROUGH `PUT /workspaces/{id}/settings` (SurrealDB-authoritative) on a tokio
        // task off the egui frame thread (HBR-QUIET), debounced 500ms (red-team R2); a dialog close
        // flushes a pending save immediately (red-team MC2). Closed by default, so the default-seed live
        // tree is unchanged (MT-025 default snapshot stays at its baseline node count).
        self.drive_settings_dialog(ctx);
        self.drive_reset_layout_dialog(ctx);

        // ── Layout persistence lifecycle (MT-009 BLOCKER) ───────────────────────────────────────────
        // Runs AFTER the frame's interactions (split drag, tab reorder/active/pin, pop-out/merge) are
        // applied, so change detection sees this frame's final layout. Refresh the monitor extent from
        // egui so the restore clamp uses the real desktop bounds; fall back to the generous default if
        // egui has not reported a monitor size yet (headless).
        if let Some(monitor) = ctx.input(|i| i.viewport().monitor_size) {
            if monitor.x > 0.0 && monitor.y > 0.0 {
                self.monitor_extent = egui::Rect::from_min_size(egui::Pos2::ZERO, monitor);
            }
        }
        self.drive_layout_saving(ctx);

        // WP-KERNEL-012 MT-088: an OUTSTANDING backend interaction (a layout load / debounced save in
        // flight, or a `/health` re-probe in flight) is now drained EVENT-DRIVEN: the worker calls
        // `ctx.request_repaint()` exactly ONCE when it delivers its result (see `spawn_layout_load`,
        // `spawn_layout_save_now`, the debounced-save spawn, and the `/health` re-probe spawn), so the
        // next frame applies it. This deliberately REPLACES the previous per-frame
        // `request_repaint_after(100ms)` poll-for-delivery cadence, which requested a repaint EVERY frame
        // while a load/save/probe was in flight — that kept the UI from ever reporting idle within
        // `Harness::run`'s bounded step budget and regressed every `Harness::run`-based pane test
        // (`max_steps`). The MT-084 heartbeat still guarantees a ~250ms idle tick, so even if a worker's
        // wake were ever lost the result is still drained within ~250ms; no busy-loop, no repaint storm.
    }

}

/// The MT-030 navigation bus: the shell IS the [`ShellNavigator`](crate::quick_switcher::ShellNavigator)
/// the quick switcher (and, later, the E5/E11 interconnection MTs) drive to open a resolved target on
/// the correct editor or panel. Content-identity arms reuse the shared
/// [`open_navigator_tab`](HandshakeApp::open_navigator_tab) primitive (de-dupe + activate + focus). The
/// code-reference arm first focuses a code surface, then its async resolution opens the canonical file
/// through `open_code_document_tab_on_origin`, so no symbol-identity placeholder tab accumulates.
///
/// WP-KERNEL-012 MT-079 (E11 host-mount): the TWO editor-pane arms now open REAL mounted editors.
/// `open_document` -> the rich-text/Notes editor (`PaneType::LoomWikiPage` -> `RichEditorPaneMount`);
/// `open_code_symbol` -> the code editor (`PaneType::CodeSymbol` -> `CodeEditorPaneMount`). Both editor
/// factories are now REGISTERED over their former `PlaceholderPaneFactory` entries (see
/// `install_editor_mounts`), so these arms open + focus live editor panes.
impl crate::quick_switcher::ShellNavigator for HandshakeApp {
    fn focus_pane_by_id(&mut self, pane_id: &str) -> crate::quick_switcher::NavDispatchOutcome {
        let Some(canonical) = self
            .tab_bar_states
            .keys()
            .find(|candidate| candidate.as_ref() == pane_id)
            .cloned()
        else {
            return crate::quick_switcher::NavDispatchOutcome::NoTargetPane;
        };
        self.active_pane = Some(canonical);
        crate::quick_switcher::NavDispatchOutcome::Opened {
            surface: "Pane focus".to_owned(),
        }
    }

    fn open_code_symbol_in_pane(
        &mut self,
        pane_id: &str,
        symbol_entity_id: &str,
    ) -> crate::quick_switcher::NavDispatchOutcome {
        self.show_code_symbol_in_pane(pane_id, symbol_entity_id)
    }

    fn open_code_location_in_pane(
        &mut self,
        pane_id: &str,
        symbol_entity_id: &str,
        byte_offset: usize,
    ) -> crate::quick_switcher::NavDispatchOutcome {
        self.show_code_location_in_pane(pane_id, symbol_entity_id, byte_offset)
    }

    fn open_loom_block_in_pane(
        &mut self,
        pane_id: &str,
        block_id: &str,
    ) -> crate::quick_switcher::NavDispatchOutcome {
        let label = self
            .nav_pending_label
            .clone()
            .unwrap_or_else(|| block_id.to_owned());
        match self.open_navigator_tab_in_pane(
            pane_id,
            PaneType::LoomBlock,
            block_id.to_owned(),
            &label,
        ) {
            Some(surface) => crate::quick_switcher::NavDispatchOutcome::Opened { surface },
            None => crate::quick_switcher::NavDispatchOutcome::NoTargetPane,
        }
    }

    fn open_document(&mut self, document_id: &str) -> crate::quick_switcher::NavDispatchOutcome {
        self.ensure_rich_document_workspace();
        // WP-KERNEL-012 MT-079 (AC-079-4): the rich-text/Notes editor pane is now MOUNTED
        // (PaneType::LoomWikiPage -> RichEditorPaneMount), so this arm opens + focuses the REAL editor
        // pane. Open the document on the Notes
        // surface through the SAME tab-open primitive every other arm uses (de-dupe + activate + focus).
        let label = self
            .nav_pending_label
            .clone()
            .unwrap_or_else(|| document_id.to_owned());
        match self.open_navigator_tab(PaneType::LoomWikiPage, document_id.to_owned(), &label) {
            Some(surface) => {
                if let Some((pane_id, active_document_id)) = self.active_rich_document_binding() {
                    if active_document_id == document_id {
                        self.editor_mounts
                            .rich_documents
                            .set_active_view(Some(document_id), Some(&pane_id));
                    }
                }
                let rich_state = self.rich_state_for_document(Some(document_id));
                if let Ok(mut rich) = rich_state.lock() {
                    rich.request_editor_focus();
                }
                crate::quick_switcher::NavDispatchOutcome::Opened { surface }
            }
            None => crate::quick_switcher::NavDispatchOutcome::NoTargetPane,
        }
    }

    fn open_loom_block(&mut self, block_id: &str) -> crate::quick_switcher::NavDispatchOutcome {
        if page_of(PaneType::LoomBlock, Some(block_id)) == PaneType::LoomWikiPage {
            let outcome = self.open_document(block_id);
            self.editor_mounts.secondary.sidebar.show_block(block_id);
            return outcome;
        }
        let label = self
            .nav_pending_label
            .clone()
            .unwrap_or_else(|| block_id.to_owned());
        match self.open_navigator_tab(PaneType::LoomBlock, block_id.to_owned(), &label) {
            Some(surface) => crate::quick_switcher::NavDispatchOutcome::Opened { surface },
            None => crate::quick_switcher::NavDispatchOutcome::NoTargetPane,
        }
    }

    fn open_block_collection_view(
        &mut self,
        view_block_id: &str,
    ) -> crate::quick_switcher::NavDispatchOutcome {
        let label = self
            .nav_pending_label
            .clone()
            .unwrap_or_else(|| view_block_id.to_owned());
        match self.open_navigator_tab(
            Self::block_collections_pane_type(),
            view_block_id.to_owned(),
            &label,
        ) {
            Some(surface) => {
                self.editor_mounts.secondary.collection.show(view_block_id);
                crate::quick_switcher::NavDispatchOutcome::Opened { surface }
            }
            None => crate::quick_switcher::NavDispatchOutcome::NoTargetPane,
        }
    }

    fn open_code_symbol(
        &mut self,
        symbol_entity_id: &str,
    ) -> crate::quick_switcher::NavDispatchOutcome {
        self.open_code_symbol_in_front(symbol_entity_id)
    }

    fn open_work_packet(&mut self, wp_id: &str) -> crate::quick_switcher::NavDispatchOutcome {
        let label = self
            .nav_pending_label
            .clone()
            .unwrap_or_else(|| wp_id.to_owned());
        match self.open_navigator_tab(PaneType::KernelDcc, format!("WP:{wp_id}"), &label) {
            Some(surface) => crate::quick_switcher::NavDispatchOutcome::Opened { surface },
            None => crate::quick_switcher::NavDispatchOutcome::NoTargetPane,
        }
    }

    fn open_micro_task(
        &mut self,
        mt_id: &str,
        wp_id: Option<&str>,
    ) -> crate::quick_switcher::NavDispatchOutcome {
        let label = self
            .nav_pending_label
            .clone()
            .unwrap_or_else(|| mt_id.to_owned());
        let content_id = format!("MT:{}:{mt_id}", wp_id.unwrap_or_default());
        match self.open_navigator_tab(PaneType::KernelDcc, content_id, &label) {
            Some(surface) => crate::quick_switcher::NavDispatchOutcome::Opened { surface },
            None => crate::quick_switcher::NavDispatchOutcome::NoTargetPane,
        }
    }

    fn open_user_manual_page(&mut self, slug: &str) -> crate::quick_switcher::NavDispatchOutcome {
        let label = self
            .nav_pending_label
            .clone()
            .unwrap_or_else(|| slug.to_owned());
        match self.open_navigator_tab(PaneType::UserManual, slug.to_owned(), &label) {
            Some(surface) => crate::quick_switcher::NavDispatchOutcome::Opened { surface },
            None => crate::quick_switcher::NavDispatchOutcome::NoTargetPane,
        }
    }

    fn open_wiki_page(&mut self, projection_id: &str) -> crate::quick_switcher::NavDispatchOutcome {
        self.open_wiki_tab(projection_id)
    }
}

pub(crate) fn model_is_acting(ctx: &egui::Context) -> bool {
    code_explorer_view::by_model(ctx)
}

fn set_window_action_limit(windows: &crate::mcp::WindowSnapshotRegistry, id: &str, budget: usize) {
    if let Ok(window) = windows.get(id) {
        window.channel.lock().unwrap_or_else(|e| e.into_inner()).set_burst_limit(budget);
    }
}

fn raw_input_contains_operator_mutation(raw_input: &egui::RawInput) -> bool {
    raw_input.events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Cut
                | egui::Event::Text(_)
                | egui::Event::Paste(_)
                | egui::Event::Ime(egui::ImeEvent::Commit(_))
                | egui::Event::AccessKitActionRequest(_)
                | egui::Event::Key { pressed: true, .. }
                | egui::Event::PointerButton { .. }
                | egui::Event::PointerMoved(_)
                | egui::Event::MouseMoved(_)
                | egui::Event::MouseWheel { .. }
                | egui::Event::Touch { .. }
        )
    })
}

static STARTUP_CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Start the clock of [`log_startup_step`]. `main` calls it first.
pub fn start_startup_clock() {
    let _ = STARTUP_CLOCK.set(std::time::Instant::now());
}

/// One log line per step up to the first frame, so a slow start shows where its time went. Silent in tests
/// and hosts that did not start the clock.
pub fn log_startup_step(step: &str) {
    if let Some(start) = STARTUP_CLOCK.get() {
        tracing::info!(since_start_ms = start.elapsed().as_millis() as u64, step, "startup step");
    }
}

/// After a move to a screen with another scale the window can be larger than that screen: Windows and
/// the window library each enlarge it. Bring it back within the screen, once per change of scale.
fn fit_window_after_scale_change(ctx: &egui::Context) {
    let (scale, monitor, inner, fills_screen) = ctx.input(|input| {
        let window = input.viewport();
        (window.native_pixels_per_point, window.monitor_size, window.inner_rect,
            window.maximized == Some(true) || window.fullscreen == Some(true))
    });
    let Some(scale) = scale else { return };
    let id = egui::Id::new("hsk.window.last-scale");
    let previous = ctx.data_mut(|data| {
        let previous = data.get_temp::<f32>(id);
        data.insert_temp(id, scale);
        previous
    });
    let (Some(monitor), Some(inner)) = (monitor, inner) else { return };
    if fills_screen || previous.is_none_or(|previous| previous == scale) {
        return;
    }
    let size = inner.size();
    if size.x > monitor.x || size.y > monitor.y {
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size.min(monitor * 0.9)));
    }
}

impl eframe::App for HandshakeApp {

    /// MT-027 live steering: inject any model actions queued by the MCP server into THIS frame's input,
    /// BEFORE egui processes the frame, so a connected out-of-process client steers the running shell.
    /// `raw_input_hook` is eframe's supported pre-frame seam; pushing `AccessKitActionRequest` / `Text`
    /// events here is exactly the path the in-process steering test proves.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if raw_input.viewport_id == egui::ViewportId::ROOT {
            code_explorer_view::note_model_acting(ctx, false);
            let windows = self.mcp_window_registry();
            windows.install_output_plugin(ctx);
            if windows.divider_witness.is_active() { ctx.enable_accesskit(); }
        }
        // A queued action is checked against the tree of the frame just before this one. If that frame
        // published none, the action waits: this frame then ends with a pass.
        let tree_is_current = raw_input.viewport_id != egui::ViewportId::ROOT
            || self.mcp_server.is_none()
            || self.mcp_window_registry().take_previous_frame_published();
        let operator_mutation_in_frame = raw_input_contains_operator_mutation(raw_input);
        let action_limit = self.action_limit();
        code_explorer_view::note_person_input(ctx, &raw_input.events);
        let fresh_snapshot = match self.mcp_snapshot.lock() {
            Ok(snapshot) => snapshot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let events = match self.mcp_action_channel.lock() {
            Ok(mut chan) => {
                chan.set_burst_limit(action_limit);
                if operator_mutation_in_frame {
                    chan.reject_queued_for_operator_input();
                    Vec::new()
                } else if !tree_is_current {
                    Vec::new()
                } else {
                    chan.drain_revalidated_into_live_events(&fresh_snapshot, ctx, raw_input.viewport_id)
                }
            }
            Err(poisoned) => {
                let mut chan = poisoned.into_inner();
                chan.set_burst_limit(action_limit);
                if operator_mutation_in_frame {
                    chan.reject_queued_for_operator_input();
                    Vec::new()
                } else if !tree_is_current {
                    Vec::new()
                } else {
                    chan.drain_revalidated_into_live_events(&fresh_snapshot, ctx, raw_input.viewport_id)
                }
            }
        };
        if !events.is_empty() {
            self.mcp_window_registry().note_model_acted();
            code_explorer_view::note_model_acting(ctx, true);
            raw_input.events.extend(events);
        }
    }

    /// WP-KERNEL-012 MT-094 (§6.13.3 clean-shutdown rule, AC-014-4): on a clean Handshake exit, send the
    /// explicit `Shutdown` control message to the Palmistry watcher so it exits cleanly and records NO
    /// crash (a clean shutdown is NOT a crash). eframe calls this once on shutdown (after `save`). Taking
    /// the handle here attempts bounded shutdown and reap; `Drop` attempts a backstop if `on_exit` is
    /// skipped. The observed outcome retains acknowledgement, exit and reap facts. App-owned Tokio tasks are drained
    /// before their runtime is dropped, avoiding shutdown-time background panics in headless and GUI
    /// teardown paths.
    fn on_exit(&mut self) {
        self.finish_unsaved_code();
        self.store_unsaved_text_before_exit();
        self.store_layout_before_exit();
        self.shutdown_kumihimo();
        self.shutdown_runtime_once();
        if let Some(handle) = self.palmistry.take() {
            let diagnostic_session_id = self.diag_session.as_ref().map(|session| session.session_id.as_str());
            let watcher_pid = handle.child_id();
            let watcher_launch_process_instance_id = handle.signed_ready()
                .map(|ready| ready.identity.process_instance_id);
            tracing::info!(
                ?diagnostic_session_id, watcher_pid, ?watcher_launch_process_instance_id,
                "requesting owned Palmistry shutdown"
            );
            let outcome = handle.shutdown();
            tracing::info!(
                ?diagnostic_session_id, watcher_pid, ?watcher_launch_process_instance_id, ?outcome,
                "owned Palmistry shutdown observation"
            );
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // WP-KERNEL-012 MT-084 (D2 internal_diagnostics, Tier 2 — UI-thread heartbeat, §5.8.2).
        //
        // Bump the heartbeat FIRST, at the very TOP of `update`, BEFORE `self.ui(ctx)`. This ordering
        // is deliberate and load-bearing: the counter advances for THIS frame even if `self.ui(ctx)`
        // below later panics or hangs. So a freeze INSIDE `ui()` surfaces as a STALE heartbeat (the
        // counter stopped advancing) — which is exactly the signal Palmistry (Tier 3) detects from
        // outside the hung process (RISK-004-4: the bump must be on the UI thread, on the frame path).
        //
        // The write is wait-free + allocation-free: a single seqlock store of two integers into the
        // MT-081 ring header (no record-buffer lock, no `format!`, no heap alloc — RISK-004-3). It is a
        // silent no-op when no ring writer is installed (headless/test shell — AC-004-5).
        self.bump_heartbeat();
        if self.frame_counter == 1 {
            log_startup_step("first frame");
        }
        fit_window_after_scale_change(ctx);
        if let (Some(owner),Some(capture))=(&self.kumihimo_host,_frame.native_capture_handle()) {
            let mut owner=owner.lock().unwrap_or_else(|error|error.into_inner());
            for viewport in owner.viewport_ids() {
                if let Ok(target)=capture.target(viewport) {
                    if let Err(error)=owner.bind_observed_surface(viewport,target.surface_incarnation()) {
                        tracing::error!(%error,"Kumihimo observed surface binding rejected");
                    }
                }
            }
        }
        let windows = self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if ctx.viewport_id() == egui::ViewportId::ROOT {
            use crate::mcp::screenshot::divider_frame::WitnessPass;
            let pass = windows.divider_witness.begin_pass(ctx, _frame.native_capture_handle());
            WitnessPass::start(ctx, pass);
        }
        if self.workspaces.editor.is_none() {
            crate::mcp::screenshot::update_live_frame_capture(
                &windows, crate::mcp::MAIN_WINDOW_ID, ctx,
            );
        }
        self.poll_worksurface_snapshot();
        let open = self.palmistry.is_some().then(|| self.open_workspace_binding()).flatten();
        if let Some(handle) = self.palmistry.as_mut() {
            crate::diagnostics::drain_palmistry_child_watch_commands(handle);
            if let (Some(account), Some(rt)) = (self.local_account.context(), &self.rt) {
                crate::diagnostics::mcp_children::follow_mcp_server_processes(rt.handle(), account, &self.rich_doc_base_url);
            }
            if let (Some(provenance), Some(rt)) = (&self.diagnostic_provenance, &self.rt) {
                let admitted = open.as_ref().map(|open| (&open.account, open.workspace.as_str()));
                crate::diagnostics::palmistry_launch::advance_watcher_connection(
                    handle, rt.handle(), provenance, admitted, &self.rich_doc_base_url,
                );
            }
        }

        // Idle liveness (RISK-004-1 / AC-004-4): egui only repaints on demand, so without this an
        // idle-but-healthy app would stop bumping the counter and look frozen to Palmistry. Schedule a
        // wake at the bounded ~250ms cadence (between Palmistry's poll and the freeze threshold) so the
        // frame loop — and therefore the heartbeat — keeps ticking at >= ~4 Hz with no input. This is a
        // schedule-only call: it steals no focus and grabs no input (HBR-QUIET preserved).
        ctx.request_repaint_after(HEARTBEAT_IDLE_REPAINT_INTERVAL);

        // WP-KERNEL-012 MT-085 (D2 internal_diagnostics, Tier 2 — frame-time, §5.8.2/§5.8.4).
        //
        // Measure the WORK TIME of this frame — the wall duration of `self.ui(ctx)` (the actual
        // per-frame work), NOT the inter-frame PERIOD. This is the load-bearing design choice
        // (RISK-005-1 / AC-005-3): egui only repaints on demand, and MT-084 schedules an idle keep-alive
        // repaint every ~250ms so the heartbeat keeps advancing. If we timed the PERIOD, that idle 250ms
        // gap (time spent WAITING for the next frame, doing nothing) would look like a 250ms "slow frame"
        // and FLOOD the bounded ring with false SlowFrame events. Timing the WORK inside `update` is
        // small on an idle frame regardless of the wait, so the idle keep-alive never flags.
        let work_start = std::time::Instant::now();
        self.ui(ctx);
        let frame_work = work_start.elapsed();
        // Record the frame's work time + (debounced) emit a typed SlowFrame if it exceeded the slow
        // threshold. Allocation-free + lock-free on a fast frame (the common case); the ring write only
        // happens on a debounced slow frame. The emit goes through the OPEN MT-082 recorder, so it lands
        // in the in-process buffer (panel) AND the MT-081 ring (Palmistry) when a writer is installed.
        self.frame_timer.record_frame_live(frame_work);

        // WP-KERNEL-012 MT-086 (D2 internal_diagnostics, Tier 2 — resource counters, §5.8.2/§5.8.4).
        //
        // Sample per-process CPU%/RSS at a BOUNDED ~1s cadence (NOT every frame — RISK-006-2): on a
        // non-sampling frame this is a single `Instant` comparison and nothing else; at the bounded
        // cadence it refreshes ONLY this process's pid (RISK-006-3 — never the whole system table) and
        // emits one typed `ResourceSample` event through the OPEN MT-082 recorder (in-process buffer +
        // the MT-081 ring when a writer is installed). The single-process refresh at a ~1s cadence is
        // cheap enough to run inline on the frame without stuttering (no extra thread — AC-006-4). CPU%
        // needs the interval between two refreshes to be meaningful, which the cadence provides.
        if self.settings.state.current.resource_sampling_enabled {
            self.resource_sampler.maybe_sample_live();
        }

        // MT-027: publish the UI tree into the shared MCP snapshot slot so the server's `list_widgets`
        // returns the live tree and `click_widget`/`set_value` resolve against it. That draws the whole
        // UI a second time, so it runs only while a signed-in client asks or an action of it is open.
        // An open action also requests a repaint, so it goes on when the UI is otherwise idle.
        if self.mcp_server.is_some() {
            let counts = |app: &Self| {
                let channel = app.mcp_action_channel.lock().unwrap_or_else(|p| p.into_inner());
                (channel.queued(), channel.pending())
            };
            let (queued, pending) = counts(self);
            match self.mcp_window_registry().wait_for_snapshot_pass(ctx, queued > 0, pending > 0) {
                Some(wait) if wait.is_zero() =>
                    self.refresh_mcp_snapshot_with_production_context(Some(ctx)),
                Some(wait) => ctx.request_repaint_after(wait),
                None => self.release_finished_actions(),
            }
            if counts(self).1 > 0 {
                ctx.request_repaint();
            }
        }
    }
}

/// Wait until every one of these tasks has ended.

async fn wait_for_all(tasks: Vec<tokio::task::JoinHandle<()>>) {
    for task in tasks {
        let _ = task.await;
    }
}

impl Drop for HandshakeApp {
    fn drop(&mut self) {
        self.shutdown_kumihimo();
        self.shutdown_runtime_once();
    }
}

/// Copies what a pane shows from its active tab into its record. Returns whether the record changed.
fn mirror_active_tab(record: &mut PaneRecord, tab: &TabState) -> bool {
    let dirty = if tab.dirty {
        DirtyState::Dirty
    } else {
        DirtyState::Clean
    };
    if record.pane_type == tab.pane_type
        && record.content_id == tab.content_id
        && record.dirty == dirty
    {
        return false;
    }
    record.pane_type = tab.pane_type.clone();
    record.content_id = tab.content_id.clone();
    record.dirty = dirty;
    true
}
